import { useCallback, useEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { invokeManualCapture } from './backend';
import { parseDashboardPresentation, type DashboardPresentation } from './dashboardLayout';
import { isFactoryConfigId, type ConfigGenerations, type FactoryCaptureJob } from './useFactory';

export type Workorder = { barcode: string; product_model: string };
export const emptyWorkorder: Workorder = { barcode: '', product_model: '' };

const activePhases = ['preparing', 'starting', 'capturing', 'stopping', 'finalizing'] as const;
const terminalPhases = ['record_committed', 'commit_pending', 'partial', 'failed', 'stopped', 'recovery_pending'] as const;
type BackendPhase = typeof activePhases[number] | typeof terminalPhases[number];
type Phase = BackendPhase | 'idle' | 'checking' | 'unknown' | 'scan_receipt';
type PartialAnalysisPhase = 'queued' | 'running' | 'complete' | 'failed';
type MonitorStatus = { phase: 'starting' | 'listening' | 'unavailable' | 'stopped'; message: string | null };
type LivePcmStatus = {
  phase: 'waiting' | 'saving' | 'saved' | 'unindexed' | 'failed';
  handoffPending: boolean;
  frames: string | null;
  detail: string | null;
};
type State = {
  phase: Phase;
  jobId: string | null;
  requestId: string | null;
  audioDataId: string | null;
  origin: 'manual' | 'plc' | 'scan' | null;
  scanId: string | null;
  configId: string | null;
  recordedBarcode: string | null;
  receivedFrames: string | null;
  durableFrames: string | null;
  recoveryVerifying: boolean;
  partialAnalysis: PartialAnalysisPhase | null;
  partialReviewAvailable: boolean;
  monitor: MonitorStatus | null;
  livePcm: LivePcmStatus | null;
  rawPcm: LivePcmStatus | null;
  projectedPcm: LivePcmStatus | null;
  dashboard?: DashboardPresentation | null;
  detail: string;
};

const idle = (phase: 'idle' | 'checking' = 'idle'): State => ({
  phase, jobId: null, requestId: null, audioDataId: null, origin: null, scanId: null, configId: null,
  recordedBarcode: null, receivedFrames: null, durableFrames: null, recoveryVerifying: false,
  partialAnalysis: null, partialReviewAvailable: false, monitor: null,
  livePcm: null, rawPcm: null, projectedPcm: null, detail: '',
});
const running = (phase: Phase): boolean => (activePhases as readonly string[]).includes(phase);
const canStartFrom = (phase: Phase): boolean => ['idle', 'record_committed', 'commit_pending', 'partial', 'failed', 'stopped', 'scan_receipt'].includes(phase);
const acceptsStop = (phase: Phase): boolean => ['preparing', 'starting', 'capturing'].includes(phase);
const canStopFrom = (state: State): boolean => !!state.jobId && acceptsStop(state.phase);
const uncertainStatus = (previous: State, detail: string): State => ({
  ...previous,
  phase: previous.phase === 'recovery_pending' ? 'recovery_pending' : 'unknown',
  recoveryVerifying: false,
  detail,
});

function sameFactoryJob(left: FactoryCaptureJob | null, right: FactoryCaptureJob | null) {
  return !!left && !!right && left.jobId === right.jobId && left.configId === right.configId;
}

function matchesFactoryCapture(state: State, job: FactoryCaptureJob | null) {
  return !!job && state.origin === 'plc' && state.jobId === job.jobId && state.configId === job.configId;
}

function id(value: unknown): string | null {
  return typeof value === 'string' && /^[a-zA-Z0-9_-]{1,128}$/.test(value) ? value : null;
}

function count(value: unknown): string | null {
  return typeof value === 'string' && /^\d{1,20}$/.test(value) ? value : null;
}

function scanIdValue(value: unknown): string | null {
  return typeof value === 'string' && /^[0-9a-f]{32}$/.test(value) ? value : null;
}

function newScanId() {
  return Array.from(window.crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join('');
}

function hasScanReceipt(code: string) {
  return code === 'SCAN_ALREADY_ACCEPTED' || code === 'SCAN_ADMISSION_INCOMPLETE';
}

type LocalStart = (
  { origin: 'manual'; configId: string } | { origin: 'scan'; configIds: string[]; armId: string | null }
) & { workorder: Workorder; configGenerations?: ConfigGenerations };

function readMonitor(value: unknown): MonitorStatus | null {
  const monitor = dictionary(value);
  if (!monitor) return null;
  const { phase, message } = monitor;
  if ((phase !== 'starting' && phase !== 'listening' && phase !== 'unavailable' && phase !== 'stopped')
    || (message !== null && typeof message !== 'string')) return null;
  return { phase, message };
}

function readPreservedPcm(value: unknown): LivePcmStatus | null {
  const status = dictionary(value);
  const phase = status?.phase;
  if (phase !== 'waiting' && phase !== 'saving' && phase !== 'saved' && phase !== 'unindexed' && phase !== 'failed') return null;
  return {
    phase,
    handoffPending: status?.handoff_pending === true,
    frames: count(dictionary(status?.evidence)?.frames),
    detail: typeof status?.detail === 'string' ? status.detail : null,
  };
}

function parseStatus(reply: unknown): State | null {
  if (!reply || typeof reply !== 'object') return null;
  const value = reply as Record<string, unknown>;
  if ((value.recovery_verifying !== undefined && typeof value.recovery_verifying !== 'boolean')
    || (value.recovery_verifying === true && value.phase !== 'recovery_pending')) return null;
  if (value.phase === 'idle' && value.job_id === null) return idle();
  const jobId = id(value.job_id);
  const phase = value.phase as BackendPhase;
  if (!jobId || (!running(phase) && !terminalPhases.includes(phase as typeof terminalPhases[number]))) return null;
  const receivedFrames = count(value.received_frames);
  const durableFrames = count(value.durable_frames);
  if (receivedFrames === null || durableFrames === null || BigInt(durableFrames) > BigInt(receivedFrames)) return null;
  const origin = value.origin === 'plc' || value.origin === 'manual' || value.origin === 'scan' ? value.origin : null;
  const configId = isFactoryConfigId(value.config_id) ? value.config_id : null;
  const scanId = scanIdValue(value.scan_id);
  const requestId = id(value.request_id);
  const audioDataId = id(value.audio_data_id);
  if (value.recovery_verifying === true && requestId === null) return null;
  if ((value.origin !== undefined && origin === null) || (origin === 'plc' && configId === null)
    || (origin === 'scan' && (!scanId || (configId === null
      && (value.config_id != null || (phase !== 'preparing' && phase !== 'failed')))))
    || (origin !== 'scan' && value.scan_id != null)) return null;
  const variant = value.partial_analysis;
  const retained = phase === 'partial' && requestId !== null && configId !== null && value.audio_data_id == null && BigInt(durableFrames) > 0n;
  const partialAnalysis = retained
    && (variant === 'queued' || variant === 'running' || variant === 'complete' || variant === 'failed') ? variant : null;
  return {
    jobId, phase: acceptsStop(phase) && value.stop_requested === true ? 'stopping' : phase,
    requestId, audioDataId, origin, scanId, configId, receivedFrames, durableFrames, partialAnalysis,
    recoveryVerifying: value.recovery_verifying === true,
    partialReviewAvailable: retained && value.partial_review_available === true,
    recordedBarcode: typeof value.recorded_barcode === 'string' ? value.recorded_barcode : null,
    monitor: readMonitor(value.monitor),
    livePcm: readPreservedPcm(value.live_pcm),
    rawPcm: readPreservedPcm(value.raw_pcm),
    projectedPcm: readPreservedPcm(value.projected_pcm),
    dashboard: parseDashboardPresentation(value),
    detail: typeof value.detail === 'string' ? value.detail : '',
  };
}

/** Keep recording controls with the login session while the active page changes. */
export function useManualCapture(session: object | null, enabled: boolean, factoryJob: FactoryCaptureJob | null = null,
  dashboardAvailable = false) {
  const [state, setState] = useState<State>(() => idle('checking'));
  const [querying, setQuerying] = useState(false);
  const current = useRef(state);
  const epoch = useRef(0);
  const active = useRef(false);
  const operation = useRef(0);
  const commandBusy = useRef(false);
  const queryTicket = useRef<object | null>(null);
  const lastKnownJob = useRef<string | null>(null);
  const bootstrapped = useRef(false);
  const expectedFactoryJob = useRef<FactoryCaptureJob | null>(null);
  const ignoredFactoryJob = useRef<FactoryCaptureJob | null>(null);

  const publish = useCallback((next: State) => { current.current = next; setState(next); }, []);

  useEffect(() => {
    epoch.current += 1;
    active.current = session !== null;
    commandBusy.current = false;
    queryTicket.current = null;
    lastKnownJob.current = null;
    bootstrapped.current = false;
    expectedFactoryJob.current = null;
    ignoredFactoryJob.current = null;
    setQuerying(false);
    publish(idle('checking'));
    return () => { active.current = false; epoch.current += 1; };
  }, [session, publish]);

  const refresh = useCallback(async (preferScan = false) => {
    if (!active.current || queryTicket.current || commandBusy.current) return;
    const startedEpoch = epoch.current;
    const startedOperation = operation.current;
    const expectedBeforeRead = expectedFactoryJob.current;
    const pending = current.current;
    const pendingAdmission = !pending.jobId && !pending.requestId;
    const scanId = preferScan || pendingAdmission || !expectedBeforeRead || sameFactoryJob(expectedBeforeRead, ignoredFactoryJob.current)
      ? pending.scanId : null;
    const ticket = {};
    queryTicket.current = ticket;
    setQuerying(true);
    const includeDashboard = dashboardAvailable && (!pending.dashboard || (expectedBeforeRead && !matchesFactoryCapture(pending, expectedBeforeRead)));
    const reply = await invokeManualCapture('test.capture_status', {
      ...(scanId && { scan_id: scanId }), ...(includeDashboard && { include_dashboard: true }),
    });
    if (!active.current || epoch.current !== startedEpoch || queryTicket.current !== ticket) return;
    queryTicket.current = null;
    setQuerying(false);
    if (startedOperation !== operation.current) return;

    const previous = current.current;
    if (scanId && !reply.ok && hasScanReceipt(reply.error.code)) {
      if (previous.phase === 'recovery_pending') {
        publish({ ...previous, recoveryVerifying: false, detail: `原录音仍待核验：${reply.error.message}` });
        return;
      }
      publish({ ...idle(), phase: 'scan_receipt', origin: 'scan', scanId,
        requestId: `request_scan_${scanId}`, detail: reply.error.message });
      return;
    }
    const next = reply.ok ? parseStatus(reply.value) : null;
    if (!next) {
      publish(uncertainStatus(previous, reply.ok ? '后端返回的录音状态无效。' : `无法确认录音状态：${reply.error.message}`));
      return;
    }
    if (scanId) {
      if (next.phase === 'idle') {
        if (previous.phase === 'recovery_pending') {
          publish({ ...previous, recoveryVerifying: false, detail: '后端当前没有该录音任务，原录音仍待核验。' });
        } else if (!previous.jobId && previous.requestId) {
          publish(uncertainStatus(previous, '当前扫码状态与此前确认的预留收据不符。'));
        } else {
          publish({ ...idle(), detail: '后端未找到本次扫码录音任务。' });
        }
        return;
      }
      if (next.origin !== 'scan' || next.scanId !== scanId || (previous.configId && next.configId !== previous.configId)) {
        publish(uncertainStatus(previous, '后端返回的录音任务与本次扫码不符。'));
        return;
      }
    }
    const factoryJob = expectedFactoryJob.current;
    const expected = sameFactoryJob(factoryJob, ignoredFactoryJob.current) ? null : factoryJob;
    const matchesFactory = matchesFactoryCapture(next, expected);
    const noNewJob = !matchesFactory && previous.phase === 'unknown' && !previous.jobId
      && next.jobId === lastKnownJob.current && canStartFrom(next.phase);
    if (!scanId) {
      if (matchesFactoryCapture(next, ignoredFactoryJob.current) && !noNewJob) return;
      if (expected && !matchesFactory) {
        if (previous.jobId === expected.jobId) {
          publish(uncertainStatus(previous, '后端返回的录音任务与当前 PLC 任务不符。'));
        }
        return;
      }
    }
    if (next.jobId && previous.jobId && next.jobId !== previous.jobId
      && (!matchesFactory || previous.phase === 'recovery_pending')) {
      publish(uncertainStatus(previous, '后端返回了另一个录音任务，当前任务结果待确认。'));
      return;
    }
    if (previous.phase === 'recovery_pending' && next.jobId === previous.jobId
      && ((previous.requestId && next.requestId !== previous.requestId)
        || (previous.configId && next.configId !== previous.configId)
        || (previous.origin && next.origin !== previous.origin)
        || (previous.scanId && next.scanId !== previous.scanId))) {
      publish(uncertainStatus(previous, '录音恢复回执与原任务不符，结果待确认。'));
      return;
    }
    if ((next.partialAnalysis || next.partialReviewAvailable) && next.jobId === previous.jobId
      && ((previous.requestId && next.requestId !== previous.requestId) || (previous.configId && next.configId !== previous.configId))) {
      publish(uncertainStatus(previous, '早停录音回执与当前任务的预留记录不符。'));
      return;
    }
    if (next.phase === 'idle' && previous.jobId) {
      if (previous.phase === 'recovery_pending') {
        publish({ ...previous, recoveryVerifying: false, detail: '后端当前没有该录音任务，原录音仍待核验。' });
        return;
      }
      publish({ ...next, detail: '后端当前没有录音任务。此前任务的结果待核验。' });
      return;
    }
    if (noNewJob) {
      publish({ ...idle(), detail: '后端当前没有新的录音任务。' });
      return;
    }
    lastKnownJob.current = next.jobId;
    if (next.origin !== 'plc' && next.recordedBarcode === null && next.jobId
      && (previous.jobId === next.jobId || (!previous.jobId && previous.phase === 'unknown'))) {
      next.recordedBarcode = previous.recordedBarcode;
    }
    if (previous.jobId === next.jobId && previous.phase === 'stopping' && canStopFrom(next)) next.phase = 'stopping';
    if (!next.dashboard && previous.jobId === next.jobId && previous.configId === next.configId) next.dashboard = previous.dashboard;
    publish(next);
  }, [dashboardAvailable, publish]);

  useEffect(() => {
    if (!session || !enabled || bootstrapped.current) return;
    bootstrapped.current = true;
    void refresh();
  }, [session, enabled, refresh]);

  const factoryJobId = factoryJob?.jobId;
  const factoryConfigId = factoryJob?.configId;
  useEffect(() => {
    const previous = expectedFactoryJob.current;
    const latest = factoryJobId && factoryConfigId ? { jobId: factoryJobId, configId: factoryConfigId } : null;
    if (!sameFactoryJob(latest, ignoredFactoryJob.current)) ignoredFactoryJob.current = null;
    expectedFactoryJob.current = latest;
    if (previous || expectedFactoryJob.current) void refresh();
  }, [session, factoryJobId, factoryConfigId, refresh]);

  const expected = sameFactoryJob(factoryJob, ignoredFactoryJob.current) ? null : factoryJob;
  const waitingForFactoryJob = Boolean(expected && !matchesFactoryCapture(state, expected));
  const polling = running(state.phase) && state.jobId !== null || Boolean(expected && (waitingForFactoryJob || state.phase === 'unknown'));
  const preservationPending = [state.livePcm, state.rawPcm, state.projectedPcm].some(pcm =>
    pcm?.phase === 'waiting' || pcm?.phase === 'saving' || pcm?.handoffPending);
  const recovering = state.phase === 'recovery_pending' && state.jobId !== null
    && (state.recoveryVerifying || preservationPending);
  const pollInterval = polling ? 300 : recovering ? 1000 : null;
  useEffect(() => {
    if (pollInterval === null) return;
    const timer = window.setInterval(() => { void refresh(); }, pollInterval);
    return () => window.clearInterval(timer);
  }, [pollInterval, refresh]);

  const startLocal = useCallback(async (request: LocalStart, historicalFactoryJob?: FactoryCaptureJob) => {
    if (!active.current || !enabled || commandBusy.current || !canStartFrom(current.current.phase)) return;
    const { origin, workorder } = request;
    const scanId = origin === 'scan' ? newScanId() : null;
    const startedEpoch = epoch.current;
    operation.current += 1;
    commandBusy.current = true;
    if (scanId && queryTicket.current) {
      queryTicket.current = null;
      setQuerying(false);
    }
    const previouslyIgnored = ignoredFactoryJob.current;
    if (historicalFactoryJob && sameFactoryJob(historicalFactoryJob, expectedFactoryJob.current)) {
      ignoredFactoryJob.current = historicalFactoryJob;
    }
    const recordedBarcode = workorder.barcode;
    const pending: State = { ...idle(), phase: 'preparing', origin, scanId, recordedBarcode,
      configId: origin === 'manual' ? request.configId : null };
    publish(pending);
    const generations = request.configGenerations === undefined ? {} : { config_generations: request.configGenerations };
    const reply = origin === 'manual'
      ? await invokeManualCapture('test.start_manual', { config_id: request.configId, workorder, ...generations })
      : await invokeManualCapture('test.start_scan', { config_ids: request.configIds, workorder, scan_id: scanId, arm_id: request.armId, ...generations });
    if (!active.current || epoch.current !== startedEpoch) return;
    commandBusy.current = false;
    if (!reply.ok) {
      const needsCheck = reply.error.requestMayHaveBeenSent || (scanId !== null && hasScanReceipt(reply.error.code));
      if (!needsCheck && ignoredFactoryJob.current === historicalFactoryJob) ignoredFactoryJob.current = previouslyIgnored;
      publish({ ...(needsCheck && scanId ? pending : idle()), phase: needsCheck ? 'unknown' : 'failed',
        recordedBarcode: needsCheck ? recordedBarcode : null,
        detail: needsCheck ? `启动结果待确认：${reply.error.message}` : reply.error.message });
      if (scanId && needsCheck) void refresh(true);
      return;
    }
    const jobId = id((reply.value as { job_id?: unknown } | null)?.job_id);
    if (!jobId || jobId === lastKnownJob.current) {
      publish({ ...(scanId ? pending : idle()), phase: 'unknown', recordedBarcode, detail: '后端未确认新的录音任务编号。' });
      if (scanId) void refresh(true);
      return;
    }
    lastKnownJob.current = jobId;
    publish({ ...pending, jobId });
    void refresh();
  }, [enabled, publish, refresh]);

  const stop = useCallback(async () => {
    const previous = current.current;
    const expectedFactory = expectedFactoryJob.current;
    if (!active.current || commandBusy.current || !canStopFrom(previous)
      || (expectedFactory && !sameFactoryJob(expectedFactory, ignoredFactoryJob.current) && !matchesFactoryCapture(previous, expectedFactory))) return;
    const startedEpoch = epoch.current;
    operation.current += 1;
    commandBusy.current = true;
    publish({ ...previous, phase: 'stopping' });
    const reply = await invokeManualCapture('test.stop_manual', { job_id: previous.jobId });
    if (!active.current || epoch.current !== startedEpoch) return;
    commandBusy.current = false;
    if (!reply.ok || (reply.value as { stop_requested?: unknown } | null)?.stop_requested !== true) {
      publish({ ...current.current, phase: 'unknown', detail: reply.ok ? '后端未确认停止请求。' : `停止结果待确认：${reply.error.message}` });
      return;
    }
    void refresh();
  }, [publish, refresh]);

  const displayed = waitingForFactoryJob ? idle('checking') : state;
  return { state: displayed, querying, stop, refresh: () => refresh(true), waitingForFactoryJob,
    start: (configId: string, workorder: Workorder, historicalFactoryJob?: FactoryCaptureJob, configGeneration?: string | null) =>
      startLocal({ origin: 'manual', configId, workorder,
        configGenerations: configGeneration === undefined ? undefined : { [configId]: configGeneration } }, historicalFactoryJob),
    startScan: (configIds: readonly string[], workorder: Workorder, armId: string | null, historicalFactoryJob?: FactoryCaptureJob,
      configGenerations?: ConfigGenerations) =>
      startLocal({ origin: 'scan', configIds: [...configIds], workorder, armId, configGenerations }, historicalFactoryJob),
    blocked: !canStartFrom(displayed.phase), canStop: canStopFrom(displayed) };
}

export type ManualCapture = ReturnType<typeof useManualCapture>;
