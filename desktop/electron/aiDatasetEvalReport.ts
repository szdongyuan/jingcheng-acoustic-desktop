import { randomBytes } from "node:crypto";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { pathToFileURL } from "node:url";
import { deflateRawSync } from "node:zlib";
import type { BrowserWindow as BrowserWindowType, session as ElectronSessionType } from "electron";
import { BackendError } from "./backend";

export type ReportFormat = "html" | "pdf" | "xlsx";

type Label = "OK" | "NG" | "NOTLABEL";
type SampleStatus = "pending" | "failed" | "ok";
type Prediction = "PENDING" | "FAILED" | "OK" | "NG";
type Outcome =
  | "NG_to_OK"
  | "OK_to_NG"
  | "FAILED"
  | "NOTLABEL_as_NG"
  | "TP_OK"
  | "TN_NG"
  | "NOTLABEL_as_OK"
  | "PENDING";

type MappedChannel = {
  source_channel_index: number;
  source_channel_number: number;
  config_channel: number;
  ai_channel_index: number;
};

type SampleRow = {
  sample_id: number;
  name: string;
  true_label: Label;
  morphology: "split_channels" | "multi_channel_wav" | "single_channel_wav";
  source_files: string[];
  source_file_count: number;
  sample_rate_hz: number;
  audio_frames: number;
  channel_mapping: {
    strategy: "matched_ch" | "ordinal_fallback";
    mapped_channels: MappedChannel[];
  };
  status: SampleStatus;
  score: number | null;
  raw_passed: boolean | null;
  window: {
    window_start_sec: number;
    window_end_sec: number;
    effective_window_duration_ms: number;
  } | null;
  duration_ms: number | null;
  message: string | null;
};

type ScanInfo = {
  scan_id: string;
  phase: string;
  dataset_dir: string;
  first_channel_only: boolean;
  exclude_notlabel: boolean;
  toolchain: {
    toolchain_id: string;
    execution_mode: "oneshot_process" | "resident_process";
  };
  config: {
    config_id: string;
    selected_channels: number[];
    analysis_window_offset_ms: number;
    analysis_duration: number;
    allow_incomplete_recording_analysis: boolean;
  };
  summary: {
    total_samples: number;
    ok_samples: number;
    ng_samples: number;
    notlabel_samples: number;
    split_channels_samples: number;
    multi_channel_samples: number;
    single_channel_samples: number;
    excluded_notlabel_samples: number;
    ignored_files: number;
    corrupt_files: number;
  } | null;
  warning_count: number;
};

type JobInfo = {
  job_id: string;
  scan_id: string;
  phase: string;
  default_threshold: number | null;
  total_samples: number;
  completed_samples: number;
  succeeded_samples: number;
  failed_samples: number;
  pending_samples: number;
  elapsed_ms: number;
};

export type EvalMetrics = {
  okOk: number;
  okNg: number;
  ngOk: number;
  ngNg: number;
  nlOk: number;
  nlNg: number;
  failedCount: number;
  pendingCount: number;
  accuracy: number | null;
  missRate: number | null;
  falsePositiveRate: number | null;
  ngRecall: number | null;
  ngPrecision: number | null;
  ngF1: number | null;
};

export type HistogramBin = {
  start: number;
  end: number;
  ok: number;
  ng: number;
  notlabel: number;
};

export type DatasetEvalReportModel = {
  generatedAt: string;
  job: JobInfo;
  scan: ScanInfo;
  toolchainName: string;
  configName: string;
  threshold: number;
  rows: SampleRow[];
  metrics: EvalMetrics;
  histogram: HistogramBin[];
  thresholdSweep: Array<{ threshold: number; tag: string; metrics: EvalMetrics }>;
};

const morphologyLabels: Record<SampleRow["morphology"], string> = {
  split_channels: "拆分通道",
  multi_channel_wav: "多声道 WAV",
  single_channel_wav: "单声道 WAV",
};

const outcomeLabels: Record<Outcome, string> = {
  NG_to_OK: "漏检 NG→OK",
  OK_to_NG: "误杀 OK→NG",
  NOTLABEL_as_NG: "未标注·判NG",
  NOTLABEL_as_OK: "未标注·判OK",
  FAILED: "推理失败",
  PENDING: "待推理",
  TP_OK: "正确放行 (OK)",
  TN_NG: "正确拦截 (NG)",
};

