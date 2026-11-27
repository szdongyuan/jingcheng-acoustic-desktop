export type Label = 'OK' | 'NG' | 'NOTLABEL';
export type SampleStatus = 'pending' | 'failed' | 'ok';
export type Prediction = 'PENDING' | 'FAILED' | 'OK' | 'NG';
export const exportCategories = ['NG_to_OK', 'OK_to_NG', 'FAILED', 'NOTLABEL_as_NG'] as const;
export type ExportCategory = typeof exportCategories[number];
export const allExportOutcomes = [...exportCategories, 'TP_OK', 'TN_NG', 'NOTLABEL_as_OK', 'PENDING'] as const;
export type Outcome = typeof allExportOutcomes[number];
export type ExportMode = 'raw_all_channels' | 'ai_selected_only';
export type EvalFilter = 'misclassified' | 'fn' | 'fp' | 'notlabel' | 'failed' | 'tp_ok' | 'tn_ng' | 'all';
export type EvalSort = 'severity' | 'score_asc' | 'score_desc' | 'name';
export type Morphology = 'split_channels' | 'multi_channel_wav' | 'single_channel_wav';
export type EvalError = { code: string; message: string };
export type DiagnosticRow = { path: string; message: string };
export type EvalPage<T> = { items: T[]; total: number; offset: number; next_offset: number; has_more: boolean };
export type ScanSummary = {
  total_samples: number; ok_samples: number; ng_samples: number; notlabel_samples: number;
  split_channels_samples: number; multi_channel_samples: number; single_channel_samples: number;
  excluded_notlabel_samples: number; excluded_notlabel_files: number; ignored_files: number; corrupt_files: number;
};
export type EvalConfig = {
  config_id: string; selected_channels: number[]; analysis_window_offset_ms: number;
  analysis_duration: number; allow_incomplete_recording_analysis: boolean;
};
export type ScanSnapshot = {
  scan_id: string; phase: 'scanning' | 'ready' | 'failed'; dataset_dir: string;
  first_channel_only: boolean; exclude_notlabel: boolean;
  toolchain: { toolchain_id: string; execution_mode: 'oneshot_process' | 'resident_process'; execution_revision: string };
  config: EvalConfig; summary: ScanSummary | null; warning_count: number; error: EvalError | null;
};
export type ScanSample = {
  sample_id: number; name: string; true_label: Label; morphology: Morphology;
  source_files: string[]; source_file_count: number; source_files_truncated: boolean;
  channels: { number: number; file_index: number; wav_channel_index: number }[];
  sample_rate_hz: number; audio_frames: number; unready_reason: string | null;
  channel_mapping: {
    strategy: 'matched_ch' | 'ordinal_fallback';
    mapped_channels: { source_channel_index: number; source_channel_number: number; config_channel: number; ai_channel_index: number }[];
  };
};
export type AnalysisWindow = {
  window_start_frame: number; window_end_frame_exclusive: number; window_start_sec: number;
  window_end_sec: number; effective_window_duration_ms: number;
};
export type EvalSampleResult = ScanSample & {
  status: SampleStatus; score: number | null; raw_passed: boolean | null;
  window: AnalysisWindow | null; duration_ms: number | null; message: string | null;
};
export type JobPhase = 'running' | 'cancelling' | 'completed' | 'cancelled' | 'failed';
export type EvalJobStatus = {
  job_id: string; scan_id: string; phase: JobPhase; default_threshold: number | null;
  total_samples: number; completed_samples: number; succeeded_samples: number; failed_samples: number;
  pending_samples: number; current_sample_name: string | null; elapsed_ms: number; eta_ms: number | null; fatal_error: EvalError | null;
};
export type StftPayload = { sample_rate_hz: number; duration_sec: number; times: number[]; frequencies: number[]; levels_db: number[][] };
export type ExportErrorsResult = { export_id: string; export_dir: string } & (
  | { phase: 'running'; fatal_error: null }
  | { phase: 'failed' | 'cancelled'; fatal_error: EvalError }
  | { phase: 'completed'; fatal_error: null; exported_samples: number; copied_files: number;
    category_counts: Partial<Record<Outcome, number>>; summary_csv_path: string | null; error_count: number }
);
export type PlaybackIdentity = { playback_id: string; job_id: string; sample_id: number; channel_index: number };
export type PlaybackTiming = {
  source_sample_rate: number; device_sample_rate: number;
  source_frames: string; device_frames: string; copied_device_frames: string;
};
export type DatasetPlaybackStatus = (PlaybackIdentity & {
  phase: 'starting' | 'playing' | 'stopping' | 'completed' | 'stopped' | 'failed'; message: string | null; timing: PlaybackTiming | null;
}) | { phase: 'idle'; playback_id: null; job_id: null; sample_id: null; channel_index: null; message: null; timing: null };

