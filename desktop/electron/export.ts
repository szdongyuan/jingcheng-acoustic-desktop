import { BackendError } from "./backend";
import path from "node:path";

export const developRunAudioExportMethod = "develop.export_run_audio";
export const developRunAudioExportTicket = "develop.export_run_audio_ticket";
export const developRunDataExportMethod = "develop.export_run_data";
export const developRunDataExportTicket = "develop.export_run_data_ticket";
const uuid4 = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const sha256 = /^[0-9a-f]{64}$/;
const maxRunAudioExports = 100;
const maxRunDataExports = 10_000;

export type RunDataExportOptions = {
  include_excel: boolean;
  include_audio: boolean;
  include_database: boolean;
  include_current_csv: boolean;
};
export type DevelopRunDataExportRequest = {
  run_ids: readonly string[];
  options: RunDataExportOptions;
};
export type DevelopRunDataExportReceipt =
  | { cancelled: true }
  | { cancelled: false; path: string; output_kind: "xlsx" | "zip"; counts: Record<string, number> };

type RunAudioSelection = { run_id: string; audio_id: string };
export type DevelopRunAudioExportRequest = RunAudioSelection | { selections: readonly RunAudioSelection[] };
type DevelopRunAudioExportReceipt = { cancelled: true }
  | ({ cancelled: false; path: string } & DevelopRunAudioExportRequest);

function record(value: unknown): Record<string, unknown> | null {
  return typeof value === "object" && value !== null && !Array.isArray(value) ? value as Record<string, unknown> : null;
}

function runAudioPair(value: unknown): RunAudioSelection | null {
  const pair = record(value);
  if (!pair || Object.keys(pair).length !== 2 || !Object.hasOwn(pair, "run_id") || !Object.hasOwn(pair, "audio_id")) return null;
  const { run_id, audio_id } = pair;
  if (typeof run_id !== "string" || !uuid4.test(run_id) || typeof audio_id !== "string" || !uuid4.test(audio_id)) return null;
  return { run_id, audio_id };
}

function runAudioRequest(value: unknown): DevelopRunAudioExportRequest {
  const request = record(value);
  if (request && Object.hasOwn(request, "selections")) {
    const invalid = () => new BackendError("INVALID_REQUEST", `请选择 1 至 ${maxRunAudioExports} 条不重复的已登记录音`);
    const incoming = request.selections;
    if (Object.keys(request).length !== 1 || !Array.isArray(incoming) || incoming.length < 1 || incoming.length > maxRunAudioExports) throw invalid();
    const selections: RunAudioSelection[] = [];
    const runs = new Set<string>();
    const audio = new Set<string>();
    for (const item of incoming) {
      const pair = runAudioPair(item);
      if (!pair || runs.has(pair.run_id) || audio.has(pair.audio_id)) throw invalid();
      runs.add(pair.run_id);
      audio.add(pair.audio_id);
      selections.push(pair);
    }
    return { selections };
  }
  const pair = runAudioPair(value);
  if (!pair) throw new BackendError("INVALID_REQUEST", "请选择一条已登记的录音");
  return pair;
}

function exactBatchReceipt(value: unknown, selections: readonly RunAudioSelection[]): boolean {
  if (!Array.isArray(value) || value.length !== selections.length) return false;
  return selections.every((pair, index) => {
    const exported = record(value[index]);
    if (!exported || exported.run_id !== pair.run_id || exported.audio_id !== pair.audio_id) return false;
    const { sample_rate_hz, frame_count, source_channels, pcm16_sha256 } = exported;
    return typeof sample_rate_hz === "number" && Number.isInteger(sample_rate_hz) && sample_rate_hz > 0 && sample_rate_hz <= 0xffffffff
      && typeof frame_count === "number" && Number.isSafeInteger(frame_count) && frame_count > 0
      && Array.isArray(source_channels) && source_channels.length > 0 && source_channels.length <= 65536
      && [...source_channels].every(channel => Number.isInteger(channel) && channel >= 0 && channel <= 65535)
      && new Set(source_channels).size === source_channels.length
      && typeof pcm16_sha256 === "string" && sha256.test(pcm16_sha256);
  });
}

