import { useEffect, useMemo, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { errorMessage, invoke } from './backend';
import { DevelopCaptureRecovery } from './DevelopCaptureRecovery';
import type { HistoricalDashboardSelection } from './developHistoricalDashboard';
import { isTestConfigId } from './TestConfigSelector';
import './DevelopRunHistory.css';

type Cursor = { accepted_at: string; run_id: string };
type HistoryEntry = {
  runId: string;
  configId: string;
  configName: string | null;
  sn: string | null;
  state: string;
  judgment: string | null;
  judgmentSource: string | null;
  faultType: string | null | undefined;
  faultLabel: string | null;
  faultTypes: string[] | null;
  showManualButtons: boolean;
  targetAvailable: boolean;
  causalRevision: string | null;
  manualRevision: string | null | undefined;
  successfulAttemptId: string | null;
  recoverable: boolean;
  summary: Map<string, Record<string, unknown>>;
};
type HistoryPage = { available: boolean; reason: string | null; entries: HistoryEntry[]; next: Cursor | null };
type ManualTarget = {
  runId: string;
  expected: { causal_revision: string; manual_judgment_revision: string | null; latest_successful_attempt_id: string };
  faultTypes: string[];
  judgment: 'PASS' | 'FAIL';
  judgmentSource: 'AUTOMATIC' | 'MANUAL';
  faultType: string | null;
};

const pageSize = 20;
const maxPreviousPages = 100;
const metrics = [
  ['spl', '峰值声压级'], ['loudness', '峰值响度'], ['stft_score', '频谱得分'], ['ai', 'AI 分析'],
] as const;

function readSummary(raw: unknown) {
  const summary = new Map<string, Record<string, unknown>>();
  const rows = dictionary(raw)?.rows;
  if (!Array.isArray(rows) || rows.length > 6) return summary;
  for (const value of rows) {
    const row = dictionary(value);
    if (row && typeof row.item_key === 'string') summary.set(row.item_key, row);
  }
  return summary;
}

function measurement(value: unknown): string | null {
  if (typeof value === 'number') return Number.isFinite(value) ? value.toFixed(2) : null;
  const display = text(value)?.trim();
  if (!display) return null;
  const matched = /^([-+]?(?:\d+(?:\.\d*)?|\.\d+))\s*(.*)$/.exec(display);
  const number = matched && Number(matched[1]);
  return matched && typeof number === 'number' && Number.isFinite(number)
    ? `${number.toFixed(2)}${matched[2] ? ` ${matched[2]}` : ''}` : display;
}

function currentMeasurement(row: Record<string, unknown> | undefined) {
  const current = measurement(row?.current_display) ?? measurement(row?.channel_label);
  return current && !/^CH\d+$/i.test(current) ? current : '-';
}

function metricResult(row: Record<string, unknown> | undefined, ai: boolean) {
  const result = text(row?.result_display)?.trim() || text(row?.status)?.trim() || '-';
  if (result.toUpperCase() === 'PASS') return '通过';
  if (result.toUpperCase() === 'FAIL') return '不通过';
  if (!ai && result.includes('不通过')) return '不通过';
  if (!ai && result.includes('通过')) return '通过';
  return result;
}

function HistoryMeasurements({ entry }: { entry: HistoryEntry }) {
  const average = (key: string) => {
    const value = measurement(entry.summary.get(key)?.actual_display);
    return value && value !== '-' ? value : '--';
  };
  return <div className="develop-run-measurements">
    <dl className="develop-run-averages">
      <div><dt>{entry.state === 'ACTIVE' ? '声压级' : '平均声压级'}</dt><dd>{average('spl_average')}</dd></div>
      <div><dt>{entry.state === 'ACTIVE' ? '响度' : '平均响度'}</dt><dd>{average('loudness_average')}</dd></div>
    </dl>
    <table className="develop-run-summary" aria-label="检测结果明细">
      <thead><tr><th scope="col">项目</th><th scope="col">实测值</th><th scope="col">电流</th><th scope="col">结果</th></tr></thead>
      <tbody>{metrics.map(([key, label]) => {
        const row = entry.summary.get(key);
        const result = metricResult(row, key === 'ai');
        const status = text(row?.status)?.toUpperCase();
        const tone = status === 'PASS' || status === 'OK' ? 'pass' : status === 'FAIL' || status === 'NG' || status === 'NO_RESULT' ? 'fail' : undefined;
        return <tr key={key}><th scope="row">{label}</th>
          <td>{measurement(row?.actual_display) ?? measurement(row?.actual_value) ?? '-'}</td>
          <td>{currentMeasurement(row)}</td><td className={tone}>{result}</td>
        </tr>;
      })}</tbody>
    </table>
  </div>;
}

function dashboardSelection(entry: HistoryEntry | null): HistoricalDashboardSelection | null {
  if (!entry || entry.causalRevision === null || entry.manualRevision === undefined) return null;
  return { runId: entry.runId, configId: entry.configId, causalRevision: entry.causalRevision,
    manualRevision: entry.manualRevision, successfulAttemptId: entry.successfulAttemptId };
}

function text(value: unknown, max = 4096): string | null {
  return typeof value === 'string' && value.length <= max && !value.includes('\0') ? value : null;
}

function cursorValue(value: unknown): Cursor | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  const candidate = value as Record<string, unknown>;
  const accepted_at = text(candidate.accepted_at, 128);
  const run_id = text(candidate.run_id, 128);
  return accepted_at && run_id ? { accepted_at, run_id } : null;
}

