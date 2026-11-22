import { useCallback, useEffect, useId, useRef, useState, type FormEvent } from 'react';
import {
  localReportTime, readReportDetails, readReportModels, readReportStatus, reportError, reportNumber,
  type HistoricalReport, type HistoricalReportRequest, type HistoricalReportSave, type ReportDetail,
  type ReportDetailKind, type ReportLabel, type ReportMetric, type ReportStatus,
} from './historicalReportData';
import './historicalReport.css';

type Run = {
  id: string; status: ReportStatus | null; starting: boolean;
  cancellation: 'idle' | 'requested' | 'sending' | 'acknowledged' | 'checking';
  launchMessage: string; checkingAfterClose: boolean;
};
type Phase = ReportStatus['phase'] | 'starting' | 'checking' | 'unknown';
type View = { id: string; phase: Phase; status: ReportStatus | null; message: string; cancelling: boolean };

function useReportRun(request: HistoricalReportRequest) {
  const api = useRef(request);
  useEffect(() => { api.current = request; }, [request]);
  const current = useRef<Run | null>(null);
  const [view, setView] = useState<View | null>(null);

  const show = useCallback((run: Run, phase: Phase, message = '') => {
    if (current.current === run) setView({ id: run.id, phase, status: run.status, message, cancelling: run.cancellation !== 'idle' });
  }, []);

  const sendCancel = useCallback(async (run: Run) => {
    if (run.cancellation !== 'requested' || run.status?.phase !== 'running') return;
    run.cancellation = 'sending';
    try {
      const status = readReportStatus(await api.current('records.report_cancel', { request_id: run.id }), run.id);
      if (run.status.phase !== 'running') return;
      run.cancellation = status ? 'acknowledged' : 'checking';
      if (status) {
        if (status.phase !== 'running') {
          run.status = status;
          show(run, status.phase, status.message);
        }
      } else show(run, 'running', '取消回执待核对。');
    } catch (error) {
      if (run.status.phase === 'running') {
        run.cancellation = 'checking';
        show(run, 'running', `取消回执待核对。${reportError(error).message}`);
      }
    }
  }, [show]);

  const accept = useCallback((run: Run, status: ReportStatus, afterCancelError = false) => {
    const previous = run.status;
    if (previous && (previous.phase !== 'running' || (status.phase === 'running' && status.total === previous.total
      && status.processed < previous.processed))) return;
    const canRetry = afterCancelError && run.cancellation === 'checking' && status.phase === 'running';
    if (canRetry) run.cancellation = 'idle';
    run.status = status;
    show(run, status.phase, canRetry ? '统计仍在运行，可再次取消。' : status.message);
    if (run.cancellation === 'requested') void sendCancel(run);
  }, [show, sendCancel]);

  const checkAfterClose = useCallback(async (run: Run) => {
    if (run.checkingAfterClose) return;
    run.checkingAfterClose = true;
    try {
      const status = readReportStatus(await api.current('records.report_status', { request_id: run.id }), run.id);
      if (status) accept(run, status);
    } catch {
      // The closed dialog has no status to update.
    }
  }, [accept]);

  const detach = useCallback(() => {
    const run = current.current;
    current.current = null;
    if (!run || (run.status && run.status.phase !== 'running')) return;
    if (run.cancellation === 'idle') run.cancellation = 'requested';
    if (run.status) void sendCancel(run);
    else if (!run.starting) void checkAfterClose(run);
  }, [sendCancel, checkAfterClose]);
  useEffect(() => detach, [detach]);

  async function start(filters: Record<string, unknown>) {
    const previous = current.current;
    if (previous && (!previous.status || previous.status.phase === 'running')) return;
    const id = Array.from(window.crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join('');
    const run: Run = { id, status: null, starting: true, cancellation: 'idle', launchMessage: '', checkingAfterClose: false };
    current.current = run;
    show(run, 'starting');
    try {
      const status = readReportStatus(await api.current('records.report_start', { request_id: id, filters }), id);
      run.starting = false;
      if (status) { accept(run, status); return; }
      run.launchMessage = '开始统计的回执无法确认。';
    } catch (error) {
      run.starting = false;
      const issue = reportError(error);
      if (issue.unsent) {
        accept(run, { phase: 'failed', processed: 0, total: null, report: null, message: issue.message });
        return;
      }
      run.launchMessage = issue.message;
    }
    if (current.current === run) show(run, 'checking', run.launchMessage);
    else if (run.cancellation !== 'idle') void checkAfterClose(run);
  }

  const polling = view?.phase === 'running' || view?.phase === 'checking' ? view.id : null;
  useEffect(() => {
    const run = current.current;
    if (!polling || !run || run.id !== polling) return;
    let alive = true;
    let timer: number | undefined;
    let failures = 0;
    async function read(active: Run) {
      const afterCancelError = active.cancellation === 'checking';
      try {
        const status = readReportStatus(await api.current('records.report_status', { request_id: active.id }), active.id);
        if (!alive || current.current !== active) return;
        if (!status) throw new Error('返回的统计状态与当前任务不一致。');
        failures = 0;
        accept(active, status, afterCancelError);
        if (active.status?.phase === 'running') timer = window.setTimeout(() => void read(active), 400);
      } catch (error) {
        if (!alive || current.current !== active || (active.status && active.status.phase !== 'running')) return;
        const issue = reportError(error);
        if (++failures < 3) { timer = window.setTimeout(() => void read(active), 400); return; }
        if (issue.code === 'REPORT_NOT_FOUND') {
          accept(active, { phase: 'failed', processed: 0, total: null, report: null, message: active.launchMessage || issue.message });
        } else show(active, 'unknown', issue.message);
      }
    }
    void read(run);
    return () => { alive = false; window.clearTimeout(timer); };
  }, [polling, accept, show]);

  function cancel() {
    const run = current.current;
    if (!run || run.cancellation !== 'idle' || (run.status && run.status.phase !== 'running')) return;
    run.cancellation = 'requested';
    show(run, run.starting ? 'starting' : run.status ? 'running' : 'checking');
    if (run.status) void sendCancel(run);
  }

  function recheck() {
    const run = current.current;
    if (run && view?.phase === 'unknown') show(run, 'checking');
  }

  return { view, start, cancel, recheck, detach };
}

const modelPageSize = 20;

function ReportModels({ request, selected, onChange, disabled }: {
  request: HistoricalReportRequest; selected: string[]; onChange: (models: string[]) => void; disabled: boolean;
}) {
  const listId = useId();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [page, setPage] = useState(1);
  const [retry, setRetry] = useState(0);
  const [result, setResult] = useState<{ key: string; entries: string[]; total: number; error: string } | null>(null);
  const key = `${page}:${retry}:${query}`;
  const visible = open && !disabled;
  const listed = result?.key === key ? result : null;
  useEffect(() => {
    if (!visible) return;
    let active = true;
    const timer = window.setTimeout(async () => {
      try {
        const data = readReportModels(await request('records.report_models', { query, page, page_size: modelPageSize }), page, modelPageSize);
        if (!active) return;
        if (!data) throw new Error('型号列表返回无效。');
        setResult({ key, ...data, error: '' });
      } catch (error) {
        if (active) setResult({ key, entries: [], total: 0, error: reportError(error).message });
      }
    }, query ? 180 : 0);
    return () => { active = false; window.clearTimeout(timer); };
  }, [visible, request, query, page, key]);

  const pages = Math.max(1, Math.ceil((listed?.total ?? 0) / modelPageSize));
  return <div className="history-models">
    <span className="history-field-name" id={`${listId}-label`}>型号</span>
    <button type="button" className="secondary compact" aria-expanded={visible} aria-controls={listId}
      disabled={disabled} onClick={() => setOpen(value => !value)}>{selected.length ? `已选 ${selected.length} 个型号` : '全部型号'}</button>
    {visible && <div id={listId} className="history-model-pane" role="group" aria-labelledby={`${listId}-label`}>
      <label>搜索型号<input value={query} onChange={event => { setQuery(event.target.value); setPage(1); }} /></label>
      {selected.length > 0 && <div className="history-model-selection" aria-label="已选型号">
        {selected.map(model => <button type="button" className="secondary compact" key={model} aria-label={`取消选择 ${model}`}
          title={model} onClick={() => onChange(selected.filter(item => item !== model))}>{model} ×</button>)}
        <button type="button" className="secondary compact" onClick={() => onChange([])}>清除型号选择</button>
      </div>}
      {!listed ? <p role="status">正在读取型号…</p> : listed.error ? <p className="history-message" role="alert">
        {listed.error} <button type="button" className="link-button" onClick={() => setRetry(value => value + 1)}>重试型号</button></p>
        : listed.entries.length ? <div className="history-model-list">
          {listed.entries.map(model => <label className="history-check" key={model}>
            <input type="checkbox" checked={selected.includes(model)} onChange={event => onChange(event.target.checked
              ? [...selected, model] : selected.filter(item => item !== model))} />{model}</label>)}
        </div> : <p>没有符合搜索条件的型号。</p>}
      {listed && !listed.error && (page > 1 || pages > 1) && <div className="history-pager">
        <button type="button" className="secondary compact" disabled={page <= 1} onClick={() => setPage(value => value - 1)}>上一页型号</button>
        <span>第 {page} / {Math.max(page, pages)} 页</span>
        <button type="button" className="secondary compact" disabled={page >= pages} onClick={() => setPage(value => value + 1)}>下一页型号</button>
      </div>}
    </div>}
  </div>;
}

function Histogram({ metric, normal }: { metric: ReportMetric; normal: boolean }) {
  const ref = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const canvas = ref.current;
    if (!canvas || !metric.bins.length) return;
    const draw = () => {
      const { width, height } = canvas.getBoundingClientRect();
      if (width < 150 || height < 120) return;
      const ctx = canvas.getContext('2d');
      if (!ctx) return;
      const scale = Math.min(window.devicePixelRatio || 1, 2);
      const pixelWidth = Math.round(width * scale), pixelHeight = Math.round(height * scale);
      if (canvas.width !== pixelWidth) canvas.width = pixelWidth;
      if (canvas.height !== pixelHeight) canvas.height = pixelHeight;
      ctx.setTransform(scale, 0, 0, scale, 0, 0);
      ctx.clearRect(0, 0, width, height);
      paintHistogram(ctx, width, height, metric, normal);
    };
    draw();
    if (typeof ResizeObserver === 'undefined') {
      window.addEventListener('resize', draw);
      return () => window.removeEventListener('resize', draw);
    }
    const observer = new ResizeObserver(draw);
    observer.observe(canvas);
    return () => observer.disconnect();
  }, [metric, normal]);
  if (!metric.bins.length) return <p className="history-empty">当前指标暂无可用分布数据。</p>;
  return <figure className="history-histogram">
    <div className="history-histogram-area"><canvas ref={ref} role="img" aria-label={`${metric.label}直方图，样本数 ${metric.n}`} /></div>
    <figcaption><span className="history-histogram-legend">频数</span>{normal && <span className="history-normal-legend">正态曲线</span>}</figcaption>
  </figure>;
}

