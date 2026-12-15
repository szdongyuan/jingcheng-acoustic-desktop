import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type Dispatch, type FormEvent, type KeyboardEvent, type MutableRefObject, type ReactNode, type SetStateAction } from 'react';
import { errorMessage, invoke, invokeDashboardLayout, invokeHistoricalReport, retryReadOnBackendBusy } from './backend';
import UserDialog, { type UserDialogKind } from './UserDialog';
import { DevicesPage } from './HardwarePage';
import { AiPage } from './AiPage';
import { datasetEvalTransport } from './AiDatasetEvalTab';
import { useDatasetExportSession } from './AiDatasetExportView';
import { ConfigsPage, type ConfigLeaveGuard } from './ConfigPage';
import { TestConfigSelector, type SelectionPersistence, type TestConfigChoice } from './TestConfigSelector';
import { useTestConfigSelection } from './useTestConfigSelection';
import { usePlayback, type PlaybackController } from './playback';
import { useDevelopPlayback, type DevelopPlayback } from './developPlayback';
import { emptyWorkorder, useManualCapture, type ManualCapture, type Workorder } from './manualCapture';
import { RecordingRecoveryDialog } from './RecordingRecoveryDialog';
import { AnalysisDashboard, FloatingChartBoundary, HistoricalAnalysisDashboard, HistoricalStftSession, LiveRecordingDashboard, useRecordingAnalysis } from './AnalysisDashboard';
import { HistoricalAnalysisCache, selectionKey, type StaleSelectionHandler } from './historicalAnalysisCache';
import { HistoricalStftCache } from './historicalStftCache';
import { DevelopRunHistory, LiveRunStatusPanel, readExactHistorySelection, type DevelopRunHistoryCache } from './DevelopRunHistory';
import { DevelopArchive } from './DevelopArchive';
import { DevelopPlcStandby, orderedPlcBindings, useDevelopPlcStandby, type StandbyView } from './DevelopPlcStandby';
import { DevelopManualRecorder, useDevelopCaptureSession, type DevelopCaptureSession } from './DevelopManualRecorder';
import { isWaitingForPlcFinish, useDevelopFactory, type DevelopFactory } from './developFactory';
import { DevelopPlcProductionControls } from './DevelopPlcProductionControls';
import type { HistoricalDashboardSelection } from './developHistoricalDashboard';
import { parseDashboardPresentation, type DashboardPresentation } from './dashboardLayout';
import { ImportedAudioDialog } from './ImportedAudioDialog';
import type { CaptureReviewScope } from './importedAudioData';
import { useRecordingJudgment } from './recordingJudgment';
import { useImportedAudio } from './useImportedAudio';
import { factoryPhaseLabels, idleStationLabels, isFactoryConfigId, isFactoryRunActive, useFactory, validFactorySelection, type FactoryController, type FactoryResult } from './useFactory';
import { RecordDeletionDialog } from './RecordDeletionDialog';
import { HistoricalReportDialog } from './HistoricalReportDialog';
import { useRecordDeletion, type RecordDeletion, type RecordSnapshot } from './useRecordDeletion';
import { VideoPreview } from './VideoPreview';
import { useProcessPlcStatus } from './ProcessPlcPanel';
import { processLinkLabels, type ProcessLink } from './processPlcData';
import './DevelopTestPage.css';
export { DevicesPage } from './HardwarePage';
export { AiPage } from './AiPage';
export { ConfigsPage } from './ConfigPage';

type Role = '管理员' | '工程师' | '操作员';
type User = { username: string; role: Role };
type Page = 'test' | 'records' | 'configs' | 'devices' | 'plc' | 'ai';
type Status = {
  database: { path?: string; ready: boolean; error?: string; schema?: string };
  recording?: { phase?: string; resources_busy?: boolean };
  capabilities?: Record<string, boolean>;
};
type RecordRow = RecordSnapshot & { config_content?: string | null };
type PageLabelCounts = { count: number; ok: number; ng: number; not_labeled: number };
type RecordResult = { records: RecordRow[]; total: number; page: number; page_size: number;
  page_label_counts?: PageLabelCounts | null; page_label_counts_error?: string | null };
type Filters = { product_model: string; start_time: string; end_time: string; barcode: string; barcode_regex: boolean; labels: string[] };
type ExportWarning = { kind: 'config' | 'records' | 'report'; target: string };
const exportWarningLabels = { config: '配置包', records: '录音归档', report: '统计报告' };
type ConfigurationWarning = { kind: 'package_import' | 'input_update' | 'output_update' | 'scan_update' | 'metrics_update' | 'current_meter_update' | 'ai_update' | 'ai_registry_update' | 'dashboard_layout_update' | 'config_delete'; message: string };

const initialFilters: Filters = { product_model: 'ALL', start_time: '', end_time: '', barcode: '', barcode_regex: false, labels: ['OK', 'NG', 'not_labeled'] };
const configurationUncertainty = new Map<string, ConfigurationWarning['kind']>([
  ['config.package_import_uncertain', 'package_import'],
  ['config.input_update_uncertain', 'input_update'],
  ['config.output_update_uncertain', 'output_update'],
  ['config.scan_update_uncertain', 'scan_update'],
  ['config.channel_metrics_update_uncertain', 'metrics_update'],
  ['config.current_meter_update_uncertain', 'current_meter_update'],
  ['config.ai_update_uncertain', 'ai_update'],
  ['ai.registry_update_uncertain', 'ai_registry_update'],
  ['config.dashboard_layout_update_uncertain', 'dashboard_layout_update'],
  ['config.delete_uncertain', 'config_delete'],
]);
const originalApplicationLogo = new URL('../../assets/_png/logo_64.png', import.meta.url).href;
const nav: { id: Page; title: string }[] = [
  { id: 'test', title: '测试' },
  { id: 'records', title: '数据管理' },
  { id: 'configs', title: '配置' },
  { id: 'ai', title: 'AI管理' },
  { id: 'devices', title: '硬件' },
];
const developCapturePhaseLabels: Record<string, string> = {
  idle: '待录音',
  preparing: '准备录音',
  capturing: '录音中',
  saving: '同步并校验录音',
  saved: '录音已保存，待分析',
  canceled: '录音已停止',
  failed: '录音未完成',
  commit_pending: '录音登记待核对',
  'analysis:idle': '待分析',
  'analysis:verifying': '核验录音',
  'analysis:queued': '等待分析',
  'analysis:running': '分析中',
  'analysis:saving': '保存分析结果',
  'analysis:succeeded': '分析已保存',
  'analysis:no_result': '分析未形成判定',
  'analysis:failed': '分析未完成',
  'analysis:canceled': '分析已取消',
  'analysis:interrupted': '分析已中断',
  'analysis:commit_pending': '分析登记待核对',
  'analysis:outcome_unknown': '分析结果待核对',
};

function DisplayError({ children }: { children: ReactNode }) {
  return <div className="error-banner" role="alert"><span>!</span><div>{children}</div></div>;
}

function ExportOutcomeWarning({ warning, onDismiss }: { warning: ExportWarning; onDismiss: () => void }) {
  return <DisplayError>{exportWarningLabels[warning.kind]}导出结果未确认，任务可能仍在执行。请检查目标文件 {warning.target} <button type="button" className="link-button" onClick={onDismiss}>已了解</button></DisplayError>;
}

function Login({ status, statusError, exportWarnings, clearExportWarning, configurationOutcomeWarnings, refreshStatus, onLogin }: {
  status: Status | null; statusError: string; exportWarnings: ExportWarning[]; clearExportWarning: (warning: ExportWarning) => void;
  configurationOutcomeWarnings: ReactNode; refreshStatus: () => void; onLogin: (user: User) => void;
}) {
  const [role, setRole] = useState<Role>('操作员');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const operatorDirect = role === '操作员';
  const canSubmit = !busy && Boolean(status?.database?.ready) && (operatorDirect || Boolean(username.trim() && password));
  async function submit(event: FormEvent) {
    event.preventDefault();
    setBusy(true); setError('');
    try {
      const user = await invoke<User>('auth.login', operatorDirect
        ? { username: '', password: '', role: '操作员' }
        : { username: username.trim(), password, role });
      setPassword('');
      onLogin(user);
    } catch (err) { setError(errorMessage(err)); }
    finally { setBusy(false); }
  }
  return <main className="login-page">
    <section className="login-form-wrap">
      <form className="login-card" onSubmit={submit}>
        <h2>智能电机检测</h2>
        {(statusError || status?.database?.ready === false) && <DisplayError>{statusError || status?.database?.error || '数据库不可用'} <button type="button" className="link-button" onClick={refreshStatus}>重新检查</button></DisplayError>}
        {exportWarnings.map(warning => <ExportOutcomeWarning key={`${warning.kind}:${warning.target}`} warning={warning} onDismiss={() => clearExportWarning(warning)} />)}
        {configurationOutcomeWarnings}
        {error && <DisplayError>{error}</DisplayError>}
        <label>权限<select value={role} onChange={e => {
          const nextRole = e.target.value as Role;
          setRole(nextRole);
          if (nextRole === '操作员') {
            setUsername('');
            setPassword('');
          }
        }}><option>操作员</option><option>工程师</option><option>管理员</option></select></label>
        {!operatorDirect && <>
          <label>账号<input autoComplete="username" required value={username} onChange={e => setUsername(e.target.value)} placeholder="请输入账号" /></label>
          <label>密码<input autoComplete="current-password" type="password" required value={password} onChange={e => setPassword(e.target.value)} placeholder="请输入密码" /></label>
        </>}
        <button className="primary login-submit" disabled={!canSubmit}>{busy ? '正在登录…' : operatorDirect ? '直接登录' : '登 录'} <span>→</span></button>
        <div className="connection-note"><span className={`dot ${status?.database?.ready ? 'green' : 'amber'}`} />{status?.database?.ready ? '数据库已连接' : statusError ? '后端不可用' : '等待数据库连接'}</div>
      </form>
    </section>
  </main>;
}

