import { useEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeConfigPackage } from './backend';

type ConfigAction = 'create' | 'overwrite' | 'keep';
type AiAction = 'reuse' | 'install' | 'clear';
type ReadReason = 'stale' | 'uncertain';
type Operation = 'choose' | 'read' | 'apply';

type Preview = {
  token: string;
  fileName: string;
  configName: string;
  configId: string | null;
  revision: string;
  contents: { config: true; golden_samples: boolean; ai_toolchain: boolean; ai_package: boolean };
  aiToolchainId: string | null;
  reusableAi: boolean;
  installableAi: boolean;
  aiConflict: boolean;
  aiProgramFiles: number;
  aiLinkedCount: number;
  retryForbidden: boolean;
  warnings: string[];
};

export type ImportedPackage = {
  status: 'created' | 'overwritten' | 'kept_existing';
  configId: string;
  warnings: string[];
  aiBindingStatus?: 'installed_toolchain' | 'replaced_toolchain';
};

function exactConfigId(value: unknown): value is string {
  return typeof value === 'string' && /^[1-9]\d{0,18}$/.test(value) && BigInt(value) <= 9_223_372_036_854_775_807n;
}

function nonempty(value: unknown): value is string {
  return typeof value === 'string' && value.trim() !== '';
}

function messages(value: unknown): value is string[] {
  return Array.isArray(value) && value.every(line => typeof line === 'string');
}

function readPreview(value: unknown, token?: string): Preview | null {
  const source = dictionary(value);
  const contents = dictionary(source?.contents);
  const programFiles = source?.ai_program_files === undefined ? 0 : source.ai_program_files;
  const linkedCount = source?.ai_linked_count === undefined ? 0 : source.ai_linked_count;
  if (!source || !nonempty(source.token) || (token !== undefined && source.token !== token)
    || !nonempty(source.file_name) || !nonempty(source.config_name) || !nonempty(source.revision)
    || (source.config_id !== null && !exactConfigId(source.config_id))
    || !contents || contents.config !== true || typeof contents.golden_samples !== 'boolean'
    || typeof contents.ai_toolchain !== 'boolean' || typeof contents.ai_package !== 'boolean'
    || (source.ai_toolchain_id !== null && !nonempty(source.ai_toolchain_id))
    || typeof source.reusable_ai !== 'boolean' || (source.reusable_ai && source.ai_toolchain_id === null)
    || (source.installable_ai !== undefined && typeof source.installable_ai !== 'boolean')
    || (source.ai_conflict !== undefined && typeof source.ai_conflict !== 'boolean')
    || typeof programFiles !== 'number' || !Number.isSafeInteger(programFiles) || programFiles < 0
    || typeof linkedCount !== 'number' || !Number.isSafeInteger(linkedCount) || linkedCount < 0
    || (source.ai_conflict === true && !source.ai_toolchain_id) || (linkedCount > 0 && !source.ai_toolchain_id)
    || (source.installable_ai === true && (!contents.ai_package || !contents.ai_toolchain || !source.ai_toolchain_id || programFiles === 0))
    || !messages(source.warnings)) return null;
  return {
    token: source.token, fileName: source.file_name, configName: source.config_name,
    configId: source.config_id, revision: source.revision,
    contents: { config: true, golden_samples: contents.golden_samples, ai_toolchain: contents.ai_toolchain, ai_package: contents.ai_package },
    aiToolchainId: source.ai_toolchain_id, reusableAi: source.reusable_ai, installableAi: source.installable_ai === true,
    aiConflict: source.ai_conflict === true, aiProgramFiles: programFiles, aiLinkedCount: linkedCount,
    retryForbidden: source.retry_forbidden === true, warnings: source.warnings,
  };
}

function readResult(value: unknown, preview: Preview, action: ConfigAction, aiAction: AiAction): ImportedPackage | null {
  const result = dictionary(value);
  const expected = action === 'create' ? 'created' : action === 'overwrite' ? 'overwritten' : 'kept_existing';
  const installStatus = preview.aiConflict ? 'replaced_toolchain' : 'installed_toolchain';
  if (!result || result.status !== expected || !exactConfigId(result.config_id) || result.config_name !== preview.configName
    || (action !== 'create' && result.config_id !== preview.configId) || !nonempty(result.ai_binding_status)
    || (aiAction === 'install' && result.ai_binding_status !== installStatus)
    || (aiAction !== 'install' && ['installed_toolchain', 'replaced_toolchain'].includes(result.ai_binding_status))
    || !messages(result.warnings)) return null;
  return { status: expected, configId: result.config_id, warnings: result.warnings,
    aiBindingStatus: aiAction === 'install' ? installStatus : undefined };
}

function release(token: string | null) {
  if (token !== null) void invokeConfigPackage('config.package_release', { token });
}

