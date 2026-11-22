import { useEffect, useRef, useState } from 'react';

const cameraConstraints: MediaStreamConstraints = {
  audio: false,
  video: { width: { ideal: 1280 }, height: { ideal: 720 }, frameRate: { ideal: 30 } },
};

type Preview = { phase: 'opening' | 'live' } | { phase: 'unavailable' | 'failed'; message: string };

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
  const element = useRef<HTMLVideoElement>(null);
  const [preview, setPreview] = useState<Preview>({ phase: 'opening' });
  const [attempt, setAttempt] = useState(0);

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
  const status = live ? '摄像头预览中' : 'message' in preview ? preview.message : '正在打开摄像头…';
  return <section className="panel legacy-card legacy-video">
    <h2>视频预览</h2>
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
