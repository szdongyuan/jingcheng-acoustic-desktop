import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { createPortal } from 'react-dom';
import { dictionary } from './analysisData';
import { errorMessage, invoke } from './backend';
import {
  defaultImportedDraft, importedFileDuration, importedWireRange, readImportedFrameRange, readImportedSource,
  validateImportedDraft, withImportedFrameRange, type ImportedDraft,
} from './importedAudioData';
import { isTestConfigId, readTestConfigChoice, type TestConfigChoice } from './TestConfigSelector';

type ChoicePage = { choices: TestConfigChoice[]; next: string | null };
type Selection = {
  token: string;
  run_id: string;
  audio_id: string;
  save_job_id: string;
  draft: ImportedDraft;
  format: 'WAV_PCM' | 'WAV_IEEE_FLOAT';
  bits: number;
  validBits: number;
};
type Phase = 'selected' | 'saving' | 'registered' | 'uncertain' | 'published_unregistered' | 'staged_only' | 'failed';
type Receipt = { warnings: string[] };
type Readback = { phase: Phase; detail: string; receipt: Receipt | null };
type Operation = 'configs' | 'pick' | 'save' | 'read' | 'release';
type AnalysisFeedback = { phase: string; judgment: string | null; detail: string };

const terminalAnalysisPhases = new Set(['succeeded', 'no_result', 'failed', 'canceled', 'interrupted', 'outcome_unknown', 'commit_pending']);

function formatAnalysisFeedback(feedback: AnalysisFeedback): string {
  switch (feedback.phase) {
    case 'idle':
    case 'verifying':
    case 'queued':
      return '正在排队分析…';
    case 'running':
      return '正在分析音频与特征…';
    case 'succeeded':
      return feedback.judgment === 'PASS' ? '分析完成：合格 (PASS)'
        : feedback.judgment === 'FAIL' ? '分析完成：不合格 (FAIL)' : '分析完成';
    case 'no_result':
      return `无判定结果 (NO_RESULT)${feedback.detail ? `：${feedback.detail}` : ''}`;
    case 'failed':
      return `分析失败${feedback.detail ? `：${feedback.detail}` : ''}`;
    case 'canceled':
    case 'interrupted':
      return '分析已中断';
    case 'commit_pending':
    case 'outcome_unknown':
      return `分析结果待核对${feedback.detail ? `：${feedback.detail}` : ''}`;
    default:
      return '';
  }
}

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const knownPhases = new Set<unknown>(['selected', 'saving', 'registered', 'uncertain', 'published_unregistered', 'staged_only', 'failed']);
const formatDuration = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 6 });
const mappingPageSize = 24;
const readbackLockHint = 'PLC 检测连接待命中，已暂停核对导入状态；断开检测连接后可继续核对。';
const pendingLabels: Record<Exclude<Phase, 'registered'>, string> = {
  selected: '尚未读到保存回执，请核对本次导入状态。',
  saving: '正在保存原 WAV…',
  uncertain: '本次导入结果待核对。',
  published_unregistered: '已保存 WAV 文件，运行记录尚未登记。',
  staged_only: '本次导入尚未完成登记。',
  failed: '本次导入失败。',
};

function readChoices(raw: unknown, cursor: string | null): ChoicePage {
  const value = dictionary(raw);
  if (!value || !Array.isArray(value.choices) || value.choices.length > 20
    || !(value.next_cursor === null || isTestConfigId(value.next_cursor))) throw new Error('无法读取可导入的配置。');
  const choices: TestConfigChoice[] = [];
  let previous = cursor === null ? null : BigInt(cursor);
  for (const item of value.choices) {
    const choice = readTestConfigChoice(item);
    if (!choice || (previous !== null && BigInt(choice.config_id) <= previous)) throw new Error('配置列表顺序无效。');
    previous = BigInt(choice.config_id);
    if (previous > 0n) choices.push(choice);
  }
  const next = value.next_cursor;
  if (next !== null && ((cursor !== null && BigInt(next) <= BigInt(cursor)) || (previous !== null && BigInt(next) < previous))) {
    throw new Error('配置列表翻页位置无效。');
  }
  return { choices, next };
}

function sourceToken(raw: unknown): string | null {
  const token = dictionary(raw)?.source_token;
  return typeof token === 'string' && uuid.test(token) ? token : null;
}

