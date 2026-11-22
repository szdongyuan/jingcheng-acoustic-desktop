import { useCallback, useEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { invokeImportedAudio } from './backend';
import { importedWireRange, newImportedAudioId, type ImportedFrameRange } from './importedAudioData';

type ClipScope = { source_token: string; analysis_id: string };
type ClipIdentity = ClipScope & { playback_id: string };
type ClipPhase = 'starting' | 'playing' | 'stopping' | 'completed' | 'stopped' | 'failed' | 'unknown';
type ClipState = {
  id: ClipIdentity; wavChannel: number; range: ImportedFrameRange;
  phase: ClipPhase; message: string; poll: boolean; sourceSampleRate: number; deviceSampleRate: number | null;
};

function active(phase: ClipPhase) {
  return phase === 'starting' || phase === 'playing' || phase === 'stopping' || phase === 'unknown';
}

function matchesId(value: Record<string, unknown> | null, id: ClipIdentity) {
  return value?.source_token === id.source_token && value.analysis_id === id.analysis_id
    && value.playback_id === id.playback_id;
}

function exactFrames(value: unknown): bigint | null {
  if (typeof value !== 'string' || !/^(?:0|[1-9]\d{0,19})$/.test(value)) return null;
  const count = BigInt(value);
  return count <= 18_446_744_073_709_551_615n ? count : null;
}

function readDeviceRate(value: unknown, clip: ClipState): number | null {
  const timing = dictionary(value);
  if (!timing || timing.source_sample_rate !== clip.sourceSampleRate
    || timing.source_frames !== String(clip.range.endFrame - clip.range.startFrame)) return null;
  const deviceRate = timing.device_sample_rate;
  const frames = exactFrames(timing.device_frames);
  const copied = exactFrames(timing.copied_device_frames);
  if (typeof deviceRate !== 'number' || !Number.isInteger(deviceRate) || deviceRate <= 0 || deviceRate > 0xffff_ffff
    || frames === null || frames === 0n || copied === null || copied > frames) return null;
  return deviceRate;
}

function stopSilently(id: ClipIdentity) {
  void invokeImportedAudio('test.import_audio_stop_clip', id);
}

export function useImportedClip(scope: ClipScope | null, available: boolean, visible: boolean) {
  const [clip, setClip] = useState<ClipState | null>(null);
  const [refresh, setRefresh] = useState(0);
  const current = useRef<ClipState | null>(null);
  const stopOnLeave = useRef<ClipIdentity | null>(null);
  const publish = useCallback((next: ClipState | null) => {
    const previous = current.current;
    if (previous === next || (previous && next && previous.id === next.id && previous.phase === next.phase
      && previous.message === next.message && previous.poll === next.poll && previous.deviceSampleRate === next.deviceSampleRate)) return;
    current.current = next;
    setClip(next);
  }, []);
  const abandon = useCallback(() => {
    const previous = current.current;
    if (previous && active(previous.phase)) stopSilently(previous.id);
    stopOnLeave.current = null;
    publish(null);
  }, [publish]);

  const sourceToken = scope?.source_token;
  const analysisId = scope?.analysis_id;
  const state = clip?.id.source_token === sourceToken && clip?.id.analysis_id === analysisId ? clip : null;
  const canPlay = visible && scope !== null && available && (!state || !active(state.phase));
  const canStop = state !== null && active(state.phase) && state.phase !== 'stopping'
    && (state.phase !== 'starting' || state.poll);

  useEffect(() => {
    const previous = current.current;
    if (previous && (previous.id.source_token !== sourceToken || previous.id.analysis_id !== analysisId)) abandon();
  }, [sourceToken, analysisId, abandon]);
  useEffect(() => () => {
    const previous = current.current;
    current.current = null;
    if (previous && active(previous.phase)) stopSilently(previous.id);
  }, []);

  const requestStop = useCallback(async (id: ClipIdentity) => {
    const previous = current.current;
    if (!previous || previous.id !== id || !active(previous.phase)) return;
    publish({ ...previous, phase: 'stopping', message: '', poll: true });
    const reply = await invokeImportedAudio('test.import_audio_stop_clip', id);
    const latest = current.current;
    if (!latest || latest.id !== id || !active(latest.phase)) return;
    if (reply.ok && typeof dictionary(reply.value)?.stopped === 'boolean') {
      publish({ ...latest, phase: 'stopping', message: '', poll: true });
    } else {
      publish({ ...latest, phase: 'unknown', message: reply.ok ? '停止播放的回执无法核对。' : reply.error.message, poll: true });
    }
  }, [publish]);

  useEffect(() => {
    const previous = current.current;
    if (visible || !previous || !active(previous.phase) || stopOnLeave.current === previous.id) return;
    stopOnLeave.current = previous.id;
    if (previous.phase === 'starting' && !previous.poll) {
      // Try immediately, then repeat after the outstanding start reply has settled.
      publish({ ...previous, phase: 'stopping' });
      stopSilently(previous.id);
    } else if (previous.phase !== 'stopping') {
      void requestStop(previous.id);
    }
  }, [visible, publish, requestStop]);

  async function play(wavChannel: number, range: ImportedFrameRange, sourceSampleRate: number) {
    if (!canPlay || !scope || (current.current && active(current.current.phase))) return;
    const id = { ...scope, playback_id: newImportedAudioId() };
    publish({ id, wavChannel, range, sourceSampleRate, deviceSampleRate: null, phase: 'starting', message: '', poll: false });
    const reply = await invokeImportedAudio('test.import_audio_play_clip', {
      ...id, wav_channel: wavChannel, ...importedWireRange(range),
    });
    const latest = current.current;
    if (latest?.id !== id) {
      if (reply.ok || reply.error.requestMayHaveBeenSent) stopSilently(id);
      return;
    }
    if (!reply.ok && !reply.error.requestMayHaveBeenSent) {
      publish({ ...latest, phase: 'failed', message: reply.error.message, poll: false });
    } else if (stopOnLeave.current === id) {
      void requestStop(id);
    } else if (reply.ok && matchesId(dictionary(reply.value), id)) {
      publish({ ...latest, phase: 'starting', message: '', poll: true });
    } else {
      publish({ ...latest, phase: 'unknown', message: reply.ok ? '播放任务的回执无法核对。' : reply.error.message, poll: true });
    }
  }

  function stop() {
    const previous = current.current;
    if (canStop && previous && previous.id === state?.id && previous.phase !== 'stopping') void requestStop(previous.id);
  }

  const polling = state?.poll ? state.id : null;
  useEffect(() => {
    if (!polling) return;
    const id = polling;
    let mounted = true;
    let timer: number | undefined;
    async function read() {
      const reply = await invokeImportedAudio('test.import_audio_clip_status', id);
      const latest = current.current;
      if (!mounted || !latest || latest.id !== id || !latest.poll) return;
      if (!reply.ok) {
        if (['PLAYBACK_NOT_FOUND', 'STALE_IMPORT_ANALYSIS', 'STALE_IMPORT_SOURCE'].includes(reply.error.code)) {
          publish({ ...latest, phase: 'failed', message: reply.error.message, poll: false });
        } else if (reply.error.code === 'BACKEND_BUSY' || (stopOnLeave.current === id && reply.error.requestMayHaveBeenSent)) {
          timer = window.setTimeout(read, 300);
        } else {
          publish({ ...latest, phase: 'unknown', message: reply.error.message, poll: false });
        }
        return;
      }
      const status = dictionary(reply.value);
      const phase = status?.phase;
      if (!matchesId(status, id) || (phase !== 'starting' && phase !== 'playing' && phase !== 'stopping' && phase !== 'completed'
        && phase !== 'stopped' && phase !== 'failed')) {
        const stoppingAfterLeave = stopOnLeave.current === id;
        publish({ ...latest, phase: 'unknown', message: '返回的播放状态与当前任务不符。', poll: stoppingAfterLeave });
        if (stoppingAfterLeave) timer = window.setTimeout(read, 300);
        return;
      }
      const nextPhase = active(phase) && latest.phase === 'stopping' ? 'stopping' : phase;
      if (stopOnLeave.current === id && latest.phase === 'unknown' && (phase === 'starting' || phase === 'playing')) {
        void requestStop(id);
      } else {
        publish({ ...latest, phase: nextPhase, message: typeof status?.message === 'string' ? status.message : '', poll: active(nextPhase),
          deviceSampleRate: latest.deviceSampleRate ?? readDeviceRate(status?.timing, latest) });
      }
      if (active(nextPhase)) timer = window.setTimeout(read, 250);
    }
    void read();
    return () => { mounted = false; window.clearTimeout(timer); };
  }, [polling, refresh, publish, requestStop]);

  function retry() {
    const previous = current.current;
    if (!previous || previous !== state || !active(previous.phase)) return;
    publish({ ...previous, poll: true });
    setRefresh(value => value + 1);
  }

  return { state, canPlay, canStop, play, stop, retry, abandon };
}
