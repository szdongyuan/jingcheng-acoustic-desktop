import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokePlcSettings, retryReadOnBackendBusy } from './backend';
import { ConfigPlcLimitControls } from './ConfigPlcLimitControls';
import { isPlcId, isPlcRevision, readPlcProfiles, type PlcProfileSummary } from './plcSettingsData';

export type ConfigPlcBinding = { plcId: string | null; revision: string; requiresPlc: boolean; profiles: PlcProfileSummary[] };
type Operation = 'read' | 'save';
type Recheck = 'stale' | 'uncertain';

export function readConfigPlcBinding(value: unknown, configId: string): ConfigPlcBinding | null {
  const data = dictionary(value);
  const profiles = readPlcProfiles(value);
  if (!data || data.config_id !== configId || !isPlcRevision(data.revision) || !profiles
    || (data.plc_id !== null && !isPlcId(data.plc_id)) || typeof data.requires_plc !== 'boolean') return null;
  return { plcId: data.plc_id, revision: data.revision, requiresPlc: data.requires_plc, profiles };
}

export function canBindPlc(binding: ConfigPlcBinding, selected: string | null) {
  return selected === null ? !binding.requiresPlc : binding.profiles.some(profile => profile.plc_id === selected);
}

export function ConfigPlcBindingField({ binding, selected, editing, onSelect, inline = false }: {
  binding: ConfigPlcBinding;
  selected: string | null;
  editing: boolean;
  onSelect: (plcId: string | null) => void;
  inline?: boolean;
}) {
  const missing = selected !== null && !binding.profiles.some(profile => profile.plc_id === selected);
  return <>
    <label>{inline ? 'PLC' : 'PLC 配置'}<select value={selected ?? ''} disabled={!editing} onChange={event => onSelect(event.target.value || null)}>
      <option value="" disabled={binding.requiresPlc}>{inline ? '（未绑定）' : '未绑定'}</option>
      {missing && <option value={selected ?? ''} disabled>原 PLC {selected}（本地无此配置）</option>}
      {binding.profiles.map(profile => <option key={profile.plc_id} value={profile.plc_id}>
        {inline ? `ID ${profile.plc_id}${profile.name ? ` - ${profile.name}` : ''}`
          : `${profile.name || `PLC ${profile.plc_id}`}${profile.ip ? ` · ${profile.ip}` : ''}`}
      </option>)}
    </select></label>
    {inline && binding.profiles.length === 0 && <p className="disabled-hint">尚未配置 PLC 参数，请前往「硬件 → PLC硬件」点击「新增 PLC」添加工位 IP、端口与地址偏移。</p>}
    {binding.requiresPlc && <p className="hardware-warning">当前配置使用 PLC 电流表，须保留 PLC 绑定。</p>}
  </>;
}

export function ConfigPlcDialog({ configId, canEdit, limitReceipts, limitsOnly = false, onClose, onSaved }: {
  configId: string;
  canEdit: boolean;
  limitReceipts?: Map<string, string>;
  limitsOnly?: boolean;
  onClose: (checkResult: boolean) => void;
  onSaved: (changed: boolean) => void;
}) {
  const [binding, setBinding] = useState<ConfigPlcBinding | null>(null);
  const [selected, select] = useState<string | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [error, setError] = useState('');
  const [recheck, setRecheck] = useState<Recheck | null>(null);
  const [checked, setChecked] = useState(false);
  const inFlight = useRef<Operation | null>(null);
  const lifetime = useRef(0);
  const markBindingStale = useCallback(() => setRecheck(previous => previous ?? 'stale'), []);

  const run = useCallback(async (kind: Operation, work: (active: () => boolean) => Promise<void>) => {
    if (inFlight.current) return;
    const attempt = lifetime.current;
    const active = () => attempt === lifetime.current;
    inFlight.current = kind;
    setOperation(kind);
    setError('');
    try { await work(active); }
    finally {
      if (active()) { inFlight.current = null; setOperation(null); }
    }
  }, []);

  const read = useCallback((reason: Recheck | null = null) => run('read', async active => {
    if (!canEdit) return;
    const reply = await retryReadOnBackendBusy(
      () => invokePlcSettings('config.plc_status', { config_id: configId }), { isActive: active });
    if (!reply || !active()) return;
    if (!reply.ok) { setError(reply.error.message); return; }
    const next = readConfigPlcBinding(reply.value, configId);
    if (!next) { setError('后端未返回当前配置的 PLC 绑定。'); return; }
    setBinding(next);
    select(next.plcId);
    setRecheck(reason === 'uncertain' ? reason : null);
    setChecked(reason === 'uncertain');
  }), [canEdit, configId, run]);

  useEffect(() => () => { lifetime.current += 1; inFlight.current = null; }, []);
  useEffect(() => {
    if (canEdit && binding === null && recheck === null) void read();
  }, [canEdit, binding, recheck, read]);

  const editing = canEdit && operation === null && recheck === null;
  const validBinding = binding !== null && canBindPlc(binding, selected);
  const canSave = !limitsOnly && editing && validBinding;

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canSave || !binding) return;
    void run('save', async active => {
      const reply = await invokePlcSettings('config.update_plc', { config_id: configId, revision: binding.revision, plc_id: selected });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG') setRecheck('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setRecheck('uncertain');
        return;
      }
      const saved = dictionary(reply.value);
      if (saved?.config_id !== configId || saved.plc_id !== selected || !isPlcRevision(saved.revision) || typeof saved.changed !== 'boolean') {
        setError('后端未确认 PLC 绑定的保存结果。');
        setRecheck('uncertain');
        return;
      }
      onSaved(saved.changed);
    });
  }

  function close() {
    if (inFlight.current !== 'save') onClose(recheck === 'uncertain' && !checked);
  }

  return <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="config-plc-title">
    <header className="modal-heading"><h2 id="config-plc-title">{limitsOnly ? 'PLC 限值同步' : 'PLC 绑定'}</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {operation === 'read' && <p role="status">正在读取 PLC 绑定…</p>}
      {!canEdit && <p className="hardware-warning" role="status">当前无法修改 PLC 绑定或发起下发。</p>}
      {recheck === 'stale' && <p className="hardware-warning" role="status">配置或 PLC 列表已变化，请重新读取并核对选择。</p>}
      {recheck === 'uncertain' && !checked && <p className="hardware-warning" role="status">保存结果未确认，请核对当前已保存的绑定。</p>}
      {checked && <p role="status">以下为当前已保存的 PLC 绑定。</p>}
      {(!binding || recheck) && !checked && operation !== 'read' && <button className="secondary" type="button" disabled={!canEdit || operation !== null}
        onClick={() => void read(recheck)}>{recheck === 'uncertain' ? '核对已保存绑定' : '重新读取 PLC 绑定'}</button>}
      {binding && <ConfigPlcBindingField binding={binding} selected={selected} editing={editing && !limitsOnly} onSelect={select} />}
      {limitReceipts && <ConfigPlcLimitControls configId={configId} receipts={limitReceipts}
        revision={editing && binding?.plcId && validBinding && selected === binding.plcId ? binding.revision : null}
        onBindingStale={markBindingStale} />}
      <div className="modal-actions">
        <button className="secondary" type="button" disabled={operation === 'save'} onClick={close}>{limitsOnly ? '关闭' : checked ? '完成' : '取消'}</button>
        {!limitsOnly && <button className="primary" type="submit" disabled={!canSave}>{operation === 'save' ? '正在保存…' : '保存'}</button>}
      </div>
    </form>
  </section></div>;
}