export function formatThreshold(value: number): string {
  const fixed = value.toFixed(2);
  return Number(fixed) === value ? fixed : String(value);
}

export function isProbability(value: unknown): value is number {
  return typeof value === 'number' && value >= 0 && value <= 1;
}

export function predictSample(status: SampleStatus, score: number | null, rawPassed: boolean | null, threshold: number): Prediction {
  switch (status) {
    case 'pending': return 'PENDING';
    case 'failed': return 'FAILED';
    case 'ok': {
      const passed = score === null ? rawPassed : isProbability(score) && isProbability(threshold) ? score >= threshold : null;
      return passed === true ? 'OK' : passed === false ? 'NG' : 'FAILED';
    }
    default: throw new TypeError('Invalid sample status');
  }
}

export function classifyOutcome(truth: Label, prediction: Prediction): Outcome {
  if (prediction === 'PENDING' || prediction === 'FAILED') return prediction;
  if (prediction !== 'OK' && prediction !== 'NG') throw new TypeError('Invalid sample prediction');
  switch (truth) {
    case 'OK': return prediction === 'OK' ? 'TP_OK' : 'OK_to_NG';
    case 'NG': return prediction === 'OK' ? 'NG_to_OK' : 'TN_NG';
    case 'NOTLABEL': return prediction === 'OK' ? 'NOTLABEL_as_OK' : 'NOTLABEL_as_NG';
    default: throw new TypeError('Invalid sample label');
  }
}

export function sampleOutcome(row: Pick<EvalSampleResult, 'true_label' | 'status' | 'score' | 'raw_passed'>, threshold: number): Outcome {
  return classifyOutcome(row.true_label, predictSample(row.status, row.score, row.raw_passed, threshold));
}

const safeRatio = (n: number, total: number) => total === 0 ? null : n / total;

export function computeEvalMetrics(results: readonly EvalSampleResult[], threshold: number) {
  const counts: Record<Outcome, number> = { TP_OK: 0, TN_NG: 0, OK_to_NG: 0, NG_to_OK: 0, NOTLABEL_as_OK: 0, NOTLABEL_as_NG: 0, FAILED: 0, PENDING: 0 };
  for (const row of results) counts[sampleOutcome(row, threshold)]++;
  const { TP_OK: okOk, TN_NG: ngNg, OK_to_NG: okNg, NG_to_OK: ngOk, NOTLABEL_as_OK: nlOk, NOTLABEL_as_NG: nlNg, FAILED: failedCount, PENDING: pendingCount } = counts;
  return { okOk, okNg, ngOk, ngNg, nlOk, nlNg, failedCount, pendingCount,
    accuracy: safeRatio(okOk + ngNg, okOk + okNg + ngOk + ngNg), missRate: safeRatio(ngOk, ngOk + ngNg),
    falsePositiveRate: safeRatio(okNg, okOk + okNg), ngRecall: safeRatio(ngNg, ngOk + ngNg),
    ngPrecision: safeRatio(ngNg, okNg + ngNg), ngF1: safeRatio(2 * ngNg, 2 * ngNg + okNg + ngOk) };
}

