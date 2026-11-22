import { dictionary, finite } from './analysisData';

export type CurrentPoint = { time: number; value: number | null };
export type CurrentTrace = {
  phase: 'waiting' | 'sampling' | 'finished' | 'unavailable';
  unit: 'A' | 'mA' | null;
  detail: string | null;
  points: CurrentPoint[];
};

export function currentAxisLabel(unit: CurrentTrace['unit']) {
  return unit ? `电流 (${unit})` : '电流';
}

export function parseCurrentTrace(raw: unknown): CurrentTrace | null {
  const value = dictionary(raw);
  if (!value) return null;
  const { phase, unit, detail } = value;
  if ((phase !== 'waiting' && phase !== 'sampling' && phase !== 'finished' && phase !== 'unavailable')
    || (unit !== null && unit !== 'A' && unit !== 'mA') || (detail !== null && typeof detail !== 'string')
    || value.time_quality !== 'estimated' || !Array.isArray(value.points) || value.points.length > 512) return null;
  const points: CurrentPoint[] = [];
  for (const entry of value.points) {
    const point = dictionary(entry);
    if (!point || !finite(point.time_sec) || point.time_sec < (points.at(-1)?.time ?? -Infinity)
      || !(point.value === null || finite(point.value))) return null;
    points.push({ time: point.time_sec, value: point.value });
  }
  return { phase, unit, detail, points };
}
