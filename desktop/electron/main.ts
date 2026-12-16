import { app, BrowserWindow, dialog, ipcMain, Menu, net, protocol, session, type IpcMainInvokeEvent, type WebContents } from "electron";
import { existsSync } from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { BackendError, RustBackend, type BackendEvent } from "./backend";
import {
  buildDatasetEvalXlsx,
  loadDatasetEvalReportModel,
  renderDatasetEvalHtml,
  renderDatasetEvalPdf,
  reportFormatFromPath,
  suggestedReportFilename,
  writeReportAtomic,
  type ReportFormat,
} from "./aiDatasetEvalReport";
import { writeChartOutput } from "./chart-output";
import { sidecarEnvironment } from "./data-directory";
import { developRunAudioExportMethod, developRunAudioExportTicket, developRunDataExportMethod, developRunDataExportTicket, exportConfig, exportDevelopRunAudio, exportDevelopRunData, exportHistoricalReport, exportRecords } from "./export";
import { resolveWindowIconPath } from "./window-icon";

protocol.registerSchemesAsPrivileged([{
  scheme: "app",
  privileges: { standard: true, secure: true, supportFetchAPI: true },
}]);
app.enableSandbox();

const DEV_URL = "http://127.0.0.1:5173";
const development = !app.isPackaged && process.env.ELECTRON_RENDERER_URL === DEV_URL;
let mainWindow: BrowserWindow | null = null;
let backend: RustBackend | null = null;
let exitConfirmed = false;
let handlingExit = false;
let choosingSourceFile = false;
let choosingReportTarget = false;
let exportingRunAudio = false;
let archiveAiExporting = false;

type SourceFilePicker = {
  authorize: string;
  open: string;
  title: string;
  filter: { name: string; extensions: string[] };
  resultField: "package" | "source";
  needsConfig?: boolean;
  needsConfigGeneration?: boolean;
};
const wavFilter = { name: "WAV 文件", extensions: ["wav"] };
const sourceFilePickers = new Map<string, SourceFilePicker>([
  ["config.golden_pick_source", {
    authorize: "config.golden_picker_ticket", open: "config.golden_open_source",
    title: "选择黄金样本 WAV", filter: wavFilter, resultField: "source",
  }],
  ["config.package_pick_import", {
    authorize: "config.package_picker_ticket", open: "config.package_open_import",
    title: "选择 .dy 配置包", filter: { name: "配置包", extensions: ["dy"] }, resultField: "package",
  }],
  ["test.import_audio_pick_source", {
    authorize: "test.import_audio_picker_ticket", open: "test.import_audio_open_source",
    title: "选择分析用 WAV", filter: wavFilter, resultField: "source", needsConfig: true,
  }],
  ["develop.import_audio_pick_source", {
    authorize: "develop.import_audio_picker_ticket", open: "develop.import_audio_open_source",
    title: "选择要导入的 WAV", filter: wavFilter, resultField: "source", needsConfig: true, needsConfigGeneration: true,
  }],
]);
const aiDatasetEvalPickerScope = "ai.dataset_eval_picker_scope";
const aiDatasetEvalCsvWrite = "ai.dataset_eval_export_csv_file";
const aiDatasetEvalCsvStatus = "ai.dataset_eval_csv_status";
const aiDatasetEvalDirectories = new Map([
  ["ai.dataset_eval_pick_dataset_dir", { title: "选择测试集目录", field: "dataset_dir" }],
  ["ai.dataset_eval_pick_export_dir", { title: "选择错误音频导出目录", field: "export_dir" }],
]);
const aiDatasetEvalMethods = new Set([
  ...aiDatasetEvalDirectories.keys(), "ai.dataset_eval_save_csv", "ai.dataset_eval_export_report",
  "ai.dataset_eval_scan", "ai.dataset_eval_scan_status", "ai.dataset_eval_scan_rows",
  "ai.dataset_eval_start", "ai.dataset_eval_status", "ai.dataset_eval_results", "ai.dataset_eval_cancel",
  "ai.dataset_eval_stft_start", "ai.dataset_eval_stft_status",
  "ai.dataset_eval_export_errors", "ai.dataset_eval_export_status", "ai.dataset_eval_export_error_rows",
  "ai.dataset_eval_play_sample", "ai.dataset_eval_stop_playback", "ai.dataset_eval_playback_status",
]);
const archiveAiPickerScope = "runs.archive_ai_picker_scope";
const archiveAiInferMethods = new Set([
  "runs.archive_ai_toolchains", "runs.archive_ai_start", "runs.archive_ai_status", "runs.archive_ai_results",
  "runs.archive_ai_cancel", "runs.archive_ai_export_csv", "runs.archive_ai_export_xlsx",
]);
const privateFileMethods = new Set([
  aiDatasetEvalPickerScope, aiDatasetEvalCsvWrite, aiDatasetEvalCsvStatus,
  ...Array.from(sourceFilePickers.values(), picker => [picker.authorize, picker.open]).flat(),
  "capture.prefix_export_ticket", "capture.prefix_publish",
  developRunAudioExportMethod, developRunAudioExportTicket,
  developRunDataExportMethod, developRunDataExportTicket,
]);
const aiRegistryMethods = new Set(["ai.toolchain_status", "ai.save_toolchain", "ai.delete_toolchain", "ai.pick_package_dir"]);
const aiPickerScopeMethod = "ai.package_dir_picker_scope";

function trustedUrl(value: string): boolean {
  try {
    const url = new URL(value);
    return development
      ? url.origin === DEV_URL
      : url.protocol === "app:" && url.hostname === "desktop" && !url.port;
  } catch {
    return false;
  }
}