function App() {
  const [status, setStatus] = useState<Status | null>(null);
  const [statusError, setStatusError] = useState('');
  const [user, setUser] = useState<User | null>(null);
  const databasePath = status?.database?.path;
  const databaseSchema = status?.database?.schema;
  const develop = databaseSchema === 'develop';
  const historyCache = useMemo(() => user && databasePath && databaseSchema === 'develop'
    ? new HistoricalAnalysisCache(undefined, 24) : undefined, [user, databasePath, databaseSchema]);
  useEffect(() => () => historyCache?.clear(), [historyCache]);
  // A logout or database change drops the entire HD cache, including warm grids.
  const stftCache = useMemo(() => historyCache ? new HistoricalStftCache() : undefined, [historyCache]);
  const dashboardCache = useMemo(() => new Map<string, DashboardPresentation>(), [user, databasePath, develop]);
  const runHistoryStateCache = useRef<DevelopRunHistoryCache | null>(null);
  const statisticsCache = useRef<{ total: number; ok: number; ng: number; abnormal?: number } | null>(null);
  const plcLimitReceipts = useMemo(() => new Map<string, string>(), [user]);
  const datasetExportScope = useMemo(() => ({}), [user]);
  const playback = usePlayback();
  const developPlaybackAvailable = develop && status?.capabilities?.develop_playback === true;
  const developPlayback = useDevelopPlayback(user, developPlaybackAvailable);
  const { beginSession, endSession } = playback;
  const manualAvailable = status?.capabilities?.manual_capture === true;
  const scanAvailable = status?.capabilities?.scan_trigger === true;
  const plcAvailable = status?.capabilities?.plc === true;
  const factory = useFactory(user, plcAvailable);
  const developFactorySupported = develop && status?.capabilities?.develop_factory === true;
  const developFactory = useDevelopFactory(user, developFactorySupported);
  // The factory poll can observe capture before system.status does. Keep the last observation across a failed poll.
  const developPlcCaptureActive = developFactory.view.snapshot?.stations.some(station => station.runPhase === 'capturing') === true;
  const factoryLocked = factory.locked || developFactory.locked;
  const manualCapture = useManualCapture(user, manualAvailable || scanAvailable || plcAvailable, factory.job,
    status?.capabilities?.config_dashboard_layout_edit === true);
  const [workorder, setWorkorder] = useState<Workorder>(emptyWorkorder);
  const [page, setPage] = useState<Page>('test');
  const configLeaveGuard = useRef<ConfigLeaveGuard['current']>(null);
  const aiLeaveGuard = useRef<((proceed: () => void) => void) | null>(null);
  const [developPhase, setDevelopPhase] = useState('idle');
  const [historicalSelection, setHistoricalSelection] = useState<HistoricalDashboardSelection | null>(null);
  const [historyFollowsLatest, setHistoryFollowsLatest] = useState(true);
  const [historyEpoch, setHistoryEpoch] = useState(0);
  const [statisticsRevision, setStatisticsRevision] = useState(0);
  const [liveHandoff, setLiveHandoff] = useState<LiveHandoffState>(null);
  const [pinnedLiveRunId, setPinnedLiveRunId] = useState<string | null>(null);
  const handlePendingRunResolved = useCallback((tempKey: string, runId: string | null) => {
    setPinnedLiveRunId(current => current === tempKey ? runId : current);
  }, []);
  const [logoutError, setLogoutError] = useState('');
  const [exportActive, setExportActive] = useState(false);
  const [bindingActive, setBindingActive] = useState(false);
  const [configDialogActive, setConfigDialogActive] = useState(false);
  const [exportWarnings, setExportWarnings] = useState<ExportWarning[]>([]);
  const [configurationWarnings, setConfigurationWarnings] = useState<ConfigurationWarning[]>([]);
  const [userMenuOpen, setUserMenuOpen] = useState(false);
  const [userDialog, setUserDialog] = useState<UserDialogKind | null>(null);
  const [loggingOut, setLoggingOut] = useState(false);
  const processPlc = useProcessPlcStatus(user, !loggingOut && status?.capabilities?.process_plc === true);
  const refreshStatus = useCallback(() => {
    invoke<Status>('system.status').then(value => { setStatus(value); setStatusError(''); }).catch(err => { setStatus(null); setStatusError(errorMessage(err)); });
  }, []);
  const recordConfigurationWarning = useCallback((warning: ConfigurationWarning) => {
    setConfigurationWarnings(previous => previous.some(item => item.kind === warning.kind) ? previous : [...previous, warning]);
  }, []);
  useEffect(() => { refreshStatus(); }, [refreshStatus]);
  useEffect(() => {
    if (!window.backend) return;
    return window.backend.onEvent(event => {
      if (event.event === 'system.status') setStatus(event.data as Status);
      if (event.event === 'config.export_uncertain' || event.event === 'records.export_uncertain' || event.event === 'records.report_export_uncertain') {
        const detail = event.data as { target?: unknown } | null;
        if (typeof detail?.target === 'string' && detail.target) {
          const kind = event.event === 'config.export_uncertain' ? 'config' : event.event === 'records.export_uncertain' ? 'records' : 'report';
          const warning: ExportWarning = { kind, target: detail.target };
          setExportWarnings(previous => previous.some(value => value.kind === warning.kind && value.target === warning.target) ? previous : [...previous, warning]);
        }
      }
      const configurationKind = configurationUncertainty.get(event.event);
      if (configurationKind) {
        const detail = event.data as { message?: unknown } | null;
        if (typeof detail?.message === 'string' && detail.message.trim()) {
          recordConfigurationWarning({ kind: configurationKind, message: detail.message });
        }
      }
      if (event.event === 'backend.disconnected') {
        const detail = event.data as { message?: unknown } | null;
        endSession();
        setUser(null); setWorkorder(emptyWorkorder); setPage('test'); setStatus(null); setExportActive(false); setBindingActive(false); setConfigDialogActive(false); setUserDialog(null); setUserMenuOpen(false);
        setStatusError(typeof detail?.message === 'string' ? detail.message : '后端连接中断，请重新启动应用。');
      }
    });
  }, [endSession, recordConfigurationWarning]);
  async function logout() {
    if (loggingOut) return;
    setLoggingOut(true);
    try { await invoke('auth.logout'); endSession(); setUser(null); setWorkorder(emptyWorkorder); setPage('test'); setLogoutError(''); setUserMenuOpen(false); refreshStatus(); }
    catch (err) { setLogoutError(errorMessage(err)); }
    finally { setLoggingOut(false); }
  }
  const onBindingDialogChange = useCallback((open: boolean) => { setBindingActive(open); if (open) setUserMenuOpen(false); }, []);
  const onConfigDialogChange = useCallback((open: boolean) => { setConfigDialogActive(open); if (open) setUserMenuOpen(false); }, []);
  const clearExportWarning = (warning: ExportWarning) => setExportWarnings(previous => previous.filter(value => value.kind !== warning.kind || value.target !== warning.target));
  const warnAboutImport = () => recordConfigurationWarning({ kind: 'package_import', message: '配置包导入结果未确认。' });
  const warnAboutInput = () => recordConfigurationWarning({ kind: 'input_update', message: '录音输入保存结果未确认。' });
  const warnAboutOutput = () => recordConfigurationWarning({ kind: 'output_update', message: '音频输出保存结果未确认。' });
  const warnAboutScan = () => recordConfigurationWarning({ kind: 'scan_update', message: '扫码触发设置保存结果未确认。' });
  const warnAboutMetrics = () => recordConfigurationWarning({ kind: 'metrics_update', message: '声学参数保存结果未确认。' });
  const warnAboutCurrentMeter = () => recordConfigurationWarning({ kind: 'current_meter_update', message: '电流表设置保存结果未确认。' });
  const warnAboutAi = () => recordConfigurationWarning({ kind: 'ai_update', message: 'AI 绑定保存结果未确认。' });
  const warnAboutAiRegistry = () => recordConfigurationWarning({ kind: 'ai_registry_update', message: 'AI 工具链操作结果未确认。' });
  const warnAboutDashboardLayout = () => recordConfigurationWarning({ kind: 'dashboard_layout_update', message: '结果布局保存结果未确认。' });
  const configurationRecheck = {
    package_import: user ? '请核对配置列表和详情。' : '请登录后核对配置列表和详情。',
    input_update: user ? '请重新打开录音输入，核对已保存的设置。' : '请登录后核对已保存的录音输入。',
    output_update: user ? '请重新打开音频输出，核对已保存的设置。' : '请登录后核对已保存的音频输出。',
    scan_update: user ? '请重新打开扫码触发，核对已保存的设置。' : '请登录后核对已保存的扫码触发设置。',
    metrics_update: user ? '请重新打开声学参数，核对已保存的设置。' : '请登录后核对已保存的声学参数。',
    current_meter_update: user ? '请重新打开电流表，核对已保存的设置。' : '请登录后核对已保存的电流表设置。',
    ai_update: user ? '请重新打开 AI 绑定，核对已保存的设置。' : '请登录后核对已保存的 AI 绑定。',
    ai_registry_update: user ? '请在 AI 管理中核对当前登记。' : '请登录后在 AI 管理中核对当前登记。',
    dashboard_layout_update: user ? '请重新打开结果展示布局核对当前设置。' : '请登录后核对结果展示布局。',
    config_delete: user ? '请在配置列表核对原配置。' : '请登录后核对配置列表。',
  };
  const configurationOutcomeWarnings = configurationWarnings.map(warning => <DisplayError key={warning.kind}>
    {warning.message} {configurationRecheck[warning.kind]}
    {' '}<button type="button" className="link-button" onClick={() => setConfigurationWarnings(previous => previous.filter(item => item.kind !== warning.kind))}>已了解</button>
  </DisplayError>);
  const showCapture = manualAvailable || scanAvailable || plcAvailable || manualCapture.state.jobId !== null
    || manualCapture.state.phase === 'preparing' || manualCapture.state.phase === 'unknown' || manualCapture.state.phase === 'scan_receipt';
  const captureBusy = showCapture && manualCapture.blocked;
  useEffect(() => {
    if (user && (manualAvailable || scanAvailable) && !captureBusy) refreshStatus();
  }, [user, manualAvailable, scanAvailable, captureBusy, refreshStatus]);
  const factoryRunning = factory.confirmed && isFactoryRunActive(factory.snapshot);
  const operationalStatus = (captureBusy || factoryRunning) && status
    ? { ...status, recording: { phase: manualCapture.state.phase, resources_busy: true } }
    : status;
  const capture = showCapture ? manualCapture : undefined;
  const canReadSelection = !loggingOut && status?.database?.ready === true && recordingIdle(operationalStatus) && !factoryLocked;
  const { selected: selectedConfigs, restoredForStartup, setSelected: setSelectedConfigs, forgetDeletedConfig, revalidateConfigSelection, persistence: selectionPersistence } =
    useTestConfigSelection(user, status?.database?.path, canReadSelection);
  const standbySupported = status?.database?.schema === 'develop' && status.capabilities?.develop_plc_standby === true;
  const standbyView = useDevelopPlcStandby(selectedConfigs, standbySupported, !!user && canReadSelection && !selectionPersistence.restoring);
  const startupCheckedFor = useRef<User | null>(null);
  const { armStartup } = developFactory;
  const configuredPlcStartup = developFactorySupported && status?.capabilities?.develop_factory_startup === true;
  useEffect(() => {
    if (!user || !configuredPlcStartup || !restoredForStartup || startupCheckedFor.current === user
      || standbyView?.observation !== 'current' || !standbyView.bindingValidated || !canReadSelection) return;
    const { stations } = orderedPlcBindings(selectedConfigs, standbyView, true);
    if (!stations.length || armStartup(stations.map(station => station.config))) startupCheckedFor.current = user;
  }, [user, configuredPlcStartup, restoredForStartup, standbyView, canReadSelection, selectedConfigs, armStartup]);
  const { setIdleSelection } = factory;
  useEffect(() => {
    setIdleSelection(page === 'test' && !loggingOut && plcAvailable ? selectedConfigs : []);
  }, [page, loggingOut, plcAvailable, selectedConfigs, setIdleSelection]);
  const onConfigDeleted = (configId: string) => {
    forgetDeletedConfig(configId);
    setConfigurationWarnings(previous => previous.filter(warning => warning.kind !== 'config_delete'));
  };
  const warnAboutConfigDeletion = () => {
    recordConfigurationWarning({ kind: 'config_delete', message: '配置删除结果未确认。' });
    revalidateConfigSelection();
  };
  const maintenanceRole = user?.role === '管理员' || user?.role === '工程师';
  const datasetEvalSupported = status?.capabilities?.ai_dataset_eval === true;
  const canDatasetEval = datasetEvalSupported && maintenanceRole && !loggingOut && status?.database?.ready === true;
  const datasetExportSession = useDatasetExportSession(canDatasetEval, datasetEvalTransport, datasetExportScope);
  const recoveredSupported = maintenanceRole && status?.capabilities?.recording_recovery_lookup === true
    && status?.capabilities?.record_review === true;
  const recoveredAvailable = recoveredSupported && canReadSelection;
  const pendingRecoverySupported = maintenanceRole && status?.capabilities?.recording_pending_recovery === true;
  const pendingRecoveryAvailable = pendingRecoverySupported && !loggingOut && !captureBusy
    && status?.database?.ready === true && recordingIdle(operationalStatus);
  const imported = useImportedAudio({
    ...importedAudioOptions(operationalStatus, capture, user !== null && !loggingOut, selectedConfigs, factory, developFactory.locked),
    recoveredAvailable,
    visible: page === 'test',
  });
  function openRecoveredReview(requestId: string) {
    if (!imported.openRecovered(requestId)) return false;
    setPage('test');
    return true;
  }
  const deletionSupported = maintenanceRole && status?.capabilities?.records_delete === true;
  const clipPhase = imported.review?.clip.state?.phase;
  const deletionAllowed = deletionSupported && !loggingOut && !captureBusy && !factoryLocked && !exportActive
    && !playbackIsActive(playback) && !['starting', 'playing', 'stopping', 'unknown'].includes(clipPhase ?? '')
    && status?.database?.ready === true && recordingIdle(operationalStatus);
  const deletion = useRecordDeletion(user, deletionSupported, deletionAllowed);
  const developManualSupported = develop && status?.capabilities?.develop_manual_recording === true;
  const developAnalysisSupported = developManualSupported && status?.capabilities?.develop_record_analysis === true;
  const developLivePreviewCapable = status?.capabilities?.develop_live_preview === true;
  const developHistoricalDashboard = develop && status?.capabilities?.develop_historical_dashboard === true;
  const historyFollowsLatestRef = useRef(historyFollowsLatest);
  historyFollowsLatestRef.current = historyFollowsLatest;
  const livePreviewCapableRef = useRef(developLivePreviewCapable);
  livePreviewCapableRef.current = developLivePreviewCapable;
  const handleDevelopLive = useCallback((recording: { captureId: string; runId: string; configId: string } | null) => {
    setLiveHandoff(previous => {
      if (recording) {
        if (previous?.mode === 'live' && previous.captureId === recording.captureId
          && previous.runId === recording.runId && previous.configId === recording.configId) {
          return previous;
        }
        return { captureId: recording.captureId, runId: recording.runId, configId: recording.configId, mode: 'live' };
      }
      if (!previous) return null;
      if (previous.mode === 'settling') return previous;
      return historyFollowsLatestRef.current && livePreviewCapableRef.current
        ? { ...previous, mode: 'settling' }
        : null;
    });
  }, []);
  const handleDevelopTerminal = useCallback((info?: { runId?: string; phase?: string }) => {
    setStatisticsRevision(value => value + 1);
    setHistoryEpoch(epoch => epoch + 1);
    if (info?.runId && info.phase && info.phase !== 'succeeded' && info.phase !== 'saved') {
      setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === info.runId ? null : cur));
    }
  }, []);
  const factoryRunStates = useRef<Map<string, string> | null>(null);
  const factoryStations = developFactory.view.confirmed ? developFactory.view.snapshot?.stations : undefined;
  useEffect(() => {
    if (!factoryStations) {
      factoryRunStates.current = null;
      return;
    }
    const previous = factoryRunStates.current;
    const next = new Map<string, string>();
    for (const station of factoryStations) {
      const stateKey = `${station.captureId ?? station.runId ?? ''}:${station.runPhase ?? ''}`;
      next.set(station.configId, stateKey);
      if (!previous || previous.get(station.configId) === stateKey) continue;
      if (station.runPhase === 'capturing' || station.runPhase === 'analyzing') {
        setHistoryEpoch(epoch => epoch + 1);
      } else if (station.runPhase === 'sending_result' || station.runPhase === 'confirmed') {
        handleDevelopTerminal(station.runId ? { runId: station.runId, phase: 'succeeded' } : undefined);
      } else if (station.runPhase === 'faulted') {
        handleDevelopTerminal(station.runId ? { runId: station.runId, phase: 'failed' } : undefined);
      }
    }
    factoryRunStates.current = next;
  }, [factoryStations, handleDevelopTerminal]);
  const canStartDevelopLocalSession = !factoryLocked || developFactory?.permitsLocalCapture === true;
  const developRecorderAvailable = Boolean(user && !loggingOut && operationalStatus?.database?.ready === true && canStartDevelopLocalSession);
  const developCaptureSession = useDevelopCaptureSession({
    enabled: Boolean(user && developManualSupported),
    configs: selectedConfigs,
    available: developRecorderAvailable,
    controlsEnabled: !loggingOut,
    analysisSupported: developAnalysisSupported,
    pinnedRunId: pinnedLiveRunId,
    onPendingRunResolved: handlePendingRunResolved,
    historyEpoch,
    factoryStations,
    onLiveRun: handleDevelopLive,
    onTerminalObservation: handleDevelopTerminal,
    onPhaseChange: setDevelopPhase,
  });
  const developRecordingBusy = develop && (developPlcCaptureActive || developCaptureSession.anyActive);
  const wasDevelopBusy = useRef(false);
  useEffect(() => {
    const busyNow = developRecordingBusy || factoryLocked;
    if (user && wasDevelopBusy.current && !busyNow) {
      refreshStatus();
    }
    wasDevelopBusy.current = busyNow;
  }, [user, developRecordingBusy, factoryLocked, refreshStatus]);
  useEffect(() => {
    if (!user || !develop || status?.recording?.resources_busy !== true) return;
    const timer = window.setInterval(refreshStatus, 500);
    return () => window.clearInterval(timer);
  }, [user, develop, status?.recording?.resources_busy, refreshStatus]);
  const canConnectPlc = canReadSelection && !selectionPersistence.restoring && !exportActive && !bindingActive && !configDialogActive && !userDialog && !developCaptureSession.anyActive;
  const appHistoryConfigIds = useMemo(() => selectedConfigs.map(config => config.config_id), [selectedConfigs]);
  const appShownHistory = developHistoricalDashboard && historicalSelection && appHistoryConfigIds.includes(historicalSelection.configId)
    ? historicalSelection : null;
  const appShownHistoryKey = selectionKey(appShownHistory);
  const historyRecoveryScope = useRef<{ key: string } | null>(null);
  const canRecoverHistory = page === 'test' && !loggingOut && operationalStatus?.database?.ready === true;
  useLayoutEffect(() => {
    historyRecoveryScope.current = user && canRecoverHistory && appShownHistoryKey ? { key: appShownHistoryKey } : null;
    return () => { historyRecoveryScope.current = null; };
  }, [user, canRecoverHistory, historyCache, appShownHistoryKey]);

  const recoverHistoricalSelection: StaleSelectionHandler = async (selection, reason) => {
    const failedKey = selectionKey(selection);
    const scope = historyRecoveryScope.current;
    if (scope?.key !== failedKey) return;
    const replaceFailed = (next: HistoricalDashboardSelection | null) => {
      setHistoricalSelection(current => selectionKey(current) === failedKey ? next : current);
    };
    setHistoryEpoch(value => value + 1);
    if (reason === 'missing') {
      replaceFailed(null);
      return;
    }
    historyCache?.invalidate(selection.runId);
    const isActive = () => historyRecoveryScope.current === scope;
    const reply = await retryReadOnBackendBusy(() => invoke<unknown>('runs.history', {
      config_ids: appHistoryConfigIds, run_id: selection.runId, limit: 1,
    }), { isActive });
    if (!isActive()) return;
    const next = readExactHistorySelection(reply, appHistoryConfigIds, selection.runId);
    replaceFailed(selectionKey(next) === failedKey ? null : next);
  };

  function handleRunsDeleted(deletedIds: string[]) {
    const deleted = new Set(deletedIds);
    historyCache?.invalidate(deletedIds);
    setHistoricalSelection(current => current && deleted.has(current.runId) ? null : current);
    setLiveHandoff(current => current && (deleted.has(current.runId) || deleted.has(current.captureId)) ? null : current);
    setPinnedLiveRunId(current => current && deleted.has(current) ? null : current);
    const cached = runHistoryStateCache.current;
    // Drop all cached rows and cursors without turning an unrelated pin into follow-latest.
    if (cached) runHistoryStateCache.current = {
      configKey: cached.configKey, followLatest: cached.followLatest,
      cursor: null, previous: [], page: null, selectedRun: null, previousLatest: undefined,
      awaitingSettledHead: null, pushedSelectionKey: null,
    };
    setHistoryEpoch(value => value + 1);
    setStatisticsRevision(value => value + 1);
  }

  const appSettlingLiveRun = liveHandoff?.mode === 'settling' ? liveHandoff : null;
  const { activeDevelopLive } = resolveDevelopLive(developCaptureSession, appHistoryConfigIds, historyFollowsLatest,
    pinnedLiveRunId, liveHandoff, appShownHistory, !loggingOut && developLivePreviewCapable);
  const { resolveStationDashboard, invalidateLayout } = useStationDashboards({
    status: operationalStatus, configs: selectedConfigs, cache: dashboardCache,
    liveId: activeDevelopLive?.configId, historyId: appShownHistory?.configId,
    controlsEnabled: !!user && !loggingOut, captureBlocked: !!capture?.blocked, factoryLocked, visible: page === 'test',
    configDialogOpen: page === 'configs' && configDialogActive,
  });
  useEffect(() => {
    if (!user || !databasePath) {
      runHistoryStateCache.current = null;
      statisticsCache.current = null;
      setHistoricalSelection(null);
      setHistoryFollowsLatest(true);
      setHistoryEpoch(0);
      setStatisticsRevision(0);
      setLiveHandoff(null);
      setPinnedLiveRunId(null);
      setDevelopPhase('idle');
    }
  }, [user, databasePath]);
  useEffect(() => {
    if (!historyFollowsLatest && appSettlingLiveRun) {
      setLiveHandoff(cur => (cur?.mode === 'settling' ? null : cur));
    }
  }, [historyFollowsLatest, appSettlingLiveRun]);
  useEffect(() => {
    if (!appSettlingLiveRun) return;
    const settlingId = appSettlingLiveRun.runId;
    const timer = window.setTimeout(() => {
      setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === settlingId ? null : cur));
    }, 30_000);
    return () => window.clearTimeout(timer);
  }, [appSettlingLiveRun]);
  useEffect(() => {
    if (!appSettlingLiveRun || !appShownHistory || appShownHistory.runId !== appSettlingLiveRun.runId) return;
    if (!historyCache || !developHistoricalDashboard || loggingOut || operationalStatus?.database?.ready !== true) {
      setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === appSettlingLiveRun.runId ? null : cur));
      return;
    }
    if (historyCache.peek(appShownHistory)) {
      setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === appShownHistory.runId ? null : cur));
      return;
    }
    let active = true;
    void historyCache.read(appShownHistory, () => active)
      .then(() => {
        if (active) setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === appShownHistory.runId ? null : cur));
      })
      .catch(() => {
        if (active) setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === appShownHistory.runId ? null : cur));
      });
    return () => { active = false; };
  }, [appSettlingLiveRun, appShownHistory, historyCache, developHistoricalDashboard, loggingOut, operationalStatus?.database?.ready]);
  useEffect(() => {
    if (page !== 'test' || !appSettlingLiveRun || appShownHistory?.runId === appSettlingLiveRun.runId) return;
    const timer = window.setInterval(() => {
      setHistoryEpoch(epoch => epoch + 1);
    }, 400);
    return () => window.clearInterval(timer);
  }, [page, appSettlingLiveRun, appShownHistory?.runId]);
  const developTestPage = develop && page === 'test';
  const developConfigPage = develop && page === 'configs';
  function leaveCurrentPage(action: () => void) {
    if (page === 'configs' && configLeaveGuard.current) configLeaveGuard.current(action);
    else if (page === 'ai' && aiLeaveGuard.current) aiLeaveGuard.current(action);
    else action();
  }
  if (!user) return <Login status={status} statusError={statusError} exportWarnings={exportWarnings} clearExportWarning={clearExportWarning} configurationOutcomeWarnings={configurationOutcomeWarnings} refreshStatus={refreshStatus} onLogin={value => { beginSession(); setUser(value); refreshStatus(); }} />;
  return <div className={`app-shell${develop ? ' develop-app-shell' : ''}${developTestPage ? ' develop-test-shell' : ''}${developConfigPage ? ' develop-config-shell' : ''}`}>
    <div className="workspace">
      <LegacyTopbar user={user} page={page} status={status} factory={factory} developFactory={developFactorySupported ? developFactory : undefined}
        plcConnect={developFactorySupported ? {
          canConnect: canConnectPlc, configs: selectedConfigs, standby: standbyView, standbySupported,
        } : undefined}
        processPlcLink={processPlc.link} controlsEnabled={!loggingOut}
        exportActive={exportActive || bindingActive || configDialogActive || loggingOut} userMenuOpen={userMenuOpen} onMenuChange={setUserMenuOpen}
        onPageChange={next => { if (next !== page) leaveCurrentPage(() => setPage(next)); }}
        onLogout={() => leaveCurrentPage(() => void logout())} onUserDialog={setUserDialog} />
      <HistoricalStftSession.Provider value={stftCache}><main className="page-content">
        {logoutError && <DisplayError>退出失败：{logoutError}</DisplayError>}
        {exportWarnings.map(warning => <ExportOutcomeWarning key={`${warning.kind}:${warning.target}`} warning={warning} onDismiss={() => clearExportWarning(warning)} />)}
        {!configDialogActive && configurationOutcomeWarnings}
        {page === 'test' && <TestPageContent status={operationalStatus} selectedConfigs={selectedConfigs} setSelectedConfigs={setSelectedConfigs}
          capture={capture} imported={imported} factory={factory} workorder={workorder} setWorkorder={setWorkorder}
          developFactory={developFactorySupported ? developFactory : undefined}
          standbyObservation={standbyView}
          historyCache={historyCache}
          stationDashboard={resolveStationDashboard}
          runHistoryStateCache={runHistoryStateCache}
          statisticsCache={statisticsCache}
          historicalSelection={historicalSelection}
          setHistoricalSelection={setHistoricalSelection}
          onStaleSelection={recoverHistoricalSelection}
          historyFollowsLatest={historyFollowsLatest}
          setHistoryFollowsLatest={setHistoryFollowsLatest}
          historyEpoch={historyEpoch}
          setHistoryEpoch={setHistoryEpoch}
          statisticsRevision={statisticsRevision}
          setStatisticsRevision={setStatisticsRevision}
          liveHandoff={liveHandoff}
          setLiveHandoff={setLiveHandoff}
          developCaptureSession={developManualSupported ? developCaptureSession : undefined}
          pinnedLiveRunId={pinnedLiveRunId}
          setPinnedLiveRunId={setPinnedLiveRunId}
          developPlayback={developPlaybackAvailable ? developPlayback : undefined}
          developPlaybackAvailable={developPlaybackAvailable}
          onDevelopPhaseChange={setDevelopPhase}
          controlsEnabled={!loggingOut} onImportDialogChange={onConfigDialogChange} selectionPersistence={selectionPersistence}
          onReturnRecovered={() => setPage('records')} />}
        {page === 'records' && (status?.database?.schema === 'develop'
          ? <DevelopArchive supported={status.capabilities?.develop_run_archive === true}
            historyCache={historyCache}
            available={!loggingOut && !captureBusy && status.database.ready === true}
            captureActive={developPlcCaptureActive || developCaptureSession.anyActive}
            exportSupported={status.capabilities?.develop_run_audio_export === true}
            dataExportSupported={status.capabilities?.develop_run_data_export === true}
            deleteSupported={status.capabilities?.develop_run_delete === true}
            selectIdsSupported={status.capabilities?.develop_archive_select_ids === true}
            aiInferSupported={status.capabilities?.develop_archive_ai_inference === true} canAiInfer={maintenanceRole}
            faultTypesSupported={status.capabilities?.develop_archive_fault_types === true}
            importSupported={status.capabilities?.develop_offline_import === true}
            importPreviewSupported={status.capabilities?.develop_import_preview === true}
            playback={developPlaybackAvailable ? developPlayback : undefined} onExportingChange={setExportActive}
            onImportDialogChange={onConfigDialogChange} onRunsDeleted={handleRunsDeleted} />
          : <RecordsPage onExportingChange={setExportActive} playback={playback} playbackCanStop={!loggingOut} deletion={deletion}
          playbackAvailable={!loggingOut && !captureBusy && !factoryLocked && status?.database?.ready === true && status?.capabilities?.playback === true}
          barcodeRegexAvailable={status?.capabilities?.records_barcode_regex === true}
          reportAvailable={!loggingOut && maintenanceRole && !captureBusy && !factoryLocked && status?.database?.ready === true && status?.capabilities?.historical_report === true}
          recoveryAvailable={!loggingOut && maintenanceRole && status?.capabilities?.recording_recovery_lookup === true}
          recoveredAvailable={recoveredAvailable} onOpenRecovered={recoveredSupported ? openRecoveredReview : undefined}
          pendingRecoverySupported={pendingRecoverySupported} pendingRecoveryAvailable={pendingRecoveryAvailable} />)}
        {page === 'configs' && <ConfigsPage status={operationalStatus} role={user.role} factoryLocked={factoryLocked}
          developFactory={developFactorySupported ? developFactory : undefined} controlsEnabled={!loggingOut}
          onOpenPlcHardware={develop && maintenanceRole ? () => leaveCurrentPage(() => setPage('plc')) : undefined}
          productionSelection={develop ? { selected: selectedConfigs, apply: setSelectedConfigs, available: canReadSelection && !selectionPersistence.restoring, persistence: selectionPersistence } : undefined}
          leaveGuard={configLeaveGuard} onConfigRenamed={revalidateConfigSelection}
          plcLimitReceipts={plcLimitReceipts} onDialogChange={onConfigDialogChange} onImportUncertain={warnAboutImport} onInputUncertain={warnAboutInput} onOutputUncertain={warnAboutOutput} onScanUncertain={warnAboutScan} onMetricsUncertain={warnAboutMetrics} onCurrentMeterUncertain={warnAboutCurrentMeter} onAiUncertain={warnAboutAi} onDashboardLayoutUncertain={warnAboutDashboardLayout} onDashboardLayoutSaved={invalidateLayout} onConfigDeleted={onConfigDeleted} onConfigDeletionUncertain={warnAboutConfigDeletion} />}
        {page === 'devices' && <DevicesPage section={develop ? 'audio' : 'all'} status={operationalStatus} role={user.role} factoryLocked={factoryLocked}
          onBindingDialogChange={onBindingDialogChange} onCalibrationSettled={refreshStatus} processPlc={processPlc} />}
        {page === 'plc' && <DevicesPage section="plc" status={operationalStatus} role={user.role} factoryLocked={factoryLocked}
          developCaptureActive={developPlcCaptureActive || developCaptureSession.anyActive}
          plcProduction={developFactorySupported && <DevelopPlcProductionControls factory={developFactory} configs={selectedConfigs}
            canConnect={canConnectPlc}
            canDisconnect={!loggingOut} canReconcile={maintenanceRole}
            canSyncLimits={maintenanceRole && status?.capabilities?.plc_limit_sync === true} observation={standbyView} />}
          onBindingDialogChange={onBindingDialogChange} onCalibrationSettled={refreshStatus} processPlc={processPlc} />}
        {page === 'ai' && <AiPage canManage={maintenanceRole && !loggingOut && status?.database?.ready === true && status?.capabilities?.ai_registry_edit === true}
          canWrite={recordingIdle(operationalStatus) && !developRecordingBusy && !factoryLocked}
          factoryLocked={factoryLocked}
          developFactory={developFactorySupported ? developFactory : undefined}
          controlsEnabled={!loggingOut}
          onOpenPlcHardware={develop && maintenanceRole ? () => leaveCurrentPage(() => setPage('plc')) : undefined}
          leaveGuard={aiLeaveGuard} onDialogChange={onConfigDialogChange} onUncertain={warnAboutAiRegistry}
          datasetEvalSupported={datasetEvalSupported} canDatasetEval={canDatasetEval} exportSession={datasetExportSession}
          captureActive={developPlcCaptureActive || developCaptureSession.anyActive || !recordingIdle(operationalStatus) || factoryLocked} />}
      </main></HistoricalStftSession.Provider>
      {develop
        ? <footer className="industrial-statusbar" aria-label="系统状态栏">
          <div className="industrial-statusbar-group">
            <span className="industrial-statusbar-item"><span className={`dot ${status?.database?.ready ? 'green' : 'red'}`} />{status?.database?.ready ? '配置与运行库就绪' : '数据库异常'}</span>
            <span className="industrial-statusbar-item"><span className={`dot ${developFactory?.view.snapshot?.armId != null ? 'blue' : 'amber'}`} />{developFactory ? `PLC：${developFactory.label}` : 'PLC：未连接'}</span>
            {developFactory?.view.snapshot?.liveMonitor?.enabled && <span className="industrial-statusbar-item" data-testid="develop-monitor-statusbar"
              title={developFactory.view.snapshot.liveMonitor.error || developFactory.view.snapshot.liveMonitor.output_device || '实时监听'}>
              <span className={`dot ${developFactory.view.snapshot.liveMonitor.error ? 'red' : developFactory.view.snapshot.liveMonitor.active ? 'green' : 'amber'}`} />
              {developFactory.view.snapshot.liveMonitor.error
                ? '监听异常'
                : developFactory.view.snapshot.liveMonitor.active
                  ? `监听中 CH${(developFactory.view.snapshot.liveMonitor.source_channel ?? 0) + 1}`
                  : '监听待命'}
            </span>}
            <span className="industrial-statusbar-item"><span className={`dot ${
              status?.capabilities?.develop_manual_recording
                ? (developPhase === 'preparing' || developPhase === 'capturing' || developPhase === 'saving'
                  || developPhase === 'analysis:verifying' || developPhase === 'analysis:queued'
                  || developPhase === 'analysis:running' || developPhase === 'analysis:saving'
                    ? 'blue'
                    : developPhase === 'failed' || developPhase === 'analysis:failed'
                      || developPhase === 'analysis:interrupted' || developPhase === 'analysis:outcome_unknown'
                      ? 'red' : 'green')
                : (recordingIdle(operationalStatus) ? 'green' : 'blue')
            }`} />{
              status?.capabilities?.develop_manual_recording
                ? `采集：${developCapturePhaseLabels[developPhase] ?? '待录音'}`
                : (status?.recording?.phase ? `采集：${capturePhaseLabels[status.recording.phase as ManualCapture['state']['phase']] ?? status.recording.phase}` : '采集待命')
            }</span>
          </div>
          <div className="industrial-statusbar-group">
            <span>{user.username} · {user.role}</span>
            <span>智能电机声学检测系统</span>
          </div>
        </footer>
        : <footer className="footer"><span>智能电机检测系统</span><span>记录数据以本地数据库为准</span></footer>}
      {userDialog && <UserDialog key={userDialog} kind={userDialog} username={user.username} onClose={() => setUserDialog(null)} />}
    </div>
  </div>;
}

