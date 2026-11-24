import type { AnalysisSample } from './AnalysisCharts';

function finiteNumbers(values: readonly AnalysisSample[]): number[] {
  const result: number[] = [];
  for (const value of values) {
    if (typeof value === 'number' && Number.isFinite(value)) result.push(value);
  }
  return result;
}

function clampRatio(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.max(0, Math.min(1, value));
}

export function stftScoreMetrics(summary: unknown): string[] {
  return typeof summary === 'number' && Number.isFinite(summary)
    ? [`STFT ${summary.toFixed(1)} 分`]
    : [];
}

function formatMetric(value: number, digits = 2): string {
  if (!Number.isFinite(value)) return '--';
  return value.toFixed(digits);
}

function formatPercent(ratio: number): string {
  if (!Number.isFinite(ratio)) return '--';
  return `${Math.round(clampRatio(ratio) * 100)}%`;
}

/**
 * Compute Qt-equivalent frequency stability summary pills (`主频均值`, `主频抖动`).
 */
export function vibrationFrequencyMetrics(
  fundamental: readonly AnalysisSample[],
  dominant: readonly AnalysisSample[],
): string[] {
  const fund = finiteNumbers(fundamental);
  const series = fund.length > 0 ? fund : finiteNumbers(dominant);
  if (series.length === 0) return [];
  const mean = series.reduce((sum, v) => sum + v, 0) / series.length;
  const variance = series.reduce((sum, v) => sum + (v - mean) ** 2, 0) / series.length;
  const jitter = series.length >= 2 ? Math.sqrt(variance) : 0;
  return [
    `主频均值 ${formatMetric(mean, 1)} Hz`,
    `主频抖动 ${formatMetric(jitter, 2)} Hz`,
  ];
}

/**
 * Compute Qt-equivalent vibration pulse summary pills (`脉冲强度`, `冲击密度`, `峰值包络`).
 */
export function vibrationPulseMetrics(
  rmsSeries: readonly AnalysisSample[],
  peakSeries: readonly AnalysisSample[],
  overallRms?: number | null,
  overallPeak?: number | null,
  overallCrest?: number | null,
): string[] {
  const rmsVals = finiteNumbers(rmsSeries);
  const peakVals = finiteNumbers(peakSeries);
  if (rmsVals.length === 0 && peakVals.length === 0 && overallPeak == null && overallRms == null) {
    return [];
  }
  const rms = typeof overallRms === 'number' && Number.isFinite(overallRms) ? overallRms : 0;
  const peak = typeof overallPeak === 'number' && Number.isFinite(overallPeak) ? overallPeak : 0;
  const crest = typeof overallCrest === 'number' && Number.isFinite(overallCrest) ? overallCrest : 0;

  const rollingRms = rmsVals.length > 0
    ? rmsVals.reduce((sum, v) => sum + Math.abs(v), 0) / rmsVals.length
    : Math.abs(rms);
  const peakEnvelope = peakVals.length > 0
    ? peakVals.reduce((max, v) => Math.max(max, Math.abs(v)), 0)
    : Math.abs(peak);
  const envelopeRatio = peakEnvelope / Math.max(rollingRms, Math.abs(rms), 1e-9);
  const impulse = (crest > 0 || peakEnvelope > 0)
    ? clampRatio(Math.max(crest - 1.0, envelopeRatio - 1.0) / 5.0)
    : 0;

  let impactDensity = 0;
  if (peakSeries.length > 0 && peakSeries.length === rmsSeries.length) {
    let validPairs = 0;
    let standout = 0;
    for (let i = 0; i < peakSeries.length; i += 1) {
      const p = peakSeries[i];
      const r = rmsSeries[i];
      if (typeof p === 'number' && Number.isFinite(p) && typeof r === 'number' && Number.isFinite(r)) {
        validPairs += 1;
        if (Math.abs(p) >= Math.max(Math.abs(r) * 1.8, Math.abs(rms) * 1.4)) standout += 1;
      }
    }
    if (validPairs > 0) impactDensity = clampRatio(standout / validPairs);
  }
  return [
    `脉冲强度 ${formatPercent(impulse)}`,
    `冲击密度 ${formatPercent(impactDensity)}`,
    `峰值包络 ${formatMetric(peakEnvelope, 2)}`,
  ];
}
