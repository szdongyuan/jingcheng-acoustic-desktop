import type { ComponentProps } from 'react';
import type { AnalysisBarsProps, AnalysisHeatmap, AnalysisLines } from './AnalysisCharts';
import { axis, dictionary, finite, parseStft, samples } from './analysisData';
import { parseSteadyHighlight, parseSteadySegment, type ChannelSteadySegmentAnalysis } from './analysisResult';
import { importedPrimaryAcousticChannel, readFrozenVibrationChannels, readImportedChannelMapping, resolveDefaultPlaybackChannel,
  verifiedChannelIds, type DevelopPlaybackTarget } from './developPlayback';
import {
  dashboardPanelTitles, parseDashboardLayout, parseDevelopDashboardLayout, resolveDashboardLane,
  type DashboardLayout, type DashboardPanel, type DashboardPhysicalChannel,
} from './dashboardLayout';
import { vibrationFrequencyMetrics, vibrationPulseMetrics } from './vibrationMetrics';

export type HistoricalDashboardSelection = {
  runId: string;
  configId: string;
  causalRevision: string;
  manualRevision: string | null;
  successfulAttemptId: string | null;
};

type SavedState = 'saved' | 'not_saved' | 'unavailable';
type Verdict = 'PASS' | 'FAIL' | null;
type AcousticPlotOptions = Pick<ComponentProps<typeof AnalysisLines>, 'steadyHighlight' | 'hoverUnit' | 'hoverEndInclusive' | 'lowerLimit' | 'upperLimit'>;
type LineProps = Pick<ComponentProps<typeof AnalysisLines>, 'label' | 'x' | 'series' | 'xUnit' | 'yUnit' | 'logFrequency' | 'viewportKey'> & AcousticPlotOptions;
type HeatmapProps = Pick<ComponentProps<typeof AnalysisHeatmap>, 'label' | 'times' | 'frequencies' | 'levels' | 'quantized' | 'levelUnit' | 'colorScaleDb' | 'current' | 'viewportKey' | 'timeRangeSec'>;

export type ChartMetricPill = { text: string; tone?: 'ok' | 'ng' | 'hd'; title?: string };

export type HistoricalDashboardPlot =
  | { kind: 'lines'; props: LineProps }
  | { kind: 'bars'; props: AnalysisBarsProps }
  | { kind: 'heatmap'; props: HeatmapProps };
export type SavedPlot = HistoricalDashboardPlot;
export type HistoricalDashboardPanel = {
  panel: DashboardPanel;
  title: string;
  channel: number | null;
  chartChannel: number | null;
  channelLabel: string | null;
  plot: HistoricalDashboardPlot | null;
  metricPills?: Array<string | ChartMetricPill>;
  current?: HeatmapProps['current'];
  timeRangeSec?: HeatmapProps['timeRangeSec'];
};
export type DevelopHistoricalDashboard = HistoricalDashboardSelection & {
  configName: string | null;
  workorder: { sn: string | null; model: string | null };
  layout: DashboardLayout | null;
  panels: HistoricalDashboardPanel[];
  summary: Record<string, unknown> | null;
  steadySegment?: ChannelSteadySegmentAnalysis;
  steadySegmentChannelLabel: string | null;
  steadySegmentFailures: { channelLabel: string; reason: string | null }[];
  analysisWindow: readonly [number, number] | null;
  currentJudgment: Verdict;
  originalJudgment: Verdict;
  faultType: string | null;
  resultState: SavedState;
  chartsState: SavedState;
  resultMessage: string | null;
  chartsMessage: string | null;
  playback: DevelopPlaybackTarget | null;
};

function text(value: unknown, maxLength = 4096): string | null {
  return typeof value === 'string' && value.length <= maxLength && !value.includes('\0') ? value.trim() || null : null;
}

function savedChannelLabel(raw: unknown, maxLength?: number): string | null {
  const label = text(raw, maxLength);
  return label === '--' ? null : label;
}

export function readSavedSummaryRows(raw: unknown) {
  if (!Array.isArray(raw)) return [];
  return raw.flatMap(value => {
    const row = dictionary(value);
    const key = text(row?.item_key);
    if (!row || !key) return [];
    return [{ key, label: text(row.label), channelLabel: savedChannelLabel(row.channel_label),
      status: text(row.status), detail: text(row.detail), unconstrained: row.constrained === false,
      measurement: text(row.actual_display) ?? (finite(row.actual_value) ? String(row.actual_value) : '--') }];
  });
}

function readSavedSteadySegmentFailures(summary: DevelopHistoricalDashboard['summary']) {
  const raw = summary?.steady_segment_failures;
  const candidates = raw == null ? readSavedSummaryRows(summary?.rows)
    .filter(row => row.key === 'steady_segment' && /^(NG|FAIL)$/i.test(row.status ?? ''))
    .map(row => ({ channel_label: row.channelLabel, reason: row.detail }))
    : Array.isArray(raw) ? raw : [];
  const reasons = new Map<string, string | null>();
  for (const candidate of candidates) {
    const item = dictionary(candidate);
    const channelLabel = savedChannelLabel(item?.channel_label, 128);
    if (!channelLabel || reasons.has(channelLabel)) continue;
    reasons.set(channelLabel, text(item?.reason));
    if (reasons.size === 16) break;
  }
  return Array.from(reasons, ([channelLabel, reason]) => ({ channelLabel, reason }));
}

