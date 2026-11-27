import { useEffect, useState } from 'react';
import { dictionary, finite, parseStft, parseWaveform, type TimeFrequency, type Waveform } from './analysisData';
import { invoke } from './backend';
import { parseCurrentTrace, type CurrentTrace } from './currentTrace';

export type LiveSplUnavailableReason = 'uncalibrated' | 'invalid_settings' | 'no_signal' | 'awaiting_samples';
type LiveSpl = { status: 'measured'; weighting: 'A' | 'C' | 'Z'; levelDb: number }
  | { status: 'unavailable'; reason: LiveSplUnavailableReason };
export type LiveLoudnessUnavailableReason = 'uncalibrated' | 'invalid_settings' | 'awaiting_samples' | 'stale' | 'calculation_failed';
type LiveLoudness = { status: 'measured'; unit: 'sone' | 'phon'; value: number }
  | { status: 'unavailable'; reason: LiveLoudnessUnavailableReason };
type PreviewChannel = { source: number; waveform: Waveform | null; stft: TimeFrequency | null; spl: LiveSpl | null };
type PreviewSnapshot = { sampleRate: number; channels: PreviewChannel[]; durationSec?: number };
type PreviewState = {
  phase: 'waiting' | 'unavailable' | 'ended' | 'ready';
  snapshot: PreviewSnapshot | null;
  sources: readonly number[];
  loudness: ReadonlyMap<number, LiveLoudness>;
  current: CurrentTrace | null;
};

const pollInterval = 125;
const MAX_CACHED_DEVELOP_PREVIEWS = 4;
const noLoudness = new Map<number, LiveLoudness>();
const waiting: PreviewState = { phase: 'waiting', snapshot: null, sources: [], current: null, loudness: noLoudness };
const developPreviewCache = new Map<string, { after: string | null; state: PreviewState }>();
let requestInFlight: Promise<unknown> | null = null;

function previewCacheKey(jobId: string, configId: string) {
  return `${jobId}\0${configId}`;
}

function readDevelopPreviewCache(jobId: string, configId: string) {
  return developPreviewCache.get(previewCacheKey(jobId, configId)) ?? null;
}

function writeDevelopPreviewCache(jobId: string, configId: string, after: string | null, state: PreviewState) {
  const key = previewCacheKey(jobId, configId);
  developPreviewCache.delete(key);
  developPreviewCache.set(key, { after, state });
  while (developPreviewCache.size > MAX_CACHED_DEVELOP_PREVIEWS) {
    const oldest = developPreviewCache.keys().next().value;
    if (oldest === undefined) break;
    developPreviewCache.delete(oldest);
  }
}

function isUint64(raw: unknown): raw is string {
  return typeof raw === 'string' && /^(?:0|[1-9]\d{0,19})$/.test(raw) && BigInt(raw) <= 18_446_744_073_709_551_615n;
}

export function parseLiveSpl(raw: unknown): LiveSpl | null {
  const value = dictionary(raw);
  if (!value) return null;
  if (value.status === 'unavailable') {
    const { reason } = value;
    return reason === 'uncalibrated' || reason === 'invalid_settings' || reason === 'no_signal' || reason === 'awaiting_samples'
      ? { status: 'unavailable', reason }
      : null;
  }
  const { weighting, level_db, end_frame } = value;
  if (value.status !== 'measured' || (weighting !== 'A' && weighting !== 'C' && weighting !== 'Z') || !finite(level_db)
    || !isUint64(end_frame) || end_frame === '0') return null;
  return { status: 'measured', weighting, levelDb: level_db };
}

function parseLoudness(raw: unknown, channelLimit = 2): ReadonlyMap<number, LiveLoudness> {
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > channelLimit) return noLoudness;
  const readings = new Map<number, LiveLoudness>();
  const seen = new Set<number>();
  for (const item of raw) {
    const entry = dictionary(item);
    if (!entry) continue;
    const source = entry.source_channel;
    if (!finite(source) || !Number.isSafeInteger(source) || source < 0) continue;
    if (seen.has(source)) { readings.delete(source); continue; }
    seen.add(source);
    const reading = parseLiveLoudness(entry);
    if (reading) readings.set(source, reading);
  }
  return readings.size ? readings : noLoudness;
}

export function parseLiveLoudness(raw: unknown): LiveLoudness | null {
  const entry = dictionary(raw);
  if (!entry) return null;
  const { status, unit, value, end_frame, reason } = entry;
  if (status === 'measured' && (unit === 'sone' || unit === 'phon') && finite(value) && value >= 0
    && isUint64(end_frame) && end_frame !== '0') return { status, unit, value };
  if (status === 'unavailable' && (reason === 'uncalibrated' || reason === 'invalid_settings' || reason === 'awaiting_samples'
    || reason === 'stale' || reason === 'calculation_failed')) return { status, reason };
  return null;
}

