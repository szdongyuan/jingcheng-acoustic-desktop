import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeFaultTypes } from './backend';
import { isPlcId as isDecimalId } from './plcSettingsData';
import './FaultTypesDialog.css';

type FaultFields = { number: string; name: string; notes: string | null };
type FaultEntry = FaultFields & { id: string; builtin: boolean };
type Settings = { fault_types: string[]; manual_judgment_buttons_visible: boolean };
type Snapshot = Settings & { config_name: string; revision: string };
const emptyEntry = { number: '', name: '', notes: '' };

function readSnapshot(raw: unknown, configId: string): Snapshot | null {
  const row = dictionary(raw);
  if (!row || row.config_id !== configId || typeof row.config_name !== 'string'
    || typeof row.revision !== 'string' || !row.revision
    || typeof row.manual_judgment_buttons_visible !== 'boolean'
    || !Array.isArray(row.fault_types) || !row.fault_types.every((name): name is string => typeof name === 'string')) return null;
  return {
    config_name: row.config_name, revision: row.revision, fault_types: row.fault_types,
    manual_judgment_buttons_visible: row.manual_judgment_buttons_visible,
  };
}

function readCatalog(raw: unknown): FaultEntry[] | null {
  const entries = dictionary(raw)?.entries;
  if (!Array.isArray(entries)) return null;
  const catalog: FaultEntry[] = [];
  for (const item of entries) {
    const row = dictionary(item);
    if (!row || !isDecimalId(row.id) || typeof row.number !== 'string' || typeof row.name !== 'string'
      || !(row.notes === null || typeof row.notes === 'string') || typeof row.builtin !== 'boolean') return null;
    catalog.push({ id: row.id, number: row.number, name: row.name, notes: row.notes, builtin: row.builtin });
  }
  return catalog;
}