function isSavedState(value: unknown): value is SavedState {
  return value === 'saved' || value === 'not_saved' || value === 'unavailable';
}

function isVerdict(value: unknown): value is Verdict {
  return value === 'PASS' || value === 'FAIL' || value === null;
}

function playbackTarget(
  data: Record<string, unknown>, runId: string, frozen: Record<string, unknown>,
): DevelopPlaybackTarget | null {
  const audio = dictionary(data.audio);
  if (!['SUCCEEDED', 'NO_RESULT', 'FAILED', 'CANCELED', 'INTERRUPTED'].includes(String(data.state)) || !audio
    || (audio.container_format !== 'WAV_PCM' && audio.container_format !== 'WAV_IEEE_FLOAT')
    || typeof audio.audio_id !== 'string' || !audio.audio_id || audio.audio_id.length > 128
    || !finite(audio.channel_count) || !Number.isSafeInteger(audio.channel_count) || audio.channel_count <= 0) return null;
  const channels = audio.channel_count;
  const ingressKind = data.ingress_kind;
  const vibrationChannel = frozen.vibration_view_channel_index;
  const vibrationChannels = frozen.vibration_channel_indices;
  const channelIds = verifiedChannelIds(ingressKind, frozen.selected_channels, channels);
  const defaultHint = data.default_playback_channel ?? (ingressKind === 'IMPORTED'
    ? importedPrimaryAcousticChannel(data.frozen_channel_mapping, frozen.selected_channels, vibrationChannel, channels, vibrationChannels)
      ?? (vibrationChannels != null ? null : undefined)
    : undefined);
  const defaultChannelId = resolveDefaultPlaybackChannel(ingressKind, channels, channelIds, vibrationChannel, defaultHint, vibrationChannels);
  return { runId, audioId: audio.audio_id, channels, channelIds, defaultChannelId };
}

function selectedChannels(config: Record<string, unknown>): number[] {
  const value = config.selected_channels;
  if (!Array.isArray(value) || value.length > 1024) return [];
  if (value.some(channel => !Number.isSafeInteger(channel) || channel < 0) || new Set(value).size !== value.length) return [];
  return value as number[];
}

function timeWindow(value: unknown): readonly [number, number] | null {
  if (!Array.isArray(value) || value.length !== 2) return null;
  const [start, end] = value;
  return finite(start) && finite(end) && start >= 0 && end > start ? [start, end] : null;
}

function orderedAxis(value: unknown, strict = false): number[] | null {
  const values = axis(value);
  return values?.every((point, index) => point >= 0
    && (index === 0 || (strict ? point > values[index - 1] : point >= values[index - 1]))) ? values : null;
}

type Trace = { label: string; data: unknown };

function lineSeries(x: readonly number[], traces: readonly Trace[]): LineProps['series'] {
  return traces.flatMap(({ label, data }) => {
    const values = samples(data, x.length);
    return values?.some(point => point !== null) ? [{ label, values }] : [];
  });
}

function timePlot(
  title: string, times: unknown, traces: readonly Trace[], yUnit: string, options?: AcousticPlotOptions,
): HistoricalDashboardPlot | null {
  const x = orderedAxis(times);
  if (!x) return null;
  const series = lineSeries(x, traces);
  return series.length ? { kind: 'lines', props: { label: title, x, series, xUnit: '时间 (s)', yUnit, ...options } } : null;
}

type LegacyBandGroup = { frequency: number; first: number; last: number; conservative: number };
type LegacyNormalizedTable = { kind: 'lower' | 'upper'; points: LegacyBandGroup[] };

