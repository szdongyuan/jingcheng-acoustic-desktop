import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react';
import { errorMessage, invoke } from './backend';
import { RecordedCalibration, type ManagedCalibrationSelection, type useRecordedCalibration } from './RecordedCalibration';
import './DevelopManagementPages.css';

type InputHost = 'Wasapi' | 'Asio';
type InputFormat = { channels: number; min_sample_rate: number; max_sample_rate: number; sample_format: string };
type InputDevice = { host: InputHost; id: string; name: string; formats: InputFormat[] };
type ManagedInput = {
  hardware_id: string;
  hardware_revision: string;
  calibration_revision: string;
  alias: string;
  descriptor: { device_name: string; hostapi_name: string; sample_rate_hz: number; input_channels: number };
  calibration: { channels: { channel_index: number; trusted: boolean; correction_db: number | null }[] };
};
type NativeBinding = {
  hardware_id: string;
  hardware_revision: string;
  binding_revision: string;
  host: InputHost;
  device_id: string;
  device_name: string;
  sample_rate_hz: number;
  channel_count: number;
  sample_formats: string[];
};
type BindingState = {
  state: 'unbound' | 'bound' | 'stale';
  binding: NativeBinding | null;
  binding_revision: string | null;
  detail?: string;
};
type BindingStatus = { pending: true } | { pending: false; result: BindingState } | { pending: false; error: string };
type ScanResult = { generation: number; devices: InputDevice[] };

const SUPPORTED_FORMATS = new Set(['F32', 'F64', 'I8', 'I16', 'I24', 'I32', 'U8', 'U16', 'U24', 'U32']);

function exactNumber(value: unknown): value is string {
  return typeof value === 'string' && /^[1-9]\d{0,18}$/.test(value);
}

function savedHost(name: string): InputHost | null {
  if (name === 'Windows WASAPI') return 'Wasapi';
  if (name === 'ASIO') return 'Asio';
  return null;
}

function hostLabel(host: InputHost) {
  return host === 'Wasapi' ? 'WASAPI' : 'ASIO';
}

function hasGeometry(rate: number, channels: number) {
  return Number.isInteger(rate) && rate > 0 && rate <= 0xffffffff
    && Number.isInteger(channels) && channels > 0 && channels <= 508;
}

function eligibleDevices(devices: InputDevice[], asset: ManagedInput, host: InputHost) {
  const rate = asset.descriptor.sample_rate_hz;
  const channels = asset.descriptor.input_channels;
  const counts = new Map<string, number>();
  const candidates = devices.filter(device => device?.host === host && typeof device.id === 'string' && !!device.id.trim());
  for (const device of candidates) counts.set(device.id, (counts.get(device.id) ?? 0) + 1);
  return candidates.filter(device => counts.get(device.id) === 1 && typeof device.name === 'string'
    && !!device.name.trim() && Array.isArray(device.formats) && device.formats.some(format => format
      && format.channels === channels && SUPPORTED_FORMATS.has(format.sample_format)
      && Number.isInteger(format.min_sample_rate) && Number.isInteger(format.max_sample_rate)
      && format.min_sample_rate > 0 && format.min_sample_rate <= rate && format.max_sample_rate >= rate));
}

function readBinding(reply: BindingState, asset: ManagedInput): BindingState {
  if (!reply || (reply.binding_revision !== null && !exactNumber(reply.binding_revision))) {
    throw new Error('本机绑定版本无效');
  }
  if (reply.state === 'unbound' && reply.binding === null && reply.binding_revision === null) return reply;
  if (reply.state === 'stale' && reply.binding === null) return reply;
  const binding = reply.binding;
  if (reply.state !== 'bound' || !binding || reply.binding_revision === null
      || binding.binding_revision !== reply.binding_revision || binding.hardware_id !== asset.hardware_id
      || typeof binding.device_id !== 'string' || !binding.device_id
      || typeof binding.device_name !== 'string' || !binding.device_name
      || !Array.isArray(binding.sample_formats) || !binding.sample_formats.length
      || !binding.sample_formats.every(format => SUPPORTED_FORMATS.has(format))) {
    throw new Error('本机绑定信息不完整，请重新核对');
  }
  if (binding.hardware_revision !== asset.hardware_revision
      || binding.host !== savedHost(asset.descriptor.hostapi_name)
      || binding.sample_rate_hz !== asset.descriptor.sample_rate_hz
      || binding.channel_count !== asset.descriptor.input_channels) {
    return {
      state: 'stale', binding: null, binding_revision: reply.binding_revision,
      detail: '当前 CPAL 绑定与受管输入的驱动或规格不一致，请刷新设备并重新确认。',
    };
  }
  return reply;
}

