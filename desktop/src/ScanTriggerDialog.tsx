import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeConfigScan } from './backend';

type ScanSetting = { available: boolean; enabled: boolean; revision: string | null; changed?: boolean };
type Operation = 'read' | 'save';
type Check = 'stale' | 'uncertain';

function readSetting(raw: unknown, configId: string): ScanSetting | null {
  const value = dictionary(raw);
  if (value?.config_id !== configId || typeof value.available !== 'boolean' || typeof value.enabled !== 'boolean'
    || (value.changed !== undefined && typeof value.changed !== 'boolean')) return null;
  const { available, enabled, revision, changed } = value;
  if (available && typeof revision === 'string' && revision) return { available, enabled, revision, changed };
  return !available && !enabled && revision === null ? { available, enabled, revision, changed } : null;
}

export function ScanTriggerDialog({ configId, canEdit, onClose, onSaved }: {
  configId: string; canEdit: boolean;
  onClose: (uncertain: boolean, checked: boolean) => void; onSaved: (changed: boolean) => void;
}) {
  const [snapshot, setSnapshot] = useState<ScanSetting | null>(null);
  const [enabled, setEnabled] = useState(false);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [error, setError] = useState('');
  const [check, setCheck] = useState<Check | null>(null);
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

  const read = useCallback((reason: Check | null = null) => {
    if (!canEdit) return;
    return run('read', async active => {
      const reply = await invokeConfigScan('config.scan_status', { config_id: configId });
      if (!active()) return;
      const next = reply.ok ? readSetting(reply.value, configId) : null;
      if (!next) { setError(reply.ok ? '后端未返回此配置的扫码触发设置。' : reply.error.message); return; }
      setSnapshot(next);
      setEnabled(next.enabled);
      setCheck(reason === 'uncertain' ? reason : null);
      setChecked(reason === 'uncertain');
    });
  }, [canEdit, configId, run]);

  useLayoutEffect(() => () => { lifetime.current += 1; inFlight.current = null; }, []);
  useEffect(() => { if (canEdit && snapshot === null && check === null) void read(); }, [canEdit, snapshot, check, read]);

  const editing = canEdit && operation === null && check === null && snapshot?.available === true;
  function close() {
    if (inFlight.current !== 'save') onClose(check === 'uncertain' && !checked, checked);
  }
  function submit(event: FormEvent) {
    event.preventDefault();
    if (!editing || !snapshot?.revision) return;
    void run('save', async active => {
      const reply = await invokeConfigScan('config.update_scan', { config_id: configId, enabled, revision: snapshot.revision });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG') setCheck('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setCheck('uncertain');
        return;
      }
      const current = readSetting(reply.value, configId);
      if (!current?.available || current.enabled !== enabled || typeof current.changed !== 'boolean') {
        setError('后端未确认此配置的扫码触发保存结果。');
        setCheck('uncertain');
        return;
      }
      onSaved(current.changed);
    });
  }

  return <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="scan-trigger-title">
    <header className="modal-heading"><h2 id="scan-trigger-title">扫码触发设置</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {operation === 'read' && <p role="status">正在读取扫码触发设置…</p>}
      {!canEdit && <p className="hardware-warning" role="status">录音、PLC 监听或用户权限已变化，暂时无法编辑。</p>}
      {check === 'stale' && <p className="hardware-warning" role="status">配置已变化，请重新读取并核对。</p>}
      {check === 'uncertain' && !checked && <p className="hardware-warning" role="status">保存结果未确认，请核对已保存的设置。</p>}
      {checked && <p role="status">以下为当前已保存的扫码触发设置。</p>}
      {(!snapshot || check) && !checked && operation !== 'read' && <button type="button" className="secondary"
        disabled={!canEdit || operation !== null} onClick={() => void read(check)}>
        {check === 'uncertain' ? '核对扫码触发' : '重新读取扫码触发'}
      </button>}
      {snapshot && (snapshot.available
        ? <label className="checkbox-label"><input type="checkbox" checked={enabled} disabled={!editing}
          onChange={event => setEnabled(event.target.checked)} />扫码后自动启动测试</label>
        : <p role="status">当前数据库缺少扫码触发字段。</p>)}
      {snapshot?.available && <p className="disabled-hint">测试时，条码 SN 框收到回车会使用选择顺序中第一个开启扫码触发的配置。</p>}
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={operation === 'save'} onClick={close}>{checked ? '完成' : '取消'}</button>
        <button type="submit" className="primary" disabled={!editing}>{operation === 'save' ? '正在保存…' : '保存扫码触发'}</button>
      </div>
    </form>
  </section></div>;
}