export function FaultTypesDialog({ configId, canEdit, onClose, onSaved }: {
  configId: string; canEdit: boolean; onClose: () => void; onSaved: () => void;
}) {
  const [catalog, setCatalog] = useState<FaultEntry[] | null>(null);
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [selected, setSelected] = useState<string[]>([]);
  const [visible, setVisible] = useState(false);
  const [manage, setManage] = useState(false);
  const [entry, setEntry] = useState(emptyEntry);
  const [deleting, setDeleting] = useState<FaultEntry | null>(null);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const [reloadNeeded, setReloadNeeded] = useState(false);
  const requestActive = useRef(false);

  const read = useCallback(async (active: () => boolean = () => true) => {
    if (requestActive.current) return;
    requestActive.current = true;
    setPending(true);
    setError('');
    try {
      const [settings, dictionaryReply] = await Promise.all([
        invokeFaultTypes('config.fault_types', { config_id: configId }),
        invokeFaultTypes('fault_types.list'),
      ]);
      if (!active()) return;
      if (!settings.ok) { setError(settings.error.message); return; }
      if (!dictionaryReply.ok) { setError(dictionaryReply.error.message); return; }
      const recalled = readSnapshot(settings.value, configId);
      const options = readCatalog(dictionaryReply.value);
      if (!recalled || !options) {
        setError('故障类型设置回执无效。');
        return;
      }
      setSnapshot(recalled);
      setCatalog(options);
      setSelected(recalled.fault_types);
      setVisible(recalled.manual_judgment_buttons_visible);
      setReloadNeeded(false);
    } finally {
      if (active()) { requestActive.current = false; setPending(false); }
    }
  }, [configId]);

  useEffect(() => {
    let active = true;
    void read(() => active);
    return () => { active = false; requestActive.current = false; };
  }, [read]);

  const editing = canEdit && !pending && !reloadNeeded && snapshot !== null && catalog !== null;
  const available = new Set(catalog?.map(item => item.name));
  const unregistered = selected.filter(name => !available.has(name));
  const orderedNames = [...available, ...unregistered];
  function toggle(name: string, enabled: boolean) {
    setSelected(previous => enabled ? orderedNames.filter(item => item === name || previous.includes(item))
      : previous.filter(item => item !== name));
  }

  async function mutate(method: 'fault_types.add' | 'fault_types.delete' | 'config.update_fault_types',
    params: Record<string, unknown>) {
    if (!editing || requestActive.current) return;
    requestActive.current = true;
    setPending(true); setError('');
    try {
      const reply = await invokeFaultTypes(method, params);
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.requestMayHaveBeenSent || reply.error.code === 'STALE_CONFIG'
          || reply.error.code === 'STALE_FAULT_TYPE') setReloadNeeded(true);
        return;
      }
      if (method === 'config.update_fault_types') {
        const saved = readSnapshot(reply.value, configId);
        if (saved?.manual_judgment_buttons_visible === visible
          && saved.fault_types.length === selected.length && saved.fault_types.every((name, index) => name === selected[index])) {
          onSaved();
          return;
        }
      } else if (method === 'fault_types.add') {
        const added = readCatalog({ entries: [dictionary(reply.value)?.entry] })?.[0];
        if (added) {
          setCatalog(current => [...(current ?? []).filter(row => row.id !== added.id), added]);
          setEntry(emptyEntry);
          return;
        }
      } else if (dictionary(reply.value)?.id === params.id) {
        setCatalog(current => current?.filter(row => row.id !== params.id) ?? []);
        setDeleting(null);
        return;
      }
      setError('保存回执待核对，请重新读取。');
      setReloadNeeded(true);
    } finally {
      requestActive.current = false; setPending(false);
    }
  }

  function save(event: FormEvent) {
    event.preventDefault();
    if (!snapshot) return;
    const { config_name: _name, ...expected } = snapshot;
    void mutate('config.update_fault_types', { config_id: configId, expected, fault_types: selected,
      manual_judgment_buttons_visible: visible });
  }

  return <div className="modal-backdrop"><section className="user-modal fault-types-dialog" role="dialog"
    aria-modal="true" aria-labelledby="fault-types-title">
    <header className="modal-heading">
      <h2 id="fault-types-title">{manage ? '故障类型管理' : '故障类型'}</h2>
      <button type="button" aria-label="关闭" disabled={pending} onClick={onClose}>×</button>
    </header>
    {error && <p className="error-banner" role="alert">{error}</p>}
    {pending && <p role="status" className="fault-types-status">正在处理故障类型…</p>}
    {(reloadNeeded || !snapshot || !catalog) && !pending && <button type="button" className="secondary"
      onClick={() => { setDeleting(null); void read(); }}>重新读取故障类型</button>}
    {manage ? <>
      <div className="fault-catalog"><table>
        <thead><tr><th>编号</th><th>故障名称</th><th>备注</th><th>操作</th></tr></thead>
        <tbody>{catalog?.map(row => <tr key={row.id}><td>{row.number}</td><td>{row.name}</td><td>{row.notes}</td>
          <td>{row.builtin ? '系统默认' : <button type="button" className="secondary compact" disabled={!editing}
            aria-label={`删除${row.name}`} onClick={() => setDeleting(row)}>删除</button>}</td>
        </tr>)}</tbody>
      </table></div>
      {deleting && <div className="user-form"><p>删除「{deleting.name}」？已选用该名称的配置会标记为未建档。</p>
        <div className="modal-actions"><button type="button" className="secondary"
          disabled={pending} onClick={() => setDeleting(null)}>取消删除</button>
          <button type="button" className="primary" disabled={!editing} onClick={() => {
            const { id, number, name, notes } = deleting;
            void mutate('fault_types.delete', { id, expected: { number, name, notes } });
          }}>确认删除</button></div>
      </div>}
      <form className="user-form" onSubmit={event => {
        event.preventDefault();
        void mutate('fault_types.add', { number: entry.number, name: entry.name, notes: entry.notes || null });
      }}>
        <label>故障编号<input required disabled={!editing} value={entry.number}
          onChange={event => setEntry(value => ({ ...value, number: event.target.value }))} /></label>
        <label>故障名称<input required disabled={!editing} value={entry.name}
          onChange={event => setEntry(value => ({ ...value, name: event.target.value }))} /></label>
        <label>故障备注<input disabled={!editing} value={entry.notes}
          onChange={event => setEntry(value => ({ ...value, notes: event.target.value }))} /></label>
        <div className="modal-actions">
          <button type="button" className="secondary" disabled={pending}
            onClick={() => { setDeleting(null); setManage(false); }}>返回配置</button>
          <button type="submit" className="primary" disabled={!editing || !entry.name.trim() || !entry.number.trim()}>新增故障类型</button>
        </div>
      </form>
    </> : <form className="user-form" onSubmit={save}>
      {snapshot && <strong>{snapshot.config_name}</strong>}
      <fieldset className="fault-options" disabled={!editing}><legend>可选故障类型</legend>
        {orderedNames.map(name => <label key={name} className="checkbox-label">
          <input type="checkbox" checked={selected.includes(name)} onChange={event => toggle(name, event.target.checked)} />
          <span>{name}{available.has(name) ? '' : '（未建档）'}</span>
        </label>)}
      </fieldset>
      <label className="checkbox-label"><input type="checkbox" disabled={!editing} checked={visible}
        onChange={event => setVisible(event.target.checked)} />显示手工判定按钮</label>
      <button type="button" className="secondary" disabled={pending || !catalog} onClick={() => setManage(true)}>故障类型管理</button>
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={pending} onClick={onClose}>取消</button>
        <button type="submit" className="primary" disabled={!editing}>保存故障设置</button>
      </div>
    </form>}
  </section></div>;
}
