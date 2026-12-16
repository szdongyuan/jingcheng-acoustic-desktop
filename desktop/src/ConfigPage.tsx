import { useEffect, useRef, useState, type FormEvent, type RefObject } from 'react';
import { dictionary } from './analysisData';
import { errorMessage, invoke, invokeAiBinding, invokeConfigInput, invokeConfigPackage } from './backend';
import { ChannelMetricsDialog } from './ChannelMetricsDialog';
import { ConfigInputDialog, ConfigInputFields, prepareConfigInputEdit, type InputUpdate } from './ConfigInputDialog';
import { ConfigOutputDialog } from './ConfigOutputDialog';
import { ConfigPackageImportDialog, type ImportedPackage } from './ConfigPackageImportDialog';
import { canBindPlc, ConfigPlcBindingField, ConfigPlcDialog } from './ConfigPlcDialog';
import { CurrentMeterDialog } from './CurrentMeterDialog';
import { GoldenSampleDialog } from './GoldenSampleDialog';
import { isPlcId as isDecimalId } from './plcSettingsData';
import { ScanTriggerDialog } from './ScanTriggerDialog';
import { ConfigAiBindingDialog } from './ConfigAiBindingDialog';
import { DashboardLayoutDialog } from './DashboardLayoutDialog';
import { ConfigDeletionDialog } from './ConfigDeletionDialog';
import { FaultTypesDialog } from './FaultTypesDialog';
import { DevelopConfigEditor, type GlobalFields } from './DevelopConfigEditor';
import { ProductionConfigDialog, type ProductionConfigSelection } from './ProductionConfigDialog';
import { useDevelopConfigSections } from './developConfigSections';
import { isWaitingForPlcFinish, type DevelopFactory } from './developFactory';
import './DevelopConfigPage.css';
import './DevelopManagementPages.css';

type ConfigRow = { config_id: number | string; config_name: string; [key: string]: unknown };
type ConfigResult = { configs: ConfigRow[]; total: number; page: number; page_size: number };
type ConfigDetail = { config: Record<string, unknown>; channels: Record<string, unknown>[]; ai_binding: Record<string, unknown> | null };
type Status = {
  database?: { schema?: string; path?: string };
  recording?: { phase?: string; resources_busy?: boolean };
  capabilities?: { golden_config?: boolean; config_package_import?: boolean; config_package_golden_export?: boolean; config_package_ai?: boolean; config_input_edit?: boolean; config_output_edit?: boolean; config_scan_edit?: boolean; config_channel_metrics_edit?: boolean; config_plc_edit?: boolean; plc_limit_sync?: boolean; config_current_meter_edit?: boolean; config_ai_edit?: boolean; config_dashboard_layout_edit?: boolean; config_delete?: boolean; fault_type_config?: boolean };
};
type TimingSnapshot = { config_name: string; record_duration: number; analysis_duration: number; analysis_window_offset_ms: number; allow_incomplete_recording_analysis: number; updated_time: string | null };
type BasicDialog = { kind: 'create' } | { kind: 'rename'; id: string } | { kind: 'timing'; id: string; expected: TimingSnapshot } | { kind: 'export'; id: string };
type Dialog = BasicDialog
  | { kind: 'golden' | 'metrics'; id: string; initialChannel?: number }
  | { kind: 'input' | 'output' | 'scan' | 'plc' | 'current-meter' | 'ai' | 'dashboard-layout' | 'delete' | 'fault-types'; id: string }
  | { kind: 'package-import' | 'production-selection' };
type Notice = { message: string; warnings?: string[]; checkResult?: boolean };
type GlobalDraft = { id: string; expected: TimingSnapshot; fields: GlobalFields };
export type ConfigLeaveGuard = RefObject<((proceed: () => void) => void) | null>;

// Keep unresolved locks across tab unmounts, but not across login sessions.
const sessionReadbacks = new WeakMap<object, Set<string>>();
const serverReadbackSession = {};

const labels: Record<string, string> = { record_duration: '录音时长', analysis_duration: '分析时长', sample_rate: '采样率', plc_id: 'PLC', input_hardware_device_id: '输入硬件 ID', created_time: '创建时间', updated_time: '更新时间', description: '描述' };
function formatValue(value: unknown) { if (value === null || value === undefined || value === '') return '—'; if (typeof value === 'object') return JSON.stringify(value); return String(value); }
function ErrorBanner({ message }: { message: string }) { return <div className="error-banner" role="alert"><span>!</span><div>{message}</div></div>; }
function isBasicDialog(dialog: Dialog): dialog is BasicDialog {
  return dialog.kind === 'create' || dialog.kind === 'rename' || dialog.kind === 'timing' || dialog.kind === 'export';
}
function exactConfigId(row: Record<string, unknown>): string | null {
  if (row.config_id_exact !== undefined) return isDecimalId(row.config_id_exact) ? row.config_id_exact : null;
  const id = row.config_id;
  if (isDecimalId(id)) return id;
  return typeof id === 'number' && Number.isSafeInteger(id) && id > 0 ? String(id) : null;
}
function timingSnapshot(config: Record<string, unknown>): TimingSnapshot | null {
  const { config_name, record_duration, analysis_duration, analysis_window_offset_ms, allow_incomplete_recording_analysis, updated_time } = config;
  if (typeof config_name !== 'string' || typeof record_duration !== 'number' || !Number.isFinite(record_duration)
    || typeof analysis_duration !== 'number' || !Number.isFinite(analysis_duration)
    || typeof analysis_window_offset_ms !== 'number' || !Number.isSafeInteger(analysis_window_offset_ms)
    || (allow_incomplete_recording_analysis !== 0 && allow_incomplete_recording_analysis !== 1)
    || !(typeof updated_time === 'string' || updated_time === null)) return null;
  return { config_name, record_duration, analysis_duration, analysis_window_offset_ms, allow_incomplete_recording_analysis, updated_time };
}

function globalFields(snapshot: TimingSnapshot): GlobalFields {
  return { name: snapshot.config_name, record: String(snapshot.record_duration), analysis: String(snapshot.analysis_duration),
    offset: String(snapshot.analysis_window_offset_ms), allowIncomplete: snapshot.allow_incomplete_recording_analysis === 1 };
}
function scaledSeconds(value: string): bigint | null {
  if (value.length > 24 || !/^\d+(?:\.\d{1,17})?$/.test(value)) return null;
  const [whole, fraction = ''] = value.split('.');
  const scale = 100_000_000_000_000_000n;
  const result = BigInt(whole) * scale + BigInt(fraction.padEnd(17, '0') || '0');
  return result >= scale / 10n && result <= 3600n * scale ? result : null;
}

function prepareTiming(draft: GlobalDraft) {
  const { name, record, analysis, offset, allowIncomplete } = draft.fields;
  const recording = scaledSeconds(record);
  const duration = scaledSeconds(analysis);
  const offsetMs = offset.trim() ? Number(offset) : NaN;
  if (!name.trim() || recording === null || duration === null || !Number.isSafeInteger(offsetMs)
    || offsetMs < 0 || offsetMs > 3_600_000 || duration + BigInt(offsetMs) * 100_000_000_000_000n > recording) return null;
  return { config_name: name, expected: draft.expected,
    timing: { record_seconds: record, analysis_seconds: analysis, analysis_window_offset_ms: offsetMs,
      allow_incomplete_recording_analysis: allowIncomplete } };
}