function parseLegacyLimitTables(raw: unknown): LegacyNormalizedTable[] | null {
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > 32) return null;
  const firstRow = dictionary(raw[0]);
  if (!firstRow) return null;
  const isLegacyPair = (row: Record<string, unknown> | null) => Boolean(
    row && 'freq' in row && 'lower' in row && 'upper' in row && !('kind' in row) && !('points' in row),
  );
  const rawTables: { kind: 'lower' | 'upper'; points: { frequency: number; limit: number }[] }[] = [];
  if (isLegacyPair(firstRow)) {
    const lowerPts: { frequency: number; limit: number }[] = [];
    const upperPts: { frequency: number; limit: number }[] = [];
    for (const item of raw) {
      const row = dictionary(item);
      if (!isLegacyPair(row) || !finite(row!.freq) || row!.freq <= 0 || !finite(row!.lower) || !finite(row!.upper)) return null;
      lowerPts.push({ frequency: row!.freq, limit: row!.lower });
      upperPts.push({ frequency: row!.freq, limit: row!.upper });
    }
    rawTables.push({ kind: 'lower', points: lowerPts }, { kind: 'upper', points: upperPts });
  } else {
    for (const item of raw) {
      const row = dictionary(item);
      if (!row || (row.kind !== 'lower' && row.kind !== 'upper') || !Array.isArray(row.points)) return null;
      if (row.points.length === 0) continue;
      const pts: { frequency: number; limit: number }[] = [];
      for (const ptItem of row.points) {
        const pt = dictionary(ptItem);
        if (!pt || !finite(pt.freq) || pt.freq <= 0 || !finite(pt.limit)) return null;
        pts.push({ frequency: pt.freq, limit: pt.limit });
      }
      rawTables.push({ kind: row.kind, points: pts });
    }
  }
  const normalized: LegacyNormalizedTable[] = [];
  for (const table of rawTables) {
    const sorted = table.points.map((pt, idx) => ({ ...pt, idx })).sort((a, b) => a.frequency - b.frequency || a.idx - b.idx);
    const groups: LegacyBandGroup[] = [];
    for (const pt of sorted) {
      const prev = groups.at(-1);
      if (prev && prev.frequency === pt.frequency) {
        prev.last = pt.limit;
        prev.conservative = table.kind === 'lower' ? Math.max(prev.conservative, pt.limit) : Math.min(prev.conservative, pt.limit);
      } else {
        groups.push({ frequency: pt.frequency, first: pt.limit, last: pt.limit, conservative: pt.limit });
      }
    }
    if (groups.length < 2) return null;
    normalized.push({ kind: table.kind, points: groups });
  }
  return normalized.length ? normalized : null;
}

function interpolateLegacyTable(table: LegacyNormalizedTable, frequency: number): number | null {
  const { points } = table;
  let lo = 0;
  let hi = points.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (points[mid].frequency < frequency) lo = mid + 1;
    else hi = mid;
  }
  if (lo < points.length && points[lo].frequency === frequency) return points[lo].conservative;
  if (lo === 0 || lo === points.length) return null;
  const left = points[lo - 1];
  const right = points[lo];
  const ratio = (frequency - left.frequency) / (right.frequency - left.frequency);
  const value = left.last + ratio * (right.first - left.last);
  return Number.isFinite(ratio) && Number.isFinite(value) ? value : null;
}

function findConfigChannelSettings(config: Record<string, unknown>, channel: number | null): Record<string, unknown> | null {
  if (channel === null || !Array.isArray(config.channels)) return null;
  return config.channels.map(dictionary).find(settings => settings?.channel_index === channel) ?? null;
}

function resolveSpectrumLimitBounds(
  chart: Record<string, unknown>, axis: readonly number[], metric: 'fft' | 'octave',
  channelSettings: Record<string, unknown> | null,
): { lower?: (number | null)[]; upper?: (number | null)[] } {
  const hasAuthoritative = Object.hasOwn(chart, 'lower_limits_db') || Object.hasOwn(chart, 'upper_limits_db');
  if (hasAuthoritative) {
    const lower = samples(chart.lower_limits_db, axis.length);
    const upper = samples(chart.upper_limits_db, axis.length);
    return {
      lower: lower?.some(v => v !== null) ? lower : undefined,
      upper: upper?.some(v => v !== null) ? upper : undefined,
    };
  }
  if (!channelSettings) return {};
  const prefix = metric === 'octave' ? 'oct' : 'fft';
  const tables = parseLegacyLimitTables(channelSettings[`${prefix}_band_limits`]);
  if (!tables) return {};
  const chartMode = chart.golden_mode === 'absolute' || chart.golden_mode === 'delta' ? chart.golden_mode : 'off';
  const rawCfgMode = text(channelSettings[`${prefix}_golden_mode`])?.toLowerCase();
  const cfgMode = rawCfgMode === 'absolute' || rawCfgMode === 'delta' ? rawCfgMode : 'off';
  if (cfgMode === 'delta' && chartMode !== 'delta') return {};
  const isAbsolute = chartMode === 'absolute' || cfgMode === 'absolute';
  const goldenOverlay = isAbsolute ? samples(chart.golden_overlay_levels_db, axis.length) : null;
  if (isAbsolute && (!goldenOverlay || !goldenOverlay.some(v => v !== null))) {
    return {};
  }
  const lower: (number | null)[] = [];
  const upper: (number | null)[] = [];
  for (let i = 0; i < axis.length; i++) {
    let low: number | null = null;
    let high: number | null = null;
    for (const table of tables) {
      const bound = interpolateLegacyTable(table, axis[i]);
      if (bound === null) continue;
      if (table.kind === 'lower') low = low === null ? bound : Math.max(low, bound);
      else high = high === null ? bound : Math.min(high, bound);
    }
    if (low !== null && high !== null && low >= high) return {};
    if (isAbsolute && goldenOverlay) {
      const ref = goldenOverlay[i];
      low = low !== null && ref !== null ? low + ref : null;
      high = high !== null && ref !== null ? high + ref : null;
      if ((low !== null && !Number.isFinite(low)) || (high !== null && !Number.isFinite(high))
        || (low !== null && high !== null && low >= high)) return {};
    }
    lower.push(low);
    upper.push(high);
  }
  return {
    lower: lower.some(v => v !== null) ? lower : undefined,
    upper: upper.some(v => v !== null) ? upper : undefined,
  };
}

