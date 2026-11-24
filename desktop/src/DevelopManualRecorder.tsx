import { useEffect, useRef, useState } from 'react';
import { errorMessage, invoke } from './backend';
import { DevelopCaptureRecovery } from './DevelopCaptureRecovery';
import type { HistoricalDashboardSelection } from './developHistoricalDashboard';
import type { TestConfigChoice } from './TestConfigSelector';

const phases = {
  idle: '待录音',
  preparing: '准备录音',
  capturing: '录音中',
  saving: '同步并校验录音',
  saved: '录音已保存，待分析',
  canceled: '录音已停止',
  failed: '录音未完成',
  commit_pending: '录音登记待核对',
};
type Phase = keyof typeof phases;
export type LiveMonitorTelemetry = {
  enabled: boolean;
  active: boolean;
  run_id?: string | null;
  config_id?: string | null;
  output_device?: string | null;
  source_channel?: number | null;
  gain_db?: number | null;
  published_frames?: number;
  played_frames?: number;
  dropped_frames?: number;
  underruns?: number;
  error?: string | null;
};
type RecordingStatus = {
  phase: Phase;
  run_id?: string;
  audio_id?: string | null;
  config_id?: string;
  trigger_source?: 'MANUAL' | 'SCANNER' | 'PLC';
  target_frames?: number;
  received_frames?: number;
  durable_frames?: number;
  detail?: string | null;
  stop_requested?: boolean;
  volatile_recovery_blocks?: number;
  volatile_recovery_path?: string | null;
  volatile_recovery_error?: string | null;
  live_monitor?: LiveMonitorTelemetry | null;
};
type RecordingSnapshot = { latest: RecordingStatus; runs: RecordingStatus[] | null; liveMonitor: LiveMonitorTelemetry | null };

const analysisPhases = {
  idle: '待分析', verifying: '核验录音', queued: '等待分析', running: '分析中', saving: '保存分析结果', succeeded: '分析已保存',
  no_result: '分析未形成判定', failed: '分析未完成', canceled: '分析已取消', interrupted: '分析已中断',
  commit_pending: '分析登记待核对', outcome_unknown: '分析结果待核对',
};
type AnalysisStatus = {
  phase: keyof typeof analysisPhases;
  run_id?: string;
  audio_id?: string;
  attempt_id?: string;
  causal_revision?: string;
  judgment?: 'PASS' | 'FAIL' | null;
  detail?: string | null;
  jobs?: AnalysisStatus[];
};

function parseStatus(value: unknown): RecordingStatus {
  if (value && typeof value === 'object' && 'phase' in value && typeof value.phase === 'string'
    && Object.prototype.hasOwnProperty.call(phases, value.phase)) return value as RecordingStatus;
  throw new Error('无法核对录音状态。');
}

export function parseLiveMonitor(value: unknown): LiveMonitorTelemetry | null {
  if (!value || typeof value !== 'object') return null;
  const raw = value as Record<string, unknown>;
  if (typeof raw.enabled !== 'boolean' || typeof raw.active !== 'boolean') return null;
  return {
    enabled: raw.enabled,
    active: raw.active,
    run_id: typeof raw.run_id === 'string' ? raw.run_id : null,
    config_id: typeof raw.config_id === 'string' ? raw.config_id : null,
    output_device: typeof raw.output_device === 'string' ? raw.output_device : null,
    source_channel: typeof raw.source_channel === 'number' && Number.isInteger(raw.source_channel) ? raw.source_channel : null,
    gain_db: typeof raw.gain_db === 'number' && Number.isFinite(raw.gain_db) ? raw.gain_db : null,
    published_frames: typeof raw.published_frames === 'number' ? raw.published_frames : undefined,
    played_frames: typeof raw.played_frames === 'number' ? raw.played_frames : undefined,
    dropped_frames: typeof raw.dropped_frames === 'number' ? raw.dropped_frames : undefined,
    underruns: typeof raw.underruns === 'number' ? raw.underruns : undefined,
    error: typeof raw.error === 'string' ? raw.error : null,
  };
}