function ConfigFactoryLockBanner({ factory, controlsEnabled, onOpenPlcHardware }: {
  factory?: DevelopFactory; controlsEnabled: boolean; onOpenPlcHardware?: () => void;
}) {
  const view = factory?.view;
  const snapshot = view?.snapshot;
  let message = '当前 PLC 自动检测已开启，测试配置已锁定为只读；请在 PLC硬件 中断开连接后编辑。';
  let action: 'disarm' | 'recheck' | undefined;
  let canDisarm = false;
  if (view?.command || snapshot?.phase === 'preparing' || snapshot?.phase === 'disarming') {
    message = '当前 PLC 连接状态正在切换，测试配置已暂时锁定。';
    if (snapshot?.armId != null) action = 'disarm';
  } else if (view && !view.confirmed) {
    message = '当前 PLC 检测状态待核对，测试配置已暂时锁定。';
    action = 'recheck';
  } else if (snapshot?.armId != null) {
    action = 'disarm';
    canDisarm = snapshot.canDisarm;
    const connectionLabel = factory?.label ? `（${factory.label}）` : '';
    message = canDisarm ? `当前 PLC 自动检测已开启${connectionLabel}，测试配置已锁定为只读；断开连接后可编辑配置。`
      : isWaitingForPlcFinish(snapshot.stations) ? '当前工位正在等待 PLC 复位完成位，测试配置已锁定；完成回传后可断开连接。'
        : '当前工位正在执行录音、分析或结果回传，测试配置已锁定；结束后可断开连接。';
  }
  return <div className="develop-config-lock-banner develop-lock-banner" data-testid="config-factory-lock-banner" role="status">
    <p>{message}</p>
    {(action || onOpenPlcHardware) && <div className="develop-management-actions">
      {action === 'disarm' && <button type="button" className="secondary compact" data-testid="config-factory-disarm"
        disabled={!controlsEnabled || !canDisarm} onClick={factory?.disarm}>断开连接</button>}
      {action === 'recheck' && <button type="button" className="secondary compact" disabled={!controlsEnabled}
        onClick={() => void factory?.refresh()}>核对 PLC 状态</button>}
      {onOpenPlcHardware && <button type="button" className="secondary compact" data-testid="config-goto-plc"
        disabled={!controlsEnabled} onClick={onOpenPlcHardware}>前往 PLC硬件</button>}
    </div>}
    {view?.commandError && <p className="statistics-error" role="alert">{view.commandError}</p>}
  </div>;
}