const severityOrder: Record<Outcome, number> = {
  NG_to_OK: 0,
  OK_to_NG: 1,
  FAILED: 2,
  NOTLABEL_as_NG: 3,
  NOTLABEL_as_OK: 4,
  TN_NG: 5,
  TP_OK: 6,
  PENDING: 7,
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function isProbability(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 && value <= 1;
}

export function predictSample(
  status: SampleStatus,
  score: number | null,
  rawPassed: boolean | null,
  threshold: number,
): Prediction {
  if (status === "pending") return "PENDING";
  if (status === "failed") return "FAILED";
  const passed = score === null ? rawPassed : isProbability(score) && isProbability(threshold) ? score >= threshold : null;
  return passed === true ? "OK" : passed === false ? "NG" : "FAILED";
}

export function classifyOutcome(truth: Label, prediction: Prediction): Outcome {
  if (prediction === "PENDING" || prediction === "FAILED") return prediction;
  if (truth === "OK") return prediction === "OK" ? "TP_OK" : "OK_to_NG";
  if (truth === "NG") return prediction === "OK" ? "NG_to_OK" : "TN_NG";
  return prediction === "OK" ? "NOTLABEL_as_OK" : "NOTLABEL_as_NG";
}

const safeRatio = (num: number, den: number): number | null => (den === 0 ? null : num / den);

export function computeMetrics(rows: readonly SampleRow[], threshold: number): EvalMetrics {
  const counts: Record<Outcome, number> = {
    TP_OK: 0,
    TN_NG: 0,
    OK_to_NG: 0,
    NG_to_OK: 0,
    NOTLABEL_as_OK: 0,
    NOTLABEL_as_NG: 0,
    FAILED: 0,
    PENDING: 0,
  };
  for (const row of rows) {
    const pred = predictSample(row.status, row.score, row.raw_passed, threshold);
    counts[classifyOutcome(row.true_label, pred)]++;
  }
  const {
    TP_OK: okOk,
    TN_NG: ngNg,
    OK_to_NG: okNg,
    NG_to_OK: ngOk,
    NOTLABEL_as_OK: nlOk,
    NOTLABEL_as_NG: nlNg,
    FAILED: failedCount,
    PENDING: pendingCount,
  } = counts;
  return {
    okOk,
    okNg,
    ngOk,
    ngNg,
    nlOk,
    nlNg,
    failedCount,
    pendingCount,
    accuracy: safeRatio(okOk + ngNg, okOk + okNg + ngOk + ngNg),
    missRate: safeRatio(ngOk, ngOk + ngNg),
    falsePositiveRate: safeRatio(okNg, okOk + okNg),
    ngRecall: safeRatio(ngNg, ngOk + ngNg),
    ngPrecision: safeRatio(ngNg, okNg + ngNg),
    ngF1: safeRatio(2 * ngNg, 2 * ngNg + okNg + ngOk),
  };
}

export function computeHistogram(rows: readonly SampleRow[]): HistogramBin[] {
  const bins: HistogramBin[] = Array.from({ length: 20 }, (_, i) => ({
    start: i / 20,
    end: (i + 1) / 20,
    ok: 0,
    ng: 0,
    notlabel: 0,
  }));
  for (const row of rows) {
    if (row.status !== "ok" || !isProbability(row.score)) continue;
    const bin = bins[Math.min(19, Math.floor(row.score * 20))];
    if (row.true_label === "OK") bin.ok++;
    else if (row.true_label === "NG") bin.ng++;
    else bin.notlabel++;
  }
  return bins;
}

function buildThresholdSweep(
  rows: readonly SampleRow[],
  threshold: number,
  defaultThreshold: number | null,
): Array<{ threshold: number; tag: string; metrics: EvalMetrics }> {
  const candidates = new Map<string, { threshold: number; tags: string[] }>();
  const add = (value: number, tag?: string) => {
    const rounded = Number(value.toFixed(4));
    const key = rounded.toFixed(4);
    const entry = candidates.get(key) ?? { threshold: rounded, tags: [] };
    if (tag && !entry.tags.includes(tag)) entry.tags.push(tag);
    candidates.set(key, entry);
  };
  for (const preset of [0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9]) add(preset);
  if (defaultThreshold !== null && isProbability(defaultThreshold)) add(defaultThreshold, "模型默认");
  add(threshold, "当前采用");
  return [...candidates.values()]
    .sort((a, b) => a.threshold - b.threshold)
    .map(({ threshold: value, tags }) => ({
      threshold: value,
      tag: tags.join(" / "),
      metrics: computeMetrics(rows, value),
    }));
}

function formatNowLocal(now = new Date()): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())} ${pad(now.getHours())}:${pad(now.getMinutes())}:${pad(now.getSeconds())}`;
}

export function suggestedReportFilename(toolchainName: string, now = new Date()): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}_${pad(now.getHours())}${pad(now.getMinutes())}`;
  const cleanName = toolchainName
    .replace(/[<>:"/\\|?*\x00-\x1f]/g, "_")
    .replace(/\s+/g, "_")
    .replace(/_+/g, "_")
    .replace(/^_|_$/g, "")
    .slice(0, 40);
  return `AI测试集评估报告_${cleanName || "模型"}_${stamp}.html`;
}

export function reportFormatFromPath(target: string): ReportFormat | null {
  const ext = path.extname(target).toLowerCase();
  if (ext === ".html" || ext === ".htm") return "html";
  if (ext === ".pdf") return "pdf";
  if (ext === ".xlsx") return "xlsx";
  return null;
}

export async function loadDatasetEvalReportModel(
  params: { jobId: string; threshold: number; toolchainName?: string; configName?: string },
  invoke: (method: string, args?: unknown) => Promise<unknown>,
  now = new Date(),
): Promise<DatasetEvalReportModel> {
  const rawJob = await invoke("ai.dataset_eval_status", { job_id: params.jobId });
  if (!isRecord(rawJob) || rawJob.job_id !== params.jobId || typeof rawJob.scan_id !== "string" || typeof rawJob.phase !== "string") {
    throw new BackendError("INVALID_REPLY", "无法读取测试集推理任务状态");
  }
  if (rawJob.phase === "running" || rawJob.phase === "cancelling") {
    throw new BackendError("EVAL_RUNNING", "推理任务尚未结束，请等待完成后再导出评估报告");
  }
  const job = rawJob as unknown as JobInfo;
  const rawScan = await invoke("ai.dataset_eval_scan_status", { scan_id: job.scan_id });
  if (!isRecord(rawScan) || rawScan.scan_id !== job.scan_id || rawScan.phase !== "ready" || typeof rawScan.dataset_dir !== "string") {
    throw new BackendError("INVALID_REPLY", "无法读取测试集扫描快照");
  }
  const scan = rawScan as unknown as ScanInfo;

  const allRows: SampleRow[] = [];
  let offset = 0;
  const pageLimit = 200;
  while (offset < job.total_samples) {
    const page = await invoke("ai.dataset_eval_results", { job_id: job.job_id, offset, limit: pageLimit });
    if (!isRecord(page) || !Array.isArray(page.items) || typeof page.next_offset !== "number") {
      throw new BackendError("INVALID_REPLY", "无法完整读取测试集推理样本结果");
    }
    allRows.push(...(page.items as SampleRow[]));
    if (!page.items.length || page.has_more === false) break;
    offset = page.next_offset;
  }

  const rows = scan.exclude_notlabel ? allRows.filter((row) => row.true_label !== "NOTLABEL") : allRows;
  const metrics = computeMetrics(rows, params.threshold);
  const histogram = computeHistogram(rows);
  const thresholdSweep = buildThresholdSweep(rows, params.threshold, job.default_threshold);
  const toolchainName = params.toolchainName?.trim() || scan.toolchain.toolchain_id;
  const configName = params.configName?.trim() || `配置 ${scan.config.config_id}`;

  return {
    generatedAt: formatNowLocal(now),
    job,
    scan,
    toolchainName,
    configName,
    threshold: params.threshold,
    rows,
    metrics,
    histogram,
    thresholdSweep,
  };
}

function escapeHtml(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function fmtPct(ratio: number | null): string {
  return ratio === null ? "—" : `${(ratio * 100).toFixed(2)}%`;
}

function fmtThreshold(value: number | null): string {
  if (value === null) return "未设置";
  const fixed = value.toFixed(2);
  return Number(fixed) === value ? fixed : String(Number(value.toFixed(4)));
}

function fmtDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "—";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const sec = ms / 1000;
  if (sec < 60) return `${sec.toFixed(1)} s`;
  const mins = Math.floor(sec / 60);
  const rem = Math.round(sec % 60);
  return `${mins} 分 ${rem} 秒`;
}

function mappingSummary(row: SampleRow): string {
  const base = row.channel_mapping.mapped_channels
    .map((ch) => `CH${ch.source_channel_number}→AI[${ch.ai_channel_index}]`)
    .join(", ");
  return (base || "—") + (row.channel_mapping.strategy === "ordinal_fallback" ? " (顺序)" : "");
}

function mappingSummaryHtml(row: SampleRow): string {
  const parts = row.channel_mapping.mapped_channels.map(
    (ch) => `<span class="nowrap">CH${ch.source_channel_number}→AI[${ch.ai_channel_index}]</span>`,
  );
  const base = parts.length ? parts.join(", ") : "—";
  return base + (row.channel_mapping.strategy === "ordinal_fallback" ? ' <span class="nowrap">(顺序)</span>' : "");
}

function sortedRowsBySeverity(rows: readonly SampleRow[], threshold: number): Array<{ row: SampleRow; pred: Prediction; outcome: Outcome }> {
  return rows
    .map((row) => {
      const pred = predictSample(row.status, row.score, row.raw_passed, threshold);
      const outcome = classifyOutcome(row.true_label, pred);
      const dist = row.status === "ok" && isProbability(row.score) ? Math.abs(row.score - threshold) : -1;
      return { row, pred, outcome, dist };
    })
    .sort(
      (a, b) =>
        severityOrder[a.outcome] - severityOrder[b.outcome] ||
        b.dist - a.dist ||
        a.row.name.localeCompare(b.row.name) ||
        a.row.sample_id - b.row.sample_id,
    );
}

function renderHistogramSvg(bins: readonly HistogramBin[], threshold: number, showNotlabel: boolean): string {
  const width = 660;
  const height = 196;
  const left = 40;
  const right = 642;
  const top = 26;
  const bottom = 166;
  const plotW = right - left;
  const plotH = bottom - top;
  const rawMax = Math.max(1, ...bins.map((b) => Math.max(b.ok, b.ng, showNotlabel ? b.notlabel : 0)));
  const ySteps = rawMax <= 3 ? rawMax : 4;
  const axisMax = rawMax <= 3 ? rawMax : Math.ceil(rawMax / 4) * 4;
  const binW = plotW / bins.length;
  const seriesCount = showNotlabel ? 3 : 2;
  const barW = Math.max(2, (binW - 4) / seriesCount);
  const colors = ["#15803d", "#dc2626", "#64748b"];

  const gridLines: string[] = [];
  for (let i = 0; i <= ySteps; i++) {
    const y = Number((bottom - (plotH * i) / ySteps).toFixed(1));
    const label = Math.round((axisMax * i) / ySteps);
    gridLines.push(
      `<line x1="${left}" y1="${y}" x2="${right}" y2="${y}" stroke="#e2e8f0" stroke-width="1" />` +
        `<text x="${left - 6}" y="${y + 3.5}" text-anchor="end" fill="#475569" font-size="10">${label}</text>`,
    );
  }

  const bars: string[] = [];
  bins.forEach((bin, idx) => {
    const values = showNotlabel ? [bin.ok, bin.ng, bin.notlabel] : [bin.ok, bin.ng];
    values.forEach((val, s) => {
      if (val <= 0) return;
      const h = Number(((val * plotH) / axisMax).toFixed(1));
      const x = Number((left + idx * binW + 2 + s * barW).toFixed(1));
      const y = Number((bottom - h).toFixed(1));
      bars.push(`<rect x="${x}" y="${y}" width="${Math.max(1.5, Number((barW - 0.8).toFixed(1)))}" height="${h}" fill="${colors[s]}" rx="1" />`);
    });
  });

  const xTicks: string[] = [];
  for (let i = 0; i <= 5; i++) {
    const x = Number((left + (i * plotW) / 5).toFixed(1));
    xTicks.push(`<text x="${x}" y="${bottom + 16}" text-anchor="middle" fill="#475569" font-size="10">${(i / 5).toFixed(2)}</text>`);
  }

  const thX = Number((left + Math.max(0, Math.min(1, threshold)) * plotW).toFixed(1));
  const pillW = 74;
  const pillX = Number(Math.min(right - pillW, Math.max(left, thX - pillW / 2)).toFixed(1));
  return `<svg viewBox="0 0 ${width} ${height}" width="100%" height="196" role="img" aria-label="AI 合格分数分布直方图">
    ${gridLines.join("\n    ")}
    ${bars.join("\n    ")}
    <line x1="${left}" y1="${bottom}" x2="${right}" y2="${bottom}" stroke="#94a3b8" stroke-width="1" />
    <line x1="${thX}" y1="${top - 5}" x2="${thX}" y2="${bottom}" stroke="#1d5fd6" stroke-width="2" stroke-dasharray="5,3" />
    <rect x="${pillX}" y="3" width="${pillW}" height="17" rx="4" fill="#eff6ff" stroke="#93c5fd" stroke-width="1" />
    <text x="${Number((pillX + pillW / 2).toFixed(1))}" y="14.5" text-anchor="middle" fill="#1d4ed8" font-size="10" font-weight="700">阈值 ${fmtThreshold(threshold)}</text>
    ${xTicks.join("\n    ")}
  </svg>`;
}

const REPORT_CSS = `
  * { box-sizing: border-box; }
  body { margin: 0; padding: 24px; font-family: "Microsoft YaHei", "PingFang SC", system-ui, sans-serif; color: #152033; background: #f8fafc; font-size: 12px; line-height: 1.5; }
  main { max-width: 1180px; margin: 0 auto; background: #ffffff; border: 1px solid #d4dce6; border-radius: 8px; padding: 24px 28px; }
  header.report-head { display: flex; flex-wrap: wrap; justify-content: space-between; align-items: flex-end; gap: 12px; border-bottom: 2px solid #1d5fd6; padding-bottom: 12px; margin-bottom: 18px; }
  header.report-head h1 { margin: 0; font-size: 20px; color: #0f172a; }
  header.report-head .sub { color: #526075; font-size: 12px; margin-top: 4px; }
  .meta-badge { display: inline-block; padding: 3px 9px; border-radius: 4px; background: #e8f0fe; color: #174da7; font-weight: 600; font-size: 11px; white-space: nowrap; }
  h2 { margin: 20px 0 8px; font-size: 14px; color: #0f172a; border-left: 3px solid #1d5fd6; padding-left: 8px; }
  .kpi-grid { display: grid; grid-template-columns: repeat(5, minmax(0, 1fr)); gap: 10px; margin: 12px 0 16px; }
  .kpi-card { border: 1px solid #d4dce6; border-radius: 6px; padding: 10px 12px; background: #fbfdff; display: flex; flex-direction: column; justify-content: space-between; }
  .kpi-card > span { display: block; color: #526075; font-size: 11px; white-space: nowrap; }
  .kpi-card strong { display: block; font-size: 19px; line-height: 1.25; margin: 4px 0 3px; font-variant-numeric: tabular-nums; white-space: nowrap; }
  .kpi-card strong.kpi-dual { font-size: 15px; line-height: 1.5; }
  .kpi-card small { color: #64748b; font-size: 11px; line-height: 1.4; }
  .kpi-ok strong { color: #15803d; }
  .kpi-ng strong { color: #dc2626; }
  .kpi-warn strong { color: #b45309; }
  .nowrap { white-space: nowrap; }
  .two-col { display: grid; grid-template-columns: minmax(275px, 1fr) minmax(360px, 1.48fr); gap: 14px; align-items: stretch; }
  .box { border: 1px solid #d4dce6; border-radius: 6px; padding: 12px 14px; background: #ffffff; }
  .box h3 { margin: 0 0 8px; font-size: 13px; color: #1e293b; }
  table { width: 100%; border-collapse: collapse; font-size: 11.5px; font-variant-numeric: tabular-nums; }
  table.fixed-table { table-layout: fixed; }
  table.detail-table { font-size: 11px; }
  table.detail-table th, table.detail-table td { padding: 5px 5px; }
  thead { display: table-header-group; }
  th, td { border: 1px solid #dce4ee; padding: 6px 7px; text-align: left; vertical-align: top; }
  th { background: #f1f5f9; color: #334155; font-weight: 700; white-space: nowrap; }
  tbody tr:nth-child(even) td { background: #fafbfd; }
  .meta-table th { width: 126px; }
  .matrix th, .matrix td { text-align: center; padding: 8px; }
  .col-nowrap { white-space: nowrap; }
  .col-num { text-align: right; white-space: nowrap; }
  .cell-break { word-break: break-all; }
  .tone-ok { color: #15803d; font-weight: 700; }
  .tone-ng { color: #dc2626; font-weight: 700; }
  .tone-warn { color: #b45309; font-weight: 700; }
  .tone-muted { color: #64748b; }
  .row-highlight td { background: #eff6ff !important; font-weight: 600; }
  .legend { display: flex; flex-wrap: wrap; gap: 12px; margin-top: 6px; color: #475569; font-size: 11px; }
  .swatch { display: inline-block; width: 10px; height: 10px; border-radius: 2px; margin-right: 4px; vertical-align: -1px; }
  .path-note { display: block; color: #64748b; font-size: 10.5px; word-break: break-all; margin-top: 2px; font-weight: 400; }
  @media print {
    body { background: #ffffff; padding: 0; }
    main { border: 0; padding: 0; max-width: none; }
    .kpi-card, .box, tr { break-inside: avoid; }
    h2 { break-after: avoid; }
  }
`;

export function renderDatasetEvalHtml(model: DatasetEvalReportModel): string {
  const { job, scan, metrics: m, threshold, toolchainName, configName } = model;
  const showNotlabel = !scan.exclude_notlabel && (m.nlOk + m.nlNg > 0);
  const allSorted = sortedRowsBySeverity(model.rows, threshold);
  const focusRows = allSorted.filter(({ outcome }) => outcome === "NG_to_OK" || outcome === "OK_to_NG" || outcome === "FAILED");
  const modeLabel = scan.toolchain.execution_mode === "resident_process" ? "常驻进程" : "单次进程";
  const channelsLabel = scan.config.selected_channels.map((ch) => `CH${ch + 1}`).join(", ");
  const labeledTotal = m.okOk + m.okNg + m.ngOk + m.ngNg;

  const focusSection =
    focusRows.length > 0
      ? `<section>
      <h2>重点排查清单：漏检 / 误杀 / 推理失败 (${focusRows.length} 条)</h2>
      <table class="fixed-table">
        <colgroup>
          <col style="width: 38px">
          <col style="width: 22%">
          <col style="width: 64px">
          <col style="width: 66px">
          <col style="width: 62px">
          <col style="width: 96px">
          <col style="width: 17%">
          <col>
        </colgroup>
        <thead><tr><th>#</th><th>样本名称</th><th>真实标签</th><th>合格分数</th><th>AI 判定</th><th>分类结果</th><th>通道映射</th><th>原始文件 / 诊断</th></tr></thead>
        <tbody>
          ${focusRows
            .map(({ row, pred, outcome }) => {
              const cls = outcome === "NG_to_OK" || outcome === "FAILED" ? "tone-ng" : "tone-warn";
              return `<tr>
              <td class="col-nowrap">${row.sample_id}</td>
              <td class="cell-break"><strong>${escapeHtml(row.name)}</strong></td>
              <td class="col-nowrap">${escapeHtml(row.true_label)}</td>
              <td class="col-nowrap">${row.score === null ? "—" : fmtThreshold(row.score)}</td>
              <td class="col-nowrap ${pred === "OK" ? "tone-ok" : "tone-ng"}">${escapeHtml(pred)}</td>
              <td class="col-nowrap ${cls}">${escapeHtml(outcomeLabels[outcome])}</td>
              <td>${mappingSummaryHtml(row)}</td>
              <td class="cell-break">${escapeHtml(row.source_files[0] ?? "—")}${row.source_file_count > 1 ? ` <span class="nowrap">(+${row.source_file_count - 1})</span>` : ""}${row.message ? `<span class="path-note">${escapeHtml(row.message)}</span>` : ""}</td>
            </tr>`;
            })
            .join("\n          ")}
        </tbody>
      </table>
    </section>`
      : `<section><h2>重点排查清单</h2><p class="tone-ok">当前阈值 (${fmtThreshold(threshold)}) 下无漏检、误杀或失败样本。</p></section>`;

  return `<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>AI 模型测试集推理评估报告 - ${escapeHtml(toolchainName)}</title>
  <style>${REPORT_CSS}</style>
</head>
<body>
  <main>
    <header class="report-head">
      <div>
        <h1>AI 模型测试集推理评估报告</h1>
        <div class="sub">模型：<strong>${escapeHtml(toolchainName)}</strong> (${escapeHtml(scan.toolchain.toolchain_id)}) · 生成时间：${escapeHtml(model.generatedAt)}</div>
      </div>
      <span class="meta-badge">采用合格阈值：${fmtThreshold(threshold)}${job.default_threshold !== null ? `（模型默认 ${fmtThreshold(job.default_threshold)}）` : ""}</span>
    </header>

    <section class="kpi-grid" aria-label="核心评估指标">
      <div class="kpi-card kpi-ok"><span>总体准确率 (Accuracy)</span><strong>${fmtPct(m.accuracy)}</strong><small><span class="nowrap">${m.okOk + m.ngNg} / ${labeledTotal}</span> <span class="nowrap">有标签正确</span></small></div>
      <div class="kpi-card kpi-ng"><span>漏检 NG→OK</span><strong>${m.ngOk}</strong><small><span class="nowrap">漏检率 ${fmtPct(m.missRate)}</span> <span class="nowrap">（共 ${m.ngOk + m.ngNg} NG）</span></small></div>
      <div class="kpi-card kpi-warn"><span>误杀 OK→NG</span><strong>${m.okNg}</strong><small><span class="nowrap">误杀率 ${fmtPct(m.falsePositiveRate)}</span> <span class="nowrap">（共 ${m.okOk + m.okNg} OK）</span></small></div>
      <div class="kpi-card"><span>NG 召回率 / 精确率</span><strong class="kpi-dual">${fmtPct(m.ngRecall)} / ${fmtPct(m.ngPrecision)}</strong><small><span class="nowrap">NG F1：${m.ngF1 === null ? "—" : m.ngF1.toFixed(4)}</span></small></div>
      <div class="kpi-card"><span>总样本 / 耗时</span><strong>${model.rows.length}</strong><small><span class="nowrap">耗时 ${fmtDuration(job.elapsed_ms)}</span> · <span class="nowrap">失败 ${m.failedCount}</span> · <span class="nowrap">未标注 ${m.nlOk + m.nlNg}</span></small></div>
    </section>

    <section>
      <h2>评估配置与测试集概览</h2>
      <table class="meta-table">
        <tbody>
          <tr><th>AI 工具链</th><td>${escapeHtml(toolchainName)}（ID: <code>${escapeHtml(scan.toolchain.toolchain_id)}</code> · ${modeLabel}）</td><th>复用检测配置</th><td>${escapeHtml(configName)}（ID: ${escapeHtml(scan.config.config_id)}）</td></tr>
          <tr><th>分析窗口与通道</th><td>起点 ${scan.config.analysis_window_offset_ms} ms · 时长 ${scan.config.analysis_duration} s · 配置通道 ${escapeHtml(channelsLabel)}${scan.first_channel_only ? "（仅送第 1 通道）" : ""}</td><th>判定阈值</th><td>当前采用 <strong>${fmtThreshold(threshold)}</strong> · 模型默认 ${fmtThreshold(job.default_threshold)} · <span class="nowrap">不完整分析：${scan.config.allow_incomplete_recording_analysis ? "允许" : "拒绝"}</span></td></tr>
          <tr><th>测试集根目录</th><td colspan="3" class="cell-break">${escapeHtml(scan.dataset_dir)}</td></tr>
          <tr><th>扫描样本构成</th><td colspan="3">总计 ${scan.summary?.total_samples ?? model.rows.length} 样本（OK ${scan.summary?.ok_samples ?? m.okOk + m.okNg} · NG ${scan.summary?.ng_samples ?? m.ngOk + m.ngNg} · NOTLABEL ${scan.summary?.notlabel_samples ?? m.nlOk + m.nlNg}${scan.exclude_notlabel ? "，本次已排除 NOTLABEL" : ""}） · 拆分通道 ${scan.summary?.split_channels_samples ?? 0} / 多声道 ${scan.summary?.multi_channel_samples ?? 0} / 单声道 ${scan.summary?.single_channel_samples ?? 0} · 扫描警告 ${scan.warning_count} 条</td></tr>
        </tbody>
      </table>
    </section>

    <section class="two-col" style="margin-top: 16px;">
      <div class="box">
        <h3>2×2 混淆矩阵（有标签已完成样本）</h3>
        <table class="matrix">
          <thead><tr><th>真实 \\ 预测</th><th>预测 OK</th><th>预测 NG</th><th>合计</th></tr></thead>
          <tbody>
            <tr><th>真实 OK</th><td class="tone-ok">${m.okOk}<br><small>正确放行</small></td><td class="tone-warn">${m.okNg}<br><small>误杀 OK→NG</small></td><td>${m.okOk + m.okNg}</td></tr>
            <tr><th>真实 NG</th><td class="tone-ng">${m.ngOk}<br><small>漏检 NG→OK</small></td><td class="tone-ok">${m.ngNg}<br><small>正确拦截</small></td><td>${m.ngOk + m.ngNg}</td></tr>
            <tr><th>合计</th><td>${m.okOk + m.ngOk}</td><td>${m.okNg + m.ngNg}</td><td>${labeledTotal}</td></tr>
          </tbody>
        </table>
        <div class="legend" style="margin-top: 8px;"><span>推理任务状态：${escapeHtml(job.phase)}</span><span>待推理：${m.pendingCount}</span><span>推理失败：${m.failedCount}</span></div>
      </div>
      <div class="box">
        <h3>AI 合格分数 20 区间分布（0.00–1.00）</h3>
        ${renderHistogramSvg(model.histogram, threshold, showNotlabel)}
        <div class="legend">
          <span><i class="swatch" style="background:#15803d"></i>真实 OK</span>
          <span><i class="swatch" style="background:#dc2626"></i>真实 NG</span>
          ${showNotlabel ? '<span><i class="swatch" style="background:#64748b"></i>NOTLABEL</span>' : ""}
          <span>蓝色虚线：采用阈值 ${fmtThreshold(threshold)}</span>
        </div>
      </div>
    </section>

    <section>
      <h2>不同合格阈值敏感度对比</h2>
      <table>
        <thead><tr><th>合格阈值</th><th>标记</th><th>总体准确率</th><th>漏检数 (NG→OK)</th><th>漏检率</th><th>误杀数 (OK→NG)</th><th>误杀率</th><th>NG 召回率</th><th>NG 精确率</th><th>NG F1-Score</th></tr></thead>
        <tbody>
          ${model.thresholdSweep
            .map(({ threshold: th, tag, metrics: sm }) => {
              const active = Math.abs(th - threshold) < 1e-6;
              return `<tr${active ? ' class="row-highlight"' : ""}>
              <td class="col-nowrap">${fmtThreshold(th)}</td>
              <td class="col-nowrap">${escapeHtml(tag || "—")}</td>
              <td class="col-nowrap">${fmtPct(sm.accuracy)}</td>
              <td class="col-nowrap ${sm.ngOk > 0 ? "tone-ng" : ""}">${sm.ngOk}</td>
              <td class="col-nowrap">${fmtPct(sm.missRate)}</td>
              <td class="col-nowrap ${sm.okNg > 0 ? "tone-warn" : ""}">${sm.okNg}</td>
              <td class="col-nowrap">${fmtPct(sm.falsePositiveRate)}</td>
              <td class="col-nowrap">${fmtPct(sm.ngRecall)}</td>
              <td class="col-nowrap">${fmtPct(sm.ngPrecision)}</td>
              <td class="col-nowrap">${sm.ngF1 === null ? "—" : sm.ngF1.toFixed(4)}</td>
            </tr>`;
            })
            .join("\n          ")}
        </tbody>
      </table>
    </section>

    ${focusSection}

    <section>
      <h2>全部样本推理明细 (${allSorted.length} 条)</h2>
      <table class="fixed-table detail-table">
        <colgroup>
          <col style="width: 4%">
          <col style="width: 27%">
          <col style="width: 9.5%">
          <col style="width: 8%">
          <col style="width: 6%">
          <col style="width: 6.5%">
          <col style="width: 12.5%">
          <col style="width: 10.5%">
          <col style="width: 5.5%">
          <col style="width: 10.5%">
        </colgroup>
        <thead><tr><th>#</th><th>样本名称 / 路径</th><th>形态</th><th>标签</th><th>分数</th><th>判定</th><th>分类结果</th><th>采样 / 分析窗</th><th>耗时</th><th>通道映射</th></tr></thead>
        <tbody>
          ${allSorted
            .map(({ row, pred, outcome }) => {
              const cls =
                outcome === "NG_to_OK" || outcome === "FAILED"
                  ? "tone-ng"
                  : outcome === "OK_to_NG"
                    ? "tone-warn"
                    : outcome === "TP_OK" || outcome === "TN_NG"
                      ? "tone-ok"
                      : "tone-muted";
              const winText = row.window
                ? `${row.window.window_start_sec.toFixed(2)}–${row.window.window_end_sec.toFixed(2)}s`
                : "—";
              return `<tr>
              <td class="col-nowrap">${row.sample_id}</td>
              <td class="cell-break"><strong>${escapeHtml(row.name)}</strong><span class="path-note">${escapeHtml(row.source_files[0] ?? "")}${row.source_file_count > 1 ? ` (+${row.source_file_count - 1})` : ""}</span></td>
              <td class="col-nowrap">${escapeHtml(morphologyLabels[row.morphology] ?? row.morphology)}</td>
              <td class="col-nowrap">${escapeHtml(row.true_label)}</td>
              <td class="col-nowrap">${row.score === null ? "—" : fmtThreshold(row.score)}</td>
              <td class="col-nowrap">${escapeHtml(pred)}</td>
              <td class="${cls}"><span class="nowrap">${escapeHtml(outcomeLabels[outcome])}</span>${row.message ? `<span class="path-note">${escapeHtml(row.message)}</span>` : ""}</td>
              <td><span class="nowrap">${row.sample_rate_hz} Hz</span><span class="path-note nowrap">${winText === "—" ? "分析窗 —" : `窗 ${winText}`}</span></td>
              <td class="col-nowrap">${row.duration_ms === null ? "—" : `${row.duration_ms} ms`}</td>
              <td>${mappingSummaryHtml(row)}</td>
            </tr>`;
            })
            .join("\n          ")}
        </tbody>
      </table>
    </section>
  </main>
</body>
</html>
`;
}

// --- Zero-dependency Office Open XML (.xlsx) builder ---

type CellValue = string | number | null | undefined;
type WorksheetSpec = {
  name: string;
  colWidths: number[];
  rows: CellValue[][];
  rowStyles?: ReadonlyMap<number, number>;
  freezeHeaderRow?: boolean;
};

function needsFormulaGuard(text: string): boolean {
  const trimmed = text.replace(/^[\t\r\n ]+/, "");
  return trimmed.length > 0 && ["=", "+", "-", "@"].includes(trimmed[0]);
}

function escapeXml(text: string): string {
  // Strip XML 1.0 invalid control characters (except \t, \n, \r).
  const sanitized = text.replace(/[\x00-\x08\x0b\x0c\x0e-\x1f]/g, "");
  return sanitized
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&apos;");
}

function columnLetters(colIndexZeroBased: number): string {
  let n = colIndexZeroBased + 1;
  let letters = "";
  while (n > 0) {
    const rem = (n - 1) % 26;
    letters = String.fromCharCode(65 + rem) + letters;
    n = Math.floor((n - 1) / 26);
  }
  return letters;
}

function buildWorksheetXml(sheet: WorksheetSpec): string {
  const viewsXml = sheet.freezeHeaderRow
    ? `<sheetViews><sheetView workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/></sheetView></sheetViews>`
    : "";
  const colsXml = `<cols>${sheet.colWidths
    .map((w, i) => `<col min="${i + 1}" max="${i + 1}" width="${w}" customWidth="1"/>`)
    .join("")}</cols>`;
  const rowsXml = sheet.rows
    .map((row, rIdx) => {
      const rNum = rIdx + 1;
      const styleId = sheet.rowStyles?.get(rIdx) ?? (rIdx === 0 ? 1 : 0);
      const styleAttr = styleId > 0 ? ` s="${styleId}"` : "";
      const cells = row
        .map((cell, cIdx) => {
          const ref = `${columnLetters(cIdx)}${rNum}`;
          if (cell === null || cell === undefined || cell === "") {
            return styleId > 0 ? `<c r="${ref}"${styleAttr}/>` : "";
          }
          if (typeof cell === "number" && Number.isFinite(cell)) {
            return `<c r="${ref}"${styleAttr}><v>${cell}</v></c>`;
          }
          const raw = String(cell);
          const safe = needsFormulaGuard(raw) ? `'${raw}` : raw;
          return `<c r="${ref}" t="inlineStr"${styleAttr}><is><t xml:space="preserve">${escapeXml(safe)}</t></is></c>`;
        })
        .filter(Boolean)
        .join("");
      return `<row r="${rNum}">${cells}</row>`;
    })
    .join("");
  return (
    `<?xml version="1.0" encoding="UTF-8" standalone="yes"?>` +
    `<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">${viewsXml}${colsXml}<sheetData>${rowsXml}</sheetData></worksheet>`
  );
}

const crcTable = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    table[i] = c >>> 0;
  }
  return table;
})();

