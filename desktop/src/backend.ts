import type { HistoricalReportMethod } from './historicalReportData';

export type BackendEvent = { event: string; data: unknown };
export type DevelopRunAudioSelection = { run_id: string; audio_id: string };
export type DevelopRunAudioExportRequest = DevelopRunAudioSelection | { selections: readonly DevelopRunAudioSelection[] };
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
export type PlaybackMethod = 'records.play' | 'records.stop_playback' | 'records.playback_status';
export type RecordDeletionMethod = 'records.delete_prepare' | 'records.delete_status' | 'records.delete' | 'records.delete_cancel';
export type ConfigDeletionMethod = 'config.delete_prepare' | 'config.delete' | 'config.delete_status';
export type ManualCaptureMethod = 'test.start_manual' | 'test.start_scan' | 'test.stop_manual' | 'test.capture_status' | 'test.partial_analysis_status';
export type CalibrationMethod = 'devices.calibration_start' | 'devices.calibration_status' | 'devices.calibration_cancel' | 'devices.calibration_apply';
export type ManagedHardwareMethod = CalibrationMethod | 'devices.managed_inputs' | 'devices.register_managed_input'
  | 'devices.rename_managed_input' | 'devices.remove_managed_input' | 'devices.save_managed_calibration'
  | 'devices.native_binding' | 'devices.bind_native_input' | 'devices.enumerate' | 'devices.channel_workbench_get'
  | 'devices.channel_workbench_save' | 'devices.dyblue_endpoints_get' | 'devices.dyblue_endpoints_save';
export type FactoryMethod = 'factory.status' | 'factory.arm' | 'factory.disarm';
export type PlcSettingsMethod = 'plc.profiles' | 'plc.profile_status' | 'plc.save_profile' | 'plc.delete_profile'
  | 'plc.link_status' | 'plc.set_link' | 'config.plc_status' | 'config.update_plc'
  | 'plc.process_status' | 'plc.process_settings' | 'plc.process_save' | 'plc.process_set_link'
  | 'plc.process_read_start' | 'plc.process_read_status' | 'plc.limit_status' | 'plc.sync_limits'
  | 'plc.torque_config_get' | 'plc.torque_config_save' | 'plc.torque_rules_list' | 'plc.torque_rule_save' | 'plc.torque_rule_delete';
export type JudgmentMethod = 'test.judge_manual' | 'test.judgment_status';
export type GoldenMethod = 'config.golden_status' | 'config.golden_pick_source' | 'config.golden_source_preview' | 'config.golden_apply' | 'config.golden_release_source';
export type ConfigPackageMethod = 'config.package_pick_import' | 'config.package_status' | 'config.package_apply' | 'config.package_release' | 'config.export';
export type ConfigInputMethod = 'config.input_status' | 'config.update_input' | 'config.update_develop_global';
export type ConfigOutputMethod = 'config.output_status' | 'devices.enumerate_output' | 'config.update_output';
export type ConfigScanMethod = 'config.scan_status' | 'config.update_scan';
export type FaultTypesMethod = 'fault_types.list' | 'fault_types.add' | 'fault_types.delete'
  | 'config.fault_types' | 'config.update_fault_types';
export type ArchiveFaultTypesMethod = 'runs.archive_fault_type_options' | 'runs.archive_update_fault_type';
export type DashboardLayoutMethod = 'test.dashboard_layout' | 'config.dashboard_layout_status' | 'config.update_dashboard_layout';
export type AiBindingMethod = 'config.ai_status' | 'config.update_ai';
export type AiRegistryMethod = 'ai.toolchain_status' | 'ai.save_toolchain' | 'ai.delete_toolchain' | 'ai.pick_package_dir';
export type AiDatasetEvalMethod = `ai.dataset_eval_${
  | 'pick_dataset_dir' | 'pick_export_dir' | 'save_csv' | 'export_report'
  | 'scan' | 'scan_status' | 'scan_rows' | 'start' | 'status' | 'results' | 'cancel'
  | 'stft_start' | 'stft_status' | 'export_errors' | 'export_status' | 'export_error_rows'
  | 'play_sample' | 'stop_playback' | 'playback_status'
}`;
export type ArchiveAiInferMethod = `runs.archive_ai_${
  | 'toolchains' | 'start' | 'status' | 'results' | 'cancel' | 'export_csv' | 'export_xlsx'
}`;
export type CurrentMeterConfigMethod = 'config.current_meter_status' | 'config.update_current_meter';
export type ChannelMetricsMethod = 'config.channel_metrics_status' | 'config.update_channel_metrics';
export type ImportedAudioMethod = 'test.record_review_open' | 'test.partial_review_open' | 'test.recovered_partial_review_open'
  | 'test.import_audio_pick_source' | 'test.import_audio_analyze'
  | 'test.import_audio_status' | 'test.import_audio_release' | 'test.import_audio_play_clip'
  | 'test.import_audio_stop_clip' | 'test.import_audio_clip_status';
