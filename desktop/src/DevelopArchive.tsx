import { useCallback, useEffect, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { dictionary } from './analysisData';
import { AnalysisDashboard, HistoricalAnalysisDashboard } from './AnalysisDashboard';
import { ArchiveFaultEditor, type ArchiveFaultScope, type ArchiveFaultVersion } from './ArchiveFaultEditor';
import { parseAnalysisResult, type AnalysisState } from './analysisResult';
import { errorMessage, exportDevelopRunAudio, invoke } from './backend';
import { DevelopOfflineImport } from './DevelopOfflineImport';
import type { HistoricalDashboardSelection } from './developHistoricalDashboard';
import { DevelopPlaybackControls, type DevelopPlayback, type DevelopPlaybackTarget } from './developPlayback';
import type { HistoricalAnalysisCache } from './historicalAnalysisCache';
import './DevelopManagementPages.css';

type Cursor = { accepted_at: string; run_id: string };
type Row = {
  run_id: string; config_id: string; config_name: string | null; sn: string | null; model: string | null;
  accepted_at: string; state: string; judgment: 'PASS' | 'FAIL' | null; judgment_source: string; fault_label: string | null;
  fault_type?: string | null;
  ingress_kind: string; causal_revision: string; manual_judgment_revision: string | null;
  latest_successful_attempt: { attempt_id: string; audio_matches_run: boolean } | null;
  audio: { audio_id: string; source_kind: string; container_format: string; sample_rate_hz: number; channel_count: number } | null;
};
type Reply = { available: boolean; entries: Row[]; next_cursor: Cursor | null };
type Outcome = 'PASS' | 'FAIL' | 'unjudged';
type Search = { sn: string; model: string; fault: string; outcomes: Outcome[]; start: string; end: string; useStart: boolean; useEnd: boolean };
type Filters = { sn?: string; model_exact?: string; fault_type?: string; judgments?: Outcome[]; accepted_from_utc?: string; accepted_before_utc?: string };
type SelectedRun = { audioId: string | null; issue: string | null; faultVersion: ArchiveFaultVersion | null };
type ArchiveDialog = { kind: 'history'; target: HistoricalDashboardSelection }
  | { kind: 'preview'; runId: string; audioId: string }
  | { kind: 'playback'; target: DevelopPlaybackTarget };

const judgmentOptions = [['PASS', 'OK'], ['FAIL', 'NG'], ['unjudged', '未判定']] as const;
const emptySearch: Search = { sn: '', model: '', fault: '', outcomes: ['PASS', 'FAIL', 'unjudged'], start: '', end: '', useStart: false, useEnd: false };
const terminal = new Set(['SUCCEEDED', 'FAILED', 'NO_RESULT', 'CANCELED', 'INTERRUPTED']);
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const revision = /^(?:0|[1-9]\d{0,18})$/;
const displayTime = new Intl.DateTimeFormat('sv-SE', { dateStyle: 'short', timeStyle: 'medium', timeZone: 'Asia/Shanghai' });
const maxSelectedRuns = 100;

function dateDisplay(value: string) {
  const date = new Date(value.replace(' ', 'T').replace(' UTC', 'Z'));
  return Number.isNaN(date.getTime()) ? value : displayTime.format(date);
}

function utcFilter(value: string, endInclusive = false) {
  const minutes = value.length === 16;
  const chinaDate = new Date(`${value}${minutes ? ':00' : ''}+08:00`);
  const date = new Date(chinaDate.getTime() + (endInclusive ? (minutes ? 60_000 : 1000) : 0));
  if (Number.isNaN(date.getTime())) throw new Error('请输入有效的检测时间。');
  return date.toISOString().slice(0, 19);
}

function currentChinaTime() {
  return new Date(Date.now() + 8 * 3_600_000).toISOString().slice(0, 19);
}

function replayTarget(row: Row): DevelopPlaybackTarget | null {
  if (!row.audio || !uuid.test(row.run_id) || !uuid.test(row.audio.audio_id) || !terminal.has(row.state)
    || !Number.isInteger(row.audio.channel_count) || row.audio.channel_count < 1) return null;
  return { runId: row.run_id, audioId: row.audio.audio_id, channels: row.audio.channel_count };
}

function historicalTarget(row: Row): HistoricalDashboardSelection | null {
  if (!uuid.test(row.run_id) || !revision.test(row.causal_revision)
    || (row.manual_judgment_revision !== null && !revision.test(row.manual_judgment_revision))) return null;
  const attempt = row.latest_successful_attempt;
  if (attempt && !attempt.audio_matches_run) return null;
  return { runId: row.run_id, configId: row.config_id, causalRevision: row.causal_revision,
    manualRevision: row.manual_judgment_revision, successfulAttemptId: attempt?.attempt_id ?? null };
}

function selectRun(row: Row): SelectedRun {
  const audioId = row.audio && uuid.test(row.audio.audio_id) ? row.audio.audio_id : null;
  let issue = null;
  if (!uuid.test(row.run_id)) issue = '运行编号无法核对';
  else if (!terminal.has(row.state)) issue = '运行尚未结束';
  else if (!audioId) issue = '缺少已登记音频';
  else if (row.ingress_kind !== 'CAPTURED' || row.audio?.source_kind !== 'CAPTURED_AUDIO' || row.audio.container_format !== 'WAV_PCM') {
    issue = '该项音频不属于原生 PCM 录音';
  }
  return { audioId, issue, faultVersion: archiveFaultVersion(row) };
}

function archiveFaultVersion(row: Row): ArchiveFaultVersion | null {
  if (!uuid.test(row.run_id) || !terminal.has(row.state) || !revision.test(row.causal_revision)
    || (row.manual_judgment_revision !== null && !revision.test(row.manual_judgment_revision))) return null;
  return { run_id: row.run_id, state: row.state, causal_revision: row.causal_revision,
    manual_judgment_revision: row.manual_judgment_revision, judgment: row.judgment,
    judgment_source: row.judgment_source, fault_type: row.fault_type ?? null };
}

export function DevelopArchive({ supported, available, exportSupported, importSupported, importPreviewSupported, faultTypesSupported = false, playback, historyCache, onExportingChange, onImportDialogChange }: {
  supported: boolean; available: boolean; exportSupported: boolean; playback?: DevelopPlayback;
  importSupported: boolean;
  importPreviewSupported: boolean;
  faultTypesSupported?: boolean;
  historyCache?: HistoricalAnalysisCache;
  onExportingChange: (active: boolean) => void;
  onImportDialogChange: (open: boolean) => void;
}) {
  const [search, setSearch] = useState(() => {
    const now = currentChinaTime();
    return { ...emptySearch, start: now, end: now };
  });
  const [query, setQuery] = useState<{ filters: Filters; cursors: (Cursor | null)[]; limit: number }>({ filters: {}, cursors: [null], limit: 50 });
  const [version, setVersion] = useState(0);
  const [result, setResult] = useState<Reply | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [selected, setSelected] = useState<Map<string, SelectedRun>>(() => new Map());
  const [selectionError, setSelectionError] = useState('');
  const [selectingAll, setSelectingAll] = useState(false);
  const selectionRequest = useRef<symbol | null>(null);
  const [exporting, setExporting] = useState(false);
  const [notice, setNotice] = useState('');
  const [importOpen, setImportOpen] = useState(false);
  const [dialog, setDialog] = useState<ArchiveDialog | null>(null);
  const [faultScope, setFaultScope] = useState<ArchiveFaultScope | null>(null);
  const [faultNotice, setFaultNotice] = useState('');
  const changeImportDialog = useCallback((open: boolean) => {
    setImportOpen(open);
    onImportDialogChange(open);
  }, [onImportDialogChange]);
  const pageRows = result?.entries ?? [];
  const pageSelected = pageRows.length > 0 && pageRows.every(row => selected.has(row.run_id));
  const visibleSelections = new Map(pageRows.map(row => [row.run_id, selectRun(row)]));
  const selectionIssues = [...selected].flatMap(([runId, entry]) => {
    const visible = visibleSelections.get(runId);
    const changed = visible && (visible.audioId !== entry.audioId || visible.issue !== entry.issue);
    const issue = changed ? '录音登记已变化，请重新勾选' : entry.issue;
    return issue ? [{ runId, issue }] : [];
  });
  const canExport = exportSupported && selected.size > 0 && selectionIssues.length === 0;
  const faultVersions = [...selected.values()].flatMap(entry => entry.faultVersion ? [entry.faultVersion] : []);
  const canEditBatch = faultVersions.length > 0 && faultVersions.length === selected.size;
  const dialogOpen = dialog !== null || faultScope !== null;
  const unavailable = !supported || !available || busy || exporting || selectingAll;
  const blocked = unavailable || importOpen || dialogOpen;
  useEffect(() => {
    if (!dialogOpen) return;
    onImportDialogChange(true);
    return () => onImportDialogChange(false);
  }, [dialogOpen, onImportDialogChange]);

  useEffect(() => {
    if (!available || !supported) setSelectingAll(false);
    return () => { selectionRequest.current = null; };
  }, [available, supported]);

  useEffect(() => {
    if (!supported || !available) { setBusy(false); return; }
    let active = true;
    setBusy(true);
    setError('');
    void invoke<Reply>('runs.archive', { filters: query.filters, cursor: query.cursors.at(-1), limit: query.limit })
      .then(value => {
        if (!active) return;
        setResult(value);
      })
      .catch(err => { if (active) { setError(errorMessage(err)); setResult(null); } })
      .finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [available, query, supported, version]);

  function apply(event: FormEvent) {
    event.preventDefault();
    if (blocked) return;
    try {
      const filters: Filters = {
        sn: search.sn.trim() || undefined,
        model_exact: search.model.trim() || undefined,
        fault_type: search.fault.trim() || undefined,
        judgments: search.outcomes.length === judgmentOptions.length ? undefined
          : judgmentOptions.map(([value]) => value).filter(value => search.outcomes.includes(value)),
        accepted_from_utc: search.useStart ? utcFilter(search.start) : undefined,
        accepted_before_utc: search.useEnd ? utcFilter(search.end, true) : undefined,
      };
      if (filters.accepted_from_utc && filters.accepted_before_utc && filters.accepted_from_utc >= filters.accepted_before_utc) {
        throw new Error('开始时间须早于结束时间。');
      }
      setNotice('');
      setSelectionError('');
      if (JSON.stringify(filters) !== JSON.stringify(query.filters)) setSelected(new Map());
      setQuery(previous => ({ ...previous, filters, cursors: [null] }));
    } catch (err) { setError(errorMessage(err)); }
  }

  function changeSelection(rows: Row[], include: boolean) {
    if (blocked) return;
    const next = new Map(selected);
    for (const row of rows) {
      if (!include) next.delete(row.run_id);
      else if (!next.has(row.run_id)) next.set(row.run_id, selectRun(row));
    }
    setNotice('');
    if (next.size > maxSelectedRuns) {
      setSelectionError(`一次最多可选择 ${maxSelectedRuns} 条，请缩小筛选范围或减少勾选。`);
      return;
    }
    setSelectionError('');
    setSelected(next);
  }

  async function selectAll() {
    if (blocked || selectionRequest.current || !result?.available) return;
    const ticket = Symbol();
    selectionRequest.current = ticket;
    setSelectingAll(true);
    setSelectionError('');
    setNotice('');
    try {
      const reply = await invoke<Reply>('runs.archive', { filters: query.filters, cursor: null, limit: maxSelectedRuns + 1 });
      if (selectionRequest.current !== ticket) return;
      if (!reply?.available || !Array.isArray(reply.entries)) throw new Error('无法读取本次查询的完整范围，请刷新后重试。');
      if (reply.entries.length > maxSelectedRuns || reply.next_cursor !== null) {
        throw new Error(`本次查询超过 ${maxSelectedRuns} 条。请缩小条件后全选，现有勾选已保留。`);
      }
      const entries = new Map(reply.entries.map(row => [row.run_id, selectRun(row)]));
      if (entries.size !== reply.entries.length || reply.entries.some(row => typeof row.run_id !== 'string' || !row.run_id.trim())) {
        throw new Error('筛选结果的运行编号无法核对，请刷新后重试。');
      }
      setSelected(entries);
    } catch (err) {
      if (selectionRequest.current === ticket) setSelectionError(errorMessage(err));
    } finally {
      if (selectionRequest.current === ticket) {
        selectionRequest.current = null;
        setSelectingAll(false);
      }
    }
  }

  async function saveAudio() {
    if (blocked || !canExport) return;
    const selections = [...selected].flatMap(([run_id, entry]) => entry.audioId ? [{ run_id, audio_id: entry.audioId }] : []);
    if (selections.length !== selected.size) return;
    setExporting(true);
    onExportingChange(true);
    setError('');
    setNotice('');
    try {
      const multiple = selections.length > 1;
      const reply = await exportDevelopRunAudio(multiple ? { selections } : selections[0]);
      if (!reply.ok) throw new Error(reply.error.message);
      const outcome = dictionary(reply.value);
      if (outcome?.cancelled === true) return;
      const returned = outcome?.selections;
      if (outcome?.cancelled !== false || (multiple && (!Array.isArray(returned) || returned.length !== selections.length
        || !selections.every((selection, index) => {
          const entry = dictionary(returned[index]);
          return entry?.run_id === selection.run_id && entry.audio_id === selection.audio_id;
        })))) {
        throw new Error('录音 ZIP 保存结果待核对，请检查所选文件。');
      }
      setNotice(multiple ? `已将 ${selections.length} 条录音保存到同一个 ZIP。` : '录音 ZIP 已保存。');
    } catch (err) { setError(errorMessage(err)); }
    finally { setExporting(false); onExportingChange(false); }
  }

  function openFaults(scope: ArchiveFaultScope) {
    if (blocked || !faultTypesSupported) return;
    setNotice('');
    setFaultNotice('');
    setFaultScope(scope);
  }

  const faultSaved = useCallback((scope: ArchiveFaultScope, updated: ArchiveFaultVersion[]) => {
    historyCache?.invalidate(updated.map(target => target.run_id));
    setSelected(previous => {
      if (scope.kind === 'batch') return new Map();
      const next = new Map(previous);
      for (const target of updated) {
        const existing = next.get(target.run_id);
        if (existing) next.set(target.run_id, { ...existing, faultVersion: target });
      }
      return next;
    });
    setFaultScope(null);
    setNotice(scope.kind === 'batch' ? `已修改 ${updated.length} 条运行的故障类型。` : '故障类型已修改。');
    setVersion(value => value + 1);
  }, [historyCache]);

  const faultReadback = useCallback((scope: ArchiveFaultScope, message: string) => {
    historyCache?.invalidate(scope.selected.map(target => target.run_id));
    setSelected(previous => {
      const next = new Map(previous);
      for (const target of scope.selected) next.delete(target.run_id);
      return next;
    });
    setFaultNotice(message);
    setFaultScope(null);
    setVersion(value => value + 1);
  }, [historyCache]);

  const editFault = (scope: ArchiveFaultScope) => <ArchiveFaultEditor scope={scope}
    available={faultTypesSupported && !unavailable && !importOpen} onClose={() => setFaultScope(null)}
    onSaved={faultSaved} onReadback={faultReadback} />;

  const closeDialog = () => setDialog(null);
  const next = result?.next_cursor;
  const tableNotice = busy ? '正在读取运行记录…' : !error && (!result?.available || !result.entries.length)
    ? !supported ? '当前后端未提供运行归档。' : !available ? '当前录音或 PLC 检测正在进行。'
      : result?.available ? '没有符合条件的运行。' : '运行数据库尚未就绪。'
    : null;
  return <section className="panel records-panel develop-archive" aria-labelledby="develop-archive-title">
    <div className="section-title"><h2 id="develop-archive-title">数据管理</h2></div>
    <div className="develop-management-actions develop-archive-actions">
      <button className="secondary" type="button" disabled={blocked} onClick={() => {
        historyCache?.clear();
        setVersion(value => value + 1);
      }}>刷新</button>
      {importSupported && <DevelopOfflineImport blocked={!available || exporting || dialogOpen || selectingAll}
        onDialogChange={changeImportDialog} onSaved={() => { setVersion(value => value + 1); }} />}
      <button className="secondary" type="button" disabled={blocked || !result?.available} onClick={() => void selectAll()}>
        {selectingAll ? '正在读取全部记录…' : '全选'}
      </button>
      <button className="secondary" type="button" disabled={blocked || pageRows.length === 0} aria-pressed={pageSelected}
        onClick={() => changeSelection(pageRows, !pageSelected)}>选当前页</button>
      <button className="secondary" type="button" disabled={blocked || selected.size === 0} onClick={() => {
        setSelected(new Map()); setSelectionError(''); setNotice('');
      }}>清空选择</button>
      {exportSupported && <button className="secondary" type="button" disabled={blocked || !canExport}
        title="导出所选录音的 ZIP" onClick={() => void saveAudio()}>
        {exporting ? '正在导出…' : '导出'}
      </button>}
      {faultTypesSupported && <button className="secondary" type="button" disabled={blocked || !canEditBatch}
        onClick={() => openFaults({ kind: 'batch', selected: faultVersions })}>批量修改故障类型</button>}
      <span className="develop-archive-selected" role="status">已选 {selected.size} 条</span>
    </div>
    <form className="develop-archive-filters" aria-label="数据管理查询" onSubmit={apply}>
      <input aria-label="产品型号" placeholder="产品型号" value={search.model} disabled={blocked} maxLength={128}
        onChange={event => setSearch({ ...search, model: event.target.value })} />
      <input aria-label="SN 码" placeholder="SN" value={search.sn} disabled={blocked} maxLength={128}
        onChange={event => setSearch({ ...search, sn: event.target.value })} />
      <input aria-label="故障类型" placeholder="故障类型" value={search.fault} disabled={blocked} maxLength={128}
        onChange={event => setSearch({ ...search, fault: event.target.value })} />
      <div className="develop-archive-time">
        <label><input type="checkbox" checked={search.useStart} disabled={blocked}
          onChange={event => setSearch({ ...search, useStart: event.target.checked, start: search.start || currentChinaTime() })} />开始</label>
        <input aria-label="开始时间" type="datetime-local" step="1" value={search.start} disabled={blocked || !search.useStart}
          onChange={event => setSearch({ ...search, start: event.target.value })} />
      </div>
      <div className="develop-archive-time">
        <label><input type="checkbox" checked={search.useEnd} disabled={blocked}
          onChange={event => setSearch({ ...search, useEnd: event.target.checked, end: search.end || currentChinaTime() })} />结束</label>
        <input aria-label="结束时间" type="datetime-local" step="1" value={search.end} disabled={blocked || !search.useEnd}
          onChange={event => setSearch({ ...search, end: event.target.value })} />
      </div>
      <div className="develop-archive-outcomes" role="group" aria-label="本地判定">
        <span>本地判定</span>
        {judgmentOptions.map(([value, label]) => <label key={value}>
          <input type="checkbox" checked={search.outcomes.includes(value)} disabled={blocked} onChange={event => setSearch({
            ...search, outcomes: event.target.checked ? [...search.outcomes, value] : search.outcomes.filter(option => option !== value),
          })} />{label}
        </label>)}
      </div>
      <button className="secondary" type="submit" disabled={blocked}>查询</button>
    </form>
    {error && <div className="error-banner" role="alert">{error}</div>}
    {faultNotice && <div className="error-banner" role="alert">{faultNotice}</div>}
    {selectionError && <div className="error-banner" role="alert">{selectionError}</div>}
    {exportSupported && selectionIssues.length > 0 && <details className="develop-archive-selection-issues">
      <summary>{selectionIssues.length} 条已选运行需要调整后才能导出</summary>
      <ul>{selectionIssues.map(({ runId, issue }) => <li key={runId}><code>{runId}</code> {issue}</li>)}</ul>
    </details>}
    {notice && <div className="success-banner" role="status">{notice}</div>}
    <div className="table-wrap develop-archive-table"><table aria-label="运行记录">
      <thead><tr><th>选择</th><th>运行 UUID</th><th>接收时间</th><th>SN</th><th>产品型号</th><th>判定</th>
        <th>判定来源</th><th>故障类型</th><th>查看分析结果</th><th>回放</th></tr></thead>
      <tbody>{pageRows.map(row => {
        const audio = replayTarget(row);
        const history = historicalTarget(row);
        const imported = importPreviewSupported && row.ingress_kind === 'IMPORTED' && row.audio?.source_kind === 'IMPORTED_SOURCE'
          && uuid.test(row.run_id) && uuid.test(row.audio.audio_id) && !history?.successfulAttemptId
          ? { kind: 'preview', runId: row.run_id, audioId: row.audio.audio_id } as const : null;
        const review: ArchiveDialog | null = imported ?? (history ? { kind: 'history', target: history } : null);
        const faultVersion = faultTypesSupported ? archiveFaultVersion(row) : null;
        const editingRow = faultScope?.kind === 'row' && faultScope.selected[0].run_id === row.run_id;
        return <tr key={row.run_id} className={selected.has(row.run_id) ? 'archive-selected' : ''}>
        <td><input type="checkbox" name="archive-run" aria-label={`选择运行 ${row.run_id}`} disabled={blocked}
          checked={selected.has(row.run_id)} onChange={event => changeSelection([row], event.target.checked)} /></td>
        <td><span className="develop-archive-run-id" title={row.run_id}>{row.run_id}</span></td>
        <td className="nowrap">{dateDisplay(row.accepted_at)}</td><td>{row.sn || '—'}</td><td>{row.model || '—'}</td>
        <td><span className={`label-badge ${row.judgment === 'PASS' ? 'ok' : row.judgment === 'FAIL' ? 'ng' : ''}`}>
          {row.judgment === 'PASS' ? 'OK' : row.judgment === 'FAIL' ? 'NG' : row.state === 'ACTIVE' ? '进行中' : '未判定'}
        </span></td>
        <td>{row.judgment_source === 'AUTOMATIC' ? '自动' : row.judgment_source === 'MANUAL' ? '人工' : '—'}</td>
        <td>{editingRow ? editFault(faultScope) : faultVersion
          ? <button type="button" className="secondary compact develop-archive-fault-button" disabled={blocked}
            aria-label={`修改故障类型 ${row.run_id}`} onClick={() => openFaults({ kind: 'row', selected: [faultVersion] })}>
            {row.fault_label || '请选择'} <span aria-hidden="true">▾</span>
          </button> : row.fault_label || '—'}</td>
        <td><button className="secondary compact" type="button" disabled={blocked || !review}
          onClick={() => { if (review) setDialog(review); }}>{imported ? '声学预览' : '查看分析结果'}</button></td>
        <td><button className="secondary compact" type="button" disabled={blocked || !playback || !audio}
          aria-label={`回放运行 ${row.run_id}`} onClick={() => { if (audio) setDialog({ kind: 'playback', target: audio }); }}>回放</button></td>
      </tr>;
      })}
        {tableNotice && <tr><td colSpan={10} className="develop-archive-empty"><span role="status">{tableNotice}</span></td></tr>}
      </tbody>
    </table></div>
    <div className="develop-management-pagination">
      <label>每页<select aria-label="每页" value={query.limit} disabled={blocked}
        onChange={event => { const limit = Number(event.target.value); setQuery(previous => ({ ...previous, limit, cursors: [null] })); }}>
        {[20, 50, 100, 200].map(limit => <option key={limit}>{limit}</option>)}
      </select></label>
      <button type="button" className="secondary" disabled={blocked || query.cursors.length === 1}
        onClick={() => setQuery(previous => ({ ...previous, cursors: previous.cursors.slice(0, -1) }))}>上一页</button>
      <button type="button" className="secondary" disabled={blocked || !next}
        onClick={() => { if (next) setQuery(previous => ({ ...previous, cursors: [...previous.cursors, next] })); }}>下一页</button>
      <span>第 {query.cursors.length} 页</span>
    </div>
    {faultScope?.kind === 'batch' && editFault(faultScope)}
    {dialog?.kind === 'preview' && <ImportedAcousticPreview {...dialog} onClose={closeDialog} />}
    {dialog?.kind === 'history' && <ArchiveDetail title="历史分析结果" wide onClose={closeDialog}>
      <HistoricalAnalysisDashboard selection={dialog.target} available={!unavailable} cache={historyCache} />
    </ArchiveDetail>}
    {dialog?.kind === 'playback' && playback && <ArchiveDetail title="录音回放" onClose={closeDialog}>
      <DevelopPlaybackControls target={dialog.target} controller={playback} available={!unavailable} />
    </ArchiveDetail>}
  </section>;
}

function ArchiveDetail({ title, wide = false, onClose, children }: { title: string; wide?: boolean; onClose: () => void; children: ReactNode }) {
  return createPortal(<div className="modal-backdrop"><section className={`user-modal ${wide ? 'develop-archive-wide' : 'develop-archive-player'}`}
    role="dialog" aria-modal="true" aria-labelledby="develop-archive-detail-title"
    onKeyDown={event => { if (event.key === 'Escape') { event.stopPropagation(); onClose(); } }}>
    <header className="modal-heading"><h2 id="develop-archive-detail-title">{title}</h2>
      <button className="secondary" type="button" autoFocus onClick={onClose}>关闭</button></header>
    <div className="develop-archive-dialog-content">{children}</div>
  </section></div>, document.body);
}

function ImportedAcousticPreview({ runId, audioId, onClose }: { runId: string; audioId: string; onClose: () => void }) {
  const [status, setStatus] = useState<AnalysisState>({ phase: 'running' });
  const [notice, setNotice] = useState('');
  const [revision, setRevision] = useState(0);
  const retry = () => setRevision(value => value + 1);
  useEffect(() => {
    let active = true;
    setStatus({ phase: 'running' });
    void invoke('runs.analyze_import_preview', { run_id: runId, audio_id: audioId }).then(value => {
      if (!active) return;
      const reply = dictionary(value);
      const result = parseAnalysisResult({ ...dictionary(reply?.analysis), judgment: null });
      if (reply?.run_id !== runId || reply.audio_id !== audioId || !result) throw new Error('无法核对本次导入录音的声学数据。');
      const missingReference = Array.isArray(reply.unverified_golden_channels) && reply.unverified_golden_channels.length > 0;
      setNotice([reply.requires_ai === true ? '此录音的 AI 分析尚待执行。' : '',
        missingReference ? '所配黄金样本缺少本次录音的冻结凭据。' : ''].filter(Boolean).join(''));
      setStatus({ phase: 'complete', result });
    }).catch(error => { if (active) setStatus({ phase: 'failed', detail: errorMessage(error) }); });
    return () => { active = false; };
  }, [audioId, revision, runId]);
  return <ArchiveDetail title="离线录音声学预览" wide onClose={onClose}>
    {notice && <p role="status">{notice}</p>}
    <AnalysisDashboard analysis={{ key: `${runId}:${audioId}`, status, partial: false, retry, current: null, ai: null, spectrumExport: null }}
      judgment={null} judgmentPending={false} developDefault />
  </ArchiveDetail>;
}