function bindingLabel(status: BindingStatus) {
  if (status.pending) return '核对中';
  if ('error' in status) return '核对失败';
  return { unbound: '未绑定', bound: '已绑定', stale: '绑定已过期' }[status.result.state];
}

export function DevelopManagedInputs({ supported, permitted, blocked, refresh, onBusyChange,
  canWrite, canRemove = false, registration, registerAction, refreshSystem, onRetry, alias, onAliasChange,
  selectedRegistration, plcSettings, measuredCalibration }: {
  supported: boolean;
  permitted: boolean;
  blocked: boolean;
  refresh: number;
  onBusyChange: (busy: boolean) => void;
  canWrite: boolean;
  canRemove?: boolean;
  registration?: ReactNode;
  registerAction?: ReactNode;
  refreshSystem?: ReactNode;
  onRetry: () => void;
  alias: string;
  onAliasChange: (alias: string) => void;
  selectedRegistration: string;
  plcSettings: ReactNode;
  measuredCalibration?: ReturnType<typeof useRecordedCalibration>;
}) {
  const [inventory, setInventory] = useState<ManagedInput[] | null>(null);
  const [loadError, setLoadError] = useState('');
  const [selectedId, setSelectedId] = useState('');
  const [selectedChannel, setSelectedChannel] = useState<{ hardwareId: string; index: number } | null>(null);
  const [busy, setBusy] = useState<'binding' | 'editing' | null>(null);
  const [bindingStatus, setBindingStatus] = useState<BindingStatus>({ pending: true });
  const [aliasNotice, setAliasNotice] = useState('');
  const [aliasFailure, setAliasFailure] = useState('');
  const [removal, setRemoval] = useState<ManagedInput | null>(null);
  const removing = useRef(false);
  const savingAlias = useRef(false);
  const lastRegistration = useRef('');

  useEffect(() => {
    if (!supported || !permitted) return;
    let active = true;
    setInventory(null);
    setLoadError('');
    void invoke<{ inputs: ManagedInput[] }>('devices.managed_inputs')
      .then(reply => {
        if (!active) return;
        if (!Array.isArray(reply?.inputs)
          || !reply.inputs.every(input => exactNumber(input?.hardware_id) && exactNumber(input.hardware_revision)
            && typeof input.alias === 'string' && typeof input.descriptor?.device_name === 'string'
            && typeof input.descriptor.hostapi_name === 'string')
          || new Set(reply.inputs.map(input => input.hardware_id)).size !== reply.inputs.length) {
          throw new Error('受管输入列表无效');
        }
        setInventory(reply.inputs);
        if (lastRegistration.current !== selectedRegistration && reply.inputs.some(input => input.hardware_id === selectedRegistration)) {
          lastRegistration.current = selectedRegistration;
          setSelectedId(selectedRegistration);
        } else {
          setSelectedId(previous => reply.inputs.some(input => input.hardware_id === previous) ? previous : reply.inputs[0]?.hardware_id ?? '');
        }
      })
      .catch(error => { if (active) setLoadError(errorMessage(error)); });
    return () => { active = false; };
  }, [supported, permitted, refresh, selectedRegistration]);

  const notifyBindingBusy = useCallback((value: boolean) => {
    setBusy(value ? 'binding' : null);
    onBusyChange(value);
  }, [onBusyChange]);
  const notifyEditingBusy = useCallback((value: boolean) => {
    setBusy(value ? 'editing' : null);
    onBusyChange(value);
  }, [onBusyChange]);

  const ready = supported && permitted && inventory !== null;
  const selected = ready ? inventory.find(input => input.hardware_id === selectedId) : undefined;
  const channelIndex = selectedChannel && selectedChannel.hardwareId === selected?.hardware_id ? selectedChannel.index : 0;
  const activeBinding = !bindingStatus.pending && 'result' in bindingStatus && bindingStatus.result.state === 'bound'
    ? bindingStatus.result.binding : null;
  const measuredSelection: ManagedCalibrationSelection | null = selected && activeBinding
    && activeBinding.hardware_id === selected.hardware_id && activeBinding.hardware_revision === selected.hardware_revision
    && (selected.calibration_revision === '0' || exactNumber(selected.calibration_revision))
    && channelIndex >= 0 && channelIndex < activeBinding.channel_count
    && selected.calibration?.channels?.some(channel => channel.channel_index === channelIndex)
    ? { hardwareId: selected.hardware_id, hardwareRevision: selected.hardware_revision, bindingRevision: activeBinding.binding_revision,
      channelIndex, calibrationRevision: selected.calibration_revision } : null;
  const measuring = measuredCalibration?.operationActive === true;
  const editsBlocked = blocked || !!busy || measuring;
  const measuredId = measuredCalibration?.view.job?.hardwareId ?? measuredCalibration?.view.pendingStart?.hardwareId;
  const measuredName = inventory?.find(input => input.hardware_id === measuredId)?.alias;
  const selectedAlias = selected?.alias;
  useEffect(() => {
    if (ready) onAliasChange(selectedAlias ?? '');
  }, [ready, selectedId, selectedAlias, onAliasChange]);

  function selectInput(hardwareId: string) {
    if (busy || measuring || selectedId === hardwareId) return;
    setAliasNotice('');
    setAliasFailure('');
    setBindingStatus({ pending: true });
    setSelectedChannel(null);
    setSelectedId(hardwareId);
  }

  const savedInput = (updated: ManagedInput) => {
    if (updated.hardware_revision !== selected?.hardware_revision) setBindingStatus({ pending: true });
    setInventory(previous => previous?.map(input => input.hardware_id === updated.hardware_id ? updated : input) ?? null);
  };

  async function saveAlias() {
    const value = alias.trim();
    if (!selected || editsBlocked || savingAlias.current || !value || value === selected.alias) return;
    savingAlias.current = true;
    notifyEditingBusy(true);
    setAliasFailure('');
    setAliasNotice('');
    try {
      const { managed_input: updated } = await invoke<{ managed_input: ManagedInput }>('devices.rename_managed_input', {
        hardware_id: selected.hardware_id, expected_hardware_revision: selected.hardware_revision,
        expected_alias: selected.alias, alias: value,
      });
      if (updated?.hardware_id !== selected.hardware_id || updated.alias !== value) throw new Error('设备别名回执与所选设备不一致');
      savedInput(updated);
      setAliasNotice('设备别名已保存。');
    } catch (error) {
      setAliasFailure(errorMessage(error));
    } finally {
      savingAlias.current = false;
      notifyEditingBusy(false);
    }
  }

  function confirmRemoval() {
    if (!canRemove || !permitted || !selected || editsBlocked || removal) return;
    setRemoval(selected);
    setAliasNotice('');
    setAliasFailure('');
    onBusyChange(true);
  }

  function closeRemoval() {
    if (removing.current) return;
    setRemoval(null);
    onBusyChange(false);
  }

  async function removeInput() {
    if (!removal || !canRemove || !permitted || editsBlocked || removing.current
      || selected?.hardware_id !== removal.hardware_id || selected.hardware_revision !== removal.hardware_revision) return;
    removing.current = true;
    notifyEditingBusy(true);
    setAliasFailure('');
    try {
      const reply = await invoke<{ hardware_id: string; hardware_revision: string; removed: boolean }>('devices.remove_managed_input', {
        hardware_id: removal.hardware_id, expected_hardware_revision: removal.hardware_revision,
      });
      if (reply?.removed !== true || reply.hardware_id !== removal.hardware_id || reply.hardware_revision !== removal.hardware_revision) {
        throw new Error('移除回执与所选设备不一致，请核对设备列表。');
      }
      setInventory(previous => previous?.filter(input => input.hardware_id !== removal.hardware_id) ?? null);
      setSelectedId('');
      setAliasNotice('设备已移除。');
    } catch (error) {
      setAliasFailure(errorMessage(error));
    } finally {
      removing.current = false;
      setRemoval(null);
      notifyEditingBusy(false);
      onRetry();
    }
  }

  return <><div className="develop-hardware-layout" inert={!!removal}>
    <section className="panel legacy-card develop-device-inventory" aria-labelledby="develop-input-heading">
      <div className="section-title"><h2 id="develop-input-heading">输入硬件管理</h2></div>
      {!permitted ? <p className="disabled-hint">管理员或工程师可管理输入硬件。</p>
        : !supported ? <p className="disabled-hint">当前后端未提供本机输入绑定。</p>
        : <>
          <div className="develop-device-toolbar">
            <span>{ready ? `已管理 ${inventory.length} 台输入设备` : '正在读取输入设备…'}</span>
            {refreshSystem}
          </div>
          {registration}
          {canWrite && <div className="develop-management-actions">
            {registerAction}
            <button type="button" className="secondary" disabled={editsBlocked || !selected || !alias.trim() || alias.trim() === selected.alias}
              onClick={() => void saveAlias()}>保存别名</button>
            {canRemove && <button type="button" className="secondary develop-remove-input" disabled={editsBlocked || !selected}
              onClick={confirmRemoval}>移除设备</button>}
          </div>}
          {aliasNotice && <p role="status">{aliasNotice}</p>}
          {aliasFailure && <p role="alert" className="statistics-error">{aliasFailure}</p>}
          {loadError && <div className="error-banner" role="alert">读取受管输入失败：{loadError}{' '}
            <button className="secondary compact" type="button" disabled={measuring} onClick={onRetry}>重新读取</button>
          </div>}
        </>}
      {ready && <>
        <div className="table-wrap develop-device-table"><table aria-label="受管输入设备">
          <thead><tr><th>ID</th><th>别名</th><th>系统设备</th><th>输入通道</th><th>驱动</th><th>采样率</th><th>状态</th></tr></thead>
          <tbody>{inventory.map(input => {
            const descriptor = input.descriptor;
            const active = input.hardware_id === selectedId;
            return <tr key={input.hardware_id} aria-selected={active} className={active ? 'hardware-selected' : undefined}
              onClick={() => selectInput(input.hardware_id)}>
              <td className="nowrap"><input type="radio" name="develop-managed-input" aria-label={'选择 ' + input.alias}
                checked={active} disabled={!!busy || measuring} onClick={event => event.stopPropagation()}
                onChange={() => selectInput(input.hardware_id)} /> {input.hardware_id}</td>
              <td title={input.alias}>{input.alias}</td><td title={descriptor.device_name}>{descriptor.device_name}</td>
              <td>{descriptor.input_channels}</td><td>{descriptor.hostapi_name}</td>
              <td className="nowrap">{descriptor.sample_rate_hz} Hz</td>
              <td>{active ? bindingLabel(bindingStatus) : '—'}</td>
            </tr>;
          })}</tbody>
        </table>{!inventory.length && <div className="table-empty">暂无受管输入设备。</div>}</div>
        {selected && <details className="develop-native-binding"><summary>本机输入绑定</summary>
          <NativeInputBinding key={selected.hardware_id + ':' + selected.hardware_revision}
            asset={selected} blocked={blocked || busy === 'editing' || measuring} status={bindingStatus} setStatus={setBindingStatus} onBusyChange={notifyBindingBusy} />
        </details>}
      </>}
    </section>
    <aside className="develop-hardware-side">
      <section className="panel legacy-card">
        <h2>输入设备通道</h2>
        {selected ? <>
          <p>{selected.alias}</p>
          <ul className="develop-device-channels" aria-label="物理输入通道">
            {(selected.calibration?.channels ?? []).map(channel => <li key={channel.channel_index}>In{channel.channel_index + 1}</li>)}
          </ul>
          <p className="disabled-hint">到「配置」的「录音输入」选择各方案使用的通道。</p>
        </> : <p className="disabled-hint">选择一台输入设备后查看通道。</p>}
      </section>
      <section className="panel legacy-card">
        <h2>麦克风输入校准</h2>
        {canWrite && selected ? <ManagedCalibrationSettings key={selected.hardware_id} asset={selected} blocked={editsBlocked}
          channelIndex={channelIndex} onChannelChange={index => setSelectedChannel({ hardwareId: selected.hardware_id, index })}
          onBusyChange={notifyEditingBusy} onSaved={savedInput} /> : <p className="disabled-hint">选择一台受管输入设备后设置校准。</p>}
        {measuredCalibration && <>
          {selected && !measuredSelection && !measuring
            && <p className="disabled-hint">核对本机输入绑定后可开始录音校准。</p>}
          <RecordedCalibration controller={measuredCalibration} selection={measuredSelection} blocked={blocked || !!busy}
            deviceName={measuredName} />
        </>}
      </section>
      {plcSettings}
    </aside>
  </div>{removal && <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="remove-managed-input-title"
    onKeyDown={event => { if (event.key === 'Escape') closeRemoval(); }}>
    <header className="modal-heading"><h2 id="remove-managed-input-title">确认移除</h2></header>
    <div className="user-form"><p>移除「{removal.alias}」将同时移除该设备的全部通道校准值。</p>
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={!!busy} autoFocus onClick={closeRemoval}>取消</button>
        <button type="button" className="secondary develop-remove-input"
          disabled={!canRemove || !permitted || editsBlocked || selected?.hardware_id !== removal.hardware_id || selected.hardware_revision !== removal.hardware_revision}
          onClick={() => void removeInput()}>{busy ? '正在移除…' : '确认移除'}</button>
      </div>
    </div>
  </section></div>}</>;
}