function paintHistogram(ctx: CanvasRenderingContext2D, width: number, height: number, metric: ReportMetric, normal: boolean) {
  const { bins, counts, normalX, normalY } = metric;
  const low = normal ? Math.min(bins[0], normalX[0]) : bins[0];
  const high = normal ? Math.max(bins.at(-1)!, normalX.at(-1)!) : bins.at(-1)!;
  const highCount = counts.reduce((peak, count) => Math.max(peak, count), 1);
  const maxY = normal ? normalY.reduce((peak, count) => Math.max(peak, count), highCount) : highCount;
  const left = 49, right = width - 18, top = 25, bottom = height - 36;
  const axisScale = Number.isFinite(high - low) ? 1 : Math.max(Math.abs(low), Math.abs(high));
  const span = high / axisScale - low / axisScale;
  const x = (value: number) => left + (value / axisScale - low / axisScale) / span * (right - left);
  const y = (value: number) => bottom - value / maxY * (bottom - top);
  ctx.font = '10px system-ui, sans-serif';
  ctx.fillStyle = '#516973';
  ctx.strokeStyle = '#e3edef';
  ctx.lineWidth = 1;
  ctx.textAlign = 'right';
  ctx.textBaseline = 'middle';
  for (let index = 0; index <= 4; index++) {
    const value = maxY * (index / 4), level = y(value);
    ctx.beginPath(); ctx.moveTo(left, level); ctx.lineTo(right, level); ctx.stroke();
    ctx.fillText(reportNumber(value), left - 6, level, left - 8);
  }
  ctx.fillStyle = '#4c78a8';
  for (const [index, count] of counts.entries()) {
    const from = x(bins[index]), to = x(bins[index + 1]);
    ctx.fillRect(from + 0.5, y(count), Math.max(1, to - from - 1), bottom - y(count));
  }
  if (normal) {
    ctx.beginPath();
    ctx.strokeStyle = '#bb4356';
    ctx.lineWidth = 2;
    for (const [index, point] of normalX.entries()) {
      if (index === 0) ctx.moveTo(x(point), y(normalY[index]));
      else ctx.lineTo(x(point), y(normalY[index]));
    }
    ctx.stroke();
  }
  if (metric.mean !== null && metric.std !== null && metric.std > 0) {
    const colors = ['#455864', '#2f855a', '#9e6419', '#6b46a1'];
    const markers = width < 300 ? [-3, 0, 3] : [-3, -2, -1, 0, 1, 2, 3];
    ctx.textAlign = 'center';
    ctx.lineWidth = 1;
    ctx.setLineDash([3, 3]);
    for (const sigma of markers) {
      const value = metric.mean + sigma * metric.std;
      if (value < low || value > high) continue;
      const center = x(value);
      ctx.fillStyle = ctx.strokeStyle = colors[Math.abs(sigma)];
      ctx.beginPath(); ctx.moveTo(center, top); ctx.lineTo(center, bottom); ctx.stroke();
      ctx.fillText(sigma === 0 ? '均值' : `${sigma > 0 ? '+' : ''}${sigma}σ`, center, top - 9);
    }
    ctx.setLineDash([]);
  }
  ctx.strokeStyle = '#9eb3b9';
  ctx.lineWidth = 1;
  ctx.beginPath(); ctx.moveTo(left, top); ctx.lineTo(left, bottom); ctx.lineTo(right, bottom); ctx.stroke();
  ctx.fillStyle = '#516973';
  ctx.textAlign = 'left';
  ctx.fillText('数量', 5, 9);
  const divisions = width < 300 ? 2 : 4;
  for (let index = 0; index <= divisions; index++) {
    const ratio = index / divisions;
    ctx.textAlign = index === 0 ? 'left' : index === divisions ? 'right' : 'center';
    ctx.fillText(reportNumber(low * (1 - ratio) + high * ratio), left + ratio * (right - left), bottom + 11, (right - left) / divisions);
  }
  ctx.textAlign = 'center';
  ctx.fillText(metric.unit ? `${metric.label} (${metric.unit})` : metric.label, (left + right) / 2, height - 8, right - left);
}