function resolveSegmentBadgeValue(
  chart: Record<string, unknown>, soundPressure: boolean, unit: string, segmentIndex: 3 | 4,
  lane: string | null, summary: DevelopHistoricalDashboard['summary'], steady: DevelopHistoricalDashboard['steadySegment'],
  steadyChannelLabel: string | null,
): string | undefined {
  const chartField = soundPressure ? `segment${segmentIndex}_leq_db` : `segment${segmentIndex}_average`;
  const direct = chart[chartField];
  if (finite(direct)) {
    return soundPressure ? `${direct.toFixed(1)} dB` : `${direct.toFixed(2)} ${unit}`;
  }
  if (lane && steadyChannelLabel === lane && steady?.status === 'ok') {
    const seg = segmentIndex === 3 ? steady.segment3 : steady.segment4;
    const segVal = soundPressure ? seg?.spl_leq_db : seg?.loudness_average;
    if (finite(segVal)) {
      return soundPressure ? `${segVal.toFixed(1)} dB` : `${segVal.toFixed(2)} ${unit}`;
    }
  }
  if (lane && Array.isArray(summary?.rows)) {
    const rowKey = `${soundPressure ? 'spl_average' : 'loudness_average'}_segment${segmentIndex}`;
    const row = summary.rows.map(dictionary).find(item => item?.item_key === rowKey && savedChannelLabel(item.channel_label) === lane);
    if (finite(row?.actual_value)) {
      return soundPressure ? `${row.actual_value.toFixed(1)} dB` : `${row.actual_value.toFixed(2)} ${unit}`;
    }
  }
  return undefined;
}

function acousticPlot(
  title: string, raw: unknown, metric: 'spl' | 'loudness',
  lane: string | null, summary: DevelopHistoricalDashboard['summary'],
  steady: DevelopHistoricalDashboard['steadySegment'], steadyChannelLabel: string | null,
): HistoricalDashboardPlot | null {
  const chart = dictionary(raw);
  if (!chart) return null;
  const soundPressure = metric === 'spl';
  const unit = soundPressure ? 'dB SPL' : chart.unit === 'sone' || chart.unit === 'phon' ? chart.unit : null;
  if (unit === null) return null;
  const parsedHighlight = parseSteadyHighlight(chart.steady_segment);
  if (parsedHighlight === null) return null;
  const steadyHighlight = parsedHighlight && parsedHighlight.status === 'ok'
    ? {
      ...parsedHighlight,
      segments: parsedHighlight.segments.map(band => {
        const value_label = band.value_label ?? resolveSegmentBadgeValue(
          chart, soundPressure, unit, band.segment_index, lane, summary, steady, steadyChannelLabel,
        );
        return value_label ? { ...band, value_label } : band;
      }),
    }
    : parsedHighlight;
  const lower = chart[soundPressure ? 'lower_limit_db' : 'lower_limit'];
  const upper = chart[soundPressure ? 'upper_limit_db' : 'upper_limit'];
  return timePlot(title, chart.times_sec, [{ label: soundPressure ? '声压级' : '响度', data: chart[soundPressure ? 'values_db' : 'values'] }],
    soundPressure ? 'dB SPL' : `响度 (${unit})`, {
      steadyHighlight, hoverUnit: unit, hoverEndInclusive: soundPressure,
      lowerLimit: steadyHighlight && finite(lower) ? lower : undefined,
      upperLimit: steadyHighlight && finite(upper) ? upper : undefined,
    });
}

function frequencyPlot(
  title: string, raw: unknown, axisField: 'frequencies_hz' | 'center_freqs_hz',
  kind: 'lines' | 'bars', channelSettings: Record<string, unknown> | null,
): HistoricalDashboardPlot | null {
  const chart = dictionary(raw);
  const axis = orderedAxis(chart?.[axisField], true);
  if (!chart || !axis) return null;
  const logFrequency = kind === 'bars' || chart.x_axis_scale === 'log';
  const difference = chart.golden_mode === 'delta';
  const bounds = resolveSpectrumLimitBounds(chart, axis, kind === 'bars' ? 'octave' : 'fft', channelSettings);
  const traces: Trace[] = [{ label: difference ? '与黄金样本的差值' : '测量', data: chart.levels_db }];
  if (!difference) traces.push({ label: '黄金样本', data: chart.golden_overlay_levels_db });
  if (bounds.lower) traces.push({ label: '下限', data: bounds.lower });
  if (bounds.upper) traces.push({ label: '上限', data: bounds.upper });
  const bins = logFrequency ? axis.flatMap((frequency, index) => frequency > 0 ? [index] : []) : null;
  const x = bins ? bins.map(index => axis[index]) : axis;
  if (!x.length) return null;
  const series = lineSeries(axis, traces).flatMap(trace => {
    const values = bins ? bins.map(index => trace.values[index]) : trace.values;
    return values.some(point => point !== null) ? [{ label: trace.label, values }] : [];
  });
  if (!series.length) return null;
  const weighting = chart.weighting;
  const yUnit = difference ? 'dB 差值'
    : weighting === 'A' || weighting === 'C' || weighting === 'Z' ? 'dB（' + weighting + ' 计权）' : 'dB';
  if (kind === 'bars') {
    return { kind: 'bars', props: { label: title, x, series, xUnit: '频率 (Hz，1/3 倍频程)', yUnit } };
  }
  return { kind: 'lines', props: {
    label: title, x, series, xUnit: logFrequency ? '频率 (Hz，对数)' : '频率 (Hz)', yUnit, logFrequency,
  } };
}

