import { useCallback, useEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { errorMessage, invoke } from './backend';

export type DevelopPlaybackTarget = {
  runId: string;
  audioId: string;
  channels: number;
  channelIds?: readonly number[];
  defaultChannelId?: number | null;
};

export function verifiedChannelIds(ingressKind: unknown, selectedChannels: unknown, channelCount: number): number[] | undefined {
  if (ingressKind !== 'CAPTURED' || !Array.isArray(selectedChannels) || selectedChannels.length !== channelCount) {
    return undefined;
  }
  const seen = new Set<number>();
  const valid: number[] = [];
  for (const value of selectedChannels) {
    if (!validNonNegInt(value) || seen.has(value)) {
      return undefined;
    }
    seen.add(value);
    valid.push(value);
  }
  return valid;
}

function validNonNegInt(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= 0;
}

function isPlaybackOption(id: unknown, channelCount: number, channelIds: readonly number[] | undefined): id is number {
  return typeof id === 'number' && Number.isInteger(id)
    && (channelIds ? channelIds.includes(id) : id >= 0 && id < channelCount);
}

function validChannelIndex(value: unknown): value is number {
  return validNonNegInt(value) && value <= 0xffff;
}

export function readFrozenVibrationChannels(explicit: unknown, primary: unknown): number[] | null {
  if (explicit == null) return validChannelIndex(primary) ? [primary] : [];
  let value = explicit;
  if (typeof value === 'string') {
    try { value = JSON.parse(value); } catch { return null; }
  }
  if (!Array.isArray(value) || !value.every(validChannelIndex) || new Set(value).size !== value.length
    || (value.length ? !validChannelIndex(primary) || !value.includes(primary) : primary != null)) return null;
  return value;
}

export function readImportedChannelMapping(channelMapping: unknown, expectedChannelCount?: number) {
  const mapping = dictionary(channelMapping);
  const count = mapping?.source_channel_count;
  if (mapping?.schema !== 'audio-import-map/v2' || !validChannelIndex(count) || count === 0
    || (expectedChannelCount !== undefined && count !== expectedChannelCount) || !Array.isArray(mapping.assignments)
    || mapping.assignments.length > count) return null;

  const wavChannels = new Set<number>();
  const configToWav = new Map<number, number>();
  const chartColumns: number[] = [];
  let chartChannel: number | undefined;
  for (const raw of mapping.assignments) {
    const assignment = dictionary(raw);
    if (!assignment || Object.keys(assignment).length !== 3) return null;
    const { wav_channel_index: wav, channel_index: target, mode } = assignment;
    if (!validNonNegInt(wav) || wav >= count || wavChannels.has(wav)) return null;
    wavChannels.add(wav);
    if (mode === 'config') {
      if (!validChannelIndex(target) || configToWav.has(target)) return null;
      configToWav.set(target, wav);
    } else if ((mode === 'chart' || mode === 'ignore') && target === null) {
      if (mode === 'chart') {
        chartColumns.push(wav);
        chartChannel = Math.min(chartChannel ?? wav, wav);
      }
    } else {
      return null;
    }
  }
  return { configToWav, chartColumns, chartChannel };
}

export function importedPrimaryAcousticChannel(
  channelMapping: unknown, selectedChannels: unknown, vibrationChannelId: unknown, channelCount: number, explicitVibration?: unknown,
): number | undefined {
  const mapping = readImportedChannelMapping(channelMapping, channelCount);
  const vibration = readFrozenVibrationChannels(explicitVibration, vibrationChannelId);
  if (!mapping || !vibration) return undefined;
  const { configToWav, chartChannel } = mapping;
  if (!Array.isArray(selectedChannels) || selectedChannels.length > 256) return chartChannel;
  const selected = new Set<number>();
  for (const channel of selectedChannels) {
    if (!validChannelIndex(channel) || selected.has(channel)) return chartChannel;
    selected.add(channel);
  }
  for (const channel of selected) {
    if (vibration.includes(channel)) continue;
    const wav = configToWav.get(channel);
    if (wav !== undefined) return wav;
  }
  return chartChannel;
}

export function resolveDefaultPlaybackChannel(
  ingressKind: unknown, channelCount: number, channelIds: readonly number[] | undefined,
  vibrationChannelId: unknown, backendDefaultChannel: unknown, explicitVibration?: unknown,
): number | null | undefined {
  if (!Number.isInteger(channelCount) || channelCount <= 1) return undefined;
  const options = channelIds?.length === channelCount ? channelIds : undefined;
  const captured = ingressKind === 'CAPTURED' && options;
  const vibration = captured ? readFrozenVibrationChannels(explicitVibration, vibrationChannelId) : null;
  if (isPlaybackOption(backendDefaultChannel, channelCount, options)
    && !(explicitVibration != null && vibration?.includes(backendDefaultChannel))) return backendDefaultChannel;
  if (ingressKind === 'IMPORTED' && backendDefaultChannel === null) return null;
  if (captured) {
    const acoustic = vibration ? captured.find(id => !vibration.includes(id)) : undefined;
    return acoustic ?? (explicitVibration == null ? captured[0] : null);
  }
  return options?.[0] ?? 0;
}

export function defaultPlaybackChannelValue(target: DevelopPlaybackTarget): string {
  const { channels, channelIds, defaultChannelId } = target;
  if (!Number.isInteger(channels) || channels <= 1 || defaultChannelId === null) return '';
  const options = channelIds?.length === channels ? channelIds : undefined;
  return String(isPlaybackOption(defaultChannelId, channels, options) ? defaultChannelId : options ? options[0] : 0);
}

const labels = {
  idle: '', starting: '正在启动播放', playing: '正在播放', stopping: '正在停止播放',
  completed: '播放结束', stopped: '播放已停止', failed: '播放失败', unknown: '播放状态待确认',
} as const;
type Phase = keyof typeof labels;
type State = {
  phase: Phase;
  target: DevelopPlaybackTarget | null;
  playbackId: string | null;
  message: string;
};
type Session = {
  owner: object;
  state: State;
  revision: number;
  command: boolean;
  query: boolean;
  release: boolean;
  precedingPlaybackId: string | null;
};

const idle: State = { phase: 'idle', target: null, playbackId: null, message: '' };
const activePhases = new Set<Phase>(['starting', 'playing', 'stopping']);
const responsePhases = new Set<unknown>(['starting', 'playing', 'stopping', 'completed', 'stopped', 'failed']);

function sameTarget(left: DevelopPlaybackTarget | null, right: DevelopPlaybackTarget): boolean {
  return left?.runId === right.runId && left.audioId === right.audioId;
}

function matchesTarget(value: Record<string, unknown> | null, target: DevelopPlaybackTarget): boolean {
  return value?.run_id === target.runId && value.audio_id === target.audioId;
}

/** The login session owns the transport while the history selection changes. */
export function useDevelopPlayback(owner: object | null, enabled: boolean) {
  const session = useRef<Session | null>(null);
  const [rendered, setRendered] = useState<{ owner: object; state: State } | null>(null);
  const state = rendered?.owner === owner ? rendered?.state ?? idle : idle;

  useEffect(() => {
    if (!owner) return;
    session.current = { owner, state: idle, revision: 0, command: false, query: false, release: false, precedingPlaybackId: null };
    return () => { session.current = null; };
  }, [owner]);

  const publish = useCallback((scope: Session, next: State) => {
    if (session.current !== scope) return;
    scope.state = next;
    setRendered({ owner: scope.owner, state: next });
  }, []);

  const stop = useCallback(async (target: DevelopPlaybackTarget) => {
    const scope = session.current;
    if (!scope) return;
    const previous = scope.state;
    const playbackId = previous.playbackId;
    if (scope.command || !sameTarget(previous.target, target) || !playbackId
      || (previous.phase !== 'starting' && previous.phase !== 'playing')) return;
    scope.release = false;
    scope.command = true;
    scope.revision += 1;
    publish(scope, { ...previous, phase: 'stopping', message: '' });
    try {
      const response = dictionary(await invoke('develop.playback_stop', { playback_id: playbackId }));
      if (response?.stopped !== true) throw new Error('后端未确认停止请求。');
    } catch (failure) {
      publish(scope, { ...previous, phase: 'unknown', message: errorMessage(failure) });
    } finally {
      scope.command = false;
    }
  }, [publish]);

  const refresh = useCallback(async () => {
    const scope = session.current;
    if (!scope || scope.query || scope.command || !scope.state.target) return;
    const previous = scope.state;
    const target = scope.state.target;
    const revision = scope.revision;
    scope.query = true;
    const noNewPlayback = () => {
      scope.release = false;
      publish(scope, previous.phase === 'unknown' && !previous.playbackId
        ? { ...previous, phase: 'failed', message: previous.message || '后端未登记新的播放任务。' } : idle);
    };
    try {
      const response = dictionary(await invoke('develop.playback_status', previous.playbackId ? { playback_id: previous.playbackId } : {}));
      if (session.current !== scope || revision !== scope.revision) return;
      if (response?.phase === 'idle' && response.playback_id === null) {
        noNewPlayback();
        return;
      }
      const remotePhase = response?.phase;
      const playbackId = response?.playback_id;
      if (!responsePhases.has(remotePhase) || typeof playbackId !== 'string' || !playbackId) throw new Error('后端返回的播放状态无效。');
      const phase = remotePhase as Phase;
      if (!matchesTarget(response, target)
        || (previous.playbackId ? previous.playbackId !== playbackId : scope.precedingPlaybackId === playbackId)) {
        if (activePhases.has(phase)) throw new Error('当前播放属于另一条录音，请稍后核对。');
        noNewPlayback();
        return;
      }
      const observed = previous.phase === 'stopping' && activePhases.has(phase) ? 'stopping' : phase;
      if (!activePhases.has(observed)) scope.release = false;
      publish(scope, { phase: observed, target, playbackId, message: typeof response?.message === 'string' ? response.message : '' });
      if (scope.release) void stop(target);
    } catch (failure) {
      if (revision === scope.revision) publish(scope, { ...previous, phase: 'unknown', message: errorMessage(failure) });
    } finally {
      scope.query = false;
    }
  }, [publish, stop]);

  const playing = activePhases.has(state.phase);
  useEffect(() => {
    if (!playing) return;
    const timer = window.setInterval(() => void refresh(), 300);
    return () => window.clearInterval(timer);
  }, [playing, refresh]);

  const play = useCallback(async (target: DevelopPlaybackTarget, channelId?: number | null) => {
    const scope = session.current;
    if (!scope || !enabled || scope.command || activePhases.has(scope.state.phase) || scope.state.phase === 'unknown') return;
    scope.command = true;
    scope.revision += 1;
    scope.release = false;
    scope.precedingPlaybackId = scope.state.playbackId;
    const pending = { phase: 'starting', target, playbackId: null, message: '' } satisfies State;
    publish(scope, pending);
    try {
      const params: Record<string, unknown> = { run_id: target.runId, audio_id: target.audioId };
      if (typeof channelId === 'number' && Number.isInteger(channelId) && channelId >= 0) {
        params.channel_indices = [channelId];
      }
      const response = dictionary(await invoke('develop.playback_start', params));
      if (!matchesTarget(response, target) || typeof response?.playback_id !== 'string' || !response.playback_id) {
        throw new Error('回放回执与所选录音不一致。');
      }
      publish(scope, { ...pending, playbackId: response.playback_id });
    } catch (failure) {
      publish(scope, { ...pending, phase: 'unknown', message: errorMessage(failure) });
    } finally {
      scope.command = false;
    }
    if (session.current !== scope) return;
    if (scope.release && scope.state.playbackId) void stop(target);
    else void refresh();
  }, [enabled, publish, refresh, stop]);

  const release = useCallback((target: DevelopPlaybackTarget) => {
    const scope = session.current;
    if (!scope || !sameTarget(scope.state.target, target)) return;
    if (scope.state.phase === 'stopping' || !(activePhases.has(scope.state.phase) || scope.state.phase === 'unknown')) return;
    scope.release = true;
    if (scope.state.phase === 'unknown') void refresh();
    else void stop(target);
  }, [refresh, stop]);

  return { state, play, stop, refresh, release };
}

export type DevelopPlayback = ReturnType<typeof useDevelopPlayback>;

export function DevelopPlaybackControls({ target, controller, available, compact = false }: {
  target: DevelopPlaybackTarget; controller: DevelopPlayback; available: boolean; compact?: boolean;
}) {
  const { state, play, stop, refresh, release } = controller;
  const { runId, audioId, channels } = target;
  const targetKey = `${runId}:${audioId}`;
  const defaultValue = defaultPlaybackChannelValue(target);
  const [channelState, setChannelState] = useState({ key: targetKey, value: defaultValue });
  const selectedChannel = channelState.key === targetKey ? channelState.value : defaultValue;
  useEffect(() => {
    setChannelState({ key: targetKey, value: defaultValue });
  }, [targetKey, defaultValue]);
  useEffect(() => () => release({ runId, audioId, channels }), [runId, audioId, channels, release]);
  const selected = sameTarget(state.target, target);
  const busy = activePhases.has(state.phase);
  const uncertain = state.phase === 'unknown';
  const canStop = selected && !!state.playbackId && (state.phase === 'starting' || state.phase === 'playing');
  const chosenChannel = selectedChannel === '' ? null : Number(selectedChannel);
  return <div className={compact ? 'playback-notice develop-playback-compact' : 'playback-notice'} role="group" aria-label="历史录音回放">
    <button type="button" className="secondary compact" disabled={!available || busy || uncertain} onClick={() => void play(target, chosenChannel)}>播放录音</button>
    <button type="button" className="secondary compact" disabled={!canStop} onClick={() => void stop(target)}>停止播放</button>
    {channels > 1 && <select aria-label="回放声道" value={selectedChannel} disabled={!available || busy || uncertain}
      onChange={event => setChannelState({ key: targetKey, value: event.target.value })}>
      <option value="">全部通道</option>
      {Array.from({ length: channels }, (_, index) => {
        const id = target.channelIds?.[index] ?? index;
        return <option key={`${index}:${id}`} value={String(id)}>{`通道 ${id + 1}`}</option>;
      })}
    </select>}
    {!compact && <span>{channels} 个声道</span>}
    {(selected && state.phase !== 'idle' || busy || uncertain) && <span role="status" className={uncertain || state.phase === 'failed' ? 'playback-warning' : undefined}>
      {selected ? labels[state.phase] : busy ? '另一条录音正在播放或停止' : labels.unknown}
      {selected && state.message ? ` · ${state.message}` : ''}
    </span>}
    {uncertain && <button type="button" className="secondary compact" onClick={() => void refresh()}>核对播放状态</button>}
  </div>;
}
