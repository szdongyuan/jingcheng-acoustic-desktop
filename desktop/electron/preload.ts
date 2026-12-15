import { contextBridge, ipcRenderer } from "electron";
import type { DevelopRunAudioExportRequest, DevelopRunDataExportRequest } from "./export";

type BackendEvent = { event: string; data: unknown };
type Reply = { ok: true; value: unknown } | { ok: false; error: { code: string; message: string; requestMayHaveBeenSent?: boolean } };
const playbackMethods = new Set(["records.play", "records.stop_playback", "records.playback_status"]);
const recordDeletionMethods = new Set(["records.delete_prepare", "records.delete_status", "records.delete", "records.delete_cancel"]);
const configDeletionMethods = new Set(["config.delete_prepare", "config.delete", "config.delete_status"]);
const historicalReportMethods = new Set([
  "records.report_models", "records.report_start", "records.report_status", "records.report_cancel", "records.report_rows", "records.report_save",
]);
const manualCaptureMethods = new Set(["test.start_manual", "test.start_scan", "test.stop_manual", "test.capture_status", "test.partial_analysis_status"]);
const calibrationMethods = new Set([
  "devices.calibration_start", "devices.calibration_status", "devices.calibration_cancel", "devices.calibration_apply",
]);
const managedHardwareMethods = new Set([
  'devices.managed_inputs', 'devices.register_managed_input', 'devices.rename_managed_input',
  'devices.remove_managed_input', 'devices.save_managed_calibration', 'devices.native_binding',
  'devices.bind_native_input', 'devices.enumerate', 'devices.channel_workbench_get',
  'devices.channel_workbench_save', 'devices.dyblue_endpoints_get', 'devices.dyblue_endpoints_save',
  ...calibrationMethods,
]);
const factoryMethods = new Set(["factory.status", "factory.arm", "factory.disarm"]);
const plcSettingsMethods = new Set([
  "plc.profiles", "plc.profile_status", "plc.save_profile", "plc.delete_profile", "plc.link_status", "plc.set_link", "config.plc_status", "config.update_plc",
  "plc.process_status", "plc.process_settings", "plc.process_save", "plc.process_set_link", "plc.process_read_start", "plc.process_read_status",
  "plc.limit_status", "plc.sync_limits",
  "plc.torque_config_get", "plc.torque_config_save", "plc.torque_rules_list", "plc.torque_rule_save", "plc.torque_rule_delete",
]);
const judgmentMethods = new Set(["test.judge_manual", "test.judgment_status"]);
const goldenMethods = new Set([
  "config.golden_status", "config.golden_pick_source", "config.golden_source_preview",
  "config.golden_apply", "config.golden_release_source",
]);
const configPackageMethods = new Set([
  "config.package_pick_import", "config.package_status", "config.package_apply",
  "config.package_release", "config.export",
]);
const configInputMethods = new Set(["config.input_status", "config.update_input", "config.update_develop_global"]);
const configOutputMethods = new Set(["config.output_status", "devices.enumerate_output", "config.update_output"]);
const configScanMethods = new Set(["config.scan_status", "config.update_scan"]);
const dashboardLayoutMethods = new Set(["test.dashboard_layout", "config.dashboard_layout_status", "config.update_dashboard_layout"]);
const aiBindingMethods = new Set(["config.ai_status", "config.update_ai"]);
const aiRegistryMethods = new Set(["ai.toolchain_status", "ai.save_toolchain", "ai.delete_toolchain", "ai.pick_package_dir"]);
const aiDatasetEvalMethods = new Set([
  "ai.dataset_eval_pick_dataset_dir", "ai.dataset_eval_pick_export_dir", "ai.dataset_eval_save_csv", "ai.dataset_eval_export_report",
  "ai.dataset_eval_scan", "ai.dataset_eval_scan_status", "ai.dataset_eval_scan_rows",
  "ai.dataset_eval_start", "ai.dataset_eval_status", "ai.dataset_eval_results", "ai.dataset_eval_cancel",
  "ai.dataset_eval_stft_start", "ai.dataset_eval_stft_status",
  "ai.dataset_eval_export_errors", "ai.dataset_eval_export_status", "ai.dataset_eval_export_error_rows",
  "ai.dataset_eval_play_sample", "ai.dataset_eval_stop_playback", "ai.dataset_eval_playback_status",
]);
const archiveAiInferMethods = new Set([
  "runs.archive_ai_toolchains", "runs.archive_ai_start", "runs.archive_ai_status", "runs.archive_ai_results",
  "runs.archive_ai_cancel", "runs.archive_ai_export_csv", "runs.archive_ai_export_xlsx",
]);
const currentMeterConfigMethods = new Set(["config.current_meter_status", "config.update_current_meter"]);
const channelMetricsMethods = new Set(["config.channel_metrics_status", "config.update_channel_metrics"]);
const importedAudioMethods = new Set([
  "test.record_review_open", "test.partial_review_open", "test.recovered_partial_review_open",
  "test.import_audio_pick_source", "test.import_audio_analyze", "test.import_audio_status", "test.import_audio_release",
  "test.import_audio_play_clip", "test.import_audio_clip_status", "test.import_audio_stop_clip",
]);