function faultTypes(value: unknown): string[] | null {
  if (!Array.isArray(value) || value.length > 32) return null;
  const names: string[] = [];
  for (const name of value) {
    const valid = text(name, 128);
    if (!valid || !valid.trim() || names.includes(valid)) return null;
    names.push(valid);
  }
  return names;
}

function revision(value: unknown, positive = false): string | null {
  if (typeof value !== 'string' || !/^(0|[1-9]\d*)$/.test(value) || value.length > 19) return null;
  try {
    const parsed = BigInt(value);
    return parsed <= 9223372036854775807n && (!positive || parsed > 0n) ? value : null;
  } catch { return null; }
}

function nullableText(value: unknown): string | null | undefined {
  return value === null ? null : text(value) ?? undefined;
}

function attemptId(value: unknown): string | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  return text((value as Record<string, unknown>).attempt_id, 128);
}

function readPage(value: unknown, configIds: readonly string[], previous: Cursor | null): HistoryPage {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('运行历史响应无效。');
  const page = value as Record<string, unknown>;
  if (typeof page.available !== 'boolean' || !Array.isArray(page.entries) || page.entries.length > 32)
    throw new Error('运行历史响应无效。');
  const reason = page.reason == null ? null : text(page.reason, 256);
  if (page.reason != null && reason === null) throw new Error('运行历史响应无效。');
  const next = page.next_cursor == null ? null : cursorValue(page.next_cursor);
  if (page.next_cursor != null && !next) throw new Error('运行历史翻页位置无效。');
  if (next && previous && next.run_id === previous.run_id && next.accepted_at === previous.accepted_at)
    throw new Error('运行历史翻页位置未前进。');
  if (!page.available && (page.entries.length !== 0 || next)) throw new Error('运行历史响应无效。');
  const selected = new Set(configIds);
  const seen = new Set<string>();
  const entries: HistoryEntry[] = page.entries.map(raw => {
    if (!raw || typeof raw !== 'object' || Array.isArray(raw)) throw new Error('运行历史条目无效。');
    const row = raw as Record<string, unknown>;
    const runId = text(row.run_id, 128);
    const configId = text(row.config_id, 20);
    const state = text(row.state, 64);
    const acceptedAt = text(row.accepted_at, 128);
    if (!runId || !configId || !selected.has(configId) || !state || !acceptedAt || seen.has(runId))
      throw new Error('运行历史条目无效或不属于所选配置。');
    seen.add(runId);
    return { runId, configId, state,
      configName: text(row.config_name), sn: text(row.sn),
      judgment: text(row.judgment, 64), judgmentSource: text(row.judgment_source, 64),
      faultType: nullableText(row.fault_type), faultLabel: text(row.fault_label), faultTypes: faultTypes(row.fault_types),
      showManualButtons: row.manual_judgment_buttons_visible === true,
      targetAvailable: row.manual_judgment_target_available === true,
      causalRevision: revision(row.causal_revision),
      manualRevision: row.manual_judgment_revision === null ? null : revision(row.manual_judgment_revision, true) ?? undefined,
      successfulAttemptId: attemptId(row.latest_successful_attempt),
      recoverable: row.ingress_kind === 'CAPTURED' && row.trigger_source === 'MANUAL' && row.audio === null,
      summary: readSummary(row.summary_payload) };
  });
  return { available: page.available, reason, entries, next };
}