function runDataRequest(value: unknown): DevelopRunDataExportRequest {
  const req = record(value);
  if (!req || Object.keys(req).length !== 2 || !Object.hasOwn(req, "run_ids") || !Object.hasOwn(req, "options")) {
    throw new BackendError("INVALID_REQUEST", "请提供有效的运行记录和导出选项");
  }
  const incomingIds = req.run_ids;
  if (!Array.isArray(incomingIds) || incomingIds.length < 1 || incomingIds.length > maxRunDataExports) {
    throw new BackendError("INVALID_REQUEST", `请选择 1 至 ${maxRunDataExports} 条不重复的运行记录`);
  }
  const seen = new Set<string>();
  const run_ids: string[] = [];
  for (const item of incomingIds) {
    if (typeof item !== "string" || !uuid4.test(item) || seen.has(item)) {
      throw new BackendError("INVALID_REQUEST", `请选择 1 至 ${maxRunDataExports} 条不重复的运行记录`);
    }
    seen.add(item);
    run_ids.push(item);
  }
  const opts = record(req.options);
  if (!opts || Object.keys(opts).length !== 4
    || typeof opts.include_excel !== "boolean" || typeof opts.include_audio !== "boolean"
    || typeof opts.include_database !== "boolean" || typeof opts.include_current_csv !== "boolean") {
    throw new BackendError("INVALID_REQUEST", "导出选项无效");
  }
  if (!opts.include_excel && !opts.include_audio && !opts.include_database && !opts.include_current_csv) {
    throw new BackendError("INVALID_REQUEST", "请至少选择一项导出内容");
  }
  return {
    run_ids,
    options: {
      include_excel: opts.include_excel,
      include_audio: opts.include_audio,
      include_database: opts.include_database,
      include_current_csv: opts.include_current_csv,
    },
  };
}

export function expectedDataExportKind(options: RunDataExportOptions): "xlsx" | "zip" {
  return options.include_excel && !options.include_audio && !options.include_database && !options.include_current_csv
    ? "xlsx" : "zip";
}

/** Export selected develop runs into Excel or configurable v2 ZIP. */
export async function exportDevelopRunData(
  params: unknown,
  chooseTarget: (outputKind: "xlsx" | "zip") => Promise<string | null>,
  invoke: (method: string, params: unknown, timeoutMs: number) => Promise<unknown>,
): Promise<DevelopRunDataExportReceipt> {
  const scope = runDataRequest(params);
  const outputKind = expectedDataExportKind(scope.options);
  let authorization: { ticket?: unknown; output_kind?: unknown } | null;
  try {
    authorization = await invoke(developRunDataExportTicket, scope, 60_000) as { ticket?: unknown; output_kind?: unknown } | null;
  } catch (error) {
    if (error instanceof BackendError && error.requestMayHaveBeenSent) {
      throw new BackendError(error.code, "无法核对数据导出会话，请重试。");
    }
    throw error;
  }
  const ticket = authorization?.ticket;
  if (typeof ticket !== "string" || !ticket || ticket.length > 256 || ticket.includes("\0")
    || authorization?.output_kind !== outputKind) {
    throw new BackendError("INVALID_REPLY", "无法核对数据导出会话。");
  }
  const target = await chooseTarget(outputKind);
  if (target === null) return { cancelled: true };
  if (!path.isAbsolute(target) || path.extname(target).toLowerCase() !== `.${outputKind}` || target.includes("\0")) {
    throw new BackendError("INVALID_TARGET", `请选择有效的 .${outputKind} 保存路径`);
  }
  try {
    const reply = record(await invoke(developRunDataExportMethod, { ...scope, target_path: target, ticket }, 30 * 60_000));
    const counts = record(reply?.counts);
    const countFields = [
      "selected_runs", "exported_runs", "skipped_runs",
      "audio_runs_emitted", "audio_runs_skipped", "audio_files_emitted",
      "current_runs_emitted", "current_runs_skipped",
    ];
    const validCounts = counts !== null && countFields.every(field => {
      const value = counts[field];
      return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
    });
    if (reply?.path !== target || reply?.output_kind !== outputKind || !validCounts) {
      throw new BackendError("RUN_DATA_EXPORT_UNCERTAIN", "数据导出回执与本次选择不一致", true);
    }
    return {
      cancelled: false,
      path: target,
      output_kind: outputKind,
      counts: counts as Record<string, number>,
    };
  } catch (error) {
    if (!(error instanceof BackendError) || error.requestMayHaveBeenSent || error.code === "RUN_DATA_EXPORT_UNCERTAIN") {
      throw new BackendError("RUN_DATA_EXPORT_UNCERTAIN", `数据导出结果未确认，请检查所选文件：${target}`, true);
    }
    throw error;
  }
}

