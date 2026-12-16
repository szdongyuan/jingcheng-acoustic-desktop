import { useEffect, useMemo, useRef, useState, type MutableRefObject } from 'react';
import { dictionary } from './analysisData';
import { parseSteadySegment, type ChannelSteadySegmentAnalysis } from './analysisResult';
import { errorMessage, invoke, isBackendBusyError, retryReadOnBackendBusy } from './backend';
import type { DevelopCaptureSession, LiveMetrics, LiveRun } from './DevelopManualRecorder';
import { DevelopCaptureRecovery } from './DevelopCaptureRecovery';
import type { HistoricalDashboardSelection } from './developHistoricalDashboard';
import { DevelopPlaybackControls, resolveDefaultPlaybackChannel, verifiedChannelIds, type DevelopPlayback, type DevelopPlaybackTarget } from './developPlayback';
import type { HistoricalAnalysisCache } from './historicalAnalysisCache';
import { isTestConfigId } from './TestConfigSelector';
import './DevelopRunHistory.css';

type Cursor = { accepted_at: string; run_id: string };
type HistorySummaryRow = Record<string, unknown> & { constrained?: boolean };
type HistoryAiModel = {
  id: string; displayName: string; deciding: boolean; headline: boolean; duration: number;
  score: number | null; threshold: number | null; passed: boolean | null; fault: string | null;
  label: string | null; error: string | null;
};
type HistoryEntry = {
  runId: string;
  configId: string;
  configName: string | null;
  sn: string | null;
  model: string | null;
  torque: number | null;
  torqueSource: string | null;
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
  audio: DevelopPlaybackTarget | null;
  summary: Map<string, HistorySummaryRow>;
  aiModels: HistoryAiModel[];
  aiStrategy: string | null;
  steadySegment?: ChannelSteadySegmentAnalysis;
  steadySegmentChannelLabel: string | null;
  steadySegmentFailures: { channelLabel: string; reason: string | null }[];
  steadySegmentRowFailed: boolean;
};
type HistoryPage = { available: boolean; reason: string | null; entries: HistoryEntry[]; next: Cursor | null };
type ManualTarget = {
  runId: string;
  configId: string;
  expected: { causal_revision: string; manual_judgment_revision: string | null; latest_successful_attempt_id: string };
  faultTypes: string[];
  judgment: 'PASS' | 'FAIL';
  judgmentSource: 'AUTOMATIC' | 'MANUAL';
  faultType: string | null;
};

const pageSize = 20;
const maxPreviousPages = 100;
const preCommitRejectionCodes = new Set([
  'MANUAL_JUDGMENT_CANCELLED', 'STALE_RUN', 'RUN_RESULT_BUSY', 'BACKEND_BUSY',
  'CAPTURE_BUSY', 'INVALID_ARGUMENT', 'UNAUTHENTICATED', 'FORBIDDEN',
]);
function errorCode(failure: unknown): string | null {
  if (!failure || typeof failure !== 'object') return null;
  const code = (failure as { code?: unknown }).code;
  return typeof code === 'string' && code.length > 0 ? code : null;
}
const acousticAverageMetrics = [
  ['spl_average', '声压级'], ['loudness_average', '响度'],
] as const;

function historyChannelLabel(raw: unknown) {
  const label = text(raw, 128)?.trim();
  return label && label !== '--' ? label : null;
}

function aiText(raw: unknown) {
  if (raw === null) return null;
  const value = text(raw);
  return value !== null && new TextEncoder().encode(value).length <= 4096 ? value : undefined;
}

function unitScore(value: unknown): value is number {
  return typeof value === 'number' && value >= 0 && value <= 1;
}

// The two projections form one bounded unit. A corrupt pair must not replace
// the saved aggregate row with a partial list or a misleading PLC score.
function readSummaryAi(raw: unknown, strategy: Record<string, unknown> | null) {
  if (!Array.isArray(raw) || !raw.length || raw.length > 16 || !strategy || Object.keys(strategy).length !== 6) return null;
  const aiModels: HistoryAiModel[] = [];
  for (const item of raw) {
    const m = dictionary(item);
    if (!m || Object.keys(m).length !== 12 || m.order !== aiModels.length || typeof m.is_deciding !== 'boolean'
      || typeof m.is_headline !== 'boolean' || typeof m.duration_ms !== 'number' || !Number.isSafeInteger(m.duration_ms) || m.duration_ms < 0) return null;
    const id = aiText(m.toolchain_id);
    const displayName = aiText(m.display_name);
    const label = aiText(m.ai_label);
    const error = aiText(m.error_message);
    if (!id?.trim() || !displayName?.trim() || label === undefined || error === undefined || aiModels.some(model => model.id === id)) return null;
    const { score, threshold, passed, status } = m;
    if ((score !== null && !unitScore(score)) || (threshold !== null && !unitScore(threshold))) return null;
    if (status === 'success') {
      if (score === null || threshold === null || passed !== (score >= threshold) || error !== null) return null;
    } else {
      if (score !== null || passed !== null || !error?.trim()) return null;
      if (status === 'missing_score') {
        if (threshold === null) return null;
      } else if ((status !== 'timeout' && status !== 'process_error' && status !== 'protocol_error') || threshold !== null || label !== null) return null;
    }
    const fault = status === 'success' ? null : status === 'timeout' ? '超时' : status === 'missing_score' ? '缺分' : '异常';
    aiModels.push({ id, displayName, deciding: m.is_deciding, headline: m.is_headline, duration: m.duration_ms,
      score, threshold, passed, fault, label, error });
  }
  const deciding = aiModels.filter(m => m.deciding);
  let headline: HistoryAiModel | undefined = deciding.length ? undefined : aiModels[0];
  for (const model of deciding) {
    if (model.score !== null && model.score < (headline?.score ?? Infinity)) headline = model;
  }
  if (strategy.deciding_count !== deciding.length || strategy.advisory_count !== aiModels.length - deciding.length
    || strategy.deciding_passed_count !== deciding.filter(m => m.passed).length
    || strategy.headline_toolchain_id !== (headline?.id ?? null) || aiModels.some(m => m.headline !== (m === headline))) return null;
  const n = strategy.min_pass_count;
  let aiStrategy: string;
  if (strategy.strategy === 'at_least_n' && typeof n === 'number' && Number.isInteger(n) && n >= 1 && n <= deciding.length) {
    aiStrategy = `至少 ${n} 个通过`;
  } else if (strategy.strategy === 'all_pass' && n === null) aiStrategy = '全部通过才 OK';
  else if (strategy.strategy === 'any_pass' && n === null) aiStrategy = '任一通过即 OK';
  else return null;
  return { aiModels, aiStrategy };
}

