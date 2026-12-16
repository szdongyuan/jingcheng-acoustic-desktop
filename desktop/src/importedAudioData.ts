import { dictionary, finite, parseStft, type TimeFrequency } from './analysisData';
import { parseAnalysisResult, parseRecordingAi, type RecordingAi } from './analysisResult';
import { maxSelectedChannels, parseDashboardPresentation, type DashboardPresentation } from './dashboardLayout';
import { isFactoryConfigId } from './useFactory';

export type ImportedSource = {
  token: string;
  configId: string;
  configName: string;
  fileName: string;
  sampleRate: number;
  wavChannels: number;
  frames: string;
  selectedChannels: number[];
  defaultStart: number;
  defaultDuration: number;
  defaultFrameRange?: ImportedFrameRange;
  dashboard?: DashboardPresentation;
  aiRerunSupported?: boolean;
};

export type CaptureReviewScope = { jobId: string; configId: string } & (
  { kind: 'committed'; audioId: string } | { kind: 'partial'; requestId: string; durableFrames: string }
);
export type RecordedReviewScope = CaptureReviewScope | { kind: 'recovered_partial'; requestId: string };

export function isRecoveryRequestId(value: unknown): value is string {
  return typeof value === 'string' && /^[A-Za-z0-9_-]{1,128}$/.test(value);
}

export type ImportedAssignment =
  | { wav_channel: number; kind: 'config'; config_channel: number }
  | { wav_channel: number; kind: 'chart' | 'ignore' };

export type ImportedDraft = {
  source: ImportedSource;
  start: string;
  duration: string;
  useCalibration: boolean;
  assignments: ImportedAssignment[];
  frameRange?: ImportedFrameRange;
};

export type ImportedFrameRange = { startFrame: number; endFrame: number };
export type ImportedOverview = { sampled: boolean; stft: TimeFrequency };
export type RecordedReviewAi = RecordingAi & { range: ImportedFrameRange; saved: boolean };

export function newImportedAudioId() {
  const bytes = window.crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, value => value.toString(16).padStart(2, '0')).join('');
}

function nonempty(value: unknown): value is string {
  return typeof value === 'string' && value.trim().length > 0;
}

function channelIndex(value: unknown): value is number {
  return Number.isInteger(value) && typeof value === 'number' && value >= 0 && value <= 65_535;
}

export function readImportedSource(value: unknown, expectedConfigId?: string): ImportedSource | null {
  const data = dictionary(value);
  if (!data || !isFactoryConfigId(data.config_id) || (expectedConfigId !== undefined && data.config_id !== expectedConfigId)
    || !nonempty(data.source_token) || !nonempty(data.config_name)
    || !nonempty(data.file_name) || typeof data.sample_rate !== 'number' || !Number.isSafeInteger(data.sample_rate) || data.sample_rate <= 0
    || !channelIndex(data.wav_channels) || data.wav_channels === 0 || typeof data.frames !== 'string'
    || !/^\d{1,20}$/.test(data.frames) || BigInt(data.frames) === 0n
    || !finite(data.default_start_seconds) || data.default_start_seconds < 0
    || !finite(data.default_duration_seconds) || data.default_duration_seconds < 0
    || !Array.isArray(data.selected_channels) || !data.selected_channels.every(channelIndex)
    || new Set(data.selected_channels).size !== data.selected_channels.length) return null;
  const dashboard = parseDashboardPresentation(data);
  return {
    token: data.source_token, configId: data.config_id, configName: data.config_name, fileName: data.file_name,
    sampleRate: data.sample_rate, wavChannels: data.wav_channels, frames: data.frames,
    defaultStart: data.default_start_seconds, defaultDuration: data.default_duration_seconds,
    selectedChannels: data.selected_channels,
    ...(dashboard && { dashboard }),
  };
}

export function defaultImportedDraft(source: ImportedSource): ImportedDraft {
  const selected = new Set(source.selectedChannels);
  return {
    source, start: String(source.defaultStart), duration: String(source.defaultDuration), useCalibration: true,
    assignments: Array.from({ length: source.wavChannels }, (_, wav_channel) => selected.has(wav_channel)
      ? { wav_channel, kind: 'config', config_channel: wav_channel }
      : { wav_channel, kind: 'chart' }),
  };
}