function ReportStatistics({ metrics }: { metrics: ReportMetric[] }) {
  const [selected, setSelected] = useState<string | null>(null);
  const [density, showDensity] = useState(true);
  const metric = metrics.find(item => item.key === selected) ?? metrics[0];
  if (!metric) return <p className="history-empty">没有可用的指标统计。</p>;
  const normalAvailable = metric.normalX.length > 0 && metric.bins.length > 0;
  return <div className="history-statistics">
    <section className="history-panel">
      <h3>指标统计</h3>
      <div className="history-table"><table aria-label="指标统计">
        <thead><tr>{['指标', '样本数', '均值', '标准差', '最小值', '最大值', 'P5', 'P50', 'P95'].map(label => <th key={label}>{label}</th>)}</tr></thead>
        <tbody>{metrics.map(item => <tr key={item.key} className={metric.key === item.key ? 'history-selected' : undefined}>
          <th scope="row"><button type="button" className="link-button" aria-pressed={metric.key === item.key} onClick={() => setSelected(item.key)}>
            {item.label}{item.unit && <span className="cell-note">{item.unit}</span>}</button></th>
          {[item.n, item.mean, item.std, item.min, item.max, item.p5, item.p50, item.p95].map((value, index) => <td key={index}>{reportNumber(value)}</td>)}
        </tr>)}</tbody>
      </table></div>
    </section>
    <section className="history-panel">
      <div className="history-plot-heading"><h3>指标分布</h3>
        {normalAvailable && <label className="history-check"><input type="checkbox" checked={density} onChange={event => showDensity(event.target.checked)} />显示正态曲线</label>}</div>
      <Histogram metric={metric} normal={normalAvailable && density} />
    </section>
  </div>;
}