export function computeScoreHistogram(results: readonly EvalSampleResult[], includeNotlabel: boolean) {
  const bins = Array.from({ length: 20 }, (_, i) => ({ start: i / 20, end: (i + 1) / 20, ok: 0, ng: 0, notlabel: 0 }));
  for (const { status, true_label, score } of results) {
    if (status !== 'ok' || !isProbability(score)) continue;
    const bin = bins[Math.min(19, Math.floor(score * 20))];
    if (true_label === 'OK') bin.ok++;
    else if (true_label === 'NG') bin.ng++;
    else if (includeNotlabel) bin.notlabel++;
  }
  return bins;
}

const severity: Record<Outcome, number> = { NG_to_OK: 0, OK_to_NG: 1, FAILED: 2, NOTLABEL_as_OK: 3, NOTLABEL_as_NG: 3, TN_NG: 4, TP_OK: 5, PENDING: 6 };
const filteredOutcome = { fn: 'NG_to_OK', fp: 'OK_to_NG', failed: 'FAILED', tp_ok: 'TP_OK', tn_ng: 'TN_NG' } as const;

export function filterAndSortSamples(results: readonly EvalSampleResult[], threshold: number, filter: EvalFilter, sort: EvalSort, search = '') {
  const query = search.trim().toLowerCase();
  const selected = results.flatMap(row => {
    const outcome = sampleOutcome(row, threshold);
    const matches = filter === 'all' || (filter === 'notlabel' ? row.true_label === 'NOTLABEL'
      : filter === 'misclassified' ? outcome === 'NG_to_OK' || outcome === 'OK_to_NG' : outcome === filteredOutcome[filter]);
    if (!matches || (query && !row.name.toLowerCase().includes(query) && !row.source_files.some(file => file.toLowerCase().includes(query)))) return [];
    const score = row.status === 'ok' && isProbability(row.score) ? row.score : null;
    return [{ row, outcome, score, distance: score === null ? -1 : Math.abs(score - threshold) }];
  });
  selected.sort((a, b) => {
    let primary = 0;
    if (sort === 'severity') primary = severity[a.outcome] - severity[b.outcome] || b.distance - a.distance;
    if (sort === 'score_asc') primary = (a.score ?? Infinity) - (b.score ?? Infinity);
    if (sort === 'score_desc') primary = (b.score ?? -Infinity) - (a.score ?? -Infinity);
    return primary || a.row.name.localeCompare(b.row.name) || a.row.sample_id - b.row.sample_id;
  });
  return selected.map(({ row }) => row);
}

export function buildExportTreePreview(results: readonly EvalSampleResult[], threshold: number, categories: readonly ExportCategory[], mode: ExportMode, directory: string, summaryCsv: boolean) {
  return exportTreePreview(results, threshold, exportCategories, categories, mode, directory, summaryCsv);
}

export function buildSelectedExportTreePreview(results: readonly EvalSampleResult[], selectedIds: ReadonlySet<number>, threshold: number, mode: ExportMode, directory: string, summaryCsv: boolean) {
  return exportTreePreview(results.filter(row => selectedIds.has(row.sample_id)), threshold, allExportOutcomes, allExportOutcomes, mode, directory, summaryCsv);
}