function crc32(buf: Buffer): number {
  let crc = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    crc = crcTable[(crc ^ buf[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function zipEntries(entries: Array<{ name: string; content: string | Buffer }>): Buffer {
  const localParts: Buffer[] = [];
  const centralParts: Buffer[] = [];
  let offset = 0;

  for (const entry of entries) {
    const nameBuf = Buffer.from(entry.name, "utf8");
    const rawBuf = typeof entry.content === "string" ? Buffer.from(entry.content, "utf8") : entry.content;
    const compressed = deflateRawSync(rawBuf);
    const checksum = crc32(rawBuf);

    const localHeader = Buffer.alloc(30);
    localHeader.writeUInt32LE(0x04034b50, 0);
    localHeader.writeUInt16LE(20, 4);
    localHeader.writeUInt16LE(0x0800, 6); // UTF-8 filename flag
    localHeader.writeUInt16LE(8, 8); // deflate
    localHeader.writeUInt16LE(0, 10);
    localHeader.writeUInt16LE(0x21, 12);
    localHeader.writeUInt32LE(checksum, 14);
    localHeader.writeUInt32LE(compressed.length, 18);
    localHeader.writeUInt32LE(rawBuf.length, 22);
    localHeader.writeUInt16LE(nameBuf.length, 26);
    localHeader.writeUInt16LE(0, 28);

    const centralHeader = Buffer.alloc(46);
    centralHeader.writeUInt32LE(0x02014b50, 0);
    centralHeader.writeUInt16LE(20, 4);
    centralHeader.writeUInt16LE(20, 6);
    centralHeader.writeUInt16LE(0x0800, 8);
    centralHeader.writeUInt16LE(8, 10);
    centralHeader.writeUInt16LE(0, 12);
    centralHeader.writeUInt16LE(0x21, 14);
    centralHeader.writeUInt32LE(checksum, 16);
    centralHeader.writeUInt32LE(compressed.length, 20);
    centralHeader.writeUInt32LE(rawBuf.length, 24);
    centralHeader.writeUInt16LE(nameBuf.length, 28);
    centralHeader.writeUInt16LE(0, 30);
    centralHeader.writeUInt16LE(0, 32);
    centralHeader.writeUInt16LE(0, 34);
    centralHeader.writeUInt16LE(0, 36);
    centralHeader.writeUInt32LE(0, 38);
    centralHeader.writeUInt32LE(offset, 42);

    localParts.push(localHeader, nameBuf, compressed);
    centralParts.push(centralHeader, nameBuf);
    offset += localHeader.length + nameBuf.length + compressed.length;
  }

  const centralDir = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(0, 4);
  eocd.writeUInt16LE(0, 6);
  eocd.writeUInt16LE(entries.length, 8);
  eocd.writeUInt16LE(entries.length, 10);
  eocd.writeUInt32LE(centralDir.length, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20);

  return Buffer.concat([...localParts, centralDir, eocd]);
}

export function buildDatasetEvalXlsx(model: DatasetEvalReportModel): Buffer {
  const { job, scan, metrics: m, threshold, toolchainName, configName } = model;
  const allSorted = sortedRowsBySeverity(model.rows, threshold);
  const focusRows = allSorted.filter(({ outcome }) => outcome === "NG_to_OK" || outcome === "OK_to_NG" || outcome === "FAILED");
  const modeLabel = scan.toolchain.execution_mode === "resident_process" ? "常驻进程" : "单次进程";
  const channelsLabel = scan.config.selected_channels.map((ch) => `CH${ch + 1}`).join(", ");

  const overviewRows: CellValue[][] = [];
  const overviewStyles = new Map<number, number>();
  const pushOverview = (row: CellValue[], styleId = 0) => {
    if (styleId > 0) overviewStyles.set(overviewRows.length, styleId);
    overviewRows.push(row);
  };

  pushOverview(["项目", "内容", "补充说明"], 1);
  pushOverview(["报告生成时间", model.generatedAt, `任务状态: ${job.phase}`]);
  pushOverview(["AI 工具链", toolchainName, `ID: ${scan.toolchain.toolchain_id} (${modeLabel})`]);
  pushOverview(["复用检测配置", configName, `ID: ${scan.config.config_id} · 通道: ${channelsLabel}${scan.first_channel_only ? " (仅第1通道)" : ""}`]);
  pushOverview(["分析窗口", `起点 ${scan.config.analysis_window_offset_ms} ms / 时长 ${scan.config.analysis_duration} s`, `不完整录音分析: ${scan.config.allow_incomplete_recording_analysis ? "允许" : "拒绝"}`]);
  pushOverview(["测试集目录", scan.dataset_dir, scan.exclude_notlabel ? "已排除 NOTLABEL 样本" : "包含 NOTLABEL 样本"]);
  pushOverview(["采用合格阈值", threshold, `模型默认阈值: ${fmtThreshold(job.default_threshold)}`]);
  pushOverview(["推理总耗时", fmtDuration(job.elapsed_ms), `总样本 ${model.rows.length} · 成功 ${job.succeeded_samples} · 失败 ${job.failed_samples}`]);
  pushOverview([]);

  pushOverview(["核心评估指标", "数值", "样本计数说明"], 1);
  pushOverview(["总体准确率 (Accuracy)", fmtPct(m.accuracy), `${m.okOk + m.ngNg} / ${m.okOk + m.okNg + m.ngOk + m.ngNg}`]);
  pushOverview(["漏检数 / 漏检率 (NG→OK)", m.ngOk, `漏检率 ${fmtPct(m.missRate)}（真实 NG 共 ${m.ngOk + m.ngNg}）`], m.ngOk > 0 ? 3 : 0);
  pushOverview(["误杀数 / 误杀率 (OK→NG)", m.okNg, `误杀率 ${fmtPct(m.falsePositiveRate)}（真实 OK 共 ${m.okOk + m.okNg}）`], m.okNg > 0 ? 4 : 0);
  pushOverview(["NG 检出召回率 (Recall)", fmtPct(m.ngRecall), `正确拦截 NG: ${m.ngNg}`]);
  pushOverview(["NG 检出精确率 (Precision)", fmtPct(m.ngPrecision), `预测 NG 总数: ${m.okNg + m.ngNg}`]);
  pushOverview(["NG F1-Score", m.ngF1 === null ? "—" : Number(m.ngF1.toFixed(4)), `未标注: OK ${m.nlOk} / NG ${m.nlNg} · 失败 ${m.failedCount}`]);
  pushOverview([]);

  pushOverview(["2×2 混淆矩阵", "预测 OK", "预测 NG", "合计"], 1);
  pushOverview(["真实 OK", m.okOk, m.okNg, m.okOk + m.okNg]);
  pushOverview(["真实 NG", m.ngOk, m.ngNg, m.ngOk + m.ngNg]);
  pushOverview(["合计", m.okOk + m.ngOk, m.okNg + m.ngNg, m.okOk + m.okNg + m.ngOk + m.ngNg]);
  pushOverview([]);

  pushOverview(["多阈值敏感度对比", "标记", "总体准确率", "漏检数 (NG→OK)", "漏检率", "误杀数 (OK→NG)", "误杀率", "NG F1-Score"], 1);
  for (const { threshold: th, tag, metrics: sm } of model.thresholdSweep) {
    const active = Math.abs(th - threshold) < 1e-6;
    pushOverview(
      [
        th,
        tag || "—",
        fmtPct(sm.accuracy),
        sm.ngOk,
        fmtPct(sm.missRate),
        sm.okNg,
        fmtPct(sm.falsePositiveRate),
        sm.ngF1 === null ? "—" : Number(sm.ngF1.toFixed(4)),
      ],
      active ? 2 : 0,
    );
  }
  pushOverview([]);

  pushOverview(["分数区间分布", "真实 OK 数", "真实 NG 数", "NOTLABEL 数"], 1);
  for (const bin of model.histogram) {
    pushOverview([`${bin.start.toFixed(2)}–${bin.end.toFixed(2)}`, bin.ok, bin.ng, bin.notlabel]);
  }

  const toDetailRow = ({ row, pred, outcome }: { row: SampleRow; pred: Prediction; outcome: Outcome }): CellValue[] => [
    row.sample_id,
    row.name,
    morphologyLabels[row.morphology] ?? row.morphology,
    row.true_label,
    row.score === null ? null : Number(row.score.toFixed(6)),
    threshold,
    pred,
    outcomeLabels[outcome],
    row.sample_rate_hz,
    row.window ? Number(row.window.window_start_sec.toFixed(3)) : null,
    row.window ? Number(row.window.window_end_sec.toFixed(3)) : null,
    row.duration_ms,
    mappingSummary(row),
    row.source_files.join(" ; "),
    row.message ?? "",
  ];

  const buildDetailStyles = (items: Array<{ outcome: Outcome }>): Map<number, number> => {
    const map = new Map<number, number>([[0, 1]]);
    items.forEach(({ outcome }, idx) => {
      if (outcome === "NG_to_OK" || outcome === "FAILED") map.set(idx + 1, 3);
      else if (outcome === "OK_to_NG") map.set(idx + 1, 4);
    });
    return map;
  };

  const detailHeader: CellValue[] = [
    "样本序号",
    "样本名称",
    "存放形态",
    "真实标签",
    "合格分数",
    "采用阈值",
    "AI判定",
    "分类结果",
    "采样率(Hz)",
    "分析窗起点(s)",
    "分析窗终点(s)",
    "推理耗时(ms)",
    "通道映射",
    "原始文件路径",
    "诊断信息",
  ];
  const detailColWidths = [10, 28, 14, 11, 12, 11, 11, 16, 12, 14, 14, 13, 24, 52, 32];

  const sheets: WorksheetSpec[] = [
    { name: "评估总览", colWidths: [24, 30, 38, 16, 14, 16, 14, 14], rows: overviewRows, rowStyles: overviewStyles },
    {
      name: "错判与异常样本",
      colWidths: detailColWidths,
      rows: [detailHeader, ...(focusRows.length > 0 ? focusRows.map(toDetailRow) : [["—", "当前阈值下无漏检、误杀或失败样本"]])],
      rowStyles: buildDetailStyles(focusRows),
      freezeHeaderRow: true,
    },
    {
      name: "全部样本明细",
      colWidths: detailColWidths,
      rows: [detailHeader, ...allSorted.map(toDetailRow)],
      rowStyles: buildDetailStyles(allSorted),
      freezeHeaderRow: true,
    },
  ];

  const contentTypes =
    `<?xml version="1.0" encoding="UTF-8" standalone="yes"?>` +
    `<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">` +
    `<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>` +
    `<Default Extension="xml" ContentType="application/xml"/>` +
    `<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>` +
    `<Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>` +
    sheets
      .map(
        (_, i) =>
          `<Override PartName="/xl/worksheets/sheet${i + 1}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>`,
      )
      .join("") +
    `</Types>`;

  const rootRels =
    `<?xml version="1.0" encoding="UTF-8" standalone="yes"?>` +
    `<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">` +
    `<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>` +
    `</Relationships>`;

  const workbookXml =
    `<?xml version="1.0" encoding="UTF-8" standalone="yes"?>` +
    `<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">` +
    `<sheets>` +
    sheets.map((s, i) => `<sheet name="${escapeXml(s.name)}" sheetId="${i + 1}" r:id="rId${i + 1}"/>`).join("") +
    `</sheets></workbook>`;

  const wbRels =
    `<?xml version="1.0" encoding="UTF-8" standalone="yes"?>` +
    `<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">` +
    sheets
      .map(
        (_, i) =>
          `<Relationship Id="rId${i + 1}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet${i + 1}.xml"/>`,
      )
      .join("") +
    `<Relationship Id="rId${sheets.length + 1}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>` +
    `</Relationships>`;

  const stylesXml =
    `<?xml version="1.0" encoding="UTF-8" standalone="yes"?>` +
    `<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">` +
    `<fonts count="5">` +
    `<font><sz val="11"/><color rgb="FF152033"/><name val="Microsoft YaHei"/></font>` +
    `<font><b/><sz val="11"/><color rgb="FF1E293B"/><name val="Microsoft YaHei"/></font>` +
    `<font><b/><sz val="11"/><color rgb="FF1D4ED8"/><name val="Microsoft YaHei"/></font>` +
    `<font><sz val="11"/><color rgb="FFB91C1C"/><name val="Microsoft YaHei"/></font>` +
    `<font><sz val="11"/><color rgb="FF92400E"/><name val="Microsoft YaHei"/></font>` +
    `</fonts>` +
    `<fills count="6">` +
    `<fill><patternFill patternType="none"/></fill>` +
    `<fill><patternFill patternType="gray125"/></fill>` +
    `<fill><patternFill patternType="solid"><fgColor rgb="FFE8F0FE"/></patternFill></fill>` +
    `<fill><patternFill patternType="solid"><fgColor rgb="FFDBEAFE"/></patternFill></fill>` +
    `<fill><patternFill patternType="solid"><fgColor rgb="FFFEE2E2"/></patternFill></fill>` +
    `<fill><patternFill patternType="solid"><fgColor rgb="FFFEF3C7"/></patternFill></fill>` +
    `</fills>` +
    `<borders count="2">` +
    `<border><left/><right/><top/><bottom/><diagonal/></border>` +
    `<border><left style="thin"><color rgb="FFCBD5E1"/></left><right style="thin"><color rgb="FFCBD5E1"/></right><top style="thin"><color rgb="FFCBD5E1"/></top><bottom style="thin"><color rgb="FFCBD5E1"/></bottom><diagonal/></border>` +
    `</borders>` +
    `<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>` +
    `<cellXfs count="5">` +
    `<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>` +
    `<xf numFmtId="0" fontId="1" fillId="2" borderId="1" xfId="0" applyFont="1" applyFill="1" applyBorder="1"/>` +
    `<xf numFmtId="0" fontId="2" fillId="3" borderId="1" xfId="0" applyFont="1" applyFill="1" applyBorder="1"/>` +
    `<xf numFmtId="0" fontId="3" fillId="4" borderId="0" xfId="0" applyFont="1" applyFill="1"/>` +
    `<xf numFmtId="0" fontId="4" fillId="5" borderId="0" xfId="0" applyFont="1" applyFill="1"/>` +
    `</cellXfs>` +
    `</styleSheet>`;

  return zipEntries([
    { name: "[Content_Types].xml", content: contentTypes },
    { name: "_rels/.rels", content: rootRels },
    { name: "xl/workbook.xml", content: workbookXml },
    { name: "xl/_rels/workbook.xml.rels", content: wbRels },
    { name: "xl/styles.xml", content: stylesXml },
    ...sheets.map((sheet, i) => ({ name: `xl/worksheets/sheet${i + 1}.xml`, content: buildWorksheetXml(sheet) })),
  ]);
}

export async function renderDatasetEvalPdf(
  html: string,
  electronApi: { BrowserWindow: typeof BrowserWindowType; session: typeof ElectronSessionType },
): Promise<Buffer> {
  const tempHtml = path.join(os.tmpdir(), `jc-ai-eval-report-${randomBytes(8).toString("hex")}.html`);
  fs.writeFileSync(tempHtml, html, "utf8");
  const partition = `temp-ai-eval-pdf-${randomBytes(6).toString("hex")}`;
  const isolatedSession = electronApi.session.fromPartition(partition, { cache: false });
  const fileUrl = pathToFileURL(tempHtml).href;
  isolatedSession.webRequest.onBeforeRequest((details, callback) => {
    callback({ cancel: details.url !== fileUrl });
  });
  const win = new electronApi.BrowserWindow({
    width: 1120,
    height: 820,
    show: false,
    webPreferences: {
      session: isolatedSession,
      sandbox: true,
      contextIsolation: true,
      nodeIntegration: false,
      javascript: false,
      webSecurity: true,
    },
  });
  try {
    await win.loadFile(tempHtml);
    const pdf = await win.webContents.printToPDF({
      printBackground: true,
      pageSize: "A4",
      margins: { top: 0.4, bottom: 0.4, left: 0.35, right: 0.35 },
    });
    return Buffer.from(pdf);
  } finally {
    if (!win.isDestroyed()) win.destroy();
    try {
      fs.unlinkSync(tempHtml);
    } catch {
      /* ignore temp cleanup errors */
    }
  }
}

function normalizeWinPath(p: string): string {
  const resolved = path.resolve(p);
  return process.platform === "win32" ? resolved.toLowerCase() : resolved;
}

function isSubPathOrSame(rootDir: string, candidateDir: string): boolean {
  const rootNorm = normalizeWinPath(rootDir);
  const candNorm = normalizeWinPath(candidateDir);
  if (candNorm === rootNorm) return true;
  const rel = path.relative(rootNorm, candNorm);
  return rel !== "" && !rel.startsWith("..") && !path.isAbsolute(rel);
}

export function writeReportAtomic(datasetDir: string, targetPath: string, bytes: Buffer | string): void {
  const parentDir = path.dirname(targetPath);
  const leaf = path.basename(targetPath);
  if (!leaf || leaf === "." || leaf === "..") {
    throw new BackendError("INVALID_TARGET", "请选择有效的评估报告文件路径");
  }
  let realParent: string;
  let realDataset: string;
  try {
    realParent = fs.realpathSync.native(parentDir);
  } catch {
    throw new BackendError("INVALID_TARGET", "目标保存目录不存在或无法访问");
  }
  try {
    realDataset = fs.realpathSync.native(datasetDir);
  } catch {
    realDataset = path.resolve(datasetDir);
  }
  if (isSubPathOrSame(realDataset, realParent)) {
    throw new BackendError("EXPORT_DIR_CONFLICT", "评估报告不得写入测试集目录内部，请选择其他保存位置");
  }
  const finalTarget = path.join(realParent, leaf);
  try {
    const stat = fs.lstatSync(finalTarget);
    if (stat.isDirectory() || stat.isSymbolicLink()) {
      throw new BackendError("EXPORT_DIR_CONFLICT", "目标路径不能是文件夹或符号链接");
    }
  } catch (error) {
    if (error instanceof BackendError) throw error;
    if ((error as NodeJS.ErrnoException)?.code !== "ENOENT") {
      throw new BackendError("IO_ERROR", `无法检查目标文件：${error instanceof Error ? error.message : String(error)}`);
    }
  }

  const stagePath = path.join(realParent, `.ai-eval-report-${randomBytes(8).toString("hex")}.tmp`);
  let fd: number | undefined;
  try {
    fd = fs.openSync(stagePath, "wx");
    const buffer = typeof bytes === "string" ? Buffer.from(bytes, "utf8") : bytes;
    fs.writeFileSync(fd, buffer);
    fs.fsyncSync(fd);
    fs.closeSync(fd);
    fd = undefined;
    fs.renameSync(stagePath, finalTarget);
  } catch (error) {
    if (fd !== undefined) {
      try {
        fs.closeSync(fd);
      } catch {
        /* ignore */
      }
    }
    try {
      fs.unlinkSync(stagePath);
    } catch {
      /* ignore */
    }
    throw new BackendError("IO_ERROR", `保存评估报告失败：${error instanceof Error ? error.message : String(error)}`);
  }
}
