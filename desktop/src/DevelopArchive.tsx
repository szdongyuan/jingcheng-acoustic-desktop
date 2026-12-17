import { useCallback, useEffect, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { dictionary } from './analysisData';
import { AnalysisDashboard, HistoricalAnalysisDashboard } from './AnalysisDashboard';
import { ArchiveAiInferenceDialog } from './ArchiveAiInferenceDialog';
import { ArchiveFaultEditor, type ArchiveFaultScope, type ArchiveFaultVersion } from './ArchiveFaultEditor';
import { parseAnalysisResult, type AnalysisState } from './analysisResult';
import { errorMessage, exportDevelopRunAudio, exportDevelopRunData, invoke, type RunDataExportOptions } from './backend';
import { DevelopOfflineImport } from './DevelopOfflineImport';
import type { HistoricalDashboardSelection } from './developHistoricalDashboard';
import { DevelopPlaybackControls, resolveDefaultPlaybackChannel, verifiedChannelIds, type DevelopPlayback, type DevelopPlaybackTarget } from './developPlayback';
import type { HistoricalAnalysisCache } from './historicalAnalysisCache';
import { isRunId, isUuid4 } from './runId';
import './DevelopManagementPages.css';

type Cursor = { accepted_at: string; run_id: string };
type ArchiveAiModelScore = {
  display_name: string;
  is_deciding: boolean;
  is_headline: boolean;
  status: string;
  score: number | null;
  passed: boolean | null;
};
type Row = {
  run_id: string; config_id: string; config_name: string | null; sn: string | null; model: string | null;
  torque?: number | null; torque_source?: string | null; torque_status?: string | null;
  ai_score?: number | null; ai_model_scores?: ArchiveAiModelScore[] | null;
  accepted_at: string; state: string; judgment: 'PASS' | 'FAIL' | null; judgment_source: string; fault_label: string | null;
  fault_type?: string | null;
  selected_channels?: number[] | null;
  vibration_view_channel_index?: number | null;
  vibration_channel_indices?: number[] | null;
  default_playback_channel?: number | null;
  ingress_kind: string; causal_revision: string; manual_judgment_revision: string | null;
  latest_successful_attempt: { attempt_id: string; audio_matches_run: boolean } | null;
  audio: { audio_id: string; source_kind: string; container_format: string; sample_rate_hz: number; channel_count: number } | null;
};
type Reply = { available: boolean; entries: Row[]; next_cursor: Cursor | null };
type Outcome = 'PASS' | 'FAIL' | 'unjudged';
type Search = { sn: string; model: string; fault: string; outcomes: Outcome[]; start: string; end: string; useStart: boolean; useEnd: boolean };
type Filters = { sn?: string; model_exact?: string; fault_type?: string; judgments?: Outcome[]; accepted_from_utc?: string; accepted_before_utc?: string };
type SelectedRun = { audioId: string | null; issue: string | null; faultVersion: ArchiveFaultVersion | null; terminal: boolean; judgment?: Row['judgment'] };
type ArchiveDialog = { kind: 'history'; runId: string; fallbackRow: Row; fallbackTarget: HistoricalDashboardSelection }
  | { kind: 'preview'; runId: string; audioId: string }
  | { kind: 'playback'; target: DevelopPlaybackTarget };
type DeleteBatchReport = {
  deleted_run_ids: string[];
  partial_run_ids: string[];
  rejected_run_ids: string[];
  not_found_run_ids: string[];
  unattempted_run_ids: string[];
  restart_required: boolean;
  items: { run_id: string; status: string; database_committed: boolean; message: string; residual_paths: string[] }[];
};

const judgmentOptions = [['PASS', 'OK'], ['FAIL', 'NG'], ['unjudged', '未判定']] as const;
const emptySearch: Search = { sn: '', model: '', fault: '', outcomes: ['PASS', 'FAIL', 'unjudged'], start: '', end: '', useStart: false, useEnd: false };
const terminal = new Set(['SUCCEEDED', 'FAILED', 'NO_RESULT', 'CANCELED', 'INTERRUPTED']);
const revision = /^(?:0|[1-9]\d{0,18})$/;
const displayTime = new Intl.DateTimeFormat('sv-SE', { dateStyle: 'short', timeStyle: 'medium', timeZone: 'Asia/Shanghai' });
const maxSelectedRuns = 100;
const maxDataSelectedRuns = 10_000;
const deleteCaptureTitle = '当前正在录音，录音结束后可删除记录';
const defaultDataExportOptions: RunDataExportOptions = {
  include_excel: true,
  include_audio: true,
  include_database: true,
  include_current_csv: false,
};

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

function validAiScore(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 && value <= 1;
}

function formatAiScore(value: unknown): string {
  return validAiScore(value) ? value.toFixed(3) : '—';
}

function aiScoreFaultLabel(status: string): string {
  if (status === 'timeout') return '超时';
  if (status === 'missing_score') return '缺分';
  return '异常';
}

function formatAiScoreTooltip(models: unknown): string | undefined {
  if (!Array.isArray(models) || models.length <= 1) return undefined;
  const lines: string[] = [];
  for (const item of models) {
    const model = dictionary(item);
    if (!model || typeof model.display_name !== 'string' || !model.display_name.trim()
      || typeof model.is_deciding !== 'boolean' || typeof model.is_headline !== 'boolean'
      || typeof model.status !== 'string') continue;
    const role = model.is_deciding
      ? (model.is_headline ? '决定项·主评分' : '决定项')
      : (model.is_headline ? '仅参考·主评分' : '仅参考');
    const value = validAiScore(model.score) ? model.score.toFixed(3) : aiScoreFaultLabel(model.status);
    lines.push(`${model.display_name} (${role}): ${value}`);
  }
  return lines.length > 1 ? lines.join('\n') : undefined;
}

function replayTarget(row: Row): DevelopPlaybackTarget | null {
  if (!row.audio || !isRunId(row.run_id) || !isUuid4(row.audio.audio_id) || !terminal.has(row.state)
    || !Number.isInteger(row.audio.channel_count) || row.audio.channel_count < 1) return null;
  const channels = row.audio.channel_count;
  const channelIds = verifiedChannelIds(row.ingress_kind, row.selected_channels, channels);
  const defaultChannelId = resolveDefaultPlaybackChannel(
    row.ingress_kind, channels, channelIds, row.vibration_view_channel_index, row.default_playback_channel, row.vibration_channel_indices,
  );
  return { runId: row.run_id, audioId: row.audio.audio_id, channels, channelIds, defaultChannelId };
}

function historicalTarget(row: Row): HistoricalDashboardSelection | null {
  if (!isRunId(row.run_id) || !revision.test(row.causal_revision)
    || (row.manual_judgment_revision !== null && !revision.test(row.manual_judgment_revision))) return null;
  const attempt = row.latest_successful_attempt;
  if (attempt && !attempt.audio_matches_run) return null;
  return { runId: row.run_id, configId: row.config_id, causalRevision: row.causal_revision,
    manualRevision: row.manual_judgment_revision, successfulAttemptId: attempt?.attempt_id ?? null };
}

function selectRun(row: Row): SelectedRun {
  const audioId = row.audio && isUuid4(row.audio.audio_id) ? row.audio.audio_id : null;
  let issue = null;
  if (!isRunId(row.run_id)) issue = '运行编号无法核对';
  else if (!terminal.has(row.state)) issue = '运行尚未结束';
  else if (!audioId) issue = '缺少已登记音频';
  else if (row.ingress_kind !== 'CAPTURED' || row.audio?.source_kind !== 'CAPTURED_AUDIO'
    || (row.audio.container_format !== 'WAV_PCM' && row.audio.container_format !== 'WAV_IEEE_FLOAT')) {
    issue = '该项音频不属于原生 WAV 录音';
  }
  return { audioId, issue, faultVersion: archiveFaultVersion(row), terminal: terminal.has(row.state), judgment: row.judgment };
}

function archiveFaultVersion(row: Row): ArchiveFaultVersion | null {
  if (!isRunId(row.run_id) || !terminal.has(row.state) || !revision.test(row.causal_revision)
    || (row.manual_judgment_revision !== null && !revision.test(row.manual_judgment_revision))) return null;
  return { run_id: row.run_id, state: row.state, causal_revision: row.causal_revision,
    manual_judgment_revision: row.manual_judgment_revision, judgment: row.judgment,
    judgment_source: row.judgment_source, fault_type: row.fault_type ?? null };
}

export function DevelopArchive({ supported, available, captureActive = false, exportSupported, dataExportSupported = false, deleteSupported = false, selectIdsSupported = false, importSupported, importPreviewSupported, faultTypesSupported = false, aiInferSupported = false, canAiInfer = false, playback, historyCache, onExportingChange, onImportDialogChange, onRunsDeleted }: {
  supported: boolean; available: boolean; captureActive?: boolean; exportSupported: boolean; playback?: DevelopPlayback;
  dataExportSupported?: boolean;
  deleteSupported?: boolean;
  selectIdsSupported?: boolean;
  importSupported: boolean;
  importPreviewSupported: boolean;
  faultTypesSupported?: boolean;
  aiInferSupported?: boolean;
  canAiInfer?: boolean;
  historyCache?: HistoricalAnalysisCache;
  onExportingChange: (active: boolean) => void;
  onImportDialogChange: (open: boolean) => void;
  onRunsDeleted?: (deletedRunIds: string[]) => void;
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
  const [queryError, setQueryError] = useState('');
  const [selected, setSelected] = useState<Map<string, SelectedRun>>(() => new Map());
  const [selectionError, setSelectionError] = useState('');
  const [selectingAll, setSelectingAll] = useState(false);
  const selectionRequest = useRef<symbol | null>(null);
  const [exporting, setExporting] = useState(false);
  const [exportDialogOpen, setExportDialogOpen] = useState(false);
  const [aiInferOpen, setAiInferOpen] = useState(false);
  const aiInferButton = useRef<HTMLButtonElement>(null);
  const [exportOptions, setExportOptions] = useState<RunDataExportOptions>(defaultDataExportOptions);
  const [deleting, setDeleting] = useState(false);
  const [deleteConfirmIds, setDeleteConfirmIds] = useState<string[] | null>(null);
  const [notice, setNotice] = useState('');
  const [importOpen, setImportOpen] = useState(false);
  const [dialog, setDialog] = useState<ArchiveDialog | null>(null);
  const [faultScope, setFaultScope] = useState<ArchiveFaultScope | null>(null);
  const [faultAnchor, setFaultAnchor] = useState<HTMLElement | null>(null);
  const [faultNotice, setFaultNotice] = useState('');
  const changeImportDialog = useCallback((open: boolean) => {
    setImportOpen(open);
    onImportDialogChange(open);
  }, [onImportDialogChange]);
  const pageRows = result?.entries ?? [];
  const pageSelected = pageRows.length > 0 && pageRows.every(row => selected.has(row.run_id));
  const visibleSelections = new Map(pageRows.map(row => [row.run_id, selectRun(row)]));
  const selectionIssues = dataExportSupported ? [] : [...selected].flatMap(([runId, entry]) => {
    const visible = visibleSelections.get(runId);
    const changed = visible && (visible.audioId !== entry.audioId || visible.issue !== entry.issue);
    const issue = changed ? '录音登记已变化，请重新勾选' : entry.issue;
    return issue ? [{ runId, issue }] : [];
  });
  const canExport = dataExportSupported ? selected.size > 0 : (exportSupported && selected.size > 0 && selectionIssues.length === 0);
  const selectedRunIds = [...selected.keys()];
  const faultVersions = [...selected.values()].flatMap(entry => entry.faultVersion ? [entry.faultVersion] : []);
  const allKnownTerminal = [...selected.values()].every(entry => entry.terminal !== false);
  const canEditBatch = selectedRunIds.length > 0 && selectedRunIds.length <= maxSelectedRuns && allKnownTerminal;
  const dialogOpen = dialog !== null || faultScope?.kind === 'batch' || exportDialogOpen || deleteConfirmIds !== null || aiInferOpen;
  const unavailable = !supported || !available || busy || exporting || deleting || selectingAll;
  const aiInferDisabledReason = !canAiInfer ? '仅管理员或工程师可执行批量 AI 模型推理'
    : captureActive ? '当前正在录音，录音结束后可执行 AI 模型推理'
      : unavailable || importOpen || dialogOpen || faultScope !== null ? '当前存在进行中的操作或弹窗，请先完成后再试'
        : selected.size === 0 ? '请先勾选至少 1 条历史运行记录' : undefined;
  const blocked = unavailable || importOpen || dialogOpen;
  const captureBlocked = blocked || captureActive;
  const playbackAvailable = !unavailable && !captureActive;
  const deleteAvailable = available && !captureActive;
  const playbackTitle = captureActive ? '当前正在录音，录音结束后可回放录音' : undefined;
  const selectionLimit = dataExportSupported || selectIdsSupported ? maxDataSelectedRuns : maxSelectedRuns;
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
    // A reload after capture must not erase the outcome of an interrupted delete.
    setQueryError('');
    void invoke<Reply>('runs.archive', { filters: query.filters, cursor: query.cursors.at(-1), limit: query.limit })
      .then(value => {
        if (!active) return;
        setResult(value);
      })
      .catch(err => { if (active) setQueryError(errorMessage(err)); })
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
      setError('');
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
    if (next.size > selectionLimit) {
      setSelectionError(`一次最多可选择 ${selectionLimit} 条，请缩小筛选范围或减少勾选。`);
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
      if (selectIdsSupported) {
        const reply = await invoke<{ available?: boolean; run_ids?: unknown; total_matched?: number; truncated?: boolean }>('runs.archive_select_ids', { filters: query.filters });
        if (selectionRequest.current !== ticket) return;
        if (!reply?.available || !Array.isArray(reply.run_ids)) throw new Error('无法读取本次查询的全部运行编号，请刷新后重试。');
        const visibleById = new Map(pageRows.map(row => [row.run_id, row]));
        const entries = new Map<string, SelectedRun>();
        for (const id of reply.run_ids) {
          if (!isRunId(id) || entries.has(id)) throw new Error('筛选结果的运行编号无法核对，请刷新后重试。');
          const row = visibleById.get(id);
          entries.set(id, row ? selectRun(row) : { audioId: null, issue: null, faultVersion: null, terminal: true });
        }
        setSelected(entries);
        if (reply.truncated) {
          setNotice(`已选中前 ${entries.size} 条（共匹配 ${reply.total_matched ?? entries.size} 条），如需全部导出请缩小筛选条件。`);
        }
        return;
      }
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

  async function saveData(options: RunDataExportOptions) {
    if (exporting || deleting || selected.size === 0) return;
    const runIds = [...selected.keys()];
    setExporting(true);
    onExportingChange(true);
    setError('');
    setNotice('');
    try {
      const reply = await exportDevelopRunData({ run_ids: runIds, options });
      if (!reply.ok) throw new Error(reply.error.message);
      const outcome = dictionary(reply.value);
      if (outcome?.cancelled === true) return;
      const counts = dictionary(outcome?.counts);
      if (outcome?.cancelled !== false || !counts) {
        throw new Error('数据导出结果待核对，请检查所选文件。');
      }
      setExportDialogOpen(false);
      const exportedRuns = Number(counts.exported_runs ?? 0);
      const skippedRuns = Number(counts.skipped_runs ?? 0);
      const audioSkipped = Number(counts.audio_runs_skipped ?? 0);
      const currentSkipped = Number(counts.current_runs_skipped ?? 0);
      const summaryParts = [`已导出 ${exportedRuns} 条记录`];
      if (options.include_audio) summaryParts.push(`音频 ${Number(counts.audio_files_emitted ?? 0)} 个文件`);
      if (options.include_current_csv) summaryParts.push(`电流 ${Number(counts.current_runs_emitted ?? 0)} 条`);
      const skippedCount = skippedRuns + audioSkipped + currentSkipped;
      if (skippedCount > 0) summaryParts.push(`跳过异常或缺失项 ${skippedCount} 处`);
      setNotice(`${summaryParts.join('，')}。`);
    } catch (err) {
      setError(errorMessage(err));
      setExportDialogOpen(false);
    } finally {
      setExporting(false);
      onExportingChange(false);
    }
  }

  async function confirmDelete(runIds: string[]) {
    if (!deleteAvailable || deleting || exporting || runIds.length === 0) return;
    setDeleting(true);
    onExportingChange(true);
    setError('');
    setNotice('');
    try {
      const report = await invoke<DeleteBatchReport>('runs.archive_delete', { run_ids: runIds });
      const committed = [...report.deleted_run_ids, ...report.partial_run_ids];
      if (committed.length > 0) {
        // The App owns invalidation when it also holds a pinned test dashboard.
        if (onRunsDeleted) onRunsDeleted(committed);
        else historyCache?.invalidate(committed);
        setSelected(previous => {
          const next = new Map(previous);
          for (const id of committed) next.delete(id);
          return next;
        });
        if (dialog && (('runId' in dialog && committed.includes(dialog.runId))
          || ('target' in dialog && committed.includes(dialog.target.runId)))) {
          setDialog(null);
        }
        const remainingOnPage = pageRows.filter(row => !committed.includes(row.run_id));
        if (remainingOnPage.length === 0 && query.cursors.length > 1) {
          setQuery(previous => ({ ...previous, cursors: [null] }));
        } else {
          setVersion(value => value + 1);
        }
      }
      const messages: string[] = [];
      if (report.deleted_run_ids.length > 0) messages.push(`已删除 ${report.deleted_run_ids.length} 条运行记录`);
      if (report.partial_run_ids.length > 0) {
        const residuals = report.items.filter(item => item.status === 'partial_file_remains').flatMap(item => item.residual_paths);
        messages.push(`${report.partial_run_ids.length} 条数据库已删除但文件残留（${residuals.slice(0, 3).join('；')}）`);
      }
      if (report.rejected_run_ids.length > 0) messages.push(`${report.rejected_run_ids.length} 条正在运行或分析中，已跳过`);
      if (report.not_found_run_ids.length > 0) messages.push(`${report.not_found_run_ids.length} 条记录不存在`);
      const preempted = !report.restart_required && report.unattempted_run_ids.length > 0;
      if (preempted) messages.push(`有 ${report.unattempted_run_ids.length} 条因正在录音暂未删除，请稍后重试`);
      if (report.restart_required) {
        setError(`删除提交状态待核对，已停止后续删除（未处理 ${report.unattempted_run_ids.length} 条），请检查后重启应用。`);
      } else if (report.partial_run_ids.length > 0 || (preempted && committed.length === 0)) {
        setError(messages.join('；'));
      } else if (messages.length > 0) {
        setNotice(`${messages.join('；')}。`);
      }
      setDeleteConfirmIds(null);
    } catch (err) {
      setError(errorMessage(err));
      setDeleteConfirmIds(null);
    } finally {
      setDeleting(false);
      onExportingChange(false);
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

  function openFaults(scope: ArchiveFaultScope, anchor: HTMLElement | null = null, fromHistoryDialog = false) {
    if ((fromHistoryDialog ? unavailable || importOpen : blocked) || !faultTypesSupported) return;
    setNotice('');
    setFaultNotice('');
    setFaultAnchor(anchor);
    setFaultScope(scope);
  }

  const closeFaults = useCallback(() => {
    setFaultScope(null);
    setFaultAnchor(null);
  }, []);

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
    setFaultAnchor(null);
    setNotice(scope.kind === 'batch' ? `已修改 ${updated.length} 条运行的故障类型。` : '故障类型已修改。');
    setVersion(value => value + 1);
  }, [historyCache]);

  const faultReadback = useCallback((scope: ArchiveFaultScope, message: string) => {
    const affectedIds = scope.kind === 'batch' ? scope.runIds : scope.selected.map(target => target.run_id);
    historyCache?.invalidate(affectedIds);
    setSelected(previous => {
      const next = new Map(previous);
      for (const id of affectedIds) next.delete(id);
      return next;
    });
    setFaultNotice(message);
    setFaultScope(null);
    setFaultAnchor(null);
    setVersion(value => value + 1);
  }, [historyCache]);

  const editFault = (scope: ArchiveFaultScope) => <ArchiveFaultEditor
    key={scope.kind === 'row' ? `row:${scope.selected[0].run_id}` : `batch:${scope.runIds.length}`}
    scope={scope} anchorEl={scope.kind === 'row' ? faultAnchor : null}
    available={faultTypesSupported && !unavailable && !importOpen} onClose={closeFaults}
    onSaved={faultSaved} onReadback={faultReadback} />;

  const closeDialog = useCallback(() => {
    closeFaults();
    setDialog(null);
  }, [closeFaults]);
  const historyRows = pageRows.filter(row => {
    const history = historicalTarget(row);
    const imported = importPreviewSupported && row.ingress_kind === 'IMPORTED' && row.audio?.source_kind === 'IMPORTED_SOURCE'
      && isRunId(row.run_id) && isUuid4(row.audio.audio_id) && !history?.successfulAttemptId;
    return !imported && history !== null;
  });
  const activeHistoryRow = dialog?.kind === 'history'
    ? (pageRows.find(row => row.run_id === dialog.runId) ?? dialog.fallbackRow)
    : null;
  const activeHistoryTarget = dialog?.kind === 'history'
    ? (activeHistoryRow ? (historicalTarget(activeHistoryRow) ?? dialog.fallbackTarget) : dialog.fallbackTarget)
    : null;
  const activeHistoryAudio = activeHistoryRow ? replayTarget(activeHistoryRow) : null;
  const activeHistoryFault = activeHistoryRow && faultTypesSupported ? archiveFaultVersion(activeHistoryRow) : null;
  const activeHistoryIndex = activeHistoryRow ? historyRows.findIndex(row => row.run_id === activeHistoryRow.run_id) : -1;
  const previousHistoryRow = activeHistoryIndex > 0 ? historyRows[activeHistoryIndex - 1] : null;
  const nextHistoryRow = activeHistoryIndex >= 0 && activeHistoryIndex + 1 < historyRows.length
    ? historyRows[activeHistoryIndex + 1]
    : null;
  useEffect(() => {
    if (dialog?.kind !== 'history' || !historyCache || unavailable) return;
    let active = true;
    const adjacent = [nextHistoryRow, previousHistoryRow]
      .map(row => (row ? historicalTarget(row) : null))
      .filter((target): target is NonNullable<typeof target> => target !== null);
    if (adjacent.length > 0) historyCache.prefetch(adjacent, () => active);
    return () => { active = false; };
  }, [dialog?.kind, historyCache, unavailable, nextHistoryRow, previousHistoryRow]);
  const navigateHistoryRow = useCallback((targetRow: Row | null) => {
    if (!targetRow) return;
    const nextTarget = historicalTarget(targetRow);
    if (!nextTarget) return;
    if (activeHistoryAudio) playback?.release(activeHistoryAudio);
    closeFaults();
    setDialog({ kind: 'history', runId: targetRow.run_id, fallbackRow: targetRow, fallbackTarget: nextTarget });
  }, [activeHistoryAudio, closeFaults, playback]);

  useEffect(() => {
    if (dialog?.kind !== 'history') return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (faultScope !== null || exportDialogOpen || deleteConfirmIds !== null) return;
      const target = event.target as HTMLElement | null;
      const tag = target?.tagName;
      if (tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA' || target?.isContentEditable) return;
      if (event.key === 'ArrowLeft' && previousHistoryRow) {
        event.preventDefault();
        navigateHistoryRow(previousHistoryRow);
      } else if (event.key === 'ArrowRight' && nextHistoryRow) {
        event.preventDefault();
        navigateHistoryRow(nextHistoryRow);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [deleteConfirmIds, dialog?.kind, exportDialogOpen, faultScope, navigateHistoryRow, nextHistoryRow, previousHistoryRow]);

  const next = result?.next_cursor;
  const tableNotice = busy && pageRows.length === 0 ? '正在读取运行记录…' : !queryError && !error && (!result?.available || !result.entries.length)
    ? !supported ? '当前后端未提供运行归档。' : !available ? '当前录音正在进行或后端暂不可用。'
      : result?.available ? '没有符合条件的运行。' : '运行数据库尚未就绪。'
    : null;
  const archiveError = error || queryError || faultNotice || selectionError;
  return <section className="panel records-panel develop-archive" aria-labelledby="develop-archive-title">
    <div className="section-title">
      <h2 id="develop-archive-title">数据管理</h2>
      <div className="develop-archive-title-notices">
        {archiveError && <span className="error-banner inline-banner" role="alert" title={archiveError}><span>!</span><div>{archiveError}</div></span>}
        {notice && <span className="success-banner inline-banner" role="status" title={notice}>{notice}</span>}
      </div>
    </div>
    <div className="develop-management-actions develop-archive-actions">
      <button className="secondary" type="button" disabled={blocked} onClick={() => { setError(''); setVersion(value => value + 1); }}>刷新</button>
      {importSupported && <DevelopOfflineImport blocked={!available || captureActive || exporting || dialogOpen || selectingAll}
        disabledTitle={captureActive ? '当前正在录音，录音结束后可导入音频' : undefined}
        onDialogChange={changeImportDialog} onSaved={() => { setVersion(value => value + 1); }} />}
      <button className="secondary" type="button" disabled={blocked || !result?.available} onClick={() => void selectAll()}>
        {selectingAll ? '正在读取全部记录…' : '全选'}
      </button>
      <button className="secondary" type="button" disabled={blocked || pageRows.length === 0} aria-pressed={pageSelected}
        onClick={() => changeSelection(pageRows, !pageSelected)}>选当前页</button>
      <button className="secondary" type="button" disabled={blocked || selected.size === 0} onClick={() => {
        setSelected(new Map()); setSelectionError(''); setNotice('');
      }}>清空选择</button>
      {(exportSupported || dataExportSupported) && <button className="secondary" type="button" disabled={blocked || !canExport}
        title={dataExportSupported ? '导出 Excel、音频、数据库副本或电流 CSV' : '导出所选录音的 ZIP'}
        onClick={() => {
          if (dataExportSupported) {
            setNotice('');
            setError('');
            setExportDialogOpen(true);
          } else {
            void saveAudio();
          }
        }}>
        {exporting ? '正在导出…' : '导出'}
      </button>}
      {aiInferSupported && <button className="secondary" type="button" ref={aiInferButton} disabled={!!aiInferDisabledReason}
        title={aiInferDisabledReason ?? '对已选历史录音执行只读 AI 模型批量推理'} onClick={() => setAiInferOpen(true)}>AI 模型推理</button>}
      {faultTypesSupported && <button className="secondary" type="button" disabled={blocked || !canEditBatch}
        title={selected.size > maxSelectedRuns ? `单次批量修改最多支持 ${maxSelectedRuns} 条，当前已选 ${selected.size} 条` : undefined}
        onClick={() => openFaults({ kind: 'batch', runIds: selectedRunIds, selected: faultVersions })}>批量修改故障类型</button>}
      {deleteSupported && <button className="secondary develop-danger" type="button" disabled={captureBlocked || selected.size === 0}
        title={captureActive ? deleteCaptureTitle : undefined} onClick={() => setDeleteConfirmIds([...selected.keys()])}>批量删除</button>}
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
    {exportSupported && selectionIssues.length > 0 && <details className="develop-archive-selection-issues">
      <summary>{selectionIssues.length} 条已选运行需要调整后才能导出</summary>
      <ul>{selectionIssues.map(({ runId, issue }) => <li key={runId}><code>{runId}</code> {issue}</li>)}</ul>
    </details>}
    <div className="table-wrap develop-archive-table" data-busy={busy ? 'true' : 'false'}><table aria-label="运行记录">
      <thead><tr><th>选择</th><th>运行编号</th><th>接收时间</th><th>SN</th><th>产品型号</th><th>扭矩</th><th>AI评分</th><th>判定</th>
        <th>判定来源</th><th>故障类型</th><th>查看分析结果</th><th>回放</th>{deleteSupported && <th>删除</th>}</tr></thead>
      <tbody>{pageRows.map(row => {
        const audio = replayTarget(row);
        const history = historicalTarget(row);
        const imported = importPreviewSupported && row.ingress_kind === 'IMPORTED' && row.audio?.source_kind === 'IMPORTED_SOURCE'
          && isRunId(row.run_id) && isUuid4(row.audio.audio_id) && !history?.successfulAttemptId
          ? { kind: 'preview', runId: row.run_id, audioId: row.audio.audio_id } as const : null;
        const review: ArchiveDialog | null = imported ?? (history
          ? { kind: 'history', runId: row.run_id, fallbackRow: row, fallbackTarget: history } : null);
        const faultVersion = faultTypesSupported ? archiveFaultVersion(row) : null;
        const editingRow = faultScope?.kind === 'row' && faultScope.selected[0].run_id === row.run_id;
        return <tr key={row.run_id} className={selected.has(row.run_id) ? 'archive-selected' : ''}>
        <td><input type="checkbox" name="archive-run" aria-label={`选择运行 ${row.run_id}`} disabled={blocked}
          checked={selected.has(row.run_id)} onChange={event => changeSelection([row], event.target.checked)} /></td>
        <td><span className="develop-archive-run-id" title={row.run_id}>{row.run_id}</span></td>
        <td className="nowrap">{dateDisplay(row.accepted_at)}</td><td>{row.sn || '—'}</td><td>{row.model || '—'}</td>
        <td>{typeof row.torque === 'number' && Number.isFinite(row.torque) ? `${row.torque.toFixed(2)} N·m` : '—'}</td>
        <td className="nowrap" title={formatAiScoreTooltip(row.ai_model_scores)}>{formatAiScore(row.ai_score)}</td>
        <td><span className={`label-badge ${row.judgment === 'PASS' ? 'ok' : row.judgment === 'FAIL' ? 'ng' : ''}`}>
          {row.judgment === 'PASS' ? 'OK' : row.judgment === 'FAIL' ? 'NG' : row.state === 'ACTIVE' ? '进行中' : '未判定'}
        </span></td>
        <td>{row.judgment_source === 'AUTOMATIC' ? '自动' : row.judgment_source === 'MANUAL' ? '人工' : '—'}</td>
        <td>{faultVersion
          ? <button type="button" className="secondary compact develop-archive-fault-button" disabled={blocked}
            aria-expanded={editingRow}
            aria-label={`修改故障类型 ${row.run_id}`} onClick={event => {
              if (editingRow) closeFaults();
              else openFaults({ kind: 'row', selected: [faultVersion] }, event.currentTarget);
            }}>
            {row.fault_label || '请选择'} <span aria-hidden="true">▾</span>
          </button> : row.fault_label || '—'}</td>
        <td><button className="secondary compact" type="button" disabled={blocked || !review}
          onClick={() => { if (review) setDialog(review); }}>{imported ? '声学预览' : '查看分析结果'}</button></td>
        <td><button className="secondary compact" type="button" disabled={captureBlocked || !playback || !audio}
          title={playbackTitle} aria-label={`回放运行 ${row.run_id}`}
          onClick={() => { if (audio) setDialog({ kind: 'playback', target: audio }); }}>回放</button></td>
        {deleteSupported && <td><button className="secondary compact develop-danger" type="button"
          disabled={captureBlocked || row.state === 'ACTIVE'} title={captureActive ? deleteCaptureTitle : undefined} aria-label={`删除运行 ${row.run_id}`}
          onClick={() => setDeleteConfirmIds([row.run_id])}>删除</button></td>}
      </tr>;
      })}
        {tableNotice && <tr><td colSpan={deleteSupported ? 13 : 12} className="develop-archive-empty"><span role="status">{tableNotice}</span></td></tr>}
      </tbody>
    </table></div>
    <div className="develop-management-pagination">
      <label>每页<select aria-label="每页" value={query.limit} disabled={blocked}
        onChange={event => { const limit = Number(event.target.value); setError(''); setQuery(previous => ({ ...previous, limit, cursors: [null] })); }}>
        {[20, 50, 100, 200].map(limit => <option key={limit}>{limit}</option>)}
      </select></label>
      <button type="button" className="secondary" disabled={blocked || query.cursors.length === 1}
        onClick={() => { setError(''); setQuery(previous => ({ ...previous, cursors: previous.cursors.slice(0, -1) })); }}>上一页</button>
      <button type="button" className="secondary" disabled={blocked || !next}
        onClick={() => { if (next) { setError(''); setQuery(previous => ({ ...previous, cursors: [...previous.cursors, next] })); } }}>下一页</button>
      <span>第 {query.cursors.length} 页</span>
    </div>
    {dialog?.kind === 'preview' && <ImportedAcousticPreview {...dialog} onClose={closeDialog} />}
    {dialog?.kind === 'history' && activeHistoryRow && activeHistoryTarget && <ArchiveDetail title="历史分析结果" wide escapeBlocked={faultScope !== null} onClose={closeDialog}>
      <div className="develop-archive-review-toolbar" role="region" aria-label="记录复核工具栏">
        <div className="develop-archive-review-meta">
          <span>SN：{activeHistoryRow.sn || '—'}</span>
          <span>型号：{activeHistoryRow.model || '—'}</span>
          <span>扭矩：{typeof activeHistoryRow.torque === 'number' && Number.isFinite(activeHistoryRow.torque) ? `${activeHistoryRow.torque.toFixed(2)} N·m` : '—'}</span>
          <span title={formatAiScoreTooltip(activeHistoryRow.ai_model_scores)}>AI评分：{formatAiScore(activeHistoryRow.ai_score)}</span>
          <span className={`label-badge ${activeHistoryRow.judgment === 'PASS' ? 'ok' : activeHistoryRow.judgment === 'FAIL' ? 'ng' : ''}`}>
            {activeHistoryRow.judgment === 'PASS' ? 'OK' : activeHistoryRow.judgment === 'FAIL' ? 'NG' : activeHistoryRow.state === 'ACTIVE' ? '进行中' : '未判定'}
          </span>
          <span>故障类型：{activeHistoryRow.fault_label || '—'}</span>
          {activeHistoryFault && <button type="button" className="secondary compact" disabled={unavailable || importOpen}
            aria-expanded={faultScope?.kind === 'row' && faultScope.selected[0].run_id === activeHistoryRow.run_id}
            onClick={event => {
              const editingModal = faultScope?.kind === 'row' && faultScope.selected[0].run_id === activeHistoryRow.run_id;
              if (editingModal) closeFaults();
              else openFaults({ kind: 'row', selected: [activeHistoryFault] }, event.currentTarget, true);
            }}>修改故障类型</button>}
        </div>
        <div className="develop-archive-review-actions">
          {playback && activeHistoryAudio && <div title={playbackTitle}>
            <DevelopPlaybackControls compact target={activeHistoryAudio} controller={playback} available={playbackAvailable} />
          </div>}
          <button type="button" className="secondary compact" disabled={!previousHistoryRow}
            onClick={() => navigateHistoryRow(previousHistoryRow)}>上一条</button>
          <button type="button" className="secondary compact" disabled={!nextHistoryRow}
            onClick={() => navigateHistoryRow(nextHistoryRow)}>下一条</button>
        </div>
      </div>
      <HistoricalAnalysisDashboard selection={activeHistoryTarget} available={!unavailable} cache={historyCache} />
    </ArchiveDetail>}
    {dialog?.kind === 'playback' && playback && <ArchiveDetail title="录音回放" onClose={closeDialog}>
      <div title={playbackTitle}>
        <DevelopPlaybackControls target={dialog.target} controller={playback} available={playbackAvailable} />
      </div>
    </ArchiveDetail>}
    {faultScope && editFault(faultScope)}
    {aiInferOpen && <ArchiveAiInferenceDialog runIds={selectedRunIds}
      originalJudgments={selectedRunIds.map(id => (visibleSelections.get(id) ?? selected.get(id))?.judgment)}
      returnFocusTo={aiInferButton.current} onClose={() => setAiInferOpen(false)} onActiveChange={onExportingChange} />}
    {exportDialogOpen && <DataExportOptionsDialog count={selected.size} options={exportOptions} exporting={exporting}
      onChange={setExportOptions} onCancel={() => { if (!exporting) setExportDialogOpen(false); }}
      onConfirm={() => void saveData(exportOptions)} />}
    {deleteConfirmIds !== null && <DeleteConfirmDialog count={deleteConfirmIds.length} deleting={deleting}
      available={available} captureActive={captureActive} exporting={exporting}
      onCancel={() => { if (!deleting) setDeleteConfirmIds(null); }}
      onConfirm={() => void confirmDelete(deleteConfirmIds)} />}
  </section>;
}

function DataExportOptionsDialog({ count, options, exporting, onChange, onCancel, onConfirm }: {
  count: number;
  options: RunDataExportOptions;
  exporting: boolean;
  onChange: (next: RunDataExportOptions) => void;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const anySelected = options.include_excel || options.include_audio || options.include_database || options.include_current_csv;
  const outputKind = options.include_excel && !options.include_audio && !options.include_database && !options.include_current_csv
    ? 'Excel 工作簿 (.xlsx)' : 'ZIP 压缩归档 (.zip)';
  return createPortal(<div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true"
    aria-labelledby="develop-data-export-title"
    onKeyDown={event => { if (event.key === 'Escape' && !exporting) { event.stopPropagation(); onCancel(); } }}>
    <header className="modal-heading"><h2 id="develop-data-export-title">选择导出内容</h2>
      <button type="button" aria-label="关闭" disabled={exporting} onClick={onCancel}>×</button></header>
    <div className="user-form">
      <p className="muted">已选择 {count} 条运行记录 · 输出格式：<strong>{outputKind}</strong></p>
      <label className="checkbox-label"><input type="checkbox" checked={options.include_excel} disabled={exporting}
        onChange={e => onChange({ ...options, include_excel: e.target.checked })} />Excel 汇总（检测记录.xlsx）</label>
      <label className="checkbox-label"><input type="checkbox" checked={options.include_audio} disabled={exporting}
        onChange={e => onChange({ ...options, include_audio: e.target.checked })} />音频文件（按通道无损单声道 WAV）</label>
      <label className="checkbox-label"><input type="checkbox" checked={options.include_database} disabled={exporting}
        onChange={e => onChange({ ...options, include_database: e.target.checked })} />数据库副本（copy_data.sqlite3）</label>
      <label className="checkbox-label"><input type="checkbox" checked={options.include_current_csv} disabled={exporting}
        onChange={e => onChange({ ...options, include_current_csv: e.target.checked })} />电流数据 CSV（current.csv）</label>
      {!anySelected && <p className="error-banner" role="alert">请至少勾选一项导出内容。</p>}
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={exporting} onClick={onCancel}>取消</button>
        <button type="button" className="primary" disabled={exporting || !anySelected} onClick={onConfirm}>
          {exporting ? '正在导出…' : '选择路径并导出'}
        </button>
      </div>
    </div>
  </section></div>, document.body);
}

function DeleteConfirmDialog({ count, deleting, available, captureActive, exporting, onCancel, onConfirm }: {
  count: number;
  deleting: boolean;
  available: boolean;
  captureActive: boolean;
  exporting: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const deleteAvailable = available && !captureActive;
  return createPortal(<div className="modal-backdrop"><section className="user-modal" role="dialog" aria-modal="true"
    aria-labelledby="develop-delete-confirm-title"
    onKeyDown={event => { if (event.key === 'Escape' && !deleting) { event.stopPropagation(); onCancel(); } }}>
    <header className="modal-heading"><h2 id="develop-delete-confirm-title">确认删除运行记录</h2>
      <button type="button" aria-label="关闭" disabled={deleting} onClick={onCancel}>×</button></header>
    <form className="user-form" onSubmit={event => {
      event.preventDefault();
      if (!deleteAvailable || deleting || exporting || count === 0) return;
      onConfirm();
    }}>
      <div className="confirm-copy">确定永久删除所选的 {count} 条运行记录吗？</div>
      <p className="muted">数据库记录、关联录音 WAV 及分析结果文件将被永久删除且不可恢复；正在录音或分析中的记录将被自动跳过。</p>
      {!deleteAvailable && <p className="disabled-hint" role="status">
        {captureActive ? '当前正在录音，录音结束后可继续删除。' : '当前后端暂不可用，请稍后再试。'}
      </p>}
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={deleting} onClick={onCancel}>取消</button>
        <button type="submit" className="primary record-delete-confirm" disabled={deleting || !deleteAvailable}
          title={captureActive ? deleteCaptureTitle : undefined}>
          {deleting ? '正在删除…' : '确认永久删除'}
        </button>
      </div>
    </form>
  </section></div>, document.body);
}

function ArchiveDetail({ title, wide = false, escapeBlocked = false, onClose, children }: { title: string; wide?: boolean; escapeBlocked?: boolean; onClose: () => void; children: ReactNode }) {
  return createPortal(<div className="modal-backdrop"><section className={`user-modal ${wide ? 'develop-archive-wide' : 'develop-archive-player'}`}
    role="dialog" aria-modal="true" aria-labelledby="develop-archive-detail-title"
    onKeyDown={event => { if (event.key === 'Escape' && !escapeBlocked) { event.stopPropagation(); onClose(); } }}>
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