function currentTrace(raw: unknown): HeatmapProps['current'] | undefined {
  const chart = dictionary(raw);
  const times = orderedAxis(chart?.times_sec);
  const values = times && samples(chart?.values_a, times.length);
  if (!chart || !times || !values?.some(value => value !== null)) return undefined;
  const unit = chart.unit === 'A' || chart.unit === 'mA' ? chart.unit : null;
  return { unit, points: times.map((time, index) => ({ time, value: values[index] })) };
}

function stftPlot(title: string, raw: unknown, { current, timeRangeSec }: Pick<HeatmapProps, 'current' | 'timeRangeSec'>): HistoricalDashboardPlot | null {
  const chart = dictionary(raw);
  const spec = chart && parseStft({
    times_sec: chart.times_sec,
    frequencies_hz: chart.frequencies_hz,
    levels_db: chart.magnitude_db,
    color_scale_db: chart.stft_color_scale_enabled === true
      ? [chart.stft_color_scale_min_db, chart.stft_color_scale_max_db] : undefined,
  });
  if (spec && orderedAxis(spec.times, true) && orderedAxis(spec.frequencies, true)) {
    return { kind: 'heatmap', props: {
      label: title, times: spec.times, frequencies: spec.frequencies, levels: spec.levels,
      levelUnit: spec.unit, colorScaleDb: spec.colorScaleDb, current, timeRangeSec,
    } };
  }
  if (!current) return null;
  return timePlot('电流趋势', current.points.map(point => point.time),
    [{ label: '电流', data: current.points.map(point => point.value) }],
    current.unit ? '电流 (' + current.unit + ')' : '电流');
}

function plotFor(
  panel: DashboardPanel, title: string, charts: Record<string, unknown> | null,
  stftOptions: Pick<HeatmapProps, 'current' | 'timeRangeSec'>,
  context: {
    channelSettings: Record<string, unknown> | null;
    lane: string | null;
    summary: DevelopHistoricalDashboard['summary'];
    steadySegment: DevelopHistoricalDashboard['steadySegment'];
    steadySegmentChannelLabel: string | null;
  },
): HistoricalDashboardPlot | null {
  if (!charts) return null;
  switch (panel.type) {
    case 'result_summary': return null;
    case 'stft':
    case 'vibration_stft':
      return stftPlot(title, charts.stft, stftOptions);
    case 'spectrum':
    case 'vibration_spectrum':
      return frequencyPlot(title, charts.fft, 'frequencies_hz', 'lines', context.channelSettings);
    case 'octave':
    case 'vibration_octave':
      return frequencyPlot(title, charts.octave, 'center_freqs_hz', 'bars', context.channelSettings);
    case 'spl':
    case 'loudness':
      return acousticPlot(
        title, charts[panel.type], panel.type,
        context.lane, context.summary, context.steadySegment, context.steadySegmentChannelLabel,
      );
    case 'vibration_frequency_stability': {
      const vibration = dictionary(charts.vibration);
      if (!vibration) return null;
      const x = orderedAxis(vibration.frequency_times_sec);
      const fundamental = x && samples(vibration.fundamental_frequency_values_hz, x.length);
      const hasFundamental = fundamental?.some(value => value !== null);
      return timePlot(title, vibration.frequency_times_sec, [
        { label: hasFundamental ? '基频' : '主频',
          data: hasFundamental ? fundamental : vibration.dominant_frequency_values_hz },
        { label: '谱质心', data: vibration.spectral_centroid_values_hz },
      ], '频率 (Hz)');
    }
    case 'vibration_pulse': {
      const vibration = dictionary(charts.vibration);
      return vibration ? timePlot(title, vibration.times_sec, [
        { label: '均方根值', data: vibration.rms_values }, { label: '峰值', data: vibration.peak_values },
      ], '振动幅值') : null;
    }
  }
}

