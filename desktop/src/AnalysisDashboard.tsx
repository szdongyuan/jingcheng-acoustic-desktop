import { createContext, useCallback, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState, type ComponentProps, type PointerEvent, type ReactNode, type RefObject } from 'react';
import { AnalysisBars, AnalysisHeatmap, AnalysisLines } from './AnalysisCharts';
import { decodeLegacyAnalysisStft, dictionary, finite, type TimeFrequency, type Waveform } from './analysisData';
import { clampFloatingRect, resizeFloatingRect, type FloatingRect, type ResizeEdge } from './chartResize';
import {
  parseAnalysisResult, parsePartialAnalysisResult, parseRecordingAi, recordingAiLabels, steadyMeasurements,
  type AnalysisState, type ChannelAnalysis, type ChannelSteadySegmentAnalysis, type Levels, type LimitJudgment,
  type RecordingAi, type SteadyHighlight,
} from './analysisResult';
import { errorMessage, invoke, invokeManualCapture, type SpectrumCsvMetric } from './backend';
import type { NativeSpectrumCsv, SpectrumExportSource } from './chartOutput';
import { importedChannelLabel, readImportedFrameRange, type ImportedFrameRange } from './importedAudioData';
import { useLivePreview, type LiveLoudness, type LiveLoudnessUnavailableReason, type LiveSplUnavailableReason, type PreviewChannel } from './livePreview';
import { describeJudgment, type StoredJudgment } from './recordingJudgment';
import type { useImportedAudio } from './useImportedAudio';
import { currentAxisLabel, parseCurrentTrace, type CurrentTrace } from './currentTrace';
import { dashboardPanelTitles, defaultDevelopDashboardLayout, isDefaultDashboardLayout, isDefaultDevelopDashboardLayout, resolveDashboardChannel, type DashboardLayout, type DashboardPanel, type DashboardPresentation } from './dashboardLayout';
import type { ChartMetricPill, DevelopHistoricalDashboard, HistoricalDashboardSelection } from './developHistoricalDashboard';
import { selectionKey, useHistoricalAnalysis, type HistoricalAnalysisCache, type StaleSelectionHandler } from './historicalAnalysisCache';
import type { HistoricalStftCache, HistoricalStftState } from './historicalStftCache';
import { vibrationFrequencyMetrics, vibrationPulseMetrics } from './vibrationMetrics';
import './AnalysisDashboard.css';

type PanelPosition = { panel?: DashboardPanel; laneLabel?: string; emptyLabel?: string };

function MetricPills({ pills }: { pills: ReadonlyArray<string | ChartMetricPill> }) {
  return <span className="chart-metric-pills">
    {pills.map(pill => {
      const { text, tone, title } = typeof pill === 'string' ? { text: pill } : pill;
      return <span key={text} className={`chart-metric-pill${tone ? ` ${tone}` : ''}`} title={title}>{text}</span>;
    })}
  </span>;
}

const stftLoadingPill: ChartMetricPill = { text: '异步计算中…', tone: 'hd' };
function metricPillsAction(pills: ReadonlyArray<string | ChartMetricPill> = [], loading = false) {
  return pills.length > 0 || loading ? <MetricPills pills={loading ? [...pills, stftLoadingPill] : pills} /> : undefined;
}

function StftLoading() {
  return <div className="stft-loading-box" role="status">
    <span className="stft-spinner" aria-hidden="true" />正在异步计算 1:1 高清时频图…
  </div>;
}

function StftError({ message, onRetry }: { message: string; onRetry?: () => void }) {
  return <div className="stft-status-banner error" role="alert">
    <span>高清时频图计算失败：{message}</span>
    {onRetry && <button type="button" className="secondary compact" onClick={onRetry}>重试</button>}
  </div>;
}

function completedAcousticMetricPills(metric: 'spl' | 'loudness', lane: ChannelAnalysis | undefined): ChartMetricPill[] {
  if (!lane) return [];
  const steady = lane.steadySegment;
  if (steady?.status === 'failed') {
    return [{ text: '4段分段失败 · NG', tone: 'ng', title: steady.failure_reason ?? undefined }];
  }
  const pills: ChartMetricPill[] = [];
  const separate = steady?.status === 'ok' && steady.aggregation_mode === 'separate_segments';
  if (steady?.status === 'ok') {
    pills.push({
      text: separate ? '第3/4段分判' : steady.aggregation_mode === 'combined_average' ? '第3/4段合并' : '第3/4段平稳',
      tone: 'ok',
    });
  } else if (steady?.status === 'disabled') {
    pills.push({ text: '全窗口' });
  }
  if (metric === 'spl') {
    if (separate) {
      const s3 = steady.segment3?.spl_leq_db;
      const s4 = steady.segment4?.spl_leq_db;
      if (finite(s3) || finite(s4)) {
        pills.push({ text: `3段 ${finite(s3) ? s3.toFixed(1) : '--'} / 4段 ${finite(s4) ? s4.toFixed(1) : '--'} dB` });
      }
    } else if (finite(lane.spl)) {
      pills.push({ text: `平均 ${lane.spl.toFixed(1)} dB` });
    }
    return pills;
  }
  const unit = lane.loudness?.unit ?? steady?.segment3?.loudness_unit;
  if (unit !== 'sone' && unit !== 'phon') return pills;
  if (separate) {
    const s3 = steady.segment3?.loudness_average;
    const s4 = steady.segment4?.loudness_average;
    if (finite(s3) || finite(s4)) {
      pills.push({ text: `3段 ${finite(s3) ? s3.toFixed(2) : '--'} / 4段 ${finite(s4) ? s4.toFixed(2) : '--'} ${unit}` });
    }
  } else if (finite(lane.loudness?.average)) {
    pills.push({ text: `平均 ${lane.loudness.average.toFixed(2)} ${unit}` });
  }
  return pills;
}

function livePanelMetricPills(type: DashboardPanel['type'], lane: ChannelAnalysis | undefined): Array<string | ChartMetricPill> {
  if (!lane) return [];
  if (type === 'spl' || type === 'loudness') return completedAcousticMetricPills(type, lane);
  if (!lane.vibration) return [];
  if (type === 'vibration_frequency_stability') {
    return vibrationFrequencyMetrics(lane.vibration.fundamental, lane.vibration.dominant);
  }
  if (type === 'vibration_pulse') {
    return vibrationPulseMetrics(
      lane.vibration.rms,
      lane.vibration.peaks,
      lane.vibration.overallRms,
      lane.vibration.overallPeak,
      lane.vibration.overallCrest,
    );
  }
  return [];
}

export const FloatingChartBoundary = createContext<RefObject<HTMLElement | null> | null>(null);
const ChartResetKey = createContext('');
type FloatingCardOwner = { card: RefObject<HTMLElement | null>; restore(): void };
const ActiveFloatingCard = createContext<RefObject<FloatingCardOwner | null> | null>(null);
const resizeEdges: ResizeEdge[] = ['n', 's', 'e', 'w', 'nw', 'ne', 'sw', 'se'];

function visibleChartBounds(boundary: HTMLElement) {
  const rect = boundary.getBoundingClientRect();
  const left = Math.min(rect.right, Math.max(0, rect.left));
  const top = Math.min(rect.bottom, Math.max(0, rect.top));
  return { left, top,
    right: Math.max(left, Math.min(rect.right, document.documentElement.clientWidth || window.innerWidth)),
    bottom: Math.max(top, Math.min(rect.bottom, document.documentElement.clientHeight || window.innerHeight)),
  };
}

function AnalysisCard({ title, children, action, panel, laneLabel, emptyLabel = '暂无数据' }: PanelPosition & {
  title: string; children?: ReactNode; action?: ReactNode;
}) {
  const sharedBoundary = useContext(FloatingChartBoundary);
  const owner = useContext(ActiveFloatingCard)!;
  const resetKey = useContext(ChartResetKey);
  const cardRef = useRef<HTMLElement>(null);
  const drag = useRef<{ handle: HTMLSpanElement; id: number; x: number; y: number; edge: ResizeEdge; rect: FloatingRect } | null>(null);
  const [floating, setFloating] = useState<{ rect: FloatingRect; slotHeight: number } | null>(null);
  const boundary = useCallback(() => {
    const card = cardRef.current!;
    return sharedBoundary?.current ?? card.closest<HTMLElement>('.historical-dashboard-stage') ?? card.parentElement!;
  }, [sharedBoundary]);
  const finishDrag = useCallback(() => {
    const active = drag.current;
    drag.current = null;
    if (active?.handle.hasPointerCapture(active.id)) active.handle.releasePointerCapture(active.id);
  }, []);
  const release = useCallback(() => {
    finishDrag();
    if (owner.current?.card === cardRef) owner.current = null;
  }, [finishDrag, owner]);
  const restore = useCallback(() => { release(); setFloating(null); }, [release]);
  useLayoutEffect(() => { setFloating(null); return release; }, [resetKey, release]);
  const isFloating = floating !== null;
  useLayoutEffect(() => {
    if (!isFloating) return;
    const area = boundary();
    const reclamp = () => {
      const bounds = visibleChartBounds(area);
      setFloating(previous => {
        if (!previous) return null;
        const { rect } = previous;
        const next = clampFloatingRect(rect, bounds);
        return next.left === rect.left && next.top === rect.top && next.width === rect.width && next.height === rect.height
          ? previous : { ...previous, rect: next };
      });
    };
    const escape = (event: KeyboardEvent) => { if (event.key === 'Escape') restore(); };
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(reclamp);
    observer?.observe(area);
    window.addEventListener('resize', reclamp);
    window.addEventListener('scroll', reclamp, true);
    window.addEventListener('keydown', escape, true);
    return () => {
      observer?.disconnect();
      window.removeEventListener('resize', reclamp);
      window.removeEventListener('scroll', reclamp, true);
      window.removeEventListener('keydown', escape, true);
    };
  }, [boundary, isFloating, restore]);

  function startResize(event: PointerEvent<HTMLSpanElement>, edge: ResizeEdge) {
    if (event.button !== 0 || drag.current) return;
    event.preventDefault();
    const handle = event.currentTarget;
    handle.setPointerCapture(event.pointerId);
    const measured = cardRef.current!.getBoundingClientRect();
    const rect = clampFloatingRect(measured, visibleChartBounds(boundary()));
    if (owner.current?.card !== cardRef) {
      owner.current?.restore();
      owner.current = { card: cardRef, restore };
    }
    drag.current = { handle, id: event.pointerId, x: event.clientX, y: event.clientY, edge, rect };
    setFloating({ rect, slotHeight: floating?.slotHeight ?? measured.height });
  }
  function moveResize(event: PointerEvent<HTMLSpanElement>) {
    const active = drag.current;
    if (active?.id !== event.pointerId) return;
    const rect = resizeFloatingRect(active.rect, active.edge, event.clientX - active.x, event.clientY - active.y, visibleChartBounds(boundary()));
    setFloating(previous => previous && { ...previous, rect });
  }
  function endResize(event: PointerEvent<HTMLSpanElement>) {
    if (drag.current?.id === event.pointerId) finishDrag();
  }

  const position = panel && { gridRow: `${panel.row + 1} / span ${panel.row_span}`, gridColumn: `${panel.column + 1} / span ${panel.column_span}` };
  const rect = floating?.rect;
  return <>
    {floating && <div className="chart-card-placeholder" style={{ ...position, minHeight: floating.slotHeight }} aria-hidden="true" />}
    <section ref={cardRef} className="panel legacy-card analysis-card" data-floating={floating ? 'true' : undefined}
      style={rect ? {
        ...rect,
        paddingInline: Math.round(Math.min(10, Math.max(6, rect.width * 0.035))),
        paddingBlock: Math.round(Math.min(8, Math.max(5, rect.height * 0.035))),
      } : position}
      data-dashboard-panel={panel?.id} data-dashboard-type={panel?.type}>
      <div className="panel-heading analysis-card-heading">
        <div className="analysis-card-title-group">
          <h2 title={title}>{title}</h2>
          {laneLabel && <span className="dashboard-lane">{laneLabel}</span>}
        </div>
        {action}
        {floating && <button type="button" className="secondary compact chart-restore" onClick={restore}>还原</button>}
      </div>
      {children ?? <div className="legacy-chart-empty">{emptyLabel}</div>}
      {resizeEdges.map(edge => <span key={edge} className={`chart-resize-handle chart-resize-${edge}`} data-edge={edge} aria-hidden="true"
        onPointerDown={event => startResize(event, edge)} onPointerMove={moveResize} onPointerUp={endResize}
        onPointerCancel={endResize} onLostPointerCapture={endResize} />)}
    </section>
  </>;
}