export function LegacyTopbar({ user, page, status, factory, developFactory, plcConnect, processPlcLink, controlsEnabled, exportActive, userMenuOpen, onMenuChange, onPageChange, onLogout, onUserDialog }: {
  user: User; page: Page; status: Status | null; factory?: FactoryController; developFactory?: DevelopFactory;
  plcConnect?: { canConnect: boolean; configs: readonly TestConfigChoice[]; standby: StandbyView | null; standbySupported: boolean };
  processPlcLink?: ProcessLink | null; controlsEnabled: boolean; exportActive: boolean; userMenuOpen: boolean;
  onMenuChange: (open: boolean) => void; onPageChange: (page: Page) => void;
  onLogout: () => void; onUserDialog: (kind: UserDialogKind) => void;
}) {
  const develop = status?.database?.schema === 'develop';
  const recordsAllowed = develop && status.capabilities?.develop_run_archive === true;
  const [hardwareMenuOpen, setHardwareMenuOpen] = useState(false);
  const hardwareMenuRef = useRef<HTMLDivElement | null>(null);
  const isOperator = user.role === '操作员';
  const hardwareDisabled = exportActive || isOperator;
  const hardwareActive = page === 'devices' || page === 'plc';
  const hasPlcStatus = Boolean(developFactory || factory?.available || factory?.snapshot?.arm_id);
  const factoryControls = develop && page !== 'plc' ? developFactory : undefined;
  const factoryView = factoryControls?.view;
  const snapshot = factoryView?.snapshot;
  const waitingForFinish = isWaitingForPlcFinish(snapshot?.stations ?? []);
  const canRecheck = factoryView && !factoryView.confirmed && !factoryView.command && Boolean(factoryView.statusError);
  const showFinishNote = factoryView?.confirmed && waitingForFinish;
  const confirmedSnapshot = factoryView?.confirmed ? snapshot : null;
  const showPendingNote = confirmedSnapshot?.armId === null && confirmedSnapshot.pendingReceipts.length > 0;
  const showFaultNote = confirmedSnapshot?.phase === 'faulted' && Boolean(confirmedSnapshot.detail?.trim());
  const pendingNote = isOperator
    ? '存在待核对的 PLC 写入，请联系工程师或管理员核对处理'
    : '存在待核对的 PLC 写入，请前往 PLC硬件 处理';
  const plcNote = showFinishNote
    ? '等待 PLC 复位完成位'
    : factoryView?.commandError || factoryView?.statusError
      || (showPendingNote ? confirmedSnapshot.detail || pendingNote : showFaultNote ? confirmedSnapshot.detail : '');

  let connectButton = null;
  if (factoryControls && factoryView && snapshot?.armId === null) {
    const connectConfigs = plcConnect?.configs ?? [];
    const standby = plcConnect?.standby ?? null;
    const { stations: connectStations } = orderedPlcBindings(connectConfigs, standby);
    const standbyVerified = standby?.observation === 'current' && standby.bindingValidated;
    const pendingReceipts = snapshot.pendingReceipts;
    const controlsReady = controlsEnabled && factoryView.confirmed && !factoryView.command;
    const canStartPlc = Boolean(plcConnect?.canConnect && controlsReady && pendingReceipts.length === 0
      && standbyVerified && connectStations.length > 0 && connectStations.length <= 6);
    const connectTitle = pendingReceipts.length > 0 ? (isOperator ? `${pendingNote}。` : '存在待核对的 PLC 写入，请先前往 PLC硬件 核对处理。')
      : !controlsReady ? '正在核对或切换 PLC 连接状态。'
      : !plcConnect?.canConnect ? '当前正在录音、导出或窗口忙碌，结束后可连接 PLC。'
      : connectConfigs.length === 0 ? '请先在配置中启用检测配置。'
      : connectConfigs.length > 16 ? '启用的检测配置过多，请减少后再连接 PLC。'
      : plcConnect.standbySupported === false ? '当前模式暂不支持一键连接 PLC。'
      : standby?.error ? standby.error
      : !standbyVerified ? '正在核对 PLC 工位绑定…'
      : connectStations.length === 0 ? '当前启用的检测配置未绑定 PLC 工位。'
      : connectStations.length > 6 ? '每组最多连接 6 个 PLC 工位。'
      : '连接当前启用配置绑定的 PLC 工位，收到启动信号后自动录音、分析并回传结果。';
    connectButton = <button type="button" className="primary compact" data-testid="topbar-factory-arm"
      disabled={!canStartPlc} title={connectTitle}
      onClick={() => factoryControls.arm(connectStations.map(station => station.config))}>连接 PLC</button>;
  }

  useEffect(() => {
    if (!hardwareMenuOpen) return;
    if (hardwareDisabled) { setHardwareMenuOpen(false); return; }
    const onPointerDown = (event: PointerEvent) => {
      if (event.target instanceof Node && !hardwareMenuRef.current?.contains(event.target)) {
        setHardwareMenuOpen(false);
      }
    };
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === 'Escape') setHardwareMenuOpen(false);
    };
    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('keydown', onKeyDown, true);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('keydown', onKeyDown, true);
    };
  }, [hardwareMenuOpen, hardwareDisabled]);

  return <header className="legacy-topbar"><div className="legacy-brand">{develop
    ? <img className="develop-app-logo" src={originalApplicationLogo} width={28} height={28} alt="" />
    : <div className="brand-mark">精</div>}<strong>智能电机检测</strong></div><nav className="legacy-nav" aria-label="主导航">{nav.map(item => {
      if (develop && item.id === 'devices') {
        return <div key={item.id} className="nav-dropdown" ref={hardwareMenuRef}>
          <button type="button" className={`nav-dropdown-trigger${hardwareActive ? ' active' : ''}`}
            aria-label={item.title} disabled={hardwareDisabled} aria-haspopup="menu" aria-expanded={hardwareMenuOpen}
            onClick={() => { setHardwareMenuOpen(open => !open); onMenuChange(false); }}>{item.title}</button>
          {hardwareMenuOpen && <div className="user-menu-panel nav-dropdown-panel" role="menu" aria-label="硬件菜单">
            <button type="button" role="menuitem" className={page === 'devices' ? 'active-item' : undefined}
              onClick={() => { setHardwareMenuOpen(false); onMenuChange(false); onPageChange('devices'); }}>采集硬件</button>
            <button type="button" role="menuitem" className={page === 'plc' ? 'active-item' : undefined}
              onClick={() => { setHardwareMenuOpen(false); onMenuChange(false); onPageChange('plc'); }}>PLC硬件</button>
          </div>}
        </div>;
      }
      return <button key={item.id} className={page === item.id ? 'active' : ''} disabled={exportActive || (user.role === '操作员' && item.id !== 'test' && !(recordsAllowed && item.id === 'records'))} onClick={() => { setHardwareMenuOpen(false); onPageChange(item.id); onMenuChange(false); }}>{item.title}</button>;
    })}</nav>
    <div className="user-menu"><button className="legacy-user-button" disabled={exportActive} aria-expanded={userMenuOpen} onClick={() => { setHardwareMenuOpen(false); onMenuChange(!userMenuOpen); }}>用户 ▾</button>{userMenuOpen && <div className="user-menu-panel"><div className="user-menu-identity">{user.username} · {user.role}</div><button onClick={onLogout}>切换用户</button>{user.role === '管理员' && <><button onClick={() => { onMenuChange(false); onUserDialog('add'); }}>添加用户</button><button onClick={() => { onMenuChange(false); onUserDialog('delete'); }}>删除用户</button></>}{user.role !== '操作员' && <button onClick={() => { onMenuChange(false); onUserDialog('password'); }}>修改密码</button>}</div>}</div>
    <div className="legacy-plc">
      <span className="topbar-led" role={hasPlcStatus ? 'status' : undefined} aria-label={hasPlcStatus ? 'PLC 监听状态' : undefined}>
        <span aria-hidden="true" className={`dot ${developFactory?.view.snapshot?.armId != null || factory?.snapshot?.arm_id ? 'blue' : developFactory || factory?.available ? 'green' : 'amber'}`} />
        {hasPlcStatus ? `PLC：${developFactory?.label ?? factory?.label}` : develop ? 'PLC 生产触发：未接入' : 'PLC：未接入'}
      </span>
      {factoryControls && factoryView && <>
        {snapshot?.armId != null && <button type="button" className="secondary compact" data-testid="topbar-factory-disarm"
          disabled={!controlsEnabled || !factoryView.confirmed || factoryView.command || !snapshot.canDisarm}
          title={!snapshot.canDisarm ? (waitingForFinish ? '等待 PLC 复位完成位，完成后可断开连接。'
            : '录音、分析或结果回传结束后可断开连接。') : undefined}
          onClick={factoryControls.disarm}>断开连接</button>}
        {connectButton}
        {canRecheck && <button type="button" className="secondary compact" data-testid="topbar-factory-recheck"
          disabled={!controlsEnabled} onClick={() => void factoryControls.refresh()}>核对 PLC 状态</button>}
        {plcNote && <span className="topbar-plc-note" role={!showFinishNote && (factoryView.commandError || showPendingNote || showFaultNote) ? 'alert' : 'status'} title={plcNote}>{plcNote}</span>}
      </>}
      <span className="topbar-led"><span className={`dot ${status?.capabilities?.process_plc === true && processPlcLink?.phase === 'connected' ? 'green' : 'amber'}`} /><span role="status" aria-label="工艺 PLC 状态" data-testid="process-plc-topbar">工艺：{status?.capabilities?.process_plc === true
        ? processPlcLink ? processLinkLabels[processPlcLink.phase] : '状态待核对' : '未接入'}</span></span>
    </div>
    {(!develop || !status?.database?.ready) && <div className="legacy-db" title={status?.database?.path}><span className={`dot ${status?.database?.ready ? 'green' : 'amber'}`} />{status?.database?.ready ? '数据库已连接' : '连接异常'}</div>}</header>;
}