function acousticMetricPills(
  metric: 'spl' | 'loudness', chart: Record<string, unknown> | null, lane: string,
  summary: DevelopHistoricalDashboard['summary'], steady: DevelopHistoricalDashboard['steadySegment'],
  failures: DevelopHistoricalDashboard['steadySegmentFailures'],
): ChartMetricPill[] {
  const laneSteady = savedChannelLabel(summary?.steady_segment_channel_label) === lane ? steady : undefined;
  const failure = failures.find(item => item.channelLabel === lane);
  const nested = chart?.steady_status === undefined ? dictionary(chart?.steady_segment) : null;
  const nestedMode = nested?.aggregation_mode;
  const legacyScope = nestedMode === 'max_of_segments' || nestedMode === 'combined_average' || nestedMode === 'separate_segments' ? nested : null;
  const chartScope = legacyScope ?? chart;
  const chartStatus = chart?.steady_status ?? legacyScope?.status;
  const authoritative = chartStatus === 'ok' || chartStatus === 'failed' || chartStatus === 'disabled';
  const status = authoritative ? chartStatus : failure ? 'failed' : laneSteady?.status;
  if (status === 'failed') return [{ text: '4段分段失败 · NG', tone: 'ng',
    title: (authoritative ? text(chartScope?.failure_reason) : failure?.reason ?? laneSteady?.failure_reason) ?? undefined }];

  const mode = authoritative ? chartScope?.aggregation_mode : laneSteady?.aggregation_mode;
  const separate = status === 'ok' && mode === 'separate_segments';
  const pills: ChartMetricPill[] = [];
  if (status === 'ok') pills.push({ text: separate ? '第3/4段分判' : mode === 'combined_average' ? '第3/4段合并' : '第3/4段平稳', tone: 'ok' });
  else if (status === 'disabled') pills.push({ text: '全窗口' });

  const spl = metric === 'spl';
  const digits = spl ? 1 : 2;
  const averageKey = `${metric}_average`;
  const rowKeys = separate ? [`${averageKey}_segment3`, `${averageKey}_segment4`] : [averageKey];
  const laneRows = Array.isArray(summary?.rows) ? summary.rows.map(dictionary)
    .filter(row => savedChannelLabel(row?.channel_label) === lane) : [];
  const rows = rowKeys.map(key => laneRows.find(row => row?.item_key === key));
  const readings = rows.map(row => /^([+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)(?:\s+(dB(?: SPL)?|sone|phon))?$/.exec(text(row?.actual_display) ?? ''));
  const loudnessUnit = chart?.unit ?? laneSteady?.segment3?.loudness_unit ?? readings.find(reading => reading?.[2])?.[2];
  if (!spl && loudnessUnit !== 'sone' && loudnessUnit !== 'phon') return pills;
  const unit = spl ? 'dB' : loudnessUnit;
  if (separate) {
    const fields = spl ? ['segment3_leq_db', 'segment4_leq_db'] : ['segment3_average', 'segment4_average'];
    const savedSegment = [laneSteady?.segment3, laneSteady?.segment4];
    const values = fields.map((field, index) => {
      if (chart && Object.hasOwn(chart, field)) return chart[field];
      const segmentValue = savedSegment[index]?.[spl ? 'spl_leq_db' : 'loudness_average'];
      const reading = readings[index];
      const value = rows[index]?.actual_value;
      if (reading?.[2] && reading[2] !== unit && !(spl && reading[2] === 'dB SPL')) return segmentValue;
      return segmentValue ?? (finite(value) ? value : reading ? Number(reading[1]) : null);
    });
    if (values.some(finite)) {
      const [first, second] = values.map(value => finite(value) ? value.toFixed(digits) : '--');
      pills.push({ text: `3段 ${first} / 4段 ${second} ${unit}` });
    }
  } else {
    const field = spl ? 'leq_db' : 'average';
    let avgValue: unknown = null;
    if (chart && Object.hasOwn(chart, field)) {
      avgValue = chart[field];
    } else {
      const reading = readings[0];
      const value = rows[0]?.actual_value;
      if (!reading?.[2] || reading[2] === unit || (spl && reading[2] === 'dB SPL')) {
        avgValue = finite(value) ? value : reading ? Number(reading[1]) : null;
      }
    }
    if (finite(avgValue)) {
      pills.push({ text: `平均 ${avgValue.toFixed(digits)} ${unit}` });
    }
  }
  return pills;
}

function panelMetricPills(panel: DashboardPanel, charts: Record<string, unknown> | null): string[] {
  if (!charts) return [];
  const vibration = dictionary(charts.vibration);
  if (!vibration) return [];
  if (panel.type === 'vibration_frequency_stability') {
    const x = orderedAxis(vibration.frequency_times_sec);
    if (!x) return [];
    const fundamental = samples(vibration.fundamental_frequency_values_hz, x.length) ?? [];
    const dominant = samples(vibration.dominant_frequency_values_hz, x.length) ?? [];
    return vibrationFrequencyMetrics(fundamental, dominant);
  }
  if (panel.type === 'vibration_pulse') {
    const x = orderedAxis(vibration.times_sec);
    if (!x) return [];
    const rms = samples(vibration.rms_values, x.length) ?? [];
    const peak = samples(vibration.peak_values, x.length) ?? [];
    return vibrationPulseMetrics(
      rms,
      peak,
      finite(vibration.overall_rms) ? vibration.overall_rms : null,
      finite(vibration.overall_peak) ? vibration.overall_peak : null,
      finite(vibration.overall_crest_factor) ? vibration.overall_crest_factor : null,
    );
  }
  return [];
}

export function parseDevelopHistoricalDashboard(
  raw: unknown, expected: HistoricalDashboardSelection,
): DevelopHistoricalDashboard | null {
  const data = dictionary(raw);
  if (!data || data.run_id !== expected.runId || data.config_id !== expected.configId
      || data.causal_revision !== expected.causalRevision || data.manual_judgment_revision !== expected.manualRevision
      || data.latest_successful_attempt_id !== expected.successfulAttemptId || !isSavedState(data.result_state)
      || !isSavedState(data.charts_state) || !isVerdict(data.judgment) || !isVerdict(data.original_analysis_judgment)
      || (data.ingress_kind !== 'CAPTURED' && data.ingress_kind !== 'IMPORTED')) return null;
  const frozen = dictionary(data.frozen_config);
  const workorder = dictionary(data.workorder);
  const review = dictionary(data.review);
  if (!frozen || !workorder || (data.result_state === 'saved' ? !review : data.review !== null)
      || (data.result_state !== 'saved' && data.charts_state === 'saved')) return null;
  const imported = data.ingress_kind === 'IMPORTED';
  const importDetails = imported ? dictionary(dictionary(review?.review)?.import) : null;
  const rawMapping = imported ? data.frozen_channel_mapping ?? importDetails?.channel_mapping : null;
  const mappingRecord = dictionary(rawMapping);
  const channelCount = dictionary(data.audio)?.channel_count;
  const frozenOrder = selectedChannels(frozen);
  const legacyOrder = mappingRecord?.channel_order;
  const legacyImport = mappingRecord?.schema === 'audio-channel-map/v1' && Array.isArray(legacyOrder)
    && legacyOrder.length > 0 && legacyOrder.length === frozenOrder.length
    && (channelCount === undefined || legacyOrder.length === channelCount)
    && frozenOrder.every((id, slot) => id <= 65_535 && id === legacyOrder[slot]);
  const needsWavMapping = rawMapping != null && !legacyImport;
  const decodedMapping = needsWavMapping ? readImportedChannelMapping(rawMapping, typeof channelCount === 'number' ? channelCount : undefined) : null;
  const mapping = decodedMapping && [...decodedMapping.configToWav.keys()].every(target => frozenOrder.includes(target)) ? decodedMapping : null;
  const savedConfig = dictionary(review?.config_payload);
  const savedOrder = savedConfig ? selectedChannels(savedConfig) : [];
  // Older results with no mapping used the display configuration's chart IDs directly.
  const legacyDisplay = imported && rawMapping == null ? savedConfig : null;
  const displayConfig = legacyDisplay ?? frozen;
  const channels = legacyDisplay ? [...new Set([...frozenOrder.filter(channel => savedOrder.includes(channel)), ...savedOrder])] : frozenOrder;
  const primary = displayConfig.vibration_view_channel_index;
  const explicitRoles = displayConfig.vibration_channel_indices;
  const vibration = readFrozenVibrationChannels(explicitRoles, primary);
  if (!vibration || (explicitRoles != null && (vibration.some(index => !channels.includes(index))
    || (channels.length > 0 && vibration.length === channels.length)))) return null;
  const physical: DashboardPhysicalChannel[] = channels.map(source_channel => ({
    // Keep invalid legacy lane IDs visible so the chart can report its own scoped error.
    source_channel, kind: vibration.includes(source_channel) || (explicitRoles == null && source_channel === primary) ? 'vibration' : 'acoustic',
    primary_vibration: source_channel === primary,
    ...(needsWavMapping && { chart_channel: mapping?.configToWav.get(source_channel) ?? null }),
  }));
  const rawLayout = displayConfig.result_dashboard_layout ?? (legacyImport ? savedConfig?.result_dashboard_layout : null) ?? null;
  const layout = parseDevelopDashboardLayout(rawLayout, channels.length) ?? parseDashboardLayout(rawLayout, channels.length);
  const labels = dictionary(importDetails?.display_channel_labels);
  const charts = data.charts_state === 'saved' ? dictionary(review?.chart_payload) : null;
  // Python saved a display config in WAV order using physical IDs and generated IDs, and labeled those IDs.
  // Rust saves the original config but keys charts and summaries by WAV column. Never guess per panel:
  // an overlapping numeric key can contain a different lane's chart.
  const physicalByColumn = new Map(Array.from(mapping?.configToWav ?? [], ([id, column]) => [column, id] as const));
  const activeColumns = [...physicalByColumn.keys(), ...(mapping?.chartColumns ?? [])].sort((a, b) => a - b);
  const shapedOrder = savedOrder.length === activeColumns.length && activeColumns.every((column, index) => {
    const physicalId = physicalByColumn.get(column);
    return physicalId === undefined ? !frozenOrder.includes(savedOrder[index]) : savedOrder[index] === physicalId;
  });
  const chartKeys = Object.keys(charts ?? {});
  const savedIds = new Set(savedOrder.map(String));
  const wavIds = new Set(activeColumns.map(String));
  const usesLegacyKeys = !!mapping && (savedOrder.some(id => text(labels?.[String(id)]) !== null)
    || (shapedOrder && chartKeys.every(key => savedIds.has(key)) && chartKeys.some(key => !wavIds.has(key))));
  const savedLaneKey = (lane: DashboardPhysicalChannel) => usesLegacyKeys ? lane.source_channel : lane.chart_channel ?? lane.source_channel;
  const chartOnlyColumn = mapping?.chartChannel;
  const chartOnlyKey = usesLegacyKeys && chartOnlyColumn !== undefined
    ? (shapedOrder ? savedOrder[activeColumns.indexOf(chartOnlyColumn)] : undefined) : chartOnlyColumn;
  const channelSettingsConfig = usesLegacyKeys || legacyImport ? savedConfig ?? displayConfig : displayConfig;
  const analysisWindow = timeWindow(review?.analysis_window);
  const summary = dictionary(review?.summary_payload);
  const steadySegment = parseSteadySegment(summary?.steady_segment);
  if (steadySegment === null) return null;
  const primaryAcoustic = physical.find(channel => channel.kind === 'acoustic' && channel.chart_channel !== null);
  const steadySegmentChannelLabel = steadySegment ? savedChannelLabel(summary?.steady_segment_channel_label)
    ?? readSavedSummaryRows(summary?.rows).find(row => row.key === 'stft_score')?.channelLabel
    ?? (primaryAcoustic ? `CH${savedLaneKey(primaryAcoustic) + 1}` : null) : null;
  const steadySegmentFailures = readSavedSteadySegmentFailures(summary);
  const panels: HistoricalDashboardPanel[] = (layout?.panels ?? []).map(panel => {
    const title = dashboardPanelTitles[panel.type];
    const physicalLane = resolveDashboardLane(panel, physical);
    const allowChartOnly = panel.channel === 'primary_acoustic';
    const chartChannel = physicalLane?.chart_channel ?? physicalLane?.source_channel ?? (allowChartOnly ? chartOnlyColumn : undefined);
    const savedKey = physicalLane ? savedLaneKey(physicalLane) : allowChartOnly ? chartOnlyKey : undefined;
    const channel = physicalLane?.source_channel ?? savedKey ?? chartChannel ?? null;
    const channelCharts = savedKey === undefined ? null : dictionary(charts?.[String(savedKey)]);
    const physicalLabel = physicalLane ? `CH${physicalLane.source_channel + 1}` : null;
    const lane = savedKey === undefined ? null : `CH${savedKey + 1}`;
    const channelSettings = findConfigChannelSettings(channelSettingsConfig, physicalLane?.source_channel ?? null);
    const stftOptions = panel.type === 'stft' || panel.type === 'vibration_stft' ? {
      current: currentTrace(channelCharts?.current_trace),
      timeRangeSec: analysisWindow ?? timeWindow(dictionary(channelCharts?.spl)?.x_axis_range_sec)
        ?? timeWindow(dictionary(channelCharts?.loudness)?.x_axis_range_sec) ?? undefined,
    } : {};
    const plot = plotFor(panel, title, channelCharts, stftOptions, {
      channelSettings, lane, summary, steadySegment, steadySegmentChannelLabel,
    });
    const savedLabel = savedKey === undefined ? null : text(labels?.[String(savedKey)]);
    const channelLabel = savedLabel ?? (chartChannel === undefined ? null
      : needsWavMapping ? `${physicalLabel ?? '仅图表'} / WAV ${chartChannel + 1}` : `通道 ${chartChannel + 1}`);
    if (plot) plot.props.viewportKey = [expected.runId, expected.successfulAttemptId, panel.id, channel].join('/');
    const metricPills = (panel.type === 'spl' || panel.type === 'loudness') && lane !== null
      ? acousticMetricPills(panel.type, dictionary(channelCharts?.[panel.type]), lane, summary, steadySegment, steadySegmentFailures)
      : panelMetricPills(panel, channelCharts);
    // The imported HD endpoint accepts v2 mappings only. V1 can always replay its saved charts.
    return { panel, title, channel, chartChannel: legacyImport ? null : chartChannel ?? null,
      channelLabel, plot, ...stftOptions, ...(metricPills.length && { metricPills }) };
  });
  return {
    runId: expected.runId, configId: expected.configId, causalRevision: expected.causalRevision,
    manualRevision: expected.manualRevision, successfulAttemptId: expected.successfulAttemptId,
    configName: text(frozen.config_name) ?? text(frozen.name),
    workorder: { sn: text(workorder.sn) ?? text(workorder.sn_code), model: text(workorder.model) ?? text(workorder.product_model) },
    layout, panels, summary, steadySegment, steadySegmentChannelLabel,
    steadySegmentFailures, analysisWindow,
    currentJudgment: data.judgment, originalJudgment: data.original_analysis_judgment, faultType: text(data.fault_type),
    resultState: data.result_state, chartsState: data.charts_state,
    resultMessage: text(data.result_message), chartsMessage: text(data.charts_message),
    playback: playbackTarget(data, expected.runId, frozen),
  };
}