function ChartGrid({ className = '', ...props }: ComponentProps<'div'>) {
  const owner = useRef<FloatingCardOwner | null>(null);
  return <ActiveFloatingCard.Provider value={owner}>
    <div className={`legacy-dashboard-grid${className ? ` ${className}` : ''}`} {...props} />
  </ActiveFloatingCard.Provider>;
}

function DashboardGrid({ layout, renderPanel, className = '' }: { layout: DashboardLayout; renderPanel: (panel: DashboardPanel) => ReactNode; className?: string }) {
  const style = { gridTemplateColumns: `repeat(${layout.columns}, minmax(0, 1fr))`, gridTemplateRows: `repeat(${layout.rows}, minmax(var(--dashboard-row-minimum, 260px), 1fr))` };
  return <ChartGrid className={`configured-dashboard-grid${className ? ` ${className}` : ''}`} data-layout-rows={layout.rows} style={style}>
    {layout.panels.map(renderPanel)}
  </ChartGrid>;
}

export const HistoricalStftSession = createContext<HistoricalStftCache | undefined>(undefined);

function useHistoricalStft(cache: HistoricalStftCache | undefined, selection: HistoricalDashboardSelection, snapshot: DevelopHistoricalDashboard | null) {
  const { runId, configId, causalRevision, manualRevision, successfulAttemptId } = selection;
  const key = selectionKey(selection);
  const sources = useMemo(() => [...new Set(snapshot?.panels.flatMap(({ panel, chartChannel }) =>
    isTimeFrequencyPanel(panel) && chartChannel !== null ? [chartChannel] : []))], [snapshot]);
  type ViewState = { state: HistoricalStftState; retry?: () => void };
  const [reads, setReads] = useState<{ cache: HistoricalStftCache; key: string; states: Map<number, ViewState> }>();
  useLayoutEffect(() => {
    if (!cache || !successfulAttemptId || !sources.length) { setReads(undefined); return; }
    const expected = { runId, configId, causalRevision, manualRevision, successfulAttemptId };
    const channels = sources.map(source => {
      try { return { source, read: cache.read(expected, source) }; }
      catch (error) { return { source, invalid: errorMessage(error) }; }
    });
    const publish = () => setReads({ cache, key, states: new Map<number, ViewState>(channels.map(({ source, read, invalid }) =>
      [source, read ? { state: read.getSnapshot(), retry: read.retry } : { state: { status: 'error', message: invalid } }])) });
    const unsubscribe = channels.flatMap(({ read }) => read ? [read.subscribe(publish)] : []);
    publish();
    return () => {
      unsubscribe.forEach(stop => stop());
      if (unsubscribe.length) void cache.cancelSelection();
    };
  }, [cache, key, runId, configId, causalRevision, manualRevision, successfulAttemptId, sources]);
  return reads && reads.cache === cache && reads.key === key ? reads.states : undefined;
}

export function HistoricalAnalysisDashboard({ selection, available, cache, stftCache, fallbackLayout, onStaleSelection }: {
  selection: HistoricalDashboardSelection; available: boolean; cache?: HistoricalAnalysisCache; stftCache?: HistoricalStftCache;
  fallbackLayout?: DashboardLayout | null; onStaleSelection?: StaleSelectionHandler;
}) {
  const session = useContext(HistoricalStftSession);
  const asyncStft = stftCache ?? session;
  const { snapshot, error, retry } = useHistoricalAnalysis(selection, available, cache, onStaleSelection);
  // Old plots may be retained across selection changes; valid replies can also be uncached.
  const activeSnapshot = available && !error && snapshot?.configId === selection.configId && snapshot.runId === selection.runId
    && snapshot.causalRevision === selection.causalRevision && snapshot.manualRevision === selection.manualRevision
    && snapshot.successfulAttemptId === selection.successfulAttemptId ? snapshot : null;
  const stftReads = useHistoricalStft(asyncStft, selection, activeSnapshot);
  const [retained, setRetained] = useState<DevelopHistoricalDashboard | null>(null);
  const stationSnapshot = snapshot?.configId === selection.configId ? snapshot : null;
  useEffect(() => {
    if (stationSnapshot?.layout) setRetained(stationSnapshot);
  }, [stationSnapshot]);
  const displaySnapshot = stationSnapshot?.layout ? stationSnapshot : retained?.configId === selection.configId ? retained : null;
  const loading = !error && stationSnapshot?.runId !== selection.runId;
  const noticeText = error ? '' : loading ? (available ? '正在读取已保存的历史分析…' : '等候录音结束后读取历史分析。')
    : stationSnapshot?.runId === selection.runId ? (stationSnapshot.resultMessage || stationSnapshot.chartsMessage || '') : '';
  const emptyLayout = fallbackLayout ?? defaultDevelopDashboardLayout;

  return <ChartResetKey.Provider value={JSON.stringify([selection.configId, selection.runId, selection.successfulAttemptId])}>
    <div className="historical-dashboard-stage" data-loading={loading ? 'true' : 'false'}>
    {(error || noticeText) && <div className={`dashboard-floating-notice${error ? ' error' : ''}`} role={error ? 'alert' : 'status'}>
      {error ? <><span>{error}</span><button type="button" className="secondary compact" disabled={!available}
        onClick={retry}>重新读取</button></> : <span>{noticeText}</span>}
    </div>}
    {displaySnapshot?.layout ? <DashboardGrid layout={displaySnapshot.layout} className={isDefaultDevelopDashboardLayout(displaySnapshot.layout) ? 'develop-default-dashboard-grid' : ''} renderPanel={dashboardPanel => {
      const saved = displaySnapshot.panels.find(item => item.panel.id === dashboardPanel.id);
      const plot = saved?.plot;
      const hdPanel = isTimeFrequencyPanel(dashboardPanel) && !!asyncStft && !!selection.successfulAttemptId;
      const read = hdPanel && activeSnapshot === displaySnapshot && saved?.chartChannel != null ? stftReads?.get(saved.chartChannel) : undefined;
      const state = read?.state;
      const waiting = hdPanel && saved?.chartChannel != null && activeSnapshot === displaySnapshot && (!state || state.status === 'loading');
      const title = saved?.title ?? dashboardPanelTitles[dashboardPanel.type];
      let content: ReactNode;
      if (waiting) content = <StftLoading />;
      else if (read?.state.status === 'error') content = <StftError message={read.state.message} onRetry={read.retry} />;
      else if (state?.status === 'ready') {
        const data = state.data;
        content = <AnalysisHeatmap label={title} times={data.times} frequencies={data.frequencies} levels={data.levels} quantized={data.quantized}
          levelUnit={data.unit} colorScaleDb={data.colorScaleDb} current={saved?.current} timeRangeSec={saved?.timeRangeSec}
          viewportKey={`${selection.runId}/${selection.successfulAttemptId}/${dashboardPanel.id}/${saved?.channel}`} />;
      } else if (plot?.kind === 'heatmap') content = <>
        {state?.status === 'fallback' && <div className="stft-status-banner info" role="status">
          原音频文件已被删除或移动，已自动回退显示旧存档时频图（{plot.props.times.length} × {plot.props.frequencies.length}）
        </div>}
        <AnalysisHeatmap {...plot.props} />
      </>;
      else if (plot?.kind === 'bars' && !hdPanel) content = <AnalysisBars {...plot.props} />;
      else if (plot?.kind === 'lines' && !hdPanel) content = <AnalysisLines {...plot.props} />;
      return <AnalysisCard key={dashboardPanel.id} panel={dashboardPanel} title={title}
        action={metricPillsAction(saved?.metricPills, waiting)}
        laneLabel={saved?.channelLabel ?? undefined} emptyLabel="历史记录未保存此图的数据">{content}</AnalysisCard>;
    }} /> : <DashboardGrid layout={emptyLayout} className={isDefaultDevelopDashboardLayout(emptyLayout) ? 'develop-default-dashboard-grid' : ''} renderPanel={dashboardPanel =>
      <AnalysisCard key={dashboardPanel.id} panel={dashboardPanel} title={dashboardPanelTitles[dashboardPanel.type]}
        emptyLabel={available && !error ? '正在读取…' : '暂无数据'} />} />}
    </div>
  </ChartResetKey.Provider>;
}

function isTimeFrequencyPanel(panel: DashboardPanel) {
  return panel.type === 'stft' || panel.type === 'vibration_stft';
}

const missingDashboardChannel = '本次录音没有此面板的通道';

