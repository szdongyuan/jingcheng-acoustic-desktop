import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeAiBinding } from './backend';
import './ConfigAiBindingDialog.css';

const maxModels = 16;
const maxTimeoutMs = 600_000;
const invalidBinding = '后端未返回此配置的 AI 绑定。';
const modeLabels = { oneshot_process: '一次性进程', resident_process: '驻留进程' } as const;
const strategies = [['all_pass', '全部通过才 OK'], ['any_pass', '任一通过即 OK'], ['at_least_n', '至少 N 个通过']] as const;
type Strategy = typeof strategies[number][0];
type Model = {
  toolchain_id: string; enabled: boolean; is_deciding: boolean; decision_threshold: number | null; timeout_ms: number | null;
};
type AiBinding = {
  enabled: boolean; toolchainId: string | null; timeoutMs: number | null; decisionThreshold: number | null; revision: string;
  models: Model[]; strategy: Strategy; minPassCount: number | null; legacy: boolean; projected: boolean;
};
type Toolchain = {
  id: string; name: string; version: string; mode: string; defaultTimeoutMs: number | null; defaultThreshold: string; enabled: boolean;
};
type Snapshot = AiBinding & { toolchains: Toolchain[] };
type DraftModel = { toolchainId: string; enabled: boolean; isDeciding: boolean; threshold: string; timeout: string };
type Draft = { enabled: boolean; strategy: Strategy; minPass: string; models: DraftModel[]; modified: boolean };
type Operation = 'read' | 'save';
type Check = 'stale' | 'uncertain';

function validId(id: unknown): id is string {
  return typeof id === 'string' && id.length <= 4096 && !!id.trim() && !id.includes('\0') && new TextEncoder().encode(id).length <= 4096;
}

function isTimeout(value: unknown): value is number | null {
  return value === null || (typeof value === 'number' && Number.isSafeInteger(value) && value > 0);
}

function isThreshold(value: unknown): value is number | null {
  return value === null || (typeof value === 'number' && value >= 0 && value <= 1);
}

function readBinding(value: Record<string, unknown> | null, configId: string): AiBinding | null {
  if (value?.config_id !== configId || typeof value.revision !== 'string' || !value.revision.trim()
    || typeof value.enabled !== 'boolean' || !isTimeout(value.timeout_ms)
    || (value.decision_threshold !== undefined && !isThreshold(value.decision_threshold))
    || (value.toolchain_id !== null && !validId(value.toolchain_id))
    || ('is_legacy_projected' in value && typeof value.is_legacy_projected !== 'boolean')) return null;
  const base = { enabled: value.enabled, toolchainId: value.toolchain_id, timeoutMs: value.timeout_ms,
    decisionThreshold: value.decision_threshold ?? null, revision: value.revision };
  if (!('models' in value || 'strategy' in value || 'min_pass_count' in value)) {
    const models = base.toolchainId ? [{ toolchain_id: base.toolchainId, enabled: true, is_deciding: true,
      decision_threshold: base.decisionThreshold, timeout_ms: base.timeoutMs }] : [];
    return { ...base, legacy: true, projected: !!base.toolchainId, models, strategy: 'all_pass', minPassCount: null };
  }
  const { strategy, min_pass_count: minPassCount } = value;
  if (!Array.isArray(value.models) || value.models.length > maxModels
    || (strategy !== 'all_pass' && strategy !== 'any_pass' && strategy !== 'at_least_n')) return null;
  const models: Model[] = [];
  for (const raw of value.models) {
    const row = dictionary(raw);
    if (!row || Object.keys(row).length !== 5 || !validId(row.toolchain_id) || models.some(m => m.toolchain_id === row.toolchain_id)
      || typeof row.enabled !== 'boolean' || typeof row.is_deciding !== 'boolean'
      || !isThreshold(row.decision_threshold) || !isTimeout(row.timeout_ms)) return null;
    models.push({ toolchain_id: row.toolchain_id, enabled: row.enabled, is_deciding: row.is_deciding,
      decision_threshold: row.decision_threshold, timeout_ms: row.timeout_ms });
  }
  // Deleting a toolchain can auto-disable a draft whose N can no longer be satisfied.
  const limit = base.enabled ? models.filter(m => m.enabled && m.is_deciding).length : maxModels;
  if (strategy === 'at_least_n') {
    if (typeof minPassCount !== 'number' || !Number.isInteger(minPassCount) || minPassCount < 1 || minPassCount > limit) return null;
  } else if (minPassCount !== null) return null;
  return { ...base, legacy: false, projected: value.is_legacy_projected === true, models, strategy, minPassCount };
}

