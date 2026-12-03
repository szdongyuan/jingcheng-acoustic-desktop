import { useEffect, useRef, useState } from 'react';
import { errorMessage, invoke } from './backend';
import { dictionary } from './analysisData';
import { DevelopCaptureRecovery } from './DevelopCaptureRecovery';
import type { DevelopFactoryStation } from './developFactory';
import { parseLiveLoudness, parseLiveSpl } from './livePreview';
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
type Workorder = { sn: string | null; model: string | null };
export type LiveMetrics = { sourceChannel: number; spl: ReturnType<typeof parseLiveSpl>; loudness: ReturnType<typeof parseLiveLoudness> };
type LiveStage = 'pending' | 'preparing' | 'capturing' | 'saving' | 'commit_pending' | 'awaiting_analysis'
  | 'analyzing' | 'reconciling_disappeared' | 'awaiting_history';
export type LiveRun = {
  captureId: string;
  runId: string;
  configId: string;
  startSeq: number;
  triggerSource?: RecordingStatus['trigger_source'];
  workorder: Workorder | null;
  audioId?: string | null;
  lastLiveMetrics?: LiveMetrics | null;
  torque?: number | null;
  stage: LiveStage;
  label: string;
};
type Lifecycle = LiveRun & { captureObserved?: boolean; settledAtEpoch?: number; analysisAttemptId?: string };
type ExactHistoryState = 'missing' | 'active' | 'settled';
type AttemptObservation = 'active' | { terminalAtEpoch: number };
const liveLabels = {
  pending: '正在提交录音', preparing: phases.preparing, capturing: phases.capturing, saving: phases.saving,
  commit_pending: phases.commit_pending, awaiting_analysis: phases.saved, analyzing: '分析中',
  reconciling_disappeared: '录音状态待核对', awaiting_history: '等待历史结果',
} satisfies Record<LiveStage, string>;
const preTerminalCapture = new Set<LiveStage>(['preparing', 'capturing', 'saving', 'commit_pending']);
const activeAnalysis = new Set<AnalysisStatus['phase']>(['verifying', 'queued', 'running', 'saving', 'commit_pending']);
const terminalAnalysis = new Set<AnalysisStatus['phase']>(['succeeded', 'no_result', 'failed', 'canceled', 'interrupted']);
type RecordingStatus = {
  phase: Phase;
  capture_id?: string;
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
  workorder?: Workorder | null;
  live_metrics?: LiveMetrics | null;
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

function parseWorkorder(value: unknown): Workorder | null {
  const raw = dictionary(value);
  const clean = (text: unknown) => typeof text === 'string' ? text.trim() || null : null;
  const sn = clean(raw?.sn ?? raw?.barcode);
  const model = clean(raw?.model ?? raw?.product_model);
  return sn || model ? { sn, model } : null;
}

function mergeWorkorder(first?: Workorder | null, fallback?: Workorder | null): Workorder | null {
  const sn = first?.sn ?? fallback?.sn ?? null;
  const model = first?.model ?? fallback?.model ?? null;
  return sn || model ? { sn, model } : null;
}

function parseStatus(value: unknown): RecordingStatus {
  const raw = dictionary(value);
  if (!raw || typeof raw.phase !== 'string' || !Object.hasOwn(phases, raw.phase)) throw new Error('无法核对录音状态。');
  const metrics = dictionary(raw.live_metrics);
  const source = metrics?.source_channel;
  const spl = parseLiveSpl(metrics?.spl);
  const loudness = parseLiveLoudness(metrics?.loudness);
  return { ...raw as RecordingStatus, workorder: parseWorkorder(raw.workorder),
    live_metrics: typeof source === 'number' && Number.isSafeInteger(source) && source >= 0 && (spl || loudness)
      ? { sourceChannel: source, spl, loudness } : null };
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

function statusCaptureId(status: RecordingStatus): string | undefined {
  return typeof status.capture_id === 'string' && status.capture_id ? status.capture_id : status.run_id;
}

function findLifecycleByRunId(ledger: Map<string, Lifecycle>, runId: string): Lifecycle | undefined {
  const direct = ledger.get(runId);
  if (direct) return direct;
  for (const run of ledger.values()) {
    if (run.runId === runId) return run;
  }
  return undefined;
}

function parseSnapshot(value: unknown): RecordingSnapshot {
  const latest = parseStatus(value);
  const liveMonitor = parseLiveMonitor(latest.live_monitor);
  const raw = dictionary(value)!;
  if (!Object.hasOwn(raw, 'runs')) return { latest, runs: null, liveMonitor };
  if (!Array.isArray(raw.runs)) throw new Error('无法核对录音任务列表。');
  const seenCapture = new Set<string>();
  const seenRun = new Set<string>();
  const runs = raw.runs.map(run => {
    const status = parseStatus(run);
    const captureId = statusCaptureId(status);
    if (typeof status.run_id !== 'string' || !status.run_id || !captureId
      || typeof status.config_id !== 'string' || !status.config_id
      || seenCapture.has(captureId) || seenRun.has(status.run_id) || status.phase === 'idle') {
      throw new Error('无法核对录音任务列表。');
    }
    seenCapture.add(captureId);
    seenRun.add(status.run_id);
    return status;
  });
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
  pinnedRunId,
  onPendingRunResolved,
  historyEpoch = 0,
  factoryStations,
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
  pinnedRunId?: string | null;
  onPendingRunResolved?: (tempKey: string, runId: string | null) => void;
  historyEpoch?: number;
  factoryStations?: readonly DevelopFactoryStation[];
  onLiveRun?: (recording: { captureId: string; runId: string; configId: string } | null) => void;
  onTerminalObservation?: (info?: { runId?: string; phase?: string }) => void;
  onPhaseChange?: (phase: string) => void;
}) {
  const [snapshot, setSnapshot] = useState<RecordingSnapshot | null>(null);
  const snapshotRef = useRef<RecordingSnapshot | null>(null);
  const [liveRuns, setLiveRuns] = useState<LiveRun[]>([]);
  const lifecycleByCaptureId = useRef(new Map<string, Lifecycle>());
  // Suppress stale capture/station snapshots. Retain metadata only if a new analysis may re-enter.
  const closedRuns = useRef(new Map<string, Lifecycle | null>());
  const closedByRunId = useRef(new Map<string, string>());
  const historyChecks = useRef(new Set<Lifecycle>());
  const startSeq = useRef(0);
  const settings = useRef({ pinnedRunId, onPendingRunResolved, historyEpoch, analysisSupported, factoryStations });
  settings.current = { pinnedRunId, onPendingRunResolved, historyEpoch, analysisSupported, factoryStations };
  const [focusedRun, setFocusedRun] = useState<string | null>(null);
  const [sending, setSending] = useState(false);
  const [error, setError] = useState('');
  const [analysisJobs, setAnalysisJobs] = useState<AnalysisStatus[]>([]);
  const version = useRef(0);
  const captureRequest = useRef(false);
  const latestAnalysisJobs = useRef<AnalysisStatus[]>([]);
  const observedAttempts = useRef(new Map<string, AttemptObservation>());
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
  const matchesStatusKey = (run: RecordingStatus, key: string | null) =>
    key != null && (statusCaptureId(run) === key || run.run_id === key);
  const status = pinnedRunId != null ? runs?.find(run => matchesStatusKey(run, pinnedRunId)) ?? null
    : runs?.find(run => matchesStatusKey(run, focusedRun)) ?? snapshot?.latest;
  const active = status ? activeRecording(status) : false;
  const anyActive = Boolean(runs?.some(activeRecording) || (snapshot && activeRecording(snapshot.latest))
    || liveRuns.some(run => run.stage === 'pending' || (preTerminalCapture.has(run.stage) && run.stage !== 'commit_pending')));
  const activeCount = runs ? runs.filter(activeRecording).length : (active ? 1 : 0);
  const atCapacity = activeCount >= 6;
  const recoveryBlocks = runs ? runs.reduce((total, run) => total + (run.volatile_recovery_blocks ?? 0), 0) : status?.volatile_recovery_blocks ?? 0;
  const canStart = enabled && controlsEnabled && available && snapshot !== null && !atCapacity && !sending && !!configId && recoveryBlocks === 0;
  const localJob = status?.trigger_source !== 'PLC';
  const pinnedStage = pinnedRunId == null ? null
    : liveRuns.find(run => run.captureId === pinnedRunId || run.runId === pinnedRunId)?.stage;
  const canStop = enabled && controlsEnabled && localJob && !!status?.run_id && !sending && !status.stop_requested
    && (status.phase === 'preparing' || status.phase === 'capturing')
    && (pinnedRunId == null || pinnedStage === 'preparing' || pinnedStage === 'capturing');
  const savedRun = analysisSupported && status?.phase === 'saved' && status.audio_id ? status : null;
  const currentAnalysis = savedRun
    ? analysisJobs.find(item => item.run_id === savedRun.run_id && item.audio_id === savedRun.audio_id) ?? null
    : null;
  const effectivePhase = !enabled || !available
    ? 'idle'
    : savedRun && currentAnalysis
      ? `analysis:${currentAnalysis.phase}`
      : (status?.phase ?? 'idle');

  useEffect(() => {
    if (enabled && focusRun) setFocusedRun(focusRun);
  }, [enabled, focusRun]);

  function publishRuns() {
    setLiveRuns([...lifecycleByCaptureId.current.values()].sort((a, b) => b.startSeq - a.startSeq));
  }

  function findClosedByRunId(runId: string): Lifecycle | null | undefined {
    if (closedRuns.current.has(runId)) return closedRuns.current.get(runId);
    const closedCaptureId = closedByRunId.current.get(runId);
    return closedCaptureId ? closedRuns.current.get(closedCaptureId) : undefined;
  }

  function isClosed(captureId: string, runId: string): boolean {
    return closedRuns.current.has(captureId) || closedByRunId.current.has(runId);
  }

  function publishSnapshot(next: RecordingSnapshot | null) {
    snapshotRef.current = next;
    setSnapshot(next);
  }

  function observeTerminal(runId: string, phase?: string, attemptId?: string): number {
    const previous = attemptId ? observedAttempts.current.get(attemptId) : undefined;
    if (previous && previous !== 'active') return previous.terminalAtEpoch;
    const terminalAtEpoch = settings.current.historyEpoch + 1;
    if (attemptId) observedAttempts.current.set(attemptId, { terminalAtEpoch });
    onTerminalObservationRef.current?.({ runId, phase });
    return terminalAtEpoch;
  }

  function settle(run: Lifecycle, stage: 'awaiting_history' | 'reconciling_disappeared', phase?: string, attemptId?: string): Lifecycle {
    return { ...run, stage, label: liveLabels[stage], settledAtEpoch: observeTerminal(run.runId, phase, attemptId) };
  }

  function observeAnalysis(run: Lifecycle, job: AnalysisStatus, freshAttempt = false): Lifecycle {
    const terminal = terminalAnalysis.has(job.phase);
    const differentTerminal = terminal && job.attempt_id && job.attempt_id !== run.analysisAttemptId;
    if ((run.stage === 'awaiting_history' && !freshAttempt && !differentTerminal) || job.phase === 'idle') return run;
    const audioId = job.audio_id ?? run.audioId;
    const analysisAttemptId = job.attempt_id ?? run.analysisAttemptId;
    if (terminal) {
      return settle({ ...run, audioId, analysisAttemptId }, 'awaiting_history', job.phase, job.attempt_id);
    }
    const label = analysisPhases[job.phase];
    if (run.stage === 'analyzing' && run.label === label && run.audioId === audioId && run.analysisAttemptId === analysisAttemptId) return run;
    return { ...run, stage: 'analyzing', label, audioId, analysisAttemptId, settledAtEpoch: undefined };
  }

  function observeDisappearance(run: Lifecycle): Lifecycle {
    const reconciling = settle(run, 'reconciling_disappeared', 'disappeared');
    const job = latestAnalysisJobs.current.find(item => item.run_id === run.runId);
    return job ? observeAnalysis(reconciling, job) : reconciling;
  }

  function enrichFromStation(run: Lifecycle, station: DevelopFactoryStation): Lifecycle {
    // Keep the in-flight exact lookup tied to this disappearance observation.
    if (run.stage === 'reconciling_disappeared') return run;
    const merged = { ...run, workorder: mergeWorkorder(run.workorder, station.workorder), torque: station.workorder?.torque ?? run.torque };
    if (run.stage === 'awaiting_history') return merged;
    switch (station.runPhase) {
      case 'analyzing':
        return run.stage === 'analyzing' ? merged : { ...merged, stage: 'analyzing', label: liveLabels.analyzing };
      case 'sending_result':
      case 'confirmed':
        return settle(merged, 'awaiting_history', 'succeeded');
      case 'faulted':
        // Factory failure alone cannot resolve an uncertain capture commit.
        return !run.captureObserved || run.stage === 'analyzing' || run.stage === 'awaiting_analysis'
          ? settle(merged, 'awaiting_history', 'failed') : merged;
      case 'capturing':
        return !run.captureObserved && run.stage === 'preparing' ? { ...merged, stage: 'capturing', label: liveLabels.capturing } : merged;
      default:
        return merged;
    }
  }

  function ingestCapture(next: RecordingSnapshot, completePoll: boolean) {
    const ledger = lifecycleByCaptureId.current;
    const candidates = next.runs ?? [next.latest];
    const visible = new Set<string>();
    for (const candidate of candidates) {
      const cid = statusCaptureId(candidate);
      if (cid) visible.add(cid);
      if (candidate.run_id) visible.add(candidate.run_id);
    }
    const pending = [...ledger.values()].filter(run => run.stage === 'pending');
    const ordered = candidates.flatMap(status => {
      const { run_id: runId, config_id: configId, phase } = status;
      const captureId = statusCaptureId(status);
      if (!runId || !captureId || !configId || phase === 'idle' || isClosed(captureId, runId)) return [];
      const prior = ledger.get(captureId)
        ?? [...ledger.values()].find(item => !item.captureObserved && item.runId === runId);
      // A concurrent start's receipt, not an unrelated poll/receipt, owns its key handoff.
      if (!prior && pending.some(run => run.configId === configId && run.triggerSource === status.trigger_source)) return [];
      return [{ status, captureId, runId, configId, phase, prior }];
    });
    const backfilledSeq = new Map<string, number>();
    let previousSeq = 0;
    let gapStart = 0;
    const interpolateGap = (end: number, upper: number) => {
      // If fixed anchors disagree, still keep backfill below the next one.
      const lower = previousSeq < upper ? previousSeq : 0;
      const count = end - gapStart;
      for (let offset = 0; offset < count; offset++) {
        backfilledSeq.set(ordered[gapStart + offset].captureId, lower + (upper - lower) * (offset + 1) / (count + 1));
      }
    };
    for (const [index, { prior }] of ordered.entries()) {
      // A station-only card gets its authoritative position on the first capture observation.
      if (!prior?.captureObserved) continue;
      interpolateGap(index, prior.startSeq);
      previousSeq = prior.startSeq;
      gapStart = index + 1;
    }
    if (pending.length && gapStart < ordered.length) {
      // A local start that has not been acknowledged yet is newer than this backfill.
      const minPendingSeq = Math.min(...pending.map(run => run.startSeq));
      if (minPendingSeq > previousSeq) interpolateGap(ordered.length, minPendingSeq);
    }
    let newlyArrived: string | undefined;
    let wakeAnalysis = false;
    for (const { status, captureId, runId, configId, phase, prior } of ordered) {
      if (prior && prior.captureId !== captureId) {
        ledger.delete(prior.captureId);
        settings.current.onPendingRunResolved?.(prior.captureId, captureId);
      }
      if (!prior?.captureObserved && activeRecording(status)) newlyArrived = captureId;
      const seq = prior?.captureObserved ? prior.startSeq : backfilledSeq.get(captureId) ?? ++startSeq.current;
      let run: Lifecycle = {
        ...prior, captureId, runId, configId, startSeq: seq, captureObserved: true,
        triggerSource: status.trigger_source ?? prior?.triggerSource,
        workorder: mergeWorkorder(status.workorder, prior?.workorder), audioId: status.audio_id ?? prior?.audioId,
        lastLiveMetrics: status.live_metrics ? { ...status.live_metrics,
          spl: status.live_metrics.spl ?? prior?.lastLiveMetrics?.spl ?? null,
          loudness: status.live_metrics.loudness ?? prior?.lastLiveMetrics?.loudness ?? null,
        } : prior?.lastLiveMetrics,
        stage: prior?.stage ?? 'preparing', label: prior?.label ?? liveLabels.preparing,
      };
      if (phase === 'saved' || phase === 'failed' || phase === 'canceled') {
        if (run.stage !== 'awaiting_history' && run.stage !== 'analyzing' && run.stage !== 'awaiting_analysis') {
          if (phase === 'saved' && settings.current.analysisSupported) {
            run = { ...run, stage: 'awaiting_analysis', label: liveLabels.awaiting_analysis, settledAtEpoch: undefined };
            wakeAnalysis = true;
            onTerminalObservationRef.current?.({ runId, phase });
          } else {
            run = settle(run, 'awaiting_history', phase);
          }
        }
      } else if (run.stage !== 'analyzing' && run.stage !== 'awaiting_history' && run.stage !== 'awaiting_analysis') {
        const progress = activeRecording(status) && status.target_frames
          ? ` ${Math.min(100, Math.round(100 * (status.durable_frames ?? 0) / status.target_frames))}%` : '';
        run = { ...run, stage: phase, label: `${liveLabels[phase]}${progress}`, settledAtEpoch: undefined };
      }
      const job = latestAnalysisJobs.current.find(item => item.run_id === runId);
      if (job) run = observeAnalysis(run, job);
      const station = settings.current.factoryStations?.find(item =>
        item.captureId ? item.captureId === captureId : item.runId === runId);
      if (station) run = enrichFromStation(run, station);
      ledger.set(captureId, run);
    }
    if (completePoll && next.runs) {
      for (const run of ledger.values()) {
        if (!run.captureObserved || visible.has(run.captureId) || visible.has(run.runId) || !preTerminalCapture.has(run.stage)) continue;
        ledger.set(run.captureId, observeDisappearance(run));
        wakeAnalysis = true;
      }
    }
    publishSnapshot(next);
    publishRuns();
    if (newlyArrived && settings.current.pinnedRunId == null) setFocusedRun(newlyArrived);
    if (wakeAnalysis) wakeAnalysisRef.current();
  }

  function registerPendingIntent(configId: string, workorder: unknown, triggerSource: 'MANUAL' | 'SCANNER') {
    const seq = ++startSeq.current;
    const tempKey = `pending:${seq}`;
    lifecycleByCaptureId.current.set(tempKey, { captureId: tempKey, runId: tempKey, configId, startSeq: seq, triggerSource,
      workorder: parseWorkorder(workorder), stage: 'pending', label: liveLabels.pending });
    publishRuns();
    return tempKey;
  }

  function adoptScanReceipt(tempKey: string, receipt: unknown) {
    const ledger = lifecycleByCaptureId.current;
    const pending = ledger.get(tempKey);
    if (!pending) return; // The session ended before the receipt arrived.
    const raw = dictionary(receipt);
    const runId = raw?.run_id;
    const captureId = typeof raw?.capture_id === 'string' && raw.capture_id ? raw.capture_id : runId;
    if (typeof runId !== 'string' || !runId || runId.startsWith('pending:')
      || typeof captureId !== 'string' || !captureId || captureId.startsWith('pending:')
      || (raw?.config_id !== undefined && raw.config_id !== pending.configId)) throw new Error('无法核对刚提交的录音任务。');
    // Older scanner bridges may only acknowledge the run ID.
    const phase = pending.triggerSource === 'SCANNER' ? 'preparing' : undefined;
    const next = parseSnapshot({ phase, config_id: pending.configId, trigger_source: pending.triggerSource, ...raw });
    if (!next.runs?.some(run => statusCaptureId(run) === captureId || run.run_id === runId)) {
      next.runs = [...(next.runs ?? snapshotRef.current?.runs ?? []).filter(
        run => statusCaptureId(run) !== captureId && run.run_id !== runId,
      ), next.latest];
    }
    const existing = ledger.get(captureId) ?? findLifecycleByRunId(ledger, runId);
    ledger.delete(tempKey);
    if (existing && existing.captureId !== captureId) ledger.delete(existing.captureId);
    ledger.set(captureId, { ...pending, ...existing, captureId, runId, startSeq: pending.startSeq,
      workorder: mergeWorkorder(existing?.workorder, pending.workorder), captureObserved: true });
    version.current += 1;
    settings.current.onPendingRunResolved?.(tempKey, captureId);
    if (settings.current.pinnedRunId == null || settings.current.pinnedRunId === tempKey) setFocusedRun(captureId);
    ingestCapture(next, false);
  }

  function rejectPendingIntent(tempKey: string) {
    if (!lifecycleByCaptureId.current.delete(tempKey)) return;
    settings.current.onPendingRunResolved?.(tempKey, null);
    publishRuns();
  }

  function ackHistorySettled(epoch: number, rows: readonly { runId: string; state: string }[], configIds: readonly string[],
    lookup: (run: LiveRun, isActive: () => boolean) => Promise<ExactHistoryState | undefined>) {
    const ledger = lifecycleByCaptureId.current;
    const states = new Map(rows.map(row => [row.runId, row.state]));
    const close = (run: Lifecycle, settled: boolean) => {
      closedRuns.current.set(run.captureId, settled ? null : run);
      closedByRunId.current.set(run.runId, run.captureId);
      if (closedRuns.current.size > 256) closedRuns.current.delete(closedRuns.current.keys().next().value!);
      if (closedByRunId.current.size > 256) closedByRunId.current.delete(closedByRunId.current.keys().next().value!);
      if (!settled) settings.current.onPendingRunResolved?.(run.captureId, null);
      else if (run.captureId !== run.runId) settings.current.onPendingRunResolved?.(run.captureId, run.runId);
      return ledger.delete(run.captureId);
    };
    let changed = false;
    for (const run of ledger.values()) {
      const state = states.get(run.runId);
      if (run.settledAtEpoch !== undefined && epoch < run.settledAtEpoch) continue;
      if (state && state !== 'ACTIVE') {
        changed = close(run, true) || changed;
      } else if (run.stage === 'awaiting_history' && configIds.includes(run.configId)) {
        changed = close(run, false) || changed;
      } else if (run.stage === 'reconciling_disappeared' && !state && !historyChecks.current.has(run)) {
        const isActive = () => ledger.get(run.captureId) === run;
        historyChecks.current.add(run);
        void lookup(run, isActive).then(result => {
          if (isActive() && (result === 'missing' || result === 'settled') && close(run, result === 'settled')) publishRuns();
        }).catch(() => { /* An unavailable read is not evidence of absence. */ })
          .finally(() => historyChecks.current.delete(run));
      }
    }
    if (changed) publishRuns();
  }

  useEffect(() => {
    if (!enabled) {
      version.current += 1;
      captureRequest.current = false;
      lifecycleByCaptureId.current.clear();
      closedRuns.current.clear();
      closedByRunId.current.clear();
      latestAnalysisJobs.current = [];
      observedAttempts.current.clear();
      publishRuns();
      publishSnapshot(null);
      setFocusedRun(null);
      setSending(false);
      setError('');
      setAnalysisJobs([]);
    }
  }, [enabled]);

  useEffect(() => {
    if (!enabled || !factoryStations) return;
    const ledger = lifecycleByCaptureId.current;
    const stationIds = new Set<string>();
    let changed = false;
    let wakeAnalysis = false;
    for (const station of factoryStations) {
      const runId = station.runId;
      const captureId = station.captureId ?? runId;
      if (!runId || !captureId || isClosed(captureId, runId)) continue;
      stationIds.add(captureId);
      stationIds.add(runId);
      const prior = ledger.get(captureId) ?? findLifecycleByRunId(ledger, runId);
      if (prior && prior.captureId !== captureId) {
        ledger.delete(prior.captureId);
        settings.current.onPendingRunResolved?.(prior.captureId, captureId);
      }
      const run: Lifecycle = prior
        ? { ...prior, captureId, runId }
        : { captureId, runId, configId: station.configId, startSeq: ++startSeq.current,
            triggerSource: 'PLC', stage: 'preparing', label: liveLabels.preparing, workorder: null };
      ledger.set(captureId, enrichFromStation(run, station));
      changed = true;
    }
    for (const run of ledger.values()) {
      if (run.triggerSource !== 'PLC' || run.captureObserved || stationIds.has(run.captureId) || stationIds.has(run.runId) || !preTerminalCapture.has(run.stage)) continue;
      ledger.set(run.captureId, observeDisappearance(run));
      changed = wakeAnalysis = true;
    }
    if (changed) publishRuns();
    if (wakeAnalysis) wakeAnalysisRef.current();
  }, [enabled, factoryStations]);

  useEffect(() => {
    if (!enabled) {
      onLiveRunRef.current?.(null);
      return;
    }
    const captureId = status ? statusCaptureId(status) : undefined;
    onLiveRunRef.current?.(status?.phase === 'capturing' && captureId && status.run_id && status.config_id
      ? { captureId, runId: status.run_id, configId: status.config_id } : null);
  }, [enabled, status?.phase, status?.capture_id, status?.config_id, status?.run_id]);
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
    if (!enabled) {
      wakeCaptureRef.current = () => {};
      return;
    }
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    let inFlight = false;
    let queuedDelay: number | undefined;
    const refresh = async () => {
      const expected = version.current;
      inFlight = true;
      let nextDelay = 500;
      try {
        const response = parseSnapshot(await invoke<unknown>('develop.capture_status'));
        if (live && version.current === expected && !captureRequest.current) {
          ingestCapture(response, true);
          setError('');
          if (response.runs?.some(activeRecording) || activeRecording(response.latest)) nextDelay = 150;
        }
      } catch (failure) {
        if (live && version.current === expected && !captureRequest.current) {
          setError(errorMessage(failure));
        }
      } finally {
        inFlight = false;
        if (live) timer = setTimeout(() => void refresh(), queuedDelay ?? nextDelay);
        queuedDelay = undefined;
      }
    };
    const wake = (delayMs = 0) => {
      if (!live) return;
      clearTimeout(timer);
      if (inFlight) queuedDelay = delayMs;
      else timer = setTimeout(() => void refresh(), delayMs);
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
      let nextDelay = 500;
      try {
        const result = await invoke<AnalysisStatus>('develop.analysis_status');
        if (live && result && Object.hasOwn(analysisPhases, result.phase)) {
          const jobs = Array.isArray(result.jobs) && result.jobs.length ? result.jobs : [result];
          const ledger = lifecycleByCaptureId.current;
          const displayedAttempts = new Map(latestAnalysisJobs.current.map(job => [job.run_id, job.attempt_id]));
          const currentJobs = new Map<string, { job: AnalysisStatus; priority: number }>();
          for (const job of jobs) {
            const runId = job?.run_id;
            if (!runId || job.phase === 'idle' || !Object.hasOwn(analysisPhases, job.phase)) continue;
            const attemptId = job.attempt_id;
            const previous = attemptId ? observedAttempts.current.get(attemptId) : undefined;
            const wasTerminal = previous !== undefined && previous !== 'active';
            const active = activeAnalysis.has(job.phase);
            const newTerminal = attemptId && terminalAnalysis.has(job.phase) && !wasTerminal;
            // Observe every completion, even when a different attempt drives the card.
            if (newTerminal) observeTerminal(runId, job.phase, attemptId);
            const trackedAttempt = findLifecycleByRunId(ledger, runId)?.analysisAttemptId
              ?? displayedAttempts.get(runId)
              ?? findClosedByRunId(runId)?.analysisAttemptId;
            const isTop = result.run_id === runId && !!result.attempt_id && attemptId === result.attempt_id;
            if (wasTerminal && !isTop && !active && trackedAttempt && trackedAttempt !== attemptId) continue;
            const priority = active ? 3 : isTop ? 2 : newTerminal ? 1 : 0;
            const current = currentJobs.get(runId);
            // Later entries win ties among FIFO archived attempts.
            if (!current || priority >= current.priority) currentJobs.set(runId, { job, priority });
          }
          latestAnalysisJobs.current = [...currentJobs.values()].map(({ job }) => job);
          setAnalysisJobs(latestAnalysisJobs.current);
          let changed = false;
          for (const [runId, { job }] of currentJobs) {
            const attemptId = job.attempt_id;
            const active = activeAnalysis.has(job.phase);
            const freshAttempt = active && !!attemptId && !observedAttempts.current.has(attemptId);
            const run = findLifecycleByRunId(ledger, runId) ?? (freshAttempt ? findClosedByRunId(runId) : null);
            if (active) nextDelay = 120;
            if (run) {
              const next = observeAnalysis(run, job, freshAttempt);
              if (run !== next) {
                closedRuns.current.delete(run.captureId);
                closedByRunId.current.delete(runId);
                ledger.set(run.captureId, next);
                changed = true;
              }
            }
            if (freshAttempt) observedAttempts.current.set(attemptId, 'active');
          }
          if (changed) publishRuns();
          if ([...ledger.values()].some(run => run.stage === 'awaiting_analysis' || run.stage === 'reconciling_disappeared')) nextDelay = 120;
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

  async function issue(method: 'develop.capture_start' | 'develop.capture_stop', params: Record<string, unknown>) {
    if (captureRequest.current) return;
    captureRequest.current = true;
    version.current += 1;
    const tempKey = method === 'develop.capture_start' && typeof params.config_id === 'string'
      ? registerPendingIntent(params.config_id, params.workorder, 'MANUAL') : null;
    setSending(true);
    setError('');
    try {
      const receipt = await invoke<unknown>(method, params);
      if (tempKey) {
        adoptScanReceipt(tempKey, receipt);
      } else {
        const result = parseSnapshot(receipt);
        const latestCaptureId = statusCaptureId(result.latest);
        if (!result.latest.run_id || (result.latest.run_id !== params.run_id && latestCaptureId !== params.run_id)) {
          throw new Error('无法核对刚提交的录音任务。');
        }
        version.current += 1;
        ingestCapture(result, false);
      }
    } catch (failure) {
      if (tempKey) rejectPendingIntent(tempKey);
      // A transport failure can arrive after dispatch. Require a new poll
      // before enabling another start.
      version.current += 1;
      publishSnapshot(null);
      setError(errorMessage(failure));
    } finally {
      captureRequest.current = false;
      setSending(false);
      wakeCaptureRef.current(120);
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
    canStop,
    currentAnalysis,
    analysisJobs,
    liveRuns,
    sending,
    error,
    setFocusedRun,
    registerPendingIntent,
    adoptScanReceipt,
    rejectPendingIntent,
    ackHistorySettled,
    wakeCapture: (delayMs?: number) => wakeCaptureRef.current(delayMs),
    issue,
  };
}

export type DevelopCaptureSession = ReturnType<typeof useDevelopCaptureSession>;

export function DevelopManualRecorder({ configs, workorder, available, controlsEnabled = true, captureRecoveryAvailable = true,
  analysisSupported, focusRun, onLiveRun, onTerminalObservation, onPhaseChange, session: externalSession }: {
  configs: readonly TestConfigChoice[];
  workorder: { barcode: string; product_model: string };
  available: boolean;
  controlsEnabled?: boolean;
  captureRecoveryAvailable?: boolean;
  analysisSupported?: boolean;
  focusRun?: string | null;
  onLiveRun?: (recording: { captureId: string; runId: string; configId: string } | null) => void;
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
    configId, snapshot, runs, status, active, recoveryBlocks,
    canStart, canStop, currentAnalysis, sending, error, setFocusedRun, issue,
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
  const multipleTasks = (runs?.length ?? 0) > 1;
  const taskId = (multipleTasks ? status?.run_id : runs?.[0]?.run_id) ?? '';
  const inlineIssue = error
    || (recoveryBlocks > 0 ? `仍有 ${recoveryBlocks} 个采样块留在内存，尚待恢复。` : '')
    || status?.detail
    || currentAnalysis?.detail
    || status?.volatile_recovery_error
    || '';
  const recoveryPath = status?.volatile_recovery_path;
  const feedback = [inlineIssue, recoveryPath && '已写入诊断恢复副本'].filter(Boolean).join(' · ');
  const feedbackTitle = [inlineIssue, recoveryPath && `未同步样本的诊断副本已保存至 ${recoveryPath}`].filter(Boolean).join(' · ');
  const feedbackIsError = Boolean(error || recoveryBlocks > 0 || status?.phase === 'failed'
    || currentAnalysis?.phase === 'failed' || status?.volatile_recovery_error);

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
        onClick={() => {
          const stopId = status ? statusCaptureId(status) : undefined;
          if (canStop && stopId) void issue('develop.capture_stop', { run_id: stopId });
        }}>
        □ 停止测试
      </button>
    </div>
    <label className="develop-task-selector">当前录音任务<select aria-label="当前录音任务" value={taskId}
      disabled={!multipleTasks || sending || !controlsEnabled} onChange={event => {
        const value = event.target.value;
        const matched = runs?.find(run => run.run_id === value);
        setFocusedRun(matched ? (statusCaptureId(matched) ?? value) : value);
      }}>
      {!taskId && <option value="">{multipleTasks ? '请选择录音任务' : '仅单工位运行'}</option>}
      {runs?.map(run => <option key={statusCaptureId(run) ?? run.run_id} value={run.run_id}>
        {configs.find(config => config.config_id === run.config_id)?.config_name ?? `配置 ${run.config_id}`} · {phases[run.phase]}
      </option>)}
    </select></label>
    <div className={`develop-control-feedback${feedbackIsError ? ' error' : ''}`}
      role={feedback ? (feedbackIsError ? 'alert' : 'status') : undefined} title={feedbackTitle || undefined}>{feedback}</div>
    {!active && !!status?.run_id && !!status.durable_frames && status.phase !== 'saved' && !status.audio_id &&
      <DevelopCaptureRecovery key={status.run_id} runId={status.run_id} available={!sending && controlsEnabled && captureRecoveryAvailable} />}
  </>;
}