function PageHeading({ eyebrow, title, description, actions }: { eyebrow: string; title: string; description: string; actions?: ReactNode }) {
  return <div className="page-heading"><div><div className="eyebrow">{eyebrow}</div><h1>{title}</h1><p>{description}</p></div>{actions && <div className="heading-actions">{actions}</div>}</div>;
}

const capturePhaseLabels: Record<ManualCapture['state']['phase'], string> = {
  idle: '待启动', checking: '正在确认状态', preparing: '准备录音', starting: '正在启动', capturing: '正在录音',
  stopping: '正在停止', finalizing: '正在校验和保存', record_committed: '录音已入库',
  commit_pending: '录音已保存，入库待核对',
  partial: '部分录音已保存', failed: '录音失败', stopped: '已停止', recovery_pending: '待恢复', unknown: '录音状态待确认',
  scan_receipt: '扫码登记待核对',
};
const captureMonitorLabels = {
  starting: '正在启动监听', listening: '正在监听', unavailable: '监听不可用', stopped: '监听已停止',
} as const;

type LiveHandoffState = { captureId: string; runId: string; configId: string; mode: 'live' | 'settling' } | null;
type TodayStatistics = { total: number; ok: number; ng: number; abnormal?: number };

type TestPageProps = {
  status: Status | null; selectedConfigs?: TestConfigChoice[]; setSelectedConfigs?: Dispatch<SetStateAction<TestConfigChoice[]>>;
  selectionPersistence?: SelectionPersistence;
  capture?: ManualCapture; workorder?: Workorder; setWorkorder?: Dispatch<SetStateAction<Workorder>>; controlsEnabled?: boolean;
  factory?: FactoryController;
  developFactory?: DevelopFactory;
  standbyObservation?: StandbyView | null;
  onImportDialogChange?: (open: boolean) => void;
  developPlayback?: DevelopPlayback;
  developPlaybackAvailable?: boolean;
  onDevelopPhaseChange?: (phase: string) => void;
  dashboardCache?: Map<string, DashboardPresentation>;
  runHistoryStateCache?: MutableRefObject<DevelopRunHistoryCache | null>;
  statisticsCache?: MutableRefObject<TodayStatistics | null>;
  historicalSelection?: HistoricalDashboardSelection | null;
  setHistoricalSelection?: Dispatch<SetStateAction<HistoricalDashboardSelection | null>>;
  onStaleSelection?: StaleSelectionHandler;
  historyFollowsLatest?: boolean;
  setHistoryFollowsLatest?: Dispatch<SetStateAction<boolean>>;
  historyEpoch?: number;
  setHistoryEpoch?: Dispatch<SetStateAction<number>>;
  statisticsRevision?: number;
  setStatisticsRevision?: Dispatch<SetStateAction<number>>;
  liveHandoff?: LiveHandoffState;
  setLiveHandoff?: Dispatch<SetStateAction<LiveHandoffState>>;
  developCaptureSession?: DevelopCaptureSession;
  pinnedLiveRunId?: string | null;
  setPinnedLiveRunId?: Dispatch<SetStateAction<string | null>>;
};

function recordingIdle(status: Status | null) {
  return status?.recording?.resources_busy !== true
    && ['unavailable', 'not_ready', 'idle', 'stopped'].includes(status?.recording?.phase || '');
}

function cacheDashboardLayout(cache: Map<string, DashboardPresentation> | undefined, key: string, dashboard: DashboardPresentation) {
  if (!cache) return;
  cache.delete(key);
  cache.set(key, dashboard);
  while (cache.size > 16) {
    const oldest = cache.keys().next().value;
    if (oldest === undefined) break;
    cache.delete(oldest);
  }
}

type StationDashboard = {
  dashboard: DashboardPresentation | null;
  status: 'ready' | 'pending' | 'error' | 'disabled';
  error: string | null;
};
type LayoutRead = Omit<StationDashboard, 'status'> & {
  status: Exclude<StationDashboard['status'], 'disabled'>;
  key: string; configId: string; generation?: string; priority: number;
  invalidationToken: number; busyAttempts: number; retryTimer?: number; refreshAfterSave?: boolean;
  cache?: Map<string, DashboardPresentation>; notify: () => void;
};

// Pending entries belong to their selection owners; the transport slot survives
// those owners and even a caller timeout, until the correlated backend settlement.
const pendingLayouts = new Set<LayoutRead>();
let layoutSlot: { token: number; latch: () => void; attempts: Map<LayoutRead, number> } | null = null;
let nextLayoutSettlement = 0;
let unsubscribeLayoutEvents: (() => void) | undefined;
let pumpScheduled = false;

function dequeueLayout(read: LayoutRead) {
  pendingLayouts.delete(read);
  if (read.retryTimer !== undefined) window.clearTimeout(read.retryTimer);
  read.retryTimer = undefined;
}

function resetLayoutRead(read: LayoutRead) {
  dequeueLayout(read);
  read.invalidationToken += 1;
  read.refreshAfterSave = false;
  read.status = 'pending';
  read.error = null;
  read.busyAttempts = 0;
}

function failLayoutRead(read: LayoutRead, message: string) {
  dequeueLayout(read);
  read.status = 'error';
  read.error = message;
  read.notify();
}

function scheduleLayoutReads() {
  if (pumpScheduled) return;
  pumpScheduled = true;
  queueMicrotask(() => {
    pumpScheduled = false;
    if (layoutSlot) return;
    if (!pendingLayouts.size) {
      unsubscribeLayoutEvents?.();
      unsubscribeLayoutEvents = undefined;
      return;
    }
    unsubscribeLayoutEvents ??= window.backend?.onEvent?.(event => {
      if (event.event === 'backend.disconnected') {
        const detail = event.data as { message?: unknown } | null;
        const message = typeof detail?.message === 'string' ? detail.message : '后端连接中断。';
        for (const read of pendingLayouts) failLayoutRead(read, message);
        layoutSlot?.latch();
        scheduleLayoutReads();
      } else if (event.event === 'dashboard_layout_settled') {
        const data = event.data as { token?: unknown } | null;
        if (layoutSlot && data?.token === layoutSlot.token) layoutSlot.latch();
      }
    });
    const queued = [...pendingLayouts].filter(read => read.retryTimer === undefined);
    const next = queued.reduce<LayoutRead | undefined>((best, read) => !best || read.priority < best.priority ? read : best, undefined);
    if (next) void dispatchLayoutRead(next, queued.filter(read => read.key === next.key));
  });
}

async function dispatchLayoutRead({ configId, generation }: LayoutRead, reads: LayoutRead[]) {
  const attempts = new Map(reads.map(read => [read, read.invalidationToken]));
  const settlementToken = ++nextLayoutSettlement;
  // A resolved promise latches an early event as well as waking a late waiter.
  const settled = new Promise<void>(latch => { layoutSlot = { token: settlementToken, latch, attempts }; });
  try {
    const reply = await invokeDashboardLayout('test.dashboard_layout', { config_id: configId,
      ...(generation ? { config_generation: generation } : {}) }, settlementToken);
    const timedOut = !reply.ok && reply.error.code === 'TIMEOUT';
    if (timedOut) await settled;
    for (const [read, token] of attempts) {
      // Membership is revoked on scope exit; invalidation keeps the entry
      // pending with a newer token until the occupied slot can be reused.
      if (!pendingLayouts.has(read) || token !== read.invalidationToken || timedOut) continue;
      if (!reply.ok) {
        const { code, message } = reply.error;
        if ((code === 'BACKEND_BUSY' || code === 'CAPTURE_BUSY') && ++read.busyAttempts < 8) {
          read.retryTimer = window.setTimeout(() => {
            read.retryTimer = undefined;
            scheduleLayoutReads();
          }, 250);
        } else failLayoutRead(read, message);
        continue;
      }
      const data = reply.value as { config_id?: unknown; config_generation?: unknown } | null;
      if (data?.config_id !== configId || (generation && data.config_generation !== generation)) {
        failLayoutRead(read, '返回的配置身份不一致，请重新选择配置。');
        continue;
      }
      const dashboard = parseDashboardPresentation(reply.value);
      if (!dashboard) {
        failLayoutRead(read, '已保存的结果布局无效或版本不受支持。');
        continue;
      }
      dequeueLayout(read);
      cacheDashboardLayout(read.cache, read.key, dashboard);
      read.dashboard = dashboard;
      read.status = 'ready';
      read.notify();
    }
  } finally {
    layoutSlot = null;
    scheduleLayoutReads();
  }
}

function layoutReadSupported(status: Status | null) {
  return status?.capabilities?.config_dashboard_layout_read === true || status?.capabilities?.config_dashboard_layout_edit === true;
}

function useStationDashboards({ status, configs, cache, liveId, historyId, controlsEnabled, captureBlocked, factoryLocked, visible, configDialogOpen }: {
  status: Status | null; configs?: readonly TestConfigChoice[]; cache?: Map<string, DashboardPresentation>;
  liveId?: string; historyId?: string; controlsEnabled: boolean; captureBlocked: boolean; factoryLocked: boolean;
  visible: boolean; configDialogOpen?: boolean;
}) {
  const develop = status?.database?.schema === 'develop';
  const path = status?.database?.path;
  const enabled = controlsEnabled && layoutReadSupported(status) && status?.database?.ready === true
    && (develop || (recordingIdle(status) && !captureBlocked && !factoryLocked));
  const retained = useMemo(() => new Map<string, LayoutRead>(), [cache]);
  const testActive = visible && enabled;
  const wasTestActive = useRef(testActive);
  const reentry = testActive && !wasTestActive.current;
  const [, setRevision] = useState(0);
  const notify = useCallback(() => setRevision(value => value + 1), []);
  const targets = useMemo(() => new Map((configs ?? []).filter(config => isFactoryConfigId(config.config_id)).map((config, index) => {
    const { config_id: configId } = config;
    const generation = develop ? config.config_generation : undefined;
    const key = JSON.stringify([path ?? null, configId, generation ?? null, develop]);
    return [configId, { configId, generation, key, priority: configId === liveId ? 0 : configId === historyId ? 1 : index + 2 }] as const;
  })), [configs, develop, path, liveId, historyId]);

  useLayoutEffect(() => () => {
    for (const read of retained.values()) dequeueLayout(read);
    retained.clear();
    scheduleLayoutReads();
  }, [retained]);
  useLayoutEffect(() => {
    wasTestActive.current = testActive;
    // Apply scope and priority at commit before releasing a slot to the queue.
    for (const [key, read] of retained) {
      if (targets.get(read.configId)?.key === key) continue;
      dequeueLayout(read);
      retained.delete(key);
    }
    for (const target of targets.values()) {
      let read = retained.get(target.key);
      if (!read) {
        read = { ...target, cache, notify, dashboard: cache?.get(target.key) ?? null,
          status: 'pending', error: null, invalidationToken: 0, busyAttempts: 0 };
        retained.set(target.key, read);
      }
      read.priority = target.priority;
      const currentAttempt = layoutSlot?.attempts.get(read) === read.invalidationToken;
      // A confirmed save's refresh is already fresh unless another edit was opened.
      if (configDialogOpen) read.refreshAfterSave = false;
      if (!enabled) {
        if (read.status !== 'pending' || currentAttempt) resetLayoutRead(read);
        else dequeueLayout(read);
        continue;
      }
      if (reentry) {
        // A queued or already superseded read will dispatch with the latest token.
        if (read.status !== 'pending' || (currentAttempt && !read.refreshAfterSave)) resetLayoutRead(read);
        read.refreshAfterSave = false;
      }
      if (read.status === 'pending') pendingLayouts.add(read);
    }
    scheduleLayoutReads();
  }, [retained, targets, enabled, testActive, reentry, cache, notify, configDialogOpen]);

  function resolveStationDashboard(configId: string | undefined): StationDashboard {
    const target = configId === undefined ? undefined : targets.get(configId);
    const read = target && retained.get(target.key);
    return {
      // Missing entries are pending from the very first render, before effects
      // create them in the dispatcher. Cached layouts stay visible on refresh.
      status: enabled && target ? (reentry ? 'pending' : read?.status ?? 'pending') : 'disabled',
      dashboard: read?.dashboard ?? (target && cache?.get(target.key)) ?? null,
      error: enabled && !reentry ? read?.error ?? null : null,
    };
  }
  function invalidateLayout(configId: string) {
    const target = targets.get(configId);
    const read = target && retained.get(target.key);
    if (!read) return;
    resetLayoutRead(read);
    read.refreshAfterSave = true;
    if (enabled) pendingLayouts.add(read);
    read.notify();
    scheduleLayoutReads();
  }
  return { resolveStationDashboard, invalidateLayout };
}