function trustedSender(event: IpcMainInvokeEvent): boolean {
  return !!mainWindow && event.sender === mainWindow.webContents &&
    event.senderFrame === mainWindow.webContents.mainFrame && trustedUrl(event.senderFrame.url);
}

function trustedCameraFrame(contents: WebContents | null, details: { isMainFrame: boolean; requestingUrl?: string }): boolean {
  return !!mainWindow && !mainWindow.isDestroyed() && contents === mainWindow.webContents &&
    details.isMainFrame && typeof details.requestingUrl === "string" && trustedUrl(details.requestingUrl);
}

function sendEvent(event: BackendEvent): void {
  if (mainWindow && !mainWindow.isDestroyed() && trustedUrl(mainWindow.webContents.getURL())) {
    mainWindow.webContents.send("backend:event", event);
  }
}

function backendExecutable(): string {
  if (process.env.JINGCHEN_BACKEND_PATH) return path.resolve(process.env.JINGCHEN_BACKEND_PATH);
  const executable = process.platform === "win32" ? "jingchen-backend.exe" : "jingchen-backend";
  return app.isPackaged
    ? path.join(process.resourcesPath, "backend", executable)
    : path.resolve(app.getAppPath(), "..", "rust-backend", "target", "debug", executable);
}

function baseDirectory(): string {
  return app.isPackaged ? path.dirname(process.execPath) : path.resolve(app.getAppPath(), "..");
}

function installSecurity(): void {
  const contentsRoot = path.resolve(app.getAppPath(), "dist");
  protocol.handle("app", (request) => {
    try {
      const url = new URL(request.url);
      if (url.hostname !== "desktop" || url.port) return new Response("Forbidden", { status: 403 });
      const file = path.resolve(contentsRoot, `.${decodeURIComponent(url.pathname)}`);
      const relative = path.relative(contentsRoot, file);
      if (relative === ".." || relative.startsWith(`..${path.sep}`) || path.isAbsolute(relative)) {
        return new Response("Forbidden", { status: 403 });
      }
      return net.fetch(pathToFileURL(file).toString());
    } catch {
      return new Response("Bad request", { status: 400 });
    }
  });
  const csp = development
    ? "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' ws://127.0.0.1:5173; object-src 'none'; base-uri 'none'; frame-src 'none'"
    : "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-src 'none'";
  session.defaultSession.webRequest.onHeadersReceived((details, callback) => {
    if (!trustedUrl(details.url)) return callback({ responseHeaders: details.responseHeaders });
    callback({ responseHeaders: { ...details.responseHeaders, "Content-Security-Policy": [csp] } });
  });
  session.defaultSession.setPermissionRequestHandler((contents, permission, callback, details) => {
    callback(permission === "media" && "mediaTypes" in details && details.mediaTypes?.length === 1
      && details.mediaTypes[0] === "video" && trustedCameraFrame(contents, details));
  });
  session.defaultSession.setPermissionCheckHandler((contents, permission, requestingOrigin, details) =>
    permission === "media" && details.mediaType === "video" && trustedUrl(requestingOrigin) && trustedCameraFrame(contents, details));
}

