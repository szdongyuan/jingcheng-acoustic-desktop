import { useEffect, useMemo, useRef, useState, type FormEvent, type MutableRefObject } from 'react';
import { dictionary } from './analysisData';
import { AiDatasetEvalTab, datasetEvalTransport } from './AiDatasetEvalTab';
import { useDatasetExportSession, type DatasetExportSession } from './AiDatasetExportView';
import { newToolchainDraft, readToolchainStatus, toolchainRecipe, type ToolchainDraft, type ToolchainStatus } from './aiRegistryData';
import { errorMessage, invoke, invokeAiRegistry } from './backend';
import { isWaitingForPlcFinish, type DevelopFactory } from './developFactory';
import './DevelopManagementPages.css';

type Toolchain = {
  toolchain_id: string; display_name: string; version: unknown; protocol_version: unknown;
  execution_mode: unknown; default_timeout_ms: unknown; enabled: unknown;
  created_time: unknown; updated_time: unknown;
};
type ToolchainPage = { toolchains: Toolchain[]; total: number; page: number; page_size: number };
type Editor = { draft: ToolchainDraft; saved: ToolchainStatus | null };
type Operation = 'save' | 'delete' | 'pick' | 'check';
type Confirmation = { kind: 'discard'; proceed: () => void } | { kind: 'delete'; target: ToolchainStatus };
type ReplyError = { code: string; message: string; requestMayHaveBeenSent: boolean };

function display(value: unknown): string {
  if (value === null || value === undefined || value === '') return '—';
  return typeof value === 'object' ? JSON.stringify(value) : String(value);
}

function AiFactoryLockBanner({ factory, controlsEnabled, onOpenPlcHardware }: {
  factory?: DevelopFactory; controlsEnabled: boolean; onOpenPlcHardware?: () => void;
}) {
  const view = factory?.view;
  const snapshot = view?.snapshot;
  let message = '当前 PLC 自动检测已开启，AI 工具链已锁定为只读；请在 PLC硬件 中断开连接后编辑。';
  let action: 'disarm' | 'recheck' | undefined;
  let canDisarm = false;
  if (view?.command || snapshot?.phase === 'preparing' || snapshot?.phase === 'disarming') {
    message = '当前 PLC 连接状态正在切换，AI 工具链已暂时锁定。';
    if (snapshot?.armId != null) action = 'disarm';
  } else if (view && !view.confirmed) {
    message = '当前 PLC 检测状态待核对，AI 工具链已暂时锁定。';
    action = 'recheck';
  } else if (snapshot?.armId != null) {
    action = 'disarm';
    canDisarm = snapshot.canDisarm;
    const connectionLabel = factory?.label ? `（${factory.label}）` : '';
    message = canDisarm ? `当前 PLC 自动检测已开启${connectionLabel}，AI 工具链已锁定为只读；断开连接后可编辑。`
      : isWaitingForPlcFinish(snapshot.stations) ? '当前工位正在等待 PLC 复位完成位，AI 工具链已锁定；完成回传后可断开连接。'
        : '当前工位正在执行录音、分析或结果回传，AI 工具链已锁定；结束后可断开连接。';
  }
  return <div className="develop-config-lock-banner develop-lock-banner" data-testid="ai-factory-lock-banner" role="status">
    <p>{message}</p>
    {(action || onOpenPlcHardware) && <div className="develop-management-actions">
      {action === 'disarm' && <button type="button" className="secondary compact" data-testid="ai-factory-disarm"
        disabled={!controlsEnabled || !canDisarm} onClick={factory?.disarm}>断开连接</button>}
      {action === 'recheck' && <button type="button" className="secondary compact" disabled={!controlsEnabled}
        onClick={() => void factory?.refresh()}>核对 PLC 状态</button>}
      {onOpenPlcHardware && <button type="button" className="secondary compact" data-testid="ai-goto-plc"
        disabled={!controlsEnabled} onClick={onOpenPlcHardware}>前往 PLC硬件</button>}
    </div>}
    {view?.commandError && <p className="statistics-error" role="alert">{view.commandError}</p>}
  </div>;
}