function resolveDevelopLive(session: DevelopCaptureSession, configIds: readonly string[], followsLatest: boolean,
  pinnedRunId: string | null, handoff: LiveHandoffState, history: HistoricalDashboardSelection | null, previewEnabled: boolean) {
  const liveRuns = session.liveRuns.filter(run => configIds.includes(run.configId));
  const targetLive = followsLatest ? liveRuns[0] : liveRuns.find(run => run.captureId === pinnedRunId || run.runId === pinnedRunId);
  const matchingHandoff = followsLatest && handoff && (targetLive
    ? targetLive.captureId === handoff.captureId && !['pending', 'preparing', 'reconciling_disappeared'].includes(targetLive.stage)
    : handoff.mode === 'settling' && history?.runId === handoff.runId);
  const activeDevelopLive = previewEnabled
    ? targetLive?.stage === 'capturing' ? targetLive : matchingHandoff ? handoff : null
    : null;
  return { liveRuns, targetLive, activeDevelopLive };
}

function partialCaptureScope(receipt: ManualCapture['state'] | undefined, configs: readonly TestConfigChoice[]):
  Extract<CaptureReviewScope, { kind: 'partial' }> | null {
  if (receipt?.phase !== 'partial' || !receipt.jobId || !receipt.requestId || !receipt.durableFrames
      || receipt.audioDataId !== null || !isFactoryConfigId(receipt.configId)) return null;
  const selected = receipt.origin === 'plc' || receipt.origin === 'scan'
    ? configs.some(config => config.config_id === receipt.configId) : configs[0]?.config_id === receipt.configId;
  return selected ? { kind: 'partial', jobId: receipt.jobId, requestId: receipt.requestId,
    configId: receipt.configId, durableFrames: receipt.durableFrames } : null;
}

function importedAudioOptions(status: Status | null, capture: ManualCapture | undefined, controlsEnabled: boolean,
  configs: readonly TestConfigChoice[], factory?: FactoryController, developFactoryLocked = false) {
  const canSelectSource = controlsEnabled && status?.database?.ready === true
    && recordingIdle(status) && (!capture || !capture.blocked) && !factory?.locked && !developFactoryLocked;
  const superseded = !controlsEnabled || developFactoryLocked || Boolean(factory?.confirmed && factory.snapshot?.arm_id) || [capture?.state.phase, status?.recording?.phase].some(phase =>
    phase === 'preparing' || phase === 'starting' || phase === 'capturing' || phase === 'stopping' || phase === 'finalizing');
  const receipt = capture?.state;
  const recording: CaptureReviewScope | null = receipt?.phase === 'record_committed' && receipt.jobId && receipt.audioDataId && isFactoryConfigId(receipt.configId)
    && (receipt.origin === 'plc' || receipt.origin === 'scan' || receipt.configId === configs[0]?.config_id)
    ? { kind: 'committed', jobId: receipt.jobId, audioId: receipt.audioDataId, configId: receipt.configId }
    : receipt?.partialReviewAvailable ? partialCaptureScope(receipt, configs) : null;
  return { available: status?.capabilities?.imported_audio_analysis === true && canSelectSource,
    superseded, clipAvailable: status?.capabilities?.imported_audio_clip_playback === true, recording,
    recordedAvailable: status?.capabilities?.record_review === true && canSelectSource && recording !== null };
}

export function TestPage(props: TestPageProps) {
  const [localSelection, setLocalSelection] = useState<TestConfigChoice[]>([]);
  const configs = props.selectedConfigs ?? localSelection;
  const imported = useImportedAudio(importedAudioOptions(props.status, props.capture, props.controlsEnabled ?? true, configs, props.factory, props.developFactory?.locked));
  return <TestPageContent {...props} selectedConfigs={configs} setSelectedConfigs={props.setSelectedConfigs ?? setLocalSelection} imported={imported} />;
}