contextBridge.exposeInMainWorld("backend", {
  async exportDevelopRunAudio(request: DevelopRunAudioExportRequest): Promise<Reply> {
    return ipcRenderer.invoke("develop:export-run-audio", request);
  },
  async exportDevelopRunData(request: DevelopRunDataExportRequest): Promise<Reply> {
    return ipcRenderer.invoke("develop:export-run-data", request);
  },
  async writeChartOutput(request: unknown): Promise<Reply> {
    return ipcRenderer.invoke("chart:output", request);
  },
  async invokeAiDatasetEval(method: string, params: unknown = {}): Promise<Reply> {
    if (!aiDatasetEvalMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的测试集评估操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:ai-dataset-eval", method, params);
  },
  async invokeArchiveAiInfer(method: string, params: unknown = {}): Promise<Reply> {
    if (!archiveAiInferMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的批量 AI 推理操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:archive-ai-infer", method, params);
  },
  async invokeSpectrumCsv(method: string, params: unknown = {}): Promise<Reply> {
    if (method !== "test.analysis_spectrum_csv" && method !== "test.import_audio_spectrum_csv") {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的频谱导出操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invoke(method: string, params: unknown = {}): Promise<unknown> {
    const reply: Reply = await ipcRenderer.invoke("backend:invoke", method, params);
    if (reply.ok) return reply.value;
    const error = new Error(reply.error.message) as Error & { code: string };
    error.code = reply.error.code;
    throw error;
  },
  async invokePlayback(method: string, params: unknown = {}): Promise<Reply> {
    if (!playbackMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的播放操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeManualCapture(method: string, params: unknown = {}): Promise<Reply> {
    if (!manualCaptureMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的录音操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeCalibration(method: string, params: unknown = {}): Promise<Reply> {
    if (!calibrationMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的录音校准操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeManagedHardware(method: string, params: unknown = {}): Promise<Reply> {
    if (!managedHardwareMethods.has(method)) {
      return { ok: false, error: { code: 'INVALID_REQUEST', message: '无效的采集硬件操作', requestMayHaveBeenSent: false } };
    }
    try {
      const reply: Reply = await ipcRenderer.invoke('backend:invoke', method, params);
      if (reply.ok) return reply;
      return { ok: false, error: { ...reply.error,
        requestMayHaveBeenSent: reply.error.requestMayHaveBeenSent ?? false } };
    } catch (error) {
      return { ok: false, error: { code: 'BRIDGE_UNCERTAIN',
        message: error instanceof Error ? error.message : String(error), requestMayHaveBeenSent: true } };
    }
  },
  async invokeFactory(method: string, params: unknown = {}): Promise<Reply> {
    if (!factoryMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的 PLC 监听操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokePlcSettings(method: string, params: unknown = {}): Promise<Reply> {
    if (!plcSettingsMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的 PLC 设置操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeJudgment(method: string, params: unknown = {}): Promise<Reply> {
    if (!judgmentMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的判定操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeGolden(method: string, params: unknown = {}): Promise<Reply> {
    if (!goldenMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的黄金样本操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeConfigPackage(method: string, params: unknown = {}): Promise<Reply> {
    if (!configPackageMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的配置包操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeConfigInput(method: string, params: unknown = {}): Promise<Reply> {
    if (!configInputMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的录音输入配置操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeConfigOutput(method: string, params: unknown = {}): Promise<Reply> {
    if (!configOutputMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的音频输出操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeConfigScan(method: string, params: unknown = {}): Promise<Reply> {
    if (!configScanMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的扫码触发操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeFaultTypes(method: string, params: unknown = {}): Promise<Reply> {
    if (!["fault_types.list", "fault_types.add", "fault_types.delete", "config.fault_types", "config.update_fault_types"].includes(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的故障类型操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeArchiveFaultTypes(method: string, params: unknown = {}): Promise<Reply> {
    if (method !== "runs.archive_fault_type_options" && method !== "runs.archive_update_fault_type") {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的数据管理故障类型操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeDashboardLayout(method: string, params: unknown = {}, settlementToken?: number): Promise<Reply> {
    if (!dashboardLayoutMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的结果展示布局操作", requestMayHaveBeenSent: false } };
    }
    return settlementToken === undefined ? ipcRenderer.invoke("backend:invoke", method, params)
      : ipcRenderer.invoke("backend:invoke", method, params, settlementToken);
  },
  async invokeAiBinding(method: string, params: unknown = {}): Promise<Reply> {
    if (!aiBindingMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的 AI 绑定操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeAiRegistry(method: string, params: unknown = {}): Promise<Reply> {
    if (!aiRegistryMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的 AI 工具链操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:ai-registry", method, params);
  },
  async invokeCurrentMeterConfig(method: string, params: unknown = {}): Promise<Reply> {
    if (!currentMeterConfigMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的电流表配置操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeChannelMetrics(method: string, params: unknown = {}): Promise<Reply> {
    if (!channelMetricsMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的声学参数操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeImportedAudio(method: string, params: unknown = {}): Promise<Reply> {
    if (!importedAudioMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的导入音频操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeRecordDeletion(method: string, params: unknown = {}): Promise<Reply> {
    if (!recordDeletionMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的录音删除操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeConfigDeletion(method: string, params: unknown = {}): Promise<Reply> {
    if (!configDeletionMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的配置删除操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  async invokeHistoricalReport(method: string, params: unknown = {}): Promise<Reply> {
    if (!historicalReportMethods.has(method)) {
      return { ok: false, error: { code: "INVALID_REQUEST", message: "无效的统计报告操作", requestMayHaveBeenSent: false } };
    }
    return ipcRenderer.invoke("backend:invoke", method, params);
  },
  onEvent(listener: (event: BackendEvent) => void): () => void {
    if (typeof listener !== "function") throw new TypeError("listener must be a function");
    const wrapped = (_event: Electron.IpcRendererEvent, payload: BackendEvent) => listener(payload);
    ipcRenderer.on("backend:event", wrapped);
    return () => ipcRenderer.removeListener("backend:event", wrapped);
  },
});