function parseSnapshot(value: unknown): RecordingSnapshot {
  const latest = parseStatus(value);
  const liveMonitor = parseLiveMonitor(latest.live_monitor);
  if (!('runs' in latest)) return { latest, runs: null, liveMonitor };
  if (!Array.isArray(latest.runs)) throw new Error('无法核对录音任务列表。');
  const seen = new Set<string>();
  const runs = latest.runs.map(run => {
    const status = parseStatus(run);
    if (typeof status.run_id !== 'string' || !status.run_id || typeof status.config_id !== 'string' || !status.config_id
      || seen.has(status.run_id) || status.phase === 'idle') throw new Error('无法核对录音任务列表。');
    seen.add(status.run_id);
    return status;
  });
  if (latest.run_id && !seen.has(latest.run_id)) runs.unshift(latest);
  return { latest, runs, liveMonitor };
}

function activeRecording(status: RecordingStatus) {
  return status.phase === 'preparing' || status.phase === 'capturing' || status.phase === 'saving';
}

export function useDevelopCaptureSession({
  enabled = true,
  configs,
  available,
  controlsEnabled = true,
  analysisSupported,
  focusRun,
  onLiveRun,
  onTerminalObservation,
  onPhaseChange,
}: {
  enabled?: boolean;
  configs: readonly TestConfigChoice[];
  available: boolean;
  controlsEnabled?: boolean;
  analysisSupported?: boolean;
  focusRun?: string | null;
  onLiveRun?: (recording: { runId: string; configId: string } | null) => void;
  onTerminalObservation?: (info?: { runId?: string; phase?: string }) => void;
  onPhaseChange?: (phase: string) => void;
}) {
  const [snapshot, setSnapshot] = useState<RecordingSnapshot | null>(null);
  const [focusedRun, setFocusedRun] = useState<string | null>(null);
  const [sending, setSending] = useState(false);
  const [error, setError] = useState('');
  const [analysis, setAnalysis] = useState<AnalysisStatus | null>(null);
  const [analysisSending, setAnalysisSending] = useState(false);
  const version = useRef(0);
  const captureRequest = useRef(false);
  const seenRunIds = useRef<Set<string> | null>(null);
  const observedCaptureTerminals = useRef(new Set<string>());
  const observedAnalysisTerminals = useRef(new Set<string>());
  const awaitingAnalysisRef = useRef(false);
  const wakeCaptureRef = useRef<(delayMs?: number) => void>(() => {});
  const wakeAnalysisRef = useRef<() => void>(() => {});
  const onLiveRunRef = useRef(onLiveRun);
  onLiveRunRef.current = onLiveRun;
  const onTerminalObservationRef = useRef(onTerminalObservation);
  onTerminalObservationRef.current = onTerminalObservation;
  const onPhaseChangeRef = useRef(onPhaseChange);
  onPhaseChangeRef.current = onPhaseChange;
  const configId = configs[0]?.config_id;
  const runs = snapshot?.runs;
  const status = runs?.find(run => run.run_id === focusedRun) ?? snapshot?.latest;
  const active = status ? activeRecording(status) : false;
  const anyActive = runs ? runs.some(activeRecording) : active;
  const activeCount = runs ? runs.filter(activeRecording).length : (active ? 1 : 0);
  const atCapacity = activeCount >= 6;
  const recoveryBlocks = runs ? runs.reduce((total, run) => total + (run.volatile_recovery_blocks ?? 0), 0) : status?.volatile_recovery_blocks ?? 0;
  const canStart = enabled && controlsEnabled && available && snapshot !== null && !atCapacity && !sending && !!configId && recoveryBlocks === 0;
  const localJob = status?.trigger_source !== 'PLC';
  const canStop = enabled && controlsEnabled && localJob && !!status?.run_id && !sending && !status.stop_requested
    && (status.phase === 'preparing' || status.phase === 'capturing');
  const savedRun = analysisSupported && status?.phase === 'saved' && status.audio_id ? status : null;
  const analysisJobs = analysis?.jobs?.length ? analysis.jobs : analysis ? [analysis] : [];
  const currentAnalysis = savedRun
    ? analysisJobs.find(item => item.run_id === savedRun.run_id && item.audio_id === savedRun.audio_id) ?? null
    : null;
  const analysisActive = currentAnalysis?.phase === 'verifying' || currentAnalysis?.phase === 'queued' || currentAnalysis?.phase === 'running';
  const effectivePhase = !enabled || !available
    ? 'idle'
    : savedRun && currentAnalysis
      ? `analysis:${currentAnalysis.phase}`
      : (status?.phase ?? 'idle');

  useEffect(() => {
    if (enabled && focusRun) setFocusedRun(focusRun);
  }, [enabled, focusRun]);

  useEffect(() => {
    if (!enabled) {
      version.current += 1;
      captureRequest.current = false;
      seenRunIds.current = null;
      observedCaptureTerminals.current = new Set();
      observedAnalysisTerminals.current = new Set();
      awaitingAnalysisRef.current = false;
      setSnapshot(null);
      setFocusedRun(null);
      setSending(false);
      setError('');
      setAnalysis(null);
      setAnalysisSending(false);
    }
  }, [enabled]);

  useEffect(() => {
    if (!enabled || !snapshot) return;
    const candidates = [snapshot.latest, ...(snapshot.runs ?? [])].filter(
      (run): run is RecordingStatus & { run_id: string } => typeof run.run_id === 'string' && run.run_id.length > 0,
    );
    if (candidates.length === 0) return;
    if (seenRunIds.current === null) {
      seenRunIds.current = new Set(candidates.map(run => run.run_id));
      return;
    }
    const seen = seenRunIds.current;
    const newlyArrived = candidates.find(run => !seen.has(run.run_id) && activeRecording(run));
    for (const run of candidates) seen.add(run.run_id);
    while (seen.size > 128) {
      const oldest = seen.values().next().value;
      if (oldest === undefined) break;
      seen.delete(oldest);
    }
    if (newlyArrived) setFocusedRun(newlyArrived.run_id);
  }, [enabled, snapshot]);

  useEffect(() => {
    if (!enabled) {
      onLiveRunRef.current?.(null);
      return;
    }
    onLiveRunRef.current?.(status?.phase === 'capturing' && status.run_id && status.config_id
      ? { runId: status.run_id, configId: status.config_id } : null);
  }, [enabled, status?.phase, status?.config_id, status?.run_id]);
  useEffect(() => () => {
    onLiveRunRef.current?.(null);
  }, []);

  useEffect(() => {
    if (!enabled) return;
    onPhaseChangeRef.current?.(effectivePhase);
  }, [enabled, effectivePhase]);
  useEffect(() => () => {
    if (enabled) onPhaseChangeRef.current?.('idle');
  }, [enabled]);

  useEffect(() => {
    if (!enabled || !snapshot) return;
    const terminalRuns = (snapshot.runs ?? [snapshot.latest])
      .filter((run): run is RecordingStatus & { run_id: string } =>
        Boolean(run.run_id) && (run.phase === 'saved' || run.phase === 'canceled' || run.phase === 'failed'));
    const terminals = new Set(terminalRuns.map(run => JSON.stringify([run.run_id, run.phase])));
    const newlySettled = terminalRuns.filter(run => !observedCaptureTerminals.current.has(JSON.stringify([run.run_id, run.phase])));
    observedCaptureTerminals.current = terminals;
    if (newlySettled.some(run => run.phase === 'saved')) {
      awaitingAnalysisRef.current = true;
      wakeAnalysisRef.current();
    }
    // A preflight failure may have a run_id without a durable row. This only
    // requests a fresh read; the run database decides what is counted.
    if (newlySettled.length > 0) {
      const nonSaved = newlySettled.find(run => run.phase !== 'saved');
      onTerminalObservationRef.current?.(nonSaved ? { runId: nonSaved.run_id, phase: nonSaved.phase } : undefined);
    }
  }, [enabled, snapshot]);

  useEffect(() => {
    if (!enabled) {
      wakeCaptureRef.current = () => {};
      return;
    }
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      const expected = version.current;
      let nextDelay = 500;
      try {
        const response = parseSnapshot(await invoke<unknown>('develop.capture_status'));
        if (live && version.current === expected && !captureRequest.current) {
          setSnapshot(response);
          setError('');
          const busy = response.runs ? response.runs.some(activeRecording) : activeRecording(response.latest);
          if (busy) nextDelay = 150;
        }
      } catch (failure) {
        if (live && version.current === expected && !captureRequest.current) {
          setError(errorMessage(failure));
        }
      }
      if (live) timer = setTimeout(() => void refresh(), nextDelay);
    };
    const wake = (delayMs = 0) => {
      if (!live) return;
      clearTimeout(timer);
      timer = setTimeout(() => void refresh(), delayMs);
    };
    wakeCaptureRef.current = wake;
    void refresh();
    return () => {
      live = false;
      clearTimeout(timer);
      if (wakeCaptureRef.current === wake) wakeCaptureRef.current = () => {};
    };
  }, [enabled]);

  useEffect(() => {
    if (!enabled || !analysisSupported) {
      wakeAnalysisRef.current = () => {};
      return;
    }
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    let inFlight = false;
    let queued = false;
    async function refresh() {
      if (!live) return;
      if (inFlight) {
        queued = true;
        return;
      }
      inFlight = true;
      let nextDelay = awaitingAnalysisRef.current ? 120 : 500;
      try {
        const result = await invoke<AnalysisStatus>('develop.analysis_status');
        if (live && result && Object.prototype.hasOwnProperty.call(analysisPhases, result.phase)) {
          setAnalysis(result);
          const list = result.jobs?.length ? result.jobs : result.run_id ? [result] : [];
          const hasActive = list.some(job => ['verifying', 'queued', 'running', 'saving'].includes(job.phase));
          if (hasActive) {
            nextDelay = 120;
            awaitingAnalysisRef.current = true;
          }
          let newTerminal: { runId: string; phase: string } | null = null;
          for (const job of list) {
            if (!job.run_id || !job.attempt_id
              || !['succeeded', 'no_result', 'failed', 'canceled', 'interrupted'].includes(job.phase)) continue;
            const key = JSON.stringify([job.run_id, job.attempt_id, job.phase]);
            if (!observedAnalysisTerminals.current.has(key)) {
              observedAnalysisTerminals.current.add(key);
              newTerminal = { runId: job.run_id, phase: job.phase };
            }
          }
          if (newTerminal) {
            if (!hasActive) awaitingAnalysisRef.current = false;
            onTerminalObservationRef.current?.(newTerminal);
          } else if (!hasActive) {
            awaitingAnalysisRef.current = false;
          }
        }
      } catch (failure) {
        if (live) setError(errorMessage(failure));
      } finally {
        inFlight = false;
      }
      if (!live) return;
      if (queued) {
        queued = false;
        void refresh();
      } else {
        timer = setTimeout(() => void refresh(), nextDelay);
      }
    }
    const wake = () => {
      if (!live) return;
      clearTimeout(timer);
      void refresh();
    };
    wakeAnalysisRef.current = wake;
    void refresh();
    return () => {
      live = false;
      clearTimeout(timer);
      if (wakeAnalysisRef.current === wake) wakeAnalysisRef.current = () => {};
    };
  }, [enabled, analysisSupported]);

  async function requestAnalysis(method: 'develop.analysis_start' | 'develop.analysis_stop', params: Record<string, unknown>) {
    setAnalysisSending(true);
    setError('');
    try {
      const result = await invoke<AnalysisStatus>(method, params);
      if (result && Object.prototype.hasOwnProperty.call(analysisPhases, result.phase)) setAnalysis(result);
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setAnalysisSending(false);
    }
  }

  async function issue(method: 'develop.capture_start' | 'develop.capture_stop', params: Record<string, unknown>) {
    if (captureRequest.current) return;
    captureRequest.current = true;
    version.current += 1;
    setSending(true);
    setError('');
    try {
      const result = parseSnapshot(await invoke<unknown>(method, params));
      if (!result.latest.run_id || (method === 'develop.capture_stop' && result.latest.run_id !== params.run_id)
        || (method === 'develop.capture_start' && result.latest.config_id && result.latest.config_id !== params.config_id)) {
        throw new Error('无法核对刚提交的录音任务。');
      }
      version.current += 1;
      setSnapshot(result);
      setFocusedRun(result.latest.run_id);
      wakeCaptureRef.current(120);
    } catch (failure) {
      // A transport failure can arrive after dispatch. Require a new poll
      // before enabling another start.
      version.current += 1;
      setSnapshot(null);
      setError(errorMessage(failure));
    } finally {
      captureRequest.current = false;
      setSending(false);
    }
  }

  return {
    configId,
    snapshot,
    runs,
    status,
    active,
    anyActive,
    recoveryBlocks,
    canStart,
    localJob,
    canStop,
    savedRun,
    currentAnalysis,
    analysisActive,
    sending,
    analysisSending,
    error,
    setFocusedRun,
    issue,
    requestAnalysis,
  };
}