function readTarget(value: unknown, entry: HistoryEntry): ManualTarget {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('人工判定目标响应无效。');
  const data = value as Record<string, unknown>;
  const expected = data.expected && typeof data.expected === 'object' && !Array.isArray(data.expected)
    ? data.expected as Record<string, unknown> : null;
  const causal = revision(expected?.causal_revision, true);
  const manual = expected?.manual_judgment_revision === null ? null : revision(expected?.manual_judgment_revision, true) ?? undefined;
  const latest = text(expected?.latest_successful_attempt_id, 128);
  const names = faultTypes(data.fault_types);
  const fault = nullableText(data.fault_type);
  if (entry.state !== 'SUCCEEDED' || data.run_id !== entry.runId || data.manual_judgment_allowed !== true || !causal || manual === undefined || !latest || !names
      || (data.judgment !== 'PASS' && data.judgment !== 'FAIL')
      || (data.judgment_source !== 'AUTOMATIC' && data.judgment_source !== 'MANUAL') || fault === undefined
      || (data.judgment_source === 'AUTOMATIC' && manual !== null)
      || (data.judgment_source === 'MANUAL' && manual === null)
      || (data.judgment === 'PASS' && fault !== null)
      || (data.judgment_source === 'AUTOMATIC' && fault !== null)
      || (data.judgment === 'FAIL' && data.judgment_source === 'MANUAL'
          && (names.length ? fault === null || !names.includes(fault) : fault !== null)))
    throw new Error('人工判定目标响应无效。');
  if (entry.causalRevision !== causal || entry.manualRevision !== manual || entry.successfulAttemptId !== latest
      || entry.judgment !== data.judgment || entry.judgmentSource !== data.judgment_source || entry.faultType !== fault
      || !entry.faultTypes || entry.faultTypes.length !== names.length || entry.faultTypes.some((name, index) => name !== names[index]))
    throw new Error('运行记录已变化，请刷新历史后重新核对。');
  const largest = BigInt(causal) > BigInt(manual ?? '0') ? BigInt(causal) : BigInt(manual ?? '0');
  if (largest >= 9223372036854775807n) throw new Error('运行判定版本已达上限。');
  return { runId: entry.runId, expected: { causal_revision: causal, manual_judgment_revision: manual,
    latest_successful_attempt_id: latest }, faultTypes: names, judgment: data.judgment,
    judgmentSource: data.judgment_source, faultType: fault };
}

function validateReceipt(value: unknown, target: ManualTarget, judgment: 'PASS' | 'FAIL', fault: string | null): void {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('人工判定回执无效。');
  const data = value as Record<string, unknown>;
  const causal = BigInt(target.expected.causal_revision);
  const manual = BigInt(target.expected.manual_judgment_revision ?? '0');
  const expectedManual = ((causal > manual ? causal : manual) + 1n).toString();
  if (data.outcome !== 'committed' || data.run_id !== target.runId
      || data.causal_revision !== target.expected.causal_revision || data.manual_judgment_revision !== expectedManual
      || data.latest_successful_attempt_id !== target.expected.latest_successful_attempt_id
      || data.judgment !== judgment || data.judgment_source !== 'MANUAL' || data.fault_type !== fault
      || data.fault_label !== (judgment === 'PASS' ? '良品' : fault ?? '不良') || !text(data.judged_at, 128))
    throw new Error('人工判定回执与提交目标不一致。');
}