export function readRecordedReviewDraft(raw: unknown, token: string, scope: RecordedReviewScope, previous: ImportedDraft | null): ImportedDraft | null {
  const descriptor = dictionary(raw);
  const source = readImportedSource(raw, scope.kind === 'recovered_partial' ? undefined : scope.configId);
  if (!source || source.token !== token || source.wavChannels > maxSelectedChannels || source.selectedChannels.length !== source.wavChannels) return null;
  if (scope.kind !== 'committed') {
    const recording = dictionary(descriptor?.recording);
    if (recording?.kind !== scope.kind || recording.request_id !== scope.requestId || recording.audio_data_id != null) return null;
    if (scope.kind === 'partial' ? recording.job_id !== scope.jobId || source.frames !== scope.durableFrames : recording.job_id != null) return null;
  } else if (descriptor?.recording != null) return null;
  const defaultRange = readImportedFrameRange(descriptor?.default_start_frame, descriptor?.default_end_frame, source.frames);
  if (!defaultRange) return null;
  const aiRerunSupported = scope.kind === 'committed' && descriptor?.ai_rerun_supported === true;
  if (previous) {
    const original = previous.source;
    return source.sampleRate === original.sampleRate && source.frames === original.frames && source.wavChannels === original.wavChannels
      && source.fileName === original.fileName && source.configName === original.configName && source.configId === original.configId
      && defaultRange.startFrame === original.defaultFrameRange?.startFrame && defaultRange.endFrame === original.defaultFrameRange?.endFrame
      && aiRerunSupported === (original.aiRerunSupported === true)
      && source.selectedChannels.every((channel, index) => channel === original.selectedChannels[index]) ? previous : null;
  }
  return withImportedFrameRange({
    source: { ...source, defaultFrameRange: defaultRange, aiRerunSupported }, start: String(source.defaultStart), duration: String(source.defaultDuration), useCalibration: true,
    assignments: source.selectedChannels.map((config_channel, wav_channel) => ({ wav_channel, kind: 'config', config_channel })),
  }, defaultRange);
}

export function importedFileDuration(source: ImportedSource) {
  return Number(source.frames) / source.sampleRate;
}

export function validImportedFrameRange(range: ImportedFrameRange, frames: string) {
  return Number.isSafeInteger(range.startFrame) && Number.isSafeInteger(range.endFrame)
    && range.startFrame >= 0 && range.endFrame > range.startFrame && BigInt(range.endFrame) <= BigInt(frames);
}

export function readImportedFrameRange(start: unknown, end: unknown, frames: string): ImportedFrameRange | null {
  const decimal = /^(0|[1-9]\d{0,19})$/;
  if (typeof start !== 'string' || typeof end !== 'string' || !decimal.test(start) || !decimal.test(end)) return null;
  const range = { startFrame: Number(start), endFrame: Number(end) };
  return validImportedFrameRange(range, frames) ? range : null;
}

export function withImportedFrameRange(draft: ImportedDraft, frameRange: ImportedFrameRange): ImportedDraft {
  const rate = draft.source.sampleRate;
  return { ...draft, frameRange, start: String(frameRange.startFrame / rate),
    duration: String((frameRange.endFrame - frameRange.startFrame) / rate) };
}

export function importedWireRange(range: ImportedFrameRange) {
  return { start_frame: String(range.startFrame), end_frame: String(range.endFrame) };
}

export function emptyReviewAi(range: ImportedFrameRange, phase: 'queued' | 'unknown' | 'persistence_error'): RecordedReviewAi {
  return { range, phase, saved: false, label: null, score: null, summary: null, detail: null };
}

export function reviewAiPending(ai: RecordingAi | null | undefined) {
  return ai?.phase === 'queued' || ai?.phase === 'running';
}

export function readRecordedReviewAi(raw: unknown, range: ImportedFrameRange): RecordedReviewAi | null {
  const data = dictionary(raw);
  const { start_frame, end_frame } = importedWireRange(range);
  if (!data || data.start_frame !== start_frame || data.end_frame !== end_frame
    || (data.saved !== undefined && typeof data.saved !== 'boolean')) return null;
  const ai = parseRecordingAi(data);
  if (!ai || ai.phase === 'unknown' || (data.saved === true && reviewAiPending(ai))) return null;
  const saved = data.saved === true;
  if (ai.phase === 'success' && !saved) return emptyReviewAi(range, 'persistence_error');
  return { ...ai, range, saved };
}