export function ConfigsPage({ status = null, role, factoryLocked = false, developFactory, controlsEnabled = true, onOpenPlcHardware, productionSelection, leaveGuard, onConfigRenamed, plcLimitReceipts, onDialogChange, onImportUncertain, onInputUncertain, onOutputUncertain, onScanUncertain, onMetricsUncertain, onCurrentMeterUncertain, onAiUncertain, onDashboardLayoutUncertain, onDashboardLayoutSaved, onConfigDeleted, onConfigDeletionUncertain }: {
  status?: Status | null;
  role?: string;
  factoryLocked?: boolean;
  developFactory?: DevelopFactory;
  controlsEnabled?: boolean;
  onOpenPlcHardware?: () => void;
  productionSelection?: ProductionConfigSelection;
  leaveGuard?: ConfigLeaveGuard;
  onConfigRenamed?: () => void;
  plcLimitReceipts?: Map<string, string>;
  onDialogChange?: (open: boolean) => void;
  onImportUncertain?: () => void;
  onInputUncertain?: () => void;
  onOutputUncertain?: () => void;
  onScanUncertain?: () => void;
  onMetricsUncertain?: () => void;
  onCurrentMeterUncertain?: () => void;
  onAiUncertain?: () => void;
  onDashboardLayoutUncertain?: () => void;
  onDashboardLayoutSaved?: (configId: string) => void;
  onConfigDeleted?: (configId: string) => void;
  onConfigDeletionUncertain?: () => void;
}) {
  const [rows, setRows] = useState<ConfigRow[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(true);
  const [revision, setRevision] = useState(0);
  const [page, setPage] = useState(1);
  const [total, setTotal] = useState(0);
  const [pageSize, setPageSize] = useState(50);
  const [detail, setDetail] = useState<ConfigDetail | null>(null);
  const [detailError, setDetailError] = useState('');
  const [detailReadRevision, setDetailReadRevision] = useState<number | null>(null);
  const [detailBusy, setDetailBusy] = useState(false);
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [name, setName] = useState('');
  const [dialogError, setDialogError] = useState('');
  const [uncertain, setUncertain] = useState(false);
  const [stale, setStale] = useState(false);
  const [recordSeconds, setRecordSeconds] = useState('');
  const [analysisSeconds, setAnalysisSeconds] = useState('');
  const [offsetMs, setOffsetMs] = useState('');
  const [allowIncomplete, setAllowIncomplete] = useState(false);
  const [includeGoldenSamples, setIncludeGoldenSamples] = useState(false);
  const [includeAiToolchain, setIncludeAiToolchain] = useState(false);
  const [includeAiPackage, setIncludeAiPackage] = useState(false);
  const [exportAiConfig, setExportAiConfig] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [globalDraft, setGlobalDraft] = useState<GlobalDraft | null>(null);
  const [globalError, setGlobalError] = useState('');
  // App already supplies a new PLC receipts map on each login; standalone pages use their renderer session.
  const readbackSession = plcLimitReceipts ?? (typeof window === 'undefined' ? serverReadbackSession : window);
  const readbacks = sessionReadbacks.get(readbackSession);
  const readbackKeyFor = (id: string) => JSON.stringify([status?.database?.path ?? '', id]);
  const readbackKey = selected === null ? null : readbackKeyFor(selected);
  // A refresh revision is meaningful only within this mount, not after returning to the tab.
  const [readbackRequests, setReadbackRequests] = useState<Record<string, number | null>>({});
  const readbackRevision = readbackKey !== null && readbacks?.has(readbackKey) ? readbackRequests[readbackKey] ?? null : undefined;
  const readbackRequired = readbackRevision !== undefined;
  const [pendingNavigation, setPendingNavigation] = useState<(() => void) | null>(null);
  const [localPlcLimitReceipts] = useState(() => new Map<string, string>());
  const inFlight = useRef(false);
  const lifetime = useRef(0);
  const detailConfigIdRef = useRef<string | null>(null);
  const develop = status?.database?.schema === 'develop';
  const maintenanceRole = role === '管理员' || role === '工程师';
  const canWrite = maintenanceRole && ['unavailable', 'not_ready', 'idle', 'stopped'].includes(status?.recording?.phase || '');
  const goldenAvailable = status?.capabilities?.golden_config === true;
  const configResourcesAvailable = canWrite && status?.recording?.resources_busy !== true;
  const canEditGolden = goldenAvailable && configResourcesAvailable && !factoryLocked;
  const inputAvailable = status?.capabilities?.config_input_edit === true;
  const canReadInput = inputAvailable && configResourcesAvailable;
  const canEditInput = canReadInput && !factoryLocked;
  const outputAvailable = status?.capabilities?.config_output_edit === true;
  const canEditOutput = outputAvailable && configResourcesAvailable && !factoryLocked;
  const scanAvailable = status?.capabilities?.config_scan_edit === true;
  const canEditScan = scanAvailable && configResourcesAvailable && !factoryLocked;
  const metricsAvailable = status?.capabilities?.config_channel_metrics_edit === true;
  const canEditMetrics = metricsAvailable && configResourcesAvailable && !factoryLocked;
  const faultTypesAvailable = status?.capabilities?.fault_type_config === true;
  const canEditFaultTypes = faultTypesAvailable && configResourcesAvailable && !factoryLocked;
  const plcAvailable = status?.capabilities?.config_plc_edit === true;
  const canEditPlc = plcAvailable && configResourcesAvailable && !factoryLocked;
  const canReadPlcLimits = maintenanceRole && status?.capabilities?.plc_limit_sync === true;
  const canOpenPlc = canEditPlc || canReadPlcLimits;
  const currentMeterAvailable = status?.capabilities?.config_current_meter_edit === true;
  const canEditCurrentMeter = currentMeterAvailable && configResourcesAvailable && !factoryLocked;
  const aiAvailable = status?.capabilities?.config_ai_edit === true;
  const canEditAi = aiAvailable && configResourcesAvailable && !factoryLocked;
  const dashboardLayoutAvailable = status?.capabilities?.config_dashboard_layout_edit === true;
  const canEditDashboardLayout = dashboardLayoutAvailable && configResourcesAvailable && !factoryLocked;
  const deletionAvailable = status?.capabilities?.config_delete === true;
  const canDelete = deletionAvailable && configResourcesAvailable && !factoryLocked && !readbackRequired;
  const importAvailable = status?.capabilities?.config_package_import === true;
  const goldenExportAvailable = status?.capabilities?.config_package_golden_export === true;
  const aiPackageAvailable = status?.capabilities?.config_package_ai === true;
  const canImport = importAvailable && configResourcesAvailable && !factoryLocked;
  const canIncludeGolden = goldenExportAvailable && configResourcesAvailable;
  const exportId = dialog?.kind === 'export' ? dialog.id : null;
  const canProbeExportAi = aiPackageAvailable && configResourcesAvailable && !factoryLocked;
  const canIncludeAi = canProbeExportAi && exportId !== null && exportAiConfig === exportId;
  const goldenExportBlocked = exportId !== null && includeGoldenSamples && !canIncludeGolden;
  const aiExportBlocked = exportId !== null && includeAiToolchain && !canIncludeAi;
  const current = selected === null ? undefined : rows.find(row => exactConfigId(row) === selected);
  const detailMatchesSelection = selected !== null && !!current && !!detail && exactConfigId(detail.config) === selected;
  const canSubmitExport = !develop || (configResourcesAvailable && !factoryLocked && detailMatchesSelection);
  const exportBlocked = goldenExportBlocked || aiExportBlocked || (exportId !== null && !canSubmitExport);
  // A transient factory or recording lock must not discard the export options.
  const exportPaused = develop && exportId !== null && maintenanceRole
    && (factoryLocked || status?.recording?.resources_busy === true);

  useEffect(() => {
    let active = true;
    setBusy(true); setError('');
    invoke<ConfigResult>('config.list', { page, page_size: 50 }).then(value => {
      if (active) {
        setRows(value.configs); setTotal(value.total); setPageSize(value.page_size);
        setSelected(previous => {
          const ids = value.configs.map(exactConfigId);
          return previous !== null && ids.includes(previous) ? previous : ids.find(id => id !== null) ?? null;
        });
      }
    }).catch(err => { if (active) { setRows([]); setTotal(0); setError(errorMessage(err)); } }).finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [revision, page]);
  useEffect(() => {
    let active = true;
    setDetailError('');
    if (selected === null) {
      detailConfigIdRef.current = null;
      setDetail(null);
      setDetailBusy(false);
      return () => { active = false; };
    }
    const switching = detailConfigIdRef.current !== selected;
    if (switching) {
      setDetail(null);
      setDetailBusy(true);
    }
    invoke<ConfigDetail>('config.get', { config_id: selected }).then(value => {
      if (active) {
        const config = dictionary(dictionary(value)?.config);
        if (!config || exactConfigId(config) !== selected) throw new Error('后端未返回当前配置详情。');
        detailConfigIdRef.current = selected;
        setDetail(value);
        setDetailReadRevision(revision);
      }
    }).catch(err => {
      if (active) setDetailError(errorMessage(err));
    }).finally(() => {
      if (active) setDetailBusy(false);
    });
    return () => { active = false; };
  }, [selected, revision]);
  useEffect(() => () => { lifetime.current += 1; onDialogChange?.(false); }, [onDialogChange]);
  useEffect(() => {
    setExportAiConfig(null);
    if (!canProbeExportAi || exportId === null) return;
    let active = true;
    void invokeAiBinding('config.ai_status', { config_id: exportId }).then(reply => {
      if (!active || !reply.ok) return;
      const binding = dictionary(reply.value);
      if (binding?.config_id === exportId && binding.enabled === true && typeof binding.toolchain_id === 'string'
        && binding.toolchain_id.trim() && Array.isArray(binding.toolchains)
        && binding.toolchains.some(tool => dictionary(tool)?.toolchain_id === binding.toolchain_id)) {
        setExportAiConfig(exportId);
      }
    });
    return () => { active = false; };
  }, [canProbeExportAi, exportId]);
  useEffect(() => {
    if (dialog && isBasicDialog(dialog) && !saving && !canWrite && !dialogError && !exportPaused) {
      setDialog(null); onDialogChange?.(false); setNotice({ message: '录音状态或用户权限已变化，请确认后重试。', checkResult: true });
    }
  }, [canWrite, dialog, saving, dialogError, exportPaused, onDialogChange]);

  const pages = Math.max(1, Math.ceil(total / (pageSize || 50)));
  const globalSnapshot = develop && detailMatchesSelection && detail ? timingSnapshot(detail.config) : null;
  const draft = globalDraft?.id === selected ? globalDraft : null;
  const fields = draft?.fields ?? (globalSnapshot && globalFields(globalSnapshot));
  const timingDirty = !!draft && JSON.stringify(draft.fields) !== JSON.stringify(globalFields(draft.expected));
  const canEditGlobal = configResourcesAvailable && !factoryLocked && !busy && !detailBusy && detailMatchesSelection;
  const { input, plc } = useDevelopConfigSections(develop ? selected : null, revision, canReadInput, canEditPlc,
    readbackRequired, inputAvailable && maintenanceRole);
  const readbackDetailInvalid = readbackRequired && detailReadRevision === revision && detailMatchesSelection && !globalSnapshot;
  const detailProblem = detailError || (readbackDetailInvalid ? '配置全局参数不可读取。' : '');
  useEffect(() => {
    if (readbackKey === null || readbackRevision == null || revision < readbackRevision || detailReadRevision !== revision
      || detailProblem || !globalSnapshot || (inputAvailable && !input.fresh) || (plcAvailable && !plc.fresh)) return;
    readbacks?.delete(readbackKey);
    setReadbackRequests(current => {
      const next = { ...current };
      delete next[readbackKey];
      return next;
    });
    setGlobalError('');
  }, [readbacks, readbackKey, readbackRevision, revision, detailReadRevision, detailProblem, globalSnapshot, inputAvailable, input.fresh, plcAvailable, plc.fresh]);
  const globalDirty = timingDirty || input.dirty || plc.dirty;
  const inputChange = input.dirty && input.ready && prepareConfigInputEdit(input.ready.snapshot, input.ready.draft, true);
  const plcChange = plc.dirty && plc.ready && canBindPlc(plc.ready.snapshot, plc.ready.draft)
    && { revision: plc.ready.snapshot.revision, plc_id: plc.ready.draft };
  const editProblem = input.dirty && !inputChange ? '请核对所选录音通道、监听增益和黄金样本绑定。'
    : plc.dirty && !plcChange ? '请为当前配置选择有效的 PLC 工位。' : '';
  const boundWithoutChannels = input.ready && input.ready.draft.hardware_id !== null && !input.ready.draft.selected_channels.length;
  const savingBlocked = !!editProblem || !!boundWithoutChannels || (input.dirty && !canEditInput) || (plc.dirty && !canEditPlc);

  function editGlobal<Key extends keyof GlobalFields>(key: Key, value: GlobalFields[Key]) {
    if (!globalSnapshot || selected === null || !canEditGlobal || readbackRequired || inFlight.current) return;
    setGlobalDraft(previous => {
      const target = previous?.id === selected ? previous : { id: selected, expected: globalSnapshot, fields: globalFields(globalSnapshot) };
      const nextFields = { ...target.fields, [key]: value };
      if (JSON.stringify(nextFields) === JSON.stringify(globalFields(target.expected))) return null;
      return { ...target, fields: nextFields };
    });
    setGlobalError('');
    setNotice(null);
  }

  function discardGlobal() {
    setGlobalDraft(null);
    input.reset();
    plc.reset();
    setGlobalError('');
  }

  function requireReadback(configId: string, requestedRevision: number | null = null) {
    const key = readbackKeyFor(configId);
    const locked = sessionReadbacks.get(readbackSession) ?? new Set<string>();
    locked.add(key);
    sessionReadbacks.set(readbackSession, locked);
    setReadbackRequests(current => ({ ...current, [key]: requestedRevision }));
  }

  function readGlobal() {
    if (inFlight.current || selected === null) return;
    const nextRevision = revision + 1;
    discardGlobal();
    input.syncSaved();
    plc.syncSaved();
    requireReadback(selected, nextRevision);
    setRevision(nextRevision);
  }

  function navigateAfterGlobalEdit(proceed: () => void) {
    if (inFlight.current || pendingNavigation || dialog) return;
    if (!globalDirty) { proceed(); return; }
    setPendingNavigation(() => proceed);
    onDialogChange?.(true);
  }

  async function openSubDialog(open: () => void, opts?: { saveInputIfDirty?: boolean; savePlcIfDirty?: boolean }) {
    if (readbackRequired || inFlight.current || pendingNavigation || dialog || selected === null) return;
    const needInput = !!opts?.saveInputIfDirty && input.dirty;
    const needPlc = !!opts?.savePlcIfDirty && plc.dirty;
    if (!needInput && !needPlc) {
      open();
      return;
    }
    if ((needInput && (!canEditInput || !inputChange)) || (needPlc && (!canEditPlc || !plcChange))) {
      setGlobalError(editProblem || '请先完善有效配置参数后再打开该设置。');
      return;
    }
    const attempt = lifetime.current;
    inFlight.current = true;
    setSaving(true);
    setGlobalError('');
    setNotice(null);
    try {
      const saved = await invokeConfigInput('config.update_develop_global', {
        config_id: selected,
        ...(needInput && inputChange ? { input: inputChange } : {}),
        ...(needPlc && plcChange ? { plc: plcChange } : {}),
      });
      if (attempt !== lifetime.current) return;
      if (!saved.ok) {
        if (saved.error.code === 'STALE_CONFIG' || saved.error.code === 'COMMIT_UNCERTAIN' || saved.error.requestMayHaveBeenSent) {
          requireReadback(selected);
        }
        setGlobalError(saved.error.message);
        return;
      }
      const reply = dictionary(saved.value);
      if (reply?.config_id_exact !== selected || typeof reply.changed !== 'boolean'
        || !Array.isArray(reply.warnings) || !reply.warnings.every(warning => typeof warning === 'string')) {
        requireReadback(selected);
        setGlobalError('配置保存回执待核对，请重新读取。');
        return;
      }
      if (needInput) input.syncSaved();
      if (needPlc) plc.syncSaved();
      setRevision(value => value + 1);
      open();
      // Opening the dialog clears the previous notice, not this save's repair warning.
      if (reply.warnings.length) setNotice({ message: '配置已保存。', warnings: reply.warnings });
    } finally {
      inFlight.current = false;
      if (attempt === lifetime.current) setSaving(false);
    }
  }

  useEffect(() => {
    if (!leaveGuard || !develop) return;
    leaveGuard.current = navigateAfterGlobalEdit;
    return () => { leaveGuard.current = null; };
  });

  async function saveGlobal(): Promise<boolean> {
    if (!globalDirty) return true;
    if (selected === null || !canEditGlobal || readbackRequired || savingBlocked || inFlight.current) return false;
    const timing = timingDirty && draft ? prepareTiming(draft) : null;
    if (timingDirty && !timing) {
      setGlobalError('请输入配置名称，并确认分析起始时间加分析时长在录音范围内。');
      return false;
    }
    const attempt = lifetime.current;
    inFlight.current = true;
    setSaving(true);
    setGlobalError('');
    setNotice(null);
    try {
      const saved = await invokeConfigInput('config.update_develop_global', { config_id: selected,
        ...(timing ? { timing } : {}), ...(inputChange ? { input: inputChange } : {}), ...(plcChange ? { plc: plcChange } : {}) });
      if (attempt !== lifetime.current) return false;
      if (!saved.ok) {
        if (saved.error.code === 'STALE_CONFIG' || saved.error.code === 'COMMIT_UNCERTAIN' || saved.error.requestMayHaveBeenSent) {
          requireReadback(selected);
        }
        setGlobalError(saved.error.message);
        return false;
      }
      const reply = dictionary(saved.value);
      if (reply?.config_id_exact !== selected || typeof reply.changed !== 'boolean'
        || !Array.isArray(reply.warnings) || !reply.warnings.every(warning => typeof warning === 'string')) {
        requireReadback(selected);
        setGlobalError('配置保存回执待核对，请重新读取。');
        return false;
      }
      setGlobalDraft(null);
      input.syncSaved();
      plc.syncSaved();
      setGlobalError('');
      if (timing && timing.config_name.trim() !== timing.expected.config_name) onConfigRenamed?.();
      setRevision(value => value + 1);
      setNotice({ message: reply.changed ? '配置已保存。' : '配置已确认。', warnings: reply.warnings });
      return true;
    } finally {
      inFlight.current = false;
      if (attempt === lifetime.current) setSaving(false);
    }
  }

  function finishNavigation(proceed: boolean) {
    setPendingNavigation(null);
    onDialogChange?.(false);
    if (proceed) pendingNavigation?.();
  }
  function openDialog(kind: 'create' | 'rename') {
    if (!canWrite || busy || saving || (kind === 'rename' && (!current || selected === null))) return;
    setDialog(kind === 'create' ? { kind } : { kind, id: selected! });
    setName(kind === 'rename' ? current!.config_name : '');
    setDialogError(''); setUncertain(false); setStale(false); setNotice(null); onDialogChange?.(true);
  }
  function openTiming() {
    if (!canWrite || busy || detailBusy || saving || !detail || !detailMatchesSelection || selected === null) return;
    const expected = timingSnapshot(detail.config);
    if (!expected) { setNotice({ message: '配置时长字段不可读取，请先在旧版检查该配置。', checkResult: true }); return; }
    setRecordSeconds(String(expected.record_duration)); setAnalysisSeconds(String(expected.analysis_duration));
    setOffsetMs(String(expected.analysis_window_offset_ms)); setAllowIncomplete(expected.allow_incomplete_recording_analysis === 1);
    setDialog({ kind: 'timing', id: selected, expected });
    setDialogError(''); setUncertain(false); setStale(false); setNotice(null); onDialogChange?.(true);
  }
  function openExport() {
    if (!canWrite || busy || detailBusy || saving || !detailMatchesSelection || selected === null) return;
    setDialog({ kind: 'export', id: selected });
    setIncludeGoldenSamples(false);
    setIncludeAiToolchain(false);
    setIncludeAiPackage(false);
    setExportAiConfig(null);
    setDialogError(''); setUncertain(false); setStale(false); setNotice(null); onDialogChange?.(true);
  }
  function openImport() {
    if (!canImport || busy || saving || dialog) return;
    setDialog({ kind: 'package-import' });
    setNotice(null); onDialogChange?.(true);
  }
  function closeImport(checkResult: boolean) {
    setDialog(null); onDialogChange?.(false);
    if (checkResult) {
      setRevision(value => value + 1);
      if (onImportUncertain) onImportUncertain();
      else setNotice({ message: '请核对刷新后的配置列表和详情，确认上次导入结果。', checkResult: true });
    }
  }
  function onImported(result: ImportedPackage) {
    if (result.status === 'created') {
      setPage(Math.max(1, Math.ceil((total + 1) / pageSize)));
      setSelected(result.configId);
    } else if (rows.some(row => exactConfigId(row) === result.configId)) {
      setSelected(result.configId);
    }
    setRevision(value => value + 1);
    const message = result.status === 'created' ? '已导入配置' : result.status === 'overwritten' ? '已覆盖配置' : '已保留已有配置';
    const aiMessage = result.aiBindingStatus === 'installed_toolchain' ? '已安装随包 AI 工具链。'
      : result.aiBindingStatus === 'replaced_toolchain' ? '已覆盖本地 AI 工具链。' : '';
    setNotice({ message: `${message}（ID ${result.configId}）。${aiMessage}`, warnings: result.warnings });
    closeImport(false);
  }
  function openGolden(initialChannel?: number) {
    if (!canEditGolden || busy || detailBusy || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'golden', id: selected, initialChannel });
    setNotice(null); onDialogChange?.(true);
  }
  function closeGolden(saved: boolean, checkResult = false) {
    setDialog(null); onDialogChange?.(false);
    setRevision(value => value + 1);
    if (saved) setNotice({ message: '黄金样本设置已保存。' });
    if (checkResult) setNotice({ message: '请重新打开黄金样本管理，核对当前绑定。', checkResult: true });
  }
  function openInput() {
    if (!canEditInput || busy || detailBusy || saving || dialog || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'input', id: selected });
    setNotice(null); onDialogChange?.(true);
  }
  function closeInput(checkResult: boolean) {
    setDialog(null); onDialogChange?.(false);
    if (!checkResult) return;
    setRevision(value => value + 1);
    if (onInputUncertain) onInputUncertain();
    else setNotice({ message: '请重新打开录音输入，核对已保存的设置。', checkResult: true });
  }
  function onInputSaved(result: InputUpdate) {
    setRevision(value => value + 1);
    setNotice({ message: result.changed ? '录音输入已保存。' : '录音输入已确认。', warnings: result.warnings });
    closeInput(false);
  }
  function openOutput() {
    if (!canEditOutput || busy || detailBusy || saving || dialog || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'output', id: selected });
    setNotice(null); onDialogChange?.(true);
  }
  function closeOutput(checkResult: boolean, checked = false) {
    setDialog(null); onDialogChange?.(false);
    if (canEditOutput && (checkResult || checked)) setRevision(value => value + 1);
    if (checkResult) {
      if (onOutputUncertain) onOutputUncertain();
      else setNotice({ message: '请重新打开音频输出，核对已保存的设置。', checkResult: true });
    }
    if (checked) setNotice({ message: '音频输出设置已核对。' });
  }
  function onOutputSaved(changed?: boolean) {
    setRevision(value => value + 1);
    setNotice({ message: changed === false ? '音频输出设置已确认。' : '音频输出设置已保存。' });
    closeOutput(false);
  }
  function openScan() {
    if (!canEditScan || busy || detailBusy || saving || dialog || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'scan', id: selected });
    setNotice(null); onDialogChange?.(true);
  }
  function closeScan(checkResult: boolean, checked = false) {
    setDialog(null); onDialogChange?.(false);
    if (canEditScan && (checkResult || checked)) setRevision(value => value + 1);
    if (checkResult) {
      if (onScanUncertain) onScanUncertain();
      else setNotice({ message: '请重新打开扫码触发，核对已保存的设置。', checkResult: true });
    }
    if (checked) setNotice({ message: '扫码触发设置已核对。' });
  }
  function onScanSaved(changed: boolean) {
    setRevision(value => value + 1);
    setNotice({ message: changed ? '扫码触发设置已保存。' : '扫码触发设置已确认。' });
    closeScan(false);
  }
  function openMetrics(initialChannel?: number) {
    if (!canEditMetrics || busy || detailBusy || dialog || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'metrics', id: selected, initialChannel });
    setNotice(null); onDialogChange?.(true);
  }
  function closeMetrics(checkResult: boolean) {
    setDialog(null); onDialogChange?.(false);
    if (!checkResult) return;
    setRevision(value => value + 1);
    if (onMetricsUncertain) onMetricsUncertain();
    else setNotice({ message: '请重新打开声学参数，核对已保存的设置。', checkResult: true });
  }
  function onMetricsSaved(changed: boolean) {
    setRevision(value => value + 1);
    setNotice({ message: changed ? '声学参数已保存。' : '声学参数已确认。' });
    closeMetrics(false);
  }
  function openPlc() {
    if (!canOpenPlc || busy || detailBusy || dialog || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'plc', id: selected });
    setNotice(null); onDialogChange?.(true);
  }
  function closePlc(checkResult: boolean, refresh = canEditPlc) {
    setDialog(null); onDialogChange?.(false);
    if (refresh) setRevision(value => value + 1);
    if (checkResult) setNotice({ message: '请重新打开 PLC 绑定，核对当前已保存的配置。', checkResult: true });
  }
  function onPlcSaved(changed: boolean) {
    setNotice({ message: changed ? 'PLC 绑定已保存。' : 'PLC 绑定已确认。' });
    closePlc(false, true);
  }
  function openCurrentMeter() {
    if (!canEditCurrentMeter || busy || detailBusy || saving || dialog || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'current-meter', id: selected });
    setNotice(null); onDialogChange?.(true);
  }
  function closeCurrentMeter(checkResult: boolean) {
    setDialog(null); onDialogChange?.(false);
    setRevision(value => value + 1);
    if (checkResult) {
      if (onCurrentMeterUncertain) onCurrentMeterUncertain();
      else setNotice({ message: '请重新打开电流表，核对当前已保存的设置。', checkResult: true });
    }
  }
  function onCurrentMeterSaved(changed: boolean) {
    setNotice({ message: changed ? '电流表设置已保存。' : '电流表设置已确认。' });
    closeCurrentMeter(false);
  }
  function openAi() {
    if (!canEditAi || busy || detailBusy || saving || dialog || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'ai', id: selected });
    setNotice(null); onDialogChange?.(true);
  }
  function closeAi(checkResult: boolean, checked = false) {
    setDialog(null); onDialogChange?.(false);
    if (canEditAi && (checkResult || checked)) setRevision(value => value + 1);
    if (checkResult) {
      if (onAiUncertain) onAiUncertain();
      else setNotice({ message: '请重新打开 AI 绑定，核对已保存的设置。', checkResult: true });
    } else if (checked) setNotice({ message: 'AI 绑定已核对。' });
  }
  function onAiSaved(changed: boolean) {
    setRevision(value => value + 1);
    setNotice({ message: changed ? 'AI 绑定已保存。' : 'AI 绑定已确认。' });
    closeAi(false);
  }
  function openDashboardLayout() {
    if (!canEditDashboardLayout || busy || detailBusy || dialog || selected === null || !detailMatchesSelection) return;
    setDialog({ kind: 'dashboard-layout', id: selected });
    setNotice(null); onDialogChange?.(true);
  }
  function closeDashboardLayout(checkResult: boolean, checked = false) {
    setDialog(null); onDialogChange?.(false);
    if (checkResult || checked) setRevision(value => value + 1);
    if (checkResult) {
      if (onDashboardLayoutUncertain) onDashboardLayoutUncertain();
      else setNotice({ message: '请重新打开结果展示布局，核对当前已保存的设置。', checkResult: true });
    } else if (checked) setNotice({ message: '结果展示布局已核对。' });
  }
  function confirmDashboardLayoutSave(configId: string, changed: boolean) {
    onDashboardLayoutSaved?.(configId);
    setRevision(value => value + 1);
    setNotice({ message: changed ? '结果展示布局已保存。' : '结果展示布局已确认。' });
    closeDashboardLayout(false);
  }
  function openDeletion() {
    if (!canDelete || busy || saving || dialog || selected === null || !current) return;
    setDialog({ kind: 'delete', id: selected });
    setNotice(null); onDialogChange?.(true);
  }
  function closeDeletion(uncertain: boolean, checked = false) {
    setDialog(null); onDialogChange?.(false);
    if (uncertain || checked) setRevision(value => value + 1);
    if (uncertain) {
      if (onConfigDeletionUncertain) onConfigDeletionUncertain();
      else setNotice({ message: '删除结果尚未确认，请核对刷新后的配置列表。', checkResult: true });
    }
  }
  function onDeletionConfirmed(id: string, checked: boolean) {
    setRows(previous => previous.filter(row => exactConfigId(row) !== id));
    setSelected(previous => previous === id ? null : previous);
    setTotal(value => Math.max(0, value - 1));
    setPage(value => Math.min(value, Math.max(1, Math.ceil((total - 1) / (pageSize || 50)))));
    setRevision(value => value + 1);
    setNotice({ message: checked ? `已核对，配置 ID ${id} 当前不存在。` : `已删除配置（ID ${id}）。` });
    onConfigDeleted?.(id);
    closeDeletion(false);
  }
  function closeDialog() {
    if (inFlight.current) return;
    setDialog(null); setDialogError(''); onDialogChange?.(false);
    if (uncertain || stale) {
      const message = uncertain ? dialog?.kind === 'export' ? '请检查目标目录，确认上次导出结果。' : '请核对刷新后的配置列表，确认上次操作结果。' : '配置已刷新，请重新打开时长设置。';
      setRevision(value => value + 1); setNotice({ message, checkResult: true });
    }
    setUncertain(false); setStale(false);
  }
  async function submit(event: FormEvent) {
    event.preventDefault();
    if (!dialog || !isBasicDialog(dialog) || !canWrite || exportBlocked || uncertain || stale || inFlight.current || ((dialog.kind === 'create' || dialog.kind === 'rename') && !name.trim())) return;
    const record = scaledSeconds(recordSeconds); const analysis = scaledSeconds(analysisSeconds);
    const offset = offsetMs.trim() ? Number(offsetMs) : NaN;
    if (dialog.kind === 'timing' && (record === null || analysis === null || !Number.isSafeInteger(offset) || offset < 0 || offset > 3_600_000 || analysis + BigInt(offset) * 100_000_000_000_000n > record)) {
      setDialogError('分析起始时间加分析时长不能超过录音时长；时长须为 0.1–3600 秒。'); return;
    }
    const attempt = lifetime.current;
    inFlight.current = true; setSaving(true); setDialogError('');
    try {
      if (dialog.kind === 'export') {
        const params = { config_id: dialog.id, ...(includeGoldenSamples ? { include_golden_samples: true } : {}),
          ...(includeAiToolchain ? { include_ai_toolchain: true } : {}), ...(includeAiPackage ? { include_ai_package: true } : {}) };
        const reply = window.backend?.invokeConfigPackage ? await invokeConfigPackage('config.export', params)
          : { ok: true as const, value: await invoke('config.export', params) };
        if (attempt !== lifetime.current) return;
        if (!reply.ok) {
          setUncertain(reply.error.code === 'EXPORT_UNCERTAIN' || reply.error.requestMayHaveBeenSent);
          setDialogError(reply.error.message);
          return;
        }
        const outcome = dictionary(reply.value);
        if (typeof outcome?.cancelled !== 'boolean') throw new Error('导出结果未确认，请检查目标目录。');
        const files = outcome.ai_program_files;
        if (!outcome.cancelled && includeAiToolchain && (outcome.ai_toolchain !== true || typeof files !== 'number'
          || !Number.isSafeInteger(files) || (includeAiPackage ? files < 1 : files !== 0))) {
          throw new Error('AI 配置包导出结果未确认，请检查目标文件。');
        }
        setNotice(outcome.cancelled ? null : { message: '配置包已导出。' });
        setDialog(null); onDialogChange?.(false);
        return;
      }
      const result = dictionary(dialog.kind === 'timing'
        ? await invoke('config.update_timing', { config_id: dialog.id, expected: dialog.expected, timing: { record_seconds: recordSeconds, analysis_seconds: analysisSeconds, analysis_window_offset_ms: offset, allow_incomplete_recording_analysis: allowIncomplete } })
        : dialog.kind === 'create'
        ? await invoke('config.create', { config_name: name })
        : await invoke('config.rename', { config_id: dialog.id, config_name: name }));
      if (attempt !== lifetime.current) return;
      const receivedId = result && exactConfigId(result);
      if (!receivedId || (dialog.kind !== 'create' && (receivedId !== dialog.id || typeof result?.changed !== 'boolean'))) {
        throw new Error('后端未返回有效配置 ID 和保存回执，请刷新列表确认结果。');
      }
      setSelected(receivedId);
      if (dialog.kind === 'create') setPage(Math.max(1, Math.ceil((total + 1) / (pageSize || 50))));
      setRevision(value => value + 1);
      setNotice({ message: dialog.kind === 'create' ? `已新建配置（ID ${receivedId}），请完成配置后再用于检测。` : dialog.kind === 'timing' ? '录音和分析时长已保存。' : '配置名称已保存。' });
      setDialog(null); onDialogChange?.(false);
    } catch (err) {
      if (attempt !== lifetime.current) return;
      const message = errorMessage(err);
      setDialogError(message);
      if (message.includes('提交结果未确认') || message.includes('操作可能仍在执行') || message.includes('后端未返回有效配置 ID') || message.includes('导出结果未确认')) setUncertain(true);
      if (message.includes('配置已被其他操作修改')) setStale(true);
    } finally { if (attempt === lifetime.current) { inFlight.current = false; setSaving(false); } }
  }

  function openFaultTypes() {
    if (!canEditFaultTypes || selected === null || !detailMatchesSelection || dialog) return;
    setNotice(null);
    setDialog({ kind: 'fault-types', id: selected });
    onDialogChange?.(true);
  }

  function openProductionSelection() {
    if (!productionSelection?.available || dialog) return;
    setDialog({ kind: 'production-selection' });
    onDialogChange?.(true);
  }

  const shownConfig = detailMatchesSelection ? detail?.config : undefined;
  const [retainedConfig, setRetainedConfig] = useState<Record<string, unknown> | null>(null);
  useEffect(() => {
    if (selected === null) setRetainedConfig(prev => (prev === null ? prev : null));
    else if (shownConfig) setRetainedConfig(prev => (prev === shownConfig ? prev : shownConfig));
  }, [selected, shownConfig]);
  const retainedSnapshot = detailBusy && retainedConfig ? timingSnapshot(retainedConfig) : null;
  const activeDevelopConfig = shownConfig && fields ? shownConfig : retainedSnapshot && retainedConfig ? retainedConfig : undefined;
  const activeDevelopFields = shownConfig && fields ? fields : retainedSnapshot ? globalFields(retainedSnapshot) : undefined;
  const editingDisabled = !canEditGlobal || saving || readbackRequired;
  const subDialogsLocked = saving || readbackRequired;
  const directAction = (label: string, available: boolean, open: () => void, testId?: string) => ({
    label, disabled: !available || subDialogsLocked, run: () => void openSubDialog(open), testId,
  });
  const channelAction = (label: string, available: boolean, open: () => void, testId?: string) => ({
    label, disabled: !available || subDialogsLocked, run: () => void openSubDialog(open, { saveInputIfDirty: true }), testId,
  });
  const plcSyncAction = (label: string, available: boolean, open: () => void) => ({
    label, disabled: !available || subDialogsLocked, run: () => void openSubDialog(open, { savePlcIfDirty: true }),
  });
  const inputDraft = input.ready?.draft;
  const inputDeviceChannels = input.ready?.snapshot.devices.find(device => device.hardware_id === inputDraft?.hardware_id)?.channels;
  const settings = [
    dashboardLayoutAvailable && channelAction('结果展示布局', canEditDashboardLayout, openDashboardLayout, 'dashboard-layout-open'),
    currentMeterAvailable && directAction('电流表设置', canEditCurrentMeter, openCurrentMeter),
    aiAvailable && directAction('AI 设置', canEditAi, openAi, 'config-ai-open'),
    scanAvailable && directAction('扫码触发', canEditScan, openScan),
  ].filter(item => item !== false);
  const channelSettings = [
    metricsAvailable && channelAction('声学参数', canEditMetrics, () => openMetrics()),
    goldenAvailable && channelAction('黄金样本', canEditGolden, () => openGolden()),
  ].filter(item => item !== false);
  const inputFields = inputAvailable ? <>
    {input.error && <><ErrorBanner message={input.error} /><button type="button" className="secondary"
      disabled={!canReadInput || input.reading || readbackRequired || saving} onClick={input.retry}>重新读取录音输入</button></>}
    {input.reading && <p role="status">正在读取录音输入…</p>}
    {input.ready && <ConfigInputFields snapshot={input.ready.snapshot} draft={input.ready.draft} develop inline
      editing={!editingDisabled && canEditInput} onDraft={next => { input.edit(next); setGlobalError(''); setNotice(null); }} />}
    {!input.ready && !input.error && !input.reading && <label>受管输入硬件<output>{formatValue(shownConfig?.input_device_name)}</output></label>}
  </> : undefined;
  const plcField = plc.ready ? <ConfigPlcBindingField binding={plc.ready.snapshot} selected={plc.ready.draft} inline
    editing={!editingDisabled && canEditPlc} onSelect={next => { plc.edit(next); setGlobalError(''); setNotice(null); }} />
    : plc.error ? <><ErrorBanner message={plc.error} /><button type="button" className="secondary"
      disabled={editingDisabled || !canEditPlc} onClick={plc.retry}>重新读取 PLC 绑定</button></>
    : plc.reading ? <p role="status">正在读取 PLC 绑定…</p> : undefined;

  return <>
    {develop ? <section className="panel develop-config-page" aria-labelledby="develop-config-title">
      <div className="develop-config-header">
        <h1 id="develop-config-title">测试配置管理</h1>
        <div className="develop-config-header-notices">
          {error && <span className="error-banner inline-banner" role="alert" title={`读取配置失败：${error}`}><span>!</span><div>读取配置失败：{error}</div></span>}
          {notice && <span className={`${notice.checkResult ? 'error-banner' : 'success-banner'} inline-banner`} role="status"
            title={notice.warnings?.length ? `${notice.message} ${notice.warnings.join(' ')}` : notice.message}>
            {notice.message}{!!notice.warnings?.length && `（${notice.warnings.join('；')}）`}
          </span>}
        </div>
      </div>
      {factoryLocked && <ConfigFactoryLockBanner factory={developFactory} controlsEnabled={controlsEnabled}
        onOpenPlcHardware={onOpenPlcHardware} />}
      <div className="develop-config-columns" inert={!!dialog || !!pendingNavigation}>
        <aside className="develop-config-sidebar" aria-label="配置列表">
          <div className="develop-config-toolbar">
            <button type="button" className="primary compact" disabled={!configResourcesAvailable || factoryLocked || busy || saving}
              onClick={() => navigateAfterGlobalEdit(() => openDialog('create'))}>新建</button>
            {deletionAvailable && <button type="button" className="secondary compact" data-testid="config-delete-open"
              disabled={!canDelete || busy || saving || !current} onClick={() => navigateAfterGlobalEdit(openDeletion)}>删除</button>}
            {importAvailable && <button type="button" className="secondary compact" disabled={!canImport || busy || saving}
              onClick={() => navigateAfterGlobalEdit(openImport)}>导入</button>}
            <button type="button" className="secondary compact" disabled={!canEditGlobal || saving || !!dialog}
              onClick={() => navigateAfterGlobalEdit(openExport)}>导出</button>
          </div>
          {productionSelection && <button type="button" className="secondary" disabled={!productionSelection.available || saving}
            onClick={() => navigateAfterGlobalEdit(openProductionSelection)}>选择使用配置</button>}
          <div className="develop-config-list" aria-label="已保存配置">
            {rows.map((row, index) => {
              const id = exactConfigId(row);
              return <button type="button" key={id ?? `invalid-${index}`} className={`list-item${id === selected ? ' selected' : ''}`}
                aria-pressed={id !== null && id === selected} disabled={busy || saving || id === null}
                onClick={() => { if (id !== selected) navigateAfterGlobalEdit(() => { discardGlobal(); setSelected(id); }); }}>
                {row.config_name || `配置 ${id ?? '—'}`}
              </button>;
            })}
            {busy && !rows.length && <p role="status">正在读取配置…</p>}
          </div>
          {pages > 1 && <div className="pagination config-pagination">
            <button type="button" className="secondary compact" disabled={busy || saving || page <= 1}
              onClick={() => navigateAfterGlobalEdit(() => setPage(page - 1))}>上一页</button><span>{page} / {pages}</span>
            <button type="button" className="secondary compact" disabled={busy || saving || page >= pages}
              onClick={() => navigateAfterGlobalEdit(() => setPage(page + 1))}>下一页</button>
          </div>}
        </aside>
        {detailProblem ? <div className="develop-config-fields">
            <ErrorBanner message={`读取配置详情失败：${detailProblem}`} />
            <button type="button" className="secondary" onClick={readGlobal}>重新读取配置</button>
          </div>
          : !activeDevelopConfig || !activeDevelopFields ? (detailBusy ? <p className="detail-empty" role="status">正在读取配置详情…</p>
            : <p className="detail-empty">{shownConfig ? '配置全局参数不可读取。' : rows.length ? '请选择一个配置' : '暂无配置，请点击「新建」创建'}</p>)
          : <DevelopConfigEditor config={activeDevelopConfig} fields={activeDevelopFields} disabled={editingDisabled || detailBusy} loading={detailBusy} dirty={globalDirty} saving={saving}
            error={globalError} editProblem={editProblem} saveBlocked={savingBlocked} needsReadback={readbackRequired}
            onEdit={editGlobal} onSave={() => void saveGlobal()} onCancel={discardGlobal} onReadback={readGlobal}
            faultAction={faultTypesAvailable ? directAction('故障类型管理', canEditFaultTypes, openFaultTypes) : undefined}
            plcAction={canReadPlcLimits ? plcSyncAction('PLC 限值同步', canOpenPlc, openPlc) : undefined}
            outputAction={outputAvailable ? directAction('音频输出', canEditOutput, openOutput) : undefined}
            inputFields={inputFields} plcField={plcField} channelSelection={inputDraft?.selected_channels}
            vibrationChannels={inputDraft?.vibration_channel_indices} primaryVibrationChannel={inputDraft?.vibration_view_channel_index}
            deviceChannels={inputDeviceChannels}
            onOpenChannelMetrics={metricsAvailable ? ch => void openSubDialog(() => openMetrics(ch), { saveInputIfDirty: true }) : undefined}
            onOpenChannelGolden={goldenAvailable ? ch => void openSubDialog(() => openGolden(ch), { saveInputIfDirty: true }) : undefined}
            settings={settings} channelSettings={channelSettings} />}
      </div>
    </section> : <>
    <div className="page-heading"><div><div className="eyebrow">CONFIGURATIONS</div><h1>测试配置</h1><p>浏览已有测试配置和基本信息。</p></div><div className="heading-actions"><button className="secondary" disabled={!!dialog} onClick={() => setRevision(x => x + 1)}>↻ 刷新</button></div></div>
    {error && <ErrorBanner message={`读取配置失败：${error}`} />}
    {notice && <div className={notice.checkResult ? 'error-banner' : 'success-banner'} role="status">
      <div>{notice.message}{!!notice.warnings?.length && <ul className="config-package-warnings">{notice.warnings.map((warning, index) => <li key={index}>{warning}</li>)}</ul>}</div>
    </div>}
    <div className="split-layout">
      <section className="panel list-panel">
        <div className="section-title"><div><h2>配置列表 <span className="count-badge">{total}</span></h2><p>已保存的检测方案</p></div></div>
        <div className="record-actions config-list-actions">
          <button className="secondary" disabled={!canWrite || busy || !!dialog} onClick={() => openDialog('create')}>新建配置</button>
          <button className="secondary" disabled={!canWrite || busy || !!dialog || !current} onClick={() => openDialog('rename')}>重命名</button>
          {deletionAvailable && <button type="button" className="secondary" data-testid="config-delete-open"
            disabled={!canDelete || busy || !!dialog || !current} onClick={openDeletion}>删除配置</button>}
          {importAvailable && <button className="secondary" disabled={!canImport || busy || !!dialog} onClick={openImport}>导入配置</button>}
        </div>
        {!canWrite && <p className="disabled-hint">录音状态未知或当前权限不可修改配置。</p>}
        <div className="item-list">{rows.map((row, index) => {
          const id = exactConfigId(row);
          return <button className={`list-item ${id !== null && selected === id ? 'selected' : ''}`} disabled={busy || !!dialog || id === null}
            key={id ?? `unavailable-${index}`} onClick={() => setSelected(id)}><span className="item-icon">▦</span><span><strong>{row.config_name || `配置 ${id ?? '—'}`}</strong><small>配置 ID · {id ?? '—'}</small></span><span>›</span></button>;
        })}{!busy && !rows.length && !error && <div className="list-empty">{page > 1 ? '本页暂无配置，请返回上一页' : '暂无配置'}</div>}{busy && <div className="list-empty">正在读取配置…</div>}</div>
        <div className="pagination config-pagination"><button className="secondary compact" disabled={busy || !!dialog || page <= 1} onClick={() => setPage(page - 1)}>上一页</button><span>{page} / {pages}</span><button className="secondary compact" disabled={busy || !!dialog || page >= pages} onClick={() => setPage(page + 1)}>下一页</button></div>
      </section>
      <section className="panel detail-panel"><div className="section-title"><div><h2>配置概览</h2><p>查看配置、通道及 AI 绑定的原始字段</p></div>
        <div className="heading-actions">
          <button className="secondary" disabled={!canWrite || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openTiming}>编辑时长</button>
          {inputAvailable && <button className="secondary" disabled={!canEditInput || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openInput}>录音输入</button>}
          {outputAvailable && <button className="secondary" disabled={!canEditOutput || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openOutput}>音频输出</button>}
          {scanAvailable && <button className="secondary" disabled={!canEditScan || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openScan}>扫码触发</button>}
          {metricsAvailable && <button className="secondary" disabled={!canEditMetrics || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={() => openMetrics()}>声学参数</button>}
          {faultTypesAvailable && <button type="button" className="secondary"
            disabled={!canEditFaultTypes || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openFaultTypes}>故障类型</button>}
          {(plcAvailable || canReadPlcLimits) && <button className="secondary" disabled={!canOpenPlc || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openPlc}>PLC 绑定</button>}
          {currentMeterAvailable && <button className="secondary" disabled={!canEditCurrentMeter || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openCurrentMeter}>电流表</button>}
          {aiAvailable && <button type="button" className="secondary" data-testid="config-ai-open" disabled={!canEditAi || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openAi}>AI 绑定</button>}
          {dashboardLayoutAvailable && <button type="button" className="secondary" data-testid="dashboard-layout-open"
            disabled={!canEditDashboardLayout || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openDashboardLayout}>结果展示布局</button>}
          {goldenAvailable && <button className="secondary" disabled={!canEditGolden || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={() => openGolden()}>黄金样本</button>}
          <button className="secondary" disabled={!canWrite || busy || detailBusy || !!dialog || !detailMatchesSelection} onClick={openExport}>导出配置</button>
        </div></div>{!importAvailable && <p className="disabled-hint">其余配置编辑和配置包导入功能尚未接入。</p>}
        {detailError && <ErrorBanner message={`读取配置详情失败：${detailError}`} />}{detailBusy && <div className="detail-empty">正在读取配置详情…</div>}
        {current && detail && detailMatchesSelection && !detailBusy ? <><div className="detail-hero"><div className="hero-icon">▦</div><div><h3>{current.config_name || `配置 ${selected}`}</h3><p>配置 ID：{selected}</p></div><span className="subtle-tag">只读</span></div><div className="detail-label">配置字段</div><div className="detail-grid">{Object.entries(detail.config).filter(([key]) => !['config_id', 'config_id_exact', 'config_name'].includes(key)).map(([key, value]) => <div className="detail-field" key={key}><span>{labels[key] || key}</span><strong title={formatValue(value)}>{formatValue(value)}</strong></div>)}</div><details className="config-raw"><summary>完整主表字段</summary><pre>{JSON.stringify(detail.config, null, 2)}</pre></details>{detail.channels.map((channel, index) => <details className="config-raw" key={`${formatValue(channel.channel_config_id)}-${index}`}><summary>通道 {typeof channel.channel_index === 'number' ? channel.channel_index + 1 : index + 1}</summary><pre>{JSON.stringify(channel, null, 2)}</pre></details>)}<details className="config-raw"><summary>AI 绑定{detail.ai_binding ? '' : '（无）'}</summary><pre>{JSON.stringify(detail.ai_binding, null, 2)}</pre></details></> : !detailBusy && !detailError && <div className="detail-empty">选择一个配置以查看详情</div>}
      </section>
    </div>
    </>}
    {dialog?.kind === 'production-selection' && productionSelection && <ProductionConfigDialog selection={productionSelection} onClose={closeDialog} />}
    {pendingNavigation && <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="config-unsaved-title">
      <header className="modal-heading"><h2 id="config-unsaved-title">配置有未保存的更改</h2></header>
      <div className="user-form"><p>保存当前配置后继续，或放弃这次更改。</p>
        {globalError ? <p className="statistics-error" role="alert">{globalError}</p> : editProblem && <p className="hardware-warning" role="status">{editProblem}</p>}
        <div className="modal-actions">
          <button type="button" className="secondary compact" disabled={saving} onClick={() => finishNavigation(false)}>取消</button>
          <button type="button" className="secondary compact" disabled={saving} onClick={() => {
            if (readbackRequired) readGlobal(); else discardGlobal();
            finishNavigation(true);
          }}>放弃更改</button>
          <button type="button" className="primary compact" disabled={editingDisabled || savingBlocked}
            onClick={async () => { if (await saveGlobal()) finishNavigation(true); }}>保存后继续</button>
        </div>
      </div>
    </section></div>}
    {dialog?.kind === 'golden' && <GoldenSampleDialog key={`${dialog.id}:${dialog.initialChannel ?? 'default'}`} configId={dialog.id} canEdit={canEditGolden}
      initialChannel={dialog.initialChannel} onClose={checkResult => closeGolden(false, checkResult)} onSaved={() => closeGolden(true)} />}
    {dialog?.kind === 'package-import' && <ConfigPackageImportDialog canEdit={canImport} aiPackageAvailable={aiPackageAvailable}
      isOverwriteBlocked={id => readbacks?.has(readbackKeyFor(id)) === true} onClose={closeImport} onImported={onImported} />}
    {dialog?.kind === 'input' && <ConfigInputDialog key={dialog.id} configId={dialog.id} canEdit={canEditInput} develop={status?.database?.schema === 'develop'}
      onClose={closeInput} onSaved={onInputSaved} />}
    {dialog?.kind === 'output' && <ConfigOutputDialog key={dialog.id} configId={dialog.id} canEdit={canEditOutput}
      onClose={closeOutput} onSaved={onOutputSaved} />}
    {dialog?.kind === 'scan' && <ScanTriggerDialog key={dialog.id} configId={dialog.id} canEdit={canEditScan}
      onClose={closeScan} onSaved={onScanSaved} />}
    {dialog?.kind === 'metrics' && <ChannelMetricsDialog key={`${dialog.id}:${dialog.initialChannel ?? 'default'}`} configId={dialog.id} canEdit={canEditMetrics}
      initialChannel={dialog.initialChannel} onClose={closeMetrics} onSaved={onMetricsSaved} />}
    {dialog?.kind === 'fault-types' && <FaultTypesDialog key={dialog.id} configId={dialog.id} canEdit={canEditFaultTypes}
      onClose={closeDialog} onSaved={() => {
        setRevision(value => value + 1);
        setNotice({ message: '故障设置已保存。' });
        closeDialog();
      }} />}
    {dialog?.kind === 'plc' && <ConfigPlcDialog key={dialog.id} configId={dialog.id} canEdit={canEditPlc} limitsOnly={develop}
      limitReceipts={canReadPlcLimits ? plcLimitReceipts ?? localPlcLimitReceipts : undefined}
      onClose={closePlc} onSaved={onPlcSaved} />}
    {dialog?.kind === 'current-meter' && <CurrentMeterDialog key={dialog.id} configId={dialog.id} canEdit={canEditCurrentMeter}
      onClose={closeCurrentMeter} onSaved={onCurrentMeterSaved} />}
    {dialog?.kind === 'ai' && <ConfigAiBindingDialog key={dialog.id} configId={dialog.id} canEdit={canEditAi}
      onClose={closeAi} onSaved={onAiSaved} />}
    {dialog?.kind === 'dashboard-layout' && <DashboardLayoutDialog key={dialog.id} configId={dialog.id} canEdit={canEditDashboardLayout}
      develop={develop} warnings={notice?.warnings} onClose={closeDashboardLayout} onSaved={changed => confirmDashboardLayoutSave(dialog.id, changed)} />}
    {dialog?.kind === 'delete' && <ConfigDeletionDialog key={dialog.id} configId={dialog.id} canDelete={canDelete}
      onClose={closeDeletion} onDeleted={onDeletionConfirmed} />}
    {dialog && isBasicDialog(dialog) && <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="config-dialog-title"><header className="modal-heading"><h2 id="config-dialog-title">{dialog.kind === 'create' ? '新建配置' : dialog.kind === 'rename' ? '重命名配置' : dialog.kind === 'export' ? '导出配置包' : '录音和分析时长'}</h2><button type="button" aria-label="关闭" disabled={saving} onClick={closeDialog}>×</button></header><form className="user-form" onSubmit={submit}>{dialogError && <ErrorBanner message={dialogError} />}{uncertain && <p className="hardware-warning">{dialog.kind === 'export' ? '结果尚未确认，请检查目标目录。' : '结果尚未确认，请关闭对话框并检查刷新后的列表。'}</p>}{stale && <p className="hardware-warning">配置已变化，请关闭并重新打开。</p>}
      {dialog.kind === 'timing' ? <><label>录音时长（秒）<input autoFocus type="number" min="0.1" max="3600" step="any" required value={recordSeconds} disabled={saving || uncertain || stale} onChange={event => setRecordSeconds(event.target.value)} /></label><label>分析时长（秒）<input type="number" min="0.1" max="3600" step="any" required value={analysisSeconds} disabled={saving || uncertain || stale} onChange={event => setAnalysisSeconds(event.target.value)} /></label><label>起始分析时间（毫秒）<input type="number" min="0" max="3600000" step="1" required value={offsetMs} disabled={saving || uncertain || stale} onChange={event => setOffsetMs(event.target.value)} /></label><label className="checkbox-label"><input type="checkbox" checked={allowIncomplete} disabled={saving || uncertain || stale} onChange={event => setAllowIncomplete(event.target.checked)} />允许分析不完整录音</label></> : dialog.kind === 'export' ? <>
        {goldenExportAvailable && <label className="checkbox-label"><input type="checkbox" checked={includeGoldenSamples} disabled={saving || uncertain || (!canIncludeGolden && !includeGoldenSamples)} onChange={event => setIncludeGoldenSamples(event.target.checked)} />包含黄金样本</label>}
        {(canIncludeAi || includeAiToolchain) && <>
          <label className="checkbox-label"><input type="checkbox" name="include_ai_toolchain" checked={includeAiToolchain} disabled={saving || uncertain} onChange={event => {
            setIncludeAiToolchain(event.target.checked);
            if (!event.target.checked) setIncludeAiPackage(false);
          }} />包含 AI 工具链</label>
          <label className="checkbox-label"><input type="checkbox" name="include_ai_package" checked={includeAiPackage} disabled={saving || uncertain || !includeAiToolchain || !canIncludeAi} onChange={event => setIncludeAiPackage(event.target.checked)} />包含 AI 程序</label>
        </>}
        {goldenExportBlocked && <p className="hardware-warning" role="status">当前暂时无法导出黄金样本。</p>}
        {aiExportBlocked && <p className="hardware-warning" role="status">当前暂时无法导出 AI 工具链，可取消该选项继续导出。</p>}
        {includeGoldenSamples && <p>配置包将导出已绑定的黄金样本。</p>}
        {includeAiToolchain && <p>随包工具链元数据包含入口命令和参数。</p>}
        {!canIncludeAi && !includeAiToolchain && !includeGoldenSamples
          && <p>仅配置包会省略黄金 WAV 和 AI 文件。依赖黄金样本的限值需要在导入后重新绑定样本。</p>}
      </> : <label>配置名称<input autoFocus value={name} disabled={saving || uncertain} onChange={event => setName(event.target.value)} placeholder="请输入配置名称" /></label>}
      <div className="modal-actions"><button className="secondary" type="button" disabled={saving} onClick={closeDialog}>取消</button><button className="primary" type="submit" disabled={saving || uncertain || stale || !canWrite || exportBlocked || ((dialog.kind === 'create' || dialog.kind === 'rename') && !name.trim())}>{saving ? (dialog.kind === 'export' ? '正在导出…' : '正在保存…') : dialog.kind === 'export' ? '选择保存位置' : '保存'}</button></div></form></section></div>}
  </>;
}
