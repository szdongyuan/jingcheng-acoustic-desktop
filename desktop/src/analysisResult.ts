import { type AnalysisSample } from './AnalysisCharts';
import { axis, dictionary, finite, parseStft, parseWaveform, samples, type TimeFrequency, type Waveform } from './analysisData';
import { parseDashboardPresentation, type DashboardPresentation } from './dashboardLayout';

export type Levels = { x: number[]; y: AnalysisSample[]; unit: string; weighting?: string; golden?: AnalysisSample[]; difference: boolean; logarithmic: boolean };
type LoudnessUnit = 'sone' | 'phon';
export type LoudnessTrace = { time: number[]; values: number[]; unit: LoudnessUnit;
  peak: number | null; average: number | null; peakSone: number | null; averageSone: number | null };
type AggregationMode = 'max_of_segments' | 'combined_average' | 'separate_segments';
type SteadyStatus = 'ok' | 'failed' | 'disabled';
type SteadyScope = { status: SteadyStatus; failure_reason: string | null; aggregation_mode: AggregationMode };
export type SegmentMeasurement = {
  start_sec: number; end_sec: number; offset_from_onset_sec: number;
  spl_min_db: number | null; spl_max_db: number | null; spl_leq_db: number | null;
  loudness_min: number | null; loudness_max: number | null; loudness_average: number | null;
  loudness_min_sone: number | null; loudness_max_sone: number | null; loudness_average_sone: number | null;
  loudness_unit: LoudnessUnit;
  spl_pass: boolean | null; spl_average_pass: boolean | null; loudness_pass: boolean | null; loudness_average_pass: boolean | null;
  spl_lower_limit?: number; spl_upper_limit?: number; loudness_lower_limit?: number; loudness_upper_limit?: number;
};
export type ChannelSteadySegmentAnalysis = SteadyScope & {
  enabled: boolean; duration_sec: number; start_offset_min_sec: number; start_offset_max_sec: number;
  detected_segment_count: number | null; segment3: SegmentMeasurement | null; segment4: SegmentMeasurement | null;
};
export type SteadyChartBand = {
  segment_index: 3 | 4; start_sec: number; end_sec: number; status: 'ok' | 'ng'; lower_limit?: number; upper_limit?: number;
};
export type SteadyHighlight = SteadyScope & { segments: readonly SteadyChartBand[] };
export type StftScore = { times: number[]; scores: number[]; summary: number; mode: 'min' | 'mean' | 'percentile'; percentile?: number };
export type ChannelAnalysis = {
  source: number;
  role: 'sound' | 'vibration';
  calibrated: boolean;
  waveform: Waveform | null;
  fft: Levels | null;
  stft: TimeFrequency | null;
  stftScore: StftScore | null;
  octave: Levels | null;
  spl: number | null;
  splPeak: number | null;
  splTrace: Levels | null;
  loudness: LoudnessTrace | null;
  steadySegment?: ChannelSteadySegmentAnalysis;
  vibration: { time: number[]; rms: AnalysisSample[]; peaks: AnalysisSample[];
    frequencyTime: number[]; fundamental: AnalysisSample[]; dominant: AnalysisSample[];
    overallRms?: number | null; overallPeak?: number | null; overallCrest?: number | null } | null;
  warnings: string[];
};
type LimitCheck = { channel: number | null; metric: string; status: 'ok' | 'ng' | 'unavailable'; detail: string };
export type LimitJudgment = { status: 'ok' | 'ng' | 'not_configured' | 'unavailable'; checks: LimitCheck[] };
export type AnalysisResult = {
  sampleRate: number; startFrame: number; endFrame: number; channels: ChannelAnalysis[]; judgment: LimitJudgment | null;
  dashboard?: DashboardPresentation | null;
};
export type AnalysisState =
  | { phase: 'queued' | 'running' | 'other' }
  | { phase: 'failed' | 'unavailable'; detail: string }
  | { phase: 'complete'; result: AnalysisResult; judgmentSaveError?: string };

export const recordingAiLabels = {
  queued: '等待运行 AI', running: '正在运行 AI', success: 'AI 分析完成', preflight_error: 'AI 无法启动', timeout: 'AI 分析超时',
  process_error: 'AI 进程失败', protocol_error: 'AI 协议错误', invalid_output: 'AI 返回无效结果',
  cancelled: 'AI 分析已取消', persistence_error: 'AI 结果保存待核对', unknown: 'AI 状态待确认',
} as const;
export type RecordingAi = { phase: keyof typeof recordingAiLabels; label: string | null; score: number | null; summary: string | null; detail: string | null };