function TestPageContent({ status, selectedConfigs: configs, setSelectedConfigs, capture, factory, developFactory, workorder = emptyWorkorder, setWorkorder,
  controlsEnabled = true, onImportDialogChange, imported, selectionPersistence, onReturnRecovered, standbyObservation, historyCache,
  developPlayback, developPlaybackAvailable, onDevelopPhaseChange,
  dashboardCache, stationDashboard, runHistoryStateCache, statisticsCache,
  historicalSelection: liftedHistoricalSelection, setHistoricalSelection: liftedSetHistoricalSelection, onStaleSelection,
  historyFollowsLatest: liftedHistoryFollowsLatest, setHistoryFollowsLatest: liftedSetHistoryFollowsLatest,
  historyEpoch: liftedHistoryEpoch, setHistoryEpoch: liftedSetHistoryEpoch,
  statisticsRevision: liftedStatisticsRevision, setStatisticsRevision: liftedSetStatisticsRevision,
  liveHandoff: liftedLiveHandoff, setLiveHandoff: liftedSetLiveHandoff,
  developCaptureSession: liftedDevelopCaptureSession, pinnedLiveRunId: liftedPinnedLiveRunId, setPinnedLiveRunId: liftedSetPinnedLiveRunId,
}: TestPageProps & {
    selectedConfigs: TestConfigChoice[]; setSelectedConfigs: Dispatch<SetStateAction<TestConfigChoice[]>>;
    imported: ReturnType<typeof useImportedAudio>;
    onReturnRecovered?: () => void;
    historyCache?: HistoricalAnalysisCache;
    stationDashboard?: (configId: string | undefined) => StationDashboard;
  }) {
  const resultsArea = useRef<HTMLDivElement>(null);
  const primaryConfig = configs[0];
  const developSchema = status?.database?.schema === 'develop';
  const developRecording = developSchema && status?.capabilities?.develop_manual_recording === true;
  const developRecordingAnalysis = developRecording && status?.capabilities?.develop_record_analysis === true;
  const historyConfigIds = configs.map(config => config.config_id);
  const configNames = new Map(configs.map(config => [config.config_id, config.config_name]));
  const [localPinnedLiveRunId, setLocalPinnedLiveRunId] = useState<string | null>(null);
  const pinnedLiveRunId = liftedPinnedLiveRunId !== undefined ? liftedPinnedLiveRunId : localPinnedLiveRunId;
  const setPinnedLiveRunId = liftedSetPinnedLiveRunId ?? setLocalPinnedLiveRunId;
  const [localHistoricalSelection, setLocalHistoricalSelection] = useState<HistoricalDashboardSelection | null>(null);
  const [localHistoryFollowsLatest, setLocalHistoryFollowsLatest] = useState(true);
  const [localHistoryEpoch, setLocalHistoryEpoch] = useState(0);
  const historicalSelection = liftedHistoricalSelection !== undefined ? liftedHistoricalSelection : localHistoricalSelection;
  const setHistoricalSelection = liftedSetHistoricalSelection ?? setLocalHistoricalSelection;
  const historyFollowsLatest = liftedHistoryFollowsLatest !== undefined ? liftedHistoryFollowsLatest : localHistoryFollowsLatest;
  const setHistoryFollowsLatest = liftedSetHistoryFollowsLatest ?? setLocalHistoryFollowsLatest;
  const historyEpoch = liftedHistoryEpoch !== undefined ? liftedHistoryEpoch : localHistoryEpoch;
  const setHistoryEpoch = liftedSetHistoryEpoch ?? setLocalHistoryEpoch;
  const historicalDashboard = developSchema && status?.capabilities?.develop_historical_dashboard === true;
  const shownHistory = historicalDashboard && historicalSelection && historyConfigIds.includes(historicalSelection.configId)
    ? historicalSelection : null;
  const importConfigs = configs.filter(config => /^[1-9]\d*$/.test(config.config_id));
  const recording = status?.capabilities?.recording === true;
  const manualAvailable = status?.capabilities?.manual_capture === true && capture !== undefined;
  const scanAvailable = status?.capabilities?.scan_trigger === true && typeof capture?.startScan === 'function';
  const analysisAvailable = status?.capabilities?.record_analysis === true;
  const livePreviewAvailable = status?.capabilities?.live_preview === true;
  const plcSnapshot = factory?.confirmed ? factory.snapshot : null;
  const matchedPlcCapture = !!plcSnapshot && capture?.state.origin === 'plc'
    && capture.state.jobId === plcSnapshot.job_id && capture.state.configId === plcSnapshot.config_id;
  const awaitingPlcJob = plcSnapshot ? (plcSnapshot.job_id
    ? (plcSnapshot.plc_active === true ? !matchedPlcCapture : capture?.waitingForFactoryJob ?? !matchedPlcCapture)
    : isFactoryRunActive(plcSnapshot)) : false;
  const liveJob = controlsEnabled && livePreviewAvailable && !awaitingPlcJob && capture?.state.phase === 'capturing' ? capture.state.jobId : null;
  const externallyRouted = capture?.state.origin === 'plc' || capture?.state.origin === 'scan';
  const recordingConfigId = externallyRouted ? capture.state.configId : primaryConfig?.config_id;
  const analyzedCapture = !awaitingPlcJob && capture?.state.phase === 'record_committed' ? capture.state : null;
  const stoppedCapture = !awaitingPlcJob ? partialCaptureScope(capture?.state, configs) : null;
  const partial = capture?.state.partialAnalysis ? stoppedCapture : null;
  const analysis = useRecordingAnalysis({ enabled: analysisAvailable && controlsEnabled, jobId: partial?.jobId ?? analyzedCapture?.jobId ?? null,
    audioId: analyzedCapture?.audioDataId ?? null, configId: partial?.configId ?? recordingConfigId ?? undefined, partial });
  const judgmentSupported = status?.capabilities?.manual_judgment === true;
  const judgmentAvailable = judgmentSupported && (analysis.status?.phase === 'complete' || analysis.status?.phase === 'failed');
  const judgment = useRecordingJudgment(analyzedCapture?.jobId ?? null, analyzedCapture?.audioDataId ?? null, judgmentAvailable);
  const storedJudgment = judgment.state?.phase === 'ready' ? judgment.state.value : null;
  const statisticsAvailable = !developSchema || status?.capabilities?.develop_today_statistics === true;
  const statisticsCanRefresh = statisticsAvailable && (developSchema ? status?.database?.ready === true : recordingIdle(status));
  const configReadsAvailable = status?.database?.ready === true && recordingIdle(status);
  const importSupported = status?.capabilities?.imported_audio_analysis === true;
  const canImport = imported.available;
  const importDialogOpen = imported.dialog !== null;
  useEffect(() => {
    if (!importDialogOpen) return;
    onImportDialogChange?.(true);
    return () => onImportDialogChange?.(false);
  }, [importDialogOpen, onImportDialogChange]);
  const factoryLocked = factory?.locked === true || developFactory?.locked === true;
  const canStartDevelopLocal = !factoryLocked || developFactory?.permitsLocalCapture === true;
  const [localLiveHandoff, setLocalLiveHandoff] = useState<LiveHandoffState>(null);
  const liveHandoff = liftedLiveHandoff !== undefined ? liftedLiveHandoff : localLiveHandoff;
  const setLiveHandoff = liftedSetLiveHandoff ?? setLocalLiveHandoff;
  const [localStatisticsRevision, setLocalStatisticsRevision] = useState(0);
  const statisticsRevision = liftedStatisticsRevision !== undefined ? liftedStatisticsRevision : localStatisticsRevision;
  const setStatisticsRevision = liftedSetStatisticsRevision ?? setLocalStatisticsRevision;
  const frozenDashboard = !awaitingPlcJob && capture?.state.configId === recordingConfigId
    ? capture?.state.dashboard : null;
  const analysisHasDashboard = analysis.status?.phase === 'complete' && !!analysis.status.result.dashboard;
  const factoryAllowsManual = !developFactory?.locked && (factory?.permitsManualStart?.(primaryConfig?.config_id) ?? !factoryLocked);
  const manualDuringArm = !!plcSnapshot?.arm_id && factoryAllowsManual;
  const armConfigIds = configs.map(config => config.config_id);
  const verifyConfigGeneration = status?.capabilities?.config_delete === true;
  const configGenerations = () => Object.fromEntries(configs.map(config => [config.config_id, config.config_generation ?? null]));
  const scanArmId = () => factory ? factory.scanArmId?.(armConfigIds) : null;
  const localEntryReady = controlsEnabled && configReadsAvailable && capture && !capture.blocked && !importDialogOpen && !awaitingPlcJob;
  const workorderEnabled = developRecording
    ? controlsEnabled && status?.database?.ready === true && canStartDevelopLocal
    : localEntryReady && (manualAvailable && factoryAllowsManual || scanAvailable && scanArmId() !== undefined);
  const canStart = localEntryReady && manualAvailable && factoryAllowsManual && primaryConfig !== undefined
    && /^[1-9]\d*$/.test(primaryConfig.config_id) && judgment.state?.phase !== 'saving';
  const canScan = localEntryReady && scanAvailable && validFactorySelection(armConfigIds) && judgment.state?.phase !== 'saving';
  const developScan = developRecording && status?.capabilities?.develop_scan_trigger === true;
  const developLivePreviewCapable = status?.capabilities?.develop_live_preview === true;
  const liftedSessionActive = liftedDevelopCaptureSession !== undefined;
  const historyFollowsLatestRef = useRef(historyFollowsLatest);
  historyFollowsLatestRef.current = historyFollowsLatest;
  const livePreviewCapableRef = useRef(developLivePreviewCapable);
  livePreviewCapableRef.current = developLivePreviewCapable;
  const handleDevelopLive = useCallback((recording: { captureId: string; runId: string; configId: string } | null) => {
    setLiveHandoff(previous => {
      if (recording) {
        if (previous?.mode === 'live' && previous.captureId === recording.captureId
          && previous.runId === recording.runId && previous.configId === recording.configId) {
          return previous;
        }
        return { captureId: recording.captureId, runId: recording.runId, configId: recording.configId, mode: 'live' };
      }
      if (!previous) return null;
      if (previous.mode === 'settling') return previous;
      return historyFollowsLatestRef.current && livePreviewCapableRef.current
        ? { ...previous, mode: 'settling' }
        : null;
    });
  }, [setLiveHandoff]);
  const handleDevelopTerminal = useCallback((info?: { runId?: string; phase?: string }) => {
    setStatisticsRevision(value => value + 1);
    setHistoryEpoch(epoch => epoch + 1);
    if (info?.runId && info.phase && info.phase !== 'succeeded' && info.phase !== 'saved') {
      setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === info.runId ? null : cur));
    }
  }, [setStatisticsRevision, setHistoryEpoch, setLiveHandoff]);
  const localDevelopCaptureSession = useDevelopCaptureSession({
    enabled: developRecording && !liftedSessionActive,
    configs, controlsEnabled, available: status?.database?.ready === true && canStartDevelopLocal,
    analysisSupported: developRecordingAnalysis,
    pinnedRunId: pinnedLiveRunId,
    onPendingRunResolved: (tempKey, runId) => setPinnedLiveRunId(current => current === tempKey ? runId : current),
    historyEpoch,
    factoryStations: developFactory?.view.confirmed ? developFactory.view.snapshot?.stations : undefined,
    onLiveRun: liftedSessionActive ? undefined : handleDevelopLive,
    onTerminalObservation: handleDevelopTerminal,
    onPhaseChange: onDevelopPhaseChange,
  });
  const developCaptureSession = liftedDevelopCaptureSession ?? localDevelopCaptureSession;
  const settlingLiveRun = liveHandoff?.mode === 'settling' ? liveHandoff : null;
  useEffect(() => {
    if (liftedSessionActive) return;
    if (!historyFollowsLatest && settlingLiveRun) {
      setLiveHandoff(cur => (cur?.mode === 'settling' ? null : cur));
    }
  }, [liftedSessionActive, historyFollowsLatest, settlingLiveRun, setLiveHandoff]);
  useEffect(() => {
    if (liftedSessionActive || !settlingLiveRun) return;
    const settlingId = settlingLiveRun.runId;
    const timer = window.setTimeout(() => {
      setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === settlingId ? null : cur));
    }, 30_000);
    return () => window.clearTimeout(timer);
  }, [liftedSessionActive, settlingLiveRun, setLiveHandoff]);
  useEffect(() => {
    if (liftedSessionActive || !settlingLiveRun || !shownHistory || shownHistory.runId !== settlingLiveRun.runId) return;
    if (!historyCache || !historicalDashboard || !controlsEnabled || status?.database?.ready !== true) {
      setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === settlingLiveRun.runId ? null : cur));
      return;
    }
    if (historyCache.peek(shownHistory)) {
      setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === shownHistory.runId ? null : cur));
      return;
    }
    let active = true;
    void historyCache.read(shownHistory, () => active)
      .then(() => {
        if (active) setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === shownHistory.runId ? null : cur));
      })
      .catch(() => {
        if (active) setLiveHandoff(cur => (cur?.mode === 'settling' && cur.runId === shownHistory.runId ? null : cur));
      });
    return () => { active = false; };
  }, [liftedSessionActive, settlingLiveRun, shownHistory, historyCache, historicalDashboard, controlsEnabled, status?.database?.ready, setLiveHandoff]);
  const { liveRuns, targetLive, activeDevelopLive } = resolveDevelopLive(developCaptureSession, historyConfigIds, historyFollowsLatest,
    pinnedLiveRunId, liveHandoff, shownHistory, controlsEnabled && developLivePreviewCapable);
  const standaloneLayouts = useStationDashboards({
    status, configs: stationDashboard ? undefined : configs, cache: dashboardCache,
    liveId: activeDevelopLive?.configId, historyId: shownHistory?.configId,
    controlsEnabled, captureBlocked: !!capture?.blocked, factoryLocked, visible: true,
  });
  const resolveStationDashboard = stationDashboard ?? standaloneLayouts.resolveStationDashboard;
  const idleDashboard = resolveStationDashboard(primaryConfig?.config_id);
  const liveDashboard = resolveStationDashboard(activeDevelopLive?.configId);
  const requestedDashboard = (analyzedCapture || partial) && frozenDashboard ? frozenDashboard : idleDashboard.dashboard;
  const clearLivePin = useCallback(() => {
    setPinnedLiveRunId(null);
    developCaptureSession.setFocusedRun(null);
  }, [setPinnedLiveRunId, developCaptureSession.setFocusedRun]);
  function selectPendingRun(runId: string, head: boolean) {
    setHistoricalSelection(null);
    setHistoryFollowsLatest(head);
    setPinnedLiveRunId(head ? null : runId);
    if (!runId.startsWith('pending:')) developCaptureSession.setFocusedRun(runId);
  }
  const developLayoutUnresolved = developSchema && !!primaryConfig && !requestedDashboard && !analysisHasDashboard
    && !imported.review?.dashboard && !liveJob && !activeDevelopLive;
  const scanSending = useRef(false);
  const [scanError, setScanError] = useState('');
  function scanBarcode(event: KeyboardEvent<HTMLInputElement>) {
    if ((!canScan && !developScan) || event.key !== 'Enter' || event.repeat || event.nativeEvent.isComposing || event.keyCode === 229
      || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || event.defaultPrevented
      || document.activeElement !== event.currentTarget || event.currentTarget.disabled || event.currentTarget.readOnly) return;
    const barcode = event.currentTarget.value.trim();
    if (developScan) {
      if (!barcode || !workorderEnabled || importDialogOpen || scanSending.current) return;
      event.preventDefault();
      const config = configs.length === 1 ? configs[0] : null;
      if (!config) { setScanError('扫码录音前请选择一个配置。'); return; }
      scanSending.current = true;
      setScanError('');
      const model = workorder.product_model.trim();
      const order = model ? { sn: barcode, model } : { sn: barcode };
      const pendingTempKey = developCaptureSession.registerPendingIntent(config.config_id, order, 'SCANNER');
      void invoke<unknown>('develop.capture_scan', {
        config_id: config.config_id,
        config_generation: config.config_generation ?? null,
        scan_id: crypto.randomUUID(),
        workorder: order,
      }).then(receipt => developCaptureSession.adoptScanReceipt(pendingTempKey, receipt)).catch(error => {
        developCaptureSession.rejectPendingIntent(pendingTempKey);
        setScanError(errorMessage(error));
      }).finally(() => {
        scanSending.current = false;
        developCaptureSession.wakeCapture(120);
      });
      return;
    }
    if (!canScan || !capture) return;
    const armId = scanArmId();
    if (!barcode || armId === undefined) return;
    event.preventDefault();
    const order = { barcode, product_model: workorder.product_model.trim() };
    imported.discard();
    const previous = armId ? factory?.job ?? undefined : undefined;
    if (verifyConfigGeneration) void capture.startScan(armConfigIds, order, armId, previous, configGenerations());
    else void capture.startScan(armConfigIds, order, armId, previous);
  }
  const canJudge = controlsEnabled && configReadsAvailable && storedJudgment !== null && !importDialogOpen && !imported.review && !factoryLocked;
  const partialReview = stoppedCapture !== null && capture?.state.partialReviewAvailable === true;
  const recordReviewAction = status?.capabilities?.record_review === true && !imported.review
    && (partialReview || (analyzedCapture?.jobId && analyzedCapture.audioDataId))
    ? <button type="button" className="secondary compact" data-testid={partialReview ? 'partial-review-open' : undefined}
      disabled={!imported.canOpenRecorded || judgment.state?.phase === 'saving'}
      onClick={() => void imported.openRecorded()}>框选分析</button> : undefined;
  const analyzingImport = imported.analyzing && !imported.review?.recordingKind;
  const canArm = controlsEnabled && configReadsAvailable && !capture?.blocked && !importDialogOpen && !analyzingImport && judgment.state?.phase !== 'saving';
  const showPlcWorkorder = factory?.locked === true && (factory.snapshot?.plc_active === undefined || plcSnapshot?.plc_active === true);
  const plcOrder = showPlcWorkorder ? plcSnapshot?.workorder : null;
  const shownWorkorder = !showPlcWorkorder ? workorder : plcOrder ? { barcode: plcOrder.sn, product_model: plcOrder.model } : emptyWorkorder;
  // Do not collapse while the operator is still adding a second selection.
  const [statistics, setStatistics] = useState<TodayStatistics | null>(() => statisticsCache?.current ?? null);
  const [statisticsError, setStatisticsError] = useState('');
  const statisticsInFlight = useRef(false);
  const statisticsQueued = useRef(false);
  const statisticsRefresh = useRef<() => void>(() => {});
  const confirmedLabel = judgment.state?.confirmation;
  const recordedBarcode = analyzedCapture?.origin === 'plc' ? null : analyzedCapture?.recordedBarcode;
  useEffect(() => {
    if (!confirmedLabel || recordedBarcode == null) return;
    setWorkorder?.(current => current.barcode.trim() === recordedBarcode ? { ...current, barcode: '' } : current);
  }, [confirmedLabel, recordedBarcode, setWorkorder]);
  const labeledRecording = storedJudgment?.label ? analyzedCapture?.audioDataId : null;
  useEffect(() => {
    if (labeledRecording) setStatisticsRevision(value => value + 1);
  }, [labeledRecording, storedJudgment?.label]);
  useEffect(() => {
    let active = true;
    if (!statisticsCanRefresh) {
      statisticsRefresh.current = () => {};
      statisticsQueued.current = false;
      return () => { active = false; };
    }
    const refresh = () => {
      if (statisticsInFlight.current) { statisticsQueued.current = true; return; }
      statisticsInFlight.current = true;
      void invoke<{ available?: boolean; reason?: string; total: number; ok: number; ng: number; abnormal?: number }>('test.today_statistics')
      .then(value => {
        if (!active) return;
        if (developSchema) {
          if (value?.available === false && value.reason === 'database_missing') throw new Error('未找到运行数据库。');
          const numbers = [value?.total, value?.ok, value?.ng, value?.abnormal];
          if (value?.available !== true || numbers.some(number => !Number.isSafeInteger(number) || (number as number) < 0)
            || value.total !== value.ok + value.ng + (value.abnormal as number)) throw new Error('今日统计回执无效。');
        }
        if (statisticsCache) statisticsCache.current = value;
        setStatistics(value); setStatisticsError('');
      })
      .catch(err => {
        if (!active) return;
        const message = errorMessage(err);
        if (message.includes('已取消')) return;
        if (!statisticsCache?.current) setStatistics(null);
        setStatisticsError(message);
      })
      .finally(() => {
        statisticsInFlight.current = false;
        if (statisticsQueued.current) { statisticsQueued.current = false; statisticsRefresh.current(); }
      });
      // The backend reader has a finite deadline, but a slow OS open can last
      // longer. Do not queue a new periodic scan before this call settles.
    };
    statisticsRefresh.current = refresh;
    void refresh();
    const timer = window.setInterval(refresh, 30_000);
    return () => {
      active = false;
      window.clearInterval(timer);
      if (statisticsRefresh.current === refresh) statisticsRefresh.current = () => {};
    };
  }, [statisticsRevision, statisticsCanRefresh, developSchema, statisticsCache]);
  const manualWorkorderFields = <>
    {plcOrder && factoryLocked && <p className="disabled-hint">PLC 工单</p>}
    <label>条码 SN<input disabled={!workorderEnabled} value={shownWorkorder.barcode} placeholder="请输入条码"
      aria-describedby={scanAvailable ? 'scan-trigger-help' : undefined} onKeyDown={scanBarcode}
      title={developScan ? '选择一个启用扫码触发的配置后，在条码框按回车录音' : undefined}
      onChange={event => { const barcode = event.target.value; setWorkorder?.(previous => ({ ...previous, barcode })); }} /></label>
    {scanAvailable && <p id="scan-trigger-help" className="disabled-hint">扫码结束在条码框回车，使用首个开启扫码触发的所选配置。</p>}
    {developScan && scanError && <span role="alert" className="inline-pill-hint error" title={scanError}>{scanError}</span>}
    <label>产品型号<input disabled={!workorderEnabled} value={shownWorkorder.product_model} placeholder="请输入产品型号" onChange={event => { const product_model = event.target.value; setWorkorder?.(previous => ({ ...previous, product_model })); }} /></label>
  </>;
  return <><div className={`legacy-test-layout${developSchema ? ' develop-test-layout' : ''}`} inert={importDialogOpen}><div className="legacy-test-left">
    <section className="panel legacy-card test-workorder-panel"><h2>{developSchema ? '工单' : '工单输入'}</h2><div className="workorder-form">
      {developSchema && <DevelopPlcStandby selected={configs} observation={standbyObservation}
        supported={status?.capabilities?.develop_plc_standby === true}
        available={controlsEnabled && status?.database?.ready === true && !factoryLocked}
        activeStations={developFactory?.view.confirmed ? developFactory.view.snapshot?.stations : undefined} />}
      {developSchema && !configs.length && <p className="disabled-hint">请在配置中选择使用配置。</p>}
      {developSchema ? (developRecording || manualAvailable || scanAvailable) &&
        <details className="develop-workorder-disclosure"><summary>手动工单输入</summary>
          <div className="develop-workorder-fields">{manualWorkorderFields}</div></details>
        : manualWorkorderFields}
      {!developSchema && <div className="workorder-config"><span>配置选择</span>
        <TestConfigSelector canLookup={controlsEnabled && configReadsAvailable && !factoryLocked}
          selected={configs} setSelected={setSelectedConfigs} persistence={selectionPersistence} /></div>}
    </div></section>
    <section className="panel legacy-card control-panel">
      {developRecording ? <DevelopManualRecorder configs={configs} workorder={workorder} controlsEnabled={controlsEnabled}
        captureRecoveryAvailable={!factoryLocked}
        session={developCaptureSession}
        available={status?.database?.ready === true && canStartDevelopLocal} /> : <>
      <div className="panel-heading"><h2>控制面板</h2><span className="status-badge" role="status">{awaitingPlcJob ? '准备录音' : capture ? capturePhaseLabels[capture.state.phase] : recording ? '状态待确认' : '不可用'}</span></div>
      <div className="control-buttons">
        <button type="button" className="primary" disabled={!canStart} onClick={() => {
          if (canStart && factory?.permitsManualStart?.(primaryConfig.config_id) !== false) {
            imported.discard();
            const order = { barcode: workorder.barcode.trim(), product_model: workorder.product_model.trim() };
            if (verifyConfigGeneration) void capture.start(primaryConfig.config_id, order, manualDuringArm ? factory?.job ?? undefined : undefined,
              primaryConfig.config_generation ?? null);
            else if (manualDuringArm && factory?.job) void capture.start(primaryConfig.config_id, order, factory.job);
            else void capture.start(primaryConfig.config_id, order);
          }
        }}>{capture ? '▷ 手动开始' : '▷ 自动开始'}</button>
        <button type="button" className="secondary" disabled={!capture || !controlsEnabled || !capture.canStop || awaitingPlcJob} onClick={() => void capture?.stop()}>□ 停止测试</button>
      </div>
      </>}
      {!awaitingPlcJob && capture?.state.origin === 'scan' && capture.state.configId && <p role="status" aria-label="扫码录音配置" className="disabled-hint">
        扫码录音 · {configs.find(config => config.config_id === capture.state.configId)?.config_name ?? `配置 ID ${capture.state.configId}`}
      </p>}
      {capture && !awaitingPlcJob && <ManualCaptureNotice capture={capture} controlsEnabled={controlsEnabled} />}
      {!developSchema && factory && (factory.available || factory.snapshot?.arm_id) &&
        <FactoryControls factory={factory} configs={configs} canArm={canArm} controlsEnabled={controlsEnabled} onArm={configIds => {
          if (imported.review?.recordingKind) imported.discard();
          const selection = configIds.length === 1 ? configIds[0] : configIds;
          if (verifyConfigGeneration) void factory.arm(selection, configGenerations());
          else void factory.arm(selection);
        }} />}
      {!developSchema && <div className="control-buttons">
        <button type="button" className="secondary" disabled={!canJudge || (storedJudgment.source === 'manual' && storedJudgment.label === 'OK')}
          onClick={() => { if (canJudge) void judgment.submit('OK'); }}>√ 手工合格</button>
        <button type="button" className="secondary" disabled={!canJudge || (storedJudgment.source === 'manual' && storedJudgment.label === 'NG')}
          onClick={() => { if (canJudge) void judgment.submit('NG'); }}>× 手工不合格</button>
      </div>}
      {!developSchema && judgment.state && !imported.review && <JudgmentNotice judgment={judgment} controlsEnabled={controlsEnabled} />}
      {!developSchema && <button type="button" className="secondary full" disabled={!canImport || importConfigs.length === 0 || imported.analyzing}
        title={canImport && importConfigs.length === 0 ? '请先选择一个配置' : undefined} onClick={() => imported.openImport(importConfigs)}>导入音频分析</button>}
      {imported.review?.recordingKind && <button type="button" className="secondary full" onClick={() => {
        imported.discard();
        if (imported.review?.recordingKind === 'recovered_partial') onReturnRecovered?.();
      }}>
        {imported.review.recordingKind === 'recovered_partial' ? '返回数据管理'
          : imported.review.recordingKind === 'partial' ? '返回原早停分析' : '返回原分析'}
      </button>}
      {imported.review && !imported.review.recordingKind && <div className="control-buttons">
        <button type="button" className="secondary" disabled={!canImport || imported.analyzing} onClick={imported.openReanalysis}>重新分析</button>
        <button type="button" className="secondary" onClick={imported.discard}>{imported.analyzing ? '取消分析' : '关闭导入结果'}</button>
      </div>}
      {status?.capabilities?.config_check && <SavedConfigCheck key={configReadsAvailable ? primaryConfig?.config_id : 'unavailable'} config={primaryConfig} available={configReadsAvailable} />}
    </section>
    <section className="panel legacy-card"><div className="panel-heading"><h2>今日数据统计</h2>{statisticsError ? <span className="inline-pill-hint error" role="alert" title={`读取失败：${statisticsError}`}>读取失败：{statisticsError}</span> : statisticsAvailable && !statisticsCanRefresh ? <span className="inline-pill-hint" title="录音状态未确认或测试进行中，统计刷新已暂停。">刷新已暂停</span> : null}<button className="secondary compact" disabled={!statisticsCanRefresh} onClick={() => setStatisticsRevision(value => value + 1)}>刷新</button></div><div className="legacy-statistics"><span style={developSchema ? { gridColumn:'auto' } : undefined}>今日总测试数：<strong>{statistics?.total ?? '—'}</strong></span>{developSchema && <span>录制异常数：<strong>{statistics?.abnormal ?? '—'}</strong></span>}<span>OK数：<strong>{statistics?.ok ?? '—'}</strong></span><span>NG数：<strong>{statistics?.ng ?? '—'}</strong></span></div></section>
    <VideoPreview />
  </div>{developSchema && <DevelopRunHistory key={JSON.stringify(historyConfigIds)} configIds={historyConfigIds} activityRevision={historyEpoch}
    supported={status?.capabilities?.develop_run_history === true}
    manualJudgmentSupported={status?.capabilities?.develop_manual_judgment === true}
    captureRecoverySupported={status?.capabilities?.develop_capture_recovery === true}
    configNames={configNames} liveRuns={liveRuns} liveRunActive={developCaptureSession.anyActive}
    pinnedLiveRunId={pinnedLiveRunId} onSelectPendingRun={selectPendingRun} onClearLivePin={clearLivePin}
    onHistorySettled={developCaptureSession.ackHistorySettled}
    historyCache={historyCache}
    stateCache={runHistoryStateCache}
    playback={developPlayback}
    playbackAvailable={controlsEnabled && status?.database?.ready === true && !developCaptureSession.anyActive && developPlaybackAvailable === true}
    openedDashboardRunId={shownHistory?.runId} onDashboardSelection={historicalDashboard ? setHistoricalSelection : undefined}
    onFollowLatestChange={setHistoryFollowsLatest}
    onJudgmentSettled={() => {
      setStatisticsRevision(value => value + 1);
    }}
    available={controlsEnabled && status?.database?.ready === true} />}
    <FloatingChartBoundary.Provider value={resultsArea}>
    <div className="legacy-dashboard" ref={resultsArea}>{!developSchema && <div className="notice compact-notice"><span>i</span><div>{manualAvailable
    ? factory?.available ? <strong>支持手动录音和 PLC 自动检测</strong>
      : <><strong>{analysisAvailable ? '支持手动录音和录音后分析' : '支持手动录音'}</strong>
        <p>{analysisAvailable ? 'PLC 控制尚未接入。' : '实时分析及 PLC 控制尚未接入。'}</p></>
    : importSupported ? <strong>支持导入音频分析</strong>
      : <><strong>检测功能尚未接入</strong><p>录音、实时分析及 PLC 控制当前不可用，请继续使用原版程序执行产线检测。</p></>}</div></div>}
    {activeDevelopLive && (!shownHistory || historyFollowsLatest) ? <LiveRecordingDashboard key={activeDevelopLive.captureId} jobId={activeDevelopLive.captureId}
      configId={activeDevelopLive.configId}
      dashboard={liveDashboard.dashboard} layoutStatus={liveDashboard.status} develop />
    : targetLive && (historyFollowsLatest || !shownHistory) ? <LiveRunStatusPanel run={targetLive} configName={configNames?.get(targetLive.configId)} />
    : shownHistory ? <HistoricalAnalysisDashboard selection={shownHistory} cache={historyCache}
      fallbackLayout={resolveStationDashboard(shownHistory.configId).dashboard?.layout}
      available={controlsEnabled && status?.database?.ready === true}
      onStaleSelection={onStaleSelection} />
    : developLayoutUnresolved ? <div className="panel legacy-card" role={idleDashboard.error ? 'alert' : 'status'}>
      {idleDashboard.error ? `无法读取已保存的结果布局：${idleDashboard.error}`
        : !isFactoryConfigId(primaryConfig?.config_id) ? '所选配置编号无效，无法读取结果布局。'
          : !layoutReadSupported(status) ? '当前后端尚未提供结果布局读取。'
          : idleDashboard.status === 'disabled' ? '当前暂缓读取结果布局。' : '正在读取已保存的结果布局…'}
    </div> : liveJob && recordingConfigId ? <LiveRecordingDashboard key={`${liveJob}:${recordingConfigId}`} jobId={liveJob} configId={recordingConfigId} dashboard={frozenDashboard} />
      : <AnalysisDashboard analysis={analysis} judgment={storedJudgment} judgmentPending={judgmentSupported && storedJudgment === null}
        imported={imported.review} recordReviewAction={recordReviewAction} dashboard={requestedDashboard}
        developDefault={developSchema} resetKey={primaryConfig?.config_id} />}
    </div></FloatingChartBoundary.Provider>
  </div>
    {importDialogOpen && <ImportedAudioDialog editor={imported} configs={importConfigs} available={canImport} />}
  </>;
}

