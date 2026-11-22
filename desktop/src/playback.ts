import { useCallback, useEffect, useRef, useState } from 'react';
import { invokePlayback } from './backend';

type BackendPhase = 'starting' | 'playing' | 'completed' | 'stopped' | 'failed';
type Phase = 'idle' | BackendPhase | 'stopping' | 'unknown';
export type PlaybackState = { phase: Phase; playbackId: string | null; audioDataId: string | null; message: string };
type Update = { phase: BackendPhase; playbackId: string; audioDataId: string; message: string };
type PendingStart = { audioDataId: string; epoch: number };

const empty = (): PlaybackState => ({ phase: 'idle', playbackId: null, audioDataId: null, message: '' });
const terminal = (phase: Phase) => phase === 'completed' || phase === 'stopped' || phase === 'failed';
const phases = new Set<BackendPhase>(['starting', 'playing', 'completed', 'stopped', 'failed']);

function parseUpdate(value: unknown): Update | null {
  if (typeof value !== 'object' || value === null) return null;
  const item = value as Record<string, unknown>;
  if (typeof item.playback_id !== 'string' || item.playback_id.length === 0 || item.playback_id.length > 4096 ||
      typeof item.audio_data_id !== 'string' || item.audio_data_id.length === 0 || item.audio_data_id.length > 4096 ||
      typeof item.phase !== 'string' || !phases.has(item.phase as BackendPhase) ||
      (item.message !== undefined && item.message !== null && typeof item.message !== 'string')) return null;
  return { phase: item.phase as BackendPhase, playbackId: item.playback_id, audioDataId: item.audio_data_id,
    message: typeof item.message === 'string' ? item.message.slice(0, 2000) : '' };
}

function advancing(previous: PlaybackState, update: Update): PlaybackState {
  if (previous.playbackId !== update.playbackId || previous.audioDataId !== update.audioDataId) return previous;
  if (terminal(previous.phase)) return previous;
  if ((previous.phase === 'playing' || previous.phase === 'stopping') && update.phase === 'starting') return previous;
  if (previous.phase === 'stopping' && update.phase === 'playing') return previous;
  return { ...previous, phase: update.phase, message: update.message };
}

