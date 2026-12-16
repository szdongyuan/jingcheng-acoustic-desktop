import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeConfigInput } from './backend';
import { maxSelectedChannels } from './dashboardLayout';
import './DevelopConfigPage.css';

type InputFields = {
  hardware_id: string | null;
  selected_channels: number[];
  vibration_channel_indices: number[];
  vibration_view_channel_index: number | null;
  monitor_channel_index: number | null;
  monitor_gain_db: number;
  capture_highpass_20hz_enabled: boolean;
  capture_highpass_cutoff_hz: number;
};

export type InputChannel = { index: number; calibration_valid: boolean; workbench_label?: string };
type InputDevice = {
  hardware_id: string;
  alias: string;
  name: string;
  hostapi: string;
  sample_rate: number;
  bound: boolean;
  channels: InputChannel[];
  incompatible_golden: number;
  hardware_revision?: string;
  incompatible_golden_channels?: number[];
};
export type InputStatus = { revision: string; current: InputFields; devices: InputDevice[]; warnings: string[] };
export type InputDraft = Omit<InputFields, 'monitor_gain_db' | 'capture_highpass_cutoff_hz'> & {
  monitor_gain_db: string;
  capture_highpass_cutoff_hz: string;
  clear_incompatible_golden: boolean;
};
type Operation = 'read' | 'save';
export type InputUpdate = { changed: boolean; warnings: string[] };

function isId(value: unknown): value is string {
  return typeof value === 'string' && /^[1-9]\d{0,18}$/.test(value) && BigInt(value) <= 9_223_372_036_854_775_807n;
}