function factoryResultText(result: FactoryResult) {
  const outcome = result.outcome === 'error' ? `检测未完成${result.error_code ? ` · ${result.error_code}` : ''}` : result.outcome.toUpperCase();
  return `${outcome}${result.audio_data_id ? ` · 录音记录 ${result.audio_data_id}` : ''}`;
}

function FactoryControls({ factory, configs, canArm, controlsEnabled, onArm }: {
  factory: FactoryController; configs: TestConfigChoice[]; canArm: boolean; controlsEnabled: boolean; onArm: (configIds: string[]) => void;
}) {
  const configIds = configs.map(config => config.config_id);
  const snapshot = factory.confirmed ? factory.snapshot : null;
  const lastResult = snapshot?.last_result;
  const stations = snapshot?.stations ?? [];
  const multiple = stations.length > 1;
  const validConfigs = validFactorySelection(configIds);
  const supportedSelection = configIds.length === 1 || snapshot?.config_ids !== undefined;
  const activeRun = isFactoryRunActive(snapshot);
  const idleRows = factory.idleStations;
  const matchesSelection = idleRows?.length === configIds.length
    && idleRows.every((row, index) => row.config_id === configIds[index]);
  const showIdleStations = !factory.snapshot?.arm_id && validConfigs;
  return <div className="factory-controls">
    <p role="status" aria-label="PLC 工厂状态">{factory.label}{multiple ? ` · ${stations.length} 个工位` : snapshot?.station && ` · ${snapshot.station}`}
      {!multiple && snapshot?.config_id && !configIds.includes(snapshot.config_id) && ` · 配置 ID ${snapshot.config_id}`}</p>
    <div className="control-buttons">
      {factory.snapshot?.arm_id ? <button type="button" className="secondary" disabled={!controlsEnabled || !factory.canDisarm}
        onClick={factory.disarm}>停止 PLC 监听</button>
        : <button type="button" className="secondary" disabled={!factory.canArm || !canArm || !validConfigs || !supportedSelection}
          title={!validConfigs ? '请选择已保存的检测配置' : !supportedSelection ? '当前后端仅支持监听一个检测配置' : undefined}
          onClick={() => onArm(configIds)}>启动 PLC 监听</button>}
      {factory.statusError && <button type="button" className="secondary compact" disabled={!controlsEnabled}
        onClick={() => void factory.refresh()}>核对 PLC 状态</button>}
    </div>
    {snapshot?.detail && <p className="disabled-hint">{snapshot.detail}</p>}
    {factory.statusError && <p className="statistics-error" role="status">{factory.statusError}</p>}
    {factory.commandError && <p className="statistics-error" role="alert">{factory.commandError}</p>}
    {showIdleStations && <>
      <ul className="factory-stations" aria-label="所选配置的 PLC 待机连接" title="工位绑定以最近一次核对为准">{configs.map((config, index) => {
        const row = matchesSelection ? idleRows?.[index] : undefined;
        return <li key={config.config_id}><p><strong>{config.config_name || `配置 ID ${config.config_id}`}</strong>
          {row?.station && ` · ${row.station}`}{row?.plc_id && !row.station && ` · PLC ${row.plc_id}`}
        </p><p>{idleStationLabels[row?.phase ?? 'unchecked']}</p></li>;
      })}</ul>
      <button type="button" className="secondary compact" disabled={!controlsEnabled}
        onClick={factory.recheckIdleSelection}>核对所选工位连接</button>
    </>}
    {multiple ? <ul className="factory-stations" aria-label="PLC 工位状态">{stations.map(station => {
      const highlighted = snapshot?.plc_id === station.plc_id && Boolean(snapshot.job_id || snapshot.workorder);
      return <li key={station.plc_id} aria-current={highlighted || undefined}>
        <p><strong>{station.station}</strong> · 配置 ID {station.config_id}{highlighted && ` · ${activeRun ? '当前任务' : '最近任务'}`}</p>
        <p>{factoryPhaseLabels[station.phase]}{station.detail && ` · ${station.detail}`}</p>
        {station.last_result && <p>最近 PLC 结果 {factoryResultText(station.last_result)}</p>}
      </li>;
    })}</ul> : lastResult && <p>最近 PLC 结果 {factoryResultText(lastResult)}</p>}
  </div>;
}

function JudgmentNotice({ judgment, controlsEnabled }: {
  judgment: ReturnType<typeof useRecordingJudgment>; controlsEnabled: boolean;
}) {
  const state = judgment.state;
  if (!state) return null;
  const needsCheck = state.phase === 'unknown' || state.phase === 'unavailable';
  if (!needsCheck && !state.detail && !state.confirmation && state.phase !== 'saving' && state.phase !== 'checking') return null;
  return <div className="manual-capture-notice judgment-notice">
    {state.phase === 'saving' && <p role="status">正在保存人工判定…</p>}
    {state.phase === 'checking' && <p role="status">正在核对判定结果…</p>}
    {state.confirmation && <p role="status">人工判定已保存</p>}
    {state.detail && state.phase !== 'checking' && <p className="statistics-error" role="alert">{
      state.phase === 'unknown' ? '判定结果待核对' : state.phase === 'unavailable' ? '无法读取判定' : '人工判定未完成'
    }：{state.detail}</p>}
    {needsCheck && <button type="button" className="secondary compact" disabled={!controlsEnabled} onClick={judgment.refresh}>核对判定结果</button>}
  </div>;
}

function ManualCaptureNotice({ capture, controlsEnabled }: { capture: ManualCapture; controlsEnabled: boolean }) {
  const { state, querying } = capture;
  const recovery = state.phase === 'recovery_pending';
  const commitPending = state.phase === 'commit_pending';
  const unknown = state.phase === 'unknown';
  const scanReceipt = state.phase === 'scan_receipt';
  const needsCheck = unknown || recovery || commitPending || scanReceipt;
  const needsAttention = needsCheck || state.phase === 'failed';
  const monitor = state.jobId && !unknown ? state.monitor : null;
  const livePcm = state.livePcm;
  const rawPcm = state.rawPcm;
  const projectedPcm = state.projectedPcm;
  const showRequestId = needsCheck || state.phase === 'partial'
    || (state.phase === 'failed' && rawPcm?.phase === 'saved');
  const livePcmLabels = {
    waiting: '正在确认录音写入收尾',
    saving: '正在保全未同步样本',
    saved: livePcm?.handoffPending ? '正在核验原 WAV 与保全样本' : '样本保全与同步凭据已确认',
    unindexed: '保全文件已保存，凭据登记待核对',
    failed: '样本保全待核对',
  };
  const rawPcmLabels = {
    waiting: '正在等待原始输入保全',
    saving: '正在保全原始输入',
    saved: rawPcm?.handoffPending ? '正在核验原 WAV 与原始输入' : '原始输入已保存，取窗归属待核对',
    unindexed: '原始输入文件已保存，凭据登记待核对',
    failed: '原始输入保全待核对',
  };
  const projectedPcmLabels = {
    waiting: '正在等待投影样本保全',
    saving: '正在保全投影样本',
    saved: projectedPcm?.handoffPending ? '正在确认写入器退出并核验原 WAV' : '投影样本已保全，提交状态待核对',
    unindexed: '投影样本文件已保存，凭据登记待核对',
    failed: '投影样本保全待核对',
  };
  return <div className="manual-capture-notice">
    {state.receivedFrames !== null && <p>已接收 {state.receivedFrames} 帧 · 已同步 {state.durableFrames} 帧</p>}
    {state.phase === 'record_committed' && state.audioDataId && <p>录音记录 {state.audioDataId}</p>}
    {monitor && <p role="status" aria-label="录中监听状态" className={monitor.phase === 'unavailable' ? 'hardware-warning' : undefined}>
      录中监听 · {captureMonitorLabels[monitor.phase]}{monitor.message ? ` · ${monitor.message}` : ''}
    </p>}
    {showRequestId && state.requestId && (!scanReceipt || !state.detail.includes(state.requestId)) && <p>预留请求 ID {state.requestId}</p>}
    {state.detail && <p className={needsAttention ? 'statistics-error' : undefined} role={needsAttention ? 'alert' : 'status'}>{state.detail}</p>}
    {livePcm && <p role="status" aria-label="录音样本保全状态">
      {livePcmLabels[livePcm.phase]}{livePcm.frames && ` · ${livePcm.frames} 帧`}{livePcm.detail && ` · ${livePcm.detail}`}
    </p>}
    {rawPcm && <p role="status" aria-label="原始输入保全状态">
      {rawPcmLabels[rawPcm.phase]}{rawPcm.frames && ` · ${rawPcm.frames} 帧`}{rawPcm.detail && ` · ${rawPcm.detail}`}
    </p>}
    {projectedPcm && <p role="status" aria-label="投影样本保全状态">
      {projectedPcmLabels[projectedPcm.phase]}{projectedPcm.detail && ` · ${projectedPcm.detail}`}
    </p>}
    {needsCheck && <button type="button" disabled={querying || !controlsEnabled} className="secondary compact" onClick={() => void capture.refresh()}>{querying ? '正在核对…' : '核对录音状态'}</button>}
  </div>;
}

type SavedConfigSummary = {
  config_id: string;
  config_name: string;
  channel_count: number;
  sample_rate: number;
  record_seconds: number;
};