function exportTreePreview<K extends Outcome>(results: readonly EvalSampleResult[], threshold: number, outcomes: readonly K[], categories: readonly K[], mode: ExportMode, directory: string, summaryCsv: boolean) {
  const categoryCounts = Object.fromEntries(outcomes.map(outcome => [outcome, { samples: 0, files: 0 }])) as Record<K, { samples: number; files: number }>;
  for (const row of results) {
    const outcome = sampleOutcome(row, threshold);
    if (!(outcome in categoryCounts)) continue;
    const category = categoryCounts[outcome as K];
    const mapped = row.channel_mapping.mapped_channels.length;
    category.samples++;
    category.files += mode === 'raw_all_channels' ? row.source_file_count : row.morphology === 'multi_channel_wav' ? Number(mapped > 0) : mapped;
  }
  let totalSamples = 0, totalFiles = 0;
  const lines: string[] = [];
  for (const category of outcomes) {
    const { samples, files } = categoryCounts[category];
    if (!categories.includes(category) || !samples) continue;
    totalSamples += samples;
    totalFiles += files;
    lines.push(`${category}\\  (${samples} 样本 · ${files} 个 WAV 文件)`);
  }
  if (summaryCsv) lines.push('summary.csv  (UTF-8 BOM)');
  if (!lines.length) lines.push('（无匹配的导出项）');
  return { categoryCounts, totalSamples, totalFiles, tree: [directory || '（未选择导出目录）', ...lines.map((line, i) => `${i === lines.length - 1 ? '└──' : '├──'} ${line}`)].join('\n') };
}

// Wire readers reject malformed or inconsistent replies before they enter workspace state.
export const record = (value: unknown): Record<string, unknown> | null => value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : null;
export const isText = (value: unknown): value is string => typeof value === 'string';
export const isId = (value: unknown): value is string => isText(value) && value.length > 0;
export const count = (value: unknown): value is number => typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
const positive = (value: unknown): value is number => count(value) && value > 0;
const nonnegative = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value) && value >= 0;
const bool = (value: unknown) => typeof value === 'boolean';
const nullable = (value: unknown, check: (value: unknown) => boolean) => value === null || check(value);
const oneOf = (value: unknown, choices: readonly string[]) => isText(value) && choices.includes(value);
const arrayOf = (value: unknown, check: (item: unknown) => boolean) => Array.isArray(value) && value.every(check);
const numericFields = (row: Record<string, unknown>, keys: readonly string[], check = count) => keys.every(key => check(row[key]));
export const errorRow = (value: unknown): value is EvalError => { const v = record(value); return !!v && isId(v.code) && isText(v.message); };
export const diagnosticRow = (value: unknown): value is DiagnosticRow => { const v = record(value); return !!v && isText(v.path) && isText(v.message); };
export const isJobPhase = (value: unknown): value is JobPhase => oneOf(value, ['running', 'cancelling', 'completed', 'cancelled', 'failed']);

function scanSummary(value: unknown): boolean {
  const v = record(value);
  return !!v && numericFields(v, ['total_samples', 'ok_samples', 'ng_samples', 'notlabel_samples', 'split_channels_samples', 'multi_channel_samples',
    'single_channel_samples', 'excluded_notlabel_samples', 'excluded_notlabel_files', 'ignored_files', 'corrupt_files']);
}

export function isScanSnapshot(value: unknown): value is ScanSnapshot {
  const v = record(value), config = record(v?.config), tool = record(v?.toolchain);
  return !!v && !!config && !!tool && isId(v.scan_id) && isId(v.dataset_dir) && bool(v.first_channel_only) && bool(v.exclude_notlabel)
    && isId(tool.toolchain_id) && isId(tool.execution_revision) && oneOf(tool.execution_mode, ['resident_process', 'oneshot_process'])
    && isId(config.config_id) && /^[1-9]\d*$/.test(config.config_id) && arrayOf(config.selected_channels, n => count(n) && n <= 65535)
    && count(config.analysis_window_offset_ms) && nonnegative(config.analysis_duration) && config.analysis_duration > 0 && bool(config.allow_incomplete_recording_analysis)
    && count(v.warning_count) && (v.phase === 'ready' ? scanSummary(v.summary) && v.error === null
      : v.phase === 'failed' ? nullable(v.summary, scanSummary) && errorRow(v.error) : v.phase === 'scanning' && v.summary === null && v.error === null);
}