export function parseRecordingAi(raw: unknown): RecordingAi | null {
  if (raw == null) return null;
  const data = dictionary(raw);
  const status = data?.module_status;
  const phase = typeof status === 'string' && Object.hasOwn(recordingAiLabels, status) ? status as RecordingAi['phase'] : 'unknown';
  const text = (value: unknown, limit: number) => typeof value === 'string' ? value.trim().slice(0, limit) || null : null;
  const label = phase === 'success' ? text(data?.ai_label, 128) : null;
  const score = data?.score;
  return {
    phase, label, score: phase === 'success' && finite(score) ? score : null,
    summary: phase === 'success' ? text(data?.summary, 512) : null,
    detail: phase !== 'queued' && phase !== 'running' && phase !== 'unknown' ? text(data?.detail, 512) : null,
  };
}

function decibels(channel: boolean, raw: unknown): string {
  return raw === 'dB_SPL' || (raw === undefined && channel) ? 'dB SPL' : '相对 dB';
}

function levels(raw: unknown, xField: string, unit: string): Levels | null {
  const data = dictionary(raw);
  if (!data) return null;
  const x = axis(data[xField]);
  if (!x) return null;
  const y = samples(data.levels_db, x.length);
  if (!y) return null;
  const difference = data.golden_mode === 'delta';
  const reference = difference ? null : samples(data.golden_levels_db, x.length);
  const golden = reference?.some(point => point !== null) ? reference : undefined;
  if (!golden && y.every(point => point === null)) return null;
  const weighting = data.weighting === 'A' || data.weighting === 'C' || data.weighting === 'Z' ? data.weighting : undefined;
  return { x, y, unit: difference ? 'dB 差值' : unit, weighting, golden, difference, logarithmic: data.axis_scale === 'log' };
}

function parseVibration(raw: unknown): ChannelAnalysis['vibration'] {
  const data = dictionary(raw);
  if (!data) return null;
  const time = axis(data.times_sec);
  const frequencyTime = axis(data.frequency_times_sec);
  if (!time || !frequencyTime) return null;
  const rms = samples(data.rms_values, time.length);
  const peaks = samples(data.peak_values, time.length);
  const fundamental = samples(data.fundamental_frequency_values_hz, frequencyTime.length);
  const dominant = samples(data.dominant_frequency_values_hz, frequencyTime.length);
  const overallRms = finite(data.overall_rms) ? data.overall_rms : null;
  const overallPeak = finite(data.overall_peak) ? data.overall_peak : null;
  const overallCrest = finite(data.overall_crest_factor) ? data.overall_crest_factor : null;
  return rms && peaks && fundamental && dominant
    ? { time, rms, peaks, frequencyTime, fundamental, dominant, overallRms, overallPeak, overallCrest }
    : null;
}

const nonnegative = (value: unknown): value is number => finite(value) && value >= 0;
const nullableNumber = (value: unknown): value is number | null => value === null || finite(value);
const nullableLoudness = (value: unknown): value is number | null => value === null || nonnegative(value);
const nullableBoolean = (value: unknown): value is boolean | null => value === null || typeof value === 'boolean';

function steadyScope(data: Record<string, unknown>): SteadyScope | null {
  const { status, aggregation_mode, failure_reason } = data;
  if ((status !== 'ok' && status !== 'failed' && status !== 'disabled')
    || (aggregation_mode !== 'max_of_segments' && aggregation_mode !== 'combined_average' && aggregation_mode !== 'separate_segments')) return null;
  const reason = typeof failure_reason === 'string' && failure_reason.length <= 4096 ? failure_reason.trim() : '';
  if (status === 'failed' && !reason) return null;
  return { status, aggregation_mode, failure_reason: reason || null };
}

function parseSegment(raw: unknown): SegmentMeasurement | null {
  const data = dictionary(raw);
  if (!data) return null;
  const { start_sec, end_sec, offset_from_onset_sec, spl_min_db, spl_max_db, spl_leq_db,
    loudness_min, loudness_max, loudness_average, loudness_min_sone, loudness_max_sone, loudness_average_sone, loudness_unit,
    spl_pass, spl_average_pass, loudness_pass, loudness_average_pass,
    spl_lower_limit, spl_upper_limit, loudness_lower_limit, loudness_upper_limit } = data;
  if (!nonnegative(start_sec) || !finite(end_sec) || end_sec <= start_sec || !nonnegative(offset_from_onset_sec)
    || !nullableNumber(spl_min_db) || !nullableNumber(spl_max_db) || !nullableNumber(spl_leq_db)
    || !nullableLoudness(loudness_min) || !nullableLoudness(loudness_max) || !nullableLoudness(loudness_average)
    || !nullableLoudness(loudness_min_sone) || !nullableLoudness(loudness_max_sone) || !nullableLoudness(loudness_average_sone)
    || (loudness_unit !== 'sone' && loudness_unit !== 'phon')
    || !nullableBoolean(spl_pass) || !nullableBoolean(spl_average_pass) || !nullableBoolean(loudness_pass) || !nullableBoolean(loudness_average_pass)
    || (spl_lower_limit != null && !finite(spl_lower_limit)) || (spl_upper_limit != null && !finite(spl_upper_limit))
    || (loudness_lower_limit != null && !nonnegative(loudness_lower_limit)) || (loudness_upper_limit != null && !nonnegative(loudness_upper_limit))) return null;
  return { start_sec, end_sec, offset_from_onset_sec, spl_min_db, spl_max_db, spl_leq_db,
    loudness_min, loudness_max, loudness_average, loudness_min_sone, loudness_max_sone, loudness_average_sone, loudness_unit,
    spl_pass, spl_average_pass, loudness_pass, loudness_average_pass,
    spl_lower_limit: spl_lower_limit ?? undefined, spl_upper_limit: spl_upper_limit ?? undefined,
    loudness_lower_limit: loudness_lower_limit ?? undefined, loudness_upper_limit: loudness_upper_limit ?? undefined };
}

