import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeAiBinding } from './backend';

const maxTimeoutMs = 600_000;
const modeLabels = { oneshot_process: '一次性进程', resident_process: '驻留进程' } as const;

type AiBinding = {
  enabled: boolean; toolchainId: string | null; timeoutMs: number | null;
  decisionThreshold: number | null; revision: string;
};
type Toolchain = { id: string; name: string; version: string; mode: string; defaultTimeoutMs: number | null; enabled: boolean };
type Snapshot = AiBinding & { toolchains: Toolchain[] };
type Draft = { enabled: boolean; toolchainId: string | null; timeout: string; decisionThreshold: string };
type Operation = 'read' | 'save';
type Check = 'stale' | 'uncertain';

function isTimeout(value: unknown): value is number | null {
  return value === null || (typeof value === 'number' && Number.isSafeInteger(value) && value > 0);
}

function isOptionalThreshold(value: unknown): value is number | null | undefined {
  return value === undefined || value === null
    || (typeof value === 'number' && Number.isFinite(value) && value >= 0 && value <= 1);
}

function readBinding(value: Record<string, unknown> | null, configId: string): AiBinding | null {
  if (value?.config_id !== configId || typeof value.revision !== 'string' || !value.revision
    || typeof value.enabled !== 'boolean' || !isTimeout(value.timeout_ms)
    || !isOptionalThreshold(value.decision_threshold)
    || (value.toolchain_id !== null && (typeof value.toolchain_id !== 'string' || !value.toolchain_id))) return null;
  return {
    enabled: value.enabled,
    toolchainId: value.toolchain_id,
    timeoutMs: value.timeout_ms,
    decisionThreshold: value.decision_threshold ?? null,
    revision: value.revision,
  };
}

function readSnapshot(raw: unknown, configId: string): Snapshot | null {
  const value = dictionary(raw);
  const binding = readBinding(value, configId);
  if (!binding || !Array.isArray(value?.toolchains)) return null;
  const toolchains: Toolchain[] = [];
  const seen = new Set<string>();
  for (const row of value.toolchains) {
    const tool = dictionary(row);
    if (!tool || typeof tool.toolchain_id !== 'string' || !tool.toolchain_id || seen.has(tool.toolchain_id)
      || typeof tool.display_name !== 'string' || typeof tool.version !== 'string' || typeof tool.enabled !== 'boolean'
      || typeof tool.execution_mode !== 'string' || !isTimeout(tool.default_timeout_ms)) return null;
    seen.add(tool.toolchain_id);
    toolchains.push({ id: tool.toolchain_id, name: tool.display_name, version: tool.version,
      mode: tool.execution_mode, defaultTimeoutMs: tool.default_timeout_ms, enabled: tool.enabled });
  }
  return { ...binding, toolchains };
}

function supportedMode(mode: string): mode is keyof typeof modeLabels {
  return Object.hasOwn(modeLabels, mode);
}

function available(toolchain: Toolchain | undefined) {
  return toolchain?.enabled === true && supportedMode(toolchain.mode);
}