function readSelection(raw: unknown, config: TestConfigChoice): Selection | null {
  const value = dictionary(raw);
  const source = readImportedSource(raw, config.config_id);
  const token = sourceToken(raw);
  if (!value || !source || !token || value.config_generation !== (config.config_generation ?? null)) return null;
  const { run_id, audio_id, save_job_id, container_format, bits_per_sample, valid_bits_per_sample } = value;
  const range = readImportedFrameRange(value.default_start_frame, value.default_end_frame, source.frames);
  if (typeof run_id !== 'string' || !uuid.test(run_id) || typeof audio_id !== 'string' || !uuid.test(audio_id)
    || typeof save_job_id !== 'string' || !uuid.test(save_job_id) || new Set([run_id, audio_id, save_job_id]).size !== 3
    || !range
    || (container_format !== 'WAV_PCM' && container_format !== 'WAV_IEEE_FLOAT')
    || typeof bits_per_sample !== 'number' || ![8, 16, 24, 32, 64].includes(bits_per_sample)
    || typeof valid_bits_per_sample !== 'number' || !Number.isInteger(valid_bits_per_sample)
    || valid_bits_per_sample < 1 || valid_bits_per_sample > bits_per_sample) return null;
  return { token, run_id, audio_id, save_job_id, draft: withImportedFrameRange(defaultImportedDraft(source), range), format: container_format,
    bits: bits_per_sample, validBits: valid_bits_per_sample };
}

function matchesSelection(value: Record<string, unknown>, selection: Selection) {
  return value.source_token === selection.token && value.run_id === selection.run_id
    && value.audio_id === selection.audio_id && value.save_job_id === selection.save_job_id;
}

function readStatus(raw: unknown, selection: Selection): Readback {
  const value = dictionary(raw);
  if (!value || !matchesSelection(value, selection) || !knownPhases.has(value.phase)
    || (value.detail != null && typeof value.detail !== 'string')) throw new Error('导入状态与本次选择的 WAV 不一致。');
  const phase = value.phase as Phase;
  const detail = typeof value.detail === 'string' ? value.detail : '';
  if (phase !== 'registered') return { phase, detail, receipt: null };
  const receipt = dictionary(value.receipt);
  const { source } = selection.draft;
  if (!receipt || receipt.run_id !== selection.run_id || receipt.audio_id !== selection.audio_id
    || receipt.save_job_id !== selection.save_job_id || receipt.analysis_submitted !== false
    || (receipt.registration !== 'registered' && receipt.registration !== 'existing')
    || receipt.sample_rate_hz !== source.sampleRate || receipt.channel_count !== source.wavChannels
    || receipt.frame_count !== Number(source.frames) || !Array.isArray(receipt.warnings)
    || !receipt.warnings.every(warning => typeof warning === 'string')) throw new Error('已登记回执与原 WAV 不一致。');
  return { phase, detail, receipt: { warnings: receipt.warnings } };
}

function release(selection: { token: string }) {
  void invoke('develop.import_audio_release', { source_token: selection.token }).catch(() => {});
}