export function validateImportedDraft(draft: ImportedDraft) {
  const start = draft.start.trim() ? Number(draft.start) : NaN;
  const duration = draft.duration.trim() ? Number(draft.duration) : NaN;
  if (!Number.isFinite(start) || start < 0 || start >= importedFileDuration(draft.source)) {
    return '开始时间须在 WAV 文件范围内。';
  }
  if (!Number.isFinite(duration) || duration <= 0) return '分析时长须为大于零的有限数值。';
  if (draft.frameRange && !validImportedFrameRange(draft.frameRange, draft.source.frames)) return '分析选区超出 WAV 帧范围。';
  if (draft.assignments.every(assignment => assignment.kind === 'ignore')) return '至少选择一个通道用于分析或绘图。';
  const configChannels = draft.assignments.flatMap(assignment => assignment.kind === 'config' ? [assignment.config_channel] : []);
  if (new Set(configChannels).size !== configChannels.length) return '同一个配置通道只能映射一次。';
  return '';
}

export function importedChannelLabel(assignment: ImportedAssignment, recorded = false) {
  const wav = `WAV ${assignment.wav_channel + 1}`;
  if (assignment.kind !== 'config') return `仅图表 / ${wav}`;
  return recorded ? `通道 ${assignment.config_channel + 1} / ${wav}` : `CH${assignment.config_channel + 1} / ${wav}`;
}

export function readImportedResult(raw: unknown, draft: ImportedDraft, allowConfirmedAi = false) {
  const result = dictionary(raw);
  if (!result || (result.ai_run !== false && !(result.ai_run === true && allowConfirmedAi))
    || !Array.isArray(result.assignments) || !Array.isArray(result.warnings)) return null;
  const analysis = parseAnalysisResult(result);
  if (!analysis || analysis.sampleRate !== draft.source.sampleRate || !Number.isSafeInteger(analysis.startFrame)
    || !Number.isSafeInteger(analysis.endFrame) || BigInt(analysis.endFrame) > BigInt(draft.source.frames)) return null;
  if (draft.frameRange && (analysis.startFrame !== draft.frameRange.startFrame || analysis.endFrame !== draft.frameRange.endFrame)) return null;
  const active = draft.assignments.filter(assignment => assignment.kind !== 'ignore');
  if (result.assignments.length !== active.length || analysis.channels.length !== active.length) return null;
  const mapped = new Map(active.map(assignment => [assignment.wav_channel, assignment]));
  const seen = new Set<number>();
  for (const item of result.assignments) {
    const assignment = dictionary(item);
    const index = assignment?.wav_channel;
    if (!channelIndex(index) || seen.has(index)) return null;
    seen.add(index);
    const expected = mapped.get(index);
    if (!assignment || !expected || assignment.kind !== expected.kind
      || (expected.kind === 'config' && assignment.config_channel !== expected.config_channel)) return null;
  }
  if (new Set(analysis.channels.map(channel => channel.source)).size !== active.length
    || analysis.channels.some(channel => !mapped.has(channel.source))) return null;
  const physical = analysis.dashboard?.channels;
  if (physical) {
    const columns = new Map(active.flatMap(assignment => assignment.kind === 'config' ? [[assignment.config_channel, assignment.wav_channel]] : []));
    if (physical.length !== draft.source.selectedChannels.length || physical.some((lane, slot) =>
      lane.source_channel !== draft.source.selectedChannels[slot] || lane.chart_channel !== (columns.get(lane.source_channel) ?? null))) return null;
  }
  const warnings = [];
  for (const item of result.warnings) {
    const warning = dictionary(item);
    if (!warning || !nonempty(warning.message)) return null;
    warnings.push(warning.message);
  }
  const overview = new Map<number, ImportedOverview>();
  if (Array.isArray(result.overview)) {
    const duration = importedFileDuration(draft.source);
    const ascending = (axis: number[]) => axis.every((point, index) => index === 0 || point > axis[index - 1]);
    const lanes = new Set<number>();
    for (const rawLane of result.overview) {
      const lane = dictionary(rawLane);
      if (!lane || !channelIndex(lane.wav_channel) || !mapped.has(lane.wav_channel) || typeof lane.sampled !== 'boolean') continue;
      if (lanes.has(lane.wav_channel)) {
        overview.delete(lane.wav_channel);
        continue;
      }
      lanes.add(lane.wav_channel);
      const stft = parseStft(lane.stft);
      if (!stft || stft.times[0] < 0 || stft.times.at(-1)! > duration || stft.frequencies[0] < 0
        || !ascending(stft.times) || !ascending(stft.frequencies)) continue;
      overview.set(lane.wav_channel, { stft, sampled: lane.sampled });
    }
  }
  return { analysis, warnings: [...new Set(warnings)], overview, aiRun: result.ai_run === true };
}
