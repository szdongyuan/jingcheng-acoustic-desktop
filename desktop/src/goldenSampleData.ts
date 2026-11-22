import { dictionary, finite, type Waveform } from './analysisData';

export type GoldenMode = 'off' | 'absolute' | 'delta';
export type GoldenPolicy = {
  fft_mode: GoldenMode; fft_overlay: boolean; octave_mode: GoldenMode; octave_overlay: boolean;
};
type GoldenBinding = {
  label: string; sourceChannel: number | null; start: bigint | null; frames: bigint | null; sampleRate: number | null;
};
export type GoldenChannel = { index: number; revision: string; binding: GoldenBinding | null; policy: GoldenPolicy };
export type GoldenStatus = { sampleRate: number | null; analysisFrames: bigint | null; channels: GoldenChannel[] };
export type GoldenSource = { token: string; fileName: string; sampleRate: number; channels: number; frames: bigint };
export type GoldenWaveform = { waveform: Waveform; decimated: boolean };

export const defaultGoldenPolicy: GoldenPolicy = { fft_mode: 'off', fft_overlay: false, octave_mode: 'off', octave_overlay: false };
export const goldenPreviewPoints = 256;

export function frameCount(value: unknown): bigint | null {
  if (typeof value === 'number' && Number.isSafeInteger(value) && value >= 0) return BigInt(value);
  if (typeof value !== 'string' || !/^\d{1,20}$/.test(value)) return null;
  const result = BigInt(value);
  return result <= 18_446_744_073_709_551_615n ? result : null;
}

export function frameTime(frames: bigint, sampleRate: number): string {
  const rate = BigInt(sampleRate);
  const milliseconds = frames * 1000n / rate;
  const remainder = frames * 1000n % rate;
  const fraction = (remainder * 1000n / rate).toString().padStart(3, '0').replace(/0+$/, '');
  return `${milliseconds}${fraction ? `.${fraction}` : ''} ms`;
}

function integer(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

function mode(value: unknown): value is GoldenMode {
  return value === 'off' || value === 'absolute' || value === 'delta';
}

export function sameGoldenPolicy(a: GoldenPolicy, b: GoldenPolicy): boolean {
  return a.fft_mode === b.fft_mode && a.fft_overlay === b.fft_overlay
    && a.octave_mode === b.octave_mode && a.octave_overlay === b.octave_overlay;
}

export function readGoldenChannel(value: unknown): GoldenChannel | null {
  const channel = dictionary(value);
  const policy = dictionary(channel?.policy);
  if (!channel || !integer(channel.channel_index) || typeof channel.revision !== 'string' || !channel.revision
    || !policy || !mode(policy.fft_mode) || !mode(policy.octave_mode)
    || typeof policy.fft_overlay !== 'boolean' || typeof policy.octave_overlay !== 'boolean') return null;
  const binding = dictionary(channel.binding);
  if (!binding && channel.binding !== null) return null;
  return {
    index: channel.channel_index, revision: channel.revision,
    policy: {
      fft_mode: policy.fft_mode, fft_overlay: policy.fft_mode !== 'delta' && policy.fft_overlay,
      octave_mode: policy.octave_mode, octave_overlay: policy.octave_mode !== 'delta' && policy.octave_overlay,
    },
    // Old incomplete bindings must remain visible and can still be cleared.
    binding: binding ? {
      label: typeof binding.label === 'string' ? binding.label : '',
      sourceChannel: integer(binding.source_channel) ? binding.source_channel : null,
      start: frameCount(binding.start_frame), frames: frameCount(binding.frames),
      sampleRate: integer(binding.sample_rate) && binding.sample_rate > 0 ? binding.sample_rate : null,
    } : null,
  };
}

export function readGoldenStatus(value: unknown, configId: string): GoldenStatus | null {
  const status = dictionary(value);
  if (!status || status.config_id !== configId || !Array.isArray(status.channels) || status.channels.length > 256) return null;
  const channels: GoldenChannel[] = [];
  for (const raw of status.channels) {
    const channel = readGoldenChannel(raw);
    if (!channel || channels.some(current => current.index === channel.index)) return null;
    channels.push(channel);
  }
  const sampleRate = integer(status.sample_rate) && status.sample_rate > 0 ? status.sample_rate : null;
  const frames = frameCount(status.analysis_frames);
  return { sampleRate, analysisFrames: frames && frames > 0n ? frames : null, channels };
}

export function readGoldenSource(value: unknown): GoldenSource | null {
  const source = dictionary(value);
  const frames = frameCount(source?.frames);
  if (!source || typeof source.token !== 'string' || !source.token || typeof source.file_name !== 'string' || !source.file_name
    || !integer(source.sample_rate) || source.sample_rate === 0 || !integer(source.channels)
    || source.channels === 0 || source.channels > 256 || frames === null || frames === 0n) return null;
  return { token: source.token, fileName: source.file_name, sampleRate: source.sample_rate, channels: source.channels, frames };
}

export function readGoldenWaveform(value: unknown, source: GoldenSource, channel: number, start: bigint, end: bigint): GoldenWaveform | null {
  const response = dictionary(value);
  if (!response || response.source_token !== source.token || response.source_channel !== channel
    || frameCount(response.start_frame) !== start || frameCount(response.end_frame) !== end
    || typeof response.decimated !== 'boolean' || !Array.isArray(response.points)
    || response.points.length === 0 || response.points.length > goldenPreviewPoints) return null;
  const time: number[] = [];
  const low: number[] = [];
  const high: number[] = [];
  let previous = start - 1n;
  for (const entry of response.points) {
    const point = dictionary(entry);
    const frame = frameCount(point?.frame);
    if (!point || frame === null || frame <= previous || frame >= end
      || !finite(point.min) || !finite(point.max) || point.min > point.max) return null;
    time.push(Number(frame - start) / source.sampleRate);
    low.push(point.min);
    high.push(point.max);
    previous = frame;
  }
  return { waveform: { time, low, high }, decimated: response.decimated };
}