function readSnapshot(raw: unknown, configId: string): Snapshot | null {
  const value = dictionary(raw);
  const binding = readBinding(value, configId);
  if (!binding || !Array.isArray(value?.toolchains) || value.toolchains.length > 1024) return null;
  const toolchains: Toolchain[] = [];
  const seen = new Set<string>();
  for (const row of value.toolchains) {
    const tool = dictionary(row);
    if (!tool || !validId(tool.toolchain_id) || seen.has(tool.toolchain_id)
      || typeof tool.display_name !== 'string' || typeof tool.version !== 'string' || typeof tool.enabled !== 'boolean'
      || typeof tool.execution_mode !== 'string' || !isTimeout(tool.default_timeout_ms)
      || (tool.default_decision_threshold !== undefined && !isThreshold(tool.default_decision_threshold))) return null;
    seen.add(tool.toolchain_id);
    const threshold = tool.default_decision_threshold ?? 0.5;
    const short = threshold.toFixed(2);
    toolchains.push({ id: tool.toolchain_id, name: tool.display_name, version: tool.version, mode: tool.execution_mode,
      defaultTimeoutMs: tool.default_timeout_ms, defaultThreshold: Number(short) === threshold ? short : String(threshold), enabled: tool.enabled });
  }
  return { ...binding, toolchains };
}

function supportedMode(mode: string): mode is keyof typeof modeLabels {
  return Object.hasOwn(modeLabels, mode);
}

function available(tool: Toolchain) {
  return tool.enabled && supportedMode(tool.mode) && tool.defaultTimeoutMs !== null;
}

