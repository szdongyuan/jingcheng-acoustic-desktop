import { useCallback, useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import {
  DEFAULT_CARD_V_PEAK,
  chainFullScaleSpl,
  cleanNumericText,
  liveSplFromRmsVolts,
  numberText,
  sanitizeDeviceText,
  sensitivityMvPaFromCorrectionDb,
} from './audioReadings';
import {
  DYBLUE_DEFAULT_RANGE_V,
  DYBLUE_RANGE_OPTIONS_V,
  calibrationBadgeClass,
  dyblueRangeLabel,
  exactNumber,
  protocolLabel,
  rowCalibrationStatus,
  type BindingStatus,
  type ChannelRow,
  type ManagedInput,
  type NativeBinding,
} from './audioChannelModel';
import type { CommitPhysicalValuesResult } from './DevelopManagedInputs';
import { errorMessage, invokeManagedHardwareReply } from './backend';
import { CalibrationWaveform, type EnvelopePoint } from './CalibrationWaveform';

type Purpose = 'calibration' | 'test';
type Weighting = 'A' | 'C' | 'Z';
type Phase =
  | 'preparing'
  | 'recording'
  | 'closing'
  | 'measured'
  | 'cancelled'
  | 'failed'
  | 'saved'
  | 'save_uncertain';

type CaptureJobSnapshot = {
  phase: Phase;
  jobId: string;
  hardwareId: string;
  channelIndex: number;
  hardwareRevision: string;
  calibrationRevision: string;
  bindingRevision: string;
  referenceDb: 94 | 114;
  capturedFrames: number;
  targetFrames: number;
  rms: number | null;
  correctionDb: number | null;
  measuredDbfs: number | null;
  liveRms: number | null;
  weighting: Weighting | null;
  vPeak: number | null;
  managedInput: unknown;
  envelope: EnvelopePoint[];
  error: string;
};

type CalibrationSettingsDraft = {
  voltage: string;
  sensitivity: string;
  level: '94' | '114';
  frequency: string;
  correction: string;
  duration: string;
  weighting: Weighting;
};

const phaseLabels: Record<Phase, string> = {
  preparing: '正在启动',
  recording: '录制中',
  closing: '写入 / 检查中',
  measured: '检查通过，待应用',
  cancelled: '已取消',
  failed: '采集失败',
  saved: '结果已应用',
  save_uncertain: '校准保存结果待核对',
};

function isFinitePositive(text: string, label: string): number {
  const n = Number(text.trim());
  if (!text.trim() || !Number.isFinite(n) || n <= 0) {
    throw new Error(`${label}必须为大于 0 的有限数字`);
  }
  return n;
}

function isFiniteNumber(text: string, label: string): number {
  const n = Number(text.trim());
  if (!text.trim() || !Number.isFinite(n)) {
    throw new Error(`${label}必须为有效数字`);
  }
  return n;
}

function isWeighting(value: unknown): value is Weighting {
  return value === 'A' || value === 'C' || value === 'Z';
}

function rangeFromRow(row: ChannelRow | undefined): number {
  return row?.full_scale_v_peak ?? (row?.protocol === 'Dyblue' ? DYBLUE_DEFAULT_RANGE_V : DEFAULT_CARD_V_PEAK);
}

function settingsFromRow(
  row: ChannelRow,
  prev?: Pick<CalibrationSettingsDraft, 'level' | 'frequency' | 'correction' | 'duration' | 'weighting'>,
): CalibrationSettingsDraft {
  return {
    voltage: cleanNumericText(rangeFromRow(row)),
    sensitivity: cleanNumericText(row.sensitivity_mv_pa) || '',
    level: prev?.level ?? '94',
    frequency: prev?.frequency ?? '1000',
    correction: prev?.correction ?? '0',
    duration: prev?.duration ?? '5',
    weighting: prev?.weighting ?? 'A',
  };
}

function parseEnvelope(raw: unknown): EnvelopePoint[] {
  if (!Array.isArray(raw)) return [];
  return raw.slice(0, 512).map(item => {
    if (!item || typeof item !== 'object') return { min: null, max: null };
    const pt = item as { min?: unknown; max?: unknown };
    return {
      min: typeof pt.min === 'number' && Number.isFinite(pt.min) ? pt.min : null,
      max: typeof pt.max === 'number' && Number.isFinite(pt.max) ? pt.max : null,
    };
  });
}

function parseSnapshot(raw: unknown): CaptureJobSnapshot | null | undefined {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return undefined;
  const value = raw as Record<string, unknown>;
  if (value.phase === 'idle') return null;
  if (
    typeof value.phase !== 'string'
    || !(value.phase in phaseLabels)
    || typeof value.job_id !== 'string'
    || !exactNumber(value.hardware_id)
    || typeof value.channel_index !== 'number'
    || !exactNumber(value.expected_hardware_revision)
    || !(value.expected_calibration_revision === '0' || exactNumber(value.expected_calibration_revision))
    || !exactNumber(value.expected_binding_revision)
    || (value.reference_db !== 94 && value.reference_db !== 114)
    || typeof value.captured_frames !== 'number'
    || typeof value.target_frames !== 'number'
  ) {
    return undefined;
  }
  const errObj = value.error && typeof value.error === 'object' ? (value.error as { message?: unknown }) : null;
  return {
    phase: value.phase as Phase,
    jobId: value.job_id,
    hardwareId: value.hardware_id,
    channelIndex: value.channel_index,
    hardwareRevision: value.expected_hardware_revision,
    calibrationRevision: value.expected_calibration_revision as string,
    bindingRevision: value.expected_binding_revision,
    referenceDb: value.reference_db as 94 | 114,
    capturedFrames: value.captured_frames,
    targetFrames: value.target_frames,
    rms: typeof value.rms === 'number' && Number.isFinite(value.rms) ? value.rms : null,
    correctionDb: typeof value.correction_db === 'number' && Number.isFinite(value.correction_db) ? value.correction_db : null,
    measuredDbfs: typeof value.measured_dbfs === 'number' && Number.isFinite(value.measured_dbfs) ? value.measured_dbfs : null,
    liveRms: typeof value.live_rms === 'number' && Number.isFinite(value.live_rms) ? value.live_rms : null,
    weighting: isWeighting(value.weighting) ? value.weighting : null,
    vPeak: typeof value.v_peak === 'number' && Number.isFinite(value.v_peak) && value.v_peak > 0 ? value.v_peak : null,
    managedInput: value.managed_input,
    envelope: parseEnvelope(value.envelope),
    error: typeof errObj?.message === 'string' ? sanitizeDeviceText(errObj.message) : '',
  };
}

function isActivePhase(phase: Phase | undefined): boolean {
  return phase === 'preparing' || phase === 'recording' || phase === 'closing';
}

export function AudioCalibrationModal({
  rows,
  inventory,
  bindings,
  initialRowId,
  blocked,
  canWrite,
  captureEnabled,
  onSavePhysicalParams,
  onAppliedCapture,
  onQuickRebind,
  onClose,
}: {
  rows: ChannelRow[];
  inventory: ManagedInput[];
  bindings: Record<string, BindingStatus>;
  initialRowId: string;
  blocked: boolean;
  canWrite: boolean;
  captureEnabled: boolean;
  onSavePhysicalParams: (rowId: string, fullScaleVPeak: number, editedSensitivityMvPa: number | undefined,
    origin: 'settings') => Promise<CommitPhysicalValuesResult>;
  onAppliedCapture: (rowId: string, candidateMvPa: number, committedAsset: unknown) => Promise<void>;
  onQuickRebind: (hardwareId: string) => Promise<void>;
  onClose: () => void;
}) {
  const [selectedRowId, setSelectedRowId] = useState(initialRowId);
  const [view, setView] = useState<'main' | 'settings'>('main');
  const [settings, setSettings] = useState<CalibrationSettingsDraft>(() => {
    const first = rows.find(item => item.id === initialRowId) ?? rows[0];
    return first ? settingsFromRow(first) : {
      voltage: '1', sensitivity: '', level: '94', frequency: '1000', correction: '0', duration: '5', weighting: 'A',
    };
  });
  const [baseline, setBaseline] = useState<CalibrationSettingsDraft>(settings);
  const [job, setJob] = useState<CaptureJobSnapshot | null>(null);
  const [jobFallback, setJobFallback] = useState<{ jobId: string; weighting: Weighting; vPeak: number } | null>(null);
  const [jobPurpose, setJobPurpose] = useState<Purpose>('calibration');
  const [jobDurationS, setJobDurationS] = useState(5);
  const [appliedJobId, setAppliedJobId] = useState<string | null>(null);
  const [command, setCommand] = useState<'start' | 'cancel' | 'apply' | 'saveParams' | 'rebind' | null>(null);
  const [popupError, setPopupError] = useState('');

  const mountedRef = useRef(true);
  const activeJobIdRef = useRef<string | null>(null);
  const seenErrorsRef = useRef(new Set<string>());
  const pollTimerRef = useRef<number | null>(null);

  const row = rows.find(item => item.id === selectedRowId) ?? rows[0];
  const rowRangeV = rangeFromRow(row);
  const asset = row?.hardware_id ? inventory.find(item => item.hardware_id === row.hardware_id) : undefined;
  const bindingStatus = row?.hardware_id ? bindings[row.hardware_id] : undefined;
  const activeBinding = bindingStatus && !bindingStatus.pending && 'result' in bindingStatus && bindingStatus.result.state === 'bound'
    ? bindingStatus.result.binding : null;
  const bindingState = bindingStatus && !bindingStatus.pending && 'result' in bindingStatus ? bindingStatus.result.state : null;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (pollTimerRef.current !== null) window.clearTimeout(pollTimerRef.current);
    };
  }, []);

  // Undo follows the exact draft text; physical saves compare numeric values.
  const dirty = JSON.stringify(settings) !== JSON.stringify(baseline);

  const syncRowSettings = (targetRow: ChannelRow) => {
    const next = settingsFromRow(targetRow, baseline);
    setSettings(next);
    setBaseline(next);
  };

  const discardJob = useCallback(() => {
    activeJobIdRef.current = null;
    setJob(null);
    setJobFallback(null);
  }, []);

  const stopActiveCapture = useCallback(async () => {
    const currentId = activeJobIdRef.current ?? job?.jobId;
    if (!currentId || !isActivePhase(job?.phase)) return true;
    setCommand('cancel');
    const reply = await invokeManagedHardwareReply('devices.calibration_cancel', { job_id: currentId });
    if (!mountedRef.current) return false;
    if (!reply.ok) {
      setCommand(null);
      setPopupError(sanitizeDeviceText(reply.error.message));
      return false;
    }
    const deadline = Date.now() + 8000;
    while (Date.now() < deadline && mountedRef.current) {
      const statusReply = await invokeManagedHardwareReply('devices.calibration_status', { job_id: currentId });
      if (!mountedRef.current) return false;
      if (statusReply.ok) {
        const snap = parseSnapshot(statusReply.value);
        if (snap === null || (snap && !isActivePhase(snap.phase))) {
          if (snap) setJob(snap);
          else discardJob();
          setCommand(null);
          return true;
        }
      }
      await new Promise(resolve => window.setTimeout(resolve, 100));
    }
    if (mountedRef.current) {
      setCommand(null);
      setPopupError('未能确认停止校准录制，请稍后重试');
    }
    return false;
  }, [discardJob, job?.jobId, job?.phase]);

  // Poll calibration status while a job is preparing/recording/closing
  const captureActive = isActivePhase(job?.phase);
  useEffect(() => {
    if (!captureEnabled || !captureActive || !job?.jobId) return;
    let active = true;
    const poll = async () => {
      const reply = await invokeManagedHardwareReply('devices.calibration_status', { job_id: job.jobId });
      if (!active || !mountedRef.current) return;
      if (reply.ok) {
        const snap = parseSnapshot(reply.value);
        if (snap === null) discardJob();
        else if (snap) {
          setJob(snap);
          if (snap.error) {
            const key = `${snap.jobId}:${snap.error}`;
            if (!seenErrorsRef.current.has(key)) {
              seenErrorsRef.current.add(key);
              setPopupError(snap.error);
            }
          }
        }
      } else {
        const msg = sanitizeDeviceText(reply.error.message);
        const key = `${job.jobId}:${msg}`;
        if (!seenErrorsRef.current.has(key)) {
          seenErrorsRef.current.add(key);
          setPopupError(msg);
        }
      }
      if (active && mountedRef.current) {
        pollTimerRef.current = window.setTimeout(() => void poll(), 100);
      }
    };
    pollTimerRef.current = window.setTimeout(() => void poll(), 100);
    return () => {
      active = false;
      if (pollTimerRef.current !== null) {
        window.clearTimeout(pollTimerRef.current);
        pollTimerRef.current = null;
      }
    };
  }, [captureEnabled, captureActive, discardJob, job?.jobId]);

  const validateCaptureParams = (draft: CalibrationSettingsDraft) => {
    const levelDb = Number(draft.level);
    if (levelDb !== 94 && levelDb !== 114) throw new Error('请选择 94 或 114 dB');
    const frequencyHz = isFinitePositive(draft.frequency, '频率');
    if (frequencyHz < 100 || frequencyHz > 10000 || (row?.sample_rate && frequencyHz >= row.sample_rate * 0.4)) {
      throw new Error('频率须为 100–10000 Hz 且小于采样率的 0.4 倍');
    }
    const levelCorrectionDb = isFiniteNumber(draft.correction, '级别修正');
    if (levelCorrectionDb < -20 || levelCorrectionDb > 20) {
      throw new Error('级别修正须在 -20 至 20 dB 内');
    }
    const durationS = isFinitePositive(draft.duration, '有效录制时长');
    if (!Number.isInteger(durationS) || durationS < 2 || durationS > 30) {
      throw new Error('有效录制时长须为 2–30 秒整数');
    }
    const { weighting } = draft;
    if (!isWeighting(weighting)) throw new Error('计权方式须为 A、C 或 Z');
    return { levelDb: levelDb as 94 | 114, frequencyHz, levelCorrectionDb, durationS, weighting };
  };

  const applyParams = async (origin: 'explicit' | Purpose = 'explicit'):
    Promise<{ asset: ManagedInput; binding: NativeBinding | null; vPeak: number } | null> => {
    if (!row) return null;
    try {
      const vPeak = isFinitePositive(settings.voltage, '采集卡量程');
      // The displayed baseline may have fewer digits than the saved value.
      const rangeChanged = vPeak !== Number(baseline.voltage) && vPeak !== row.full_scale_v_peak;
      const captureDirty = settings.level !== baseline.level || settings.frequency !== baseline.frequency
        || settings.correction !== baseline.correction || settings.duration !== baseline.duration || settings.weighting !== baseline.weighting;
      const skipSaveIfUnchanged = captureDirty || origin !== 'explicit';
      const allowBlankSensitivity = !rangeChanged && skipSaveIfUnchanged && origin !== 'test'
        && row.sensitivity_mv_pa === null && baseline.sensitivity === '' && settings.sensitivity.trim() === '';
      const sMvPa = allowBlankSensitivity ? undefined : isFinitePositive(settings.sensitivity, '灵敏度');
      const sensitivityChanged = sMvPa !== undefined && sMvPa !== Number(baseline.sensitivity) && sMvPa !== row.sensitivity_mv_pa;
      const physicalChanged = rangeChanged || sensitivityChanged;
      validateCaptureParams(settings);
      if (!physicalChanged && skipSaveIfUnchanged) {
        setBaseline(settings);
        return asset ? { asset, binding: activeBinding, vPeak: rowRangeV } : null;
      }

      setCommand('saveParams');
      const nextRange = rangeChanged ? vPeak : row.full_scale_v_peak ?? vPeak;
      const editedSensitivity = sensitivityChanged ? sMvPa : undefined;
      const result = await onSavePhysicalParams(row.id, nextRange, editedSensitivity, 'settings');
      if (!mountedRef.current) return null;
      if (!result.ok) {
        setPopupError(result.message);
        return null;
      }
      if (nextRange !== rowRangeV && job && !captureActive) discardJob();
      setBaseline(settings);
      return result.kind === 'managed' ? { asset: result.asset, binding: result.binding, vPeak: nextRange } : null;
    } catch (error) {
      if (mountedRef.current) setPopupError(sanitizeDeviceText(errorMessage(error)));
      return null;
    } finally {
      if (mountedRef.current) setCommand(null);
    }
  };

  const handleClose = useCallback(async () => {
    if (command === 'apply' || command === 'saveParams') return;
    if (captureActive) {
      const stopped = await stopActiveCapture();
      if (!stopped || !mountedRef.current) return;
    }
    onClose();
  }, [command, captureActive, stopActiveCapture, onClose]);

  useEffect(() => {
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === 'Escape' && !popupError) {
        event.preventDefault();
        event.stopPropagation();
        void handleClose();
      }
    };
    document.addEventListener('keydown', onKeyDown, true);
    return () => document.removeEventListener('keydown', onKeyDown, true);
  }, [handleClose, popupError]);

  if (!row) return null;

  const validSensitivity = row.full_scale_v_peak != null && row.full_scale_v_peak > 0
    && row.sensitivity_mv_pa != null && row.sensitivity_mv_pa > 0
    ? row.sensitivity_mv_pa : null;
  const chainRange = chainFullScaleSpl(row.full_scale_v_peak, validSensitivity);
  const calibrationStatus = rowCalibrationStatus(row, inventory);

  const matchingJob = !!job && !!asset && !!activeBinding
    && job.hardwareId === asset.hardware_id
    && job.channelIndex === row.physical_channel - 1;
  const matchingFallback = jobFallback?.jobId === job?.jobId ? jobFallback : null;
  const effectiveJobVPeak = job?.vPeak ?? matchingFallback?.vPeak ?? null;
  const compatibleJob = matchingJob && (captureActive || effectiveJobVPeak === null || Math.abs(effectiveJobVPeak - rowRangeV) <= 1e-9);
  const activeWeighting: Weighting = (compatibleJob ? job?.weighting ?? matchingFallback?.weighting : null) ?? baseline.weighting;
  const waveformScaleV = (compatibleJob && captureActive ? effectiveJobVPeak : null) ?? rowRangeV;

  const startCapture = async (purpose: Purpose) => {
    if (!captureEnabled || blocked || command !== null || captureActive) return;
    try {
      if (!row.enabled || !asset || !activeBinding) {
        throw new Error('请先在表格中选择系统设备并确认通道已启用');
      }
      const captureParams = validateCaptureParams(settings);
      const target = dirty ? await applyParams(purpose) : { asset, binding: activeBinding, vPeak: rowRangeV };
      if (!target || !mountedRef.current) return;
      if (!target.binding) throw new Error('请重新确认设备绑定后再开始录制');
      if (purpose === 'test' && !dirty && validSensitivity === null) {
        throw new Error('缺少有效灵敏度或量程，请先校准');
      }
      const bytes = globalThis.crypto.getRandomValues(new Uint8Array(16));
      const jobId = Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('');
      setPopupError('');
      setCommand('start');
      const reply = await invokeManagedHardwareReply('devices.calibration_start', {
        job_id: jobId,
        hardware_id: target.asset.hardware_id,
        channel_index: row.physical_channel - 1,
        reference_db: captureParams.levelDb,
        expected_hardware_revision: target.asset.hardware_revision,
        expected_calibration_revision: target.asset.calibration_revision,
        expected_binding_revision: target.binding.binding_revision,
        duration_s: captureParams.durationS,
        level_correction_db: captureParams.levelCorrectionDb,
        frequency_hz: captureParams.frequencyHz,
        purpose,
        weighting: captureParams.weighting,
      });
      if (!mountedRef.current) return;
      if (!reply.ok) {
        setPopupError(sanitizeDeviceText(reply.error.message));
        return;
      }
      const snap = parseSnapshot(reply.value);
      if (snap === undefined) {
        setPopupError('后端返回的校准状态无效');
        return;
      }
      if (snap) {
        activeJobIdRef.current = snap.jobId;
        seenErrorsRef.current.clear();
        setAppliedJobId(null);
        setJobPurpose(purpose);
        setJobDurationS(captureParams.durationS);
        setJobFallback({ jobId: snap.jobId, weighting: captureParams.weighting, vPeak: snap.vPeak ?? target.vPeak });
        setJob(snap);
      } else {
        discardJob();
      }
    } catch (error) {
      if (mountedRef.current) setPopupError(sanitizeDeviceText(errorMessage(error)));
    } finally {
      if (mountedRef.current) setCommand(null);
    }
  };

  const applyCandidate = async () => {
    if (!job || !matchingJob || jobPurpose !== 'calibration' || job.phase !== 'measured' || job.correctionDb == null) return;
    const candidateMvPa = sensitivityMvPaFromCorrectionDb(job.correctionDb);
    if (candidateMvPa == null) {
      setPopupError('实测灵敏度超出有效范围');
      return;
    }
    setCommand('apply');
    setPopupError('');
    try {
      const reply = await invokeManagedHardwareReply('devices.calibration_apply', { job_id: job.jobId });
      if (!mountedRef.current) return;
      if (!reply.ok) {
        setPopupError(sanitizeDeviceText(reply.error.message));
        return;
      }
      const snap = parseSnapshot(reply.value);
      if (snap === null) discardJob();
      else if (snap) setJob(snap);
      if (snap?.phase === 'saved') {
        setAppliedJobId(snap.jobId);
        await onAppliedCapture(row.id, candidateMvPa, snap.managedInput);
        if (mountedRef.current) {
          const nextBaseline = settingsFromRow({ ...row, sensitivity_mv_pa: candidateMvPa }, baseline);
          setBaseline(nextBaseline);
          setSettings(prev => ({ ...prev, voltage: nextBaseline.voltage, sensitivity: nextBaseline.sensitivity }));
        }
      } else if (snap?.error) {
        setPopupError(snap.error);
      }
    } catch (error) {
      if (mountedRef.current) setPopupError(sanitizeDeviceText(errorMessage(error)));
    } finally {
      if (mountedRef.current) setCommand(null);
    }
  };

  const handleSelectChannel = async (nextRowId: string) => {
    if (nextRowId === row.id || command === 'apply' || command === 'saveParams') return;
    if (captureActive) {
      const stopped = await stopActiveCapture();
      if (!stopped || !mountedRef.current) return;
    }
    const targetRow = rows.find(item => item.id === nextRowId);
    if (!targetRow) return;
    discardJob();
    setAppliedJobId(null);
    setPopupError('');
    setSelectedRowId(targetRow.id);
    syncRowSettings(targetRow);
  };

  const handleRebind = async () => {
    if (!row.hardware_id || command !== null || captureActive) return;
    setCommand('rebind');
    setPopupError('');
    try {
      await onQuickRebind(row.hardware_id);
    } catch (error) {
      if (mountedRef.current) setPopupError(sanitizeDeviceText(errorMessage(error)));
    } finally {
      if (mountedRef.current) setCommand(null);
    }
  };

  const shortTransaction = command === 'start' || command === 'apply' || command === 'saveParams' || command === 'rebind';
  const locked = blocked || captureActive || shortTransaction || command === 'cancel';
  const isTest = jobPurpose === 'test';
  const readyResult = !!job && matchingJob && !isTest && job.phase === 'measured' && appliedJobId !== job.jobId;
  const candidateMvPa = readyResult && job?.correctionDb != null
    ? sensitivityMvPaFromCorrectionDb(job.correctionDb)
    : null;
  const canStart = captureEnabled && row.enabled && !!asset && !!activeBinding;

  const activeRms = compatibleJob && isTest && job
    ? (job.phase === 'measured' ? job.rms : captureActive ? job.liveRms : null)
    : null;
  const displaySpl = liveSplFromRmsVolts(activeRms, validSensitivity);

  const statusText = command === 'start'
    ? '正在启动'
    : command === 'cancel'
      ? '正在停止'
      : !matchingJob || !job
        ? '待录制'
        : isTest && job.phase === 'measured'
          ? '测试完成'
          : job.phase === 'recording' && job.targetFrames > 0 && job.capturedFrames < (job.targetFrames / (1 + jobDurationS))
            ? '稳定 1 秒'
            : phaseLabels[job.phase];

  const totalDuration = 1 + jobDurationS;
  const waveformDuration = matchingJob && job && job.targetFrames > 0 && row.sample_rate
    ? job.targetFrames / row.sample_rate
    : totalDuration;

  return createPortal(
    <div className="modal-backdrop">
      <section
        className="user-modal calibration-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="audio-calibration-title"
      >
        <header className="modal-heading">
          <h2 id="audio-calibration-title">通道校准</h2>
          <button
            type="button"
            className="calibration-close-x"
            aria-label="关闭对话框"
            disabled={shortTransaction}
            onClick={() => void handleClose()}
          >
            ×
          </button>
        </header>

        <div className="calibration-channel-selector">
          <label className="calibration-field">
            通道
            <select
              aria-label="校准通道"
              value={row.id}
              disabled={locked}
              onChange={event => void handleSelectChannel(event.target.value)}
            >
              {rows.map(item => (
                <option key={item.id} value={item.id}>
                  {`${item.name}（${item.device_name ?? '未选择设备'}）· CH ${item.physical_channel}`}
                </option>
              ))}
            </select>
          </label>
        </div>

        <div className="calibration-main">
          <p className="calibration-context">
            <span>{protocolLabel(row.protocol)} · {row.sample_rate ?? '—'} Hz · 校准器 {settings.level} dB · {activeWeighting} 计权</span>
            {bindingState === 'stale' && (
              <button
                type="button"
                className="secondary compact calibration-rebind-inline"
                disabled={locked}
                onClick={() => void handleRebind()}
              >
                {command === 'rebind' ? '绑定中…' : '确认绑定'}
              </button>
            )}
          </p>

          {view !== 'main' && (
            <div className="calibration-subheading">
              <button type="button" disabled={locked} onClick={() => setView('main')}>返回</button>
              <h3>校准设置</h3>
            </div>
          )}

          <div className="calibration-summary-block">
            <p aria-label="当前灵敏度">
              当前灵敏度：{validSensitivity === null ? '未校准' : `${numberText(validSensitivity)} mV/Pa`}
              {calibrationStatus !== '未标定' && <>{' '}<span className={calibrationBadgeClass(calibrationStatus)}>{calibrationStatus}</span></>}
            </p>
            <p aria-label="采集链量程">
              采集链量程：{chainRange === null ? '未校准' : `${numberText(chainRange, 2)} dB SPL`}
            </p>
          </div>

          {view === 'settings' && (
            <fieldset className="editor-fieldset" disabled={locked || !canWrite}>
              <div className="calibration-fields">
                <label className="calibration-field">
                  <span className="calibration-field-label">采集卡量程 <span className="calibration-unit">Vpeak</span></span>
                  {row.protocol === 'Dyblue' ? (
                    <select aria-label="采集卡量程" value={settings.voltage}
                      onChange={event => setSettings({ ...settings, voltage: event.target.value })}>
                      {!DYBLUE_RANGE_OPTIONS_V.some(range => String(range) === settings.voltage) && (
                        <option value={settings.voltage} disabled>{settings.voltage} V（待核对）</option>
                      )}
                      {DYBLUE_RANGE_OPTIONS_V.map(range => <option key={range} value={range}>{dyblueRangeLabel(range)}</option>)}
                    </select>
                  ) : <input
                    aria-label="采集卡量程"
                    type="number"
                    step="any"
                    value={settings.voltage}
                    onChange={event => setSettings({ ...settings, voltage: event.target.value })}
                  />}
                </label>
                <label className="calibration-field">
                  <span className="calibration-field-label">灵敏度 <span className="calibration-unit">mV/Pa</span></span>
                  <input
                    aria-label="灵敏度"
                    type="number"
                    step="any"
                    value={settings.sensitivity}
                    onChange={event => setSettings({ ...settings, sensitivity: event.target.value })}
                  />
                </label>
                <label className="calibration-field">
                  <span className="calibration-field-label">校准器级别</span>
                  <select
                    aria-label="校准器级别"
                    value={settings.level}
                    onChange={event => setSettings({ ...settings, level: event.target.value === '114' ? '114' : '94' })}
                  >
                    <option value="94">94 dB</option>
                    <option value="114">114 dB</option>
                  </select>
                </label>
                <label className="calibration-field">
                  <span className="calibration-field-label">频率 <span className="calibration-unit">Hz</span></span>
                  <input
                    aria-label="频率"
                    type="number"
                    step="any"
                    value={settings.frequency}
                    onChange={event => setSettings({ ...settings, frequency: event.target.value })}
                  />
                </label>
                <label className="calibration-field">
                  <span className="calibration-field-label">级别修正 <span className="calibration-unit">dB</span></span>
                  <input
                    aria-label="级别修正"
                    type="number"
                    step="any"
                    value={settings.correction}
                    onChange={event => setSettings({ ...settings, correction: event.target.value })}
                  />
                </label>
                <label className="calibration-field">
                  <span className="calibration-field-label">有效录制时长 <span className="calibration-unit">s</span></span>
                  <input
                    aria-label="有效录制时长"
                    type="number"
                    step="1"
                    value={settings.duration}
                    onChange={event => setSettings({ ...settings, duration: event.target.value })}
                  />
                </label>
                <label className="calibration-field">
                  <span className="calibration-field-label">计权方式</span>
                  <select
                    aria-label="计权方式"
                    value={settings.weighting}
                    onChange={event => setSettings({ ...settings, weighting: event.target.value as Weighting })}
                  >
                    <option value="A">A 计权 (dB(A))</option>
                    <option value="C">C 计权 (dB(C))</option>
                    <option value="Z">Z 计权 (dB(Z))</option>
                  </select>
                </label>
              </div>
            </fieldset>
          )}

          {view === 'main' && (
            <>
              <CalibrationWaveform
                envelope={compatibleJob && job ? job.envelope : []}
                scale={waveformScaleV}
                unit="V"
                duration={waveformDuration}
              />
              <div className="calibration-reading" aria-label="当前电平">
                {displaySpl !== null ? `${numberText(displaySpl, 2)} dB(${activeWeighting})` : '—'}
              </div>
              <p className="calibration-status-line" role="status">{statusText}</p>
              {captureActive && job && (
                <progress
                  className="calibration-progress"
                  aria-label="录制进度"
                  max={job.targetFrames || 1}
                  value={Math.min(job.capturedFrames, job.targetFrames)}
                />
              )}
              {candidateMvPa !== null && (
                <p className="calibration-result" aria-label="候选灵敏度">
                  {numberText(candidateMvPa)} mV/Pa{' '}
                  {validSensitivity !== null && <span className="muted">当前 {numberText(validSensitivity)}</span>}
                </p>
              )}
              {!row.hardware_id && <p className="disabled-hint">请先在表格「设备」列选择系统输入设备后再开始录制。</p>}
              <p className="muted">
                上次校准时间：
                {row.last_calibrated_at_ms === null ? '—' : new Date(row.last_calibrated_at_ms).toLocaleString()}
              </p>
            </>
          )}

          <div className="calibration-actions">
            {captureActive ? (
              <button type="button" className="danger" disabled={command === 'cancel'} onClick={() => void stopActiveCapture()}>
                停止
              </button>
            ) : view === 'settings' ? (
              <>
                <button
                  type="button"
                  disabled={!dirty || locked}
                  onClick={() => setSettings(baseline)}
                >
                  撤销编辑
                </button>
                <button
                  type="button"
                  className="primary"
                  disabled={locked || !canWrite}
                  onClick={() => void applyParams()}
                >
                  {command === 'saveParams' ? '保存中…' : '应用参数'}
                </button>
              </>
            ) : (
              <>
                {!readyResult && validSensitivity !== null && (
                  <button
                    type="button"
                    className="primary"
                    disabled={locked || !canStart}
                    onClick={() => void startCapture('test')}
                  >
                    测试录制
                  </button>
                )}
                <button
                  type="button"
                  className="primary"
                  disabled={locked || (readyResult ? !captureEnabled || candidateMvPa === null : !canStart)}
                  onClick={() => void (readyResult ? applyCandidate() : startCapture('calibration'))}
                >
                  {readyResult ? '应用校准' : validSensitivity !== null ? '重新校准' : '开始校准'}
                </button>
                {readyResult && (
                  <button type="button" disabled={locked || !canStart} onClick={() => void startCapture('calibration')}>
                    重新录制
                  </button>
                )}
                <button type="button" disabled={locked} onClick={() => setView('settings')}>校准设置…</button>
              </>
            )}
          </div>
        </div>

        <footer className="calibration-dialog-footer">
          <button type="button" disabled={shortTransaction} onClick={() => void handleClose()}>关闭</button>
        </footer>

        {popupError && createPortal(
          <div className="modal-backdrop">
            <section
              className="user-modal audio-error-dialog"
              role="alertdialog"
              aria-modal="true"
              aria-label="校准错误"
              onKeyDown={event => {
                if (event.key === 'Escape') {
                  event.preventDefault();
                  event.stopPropagation();
                  setPopupError('');
                }
              }}
            >
              <header className="modal-heading">
                <h2>校准错误</h2>
                <button type="button" aria-label="关闭对话框" onClick={() => setPopupError('')}>×</button>
              </header>
              <div className="user-form">
                <p role="alert">{popupError}</p>
                <div className="modal-actions">
                  <button type="button" className="primary" autoFocus onClick={() => setPopupError('')}>确定</button>
                </div>
              </div>
            </section>
          </div>,
          document.body,
        )}
      </section>
    </div>,
    document.body,
  );
}