function scaleLabel(level: Levels) {
  return level.weighting ? `${level.unit}（${level.weighting} 计权）` : level.unit;
}

function positiveFrequency(level: Levels): Levels | null {
  if (level.x.every(frequency => frequency > 0)) return level;
  const bins: number[] = [];
  for (const [index, frequency] of level.x.entries()) {
    if (frequency > 0) bins.push(index);
  }
  const x = bins.map(index => level.x[index]);
  const y = bins.map(index => level.y[index]);
  const golden = level.golden && bins.map(index => level.golden![index]);
  const lowerLimits = level.lowerLimits && bins.map(index => level.lowerLimits![index]);
  const upperLimits = level.upperLimits && bins.map(index => level.upperLimits![index]);
  if (y.every(point => point === null) && !golden?.some(point => point !== null)) return null;
  return { ...level, x, y, golden, lowerLimits, upperLimits };
}

function frequencyTraces(level: Levels, title: string) {
  const hasLimits = Boolean(level.lowerLimits?.some(v => v !== null) || level.upperLimits?.some(v => v !== null));
  const traces = level.difference
    ? [{ label: '与黄金样本的差值', values: level.y }, { label: '黄金样本参考（0 dB）', values: level.x.map(() => 0) }]
    : level.golden ? [{ label: '测量', values: level.y }, { label: '黄金样本', values: level.golden }]
    : [{ label: hasLimits ? '测量' : title, values: level.y }];
  if (level.lowerLimits?.some(v => v !== null)) traces.push({ label: '下限', values: level.lowerLimits });
  if (level.upperLimits?.some(v => v !== null)) traces.push({ label: '上限', values: level.upperLimits });
  return traces;
}

function FrequencyChart({ title, level: raw, log, bars = false, viewportKey, nativeSpectrum, ...position }: PanelPosition & {
  title: string; level: Levels | null; log?: boolean; bars?: boolean; viewportKey?: string; nativeSpectrum: NativeSpectrumCsv | null;
}) {
  const level = (bars || raw?.logarithmic) && raw ? positiveFrequency(raw) : raw;
  return <AnalysisCard title={title} {...position}>
    {level && (bars
      ? <AnalysisBars label={title} x={level.x} series={frequencyTraces(level, title)} viewportKey={viewportKey}
          nativeSpectrum={nativeSpectrum} yUnit={scaleLabel(level)} />
      : <AnalysisLines label={title} x={level.x} series={frequencyTraces(level, title)} viewportKey={viewportKey}
          nativeSpectrum={nativeSpectrum}
          xUnit={level.logarithmic ? '频率 (Hz，对数)' : '频率 (Hz)'} yUnit={scaleLabel(level)} logFrequency={log || level.logarithmic} />)}
  </AnalysisCard>;
}

function currentSteadyHighlight(steady: ChannelSteadySegmentAnalysis | undefined, metric: 'spl' | 'loudness'): SteadyHighlight | undefined {
  if (!steady) return undefined;
  const { status, aggregation_mode, failure_reason } = steady;
  return { status, aggregation_mode, failure_reason, segments: steadyMeasurements(steady).map(({ index, segment }) => {
    const value_label = metric === 'spl'
      ? (segment.spl_leq_db !== null ? `${segment.spl_leq_db.toFixed(1)} dB` : undefined)
      : (segment.loudness_average !== null ? `${segment.loudness_average.toFixed(2)} ${segment.loudness_unit}` : undefined);
    return {
      segment_index: index, start_sec: segment.start_sec, end_sec: segment.end_sec,
      status: segment[`${metric}_pass`] === false || segment[`${metric}_average_pass`] === false ? 'ng' : 'ok',
      ...(value_label && { value_label }),
      lower_limit: segment[`${metric}_lower_limit`], upper_limit: segment[`${metric}_upper_limit`],
    };
  }) };
}

function splPlot(channel: ChannelAnalysis | undefined, viewportKey?: string) {
  const spl = channel?.splTrace;
  return spl && <AnalysisLines label="声压级" x={spl.x} series={[{ label: '声压级', values: spl.y }]}
    xUnit="时间 (s)" yUnit={scaleLabel(spl)} viewportKey={viewportKey}
    hoverUnit={spl.unit} steadyHighlight={currentSteadyHighlight(channel.steadySegment, 'spl')} />;
}

function loudnessPlot(channel: ChannelAnalysis | undefined, viewportKey?: string) {
  const loudness = channel?.loudness;
  return loudness && <AnalysisLines label="响度趋势" x={loudness.time} series={[{ label: '响度', values: loudness.values }]}
    xUnit="时间 (s)" yUnit={`响度 (${loudness.unit})`} viewportKey={viewportKey}
    hoverUnit={loudness.unit} hoverEndInclusive={false} steadyHighlight={currentSteadyHighlight(channel.steadySegment, 'loudness')} />;
}

function vibrationFrequencyPlot(vibration: ChannelAnalysis['vibration'] | undefined, viewportKey?: string) {
  return vibration && <AnalysisLines label="振动频率稳定性" x={vibration.frequencyTime}
    series={[{ label: '基频', values: vibration.fundamental }, { label: '主频', values: vibration.dominant }]}
    xUnit="时间 (s)" yUnit="频率 (Hz)" viewportKey={viewportKey} />;
}

function vibrationPulsePlot(vibration: ChannelAnalysis['vibration'] | undefined, viewportKey?: string) {
  return vibration && <AnalysisLines label="振动脉冲" x={vibration.time}
    series={[{ label: '均方根值', values: vibration.rms }, { label: '峰值', values: vibration.peaks }]}
    xUnit="时间 (s)" yUnit="振动幅值" viewportKey={viewportKey} />;
}

function WaveformPlot({ waveform, label, viewportKey }: { waveform: Waveform; label: string; viewportKey?: string | number }) {
  return <AnalysisLines label={label} x={waveform.time}
    series={[{ label: '最小值', values: waveform.low }, { label: '最大值', values: waveform.high }]}
    xUnit="时间 (s)" yUnit="录音幅值" viewportKey={viewportKey} />;
}

function SoundTrend({ channel }: { channel: ChannelAnalysis }) {
  const { splTrace: spl, loudness } = channel;
  const [showLoudness, setShowLoudness] = useState(false);
  const plottedLoudness = loudness && (!spl || showLoudness) ? loudness : null;
  const title = plottedLoudness ? `响度（${plottedLoudness.unit}）` : '声压级（dB SPL）';
  const pills = completedAcousticMetricPills(plottedLoudness ? 'loudness' : 'spl', channel);
  const toggle = spl && loudness && <button type="button" className="secondary compact" onClick={() => setShowLoudness(value => !value)}>
    {plottedLoudness ? '显示声压级' : '显示响度'}</button>;
  const action = pills.length > 0 || toggle ? <>
    {pills.length > 0 && <MetricPills pills={pills} />}
    {toggle}
  </> : undefined;
  return <AnalysisCard title={title} action={action}>
    {plottedLoudness ? loudnessPlot(channel) : splPlot(channel)}
  </AnalysisCard>;
}

const liveSplUnavailable: Record<LiveSplUnavailableReason, string> = {
  uncalibrated: '麦克风校准不可用',
  invalid_settings: '声压级设置无效',
  no_signal: '当前采样窗口无有效声压信号',
  awaiting_samples: '等待连续采样',
};

const liveLoudnessUnavailable: Record<LiveLoudnessUnavailableReason, string> = {
  uncalibrated: '麦克风校准不可用',
  invalid_settings: '响度设置无效',
  awaiting_samples: '等待连续采样',
  stale: '响度读数已过期，等待新采样',
  calculation_failed: '当前样本无法计算响度',
};

const currentLabels: Record<CurrentTrace['phase'], string> = {
  waiting: '等待电流采样', sampling: '电流采样中', finished: '电流采样已结束', unavailable: '电流采样不可用',
};

function RecordingTimeFrequency({ stft, current, label, selection, viewportKey, timeRangeSec, showCaption = true }: {
  stft?: TimeFrequency | null; current: CurrentTrace | null; label?: string; showCaption?: boolean;
  selection?: ComponentProps<typeof AnalysisHeatmap>['selection']; viewportKey?: string | number;
  timeRangeSec?: ComponentProps<typeof AnalysisHeatmap>['timeRangeSec'];
}) {
  const measured = current?.points.some(point => point.value !== null)
    ? { unit: current.unit, points: current.points } : undefined;
  const caption = showCaption && current && <span role="status" aria-label="电流采样状态">
    {currentLabels[current.phase]}{current.detail ? ` · ${current.detail}` : ''}
    {measured && measured.unit === null && ' · 单位未指定'}{measured && ' · 时间为估算值'}</span>;
  if (stft) return <AnalysisHeatmap label={label} times={stft.times} frequencies={stft.frequencies} levels={stft.levels} quantized={stft.quantized}
    levelUnit={stft.unit} colorScaleDb={stft.colorScaleDb} current={measured} caption={caption} selection={selection} viewportKey={viewportKey} timeRangeSec={timeRangeSec} />;
  if (measured) return <AnalysisLines label="电流趋势" figureLabel="电流趋势" x={measured.points.map(point => point.time)}
    series={[{ label: '电流', values: measured.points.map(point => point.value) }]}
    xUnit="时间 (s)" yUnit={currentAxisLabel(measured.unit)} caption={caption} viewportKey={viewportKey} />;
  return caption && <p className="analysis-scale">{caption}</p>;
}

function liveCurrentReading(current: CurrentTrace) {
  const latest = current.points.at(-1);
  if (current.phase !== 'sampling' || !latest) return currentLabels[current.phase];
  if (latest.value === null) return '当前采样点缺失';
  return `${Number(latest.value.toPrecision(8))}${current.unit ? ` ${current.unit}` : ''}`;
}

function liveFrequencyUnit(lane: PreviewChannel | undefined, vibrationPanel: boolean) {
  return !vibrationPanel && lane?.spl && !(lane.spl.status === 'unavailable' && lane.spl.reason === 'uncalibrated')
    ? 'dB SPL' : 'dB';
}

function buildLiveLimitSeries(
  values: ReadonlyArray<number | null>,
  title: string,
  lowerLimits?: ReadonlyArray<number | null>,
  upperLimits?: ReadonlyArray<number | null>,
) {
  const hasLower = Boolean(lowerLimits?.some(v => v !== null));
  const hasUpper = Boolean(upperLimits?.some(v => v !== null));
  const series: Array<{ label: string; values: ReadonlyArray<number | null> }> = [
    { label: hasLower || hasUpper ? '测量' : title, values },
  ];
  if (hasLower && lowerLimits) series.push({ label: '下限', values: lowerLimits });
  if (hasUpper && upperLimits) series.push({ label: '上限', values: upperLimits });
  return series;
}