// Omitted metadata is legacy; a present malformed object is not.
export function parseSteadySegment(raw: unknown): ChannelSteadySegmentAnalysis | undefined | null {
  if (raw == null) return undefined;
  const data = dictionary(raw);
  const scope = data && steadyScope(data);
  if (!data || !scope) return null;
  const { enabled, duration_sec, start_offset_min_sec, start_offset_max_sec, detected_segment_count } = data;
  if (enabled !== (scope.status !== 'disabled') || !finite(duration_sec) || duration_sec <= 0
    || !nonnegative(start_offset_min_sec) || !nonnegative(start_offset_max_sec) || start_offset_max_sec < start_offset_min_sec
    || (detected_segment_count !== null && (!nonnegative(detected_segment_count) || !Number.isSafeInteger(detected_segment_count)))) return null;
  const segment3 = parseSegment(data.segment3);
  const segment4 = parseSegment(data.segment4);
  if (scope.status === 'ok' ? !segment3 || !segment4 || segment3.end_sec > segment4.start_sec
    : data.segment3 != null || data.segment4 != null) return null;
  return { ...scope, enabled, duration_sec, start_offset_min_sec, start_offset_max_sec, detected_segment_count, segment3, segment4 };
}

export function parseSteadyHighlight(raw: unknown): SteadyHighlight | undefined | null {
  if (raw == null) return undefined;
  const data = dictionary(raw);
  const scope = data && steadyScope(data);
  if (!data || !scope || !Array.isArray(data.segments)) return null;
  if (scope.status !== 'ok') return { ...scope, segments: [] };
  if (data.segments.length !== 2) return null;
  const segments: SteadyChartBand[] = [];
  for (const rawBand of data.segments) {
    const band = dictionary(rawBand);
    if (!band) return null;
    const { segment_index, start_sec, end_sec, status, lower_limit, upper_limit } = band;
    if ((segment_index !== 3 && segment_index !== 4) || (status !== 'ok' && status !== 'ng')
      || !nonnegative(start_sec) || !finite(end_sec) || end_sec <= start_sec
      || (lower_limit != null && !finite(lower_limit)) || (upper_limit != null && !finite(upper_limit))) return null;
    segments.push({ segment_index, start_sec, end_sec, status, lower_limit: lower_limit ?? undefined, upper_limit: upper_limit ?? undefined });
  }
  segments.sort((a, b) => a.segment_index - b.segment_index);
  return segments[0].segment_index === 3 && segments[1].segment_index === 4 && segments[0].end_sec <= segments[1].start_sec
    ? { ...scope, segments } : null;
}

export function steadyMeasurements(steady: ChannelSteadySegmentAnalysis) {
  return ([[3, steady.segment3], [4, steady.segment4]] as const).flatMap(([index, segment]) => segment ? [{ index, segment }] : []);
}

function parseLoudness(raw: unknown): LoudnessTrace | null {
  const data = dictionary(raw);
  if (!data || (data.unit !== 'sone' && data.unit !== 'phon')) return null;
  const time = axis(data.times_sec);
  const values = axis(data.values);
  const { unit, max, average, max_sone, average_sone } = data;
  if (!time || !values || time.length !== values.length || !values.every(nonnegative)
    || time.some((point, index) => point < 0 || (index > 0 && point < time[index - 1]))
    || !nullableLoudness(max) || !nullableLoudness(average) || !nullableLoudness(max_sone) || !nullableLoudness(average_sone)) return null;
  return { time, values, unit, peak: max, average, peakSone: max_sone, averageSone: average_sone };
}