function ManagedCalibrationSettings({ asset, blocked, onBusyChange, onSaved, channelIndex, onChannelChange }: {
  asset: ManagedInput;
  blocked: boolean;
  onBusyChange: (busy: boolean) => void;
  onSaved: (asset: ManagedInput) => void;
  channelIndex: number;
  onChannelChange: (index: number) => void;
}) {
  const [change, setChange] = useState<string | null>(null);
  const [notice, setNotice] = useState('');
  const [failure, setFailure] = useState('');
  const busy = useRef(false);
  const channels = asset.calibration?.channels ?? [];
  const channel = channels.find(channel => channel.channel_index === channelIndex);
  const correction = change ?? (channel?.correction_db?.toString() ?? '');

  async function save() {
    if (blocked || busy.current) return;
    const identity = { hardware_id: asset.hardware_id, expected_hardware_revision: asset.hardware_revision };
    busy.current = true;
    onBusyChange(true);
    setFailure('');
    setNotice('');
    try {
      const response = await invoke<{ managed_input: ManagedInput }>('devices.save_managed_calibration', {
        ...identity, expected_calibration_revision: asset.calibration_revision,
        channel_index: channelIndex, correction_db: Number(correction),
      });
      if (response.managed_input?.hardware_id !== asset.hardware_id) throw new Error('设备更新回执与选择不一致');
      onSaved(response.managed_input);
      setChange(null);
      setNotice('通道校准已保存，请核对本机绑定。');
    } catch (error) {
      setFailure(errorMessage(error));
    } finally {
      busy.current = false;
      onBusyChange(false);
    }
  }

  return <div className="develop-microphone-calibration">
    <div className="develop-hardware-form">
      <label><span id="develop-managed-calibration-channel">校准通道</span>
        <select aria-labelledby="develop-managed-calibration-channel" value={channelIndex} disabled={blocked || !channels.length}
        onChange={event => { onChannelChange(Number(event.target.value)); setChange(null); }}>
        {channels.map(channel => <option value={channel.channel_index} key={channel.channel_index}>
          {`In${channel.channel_index + 1} · ${channel.trusted ? '已校准' : '未校准'}`}
        </option>)}
      </select></label>
      <label>校准修正（dB）<input type="number" step="any" value={correction} disabled={blocked || !channel}
        onChange={event => setChange(event.target.value)} /></label>
      <button type="button" className="primary"
        disabled={blocked || !channel || !correction.trim() || !Number.isFinite(Number(correction))}
        onClick={() => void save()}>保存通道校准</button>
    </div>
    {notice && <p role="status">{notice}</p>}
    {failure && <p role="alert">{failure}</p>}
  </div>;
}