function liveSpectrumPlot(lane: PreviewChannel | undefined, title: string, vibrationPanel: boolean, viewportKey?: string | number) {
  const spectrum = lane?.spectrum;
  if (!spectrum) return null;
  const series = buildLiveLimitSeries(spectrum.levelsDb, title, spectrum.lowerLimitsDb, spectrum.upperLimitsDb);
  return <AnalysisLines label={title} x={spectrum.frequenciesHz} series={series}
    xUnit="频率 (Hz，对数)" yUnit={liveFrequencyUnit(lane, vibrationPanel)} logFrequency viewportKey={viewportKey} />;
}

function liveOctavePlot(lane: PreviewChannel | undefined, title: string, vibrationPanel: boolean, viewportKey?: string | number) {
  const octave = lane?.octave;
  if (!octave) return null;
  const hasBars = octave.levelsDb.some(v => v !== null)
    || Boolean(octave.lowerLimitsDb?.some(v => v !== null))
    || Boolean(octave.upperLimitsDb?.some(v => v !== null));
  if (!hasBars) return null;
  const series = buildLiveLimitSeries(octave.levelsDb, title, octave.lowerLimitsDb, octave.upperLimitsDb);
  return <AnalysisBars label={title} x={octave.frequenciesHz} series={series}
    yUnit={liveFrequencyUnit(lane, vibrationPanel)} viewportKey={viewportKey} />;
}

function liveSplPlot(lane: PreviewChannel | undefined, viewportKey?: string | number) {
  const trace = lane?.splTrace;
  if (!trace) return null;
  return <AnalysisLines label="实时声压级" x={trace.timesSec} series={[{ label: '声压级', values: trace.levelsDb }]}
    xUnit="时间 (s)" yUnit={`dB SPL（${trace.weighting} 计权）`} hoverUnit="dB SPL" viewportKey={viewportKey} />;
}

function liveLoudnessPlot(lane: PreviewChannel | undefined, viewportKey?: string | number) {
  const trace = lane?.loudnessTrace;
  if (!trace) return null;
  return <AnalysisLines label="实时响度趋势" x={trace.timesSec} series={[{ label: '响度', values: trace.values }]}
    xUnit="时间 (s)" yUnit={`响度 (${trace.unit})`} hoverUnit={trace.unit} hoverEndInclusive={false} viewportKey={viewportKey} />;
}

function liveVibrationFrequencyPlot(lane: PreviewChannel | undefined, viewportKey?: string | number) {
  const vib = lane?.vibration;
  if (!vib) return null;
  return <AnalysisLines label="实时振动频率稳定性" x={vib.timesSec}
    series={[{ label: '基频', values: vib.fundamentalHz }, { label: '主频', values: vib.dominantHz }]}
    xUnit="时间 (s)" yUnit="频率 (Hz)" viewportKey={viewportKey} />;
}

function liveVibrationPulsePlot(lane: PreviewChannel | undefined, viewportKey?: string | number) {
  const vib = lane?.vibration;
  if (!vib) return null;
  return <AnalysisLines label="实时振动脉冲" x={vib.timesSec}
    series={[{ label: '均方根值', values: vib.rmsValues }, { label: '峰值', values: vib.peakValues }]}
    xUnit="时间 (s)" yUnit="振动幅值" viewportKey={viewportKey} />;
}

function liveStreamingMetricPills(
  type: DashboardPanel['type'],
  lane: PreviewChannel | undefined,
  measuredLoudness: LiveLoudness | undefined,
): Array<string | ChartMetricPill> {
  if (type === 'spl') {
    const spl = lane?.spl;
    if (spl?.status === 'measured') {
      return [`实时 ${spl.levelDb.toFixed(1)} dB(${spl.weighting})`];
    }
    const last = lane?.splTrace?.levelsDb.at(-1);
    if (lane?.splTrace && last !== undefined && finite(last)) {
      return [`实时 ${last.toFixed(1)} dB(${lane.splTrace.weighting})`];
    }
    return [];
  }
  if (type === 'loudness') {
    if (measuredLoudness?.status === 'measured') {
      return [`实时 ${measuredLoudness.value.toFixed(2)} ${measuredLoudness.unit}`];
    }
    const last = lane?.loudnessTrace?.values.at(-1);
    if (lane?.loudnessTrace && last !== undefined && finite(last)) {
      return [`实时 ${last.toFixed(2)} ${lane.loudnessTrace.unit}`];
    }
    return [];
  }
  if (type === 'vibration_frequency_stability' && lane?.vibration) {
    return vibrationFrequencyMetrics(lane.vibration.fundamentalHz, lane.vibration.dominantHz);
  }
  if (type === 'vibration_pulse' && lane?.vibration) {
    return vibrationPulseMetrics(lane.vibration.rmsValues, lane.vibration.peakValues);
  }
  return [];
}

function LiveSoundTrend({ channel, measuredLoudness, viewportKey }: {
  channel: PreviewChannel; measuredLoudness: LiveLoudness | undefined; viewportKey?: string | number;
}) {
  const { splTrace, loudnessTrace } = channel;
  const [showLoudness, setShowLoudness] = useState(false);
  const plottedLoudness = loudnessTrace && (!splTrace || showLoudness) ? loudnessTrace : null;
  const title = plottedLoudness ? `响度（${plottedLoudness.unit}）` : '声压级（dB SPL）';
  const pills = liveStreamingMetricPills(plottedLoudness ? 'loudness' : 'spl', channel, measuredLoudness);
  const toggle = splTrace && loudnessTrace && <button type="button" className="secondary compact" onClick={() => setShowLoudness(value => !value)}>
    {plottedLoudness ? '显示声压级' : '显示响度'}</button>;
  const action = pills.length > 0 || toggle ? <>
    {pills.length > 0 && <MetricPills pills={pills} />}
    {toggle}
  </> : undefined;
  return <AnalysisCard title={title} action={action}>
    {plottedLoudness ? liveLoudnessPlot(channel, viewportKey) : liveSplPlot(channel, viewportKey)}
  </AnalysisCard>;
}