export function isScanSample(value: unknown): value is ScanSample {
  const v = record(value), mapping = record(v?.channel_mapping);
  const channels = v?.channels;
  return !!v && !!mapping && positive(v.sample_id) && isText(v.name) && oneOf(v.true_label, ['OK', 'NG', 'NOTLABEL'])
    && oneOf(v.morphology, ['split_channels', 'multi_channel_wav', 'single_channel_wav']) && positive(v.source_file_count)
    && arrayOf(v.source_files, isText) && bool(v.source_files_truncated) && positive(v.sample_rate_hz) && count(v.audio_frames)
    && nullable(v.unready_reason, isText) && Array.isArray(channels) && channels.length > 0 && channels.every(channel => {
      const ch = record(channel);
      return !!ch && positive(ch.number) && count(ch.file_index) && ch.file_index < (v.source_file_count as number) && count(ch.wav_channel_index);
    }) && oneOf(mapping.strategy, ['matched_ch', 'ordinal_fallback']) && arrayOf(mapping.mapped_channels, channel => {
      const ch = record(channel);
      return !!ch && count(ch.source_channel_index) && ch.source_channel_index < channels.length && positive(ch.source_channel_number)
        && count(ch.config_channel) && count(ch.ai_channel_index);
    });
}

export function isEvalSampleResult(value: unknown): value is EvalSampleResult {
  if (!isScanSample(value)) return false;
  const v = record(value)!;
  return oneOf(v.status, ['ok', 'failed', 'pending']) && nullable(v.score, isProbability) && nullable(v.raw_passed, bool)
    && nullable(v.duration_ms, count) && nullable(v.message, isText) && nullable(v.window, window => {
      const w = record(window);
      return !!w && numericFields(w, ['window_start_frame', 'window_end_frame_exclusive'])
        && numericFields(w, ['window_start_sec', 'window_end_sec', 'effective_window_duration_ms'], nonnegative);
    });
}

export function readEvalPage<T>(value: unknown, check: (value: unknown) => value is T, offset: number): EvalPage<T> {
  const v = record(value);
  if (!v || v.offset !== offset || !count(v.total) || !Array.isArray(v.items) || !v.items.every(check)
    || v.next_offset !== offset + v.items.length || v.next_offset > v.total || v.has_more !== (v.next_offset < v.total)
    || (v.has_more && !v.items.length)) throw new Error('测试集评估分页回执无效。');
  return { items: v.items, total: v.total, offset, next_offset: v.next_offset, has_more: v.has_more };
}

export function isEvalJobStatus(value: unknown): value is EvalJobStatus {
  const v = record(value);
  return !!v && isId(v.job_id) && isId(v.scan_id) && isJobPhase(v.phase) && count(v.total_samples) && count(v.completed_samples)
    && count(v.succeeded_samples) && count(v.failed_samples) && count(v.pending_samples)
    && v.completed_samples === v.succeeded_samples + v.failed_samples && v.completed_samples + v.pending_samples === v.total_samples
    && count(v.elapsed_ms) && nullable(v.eta_ms, count) && nullable(v.current_sample_name, isText)
    && nullable(v.default_threshold, isProbability) && nullable(v.fatal_error, errorRow);
}

export function isPlaybackIdentity(value: unknown): value is PlaybackIdentity {
  const v = record(value);
  return !!v && isId(v.playback_id) && isId(v.job_id) && positive(v.sample_id) && count(v.channel_index);
}

export function isDatasetPlaybackStatus(value: unknown): value is DatasetPlaybackStatus {
  const v = record(value);
  if (!v) return false;
  if (v.phase === 'idle') return [v.playback_id, v.job_id, v.sample_id, v.channel_index, v.message, v.timing].every(field => field === null);
  return oneOf(v.phase, ['starting', 'playing', 'stopping', 'completed', 'stopped', 'failed']) && nullable(v.message, isText)
    && nullable(v.timing, timing => {
      const t = record(timing);
      return !!t && positive(t.source_sample_rate) && positive(t.device_sample_rate)
        && [t.source_frames, t.device_frames, t.copied_device_frames].every(n => isText(n) && /^\d{1,20}$/.test(n));
    }) && isPlaybackIdentity(v);
}