export function ConfigAiBindingDialog({ configId, canEdit, onClose, onSaved }: {
  configId: string; canEdit: boolean;
  onClose: (uncertain: boolean, checked: boolean) => void; onSaved: (changed: boolean) => void;
}) {
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [error, setError] = useState('');
  const [check, setCheck] = useState<Check | null>(null);
  const [checked, setChecked] = useState(false);
  const inFlight = useRef<Operation | null>(null);
  const lifetime = useRef(0);

  const run = useCallback(async (kind: Operation, work: (active: () => boolean) => Promise<void>) => {
    if (inFlight.current) return;
    const mounted = lifetime.current;
    const active = () => mounted === lifetime.current;
    inFlight.current = kind;
    setOperation(kind);
    setError('');
    try { await work(active); }
    finally { if (active()) { inFlight.current = null; setOperation(null); } }
  }, []);
  useLayoutEffect(() => () => { lifetime.current += 1; inFlight.current = null; }, []);

  const read = useCallback((reason: Check | null = null) => {
    if (!canEdit) return;
    void run('read', async active => {
      const reply = await invokeAiBinding('config.ai_status', { config_id: configId });
      if (!active()) return;
      const next = reply.ok ? readSnapshot(reply.value, configId) : null;
      if (!next) { setError(reply.ok ? '后端未返回此配置的 AI 绑定。' : reply.error.message); return; }
      setSnapshot(next);
      setDraft({ enabled: next.enabled, toolchainId: next.toolchainId, timeout: next.timeoutMs === null ? '' : String(next.timeoutMs),
        decisionThreshold: next.decisionThreshold === null ? '' : String(next.decisionThreshold) });
      setCheck(reason === 'uncertain' ? reason : null);
      setChecked(reason === 'uncertain');
    });
  }, [canEdit, configId, run]);
  useEffect(() => { if (snapshot === null && check === null) read(); }, [snapshot, check, read]);

  const editing = canEdit && operation === null && check === null;
  const selected = snapshot?.toolchains.find(tool => tool.id === draft?.toolchainId);
  const timeoutText = draft?.timeout.trim() ?? '';
  const timeoutMs = timeoutText ? Number(timeoutText) : null;
  const validTimeout = timeoutMs === null || (/^\d+$/.test(timeoutText) && isTimeout(timeoutMs)
    && (timeoutMs <= maxTimeoutMs || timeoutMs === snapshot?.timeoutMs));
  const thresholdText = draft?.decisionThreshold.trim() ?? '';
  const thresholdValue = thresholdText ? Number(thresholdText) : null;
  const validThreshold = thresholdValue === null || (Number.isFinite(thresholdValue) && thresholdValue >= 0 && thresholdValue <= 1);
  const enabledValid = !draft?.enabled || (available(selected) && (timeoutMs !== null || selected?.defaultTimeoutMs != null));
  const canSave = editing && !!snapshot && !!draft && validTimeout && validThreshold && enabledValid;

  function close() {
    if (inFlight.current !== 'save') onClose(check === 'uncertain' && !checked, checked);
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canSave || !snapshot || !draft) return;
    void run('save', async active => {
      const includeThreshold = thresholdValue !== snapshot.decisionThreshold;
      const reply = await invokeAiBinding('config.update_ai', {
        config_id: configId, revision: snapshot.revision, enabled: draft.enabled, toolchain_id: draft.toolchainId, timeout_ms: timeoutMs,
        ...(includeThreshold ? { decision_threshold: thresholdValue } : {}),
      });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG') setCheck('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setCheck('uncertain');
        return;
      }
      const value = dictionary(reply.value);
      const saved = readBinding(value, configId);
      if (!saved || saved.enabled !== draft.enabled || saved.toolchainId !== draft.toolchainId || saved.timeoutMs !== timeoutMs
        || (includeThreshold && saved.decisionThreshold !== thresholdValue)
        || typeof value?.changed !== 'boolean') {
        setError('后端未确认此配置的 AI 绑定保存结果。');
        setCheck('uncertain');
        return;
      }
      onSaved(value.changed);
    });
  }

  return <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="config-ai-title">
    <header className="modal-heading"><h2 id="config-ai-title">AI 绑定</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {operation === 'read' && <p role="status">正在读取 AI 绑定…</p>}
      {!canEdit && <p className="hardware-warning" role="status">录音或 PLC 监听期间请等待硬件空闲。</p>}
      {check === 'stale' && <p className="hardware-warning" role="status">配置或工具链已变化，请重新读取。</p>}
      {check === 'uncertain' && !checked && <p className="hardware-warning" role="status">保存结果待核对，请读取已保存的 AI 绑定。</p>}
      {checked && <p role="status">以下为当前已保存的 AI 绑定。</p>}
      {draft && <>
        <label className="checkbox-label"><input type="checkbox" name="enabled" checked={draft.enabled} disabled={!editing}
          onChange={event => setDraft({ ...draft, enabled: event.target.checked })} />启用 AI 分析</label>
        <label>AI 工具链<select name="toolchain_id" value={draft.toolchainId ?? ''} disabled={!editing}
          onChange={event => setDraft({ ...draft, toolchainId: event.target.value || null })}>
          <option value="">未选择</option>
          {draft.toolchainId && !selected && <option value={draft.toolchainId} disabled>{draft.toolchainId}（本地无此工具链）</option>}
          {snapshot?.toolchains.map(tool => <option key={tool.id} value={tool.id} disabled={!available(tool)}>
            {tool.name || tool.id}{tool.version && ` · ${tool.version}`}{tool.enabled ? '' : '（已停用）'}</option>)}
        </select></label>
        {selected && <p className="disabled-hint">{supportedMode(selected.mode) ? modeLabels[selected.mode] : '不支持的运行方式'}
          {selected.defaultTimeoutMs !== null && ` · 默认超时 ${selected.defaultTimeoutMs} ms`}</p>}
        <label>超时覆盖（毫秒）<input name="timeout_ms" value={draft.timeout} inputMode="numeric" disabled={!editing}
          placeholder="使用工具链默认值" onChange={event => setDraft({ ...draft, timeout: event.target.value })} /></label>
        <label>判定阈值覆盖（0 ~ 1）<input name="decision_threshold" type="number" min={0} max={1} step="any"
          value={draft.decisionThreshold} disabled={!editing} placeholder="使用工具链默认值"
          onChange={event => setDraft({ ...draft, decisionThreshold: event.target.value })} /></label>
        {editing && !validTimeout && <p className="disabled-hint">请输入 1 至 600000 毫秒的整数，或留空使用默认值。</p>}
        {editing && !validThreshold && <p className="disabled-hint">判定阈值须为 0 至 1 之间的数值，或留空使用默认值。</p>}
        {editing && !enabledValid && <p className="disabled-hint">启用 AI 需要选择可用的工具链并确认有效超时。</p>}
      </>}
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={operation === 'save'} onClick={close}>{checked ? '完成' : '取消'}</button>
        {(!snapshot || check) && !checked && operation !== 'read' && <button type="button" className="secondary" disabled={!canEdit || operation !== null}
          onClick={() => read(check)}>{check === 'uncertain' ? '核对已保存 AI 绑定' : '重新读取 AI 绑定'}</button>}
        <button type="submit" className="primary" data-testid="config-ai-save" disabled={!canSave}>{operation === 'save' ? '正在保存…' : '保存 AI 绑定'}</button>
      </div>
    </form>
  </section></div>;
}