export function DevelopOfflineImport({ blocked, lockBlocked = false, disabledTitle, onDialogChange, onSaved }: {
  blocked: boolean;
  lockBlocked?: boolean;
  disabledTitle?: string;
  onDialogChange?: (open: boolean) => void;
  onSaved?: () => void;
}) {
  const [open, setOpen] = useState(false);
  const [search, setSearch] = useState('');
  const [appliedSearch, setAppliedSearch] = useState('');
  const [page, setPage] = useState<ChoicePage | null>(null);
  const [cursors, setCursors] = useState<(string | null)[]>([null]);
  const [config, setConfig] = useState<TestConfigChoice | null>(null);
  const [selection, setSelection] = useState<Selection | null>(null);
  const [mappingPage, setMappingPage] = useState(0);
  const [submitted, setSubmitted] = useState(false);
  const [status, setStatus] = useState<Readback | null>(null);
  const [analysisFeedback, setAnalysisFeedback] = useState<AnalysisFeedback | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [problem, setProblem] = useState('');
  const alive = useRef(false);
  const pending = useRef(false);
  const opener = useRef<HTMLButtonElement>(null);
  const dialog = useRef<HTMLElement>(null);
  const held = useRef<{ token: string; mayRelease: boolean } | null>(null);
  const mutationsBlocked = blocked || lockBlocked;
  const currentlyBlocked = useRef(mutationsBlocked);
  currentlyBlocked.current = mutationsBlocked;
  const readbackLocked = useRef(lockBlocked);
  readbackLocked.current = lockBlocked;
  const deferredReadback = useRef(false);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      if (held.current?.mayRelease) release(held.current);
      held.current = null;
    };
  }, []);
  useEffect(() => {
    if (!open) return;
    onDialogChange?.(true);
    dialog.current?.focus();
    return () => onDialogChange?.(false);
  }, [open, onDialogChange]);

  const perform = useCallback(async (kind: Operation, action: () => Promise<unknown>) => {
    if (pending.current) return;
    pending.current = true;
    setOperation(kind);
    setProblem('');
    try { await action(); }
    catch (error) { if (alive.current) setProblem(errorMessage(error)); }
    finally {
      pending.current = false;
      if (alive.current) setOperation(null);
    }
  }, []);

  function forget() {
    if (held.current?.mayRelease) release(held.current);
    held.current = null;
    deferredReadback.current = false;
    setSelection(null);
    setMappingPage(0);
    setSubmitted(false);
    setStatus(null);
    setAnalysisFeedback(null);
  }

  function readConfigs(query: string, pages: (string | null)[]) {
    if (currentlyBlocked.current || submitted || pending.current) return;
    if (new TextEncoder().encode(query).length > 256) { setProblem('配置名称搜索最多 256 字节。'); return; }
    forget();
    setConfig(null);
    setPage(null);
    setCursors(pages);
    setAppliedSearch(query);
    const cursor = pages.at(-1) ?? null;
    void perform('configs', async () => {
      const reply = readChoices(await invoke('test.config_choices', { search: query, cursor, page_size: 20 }), cursor);
      if (alive.current) setPage(reply);
    });
  }

  function pick() {
    if (currentlyBlocked.current || !config || submitted || pending.current) return;
    const chosen = config;
    void perform('pick', async () => {
      const reply = dictionary(await invoke('develop.import_audio_pick_source', {
        config_id: chosen.config_id, config_generation: chosen.config_generation ?? null,
      }));
      if (reply?.canceled === true) return;
      const token = sourceToken(reply?.source);
      if (!alive.current || currentlyBlocked.current) { if (token) release({ token }); return; }
      const next = reply?.canceled === false ? readSelection(reply.source, chosen) : null;
      if (!next) {
        if (token && held.current?.token !== token) release({ token });
        forget();
        throw new Error('无法核对所选 WAV 与目标配置，请重新选择。');
      }
      if (held.current?.mayRelease && held.current.token !== next.token) release(held.current);
      held.current = { token: next.token, mayRelease: true };
      setSelection(next);
      setMappingPage(0);
    });
  }

  const checkStatus = useCallback(async (current: Selection) => {
    // The factory lock may change while a save is in flight.
    if (readbackLocked.current) {
      deferredReadback.current = true;
      return null;
    }
    deferredReadback.current = false;
    const result = readStatus(await invoke('develop.import_audio_status', { source_token: current.token }), current);
    if (!alive.current || held.current?.token !== current.token) return null;
    setStatus(result);
    if (result.phase === 'registered' && !held.current.mayRelease) {
      held.current.mayRelease = true;
      onSaved?.();
    }
    if (result.phase === 'failed') held.current.mayRelease = true;
    return result;
  }, [onSaved]);

  useEffect(() => {
    if (!open || !selection || operation) return;
    const polling = status?.phase === 'saving' && !problem;
    if (lockBlocked) {
      if (polling) deferredReadback.current = true;
      return;
    }
    if (deferredReadback.current) {
      void perform('read', () => checkStatus(selection));
      return;
    }
    if (!polling) return;
    const poll = window.setTimeout(() => void perform('read', () => checkStatus(selection)), 750);
    return () => window.clearTimeout(poll);
  }, [checkStatus, lockBlocked, open, operation, perform, problem, selection, status]);

  useEffect(() => {
    if (!open || !submitted || !selection || status?.phase !== 'registered') return;
    if (analysisFeedback && terminalAnalysisPhases.has(analysisFeedback.phase)) return;
    let cancelled = false;
    const pollAnalysis = async () => {
      try {
        const reply = dictionary(await invoke('develop.analysis_status', {
          run_id: selection.run_id,
          audio_id: selection.audio_id,
        }));
        if (cancelled || !alive.current || !reply || typeof reply.phase !== 'string') return;
        const next: AnalysisFeedback = {
          phase: reply.phase,
          judgment: typeof reply.judgment === 'string' ? reply.judgment : null,
          detail: typeof reply.detail === 'string' ? reply.detail : '',
        };
        setAnalysisFeedback(next);
        if (terminalAnalysisPhases.has(next.phase)) {
          onSaved?.();
        }
      } catch {
        // Ignore transient polling failures if analysis_status is mocked out or unavailable.
      }
    };
    const delay = analysisFeedback ? 500 : 120;
    const timer = window.setTimeout(() => { void pollAnalysis(); }, delay);
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [analysisFeedback, onSaved, open, selection, status?.phase, submitted]);

  function submit(event: FormEvent) {
    event.preventDefault();
    if (currentlyBlocked.current || !selection || submitted || pending.current || !held.current?.mayRelease
      || held.current.token !== selection.token || validateImportedDraft(selection.draft)) return;
    const current = selection;
    const draft = current.draft;
    held.current.mayRelease = false;
    setSubmitted(true);
    void perform('save', async () => {
      let detail = '';
      try {
        const reply = await invoke('develop.import_audio_save', { source_token: current.token, request: {
          start_seconds: Number(draft.start), duration_seconds: Number(draft.duration), use_calibration: draft.useCalibration,
          assignments: draft.assignments,
          ...(draft.frameRange && { frame_range: importedWireRange(draft.frameRange) }),
        } });
        readStatus(reply, current);
      } catch (error) { detail = errorMessage(error); }
      if (!alive.current) return;
      try {
        const readback = await checkStatus(current);
        if (readback?.phase === 'registered' || readback?.phase === 'saving') detail = '';
      }
      catch (error) { detail = [detail, errorMessage(error)].filter(Boolean).join('；'); }
      if (alive.current && detail) setProblem(detail);
    });
  }

  function discardSelection() {
    if (lockBlocked || !submitted || !selection || status?.phase !== 'selected' || pending.current) return;
    const current = selection;
    void perform('release', async () => {
      const reply = dictionary(await invoke('develop.import_audio_release', { source_token: current.token }));
      if (!alive.current || held.current?.token !== current.token) return;
      if (!reply || reply.released !== true || !matchesSelection(reply, current)) throw new Error('无法确认已放弃本次选择，请核对导入状态。');
      held.current = null;
      forget();
    });
  }

  function close() {
    if (pending.current) return;
    if (!submitted || status?.phase === 'registered' || status?.phase === 'failed') {
      forget();
      setConfig(null);
      setPage(null);
      setSearch('');
      setAppliedSearch('');
      setCursors([null]);
      setProblem('');
    }
    setOpen(false);
    requestAnimationFrame(() => opener.current?.focus());
  }

  const openerDisabled = lockBlocked || (blocked && !submitted);
  function openDialog() {
    if (openerDisabled) return;
    setOpen(true);
    if (submitted && selection) void perform('read', () => checkStatus(selection));
    else readConfigs('', [null]);
  }

  function updateDraft(next: ImportedDraft) {
    if (selection && !submitted && !currentlyBlocked.current && !pending.current) setSelection({ ...selection, draft: next });
  }

  const draft = selection?.draft;
  const canEdit = !mutationsBlocked && !operation && !submitted;
  const validation = draft ? validateImportedDraft(draft) : '';
  const duration = draft ? importedFileDuration(draft.source) : 0;
  const clipped = draft && Number(draft.start) + Number(draft.duration) > duration + 2 * Number.EPSILON * duration;
  const mapped = new Map(draft?.assignments.flatMap(row => row.kind === 'config' ? [[row.config_channel, row.wav_channel] as const] : []));
  const mappingStart = mappingPage * mappingPageSize;
  const mappingEnd = Math.min(mappingStart + mappingPageSize, draft?.assignments.length ?? 0);

  return <>
    <button ref={opener} type="button" className="secondary" disabled={openerDisabled} title={disabledTitle} onClick={openDialog}>导入音频分析</button>
    {open && createPortal(<div className="modal-backdrop"><section ref={dialog} tabIndex={-1} className="user-modal imported-audio-modal" role="dialog"
      aria-modal="true" aria-labelledby="develop-offline-import-title" aria-busy={operation !== null}
      onKeyDown={event => { if (event.key === 'Escape' && !operation) { event.stopPropagation(); close(); } }}>
      <header className="modal-heading"><h2 id="develop-offline-import-title">导入 WAV</h2>
        <button type="button" aria-label="关闭" disabled={!!operation} onClick={close}>×</button></header>
      {!submitted && <form className="user-form" onSubmit={event => { event.preventDefault(); readConfigs(search.trim(), [null]); }}>
        <label>配置名称<input type="search" maxLength={256} placeholder="搜索检测配置" value={search} disabled={!canEdit} onChange={event => setSearch(event.target.value)} /></label>
        <div className="record-actions">
          <button type="submit" className="secondary" disabled={!canEdit}>搜索</button>
          <button type="button" className="secondary" disabled={!canEdit || cursors.length <= 1} onClick={() => readConfigs(appliedSearch, cursors.slice(0, -1))}>上一批</button>
          <button type="button" className="secondary" disabled={!canEdit || !page?.next} onClick={() => page?.next && readConfigs(appliedSearch, [...cursors, page.next])}>下一批</button>
        </div>
        {page && !page.choices.length && <p role="status">{page.next ? '本批无匹配配置，可继续查看下一批。' : '没有匹配的配置。'}</p>}
        <label>目标配置<select value={config?.config_id ?? ''} disabled={!canEdit || !page?.choices.length} onChange={event => {
          if (!canEdit) return;
          forget(); setProblem(''); setConfig(page?.choices.find(choice => choice.config_id === event.target.value) ?? null);
        }}><option value="">请选择配置</option>{page?.choices.map(choice => <option key={choice.config_id} value={choice.config_id}>
          {choice.config_name || '未命名配置'}（ID {choice.config_id}）</option>)}</select></label>
        <div className="record-actions"><button type="button" className="secondary" disabled={!canEdit || !config} onClick={pick}>
          {draft ? '更换 WAV 文件' : '选择 WAV 文件'}</button></div>
      </form>}
      <form className="user-form" style={submitted ? undefined : { paddingTop: 0 }} onSubmit={submit}>
        {operation && <p role="status">{{ configs: '正在读取配置…', pick: '正在读取 WAV…', save: '正在保存原 WAV 并核对登记…', read: '正在核对本次导入…', release: '正在放弃本次选择…' }[operation]}</p>}
        {problem && <p className="error-banner" role="alert">{problem}</p>}
        {lockBlocked && disabledTitle ? <p role="status">{disabledTitle}。</p>
          : mutationsBlocked && !submitted && <p role="status">录音或工厂资源占用，导入已暂停。</p>}
        {selection && draft && <dl className="imported-audio-meta">
          <dt>WAV 文件</dt><dd>{draft.source.fileName}</dd>
          <dt>目标配置</dt><dd>{draft.source.configName || draft.source.configId}</dd>
          <dt>采样率</dt><dd>{draft.source.sampleRate} Hz</dd>
          <dt>采样格式</dt><dd>{selection.format === 'WAV_PCM' ? 'PCM' : 'IEEE 浮点'} {selection.bits} 位{selection.validBits !== selection.bits && `（有效 ${selection.validBits} 位）`}</dd>
          <dt>通道数</dt><dd>{draft.source.wavChannels}</dd>
          <dt>时长</dt><dd>{formatDuration.format(duration)} 秒（{draft.source.frames} 帧）</dd>
          {submitted && <><dt>运行 ID</dt><dd>{selection.run_id}</dd><dt>录音 ID</dt><dd>{selection.audio_id}</dd></>}
        </dl>}
        {draft && !submitted && <>
          <p>保存完整原 WAV。分析窗口和通道映射用于后续分析。</p>
          <div className="config-input-grid">
            <label>开始时间（秒）<input type="number" min={0} step="any" value={draft.start} disabled={!canEdit} onChange={event => updateDraft({ ...draft, start: event.target.value, frameRange: undefined })} /></label>
            <label>分析时长（秒）<input type="number" min={0} step="any" value={draft.duration} disabled={!canEdit} onChange={event => updateDraft({ ...draft, duration: event.target.value, frameRange: undefined })} /></label>
          </div>
          {validation ? <p className="hardware-warning" role="status">{validation}</p> : clipped && <p className="hardware-warning" role="status">分析窗口将在 WAV 末尾截止。</p>}
          <label className="checkbox-label"><input type="checkbox" checked={draft.useCalibration} disabled={!canEdit}
            onChange={event => updateDraft({ ...draft, useCalibration: event.target.checked })} />应用配置校准</label>
          <fieldset className="imported-audio-mapping" disabled={!canEdit}>
            <legend>通道映射</legend>
            {draft.assignments.slice(mappingStart, mappingEnd).map(row => <label key={row.wav_channel}>WAV 通道 {row.wav_channel + 1} 用途
              <select aria-label={`WAV 通道 ${row.wav_channel + 1} 用途`}
                value={row.kind === 'config' ? `config:${row.config_channel}` : row.kind} onChange={event => {
                const value = event.target.value;
                const wav_channel = row.wav_channel;
                const channel = draft.source.selectedChannels.find(index => `config:${index}` === value);
                if (channel !== undefined && mapped.has(channel) && mapped.get(channel) !== wav_channel) return;
                if (value !== 'chart' && value !== 'ignore' && channel === undefined) return;
                const assignment = channel === undefined ? { wav_channel, kind: value as 'chart' | 'ignore' }
                  : { wav_channel, kind: 'config' as const, config_channel: channel };
                updateDraft({ ...draft, assignments: draft.assignments.map(item => item === row ? assignment : item) });
              }}>
                {draft.source.selectedChannels.map(channel => <option key={channel} value={`config:${channel}`}
                  disabled={mapped.has(channel) && mapped.get(channel) !== row.wav_channel}>映射到 CH{channel + 1}</option>)}
                <option value="chart">仅图表</option><option value="ignore">忽略</option>
              </select></label>)}
            {draft.assignments.length > mappingPageSize && <div className="record-actions">
              <button type="button" className="secondary" disabled={mappingPage === 0} onClick={() => setMappingPage(mappingPage - 1)}>前一组通道</button>
              <span>{mappingStart + 1}–{mappingEnd} / {draft.assignments.length}</span>
              <button type="button" className="secondary" disabled={mappingEnd >= draft.assignments.length} onClick={() => setMappingPage(mappingPage + 1)}>后一组通道</button>
            </div>}
          </fieldset>
        </>}
        {submitted && status?.phase === 'registered' && <p className="success-banner" role="status">录音已保存，待分析</p>}
        {submitted && status?.phase === 'registered' && analysisFeedback && formatAnalysisFeedback(analysisFeedback) && (
          <p className="develop-import-analysis-status" role="status">{formatAnalysisFeedback(analysisFeedback)}</p>
        )}
        {status?.receipt?.warnings.length ? <ul className="hardware-warning">{status.receipt.warnings.map((warning, i) => <li key={i}>{warning}</li>)}</ul> : null}
        {submitted && status?.phase !== 'registered' && (!operation || status) && <p className="hardware-warning" role="status">
          {status ? pendingLabels[status.phase] : '本次导入结果待核对。'} {status?.detail}
          {lockBlocked && <> {readbackLockHint}</>}
        </p>}
        <div className="modal-actions">
          <button type="button" className="secondary" disabled={!!operation} onClick={close}>{submitted ? '关闭' : '取消'}</button>
          {submitted && status?.phase === 'selected' && <button type="button" className="secondary" disabled={lockBlocked || !!operation}
            title={disabledTitle} onClick={discardSelection}>放弃本次选择</button>}
          {submitted && selection && status?.phase !== 'registered' && <button type="button" className="secondary" disabled={lockBlocked || !!operation}
            title={lockBlocked ? readbackLockHint : undefined}
            onClick={() => void perform('read', () => checkStatus(selection))}>核对导入状态</button>}
          {!submitted && <button type="submit" className="primary" disabled={!canEdit || !draft || !!validation}>导入 WAV</button>}
        </div>
      </form>
    </section></div>, document.body)}
  </>;
}