/** The caller supplies audio identities. The host alone picks the target. */
export async function exportDevelopRunAudio(
  params: unknown,
  chooseTarget: () => Promise<string | null>,
  invoke: (method: string, params: unknown, timeoutMs: number) => Promise<unknown>,
): Promise<DevelopRunAudioExportReceipt> {
  const scope = runAudioRequest(params);
  let authorization;
  try {
    authorization = await invoke(developRunAudioExportTicket, scope, 60_000) as { ticket?: unknown } | null;
  } catch (error) {
    // This request only authorizes the dialog. It cannot write a destination.
    if (error instanceof BackendError && error.requestMayHaveBeenSent) {
      throw new BackendError(error.code, "无法核对录音导出会话，请重试。");
    }
    throw error;
  }
  const ticket = authorization?.ticket;
  if (typeof ticket !== "string" || !ticket || ticket.length > 256 || ticket.includes("\0")) {
    throw new BackendError("INVALID_REPLY", "无法核对录音导出会话。");
  }
  const target = await chooseTarget();
  if (target === null) return { cancelled: true };
  if (!path.isAbsolute(target) || path.extname(target).toLowerCase() !== ".zip" || target.includes("\0")) {
    throw new BackendError("INVALID_TARGET", "请选择新的 .zip 导出文件");
  }
  try {
    const reply = record(await invoke(developRunAudioExportMethod, { ...scope, target_zip: target, ticket }, 30 * 60_000));
    const exactReceipt = reply?.path === target && ("selections" in scope
      ? exactBatchReceipt(reply.records, scope.selections)
      : reply.run_id === scope.run_id && reply.audio_id === scope.audio_id);
    if (!exactReceipt) {
      throw new BackendError("RUN_AUDIO_EXPORT_UNCERTAIN", "录音导出回执与本次选择不一致", true);
    }
    return { cancelled: false, ...scope, path: target };
  } catch (error) {
    if (!(error instanceof BackendError) || error.requestMayHaveBeenSent || error.code === "RUN_AUDIO_EXPORT_UNCERTAIN") {
      throw new BackendError("RUN_AUDIO_EXPORT_UNCERTAIN", `录音导出结果未确认，请检查所选文件：${target}`, true);
    }
    if (error.code === "ANALYSIS_AI_UNAVAILABLE") {
      throw new BackendError("RUN_AUDIO_EXPORT_AI_UNSUPPORTED", "selections" in scope
        ? `批量导出包含暂不支持的 AI 录音。${error.message}` : "此录音包含 AI 分析配置，当前版本暂不支持导出该录音。");
    }
    if (error.code === "CAPTURE_RECOVERY_NOT_NATIVE") {
      throw new BackendError("RUN_AUDIO_EXPORT_NOT_NATIVE", "selections" in scope
        ? `批量导出有录音缺少原生核验凭据。${error.message}` : "此历史录音缺少原生核验凭据，当前不能导出。");
    }
    throw error;
  }
}

/** Only IDs cross the renderer boundary; the target is chosen by the user in the host. */
export async function exportRecords(
  params: unknown,
  chooseTarget: () => Promise<string | null>,
  invoke: (method: string, params: unknown, timeoutMs: number) => Promise<unknown>,
  onUncertain: (target: string) => void = () => {},
): Promise<unknown> {
  const ids = typeof params === "object" && params !== null && !Array.isArray(params)
    ? (params as Record<string, unknown>).ids : undefined;
  if (!Array.isArray(ids) || ids.length === 0 || ids.some((id) => typeof id !== "string" || !id.trim())) {
    throw new BackendError("INVALID_REQUEST", "请先选择要导出的录音记录");
  }
  const target = await chooseTarget();
  if (target === null) return { cancelled: true };
  if (!target) throw new BackendError("INVALID_TARGET", "无法确定导出文件路径");
  // Use the exact path accepted by the native dialog. Altering the extension
  // afterwards could bypass the dialog's existing-file overwrite confirmation.
  try {
    return await invoke("records.export", { ids, target_path: target }, 30 * 60_000);
  } catch (error) {
    if (error instanceof BackendError && (error.requestMayHaveBeenSent ||
        (error.code === "EXPORT_ERROR" && error.message.includes("未确认")))) {
      try { onUncertain(target); } catch { /* preserve the export error */ }
      throw new BackendError("EXPORT_UNCERTAIN", `录音归档导出结果未确认，请检查目标文件：${target}`, true);
    }
    throw error;
  }
}

