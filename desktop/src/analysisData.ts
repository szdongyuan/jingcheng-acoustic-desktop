import type { AnalysisSample } from './AnalysisCharts';

export type Waveform = { time: number[]; low: number[]; high: number[] };
export type ColorScaleDb = readonly [min: number, max: number];
export type TimeFrequency = { times: number[]; frequencies: number[]; levels: AnalysisSample[][]; unit: string; colorScaleDb?: ColorScaleDb };

export function dictionary(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : null;
}

export function finite(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

export function axis(value: unknown, limit = Infinity): number[] | null {
  return Array.isArray(value) && value.length > 0 && value.length <= limit && value.every(finite) ? value : null;
}

export function samples(value: unknown, expectedCount: number): AnalysisSample[] | null {
  return Array.isArray(value) && value.length === expectedCount && value.every(point => point === null || finite(point)) ? value : null;
}

export function parseWaveform(raw: unknown, limit = Infinity): Waveform | null {
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > limit) return null;
  const time: number[] = [];
  const low: number[] = [];
  const high: number[] = [];
  for (const item of raw) {
    const point = dictionary(item);
    if (!point || !finite(point.time_sec) || !finite(point.min) || !finite(point.max) || point.min > point.max) return null;
    time.push(point.time_sec);
    low.push(point.min);
    high.push(point.max);
  }
  return { time, low, high };
}

export function parseStft(raw: unknown, unit = 'dB', limits?: { times: number; frequencies: number }): TimeFrequency | null {
  const data = dictionary(raw);
  if (!data) return null;
  const times = axis(data.times_sec, limits?.times);
  const frequencies = axis(data.frequencies_hz, limits?.frequencies);
  if (!times || !frequencies || !Array.isArray(data.levels_db) || data.levels_db.length !== frequencies.length) return null;
  const levels = data.levels_db.map(row => samples(row, times.length));
  const scale = data.color_scale_db;
  const colorScaleDb = Array.isArray(scale) && scale.length === 2 && finite(scale[0]) && finite(scale[1])
    && scale[0] >= -300 && scale[1] <= 300 && scale[0] < scale[1] ? [scale[0], scale[1]] as const : undefined;
  return levels.every(row => row !== null) && levels.some(row => row.some(point => point !== null))
    ? { times, frequencies, levels, unit, colorScaleDb }
    : null;
}
