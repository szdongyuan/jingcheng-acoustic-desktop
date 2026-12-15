import { useEffect, useId, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { dictionary, finite } from './analysisData';
import { errorMessage, invokeArchiveAiInfer } from './backend';
import { isRunId } from './runId';
import './ArchiveAiInferenceDialog.css';

const channelOptions = {
  primary_acoustic: ['主声学通道（默认推荐）', '自动选取每条历史记录的第 1 路声学通道，排除振动通道。'],
  explicit_channel: ['按物理通道号指定（CH1–CH8）', '固定抽取指定的物理通道；缺少该通道时仅跳过该条。'],
  original_config: ['复用原配置推理通道', '沿用归档时的推理通道规则；缺少有效快照时回退到录音的第 1 路通道。'],
} as const;
type Channel = keyof typeof channelOptions;
const channels = Object.keys(channelOptions) as Channel[];
type Phase = 'running' | 'cancelling' | 'completed' | 'cancelled' | 'failed';
type Judgment = 'PASS' | 'FAIL' | null;
type Format = 'csv' | 'xlsx';
type Filter = 'all' | 'diff' | 'ok_to_ng' | 'ng_to_ok' | 'error';
type Monitor = { jobId: string } | { previousJobId: string | null; detail: string };
type FieldErrors = Partial<Record<'model' | 'threshold' | 'channel', string>>;
const phases = ['running', 'cancelling', 'completed', 'cancelled', 'failed'] as const;
const diffLabels = { same: '判定一致', ok_to_ng: '原 OK → 新 NG', ng_to_ok: '原 NG → 新 OK', unjudged_to_decided: '原未判定 → 新',
  skipped: '跳过', failed: '失败', cancelled: '已取消', pending: '待推理' } as const;
const statusLabels = { ok: '完成', skipped: '跳过', failed: '失败', cancelled: '已取消', pending: '待推理' } as const;
const headers = ['运行编号', 'SN', '产品型号', '使用通道', '原存档判定 / 原AI分', '新AI评分', '新AI标签', '对比变化', '状态 / 说明'];
const pageSize = 20;
const pollMs = 450;
const defaultThreshold = '模型内置 / 默认 0.50';
const malformed = '后端返回的 AI 批量推理数据无法核对。';
const channelNumbers = Array.from({ length: 8 }, (_, i) => i + 1);

function checked<T>(value: unknown, valid: (value: unknown) => value is T): T {
  if (!valid(value)) throw new Error(malformed);
  return value;
}
const text = (x: unknown): x is string => typeof x === 'string';
const nonempty = (x: unknown): x is string => text(x) && x.trim().length > 0;
const truth = (x: unknown): x is boolean => typeof x === 'boolean';
const count = (x: unknown): x is number => finite(x) && Number.isSafeInteger(x) && x >= 0;
const probability = (x: unknown): x is number => finite(x) && x >= 0 && x <= 1;
const judgment = (x: unknown): x is Judgment => x === null || x === 'PASS' || x === 'FAIL';
const channel = (x: unknown): x is Channel => text(x) && Object.hasOwn(channelOptions, x);
const phase = (x: unknown): x is Phase => phases.some(p => p === x);
const activePhase = (p: Phase) => p === 'running' || p === 'cancelling';
const nullable = <T,>(x: unknown, valid: (x: unknown) => x is T) => x === null ? null : checked(x, valid);
function record(value: unknown) {
  const data = dictionary(value);
  if (!data) throw new Error(malformed);
  return data;
}

function readToolchain(value: unknown) {
  const tool = record(value);
  return { id: checked(tool.toolchain_id, nonempty), name: checked(tool.display_name, text), enabled: checked(tool.enabled, truth),
    threshold: nullable(tool.default_threshold, probability), timeout: checked(tool.default_timeout_ms, count) };
}

function readJob(value: unknown) {
  const j = record(value);
  const status = checked(j.phase, phase);
  const total = checked(j.total_runs, count);
  const completed = checked(j.completed_runs, count);
  const mode = checked(j.channel_mode, channel);
  const explicit = nullable(j.explicit_channel, count);
  if (!total || completed > total || (mode === 'explicit_channel' && !channelNumbers.some(n => n === explicit))) throw new Error(malformed);
  return { id: checked(j.job_id, nonempty), phase: status, model: checked(j.toolchain_name, text), mode, explicit, total, completed,
    threshold: nullable(j.effective_threshold, probability), varies: checked(j.threshold_varies, truth), override: checked(j.threshold_is_override, truth),
    ok: checked(j.new_ok_count, count), ng: checked(j.new_ng_count, count), okToNg: checked(j.ok_to_ng_count, count), ngToOk: checked(j.ng_to_ok_count, count),
    skipped: checked(j.skipped_count, count), failed: checked(j.failed_count, count), cancelled: checked(j.cancelled_count, count),
    currentSn: nullable(j.current_sn, text), currentId: nullable(j.current_run_id, text), elapsed: checked(j.elapsed_ms, count),
    fatal: status === 'failed' ? checked(record(j.fatal_error).message, text) : null };
}
type Job = ReturnType<typeof readJob>;

function readRow(value: unknown) {
  const r = record(value);
  return { id: checked(r.run_id, isRunId), sn: checked(r.sn, text), model: checked(r.model, text), used: checked(r.used_channel_display, text),
    original: checked(r.original_judgment, judgment), originalScore: nullable(r.original_ai_score, finite), score: nullable(r.new_score, probability),
    threshold: nullable(r.effective_threshold, probability), verdict: checked(r.new_judgment, judgment), label: nullable(r.new_label, text),
    diff: checked(r.diff_kind, (x): x is keyof typeof diffLabels => text(x) && Object.hasOwn(diffLabels, x)),
    status: checked(r.status, (x): x is keyof typeof statusLabels => text(x) && Object.hasOwn(statusLabels, x)), note: checked(r.note, text) };
}

function readPage(value: unknown, offset: number, total: number) {
  const data = record(value);
  const items = data.items;
  const filtered = checked(data.filtered_total, count);
  const next = checked(data.next_offset, count);
  const more = checked(data.has_more, truth);
  if (!Array.isArray(items) || items.length > pageSize || data.offset !== offset || data.total !== total || filtered > total
    || next !== offset + items.length || next > filtered || more !== (next < filtered) || (more && next === offset)) throw new Error(malformed);
  return { rows: items.map(readRow), filtered, next, more };
}

type Load<T> = { kind: 'loading' } | { kind: 'error'; message: string } | { kind: 'ready'; data: T };
function Banner({ tone, children }: { tone: 'info' | 'warning' | 'error'; children: ReactNode }) {
  return <div className={`archive-ai-banner ${tone}`} role={tone === 'error' ? 'alert' : undefined}>
    <b aria-hidden="true">{tone === 'info' ? 'i' : '!'}</b><div>{children}</div>
  </div>;
}
function Stats({ label, values }: { label: string; values: [string, number, string?][] }) {
  return <dl className="archive-ai-stats" aria-label={label}>
    {values.map(([name, number, tone]) => <div key={name} className={tone}><dt>{name}</dt><dd>{number}</dd></div>)}
  </dl>;
}
// Pad short decimals without rounding away differences at the cutoff.
const decimalText = (x: number | null) => x === null ? '—' : String(x).replace(/^(-?\d+)(?:\.(\d))?$/, (_, whole: string, tenths?: string) => `${whole}.${tenths ?? '0'}0`);
const judgmentText = (x: Judgment) => x === 'PASS' ? 'OK' : x === 'FAIL' ? 'NG' : '未判定';
const channelText = (mode: Channel, explicit: number | null) => mode === 'explicit_channel' ? `指定物理通道 CH${explicit}`
  : mode === 'primary_acoustic' ? '主声学通道' : channelOptions.original_config[0];
const jobThreshold = (job: Job) => job.varies ? '按模型返回（每条独立）' : job.threshold === null ? defaultThreshold
  : `${decimalText(job.threshold)}${job.override ? '（临时覆盖）' : '（默认）'}`;
function elapsedText(ms: number) {
  const seconds = Math.floor(ms / 1000);
  return [Math.floor(seconds / 60), seconds % 60].map(part => String(part).padStart(2, '0')).join(':');
}

export function ArchiveAiInferenceDialog({ runIds, originalJudgments, onClose, onActiveChange, returnFocusTo }: {
  runIds: readonly string[]; originalJudgments: readonly (Judgment | undefined)[];
  onClose: () => void; onActiveChange: (active: boolean) => void; returnFocusTo?: HTMLElement | null;
}) {
  const id = useId();
  const modal = useRef<HTMLElement>(null);
  const mounted = useRef(false);
  const busy = useRef(false);
  const cancelTicket = useRef<symbol | null>(null);
  const closeRef = useRef(onClose);
  const [catalog, setCatalog] = useState<Load<ReturnType<typeof readToolchain>[]>>({ kind: 'loading' });
  const [catalogRevision, refreshCatalog] = useState(0);
  const [modelId, setModelId] = useState('');
  const [override, setOverride] = useState(false);
  const [threshold, setThreshold] = useState('');
  const [mode, setMode] = useState<Channel>('primary_acoustic');
  const [explicit, setExplicit] = useState('1');
  const [errors, setErrors] = useState<FieldErrors>({});
  const [startError, setStartError] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [monitor, setMonitor] = useState<Monitor | null>(null);
  const [job, setJob] = useState<Job | null>(null);
  const [pollError, setPollError] = useState('');
  const [cancelRequested, setCancelRequested] = useState(false);
  const [cancelError, setCancelError] = useState('');
  const [exporting, setExporting] = useState(false);
  const [saved, setSaved] = useState('');
  const [exportError, setExportError] = useState<{ format: Format; message: string } | null>(null);

  const model = catalog.kind === 'ready' ? catalog.data.find(t => t.enabled && t.id === modelId) : undefined;
  const canConfigure = catalog.kind === 'ready' && catalog.data.some(t => t.enabled);
  const running = submitting || monitor !== null;
  const locked = running || exporting;
  const step = running ? 1 : job ? 2 : 0;
  const cancelling = cancelRequested || job?.phase === 'cancelling';
  const resultJob = step === 2 && job?.phase !== 'failed' ? job : null;

  useEffect(() => { closeRef.current = onClose; }, [onClose]);
  useEffect(() => {
    mounted.current = true;
    const target = returnFocusTo ?? document.activeElement;
    const keydown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        if (!busy.current) closeRef.current();
      } else if (event.key === 'Tab' && modal.current) {
        const controls = Array.from(modal.current.querySelectorAll<HTMLElement>('button:not(:disabled), input:not(:disabled), select:not(:disabled), [tabindex="0"]'));
        const active = controls.indexOf(document.activeElement as HTMLElement);
        if (active < 0 || (event.shiftKey ? active === 0 : active === controls.length - 1)) {
          event.preventDefault();
          (controls[event.shiftKey ? controls.length - 1 : 0] ?? modal.current).focus();
        }
      }
    };
    window.addEventListener('keydown', keydown, true);
    return () => {
      mounted.current = false;
      window.removeEventListener('keydown', keydown, true);
      if (target instanceof HTMLElement && target.isConnected) target.focus();
    };
  }, [returnFocusTo]);
  useEffect(() => { modal.current?.focus(); }, [step]);
  useEffect(() => {
    if (!locked) return;
    onActiveChange(true);
    return () => onActiveChange(false);
  }, [locked, onActiveChange]);

  useEffect(() => {
    let current = true;
    void (async () => {
      try {
        const response = await invokeArchiveAiInfer('runs.archive_ai_toolchains');
        if (!response.ok) throw new Error(response.error.message);
        const tools = record(response.value).toolchains;
        if (!Array.isArray(tools)) throw new Error(malformed);
        const data = tools.map(readToolchain);
        if (!current) return;
        setModelId(data.find(t => t.enabled)?.id ?? '');
        setCatalog({ kind: 'ready', data });
      } catch (err) {
        if (current) setCatalog({ kind: 'error', message: errorMessage(err) });
      }
    })();
    return () => { current = false; };
  }, [catalogRevision]);

  useEffect(() => {
    if (!monitor) return;
    let current = true;
    let timer: ReturnType<typeof setTimeout>;
    const finish = () => {
      busy.current = false;
      cancelTicket.current = null;
      setCancelRequested(false);
      setCancelError('');
      setPollError('');
      setMonitor(null);
    };
    const poll = async () => {
      try {
        const response = await invokeArchiveAiInfer('runs.archive_ai_status', 'jobId' in monitor ? { job_id: monitor.jobId } : {});
        if (!current) return;
        if (!response.ok) {
          if (['UNAUTHENTICATED', 'FORBIDDEN', 'ARCHIVE_AI_NOT_FOUND'].includes(response.error.code)) {
            setJob(null);
            setStartError(response.error.message);
            finish();
            return;
          }
          throw new Error(response.error.message);
        }
        const value = record(response.value);
        if (!('jobId' in monitor) && ((value.phase === 'idle' && value.job_id === null) || value.job_id === monitor.previousJobId)) {
          setStartError(monitor.detail);
          finish();
          return;
        }
        const next = readJob(value);
        if ('jobId' in monitor && next.id !== monitor.jobId) throw new Error(malformed);
        setJob(next);
        setPollError('');
        if (!activePhase(next.phase)) { finish(); return; }
        if (!('jobId' in monitor)) { setMonitor({ jobId: next.id }); return; }
      } catch (err) {
        if (current) setPollError(errorMessage(err));
      }
      if (current) timer = setTimeout(() => void poll(), pollMs);
    };
    timer = setTimeout(() => void poll(), pollMs);
    return () => { current = false; clearTimeout(timer); };
  }, [monitor]);

  function editField(field: keyof FieldErrors) {
    setErrors(previous => ({ ...previous, [field]: undefined }));
    setStartError('');
  }

  async function start(event: FormEvent) {
    event.preventDefault();
    if (busy.current || !canConfigure) return;
    const problems: FieldErrors = {};
    const thresholdOverride = override ? Number(threshold) : null;
    const explicitChannel = mode === 'explicit_channel' ? Number(explicit) : null;
    if (!model) problems.model = '请选择一个已启用的 AI 模型。';
    if (override && (!threshold.trim() || !probability(thresholdOverride))) problems.threshold = '临时阈值须为 0.00 到 1.00 之间的数字。';
    if (mode === 'explicit_channel' && !channelNumbers.some(n => n === explicitChannel)) problems.channel = '请选择 CH1–CH8 中的一个物理通道。';
    setErrors(problems);
    setStartError('');
    if (!model || Object.keys(problems).length > 0) return;
    if (runIds.length === 0 || runIds.length > 10_000 || new Set(runIds).size !== runIds.length || !runIds.every(isRunId)) {
      setStartError('所选运行编号无法核对，请关闭弹窗后重新勾选 1 至 10,000 条有效记录。');
      return;
    }

    busy.current = true;
    setSubmitting(true);
    let watching = false;
    try {
      // Record the previous session job so a lost Start response cannot expose stale results.
      const status = await invokeArchiveAiInfer('runs.archive_ai_status');
      if (!mounted.current) return;
      if (!status.ok) throw new Error(status.error.message);
      const before = record(status.value);
      const previousJobId = before.phase === 'idle' && before.job_id === null ? null : readJob(before).id;
      const reply = await invokeArchiveAiInfer('runs.archive_ai_start', { run_ids: [...runIds], toolchain_id: model.id, channel_mode: mode,
        ...(explicitChannel === null ? {} : { explicit_channel: explicitChannel }), ...(thresholdOverride === null ? {} : { threshold_override: thresholdOverride }) });
      if (!mounted.current) return;
      if (!reply.ok && !reply.error.requestMayHaveBeenSent) throw new Error(reply.error.message);
      const ack = reply.ok ? dictionary(reply.value) : null;
      if (ack?.phase === 'running' && ack.total_runs === runIds.length && nonempty(ack.job_id) && ack.job_id !== previousJobId) {
        setMonitor({ jobId: ack.job_id });
      } else {
        setMonitor({ previousJobId, detail: reply.ok ? malformed : reply.error.message });
      }
      watching = true;
    } catch (err) {
      if (mounted.current) setStartError(errorMessage(err));
    } finally {
      if (mounted.current) {
        if (!watching) busy.current = false;
        setSubmitting(false);
      }
    }
  }

  async function cancel() {
    if (!monitor || !('jobId' in monitor) || cancelling || cancelTicket.current) return;
    const ticket = Symbol();
    cancelTicket.current = ticket;
    setCancelRequested(true);
    setCancelError('');
    try {
      const reply = await invokeArchiveAiInfer('runs.archive_ai_cancel', { job_id: monitor.jobId });
      if (!reply.ok) throw new Error(reply.error.message);
      const ack = record(reply.value);
      if (ack.job_id !== monitor.jobId || !phase(ack.phase) || ack.phase === 'running') throw new Error(malformed);
    } catch (err) {
      if (mounted.current && cancelTicket.current === ticket) {
        setCancelError(errorMessage(err));
        setCancelRequested(false);
        cancelTicket.current = null;
      }
    }
  }

  async function exportReport(format: Format) {
    if (busy.current || !resultJob) return;
    busy.current = true;
    setExporting(true);
    setSaved('');
    setExportError(null);
    try {
      const response = await invokeArchiveAiInfer(format === 'csv' ? 'runs.archive_ai_export_csv' : 'runs.archive_ai_export_xlsx', { job_id: resultJob.id });
      if (!response.ok) throw new Error(response.error.message);
      const outcome = record(response.value);
      if (outcome.canceled === true) return;
      if (outcome.canceled !== false || outcome.format !== format || !nonempty(outcome.target_path)) throw new Error(malformed);
      if (mounted.current) setSaved(outcome.target_path);
    } catch (err) {
      if (mounted.current) setExportError({ format, message: errorMessage(err) });
    } finally {
      if (mounted.current) { busy.current = false; setExporting(false); }
    }
  }

  function reconfigure() {
    if (busy.current) return;
    setJob(null);
    setSaved('');
    setExportError(null);
  }

  const known = { PASS: 0, FAIL: 0, unjudged: 0 };
  if (step === 0) for (const value of originalJudgments) {
    if (value !== undefined) known[value ?? 'unjudged']++;
  }
  const unknown = runIds.length - known.PASS - known.FAIL - known.unjudged;
  const done = job?.completed ?? 0;
  const total = job?.total ?? runIds.length;
  const percent = Math.floor((done / total) * 100);
  const close = () => { if (!busy.current) onClose(); };
  const reread = () => { setCatalog({ kind: 'loading' }); refreshCatalog(value => value + 1); };
  const thresholdPrefill = decimalText(model?.threshold ?? 0.5);
  const defaultValue = model?.threshold == null ? defaultThreshold : thresholdPrefill;
  const setupThreshold = override ? `${decimalText(Number(threshold))}（临时覆盖）` : defaultValue;

  return createPortal(<div className="modal-backdrop archive-ai-backdrop">
    <section className="archive-ai-dialog" ref={modal} tabIndex={-1} role="dialog" aria-modal="true" aria-labelledby={`${id}-title`}>
      <header className="archive-ai-heading">
        <div className="archive-ai-title"><h2 id={`${id}-title`}>AI 模型批量推理</h2>
          <ol className="archive-ai-steps" aria-label="推理步骤">
            {['1. 选择模型与通道', '2. 批量推理进度', '3. 对比结果与导出'].map((label, index) =>
              <li key={label} aria-current={step === index ? 'step' : undefined} className={index < step ? 'done' : undefined}><span>{label}</span></li>)}
          </ol>
        </div>
        <div className="archive-ai-actions"><span className="label-badge info">只读对比 · 不改原存档</span>
          <button type="button" className="secondary compact" disabled={locked} onClick={close}>关闭</button>
        </div>
      </header>

      {step === 0 && <form id={`${id}-setup`} className="archive-ai-body" noValidate onSubmit={start}>
        <div className="archive-ai-strip"><span>已选历史运行：<strong>{runIds.length} 条</strong>（支持跨页勾选）</span>
          {unknown < runIds.length && <span>原判定分布：<strong>OK {known.PASS} 条 / NG {known.FAIL} 条 / 未判定 {known.unjudged} 条</strong>{unknown > 0 && `（另有 ${unknown} 条未读取）`}</span>}
        </div>
        <Banner tone="info"><strong>非破坏性推理说明：</strong>本次批量推理结果仅展示在当前结果视图中，用于模型对比分析与导出报告，<strong>绝不会覆盖或修改原存档</strong>中的历史判定、原 AI 评分或故障类型。</Banner>
        {(Object.values(errors).some(Boolean) || startError) && <Banner tone="error"><strong>无法开始推理：</strong>{startError || '请修正标红项后重试。'}</Banner>}
        {catalog.kind === 'loading' && <div className="archive-ai-empty" role="status">正在读取模型列表…</div>}
        {catalog.kind === 'error' && <Banner tone="error"><strong>读取模型列表失败：</strong>{catalog.message}
          <button type="button" className="secondary compact" onClick={reread}>重新读取模型列表</button>
        </Banner>}
        {catalog.kind === 'ready' && !canConfigure && <div className="archive-ai-empty">
          <h3>暂无已启用的 AI 模型</h3><p>请前往「AI 管理」新增或启用至少一个模型，再返回此处执行批量推理。</p>
          <button type="button" className="secondary" onClick={reread}>重新读取模型列表</button>
        </div>}
        {catalog.kind === 'ready' && canConfigure && <div className="archive-ai-setup-grid">
          <div className="archive-ai-card">
            <h3>1. 选择 AI 模型（单选） <small>来源：AI 管理已启用列表</small></h3>
            <label>AI 模型工具链
              <select value={modelId} aria-invalid={!!errors.model} aria-describedby={errors.model ? `${id}-errModel` : undefined}
                onChange={e => { setModelId(e.target.value); editField('model'); }}>
                <option value="">请选择模型…</option>
                {catalog.data.map(tool => <option key={tool.id} value={tool.id} disabled={!tool.enabled}>{tool.name}{tool.enabled ? '' : '（已停用）'}</option>)}
              </select>
            </label>
            {errors.model && <p className="archive-ai-field-error" id={`${id}-errModel`}>{errors.model}</p>}
            <dl className="archive-ai-model-meta"><div><dt>模型状态</dt><dd>{model ? '已启用 · 就绪' : '—'}</dd></div>
              <div><dt>默认判定阈值</dt><dd>{model ? defaultValue : '—'}</dd></div>
              <div><dt>单条超时上限</dt><dd>{model ? `${model.timeout.toLocaleString('zh-CN')} ms` : '—'}</dd></div>
            </dl>
            <div className="archive-ai-threshold">
              <strong>判定阈值设置</strong>
              <div className="archive-ai-threshold-row"><label><input type="checkbox" checked={override} onChange={e => {
                setOverride(e.target.checked);
                if (e.target.checked && !threshold) setThreshold(thresholdPrefill);
                editField('threshold');
              }} />临时覆盖本次推理阈值</label>
                <input aria-label="本次推理阈值" type="number" min="0" max="1" step="any" disabled={!override}
                  value={override ? threshold : thresholdPrefill} aria-invalid={!!errors.threshold}
                  aria-describedby={`${id}-polarity${errors.threshold ? ` ${id}-errThreshold` : ''}`}
                  onChange={e => { setThreshold(e.target.value); editField('threshold'); }} /><small>范围 0.00 – 1.00</small>
              </div>
              <p id={`${id}-polarity`} className="archive-ai-hint">未勾选时沿用所选模型默认阈值；推理得分 ≥ 阈值判为 OK，&lt; 阈值判为 NG（与生产 AI 判定规则一致）。</p>
              {errors.threshold && <p className="archive-ai-field-error" id={`${id}-errThreshold`}>{errors.threshold}</p>}
            </div>
          </div>
          <div className="archive-ai-card">
            <h3>2. 多通道音频推理通道选择 <small>单条缺通道时仅跳过该条</small></h3>
            <div className="archive-ai-radios" role="radiogroup" aria-label="推理通道选择策略">
              {channels.map(value => <div key={value} className={`archive-ai-radio${mode === value ? ' selected' : ''}`}>
                <label><input type="radio" name={`${id}-channel`} aria-label={channelOptions[value][0]} aria-describedby={`${id}-${value}`}
                  checked={mode === value} onChange={() => { setMode(value); editField('channel'); }} />
                  <span><strong>{channelOptions[value][0]}</strong><small id={`${id}-${value}`}>{channelOptions[value][1]}</small></span>
                </label>
                {mode === value && value === 'explicit_channel' && <div className="archive-ai-channel">
                  <label>指定通道<select value={explicit} aria-invalid={!!errors.channel} aria-describedby={errors.channel ? `${id}-errChannel` : undefined}
                    onChange={e => { setExplicit(e.target.value); editField('channel'); }}>
                    <option value="">请选择通道…</option>{channelNumbers.map(n => <option key={n} value={n}>CH{n}</option>)}
                  </select></label>
                  {errors.channel && <p className="archive-ai-field-error" id={`${id}-errChannel`}>{errors.channel}</p>}
                </div>}
              </div>)}
            </div>
          </div>
        </div>}
      </form>}

      {step === 1 && <div className="archive-ai-body">
        <div className="archive-ai-progress">
          <div className="archive-ai-progress-heading"><span className="archive-ai-spinner" aria-hidden="true" />
            <div><h3>{cancelling ? '正在安全取消推理…' : '正在执行批量 AI 推理…'}</h3><small>
              模型：{job?.model ?? model?.name} · 阈值：{job ? jobThreshold(job) : setupThreshold} · 通道策略：{job ? channelText(job.mode, job.explicit) : channelText(mode, Number(explicit))}
            </small></div>
            <div className="archive-ai-fraction"><strong>{done} / {total} 条 ({percent}%)</strong><small>已耗时 {elapsedText(job?.elapsed ?? 0)}
              {job?.currentSn ? ` · 正在推理 SN：${job.currentSn}` : job?.currentId ? ` · 正在推理运行编号：${job.currentId}` : ''}</small></div>
          </div>
          <div className={`archive-ai-track${cancelling ? ' cancelling' : ''}`} role="progressbar" aria-label="批量推理进度" aria-valuenow={percent} aria-valuemin={0} aria-valuemax={100}>
            <div style={{ width: `${percent}%` }} />
          </div>
          <Stats label="实时推理统计" values={[
            ['已完成推理', done], ['新模型判 OK', job?.ok ?? 0, 'ok'], ['新模型判 NG', job?.ng ?? 0, 'ng'], ['跳过 / 异常', (job?.skipped ?? 0) + (job?.failed ?? 0), 'warn'],
          ]} />
          <Banner tone="info">推理进行中已自动锁定弹窗关闭与数据导出操作，防止状态冲突；点击「取消推理」可安全中止，并保留已完成记录的对比结果。</Banner>
          {monitor && 'detail' in monitor && <Banner tone="warning">正在核对启动结果：{monitor.detail}</Banner>}
          {pollError && <Banner tone="error">推理状态读取失败，将自动重试：{pollError}</Banner>}
          {cancelError && <Banner tone="error">取消推理未确认，请重试：{cancelError}</Banner>}
        </div>
      </div>}

      {step === 2 && job?.phase === 'failed' && <div className="archive-ai-body"><Banner tone="error"><strong>推理启动失败</strong><div>{job.fatal}</div></Banner></div>}
      {resultJob && <div className="archive-ai-body">
        {resultJob.phase === 'cancelled' && <Banner tone="warning"><strong>推理已由用户取消：</strong>本次已完成 {resultJob.completed} / {resultJob.total} 条，其余 {resultJob.cancelled} 条已取消（未执行）。已保留对比明细，可导出部分结果或重新推理。</Banner>}
        {exportError && <Banner tone="error"><strong>导出对比报告失败</strong><div>{exportError.message}</div>
          <button type="button" className="secondary compact" disabled={exporting} onClick={() => void exportReport(exportError.format)}>重试导出</button>
        </Banner>}
        <ComparisonResults job={resultJob} disabled={exporting} />
      </div>}

      <footer className="archive-ai-footer">
        {saved && <span className="archive-ai-toast" role="status" title={saved}>✓ 已保存对比报告</span>}
        <small>仅本次会话内展示对比结果，关闭后不改写数据库。</small>
        <div className="archive-ai-actions">
          {step === 0 && <><button type="button" className="secondary" onClick={close}>取消</button>
            <button type="submit" className="primary" form={`${id}-setup`} disabled={!canConfigure}>开始推理 ({runIds.length} 条)</button></>}
          {step === 1 && <button type="button" className="secondary archive-ai-cancel" disabled={!monitor || !('jobId' in monitor) || cancelling} onClick={() => void cancel()}>
            {cancelling ? '正在取消…' : '取消推理'}</button>}
          {step === 2 && <button type="button" className="secondary" disabled={exporting} onClick={reconfigure}>重新配置推理</button>}
          {resultJob && <><button type="button" className="secondary" disabled={exporting} onClick={() => void exportReport('csv')}>导出对比 CSV</button>
            <button type="button" className="primary" disabled={exporting} onClick={() => void exportReport('xlsx')}>导出对比 Excel (.xlsx)</button></>}
        </div>
      </footer>
    </section>
  </div>, document.body);
}