function installIpc(): void {
  ipcMain.handle("develop:export-run-audio", async (event, request: unknown) => {
    const owner = mainWindow;
    if (!owner || !trustedSender(event)) {
      return { ok: false, error: { code: "FORBIDDEN", message: "不允许此窗口导出录音", requestMayHaveBeenSent: false } };
    }
    const activeBackend = backend;
    if (!activeBackend || exportingRunAudio || choosingSourceFile || choosingReportTarget) {
      return { ok: false, error: { code: "BACKEND_BUSY", message: "当前无法开始录音导出，请稍后重试", requestMayHaveBeenSent: false } };
    }
    exportingRunAudio = true;
    let submitted = false;
    try {
      const value = await exportDevelopRunAudio(request, async () => {
        if (activeBackend !== backend || !trustedSender(event)) {
          throw new BackendError("AUTH_SESSION_CHANGED", "保存会话已变化，请重新选择路径");
        }
        if (choosingSourceFile || choosingReportTarget) {
          throw new BackendError("BACKEND_BUSY", "正在选择文件");
        }
        choosingSourceFile = true;
        try {
          const selection = await dialog.showSaveDialog(owner, {
            title: "导出运行录音",
            defaultPath: path.join(app.getPath("downloads"), "运行录音导出.zip"),
            filters: [{ name: "ZIP 文件", extensions: ["zip"] }],
          });
          return selection.canceled ? null : selection.filePath ?? "";
        } finally {
          choosingSourceFile = false;
        }
      }, (method, params, timeout) => {
        if (activeBackend !== backend || !trustedSender(event)) {
          throw new BackendError("AUTH_SESSION_CHANGED", "保存会话已变化，请重新选择路径");
        }
        submitted = method === developRunAudioExportMethod;
        return activeBackend.invoke(method, params, timeout);
      });
      return { ok: true, value };
    } catch (error) {
      const code = error instanceof BackendError ? error.code : "RUN_AUDIO_EXPORT_FAILED";
      const message = error instanceof Error ? error.message : "录音导出失败";
      const requestMayHaveBeenSent = error instanceof BackendError ? error.requestMayHaveBeenSent : submitted;
      return { ok: false, error: { code, message, requestMayHaveBeenSent } };
    } finally {
      exportingRunAudio = false;
    }
  });
  ipcMain.handle("develop:export-run-data", async (event, request: unknown) => {
    const owner = mainWindow;
    if (!owner || !trustedSender(event)) {
      return { ok: false, error: { code: "FORBIDDEN", message: "不允许此窗口导出数据", requestMayHaveBeenSent: false } };
    }
    const activeBackend = backend;
    if (!activeBackend || exportingRunAudio || choosingSourceFile || choosingReportTarget) {
      return { ok: false, error: { code: "BACKEND_BUSY", message: "当前无法开始数据导出，请稍后重试", requestMayHaveBeenSent: false } };
    }
    exportingRunAudio = true;
    let submitted = false;
    try {
      const value = await exportDevelopRunData(request, async (outputKind) => {
        if (activeBackend !== backend || !trustedSender(event)) {
          throw new BackendError("AUTH_SESSION_CHANGED", "保存会话已变化，请重新选择路径");
        }
        if (choosingSourceFile || choosingReportTarget) {
          throw new BackendError("BACKEND_BUSY", "正在选择文件");
        }
        choosingSourceFile = true;
        try {
          const isExcel = outputKind === "xlsx";
          const selection = await dialog.showSaveDialog(owner, {
            title: isExcel ? "导出 Excel 汇总" : "导出检测记录归档",
            defaultPath: path.join(app.getPath("downloads"), isExcel ? "运行记录导出.xlsx" : "运行记录导出.zip"),
            filters: [isExcel ? { name: "Excel 文件", extensions: ["xlsx"] } : { name: "ZIP 文件", extensions: ["zip"] }],
          });
          return selection.canceled ? null : selection.filePath ?? "";
        } finally {
          choosingSourceFile = false;
        }
      }, (method, params, timeout) => {
        if (activeBackend !== backend || !trustedSender(event)) {
          throw new BackendError("AUTH_SESSION_CHANGED", "保存会话已变化，请重新选择路径");
        }
        submitted = method === developRunDataExportMethod;
        return activeBackend.invoke(method, params, timeout);
      });
      return { ok: true, value };
    } catch (error) {
      const code = error instanceof BackendError ? error.code : "RUN_DATA_EXPORT_FAILED";
      const message = error instanceof Error ? error.message : "数据导出失败";
      const requestMayHaveBeenSent = error instanceof BackendError ? error.requestMayHaveBeenSent : submitted;
      return { ok: false, error: { code, message, requestMayHaveBeenSent } };
    } finally {
      exportingRunAudio = false;
    }
  });
  ipcMain.handle("chart:output", async (event, request: unknown) => {
    const owner = mainWindow;
    if (!owner || !trustedSender(event)) {
      return { ok: false, error: { code: "FORBIDDEN", message: "不允许此窗口导出图表" } };
    }
    try {
      return { ok: true, value: await writeChartOutput(owner, request) };
    } catch (error) {
      return { ok: false, error: { code: "CHART_OUTPUT", message: error instanceof Error ? error.message : "图表导出失败" } };
    }
  });
  ipcMain.handle("backend:ai-registry", async (event, method: unknown, params: unknown) => {
    if (!trustedSender(event) || typeof method !== "string" || !aiRegistryMethods.has(method)) {
      return { ok: false, error: { code: "FORBIDDEN", message: "不允许此操作", requestMayHaveBeenSent: false } };
    }
    try {
      const activeBackend = backend;
      if (!activeBackend) throw new BackendError("BACKEND_UNAVAILABLE", "后端尚未启动");
      if (method !== "ai.pick_package_dir") return { ok: true, value: await activeBackend.invoke(method, params) };
      if (choosingSourceFile) throw new BackendError("BACKEND_BUSY", "正在选择文件或目录");
      choosingSourceFile = true;
      try {
        const authorization = await activeBackend.invoke(aiPickerScopeMethod, {}) as { session?: unknown } | null;
        if (typeof authorization?.session !== "string" || !authorization.session) {
          throw new BackendError("INVALID_REPLY", "无法确认目录选择会话");
        }
        const options = { title: "选择 AI 包目录", properties: ["openDirectory" as const] };
        const selection = mainWindow && !mainWindow.isDestroyed()
          ? await dialog.showOpenDialog(mainWindow, options)
          : await dialog.showOpenDialog(options);
        if (selection.canceled) return { ok: true, value: { canceled: true } };
        const packageDir = selection.filePaths[0];
        if (!packageDir || !path.isAbsolute(packageDir)) throw new BackendError("INVALID_TARGET", "请选择有效的 AI 包目录");
        if (activeBackend !== backend || !trustedSender(event)) throw new BackendError("AUTH_SESSION_CHANGED", "目录选择会话已变化，请重新选择");
        const current = await activeBackend.invoke(aiPickerScopeMethod, {}) as { session?: unknown } | null;
        if (current?.session !== authorization.session || activeBackend !== backend || !trustedSender(event)) {
          throw new BackendError("AUTH_SESSION_CHANGED", "目录选择会话已变化，请重新选择");
        }
        return { ok: true, value: { canceled: false, package_dir: packageDir } };
      } finally {
        choosingSourceFile = false;
      }
    } catch (error) {
      const code = error instanceof BackendError ? error.code : "BACKEND_ERROR";
      const message = error instanceof Error ? error.message : "AI 工具链请求失败";
      const requestMayHaveBeenSent = method !== "ai.pick_package_dir"
        && (!(error instanceof BackendError) || error.requestMayHaveBeenSent);
      if ((method === "ai.save_toolchain" || method === "ai.delete_toolchain") && (code === "COMMIT_UNCERTAIN" || requestMayHaveBeenSent)) {
        sendEvent({ event: "ai.registry_update_uncertain", data: { message: "AI 工具链操作结果未确认。" } });
      }
      return { ok: false, error: { code, message, requestMayHaveBeenSent } };
    }
  });
  ipcMain.handle("backend:ai-dataset-eval", async (event, method: unknown, params: unknown) => {
    const owner = mainWindow;
    if (!owner || !trustedSender(event) || typeof method !== "string" || !aiDatasetEvalMethods.has(method)) {
      return { ok: false, error: { code: "FORBIDDEN", message: "不允许此操作", requestMayHaveBeenSent: false } };
    }
    const directory = aiDatasetEvalDirectories.get(method);
    const saveCsv = method === "ai.dataset_eval_save_csv";
    const exportReport = method === "ai.dataset_eval_export_report";
    let rpcAttempted = false;
    let csvRunning = false;
    try {
      const activeBackend = backend;
      if (!activeBackend) throw new BackendError("BACKEND_UNAVAILABLE", "后端尚未启动");
      if (!directory && !saveCsv && !exportReport) {
        rpcAttempted = true;
        return { ok: true, value: await activeBackend.invoke(method, params) };
      }
      if (choosingSourceFile) throw new BackendError("BACKEND_BUSY", "正在选择文件或目录");
      const request = params as {
        job_id?: unknown;
        threshold?: unknown;
        exclude_notlabel?: unknown;
        toolchain_name?: unknown;
        config_name?: unknown;
      } | undefined;
      const jobId = request?.job_id;
      const threshold = request?.threshold;
      const excludeNotlabel = request?.exclude_notlabel;
      const toolchainName = request?.toolchain_name;
      const configName = request?.config_name;
      if (saveCsv && (typeof jobId !== "string" || !jobId || typeof threshold !== "number"
        || !Number.isFinite(threshold) || threshold < 0 || threshold > 1 || typeof excludeNotlabel !== "boolean")) {
        throw new BackendError("INVALID_REQUEST", "测试集评估 CSV 参数无效");
      }
      if (exportReport && (typeof jobId !== "string" || !jobId || typeof threshold !== "number"
        || !Number.isFinite(threshold) || threshold < 0 || threshold > 1
        || (toolchainName !== undefined && typeof toolchainName !== "string")
        || (configName !== undefined && typeof configName !== "string"))) {
        throw new BackendError("INVALID_REQUEST", "测试集评估报告参数无效");
      }
      const ensureSender = () => {
        if (activeBackend !== backend || !trustedSender(event)) {
          throw new BackendError("AUTH_SESSION_CHANGED", "测试集选择会话已变化，请重新选择");
        }
      };
      let scope: string;
      let target: string | undefined;
      let reportFormat: ReportFormat | null = null;
      choosingSourceFile = true;
      try {
        const authorization = await activeBackend.invoke(aiDatasetEvalPickerScope, {}) as { session?: unknown } | null;
        if (typeof authorization?.session !== "string" || !authorization.session) {
          throw new BackendError("INVALID_REPLY", "无法确认测试集选择会话");
        }
        scope = authorization.session;
        ensureSender();
        if (directory) {
          const selection = await dialog.showOpenDialog(owner, { title: directory.title, properties: ["openDirectory"] });
          if (selection.canceled) return { ok: true, value: { canceled: true } };
          target = selection.filePaths[0];
        } else if (saveCsv) {
          const selection = await dialog.showSaveDialog(owner, {
            title: "导出测试集评估明细", defaultPath: "AI测试集评估明细.csv",
            filters: [{ name: "CSV 文件", extensions: ["csv"] }],
          });
          if (selection.canceled) return { ok: true, value: { canceled: true } };
          target = selection.filePath;
        } else {
          const selection = await dialog.showSaveDialog(owner, {
            title: "导出 AI 测试集评估报告",
            defaultPath: suggestedReportFilename(typeof toolchainName === "string" && toolchainName.trim() ? toolchainName : String(jobId)),
            filters: [
              { name: "HTML 评估报告 (*.html)", extensions: ["html"] },
              { name: "PDF 评估报告 (*.pdf)", extensions: ["pdf"] },
              { name: "Excel 评估报告 (*.xlsx)", extensions: ["xlsx"] },
            ],
          });
          if (selection.canceled) return { ok: true, value: { canceled: true } };
          target = selection.filePath;
        }
        if (!target || !path.isAbsolute(target)) {
          throw new BackendError("INVALID_TARGET", directory ? "请选择有效的目录" : "请选择有效的文件保存路径");
        }
        if (saveCsv && path.extname(target).toLowerCase() !== ".csv") {
          throw new BackendError("INVALID_TARGET", "请选择有效的 .csv 文件路径");
        }
        if (exportReport) {
          reportFormat = reportFormatFromPath(target);
          if (!reportFormat) {
            throw new BackendError("INVALID_TARGET", "请选择 .html、.pdf 或 .xlsx 评估报告文件路径");
          }
        }
        ensureSender();
        const current = await activeBackend.invoke(aiDatasetEvalPickerScope, {}) as { session?: unknown } | null;
        ensureSender();
        if (current?.session !== scope) throw new BackendError("AUTH_SESSION_CHANGED", "测试集选择会话已变化，请重新选择");
        if (directory) return { ok: true, value: { canceled: false, [directory.field]: target } };
      } finally {
        choosingSourceFile = false;
      }
      if (exportReport && target && reportFormat) {
        const model = await loadDatasetEvalReportModel(
          {
            jobId: jobId as string,
            threshold: threshold as number,
            toolchainName: toolchainName as string | undefined,
            configName: configName as string | undefined,
          },
          (rpcMethod, rpcParams) => activeBackend.invoke(rpcMethod, rpcParams),
        );
        ensureSender();
        let output: Buffer | string;
        if (reportFormat === "xlsx") {
          output = buildDatasetEvalXlsx(model);
        } else {
          const html = renderDatasetEvalHtml(model);
          output = reportFormat === "pdf" ? await renderDatasetEvalPdf(html, { BrowserWindow, session }) : html;
          ensureSender();
        }
        const postRenderScope = await activeBackend.invoke(aiDatasetEvalPickerScope, {}) as { session?: unknown } | null;
        ensureSender();
        if (postRenderScope?.session !== scope) {
          throw new BackendError("AUTH_SESSION_CHANGED", "测试集选择会话已变化，请重新选择");
        }
        writeReportAtomic(model.scan.dataset_dir, target, output);
        return { ok: true, value: { canceled: false, target_path: target, format: reportFormat } };
      }
      rpcAttempted = true;
      const ack = await activeBackend.invoke(aiDatasetEvalCsvWrite, {
        job_id: jobId, target_path: target, threshold, exclude_notlabel: excludeNotlabel, session: scope,
      }) as { csv_id?: unknown; phase?: unknown } | null;
      csvRunning = true;
      if (typeof ack?.csv_id !== "string" || ack.phase !== "running") {
        throw new BackendError("INVALID_REPLY", "无法确认 CSV 导出任务");
      }
      for (;;) {
        const status = await activeBackend.invoke(aiDatasetEvalCsvStatus, { csv_id: ack.csv_id }) as {
          phase?: unknown; target_path?: unknown; fatal_error?: { code?: unknown; message?: unknown };
        } | null;
        if (status?.phase === "completed" && status.target_path === target) {
          return { ok: true, value: { canceled: false, target_path: target } };
        }
        if (status?.phase === "failed" || status?.phase === "cancelled") {
          csvRunning = false;
          const error = status.fatal_error;
          throw new BackendError(typeof error?.code === "string" ? error.code : "CSV_EXPORT_FAILED",
            typeof error?.message === "string" ? error.message : "CSV 导出未完成");
        }
        if (status?.phase !== "running") throw new BackendError("INVALID_REPLY", "CSV 导出状态无效");
        await new Promise(resolve => setTimeout(resolve, 100));
      }
    } catch (error) {
      return { ok: false, error: {
        code: error instanceof BackendError ? error.code : "BACKEND_ERROR",
        message: error instanceof Error ? error.message : "测试集评估请求失败",
        requestMayHaveBeenSent: csvRunning || (rpcAttempted && (!(error instanceof BackendError) || error.requestMayHaveBeenSent)),
      } };
    }
  });
  ipcMain.handle("backend:archive-ai-infer", async (event, method: unknown, params: unknown) => {
    let rpcAttempted = false;
    let exportRunning = false;
    let ownsExportLock = false;
    try {
      const owner = mainWindow;
      if (!owner || !trustedSender(event) || typeof method !== "string" || !archiveAiInferMethods.has(method)) {
        return { ok: false, error: { code: "FORBIDDEN", message: "不允许此操作", requestMayHaveBeenSent: false } };
      }
      const activeBackend = backend;
      if (!activeBackend) throw new BackendError("BACKEND_UNAVAILABLE", "后端尚未启动");
      if (method !== "runs.archive_ai_export_csv" && method !== "runs.archive_ai_export_xlsx") {
        rpcAttempted = true;
        return { ok: true, value: await activeBackend.invoke(method, params) };
      }

      if (archiveAiExporting) throw new BackendError("ARCHIVE_AI_BUSY", "已有导出任务正在进行，请等待完成");
      const format = method === "runs.archive_ai_export_csv" ? "csv" : "xlsx";
      const jobId = (params as { job_id?: unknown } | null | undefined)?.job_id;
      if (typeof jobId !== "string" || !jobId) throw new BackendError("INVALID_REQUEST", "批量 AI 推理任务编号无效");
      if (choosingSourceFile) throw new BackendError("BACKEND_BUSY", "正在选择文件或目录");
      // Keep Rust's single export status slot reserved until this request observes the result.
      archiveAiExporting = true;
      ownsExportLock = true;
      const sessionChangedMessage = "导出会话已变化，请重新选择保存路径";
      const ensureSender = () => {
        if (owner !== mainWindow || activeBackend !== backend || !trustedSender(event)) {
          throw new BackendError("AUTH_SESSION_CHANGED", sessionChangedMessage);
        }
      };
      let scope: string;
      let target: string;
      choosingSourceFile = true;
      try {
        const authorization = await activeBackend.invoke(archiveAiPickerScope, {}) as { session?: unknown } | null;
        if (typeof authorization?.session !== "string" || !authorization.session) {
          throw new BackendError("INVALID_REPLY", "无法确认对比报告导出会话");
        }
        scope = authorization.session;
        ensureSender();
        const now = new Date();
        const [month, day, hour, minute, second] = [now.getMonth() + 1, now.getDate(), now.getHours(), now.getMinutes(), now.getSeconds()]
          .map(part => String(part).padStart(2, "0"));
        const selection = await dialog.showSaveDialog(owner, {
          title: "导出 AI 批量推理对比报告",
          defaultPath: `AI批量推理对比_${now.getFullYear()}${month}${day}_${hour}${minute}${second}.${format}`,
          filters: [{ name: format === "csv" ? "CSV 文件" : "Excel 文件", extensions: [format] }],
        });
        if (selection.canceled) return { ok: true, value: { canceled: true } };
        if (!selection.filePath || !path.isAbsolute(selection.filePath) || path.extname(selection.filePath) !== `.${format}`) {
          throw new BackendError("INVALID_TARGET", `请选择有效的 .${format} 文件保存路径`);
        }
        target = selection.filePath;
        ensureSender();
        const current = await activeBackend.invoke(archiveAiPickerScope, {}).catch(error => {
          if (error instanceof BackendError && (error.code === "UNAUTHENTICATED" || error.code === "FORBIDDEN")) {
            throw new BackendError("AUTH_SESSION_CHANGED", sessionChangedMessage);
          }
          throw error;
        }) as { session?: unknown } | null;
        ensureSender();
        if (current?.session !== scope) throw new BackendError("AUTH_SESSION_CHANGED", sessionChangedMessage);
      } finally {
        choosingSourceFile = false;
      }

      rpcAttempted = true;
      const ack = await activeBackend.invoke("runs.archive_ai_export_start", {
        job_id: jobId, format, target_path: target, session: scope,
      }) as { export_id?: unknown; phase?: unknown } | null;
      exportRunning = true;
      if (typeof ack?.export_id !== "string" || !ack.export_id || ack.phase !== "running") {
        throw new BackendError("INVALID_REPLY", "无法确认对比报告导出任务");
      }
      for (;;) {
        const status = await activeBackend.invoke("runs.archive_ai_export_status", { export_id: ack.export_id }) as {
          phase?: unknown; target_path?: unknown; fatal_error?: { code?: unknown; message?: unknown };
        } | null;
        if (status?.phase === "completed" && status.target_path === target) {
          return { ok: true, value: { canceled: false, target_path: target, format } };
        }
        if (status?.phase === "failed" || status?.phase === "cancelled") {
          const error = status.fatal_error;
          if (typeof error?.code === "string" && typeof error.message === "string") {
            exportRunning = false;
            throw new BackendError(error.code, error.message);
          }
        }
        if (status?.phase !== "running") throw new BackendError("INVALID_REPLY", "对比报告导出状态无效");
        await new Promise(resolve => setTimeout(resolve, 100));
      }
    } catch (error) {
      return { ok: false, error: {
        code: error instanceof BackendError ? error.code : "BACKEND_ERROR",
        message: error instanceof Error ? error.message : "AI 批量推理请求失败",
        requestMayHaveBeenSent: exportRunning || (rpcAttempted && (!(error instanceof BackendError) || error.requestMayHaveBeenSent)),
      } };
    } finally {
      if (ownsExportLock) archiveAiExporting = false;
    }
  });
  ipcMain.handle("backend:invoke", async (event, method: unknown, params: unknown, settlementToken: unknown) => {
    if (!trustedSender(event)) {
      return { ok: false, error: { code: "FORBIDDEN", message: "不允许此窗口访问后端" } };
    }
    if (typeof method !== "string" || method === "system.shutdown" || method === "records.report_publish"
      || method.startsWith("runs.archive_ai_") || method === aiPickerScopeMethod || aiRegistryMethods.has(method)
      || aiDatasetEvalMethods.has(method) || privateFileMethods.has(method)) {
      return { ok: false, error: { code: "FORBIDDEN", message: "不允许此操作" } };
    }
    try {
      if (!backend) throw new BackendError("BACKEND_UNAVAILABLE", "后端尚未启动");
      if (settlementToken !== undefined) {
        if (method !== "test.dashboard_layout" || typeof settlementToken !== "number"
          || !Number.isSafeInteger(settlementToken) || settlementToken <= 0) {
          throw new BackendError("INVALID_REQUEST", "无效的布局读取请求令牌");
        }
        return { ok: true, value: await backend.invoke(method, params, undefined, settlementToken) };
      }
      const picker = sourceFilePickers.get(method);
      if (picker) {
        if (choosingSourceFile) throw new BackendError("BACKEND_BUSY", "正在选择文件");
        const request = params as { config_id?: unknown; config_generation?: unknown } | null;
        const configId = request?.config_id;
        if (picker.needsConfig && (typeof configId !== "string" || !/^[1-9]\d{0,18}$/.test(configId))) {
          throw new BackendError("INVALID_REQUEST", "请选择有效的分析配置");
        }
        const generation = request?.config_generation;
        if (picker.needsConfigGeneration && generation !== null
          && (typeof generation !== "string" || generation.length === 0 || generation.length > 128 || generation.includes("\0"))) {
          throw new BackendError("INVALID_REQUEST", "请重新选择导入配置");
        }
        const pickerParams = picker.needsConfig ? { config_id: configId,
          ...(picker.needsConfigGeneration && { config_generation: generation }),
        } : {};
        const activeBackend = backend;
        choosingSourceFile = true;
        try {
          const authorization = await activeBackend.invoke(picker.authorize, pickerParams) as { ticket?: unknown };
          if (typeof authorization?.ticket !== "string") throw new BackendError("INVALID_REPLY", "无法确认文件选择会话");
          const options = {
            title: picker.title,
            filters: [picker.filter],
            properties: ["openFile"] as Array<"openFile">,
          };
          const selection = mainWindow && !mainWindow.isDestroyed()
            ? await dialog.showOpenDialog(mainWindow, options)
            : await dialog.showOpenDialog(options);
          if (selection.canceled) return { ok: true, value: { canceled: true } };
          const sourcePath = selection.filePaths[0];
          if (!sourcePath || !path.isAbsolute(sourcePath)) throw new BackendError("INVALID_REQUEST", "请选择一个有效的文件");
          if (activeBackend !== backend || !trustedSender(event)) throw new BackendError("AUTH_SESSION_CHANGED", "文件选择会话已变化，请重新选择");
          const source = await activeBackend.invoke(picker.open, {
            ...pickerParams, ticket: authorization.ticket, source_path: sourcePath,
          });
          return { ok: true, value: { canceled: false, [picker.resultField]: source } };
        } finally {
          choosingSourceFile = false;
        }
      }
      if (method === "records.export") {
        const activeBackend = backend;
        const value = await exportRecords(params, async () => {
          const options = {
            title: "导出选中数据",
            defaultPath: path.join(app.getPath("downloads"), "audio_data_export.zip"),
            filters: [{ name: "ZIP 文件", extensions: ["zip"] }],
          };
          const result = mainWindow && !mainWindow.isDestroyed()
            ? await dialog.showSaveDialog(mainWindow, options)
            : await dialog.showSaveDialog(options);
          return result.canceled ? null : (result.filePath ?? "");
        }, (name, args, timeout) => activeBackend.invoke(name, args, timeout),
        target => sendEvent({ event: "records.export_uncertain", data: { target } }));
        return { ok: true, value };
      }
      if (method === "capture.prefix_export") {
        if (choosingSourceFile) throw new BackendError("BACKEND_BUSY", "正在选择文件");
        const activeBackend = backend;
        const { request_id, durable_frames, sha256 } = (params ?? {}) as {
          request_id?: unknown; durable_frames?: unknown; sha256?: unknown;
        };
        if (typeof request_id !== "string" || !/^[a-zA-Z0-9_-]{1,128}$/.test(request_id)
          || typeof durable_frames !== "string" || !/^[1-9]\d{0,19}$/.test(durable_frames)
          || typeof sha256 !== "string" || !/^[a-f0-9]{64}$/.test(sha256)) {
          throw new BackendError("INVALID_REQUEST", "请重新查询已同步的录音前缀");
        }
        choosingSourceFile = true;
        try {
          const authorization = await activeBackend.invoke("capture.prefix_export_ticket") as { ticket?: unknown };
          if (typeof authorization?.ticket !== "string") {
            throw new BackendError("INVALID_REPLY", "无法确认恢复副本保存会话");
          }
          const options = {
            title: "保存已同步录音前缀",
            defaultPath: path.join(app.getPath("downloads"), `recovered-${request_id}.wav`),
            filters: [wavFilter],
          };
          const selection = mainWindow && !mainWindow.isDestroyed()
            ? await dialog.showSaveDialog(mainWindow, options)
            : await dialog.showSaveDialog(options);
          if (selection.canceled) return { ok: true, value: { cancelled: true } };
          const target = selection.filePath;
          if (!target || !path.isAbsolute(target) || path.extname(target).toLowerCase() !== ".wav") {
            throw new BackendError("INVALID_REQUEST", "请选择新的 WAV 保存路径");
          }
          if (activeBackend !== backend || !trustedSender(event)) {
            throw new BackendError("AUTH_SESSION_CHANGED", "保存会话已变化，请重新选择路径");
          }
          try {
            const value = await activeBackend.invoke("capture.prefix_publish", {
              request_id, durable_frames, sha256, target_path: target, ticket: authorization.ticket,
            }, 30 * 60_000);
            return { ok: true, value };
          } catch (error) {
            if (error instanceof BackendError && error.requestMayHaveBeenSent) {
              throw new BackendError("RECOVERY_PREFIX_UNCERTAIN", `保存结果待核对。所选路径是 ${target}`);
            }
            throw error;
          }
        } finally {
          choosingSourceFile = false;
        }
      }
      if (method === "config.export") {
        const activeBackend = backend;
        let ticket: string | undefined;
        const value = await exportConfig(params, async () => {
          if (process.platform === "win32") {
            const authorization = await activeBackend.invoke("config.package_picker_ticket", {}) as { ticket?: unknown } | null;
            if (typeof authorization?.ticket !== "string" || !authorization.ticket) {
              throw new BackendError("INVALID_REPLY", "无法确认配置包保存会话");
            }
            ticket = authorization.ticket;
          }
          const options = {
            title: "导出配置包",
            defaultPath: path.join(app.getPath("downloads"), "config.dy"),
            filters: [{ name: "配置包", extensions: ["dy"] }],
          };
          const result = mainWindow && !mainWindow.isDestroyed()
            ? await dialog.showSaveDialog(mainWindow, options)
            : await dialog.showSaveDialog(options);
          return result.canceled ? null : (result.filePath ?? "");
        }, (name, args, timeout) => {
          if (activeBackend !== backend || !trustedSender(event)) {
            throw new BackendError("AUTH_SESSION_CHANGED", "配置包保存会话已变化，请重新选择");
          }
          return activeBackend.invoke(name, ticket ? { ...(args as object), ticket } : args, timeout);
        },
        target => sendEvent({ event: "config.export_uncertain", data: { target } }));
        return { ok: true, value };
      }
      if (method === "records.report_save") {
        if (choosingReportTarget) throw new BackendError("REPORT_BUSY", "正在保存统计报告");
        const activeBackend = backend;
        choosingReportTarget = true;
        try {
          const value = await exportHistoricalReport(params, async () => {
            const options = {
              title: "保存 HTML 报告和同名 CSV 明细",
              defaultPath: path.join(app.getPath("downloads"), "统计报告.html"),
              filters: [{ name: "HTML 报告", extensions: ["html"] }],
            };
            const result = mainWindow && !mainWindow.isDestroyed()
              ? await dialog.showSaveDialog(mainWindow, options)
              : await dialog.showSaveDialog(options);
            if (result.canceled) return null;
            if (activeBackend !== backend || !trustedSender(event)) {
              throw new BackendError("AUTH_SESSION_CHANGED", "报告保存会话已变化，请重新选择");
            }
            return result.filePath ?? "";
          }, (name, args, timeout) => activeBackend.invoke(name, args, timeout),
          target => sendEvent({ event: "records.report_export_uncertain", data: { target } }));
          return { ok: true, value };
        } finally {
          choosingReportTarget = false;
        }
      }
      return { ok: true, value: await backend.invoke(method, params,
        method === "develop.import_audio_save" || method === "develop.import_audio_status" || method === "runs.analyze_import_preview"
          ? 30 * 60_000 : undefined) };
    } catch (error) {
      const code = error instanceof BackendError ? error.code : "BACKEND_ERROR";
      const message = error instanceof Error ? error.message : "后端请求失败";
      const requestMayHaveBeenSent = error instanceof BackendError ? error.requestMayHaveBeenSent : true;
      if (code === "COMMIT_UNCERTAIN" || requestMayHaveBeenSent) {
        switch (method) {
          case "config.package_apply":
            sendEvent({ event: "config.package_import_uncertain", data: { message: "配置包导入结果未确认。" } });
            break;
          case "config.update_input":
            sendEvent({ event: "config.input_update_uncertain", data: { message: "录音输入保存结果未确认。" } });
            break;
          case "config.update_output":
            sendEvent({ event: "config.output_update_uncertain", data: { message: "音频输出保存结果未确认。" } });
            break;
          case "config.update_dashboard_layout":
            sendEvent({ event: "config.dashboard_layout_update_uncertain", data: { message: "结果布局保存结果未确认。" } });
            break;
          case "config.delete":
            sendEvent({ event: "config.delete_uncertain", data: { message: "配置删除结果未确认。" } });
            break;
          case "config.update_scan":
            sendEvent({ event: "config.scan_update_uncertain", data: { message: "扫码触发设置保存结果未确认。" } });
            break;
          case "config.update_channel_metrics":
            sendEvent({ event: "config.channel_metrics_update_uncertain", data: { message: "声学参数保存结果未确认。" } });
            break;
          case "config.update_current_meter":
            sendEvent({ event: "config.current_meter_update_uncertain", data: { message: "电流表设置保存结果未确认。" } });
            break;
          case "config.update_ai":
            sendEvent({ event: "config.ai_update_uncertain", data: { message: "AI 绑定保存结果未确认。" } });
            break;
        }
      }
      return { ok: false, error: { code, message, requestMayHaveBeenSent } };
    }
  });
}

