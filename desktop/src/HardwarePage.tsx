import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { errorMessage, invoke } from './backend';
import { DevelopManagedInputs } from './DevelopManagedInputs';
import { DevelopPlcCommissioning } from './DevelopPlcCommissioning';
import { PlcSettings } from './PlcSettings';
import { ProcessPlcPanel, type ProcessPlcView } from './ProcessPlcPanel';
import { RecordedCalibration, useRecordedCalibration } from './RecordedCalibration';

type Status = {
  database?: { schema?: string };
  recording?: { phase?: string; resources_busy?: boolean };
  capabilities?: Record<string, boolean>;
};
type DeviceRow = { hardware_id: number; alias: string; name: string; hostapi: string; samplerate: number; channel_count: number; mic_cal?: unknown };
type InputFormat = { channels: number; min_sample_rate: number; max_sample_rate: number; sample_format: string };
type InputDevice = { host: 'Wasapi' | 'Asio'; id: string; name: string; formats: InputFormat[] };
type InputHost = InputDevice['host'];
type BindingCatalogItem = {
  hardware_id: string; name: string; hostapi: string; samplerate: number; channel_count: number;
  bound: boolean; device_id: string | null; reason: string | null;
};
type ScanAttempt = { host: InputHost; generation: number };
type ScanBindings = ScanAttempt & { items: BindingCatalogItem[] };
type BindingSnapshot = {
  hardware_id: number; name: string; hostapi: string; sample_rate: number; channels: number;
  mic_cal: unknown; revision: string; bound: boolean; device_id?: string | null; reason?: string | null;
  calibration_valid: boolean; calibration_error?: string | null;
};
const SUPPORTED_FORMATS = new Set(['F32', 'F64', 'I8', 'I16', 'I24', 'I32', 'U8', 'U16', 'U24', 'U32']);

function calibrationMap(value: unknown): Record<string, unknown> | null {
  try {
    const parsed: unknown = typeof value === 'string' ? JSON.parse(value) : value;
    return parsed !== null && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed as Record<string, unknown> : null;
  } catch { return null; }
}

function channelEntry(map: Record<string, unknown> | null, index: number): Record<string, unknown> | null {
  const entry = map?.[`In${index + 1}`];
  return entry !== null && typeof entry === 'object' && !Array.isArray(entry) ? entry as Record<string, unknown> : null;
}

function channelEnabled(value: unknown): boolean | null {
  if (value === true || value === 1) return true;
  if (value === false || value === 0) return false;
  return null;
}