export type SpectrumCsvMetric = 'fft' | 'octave';
export type RecordingSpectrumSource = { job_id: string } & (
  { audio_data_id: string; request_id?: never } | { request_id: string; audio_data_id?: never }
);
export type ImportedSpectrumSource = { source_token: string; analysis_id: string };
type SpectrumCsvOptions = { source_channel: number; metric: SpectrumCsvMetric; visible_hz?: readonly [number, number] };
export type SpectrumCsvQuery =
  | { method: 'test.analysis_spectrum_csv'; params: RecordingSpectrumSource & SpectrumCsvOptions }
  | { method: 'test.import_audio_spectrum_csv'; params: ImportedSpectrumSource & SpectrumCsvOptions };
type OperationReply = { ok: true; value: unknown } | { ok: false; error: { code: string; message: string; requestMayHaveBeenSent: boolean } };

declare global {
  interface Window {
    backend?: {
      exportDevelopRunAudio?(request: DevelopRunAudioExportRequest): Promise<unknown>;
      exportDevelopRunData?(request: DevelopRunDataExportRequest): Promise<unknown>;
      writeChartOutput?(request: import('./chartOutput').ChartOutputRequest): Promise<unknown>;
      invokeSpectrumCsv?(method: SpectrumCsvQuery['method'], params: SpectrumCsvQuery['params']): Promise<unknown>;
      invoke<T = unknown>(method: string, params?: Record<string, unknown>): Promise<T>;
      invokePlayback?(method: PlaybackMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeRecordDeletion?(method: RecordDeletionMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeConfigDeletion?(method: ConfigDeletionMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeHistoricalReport?(method: HistoricalReportMethod | 'records.report_save', params: Record<string, unknown>): Promise<unknown>;
      invokeManualCapture?(method: ManualCaptureMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeCalibration?(method: CalibrationMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeManagedHardware?(method: ManagedHardwareMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeFactory?(method: FactoryMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokePlcSettings?(method: PlcSettingsMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeJudgment?(method: JudgmentMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeGolden?(method: GoldenMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeConfigPackage?(method: ConfigPackageMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeConfigInput?(method: ConfigInputMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeConfigOutput?(method: ConfigOutputMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeConfigScan?(method: ConfigScanMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeFaultTypes?(method: FaultTypesMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeArchiveFaultTypes?(method: ArchiveFaultTypesMethod, params: Record<string, unknown>): Promise<unknown>;
      invokeDashboardLayout?(method: DashboardLayoutMethod, params?: Record<string, unknown>, settlementToken?: number): Promise<unknown>;
      invokeAiBinding?(method: AiBindingMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeAiRegistry?(method: AiRegistryMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeAiDatasetEval?(method: AiDatasetEvalMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeArchiveAiInfer?(method: ArchiveAiInferMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeCurrentMeterConfig?(method: CurrentMeterConfigMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeChannelMetrics?(method: ChannelMetricsMethod, params?: Record<string, unknown>): Promise<unknown>;
      invokeImportedAudio?(method: ImportedAudioMethod, params?: Record<string, unknown>): Promise<unknown>;
      onEvent(listener: (event: BackendEvent) => void): () => void;
    };
  }
}

// Errors crossing Electron's context bridge lose custom Error properties.
// State-changing controls keep delivery uncertainty in the structured reply.
async function requestOperation(request: (() => Promise<unknown>) | undefined, label: string): Promise<OperationReply> {
  if (!request) {
    return { ok: false, error: { code: 'BACKEND_UNAVAILABLE', message: `${label}桥接不可用，请重新启动应用。`, requestMayHaveBeenSent: false } };
  }
  try {
    const raw = await request();
    if (typeof raw === 'object' && raw !== null && 'ok' in raw) {
      const reply = raw as { ok?: unknown; value?: unknown; error?: { code?: unknown; message?: unknown; requestMayHaveBeenSent?: unknown } };
      if (reply.ok === true && 'value' in reply) return { ok: true, value: reply.value };
      if (reply.ok === false && typeof reply.error?.code === 'string' && typeof reply.error.message === 'string') {
        return { ok: false, error: { code: reply.error.code, message: reply.error.message, requestMayHaveBeenSent: reply.error.requestMayHaveBeenSent !== false } };
      }
    }
    return { ok: false, error: { code: 'INVALID_REPLY', message: `${label}后端返回了无效结果。`, requestMayHaveBeenSent: true } };
  } catch (error) {
    return { ok: false, error: { code: 'BRIDGE_UNCERTAIN', message: errorMessage(error), requestMayHaveBeenSent: true } };
  }
}

export function invokePlayback(method: PlaybackMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokePlayback;
  return requestOperation(request && (() => request(method, params)), '播放');
}

export function exportDevelopRunAudio(params: DevelopRunAudioExportRequest) {
  const request = window.backend?.exportDevelopRunAudio;
  return requestOperation(request && (() => request(params)), '录音导出');
}

export function exportDevelopRunData(params: DevelopRunDataExportRequest) {
  const request = window.backend?.exportDevelopRunData;
  return requestOperation(request && (() => request(params)), '数据导出');
}

export function invokeArchiveFaultTypes(method: ArchiveFaultTypesMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeArchiveFaultTypes;
  return requestOperation(request && (() => request(method, params)), '故障类型');
}

export function invokeRecordDeletion(method: RecordDeletionMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeRecordDeletion;
  return requestOperation(request && (() => request(method, params)), '删除录音');
}

export function invokeConfigDeletion(method: ConfigDeletionMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeConfigDeletion;
  return requestOperation(request && (() => request(method, params)), '配置删除');
}

export async function invokeHistoricalReport<T = unknown>(method: HistoricalReportMethod | 'records.report_save', params: Record<string, unknown>): Promise<T> {
  const request = window.backend?.invokeHistoricalReport;
  const result = await requestOperation(request && (() => request(method, params)), '统计报告');
  if (!result.ok) throw Object.assign(new Error(result.error.message), result.error);
  return result.value as T;
}

export function invokeManualCapture(method: ManualCaptureMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeManualCapture;
  return requestOperation(request && (() => request(method, params)), '录音');
}

export function invokeCalibration(method: CalibrationMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeCalibration;
  return requestOperation(request && (() => request(method, params)), '录音校准');
}

export function invokeManagedHardwareReply(method: ManagedHardwareMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeManagedHardware;
  return requestOperation(request && (() => request(method, params)), '采集硬件');
}

export async function invokeManagedHardware<T>(method: ManagedHardwareMethod, params: Record<string, unknown> = {}): Promise<T> {
  const result = await invokeManagedHardwareReply(method, params);
  if (!result.ok) throw Object.assign(new Error(result.error.message), result.error);
  return result.value as T;
}

// Only recognized pre-commit rejections are safe to compensate without a readback.
const managedHardwareRejections = new Set([
  'INVALID_ARGUMENT', 'INVALID_REQUEST', 'FORBIDDEN', 'UNAUTHENTICATED', 'AUTH_SESSION_CHANGED', 'METHOD_NOT_FOUND',
  'BACKEND_BUSY', 'BACKEND_UNAVAILABLE', 'RESOURCE_BUSY', 'CAPTURE_BUSY', 'FACTORY_BUSY', 'FACTORY_DEVICE_BUSY', 'SHUTTING_DOWN',
  'WORKBENCH_INVALID', 'WORKBENCH_RANGE_CONFLICT', 'DYBLUE_RANGE_MISMATCH', 'STORAGE_ERROR', 'STORAGE_UNAVAILABLE',
  'DATABASE_ERROR', 'DEVICE_ERROR',
  'MANAGED_INPUT_IN_USE', 'MANAGED_INPUT_STALE', 'MANAGED_INPUT_CAPACITY', 'MANAGED_INPUT_ALIAS_EXISTS',
  'MANAGED_INPUT_SCHEMA', 'MANAGED_INPUT_REVISION_LIMIT', 'NATIVE_BINDING_STALE', 'NATIVE_BINDING_ARGUMENT',
  'NATIVE_BINDING_SCHEMA', 'NATIVE_BINDING_DATABASE', 'NATIVE_BINDING_MACHINE',
]);

export function isAmbiguousWriteError(error: unknown): boolean {
  const details = error as { code?: string; requestMayHaveBeenSent?: boolean } | null | undefined;
  // TIMEOUT, BRIDGE_UNCERTAIN and both *_COMMIT_UNCERTAIN codes deliberately aren't rejections.
  return details?.requestMayHaveBeenSent === true || !details?.code || !managedHardwareRejections.has(details.code);
}

export function invokeFactory(method: FactoryMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeFactory;
  return requestOperation(request && (() => request(method, params)), 'PLC 监听');
}

export function invokePlcSettings(method: PlcSettingsMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokePlcSettings;
  return requestOperation(request && (() => request(method, params)), 'PLC 设置');
}

export function invokeJudgment(method: JudgmentMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeJudgment;
  return requestOperation(request && (() => request(method, params)), '判定');
}

export function invokeGolden(method: GoldenMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeGolden;
  return requestOperation(request && (() => request(method, params)), '黄金样本');
}

export function invokeConfigPackage(method: ConfigPackageMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeConfigPackage;
  return requestOperation(request && (() => request(method, params)), '配置包');
}

export function invokeConfigInput(method: ConfigInputMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeConfigInput;
  return requestOperation(request && (() => request(method, params)), '录音输入');
}

export function invokeConfigOutput(method: ConfigOutputMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeConfigOutput;
  return requestOperation(request && (() => request(method, params)), '音频输出');
}

export function invokeConfigScan(method: ConfigScanMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeConfigScan;
  return requestOperation(request && (() => request(method, params)), '扫码触发');
}

export function invokeDashboardLayout(method: DashboardLayoutMethod, params: Record<string, unknown>, settlementToken?: number) {
  const request = window.backend?.invokeDashboardLayout;
  return requestOperation(request && (() => request(method, params, settlementToken)), '结果展示布局');
}

export function invokeAiBinding(method: AiBindingMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeAiBinding;
  return requestOperation(request && (() => request(method, params)), 'AI 绑定');
}

export function invokeFaultTypes(method: FaultTypesMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeFaultTypes;
  return requestOperation(request && (() => request(method, params)), '故障类型');
}

export function invokeAiRegistry(method: AiRegistryMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeAiRegistry;
  return requestOperation(request && (() => request(method, params)), 'AI 工具链');
}

export function invokeAiDatasetEval(method: AiDatasetEvalMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeAiDatasetEval;
  return requestOperation(request && (() => request(method, params)), '测试集评估');
}

export function invokeArchiveAiInfer(method: ArchiveAiInferMethod, params: Record<string, unknown> = {}) {
  const request = window.backend?.invokeArchiveAiInfer;
  return requestOperation(request && (() => request(method, params)), 'AI 批量推理');
}

export function invokeCurrentMeterConfig(method: CurrentMeterConfigMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeCurrentMeterConfig;
  return requestOperation(request && (() => request(method, params)), '电流表设置');
}

export function invokeChannelMetrics(method: ChannelMetricsMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeChannelMetrics;
  return requestOperation(request && (() => request(method, params)), '声学参数');
}

export function invokeImportedAudio(method: ImportedAudioMethod, params: Record<string, unknown>) {
  const request = window.backend?.invokeImportedAudio;
  return requestOperation(request && (() => request(method, params)), '导入音频分析');
}

export function invokeSpectrumCsv(query: SpectrumCsvQuery) {
  const request = window.backend?.invokeSpectrumCsv;
  return requestOperation(request && (() => request(query.method, query.params)), '频谱 CSV');
}

export function invoke<T>(method: string, params: Record<string, unknown> = {}): Promise<T> {
  if (!window.backend) {
    return Promise.reject(new Error('无法连接桌面后端，请通过 Electron 启动应用。'));
  }
  return window.backend.invoke<T>(method, params);
}

const backendBusyPhrases = [
  '已有后台查询或判定正在执行',
  '已有后台保存或导出任务正在执行',
  '同时进行的后台查询过多',
  '已有后台操作正在完成',
];

export function isBackendBusyError(error: unknown): boolean {
  const matchesMessage = (message: unknown) => typeof message === 'string'
    && backendBusyPhrases.some(phrase => message.includes(phrase));
  if (error instanceof Error) {
    return ('code' in error && error.code === 'BACKEND_BUSY') || matchesMessage(error.message);
  }
  if (typeof error !== 'object' || error === null || !('ok' in error) || error.ok !== false || !('error' in error)) return false;
  const details = error.error;
  return typeof details === 'object' && details !== null && 'code' in details
    && (details.code === 'BACKEND_BUSY' || (details.code === 'BRIDGE_UNCERTAIN'
      && 'message' in details && matchesMessage(details.message)));
}

// Read-only: a mutation with an uncertain reply may already have committed.
// An inactive request returns undefined; never deliver its result or retry it.
export async function retryReadOnBackendBusy<T>(request: () => Promise<T>,
  { isActive, maxRetries = 3, baseDelayMs = 75 }: { isActive: () => boolean; maxRetries?: number; baseDelayMs?: number },
): Promise<T | undefined> {
  for (let attempt = 0; isActive(); attempt += 1) {
    try {
      const reply = await request();
      if (!isActive()) return;
      if (attempt >= maxRetries || !isBackendBusyError(reply)) return reply;
    } catch (error) {
      if (!isActive()) return;
      if (attempt >= maxRetries || !isBackendBusyError(error)) throw error;
    }
    await new Promise(resolve => setTimeout(resolve, baseDelayMs * (attempt + 1)));
  }
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