function newModel(toolchainId: string): DraftModel {
  return { toolchainId, enabled: true, isDeciding: true, threshold: '', timeout: '' };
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
      if (!next) { setError(reply.ok ? invalidBinding : reply.error.message); return; }
      setSnapshot(next);
      setDraft({ enabled: next.enabled, strategy: next.strategy, minPass: String(next.minPassCount ?? 1), modified: false,
        models: next.models.map(m => ({ toolchainId: m.toolchain_id, enabled: m.enabled, isDeciding: m.is_deciding,
          threshold: String(m.decision_threshold ?? ''), timeout: String(m.timeout_ms ?? '') })) });
      setCheck(reason === 'uncertain' ? reason : null);
      setChecked(reason === 'uncertain');
    });
  }, [canEdit, configId, run]);
  useEffect(() => { if (snapshot === null && check === null) read(); }, [snapshot, check, read]);

  const editing = canEdit && operation === null && check === null;
  const rows = draft?.models ?? [];
  const enabled = rows.filter(row => row.enabled);
  const deciding = enabled.filter(row => row.isDeciding);
  const primary = deciding[0] ?? enabled[0] ?? rows[0];
  const availableTools = snapshot?.toolchains.filter(available) ?? [];
  const nextTool = availableTools.find(tool => !rows.some(row => row.toolchainId === tool.id));
  const placeholder = !draft?.enabled && rows.length === 1 && !rows[0].toolchainId;
  const minPass = draft?.strategy === 'at_least_n' ? Number(draft.minPass) : null;
  const limit = draft?.enabled ? deciding.length : maxModels;
  const invalidN = minPass !== null && (!Number.isInteger(minPass) || minPass < 1 || minPass > limit);
  const modelCountError = draft?.enabled && !enabled.length ? '至少启用 1 个模型' : '';
  const minPassError = invalidN ? (limit ? `N 须为 1~${limit} 的整数` : '至少启用 1 个决定项') : '';
  const errors = [modelCountError, minPassError].filter(Boolean);
  const validated = rows.map((row, i) => {
    const id = row.toolchainId;
    const tool = snapshot?.toolchains.find(item => item.id === id);
    const prior = snapshot?.models.find(m => m.toolchain_id === id);
    // Disabled drafts may keep a missing reference, but cannot introduce one.
    const mustRun = draft?.enabled ? row.enabled : !prior;
    const thresholdText = row.threshold.trim();
    const timeoutText = row.timeout.trim();
    const threshold = thresholdText ? Number(thresholdText) : null;
    const timeout = timeoutText ? Number(timeoutText) : null;
    const model = { toolchain_id: id, enabled: row.enabled, is_deciding: row.isDeciding, decision_threshold: threshold, timeout_ms: timeout };
    if (placeholder) return { row, tool, model, selectionError: '', thresholdError: false, timeoutError: false, invalid: false };
    let selectionError = '';
    if (!id) selectionError = '请选择模型';
    else if (rows.some((other, j) => i !== j && other.toolchainId === id)) selectionError = '重复绑定了同一模型';
    else if (!tool && (mustRun || !prior || (row === primary && id !== snapshot?.toolchainId))) selectionError = '本地无此工具链';
    else if (mustRun && tool && !available(tool)) selectionError = tool.enabled ? '工具链不可用' : '模型已停用';
    const thresholdError = !isThreshold(threshold) || (threshold !== null && !/^(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?$/i.test(thresholdText));
    const timeoutError = timeout !== null && (!/^\d+$/.test(timeoutText) || !isTimeout(timeout)
      || (timeout > maxTimeoutMs && timeout !== prior?.timeout_ms));
    const messages = [selectionError, thresholdError && '阈值须为 0~1', timeoutError && '超时须为 1~600000 ms'].filter(Boolean);
    if (messages.length) errors.push(`第 ${i + 1} 行：${messages.join('、')}`);
    return { row, tool, model, selectionError, thresholdError, timeoutError, invalid: messages.length > 0 };
  });
  const canSave = editing && !!snapshot && !!draft && !errors.length;

  function change(patch: Partial<Draft>) {
    setDraft({ ...draft!, ...patch, modified: true });
    setError('');
  }
  function move(index: number, target: number) {
    const models = [...rows];
    [models[index], models[target]] = [models[target], models[index]];
    change({ models });
  }
  function close() {
    if (inFlight.current !== 'save') onClose(check === 'uncertain' && !checked, checked);
  }
  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canSave || !snapshot || !draft) return;
    void run('save', async active => {
      const models = placeholder ? [] : validated.map(item => item.model);
      const mirror = models.find(m => m.toolchain_id === primary?.toolchainId);
      const base = { config_id: configId, revision: snapshot.revision, enabled: draft.enabled,
        toolchain_id: mirror?.toolchain_id ?? null, timeout_ms: mirror?.timeout_ms ?? null };
      const threshold = mirror?.decision_threshold ?? null;
      const legacy = snapshot.legacy && draft.strategy === 'all_pass' && models.length <= 1
        && (!mirror || (mirror.enabled && mirror.is_deciding));
      const includeThreshold = !legacy || threshold !== snapshot.decisionThreshold;
      const reply = await invokeAiBinding('config.update_ai', { ...base,
        ...(includeThreshold && { decision_threshold: threshold }),
        ...(!legacy && { strategy: draft.strategy, min_pass_count: minPass, models }) });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG') setCheck('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setCheck('uncertain');
        return;
      }
      const value = dictionary(reply.value);
      const saved = readBinding(value, configId);
      const matchesProjection = saved && saved.strategy === draft.strategy
        && saved.minPassCount === minPass && saved.models.length === models.length && models.every((m, i) => {
          const actual = saved.models[i];
          return actual.toolchain_id === m.toolchain_id && actual.enabled === m.enabled && actual.is_deciding === m.is_deciding
            && actual.decision_threshold === m.decision_threshold && actual.timeout_ms === m.timeout_ms;
        });
      if (!saved || typeof value?.changed !== 'boolean' || saved.enabled !== draft.enabled
        || saved.toolchainId !== base.toolchain_id || saved.timeoutMs !== base.timeout_ms
        || ((includeThreshold || 'decision_threshold' in value) && value.decision_threshold !== threshold)
        || (!legacy && (saved.legacy || saved.projected))
        || (legacy && !saved.legacy && 'is_legacy_projected' in value && saved.projected !== (base.toolchain_id !== null))
        || (!saved.legacy && !matchesProjection)) {
        setError(saved ? '后端未确认此配置的 AI 绑定保存结果。' : invalidBinding);
        setCheck('uncertain');
        return;
      }
      onSaved(value.changed);
    });
  }

  return <div className="modal-backdrop"><section className="user-modal config-ai-modal" role="dialog" aria-modal="true" aria-labelledby="config-ai-title">
    <header className="modal-heading"><h2 id="config-ai-title">AI 绑定</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit} noValidate>
      {error && <div className="error-banner" role="alert">{error}</div>}
      {operation === 'read' && <div role="status">正在读取 AI 绑定…</div>}
      {!canEdit && <div role="status">录音或 PLC 监听期间请等待硬件空闲。</div>}
      {check === 'stale' && <div role="status">配置或工具链已变化，请重新读取。</div>}
      {check === 'uncertain' && !checked && <div role="status">保存结果待核对，请读取已保存的 AI 绑定。</div>}
      {checked && <div role="status">以下为当前已保存的 AI 绑定。</div>}
      {draft && snapshot && <>
        <div className="config-ai-master">
          <label><input type="checkbox" name="enabled" checked={draft.enabled} disabled={!editing}
            onChange={e => change({ enabled: e.target.checked, models: e.target.checked && !rows.length ? [newModel('')] : rows })} />启用 AI 分析</label>
          {snapshot.projected && !draft.modified && <span role="status">已从旧版单模型配置兼容加载。</span>}
        </div>
        <section className="config-ai-section"><h3>决定项策略</h3>
          <div role="radiogroup" aria-label="决定项策略">
            {strategies.map(([strategy, label]) => <div key={strategy} className={draft.strategy === strategy ? 'selected' : ''}>
              <label><input type="radio" name="strategy" value={strategy} checked={draft.strategy === strategy}
                disabled={!editing || !draft.enabled} onChange={() => change({ strategy })} />{label}</label>
              {strategy === 'at_least_n' && draft.strategy === strategy && <div>
                <label>N =
                  <input type="number" name="min_pass_count" aria-label="最少通过数量" min={1} max={limit} value={draft.minPass}
                    disabled={!editing || !draft.enabled} className={invalidN ? 'invalid' : ''} aria-invalid={invalidN}
                    aria-describedby={invalidN ? 'config-ai-min-error' : undefined}
                    onChange={e => change({ minPass: e.target.value })} /> / {deciding.length}</label>
                {minPassError && <small id="config-ai-min-error" className="sub-error">{minPassError}</small>}
              </div>}
            </div>)}
          </div>
          {draft.enabled && enabled.length > 0 && !deciding.length && <div role="status">当前无决定项模型（仅参考，不参与 NG 判定）。</div>}
        </section>
        <section className="config-ai-section">
          <div className="config-ai-list-heading"><h3>AI 模型列表</h3>
            <span className="config-ai-badge">共 {rows.length} 个 · 启用 {enabled.length} · 决定项 {deciding.length}</span>
            {modelCountError && <small className="sub-error">{modelCountError}</small>}
            <button type="button" className="secondary compact"
              disabled={!editing || !draft.enabled || !nextTool || rows.length >= maxModels || rows.length >= availableTools.length}
              onClick={() => change({ models: [...rows, newModel(nextTool!.id)] })}>+ 添加模型</button>
          </div>
          <div className="config-ai-scroll"><table aria-label="多 AI 模型绑定列表">
            <thead><tr>{['顺序', '启用', 'AI 模型', '决定项', '阈值 (0~1)', '超时 (ms)', '操作'].map(label => <th key={label} scope="col">{label}</th>)}</tr></thead>
            <tbody>{validated.map(({ row, tool, selectionError, thresholdError, timeoutError, invalid }, i) => {
              const suffix = i ? `_${i}` : '';
              const update = (patch: Partial<DraftModel>) => change({ models: rows.map((m, index) => i === index ? { ...m, ...patch } : m) });
              return <tr key={i} data-testid={`config-ai-row-${i}`} className={`${row.enabled ? '' : 'row-disabled'}${invalid ? ' row-error' : ''}`}>
                <td><div className="config-ai-order">{i + 1}
                  <button type="button" className="secondary compact" title="上移" disabled={!editing || i === 0} onClick={() => move(i, i - 1)}>↑</button>
                  <button type="button" className="secondary compact" title="下移" disabled={!editing || i === rows.length - 1} onClick={() => move(i, i + 1)}>↓</button>
                </div></td>
                <td><input type="checkbox" name={`model_enabled_${i}`} aria-label={`启用第 ${i + 1} 个模型`} checked={row.enabled}
                  disabled={!editing} onChange={e => update({ enabled: e.target.checked })} /></td>
                <td><select name={`toolchain_id${suffix}`} data-testid={`config-ai-toolchain-${i}`} aria-label={`AI 模型 ${i + 1}`}
                  value={row.toolchainId} disabled={!editing} className={selectionError ? 'invalid' : ''} aria-invalid={!!selectionError}
                  onChange={e => update({ toolchainId: e.target.value })}>
                  <option value="">未选择</option>
                  {row.toolchainId && !tool && <option value={row.toolchainId} disabled>{row.toolchainId}（本地无此工具链）</option>}
                  {snapshot.toolchains.map(item => <option key={item.id} value={item.id} disabled={!available(item)}>
                    {item.name || item.id}{item.version && ` · ${item.version}`}{item.enabled ? '' : '（已停用）'}</option>)}
                </select>
                  {tool && <small>{supportedMode(tool.mode) ? modeLabels[tool.mode] : '不支持的运行方式'} · 默认阈值 {tool.defaultThreshold} · 默认超时 {tool.defaultTimeoutMs ?? '-'} ms</small>}
                  {selectionError && <small className="sub-error">{selectionError}</small>}
                </td>
                <td><label><input type="checkbox" name={`is_deciding_${i}`} checked={row.isDeciding} disabled={!editing}
                  onChange={e => update({ isDeciding: e.target.checked })} />
                  <span className={`config-ai-badge${row.isDeciding ? '' : ' advisory'}`}>{row.isDeciding ? '决定项' : '仅参考'}</span></label></td>
                <td><input name={`decision_threshold${suffix}`} data-testid={`config-ai-threshold-${i}`} aria-label={`判定阈值 ${i + 1}`}
                  inputMode="decimal" value={row.threshold} disabled={!editing} placeholder="默认" className={thresholdError ? 'invalid' : ''}
                  aria-invalid={thresholdError} onChange={e => update({ threshold: e.target.value })} />
                  {thresholdError && <small className="sub-error">须为 0~1</small>}</td>
                <td><input name={`timeout_ms${suffix}`} data-testid={`config-ai-timeout-${i}`} aria-label={`超时 (ms) ${i + 1}`}
                  inputMode="numeric" value={row.timeout} disabled={!editing} placeholder="默认" className={timeoutError ? 'invalid' : ''}
                  aria-invalid={timeoutError} onChange={e => update({ timeout: e.target.value })} />
                  {timeoutError && <small className="sub-error">1~600000</small>}</td>
                <td><button type="button" className="secondary compact" disabled={!editing}
                  onClick={() => change({ models: rows.filter((_, index) => index !== i) })}>移除</button></td>
              </tr>;
            })}</tbody>
          </table></div>
        </section>
        {editing && errors.length > 0 && <div id="cfgValidationSummary" role="alert" className="error-banner">无法保存 AI 绑定：{errors.join('；')}</div>}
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