export function DevicesPage({ status, role, factoryLocked = false, onBindingDialogChange, onCalibrationSettled, processPlc, plcProduction }: {
  status: Status | null; role?: string; factoryLocked?: boolean; onBindingDialogChange?: (open: boolean) => void;
  onCalibrationSettled?: () => void; processPlc?: ProcessPlcView; plcProduction?: ReactNode;
}) {
  const [rows, setRows] = useState<DeviceRow[]>([]);
  const [loadError, setLoadError] = useState('');
  const [loadBusy, setLoadBusy] = useState(true);
  const [revision, setRevision] = useState(0);
  const [host, setHost] = useState<InputHost>('Wasapi');
  const [scanned, setScanned] = useState<InputDevice[] | null>(null);
  const [scanError, setScanError] = useState('');
  const [catalogError, setCatalogError] = useState('');
  const [scanAttempt, setScanAttempt] = useState<ScanAttempt | null>(null);
  const [scanBindings, setScanBindings] = useState<ScanBindings | null>(null);
  const [scanInvalidation, setScanInvalidation] = useState(0);
  const [scanBusy, setScanBusy] = useState(false);
  const [selectedDevice, setSelectedDevice] = useState('');
  const [formatIndex, setFormatIndex] = useState('');
  const [sampleRate, setSampleRate] = useState('');
  const [alias, setAlias] = useState('');
  const [selectedManagedId, setSelectedManagedId] = useState<number | null>(null);
  const [mutationBusy, setMutationBusy] = useState(false);
  const [mutationError, setMutationError] = useState('');
  const [notice, setNotice] = useState('');
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [calibrationChannel, setCalibrationChannel] = useState(0);
  const [deviation, setDeviation] = useState('');
  const [bindingOpen, setBindingOpen] = useState(false);
  const [bindingLoading, setBindingLoading] = useState(false);
  const [bindingError, setBindingError] = useState('');
  const [bindingSnapshot, setBindingSnapshot] = useState<BindingSnapshot | null>(null);
  const [bindingConfirmed, setBindingConfirmed] = useState(false);
  const [bindingContext, setBindingContext] = useState('');
  const [nativeBindingBusy, setNativeBindingBusy] = useState(false);
  const [registeredInputId, setRegisteredInputId] = useState('');
  const [stationDialogOpen, setStationDialogOpen] = useState(false);
  const [processDialogOpen, setProcessDialogOpen] = useState(false);
  const [commissioningDialogOpen, setCommissioningDialogOpen] = useState(false);
  const plcDialogOpen = stationDialogOpen || processDialogOpen || commissioningDialogOpen;
  const bindingSequence = useRef(0);
  const currentContextRef = useRef('');
  const scanInFlight = useRef(false);
  const develop = status?.database?.schema === 'develop';
  const phase = status?.recording?.phase;
  const recordingActive = !phase || !['unavailable', 'not_ready', 'idle', 'stopped'].includes(phase);
  const resourceLocked = recordingActive || status?.recording?.resources_busy === true || factoryLocked;
  const canMaintainHardware = role === '管理员' || role === '工程师';
  const recordedCalibrationAvailable = !develop && status?.capabilities?.recorded_calibration === true && canMaintainHardware;
  const managedCalibrationAvailable = develop && status?.capabilities?.develop_recorded_calibration === true && canMaintainHardware;
  const reloadDevices = useCallback(() => setRevision(value => value + 1), []);
  const recordedCalibration = useRecordedCalibration(recordedCalibrationAvailable, reloadDevices);
  const managedCalibrationSettled = useCallback((reason: 'capture' | 'save') => {
    if (reason === 'save') reloadDevices();
    onCalibrationSettled?.();
  }, [reloadDevices, onCalibrationSettled]);
  const managedCalibration = useRecordedCalibration(managedCalibrationAvailable, managedCalibrationSettled, true);
  const developHardwareLocked = nativeBindingBusy || plcDialogOpen || managedCalibration.operationActive;
  useLayoutEffect(() => {
    if (develop) onBindingDialogChange?.(developHardwareLocked);
  }, [develop, developHardwareLocked, onBindingDialogChange]);
  // A returned scan is only an observation, not a device-open guarantee. Any
  // intervening recording, hardware edit or host change permanently ages it.
  const scanScope = JSON.stringify([host, role, resourceLocked, recordedCalibration.locked, managedCalibration.operationActive,
    revision, plcDialogOpen, scanInvalidation]);
  const scanScopeRef = useRef({ key: scanScope, generation: 0 });
  if (scanScopeRef.current.key !== scanScope) {
    scanScopeRef.current = { key: scanScope, generation: scanScopeRef.current.generation + 1 };
  }
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => { mountedRef.current = false; };
  }, []);
  useEffect(() => {
    if (recordedCalibrationAvailable && !recordedCalibration.locked) onCalibrationSettled?.();
  }, [recordedCalibrationAvailable, recordedCalibration.locked, onCalibrationSettled]);
  useEffect(() => {
    if (develop || !plcDialogOpen) return;
    onBindingDialogChange?.(true);
    return () => onBindingDialogChange?.(false);
  }, [develop, plcDialogOpen, onBindingDialogChange]);

  useEffect(() => {
    if (develop) return;
    let active = true;
    setLoadBusy(true); setLoadError('');
    invoke<DeviceRow[]>('devices.list').then(value => { if (active) setRows(value); })
      .catch(err => { if (active) { setRows([]); setLoadError(errorMessage(err)); } })
      .finally(() => { if (active) setLoadBusy(false); });
    return () => { active = false; };
  }, [develop, revision]);

  const selected = scanned?.find(device => device.id === selectedDevice);
  const deviceIdCounts = new Map<string, number>();
  for (const device of scanned || []) deviceIdCounts.set(device.id, (deviceIdCounts.get(device.id) || 0) + 1);
  const duplicateIds = new Set([...deviceIdCounts].filter(([, count]) => count > 1).map(([id]) => id));
  const formats = selected?.formats.filter(format => SUPPORTED_FORMATS.has(format.sample_format)) ?? [];
  const selectedFormat = formatIndex === '' ? undefined : formats[Number(formatIndex)];
  const numericRate = Number(sampleRate);
  const validRate = !!selectedFormat && Number.isSafeInteger(numericRate) && numericRate >= selectedFormat.min_sample_rate && numericRate <= selectedFormat.max_sample_rate;
  const managed = rows.find(row => row.hardware_id === selectedManagedId);
  const channelCount = managed && Number.isInteger(managed.channel_count) && managed.channel_count > 0 && managed.channel_count <= 1024 ? managed.channel_count : 0;
  const calibration = calibrationMap(managed?.mic_cal);
  const activeChannel = channelEntry(calibration, calibrationChannel);
  const calibrationSelection = managed && Number.isSafeInteger(managed.hardware_id) && managed.hardware_id > 0
    && calibrationChannel < channelCount && activeChannel ? { hardwareId: managed.hardware_id, channelIndex: calibrationChannel } : null;
  const recordingDeviceId = (recordedCalibration.view.job ?? recordedCalibration.view.pendingStart)?.hardwareId;
  const recordingDeviceName = rows.find(row => row.hardware_id === recordingDeviceId)?.alias;
  const savedDeviation = typeof activeChannel?.deviation_value === 'string' || typeof activeChannel?.deviation_value === 'number' ? String(activeChannel.deviation_value) : '';
  const deviationText = deviation.trim().replace(/Pa\/V$/, '').trim();
  const validDeviation = /^[+-]?(?:\d+(?:\.\d*)?|\.\d+)$/.test(deviationText) && Number.isFinite(Number(deviationText));
  const bindingLocked = resourceLocked || recordedCalibration.locked || scanBusy || mutationBusy || bindingLoading || plcDialogOpen;
  const locked = bindingLocked || bindingOpen || (develop && developHardwareLocked);
  const plcSettingsBlocked = resourceLocked || recordedCalibration.locked || managedCalibration.operationActive
    || bindingOpen || confirmDelete || scanBusy || mutationBusy || nativeBindingBusy;
  const processPlcAvailable = status?.capabilities?.process_plc === true && canMaintainHardware;
  const commissioningAvailable = develop && status?.capabilities?.develop_factory_commissioning === true && canMaintainHardware;
  const plcSettings = <PlcSettings
    supported={status?.capabilities?.plc_settings === true} linksSupported={status?.capabilities?.plc_links === true}
    permitted={canMaintainHardware} blocked={plcSettingsBlocked || commissioningDialogOpen} onDialogChange={setStationDialogOpen} develop={develop}
    productionControls={develop ? plcProduction : undefined}
    extraActions={processPlcAvailable || commissioningAvailable ? <>
      {processPlcAvailable && <ProcessPlcPanel status={processPlc} blocked={plcSettingsBlocked || stationDialogOpen || commissioningDialogOpen} onDialogChange={setProcessDialogOpen} />}
      {commissioningAvailable && <DevelopPlcCommissioning blocked={plcSettingsBlocked || stationDialogOpen || processDialogOpen} onDialogChange={setCommissioningDialogOpen} />}
    </> : undefined} />;
  const context = JSON.stringify([selectedManagedId, host, selectedDevice, phase, resourceLocked, revision, managed?.name, managed?.hostapi, managed?.samplerate, managed?.channel_count, managed?.mic_cal]);
  currentContextRef.current = context;
  const snapshotCalibration = calibrationMap(bindingSnapshot?.mic_cal);
  const snapshotRows = bindingSnapshot && Number.isSafeInteger(bindingSnapshot.channels) && bindingSnapshot.channels > 0 && bindingSnapshot.channels <= 1024
    ? Array.from({ length: bindingSnapshot.channels }, (_, index) => ({ index, entry: channelEntry(snapshotCalibration, index) })) : [];
  const snapshotComplete = !!bindingSnapshot && bindingSnapshot.calibration_valid === true && snapshotRows.length === bindingSnapshot.channels && snapshotRows.every(row => !!row.entry);
  const systemMatches = !!bindingSnapshot && !!selected && bindingSnapshot.hardware_id === selectedManagedId
    && bindingSnapshot.name === selected.name && bindingSnapshot.hostapi === (host === 'Wasapi' ? 'Windows WASAPI' : 'ASIO')
    && (scanned?.filter(device => device.id === selected.id).length === 1)
    && selected.formats.some(format => SUPPORTED_FORMATS.has(format.sample_format) && format.channels === bindingSnapshot.channels && format.min_sample_rate <= bindingSnapshot.sample_rate && bindingSnapshot.sample_rate <= format.max_sample_rate);

  function connectionStatus(row: DeviceRow): { label: string; detail?: string } {
    const rowHost = row.hostapi === 'Windows WASAPI' ? 'Wasapi' : row.hostapi === 'ASIO' ? 'Asio' : null;
    if (!rowHost) return { label: '驱动不支持' };
    if (rowHost !== host || !scanAttempt || scanAttempt.host !== host) return { label: '未扫描' };
    if (scanAttempt.generation !== scanScopeRef.current.generation) return { label: '扫描结果已过期' };
    if (scanBusy) return { label: '扫描中' };
    if (scanError) return { label: '扫描失败', detail: scanError };
    if (catalogError || !scanBindings || !scanned) return { label: '绑定核验失败', detail: catalogError || '请重新扫描' };
    if (scanBindings.host !== host || scanBindings.generation !== scanAttempt.generation
        || !Number.isSafeInteger(row.hardware_id) || row.hardware_id <= 0) return { label: '设备资料无效' };
    const matches = scanBindings.items.filter(item => item && item.hardware_id === String(row.hardware_id));
    if (matches.length !== 1) return { label: '设备资料已变化', detail: '请刷新受管设备并重新扫描' };
    const binding = matches[0];
    if (binding.name !== row.name || binding.hostapi !== row.hostapi || binding.samplerate !== row.samplerate
        || binding.channel_count !== row.channel_count) return { label: '设备资料已变化', detail: '请刷新受管设备并重新扫描' };
    if (binding.bound === false) return { label: '需要重新绑定', detail: binding.reason || undefined };
    if (binding.bound !== true || typeof binding.device_id !== 'string' || !binding.device_id) return { label: '绑定资料无效' };
    const devices = scanned.filter(device => device && device.id === binding.device_id);
    if (devices.length === 0) return { label: '未发现设备' };
    if (devices.length !== 1) return { label: '设备标识不唯一' };
    const device = devices[0];
    if (device.host !== host || device.name !== row.name || !Array.isArray(device.formats)
        || !Number.isSafeInteger(row.samplerate) || row.samplerate <= 0
        || !Number.isSafeInteger(row.channel_count) || row.channel_count <= 0
        || !device.formats.some(format => format && SUPPORTED_FORMATS.has(format.sample_format)
          && Number.isSafeInteger(format.min_sample_rate) && Number.isSafeInteger(format.max_sample_rate)
          && format.min_sample_rate > 0 && format.min_sample_rate <= format.max_sample_rate
          && format.channels === row.channel_count && format.min_sample_rate <= row.samplerate
          && row.samplerate <= format.max_sample_rate)) return { label: '设备或格式不匹配' };
    return { label: '已识别', detail: '最近一次扫描匹配；录音前仍会重新核验设备。' };
  }

  useEffect(() => { setCalibrationChannel(0); }, [selectedManagedId]);
  useEffect(() => { setDeviation(savedDeviation); }, [selectedManagedId, calibrationChannel, savedDeviation]);
  useEffect(() => () => onBindingDialogChange?.(false), [onBindingDialogChange]);
  useEffect(() => {
    if (!bindingOpen || bindingContext === context) return;
    bindingSequence.current += 1;
    setBindingOpen(false); onBindingDialogChange?.(false); setBindingLoading(false); setBindingSnapshot(null); setBindingConfirmed(false);
    setNotice('设备选择或录音状态已变化，请重新读取校准快照后确认。');
  }, [bindingOpen, bindingContext, context, onBindingDialogChange]);

  async function scan() {
    if (locked || scanInFlight.current) return;
    scanInFlight.current = true;
    const attempt = { host, generation: scanScopeRef.current.generation };
    const current = () => mountedRef.current && scanScopeRef.current.generation === attempt.generation;
    setScanAttempt(attempt); setScanBindings(null); setCatalogError('');
    setScanBusy(true); setScanError(''); setScanned(null); setSelectedDevice(''); setFormatIndex(''); setSampleRate('');
    let enumerated = false;
    try {
      const devices = await invoke<InputDevice[]>('devices.enumerate', { host: attempt.host });
      if (!current()) return;
      if (!Array.isArray(devices)) throw new Error('系统设备列表无效');
      enumerated = true;
      setScanned(devices);
      if (develop) return;
      const catalog = await invoke<{ items: BindingCatalogItem[] }>('devices.list', { binding_catalog: true, host: attempt.host });
      if (!current()) return;
      if (!catalog || !Array.isArray(catalog.items)) throw new Error('设备绑定目录无效');
      setScanBindings({ ...attempt, items: catalog.items });
    } catch (err) {
      if (current()) (enumerated ? setCatalogError : setScanError)(errorMessage(err));
    } finally {
      scanInFlight.current = false;
      if (mountedRef.current) setScanBusy(false);
    }
  }

  async function mutate(method: 'devices.add' | 'devices.rename' | 'devices.delete') {
    if (locked) return;
    let params: Record<string, unknown>;
    if (method === 'devices.add') {
      if (!selected || !selectedFormat || !validRate || !alias.trim()) return;
      params = { host, device_id: selected.id, alias: alias.trim(), sample_rate: numericRate, channels: selectedFormat.channels };
    } else {
      if (!managed || (method === 'devices.rename' && !alias.trim())) return;
      params = { hardware_id: managed.hardware_id, ...(method === 'devices.rename' ? { alias: alias.trim() } : {}) };
    }
    setMutationBusy(true); setMutationError(''); setNotice('');
    try {
      const result = await invoke<{ hardware_id?: number; alias?: string }>(method, params);
      if (method === 'devices.add') { setSelectedManagedId(result.hardware_id ?? null); setNotice('输入设备已加入硬件管理。'); }
      if (method === 'devices.rename') setNotice('设备别名已保存。');
      if (method === 'devices.delete') { setSelectedManagedId(null); setAlias(''); setNotice('输入设备已移除。'); setConfirmDelete(false); }
      setRevision(value => value + 1);
    } catch (err) { setMutationError(errorMessage(err)); setConfirmDelete(false); }
    finally { setMutationBusy(false); }
  }

  async function updateChannel(method: 'devices.set_channel_enabled' | 'devices.set_calibration', channelIndex: number, value: boolean | string) {
    if (locked || !managed || channelIndex < 0 || channelIndex >= channelCount || !channelEntry(calibration, channelIndex)) return;
    const params = method === 'devices.set_channel_enabled'
      ? { hardware_id: managed.hardware_id, channel_index: channelIndex, enabled: value }
      : { hardware_id: managed.hardware_id, channel_index: channelIndex, deviation: value };
    setMutationBusy(true); setMutationError(''); setNotice('');
    try {
      const result = await invoke<{ hardware_id: number; mic_cal: Record<string, unknown> }>(method, params);
      setRows(previous => previous.map(row => row.hardware_id === result.hardware_id ? { ...row, mic_cal: result.mic_cal } : row));
      setScanInvalidation(value => value + 1);
      setNotice(method === 'devices.set_calibration' ? '通道校准值已保存。' : '通道启用状态已保存。');
    } catch (err) { setMutationError(errorMessage(err)); }
    finally { setMutationBusy(false); }
  }

  async function readBindingSnapshot(key: string, hardwareId: number) {
    const sequence = ++bindingSequence.current;
    setBindingLoading(true); setBindingError(''); setBindingSnapshot(null); setBindingConfirmed(false);
    try {
      const snapshot = await invoke<BindingSnapshot>('devices.binding_status', { hardware_id: hardwareId });
      if (sequence !== bindingSequence.current || currentContextRef.current !== key) return;
      if (snapshot.hardware_id !== hardwareId || typeof snapshot.revision !== 'string' || !snapshot.revision) throw new Error('后端返回的校准快照不完整');
      setBindingSnapshot(snapshot);
    } catch (err) {
      if (sequence === bindingSequence.current && currentContextRef.current === key) setBindingError(`读取失败：${errorMessage(err)}。请重新读取。`);
    } finally { if (sequence === bindingSequence.current) setBindingLoading(false); }
  }

  function openBinding() {
    if (locked || !managed || !selected) return;
    setNotice(''); setBindingContext(context); setBindingOpen(true); onBindingDialogChange?.(true);
    void readBindingSnapshot(context, managed.hardware_id);
  }

  function closeBinding() {
    bindingSequence.current += 1;
    setBindingOpen(false); onBindingDialogChange?.(false); setBindingLoading(false); setBindingSnapshot(null); setBindingConfirmed(false); setBindingError('');
  }

  async function confirmBinding() {
    if (bindingLocked || !bindingSnapshot || !bindingConfirmed || !snapshotComplete || !systemMatches || bindingContext !== currentContextRef.current || !selected || !managed) return;
    const key = bindingContext;
    const sequence = ++bindingSequence.current;
    setBindingLoading(true); setBindingError('');
    try {
      await invoke('devices.bind', { hardware_id: managed.hardware_id, host, device_id: selected.id, confirm_calibration: true, revision: bindingSnapshot.revision });
      if (sequence !== bindingSequence.current || currentContextRef.current !== key) return;
      closeBinding(); setNotice('设备已绑定；请在投入检测前核对实际声卡及校准。'); setRevision(value => value + 1);
    } catch (err) {
      if (sequence === bindingSequence.current && currentContextRef.current === key) {
        setBindingSnapshot(null); setBindingConfirmed(false);
        setBindingError(`绑定未完成：${errorMessage(err)}。请重新读取校准快照后确认。`);
      }
    } finally { if (sequence === bindingSequence.current) setBindingLoading(false); }
  }

  function chooseFormat(index: string) {
    setFormatIndex(index);
    const format = index === '' ? undefined : formats[Number(index)];
    setSampleRate(format ? String(format.min_sample_rate <= 48000 && format.max_sample_rate >= 48000 ? 48000 : format.min_sample_rate) : '');
  }

  async function registerDevelopInput() {
    if (locked || !canMaintainHardware || !selected || duplicateIds.has(selected.id)
      || !selectedFormat || !validRate || !alias.trim() || scanAttempt?.generation !== scanScopeRef.current.generation) return;
    setMutationBusy(true);
    setMutationError('');
    setNotice('');
    setNativeBindingBusy(true);
    let registered = false;
    try {
      const response = await invoke<{ managed_input: { hardware_id: string; hardware_revision: string } }>('devices.register_managed_input', {
        host, device_id: selected.id, alias: alias.trim(), sample_rate: numericRate, channels: selectedFormat.channels,
      });
      const asset = response?.managed_input;
      if (!asset || !/^[1-9]\d{0,18}$/.test(asset.hardware_id) || !/^[1-9]\d{0,18}$/.test(asset.hardware_revision)) {
        throw new Error('登记回执不完整，请刷新受管输入列表核对');
      }
      registered = true;
      setRegisteredInputId(asset.hardware_id);
      const reply = await invoke<{ state: string; binding: { hardware_id: string; device_id: string } | null }>('devices.bind_native_input', {
        hardware_id: asset.hardware_id, expected_hardware_revision: asset.hardware_revision,
        expected_binding_revision: null, host, device_id: selected.id,
      });
      if (reply.state !== 'bound' || reply.binding?.hardware_id !== asset.hardware_id || reply.binding.device_id !== selected.id) {
        throw new Error('本机绑定回执不完整');
      }
      setNotice('受管输入已登记并绑定。');
    } catch (error) {
      setMutationError(registered ? `受管输入已登记，请在列表中核对本机绑定。${errorMessage(error)}` : errorMessage(error));
    } finally {
      reloadDevices();
      setMutationBusy(false);
      setNativeBindingBusy(false);
    }
  }

  const discovery = <div className={develop ? 'develop-hardware-form' : 'legacy-hardware-discovery'}>
    <label>驱动<select value={host} disabled={locked} onChange={e => { setHost(e.target.value as InputHost); setScanned(null); setScanBindings(null); setCatalogError(''); setSelectedDevice(''); setFormatIndex(''); setSampleRate(''); setScanError(''); }}><option value="Wasapi">WASAPI</option><option value="Asio">ASIO</option></select></label>
    {!develop && <button className="secondary" disabled={locked} onClick={scan}>{scanBusy ? '正在扫描…' : '刷新系统设备'}</button>}
    <label>系统输入设备<select value={selectedDevice} disabled={locked || !scanned?.length} onChange={e => { setSelectedDevice(e.target.value); setFormatIndex(''); setSampleRate(''); }}><option value="">{scanBusy ? '正在扫描…' : scanError ? '扫描失败' : recordingActive ? '当前不可扫描' : scanned === null ? '请先刷新系统设备' : scanned.length ? '请选择输入设备' : '未发现输入设备'}</option>{scanned?.map((device, index) => <option key={`${device.id}-${index}`} value={device.id} disabled={duplicateIds.has(device.id)}>{device.name}{duplicateIds.has(device.id) ? '（设备 ID 重复，无法选择）' : ''}</option>)}</select></label>
    <label>设备别名<input value={alias} disabled={locked} onChange={e => setAlias(e.target.value)} placeholder="输入设备别名" /></label>
    {selected && <><label>输入格式<select value={formatIndex} disabled={locked || !formats.length} onChange={e => chooseFormat(e.target.value)}><option value="">{formats.length ? '请选择输入格式' : '无受支持的输入格式'}</option>{formats.map((format, index) => <option key={`${format.channels}-${format.min_sample_rate}-${format.max_sample_rate}-${format.sample_format}-${index}`} value={index}>{format.channels} 通道 · {format.sample_format} · {format.min_sample_rate}–{format.max_sample_rate} Hz</option>)}</select></label><label>采样率（Hz）<input type="number" min={selectedFormat?.min_sample_rate} max={selectedFormat?.max_sample_rate} step="1" value={sampleRate} disabled={locked || !selectedFormat} onChange={e => setSampleRate(e.target.value)} /></label></>}
  </div>;

  if (develop) {
    const nativeBindingSupported = status?.capabilities?.develop_native_input_binding === true;
    const canWriteManaged = status?.capabilities?.develop_managed_input_write === true;
    return <div inert={plcDialogOpen}>
        <DevelopManagedInputs supported={nativeBindingSupported} permitted={canMaintainHardware}
          blocked={resourceLocked || plcDialogOpen || mutationBusy || scanBusy} refresh={revision}
          selectedRegistration={registeredInputId} canWrite={canWriteManaged} canRemove={status?.capabilities?.develop_managed_input_remove === true}
          onBusyChange={setNativeBindingBusy} measuredCalibration={managedCalibrationAvailable ? managedCalibration : undefined}
          alias={alias} onAliasChange={setAlias} onRetry={reloadDevices} plcSettings={plcSettings}
          refreshSystem={<button type="button" className="secondary" disabled={locked} onClick={scan}>
            {scanBusy ? '正在扫描…' : '刷新系统设备'}</button>}
          registerAction={<button type="button" className="primary"
            disabled={locked || !selected || !validRate || !alias.trim() || scanAttempt?.generation !== scanScopeRef.current.generation}
            onClick={() => void registerDevelopInput()}>添加设备</button>}
          registration={canMaintainHardware && canWriteManaged ? <>
            {discovery}
            {scanError && <div role="alert" className="error-banner">{scanError}</div>}
            {mutationError && <div role="alert" className="error-banner">{mutationError}</div>}
            {notice && <div role="status" className="success-banner">{notice}</div>}
          </> : undefined} />
    </div>;
  }

  return <>
    <div className="page-heading"><div><div className="eyebrow">HARDWARE</div><h1>硬件</h1><p>查看系统输入设备和已管理设备。</p></div><div className="heading-actions"><button className="secondary" disabled={mutationBusy || bindingOpen || plcDialogOpen || recordedCalibration.locked} onClick={reloadDevices}>↻ 刷新受管设备</button></div></div>
    {loadError && <div className="error-banner" role="alert"><span>!</span><div>读取受管设备失败：{loadError}</div></div>}
    {mutationError && <div className="error-banner" role="alert"><span>!</span><div>硬件操作失败：{mutationError}</div></div>}
    {notice && <div className="success-banner" role="status">{notice}</div>}
    <div className="notice compact-notice"><span>i</span><div><strong>设备状态基于最近一次扫描</strong><p>识别结果不代表设备已打开；录音前仍会重新核验。ASIO 标识只能识别驱动，物理声卡仍需人工确认。</p></div></div>
    <div className="legacy-hardware-layout" inert={plcDialogOpen}><section className="panel"><div className="section-title"><div><h2>输入硬件管理 <span className="count-badge">{rows.length}</span></h2><p>系统设备与受管设备</p></div></div>
      {discovery}
      {scanError && <div className="error-banner" role="alert"><span>!</span><div>{host === 'Asio' ? 'ASIO' : 'WASAPI'} 设备扫描失败：{scanError}</div></div>}
      {catalogError && <div className="error-banner" role="alert"><span>!</span><div>已扫描系统设备，但受管绑定核验失败：{catalogError}</div></div>}
      {!scanBusy && !scanError && scanned?.length === 0 && <p className="disabled-hint">该驱动下未发现输入设备。</p>}
      {resourceLocked && <p className="disabled-hint">{factoryLocked ? 'PLC 监听期间暂不扫描或修改设备。'
        : ['running', 'recording', 'analyzing', 'stopping'].includes(phase || '') ? '录音期间暂不扫描或修改设备。' : '无法确认录音状态，暂不扫描或修改设备。'}</p>}
      <div className="record-actions legacy-hardware-actions"><button className="secondary" disabled={locked || !selected || !selectedFormat || !validRate || !alias.trim()} onClick={() => void mutate('devices.add')}>添加设备</button><button className="secondary" disabled={locked || !managed || !alias.trim()} onClick={() => void mutate('devices.rename')}>保存别名</button><button className="secondary" disabled={locked || !managed} onClick={() => setConfirmDelete(true)}>移除设备</button><button className="secondary" disabled={locked || !managed || !selected} onClick={openBinding}>重新绑定</button></div>
      {selected && <div className="legacy-formats"><strong>可用输入格式</strong><span title={selected.id}>设备 ID：{selected.id}</span><table><thead><tr><th>通道</th><th>采样率范围</th><th>样本格式</th></tr></thead><tbody>{selected.formats.map((format, index) => <tr key={`${format.channels}-${format.min_sample_rate}-${format.max_sample_rate}-${format.sample_format}-${index}`}><td>{format.channels}</td><td>{format.min_sample_rate} – {format.max_sample_rate} Hz</td><td>{format.sample_format}</td></tr>)}</tbody></table>{selected.formats.length === 0 && <p className="disabled-hint">该设备未报告可用输入格式。</p>}</div>}
      <div className="table-wrap"><h3 className="managed-table-heading">已管理设备</h3><table><thead><tr><th>选择</th><th>设备别名</th><th>系统设备</th><th>驱动</th><th>输入通道</th><th>采样率</th><th>连接状态</th></tr></thead><tbody>{rows.map(row => { const connection = connectionStatus(row); return <tr key={row.hardware_id} className={selectedManagedId === row.hardware_id ? 'hardware-selected' : ''}><td><input type="radio" name="managed-device" aria-label={`选择 ${row.alias}`} checked={selectedManagedId === row.hardware_id} disabled={locked} onChange={() => { setSelectedManagedId(row.hardware_id); setAlias(row.alias); setNotice(''); setMutationError(''); }} /></td><td><strong>{row.alias}</strong><small className="cell-note">ID {row.hardware_id}</small></td><td>{row.name}</td><td>{row.hostapi || '—'}</td><td>{row.channel_count}</td><td>{row.samplerate ? `${row.samplerate} Hz` : '—'}</td><td><span className="label-badge" title={connection.detail}>{connection.label}</span></td></tr>; })}</tbody></table>{!loadBusy && !rows.length && !loadError && <div className="table-empty">暂无已管理的输入设备</div>}{loadBusy && <div className="table-empty">正在读取设备…</div>}</div>
    </section><aside className="legacy-hardware-right"><section className="panel legacy-card"><h2>硬件通道启用</h2>{!managed ? <p className="disabled-hint">请选择一台受管输入设备。</p> : !channelCount || !calibration ? <p className="hardware-warning">设备通道数或校准数据无效，未作任何修改。</p> : <div className="hardware-channels">{Array.from({ length: channelCount }, (_, index) => {
      const entry = channelEntry(calibration, index);
      const enabled = channelEnabled(entry?.is_selected);
      return <label key={index}><input type="checkbox" checked={enabled === true} disabled={locked || !entry || enabled === null} onChange={event => void updateChannel('devices.set_channel_enabled', index, event.target.checked)} />In{index + 1}{(!entry || enabled === null) && <span title="旧校准数据缺少通道或启用状态">（数据异常）</span>}</label>;
    })}</div>}</section>
    <section className="panel legacy-card">
      <h2>麦克风输入校准</h2>
      {managed && channelCount > 0 && calibration ? <div className="manual-calibration">
        <label>通道<select value={calibrationChannel} disabled={locked} onChange={event => setCalibrationChannel(Number(event.target.value))}>
          {Array.from({ length: channelCount }, (_, index) => <option key={index} value={index}>In{index + 1}</option>)}
        </select></label>
        <label>校准值（Pa/V）<input value={deviation} disabled={locked || !activeChannel} onChange={event => setDeviation(event.target.value)} placeholder="请输入校准值" /></label>
        {!activeChannel && <p className="hardware-warning">该通道缺少校准数据，无法保存。</p>}
        <div className="record-actions"><button className="secondary" disabled={locked || !activeChannel || !validDeviation}
          onClick={() => void updateChannel('devices.set_calibration', calibrationChannel, deviation)}>保存</button></div>
      </div> : <p className="disabled-hint">选择有有效校准数据的受管输入设备。</p>}
      {recordedCalibrationAvailable && <RecordedCalibration controller={recordedCalibration} selection={calibrationSelection}
        blocked={locked || confirmDelete || loadBusy || !!loadError} deviceName={recordingDeviceName} />}
    </section>{plcSettings}
    </aside></div>
    {confirmDelete && managed && <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="remove-hardware-title"><header className="modal-heading"><h2 id="remove-hardware-title">确认移除</h2><button type="button" aria-label="关闭" disabled={mutationBusy} onClick={() => setConfirmDelete(false)}>×</button></header><div className="user-form"><p className="confirm-copy">确定移除「{managed.alias}」及其全部通道校准值吗？</p><div className="modal-actions"><button className="secondary" disabled={mutationBusy} onClick={() => setConfirmDelete(false)}>取消</button><button className="primary" disabled={mutationBusy} onClick={() => void mutate('devices.delete')}>{mutationBusy ? '处理中…' : '确认移除'}</button></div></div></section></div>}
    {bindingOpen && managed && selected && <div className="modal-backdrop"><section className="user-modal binding-modal" role="dialog" aria-modal="true" aria-labelledby="bind-hardware-title"><header className="modal-heading"><h2 id="bind-hardware-title">确认重新绑定</h2><button type="button" aria-label="关闭" disabled={bindingLoading} onClick={closeBinding}>×</button></header><div className="user-form">
      <p>请核对实际输入设备和当前每个通道的校准；系统不会自动判断校准是否适用于新设备。</p>
      {host === 'Asio' && <p className="confirm-copy">ASIO 设备 ID 仅代表驱动名称，不能唯一识别物理声卡；请人工核对实际硬件及通道校准。</p>}
      <div className="binding-details"><strong>所选系统设备</strong><span>{selected.name}</span><span>驱动：{host === 'Asio' ? 'ASIO' : 'WASAPI'}</span><span className="binding-id">设备 ID：{selected.id}</span></div>
      {bindingLoading && <p className="disabled-hint">正在处理，请稍候…</p>}
      {bindingError && <div className="error-banner" role="alert"><span>!</span><div>{bindingError}</div></div>}
      {bindingSnapshot && <><div className="binding-details"><strong>已保存的受管设备：{managed.alias}</strong><span>名称：{bindingSnapshot.name}</span><span>驱动：{bindingSnapshot.hostapi}</span><span>采样率：{bindingSnapshot.sample_rate} Hz；通道数：{bindingSnapshot.channels}</span><span>{bindingSnapshot.bound ? `当前绑定：${bindingSnapshot.device_id || '已绑定'}` : `当前未绑定：${bindingSnapshot.reason || '需要重新绑定'}`}</span></div>
        {!systemMatches && <p className="hardware-warning">所选系统设备与已保存的名称、驱动、采样率或通道数不匹配，或设备 ID 不唯一，不能绑定。</p>}
        {!snapshotComplete && <p className="hardware-warning">校准快照不完整或无效：{bindingSnapshot.calibration_error || '请检查全部通道数据'}。不能绑定。</p>}
        <div className="binding-table"><table><thead><tr><th>通道</th><th>物理索引</th><th>启用</th><th>校准值（Pa/V）</th></tr></thead><tbody>{snapshotRows.map(({ index, entry }) => <tr key={index}><td>In{index + 1}</td><td>{entry?.binding_index === undefined ? '无效' : String(entry.binding_index)}</td><td>{channelEnabled(entry?.is_selected) === true ? '启用' : channelEnabled(entry?.is_selected) === false ? '停用' : '无效'}</td><td>{entry?.deviation_value === undefined ? '无效' : String(entry.deviation_value)}</td></tr>)}</tbody></table></div>
        <label className="binding-confirm"><input type="checkbox" checked={bindingConfirmed} disabled={bindingLoading || !snapshotComplete || !systemMatches || bindingContext !== context} onChange={event => setBindingConfirmed(event.target.checked)} />我已核对实际设备，并确认以上通道校准适用于所选设备。</label></>}
      <div className="modal-actions"><button className="secondary" disabled={bindingLoading} onClick={closeBinding}>取消</button>{!bindingSnapshot && !bindingLoading && <button className="secondary" disabled={recordingActive || bindingContext !== context} onClick={() => void readBindingSnapshot(bindingContext, managed.hardware_id)}>重新读取校准快照</button>}<button className="primary" disabled={bindingLocked || !bindingSnapshot || !bindingConfirmed || !snapshotComplete || !systemMatches || bindingContext !== context} onClick={() => void confirmBinding()}>确认绑定</button></div>
    </div></section></div>}
  </>;
}