function indexValue(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

function textList(value: unknown): value is string[] {
  return Array.isArray(value) && value.every(item => typeof item === 'string');
}

function readDevice(value: unknown, develop: boolean): InputDevice | null {
  const device = dictionary(value);
  if (!device || !isId(device.hardware_id) || typeof device.alias !== 'string' || typeof device.name !== 'string'
    || typeof device.hostapi !== 'string' || !indexValue(device.sample_rate) || device.sample_rate === 0
    || !indexValue(device.channel_count) || device.channel_count === 0 || !Array.isArray(device.channels)
    || typeof device.bound !== 'boolean' || !indexValue(device.incompatible_golden)) return null;
  let developFields: Pick<InputDevice, 'hardware_revision' | 'incompatible_golden_channels'> | undefined;
  if (develop) {
    const { hardware_revision, incompatible_golden_channels } = device;
    if (!isId(hardware_revision) || !Array.isArray(incompatible_golden_channels)
      || !incompatible_golden_channels.every(indexValue)
      || new Set(incompatible_golden_channels).size !== incompatible_golden_channels.length) return null;
    developFields = { hardware_revision, incompatible_golden_channels };
  }
  const channels: InputChannel[] = [];
  for (const value of device.channels) {
    const channel = dictionary(value);
    if (!channel || !indexValue(channel.index) || channel.index >= device.channel_count
      || typeof channel.calibration_valid !== 'boolean'
      || (channel.workbench_label !== undefined && typeof channel.workbench_label !== 'string')) return null;
    const { index, calibration_valid, workbench_label } = channel;
    channels.push({ index, calibration_valid, workbench_label });
  }
  if (new Set(channels.map(channel => channel.index)).size !== device.channel_count || channels.length !== device.channel_count) return null;
  const { hardware_id, alias, name, hostapi, sample_rate, bound, incompatible_golden } = device;
  return { hardware_id, alias, name, hostapi, sample_rate, bound, channels, incompatible_golden, ...developFields };
}

export function readInputStatus(value: unknown, configId: string, develop: boolean): InputStatus | null {
  const data = dictionary(value);
  const current = dictionary(data?.current);
  if (!data || data.config_id !== configId || typeof data.revision !== 'string' || !data.revision
    || !current || (current.hardware_id !== null && !isId(current.hardware_id))
    || !Array.isArray(current.selected_channels) || !current.selected_channels.every(indexValue)
    || new Set(current.selected_channels).size !== current.selected_channels.length
    || (current.vibration_view_channel_index !== null && !indexValue(current.vibration_view_channel_index))
    || (current.monitor_channel_index !== null && !indexValue(current.monitor_channel_index))
    || typeof current.monitor_gain_db !== 'number' || !Number.isFinite(current.monitor_gain_db)
    || !Array.isArray(data.devices) || !textList(data.warnings)) return null;
  const capture_highpass_20hz_enabled = Object.hasOwn(current, 'capture_highpass_20hz_enabled')
    ? current.capture_highpass_20hz_enabled : true;
  if (typeof capture_highpass_20hz_enabled !== 'boolean') return null;
  const capture_highpass_cutoff_hz = Object.hasOwn(current, 'capture_highpass_cutoff_hz')
    ? current.capture_highpass_cutoff_hz : 20;
  if (typeof capture_highpass_cutoff_hz !== 'number' || !Number.isFinite(capture_highpass_cutoff_hz)
    || capture_highpass_cutoff_hz < 5 || capture_highpass_cutoff_hz > 2000) return null;
  const devices: InputDevice[] = [];
  for (const value of data.devices) {
    const device = readDevice(value, develop);
    if (!device || devices.some(item => item.hardware_id === device.hardware_id)) return null;
    devices.push(device);
  }
  const { hardware_id, selected_channels, vibration_view_channel_index, monitor_channel_index, monitor_gain_db } = current;
  const vibration = Object.hasOwn(current, 'vibration_channel_indices') ? current.vibration_channel_indices
    : vibration_view_channel_index === null ? [] : [vibration_view_channel_index];
  if (!Array.isArray(vibration) || !vibration.every(indexValue) || new Set(vibration).size !== vibration.length
    || vibration.some(index => !selected_channels.includes(index))
    || (vibration.length ? vibration_view_channel_index === null || !vibration.includes(vibration_view_channel_index) : vibration_view_channel_index !== null)) return null;
  return {
    revision: data.revision, devices, warnings: data.warnings,
    current: { hardware_id, selected_channels, vibration_channel_indices: selected_channels.filter(index => vibration.includes(index)),
      vibration_view_channel_index, monitor_channel_index, monitor_gain_db,
      capture_highpass_20hz_enabled, capture_highpass_cutoff_hz },
  };
}

export function inputDraftFrom(fields: InputFields, develop: boolean): InputDraft {
  return {
    ...fields,
    selected_channels: develop || fields.hardware_id !== null ? fields.selected_channels : [],
    monitor_gain_db: String(fields.monitor_gain_db),
    capture_highpass_cutoff_hz: String(fields.capture_highpass_cutoff_hz),
    clear_incompatible_golden: false,
  };
}

const channelLabel = (index: number) => `CH${index + 1}`;

function selectedIndex(value: string): number | null {
  return value === '' ? null : Number(value);
}

function inputSelection(snapshot: InputStatus, draft: InputDraft, develop: boolean) {
  const device = snapshot.devices.find(item => item.hardware_id === draft.hardware_id);
  const channels = draft.selected_channels;
  const hasChannel = (index: number | null | undefined) => device?.channels.some(channel => channel.index === index) === true;
  const incompatible = develop ? device?.incompatible_golden_channels?.filter(channel => channels.includes(channel)).length ?? 0
    : device?.incompatible_golden ?? 0;
  const oversized = channels.length > maxSelectedChannels;
  const orphaned = develop && draft.hardware_id === null
    && (channels.length > 0 || draft.monitor_channel_index !== null || draft.vibration_view_channel_index !== null);
  return { device, channels, hasChannel, incompatible, oversized, orphaned };
}

export function prepareConfigInputEdit(snapshot: InputStatus, draft: InputDraft, develop: boolean) {
  const gain = draft.monitor_gain_db.trim() ? Number(draft.monitor_gain_db) : NaN;
  if (!Number.isFinite(gain) || gain < -60 || gain > 35) return null;

  const { current } = snapshot;
  const rawCutoff = draft.capture_highpass_cutoff_hz.trim() ? Number(draft.capture_highpass_cutoff_hz) : NaN;
  const validCutoff = Number.isFinite(rawCutoff) && rawCutoff >= 5 && rawCutoff <= 2000;
  if (draft.capture_highpass_20hz_enabled && !validCutoff) return null;
  const cutoff = validCutoff ? rawCutoff : current.capture_highpass_cutoff_hz;
  const highpassChanged = draft.capture_highpass_20hz_enabled !== current.capture_highpass_20hz_enabled
    || cutoff !== current.capture_highpass_cutoff_hz;
  const { device, channels, hasChannel, incompatible, orphaned, oversized } = inputSelection(snapshot, draft, develop);
  const vibration = draft.vibration_channel_indices;
  const primary = draft.vibration_view_channel_index;
  const validRoles = vibration.length < channels.length && new Set(vibration).size === vibration.length
    && vibration.every(index => channels.includes(index)) && (vibration.length ? primary !== null && vibration.includes(primary) : primary === null);
  // An unchanged oversized or out-of-catalog selection can still get filter-only edits.
  const highpassOnly = (oversized || validRoles) && !draft.clear_incompatible_golden
    && highpassChanged
    && draft.hardware_id === current.hardware_id
    && primary === current.vibration_view_channel_index && vibration.length === current.vibration_channel_indices.length
    && vibration.every(index => current.vibration_channel_indices.includes(index))
    && draft.monitor_channel_index === current.monitor_channel_index
    && gain === current.monitor_gain_db
    && draft.selected_channels.length === current.selected_channels.length
    && draft.selected_channels.every((channel, index) => channel === current.selected_channels[index]);

  if (develop && draft.hardware_id !== null && !device?.hardware_revision) return null;
  if (!highpassOnly) {
    const validChannels = !!device && !oversized && new Set(channels).size === channels.length && channels.every(hasChannel);
    if (orphaned || (draft.hardware_id !== null && (!validChannels || !validRoles
      || (draft.monitor_channel_index !== null && !hasChannel(draft.monitor_channel_index))))
      || (incompatible > 0 && !draft.clear_incompatible_golden)) return null;
  }
  const keepSelection = highpassOnly || !!device;
  return { revision: snapshot.revision, input: {
    hardware_id: draft.hardware_id,
    selected_channels: keepSelection ? channels : [],
    vibration_channel_indices: keepSelection ? channels.filter(index => vibration.includes(index)) : [],
    vibration_view_channel_index: keepSelection ? primary : null,
    monitor_channel_index: keepSelection ? draft.monitor_channel_index : null,
    monitor_gain_db: gain,
    capture_highpass_20hz_enabled: draft.capture_highpass_20hz_enabled,
    capture_highpass_cutoff_hz: cutoff,
    clear_incompatible_golden: incompatible > 0 && draft.clear_incompatible_golden,
    ...(develop ? { expected_hardware_revision: device?.hardware_revision ?? null } : {}),
  } };
}

export function ConfigInputFields({ snapshot, draft, develop, editing, onDraft, inline = false }: {
  snapshot: InputStatus;
  draft: InputDraft;
  develop: boolean;
  editing: boolean;
  onDraft: (draft: InputDraft) => void;
  inline?: boolean;
}) {
  const { device, channels, hasChannel, incompatible, oversized, orphaned } = inputSelection(snapshot, draft, develop);
  const [blockedRole, setBlockedRole] = useState<{ draft: InputDraft; channel: number } | null>(null);
  const missingDevice = draft.hardware_id !== null && !device;
  const vibration = draft.vibration_channel_indices;
  const acousticCount = channels.length - vibration.length;
  const uncalibrated = device?.channels.filter(channel => channels.includes(channel.index) && !channel.calibration_valid) ?? [];

  function chooseDevice(value: string) {
    onDraft({ ...draft, hardware_id: value || null, selected_channels: [], vibration_channel_indices: [], vibration_view_channel_index: null,
      monitor_channel_index: null, clear_incompatible_golden: false });
  }

  function changeChannels(selected_channels: number[], roles = vibration) {
    const vibration_channel_indices = selected_channels.filter(index => roles.includes(index));
    // Removing the only acoustic lane promotes the first remaining slot, as in the channel editor mockup.
    if (vibration_channel_indices.length === selected_channels.length) vibration_channel_indices.shift();
    const primary = draft.vibration_view_channel_index;
    onDraft({ ...draft, selected_channels, vibration_channel_indices,
      vibration_view_channel_index: primary !== null && vibration_channel_indices.includes(primary) ? primary : vibration_channel_indices[0] ?? null,
      clear_incompatible_golden: develop ? false : draft.clear_incompatible_golden });
  }

  function changeRole(index: number, nextVibration: boolean) {
    setBlockedRole(null);
    if (nextVibration === vibration.includes(index)) return;
    if (nextVibration && acousticCount <= 1) { setBlockedRole({ draft, channel: index }); return; }
    changeChannels(channels, nextVibration ? [...vibration, index] : vibration.filter(role => role !== index));
  }

  function moveChannel(slot: number, delta: number) {
    const ordered = [...channels];
    [ordered[slot], ordered[slot + delta]] = [ordered[slot + delta], ordered[slot]];
    changeChannels(ordered);
  }

  function optionLabel(index: number) {
    const info = device?.channels.find(channel => channel.index === index);
    return channelLabel(index) + (info?.workbench_label ? `（硬件表：${info.workbench_label}）` : '')
      + (info?.calibration_valid === false ? '（待校准）' : '') + (!info ? '（当前硬件无此通道）' : '');
  }

  return <>
    {snapshot.warnings.length > 0 && <ul className="config-input-warnings">{snapshot.warnings.map((warning, index) => <li key={index}>{warning}</li>)}</ul>}
    <label><span id="config-input-managed-device">受管输入硬件</span>
      <select aria-labelledby="config-input-managed-device" value={draft.hardware_id ?? ''} disabled={!editing} onChange={event => chooseDevice(event.target.value)}>
        <option value="">未绑定输入硬件</option>
        {missingDevice && <option value={draft.hardware_id ?? ''} disabled>原硬件（此机无可用配置）</option>}
        {snapshot.devices.map(item => <option value={item.hardware_id} key={item.hardware_id}>{item.alias || item.name} · {item.hostapi} · {item.sample_rate} Hz</option>)}
      </select>
    </label>
    {!device && !draft.hardware_id && <p className="hardware-warning">开始录音前请选择受管输入硬件和录音通道。</p>}
    {orphaned && <>
      <p className="hardware-warning">未绑定输入硬件的配置仍保存有通道选择，请选择硬件或明确清理这些设置。</p>
      <button type="button" className="secondary" disabled={!editing} onClick={() => chooseDevice('')}>清理遗留通道设置</button>
    </>}
    {oversized && <p className="hardware-warning">原配置含多于六路录音通道。仅修改高通滤波可保留原通道；修改通道前请重新选择。</p>}
    {device && <>
      {!inline && <dl className="golden-meta"><dt>设备</dt><dd>{device.name}</dd><dt>本机绑定</dt><dd>{device.bound ? '已绑定' : '未绑定'}</dd></dl>}
      {!device.bound && <p className="hardware-warning">请在硬件管理中完成本机绑定后开始录音。</p>}
      <fieldset className="develop-config-channel-choices" disabled={!editing}>
        <legend>通道选择（已选 {channels.length} / {maxSelectedChannels} 路，勾选物理通道）</legend>
        <div className="config-input-channel-grid">{device.channels.map(channel => {
          const { index, calibration_valid, workbench_label } = channel;
          const selected = channels.includes(index);
          return <label key={index} className="config-input-channel-choice">
            <input type="checkbox" aria-label={channelLabel(index)} checked={selected} disabled={!editing || (!selected && channels.length >= maxSelectedChannels)}
              onChange={event => changeChannels(event.target.checked ? [...channels, index] : channels.filter(ch => ch !== index))} />
            <span><strong>{channelLabel(index)}</strong>{!calibration_valid && <span className="channel-calibration-pill">待校准</span>}
              {workbench_label && <small>硬件表：{workbench_label}</small>}</span>
          </label>;
        })}</div>
      </fieldset>
    </>}
    {channels.length ? <div className="config-input-order">
      <strong>已选通道顺序与类型（声学 {acousticCount} 路 · 振动 {vibration.length} 路）</strong>
      <small>同步录音；顺序决定 WAV 声道序号、布局选中通道和默认监听通道。</small>
      {channels.map((index, slot) => {
        const name = channelLabel(index);
        const info = device?.channels.find(channel => channel.index === index);
        const isVibration = vibration.includes(index);
        return <div key={index} className="config-input-order-row">
          <span className="channel-slot-badge">通道 {slot + 1}</span>
          <span className="config-input-order-name"><strong>{name}</strong>{info?.workbench_label && <small>（{info.workbench_label}）</small>}
            {info?.calibration_valid === false && <span className="channel-calibration-pill">待校准</span>}
            {index === draft.vibration_view_channel_index && <span className="plc-tag">PLC 回传 / 主振动</span>}</span>
          <div className="channel-role-segment" role="group" aria-label={`${name} 通道类型`}>
            <button type="button" aria-label={`${name} 声学`} aria-pressed={!isVibration} disabled={!editing} onClick={() => changeRole(index, false)}>声学</button>
            <button type="button" aria-label={`${name} 振动`} aria-pressed={isVibration} disabled={!editing} onClick={() => changeRole(index, true)}>振动</button>
          </div>
          <div className="config-input-order-controls">
            <button type="button" className="secondary compact" aria-label={`${name} 上移`} disabled={!editing || slot === 0} onClick={() => moveChannel(slot, -1)}>↑</button>
            <button type="button" className="secondary compact" aria-label={`${name} 下移`} disabled={!editing || slot === channels.length - 1} onClick={() => moveChannel(slot, 1)}>↓</button>
            <button type="button" className="secondary compact" aria-label={`${name} 移除`} disabled={!editing} onClick={() => changeChannels(channels.filter(ch => ch !== index))}>×</button>
          </div>
        </div>;
      })}
    </div> : <p className="develop-config-input-empty">尚未勾选任何通道。请勾选 1～6 路物理通道后调整顺序与类型。</p>}
    {blockedRole?.draft === draft && <p className="error-banner" role="alert">至少保留 1 路声学通道：{channelLabel(blockedRole.channel)} 是当前唯一声学通道。</p>}
    {channels.length > 0 && acousticCount === 0 && <p className="hardware-warning">至少保留 1 路声学通道后才能保存。</p>}
    {device && channels.some(index => !hasChannel(index)) && <p className="hardware-warning">已保存的录音顺序包含当前硬件没有的通道。</p>}
    {uncalibrated.length > 0 && <p className="hardware-warning">所选物理通道 {uncalibrated.map(item => channelLabel(item.index)).join('、')} 尚未完成可信校准，请在硬件管理中校准或改选通道。</p>}
    <div className="config-input-grid">
      <label>PLC 回传 / 主振动通道<select value={draft.vibration_view_channel_index ?? ''} disabled={!editing || vibration.length === 0}
        onChange={event => onDraft({ ...draft, vibration_view_channel_index: selectedIndex(event.target.value) })}>
        {vibration.length === 0 && <option value="">未标记振动通道</option>}
        {vibration.map(index => <option key={index} value={index}>{optionLabel(index)}{vibration.length === 1 && '（唯一振动通道自动默认）'}</option>)}
      </select></label>
      <label>监听通道<select value={draft.monitor_channel_index ?? ''} disabled={!editing || !device}
        onChange={event => onDraft({ ...draft, monitor_channel_index: selectedIndex(event.target.value) })}>
        <option value="">跟随第 1 路录音通道{channels.length > 0 && `（${channelLabel(channels[0])}）`}</option>
        {draft.monitor_channel_index !== null && !hasChannel(draft.monitor_channel_index) &&
          <option value={draft.monitor_channel_index} disabled>{optionLabel(draft.monitor_channel_index)}</option>}
        {device?.channels.map(({ index }) => <option key={index} value={index}>{optionLabel(index)}</option>)}
      </select></label>
    </div>
    <label>监听增益（dB）<input type="number" required={!inline} min={-60} max={35} step="any" value={draft.monitor_gain_db} disabled={!editing}
      onChange={event => onDraft({ ...draft, monitor_gain_db: event.target.value })} /></label>
    <div className="config-input-grid">
      <label className="checkbox-label"><input type="checkbox" checked={draft.capture_highpass_20hz_enabled} disabled={!editing}
        onChange={event => onDraft({ ...draft, capture_highpass_20hz_enabled: event.target.checked })} />启用音频通道高通滤波</label>
      <label>高通截止频率（Hz）<input type="number" required={!inline && draft.capture_highpass_20hz_enabled} min={5} max={2000} step="any"
        value={draft.capture_highpass_cutoff_hz} disabled={!editing || !draft.capture_highpass_20hz_enabled}
        onChange={event => onDraft({ ...draft, capture_highpass_cutoff_hz: event.target.value })} /></label>
    </div>
    <p className="disabled-hint">仅作用于声学通道，所有振动通道均自动豁免。</p>
    {incompatible > 0 && <>
      <p className="hardware-warning">有 {incompatible} 个黄金样本绑定与所选输入不兼容。清除绑定后，依赖黄金样本的判定项将保持待判定，直到重新绑定匹配的样本。</p>
      <label className="checkbox-label"><input type="checkbox" checked={draft.clear_incompatible_golden} disabled={!editing}
        onChange={event => onDraft({ ...draft, clear_incompatible_golden: event.target.checked })} />清除不兼容的黄金样本绑定</label>
    </>}
  </>;
}

export function ConfigInputDialog({ configId, canEdit, develop = false, onClose, onSaved }: {
  configId: string;
  canEdit: boolean;
  develop?: boolean;
  onClose: (checkResult: boolean) => void;
  onSaved: (result: InputUpdate) => void;
}) {
  const [snapshot, setSnapshot] = useState<InputStatus | null>(null);
  const [draft, setDraft] = useState<InputDraft | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [error, setError] = useState('');
  const [needsRead, setNeedsRead] = useState<'stale' | 'uncertain' | null>(null);
  const [checked, setChecked] = useState(false);
  const inFlight = useRef<Operation | null>(null);
  const lifetime = useRef(0);

  const run = useCallback(async (kind: Operation, action: (active: () => boolean) => Promise<void>) => {
    if (inFlight.current) return;
    const attempt = lifetime.current;
    const active = () => attempt === lifetime.current;
    inFlight.current = kind;
    setOperation(kind);
    setError('');
    try { await action(active); }
    finally {
      if (active()) { inFlight.current = null; setOperation(null); }
    }
  }, []);

  const read = useCallback((reason?: 'stale' | 'uncertain') => run('read', async active => {
    const reply = await invokeConfigInput('config.input_status', { config_id: configId });
    if (!active()) return;
    if (!reply.ok) { setError(reply.error.message); return; }
    const next = readInputStatus(reply.value, configId, develop);
    if (!next) { setError('后端未返回此配置的录音输入。'); return; }
    setSnapshot(next);
    setDraft(inputDraftFrom(next.current, develop));
    setNeedsRead(reason === 'uncertain' ? reason : null);
    setChecked(reason === 'uncertain');
  }), [configId, develop, run]);

  useEffect(() => {
    void read();
    return () => { lifetime.current += 1; inFlight.current = null; };
  }, [read]);

  const editing = canEdit && !operation && !needsRead;
  const change = snapshot && draft ? prepareConfigInputEdit(snapshot, draft, develop) : null;
  const canSave = editing && change !== null;

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canSave || !change) return;
    void run('save', async active => {
      const reply = await invokeConfigInput('config.update_input', { config_id: configId, ...change });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG' || (develop && reply.error.code === 'GOLDEN_REBIND_REQUIRED')) setNeedsRead('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setNeedsRead('uncertain');
        return;
      }
      const result = dictionary(reply.value);
      if (result?.config_id !== configId || typeof result.changed !== 'boolean' || !textList(result.warnings)) {
        setError('后端未确认录音输入的保存结果。');
        setNeedsRead('uncertain');
        return;
      }
      onSaved({ changed: result.changed, warnings: result.warnings });
    });
  }

  function close() {
    if (inFlight.current !== 'save') onClose(needsRead === 'uncertain');
  }

  return <div className="modal-backdrop"><section className="user-modal config-input-modal" role="dialog" aria-modal="true" aria-labelledby="config-input-title">
    <header className="modal-heading"><h2 id="config-input-title">录音输入</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {operation === 'read' && <p role="status">正在读取录音输入…</p>}
      {!canEdit && <p className="hardware-warning" role="status">录音状态或权限已变化，暂时无法保存。</p>}
      {needsRead === 'stale' && <p className="hardware-warning" role="status">配置或硬件已变化。重新读取后请核对并重新选择。</p>}
      {needsRead === 'uncertain' && <p className="hardware-warning" role="status">保存结果未确认，请核对已保存的录音输入。</p>}
      {checked && <p role="status">以下为当前已保存的录音输入。</p>}
      {(!snapshot || needsRead) && operation !== 'read' && (!checked || needsRead !== 'uncertain') &&
        <button className="secondary" type="button" disabled={!canEdit || operation !== null} onClick={() => void read(needsRead ?? undefined)}>
          {needsRead === 'uncertain' ? '核对已保存设置' : '重新读取录音输入'}
        </button>}
      {snapshot && draft && <ConfigInputFields snapshot={snapshot} draft={draft} develop={develop} editing={editing} onDraft={setDraft} />}
      <div className="modal-actions">
        <button className="secondary" type="button" disabled={operation === 'save'} onClick={close}>{needsRead === 'uncertain' ? '关闭并刷新' : '取消'}</button>
        <button className="primary" type="submit" disabled={!canSave}>{operation === 'save' ? '正在保存…' : '保存'}</button>
      </div>
    </form>
  </section></div>;
}