function ComparisonResults({ job, disabled }: { job: Job; disabled: boolean }) {
  const errorCount = job.skipped + job.failed + job.cancelled;
  const filters: [Filter, string, number][] = [
    ['all', '全部', job.total], ['diff', '仅看差异', job.okToNg + job.ngToOk], ['ok_to_ng', diffLabels.ok_to_ng, job.okToNg],
    ['ng_to_ok', diffLabels.ng_to_ok, job.ngToOk], ['error', '跳过 / 失败', errorCount],
  ];
  const [filter, setFilter] = useState<Filter>('all');
  const [search, setSearch] = useState('');
  const [offsets, setOffsets] = useState([0]);
  const [revision, retry] = useState(0);
  const [page, setPage] = useState<Load<ReturnType<typeof readPage>>>({ kind: 'loading' });
  const offset = offsets[offsets.length - 1];
  useEffect(() => {
    let current = true;
    void (async () => {
      try {
        const response = await invokeArchiveAiInfer('runs.archive_ai_results', { job_id: job.id, filter, search: search.trim(), offset, limit: pageSize });
        if (!response.ok) throw new Error(response.error.message);
        const data = readPage(response.value, offset, job.total);
        if (current) setPage({ kind: 'ready', data });
      } catch (err) { if (current) setPage({ kind: 'error', message: errorMessage(err) }); }
    })();
    return () => { current = false; };
  }, [job.id, job.total, filter, search, offset, revision]);

  return <>
    <div className="archive-ai-strip archive-ai-result-meta"><span>推理模型：<strong>{job.model}</strong></span><span>本次阈值：<strong>{jobThreshold(job)}</strong></span>
      <span>通道策略：<strong>{channelText(job.mode, job.explicit)}</strong></span><span>总耗时：<strong>{(job.elapsed / 1000).toFixed(1)} 秒</strong></span>
      <strong className="archive-ai-readonly">✓ 历史原存档未发生任何修改</strong></div>
    <Stats label="批量推理汇总" values={[
      ['参与运行总数', job.total], ['新模型判 OK', job.ok, 'ok'], ['新模型判 NG', job.ng, 'ng'],
      [diffLabels.ok_to_ng, job.okToNg, 'warn'], [diffLabels.ng_to_ok, job.ngToOk, 'info'], ['跳过 / 失败', errorCount],
    ]} />
    <div className="archive-ai-results-toolbar">
      <div className="archive-ai-filters" role="group" aria-label="结果筛选">
        {filters.map(([value, label, count]) => <button key={value} type="button" className="secondary" disabled={disabled} aria-pressed={value === filter}
          onClick={() => { if (value !== filter) { setPage({ kind: 'loading' }); setFilter(value); setOffsets([0]); } }}>{label} ({count})</button>)}
      </div>
      <input type="search" aria-label="搜索 SN / 运行编号 / 产品型号" placeholder="按 SN / 运行编号 / 产品型号筛选…" value={search} disabled={disabled}
        onChange={e => { setPage({ kind: 'loading' }); setSearch(e.target.value); setOffsets([0]); }} />
    </div>
    {page.kind === 'error' && <Banner tone="error">读取对比结果失败：{page.message}
      <button type="button" className="secondary compact" disabled={disabled} onClick={() => { setPage({ kind: 'loading' }); retry(value => value + 1); }}>重试读取结果</button>
    </Banner>}
    <div className="archive-ai-table" tabIndex={0} aria-label="对比表滚动区域">
      <table aria-label="AI 批量推理对比明细" aria-busy={page.kind === 'loading'}>
        <thead><tr>{headers.map(header => <th key={header} scope="col">{header}</th>)}</tr></thead>
        <tbody>
          {page.kind === 'loading' && <tr><td colSpan={headers.length} role="status">正在读取对比结果…</td></tr>}
          {page.kind === 'ready' && !page.data.rows.length && <tr><td colSpan={headers.length}>没有符合条件的对比记录。</td></tr>}
          {page.kind === 'ready' && page.data.rows.map(row => <tr key={row.id} className={row.diff}>
            <td><span className="archive-ai-run-id" title={row.id}>{row.id}</span></td><td>{row.sn || '—'}</td><td>{row.model || '—'}</td><td>{row.used || '—'}</td>
            <td><span className={`label-badge ${row.original === 'PASS' ? 'ok' : row.original === 'FAIL' ? 'ng' : ''}`}>{judgmentText(row.original)}</span>
              <small>{decimalText(row.originalScore)}</small></td>
            <td><span className="archive-ai-score">{decimalText(row.score)}</span>{job.varies && row.threshold !== null && <small>阈值 {decimalText(row.threshold)}</small>}</td>
            <td>{row.verdict && <span className={`label-badge ${row.verdict === 'PASS' ? 'ok' : 'ng'}`}>{judgmentText(row.verdict)}</span>}<small>{row.label || '—'}</small></td>
            <td><strong>{diffLabels[row.diff]}{row.diff === 'unjudged_to_decided' ? ` ${judgmentText(row.verdict)}` : ''}</strong></td>
            <td><strong>{statusLabels[row.status]}</strong><small>{row.note || '—'}</small></td>
          </tr>)}
        </tbody>
      </table>
    </div>
    <div className="archive-ai-pagination">
      <span>第 {offsets.length} 页{page.kind === 'ready' && ` · 共 ${page.data.filtered} 条`}</span>
      <button type="button" className="secondary compact" disabled={disabled || offset === 0} onClick={() => {
        setPage({ kind: 'loading' }); setOffsets(offsets.slice(0, -1));
      }}>上一页</button>
      <button type="button" className="secondary compact" disabled={disabled || page.kind !== 'ready' || !page.data.more} onClick={() => {
        if (page.kind === 'ready') { setPage({ kind: 'loading' }); setOffsets([...offsets, page.data.next]); }
      }}>下一页</button>
    </div>
  </>;
}
