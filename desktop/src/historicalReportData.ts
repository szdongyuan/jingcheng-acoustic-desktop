import { dictionary, finite } from './analysisData';

export type HistoricalReportMethod = 'records.report_models' | 'records.report_start' | 'records.report_status'
  | 'records.report_cancel' | 'records.report_rows';
export type HistoricalReportRequest = (method: HistoricalReportMethod, params: Record<string, unknown>) => Promise<unknown>;
export type HistoricalReportSave = (requestId: string) => Promise<{ cancelled: boolean }>;
export type ReportLabel = 'OK' | 'NG' | 'not_labeled';
export type ReportDetailKind = 'failure' | 'outlier';

export type ReportMetric = {
  key: string; label: string; unit: string; n: number;
  mean: number | null; std: number | null; min: number | null; max: number | null;
  p5: number | null; p50: number | null; p95: number | null;
  bins: number[]; counts: number[]; normalX: number[]; normalY: number[];
};

export type HistoricalReport = {
  generatedAt: string; total: number; valid: number; skipped: number; failed: number;
  labels: { ok: number; ng: number; unlabeled: number }; metrics: ReportMetric[]; failures: number; outliers: number;
  legacyCalibrationRecords: number | null;
};

export type ReportStatus = {
  phase: 'running' | 'complete' | 'failed' | 'cancelled'; processed: number; total: number | null;
  message: string; report: HistoricalReport | null;
};

export type ReportDetail = {
  id: string; date: string; model: string; barcode: string; channel: string;
  metric: string; value: number | null; unit: string; status: string; reason: string;
  label: string; labelSource: string; config: string;
};

type Page<T> = { entries: T[]; total: number };

function count(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

function nullableNumber(value: unknown): value is number | null {
  return value === null || finite(value);
}

function numbers(value: unknown, check: (value: unknown) => value is number): number[] | null {
  return Array.isArray(value) && value.every(check) ? value : null;
}

function ascending(values: number[]) {
  return values.every((value, index) => index === 0 || value > values[index - 1]);
}

function metric(raw: unknown): ReportMetric | null {
  const data = dictionary(raw);
  if (!data) return null;
  const { metric_key: key, metric_label: label, metric_unit: unit, n, mean, std, min, max, p5, p50, p95 } = data;
  if (typeof key !== 'string' || !key || typeof label !== 'string' || !label || typeof unit !== 'string' || !count(n)
    || !nullableNumber(mean) || !nullableNumber(std) || !nullableNumber(min) || !nullableNumber(max)
    || !nullableNumber(p5) || !nullableNumber(p50) || !nullableNumber(p95)) return null;
  const bins = numbers(data.histogram_bins, finite);
  const counts = numbers(data.histogram_counts, count);
  const normalX = numbers(data.normal_x, finite);
  const normalY = numbers(data.normal_y, finite);
  const histogram = bins && counts && bins.length >= 2 && bins.length === counts.length + 1 && ascending(bins);
  const normal = normalX && normalY && normalX.length >= 2 && normalX.length === normalY.length
    && ascending(normalX) && normalY.every(value => value >= 0);
  return { key, label, unit, n, mean, std, min, max, p5, p50, p95,
    bins: histogram ? bins : [], counts: histogram ? counts : [], normalX: normal ? normalX : [], normalY: normal ? normalY : [] };
}

function report(raw: unknown): HistoricalReport | null {
  const data = dictionary(raw);
  if (!data) return null;
  const { generated_at: generatedAt, total_records: total, valid_record_count: valid, skipped_record_count: skipped,
    failed_record_count: failed, label_counts, stats, failure_count: failures, outlier_count: outliers } = data;
  const labels = dictionary(label_counts);
  if (typeof generatedAt !== 'string' || !count(total) || !count(valid) || !count(skipped) || !count(failed)
    || !labels || !count(labels.ok) || !count(labels.ng) || !count(labels.not_labeled)
    || !count(failures) || !count(outliers) || !Array.isArray(stats)) return null;
  if (valid > total || skipped > total || failed > total || labels.ok + labels.ng + labels.not_labeled !== total) return null;
  const metrics: ReportMetric[] = [];
  const keys = new Set<string>();
  for (const rawMetric of stats) {
    const item = metric(rawMetric);
    if (!item || keys.has(item.key)) return null;
    keys.add(item.key);
    metrics.push(item);
  }
  const legacy = data.legacy_calibration_records;
  return { generatedAt, total, valid, skipped, failed, labels: { ok: labels.ok, ng: labels.ng, unlabeled: labels.not_labeled },
    metrics, failures, outliers, legacyCalibrationRecords: count(legacy) && legacy <= total ? legacy : null };
}

export function readReportStatus(raw: unknown, requestId: string): ReportStatus | null {
  const data = dictionary(raw);
  if (!data || data.request_id !== requestId) return null;
  const { phase, processed, total } = data;
  if ((phase !== 'running' && phase !== 'complete' && phase !== 'failed' && phase !== 'cancelled')
    || !count(processed) || (total !== null && (!count(total) || processed > total))) return null;
  const result = phase === 'complete' ? report(data.report) : null;
  if (phase === 'complete' && !result) return null;
  return { phase, processed, total, message: typeof data.message === 'string' ? data.message : '', report: result };
}

function pageOf(data: Record<string, unknown>, page: number, size: number, entries: unknown): entries is unknown[] {
  return data.page === page && data.page_size === size && count(data.total) && Array.isArray(entries) && entries.length <= size;
}

export function readReportModels(raw: unknown, page: number, size: number): Page<string> | null {
  const data = dictionary(raw);
  if (!data || !pageOf(data, page, size, data.models)) return null;
  const models = data.models;
  return models.every((value): value is string => typeof value === 'string' && !!value.trim()) && new Set(models).size === models.length
    ? { entries: models, total: data.total as number } : null;
}

function detailOf(raw: unknown): ReportDetail | null {
  const data = dictionary(raw);
  if (!data || typeof data.audio_data_id !== 'string' || !data.audio_data_id || typeof data.metric_label !== 'string'
    || typeof data.status !== 'string' || !nullableNumber(data.metric_value)) return null;
  const text = (key: string) => typeof data[key] === 'string' ? data[key] : '';
  return { id: data.audio_data_id, date: text('record_date'), model: text('product_model'), barcode: text('barcode'),
    channel: text('channel_label'), metric: data.metric_label, value: data.metric_value, unit: text('metric_unit'),
    status: data.status, reason: text('error_message'), label: text('label'), labelSource: text('label_source'), config: text('analyse_config') };
}

export function readReportDetails(raw: unknown, page: number, size: number, total: number): Page<ReportDetail> | null {
  const data = dictionary(raw);
  if (!data || data.total !== total || !pageOf(data, page, size, data.rows)) return null;
  const entries: ReportDetail[] = [];
  for (const row of data.rows) {
    const detail = detailOf(row);
    if (!detail) return null;
    entries.push(detail);
  }
  return { entries, total };
}

export function reportError(error: unknown) {
  const data = dictionary(error);
  return {
    code: typeof data?.code === 'string' ? data.code : '',
    message: typeof data?.message === 'string' && data.message ? data.message : typeof error === 'string' ? error : '无法联系统计服务。',
    unsent: data?.requestMayHaveBeenSent === false,
  };
}

export function localReportTime(value: string) {
  const local = value.replace('T', ' ');
  return local.length === 16 ? `${local}:00` : local;
}

const number = new Intl.NumberFormat('zh-CN', { maximumSignificantDigits: 6 });
export const reportNumber = (value: number | null) => value === null ? '—' : number.format(value);