function createWindow(): void {
  mainWindow = new BrowserWindow({
    width: 1500,
    height: 940,
    minWidth: 1000,
    minHeight: 680,
    show: false,
    autoHideMenuBar: true,
    title: "精成电机声学检测系统",
    icon: resolveWindowIconPath({
      isPackaged: app.isPackaged,
      resourcesPath: process.resourcesPath,
      baseDir: __dirname,
      exists: existsSync,
    }),
    webPreferences: {
      preload: path.join(__dirname, "preload.js"),
      nodeIntegration: false,
      contextIsolation: true,
      sandbox: true,
      webSecurity: true,
    },
  });
  mainWindow.removeMenu();
  mainWindow.once("ready-to-show", () => {
    if (app.isPackaged || process.env.JINGCHEN_SMOKE_TEST !== "1") mainWindow?.show();
  });
  mainWindow.on("close", (event) => {
    if (!exitConfirmed) {
      event.preventDefault();
      app.quit();
    }
  });
  mainWindow.on("closed", () => { mainWindow = null; });
  mainWindow.webContents.setWindowOpenHandler(() => ({ action: "deny" }));
  mainWindow.webContents.on("will-navigate", (event, url) => { if (!trustedUrl(url)) event.preventDefault(); });
  mainWindow.webContents.on("will-redirect", (event, url) => { if (!trustedUrl(url)) event.preventDefault(); });
  void mainWindow.loadURL(development ? `${DEV_URL}/` : "app://desktop/index.html");
}