export function LiveRecordingDashboard({ jobId, configId, dashboard, develop = false, layoutStatus }: {
  jobId: string; configId: string; dashboard?: DashboardPresentation | null; develop?: boolean;
  layoutStatus?: 'ready' | 'pending' | 'error' | 'disabled';
}) {
  const preview = useLivePreview(jobId, configId, develop);
  const [source, chooseSource] = useState<number>();
  const [retainedPreview, setRetainedPreview] = useState<{
    jobId: string;
    snapshot: typeof preview.snapshot;
    sources: typeof preview.sources;
    loudness: typeof preview.loudness;
    current: typeof preview.current;
  } | null>(null);
  useEffect(() => {
    if (!develop) {
      setRetainedPreview(prev => (prev === null ? prev : null));
      return;
    }
    if (preview.snapshot) {
      setRetainedPreview(prev => (prev?.jobId === jobId && prev.snapshot === preview.snapshot
        && prev.loudness === preview.loudness && prev.current === preview.current
        ? prev : { jobId, snapshot: preview.snapshot, sources: preview.sources, loudness: preview.loudness, current: preview.current }));
    }
  }, [develop, jobId, preview.snapshot, preview.sources, preview.loudness, preview.current]);
  const held = develop && preview.phase === 'ended' && retainedPreview?.jobId === jobId ? retainedPreview : null;
  const snapshot = preview.snapshot ?? held?.snapshot ?? null;
  const current = preview.current ?? held?.current ?? null;
  const activeLoudness = preview.loudness.size > 0 ? preview.loudness : held?.loudness ?? preview.loudness;
  const baseSources = preview.sources.length ? preview.sources : held?.sources ?? [];
  const sources = baseSources.length ? baseSources : [...activeLoudness.keys()];
  const selected = source !== undefined && sources.includes(source) ? source : sources[0];
  const channel = snapshot?.channels.find(lane => lane.source === selected);
  const spl = channel?.spl;
  const loudness = selected === undefined ? undefined : activeLoudness.get(selected);
  const hasMeasurements = snapshot || activeLoudness.size > 0 || current;
  const audioStatus = preview.phase === 'ended' ? '等待录音状态确认'
    : preview.phase === 'unavailable' ? '实时预览暂不可用' : '等待实时预览…';
  const liveLanes = useMemo(() => new Map(snapshot?.channels.map(lane => [lane.source, lane])), [snapshot]);
  const layout = dashboard?.layout;
  const useDevelopDefault = develop && (!layout || isDefaultDevelopDashboardLayout(layout));
  const configured = useDevelopDefault ? defaultDevelopDashboardLayout
    : layout && (develop || !isDefaultDashboardLayout(layout)) ? layout : null;
  const panelSources = useMemo(() => {
    const physicalChannels = dashboard?.channels ?? (develop ? snapshot?.channels.map(lane => ({
      source_channel: lane.source, kind: lane.spl ? 'acoustic' as const : 'vibration' as const,
    })) : undefined);
    return new Map(configured?.panels.map(panel => [panel.id, resolveDashboardChannel(panel, physicalChannels ?? [])]));
  }, [configured, dashboard?.channels, develop, snapshot]);
  const currentPanel = configured?.panels.find(panel => isTimeFrequencyPanel(panel) && panelSources.get(panel.id) !== undefined)?.id;
  const summary = hasMeasurements ? <div className="analysis-summary">
        <div className="analysis-summary-heading">
          {snapshot ? <strong>实时录音预览</strong> : <strong role="status">{audioStatus}</strong>}
          {(snapshot || preview.loudness.size > 0) && selected !== undefined && (sources.length > 1
            ? <label>显示通道<select value={selected} onChange={event => chooseSource(Number(event.target.value))}>
              {sources.map(lane => <option key={lane} value={lane}>通道 {lane + 1}</option>)}
            </select></label> : <span>通道 {selected + 1}</span>)}
        </div>
        <dl>
          {snapshot || activeLoudness.size > 0 ? <>
            {snapshot && <><dt>采样率</dt><dd>{snapshot.sampleRate} Hz</dd></>}
            {spl && <><dt>实时声压级</dt><dd className="live-spl-reading">
              {spl.status === 'measured' ? `${spl.levelDb.toFixed(1)} dB(${spl.weighting})` : liveSplUnavailable[spl.reason]}
            </dd></>}
            {loudness && <><dt>实时响度</dt><dd aria-label="实时响度读数">
              {loudness.status === 'measured' ? `${loudnessNumber.format(loudness.value)} ${loudness.unit}` : liveLoudnessUnavailable[loudness.reason]}
            </dd></>}
          </> : null}
          {current && <><dt>实时电流</dt><dd aria-label="实时电流读数">{liveCurrentReading(current)}</dd></>}
        </dl>
      </div> : <div className="legacy-chart-empty" role="status">{audioStatus}</div>;

  if (develop && layoutStatus === 'pending' && !layout) {
    return <div className="panel legacy-card" role="status">正在读取当前工位的结果布局…</div>;
  }
  const duration = snapshot?.durationSec;
  const timeRangeSec = develop && duration !== undefined && duration > 0 ? [0, duration] as const : undefined;
  const resetKey = `${jobId}:${configId}:${selected}`;
  if (configured) return <ChartResetKey.Provider value={resetKey}><div className="historical-dashboard-stage"><DashboardGrid className={useDevelopDefault ? 'develop-default-dashboard-grid' : ''} layout={configured} renderPanel={panel => {
    if (panel.type === 'result_summary') return <AnalysisCard key={panel.id} panel={panel} title="检测结果">{summary}</AnalysisCard>;
    const title = dashboardPanelTitles[panel.type];
    const lane = panelSources.get(panel.id);
    if (lane === undefined) return <AnalysisCard key={panel.id} panel={panel} title={title}
      emptyLabel={useDevelopDefault && !snapshot ? '暂无数据' : missingDashboardChannel} />;
    const displayed = liveLanes.get(lane);
    const measuredSpl = displayed?.spl;
    const measuredLoudness = activeLoudness.get(lane);
    const showCaption = currentPanel === panel.id;
    const panelKey = `${jobId}:${panel.id}:${lane}`;
    const action = metricPillsAction(liveStreamingMetricPills(panel.type, displayed, measuredLoudness));
    let content: ReactNode = null;
    if (isTimeFrequencyPanel(panel)) {
      if (displayed?.stft || (showCaption && current)) {
        content = <RecordingTimeFrequency label="实时时频图" stft={displayed?.stft} current={current} showCaption={showCaption}
          viewportKey={lane} timeRangeSec={timeRangeSec} />;
      }
    } else if (panel.type === 'spectrum' || panel.type === 'vibration_spectrum') {
      content = liveSpectrumPlot(displayed, title, panel.type === 'vibration_spectrum', panelKey);
    } else if (panel.type === 'octave' || panel.type === 'vibration_octave') {
      content = liveOctavePlot(displayed, title, panel.type === 'vibration_octave', panelKey);
    } else if (panel.type === 'spl') {
      content = liveSplPlot(displayed, panelKey) ?? (measuredSpl ? <p className="dashboard-live-reading">
        {measuredSpl.status === 'measured' ? `${measuredSpl.levelDb.toFixed(1)} dB(${measuredSpl.weighting})` : liveSplUnavailable[measuredSpl.reason]}
      </p> : null);
    } else if (panel.type === 'loudness') {
      content = liveLoudnessPlot(displayed, panelKey) ?? (measuredLoudness ? <p className="dashboard-live-reading">
        {measuredLoudness.status === 'measured' ? `${loudnessNumber.format(measuredLoudness.value)} ${measuredLoudness.unit}` : liveLoudnessUnavailable[measuredLoudness.reason]}
      </p> : null);
    } else if (panel.type === 'vibration_frequency_stability') {
      content = liveVibrationFrequencyPlot(displayed, panelKey);
    } else if (panel.type === 'vibration_pulse') {
      content = liveVibrationPulsePlot(displayed, panelKey);
    }
    return <AnalysisCard key={panel.id} panel={panel} title={title} action={action} laneLabel={`通道 ${lane + 1}`}>{content}</AnalysisCard>;
  }} />
    {develop && <details className="develop-analysis-details develop-live-preview">
      <summary>显示实时波形和声压级</summary>
      {!configured.panels.some(panel => panel.type === 'result_summary') && summary}
      {channel?.waveform && <WaveformPlot label="实时录音波形" waveform={channel.waveform} viewportKey={selected} />}
    </details>}
  </div></ChartResetKey.Provider>;

  const fallbackVibration = Boolean(channel && !channel.spl);
  return <ChartResetKey.Provider value={resetKey}><ChartGrid>
    <AnalysisCard title="检测结果">{summary}</AnalysisCard>
    <AnalysisCard title="时频图（频率Hz，幅值dB）">
      {(channel?.stft || current) && <RecordingTimeFrequency label="实时时频图" stft={channel?.stft} current={current} viewportKey={selected} />}
    </AnalysisCard>
    <AnalysisCard title="频谱（dB）">
      {liveSpectrumPlot(channel, '频谱（dB）', fallbackVibration, selected)}
    </AnalysisCard>
    <AnalysisCard title="倍频程（dB）">
      {liveOctavePlot(channel, '倍频程（dB）', fallbackVibration, selected)}
    </AnalysisCard>
    {channel && (channel.splTrace || channel.loudnessTrace)
      ? <LiveSoundTrend key={resetKey} channel={channel} measuredLoudness={loudness} viewportKey={selected} />
      : <AnalysisCard title="振动频率稳定性" action={metricPillsAction(liveStreamingMetricPills('vibration_frequency_stability', channel, loudness))}>
        {liveVibrationFrequencyPlot(channel, selected)}
      </AnalysisCard>}
    <AnalysisCard title="录音波形">
      {channel?.waveform && <WaveformPlot label="实时录音波形" waveform={channel.waveform} viewportKey={selected} />}
    </AnalysisCard>
  </ChartGrid></ChartResetKey.Provider>;
}

const seconds = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 3 });
const loudnessNumber = new Intl.NumberFormat('zh-CN', { maximumSignificantDigits: 5, useGrouping: false });

async function readPartialAnalysisStatus(jobId: string, requestId: string) {
  const params = { job_id: jobId, request_id: requestId };
  if (!window.backend?.invokeManualCapture) return invoke('test.partial_analysis_status', params);
  const reply = await invokeManualCapture('test.partial_analysis_status', params);
  if (!reply.ok) throw Object.assign(new Error(reply.error.message), { code: reply.error.code });
  return reply.value;
}

type RecordingStftLane = TimeFrequency | Error | 'loading';
type DecodedRecordingStft = { status: 'ready'; channels: ReadonlyMap<number, RecordingStftLane>; retryLane(source: number): void };
type RecordingStft = { status: 'loading' } | { status: 'error'; message: string; onRetry?: () => void } | DecodedRecordingStft;

export function useRecordingAnalysis({ enabled, jobId, audioId, configId, partial }: {
  enabled: boolean; jobId: string | null; audioId: string | null; configId: string | undefined;
  partial?: { requestId: string; durableFrames: string } | null;
}) {
  const partialRequestId = partial?.requestId;
  const durableFrames = partial?.durableFrames;
  const key = enabled && jobId && configId
    ? partialRequestId && durableFrames ? `partial:${jobId}:${partialRequestId}:${configId}:${durableFrames}`
      : audioId ? `${jobId}:${audioId}:${configId}` : null
    : null;
  const [snapshot, setSnapshot] = useState<{ key: string; state: AnalysisState; current: CurrentTrace | null;
    ai: RecordingAi | null; stft?: RecordingStft } | null>(null);
  const [refresh, setRefresh] = useState(0);

  useEffect(() => {
    if (!key || !jobId) return;
    const expected = { key, jobId, audioId, configId, requestId: partialRequestId };
    let active = true;
    let timer: number | undefined;
    let decodedStft: DecodedRecordingStft | undefined;
    const publish = (state: AnalysisState, current: CurrentTrace | null = null, ai: RecordingAi | null = null, stft?: RecordingStft) => {
      if (active) setSnapshot({ key: expected.key, state, current, ai, stft });
    };
    const pollAgain = () => { if (active) timer = window.setTimeout(readStatus, 400); };
    const readRawStatus = async () => dictionary(await (expected.requestId
      ? readPartialAnalysisStatus(expected.jobId, expected.requestId)
      : invoke('test.analysis_status', { job_id: expected.jobId })));

    async function retryLane(source: number) {
      if (!active || !(decodedStft?.channels.get(source) instanceof Error)) return;
      function publishLane(value: RecordingStftLane) {
        // Merge into the latest decoded lanes; other cards may finish retrying in the meantime.
        const previous = decodedStft!;
        const stft = { ...previous, channels: new Map(previous.channels).set(source, value) };
        decodedStft = stft;
        setSnapshot(snapshot => snapshot?.key === expected.key && snapshot.stft?.status === 'ready' ? { ...snapshot, stft } : snapshot);
      }
      publishLane('loading');
      try {
        const raw = await readRawStatus();
        if (!active) return;
        if (raw?.job_id !== expected.jobId || raw.config_id !== expected.configId || raw.audio_data_id !== expected.audioId) {
          throw new Error('时频图回执与本次录音不符。');
        }
        const stft = raw.phase === 'complete' ? await decodeLegacyAnalysisStft(raw, source) : null;
        if (!stft) throw new Error('本次录音的通道时频图尚不可用。');
        if (active) publishLane(stft);
      } catch (error) {
        if (active) publishLane(new Error(errorMessage(error)));
      }
    }

    async function readStatus() {
      try {
        const raw = await readRawStatus();
        if (!active) return;
        if (!raw || raw.job_id !== expected.jobId || typeof raw.config_id !== 'string'
          || (expected.requestId ? raw.request_id !== expected.requestId || raw.config_id !== expected.configId
            : raw.audio_data_id !== expected.audioId)) {
          publish({ phase: 'unavailable', detail: expected.requestId ? '回执与本次早停录音不符。' : '暂时无法确认此次录音的分析结果。' });
          return;
        }
        if (raw.config_id !== expected.configId) { publish({ phase: 'other' }); return; }
        const current = parseCurrentTrace(raw.current);
        const ai = expected.requestId ? null : parseRecordingAi(raw.ai);
        if (raw.phase === 'queued' || raw.phase === 'running') {
          publish({ phase: raw.phase }, current, ai);
          pollAgain();
        } else if (raw.phase === 'failed') {
          publish({ phase: 'failed', detail: typeof raw.detail === 'string' && raw.detail ? raw.detail : '分析未完成。' }, current, ai);
          if (ai?.phase === 'running' || ai?.phase === 'queued') pollAgain();
        } else if (raw.phase === 'complete') {
          const data = dictionary(raw.result);
          const result = expected.requestId && durableFrames
            ? parsePartialAnalysisResult(data, durableFrames)
            : data?.audio_data_id === expected.audioId ? parseAnalysisResult(data) : null;
          if (!result) {
            publish({ phase: 'unavailable', detail: '分析结果无法显示。' }, current, ai);
          } else {
            const state = { phase: 'complete', result,
              judgmentSaveError: !expected.requestId && typeof raw.judgment_save_error === 'string' ? raw.judgment_save_error : undefined,
            } as const;
            if (!expected.requestId && raw.stft_state === 'ready' && !decodedStft) {
              publish(state, current, ai, { status: 'loading' });
              const channels = new Map<number, TimeFrequency | Error>();
              for (const { source } of result.channels) {
                try {
                  const stft = await decodeLegacyAnalysisStft(raw, source);
                  if (stft) channels.set(source, stft);
                } catch (error) {
                  channels.set(source, new Error(errorMessage(error)));
                }
                if (!active) return;
              }
              decodedStft = { status: 'ready', channels, retryLane };
            }
            const stft = expected.requestId ? undefined : raw.stft_state === 'loading' ? { status: 'loading' } as const
              : raw.stft_state === 'ready' ? decodedStft : raw.stft_state === 'error' ? { status: 'error', message: '未能生成本次录音的时频图。' } as const : undefined;
            publish(state, current, ai, stft);
          }
          if ((!expected.requestId && raw.stft_state === 'loading') || ai?.phase === 'running' || ai?.phase === 'queued') pollAgain();
        } else {
          publish({ phase: 'unavailable', detail: '暂时无法识别后端的分析状态。' });
        }
      } catch (error) {
        if (expected.requestId && dictionary(error)?.code === 'BACKEND_BUSY') pollAgain();
        else if (active) {
          const detail = errorMessage(error);
          let retried = false;
          const onRetry = () => {
            if (!active || retried) return;
            retried = true;
            setSnapshot(previous => previous?.key === expected.key
              ? { ...previous, stft: { status: 'loading' } } : previous);
            void readStatus();
          };
          setSnapshot(previous => previous?.key === expected.key && previous.state.phase === 'complete' && previous.stft?.status === 'loading'
            ? { ...previous, stft: { status: 'error', message: detail, onRetry } }
            : { key: expected.key, state: { phase: 'unavailable', detail }, current: null, ai: null });
        }
      }
    }
    publish({ phase: 'queued' });
    void readStatus();
    return () => { active = false; window.clearTimeout(timer); };
  }, [key, jobId, audioId, configId, partialRequestId, durableFrames, refresh]);

  const matched = key && snapshot?.key === key ? snapshot : null;
  const spectrumExport: SpectrumExportSource | null = matched?.state.phase === 'complete' && jobId
    ? partialRequestId ? { source: { job_id: jobId, request_id: partialRequestId } }
      : audioId ? { source: { job_id: jobId, audio_data_id: audioId } } : null
    : null;
  return { key, partial: Boolean(key && partialRequestId), status: matched?.state ?? null,
    current: matched?.current ?? null, ai: matched?.ai ?? null, stft: matched?.stft, spectrumExport, retry: () => setRefresh(value => value + 1) };
}