function parseStftScore(raw: unknown, start: number, end: number): StftScore | null {
  const data = dictionary(raw);
  if (!data) return null;
  const { summary_score: summary, summary_mode: mode, percentile } = data;
  const times = axis(data.times_sec, 512);
  const scores = axis(data.scores, 512);
  const isScore = (value: unknown): value is number => finite(value) && value >= 0 && value <= 100;
  if (!times || !scores || times.length !== scores.length || !scores.every(isScore) || !isScore(summary)
    || times.some((time, index) => time < start || time >= end || (index > 0 && time <= times[index - 1]))
    || (mode !== 'min' && mode !== 'mean' && mode !== 'percentile')) return null;
  if (mode === 'percentile' && percentile !== undefined && (!finite(percentile) || percentile <= 0 || percentile > 100)) return null;
  return { times, scores, summary, mode, percentile: mode === 'percentile' && finite(percentile) ? percentile : undefined };
}

function parseLimitJudgment(raw: unknown): LimitJudgment | null {
  const judgment = dictionary(raw);
  const status = judgment?.status;
  if (!judgment || (status !== 'ok' && status !== 'ng' && status !== 'not_configured' && status !== 'unavailable')) return null;
  const checks: LimitCheck[] = [];
  if (Array.isArray(judgment.checks)) {
    for (const item of judgment.checks) {
      const check = dictionary(item);
      if (!check || typeof check.metric !== 'string' || (check.status !== 'ok' && check.status !== 'ng' && check.status !== 'unavailable')) continue;
      const channel = check.source_channel;
      if (channel !== null && (!finite(channel) || !Number.isInteger(channel) || channel < 0)) continue;
      checks.push({ channel, metric: check.metric, status: check.status, detail: typeof check.detail === 'string' ? check.detail : '' });
    }
  }
  return { status, checks };
}

export function parseAnalysisResult(raw: unknown): AnalysisResult | null {
  const result = dictionary(raw);
  if (!result || !finite(result.sample_rate) || result.sample_rate <= 0
    || !finite(result.start_frame) || !finite(result.end_frame) || result.start_frame < 0 || result.end_frame <= result.start_frame
    || !Array.isArray(result.channels) || result.channels.length === 0) return null;
  const startSecond = result.start_frame / result.sample_rate;
  const endSecond = result.end_frame / result.sample_rate;
  const channels: ChannelAnalysis[] = [];
  for (const item of result.channels) {
    const channel = dictionary(item);
    if (!channel || !finite(channel.source_channel) || !Number.isInteger(channel.source_channel) || channel.source_channel < 0) return null;
    const role = channel.role === 'vibration' ? 'vibration' : 'sound';
    const calibrated = channel.calibrated === true;
    const acousticLevels = role === 'sound' && calibrated;
    const steadySegment = acousticLevels ? parseSteadySegment(channel.steady_segment) : undefined;
    if (steadySegment === null) return null;
    channels.push({
      source: channel.source_channel,
      role,
      calibrated,
      waveform: parseWaveform(channel.waveform),
      fft: levels(channel.fft, 'frequencies_hz', decibels(acousticLevels, dictionary(channel.fft)?.unit)),
      stft: parseStft(channel.stft),
      stftScore: acousticLevels ? parseStftScore(channel.stft_score, startSecond, endSecond) : null,
      octave: levels(channel.octave, 'frequencies_hz', decibels(acousticLevels, dictionary(channel.octave)?.unit)),
      spl: finite(channel.spl_leq_db) ? channel.spl_leq_db : null,
      splPeak: finite(channel.spl_max_db) ? channel.spl_max_db : null,
      splTrace: levels(channel.spl_trace, 'times_sec', 'dB SPL'),
      loudness: role === 'sound' ? parseLoudness(channel.loudness) : null,
      steadySegment,
      vibration: parseVibration(channel.vibration),
      warnings: Array.isArray(channel.warnings) ? channel.warnings.filter(warning => typeof warning === 'string') : [],
    });
  }
  const dashboard = parseDashboardPresentation(result);
  return { sampleRate: result.sample_rate, startFrame: result.start_frame, endFrame: result.end_frame, channels,
    judgment: parseLimitJudgment(result.judgment), ...(dashboard && { dashboard }) };
}

export function parsePartialAnalysisResult(raw: unknown, durableFrames: string): AnalysisResult | null {
  const data = dictionary(raw);
  if (!data || data.audio_data_id != null || !/^\d{1,20}$/.test(durableFrames)) return null;
  const result = parseAnalysisResult(data);
  if (!result || !Number.isSafeInteger(result.sampleRate) || !Number.isSafeInteger(result.startFrame)
    || !Number.isSafeInteger(result.endFrame) || BigInt(result.endFrame) > BigInt(durableFrames)) return null;
  return result;
}