async function requestSafeExit(): Promise<void> {
  for (;;) {
    try {
      if (!backend) throw new BackendError("BACKEND_UNAVAILABLE", "后端尚未启动");
      await backend.shutdown(30_000);
      exitConfirmed = true;
      app.quit();
      return;
    } catch (error) {
      const message = error instanceof Error ? error.message : "未知通信错误";
      const options = {
        type: "warning" as const,
        title: "无法确认安全退出",
        message: "无法确认后端已安全保存录音并关闭。",
        detail: `${message}\n\n请重试或取消退出。强制退出可能导致录音不完整。`,
        buttons: ["重试", "取消退出", "强制退出"],
        defaultId: 0,
        cancelId: 1,
        noLink: true,
      };
      const result = mainWindow && !mainWindow.isDestroyed()
        ? await dialog.showMessageBox(mainWindow, options)
        : await dialog.showMessageBox(options);
      if (result.response === 0) continue;
      if (result.response === 2) {
        exitConfirmed = true;
        backend?.stop();
        app.quit();
      }
      handlingExit = false;
      return;
    }
  }
}

const hasLock = app.requestSingleInstanceLock();
if (!hasLock) {
  app.exit(0);
} else {
  app.on("second-instance", () => {
    if (!mainWindow) return;
    if (mainWindow.isMinimized()) mainWindow.restore();
    mainWindow.focus();
  });
  app.on("before-quit", (event) => {
    if (exitConfirmed) return;
    event.preventDefault();
    if (!handlingExit) {
      handlingExit = true;
      void requestSafeExit();
    }
  });
  void app.whenReady().then(() => {
    let env: NodeJS.ProcessEnv;
    try {
      env = sidecarEnvironment(process.env, baseDirectory());
    } catch (error) {
      dialog.showErrorBox("数据目录无效", error instanceof Error ? error.message : String(error));
      app.exit(1);
      return;
    }
    Menu.setApplicationMenu(null);
    installSecurity();
    installIpc();
    backend = new RustBackend({
      executable: backendExecutable(),
      env,
      onEvent: sendEvent,
    });
    if (process.platform === "win32") app.setAppUserModelId("com.jingcheng.acoustic");
    createWindow();
  });
}