function runStatus(entry: HistoryEntry): { label: string; tone: string } {
  switch (entry.state) {
    // The independent develop database may contain a run left active by a
    // previous process; its row alone does not prove current capture activity.
    case 'ACTIVE': return { label: '在途记录 · 状态待核对', tone: 'active' };
    case 'SUCCEEDED':
      if ((entry.judgmentSource === 'AUTOMATIC' || entry.judgmentSource === 'MANUAL') && entry.judgment === 'PASS')
        return { label: '通过', tone: 'pass' };
      if ((entry.judgmentSource === 'AUTOMATIC' || entry.judgmentSource === 'MANUAL') && entry.judgment === 'FAIL')
        return { label: '不通过', tone: 'fail' };
      return { label: '已结束 · 判定不可用', tone: 'other' };
    case 'NO_RESULT': return { label: '无结果', tone: 'other' };
    case 'FAILED': return { label: '运行失败', tone: 'other' };
    case 'CANCELED': return { label: '已取消', tone: 'other' };
    case 'INTERRUPTED': return { label: '已中断', tone: 'other' };
    default: return { label: `状态：${entry.state}`, tone: 'other' };
  }
}

function savedJudgment(entry: HistoryEntry): string | null {
  if (entry.state === 'ACTIVE' || entry.state === 'SUCCEEDED') return null;
  if (entry.judgmentSource !== 'MANUAL' || (entry.judgment !== 'PASS' && entry.judgment !== 'FAIL')) return null;
  return entry.judgment === 'PASS' ? '已保存人工合格判定' : '已保存人工不合格判定';
}

function unavailableReason(reason: string | null): string {
  if (reason === 'database_missing') return '未找到运行数据库，无法读取历史记录。';
  return reason ? `运行历史不可用：${reason}` : '运行历史当前不可用。';
}

