import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeConfigDeletion } from './backend';

type Prepared = { name: string; confirmation: string; channelCount?: number; aiBinding?: boolean };
type Operation = 'prepare' | 'delete' | 'check';
type Reconciliation = 'uncertain' | 'unchanged' | 'changed';

function readPreparation(raw: unknown, configId: string): Prepared | null {
  const value = dictionary(raw);
  if (!value || value.config_id !== configId || typeof value.config_name !== 'string' || !value.config_name.trim()
    || typeof value.confirmation !== 'string' || !value.confirmation.trim()) return null;
  const { channels_removed: channelCount, ai_binding_removed: aiBinding } = value;
  if ((channelCount !== undefined && (typeof channelCount !== 'number' || !Number.isSafeInteger(channelCount) || channelCount < 0))
    || (aiBinding !== undefined && typeof aiBinding !== 'boolean')) return null;
  return { name: value.config_name, confirmation: value.confirmation, channelCount, aiBinding };
}

export function ConfigDeletionDialog({ configId, canDelete, onClose, onDeleted }: {
  configId: string; canDelete: boolean;
  onClose: (uncertain: boolean, checked: boolean) => void;
  onDeleted: (configId: string, checked: boolean) => void;
}) {
  const [prepared, setPrepared] = useState<Prepared | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [reconciliation, setReconciliation] = useState<Reconciliation | null>(null);
  const [error, setError] = useState('');
  const pending = useRef<Operation | null>(null);
  const lifetime = useRef(0);
  const started = useRef(false);

  const run = useCallback(async (kind: Operation, work: (active: () => boolean) => Promise<void>) => {
    if (pending.current) return;
    const attempt = lifetime.current;
    const active = () => attempt === lifetime.current;
    pending.current = kind;
    setOperation(kind);
    setError('');
    try { await work(active); }
    finally {
      if (active()) { pending.current = null; setOperation(null); }
    }
  }, []);
  useLayoutEffect(() => () => {
    lifetime.current += 1; pending.current = null; started.current = false;
  }, []);

  const prepare = useCallback(() => {
    if (!canDelete) return;
    return run('prepare', async active => {
      const reply = await invokeConfigDeletion('config.delete_prepare', { config_id: configId });
      if (!active()) return;
      const snapshot = reply.ok ? readPreparation(reply.value, configId) : null;
      if (!snapshot) {
        setError(reply.ok ? '无法核对此配置的删除确认信息。' : reply.error.message);
        return;
      }
      setPrepared(snapshot);
    });
  }, [canDelete, configId, run]);
  useEffect(() => {
    if (!canDelete || started.current) return;
    started.current = true;
    void prepare();
  }, [canDelete, prepare]);

  const canConfirm = canDelete && operation === null && reconciliation === null && prepared !== null;
  const checked = reconciliation === 'unchanged' || reconciliation === 'changed';
  function close() {
    if (pending.current !== 'delete') onClose(reconciliation === 'uncertain', checked);
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canConfirm || !prepared) return;
    void run('delete', async active => {
      const reply = await invokeConfigDeletion('config.delete', { config_id: configId, confirmation: prepared.confirmation });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setReconciliation('uncertain');
        else setPrepared(null);
        return;
      }
      const receipt = dictionary(reply.value);
      if (receipt?.config_id !== configId || receipt.deleted !== true) {
        setError('后端尚未确认此配置的删除结果。');
        setReconciliation('uncertain');
        return;
      }
      onDeleted(configId, false);
    });
  }

  function readback() {
    if (!canDelete || !prepared || reconciliation !== 'uncertain') return;
    void run('check', async active => {
      const reply = await invokeConfigDeletion('config.delete_status', { config_id: configId, confirmation: prepared.confirmation });
      if (!active()) return;
      if (!reply.ok) { setError(reply.error.message); return; }
      const receipt = dictionary(reply.value);
      if (receipt?.config_id !== configId || (receipt.phase !== 'missing' && receipt.phase !== 'changed' && receipt.phase !== 'unchanged')) {
        setError('无法确认此配置的核对回执。'); return;
      }
      if (receipt.phase === 'missing') onDeleted(configId, true);
      else setReconciliation(receipt.phase);
    });
  }

  const status = operation === 'prepare' ? '正在核对配置…' : operation === 'delete' ? '正在提交删除…'
    : operation === 'check' ? '正在核对删除状态…' : reconciliation === 'uncertain' ? '删除结果待核对。'
    : reconciliation === 'unchanged' ? '核对时仍有同版配置。关闭后将刷新列表。'
    : reconciliation === 'changed' ? '核对结果与删除前的配置凭证不一致。关闭后将刷新列表。' : null;

  return <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true"
    data-testid="config-delete-dialog" aria-labelledby="config-delete-title" onKeyDown={event => { if (event.key === 'Escape') close(); }}>
    <header className="modal-heading"><h2 id="config-delete-title">删除配置</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'delete'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {status && <p role="status" data-testid="config-delete-state">{status}</p>}
      {error && <p className="error-banner" role="alert">{error}</p>}
      {!canDelete && <p className="hardware-warning" role="status">请在录音结束、PLC 停止监听后处理配置。</p>}
      {prepared && <div className="confirm-copy">
        <p>配置 <strong style={{ whiteSpace: 'pre-wrap', overflowWrap: 'anywhere' }}>{prepared.name}</strong>（ID {configId}）</p>
        {reconciliation === null && prepared.channelCount !== undefined && prepared.channelCount > 0 && <p>关联通道设置 {prepared.channelCount} 项将随配置删除。</p>}
        {reconciliation === null && prepared.aiBinding && <p>AI 绑定将随配置删除。</p>}
        <p>历史录音记录、WAV 和黄金样本文件继续保留。</p>
      </div>}
      <div className="modal-actions">
        <button type="button" className="secondary" autoFocus disabled={operation === 'delete'} onClick={close}>
          {checked || reconciliation === 'uncertain' ? '关闭' : '取消'}
        </button>
        {!prepared && !operation && <button type="button" className="secondary" disabled={!canDelete} onClick={() => void prepare()}>重新核对配置</button>}
        {reconciliation === 'uncertain' && <button type="button" className="secondary" data-testid="config-delete-check"
          disabled={!canDelete || operation !== null} onClick={readback}>核对删除状态</button>}
        {prepared && <button type="submit" className="primary" data-testid="config-delete-commit" disabled={!canConfirm}>
          {operation === 'delete' ? '正在删除…' : '确认删除'}</button>}
      </div>
    </form>
  </section></div>;
}
