import { useCallback, useEffect, useRef, useState, type CSSProperties, type PointerEvent as ReactPointerEvent } from 'react';

const cameraConstraints: MediaStreamConstraints = {
  audio: false,
  video: { width: { ideal: 1280 }, height: { ideal: 720 }, frameRate: { ideal: 30 } },
};

const VIDEO_SIZE_STORAGE_KEY = 'jingchen.video-preview.size.v1';
const MIN_VIDEO_HEIGHT = 80;
const MAX_VIDEO_HEIGHT = 540;
const MIN_VIDEO_WIDTH = 160;
const MAX_VIDEO_WIDTH = 680;

type Preview = { phase: 'opening' | 'live' } | { phase: 'unavailable' | 'failed'; message: string };
type CustomSize = { width: number | null; height: number | null };
type DragEdge = 'top' | 'right' | 'corner';
type ActiveDrag = {
  edge: DragEdge;
  startX: number;
  startY: number;
  startWidth: number;
  startHeight: number;
};

function clampSize(width: number | null, height: number | null): CustomSize | null {
  const maxW = typeof window !== 'undefined' ? Math.max(MIN_VIDEO_WIDTH, Math.min(MAX_VIDEO_WIDTH, Math.round(window.innerWidth * 0.52))) : MAX_VIDEO_WIDTH;
  const maxH = typeof window !== 'undefined' ? Math.max(MIN_VIDEO_HEIGHT, Math.min(MAX_VIDEO_HEIGHT, Math.round(window.innerHeight * 0.6))) : MAX_VIDEO_HEIGHT;
  const clampedW = width !== null && Number.isFinite(width) ? Math.round(Math.max(MIN_VIDEO_WIDTH, Math.min(maxW, width))) : null;
  const clampedH = height !== null && Number.isFinite(height) ? Math.round(Math.max(MIN_VIDEO_HEIGHT, Math.min(maxH, height))) : null;
  return clampedW === null && clampedH === null ? null : { width: clampedW, height: clampedH };
}

function readStoredVideoSize(): CustomSize | null {
  try {
    const raw = window.localStorage.getItem(VIDEO_SIZE_STORAGE_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as { width?: unknown; height?: unknown };
    const w = typeof parsed?.width === 'number' ? parsed.width : null;
    const h = typeof parsed?.height === 'number' ? parsed.height : null;
    return clampSize(w, h);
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
  const cardRef = useRef<HTMLElement>(null);
  const element = useRef<HTMLVideoElement>(null);
  const [preview, setPreview] = useState<Preview>({ phase: 'opening' });
  const [attempt, setAttempt] = useState(0);
  const [customSize, setCustomSize] = useState<CustomSize | null>(() => readStoredVideoSize());
  const [resizing, setResizing] = useState(false);
  const dragRef = useRef<ActiveDrag | null>(null);
  const customSizeRef = useRef(customSize);
  customSizeRef.current = customSize;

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

  const live = preview.phase === 'live';
  const dragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => { dragCleanupRef.current?.(); }, []);

  const startResize = useCallback((edge: DragEdge) => (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== undefined && event.button !== 0) return;
    event.preventDefault();
    dragCleanupRef.current?.();
    const box = cardRef.current?.getBoundingClientRect();
    const startWidth = customSizeRef.current?.width ?? (box && box.width > 0 ? box.width : 300);
    const startHeight = customSizeRef.current?.height ?? (box && box.height > 0 ? box.height : 180);
    dragRef.current = { edge, startX: event.clientX, startY: event.clientY, startWidth, startHeight };
    setResizing(true);
    event.currentTarget.setPointerCapture?.(event.pointerId);

    const handleMove = (moveEvent: Event) => {
      const drag = dragRef.current;
      if (!drag) return;
      const mouse = moveEvent as MouseEvent;
      if (!Number.isFinite(mouse.clientX) || !Number.isFinite(mouse.clientY)) return;
      const nextWidth = drag.edge === 'right' || drag.edge === 'corner'
        ? drag.startWidth + (mouse.clientX - drag.startX)
        : customSizeRef.current?.width ?? null;
      const nextHeight = drag.edge === 'top' || drag.edge === 'corner'
        ? drag.startHeight - (mouse.clientY - drag.startY)
        : customSizeRef.current?.height ?? null;
      const clamped = clampSize(nextWidth, nextHeight);
      customSizeRef.current = clamped;
      setCustomSize(clamped);
    };
    const finishDrag = () => {
      dragCleanupRef.current?.();
      if (!dragRef.current) return;
      dragRef.current = null;
      setResizing(false);
      writeStoredVideoSize(customSizeRef.current);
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
  }, []);

  function resetSize() {
    dragCleanupRef.current?.();
    dragRef.current = null;
    setResizing(false);
    customSizeRef.current = null;
    setCustomSize(null);
    writeStoredVideoSize(null);
  }

  const cardStyle: CSSProperties | undefined = customSize ? {
    ...(customSize.width !== null ? { width: `${customSize.width}px` } : {}),
    ...(customSize.height !== null ? { height: `${customSize.height}px` } : {}),
  } : undefined;

  const status = live ? '摄像头预览中' : 'message' in preview ? preview.message : '正在打开摄像头…';
  return <section ref={cardRef} className="panel legacy-card legacy-video" style={cardStyle}
    data-custom-size={customSize ? 'true' : undefined} data-resizing={resizing ? 'true' : undefined}>
    <div className="video-resize-handle video-resize-top" data-testid="video-resize-top" aria-label="上下调整视频预览大小"
      onPointerDown={startResize('top')} />
    <div className="video-resize-handle video-resize-right" data-testid="video-resize-right" aria-label="左右调整视频预览大小"
      onPointerDown={startResize('right')} />
    <div className="video-resize-handle video-resize-corner" data-testid="video-resize-corner" aria-label="拖动边角调整视频预览大小"
      onPointerDown={startResize('corner')} />
    <div className="panel-heading">
      <h2>视频预览</h2>
      <button type="button" className="secondary compact" disabled={!customSize} aria-label="恢复视频预览大小"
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
  </section>;
}