function readSummary(raw: unknown) {
  const summary = new Map<string, HistorySummaryRow>();
  const data = dictionary(raw);
  const steadySegment = parseSteadySegment(data?.steady_segment);
  if (steadySegment === null) throw new Error('运行历史平稳段结果无效。');
  let steadySegmentRowFailed = false;
  const legacyRowFailures: HistoryEntry['steadySegmentFailures'] = [];
  const rows = data?.rows;
  if (Array.isArray(rows) && rows.length <= 32) {
    for (const value of rows) {
      const row = dictionary(value);
      if (row && typeof row.item_key === 'string') {
        if (row.item_key === 'steady_segment' && /^(NG|FAIL)$/i.test(text(row.status)?.trim() ?? '')) {
          steadySegmentRowFailed = true;
          const channelLabel = historyChannelLabel(row.channel_label);
          if (channelLabel && !legacyRowFailures.some(item => item.channelLabel === channelLabel)) {
            legacyRowFailures.push({ channelLabel, reason: text(row.detail)?.trim() || null });
          }
        }
        summary.set(row.item_key, { ...row, constrained: typeof row.constrained === 'boolean' ? row.constrained : undefined });
      }
    }
  }
  const steadySegmentFailures: HistoryEntry['steadySegmentFailures'] = [];
  if (Array.isArray(data?.steady_segment_failures)) {
    for (const rawFailure of data.steady_segment_failures.slice(0, 16)) {
      const failure = dictionary(rawFailure);
      const channelLabel = historyChannelLabel(failure?.channel_label);
      if (channelLabel && !steadySegmentFailures.some(item => item.channelLabel === channelLabel)) {
        steadySegmentFailures.push({ channelLabel, reason: text(failure?.reason)?.trim() || null });
      }
    }
  } else {
    steadySegmentFailures.push(...legacyRowFailures);
  }
  // Older summaries already labeled the primary lane on the STFT or SPL average row.
  const steadySegmentChannelLabel = historyChannelLabel(data?.steady_segment_channel_label)
    ?? (steadySegment ? (historyChannelLabel(summary.get('stft_score')?.channel_label)
      ?? historyChannelLabel(summary.get('spl_average')?.channel_label)) : null);
  const ai = readSummaryAi(data?.ai_models, dictionary(data?.ai_strategy)) ?? { aiModels: [], aiStrategy: null };
  return { summary, ...ai, steadySegment, steadySegmentChannelLabel, steadySegmentFailures, steadySegmentRowFailed };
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

function cardHeaderText(configLabel: string, sn: string | null | undefined, torque?: number | null) {
  const trimmedSn = sn?.trim();
  return `${configLabel} · ${trimmedSn || '—'}${torque != null ? ` · ${torque.toFixed(2)} N·m` : ''}`;
}

function compactAcousticVerdict(
  row: HistorySummaryRow | undefined, hasReal: boolean, separate: boolean,
): { verdict: string; tone?: 'pass' | 'fail' } {
  if (!row) return { verdict: '-' };
  const raw = text(row.result_display)?.trim() || text(row.status)?.trim() || '';
  const upper = raw.toUpperCase();
  if (upper === 'NG' || upper === 'FAIL' || raw.includes('不通过') || raw.includes('不合格')) {
    return { verdict: 'NG', tone: 'fail' };
  }
  if (!raw || raw === '-' || raw === '--' || upper === 'UNAVAILABLE' || upper === 'NO_RESULT' || raw === '无结果') {
    return { verdict: '-' };
  }
  if (row.constrained === false || (separate && row.constrained !== true)) {
    return { verdict: hasReal ? '正常' : '-' };
  }
  if (raw === '正常') return { verdict: '正常', tone: 'pass' };
  if (upper === 'OK' || upper === 'PASS' || raw.includes('通过') || raw.includes('合格')) {
    return hasReal || row.constrained === true ? { verdict: 'OK', tone: 'pass' } : { verdict: '-' };
  }
  return { verdict: '-' };
}

function compactAiVerdict(row: HistorySummaryRow | undefined, hasReal: boolean): { verdict: string; tone?: 'pass' | 'fail' } {
  if (!row) return { verdict: '-' };
  const explicitResult = text(row.result_display)?.trim();
  const raw = explicitResult || text(row.status)?.trim() || '';
  const upper = raw.toUpperCase();
  if (!raw || raw === '-' || raw === '--' || upper === 'UNAVAILABLE' || upper === 'NO_RESULT' || raw === '无结果') {
    return { verdict: '-' };
  }
  if (row.constrained === false && !hasReal && !explicitResult) {
    return { verdict: '-' };
  }
  if (upper === 'NG' || upper === 'FAIL' || raw.includes('不通过') || raw.includes('不合格')) {
    return { verdict: 'NG', tone: 'fail' };
  }
  if (upper === 'OK' || upper === 'PASS' || raw.includes('通过') || raw.includes('合格')) {
    return { verdict: 'OK', tone: 'pass' };
  }
  return { verdict: raw };
}

const unavailableMetric = {
  awaiting_samples: '等待连续采样', uncalibrated: '麦克风校准不可用', invalid_settings: '测量设置无效',
  no_signal: '暂无声学信号', stale: '读数已过期，等待新采样', calculation_failed: '当前样本无法计算响度',
};

function LiveMeasurements({ metrics }: { metrics?: LiveMetrics | null }) {
  const { spl, loudness } = metrics ?? {};
  const missing = '等待声学通道读数（振动通道不提供此读数）';
  return <dl className="develop-run-averages">
    <div><dt>实时声压级</dt><dd title={spl?.status === 'measured' ? `${spl.weighting} 计权` : spl ? unavailableMetric[spl.reason] : missing}>
      {spl?.status === 'measured' ? `${spl.levelDb.toFixed(2)} dB SPL` : '--'}</dd></div>
    <div><dt>实时响度</dt><dd title={loudness?.status === 'unavailable' ? unavailableMetric[loudness.reason] : !loudness ? missing : undefined}>
      {loudness?.status === 'measured' ? `${loudness.value.toFixed(2)} ${loudness.unit}` : '--'}</dd></div>
  </dl>;
}

export function LiveRunStatusPanel({ run, configName }: { run: LiveRun; configName?: string }) {
  return <section className="panel legacy-card develop-live-status">
    <div className="panel-heading"><h2>实时运行状态</h2><span className="status-badge" role="status">{run.label}</span></div>
    <p><strong className="develop-run-config">{cardHeaderText(configName || `ID ${run.configId}`, run.workorder?.sn, run.torque)}</strong></p>
    <LiveMeasurements metrics={run.lastLiveMetrics} />
  </section>;
}

function HistoryMeasurements({ entry }: { entry: HistoryEntry }) {
  if (entry.state === 'ACTIVE') return <div className="develop-run-measurements"><LiveMeasurements /></div>;
  const { steadySegment: steady, steadySegmentChannelLabel, steadySegmentFailures, steadySegmentRowFailed } = entry;
  const primaryFailed = steady?.status === 'failed';
  const primaryFailedChannel = primaryFailed ? steadySegmentChannelLabel : null;
  const separate = steady?.status === 'ok' && steady.aggregation_mode === 'separate_segments';
  const reasons = steadySegmentFailures.filter(failure => failure.channelLabel !== primaryFailedChannel)
    .map(({ channelLabel, reason }) => `${channelLabel}：${reason ?? '未保存分段失败原因'}`);
  if (primaryFailed) {
    const reason = steady.failure_reason ?? steadySegmentFailures.find(failure => failure.channelLabel === primaryFailedChannel)?.reason
      ?? '未保存分段失败原因';
    reasons.unshift(primaryFailedChannel ? `${primaryFailedChannel}：${reason}` : reason);
  }
  const anyAcousticSteadyFailed = primaryFailed || steadySegmentFailures.length > 0 || steadySegmentRowFailed;
  const failureTitle = anyAcousticSteadyFailed && reasons.length > 0 ? reasons.join('\n') : undefined;
  const aiRow = entry.summary.get('ai');
  const aiReal = [measurement(aiRow?.actual_display), measurement(aiRow?.actual_value)].find(value => value && value !== '-' && value !== '--');
  const aiVerdict = compactAiVerdict(aiRow, Boolean(aiReal));
  const { aiModels, aiStrategy } = entry;
  const multi = aiModels.length > 1;
  const headline = aiModels.find(model => model.headline);

  return <div className="develop-run-measurements">
    {multi && <div className="develop-run-ai-strip"><span>策略：{aiStrategy}</span>
      <span>PLC 主评分：{headline?.score?.toFixed(3) ?? '-'}</span></div>}
    <table className={`develop-run-summary${multi ? ' has-multi-ai' : aiModels.length ? ' has-single-ai' : ''}`} aria-label="检测结果明细">
      <thead><tr><th scope="col">项目</th><th scope="col">实测值</th><th scope="col">电流</th><th scope="col">结果</th></tr></thead>
      <tbody>{acousticAverageMetrics.map(([key, label]) => {
        const row = entry.summary.get(key);
        if (anyAcousticSteadyFailed) {
          return <tr key={key}><th scope="row">{label}</th>
            <td title={failureTitle}>{key === 'spl_average' ? '分段不通过' : '--'}</td>
            <td>{currentMeasurement(row)}</td><td className="fail">NG</td>
          </tr>;
        }
        const display = measurement(row?.actual_display);
        const rawActual = typeof row?.actual_value === 'number' && Number.isFinite(row.actual_value)
          ? `${row.actual_value.toFixed(2)}${key === 'spl_average' ? ' dB SPL' : ''}`
          : measurement(row?.actual_value);
        const real = [display, rawActual].find(value => value && value !== '-' && value !== '--');
        const { verdict, tone } = compactAcousticVerdict(row, Boolean(real), separate);
        return <tr key={key}><th scope="row">{label}</th>
          <td>{real ?? '--'}</td>
          <td>{currentMeasurement(row)}</td><td className={tone}>{verdict}</td>
        </tr>;
      })}{aiModels.length === 0 ? <tr key="ai"><th scope="row">AI 分析</th>
        <td>{aiReal ?? '-'}</td>
        <td>{currentMeasurement(aiRow)}</td><td className={aiVerdict.tone}>{aiVerdict.verdict}</td>
      </tr> : aiModels.map(model => {
        const role = model.deciding ? '决定项' : '仅参考';
        const verdict = model.fault ? (model.deciding ? '异常/NG' : '异常') : (model.passed ? 'OK' : 'NG');
        const tone = !model.deciding ? 'advisory' : model.passed ? 'pass' : 'fail';
        const title = [`模型：${model.displayName}`, role, `策略：${aiStrategy}`, `阈值：${model.threshold ?? '-'}`,
          model.label && `标签：${model.label}`, model.error && `错误：${model.error}`, `耗时：${model.duration} ms`,
          model.headline && '(主评分)'].filter(Boolean).join(' · ');
        return <tr key={`ai-${model.id}`} className="develop-run-ai-row" title={title}>
          <th scope="row">{multi ? <span className="develop-run-ai-label"><span className="develop-run-ai-name">AI · {model.displayName}</span>
            <span className={`develop-run-ai-role${model.deciding ? '' : ' advisory'}`}>{role}</span></span> : 'AI 分析'}</th>
          <td className={model.fault ? 'fail' : undefined}>{model.score?.toFixed(3) ?? model.fault}</td>
          <td>-</td><td className={tone}><span>{verdict}{!model.deciding && '·参考'}</span></td>
        </tr>;
      })}{([3, 4] as const).map(index => {
        if (anyAcousticSteadyFailed) {
          return <tr key={`segment${index}`}><th scope="row">第{index}段</th>
            <td title={failureTitle}>--</td>
            <td>-</td><td className="fail">NG</td>
          </tr>;
        }
        const segment = steady?.status === 'ok' ? steady[`segment${index}`] : null;
        if (!segment) {
          return <tr key={`segment${index}`}><th scope="row">第{index}段</th>
            <td>--</td>
            <td>-</td><td>-</td>
          </tr>;
        }
        const readings = [
          segment.spl_leq_db !== null ? `${segment.spl_leq_db.toFixed(1)} dB` : null,
          segment.loudness_average !== null ? `${segment.loudness_average.toFixed(2)} ${segment.loudness_unit}` : null,
        ].filter(value => value !== null);
        const passes = [segment.spl_pass, segment.spl_average_pass, segment.loudness_pass, segment.loudness_average_pass];
        const verdict = !separate ? '正常' : passes.includes(false) ? 'NG' : passes.includes(true) ? 'OK' : '正常';
        const tone = verdict === 'NG' ? 'fail' : 'pass';
        return <tr key={`segment${index}`}><th scope="row">第{index}段</th>
          <td>{readings.length ? readings.join(' / ') : '--'}</td>
          <td>-</td><td className={tone}>{verdict}</td>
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

function readAudio(runId: string, state: string, row: Record<string, unknown>): DevelopPlaybackTarget | null {
  if (state === 'ACTIVE') return null;
  const raw = dictionary(row.audio);
  const audioId = raw ? text(raw.audio_id, 128) : null;
  const channels = raw?.channel_count;
  if (!audioId || typeof channels !== 'number' || !Number.isInteger(channels) || channels < 1) return null;
  const channelIds = verifiedChannelIds(row.ingress_kind, row.selected_channels, channels);
  const defaultChannelId = resolveDefaultPlaybackChannel(
    row.ingress_kind, channels, channelIds, row.vibration_view_channel_index, row.default_playback_channel, row.vibration_channel_indices,
  );
  return { runId, audioId, channels, channelIds, defaultChannelId };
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
      model: text(row.model),
      torque: typeof row.torque === 'number' && Number.isFinite(row.torque) ? row.torque : null,
      torqueSource: text(row.torque_source, 64),
      judgment: text(row.judgment, 64), judgmentSource: text(row.judgment_source, 64),
      faultType: nullableText(row.fault_type), faultLabel: text(row.fault_label), faultTypes: faultTypes(row.fault_types),
      showManualButtons: row.manual_judgment_buttons_visible === true,
      targetAvailable: row.manual_judgment_target_available === true,
      causalRevision: revision(row.causal_revision),
      manualRevision: row.manual_judgment_revision === null ? null : revision(row.manual_judgment_revision, true) ?? undefined,
      successfulAttemptId: attemptId(row.latest_successful_attempt),
      recoverable: row.ingress_kind === 'CAPTURED' && row.trigger_source === 'MANUAL' && row.audio === null,
      audio: readAudio(runId, state, row),
      ...readSummary(row.summary_payload) };
  });
  return { available: page.available, reason, entries, next };
}

async function lookupRunHistory(run: LiveRun, isActive: () => boolean) {
  const configIds = [run.configId];
  const value = await retryReadOnBackendBusy(() => invoke<unknown>('runs.history', {
    config_ids: configIds, run_id: run.runId, limit: 1,
  }), { isActive });
  if (!isActive()) return;
  const page = readPage(value, configIds, null);
  if (!page.available) return page.reason === 'database_missing' ? 'missing' : undefined;
  if (page.next || page.entries.some(entry => entry.runId !== run.runId)) return;
  const entry = page.entries[0];
  return !entry ? 'missing' : entry.state === 'ACTIVE' ? 'active' : 'settled';
}

export function readExactHistorySelection(value: unknown, configIds: readonly string[], runId: string): HistoricalDashboardSelection | null {
  const page = readPage(value, configIds, null);
  if (!page.available) throw new Error(unavailableReason(page.reason));
  const entry = page.entries.find(item => item.runId === runId);
  if (!entry) return null;
  const selection = dashboardSelection(entry);
  if (!selection || (entry.state === 'ACTIVE' && selection.successfulAttemptId === null)) {
    throw new Error('所选运行的结果尚未确认，请稍后重新读取。');
  }
  return selection;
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
  return { runId: entry.runId, configId: entry.configId, expected: { causal_revision: causal, manual_judgment_revision: manual,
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

export type DevelopRunHistoryCache = {
  configKey: string;
  cursor: Cursor | null;
  previous: (Cursor | null)[];
  page: HistoryPage | null;
  selectedRun: string | null;
  followLatest: boolean;
  previousLatest: string | null | undefined;
  awaitingSettledHead: string | null;
  pushedSelectionKey: string | null;
};

export function DevelopRunHistory({ configIds, configNames, supported, available, manualJudgmentSupported = false, captureRecoverySupported = false,
  activityRevision = 0, liveRunActive = false, liveRuns = [], pinnedLiveRunId, onSelectPendingRun, onClearLivePin, onHistorySettled,
  historyCache, stateCache, playback, playbackAvailable = false, openedDashboardRunId, onDashboardSelection, onFollowLatestChange, onJudgmentSettled, onHistoryRefresh }: {
  configIds: readonly string[]; supported: boolean; available: boolean; manualJudgmentSupported?: boolean;
  openedDashboardRunId?: string;
  captureRecoverySupported?: boolean;
  activityRevision?: number;
  liveRunActive?: boolean;
  configNames?: ReadonlyMap<string, string>;
  liveRuns?: readonly LiveRun[];
  pinnedLiveRunId?: string | null;
  onSelectPendingRun?: (runId: string, head: boolean) => void;
  onClearLivePin?: () => void;
  onHistorySettled?: DevelopCaptureSession['ackHistorySettled'];
  historyCache?: HistoricalAnalysisCache;
  stateCache?: MutableRefObject<DevelopRunHistoryCache | null>;
  playback?: DevelopPlayback;
  playbackAvailable?: boolean;
  onDashboardSelection?: (selection: HistoricalDashboardSelection | null) => void;
  onFollowLatestChange?: (enabled: boolean) => void;
  onJudgmentSettled?: (runId: string) => void;
  onHistoryRefresh?: () => void;
}) {
  const configKey = JSON.stringify(configIds);
  const requestedConfigs = useMemo(() => JSON.parse(configKey) as string[], [configKey]);
  const validSelection = requestedConfigs.length <= 100 && new Set(requestedConfigs).size === requestedConfigs.length
    && requestedConfigs.every(id => isTestConfigId(id) && /^[1-9]\d*$/.test(id));
  const initialCached = stateCache?.current?.configKey === configKey ? stateCache.current : null;
  const [cursor, setCursor] = useState<Cursor | null>(() => initialCached?.cursor ?? null);
  const [previous, setPrevious] = useState<(Cursor | null)[]>(() => initialCached?.previous ?? []);
  const [page, setPage] = useState<HistoryPage | null>(() => initialCached?.page ?? null);
  const [selectedRun, setSelectedRun] = useState<string | null>(() => initialCached?.selectedRun ?? null);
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
  const [followLatest, setFollowLatest] = useState(() => initialCached?.followLatest ?? true);
  const followSetting = useRef(followLatest);
  followSetting.current = followLatest;
  const previousLatest = useRef<string | null | undefined>(initialCached ? initialCached.previousLatest : undefined);
  const awaitingSettledHead = useRef<string | null>(initialCached?.awaitingSettledHead ?? null);
  const pushedSelectionKey = useRef<string | null>(initialCached?.pushedSelectionKey ?? null);
  const jumpToLatest = useRef(false);
  const list = useRef<HTMLDivElement>(null);
  const targetEpoch = useRef(0);
  const writeInFlight = useRef(false);
  const mounted = useRef(false);
  const openedDashboardRunIdRef = useRef(openedDashboardRunId);
  openedDashboardRunIdRef.current = openedDashboardRunId;
  const onDashboardSelectionRef = useRef(onDashboardSelection);
  onDashboardSelectionRef.current = onDashboardSelection;
  const historyScopeEpoch = useRef(0);
  const historyEnabledRef = useRef(false);
  const historyActiveToken = useRef<symbol | null>(null);
  const historyQueued = useRef(false);
  const historyRetryTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const historyRetryCount = useRef(0);
  const runHistoryFetchRef = useRef<() => void>(() => {});
  const entriesByRunId = new Map(page?.entries.map(entry => [entry.runId, entry]));
  const visibleLive = cursor === null ? liveRuns.filter(run => {
    const entry = entriesByRunId.get(run.runId);
    return !entry || entry.state === 'ACTIVE';
  }) : [];
  const visibleLiveIds = new Set(visibleLive.map(run => run.runId));
  const selectedLiveRun = followLatest ? visibleLive[0]?.captureId : pinnedLiveRunId;
  const selectedEntry = selectedLiveRun ? null : entriesByRunId.get(selectedRun ?? '') ?? null;
  const historyObservation = useRef({ activityRevision, onHistorySettled });
  historyObservation.current = { activityRevision, onHistorySettled };
  const targetReadable = supported && available && manualJudgmentSupported && !busy && !submitting && !needsReadback
    && page?.available === true && selectedEntry !== null && selectedEntry.state !== 'ACTIVE'
    && selectedEntry.showManualButtons && selectedEntry.targetAvailable;
  const latestTargetReadable = useRef(targetReadable);
  latestTargetReadable.current = targetReadable;

  useEffect(() => {
    if (!stateCache) return;
    stateCache.current = {
      configKey,
      cursor,
      previous,
      page,
      selectedRun,
      followLatest,
      previousLatest: previousLatest.current,
      awaitingSettledHead: awaitingSettledHead.current,
      pushedSelectionKey: pushedSelectionKey.current,
    };
  }, [stateCache, configKey, cursor, previous, page, selectedRun, followLatest]);

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; targetEpoch.current += 1; };
  }, []);

  useEffect(() => { onFollowLatestChange?.(followLatest); }, [followLatest, onFollowLatestChange]);

  useEffect(() => {
    const scopeEpoch = ++historyScopeEpoch.current;
    if (historyRetryTimer.current !== null) {
      clearTimeout(historyRetryTimer.current);
      historyRetryTimer.current = null;
    }
    historyRetryCount.current = 0;

    historyEnabledRef.current = supported && available && validSelection && requestedConfigs.length > 0;
    if (!historyEnabledRef.current) {
      historyQueued.current = false;
      setBusy(false);
      runHistoryFetchRef.current = () => {};
      return;
    }

    const fetchHistory = () => {
      if (scopeEpoch !== historyScopeEpoch.current) return;
      if (historyRetryTimer.current !== null) {
        clearTimeout(historyRetryTimer.current);
        historyRetryTimer.current = null;
      }
      setBusy(true);
      if (historyActiveToken.current !== null) {
        historyQueued.current = true;
        return;
      }
      const { activityRevision: startedAtEpoch } = historyObservation.current;
      const token = Symbol('runs.history');
      historyActiveToken.current = token;
      setError('');
      const params: Record<string, unknown> = { config_ids: requestedConfigs, limit: pageSize, include_summaries: true };
      if (cursor) params.cursor = cursor;
      invoke<unknown>('runs.history', params).then(value => {
        if (scopeEpoch !== historyScopeEpoch.current) return;
        historyRetryCount.current = 0;
        const nextPage = readPage(value, requestedConfigs, cursor);
        setPage(nextPage);
        if (nextPage.available) setNeedsReadback(false);
        if (cursor === null && (nextPage.available || nextPage.reason === 'database_missing')) {
          historyObservation.current.onHistorySettled?.(startedAtEpoch, nextPage.entries, requestedConfigs, lookupRunHistory);
        }
        const first = nextPage.entries[0] ?? null;
        const headId = first?.runId ?? null;
        const headChanged = cursor === null && nextPage.available && previousLatest.current !== undefined
          && previousLatest.current !== headId;
        if (cursor === null && nextPage.available) previousLatest.current = headId;
        const notifySelection = onDashboardSelectionRef.current;
        const currentOpenedRunId = openedDashboardRunIdRef.current;
        if (nextPage.available && cursor === null && followSetting.current) {
          if (headChanged || jumpToLatest.current) {
            jumpToLatest.current = false;
            if (list.current) list.current.scrollTop = 0;
          }
          setSelectedRun(first?.runId ?? null);
          if (!first) {
            awaitingSettledHead.current = null;
            if (pushedSelectionKey.current !== 'null' || currentOpenedRunId !== undefined) {
              pushedSelectionKey.current = 'null';
              notifySelection?.(null);
            }
          } else if (first.state !== 'ACTIVE' || first.successfulAttemptId !== null) {
            awaitingSettledHead.current = null;
            const nextSel = dashboardSelection(first);
            const nextKey = nextSel ? JSON.stringify(nextSel) : 'null';
            if (nextKey !== pushedSelectionKey.current || (nextSel && currentOpenedRunId !== nextSel.runId)) {
              pushedSelectionKey.current = nextKey;
              notifySelection?.(nextSel);
            }
          } else {
            awaitingSettledHead.current = first.runId;
          }
        } else {
          setSelectedRun(current => nextPage.entries.some(entry => entry.runId === current)
            ? current : first?.runId ?? null);
          if (currentOpenedRunId && nextPage.available) {
            const opened = nextPage.entries.find(entry => entry.runId === currentOpenedRunId);
            const nextSel = opened && (opened.state !== 'ACTIVE' || opened.successfulAttemptId !== null)
              ? dashboardSelection(opened) : null;
            const nextKey = nextSel ? JSON.stringify(nextSel) : null;
            if (nextSel && nextKey !== pushedSelectionKey.current) {
              pushedSelectionKey.current = nextKey;
              notifySelection?.(nextSel);
            }
          }
        }
      }).catch(failure => {
        if (scopeEpoch !== historyScopeEpoch.current) return;
        const message = errorMessage(failure);
        if ((message.includes('已取消') || isBackendBusyError(failure)) && historyRetryCount.current < 8) {
          historyRetryCount.current += 1;
          historyRetryTimer.current = setTimeout(() => {
            historyRetryTimer.current = null;
            runHistoryFetchRef.current();
          }, 120);
          return;
        }
        if (!message.includes('已取消')) setError(message);
      }).finally(() => {
        if (historyActiveToken.current === token) historyActiveToken.current = null;
        // The result belongs to its original scope, but the request slot is shared across scopes.
        if (!mounted.current) return;
        if (!historyEnabledRef.current) {
          historyQueued.current = false;
          setBusy(false);
        } else if (historyQueued.current) {
          historyQueued.current = false;
          runHistoryFetchRef.current();
        } else if (historyRetryTimer.current === null) {
          setBusy(false);
        }
      });
    };

    runHistoryFetchRef.current = fetchHistory;
    return () => {
      historyScopeEpoch.current += 1;
      if (historyRetryTimer.current !== null) {
        clearTimeout(historyRetryTimer.current);
        historyRetryTimer.current = null;
      }
      if (runHistoryFetchRef.current === fetchHistory) runHistoryFetchRef.current = () => {};
    };
  }, [supported, available, validSelection, requestedConfigs, cursor]);

  useEffect(() => {
    runHistoryFetchRef.current();
  }, [supported, available, validSelection, requestedConfigs, cursor, refresh, activityRevision]);

  useEffect(() => {
    let active = true;
    const epoch = ++targetEpoch.current;
    let timer: ReturnType<typeof setTimeout> | null = null;
    let retries = 0;
    setTargetError('');
    if (!targetReadable || !selectedEntry) {
      setTarget(null);
      setTargetBusy(false);
      return () => { active = false; };
    }
    setTarget(previous => previous?.value.runId === selectedEntry.runId ? previous : null);
    setTargetBusy(true);
    const loadTarget = () => {
      invoke<unknown>('runs.manual_judgment_target', { run_id: selectedEntry.runId }).then(value => {
        if (!active || epoch !== targetEpoch.current || !latestTargetReadable.current) return;
        setTarget({ value: readTarget(value, selectedEntry), epoch });
        setTargetBusy(false);
      }).catch(failure => {
        if (!active || epoch !== targetEpoch.current || !latestTargetReadable.current) return;
        const message = errorMessage(failure);
        if ((isBackendBusyError(failure) || message.includes('已取消') || message.includes('已让位')) && retries < 8) {
          retries += 1;
          timer = setTimeout(() => {
            timer = null;
            if (active && epoch === targetEpoch.current && latestTargetReadable.current) loadTarget();
          }, 120);
          return;
        }
        setTargetError(message);
        setTargetBusy(false);
      });
    };
    loadTarget();
    return () => {
      active = false;
      if (timer !== null) clearTimeout(timer);
    };
  }, [targetReadable, selectedEntry, selectionEpoch]);

  useEffect(() => {
    if (!pinnedLiveRunId || page?.available !== true) return;
    const entry = page.entries.find(row => row.runId === pinnedLiveRunId && row.state !== 'ACTIVE');
    if (!entry) return;
    setSelectedRun(entry.runId);
    const selection = dashboardSelection(entry);
    pushedSelectionKey.current = selection ? JSON.stringify(selection) : 'null';
    onDashboardSelectionRef.current?.(selection);
    onClearLivePin?.();
  }, [pinnedLiveRunId, page, onClearLivePin]);

  useEffect(() => {
    if (!openedDashboardRunId || pinnedLiveRunId || busy || page?.available !== true) return;
    const opened = page.entries.find(entry => entry.runId === openedDashboardRunId);
    if (!opened) return;
      setSelectedRun(opened.runId);
      const nextSel = dashboardSelection(opened);
      const nextKey = nextSel ? JSON.stringify(nextSel) : null;
      if (nextKey !== pushedSelectionKey.current) {
        pushedSelectionKey.current = nextKey;
        onDashboardSelection?.(nextSel);
      }
    }, [busy, openedDashboardRunId, pinnedLiveRunId, onDashboardSelection, page]);

  useEffect(() => {
    if (!historyCache || !onDashboardSelection || !available || liveRunActive || page?.available !== true) return;
    let active = true;
    const candidates = page.entries
      .filter(entry => entry.runId !== selectedRun && entry.state === 'SUCCEEDED' && entry.successfulAttemptId !== null)
      .map(entry => dashboardSelection(entry))
      .filter((selection): selection is HistoricalDashboardSelection => selection !== null);
    if (candidates.length > 0) historyCache.prefetch(candidates, () => active);
    return () => { active = false; };
  }, [historyCache, onDashboardSelection, available, liveRunActive, page, selectedRun]);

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
  function applySelection(runId: string) {
    invalidateTarget();
    setSelectedRun(runId);
    setSelectionEpoch(value => value + 1);
    const nextSel = dashboardSelection(page?.entries.find(entry => entry.runId === runId) ?? null);
    pushedSelectionKey.current = nextSel ? JSON.stringify(nextSel) : null;
    onDashboardSelection?.(nextSel);
  }
  function selectRun(runId: string) {
    if (writeInFlight.current) return;
    onClearLivePin?.();
    setFollowLatest(liveRunActive || visibleLive.length ? false : page?.entries[0]?.runId === runId);
    applySelection(runId);
  }
  function selectLiveRun(captureId: string) {
    if (writeInFlight.current) return;
    const head = captureId === visibleLive[0]?.captureId;
    invalidateTarget();
    setSelectedRun(null);
    setFollowLatest(head);
    onSelectPendingRun?.(captureId, head);
  }
  function toggleFollowLatest() {
    if (writeInFlight.current || submitting) return;
    const enabling = !followLatest;
    setFollowLatest(enabling);
    if (!enabling) return;
    onClearLivePin?.();
    if (cursor) {
      jumpToLatest.current = true;
      invalidateTarget();
      setPrevious([]); setCursor(null); setSelectedRun(null);
    } else if (page?.entries.length) {
      const first = page.entries[0];
      awaitingSettledHead.current = first.state === 'ACTIVE' && first.successfulAttemptId === null ? first.runId : null;
      applySelection(first.runId);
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
    setNotice(null);
    try {
      const receipt = await invoke<unknown>('runs.judge_manual', { run_id: snapshot.runId, expected: snapshot.expected,
        judgment, fault_type: fault });
      validateReceipt(receipt, snapshot, judgment, fault);
      const causal = BigInt(snapshot.expected.causal_revision);
      const prevManual = BigInt(snapshot.expected.manual_judgment_revision ?? '0');
      const nextManual = ((causal > prevManual ? causal : prevManual) + 1n).toString();
      historyCache?.promoteManualJudgment({
        runId: snapshot.runId,
        configId: snapshot.configId,
        causalRevision: snapshot.expected.causal_revision,
        manualRevision: nextManual,
        successfulAttemptId: snapshot.expected.latest_successful_attempt_id,
      }, judgment, fault);
      if (mounted.current) {
        setNeedsReadback(true);
        setNotice({ runId: snapshot.runId, message: '人工判定已保存。', uncertain: false });
      }
    } catch (failure) {
      if (mounted.current) {
        const code = errorCode(failure);
        const preCommit = code !== null && preCommitRejectionCodes.has(code);
        setNeedsReadback(!preCommit);
        setNotice({
          runId: snapshot.runId,
          message: preCommit
            ? `人工判定未完成：${errorMessage(failure)}`
            : `人工判定提交结果未确认，请核对最新记录；不会自动重复提交。${errorMessage(failure)}`,
          uncertain: !preCommit,
        });
      }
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
    setSelectedRun(null);
  }
  function next() {
    if (!page?.next || busy || !available || writeInFlight.current) return;
    invalidateTarget();
    setPrevious(items => [...items.slice(-(maxPreviousPages - 1)), cursor]);
    setCursor(page.next);
    setSelectedRun(null);
  }

  const headingNotice = error
    ? { text: `读取失败：${error}`, error: true }
    : !available && page
      ? { text: '刷新已暂停', error: false }
      : null;

  return <aside className="develop-run-history" aria-label="结果历史" data-testid="develop-run-history">
    <div className="develop-run-history-heading"><h2>历史结果</h2>
      {headingNotice && <span className={`inline-pill-hint${headingNotice.error ? ' error' : ''}`}
        role={headingNotice.error ? 'alert' : 'status'} title={headingNotice.text}>{headingNotice.text}</span>}
      <button type="button" className="secondary compact" disabled={!supported || !available || !validSelection || !requestedConfigs.length || busy || submitting}
        onClick={refreshHistory}>刷新</button>
    </div>
    {notice && (selectedRun !== notice.runId || !page?.entries.some(entry => entry.runId === notice.runId)) &&
      <p className="develop-run-history-message" role={notice.uncertain ? 'alert' : 'status'}>运行 {notice.runId}：{notice.message}</p>}
    {!supported && !visibleLive.length ? <p className="develop-run-history-message">当前后端尚未提供运行历史。</p>
      : !validSelection ? <p className="develop-run-history-message" role="alert">所选配置无效，无法查询运行历史。</p>
      : !requestedConfigs.length ? <p className="develop-run-history-message">请选择配置查看运行历史。</p>
      : !available && !page && !visibleLive.length ? <p className="develop-run-history-message">当前暂停读取运行历史。</p>
      : <>
        {busy && !page && !visibleLive.length && <p className="develop-run-history-message" role="status">正在读取运行历史…</p>}
        {page && !page.available && <p className="develop-run-history-message" role="status">{unavailableReason(page.reason)}</p>}
        {page?.available && page.entries.length === 0 && !visibleLive.length && <p className="develop-run-history-message">本批没有运行记录。</p>}
        {(visibleLive.length > 0 || page?.available) && <div className="develop-run-list" ref={list} data-busy={busy ? 'true' : 'false'}>
          {visibleLive.map(run => {
            const entry = entriesByRunId.get(run.runId);
            const selected = selectedLiveRun === run.captureId || selectedLiveRun === run.runId;
            return <article className={`develop-run-card active${selected ? ' selected' : ''}`} key={run.captureId}
              onClick={event => { if ((event.target as Element).closest?.('.develop-run-measurements')) selectLiveRun(run.captureId); }}>
              <button type="button" className="develop-run-select" aria-pressed={selected} disabled={submitting}
                aria-label={`选择运行 ${run.runId}`} onClick={() => selectLiveRun(run.captureId)}>
                <strong className="develop-run-config">{cardHeaderText(
                  entry?.configName || configNames?.get(run.configId) || `ID ${run.configId}`,
                  run.workorder?.sn ?? entry?.sn,
                  run.torque ?? entry?.torque,
                )}</strong>
                <strong className="develop-run-conclusion active">{run.label}</strong>
              </button>
              <div className="develop-run-measurements"><LiveMeasurements metrics={run.lastLiveMetrics} /></div>
            </article>;
          })}
          {page?.entries.filter(entry => !visibleLiveIds.has(entry.runId)).map(entry => {
            const selected = entry === selectedEntry;
            const result = runStatus(entry);
            const recorded = savedJudgment(entry);
            const current = selected && target?.value.runId === entry.runId && target.epoch === targetEpoch.current ? target.value : null;
            const editable = !!current && targetReadable && !targetBusy && !submitting;
            const alreadySaved = (judgment: 'PASS' | 'FAIL', fault: string | null) => current?.judgmentSource === 'MANUAL'
              && current.judgment === judgment && current.faultType === fault;
            const manualStatus = !manualJudgmentSupported
              ? { text: '人工判定提交尚未接入', role: undefined as 'status' | 'alert' | undefined, error: false }
              : submitting
                ? { text: '正在保存人工判定…', role: 'status' as const, error: false }
                : notice?.runId === entry.runId
                  ? { text: notice.message, role: (notice.uncertain ? 'alert' : 'status') as 'alert' | 'status', error: notice.uncertain }
                  : targetError
                    ? { text: `核对失败：${targetError}`, role: 'alert' as const, error: true }
                    : targetBusy
                      ? { text: '正在核对人工判定目标…', role: 'status' as const, error: false }
                      : !entry.targetAvailable
                        ? { text: '该运行当前没有可核对的人工判定目标。', role: undefined, error: false }
                        : null;
            return <article className={`develop-run-card ${result.tone} ${selected ? 'selected' : ''}`} key={entry.runId}
              onClick={event => { if ((event.target as Element).closest?.('.develop-run-measurements')) selectRun(entry.runId); }}>
              <button type="button" className="develop-run-select" aria-pressed={selected}
                disabled={submitting} aria-label={`选择运行 ${entry.runId}`} onClick={() => selectRun(entry.runId)}>
                <strong className="develop-run-config">{cardHeaderText(
                  entry.configName || `ID ${entry.configId}`,
                  entry.sn,
                  entry.torque,
                )}</strong>
                <strong className={`develop-run-conclusion ${result.tone}`}>{result.label}{result.tone === 'fail' && entry.faultType && entry.faultType !== '不良' && `：${entry.faultType}`}</strong>
                {recorded && <span>{recorded}{entry.judgment === 'FAIL' && entry.faultLabel ? `：${entry.faultLabel}` : ''}</span>}
              </button>
              <HistoryMeasurements entry={entry} />
              {selected && captureRecoverySupported && entry.recoverable &&
                <DevelopCaptureRecovery key={entry.runId} runId={entry.runId} available={available && !submitting} />}
              {selected && playback && entry.audio &&
                <DevelopPlaybackControls compact target={entry.audio} controller={playback} available={Boolean(playbackAvailable)} />}
              {selected && entry.state !== 'ACTIVE' && entry.showManualButtons && <div className="develop-run-manual">
                <div className="develop-run-action-bar">
                  {manualStatus ? <span className={`develop-run-status-line${manualStatus.error ? ' error' : ''}`}
                    role={manualStatus.role} title={manualStatus.text}>{manualStatus.text}</span>
                    : <span className="develop-run-status-line muted" aria-hidden="true">人工判定</span>}
                </div>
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
        {(visibleLive.length > 0 || page?.available) && <div className="develop-run-pagination">
          <button type="button" className="secondary compact" disabled={!available || busy || submitting || !previous.length} onClick={back}>上一批</button>
          <button type="button" className="secondary compact" disabled={!available || busy || submitting || !page?.next} onClick={next}>下一批</button>
          <button type="button" className="secondary compact develop-run-follow" disabled={submitting} aria-pressed={followLatest}
            title={followLatest ? '新结果到达时自动跟随' : '当前结果已固定，点击跟随最新'} onClick={toggleFollowLatest}>跟随最新</button>
        </div>}
      </>}
  </aside>;
}
