import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { dictionary, finite } from './analysisData';
import { invokeCalibration } from './backend';

type ReferenceDb = 94 | 114;
type LegacyCalibrationSelection = { hardwareId: number; channelIndex: number };
export type ManagedCalibrationSelection = {
  hardwareId: string;
  channelIndex: number;
  hardwareRevision: string;
  calibrationRevision: string;
  bindingRevision: string;
};
export type CalibrationSelection = LegacyCalibrationSelection | ManagedCalibrationSelection;
type Identity = CalibrationSelection & { jobId: string; referenceDb: ReferenceDb };
const phaseLabels = {
  preparing: '正在准备录音', recording: '正在录音校准', closing: '正在关闭校准录音',
  measured: '校准测量完成', cancelled: '已取消录音校准', failed: '录音校准失败',
  saved: '实测校准值已保存', save_uncertain: '实测校准值保存结果待核对',
} as const;
type Phase = keyof typeof phaseLabels;
type Job = Identity & {
  phase: Phase; capturedFrames: number; targetFrames: number; deviation: string | null;
  correctionDb: number | null; measuredDbfs: number | null; error: string;
};
type Snapshot = { job: Job | null };

function frameCount(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

function exactDecimal(value: unknown, allowZero = false): value is string {
  return typeof value === 'string' && ((allowZero && value === '0')
    || (/^[1-9]\d{0,18}$/.test(value) && (value.length < 19 || value <= '9223372036854775807')));
}

function isManaged(selection: CalibrationSelection): selection is ManagedCalibrationSelection {
  return typeof selection.hardwareId === 'string';
}

function readSnapshot(raw: unknown, managed: boolean): Snapshot | null {
  const value = dictionary(raw);
  if (!value || !frameCount(value.captured_frames) || !frameCount(value.target_frames)) return null;
  const { phase, job_id, hardware_id, channel_index, reference_db, deviation_pa_per_v, rms } = value;
  if (phase === 'idle') {
    return job_id === null && hardware_id === null && channel_index === null && reference_db === null ? { job: null } : null;
  }
  const error = dictionary(value.error);
  if (typeof phase !== 'string' || !Object.hasOwn(phaseLabels, phase)
    || typeof job_id !== 'string' || !/^[0-9a-f]{32}$/.test(job_id)
    || !frameCount(channel_index) || channel_index > 65_535
    || (reference_db !== 94 && reference_db !== 114)
    || (value.error !== null && (typeof error?.code !== 'string' || typeof error.message !== 'string'))) return null;
  const result = phase === 'measured' || phase === 'saved' || phase === 'save_uncertain';
  const timing = { capturedFrames: value.captured_frames, targetFrames: value.target_frames };
  const common = {
    phase: phase as Phase, jobId: job_id, channelIndex: channel_index, referenceDb: reference_db as ReferenceDb,
    ...timing, error: typeof error?.message === 'string' ? error.message : '',
  };
  if (managed) {
    const { expected_hardware_revision, expected_calibration_revision, expected_binding_revision,
      correction_db, measured_dbfs, window_start_frame, window_end_frame } = value;
    if (!exactDecimal(hardware_id) || !exactDecimal(expected_hardware_revision)
      || !exactDecimal(expected_calibration_revision, true) || !exactDecimal(expected_binding_revision)
      || deviation_pa_per_v !== null || timing.capturedFrames > timing.targetFrames) return null;
    if (result) {
      const rate = timing.targetFrames / 5;
      const first = 2 * rate + Math.floor(rate / 2);
      if (!finite(correction_db) || correction_db < -400 || correction_db > 400 || !finite(measured_dbfs)
        || !finite(rms) || rms <= 0 || rms > 1 || !Number.isInteger(rate) || rate <= 0
        || timing.capturedFrames !== timing.targetFrames || window_start_frame !== first || window_end_frame !== first + rate
        || Math.abs(measured_dbfs - 20 * Math.log10(rms)) > 1e-9
        || Math.abs(correction_db - (reference_db - measured_dbfs)) > 1e-9) return null;
    } else if (correction_db !== null || measured_dbfs !== null || rms !== null) return null;
    return { job: {
      ...common, hardwareId: hardware_id, hardwareRevision: expected_hardware_revision,
      calibrationRevision: expected_calibration_revision, bindingRevision: expected_binding_revision,
      deviation: null, correctionDb: finite(correction_db) ? correction_db : null,
      measuredDbfs: finite(measured_dbfs) ? measured_dbfs : null,
    } };
  }
  if (!frameCount(hardware_id) || hardware_id < 1) return null;
  const validDeviation = typeof deviation_pa_per_v === 'string' && deviation_pa_per_v.length <= 128
    && /^(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/.test(deviation_pa_per_v)
    && Number.isFinite(Number(deviation_pa_per_v)) && Number(deviation_pa_per_v) > 0;
  if ((deviation_pa_per_v !== null && !validDeviation) || (rms !== null && (!finite(rms) || rms <= 0))
    || (result && (!validDeviation || rms === null || value.target_frames === 0 || value.captured_frames < value.target_frames))) return null;
  return { job: {
    ...common, hardwareId: hardware_id, deviation: validDeviation ? deviation_pa_per_v : null,
    correctionDb: null, measuredDbfs: null,
  } };
}

function sameChannel(left: CalibrationSelection | null, right: CalibrationSelection | null) {
  if (!left || !right || left.hardwareId !== right.hardwareId || left.channelIndex !== right.channelIndex) return false;
  if (!isManaged(left)) return true;
  return isManaged(right) && left.hardwareRevision === right.hardwareRevision
    && left.calibrationRevision === right.calibrationRevision && left.bindingRevision === right.bindingRevision;
}

function matchesJob(identity: Identity, job: Job | null): boolean {
  return !!job && job.jobId === identity.jobId && job.referenceDb === identity.referenceDb && sameChannel(identity, job);
}

function isRecording(job: Job | null) {
  return job?.phase === 'preparing' || job?.phase === 'recording' || job?.phase === 'closing';
}

const methods = {
  start: 'devices.calibration_start', cancel: 'devices.calibration_cancel',
  apply: 'devices.calibration_apply', discard: 'devices.calibration_cancel',
} as const;
type Command = keyof typeof methods;
const commandLabels: Record<Command, string> = {
  start: '启动录音校准', cancel: '取消录音校准', apply: '保存实测校准值', discard: '放弃本次测量',
};

type View = {
  job: Job | null; pendingStart: Identity | null; command: Command | null; readback: Command | null;
  verified: boolean; checking: boolean; message: string;
};
const initial: View = { job: null, pendingStart: null, command: null, readback: null, verified: false, checking: false, message: '' };

export function useRecordedCalibration(enabled: boolean, settled: (reason: 'capture' | 'save') => void, managed = false) {
  const [view, setView] = useState<View>(initial);
  const current = useRef(view);
  const scope = useRef<object | null>(null);
  const readTicket = useRef<object | null>(null);
  const publish = useCallback((patch: Partial<View>) => {
    const next = { ...current.current, ...patch };
    current.current = next;
    setView(next);
  }, []);

  useLayoutEffect(() => {
    scope.current = enabled ? {} : null;
    publish(initial);
    return () => { scope.current = null; readTicket.current = null; };
  }, [enabled, managed, publish]);

  const accept = useCallback((job: Job | null, message = '') => {
    const previous = current.current;
    publish({ job, verified: true, pendingStart: null, command: null, readback: null, checking: false, message });
    const ended = (previous.pendingStart !== null || isRecording(previous.job)) && !isRecording(job);
    const writeFinished = (previous.command === 'apply' || previous.readback === 'apply')
      && (job?.phase === 'saved' || job?.phase === 'save_uncertain' || job === null || (managed && job.phase === 'failed'));
    if (writeFinished) settled('save');
    else if (ended) settled('capture');
  }, [managed, publish, settled]);

  const refresh = useCallback(async () => {
    const owner = scope.current;
    const previous = current.current;
    if (!owner || readTicket.current || previous.command !== null) return;
    const ticket = {};
    readTicket.current = ticket;
    const active = () => scope.current === owner && readTicket.current === ticket;
    const expected = previous.pendingStart ?? previous.job;
    publish({ checking: true });
    try {
      const reply = await invokeCalibration('devices.calibration_status', expected ? { job_id: expected.jobId } : {});
      if (!active()) return;
      const snapshot = reply.ok ? readSnapshot(reply.value, managed) : null;
      if (!snapshot || (expected && snapshot.job && !matchesJob(expected, snapshot.job))) {
        publish({ verified: false, message: reply.ok ? '后端返回的录音校准状态与当前任务不符。' : reply.error.message });
        return;
      }
      if (expected && !snapshot.job) {
        // The exact job is absent. Check for another current session job before enabling a new operation.
        const latest = await invokeCalibration('devices.calibration_status');
        if (!active()) return;
        const recovered = latest.ok ? readSnapshot(latest.value, managed) : null;
        if (!recovered) {
          publish({ verified: false, message: latest.ok ? '后端返回的录音校准状态无效。' : latest.error.message });
          return;
        }
        const message = previous.readback === 'apply' ? '未找到本次校准，请核对该通道已保存的校准值。'
          : previous.readback === 'start' ? '未找到本次录音校准任务。' : '';
        accept(recovered.job, message);
      } else {
        const message = previous.readback === 'apply' && snapshot.job?.phase === 'measured' ? '已核对，实测校准值尚未保存。' : '';
        accept(snapshot.job, message);
      }
    } finally {
      if (active()) { readTicket.current = null; publish({ checking: false }); }
    }
  }, [accept, managed, publish]);

  useEffect(() => { if (enabled) void refresh(); }, [enabled, refresh]);
  const needsStatus = isRecording(view.job) || view.readback !== null;
  useEffect(() => {
    if (!enabled || !needsStatus) return;
    const timer = window.setInterval(() => void refresh(), 400);
    return () => window.clearInterval(timer);
  }, [enabled, needsStatus, refresh]);

  async function dispatch(command: Command, identity: Identity) {
    const owner = scope.current;
    const previous = current.current;
    if (!owner || previous.command !== null) return;
    readTicket.current = null;
    publish(command === 'start'
      ? { job: null, pendingStart: identity, command, readback: null, checking: false, message: '' }
      : { command, readback: null, checking: false, message: '' });
    const params: Record<string, unknown> = { job_id: identity.jobId };
    if (command === 'start') {
      params.hardware_id = identity.hardwareId;
      params.channel_index = identity.channelIndex;
      params.reference_db = identity.referenceDb;
      if (isManaged(identity)) {
        params.expected_hardware_revision = identity.hardwareRevision;
        params.expected_calibration_revision = identity.calibrationRevision;
        params.expected_binding_revision = identity.bindingRevision;
      }
    }
    const reply = await invokeCalibration(methods[command], params);
    if (scope.current !== owner) return;
    const snapshot = reply.ok ? readSnapshot(reply.value, managed) : null;
    if (snapshot?.job && matchesJob(identity, snapshot.job)
      && (command !== 'apply' || snapshot.job.phase === 'saved' || snapshot.job.phase === 'save_uncertain' || snapshot.job.phase === 'failed')) {
      accept(snapshot.job);
    } else if (!reply.ok && !reply.error.requestMayHaveBeenSent
      && reply.error.code !== 'COMMIT_UNCERTAIN' && reply.error.code !== 'MANAGED_INPUT_COMMIT_UNCERTAIN') {
      publish({ ...previous, command: null, checking: false, message: reply.error.message });
    } else {
      publish({ command: null, verified: false, readback: command, message: reply.ok ? '' : reply.error.message });
      void refresh();
    }
  }

  const locked = enabled && (!view.verified || view.command !== null || isRecording(view.job));
  const operationActive = enabled && (view.pendingStart !== null || view.command !== null
    || view.readback !== null || isRecording(view.job));
  const canCancel = view.command === null && (view.job?.phase === 'preparing' || view.job?.phase === 'recording'
    || view.readback === 'start' && view.pendingStart !== null);
  return {
    view, locked, operationActive, canCancel, refresh,
    start(selection: CalibrationSelection, referenceDb: ReferenceDb) {
      const now = current.current;
      if (!now.verified || isRecording(now.job) || now.command !== null || managed !== isManaged(selection)) return;
      const bytes = window.crypto.getRandomValues(new Uint8Array(16));
      const jobId = Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('');
      void dispatch('start', { ...selection, jobId, referenceDb });
    },
    cancel() {
      const now = current.current;
      const identity = now.job ?? now.pendingStart;
      if (identity && (now.job?.phase === 'preparing' || now.job?.phase === 'recording' || now.readback === 'start')) {
        void dispatch('cancel', identity);
      }
    },
    discard() {
      const now = current.current;
      if (now.verified && now.job?.phase === 'measured') void dispatch('discard', now.job);
    },
    apply(selection: CalibrationSelection) {
      const now = current.current;
      if (now.verified && now.job?.phase === 'measured' && sameChannel(selection, now.job)) void dispatch('apply', now.job);
    },
  };
}

export function RecordedCalibration({ controller, selection, blocked, deviceName }: {
  controller: ReturnType<typeof useRecordedCalibration>; selection: CalibrationSelection | null; blocked: boolean; deviceName?: string;
}) {
  const [referenceDb, setReferenceDb] = useState<ReferenceDb>(94);
  const { view, locked } = controller;
  const { job, pendingStart, command, readback, verified, checking, message } = view;
  const identity = job ?? pendingStart;
  const status = command ? `正在${commandLabels[command]}…` : readback ? `${commandLabels[readback]}结果待核对`
    : !verified ? (checking ? '正在核对录音校准…' : '录音校准状态待核对')
      : job ? phaseLabels[job.phase] : '待录音校准';
  const canSet = !blocked && !locked && selection !== null;
  const matching = sameChannel(selection, job);

  return <div className="recorded-calibration">
    <div className="recorded-cal-header-row">
      <label>标准声压<select value={locked && identity ? identity.referenceDb : referenceDb} disabled={!canSet}
        onChange={event => setReferenceDb(event.target.value === '114' ? 114 : 94)}><option value={94}>94 dB</option><option value={114}>114 dB</option></select></label>
      <span className="status-badge" role="status" aria-label="录音校准状态">{status}</span>
    </div>
    {identity && <p>{deviceName || `设备 ID ${identity.hardwareId}`} · In{identity.channelIndex + 1} · {identity.referenceDb} dB</p>}
    {job && isRecording(job) && <div className="recorded-calibration-progress">
      <progress aria-label="录音校准进度" max={job.targetFrames || 1}
        value={job.targetFrames > 0 ? Math.min(job.capturedFrames, job.targetFrames) : undefined} />
      {job.targetFrames > 0 && <span>{job.capturedFrames} / {job.targetFrames} 帧</span>}
    </div>}
    {job?.deviation && <p>实测校准值 <strong>{job.deviation} Pa/V</strong></p>}
    {job?.correctionDb != null && job.measuredDbfs != null && <p>实测修正 <strong>{job.correctionDb.toFixed(2)} dB</strong>
      {' · '}输入电平 {job.measuredDbfs.toFixed(2)} dBFS</p>}
    {job?.phase === 'saved' && isManaged(job) && <p className="disabled-hint">请重新确认该设备的本机输入绑定。</p>}
    {job?.phase === 'measured' && !matching && <p className="disabled-hint">选择上述设备和通道后可保存实测校准值。</p>}
    {job?.phase === 'save_uncertain' && <p className="hardware-warning">请核对该通道已保存的校准值。</p>}
    {job?.error && <p className="hardware-warning" role="alert">{job.error}</p>}
    {message && <p className="hardware-warning" role="alert">{message}</p>}
    <div className="record-actions legacy-hardware-actions">
      <button className="secondary compact" disabled={!canSet} onClick={() => selection && controller.start(selection, referenceDb)}>录音校准</button>
      <button className="secondary compact" disabled={!controller.canCancel} onClick={controller.cancel}>取消录音校准</button>
      {job?.phase === 'measured' && <>
        <button className="primary compact" disabled={!canSet || !matching}
          onClick={() => selection && controller.apply(selection)}>保存实测校准值</button>
        <button className="secondary compact" disabled={!verified || command !== null} onClick={controller.discard}>放弃本次测量</button>
      </>}
      <button className="secondary compact" disabled={checking || command !== null} onClick={() => void controller.refresh()}>核对录音校准</button>
    </div>
  </div>;
}
