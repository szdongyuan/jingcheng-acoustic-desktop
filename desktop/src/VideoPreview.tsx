import { useCallback, useEffect, useLayoutEffect, useRef, useState, type PointerEvent as ReactPointerEvent } from 'react';

const cameraConstraints: MediaStreamConstraints = {
  audio: false,
  video: { width: { ideal: 1280 }, height: { ideal: 720 }, frameRate: { ideal: 30 } },
};

const VIDEO_SIZE_STORAGE_KEY = 'jingchen.video-preview.size.v1';
const MIN_VIDEO_HEIGHT = 80;
const MIN_VIDEO_WIDTH = 160;

type Preview = { phase: 'opening' | 'live' } | { phase: 'unavailable' | 'failed'; message: string };
type CustomSize = { width: number | null; height: number | null };
type DragEdge = 'top' | 'right' | 'corner';
type FloatingRect = { left: number; top: number; width: number; height: number };

export function computeClampedFloatingRect({ slotRect, desiredWidth, desiredHeight, viewportWidth, viewportHeight, topbarBottom, margin = 8 }: {
  slotRect: Pick<DOMRectReadOnly, 'left' | 'bottom' | 'width' | 'height'>;
  desiredWidth: number | null;
  desiredHeight: number | null;
  viewportWidth: number;
  viewportHeight: number;
  topbarBottom: number;
  margin?: number;
}): FloatingRect {
  const minLeft = margin;
  const maxRight = Math.max(minLeft + 1, viewportWidth - margin);
  const minTop = Math.max(margin, topbarBottom + margin);
  const maxBottom = Math.max(minTop + 1, viewportHeight - margin);
  const availW = Math.max(1, maxRight - minLeft);
  const availH = Math.max(1, maxBottom - minTop);
  const effMinW = Math.min(MIN_VIDEO_WIDTH, availW);
  const effMinH = Math.min(MIN_VIDEO_HEIGHT, availH);
  const width = Math.min(availW, Math.max(effMinW, desiredWidth ?? slotRect.width));
  const height = Math.min(availH, Math.max(effMinH, desiredHeight ?? slotRect.height));
  const left = Math.min(maxRight - width, Math.max(minLeft, slotRect.left));
  const bottom = Math.min(maxBottom, Math.max(minTop + height, slotRect.bottom));
  return { left, top: bottom - height, width, height };
}

function readSlotRect(slot: HTMLElement | null, card: HTMLElement | null) {
  const rect = slot?.getBoundingClientRect();
  // JSDOM tests can measure the card even when the slot has no layout.
  if (rect && (rect.left || rect.top || rect.right || rect.bottom || rect.width || rect.height)) return rect;
  return card?.getBoundingClientRect();
}

