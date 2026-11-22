import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary, finite } from './analysisData';
import { invokeCurrentMeterConfig } from './backend';
import { isPlcId, isPlcRevision } from './plcSettingsData';

const registerTypes = ['input', 'holding'] as const;
const dataTypes = ['uint16', 'int16', 'uint32', 'int32', 'float32'] as const;
const orders = ['big', 'little'] as const;

const numberFields = [
  { key: 'port', label: '端口', min: 1, max: 65535 },
  { key: 'unit_id', label: '单元 ID', min: 0, max: 247 },
  { key: 'register_address', label: '寄存器地址', min: 0, max: 65535 },
  { key: 'register_count', label: '寄存器数量', min: 1, max: 4 },
  { key: 'scale', label: '比例系数' },
  { key: 'offset', label: '偏移量' },
  { key: 'poll_interval_ms', label: '轮询间隔（毫秒）', min: 20, max: 60000 },
  { key: 'timeout_ms', label: '超时（毫秒）', min: 50, max: 60000 },
] as const;

type NumericKey = typeof numberFields[number]['key'];
type Protocol = {
  enabled: boolean; source: 'modbus_tcp' | 'plc'; host: string;
  register_type: typeof registerTypes[number]; data_type: typeof dataTypes[number];
  byte_order: typeof orders[number]; word_order: typeof orders[number];
};
type Settings = Protocol & Record<NumericKey, number>;
type Draft = Protocol & Record<NumericKey, string>;
type Station = { plc_id: string; name: string; configured: boolean; issue: string | null };
type Snapshot = { revision: string; settings: Settings; plc: Station | null; warning: string | null };
type Operation = 'read' | 'save';
type Check = 'stale' | 'uncertain';

function oneOf<const Choices extends readonly string[]>(choices: Choices, value: unknown): value is Choices[number] {
  return typeof value === 'string' && choices.includes(value);
}

function readSnapshot(raw: unknown, configId: string): Snapshot | null {
  const value = dictionary(raw);
  const settings = dictionary(value?.settings);
  if (value?.config_id !== configId || !isPlcRevision(value.revision) || !settings
    || typeof settings.enabled !== 'boolean' || (settings.source !== 'modbus_tcp' && settings.source !== 'plc')
    || typeof settings.host !== 'string' || !oneOf(registerTypes, settings.register_type) || !oneOf(dataTypes, settings.data_type)
    || !oneOf(orders, settings.byte_order) || !oneOf(orders, settings.word_order)
    || numberFields.some(({ key }) => !finite(settings[key]))) return null;
  const station = dictionary(value.plc);
  if (value.plc !== null && (!station || !isPlcId(station.plc_id) || typeof station.name !== 'string'
    || typeof station.configured !== 'boolean' || !(station.issue === null || typeof station.issue === 'string'))) return null;
  return { revision: value.revision, settings: settings as Settings, plc: station as Station | null,
    warning: typeof value.warning === 'string' ? value.warning : null };
}

function draftFrom(settings: Settings): Draft {
  const { enabled, source, host, register_type, data_type, byte_order, word_order } = settings;
  return { enabled, source, host, register_type, data_type, byte_order, word_order,
    port: String(settings.port), unit_id: String(settings.unit_id), register_address: String(settings.register_address),
    register_count: String(settings.register_count), scale: String(settings.scale), offset: String(settings.offset),
    poll_interval_ms: String(settings.poll_interval_ms), timeout_ms: String(settings.timeout_ms) };
}

function prepareSettings(draft: Draft, station: Station | null): { settings: Settings; error?: undefined } | { settings?: undefined; error: string } {
  const host = draft.host.trim();
  const numeric = {} as Record<NumericKey, number>;
  for (const field of numberFields) {
    const value = Number(draft[field.key]);
    if (!draft[field.key].trim() || !Number.isFinite(value)
      || ('min' in field && (!Number.isInteger(value) || value < field.min || value > field.max))) {
      return { error: `${field.label}不在允许的数值范围内。` };
    }
    numeric[field.key] = value;
  }
  if (draft.enabled && draft.source === 'plc' && !station?.configured) return { error: station?.issue || '请先绑定 PLC 并设置电流地址。' };
  if (draft.enabled && draft.source === 'modbus_tcp') {
    if (!host) return { error: '请输入电流表的 IP 地址。' };
    if (numeric.register_address + numeric.register_count > 65536) return { error: '寄存器范围超出地址上限。' };
    if (numeric.register_count < 2 && draft.data_type.endsWith('32')) return { error: '32 位数据至少需要两个寄存器。' };
  }
  return { settings: { ...draft, ...numeric, host } };
}