export function DevelopRunHistory({ configIds, supported, available, manualJudgmentSupported = false, captureRecoverySupported = false, activityRevision = 0, openedDashboardRunId, onDashboardSelection, onFollowLatestChange, onJudgmentSettled, onHistoryRefresh }: {
  configIds: readonly string[]; supported: boolean; available: boolean; manualJudgmentSupported?: boolean;
  openedDashboardRunId?: string;
  captureRecoverySupported?: boolean;
  activityRevision?: number;
  onDashboardSelection?: (selection: HistoricalDashboardSelection | null) => void;
  onFollowLatestChange?: (enabled: boolean) => void;
  onJudgmentSettled?: (runId: string) => void;
  onHistoryRefresh?: () => void;
}) {
  const configKey = JSON.stringify(configIds);
  const requestedConfigs = useMemo(() => JSON.parse(configKey) as string[], [configKey]);
  const validSelection = requestedConfigs.length <= 100 && new Set(requestedConfigs).size === requestedConfigs.length
    && requestedConfigs.every(id => isTestConfigId(id) && /^[1-9]\d*$/.test(id));
  const [cursor, setCursor] = useState<Cursor | null>(null);
  const [previous, setPrevious] = useState<(Cursor | null)[]>([]);
  const [page, setPage] = useState<HistoryPage | null>(null);
  const [selectedRun, setSelectedRun] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [refresh, setRefresh] = useState(0);
  const [selectionEpoch, setSelectionEpoch] = useState(0);
  const [target, setTarget] = useState<{ value: ManualTarget; epoch: number } | null>(null);
  const [targetBusy, setTargetBusy] = useState(false);
  const [targetError, setTargetError] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [needsReadback, setNeedsReadback] = useState(false);
  const [notice, setNotice] = useState<{ runId: string; message: string; uncertain: boolean } | null>(null);
  const [followLatest, setFollowLatest] = useState(true);
  const followSetting = useRef(true);
  followSetting.current = followLatest;
  const previousLatest = useRef<string | null | undefined>(undefined);
  const jumpToLatest = useRef(false);
  const list = useRef<HTMLDivElement>(null);
  const targetEpoch = useRef(0);
  const writeInFlight = useRef(false);
  const mounted = useRef(false);
  const selectedEntry = page?.entries.find(entry => entry.runId === selectedRun) ?? null;
  const targetReadable = supported && available && manualJudgmentSupported && !busy && !submitting && !needsReadback
    && page?.available === true && selectedEntry !== null && selectedEntry.state !== 'ACTIVE'
    && selectedEntry.showManualButtons && selectedEntry.targetAvailable;
  const latestTargetReadable = useRef(targetReadable);
  latestTargetReadable.current = targetReadable;

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; targetEpoch.current += 1; };
  }, []);

  useEffect(() => { onFollowLatestChange?.(followLatest); }, [followLatest, onFollowLatestChange]);

  useEffect(() => {
    let active = true;
    if (!supported || !available || !validSelection || requestedConfigs.length === 0) {
      setBusy(false);
      return () => { active = false; };
    }
    setBusy(true);
    setError('');
    const params: Record<string, unknown> = { config_ids: requestedConfigs, limit: pageSize, include_summaries: true };
    if (cursor) params.cursor = cursor;
    invoke<unknown>('runs.history', params).then(value => {
      if (!active) return;
      const nextPage = readPage(value, requestedConfigs, cursor);
      setPage(nextPage);
      if (nextPage.available) setNeedsReadback(false);
      const first = nextPage.entries[0] ?? null;
      const headId = first?.runId ?? null;
      const headChanged = cursor === null && nextPage.available && previousLatest.current !== undefined
        && previousLatest.current !== headId;
      if (cursor === null && nextPage.available) previousLatest.current = headId;
      if (nextPage.available && cursor === null && followSetting.current && (headChanged || jumpToLatest.current)) {
        jumpToLatest.current = false;
        if (list.current) list.current.scrollTop = 0;
        setSelectedRun(first?.runId ?? null);
        onDashboardSelection?.(dashboardSelection(first));
      } else {
        setSelectedRun(current => nextPage.entries.some(entry => entry.runId === current)
          ? current : first?.runId ?? null);
      }
    }).catch(failure => {
      if (active) { setPage(null); setSelectedRun(null); setError(errorMessage(failure)); }
    }).finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [supported, available, validSelection, requestedConfigs, cursor, refresh, activityRevision, onDashboardSelection]);

  useEffect(() => {
    let active = true;
    const epoch = ++targetEpoch.current;
    setTarget(null);
    setTargetError('');
    if (!targetReadable || !selectedEntry) {
      setTargetBusy(false);
      return () => { active = false; };
    }
    setTargetBusy(true);
    invoke<unknown>('runs.manual_judgment_target', { run_id: selectedEntry.runId }).then(value => {
      if (!active || epoch !== targetEpoch.current || !latestTargetReadable.current) return;
      setTarget({ value: readTarget(value, selectedEntry), epoch });
    }).catch(failure => {
      if (active && epoch === targetEpoch.current && latestTargetReadable.current) setTargetError(errorMessage(failure));
    }).finally(() => {
      if (active && epoch === targetEpoch.current) setTargetBusy(false);
    });
    return () => { active = false; };
  }, [targetReadable, selectedEntry, selectionEpoch]);

  useEffect(() => {
    if (!openedDashboardRunId || busy || page?.available !== true) return;
    const opened = page.entries.find(entry => entry.runId === openedDashboardRunId);
    if (!opened) return;
    setSelectedRun(opened.runId);
    onDashboardSelection?.(dashboardSelection(opened));
  }, [busy, openedDashboardRunId, onDashboardSelection, page]);

  function invalidateTarget() {
    targetEpoch.current += 1;
    setTarget(null);
    setTargetError('');
  }
  function refreshHistory() {
    if (writeInFlight.current || busy || !available || !supported || !validSelection || !requestedConfigs.length) return;
    invalidateTarget();
    onHistoryRefresh?.();
    setNeedsReadback(true);
    setRefresh(value => value + 1);
  }
  function selectRun(runId: string) {
    if (writeInFlight.current) return;
    invalidateTarget();
    setSelectedRun(runId);
    setSelectionEpoch(value => value + 1);
    onDashboardSelection?.(dashboardSelection(page?.entries.find(entry => entry.runId === runId) ?? null));
  }
  function toggleFollowLatest() {
    if (writeInFlight.current || busy) return;
    setFollowLatest(!followLatest);
    if (followLatest) return;
    if (cursor) {
      jumpToLatest.current = true;
      invalidateTarget();
      setPrevious([]); setCursor(null); setPage(null); setSelectedRun(null);
    } else if (page?.entries.length) {
      selectRun(page.entries[0].runId);
      if (list.current) list.current.scrollTop = 0;
    } else {
      onDashboardSelection?.(null);
    }
  }
  async function submitJudgment(judgment: 'PASS' | 'FAIL', fault: string | null) {
    const current = target;
    if (writeInFlight.current || !current || current.epoch !== targetEpoch.current || !latestTargetReadable.current
        || selectedRun !== current.value.runId || !manualJudgmentSupported || !available) return;
    const snapshot = current.value;
    if ((judgment === 'PASS' && fault !== null) || (judgment === 'FAIL'
        && (snapshot.faultTypes.length ? fault === null || !snapshot.faultTypes.includes(fault) : fault !== null))) return;
    if (snapshot.judgmentSource === 'MANUAL' && snapshot.judgment === judgment && snapshot.faultType === fault) return;
    writeInFlight.current = true;
    setSubmitting(true);
    invalidateTarget();
    setNeedsReadback(true);
    setNotice(null);
    try {
      const receipt = await invoke<unknown>('runs.judge_manual', { run_id: snapshot.runId, expected: snapshot.expected,
        judgment, fault_type: fault });
      validateReceipt(receipt, snapshot, judgment, fault);
      if (mounted.current) setNotice({ runId: snapshot.runId, message: '人工判定已保存。', uncertain: false });
    } catch (failure) {
      if (mounted.current) setNotice({ runId: snapshot.runId,
        message: `人工判定提交结果未确认，请核对最新记录；不会自动重复提交。${errorMessage(failure)}`, uncertain: true });
    } finally {
      writeInFlight.current = false;
      if (mounted.current) {
        setSubmitting(false); setRefresh(value => value + 1);
        // This is only a readback hint. A rejected or uncertain submission
        // never becomes a locally invented statistics change.
        onJudgmentSettled?.(snapshot.runId);
      }
    }
  }

  function back() {
    if (!previous.length || busy || !available || writeInFlight.current) return;
    invalidateTarget();
    setCursor(previous[previous.length - 1]);
    setPrevious(items => items.slice(0, -1));
    setPage(null); setSelectedRun(null);
  }
  function next() {
    if (!page?.next || busy || !available || writeInFlight.current) return;
    invalidateTarget();
    setPrevious(items => [...items.slice(-(maxPreviousPages - 1)), cursor]);
    setCursor(page.next);
    setPage(null); setSelectedRun(null);
  }

  return <aside className="develop-run-history" aria-label="结果历史" data-testid="develop-run-history">
    <div className="develop-run-history-heading"><h2>历史结果</h2>
      <button type="button" className="secondary compact" disabled={!supported || !available || !validSelection || !requestedConfigs.length || busy || submitting}
        onClick={refreshHistory}>刷新</button>
    </div>
    {notice && (selectedRun !== notice.runId || !page?.entries.some(entry => entry.runId === notice.runId)) &&
      <p className="develop-run-history-message" role={notice.uncertain ? 'alert' : 'status'}>运行 {notice.runId}：{notice.message}</p>}
    {!supported ? <p className="develop-run-history-message">当前后端尚未提供运行历史。</p>
      : !validSelection ? <p className="develop-run-history-message" role="alert">所选配置无效，无法查询运行历史。</p>
      : !requestedConfigs.length ? <p className="develop-run-history-message">请选择配置查看运行历史。</p>
      : !available && !page ? <p className="develop-run-history-message">当前暂停读取运行历史。</p>
      : <>
        {!available && page && <p className="develop-run-history-message">当前暂停刷新，以下为上次读取的结果。</p>}
        {busy && <p className="develop-run-history-message" role="status">正在读取运行历史…</p>}
        {error && <p className="develop-run-history-error" role="alert">读取失败：{error}</p>}
        {page && !page.available && <p className="develop-run-history-message" role="status">{unavailableReason(page.reason)}</p>}
        {page?.available && page.entries.length === 0 && <p className="develop-run-history-message">本批没有运行记录。</p>}
        {page?.available && <div className="develop-run-list" ref={list}>
          {page.entries.map(entry => {
            const selected = entry.runId === selectedRun;
            const result = runStatus(entry);
            const recorded = savedJudgment(entry);
            const current = selected && target?.value.runId === entry.runId && target.epoch === targetEpoch.current ? target.value : null;
            const editable = !!current && targetReadable && !targetBusy && !submitting;
            const alreadySaved = (judgment: 'PASS' | 'FAIL', fault: string | null) => current?.judgmentSource === 'MANUAL'
              && current.judgment === judgment && current.faultType === fault;
            return <article className={`develop-run-card ${result.tone} ${selected ? 'selected' : ''}`} key={entry.runId}
              onClick={event => { if ((event.target as Element).closest?.('.develop-run-measurements')) selectRun(entry.runId); }}>
              <button type="button" className="develop-run-select" aria-pressed={selected}
                disabled={submitting} aria-label={`选择运行 ${entry.runId}`} onClick={() => selectRun(entry.runId)}>
                <strong className="develop-run-config">配置：{entry.configName || `ID ${entry.configId}`}</strong>
                <span>SN：{entry.sn || '—'}</span>
                <span className="develop-run-summary-caption">结果摘要</span>
                <strong className={`develop-run-conclusion ${result.tone}`}>{result.label}{result.tone === 'fail' && entry.faultType && `：${entry.faultType}`}</strong>
                {recorded && <span>{recorded}{entry.judgment === 'FAIL' && entry.faultLabel ? `：${entry.faultLabel}` : ''}</span>}
              </button>
              <HistoryMeasurements entry={entry} />
              {selected && captureRecoverySupported && entry.recoverable &&
                <DevelopCaptureRecovery key={entry.runId} runId={entry.runId} available={available && !submitting} />}
              {selected && entry.state !== 'ACTIVE' && entry.showManualButtons && <div className="develop-run-manual">
                {!manualJudgmentSupported && <p>人工判定提交尚未接入，以下仅展示该次运行的配置。</p>}
                {manualJudgmentSupported && !entry.targetAvailable && <p>该运行当前没有可核对的人工判定目标。</p>}
                {manualJudgmentSupported && targetBusy && <p role="status">正在核对人工判定目标…</p>}
                {manualJudgmentSupported && targetError && <p className="develop-run-history-error" role="alert">核对失败：{targetError}</p>}
                {submitting && <p role="status">正在保存人工判定…</p>}
                {notice?.runId === entry.runId && <p role={notice.uncertain ? 'alert' : 'status'}>{notice.message}</p>}
                {entry.faultTypes === null ? <p>该运行的故障类型配置不可用。</p> : <div className="develop-run-manual-grid">
                  <button type="button" disabled={!editable || alreadySaved('PASS', null)} onClick={() => void submitJudgment('PASS', null)}>√ 合格</button>
                  {entry.faultTypes.length ? entry.faultTypes.map(name => <button type="button" disabled={!editable || alreadySaved('FAIL', name)}
                    key={name} onClick={() => void submitJudgment('FAIL', name)}>{name}</button>)
                    : <button type="button" disabled={!editable || alreadySaved('FAIL', null)} onClick={() => void submitJudgment('FAIL', null)}>× 不良</button>}
                </div>}
              </div>}
            </article>;
          })}
        </div>}
        {page?.available && <div className="develop-run-pagination">
          <button type="button" className="secondary compact" disabled={!available || busy || submitting || !previous.length} onClick={back}>上一批</button>
          <button type="button" className="secondary compact" disabled={!available || busy || submitting || !page.next} onClick={next}>下一批</button>
          <button type="button" className="secondary compact develop-run-follow" disabled={busy || submitting} aria-pressed={followLatest}
            title={followLatest ? '新结果到达时自动跟随' : '当前结果已固定，点击跟随最新'} onClick={toggleFollowLatest}>跟随最新</button>
        </div>}
      </>}
  </aside>;
}
