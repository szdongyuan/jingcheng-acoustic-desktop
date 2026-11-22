import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeConfigOutput } from './backend';

type Host = 'Wasapi' | 'Asio';
type BindingState = 'bound' | 'legacy' | 'rebind_required';
type Binding = {
  device_name: string; hostapi: string | null; sample_rate: number | null; device_id: string | null; state: BindingState;
};
type Snapshot = { revision: string; output: Binding | null; changed?: boolean };
type Output = { host: Host; device_id: string; sample_rate: number };
type Draft = { mode: 'default' | 'device'; host: Host; device: string; rate: string };
type RateRange = { min: number; max: number };
type OutputDevice = { id: string; name: string; rates: RateRange[] };
type Catalog = { host: Host; devices: OutputDevice[] };
type Operation = 'read' | 'enumerate' | 'save';
type Recheck = 'stale' | 'uncertain';

function hostKind(hostapi: string | null | undefined): Host | null {
  switch (hostapi?.trim().toLowerCase()) {
    case 'wasapi': case 'windows wasapi': return 'Wasapi';
    case 'asio': return 'Asio';
    default: return null;
  }
}

function sampleRate(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value > 0 && value <= 0xffff_ffff;
}

function readStatus(raw: unknown, configId: string): Snapshot | null {
  const value = dictionary(raw);
  if (!value || value.config_id !== configId || typeof value.revision !== 'string' || !value.revision
    || (value.changed !== undefined && typeof value.changed !== 'boolean')) return null;
  const { revision, changed } = value;
  if (value.output === null) return { revision, output: null, changed };
  const output = dictionary(value.output);
  if (!output) return null;
  const { device_name, hostapi, sample_rate, device_id, state } = output;
  if (typeof device_name !== 'string' || (hostapi !== null && typeof hostapi !== 'string') || (sample_rate !== null && !sampleRate(sample_rate))
    || (device_id !== null && (typeof device_id !== 'string' || !device_id))
    || (state !== 'bound' && state !== 'legacy' && state !== 'rebind_required')) return null;
  return { revision, changed, output: { device_name, hostapi, sample_rate, device_id, state } };
}

function readDevices(raw: unknown, host: Host): OutputDevice[] | null {
  if (!Array.isArray(raw)) return null;
  const devices: OutputDevice[] = [];
  for (const item of raw) {
    const device = dictionary(item);
    if (!device || device.host !== host || typeof device.id !== 'string' || !device.id
      || typeof device.name !== 'string' || !Array.isArray(device.formats)) return null;
    const rates = new Map<string, RateRange>();
    for (const item of device.formats) {
      const format = dictionary(item);
      if (!format || !sampleRate(format.min_sample_rate) || !sampleRate(format.max_sample_rate)
        || format.min_sample_rate > format.max_sample_rate || !sampleRate(format.channels)
        || typeof format.sample_format !== 'string') return null;
      const { min_sample_rate: min, max_sample_rate: max } = format;
      if (host === 'Wasapi' || min === max) rates.set(`${min}:${max}`, { min, max });
    }
    devices.push({ id: device.id, name: device.name, rates: [...rates.values()].sort((a, b) => a.min - b.min || a.max - b.max) });
  }
  return devices;
}

function draftFrom(output: Binding | null): Draft {
  const host = hostKind(output?.hostapi);
  const bound = output?.state === 'bound' && host !== null;
  return {
    mode: output ? 'device' : 'default', host: host ?? 'Wasapi', device: bound ? output.device_id ?? '' : '',
    rate: bound && output.sample_rate !== null ? String(output.sample_rate) : '',
  };
}

function rateSupported(device: OutputDevice | null, rate: number) {
  return sampleRate(rate) && device?.rates.some(({ min, max }) => min <= rate && rate <= max) === true;
}

function matchesOutput(saved: Binding | null, requested: Output | null) {
  return requested === null ? saved === null
    : saved?.state === 'bound' && hostKind(saved.hostapi) === requested.host
      && saved.device_id === requested.device_id && saved.sample_rate === requested.sample_rate;
}