function SavedConfigCheck({ config, available }: { config?: TestConfigChoice; available: boolean }) {
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<SavedConfigSummary | null>(null);
  const [error, setError] = useState('');
  const validId = !!config && /^[1-9]\d*$/.test(config.config_id);

  async function check() {
    if (!config || !validId || !available || busy) return;
    setBusy(true);
    setResult(null);
    setError('');
    try {
      const summary = await invoke<SavedConfigSummary>('test.check_config', { config_id: config.config_id });
      if (summary?.config_id !== config.config_id) throw new Error('配置检查结果与所选配置不一致');
      if (summary.config_name !== config.config_name) throw new Error('配置名称已变化，请重新选择配置');
      setResult(summary);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  }

  return <div className="test-config-preflight">
    <button type="button" className="secondary full" disabled={!validId || !available || busy} onClick={check}>
      {busy ? '正在检查…' : '检查首选配置'}
    </button>
    {available && config && !validId && <p className="disabled-hint">此配置的 ID 无效，请在旧版检查。</p>}
    {available && error && <p className="statistics-error" role="alert">检查失败：{error}</p>}
    {available && result && <p className="disabled-hint" role="status">
      已核对 {result.config_name} 保存的采集参数。{result.channel_count} 通道，{result.sample_rate} Hz，录音 {result.record_seconds} 秒。设备在线状态和分析条件待验证。
    </p>}
  </div>;
}

function PlaybackNotice({ playback }: { playback?: PlaybackController }) {
  if (!playback) return null;
  const { state, querying } = playback;
  if (state.phase === 'idle' && !state.message) return null;
  const labels = { idle: '', starting: '正在启动播放', playing: '正在播放', stopping: '正在停止，等待设备确认',
    completed: '播放已结束', stopped: '已停止播放', failed: '播放失败', unknown: '播放状态未确认' };
  const canQuery = ['starting', 'playing', 'stopping', 'unknown'].includes(state.phase);
  return <div className={`playback-notice ${state.phase === 'failed' || state.phase === 'unknown' ? 'playback-warning' : ''}`} role="status">
    <span>{labels[state.phase]}{state.audioDataId ? `（记录 ${state.audioDataId}）` : ''}{state.message ? `${labels[state.phase] || state.audioDataId ? '：' : ''}${state.message}` : ''}</span>
    {canQuery && <button type="button" className="secondary compact" disabled={querying || (state.phase === 'starting' && !state.playbackId)} onClick={() => void playback.refresh()}>{querying ? '正在查询…' : '查询播放状态'}</button>}
  </div>;
}

function playbackIsActive(playback?: PlaybackController) {
  return Boolean(playback && !['idle', 'completed', 'stopped', 'failed'].includes(playback.state.phase));
}

function RecordPlaybackButton({ id, playback, canStart, canStop }: { id: string; playback?: PlaybackController; canStart: boolean; canStop: boolean }) {
  const state = playback?.state;
  const current = state?.audioDataId === id && ['starting', 'playing', 'stopping', 'unknown'].includes(state.phase);
  if (current && state) {
    const canRequestStop = canStop && !!state.playbackId && (state.phase === 'starting' || state.phase === 'playing');
    const label = canRequestStop ? '停止' : state.phase === 'starting' ? '启动中' : state.phase === 'stopping' ? '停止中' : '待确认';
    return <button type="button" className="secondary compact record-play-button" aria-label={canRequestStop ? `停止播放 ${id}` : `${label} ${id}`} disabled={!canRequestStop} onClick={() => void playback?.stop()}>{label}</button>;
  }
  return <button type="button" className="secondary compact record-play-button" aria-label={`播放录音 ${id}`} title="播放" disabled={!canStart || playbackIsActive(playback) || !id} onClick={() => void playback?.play(id)}>▶</button>;
}

function saveHistoricalReport(requestId: string) {
  return invokeHistoricalReport<{ cancelled: boolean }>('records.report_save', { request_id: requestId });
}

export function RecordsPage({ onExportingChange, playback, deletion, playbackAvailable = false, playbackCanStop = false,
  barcodeRegexAvailable = false, recoveryAvailable = false, reportAvailable = false, recoveredAvailable = false, onOpenRecovered,
  pendingRecoverySupported = false, pendingRecoveryAvailable = false }: {
  onExportingChange: (active: boolean) => void; playback?: PlaybackController; playbackAvailable?: boolean; playbackCanStop?: boolean;
  deletion?: RecordDeletion; barcodeRegexAvailable?: boolean; recoveryAvailable?: boolean; reportAvailable?: boolean;
  recoveredAvailable?: boolean; onOpenRecovered?: (requestId: string) => boolean;
  pendingRecoverySupported?: boolean; pendingRecoveryAvailable?: boolean;
}) {
  const [draft, setDraft] = useState<Filters>(() => ({ ...initialFilters, labels: [...initialFilters.labels] }));
  const [filters, setFilters] = useState<Filters>(() => ({ ...initialFilters, labels: [...initialFilters.labels] }));
  const [models, setModels] = useState<string[]>([]);
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(50);
  const [filterOpen, setFilterOpen] = useState(false);
  const [recoveryOpen, setRecoveryOpen] = useState(false);
  const [reportOpen, setReportOpen] = useState(false);
  const [filterError, setFilterError] = useState('');
  const [result, setResult] = useState<RecordResult | null>(null);
  const [error, setError] = useState('');
  const [modelError, setModelError] = useState('');
  const [busy, setBusy] = useState(false);
  const [revision, setRevision] = useState(0);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set());
  const [exporting, setExporting] = useState(false);
  const [exportNotice, setExportNotice] = useState('');
  const playbackBusy = playbackIsActive(playback);
  const deletionRevision = deletion?.revision ?? 0;
  const deletionBusy = deletion?.busy || deletion?.visible;
  const canDeleteRows = !!deletion?.allowed && !deletionBusy && !busy && !exporting && !playbackBusy && !filterOpen && !recoveryOpen
    && result?.page === page && result.page_size === pageSize;
  useEffect(() => { if (!recoveryAvailable) setRecoveryOpen(false); }, [recoveryAvailable]);
  useEffect(() => { if (!reportAvailable) setReportOpen(false); }, [reportAvailable]);
  useEffect(() => { setSelectedIds(new Set()); setExportNotice(''); }, [page, pageSize, filters, deletionRevision]);
  useEffect(() => { let active = true; invoke<string[]>('records.models').then(rows => { if (active) { setModels(rows); setModelError(''); } }).catch(err => { if (active) setModelError(errorMessage(err)); }); return () => { active = false; }; }, [revision, deletionRevision]);
  useEffect(() => {
    let active = true;
    if (filters.barcode_regex && !barcodeRegexAvailable) {
      setBusy(false); setResult(null); setSelectedIds(new Set()); setExportNotice('');
      setError('正则筛选当前不可用，请重新确认筛选条件。');
      return () => { active = false; };
    }
    setBusy(true); setError('');
    invoke<RecordResult>('records.list', { page, page_size: pageSize, filters: { ...filters, start_time: filters.start_time.replace('T', ' '), end_time: filters.end_time.replace('T', ' ') } }).then(value => {
      if (!active) return;
      const lastPage = Math.max(1, Math.ceil(value.total / pageSize));
      if (page > lastPage) {
        setResult(null);
        setPage(lastPage);
      } else setResult(value);
    }).catch(err => { if (active) { setResult(null); setError(errorMessage(err)); } }).finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [page, pageSize, filters, revision, deletionRevision, barcodeRegexAvailable]);
  function apply(event: FormEvent) { event.preventDefault(); if (draft.start_time && draft.end_time && draft.start_time > draft.end_time) { setFilterError('开始时间不能晚于结束时间。'); return; } if (draft.barcode_regex && !barcodeRegexAvailable) { setDraft({ ...draft, barcode_regex: false }); setFilterError('正则筛选当前不可用，请确认普通筛选后再次提交。'); return; } setFilterError(''); setBusy(true); setPage(1); setFilters({ ...draft, labels: [...draft.labels] }); setFilterOpen(false); }
  function toggleLabel(label: string) { setDraft(previous => ({ ...previous, labels: previous.labels.includes(label) ? previous.labels.filter(item => item !== label) : [...previous.labels, label] })); }
  function toggleRecord(id: string) { setSelectedIds(previous => { const next = new Set(previous); if (next.has(id)) next.delete(id); else next.add(id); return next; }); setExportNotice(''); }
  const pageIds = result?.records.map(row => row.audio_data_id) ?? [];
  const selectedRows = result?.records.filter(row => selectedIds.has(row.audio_data_id)) ?? [];
  const allSelected = pageIds.length > 0 && pageIds.every(id => selectedIds.has(id));
  function togglePage() { setSelectedIds(allSelected ? new Set() : new Set(pageIds)); setExportNotice(''); }
  async function exportSelected() {
    const ids = [...selectedIds];
    if (!ids.length || exporting || playbackBusy || deletionBusy) return;
    setExporting(true); onExportingChange(true); setExportNotice(''); setError('');
    try {
      const outcome = await invoke<{ cancelled: boolean; record_count?: number }>('records.export', { ids });
      if (!outcome.cancelled) setExportNotice(`已导出 ${outcome.record_count ?? ids.length} 条记录。`);
    } catch (err) { setError(`导出失败：${errorMessage(err)}`); }
    finally { setExporting(false); onExportingChange(false); }
  }
  const pages = Math.max(1, Math.ceil((result?.total ?? 0) / (result?.page_size || 50)));
  return <>{modelError && <DisplayError>读取型号列表失败：{modelError}</DisplayError>}{error && <DisplayError>{error}</DisplayError>}
    {deletion?.error && <DisplayError>{deletion.error}</DisplayError>}{exportNotice && <div className="success-banner" role="status">{exportNotice}</div>}
    <section className="panel records-panel" inert={deletion?.visible || reportOpen}><div className="section-title"><div><h2>数据管理</h2><p>按记录时间倒序显示</p></div></div>
      <div className="legacy-record-toolbar">
        <button className="secondary" disabled={exporting} onClick={() => { setBusy(true); setSelectedIds(new Set()); setExportNotice(''); setRevision(value => value + 1); }}>刷新</button>
        <button className="secondary" disabled={exporting} onClick={() => { setDraft({ ...filters, barcode_regex: barcodeRegexAvailable && filters.barcode_regex, labels: [...filters.labels] }); setFilterError(filters.barcode_regex && !barcodeRegexAvailable ? '正则筛选当前不可用，请确认普通筛选后提交。' : ''); setFilterOpen(true); }}>条件筛选</button>
        <button className="secondary" disabled={!reportAvailable || exporting || deletionBusy || filterOpen || recoveryOpen} onClick={() => setReportOpen(true)}>统计报告</button>
        <button className="secondary" disabled={busy || exporting || !pageIds.length} onClick={togglePage}>{allSelected ? '取消全选' : '全选'}</button>
        <button className="secondary" disabled={!selectedIds.size || busy || exporting || playbackBusy || deletionBusy} onClick={exportSelected}>{exporting ? '正在导出…' : '打包导出'}</button>
        <button type="button" className="secondary" disabled={!canDeleteRows || !selectedRows.length} onClick={() => void deletion?.prepare(selectedRows)}>删除选中</button>
        {deletion?.task && !deletion.visible && <button type="button" className="secondary" onClick={deletion.show}>{deletion.busy ? '查看删除进度' : '查看删除结果'}</button>}
        <span>已选 {selectedIds.size} 条</span>
        <label>每页<select value={pageSize} disabled={busy || exporting} onChange={e => { const next = Number(e.target.value); if (next !== pageSize) { setBusy(true); setPageSize(next); setPage(1); } }}>{[20, 50, 100, 200].map(size => <option key={size} value={size}>{size}</option>)}</select>条</label>
      {recoveryAvailable && <button type="button" className="secondary" disabled={exporting || filterOpen} onClick={() => setRecoveryOpen(true)}>录音核验</button>}
    </div><p className="disabled-hint">{exporting ? '正在生成归档，请等待导出完成。' : `可${playbackAvailable ? '播放本页录音或' : ''}选择记录导出${deletion?.supported ? '和删除' : ''}。`}</p>
      <PlaybackNotice playback={playback} />
      <div className="table-wrap"><table><thead><tr><th><input type="checkbox" aria-label="选择本页全部记录" checked={allSelected} disabled={busy || exporting || !pageIds.length} onChange={togglePage} /></th><th>检测时间</th><th>产品型号</th><th>SN 码</th><th>结果</th><th>判定来源</th><th>分析配置</th><th>采样率</th><th>音频路径</th><th>操作</th></tr></thead>
        <tbody>{result?.records.map(row => <tr key={row.audio_data_id}>
          <td><input type="checkbox" aria-label={`选择记录 ${row.audio_data_id}`} checked={selectedIds.has(row.audio_data_id)} disabled={exporting || busy} onChange={() => toggleRecord(row.audio_data_id)} /></td>
          <td className="nowrap">{formatDate(row.record_date)}</td><td>{row.product_model || '—'}</td><td>{row.barcode || '—'}</td>
          <td><span className={`label-badge ${row.labels === 'OK' ? 'ok' : row.labels === 'NG' ? 'ng' : ''}`}>{row.labels || '未标记'}</span></td>
          <td>{row.label_source === 'auto' ? '自动' : row.label_source === 'manual' ? '人工' : row.label_source || '—'}</td>
          <td>{row.analyse_config || '—'}</td><td className="nowrap">{row.sample_rate ? `${row.sample_rate} Hz` : '—'}</td><td className="path-cell" title={row.file_path}>{row.file_path || '—'}</td>
          <td><div className="record-row-actions">
            <RecordPlaybackButton id={row.audio_data_id} playback={playback} canStart={playbackAvailable && !busy && !exporting && !deletionBusy} canStop={playbackCanStop} />
            {deletion?.supported && <button type="button" className="secondary compact" aria-label={`删除录音 ${row.audio_data_id}`}
              disabled={!canDeleteRows || !row.audio_data_id} onClick={() => void deletion.prepare([row])}>删除</button>}
          </div></td>
        </tr>)}</tbody></table>{!busy && result?.records.length === 0 && <div className="table-empty">没有符合条件的记录</div>}{busy && <div className="table-empty">正在读取记录…</div>}</div>
      <div className="pagination"><div><span>{result ? `共 ${result.total} 条记录` : '—'}</span><PageLabelSummary result={result} busy={busy || (result !== null && (result.page !== page || result.page_size !== pageSize))} /></div><div><button className="secondary compact" disabled={busy || exporting || page <= 1} onClick={() => { setBusy(true); setPage(page - 1); }}>上一页</button><span>第 {page} / {pages} 页</span><button className="secondary compact" disabled={busy || exporting || page >= pages} onClick={() => { setBusy(true); setPage(page + 1); }}>下一页</button></div></div></section>
    {filterOpen && <div className="modal-backdrop"><section className="user-modal filter-modal" role="dialog" aria-modal="true" aria-labelledby="filters-title"><header className="modal-heading"><h2 id="filters-title">条件筛选</h2><button type="button" aria-label="关闭" onClick={() => setFilterOpen(false)}>×</button></header><form className="user-form" onSubmit={apply}>{filterError && <DisplayError>{filterError}</DisplayError>}<label>产品型号<select value={draft.product_model} onChange={e => setDraft({ ...draft, product_model: e.target.value })}><option value="ALL">全部型号</option>{models.map(model => <option key={model} value={model}>{model}</option>)}</select></label><label>开始时间<input type="datetime-local" step="1" value={draft.start_time} onChange={e => setDraft({ ...draft, start_time: e.target.value })} /></label><label>结束时间<input type="datetime-local" step="1" value={draft.end_time} onChange={e => setDraft({ ...draft, end_time: e.target.value })} /></label><div className="record-barcode-field"><label>SN 码<input value={draft.barcode} onChange={e => setDraft({ ...draft, barcode: e.target.value })} placeholder="SN码模糊匹配，不写则全部" /></label>{barcodeRegexAvailable && <label className="checkbox-label barcode-regex-option" title="勾选后 SN 码按正则表达式匹配"><input type="checkbox" checked={draft.barcode_regex} onChange={e => setDraft({ ...draft, barcode_regex: e.target.checked })} />正则</label>}</div><div className="label-options"><span>标签</span>{[['OK', 'OK'], ['NG', 'NG'], ['not_labeled', '未标记']].map(([value, label]) => <label key={value}><input type="checkbox" checked={draft.labels.includes(value)} onChange={() => toggleLabel(value)} />{label}</label>)}</div><div className="modal-actions"><button className="secondary" type="button" onClick={() => setFilterOpen(false)}>取消</button><button className="primary" type="submit">确定</button></div></form></section></div>}
    {recoveryAvailable && recoveryOpen && <RecordingRecoveryDialog onClose={() => setRecoveryOpen(false)}
      recoveredAvailable={recoveredAvailable} onOpenRecovered={onOpenRecovered}
      pendingRecoverySupported={pendingRecoverySupported} pendingRecoveryAvailable={pendingRecoveryAvailable} />}
    {reportAvailable && reportOpen && <HistoricalReportDialog onClose={() => setReportOpen(false)} barcodeRegexAvailable={barcodeRegexAvailable}
      request={invokeHistoricalReport} save={saveHistoricalReport} />}
    {deletion?.visible && <RecordDeletionDialog key={deletion.task?.requestId} deletion={deletion} />}
  </>;
}

function PageLabelSummary({ result, busy }: { result: RecordResult | null; busy: boolean }) {
  if (busy) return <span className="page-label-summary">本页标签统计：正在读取…</span>;
  if (!result) return null;
  if (result.page_label_counts_error) return <span className="page-label-summary statistics-error" role="alert">本页标签统计不可用：{result.page_label_counts_error}</span>;
  const counts = result.page_label_counts;
  if (!counts || ![counts.count, counts.ok, counts.ng, counts.not_labeled].every(value => Number.isSafeInteger(value) && value >= 0)
    || counts.count !== result.records.length || counts.ok + counts.ng + counts.not_labeled !== counts.count) {
    return <span className="page-label-summary statistics-error" role="alert">本页标签统计不可用</span>;
  }
  return <span className="page-label-summary">本页标签统计（{counts.count} 条）：OK {counts.ok} · NG {counts.ng} · 未标注/其他 {counts.not_labeled}</span>;
}

function formatDate(value: string | null) { return value ? value.replace('T', ' ').slice(0, 19) : '—'; }

export default App;