const limitLabels: Record<LimitJudgment['status'], string> = {
  ok: '合格（OK）', ng: '不合格（NG）', not_configured: '未配置自动判定项', unavailable: '自动判定不可用',
};
const partialLimitLabels: Record<LimitJudgment['status'], string> = {
  ok: '符合限值', ng: '超出限值', not_configured: '未配置限值', unavailable: '限值计算不可用',
};
const metricLabels = new Map([
  ['spl', '声压级'], ['spl_average', '等效声压级'], ['fft', '频谱'], ['octave', '倍频程'],
  ['loudness', '响度'], ['loudness_average', '平均响度'], ['ai', 'AI 判定'], ['steady_segment', '4 段平稳段'],
]);
for (const index of [3, 4]) {
  for (const metric of ['spl', 'spl_average', 'loudness', 'loudness_average']) {
    metricLabels.set(`${metric}_segment${index}`, `第 ${index} 段${metricLabels.get(metric)}`);
  }
}

function SteadySegmentSummary({ steady }: { steady: ChannelSteadySegmentAnalysis }) {
  const { status, aggregation_mode: mode, duration_sec: duration } = steady;
  const separate = mode === 'separate_segments';
  const segments = steadyMeasurements(steady);
  const failed = status === 'failed';
  const badge = failed ? '4 段分段失败 · 直接判 NG' : status === 'disabled' ? '全分析窗口 · 已关闭平稳段开关'
    : separate ? '第 3/4 段分别判定' : mode === 'combined_average' ? `第 3/4 段合并平均 · ${(duration * 2).toFixed(2)} s`
    : `第 3/4 段较大值 · ${duration.toFixed(2)} s`;
  const format = (value: number | null, unit: string) => value === null ? '--' : `${value.toFixed(2)} ${unit}`;
  const range = (start: number, end: number) => `${start.toFixed(2)}–${end.toFixed(2)} s`;
  return <div className="steady-summary">
    <span className="steady-scope" data-status={status}>{badge}</span>
    {status === 'ok' && (separate ? <>
      <div className="steady-segments">{segments.map(({ index, segment }) => {
        const { spl_pass, spl_average_pass, loudness_pass, loudness_average_pass, loudness_unit: unit } = segment;
        const passes = [spl_pass, spl_average_pass, loudness_pass, loudness_average_pass];
        const result = passes.includes(false) ? 'ng' : passes.includes(true) ? 'ok' : 'not-configured';
        return <div className="steady-segment-row" key={index} data-result={result}>
          <strong>第 {index} 段（{range(segment.start_sec, segment.end_sec)}）</strong>
          <span className="steady-segment-verdict">{result === 'ng' ? '不通过' : result === 'ok' ? '通过' : '未判定'}</span>
          <span>平均声压级 {format(segment.spl_leq_db, 'dB SPL')} · 峰值 {format(segment.spl_max_db, 'dB SPL')}</span>
          <span>平均响度 {format(segment.loudness_average, unit)} · 峰值 {format(segment.loudness_max, unit)}</span>
        </div>;
      })}</div>
      {segments.some(({ segment }) => segment.spl_max_db !== null || segment.loudness_max_sone !== null)
        && <p className="steady-plc-note">PLC 上报峰值取两段较大值</p>}
    </> : <div className="steady-ranges">{segments.map(({ index, segment }) => <span key={index}>
      第 {index} 段（{range(segment.start_sec, segment.end_sec)}）</span>)}</div>)}
  </div>;
}

const genericAiLabels = new Set(['PASS', 'FAIL', 'OK', 'NG', '通过', '合格', '正常', '不通过', '不合格', '失败', '异常']);

function JudgmentBadge({ value, pending, faultLabel }: { value: StoredJudgment | null; pending: boolean; faultLabel?: string | null }) {
  const result = describeJudgment(value, pending);
  return value?.label === 'OK' || value?.label === 'NG'
    ? <span className={`label-badge ${value.label === 'OK' ? 'ok' : 'ng'}`}>{result}{faultLabel && `（${faultLabel}）`}</span> : <>{result}</>;
}

const clipLabels = {
  starting: '正在启动播放…', playing: '正在播放片段…', stopping: '正在停止播放…',
  completed: '片段播放结束', stopped: '片段已停止', failed: '片段播放失败', unknown: '播放状态待核对',
};

type ImportedReview = NonNullable<ReturnType<typeof useImportedAudio>['review']>;

function describeFrameRange(range: ImportedFrameRange) {
  return `起始帧 ${range.startFrame} · 结束帧 ${range.endFrame}（不含）`;
}

function hasSubmillisecondBoundary(range: ImportedFrameRange, sampleRate: number | null | undefined) {
  if (!sampleRate) return false;
  const rate = BigInt(sampleRate);
  return [range.startFrame, range.endFrame].some(frame => (BigInt(frame) * 1000n) % rate !== 0n);
}

function ImportedTimeFrequency({ review, wavChannel, windowStft, current, showPlot = true }: {
  review: ImportedReview; wavChannel: number | undefined; windowStft?: TimeFrequency | null; current: CurrentTrace | null;
  showPlot?: boolean;
}) {
  const { range, analyzed, clip, sampleRate } = review;
  const [showWindow, setShowWindow] = useState(false);
  const [frameInput, setFrameInput] = useState<{ rangeKey: string; start: string; end: string } | null>(null);
  const rangeKey = range ? `${range.startFrame}:${range.endFrame}` : '';
  const fields = (review.recordingKind || !showPlot) && range && (frameInput?.rangeKey === rangeKey ? frameInput
    : { start: String(range.startFrame), end: String(range.endFrame) });
  const invalidRange = Boolean(fields && !readImportedFrameRange(fields.start, fields.end, review.sourceFrames));
  function changeFrame(field: 'start' | 'end', value: string) {
    if (!fields || !review.canChooseRange) return;
    const values = { ...fields, [field]: value };
    const exact = readImportedFrameRange(values.start, values.end, review.sourceFrames);
    if (exact) review.chooseRange(exact);
    setFrameInput({ ...values, rangeKey: exact ? `${exact.startFrame}:${exact.endFrame}` : rangeKey });
  }

  const overview = wavChannel === undefined ? undefined : review.overview?.get(wavChannel);
  const frameCount = Number(review.sourceFrames);
  const fullFile = overview && (!showWindow || !windowStft);
  const stft = fullFile ? overview.stft : windowStft;
  const selection = fullFile && range && analyzed && sampleRate ? {
    frameCount, sampleRate, selected: range, analyzed,
    onSelect: review.canChooseRange && Number.isSafeInteger(frameCount) ? review.chooseRange : undefined,
  } : undefined;
  return <>
    {showPlot && <RecordingTimeFrequency stft={stft} current={current} label={fullFile ? '全文件时频图' : '分析区间时频图'}
      selection={selection} viewportKey={fullFile ? 'full' : `${analyzed?.startFrame}:${analyzed?.endFrame}`} />}
    <div className="imported-wav-range">
      {(overview || review.recordingKind) && sampleRate && <p>文件全长 {seconds.format(frameCount / sampleRate)} s · {review.sourceFrames} 帧{overview?.sampled ? ' · 概览采用抽样绘制' : ''}
        {showPlot && selection?.onSelect && ' · 在图上拖动选择片段'}</p>}
      {analyzed && <p role="status" aria-label="本次分析帧区间">本次分析 · {describeFrameRange(analyzed)}</p>}
      {range && <p role="status" aria-label="WAV 选区">{describeFrameRange(range)}</p>}
      {fields && <div className="recorded-frame-fields">
        <label>起始帧<input type="text" inputMode="numeric" value={fields.start} disabled={!review.canChooseRange}
          aria-invalid={invalidRange || undefined} onChange={event => changeFrame('start', event.target.value)} /></label>
        <label>结束帧（不含）<input type="text" inputMode="numeric" value={fields.end} disabled={!review.canChooseRange}
          aria-invalid={invalidRange || undefined} onChange={event => changeFrame('end', event.target.value)} /></label>
      </div>}
      {invalidRange && <p className="statistics-error">请输入录音范围内的整数帧，结束帧须大于起始帧。</p>}
      {range && <div className="imported-range-actions">
        {showPlot && overview && windowStft && <button type="button" className="secondary compact" onClick={() => setShowWindow(show => !show)}>
          {fullFile ? '显示分析区间时频图' : '显示全文件时频图'}
        </button>}
        <button type="button" className="secondary compact" disabled={!review.canChooseRange || invalidRange} onClick={() => review.analyzeRange()}>重新分析选区</button>
        {review.aiRerunAvailable && <button type="button" className="secondary compact" data-testid="record-review-run-ai"
          disabled={!review.canChooseRange || invalidRange} onClick={() => review.analyzeRange(true)}>重新分析选区并重跑 AI</button>}
        {review.clipAvailable && analyzed && wavChannel !== undefined &&
          <button type="button" className="secondary compact" disabled={!clip.canPlay || invalidRange} onClick={() => review.playRange(wavChannel)}>播放片段</button>}
        {clip.canStop && <button type="button" className="secondary compact" onClick={clip.stop}>停止播放</button>}
        {clip.state?.phase === 'unknown' && !clip.state.poll &&
          <button type="button" className="secondary compact" onClick={clip.retry}>核对播放状态</button>}
      </div>}
      {clip.state && <p role="status" aria-label="片段播放状态">{clipLabels[clip.state.phase]}
        {clip.state.message ? ` · ${clip.state.message}` : ''}{` · WAV ${clip.state.wavChannel + 1} · ${describeFrameRange(clip.state.range)}`}
        {clip.state.deviceSampleRate !== null && clip.state.deviceSampleRate !== clip.state.sourceSampleRate && <> · <span aria-label="片段播放采样率">
          {`${clip.state.sourceSampleRate.toLocaleString('zh-CN')} Hz → ${clip.state.deviceSampleRate.toLocaleString('zh-CN')} Hz`}
        </span></>}
      </p>}
      {review.actionError && <p className="statistics-error" role="alert">{review.actionError}</p>}
    </div>
  </>;
}