export function ConfigOutputDialog({ configId, canEdit, onClose, onSaved }: {
  configId: string; canEdit: boolean;
  onClose: (checkResult: boolean, checked: boolean) => void; onSaved: (changed?: boolean) => void;
}) {
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [catalog, setCatalog] = useState<Catalog | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [error, setError] = useState('');
  const [recheck, setRecheck] = useState<Recheck | null>(null);
  const [checked, setChecked] = useState(false);
  const inFlight = useRef<Operation | null>(null);
  const lifetime = useRef(0);

  const run = useCallback(async (kind: Operation, work: (active: () => boolean) => Promise<void>) => {
    if (inFlight.current) return;
    const attempt = lifetime.current;
    const active = () => attempt === lifetime.current;
    inFlight.current = kind;
    setOperation(kind);
    setError('');
    try { await work(active); }
    finally { if (active()) { inFlight.current = null; setOperation(null); } }
  }, []);

  const read = useCallback((reason: Recheck | null = null) => {
    if (!canEdit) return;
    return run('read', async active => {
      const reply = await invokeConfigOutput('config.output_status', { config_id: configId });
      if (!active()) return;
      if (!reply.ok) { setError(reply.error.message); return; }
      const next = readStatus(reply.value, configId);
      if (!next) { setError('后端未返回此配置的音频输出设置。'); return; }
      setSnapshot(next);
      setDraft(draftFrom(next.output));
      setCatalog(null);
      setRecheck(reason === 'uncertain' ? 'uncertain' : null);
      setChecked(reason === 'uncertain');
    });
  }, [canEdit, configId, run]);

  useLayoutEffect(() => () => { lifetime.current += 1; inFlight.current = null; }, []);
  useEffect(() => { if (canEdit && snapshot === null && recheck === null) void read(); }, [canEdit, snapshot, recheck, read]);

  const editing = canEdit && operation === null && recheck === null;
  const devices = catalog?.host === draft?.host ? catalog?.devices : undefined;
  const counts = new Map<string, number>();
  for (const item of devices ?? []) counts.set(item.id, (counts.get(item.id) ?? 0) + 1);
  const device = draft && counts.get(draft.device) === 1 ? devices?.find(item => item.id === draft.device) ?? null : null;
  const rate = draft && /^\d+$/.test(draft.rate) ? Number(draft.rate) : NaN;
  const supported = rateSupported(device, rate);
  const output = draft?.mode === 'default' ? null : draft && device && supported
    ? { host: draft.host, device_id: device.id, sample_rate: rate } : undefined;
  const saved = snapshot?.output;
  const savedNotListed = saved?.state === 'bound' && hostKind(saved.hostapi) === catalog?.host
    && (counts.get(saved.device_id ?? '') ?? 0) !== 1;

  function enumerate() {
    if (!editing || !draft || draft.mode !== 'device') return;
    const host = draft.host;
    void run('enumerate', async active => {
      setCatalog(null);
      const reply = await invokeConfigOutput('devices.enumerate_output', { host });
      if (!active()) return;
      const next = reply.ok ? readDevices(reply.value, host) : null;
      if (!next) { setError(reply.ok ? '后端返回的输出设备列表无效。' : reply.error.message); return; }
      setCatalog({ host, devices: next });
    });
  }

  function chooseDevice(id: string) {
    if (!editing || !draft) return;
    const selected = counts.get(id) === 1 ? devices?.find(item => item.id === id) : null;
    const firstRate = selected?.rates[0]?.min;
    const defaultRate = selected && rateSupported(selected, 48000) ? 48000 : firstRate;
    setDraft({ ...draft, device: selected?.id ?? '', rate: defaultRate === undefined ? '' : String(defaultRate) });
  }

  function close() {
    if (inFlight.current !== 'save') onClose(recheck === 'uncertain' && !checked, checked);
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!editing || !snapshot || output === undefined) return;
    void run('save', async active => {
      const reply = await invokeConfigOutput('config.update_output', { config_id: configId, revision: snapshot.revision, output });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG' || reply.error.code === 'STALE_OUTPUT') setRecheck('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setRecheck('uncertain');
        return;
      }
      const result = readStatus(reply.value, configId);
      if (!result || !matchesOutput(result.output, output)) {
        setError('后端未确认此配置的音频输出保存结果。');
        setRecheck('uncertain');
        return;
      }
      onSaved(result.changed);
    });
  }

  return <div className="modal-backdrop"><section className="user-modal config-output-modal" role="dialog" aria-modal="true" aria-labelledby="config-output-title">
    <header className="modal-heading"><h2 id="config-output-title">音频输出设置</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {operation === 'read' && <p role="status">正在读取音频输出…</p>}
      {!canEdit && <p className="hardware-warning" role="status">录音、PLC 监听或用户权限已变化，暂时无法编辑音频输出。</p>}
      {recheck === 'stale' && <p className="hardware-warning" role="status">配置已变化，请重新读取并核对选择。</p>}
      {recheck === 'uncertain' && !checked && <p className="hardware-warning" role="status">保存结果未确认，请核对当前已保存的音频输出。</p>}
      {checked && <p role="status">以下为当前已保存的音频输出。</p>}
      {(!snapshot || recheck) && !checked && operation !== 'read' && <button className="secondary" type="button"
        disabled={!canEdit || operation !== null} onClick={() => void read(recheck)}>{recheck === 'uncertain' ? '核对音频输出' : '重新读取音频输出'}</button>}
      {saved && <>
        <dl className="golden-meta">
          <dt>已保存设备</dt><dd>{saved.device_name || '未记录名称'}</dd>
          <dt>驱动和采样率</dt><dd>{saved.hostapi || '—'} · {saved.sample_rate === null ? '—' : `${saved.sample_rate} Hz`}</dd>
          <dt>设备绑定</dt><dd>{saved.state === 'bound' ? '本机已绑定' : saved.state === 'legacy' ? '旧版设备资料' : '需要重新绑定'}</dd>
          {saved.state === 'bound' && saved.device_id && <><dt>已绑定设备 ID</dt><dd>{saved.device_id}</dd></>}
        </dl>
        {saved.state !== 'bound' && <p className="hardware-warning">请刷新并明确选择本机输出设备，或改用系统默认。</p>}
        {savedNotListed && <p className="hardware-warning">已绑定设备当前未出现在可唯一识别的输出列表中。</p>}
      </>}
      {draft && <>
        <label>输出模式<select value={draft.mode} disabled={!editing} onChange={event => {
          setDraft({ ...draft, mode: event.target.value === 'device' ? 'device' : 'default' });
        }}><option value="default">系统默认</option><option value="device">指定输出设备</option></select></label>
        {draft.mode === 'default' && saved && <p>保存后将清除指定输出并使用系统默认设备。</p>}
        {draft.mode === 'device' && <>
          <div className="config-output-driver">
            <label>输出驱动<select value={draft.host} disabled={!editing} onChange={event => {
              setCatalog(null);
              setError('');
              setDraft({ ...draft, host: event.target.value === 'Asio' ? 'Asio' : 'Wasapi', device: '', rate: '' });
            }}><option value="Wasapi">WASAPI</option><option value="Asio">ASIO</option></select></label>
            <button className="secondary" type="button" disabled={!editing} onClick={enumerate}>
              {operation === 'enumerate' ? '正在刷新输出设备…' : '刷新输出设备'}
            </button>
          </div>
          <label>输出设备<select value={draft.device} disabled={!editing || !devices?.length} onChange={event => chooseDevice(event.target.value)}>
            <option value="">{devices ? devices.length ? '请选择输出设备' : '未发现输出设备' : '请先刷新输出设备'}</option>
            {draft.device && !counts.has(draft.device) && <option value={draft.device} disabled>
              {saved?.device_id === draft.device && saved.device_name ? saved.device_name : draft.device}（{devices ? '当前不可用' : '待刷新'}）
            </option>}
            {devices?.map((item, index) => <option key={`${item.id}:${index}`} value={item.id} disabled={counts.get(item.id) !== 1 || !item.rates.length}>
              {item.name || '未命名设备'} · {item.id}{counts.get(item.id) !== 1 ? '（设备 ID 重复）' : !item.rates.length ? '（无可用采样率）' : ''}
            </option>)}
          </select></label>
          <label>输出采样率（Hz）{draft.host === 'Asio'
            ? <select value={draft.rate} disabled={!editing || !device?.rates.length} onChange={event => setDraft({ ...draft, rate: event.target.value })}>
                <option value="">请选择采样率</option>
                {draft.rate && !supported && <option value={draft.rate} disabled>{draft.rate}（待核对）</option>}
                {device?.rates.map(({ min }) => <option key={min} value={min}>{min}</option>)}
              </select>
            : <input type="number" min={1} max={0xffff_ffff} step={1} value={draft.rate} disabled={!editing || !device?.rates.length}
                onChange={event => setDraft({ ...draft, rate: event.target.value })} />}</label>
          {device && draft.host === 'Wasapi' && device.rates.length > 0 && <p className="disabled-hint">
            支持的采样率 {device.rates.map(({ min, max }) => min === max ? min : `${min}–${max}`).join('、')} Hz
          </p>}
          {draft.host === 'Asio' && <p className="disabled-hint">ASIO 录中监听需要使用与录音输入相同的驱动，并共用录音采样率。</p>}
          {device && draft.rate && !supported && <p className="hardware-warning">请选择此输出设备支持的采样率。</p>}
        </>}
      </>}
      <div className="modal-actions">
        <button className="secondary" type="button" disabled={operation === 'save'} onClick={close}>{checked ? '完成' : '取消'}</button>
        <button className="primary" type="submit" disabled={!editing || !snapshot || output === undefined}>
          {operation === 'save' ? '正在保存…' : '保存音频输出'}
        </button>
      </div>
    </form>
  </section></div>;
}