const detailPageSize = 20;
const stateLabels: Record<string, string> = { skipped: '跳过', failed: '失败', ok: '有效' };

function ReportDetails({ request, requestId, report }: { request: HistoricalReportRequest; requestId: string; report: HistoricalReport }) {
  const [kind, setKind] = useState<ReportDetailKind>('failure');
  const [page, setPage] = useState(1);
  const [retry, setRetry] = useState(0);
  const [result, setResult] = useState<{ key: string; entries: ReportDetail[]; error: string } | null>(null);
  const total = kind === 'failure' ? report.failures : report.outliers;
  const key = `${requestId}:${kind}:${page}:${retry}`;
  const listed = result?.key === key ? result : null;
  useEffect(() => {
    if (total === 0) return;
    let active = true;
    void request('records.report_rows', { request_id: requestId, kind, page, page_size: detailPageSize }).then(raw => {
      if (!active) return;
      const data = readReportDetails(raw, page, detailPageSize, total);
      if (!data) throw new Error('明细返回与当前报告不一致。');
      setResult({ key, entries: data.entries, error: '' });
    }).catch(error => {
      if (active) setResult({ key, entries: [], error: reportError(error).message });
    });
    return () => { active = false; };
  }, [request, requestId, kind, page, total, key]);

  const outliers = kind === 'outlier';
  const pages = Math.max(1, Math.ceil(total / detailPageSize));
  return <section className="history-panel history-details">
    <div className="history-detail-heading">
      <div className="history-detail-switch" role="group" aria-label="统计明细类别">
        <button type="button" className="secondary compact" aria-pressed={!outliers} onClick={() => { setKind('failure'); setPage(1); }}>失败和跳过</button>
        <button type="button" className="secondary compact" aria-pressed={outliers} onClick={() => { setKind('outlier'); setPage(1); }}>离群记录</button>
      </div>
      <span>共 {reportNumber(total)} 条</span>
    </div>
    {total === 0 ? <p className="history-empty">{outliers ? '没有离群记录。' : '没有失败或跳过记录。'}</p>
      : !listed ? <p role="status" className="history-empty">正在读取明细…</p>
        : listed.error ? <p className="history-message" role="alert">{listed.error} <button type="button" className="link-button" onClick={() => setRetry(value => value + 1)}>重试明细</button></p>
          : <div className="history-table"><table aria-label={outliers ? '离群记录明细' : '失败和跳过明细'}>
            <thead><tr>{(outliers ? ['记录 ID', '时间', '型号', '通道', '指标', '数值', '单位']
              : ['记录 ID', '时间', '型号', 'SN 码', '指标', '状态', '原因', '标签', '分析配置']).map(label => <th key={label}>{label}</th>)}</tr></thead>
            <tbody>{listed.entries.map((row, index) => <tr key={`${row.id}:${index}`}>
              <td>{row.id}</td><td>{row.date || '—'}</td><td>{row.model || '—'}</td><td>{(outliers ? row.channel : row.barcode) || '—'}</td>
              <td>{row.metric || '—'}{!outliers && row.channel && row.channel !== '记录' && <span className="cell-note">{row.channel}</span>}</td>
              {outliers ? <><td>{reportNumber(row.value)}</td><td>{row.unit || '—'}</td></>
                : <><td>{stateLabels[row.status] ?? row.status}</td><td>{row.reason || '—'}</td>
                  <td>{row.label || '—'}{row.labelSource && <span className="cell-note">{row.labelSource === 'auto' ? '自动' : row.labelSource === 'manual' ? '人工' : row.labelSource}</span>}</td>
                  <td>{row.config || '—'}</td></>}
            </tr>)}</tbody>
          </table></div>}
    {pages > 1 && <div className="history-pager">
      <button type="button" className="secondary compact" disabled={page <= 1} onClick={() => setPage(value => value - 1)}>上一页明细</button>
      <span>第 {page} / {pages} 页</span>
      <button type="button" className="secondary compact" disabled={page >= pages} onClick={() => setPage(value => value + 1)}>下一页明细</button>
    </div>}
  </section>;
}