export function AnalysisDashboard({ analysis, judgment, judgmentPending, imported, recordReviewAction, dashboard, developDefault = false, resetKey }: {
  analysis: Omit<ReturnType<typeof useRecordingAnalysis>, 'stft'> & { stft?: RecordingStft };
  judgment: StoredJudgment | null; judgmentPending: boolean;
  imported?: ReturnType<typeof useImportedAudio>['review'];
  recordReviewAction?: ReactNode;
  dashboard?: DashboardPresentation | null;
  developDefault?: boolean;
  resetKey?: string;
}) {
  const { key, status, retry } = imported ?? analysis;
  const recordingReview = Boolean(imported?.recordingKind);
  const recoveredReview = imported?.recordingKind === 'recovered_partial';
  const partialReview = recoveredReview || imported?.recordingKind === 'partial';
  const partial = partialReview || (!imported && analysis.partial);
  const partialStatusId = recoveredReview ? 'recovered-review-status' : partialReview ? 'partial-review-status'
    : partial ? 'partial-analysis-status' : undefined;
  const [recordedChoice, setRecordedChoice] = useState<{ key: string; source: number } | null>(null);
  const [importedChoice, setImportedChoice] = useState<{ key: string; source: number } | null>(null);
  const choice = imported ? importedChoice : recordedChoice;
  const setChoice = imported ? setImportedChoice : setRecordedChoice;
  const result = status?.phase === 'complete' ? status.result : null;
  const current = recoveredReview || (imported && !recordingReview) ? null : analysis.current;
  const reviewAi = imported?.recordingKind === 'committed' ? imported.reviewAi : undefined;
  const ai = imported || partial ? reviewAi : analysis.ai;
  const aiDescription = ai && [recordingAiLabels[ai.phase], ai.label, ai.score === null ? null : `评分 ${ai.score}`, ai.summary, ai.detail]
    .filter(part => part !== null).join(' · ');
  const confirmedJudgment = judgment?.source === 'manual' || (judgment?.source === 'auto' && result?.judgment?.status.toUpperCase() === judgment.label);
  // Both hooks scope their replies to the current job/audio. A label is a
  // diagnosis only when this exact complete analysis and the stored automatic
  // result agree that AI itself failed; review and partial results are not
  // authority for the original recording's stored judgment.
  const aiChecks = result?.judgment?.checks.filter(check => check.metric === 'ai') ?? [];
  const candidateFaultLabel = ai?.phase === 'success' ? ai.label?.trim() : null;
  const faultLabel = !imported && !partial && !!key && !judgmentPending && status?.phase === 'complete'
    && !status.judgmentSaveError && judgment?.source === 'auto' && judgment.label === 'NG'
    && result?.judgment?.status === 'ng' && aiChecks.length === 1 && aiChecks[0].channel === null
    && aiChecks[0].status === 'ng' && candidateFaultLabel && !genericAiLabels.has(candidateFaultLabel.toUpperCase())
    ? candidateFaultLabel : null;
  const channel = result?.channels.find(item => choice && choice.key === key && choice.source === item.source) ?? result?.channels[0];
  const analysisViewport = `${key}:${result?.startFrame}:${result?.endFrame}`;
  const selectedViewport = `${analysisViewport}:${channel?.source}`;
  const spectrumExport = imported ? imported.spectrumExport : analysis.spectrumExport;
  function nativeSpectrum(sourceChannel: number | undefined, metric: SpectrumCsvMetric): NativeSpectrumCsv | null {
    return result && spectrumExport && sourceChannel !== undefined ? { ...spectrumExport, sourceChannel, metric } : null;
  }
  const importedLabels = new Map(imported?.assignments.map(assignment => [assignment.wav_channel, importedChannelLabel(assignment, recordingReview)]));
  const labelFor = (source: number) => importedLabels.get(source) ?? `通道 ${source + 1}`;
  const checks = result?.judgment?.checks.filter(check => check.metric !== 'ai' || (!partial && (!imported || recordingReview))) ?? [];
  const shownLimitLabels = partial ? partialLimitLabels : limitLabels;
  const warnings = imported ? [...new Set([...imported.warnings, ...(channel?.warnings ?? [])])] : channel?.warnings ?? [];
  const isVibration = channel?.role === 'vibration';
  const steady = channel?.steadySegment;
  const steadyFailed = steady?.status === 'failed';
  const spectrumTitle = isVibration ? '振动频谱' : '频谱（dB）';
  const timeFrequencyTitle = isVibration ? '振动纹理' : '时频图（频率Hz，幅值dB）';
  const octaveTitle = isVibration ? '机械频带' : '倍频程（dB）';
  const waveformTitle = imported && !recordingReview ? 'WAV 波形' : '录音波形';
  const analysisName = recoveredReview ? '恢复早停录音框选分析' : partialReview ? '早停录音框选分析' : recordingReview ? '录音框选分析'
    : imported ? '导入音频分析' : partial ? '早停录音分析' : '录音分析';
  const priorPresentation = imported ? imported.dashboard : dashboard;
  const presentation = result?.dashboard ?? priorPresentation;
  const savedCustomLayout = presentation && (developDefault
    ? !isDefaultDevelopDashboardLayout(presentation.layout)
    : !isDefaultDashboardLayout(presentation.layout)) ? presentation.layout : null;
  const useDevelopDefault = developDefault && !savedCustomLayout;
  const configured = savedCustomLayout ?? (useDevelopDefault ? defaultDevelopDashboardLayout : null);
  const lanes = new Map(result?.channels.map(lane => [lane.source, lane]));
  // A capture's frozen presentation may be newer than its legacy analysis payload.
  // For imported reviews, the pre-analysis presentation does not know the WAV columns.
  const layoutChannels = result?.dashboard?.channels ?? (!imported ? dashboard?.channels : undefined)
    ?? result?.channels.map(lane => ({
      source_channel: lane.source, kind: lane.role === 'vibration' ? 'vibration' as const : 'acoustic' as const,
    })) ?? priorPresentation?.channels ?? [];
  const chartOnlyAcoustic = imported?.assignments.every(assignment => assignment.kind !== 'config')
    ? result?.channels.find(lane => lane.role === 'sound')?.source : undefined;
  const bindings = new Map(configured?.panels.map(panel => [panel.id, resolveDashboardChannel(panel, layoutChannels)
    ?? (panel.channel === 'primary_acoustic' ? chartOnlyAcoustic : undefined)]));
  const canShowRange = !!imported && (!!channel || ((recordingReview || !!configured) && !!imported.sampleRate && !!imported.range));
  const brushPanel = canShowRange && channel ? configured?.panels.find(panel => isTimeFrequencyPanel(panel)
    && bindings.get(panel.id) === channel.source && (channel.stft || imported?.overview?.has(channel.source)))?.id : undefined;
  const currentPanel = brushPanel ?? configured?.panels.find(panel => {
    const source = bindings.get(panel.id);
    return isTimeFrequencyPanel(panel) && source !== undefined && (!result || lanes.has(source));
  })?.id;
  const rangeControl = imported && canShowRange ? <ImportedTimeFrequency key={`${key}:${channel?.source ?? 'range'}`}
    review={imported} wavChannel={channel?.source} windowStft={channel?.stft} current={current} showPlot={!configured || !!brushPanel} /> : null;
  const recordingStft = imported ? undefined : analysis.stft;
  const stftLoading = (lane?: ChannelAnalysis) => recordingStft?.status === 'loading'
    || (lane !== undefined && recordingStft?.status === 'ready' && recordingStft.channels.get(lane.source) === 'loading');
  function timeFrequency(lane: ChannelAnalysis | undefined, meter: CurrentTrace | null, viewportKey: string) {
    if (recordingStft?.status === 'loading') return <StftLoading />;
    if (recordingStft?.status === 'error') return <StftError message={recordingStft.message} onRetry={recordingStft.onRetry} />;
    let stft = lane?.stft;
    if (lane && recordingStft?.status === 'ready') {
      const hd = recordingStft.channels.get(lane.source);
      if (hd === 'loading') return <StftLoading />;
      if (hd instanceof Error) return <StftError message={hd.message} onRetry={() => recordingStft.retryLane(lane.source)} />;
      stft = hd ?? stft;
    }
    return stft || meter
      ? <RecordingTimeFrequency stft={stft} current={meter} viewportKey={viewportKey} label={imported ? '分析区间时频图' : undefined} />
      : null;
  }
  const chartResetKey = JSON.stringify([resetKey, selectedViewport]);
  const summary = <>
      {imported?.recoveredRequestId && <p className="analysis-state" style={{ overflowWrap: 'anywhere' }}>预留请求 ID {imported.recoveredRequestId}</p>}
      {reviewAi && <p className="analysis-state" role="status" data-testid="record-review-ai-status">
        复核 AI · {aiDescription} · 请求区间 · {describeFrameRange(reviewAi.range)}
        {hasSubmillisecondBoundary(reviewAi.range, imported?.sampleRate) && ' · 旧工具链可能按整毫秒边界分析'}
      </p>}
      {result && channel ? <div className="analysis-summary">
        <div className="analysis-summary-heading"><strong data-testid={partialStatusId}>{analysisName}已完成</strong>
          {result.channels.length > 1 ? <label>显示通道<select value={channel.source} onChange={event => {
            if (key) setChoice({ key, source: Number(event.target.value) });
          }}>{result.channels.map(item => <option key={item.source} value={item.source}>{labelFor(item.source)}{item.role === 'vibration' ? '（振动）' : ''}</option>)}</select></label>
            : <span>{labelFor(channel.source)}{isVibration ? '（振动）' : ''}</span>}
        </div>
        {partial && <p>临时分析结果</p>}
        {steady && <SteadySegmentSummary steady={steady} />}
        <dl>
          {imported && <><dt>{recordingReview ? '临时复核' : '临时 WAV'}</dt><dd>{imported.fileName}</dd><dt>分析配置</dt><dd>{imported.configName}</dd></>}
          <dt>采样率</dt><dd>{result.sampleRate} Hz</dd>
          <dt>分析窗口</dt><dd>{seconds.format(result.startFrame / result.sampleRate)}–{seconds.format(result.endFrame / result.sampleRate)} s</dd>
          {partial && <><dt>分析帧区间</dt><dd>{result.startFrame}–{result.endFrame} 帧（不含结束帧）</dd></>}
          <dt>校准状态</dt><dd>{channel.calibrated ? '已应用校准' : '未校准'}</dd>
          {(steadyFailed || channel.spl !== null) && <><dt>等效声压级</dt>
            <dd>{steadyFailed ? '--' : `${channel.spl?.toFixed(1)} dB SPL`}</dd></>}
          {(steadyFailed || channel.loudness) && <>
            <dt>平均响度</dt><dd>{steadyFailed || channel.loudness?.average == null ? '--' : `${loudnessNumber.format(channel.loudness.average)} ${channel.loudness.unit}`}</dd>
          </>}
          {imported && !partial && !reviewAi && <><dt>AI 判定</dt><dd>未运行</dd></>}
          {!imported && !partial && <><dt>判定状态</dt><dd><JudgmentBadge value={judgment} pending={judgmentPending} faultLabel={faultLabel} /></dd></>}
          {!reviewAi && aiDescription && <><dt>AI 判定</dt><dd role="status" data-testid="recording-ai-status">{aiDescription}</dd></>}
          {configured && !currentPanel && current && <><dt>电流采样</dt><dd>{liveCurrentReading(current)}</dd></>}
          {result.judgment && <><dt>{imported?.aiRun ? '临时综合判定' : recordingReview || partial ? '临时限值计算' : '限值计算'}</dt>
            <dd>{(imported?.aiRun ? limitLabels : shownLimitLabels)[result.judgment.status]}</dd></>}
        </dl>
        {checks.length > 0 && <ul aria-label="限值判定明细">{checks.map((check, index) => <li key={index}>
          {check.channel === null ? '' : `${labelFor(check.channel)} · `}{metricLabels.get(check.metric) ?? check.metric} · {
            (check.metric === 'steady_segment' || /^(spl|loudness)(_average)?_segment[34]$/.test(check.metric)) && check.status !== 'unavailable'
              ? check.status === 'ng' ? '不通过' : '通过' : shownLimitLabels[check.status]}
          {check.detail ? ` · ${check.detail}` : ''}
        </li>)}</ul>}
        {!imported && !partial && !confirmedJudgment && status?.phase === 'complete' && status.judgmentSaveError &&
          <p className="statistics-error" role="status">自动判定保存待核对：{status.judgmentSaveError}</p>}
        {warnings.length > 0 && <ul>{warnings.map((warning, index) => <li key={`${index}-${warning}`}>{warning}</li>)}</ul>}
      </div> : status?.phase === 'unavailable' || status?.phase === 'failed' ? <div className="analysis-state">
        <p className="statistics-error" role="status" data-testid={partialStatusId}>
          {status.phase === 'failed' ? `${analysisName}失败` : partial ? `${analysisName}待确认` : '分析状态待确认'}：{status.detail}</p>
        {!imported && !partial && judgment && <p><JudgmentBadge value={judgment} pending={judgmentPending} /></p>}
        {status.phase === 'unavailable' && <button className="secondary compact" type="button" onClick={retry}>查看分析状态</button>}
      </div> : <div className="legacy-chart-empty" role="status" data-testid={partialStatusId}>
        {imported && recordingReview ? (imported.checking ? (recoveredReview ? '正在核对恢复早停录音的请求…'
          : partialReview ? '正在核对早停录音框选任务…' : '正在核对录音框选任务…') : `正在进行${analysisName}…`)
          : imported ? (imported.checking ? '正在核对导入任务…' : '正在分析导入音频…')
          : partial ? (status?.phase === 'running' ? '正在进行早停录音分析…' : '早停录音分析排队中…')
          : status?.phase === 'other' ? '首选配置暂无本次分析结果' : status?.phase === 'running' ? '正在分析录音…'
          : key ? '录音分析排队中…' : '暂无检测结果'}
      </div>}
      {!(result && channel) && aiDescription && <p className="analysis-state" role="status" data-testid="recording-ai-status">{aiDescription}</p>}
    </>;

  if (configured) return <ChartResetKey.Provider value={chartResetKey}>
    {developDefault && configured.version === 2 && (status || imported || current || aiDescription || recordReviewAction) && <details className="develop-analysis-details" open={!result}>
      <summary>当前分析详情</summary>{recordReviewAction}{summary}{!brushPanel && rangeControl}
    </details>}
    <DashboardGrid className={useDevelopDefault ? 'develop-default-dashboard-grid' : ''} layout={configured} renderPanel={panel => {
    if (panel.type === 'result_summary') return <AnalysisCard key={panel.id} panel={panel} title="检测结果" action={recordReviewAction}>
      {summary}
      {!brushPanel && rangeControl}
    </AnalysisCard>;
    const title = dashboardPanelTitles[panel.type];
    const source = bindings.get(panel.id);
    if (source === undefined) return <AnalysisCard key={panel.id} panel={panel} title={title}
      emptyLabel={useDevelopDefault && !result ? '暂无数据' : missingDashboardChannel} />;
    const displayed = lanes.get(source);
    const viewportKey = `${analysisViewport}:${source}`;
    const position = { panel, laneLabel: labelFor(source), emptyLabel: result && !displayed ? missingDashboardChannel : undefined };
    if (panel.type === 'spectrum' || panel.type === 'vibration_spectrum') {
      return <FrequencyChart key={panel.id} title={title} level={displayed?.fft ?? null} viewportKey={viewportKey}
        nativeSpectrum={nativeSpectrum(source, 'fft')} {...position} />;
    }
    if (panel.type === 'octave' || panel.type === 'vibration_octave') {
      return <FrequencyChart key={panel.id} title={title} level={displayed?.octave ?? null} viewportKey={viewportKey}
        nativeSpectrum={nativeSpectrum(source, 'octave')} log bars {...position} />;
    }
    let content: ReactNode = null;
    if (isTimeFrequencyPanel(panel)) {
      const meter = currentPanel === panel.id ? current : null;
      content = brushPanel === panel.id ? rangeControl : timeFrequency(displayed, meter, viewportKey);
    } else if (panel.type === 'spl') content = splPlot(displayed, viewportKey);
    else if (panel.type === 'loudness') content = loudnessPlot(displayed, viewportKey);
    else if (panel.type === 'vibration_frequency_stability') content = vibrationFrequencyPlot(displayed?.vibration, viewportKey);
    else if (panel.type === 'vibration_pulse') content = vibrationPulsePlot(displayed?.vibration, viewportKey);
    return <AnalysisCard key={panel.id} title={title} action={metricPillsAction(livePanelMetricPills(panel.type, displayed), isTimeFrequencyPanel(panel) && stftLoading(displayed))} {...position}>{content}</AnalysisCard>;
  }} />
  </ChartResetKey.Provider>;

  const stftBody = rangeControl ?? timeFrequency(channel, current, selectedViewport);
  return <ChartResetKey.Provider value={chartResetKey}><ChartGrid>
    <AnalysisCard title="检测结果" action={recordReviewAction}>{summary}</AnalysisCard>
    <AnalysisCard title={timeFrequencyTitle} action={metricPillsAction([], stftLoading(channel))}>
      {stftBody}
    </AnalysisCard>
    <FrequencyChart title={spectrumTitle} level={channel?.fft ?? null} viewportKey={selectedViewport} nativeSpectrum={nativeSpectrum(channel?.source, 'fft')} />
    <FrequencyChart title={octaveTitle} level={channel?.octave ?? null} viewportKey={selectedViewport} nativeSpectrum={nativeSpectrum(channel?.source, 'octave')} log bars />
    {channel && !isVibration ? <SoundTrend key={selectedViewport} channel={channel} />
      : <AnalysisCard title="振动频率稳定性" action={metricPillsAction(livePanelMetricPills('vibration_frequency_stability', channel ?? undefined))}>
        {vibrationFrequencyPlot(channel?.vibration, selectedViewport)}
      </AnalysisCard>}
    <AnalysisCard title={channel && !isVibration ? waveformTitle : '振动脉冲'} action={isVibration ? metricPillsAction(livePanelMetricPills('vibration_pulse', channel)) : undefined}>
      {isVibration ? vibrationPulsePlot(channel.vibration, selectedViewport)
        : channel?.waveform && <WaveformPlot label={waveformTitle} waveform={channel.waveform} viewportKey={selectedViewport} />}
    </AnalysisCard>
  </ChartGrid></ChartResetKey.Provider>;
}
