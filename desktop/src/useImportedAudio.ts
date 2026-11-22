import { useCallback, useEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import type { AnalysisState } from './analysisResult';
import { invokeImportedAudio } from './backend';
import type { SpectrumExportSource } from './chartOutput';
import {
  defaultImportedDraft, emptyReviewAi, importedWireRange, isRecoveryRequestId, newImportedAudioId, readImportedResult, readImportedSource,
  readRecordedReviewAi, readRecordedReviewDraft, reviewAiPending, validImportedFrameRange, validateImportedDraft, withImportedFrameRange,
  type CaptureReviewScope, type ImportedDraft, type ImportedFrameRange, type ImportedOverview, type RecordedReviewAi, type RecordedReviewScope,
} from './importedAudioData';
import type { TestConfigChoice } from './TestConfigSelector';
import { useImportedClip } from './useImportedClip';

type Dialog = { configId: string; draft: ImportedDraft | null; reanalysis: boolean };
type Operation = 'choosing' | 'starting';
type HeldSource = { token: string; recording: RecordedReviewScope | null; verifiedDraft?: ImportedDraft };
type Job = {
  key: number; sourceToken: string | null; draft: ImportedDraft | null; analysisId: string; acknowledged: boolean;
  recording: RecordedReviewScope | null; runAi?: boolean;
};
type Snapshot = {
  key: number; status: AnalysisState; warnings: string[]; overview?: Map<number, ImportedOverview>; draft?: ImportedDraft;
  aiReady?: boolean; reviewAi?: RecordedReviewAi; aiRun?: boolean;
};

function sameRecording(expected: CaptureReviewScope, current: CaptureReviewScope | null) {
  if (!current || current.jobId !== expected.jobId || current.configId !== expected.configId) return false;
  return expected.kind === 'partial'
    ? current.kind === 'partial' && current.requestId === expected.requestId && current.durableFrames === expected.durableFrames
    : current.kind === 'committed' && current.audioId === expected.audioId;
}

function recordingIdFields(recording: RecordedReviewScope) {
  return recording.kind === 'committed' ? { audio_data_id: recording.audioId } : { request_id: recording.requestId };
}

function matchesRecordingStatus(state: Record<string, unknown>, recording: RecordedReviewScope | null) {
  if (!recording) return state.recording_job_id == null && state.request_id == null && state.audio_data_id == null;
  if (recording.kind === 'recovered_partial') return state.recording_job_id == null && state.audio_data_id == null && state.request_id === recording.requestId;
  if (state.recording_job_id !== recording.jobId) return false;
  return recording.kind === 'partial' ? state.request_id === recording.requestId && state.audio_data_id == null
    : state.audio_data_id === recording.audioId && state.request_id == null;
}

function nonemptyString(value: unknown): string | null {
  return typeof value === 'string' && value.trim() ? value : null;
}

function acknowledgesAnalysis(raw: unknown, sourceToken: string, analysisId: string) {
  const ack = dictionary(raw);
  return ack?.source_token === sourceToken && ack.analysis_id === analysisId;
}

function release(sourceToken: string | null, recording: RecordedReviewScope | null = null) {
  if (sourceToken) void invokeImportedAudio('test.import_audio_release', {
    source_token: sourceToken, ...(recording && recordingIdFields(recording)),
    ...(recording && recording.kind !== 'recovered_partial' && { recording_job_id: recording.jobId }),
  });
}

const reviewOpenMethods = {
  committed: 'test.record_review_open', partial: 'test.partial_review_open', recovered_partial: 'test.recovered_partial_review_open',
} as const;

export function useImportedAudio({ available, superseded, visible = true, clipAvailable = false, recording = null,
  recordedAvailable = false, recoveredAvailable = false }: {
  available: boolean; superseded: boolean; visible?: boolean; clipAvailable?: boolean;
  recording?: CaptureReviewScope | null; recordedAvailable?: boolean; recoveredAvailable?: boolean;
}) {
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [formError, setFormError] = useState('');
  const [job, setJob] = useState<Job | null>(null);
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [frameChoice, setFrameChoice] = useState<{ key: number; range: ImportedFrameRange } | null>(null);
  const [refresh, setRefresh] = useState(0);
  const operationSequence = useRef(0);
  const busy = useRef(false);
  const heldSource = useRef<HeldSource | null>(null);
  const currentJob = useRef<number | null>(null);
  const shown = useRef(visible);
  useEffect(() => { shown.current = visible; }, [visible]);
  const recordingMatches = !job?.recording || job.recording.kind === 'recovered_partial' || sameRecording(job.recording, recording);
  const activeJob = !superseded && recordingMatches ? job : null;
  const resultSnapshot = activeJob && snapshot?.key === activeJob.key ? snapshot : null;
  const draft = activeJob?.recording ? resultSnapshot?.draft ?? null : activeJob?.draft ?? null;
  const status: AnalysisState = resultSnapshot?.status ?? { phase: 'queued' };
  const analyzed = status.phase === 'complete' ? { startFrame: status.result.startFrame, endFrame: status.result.endFrame } : null;
  const brushed = activeJob && frameChoice?.key === activeJob.key ? frameChoice.range : null;
  const range = brushed ?? analyzed ?? (activeJob?.recording ? draft?.frameRange ?? null : null);
  const analyzing = activeJob !== null && (status.phase === 'queued' || status.phase === 'running');
  const jobAvailable = activeJob?.recording?.kind === 'recovered_partial' ? recoveredAvailable
    : activeJob?.recording ? recordedAvailable : available;
  const aiRerunAvailable = activeJob?.recording?.kind === 'committed' && draft?.source.aiRerunSupported === true
    && resultSnapshot?.aiReady === true;
  const clip = useImportedClip(activeJob?.sourceToken && analyzed ? {
    source_token: activeJob.sourceToken, analysis_id: activeJob.analysisId,
  } : null, clipAvailable && jobAvailable && !dialog && !operation, visible);
  const abandonClip = clip.abandon;

  const releaseSelection = useCallback(() => {
    operationSequence.current += 1;
    busy.current = false;
    currentJob.current = null;
    const held = heldSource.current;
    heldSource.current = null;
    if (held) release(held.token, held.recording);
  }, []);

  const discard = useCallback(() => {
    abandonClip();
    releaseSelection();
    setDialog(null);
    setOperation(null);
    setFormError('');
    setJob(null);
    setSnapshot(null);
    setFrameChoice(null);
  }, [releaseSelection, abandonClip]);

  useEffect(() => releaseSelection, [releaseSelection]);
  useEffect(() => { if (superseded || !recordingMatches) discard(); }, [superseded, recordingMatches, discard]);

  function begin(kind: Operation, enabled = available && visible) {
    if (!enabled || superseded || busy.current) return null;
    busy.current = true;
    setOperation(kind);
    setFormError('');
    return ++operationSequence.current;
  }

  function finish() {
    busy.current = false;
    setOperation(null);
  }

  async function admitRecordedReview(expected: Job, sequence: number) {
    const { recording, analysisId } = expected;
    if (!recording) return;
    const method = reviewOpenMethods[recording.kind];
    const params = { ...recordingIdFields(recording), analysis_id: analysisId,
      ...(recording.kind !== 'recovered_partial' && { job_id: recording.jobId }) };
    const isCurrent = () => sequence === operationSequence.current && currentJob.current === expected.key && heldSource.current?.token === analysisId;
    let reply = await invokeImportedAudio(method, params);
    let accepted = reply.ok && acknowledgesAnalysis(reply.value, analysisId, analysisId);
    if (!accepted && (reply.ok || reply.error.requestMayHaveBeenSent) && isCurrent() && shown.current) {
      // A timed-out call may already have admitted this job. Reuse its exact ID.
      reply = await invokeImportedAudio(method, params);
      accepted = reply.ok && acknowledgesAnalysis(reply.value, analysisId, analysisId);
    }
    if (!isCurrent()) {
      if (heldSource.current?.token !== analysisId) release(analysisId, recording);
      return;
    }
    finish();
    if (!accepted) {
      heldSource.current = null;
      release(analysisId, recording);
      setSnapshot({ key: expected.key, warnings: [], status: { phase: 'failed',
        detail: reply.ok ? '录音框选任务的回执无法核对。' : reply.error.message } });
      return;
    }
    setJob({ ...expected, sourceToken: analysisId, acknowledged: true });
  }

  const canOpenRecorded = Boolean(recordedAvailable && recording && visible && !superseded && !job && !dialog && !operation);
  function openReview(recording: RecordedReviewScope, sequence: number) {
    const analysisId = newImportedAudioId();
    const pending: Job = { key: sequence, sourceToken: null, draft: null, analysisId, acknowledged: false, recording };
    heldSource.current = { token: analysisId, recording };
    currentJob.current = sequence;
    setJob(pending);
    setSnapshot(null);
    setFrameChoice(null);
    return admitRecordedReview(pending, sequence);
  }

  function openRecorded() {
    if (!canOpenRecorded || !recording) return;
    const sequence = begin('starting', recordedAvailable);
    if (sequence !== null) return openReview(recording, sequence);
  }

  function openRecovered(requestId: string) {
    if (!recoveredAvailable || superseded || !isRecoveryRequestId(requestId)) return false;
    discard();
    const sequence = begin('starting', recoveredAvailable);
    if (sequence === null) return false;
    void openReview({ kind: 'recovered_partial', requestId }, sequence);
    return true;
  }

  function openImport(configs: TestConfigChoice[]) {
    if (!available || superseded || analyzing || busy.current || configs.length === 0) return;
    setFormError('');
    setDialog({ configId: configs.length === 1 ? configs[0].config_id : '', draft: null, reanalysis: false });
  }

  function openReanalysis() {
    if (!available || superseded || analyzing || busy.current || !activeJob || activeJob.recording || !draft || heldSource.current?.token !== draft.source.token) return;
    setFormError('');
    setDialog({ configId: draft.source.configId, draft: brushed ? withImportedFrameRange(draft, brushed) : draft, reanalysis: true });
  }

  function closeDialog() {
    if (busy.current) return;
    const token = dialog?.draft?.source.token;
    if (token && token === heldSource.current?.token && activeJob?.sourceToken !== token) releaseSelection();
    setDialog(null);
    setFormError('');
  }

  function chooseConfig(configId: string) {
    if (!dialog || dialog.reanalysis || busy.current || dialog.configId === configId) return;
    if (dialog.draft && dialog.draft.source.token === heldSource.current?.token) releaseSelection();
    setDialog({ ...dialog, configId, draft: null });
    setFormError('');
  }

  async function chooseFile() {
    if (!dialog?.configId) return;
    const configId = dialog.configId;
    const sequence = begin('choosing');
    if (sequence === null) return;
    const reply = await invokeImportedAudio('test.import_audio_pick_source', { config_id: configId });
    const selection = reply.ok ? dictionary(reply.value) : null;
    const token = nonemptyString(dictionary(selection?.source)?.source_token);
    if (sequence !== operationSequence.current) {
      release(token);
      return;
    }
    finish();
    if (!reply.ok) {
      setFormError(reply.error.message);
      return;
    }
    if (selection?.canceled === true) return;
    const source = selection?.canceled === false ? readImportedSource(selection.source, configId) : null;
    if (!source) {
      release(token);
      if (token) discardInvalidSource();
      setFormError('后端未返回可用的 WAV 元数据，请重新选择文件。');
      return;
    }
    const previous = heldSource.current;
    abandonClip();
    heldSource.current = { token: source.token, recording: null };
    currentJob.current = null;
    if (previous && previous.token !== source.token) release(previous.token, previous.recording);
    setJob(null);
    setSnapshot(null);
    setFrameChoice(null);
    setDialog({ configId, draft: defaultImportedDraft(source), reanalysis: false });
  }

  function discardInvalidSource() {
    // An acknowledged replacement revoked the previous backend selection.
    abandonClip();
    releaseSelection();
    setJob(null);
    setSnapshot(null);
    setFrameChoice(null);
    setDialog(previous => previous && { ...previous, draft: null, reanalysis: false });
  }

  async function startAnalysis(draft: ImportedDraft, runAi = false) {
    const sourceToken = draft.source.token;
    if (sourceToken !== heldSource.current?.token || validateImportedDraft(draft) || (runAi && !aiRerunAvailable)) return;
    const recordingScope = activeJob?.recording ?? null;
    if (recordingScope && !draft.frameRange) return;
    const sequence = begin('starting', jobAvailable && visible);
    if (sequence === null) return;
    const analysisId = newImportedAudioId();
    const params = {
      source_token: sourceToken, analysis_id: analysisId,
      start_seconds: Number(draft.start), duration_seconds: Number(draft.duration),
      use_calibration: draft.useCalibration, assignments: draft.assignments,
      ...(draft.frameRange && { frame_range: importedWireRange(draft.frameRange) }),
      ...(runAi && { run_ai: true }),
    };
    const isCurrent = () => sequence === operationSequence.current && heldSource.current?.token === sourceToken;
    const reply = await invokeImportedAudio('test.import_audio_analyze', params);
    const mayBeAdmitted = reply.ok || reply.error.requestMayHaveBeenSent;
    let acknowledged = reply.ok && acknowledgesAnalysis(reply.value, sourceToken, analysisId);
    if (runAi && !acknowledged && mayBeAdmitted && isCurrent() && shown.current) {
      const retry = await invokeImportedAudio('test.import_audio_analyze', params);
      acknowledged = retry.ok && acknowledgesAnalysis(retry.value, sourceToken, analysisId);
    }
    if (!isCurrent()) return;
    finish();
    if (!reply.ok && !mayBeAdmitted) {
      setFormError(reply.error.message);
      return;
    }
    abandonClip();
    currentJob.current = sequence;
    setJob({ key: sequence, sourceToken, draft, analysisId, acknowledged, recording: recordingScope, runAi });
    if (recordingScope) setSnapshot({ key: sequence, status: { phase: 'queued' }, warnings: [], draft,
      ...(runAi && draft.frameRange && { reviewAi: emptyReviewAi(draft.frameRange, 'queued') }) });
    setFrameChoice(null);
    setDialog(null);
  }

  function analyze() {
    if (dialog?.draft) return startAnalysis(dialog.draft);
  }

  const canChooseRange = Boolean(draft && (analyzed || (activeJob?.recording && status.phase === 'failed')) && jobAvailable && !dialog && !operation);
  function chooseRange(next: ImportedFrameRange) {
    if (!activeJob || !draft || !canChooseRange || currentJob.current !== activeJob.key || !validImportedFrameRange(next, draft.source.frames)) return;
    setFrameChoice({ key: activeJob.key, range: next });
    setFormError('');
  }

  function analyzeRange(runAi = false) {
    if (!draft || !range || !canChooseRange) return;
    return startAnalysis(withImportedFrameRange(draft, range), runAi);
  }

  function playRange(wavChannel: number) {
    if (!activeJob || !draft || !range || !analyzed || heldSource.current?.token !== activeJob.sourceToken || currentJob.current !== activeJob.key
      || !draft.assignments.some(lane => lane.wav_channel === wavChannel && lane.kind !== 'ignore')) return;
    return clip.play(wavChannel, range, draft.source.sampleRate);
  }

  useEffect(() => {
    if (!activeJob?.sourceToken || !visible) return;
    const expected = activeJob;
    let active = true;
    let timer: number | undefined;
    const sourceToken = activeJob.sourceToken;
    const aiRange = expected.runAi && expected.recording?.kind === 'committed' ? expected.draft?.frameRange : undefined;
    const isCurrent = () => active && currentJob.current === expected.key && heldSource.current?.token === sourceToken;
    const publish = (snapshot: Omit<Snapshot, 'key' | 'warnings'> & { warnings?: string[] }) => {
      if (isCurrent()) setSnapshot({ key: expected.key, warnings: [], ...snapshot });
    };
    async function readStatus() {
      const reply = await invokeImportedAudio('test.import_audio_status', {
        source_token: sourceToken, analysis_id: expected.analysisId,
      });
      if (!isCurrent()) return;
      if (!reply.ok) {
        if (reply.error.code === 'BACKEND_BUSY') timer = window.setTimeout(readStatus, 300);
        else publish({ status: { phase: reply.error.code === 'STALE_IMPORT_ANALYSIS' || (expected.recording && reply.error.code === 'STALE_IMPORT_SOURCE')
          ? 'failed' : 'unavailable', detail: reply.error.message } });
        return;
      }
      const state = dictionary(reply.value);
      if (!state || state.source_token !== sourceToken || state.analysis_id !== expected.analysisId
        || !matchesRecordingStatus(state, expected.recording)) {
        publish({ status: { phase: 'unavailable', detail: expected.recording ? '后端返回了其他录音框选任务，无法确认当前结果。' : '后端返回了其他导入任务，无法确认当前结果。' } });
        return;
      }
      const held = heldSource.current;
      const verified = expected.recording && state.source !== undefined
        ? readRecordedReviewDraft(state.source, sourceToken, expected.recording, expected.draft ?? held?.verifiedDraft ?? null) : null;
      if (expected.recording && state.source !== undefined && (!verified
        || (expected.recording.kind === 'recovered_partial' && state.config_id !== undefined && state.config_id !== verified.source.configId))) {
        publish({ status: { phase: 'unavailable', detail: '分析结果与原录音或其物理通道不一致。' } });
        return;
      }
      if (verified && held) held.verifiedDraft ??= verified;
      const aiSupported = verified?.source.aiRerunSupported === true;
      const aiReady = aiSupported && state.ai_rerun_ready === true;
      const running = state.phase === 'queued' || state.phase === 'running';
      const reviewAi = aiRange && aiSupported
        ? readRecordedReviewAi(state.review_ai, aiRange) ?? emptyReviewAi(aiRange, running ? 'queued' : 'unknown')
        : undefined;
      if (state.phase === 'queued' || state.phase === 'running') {
        publish({ status: { phase: state.phase }, draft: verified ?? undefined, aiReady, reviewAi });
        timer = window.setTimeout(readStatus, 300);
      } else if (state.phase === 'complete') {
        const draft = expected.recording ? verified : expected.draft;
        const result = draft && readImportedResult(state.result, draft, reviewAi?.saved === true);
        if (draft && result) {
          publish({ status: { phase: 'complete', result: result.analysis }, warnings: result.warnings, overview: result.overview, draft,
            aiReady, reviewAi, aiRun: result.aiRun });
          if (reviewAiPending(reviewAi)) timer = window.setTimeout(readStatus, 300);
          else if (aiSupported && state.ai_rerun_ready === false) timer = window.setTimeout(readStatus, 800);
        } else publish({ status: { phase: 'unavailable', detail: expected.recording ? '分析结果与原录音或其物理通道不一致。' : '分析结果与所选 WAV 或通道映射不一致。' } });
      } else if (state.phase === 'cancelled' || state.phase === 'failed') {
        const failed = state.phase === 'failed';
        publish({ status: { phase: 'failed', detail: nonemptyString(state.detail) ?? (failed ? '分析未完成。' : '分析已取消。') },
          draft: failed ? verified ?? undefined : undefined, aiReady: failed && aiReady, reviewAi: failed ? reviewAi : undefined });
        if (failed && aiSupported && state.ai_rerun_ready === false) timer = window.setTimeout(readStatus, 800);
      } else {
        publish({ status: { phase: 'unavailable', detail: expected.recording ? '暂时无法识别录音框选任务的分析状态。' : '暂时无法识别导入音频的分析状态。' } });
      }
    }
    void readStatus();
    return () => { active = false; window.clearTimeout(timer); };
  }, [activeJob, refresh, visible]);

  const exportSequence = operationSequence.current;
  const spectrumExport: SpectrumExportSource | null = activeJob?.sourceToken && analyzed && jobAvailable && visible && !dialog && !operation
    ? {
      source: { source_token: activeJob.sourceToken, analysis_id: activeJob.analysisId },
      isCurrent: () => operationSequence.current === exportSequence && !busy.current && shown.current
        && currentJob.current === activeJob.key && heldSource.current?.token === activeJob.sourceToken,
    }
    : null;
  const review = activeJob ? {
    key: activeJob.sourceToken ?? activeJob.analysisId,
    recordingKind: activeJob.recording?.kind ?? null,
    recoveredRequestId: activeJob.recording?.kind === 'recovered_partial' ? activeJob.recording.requestId : null,
    fileName: draft?.source.fileName ?? '',
    configName: draft?.source.configName ?? '',
    dashboard: draft?.source.dashboard,
    sourceFrames: draft?.source.frames ?? '0',
    sampleRate: draft?.source.sampleRate ?? null,
    assignments: draft?.assignments ?? [],
    status,
    checking: status.phase === 'queued' && !activeJob.acknowledged,
    warnings: resultSnapshot?.warnings ?? [],
    overview: resultSnapshot?.overview,
    analyzed,
    spectrumExport,
    range,
    canChooseRange,
    aiRerunAvailable,
    reviewAi: resultSnapshot?.reviewAi,
    aiRun: resultSnapshot?.aiRun === true,
    chooseRange,
    analyzeRange,
    clipAvailable,
    clip,
    playRange,
    actionError: dialog ? '' : formError,
    retry: () => setRefresh(value => value + 1),
  } : null;
  return {
    available, dialog, operation, formError, review, analyzing, discard, openImport, openReanalysis, closeDialog, chooseConfig, chooseFile, analyze,
    canOpenRecorded, openRecorded, openRecovered,
    updateDraft: (draft: ImportedDraft) => setDialog(previous => previous && { ...previous, draft }),
  };
}