export function AiPage({ canManage = false, canWrite = false, datasetEvalSupported = false, canDatasetEval = false, captureActive = false,
  factoryLocked = false, developFactory, controlsEnabled = true, onOpenPlcHardware,
  exportSession, leaveGuard, onDialogChange, onUncertain }: {
  canManage?: boolean;
  canWrite?: boolean;
  datasetEvalSupported?: boolean;
  canDatasetEval?: boolean;
  captureActive?: boolean;
  factoryLocked?: boolean;
  developFactory?: DevelopFactory;
  controlsEnabled?: boolean;
  onOpenPlcHardware?: () => void;
  exportSession?: DatasetExportSession;
  leaveGuard?: MutableRefObject<((proceed: () => void) => void) | null>;
  onDialogChange?: (open: boolean) => void;
  onUncertain?: () => void;
} = {}) {
  const [activeWorkspace, setActiveWorkspace] = useState<'toolchain' | 'dataset'>('toolchain');
  const showDataset = datasetEvalSupported && activeWorkspace === 'dataset';
  const ownsExportSession = exportSession === undefined;
  const localExportScope = useMemo(() => ({}), [ownsExportSession]);
  const localExportSession = useDatasetExportSession(ownsExportSession && datasetEvalSupported && canDatasetEval, datasetEvalTransport, localExportScope);
  const [rows, setRows] = useState<Toolchain[]>([]);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const [page, setPage] = useState(1);
  const [total, setTotal] = useState(0);
  const [pageSize, setPageSize] = useState(50);
  const [revision, setRevision] = useState(0);
  const [detailRevision, setDetailRevision] = useState(0);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [editor, setEditor] = useState<Editor | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState('');
  const [notice, setNotice] = useState('');
  const [operation, setOperation] = useState<Operation | null>(null);
  const [confirmation, setConfirmation] = useState<Confirmation | null>(null);
  const [verification, setVerification] = useState<{ id: string; uncertain: boolean } | null>(null);
  const inFlight = useRef(false);
  const lifetime = useRef(0);
  const detailForId = useRef<string | null>(null);

  useEffect(() => {
    let active = true;
    setLoading(true); setError('');
    invoke<ToolchainPage>('ai.list_toolchains', { page, page_size: 50 }).then(value => {
      if (!active) return;
      setRows(value.toolchains); setTotal(value.total); setPageSize(value.page_size);
      setSelectedId(previous => previous ?? value.toolchains[0]?.toolchain_id ?? null);
    }).catch(err => { if (active) { setRows([]); setTotal(0); setError(errorMessage(err)); } })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [page, revision]);

  useEffect(() => {
    if (!canManage) {
      detailForId.current = null;
      setEditor(null); setCreating(false); setDetailLoading(false); setOperation(null);
      setConfirmation(null); setVerification(null); setDetailError(''); setNotice('');
      return;
    }
    if (creating || selectedId === null) {
      detailForId.current = null;
      if (!creating && selectedId === null) setEditor(prev => (prev === null ? prev : null));
      setDetailLoading(false);
      return;
    }
    let active = true;
    if (detailForId.current !== selectedId) setDetailLoading(true);
    setDetailError('');
    void invokeAiRegistry('ai.toolchain_status', { toolchain_id: selectedId }).then(reply => {
      if (!active) return;
      const saved = reply.ok ? readToolchainStatus(reply.value, selectedId) : null;
      detailForId.current = selectedId;
      setEditor(saved ? { draft: saved.draft, saved } : null);
      if (!saved) setDetailError(reply.ok ? '无法确认工具链详情。' : reply.error.message);
      setDetailLoading(false);
    });
    return () => { active = false; };
  }, [canManage, creating, selectedId, detailRevision]);

  useEffect(() => () => { lifetime.current += 1; }, [canManage]);
  const pages = Math.max(1, Math.ceil(total / (pageSize || 50)));
  const busy = operation !== null;
  const dirty = editor !== null && (editor.saved === null || JSON.stringify(editor.draft) !== JSON.stringify(editor.saved.draft));
  const navLocked = canManage && (busy || confirmation !== null);
  useEffect(() => {
    if (navLocked) onDialogChange?.(true);
    return () => { if (navLocked) onDialogChange?.(false); };
  }, [navLocked, onDialogChange]);

  const writable = canManage && canWrite && !busy && verification === null;
  const otherRow = (id: string) => rows.find(row => row.toolchain_id !== id)?.toolchain_id ?? null;
  const editField = <K extends keyof ToolchainDraft>(field: K, value: ToolchainDraft[K]) => {
    if (!writable) return;
    setEditor(previous => previous ? { ...previous, draft: { ...previous.draft, [field]: value } } : null);
  };

  function changeSelection(id: string | null) {
    if (id === null) setEditor(null);
    setCreating(false); setSelectedId(id);
    setVerification(null); setDetailError(''); setNotice('');
  }

  function discardThen(proceed: () => void) {
    if (inFlight.current) return;
    if (dirty) setConfirmation({ kind: 'discard', proceed });
    else proceed();
  }
  const discardThenRef = useRef(discardThen);
  discardThenRef.current = discardThen;
  useEffect(() => {
    if (!leaveGuard) return;
    leaveGuard.current = proceed => discardThenRef.current(proceed);
    return () => { leaveGuard.current = null; };
  }, [leaveGuard]);

  function refresh() {
    discardThen(() => {
      changeSelection(creating ? rows[0]?.toolchain_id ?? null : selectedId);
      setRevision(value => value + 1);
      setDetailRevision(value => value + 1);
    });
  }

  function changePage(nextPage: number) {
    discardThen(() => { changeSelection(null); setPage(nextPage); });
  }

  function create() {
    if (!writable || loading || creating) return;
    discardThen(() => {
      setCreating(true); setEditor({ saved: null, draft: newToolchainDraft() });
      setDetailError(''); setNotice('');
    });
  }

  function cancelDraft() {
    discardThen(() => {
      if (creating) changeSelection(selectedId ?? rows[0]?.toolchain_id ?? null);
      else if (editor?.saved) {
        setEditor({ draft: editor.saved.draft, saved: editor.saved });
        setDetailError(''); setNotice('');
      }
    });
  }

  async function perform(kind: Operation, run: (active: () => boolean) => Promise<void>) {
    if (inFlight.current || !canManage) return;
    inFlight.current = true;
    const attempt = lifetime.current;
    const active = () => attempt === lifetime.current;
    setOperation(kind); setDetailError(''); setNotice('');
    try { await run(active); }
    finally {
      inFlight.current = false;
      if (active()) setOperation(null);
    }
  }

  function writeFailed(id: string, failure?: ReplyError) {
    const uncertain = !failure || failure.code === 'COMMIT_UNCERTAIN' || failure.requestMayHaveBeenSent;
    const stale = !!failure && ['STALE_AI_TOOLCHAIN', 'AI_TOOLCHAIN_EXISTS', 'AI_TOOLCHAIN_NOT_FOUND'].includes(failure.code);
    if (uncertain || stale) setVerification({ id, uncertain });
    if (uncertain) onUncertain?.();
    setDetailError(failure?.message ?? '操作回执不完整，请核对工具链。');
  }

  function adopt(saved: ToolchainStatus) {
    setSelectedId(saved.draft.toolchain_id);
    setCreating(false); setEditor({ draft: saved.draft, saved }); setVerification(null);
  }

  function save(event: FormEvent) {
    event.preventDefault();
    if (!writable || !editor || !dirty || detailLoading) return;
    const { draft, saved } = editor;
    let recipe;
    try { recipe = toolchainRecipe(draft, saved?.draft.toolchain_id); }
    catch (err) { setDetailError(errorMessage(err)); return; }
    void perform('save', async active => {
      const reply = await invokeAiRegistry('ai.save_toolchain', {
        toolchain_id: saved?.draft.toolchain_id ?? null, revision: saved?.revision ?? null, toolchain: recipe,
      });
      if (!active()) return;
      const next = reply.ok ? readToolchainStatus(reply.value, recipe.toolchain_id) : null;
      if (!next) { writeFailed(recipe.toolchain_id, reply.ok ? undefined : reply.error); return; }
      adopt(next);
      setNotice('AI 工具链已保存。');
      setRevision(value => value + 1);
    });
  }

  function remove(target: ToolchainStatus) {
    setConfirmation(null);
    if (!writable || editor?.saved !== target || detailLoading || dirty) return;
    const id = target.draft.toolchain_id;
    void perform('delete', async active => {
      const reply = await invokeAiRegistry('ai.delete_toolchain', { toolchain_id: id, revision: target.revision });
      if (!active()) return;
      const receipt = reply.ok ? dictionary(reply.value) : null;
      if (receipt?.deleted !== true || receipt.linked_count !== target.linkedCount) {
        writeFailed(id, reply.ok ? undefined : reply.error);
        return;
      }
      changeSelection(otherRow(id));
      setNotice(target.linkedCount > 0 ? '已删除工具链并解除相关配置的 AI 绑定。' : '已删除 AI 工具链。');
      setRevision(value => value + 1);
    });
  }

  function checkSaved() {
    if (!verification) return;
    const { id } = verification;
    void perform('check', async active => {
      const reply = await invokeAiRegistry('ai.toolchain_status', { toolchain_id: id });
      if (!active()) return;
      if (!reply.ok && reply.error.code === 'AI_TOOLCHAIN_NOT_FOUND') {
        changeSelection(otherRow(id));
        setNotice('当前登记中没有该工具链。');
        setRevision(value => value + 1);
        return;
      }
      const saved = reply.ok ? readToolchainStatus(reply.value, id) : null;
      if (!saved) { setDetailError(reply.ok ? '无法确认当前登记。' : reply.error.message); return; }
      adopt(saved);
      setNotice('已核对工具链的当前登记。');
      setRevision(value => value + 1);
    });
  }

  function pickPackage() {
    if (!writable || !editor || detailLoading) return;
    void perform('pick', async active => {
      const reply = await invokeAiRegistry('ai.pick_package_dir');
      if (!active()) return;
      if (!reply.ok) { setDetailError(reply.error.message); return; }
      const selection = dictionary(reply.value);
      if (selection?.canceled === true) return;
      if (selection?.canceled !== false || typeof selection.package_dir !== 'string' || !selection.package_dir.trim()) {
        setDetailError('无法确认选择的 AI 包目录。'); return;
      }
      const package_dir = selection.package_dir;
      setEditor(previous => previous ? { ...previous, draft: { ...previous.draft, package_dir } } : null);
    });
  }

  const current = rows.find(row => row.toolchain_id === selectedId);
  const fields: [string, unknown][] = current ? [
    ['启用状态', current.enabled], ['工具链 ID', current.toolchain_id], ['显示名称', current.display_name], ['版本', current.version],
    ['默认超时（ms）', current.default_timeout_ms], ['执行模式', current.execution_mode], ['协议版本', current.protocol_version],
  ] : [];
  const draft = editor?.draft;
  const lockSelection = loading || busy || confirmation !== null || verification !== null;
  const disabled = !writable || detailLoading || confirmation !== null;

  return <>
    <section className="panel develop-ai-page" aria-labelledby="ai-management-heading" inert={confirmation !== null}>
      <div className="section-title">
        <h2 id="ai-management-heading">AI管理</h2>
        {datasetEvalSupported && <>
          <div className="ai-eval-top-tabs" role="group" aria-label="AI管理工作区">
            <button type="button" className="secondary compact" aria-pressed={!showDataset} onClick={() => setActiveWorkspace('toolchain')}>工具链管理</button>
            <button type="button" className="secondary compact" aria-pressed={showDataset} disabled={navLocked} onClick={() => {
              if (showDataset) return;
              discardThen(() => {
                if (dirty) {
                  if (creating) changeSelection(selectedId ?? rows[0]?.toolchain_id ?? null);
                  else if (editor?.saved) setEditor({ draft: editor.saved.draft, saved: editor.saved });
                }
                setActiveWorkspace('dataset');
              });
            }}>测试集推理</button>
          </div>
          <span className="ai-eval-badge ai-eval-offline">测试集评估 · 不写入产线数据库</span>
        </>}
        {!showDataset && (error || notice) && <div className="develop-ai-header-notices">
          {error && <span className="error-banner inline-banner" role="alert">读取 AI 工具链失败：{error}{' '}
            <button type="button" className="secondary compact" disabled={lockSelection} onClick={refresh}>重新读取</button>
          </span>}
          {notice && <span className="success-banner inline-banner" role="status">{notice}</span>}
        </div>}
      </div>
      {!showDataset && factoryLocked && <AiFactoryLockBanner factory={developFactory} controlsEnabled={controlsEnabled}
        onOpenPlcHardware={onOpenPlcHardware} />}
      {showDataset ? <AiDatasetEvalTab canDatasetEval={canDatasetEval} captureActive={captureActive} exportSession={exportSession ?? localExportSession} /> : <div className="develop-ai-layout">
      <div className="develop-ai-sidebar">
        <div className="develop-management-actions">
          <button className="primary" disabled={!writable || lockSelection || creating} onClick={create}>新建</button>
          <button className="secondary develop-danger" disabled={disabled || !editor?.saved || dirty || loading}
            onClick={() => { if (editor?.saved && !disabled && !dirty) setConfirmation({ kind: 'delete', target: editor.saved }); }}>删除</button>
        </div>
        <div className="develop-ai-list" aria-label="AI 工具链">
          {canManage && creating && <div className="develop-ai-list-item selected">
            <strong>{draft?.display_name || '未命名工具链'}</strong><small>未保存</small>
          </div>}
          {rows.map(row => <button key={row.toolchain_id} disabled={lockSelection}
            type="button" aria-pressed={!creating && selectedId === row.toolchain_id}
            className={'develop-ai-list-item' + (!creating && selectedId === row.toolchain_id ? ' selected' : '')}
            onClick={() => { if (creating || selectedId !== row.toolchain_id) discardThen(() => changeSelection(row.toolchain_id)); }}>
            <strong>{row.display_name || row.toolchain_id} ({display(row.version)})</strong>
            <small>{row.toolchain_id}{row.enabled === false || row.enabled === 0 ? ' · 已停用' : ''}</small>
          </button>)}
          {loading && !rows.length && <div className="list-empty">正在读取工具链…</div>}
        </div>
        {(pages > 1 || page > 1) && <div className="develop-management-pagination">
          <button className="secondary compact" disabled={lockSelection || page <= 1} onClick={() => changePage(page - 1)}>上一页</button>
          <span>{page} / {pages}</span>
          <button className="secondary compact" disabled={lockSelection || page >= pages} onClick={() => changePage(page + 1)}>下一页</button>
        </div>}
      </div>
      <section className="develop-ai-detail" aria-label="工具链详情">
        {canManage && !draft && detailError && <p className="error-banner" role="alert">{detailError}</p>}
        {canManage && draft ? <form onSubmit={save} data-testid="ai-toolchain-editor" className="develop-ai-editor" data-busy={detailLoading ? 'true' : undefined}>
          <fieldset className="develop-ai-form" disabled={disabled}>
            <span>状态</span>
            <label className="develop-ai-enabled"><input name="enabled" type="checkbox" checked={draft.enabled} onChange={event => editField('enabled', event.target.checked)} />启用</label>
            <label>显示名称<input name="display_name" required value={draft.display_name} onChange={event => editField('display_name', event.target.value)} /></label>
            <label>版本<input name="version" value={draft.version} onChange={event => editField('version', event.target.value)} /></label>
            <label>入口命令<textarea name="entrypoint" rows={2} required value={draft.entrypoint} onChange={event => editField('entrypoint', event.target.value)} /></label>
            <label htmlFor="toolchain-package-dir">AI 包目录</label>
            <div className="develop-inline-field">
              <input id="toolchain-package-dir" name="package_dir" required value={draft.package_dir} onChange={event => editField('package_dir', event.target.value)} />
              <button className="secondary" type="button" onClick={pickPackage}>浏览</button>
            </div>
            <label htmlFor="toolchain-timeout">默认超时</label>
            <div className="develop-inline-field develop-ai-timeout">
              <input id="toolchain-timeout" name="default_timeout_ms" type="number" min="1" max="2147483647" required value={draft.default_timeout_ms} onChange={event => editField('default_timeout_ms', event.target.value)} />
              <span>ms</span>
            </div>
            <label>执行模式<select name="execution_mode" value={draft.execution_mode} onChange={event => editField('execution_mode', event.target.value)}>
              {!['oneshot_process', 'resident_process'].includes(draft.execution_mode) && <option value={draft.execution_mode}>请选择</option>}
              <option value="resident_process">常驻进程</option><option value="oneshot_process">单次进程</option>
            </select></label>
            <label>合格分数阈值（可选）<input name="decision_threshold" inputMode="decimal" placeholder="留空使用 AI 返回阈值"
              value={draft.decision_threshold} onChange={event => editField('decision_threshold', event.target.value)} aria-describedby="toolchain-threshold-guide" /></label>
            <p id="toolchain-threshold-guide" className="develop-form-hint">范围 0–1，分数达到阈值时判定合格。</p>
            <label>参数（JSON）<textarea name="params_json" rows={4} value={draft.params_json} onChange={event => editField('params_json', event.target.value)} /></label>
            <label>描述<textarea name="description" rows={2} value={draft.description} onChange={event => editField('description', event.target.value)} /></label>
            <details className="develop-ai-identifiers"><summary>工具链标识</summary>
              <label>工具链 ID<input name="toolchain_id" required readOnly={!creating} value={draft.toolchain_id} onChange={event => editField('toolchain_id', event.target.value)} /></label>
            </details>
          </fieldset>
          <div className="develop-management-actions develop-ai-save">
            <div className="develop-ai-save-status">
              {detailError && <span className="error-banner inline-banner" role="alert">{detailError}</span>}
              {!canWrite && <span className="disabled-hint inline-pill-hint">录音或 PLC 监听期间，编辑暂不可用。</span>}
              {verification && <span className="hardware-warning inline-banner" role="status">
                {verification.uncertain ? '操作结果尚未确认。' : '工具链已变化。'}{' '}
                <button type="button" className="link-button" disabled={busy} onClick={checkSaved}>核对工具链</button>
              </span>}
            </div>
            {dirty && <button className="secondary" type="button" disabled={busy || verification !== null} onClick={cancelDraft}>取消编辑</button>}
            <button className="primary" type="submit" disabled={disabled || !dirty}>{operation === 'save' ? '正在保存…' : '保存'}</button>
          </div>
        </form> : current && !loading && !detailLoading ? <div className="ai-fields">
          {fields.map(([label, value]) => <div className="ai-field" key={label}><span>{label}</span><strong title={display(value)}>{display(value)}</strong></div>)}
        </div> : !error && <div className="detail-empty">{loading || detailLoading ? '正在读取工具链…'
          : page > 1 ? '本页暂无工具链，请返回上一页' : canManage ? '暂无 AI 工具链，请点击「新建」创建' : '暂无 AI 工具链'}</div>}
      </section>
      </div>}
    </section>
    {canManage && confirmation && <div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="ai-confirm-title">
      <header className="modal-heading"><h2 id="ai-confirm-title">{confirmation.kind === 'delete' ? '删除 AI 工具链' : '放弃未保存的修改'}</h2></header>
      <div className="user-form">
        {confirmation.kind === 'delete' && <p className="confirm-copy">
          {confirmation.target.draft.display_name || confirmation.target.draft.toolchain_id}
          {confirmation.target.linkedCount > 0 ? ' 已关联 ' + confirmation.target.linkedCount + ' 个配置。删除会清除这些绑定。' : ' 将从本机工具链登记中删除。'}
        </p>}
        <div className="modal-actions">
          <button type="button" className="secondary" autoFocus onClick={() => setConfirmation(null)}>取消</button>
          {confirmation.kind === 'delete' ? <button type="button" className="primary" disabled={!writable} onClick={() => remove(confirmation.target)}>确认删除</button>
            : <button type="button" className="primary" onClick={() => { setConfirmation(null); confirmation.proceed(); }}>放弃修改</button>}
        </div>
      </div>
    </section></div>}
  </>;
}
