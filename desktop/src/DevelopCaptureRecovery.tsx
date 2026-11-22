import { useState } from 'react';
import { errorMessage, invoke } from './backend';

type PrefixReply = { run_id: string; verified_prefix?: { frames: string } | null };
type CopyReply = { run_id: string; frames: string; path: string };

export function DevelopCaptureRecovery({ runId, available = true }: { runId: string; available?: boolean }) {
  const [busy, setBusy] = useState<'verify' | 'copy' | null>(null);
  const [frames, setFrames] = useState<string | null>(null);
  const [notice, setNotice] = useState('');
  const [failure, setFailure] = useState('');

  async function verify() {
    setBusy('verify');
    setFrames(null);
    setNotice('');
    setFailure('');
    try {
      const result = await invoke<PrefixReply>('runs.capture_recovery', { run_id: runId });
      const count = result?.verified_prefix?.frames;
      if (result?.run_id !== runId || (count !== undefined && !/^[1-9]\d*$/.test(count))) {
        throw new Error('无法核对录音前缀。');
      }
      setFrames(count ?? null);
      setNotice(count ? `已核对 ${count} 帧同步样本` : '没有已同步的样本可核对。');
    } catch (error) {
      setFailure(errorMessage(error));
    } finally {
      setBusy(null);
    }
  }

  async function saveCopy() {
    setBusy('copy');
    setNotice('');
    setFailure('');
    try {
      const result = await invoke<CopyReply>('runs.capture_export_recovery', { run_id: runId });
      if (result?.run_id !== runId || !/^[1-9]\d*$/.test(result.frames) || typeof result.path !== 'string' || !result.path) {
        throw new Error('无法确认恢复录音已保存。');
      }
      setNotice(`已另存 ${result.frames} 帧录音到 ${result.path}`);
    } catch (error) {
      setFailure(errorMessage(error));
    } finally {
      setBusy(null);
    }
  }

  return <div className="develop-capture-recovery">
    <button type="button" className="secondary compact" disabled={!!busy || !available} onClick={() => void verify()}>
      {busy === 'verify' ? '正在核对' : '核对已同步录音'}
    </button>
    {frames && <button type="button" className="secondary compact" disabled={!!busy || !available} onClick={() => void saveCopy()}>
      {busy === 'copy' ? '正在另存' : '另存已同步录音'}
    </button>}
    {notice && <p role="status">{notice}</p>}
    {failure && <p role="alert">{failure}</p>}
  </div>;
}
