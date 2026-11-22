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
};
type RecordingSnapshot = { latest: RecordingStatus; runs: RecordingStatus[] | null };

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
};

function parseStatus(value: unknown): RecordingStatus {
  if (value && typeof value === 'object' && 'phase' in value && typeof value.phase === 'string'
    && Object.prototype.hasOwnProperty.call(phases, value.phase)) return value as RecordingStatus;
  throw new Error('无法核对录音状态。');
}

function parseSnapshot(value: unknown): RecordingSnapshot {
  const latest = parseStatus(value);
  if (!('runs' in latest)) return { latest, runs: null };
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
  return { latest, runs };
}

function activeRecording(status: RecordingStatus) {
  return status.phase === 'preparing' || status.phase === 'capturing' || status.phase === 'saving';
}

export function DevelopManualRecorder({ configs, workorder, available, controlsEnabled = true, analysisStartAvailable = true,
  analysisSupported, focusRun, onLiveRun, onOpenAnalysis, onTerminalObservation }: {
  configs: readonly TestConfigChoice[];
  workorder: { barcode: string; product_model: string };
  available: boolean;
  controlsEnabled?: boolean;
  analysisStartAvailable?: boolean;
  analysisSupported?: boolean;
  focusRun?: string | null;
  onLiveRun?: (recording: { runId: string; configId: string } | null) => void;
  onOpenAnalysis?: (selection: HistoricalDashboardSelection) => void;
  onTerminalObservation?: () => void;
}) {
  const [snapshot, setSnapshot] = useState<RecordingSnapshot | null>(null);
  const [focusedRun, setFocusedRun] = useState<string | null>(null);
  const [sending, setSending] = useState(false);
  const [error, setError] = useState('');
  const [analysis, setAnalysis] = useState<AnalysisStatus | null>(null);
  const [analysisSending, setAnalysisSending] = useState(false);
  const version = useRef(0);
  const captureRequest = useRef(false);
  const observedCaptureTerminals = useRef(new Set<string>());
  const lastAnalysisTerminal = useRef('');
  const configId = configs[0]?.config_id;
  const runs = snapshot?.runs;
  const status = runs?.find(run => run.run_id === focusedRun) ?? snapshot?.latest;
  const active = status ? activeRecording(status) : false;
  const anyActive = runs ? runs.some(activeRecording) : active;
  const activeForConfig = runs ? runs.some(run => run.config_id === configId && activeRecording(run)) : anyActive;
  const recoveryBlocks = runs ? runs.reduce((total, run) => total + (run.volatile_recovery_blocks ?? 0), 0) : status?.volatile_recovery_blocks ?? 0;
  const canStart = controlsEnabled && available && snapshot !== null && !activeForConfig && !sending && !!configId && recoveryBlocks === 0;
  const localJob = status?.trigger_source !== 'PLC';
  const canStop = controlsEnabled && localJob && !!status?.run_id && !sending && !status.stop_requested
    && (status.phase === 'preparing' || status.phase === 'capturing');
  const savedRun = analysisSupported && status?.phase === 'saved' && status.audio_id ? status : null;
  const currentAnalysis = savedRun && analysis?.run_id === savedRun.run_id && analysis?.audio_id === savedRun.audio_id ? analysis : null;
  const analysisActive = currentAnalysis?.phase === 'verifying' || currentAnalysis?.phase === 'queued' || currentAnalysis?.phase === 'running';

  useEffect(() => { if (focusRun) setFocusedRun(focusRun); }, [focusRun]);
  useEffect(() => {
    onLiveRun?.(status?.phase === 'capturing' && status.run_id && status.config_id
      ? { runId: status.run_id, configId: status.config_id } : null);
    return () => onLiveRun?.(null);
  }, [onLiveRun, status?.phase, status?.config_id, status?.run_id]);

  useEffect(() => {
    if (!snapshot) return;
    const terminals = new Set((snapshot.runs ?? [snapshot.latest])
      .filter(run => run.run_id && (run.phase === 'canceled' || run.phase === 'failed'))
      .map(run => JSON.stringify([run.run_id, run.phase])));
    const changed = [...terminals].some(key => !observedCaptureTerminals.current.has(key));
    observedCaptureTerminals.current = terminals;
    // A preflight failure may have a run_id without a durable row. This only
    // requests a fresh read; the run database decides what is counted.
    if (changed) onTerminalObservation?.();
  }, [snapshot, onTerminalObservation]);

  useEffect(() => {
    if (!currentAnalysis?.run_id || !currentAnalysis.attempt_id
      || !['succeeded', 'no_result', 'failed', 'canceled', 'interrupted'].includes(currentAnalysis.phase)) return;
    const key = JSON.stringify([currentAnalysis.run_id, currentAnalysis.attempt_id, currentAnalysis.phase]);
    if (lastAnalysisTerminal.current === key) return;
    lastAnalysisTerminal.current = key;
    onTerminalObservation?.();
  }, [currentAnalysis?.run_id, currentAnalysis?.attempt_id, currentAnalysis?.phase, onTerminalObservation]);

  useEffect(() => {
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      const expected = version.current;
      try {
        const response = parseSnapshot(await invoke<unknown>('develop.capture_status'));
        if (live && version.current === expected && !captureRequest.current) setSnapshot(response);
      } catch (failure) {
        if (live && version.current === expected && !captureRequest.current) {
          setSnapshot(null);
          setError(errorMessage(failure));
        }
      }
      if (live) timer = setTimeout(() => void refresh(), 500);
    };
    void refresh();
    return () => { live = false; clearTimeout(timer); };
  }, []);

  useEffect(() => {
    const runId = savedRun?.run_id;
    const audioId = savedRun?.audio_id;
    if (!runId || !audioId) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    async function refresh() {
      try {
        const result = await invoke<AnalysisStatus>('develop.analysis_status', { run_id: runId, audio_id: audioId });
        if (live && result && Object.prototype.hasOwnProperty.call(analysisPhases, result.phase)
          && (result.phase === 'idle' || (result.run_id === runId && result.audio_id === audioId))) setAnalysis(result);
      } catch (failure) {
        if (live) setError(errorMessage(failure));
      }
      if (live) timer = setTimeout(() => void refresh(), 500);
    }
    void refresh();
    return () => { live = false; clearTimeout(timer); };
  }, [savedRun?.run_id, savedRun?.audio_id]);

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

  return <>
    <div className="panel-heading"><h2>控制面板</h2><span className="status-badge" role="status">
      {currentAnalysis ? analysisPhases[currentAnalysis.phase] : status ? phases[status.phase] : '核对录音状态'}
    </span></div>
    <div className="control-buttons">
      <button type="button" className="primary" disabled={!canStart}
        onClick={() => { if (canStart) void issue('develop.capture_start', { config_id: configId, workorder }); }}>
        ▷ 开始测试
      </button>
      <button type="button" className="secondary" disabled={!canStop}
        onClick={() => { if (canStop) void issue('develop.capture_stop', { run_id: status.run_id }); }}>
        □ 停止测试
      </button>
    </div>
    {runs && runs.length > 1 && <label>当前录音任务<select value={status?.run_id ?? ''} disabled={sending || !controlsEnabled}
      onChange={event => setFocusedRun(event.target.value)}>
      {!status?.run_id && <option value="">请选择录音任务</option>}
      {runs.map(run => <option key={run.run_id} value={run.run_id}>
        {configs.find(config => config.config_id === run.config_id)?.config_name ?? `配置 ${run.config_id}`} · {phases[run.phase]}
      </option>)}
    </select></label>}
    {active && !!status?.target_frames && <p className="disabled-hint">已同步 {status.durable_frames ?? 0} / {status.target_frames} 帧</p>}
    {!active && !!status?.run_id && !!status.durable_frames && status.phase !== 'saved' &&
      <DevelopCaptureRecovery key={status.run_id} runId={status.run_id} available={!sending && controlsEnabled && analysisStartAvailable} />}
    {savedRun && <div className="control-buttons">
      {!currentAnalysis && localJob && analysisStartAvailable && <button type="button" className="secondary" disabled={!available || !controlsEnabled || anyActive || analysisSending}
        onClick={() => void requestAnalysis('develop.analysis_start', { run_id: savedRun.run_id, audio_id: savedRun.audio_id })}>
        分析录音
      </button>}
      {analysisActive && localJob && <button type="button" className="secondary" disabled={analysisSending || !controlsEnabled}
        onClick={() => void requestAnalysis('develop.analysis_stop', { attempt_id: currentAnalysis?.attempt_id })}>
        取消分析
      </button>}
      {currentAnalysis?.phase === 'succeeded' && savedRun.run_id && savedRun.config_id
        && currentAnalysis.causal_revision && currentAnalysis.attempt_id && onOpenAnalysis &&
        <button type="button" className="secondary" disabled={!controlsEnabled} onClick={() => {
          if (savedRun.run_id && savedRun.config_id && currentAnalysis.causal_revision && currentAnalysis.attempt_id) {
            onOpenAnalysis({ runId: savedRun.run_id, configId: savedRun.config_id, causalRevision: currentAnalysis.causal_revision,
              manualRevision: null, successfulAttemptId: currentAnalysis.attempt_id });
          }
        }}>查看已保存分析</button>}
    </div>}
    {currentAnalysis?.detail && <p role="status">{currentAnalysis.detail}</p>}
    {recoveryBlocks > 0 && <p role="alert">仍有 {recoveryBlocks} 个采样块留在内存，尚待恢复。</p>}
    {status?.volatile_recovery_path && <p role="status">未同步样本的诊断副本已保存至 {status.volatile_recovery_path}</p>}
    {status?.volatile_recovery_error && <p className="disabled-hint">{status.volatile_recovery_error}</p>}
    {status?.detail && <p className="disabled-hint">{status.detail}</p>}
    {error && <p role="alert">{error}</p>}
  </>;
}