const phaseLabels: Record<Phase, string> = {
  starting: '正在启动统计…', checking: '正在核对统计任务…', running: '正在统计…', complete: '统计已完成',
  failed: '统计失败', cancelled: '已取消统计', unknown: '统计状态待核对',
};
const labelFilters = [['OK', 'OK'], ['NG', 'NG'], ['not_labeled', '未标注']] as const;

export function HistoricalReportDialog({ onClose, barcodeRegexAvailable, request, save }: {
  onClose: () => void; barcodeRegexAvailable: boolean; request: HistoricalReportRequest; save: HistoricalReportSave;
}) {
  const titleId = useId();
  const closeButton = useRef<HTMLButtonElement>(null);
  useEffect(() => { closeButton.current?.focus(); }, []);

  const run = useReportRun(request);
  const view = run.view;
  const busy = view !== null && ['starting', 'checking', 'running', 'unknown'].includes(view.phase);
  const result = view?.phase === 'complete' ? view.status?.report : null;
  const [models, setModels] = useState<string[]>([]);
  const [useTime, setUseTime] = useState(false);
  const [start, setStart] = useState('');
  const [end, setEnd] = useState('');
  const [barcode, setBarcode] = useState('');
  const [regex, setRegex] = useState(false);
  const [labels, setLabels] = useState<ReportLabel[]>(['OK', 'NG']);
  const [filterError, setFilterError] = useState('');
  useEffect(() => { if (!barcodeRegexAvailable) setRegex(false); }, [barcodeRegexAvailable]);

  const saveInFlight = useRef<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [saveNotice, setSaveNotice] = useState<{ issue: boolean; text: string } | null>(null);
  useEffect(() => () => { saveInFlight.current = null; }, []);

  function submit(event: FormEvent) {
    event.preventDefault();
    if (busy || saveInFlight.current) return;
    const startTime = useTime ? localReportTime(start) : '';
    const endTime = useTime ? localReportTime(end) : '';
    if (useTime && !startTime && !endTime) { setFilterError('请输入开始时间或结束时间。'); return; }
    if (startTime && endTime && startTime > endTime) { setFilterError('开始时间不能晚于结束时间。'); return; }
    setFilterError('');
    setSaveNotice(null);
    void run.start({ product_models: models, ...(startTime && { start_time: startTime }), ...(endTime && { end_time: endTime }),
      ...(barcode.trim() && { barcode: barcode.trim() }), barcode_regex: barcodeRegexAvailable && regex, labels });
  }

  async function saveResult() {
    if (!view || !result || saving || saveInFlight.current) return;
    const id = view.id;
    saveInFlight.current = id;
    setSaving(true);
    setSaveNotice(null);
    try {
      const outcome = await save(id);
      if (saveInFlight.current !== id) return;
      if (typeof outcome?.cancelled !== 'boolean') throw new Error('保存回执无法确认。');
      if (!outcome.cancelled) setSaveNotice({ issue: false, text: '已保存 HTML 报告和 CSV 明细。' });
    } catch (error) {
      if (saveInFlight.current === id) setSaveNotice({ issue: true, text: reportError(error).message });
    } finally {
      if (saveInFlight.current === id) { saveInFlight.current = null; setSaving(false); }
    }
  }

  function close() {
    saveInFlight.current = null;
    run.detach();
    onClose();
  }

  const progress = view?.status;
  const backendProgress = view?.phase === 'running' && progress?.message ? progress.message : '';
  const stageLabel = view ? view.cancelling && busy ? '正在取消统计…' : backendProgress || phaseLabels[view.phase] : '';
  const detail = view?.message !== backendProgress ? view?.message : '';
  return <div className="modal-backdrop">
    <section className="user-modal historical-report-modal" role="dialog" aria-modal="true" aria-labelledby={titleId}
      onKeyDown={event => { if (event.key === 'Escape') { event.stopPropagation(); close(); } }}>
      <header className="modal-heading"><h2 id={titleId}>统计报告</h2>
        <button ref={closeButton} type="button" aria-label="关闭统计报告" onClick={close}>×</button></header>
      <div className="history-content">
        <form onSubmit={submit}>
          <fieldset className="history-filters" disabled={busy || saving} aria-label="统计筛选条件">
            <ReportModels request={request} selected={models} onChange={setModels} disabled={busy || saving} />
            <div className="history-time">
              <label className="history-check"><input type="checkbox" checked={useTime} onChange={event => setUseTime(event.target.checked)} />按时间筛选</label>
              <div>
                <label>开始时间<input type="datetime-local" step="1" disabled={!useTime} value={start} onChange={event => setStart(event.target.value)} /></label>
                <label>结束时间<input type="datetime-local" step="1" disabled={!useTime} value={end} onChange={event => setEnd(event.target.value)} /></label>
              </div>
            </div>
            <div className="history-barcode">
              <label>SN 码<input value={barcode} onChange={event => setBarcode(event.target.value)} /></label>
              {barcodeRegexAvailable && <label className="history-check"><input type="checkbox" checked={regex}
                onChange={event => setRegex(event.target.checked)} />正则</label>}
            </div>
            <div className="history-labels" role="group" aria-label="标签">
              <span className="history-field-name">标签</span>
              {labelFilters.map(([id, name]) => <label className="history-check" key={id}><input type="checkbox" checked={labels.includes(id)}
                onChange={event => setLabels(value => event.target.checked ? [...value, id] : value.filter(item => item !== id))} />{name}</label>)}
            </div>
          </fieldset>
          {filterError && <p className="history-message" role="alert">{filterError}</p>}
          <div className="history-toolbar">
            <div className="history-progress">
              {stageLabel && <p role="status" aria-label="统计进度">{stageLabel}{busy && progress &&
                ` 已处理 ${reportNumber(progress.processed)}${progress.total !== null ? ` / ${reportNumber(progress.total)}` : ' 条'}`}</p>}
              {busy && progress?.total !== null && progress?.total !== undefined && progress.total > 0 &&
                <progress aria-label="已处理记录" value={progress.processed} max={progress.total} />}
            </div>
            <div className="history-actions">
              {view?.phase === 'unknown' && <button type="button" className="secondary compact" onClick={run.recheck}>核对统计状态</button>}
              <button type="button" className="secondary compact" disabled={!busy || view?.cancelling} onClick={run.cancel}>取消统计</button>
              <button type="button" className="secondary compact" disabled={!result || saving} onClick={() => void saveResult()}>{saving ? '正在保存…' : '保存报告'}</button>
              <button type="submit" className="primary compact" disabled={busy || saving}>开始统计</button>
            </div>
          </div>
          {detail && <p className="history-message" role={view?.phase === 'failed' || view?.phase === 'unknown' ? 'alert' : 'status'}>{detail}</p>}
          {saveNotice && <p className={saveNotice.issue ? 'history-message' : 'history-saved'} role={saveNotice.issue ? 'alert' : 'status'}>{saveNotice.text}</p>}
        </form>
        {result && view && <>
          <dl className="history-summary" aria-label="统计概览">
            <div><dt>匹配记录</dt><dd>{reportNumber(result.total)}</dd></div>
            <div><dt>有效记录</dt><dd>{reportNumber(result.valid)}</dd></div>
            <div><dt>跳过记录</dt><dd>{reportNumber(result.skipped)}</dd></div>
            <div><dt>失败记录</dt><dd>{reportNumber(result.failed)}</dd></div>
            {result.legacyCalibrationRecords !== null && <div>
              <dt title="旧档案使用当前已管理声卡的校准。原生录音使用录音时保存的校准。">使用当前声卡校准的旧档案</dt>
              <dd>{reportNumber(result.legacyCalibrationRecords)}</dd></div>}
            <div><dt>标签</dt><dd>OK {reportNumber(result.labels.ok)} / NG {reportNumber(result.labels.ng)} / 未标注 {reportNumber(result.labels.unlabeled)}</dd></div>
            {result.generatedAt && <div><dt>生成时间</dt><dd><time>{result.generatedAt}</time></dd></div>}
          </dl>
          <ReportStatistics key={`${view.id}:stats`} metrics={result.metrics} />
          <ReportDetails key={`${view.id}:details`} request={request} requestId={view.id} report={result} />
        </>}
      </div>
    </section>
  </div>;
}