function NativeInputBinding({ asset, blocked, status, setStatus, onBusyChange }: {
  asset: ManagedInput;
  blocked: boolean;
  status: BindingStatus;
  setStatus: (status: BindingStatus) => void;
  onBusyChange: (busy: boolean) => void;
}) {
  const [refresh, setRefresh] = useState(0);
  const [scan, setScan] = useState<ScanResult | null>(null);
  const [scanError, setScanError] = useState('');
  const [selectedId, setSelectedId] = useState('');
  const [busy, setBusy] = useState<'scan' | 'bind' | null>(null);
  const [applyError, setApplyError] = useState('');
  const [notice, setNotice] = useState('');
  const operation = useRef(false);
  const mounted = useRef(true);
  const scope = useRef({ blocked, generation: 0 });
  if (scope.current.blocked !== blocked) scope.current = { blocked, generation: scope.current.generation + 1 };
  const host = savedHost(asset.descriptor.hostapi_name);
  const geometry = hasGeometry(asset.descriptor.sample_rate_hz, asset.descriptor.input_channels);
  const currentScan = scan?.generation === scope.current.generation ? scan : null;
  const selected = currentScan?.devices.find(device => device.id === selectedId);
  const snapshot = !status.pending && 'result' in status ? status.result : null;
  const binding = snapshot?.binding;
  const canScan = !blocked && !busy && host !== null && geometry;
  const canBind = canScan && !!selected && !!snapshot;

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      if (operation.current) {
        operation.current = false;
        onBusyChange(false);
      }
    };
  }, [onBusyChange]);

  useEffect(() => {
    let current = true;
    setStatus({ pending: true });
    void invoke<BindingState>('devices.native_binding', { hardware_id: asset.hardware_id })
      .then(value => { if (current) setStatus({ pending: false, result: readBinding(value, asset) }); })
      .catch(error => { if (current) setStatus({ pending: false, error: errorMessage(error) }); });
    return () => { current = false; };
  }, [asset, refresh, setStatus]);

  function runOperation(kind: 'scan' | 'bind') {
    operation.current = true;
    setBusy(kind);
    onBusyChange(true);
  }

  function endOperation() {
    operation.current = false;
    if (mounted.current) {
      setBusy(null);
      onBusyChange(false);
    }
  }

  async function enumerate() {
    if (operation.current || !canScan || !host) return;
    const generation = scope.current.generation;
    const current = () => mounted.current && scope.current.generation === generation;
    runOperation('scan');
    setScan(null);
    setSelectedId('');
    setScanError('');
    setApplyError('');
    setNotice('');
    try {
      const devices = await invoke<InputDevice[]>('devices.enumerate', { host });
      if (!current()) return;
      if (!Array.isArray(devices)) throw new Error('系统输入设备列表无效');
      setScan({ generation, devices: eligibleDevices(devices, asset, host) });
    } catch (error) {
      if (current()) setScanError(errorMessage(error));
    } finally {
      endOperation();
    }
  }

  async function apply() {
    if (operation.current || !canBind || !host || !selected || !snapshot) return;
    runOperation('bind');
    setApplyError('');
    setNotice('');
    try {
      const reply = await invoke<BindingState>('devices.bind_native_input', {
        hardware_id: asset.hardware_id,
        expected_hardware_revision: asset.hardware_revision,
        expected_binding_revision: snapshot.binding_revision,
        host,
        device_id: selected.id,
      });
      if (!mounted.current) return;
      const confirmed = readBinding(reply, asset);
      const revision = snapshot.binding_revision === null ? 1n : BigInt(snapshot.binding_revision) + 1n;
      if (confirmed.state !== 'bound' || confirmed.binding?.device_id !== selected.id
          || confirmed.binding_revision !== revision.toString()) {
        throw new Error('返回的绑定与所选设备或预期版本不一致');
      }
      setStatus({ pending: false, result: confirmed });
      setNotice('本机 CPAL 绑定已保存。');
    } catch (error) {
      if (mounted.current) {
        setApplyError(errorMessage(error));
        setStatus({ pending: true });
        setRefresh(value => value + 1);
      }
    } finally {
      if (mounted.current) {
        setScan(null);
        setSelectedId('');
      }
      endOperation();
    }
  }

  return <div className="legacy-formats" aria-label="当前输入的本机绑定">
    <strong>{asset.alias} · {bindingLabel(status)}</strong>
    {binding && <div className="binding-details">
      <strong>{binding.device_name} · {hostLabel(binding.host)}</strong>
      <span className="binding-id">设备 ID　{binding.device_id}</span>
      <span>{binding.sample_rate_hz} Hz · {binding.channel_count} 通道 · {binding.sample_formats.join('、')}</span>
    </div>}
    {snapshot?.state === 'stale' && <p className="hardware-warning">{snapshot.detail || '绑定已过期，请刷新受管设备后重新绑定。'}</p>}
    {!status.pending && 'error' in status && <div className="error-banner" role="alert">核对本机绑定失败：{status.error}</div>}
    {scanError && <div className="error-banner" role="alert">扫描本机输入失败：{scanError}</div>}
    {applyError && <div className="error-banner" role="alert">绑定结果未确认：{applyError}。请核对当前绑定，再重新扫描选择。</div>}
    {notice && <div className="success-banner" role="status">{notice}</div>}
    {!host && <p className="disabled-hint">该受管输入的驱动无法与 WASAPI 或 ASIO 对应。</p>}
    {host && !geometry && <p className="disabled-hint">该受管输入的采样率或通道数无法用于 CPAL 录音。</p>}
    {blocked && <p className="disabled-hint">当前录音或 PLC 控制占用资源，暂不能扫描或修改绑定。</p>}
    {host === 'Asio' && <p className="disabled-hint">ASIO 标识对应驱动，请核对驱动当前连接的物理设备。</p>}
    {host && geometry && <div className="legacy-hardware-discovery">
      <label>兼容的 CPAL 输入
        <select value={selected?.id ?? ''} disabled={blocked || !!busy || !currentScan?.devices.length}
          onChange={event => setSelectedId(event.target.value)}>
          <option value="">{busy === 'scan' ? '正在扫描…' : !currentScan ? '请先扫描 ' + hostLabel(host)
            : currentScan.devices.length ? '请选择本机输入设备' : '未发现兼容输入'}</option>
          {currentScan?.devices.map(device => <option key={device.id} value={device.id}>{device.name} · {device.id}</option>)}
        </select>
      </label>
      <button type="button" className="secondary" disabled={!canScan} onClick={() => void enumerate()}>
        {busy === 'scan' ? '扫描中…' : '扫描 ' + hostLabel(host)}
      </button>
    </div>}
    {selected && <p className="binding-id">所选设备 ID　{selected.id}</p>}
    <div className="record-actions legacy-hardware-actions">
      <button type="button" className="secondary" disabled={!!busy || status.pending} onClick={() => {
        setStatus({ pending: true });
        setRefresh(value => value + 1);
      }}>重新核对绑定</button>
      <button type="button" className="primary" disabled={!canBind} onClick={() => void apply()}>
        {busy === 'bind' ? '保存中…' : '应用本机绑定'}
      </button>
    </div>
  </div>;
}