export type DevelopCaptureSession = ReturnType<typeof useDevelopCaptureSession>;

export function DevelopManualRecorder({ configs, workorder, available, controlsEnabled = true, analysisStartAvailable = true,
  analysisSupported, focusRun, onLiveRun, onTerminalObservation, onPhaseChange, session: externalSession }: {
  configs: readonly TestConfigChoice[];
  workorder: { barcode: string; product_model: string };
  available: boolean;
  controlsEnabled?: boolean;
  analysisStartAvailable?: boolean;
  analysisSupported?: boolean;
  focusRun?: string | null;
  onLiveRun?: (recording: { runId: string; configId: string } | null) => void;
  onTerminalObservation?: (info?: { runId?: string; phase?: string }) => void;
  onPhaseChange?: (phase: string) => void;
  session?: DevelopCaptureSession;
}) {
  const internalSession = useDevelopCaptureSession({
    enabled: !externalSession,
    configs,
    available,
    controlsEnabled,
    analysisSupported,
    focusRun,
    onLiveRun,
    onTerminalObservation,
    onPhaseChange,
  });
  const activeSession = externalSession ?? internalSession;
  const {
    configId, snapshot, runs, status, active, anyActive, recoveryBlocks,
    canStart, localJob, canStop, savedRun, currentAnalysis, analysisActive,
    sending, analysisSending, error, setFocusedRun, issue, requestAnalysis,
  } = activeSession;

  const liveMonitor = snapshot?.liveMonitor ?? null;
  const monitorTitle = liveMonitor
    ? liveMonitor.error || `${liveMonitor.output_device ?? 'WASAPI'} · 已播放 ${liveMonitor.played_frames ?? 0} 帧 · 丢帧 ${liveMonitor.dropped_frames ?? 0} · 欠载 ${liveMonitor.underruns ?? 0}`
    : '';
  const frameProgress = active && status?.target_frames
    ? Math.min(100, Math.round(((status.durable_frames ?? 0) / status.target_frames) * 100))
    : null;
  const statusBadgeText = currentAnalysis
    ? analysisPhases[currentAnalysis.phase]
    : status
      ? (frameProgress !== null ? `${phases[status.phase]} ${frameProgress}%` : phases[status.phase])
      : '核对录音状态';
  const statusBadgeTitle = active && status?.target_frames
    ? `已同步 ${status.durable_frames ?? 0} / ${status.target_frames} 帧`
    : undefined;
  const showAnalysisStart = Boolean(savedRun && !currentAnalysis && localJob && analysisStartAvailable);
  const showAnalysisCancel = Boolean(savedRun && analysisActive && localJob);
  const inlineIssue = error
    || (recoveryBlocks > 0 ? `仍有 ${recoveryBlocks} 个采样块留在内存，尚待恢复。` : '')
    || status?.detail
    || currentAnalysis?.detail
    || status?.volatile_recovery_error
    || '';

  return <>
    <div className="panel-heading"><h2>控制面板</h2>
      {liveMonitor?.enabled && <span className="status-badge live-monitor-pill" data-active={liveMonitor.active ? 'true' : 'false'}
        data-error={liveMonitor.error ? 'true' : 'false'} title={monitorTitle}>
        {liveMonitor.error ? '监听异常' : liveMonitor.active ? `监听中 CH${(liveMonitor.source_channel ?? 0) + 1}` : '监听待命'}
      </span>}
      <span className="status-badge" role="status" title={statusBadgeTitle}>
        {statusBadgeText}
      </span></div>
    <div className="control-buttons">
      <button type="button" className="primary" disabled={!canStart}
        onClick={() => { if (canStart) void issue('develop.capture_start', { config_id: configId, workorder }); }}>
        ▷ 开始测试
      </button>
      <button type="button" className="secondary" disabled={!canStop}
        onClick={() => { if (canStop && status?.run_id) void issue('develop.capture_stop', { run_id: status.run_id }); }}>
        □ 停止测试
      </button>
    </div>
    {runs && runs.length > 1 && <label className="develop-task-selector">当前录音任务<select value={status?.run_id ?? ''} disabled={sending || !controlsEnabled}
      onChange={event => setFocusedRun(event.target.value)}>
      {!status?.run_id && <option value="">请选择录音任务</option>}
      {runs.map(run => <option key={run.run_id} value={run.run_id}>
        {configs.find(config => config.config_id === run.config_id)?.config_name ?? `配置 ${run.config_id}`} · {phases[run.phase]}
      </option>)}
    </select></label>}
    {!active && !!status?.run_id && !!status.durable_frames && status.phase !== 'saved' &&
      <DevelopCaptureRecovery key={status.run_id} runId={status.run_id} available={!sending && controlsEnabled && analysisStartAvailable} />}
    {(showAnalysisStart || showAnalysisCancel) && <div className="control-buttons">
      {showAnalysisStart && savedRun && <button type="button" className="secondary" disabled={!available || !controlsEnabled || anyActive || analysisSending}
        onClick={() => void requestAnalysis('develop.analysis_start', { run_id: savedRun.run_id, audio_id: savedRun.audio_id })}>
        分析录音
      </button>}
      {showAnalysisCancel && <button type="button" className="secondary" disabled={analysisSending || !controlsEnabled}
        onClick={() => void requestAnalysis('develop.analysis_stop', { attempt_id: currentAnalysis?.attempt_id })}>
        取消分析
      </button>}
    </div>}
    {inlineIssue && <p className={`inline-pill-hint${error || recoveryBlocks > 0 ? ' error' : ''}`}
      role={error || recoveryBlocks > 0 ? 'alert' : 'status'} title={inlineIssue}>{inlineIssue}</p>}
    {status?.volatile_recovery_path && <p className="inline-pill-hint" role="status" title={`未同步样本的诊断副本已保存至 ${status.volatile_recovery_path}`}>已写入诊断恢复副本</p>}
  </>;
}