/** The renderer supplies the config and contents; the host chooses the target. */
export async function exportConfig(
  params: unknown,
  chooseTarget: () => Promise<string | null>,
  invoke: (method: string, params: unknown, timeoutMs: number) => Promise<unknown>,
  onUncertain: (target: string) => void = () => {},
): Promise<unknown> {
  const options = typeof params === "object" && params !== null && !Array.isArray(params)
    ? params as Record<string, unknown> : {};
  const id = options.config_id;
  const validId = typeof id === "number" ? Number.isSafeInteger(id) && id > 0
    : typeof id === "string" && /^[1-9]\d{0,18}$/.test(id) && BigInt(id) <= 9_223_372_036_854_775_807n;
  if (!validId) {
    throw new BackendError("INVALID_REQUEST", "请选择要导出的配置");
  }
  const includeGolden = options.include_golden_samples;
  if (includeGolden !== undefined && typeof includeGolden !== "boolean") {
    throw new BackendError("INVALID_REQUEST", "黄金样本导出选项无效");
  }
  const includeAiToolchain = options.include_ai_toolchain;
  const includeAiPackage = options.include_ai_package;
  if ((includeAiToolchain !== undefined && typeof includeAiToolchain !== "boolean")
      || (includeAiPackage !== undefined && typeof includeAiPackage !== "boolean")) {
    throw new BackendError("INVALID_REQUEST", "AI 导出选项无效");
  }
  if (includeAiPackage === true && includeAiToolchain !== true) {
    throw new BackendError("INVALID_REQUEST", "导出 AI 程序需要包含 AI 工具链");
  }
  const target = await chooseTarget();
  if (target === null) return { cancelled: true };
  if (!target) throw new BackendError("INVALID_TARGET", "无法确定导出文件路径");
  // Do not rewrite the path after the OS asks about an existing file.
  if (!target.toLowerCase().endsWith(".dy")) {
    throw new BackendError("INVALID_TARGET", "配置包文件名必须以 .dy 结尾，请重新选择");
  }
  try {
    return await invoke("config.export", {
      config_id: id, target_path: target, ...(includeGolden ? { include_golden_samples: true } : {}),
      ...(includeAiToolchain ? { include_ai_toolchain: true } : {}),
      ...(includeAiPackage ? { include_ai_package: true } : {}),
    }, 30 * 60_000);
  } catch (error) {
    if (error instanceof BackendError && (error.requestMayHaveBeenSent ||
        (error.code === "EXPORT_ERROR" && error.message.includes("导出结果未确认")))) {
      try { onUncertain(target); } catch { /* preserve the export error */ }
      throw new BackendError("EXPORT_UNCERTAIN", `配置包导出结果未确认，请检查目标文件：${target}`, true);
    }
    throw error;
  }
}

export async function exportHistoricalReport(
  params: unknown,
  chooseTarget: () => Promise<string | null>,
  invoke: (method: string, params: unknown, timeoutMs: number) => Promise<unknown>,
  onUncertain: (target: string) => void,
): Promise<unknown> {
  const requestId = (params as { request_id?: unknown } | null)?.request_id;
  if (typeof requestId !== "string" || !/^[\da-f]{32}$/i.test(requestId)) {
    throw new BackendError("INVALID_REQUEST", "统计请求编号无效");
  }
  const status = await invoke("records.report_status", { request_id: requestId }, 4_000) as { request_id?: unknown; phase?: unknown };
  if (status?.request_id !== requestId || status.phase !== "complete") {
    throw new BackendError("REPORT_NOT_READY", "统计结果尚不可用");
  }
  const target = await chooseTarget();
  if (target === null) return { cancelled: true };
  if (!path.isAbsolute(target) || path.extname(target).toLowerCase() !== ".html") {
    throw new BackendError("INVALID_TARGET", "请选择有效的 .html 目标文件");
  }
  try {
    const reply = await invoke("records.report_publish", { request_id: requestId, target_path: target }, 30 * 60_000) as
      { cancelled?: unknown; html_path?: unknown; csv_path?: unknown } | null;
    if (reply?.cancelled !== false || typeof reply.html_path !== "string" || typeof reply.csv_path !== "string"
      || path.basename(reply.html_path) !== path.basename(target) || reply.csv_path !== reply.html_path.slice(0, -5) + ".csv") {
      throw new BackendError("REPORT_EXPORT_UNCERTAIN", "统计报告保存回执不完整", true);
    }
    return reply;
  } catch (error) {
    if (error instanceof BackendError && (error.requestMayHaveBeenSent || error.code === "REPORT_EXPORT_UNCERTAIN")) {
      try { onUncertain(target); } catch { /* preserve the export error */ }
      throw new BackendError("REPORT_EXPORT_UNCERTAIN", `统计报告保存结果未确认，请检查 HTML 和同名 CSV：${target}`, true);
    }
    throw error;
  }
}