function readStoredVideoSize(): CustomSize | null {
  try {
    const raw = window.localStorage.getItem(VIDEO_SIZE_STORAGE_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as { width?: unknown; height?: unknown };
    const width = typeof parsed?.width === 'number' && Number.isFinite(parsed.width) ? parsed.width : null;
    const height = typeof parsed?.height === 'number' && Number.isFinite(parsed.height) ? parsed.height : null;
    return width === null && height === null ? null : { width, height };
  } catch {
    return null;
  }
}

function writeStoredVideoSize(size: CustomSize | null) {
  try {
    if (!size) window.localStorage.removeItem(VIDEO_SIZE_STORAGE_KEY);
    else window.localStorage.setItem(VIDEO_SIZE_STORAGE_KEY, JSON.stringify(size));
  } catch {
    // Ignore storage quota or JSDOM unavailability.
  }
}

function stopTracks(stream: MediaStream) {
  for (const track of stream.getTracks()) track.stop();
}

function cameraError(error: unknown) {
  const name = error !== null && typeof error === 'object' && 'name' in error ? error.name : undefined;
  switch (name) {
    case 'NotAllowedError': case 'SecurityError': return '摄像头访问被拒绝，请检查系统摄像头权限。';
    case 'NotFoundError': return '未找到摄像头。';
    case 'NotReadableError': return '无法读取摄像头，请检查设备连接及占用情况。';
    default: return '摄像头打开失败。';
  }
}

export function VideoPreview() {
  const slotRef = useRef<HTMLDivElement>(null);
  const cardRef = useRef<HTMLElement>(null);
  const element = useRef<HTMLVideoElement>(null);
  const [preview, setPreview] = useState<Preview>({ phase: 'opening' });
  const [attempt, setAttempt] = useState(0);
  const [floatingRect, setFloatingRect] = useState<FloatingRect | null>(null);
  const [resizing, setResizing] = useState(false);
  // Keep desired axes separate from the measured rectangle so shrinking the
  // viewport doesn't overwrite the preference or turn an unset axis into a fixed size.
  const customSizeRef = useRef<CustomSize | null>(null);
  const dragCleanupRef = useRef<(() => void) | null>(null);

  const syncFloatingRect = useCallback(() => {
    const size = customSizeRef.current;
    if (!size) return;
    const slotRect = readSlotRect(slotRef.current, cardRef.current);
    if (!slotRect) return;
    const doc = slotRef.current?.ownerDocument ?? document;
    const topbarBottom = doc.querySelector('.legacy-topbar')?.getBoundingClientRect().bottom ?? 0;
    setFloatingRect(computeClampedFloatingRect({ slotRect, desiredWidth: size.width, desiredHeight: size.height,
      viewportWidth: doc.documentElement.clientWidth || window.innerWidth,
      viewportHeight: doc.documentElement.clientHeight || window.innerHeight, topbarBottom }));
  }, []);

  useLayoutEffect(() => {
    customSizeRef.current = readStoredVideoSize();
    syncFloatingRect();
    const slot = slotRef.current;
    const doc = slot?.ownerDocument ?? document;
    const scroller = slot?.closest('.legacy-test-left');
    const onPageScroll = (event: Event) => {
      // Document scroll bubbles to window; don't measure it twice.
      if (event.target === event.currentTarget) syncFloatingRect();
    };
    window.addEventListener('resize', syncFloatingRect);
    window.addEventListener('scroll', onPageScroll, { passive: true });
    doc.addEventListener('scroll', onPageScroll, { passive: true });
    scroller?.addEventListener('scroll', syncFloatingRect, { passive: true });
    return () => {
      window.removeEventListener('resize', syncFloatingRect);
      window.removeEventListener('scroll', onPageScroll);
      doc.removeEventListener('scroll', onPageScroll);
      scroller?.removeEventListener('scroll', syncFloatingRect);
      dragCleanupRef.current?.();
    };
  }, [syncFloatingRect]);

  useEffect(() => {
    const video = element.current;
    const devices = navigator.mediaDevices;
    if (!video || typeof devices?.getUserMedia !== 'function') {
      setPreview({ phase: 'unavailable', message: '当前环境无法访问摄像头。' });
      return;
    }
    let active = true;
    let stream: MediaStream | null = null;
    let track: MediaStreamTrack | undefined;

    function release() {
      const previous = stream;
      stream = null;
      track?.removeEventListener('ended', disconnected);
      track = undefined;
      if (video && previous && video.srcObject === previous) video.srcObject = null;
      if (previous) stopTracks(previous);
    }

    function fail(message: string) {
      if (!active) return;
      release();
      setPreview({ phase: 'failed', message });
    }

    function disconnected() { fail('摄像头已断开。'); }
    function mediaError() { if (stream) fail('摄像头画面无法播放。'); }

    async function open() {
      if (!active || !video) return;
      let incoming: MediaStream;
      try {
        incoming = await devices.getUserMedia(cameraConstraints);
      } catch (error) {
        fail(cameraError(error));
        return;
      }
      if (!active) {
        stopTracks(incoming);
        return;
      }
      stream = incoming;
      track = incoming.getVideoTracks()[0];
      if (!track || track.readyState === 'ended' || incoming.getAudioTracks().length !== 0) {
        fail('摄像头未提供可用的视频轨道。');
        return;
      }
      track.addEventListener('ended', disconnected);
      video.srcObject = incoming;
      try {
        await video.play();
        if (active && stream === incoming) setPreview({ phase: 'live' });
      } catch {
        if (stream === incoming) fail('摄像头画面无法播放。');
      }
    }

    function leave() {
      active = false;
      release();
    }

    video.addEventListener('error', mediaError);
    window.addEventListener('pagehide', leave);
    // Skip the transient setup that React StrictMode immediately cleans up.
    queueMicrotask(() => void open());
    return () => {
      window.removeEventListener('pagehide', leave);
      video.removeEventListener('error', mediaError);
      leave();
    };
  }, [attempt]);

  const startResize = (edge: DragEdge) => (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== undefined && event.button !== 0) return;
    event.preventDefault();
    dragCleanupRef.current?.();
    const box = floatingRect ?? readSlotRect(slotRef.current, cardRef.current);
    const startWidth = box?.width || 300;
    const startHeight = box?.height || 180;
    const { clientX: startX, clientY: startY, pointerId } = event;
    const resizeWidth = edge !== 'top';
    const resizeHeight = edge !== 'right';
    const initialSize = customSizeRef.current;
    let moved = false;
    setResizing(true);
    event.currentTarget.setPointerCapture?.(pointerId);

    const handleMove = (pointer: PointerEvent) => {
      if (pointer.pointerId !== pointerId || !Number.isFinite(pointer.clientX) || !Number.isFinite(pointer.clientY)) return;
      const dx = resizeWidth ? pointer.clientX - startX : 0;
      const dy = resizeHeight ? startY - pointer.clientY : 0;
      if (!moved && dx === 0 && dy === 0) return;
      moved = true;
      customSizeRef.current = {
        width: resizeWidth ? startWidth + dx : initialSize?.width ?? null,
        height: resizeHeight ? startHeight + dy : initialSize?.height ?? null,
      };
      syncFloatingRect();
    };
    const finishDrag = (pointer: PointerEvent) => {
      if (pointer.pointerId !== pointerId) return;
      if (pointer.type === 'pointerup') handleMove(pointer);
      dragCleanupRef.current?.();
      setResizing(false);
      if (moved) writeStoredVideoSize(customSizeRef.current);
    };
    window.addEventListener('pointermove', handleMove);
    window.addEventListener('pointerup', finishDrag);
    window.addEventListener('pointercancel', finishDrag);
    dragCleanupRef.current = () => {
      window.removeEventListener('pointermove', handleMove);
      window.removeEventListener('pointerup', finishDrag);
      window.removeEventListener('pointercancel', finishDrag);
      dragCleanupRef.current = null;
    };
  };

  function resetSize() {
    dragCleanupRef.current?.();
    setResizing(false);
    customSizeRef.current = null;
    setFloatingRect(null);
    writeStoredVideoSize(null);
  }

  const live = preview.phase === 'live';
  const status = live ? '摄像头预览中' : 'message' in preview ? preview.message : '正在打开摄像头…';
  return <div ref={slotRef} className="video-preview-slot">
    <section ref={cardRef} className="panel legacy-card legacy-video" style={floatingRect ?? undefined}
      data-custom-size={floatingRect ? 'true' : undefined} data-resizing={resizing ? 'true' : undefined}>
      <div className="video-resize-handle video-resize-top" data-testid="video-resize-top" aria-label="上下调整视频预览大小"
        onPointerDown={startResize('top')} />
      <div className="video-resize-handle video-resize-right" data-testid="video-resize-right" aria-label="左右调整视频预览大小"
        onPointerDown={startResize('right')} />
      <div className="video-resize-handle video-resize-corner" data-testid="video-resize-corner" aria-label="拖动边角调整视频预览大小"
        onPointerDown={startResize('corner')} />
      <div className="panel-heading">
        <h2>视频预览</h2>
        <button type="button" className="secondary compact" disabled={!floatingRect} aria-label="恢复视频预览大小"
          onClick={resetSize}>恢复</button>
      </div>
      <div className="video-preview">
        <video ref={element} aria-label="摄像头画面" aria-hidden={!live} autoPlay muted playsInline />
        <div className="video-preview-message" data-live={live}>
          <p role="status" aria-label="摄像头状态">{status}</p>
          {preview.phase === 'failed' && <button type="button" className="secondary compact" onClick={() => {
            setPreview({ phase: 'opening' });
            setAttempt(value => value + 1);
          }}>重试摄像头</button>}
        </div>
      </div>
    </section>
  </div>;
}