function parseSnapshot(raw: unknown, channelLimit: number, develop = false): PreviewSnapshot | null {
  const data = dictionary(raw);
  if (!data || !finite(data.sample_rate) || !Number.isSafeInteger(data.sample_rate) || data.sample_rate <= 0
    || !Array.isArray(data.channels) || data.channels.length < 1 || data.channels.length > channelLimit) return null;
  const stftLimits = develop ? { frequencies: 72, times: 512 } : { frequencies: 72, times: 64 };
  const channels: PreviewChannel[] = [];
  for (const item of data.channels) {
    const channel = dictionary(item);
    if (!channel || !finite(channel.source_channel) || !Number.isSafeInteger(channel.source_channel) || channel.source_channel < 0
      || channels.some(current => current.source === channel.source_channel)) return null;
    const waveform = parseWaveform(channel.waveform, 160);
    const stft = parseStft(channel.stft, '相对 dB', stftLimits);
    const emptyWaveform = Array.isArray(channel.waveform) && channel.waveform.length === 0;
    if ((!waveform && !emptyWaveform) || (channel.stft !== null && !stft)) return null;
    channels.push({ source: channel.source_channel, waveform, stft, spl: parseLiveSpl(channel.spl) });
  }
  const { source_start_frame: start, end_frame: end } = data;
  if (develop && isUint64(start) && isUint64(end)) {
    const frames = BigInt(end) - BigInt(start);
    if (frames >= 0n) return { sampleRate: data.sample_rate, channels, durationSec: Number(frames) / data.sample_rate };
  }
  return { sampleRate: data.sample_rate, channels };
}

/** Called only by the dashboard mounted for one active job and configuration. */
export function useLivePreview(jobId: string, configId: string, develop = false): PreviewState {
  const [scoped, setScoped] = useState<{ jobId: string; configId: string; develop: boolean; state: PreviewState } | null>(() => {
    if (!develop) return null;
    const cached = readDevelopPreviewCache(jobId, configId);
    return cached ? { jobId, configId, develop, state: cached.state } : null;
  });

  useEffect(() => {
    let active = true;
    let ended = false;
    const cached = develop ? readDevelopPreviewCache(jobId, configId) : null;
    let after: string | null = cached?.after ?? null;
    let timer: number | undefined;
    let state = cached?.state ?? waiting;
    if (cached) {
      setScoped(prev => (prev?.jobId === jobId && prev.configId === configId && prev.develop === develop && prev.state === cached.state
        ? prev : { jobId, configId, develop, state: cached.state }));
    }
    const publish = (phase: PreviewState['phase'], snapshot: PreviewSnapshot | null, current: CurrentTrace | null,
      loudness: PreviewState['loudness']) => {
      if (phase === state.phase && snapshot === state.snapshot && current === state.current && loudness === state.loudness) return;
      const sources = snapshot && snapshot !== state.snapshot ? snapshot.channels.map(channel => channel.source) : state.sources;
      state = { phase, snapshot, sources, current, loudness };
      if (develop && phase === 'ready' && snapshot) {
        writeDevelopPreviewCache(jobId, configId, after, state);
      }
      setScoped({ jobId, configId, develop, state });
    };
    const unavailable = () => {
      after = null;
      publish('unavailable', null, null, noLoudness);
    };

    async function poll() {
      // A navigation away and back may remount the dashboard while its old
      // IPC call is still running. Its result is discarded before polling again.
      while (requestInFlight) {
        await requestInFlight.catch(() => {});
        if (!active) return;
      }
      if (!active) return;
      const request = Promise.resolve().then(() => invoke<unknown>(develop ? 'develop.live_preview' : 'test.live_preview', {
        [develop ? 'run_id' : 'job_id']: jobId, ...(after ? { after } : {}),
      }));
      requestInFlight = request;
      try {
        const reply = dictionary(await request);
        if (!active) return;
        if (!reply || reply[develop ? 'run_id' : 'job_id'] !== jobId || reply.config_id !== configId) { unavailable(); return; }
        if (reply.phase === 'ended') {
          ended = true;
          if (develop) developPreviewCache.delete(previewCacheKey(jobId, configId));
          publish('ended', null, null, noLoudness);
          return;
        }

        const hasCurrent = Object.hasOwn(reply, 'current');
        const current = parseCurrentTrace(hasCurrent ? reply.current : dictionary(reply.snapshot)?.current);
        const loudness = parseLoudness(reply.loudness, develop ? 8 : 2);
        const audioUnavailable = () => {
          after = null;
          publish('unavailable', null, current, loudness);
        };
        if (reply.phase === 'unavailable') {
          ended = !hasCurrent && !Object.hasOwn(reply, 'loudness');
          audioUnavailable();
          return;
        }
        if (reply.phase !== 'capturing') { unavailable(); return; }

        const revision = reply.revision;
        if (reply.audio_stale === true) {
          if (isUint64(revision) && revision !== '0' && (!after || BigInt(revision) > BigInt(after))) after = revision;
          publish('unavailable', null, current, loudness);
          return;
        }
        const unchangedCurrent = hasCurrent ? current : state.current;
        if (reply.snapshot === null && revision === after) {
          publish(after === null ? 'waiting' : state.phase, state.snapshot, unchangedCurrent, loudness);
          return;
        }
        if (!isUint64(revision) || revision === '0') { audioUnavailable(); return; }
        if (after && BigInt(revision) <= BigInt(after)) {
          publish(state.phase, state.snapshot, unchangedCurrent, loudness);
          return;
        }
        const snapshot = parseSnapshot(reply.snapshot, develop ? 8 : 2, develop);
        if (!snapshot) { audioUnavailable(); return; }
        after = revision;
        publish('ready', snapshot, current, loudness);
      } catch {
        if (active) unavailable();
      } finally {
        requestInFlight = null;
        if (active && !ended) timer = window.setTimeout(poll, develop ? 125 : pollInterval);
      }
    }

    void poll();
    return () => { active = false; window.clearTimeout(timer); };
  }, [jobId, configId, develop]);

  return scoped?.jobId === jobId && scoped.configId === configId && scoped.develop === develop ? scoped.state : waiting;
}