export function ConfigPackageImportDialog({ canEdit, aiPackageAvailable, isOverwriteBlocked, onClose, onImported }: {
  canEdit: boolean;
  aiPackageAvailable: boolean;
  isOverwriteBlocked: (configId: string) => boolean;
  onClose: (checkResult: boolean) => void;
  onImported: (result: ImportedPackage) => void;
}) {
  const [preview, setPreview] = useState<Preview | null>(null);
  const [configAction, setConfigAction] = useState<ConfigAction | null>(null);
  const [aiAction, setAiAction] = useState<AiAction | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [needsRead, setNeedsRead] = useState<ReadReason | null>(null);
  const [error, setError] = useState('');
  const [checkedCurrent, setCheckedCurrent] = useState(false);
  const packageToken = useRef<string | null>(null);
  const applyStatus = useRef<ReadReason | 'complete' | null>(null);
  const inFlight = useRef(false);
  const lifetime = useRef(0);

  useEffect(() => () => {
    lifetime.current += 1;
    release(packageToken.current);
    packageToken.current = null;
  }, []);

  function requireRead(reason: ReadReason | null) {
    applyStatus.current = reason;
    setNeedsRead(reason);
  }

  function showPreview(next: Preview, keepUncertainty = false) {
    const previous = packageToken.current;
    packageToken.current = next.token;
    if (previous !== next.token) release(previous);
    setPreview(next);
    setConfigAction(next.configId === null ? 'create' : null);
    if (!next.contents.ai_toolchain) setAiAction('clear');
    else if (next.reusableAi) setAiAction('reuse');
    else if (aiPackageAvailable && next.installableAi) setAiAction(next.aiConflict ? null : 'install');
    else setAiAction('clear');
    requireRead(next.retryForbidden || keepUncertainty ? 'uncertain' : null);
  }

  async function run(kind: Operation, perform: (active: () => boolean) => Promise<void>) {
    if (inFlight.current) return;
    const attempt = lifetime.current;
    const active = () => attempt === lifetime.current;
    inFlight.current = true;
    setOperation(kind);
    setError('');
    setCheckedCurrent(false);
    try { await perform(active); }
    finally {
      if (active()) { inFlight.current = false; setOperation(null); }
    }
  }

  function choose() {
    if (!canEdit || applyStatus.current === 'uncertain' || applyStatus.current === 'complete') return;
    void run('choose', async active => {
      const reply = await invokeConfigPackage('config.package_pick_import');
      const selection = reply.ok ? dictionary(reply.value) : null;
      const rawPackage = selection?.canceled === false ? dictionary(selection.package) : null;
      const next = readPreview(rawPackage);
      const token = nonempty(rawPackage?.token) ? rawPackage.token : null;
      if (!active()) { release(token); return; }
      if (!reply.ok) { setError(reply.error.message); return; }
      if (selection?.canceled === true) return;
      if (!next) {
        release(token);
        if (token !== packageToken.current) release(packageToken.current);
        packageToken.current = null;
        requireRead(null);
        setPreview(null);
        setError('后端未返回可用的配置包预览。');
        return;
      }
      showPreview(next);
    });
  }

  function readCurrent() {
    if (!canEdit || !preview || !needsRead) return;
    void run('read', async active => {
      const reply = await invokeConfigPackage('config.package_status', { token: preview.token });
      if (!active()) return;
      if (!reply.ok) { setError(reply.error.message); return; }
      const next = readPreview(reply.value, preview.token);
      if (!next || next.configName !== preview.configName) { setError('无法确认当前配置状态。'); return; }
      showPreview(next, needsRead === 'uncertain');
      setCheckedCurrent(true);
    });
  }

  const editing = canEdit && operation === null && needsRead === null;
  const requiresAiChoice = preview?.aiToolchainId != null && (configAction === 'create' || configAction === 'overwrite');
  const canInstall = aiPackageAvailable && preview?.installableAi === true;
  const requestedAi = requiresAiChoice ? aiAction : 'clear';
  const overwriteBlocked = preview?.configId != null && isOverwriteBlocked(preview.configId);
  const canApply = editing && preview !== null && configAction !== null && requestedAi !== null
    && (requestedAi !== 'install' || canInstall) && !(configAction === 'overwrite' && overwriteBlocked);

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canApply || applyStatus.current !== null) return;
    void run('apply', async active => {
      const reply = await invokeConfigPackage('config.package_apply', {
        token: preview.token, revision: preview.revision, action: configAction,
        ai_action: requestedAi,
      });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG') requireRead('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) requireRead('uncertain');
        return;
      }
      const result = readResult(reply.value, preview, configAction, requestedAi);
      if (!result) {
        requireRead('uncertain');
        setError('后端未确认配置包的导入结果。');
        return;
      }
      applyStatus.current = 'complete';
      onImported(result);
    });
  }

  const close = () => { if (!inFlight.current) onClose(applyStatus.current === 'uncertain'); };

  return <div className="modal-backdrop"><section className="user-modal config-import-modal" role="dialog" aria-modal="true" aria-labelledby="package-import-title">
    <header className="modal-heading"><h2 id="package-import-title">导入配置包</h2>
      <button type="button" aria-label="关闭" onClick={close} disabled={operation !== null}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {!canEdit && <p className="hardware-warning" role="status">录音状态或权限已变化，暂时无法导入。</p>}
      {error && <p className="error-banner" role="alert">{error}</p>}
      {needsRead === 'stale' && <p className="hardware-warning" role="status">配置已变化，请核对当前配置后再选择操作。</p>}
      {needsRead === 'uncertain' && <p className="hardware-warning" role="status">导入结果尚未确认。请核对配置列表和详情。</p>}
      {checkedCurrent && <p role="status">已读取当前配置状态。</p>}
      {operation === 'choose' && <p role="status">正在读取配置包…</p>}
      {operation === 'read' && <p role="status">正在核对配置…</p>}
      {operation === 'apply' && <p role="status">正在处理导入…</p>}
      <div className="record-actions">
        <button className="secondary" type="button" autoFocus disabled={!canEdit || operation !== null || needsRead === 'uncertain'} onClick={choose}>选择 .dy 文件</button>
        {needsRead && preview && <button className="secondary" type="button" disabled={!canEdit || operation !== null} onClick={readCurrent}>核对配置</button>}
      </div>
      {preview && <>
        <dl className="golden-meta">
          <dt>文件</dt><dd>{preview.fileName}</dd>
          <dt>配置名称</dt><dd>{preview.configName}</dd>
          <dt>黄金样本</dt><dd>{preview.contents.golden_samples ? '包含' : '未包含'}</dd>
          <dt>AI 工具链</dt><dd>{preview.contents.ai_toolchain ? '包含元数据' : '未包含元数据'}{preview.aiToolchainId ? ` · ${preview.aiToolchainId}` : ''}</dd>
          {preview.contents.ai_package && <><dt>随包 AI 程序</dt><dd>{preview.aiProgramFiles > 0 ? `${preview.aiProgramFiles} 个文件` : '包含程序文件'}</dd></>}
        </dl>
        {preview.warnings.length > 0 && <ul className="config-package-warnings">{preview.warnings.map((warning, index) => <li key={index}>{warning}</li>)}</ul>}
        {preview.configId !== null && <fieldset className="config-package-choices" disabled={!editing}>
          <legend>已有同名配置</legend>
          <label className="checkbox-label"><input type="radio" name="config-action" checked={configAction === 'keep'} onChange={() => setConfigAction('keep')} />保留已有配置</label>
          <label className="checkbox-label"><input type="radio" name="config-action" checked={configAction === 'overwrite'} disabled={overwriteBlocked}
            onChange={() => { if (!overwriteBlocked) setConfigAction('overwrite'); }} />覆盖已有配置</label>
        </fieldset>}
        {overwriteBlocked && <p className="hardware-warning" role="status">目标配置的保存结果待核对，请先重新读取配置再覆盖。</p>}
        {configAction === 'overwrite' && <p className="confirm-copy">覆盖后，同名配置的设置和样本绑定将以配置包为准。</p>}
        {requiresAiChoice && <fieldset className="config-package-choices" disabled={!editing}>
          <legend>AI 绑定</legend>
          <label className="checkbox-label"><input type="radio" name="ai-action" checked={aiAction === 'reuse'} disabled={!preview.reusableAi} onChange={() => setAiAction('reuse')} />使用本地 AI 工具链</label>
          {canInstall && <label className="checkbox-label"><input type="radio" name="ai-action" checked={aiAction === 'install'} onChange={() => setAiAction('install')} />{preview.aiConflict ? '覆盖本地 AI 工具链' : '安装随包 AI 工具链'}</label>}
          <label className="checkbox-label"><input type="radio" name="ai-action" checked={aiAction === 'clear'} onChange={() => setAiAction('clear')} />清除 AI 绑定</label>
          {canInstall && aiAction === 'install' && <p className="confirm-copy">{preview.aiConflict
            ? `同 ID 的本地工具链将被替换，目前有 ${preview.aiLinkedCount} 个配置关联该工具链。请确认随包程序的来源。`
            : `请确认随包程序的来源。安装后将登记为本配置的 AI 工具链。${preview.aiLinkedCount > 0 ? `已有 ${preview.aiLinkedCount} 个配置关联此 ID。` : ''}`}</p>}
          {!preview.reusableAi && !canInstall && <p>未找到可用的本地或随包 AI 工具链。</p>}
        </fieldset>}
      </>}
      <div className="modal-actions">
        <button className="secondary" type="button" disabled={operation !== null} onClick={close}>{needsRead === 'uncertain' ? '关闭并刷新' : '取消'}</button>
        <button className="primary" type="submit" disabled={!canApply}>{operation === 'apply' ? '正在导入…' : '确认导入'}</button>
      </div>
    </form>
  </section></div>;
}