export function CurrentMeterDialog({ configId, canEdit, onClose, onSaved }: {
  configId: string; canEdit: boolean;
  onClose: (checkResult: boolean) => void; onSaved: (changed: boolean) => void;
}) {
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [error, setError] = useState('');
  const [check, setCheck] = useState<Check | null>(null);
  const [verified, setVerified] = useState(false);
  const lifetime = useRef(0);
  const pending = useRef<Operation | null>(null);

  const run = useCallback(async (kind: Operation, work: (active: () => boolean) => Promise<void>) => {
    if (pending.current) return;
    const started = lifetime.current;
    const active = () => started === lifetime.current;
    pending.current = kind;
    setOperation(kind);
    setError('');
    try { await work(active); }
    finally { if (active()) { pending.current = null; setOperation(null); } }
  }, []);

  const read = useCallback((reason?: Check) => {
    if (!canEdit) return;
    return run('read', async active => {
      const reply = await invokeCurrentMeterConfig('config.current_meter_status', { config_id: configId });
      if (!active()) return;
      const current = reply.ok ? readSnapshot(reply.value, configId) : null;
      if (!current) { setError(reply.ok ? '后端返回的电流表设置与当前配置不符。' : reply.error.message); return; }
      setSnapshot(current);
      setDraft(draftFrom(current.settings));
      setCheck(reason === 'uncertain' ? reason : null);
      setVerified(reason === 'uncertain');
    });
  }, [canEdit, configId, run]);

  useEffect(() => () => { lifetime.current += 1; pending.current = null; }, []);
  useEffect(() => {
    if (canEdit && snapshot === null && check === null) void read();
  }, [canEdit, snapshot, check, read]);

  const prepared = draft && prepareSettings(draft, snapshot?.plc ?? null);
  const editable = canEdit && operation === null && check === null;
  const canSave = editable && snapshot !== null && !!prepared?.settings;

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canSave || !snapshot || !prepared?.settings) return;
    const { settings } = prepared;
    void run('save', async active => {
      const reply = await invokeCurrentMeterConfig('config.update_current_meter', { config_id: configId, revision: snapshot.revision, settings });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG' || reply.error.code === 'STALE_CURRENT_METER') setCheck('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setCheck('uncertain');
        return;
      }
      const result = dictionary(reply.value);
      if (result?.config_id !== configId || !isPlcRevision(result.revision) || typeof result.changed !== 'boolean') {
        setError('后端未确认电流表设置的保存结果。'); setCheck('uncertain'); return;
      }
      onSaved(result.changed);
    });
  }

  function close() {
    if (pending.current !== 'save') onClose(check === 'uncertain' && !verified);
  }

  const input = (field: typeof numberFields[number]) => <label key={field.key}>{field.label}
    <input type="number" min={'min' in field ? field.min : undefined} max={'max' in field ? field.max : undefined}
      step={'min' in field ? 1 : 'any'} disabled={!editable} value={draft?.[field.key] ?? ''}
      onChange={event => { const value = event.target.value; setDraft(previous => previous && { ...previous, [field.key]: value }); }} />
  </label>;
  const selects = [
    { key: 'register_type', label: '寄存器类型', options: [['input', '输入寄存器'], ['holding', '保持寄存器']] },
    { key: 'data_type', label: '数据类型', options: dataTypes.map(value => [value, value]) },
    { key: 'byte_order', label: '字节顺序', options: [['big', '大端'], ['little', '小端']] },
    { key: 'word_order', label: '字顺序', options: [['big', '大端'], ['little', '小端']] },
  ] as const;

  return <div className="modal-backdrop"><section className="user-modal config-input-modal" role="dialog" aria-modal="true" aria-labelledby="current-meter-title">
    <header className="modal-heading"><h2 id="current-meter-title">电流表</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {operation === 'read' && <p role="status">正在读取电流表设置…</p>}
      {error && <p className="error-banner" role="alert">{error}</p>}
      {!canEdit && <p className="hardware-warning">请停止 PLC 监听并确认录音空闲后再读取或编辑。</p>}
      {check === 'stale' && <p className="hardware-warning">电流表设置已变化，请重新读取。</p>}
      {check === 'uncertain' && <p className="hardware-warning">{verified ? '以下为当前已保存的电流表设置。' : '保存结果待核对，请先读取已保存的设置。'}</p>}
      {snapshot?.warning && <p className="hardware-warning" role="status">{snapshot.warning}</p>}
      {draft && <>
        <label className="checkbox-label"><input type="checkbox" checked={draft.enabled} disabled={!editable}
          onChange={event => setDraft({ ...draft, enabled: event.target.checked })} />启用电流表</label>
        <label>电流来源<select value={draft.source} disabled={!editable}
          onChange={event => setDraft({ ...draft, source: event.target.value === 'plc' ? 'plc' : 'modbus_tcp' })}>
          <option value="modbus_tcp">Modbus TCP</option><option value="plc">PLC</option>
        </select></label>
        {draft.source === 'plc' ? <div className="config-input-device">
          {snapshot?.plc ? <p>PLC {snapshot.plc.name || snapshot.plc.plc_id} · {snapshot.plc.configured ? '已配置电流地址' : '电流地址待配置'}</p>
            : <p>当前配置未绑定 PLC。</p>}
          {snapshot?.plc?.issue && <p className="hardware-warning">{snapshot.plc.issue}</p>}
          <p>在硬件页的 PLC 设置中维护电流地址。</p>
        </div> : <div className="config-input-grid">
          <label>IP 地址<input value={draft.host} disabled={!editable} onChange={event => setDraft({ ...draft, host: event.target.value })} /></label>
          {numberFields.map(input)}
          {selects.map(({ key, label, options }) => <label key={key}>{label}
            <select value={draft[key]} disabled={!editable} onChange={event => setDraft({ ...draft, [key]: event.target.value })}>
              {options.map(([value, text]) => <option key={value} value={value}>{text}</option>)}
            </select></label>)}
        </div>}
        {editable && prepared?.error && <p className="hardware-warning">{prepared.error}</p>}
      </>}
      <div className="modal-actions">
        <button className="secondary" type="button" disabled={operation === 'save'} onClick={close}>{verified ? '完成' : '取消'}</button>
        {(!snapshot || check) && !verified && <button type="button" className="secondary" disabled={!canEdit || operation !== null}
          onClick={() => void read(check ?? undefined)}>{check === 'uncertain' ? '核对电流表设置' : '重新读取电流表设置'}</button>}
        <button type="submit" className="primary" disabled={!canSave}>{operation === 'save' ? '正在保存…' : '保存'}</button>
      </div>
    </form>
  </section></div>;
}