/** Playback state is scoped to a login session, even while navigating pages. */
export function usePlayback() {
  const [state, setState] = useState<PlaybackState>(empty);
  const [querying, setQuerying] = useState(false);
  const current = useRef<PlaybackState>(empty());
  const mounted = useRef(false);
  const active = useRef(false);
  const epoch = useRef(0);
  const operation = useRef(0);
  const eventVersion = useRef(0);
  const queryBusy = useRef(false);
  const pending = useRef<PendingStart | null>(null);
  const early = useRef(new Map<string, Update>());

  const publish = useCallback((next: PlaybackState) => {
    current.current = next;
    if (mounted.current) setState(next);
  }, []);

  const reset = useCallback((sessionActive: boolean) => {
    epoch.current += 1;
    operation.current += 1;
    eventVersion.current += 1;
    active.current = sessionActive;
    pending.current = null;
    early.current.clear();
    queryBusy.current = false;
    if (mounted.current) setQuerying(false);
    publish(empty());
  }, [publish]);

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; active.current = false; epoch.current += 1; };
  }, []);

  useEffect(() => {
    if (!window.backend) return;
    return window.backend.onEvent(event => {
      if (!active.current || event.event !== 'playback.status') return;
      const update = parseUpdate(event.data);
      if (!update) return;
      const waiting = pending.current;
      if (waiting && waiting.epoch === epoch.current && waiting.audioDataId === update.audioDataId) {
        const previous = early.current.get(update.playbackId);
        if (!previous || (!terminal(previous.phase) && !(previous.phase === 'playing' && update.phase === 'starting'))) {
          if (!previous && early.current.size >= 32) early.current.delete(early.current.keys().next().value!);
          early.current.set(update.playbackId, update);
        }
      }
      const previous = current.current;
      if (previous.playbackId !== update.playbackId || previous.audioDataId !== update.audioDataId) return;
      const next = advancing(previous, update);
      if (next !== previous) { eventVersion.current += 1; publish(next); }
    });
  }, [publish]);

  const beginSession = useCallback(() => reset(true), [reset]);
  const endSession = useCallback(() => reset(false), [reset]);

  const play = useCallback(async (audioDataId: string) => {
    if (!active.current || !audioDataId || audioDataId.length > 4096 ||
        !['idle', 'completed', 'stopped', 'failed'].includes(current.current.phase)) return;
    const startedEpoch = epoch.current;
    const startedOperation = ++operation.current;
    pending.current = { audioDataId, epoch: startedEpoch };
    early.current.clear();
    publish({ phase: 'starting', playbackId: null, audioDataId, message: '' });
    const reply = await invokePlayback('records.play', { audio_data_id: audioDataId });
    if (!mounted.current || !active.current || epoch.current !== startedEpoch || operation.current !== startedOperation) return;
    pending.current = null;
    if (!reply.ok) {
      early.current.clear();
      const uncertain = reply.error.requestMayHaveBeenSent || reply.error.code === 'PLAYBACK_UNCERTAIN';
      publish({ phase: uncertain ? 'unknown' : 'failed', playbackId: null, audioDataId,
        message: uncertain ? `播放请求结果未确认：${reply.error.message}` : reply.error.message });
      return;
    }
    const value = reply.value as { playback_id?: unknown } | null;
    if (!value || typeof value.playback_id !== 'string' || !value.playback_id || value.playback_id.length > 4096) {
      early.current.clear();
      publish({ phase: 'unknown', playbackId: null, audioDataId, message: '播放请求已返回，但播放标识无效；请先查询状态。' });
      return;
    }
    const playbackId = value.playback_id;
    const previous: PlaybackState = { phase: 'starting', playbackId, audioDataId, message: '' };
    const priorEvent = early.current.get(playbackId);
    early.current.clear();
    publish(priorEvent ? advancing(previous, priorEvent) : previous);
  }, [publish]);

  const stop = useCallback(async () => {
    const previous = current.current;
    if (!active.current || !previous.playbackId || !previous.audioDataId ||
        !['starting', 'playing'].includes(previous.phase)) return;
    const startedEpoch = epoch.current;
    const startedOperation = ++operation.current;
    const playbackId = previous.playbackId;
    publish({ ...previous, phase: 'stopping', message: '' });
    const reply = await invokePlayback('records.stop_playback', { playback_id: playbackId });
    if (!mounted.current || !active.current || epoch.current !== startedEpoch || operation.current !== startedOperation ||
        current.current.playbackId !== playbackId || terminal(current.current.phase)) return;
    const value = reply.ok ? reply.value as { stopped?: unknown } | null : null;
    if (reply.ok && value?.stopped === true) return; // accepted; wait for a terminal status event
    const message = reply.ok ? '后端未确认停止请求。' : reply.error.message;
    publish({ ...current.current, phase: 'unknown', message: `停止结果未确认：${message}` });
  }, [publish]);

  const refresh = useCallback(async () => {
    if (!active.current || queryBusy.current || pending.current) return;
    const startedEpoch = epoch.current;
    const startedOperation = operation.current;
    const startedEvents = eventVersion.current;
    queryBusy.current = true;
    setQuerying(true);
    const reply = await invokePlayback('records.playback_status');
    if (!mounted.current || !active.current || epoch.current !== startedEpoch) return;
    queryBusy.current = false;
    setQuerying(false);
    if (operation.current !== startedOperation || eventVersion.current !== startedEvents) return;
    if (!reply.ok) {
      publish({ ...current.current, phase: 'unknown', message: `无法确认播放状态：${reply.error.message}` });
      return;
    }
    const value = reply.value as { phase?: unknown; playback_id?: unknown } | null;
    if (value?.phase === 'idle' && value.playback_id === null) {
      const wasActive = current.current.phase !== 'idle';
      publish({ ...empty(), message: wasActive ? '当前没有播放；此前播放结果未确认。' : '' });
      return;
    }
    const update = parseUpdate(reply.value);
    if (!update) {
      publish({ ...current.current, phase: 'unknown', message: '后端返回的播放状态无效，请重新查询。' });
      return;
    }
    const previous = current.current;
    publish(previous.playbackId === update.playbackId && previous.audioDataId === update.audioDataId
      ? advancing(previous, update)
      : { phase: update.phase, playbackId: update.playbackId, audioDataId: update.audioDataId, message: update.message });
  }, [publish]);

  return { state, querying, play, stop, refresh, beginSession, endSession };
}

export type PlaybackController = ReturnType<typeof usePlayback>;
