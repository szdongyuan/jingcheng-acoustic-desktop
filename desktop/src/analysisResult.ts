import { type AnalysisSample } from './AnalysisCharts';
import { axis, dictionary, finite, parseStft, parseWaveform, samples, type TimeFrequency, type Waveform } from './analysisData';
import { parseDashboardPresentation, type DashboardPresentation } from './dashboardLayout';

export type Levels = { x: number[]; y: AnalysisSample[]; unit: string; weighting?: string; golden?: AnalysisSample[]; difference: boolean; logarithmic: boolean };
export type LoudnessTrace = { time: number[]; values: number[]; unit: 'sone' | 'phon'; peak: number; average: number };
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
  splTrace: Levels | null;
  loudness: LoudnessTrace | null;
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

function parseLoudness(raw: unknown): LoudnessTrace | null {
  const data = dictionary(raw);
  if (!data || (data.unit !== 'sone' && data.unit !== 'phon')) return null;
  const time = axis(data.times_sec);
  const values = axis(data.values);
  const { unit, max, average, max_sone, average_sone } = data;
  const nonnegative = (value: unknown): value is number => finite(value) && value >= 0;
  if (!time || !values || time.length !== values.length || !values.every(nonnegative)
    || time.some((point, index) => point < 0 || (index > 0 && point < time[index - 1]))
    || !nonnegative(max) || !nonnegative(average) || !nonnegative(max_sone) || !nonnegative(average_sone)) return null;
  return { time, values, unit, peak: max, average };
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
      splTrace: levels(channel.spl_trace, 'times_sec', 'dB SPL'),
      loudness: role === 'sound' ? parseLoudness(channel.loudness) : null,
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
