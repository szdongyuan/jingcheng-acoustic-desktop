import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { errorMessage } from './backend';
import {
  count, errorRow, filterAndSortSamples, formatThreshold, isId, predictSample, record, sampleOutcome,
  type AnalysisWindow, type DatasetPlaybackStatus, type EvalSampleResult, type Outcome, type PlaybackTiming, type StftPayload,
} from './aiDatasetEvalData';
import type { DatasetEvalTransport } from './AiDatasetEvalTab';

type Selection = { sample_id: number; channel_index: number };
type StftRequest = Selection & { retryId?: string };
type GridResult = { data: StftPayload } | { error: string; retryId?: string };
type Palette = 'viridis' | 'inferno';
const maxCachedGrids = 32;
const queuePageSize = 40;
const selectionKey = ({ sample_id, channel_index }: Selection) => `${sample_id}:${channel_index}`;
const verdict: Record<Outcome, [string, string]> = {
  NG_to_OK: ['漏检 NG→OK', 'ng'], OK_to_NG: ['误杀 OK→NG', 'warning'], FAILED: ['失败', 'ng'], PENDING: ['待运行', 'neutral'],
  TP_OK: ['一致', 'ok'], TN_NG: ['一致', 'ok'], NOTLABEL_as_OK: ['未标注', 'neutral'], NOTLABEL_as_NG: ['未标注 · 待复核', 'info'],
};
const labelTone = (label: string) => label === 'OK' ? 'ok' : label === 'NG' || label === 'FAILED' ? 'ng' : 'neutral';
const scoreText = ({ score }: EvalSampleResult) => score === null ? '—' : formatThreshold(score);
const finite = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value);
const invalidStft = () => new Error('STFT 后端回执无效。');

function readStft(value: unknown): StftPayload {
  const v = record(value);
  const axis = (items: unknown, limit: number, end: number): items is number[] => Array.isArray(items) && items.length > 0
    && items.length <= limit && items.every((n, i) => finite(n) && n >= 0 && n <= end && (i === 0 || n > items[i - 1]));
  if (!v || !count(v.sample_rate_hz) || v.sample_rate_hz === 0 || !finite(v.duration_sec) || v.duration_sec <= 0) throw invalidStft();
  const { sample_rate_hz, duration_sec, times, frequencies, levels_db } = v;
  if (!axis(times, 180, duration_sec) || !axis(frequencies, 96, sample_rate_hz / 2) || !Array.isArray(levels_db)
    || levels_db.length !== frequencies.length || !levels_db.every(row => Array.isArray(row) && row.length === times.length
      && row.every(level => finite(level) && Number.isFinite(Math.fround(level))))) throw invalidStft();
  return { sample_rate_hz, duration_sec, times, frequencies, levels_db };
}

function SampleBadges({ row, threshold }: { row: EvalSampleResult; threshold: number }) {
  const prediction = predictSample(row.status, row.score, row.raw_passed, threshold);
  const [text, tone] = verdict[sampleOutcome(row, threshold)];
  return <>
    <span className={`ai-eval-badge ai-eval-${labelTone(row.true_label)}`}>真实 {row.true_label}</span>
    <span className={`ai-eval-badge ai-eval-${labelTone(prediction)}`}>AI 判为 {prediction}</span>
    <span className={`ai-eval-badge ai-eval-${tone}`}>{text}</span>
  </>;
}

const StftQueue = memo(function StftQueue({ queue, index, threshold, showAll, setShowAll, pick }: {
  queue: EvalSampleResult[]; index: number; threshold: number; showAll: boolean; setShowAll: (value: boolean) => void; pick: (id: number) => void;
}) {
  const list = useRef<HTMLDivElement>(null);
  const current = useRef<HTMLButtonElement>(null);
  const page = Math.floor(index / queuePageSize);
  const offset = page * queuePageSize;
  const pageCount = Math.ceil(queue.length / queuePageSize);

  useLayoutEffect(() => {
    if (!list.current || !current.current) return;
    const viewport = list.current.getBoundingClientRect(), row = current.current.getBoundingClientRect();
    // Scroll only the sidebar, not the workspace, when the selection moves outside its viewport.
    if (row.top < viewport.top) list.current.scrollTop += row.top - viewport.top;
    else if (row.bottom > viewport.bottom) list.current.scrollTop += row.bottom - viewport.bottom;
  }, [queue, index]);

  return <aside className="ai-eval-box ai-eval-stft-sidebar">
    <h3>待排查样本队列 ({queue.length})</h3>
    <select aria-label="样本队列筛选" value={showAll ? 'all' : 'misclassified'} onChange={e => setShowAll(e.target.value === 'all')}>
      <option value="misclassified">只看错判</option><option value="all">全部样本</option>
    </select>
    <div className="ai-eval-stft-nav">
      <button type="button" className="secondary compact" disabled={index === 0} onClick={() => pick(queue[index - 1].sample_id)}>← 上一条</button>
      <button type="button" className="secondary compact" disabled={index + 1 >= queue.length} onClick={() => pick(queue[index + 1].sample_id)}>下一条 →</button>
    </div>
    <div className="ai-eval-stft-queue" ref={list}>{queue.slice(offset, offset + queuePageSize).map((row, i) => {
      const selected = i + offset === index;
      return <button key={row.sample_id} type="button" aria-current={selected || undefined} ref={selected ? current : undefined}
        onClick={() => pick(row.sample_id)}><strong>{row.name}</strong><span className="ai-eval-inline"><SampleBadges row={row} threshold={threshold} />
          <span>{scoreText(row)}</span></span></button>;
    })}</div>
    {pageCount > 1 && <div className="ai-eval-pager" role="group" aria-label="样本队列分页">
      <button type="button" className="secondary compact" disabled={page === 0} onClick={() => pick(queue[offset - queuePageSize].sample_id)}>‹ 上页</button>
      <span>第 {page + 1} / {pageCount} 页</span>
      <button type="button" className="secondary compact" disabled={page + 1 >= pageCount} onClick={() => pick(queue[offset + queuePageSize].sample_id)}>下页 ›</button>
    </div>}
  </aside>;
});

export function AiDatasetStftView({ active, canEval, jobId, results, trialThreshold, sampleId, selectSample, showAll, setShowAll,
  playback, playbackActive, playDisabled, stopDisabled, play, stop, openExport, transport: { rpc, poll } }: {
  active: boolean; canEval: boolean; jobId: string; results: EvalSampleResult[]; trialThreshold: number;
  sampleId: number | null; selectSample: (id: number) => void; showAll: boolean; setShowAll: (value: boolean) => void;
  playback: DatasetPlaybackStatus | null; playbackActive: boolean; playDisabled: boolean; stopDisabled: boolean;
  play: (row: EvalSampleResult, channelIndex: number) => void; stop: () => void; openExport: () => void; transport: DatasetEvalTransport;
}) {
  const [channel, setChannel] = useState<Selection | null>(null);
  const [palette, setPalette] = useState<Palette>('viridis');
  const [cache, setCache] = useState(() => new Map<string, GridResult>());
  const [request, setRequest] = useState<StftRequest | null>(null);
  const queue = useMemo(() => filterAndSortSamples(results, trialThreshold, showAll ? 'all' : 'misclassified', 'severity'), [results, trialThreshold, showAll]);
  const index = useMemo(() => Math.max(0, queue.findIndex(row => row.sample_id === sampleId)), [queue, sampleId]);
  const sample = queue[index];
  const selectedId = sample?.sample_id;
  const channelIndex = channel && channel.sample_id === selectedId ? channel.channel_index : sample?.channel_mapping.mapped_channels[0]?.source_channel_index ?? 0;
  const key = selectedId === undefined ? null : selectionKey({ sample_id: selectedId, channel_index: channelIndex });
  const loaded = key === null ? undefined : cache.get(key);
  const playingHere = playbackActive && playback?.job_id === jobId && playback.sample_id === selectedId && playback.channel_index === channelIndex;

  useEffect(() => {
    if (active && canEval && selectedId !== undefined && !loaded && !request) setRequest({ sample_id: selectedId, channel_index: channelIndex });
  }, [active, canEval, selectedId, channelIndex, loaded, request]);

  useEffect(() => {
    if (!canEval) { setRequest(null); return; }
    if (!request) return;
    const { retryId, ...selection } = request;
    const key = selectionKey(selection);
    let stftId = retryId;
    function finish(result: GridResult) {
      // The worker is single-slot. Finish reading the original selection before starting the latest one.
      setCache(prev => {
        const next = new Map(prev);
        next.delete(key);
        next.set(key, result);
        if (next.size > maxCachedGrids) next.delete(next.keys().next().value!);
        return next;
      });
      setRequest(null);
    }
    return poll(async current => {
      try {
        if (!stftId) {
          const ack = record(await rpc('ai.dataset_eval_stft_start', { job_id: jobId, ...selection }));
          if (!current()) return false;
          if (!isId(ack?.stft_id) || ack.phase !== 'running') throw invalidStft();
          stftId = ack.stft_id;
        }
        const status = record(await rpc('ai.dataset_eval_stft_status', { stft_id: stftId }));
        if (!current()) return false;
        if (!status || status.stft_id !== stftId || status.job_id !== jobId || status.sample_id !== request.sample_id
          || status.channel_index !== request.channel_index) throw invalidStft();
        if (status.fatal_error === null && status.phase === 'running') return true;
        if (status.fatal_error === null && status.phase === 'completed') finish({ data: readStft(status.stft) });
        else if ((status.phase === 'failed' || status.phase === 'cancelled') && errorRow(status.fatal_error)) finish({ error: status.fatal_error.message });
        else throw invalidStft();
      } catch (error) {
        if (current()) {
          const code = record(error)?.code;
          finish({ error: errorMessage(error), retryId: isId(code) && code !== 'DATASET_EVAL_NOT_FOUND' ? stftId : undefined });
        }
      }
      return false;
    });
  }, [canEval, jobId, request, rpc, poll]);

  const pick = useCallback((id: number) => { selectSample(id); setChannel(null); }, [selectSample]);
  if (!active) return null;
  const window = sample?.window;
  const paths = sample && `来源：${sample.source_files.join(' · ')}${sample.source_files_truncated ? `（仅显示 ${sample.source_files.length} / ${sample.source_file_count} 条）` : ''}`;
  return <section id="evalStft" className="ai-eval-stft-layout" aria-label="STFT 时频排查" data-sample-id={selectedId}>
    <StftQueue queue={queue} index={index} threshold={trialThreshold} showAll={showAll} setShowAll={setShowAll} pick={pick} />
    <div className="ai-eval-box ai-eval-stft-main">
      {sample ? <>
        <header className="ai-eval-stack">
          <div className="ai-eval-line ai-eval-stft-head-row"><div className="ai-eval-inline"><h3 title={sample.name}>{sample.name}</h3><SampleBadges row={sample} threshold={trialThreshold} /></div>
            <strong className="ai-eval-stft-score">分数：{scoreText(sample)} / 阈值 {formatThreshold(trialThreshold)}</strong></div>
          <div className="ai-eval-stft-paths" title={paths}>{paths}</div>
          <div>分析窗：{window ? `${window.window_start_sec.toFixed(3)} s – ${window.window_end_sec.toFixed(3)} s（${(window.effective_window_duration_ms / 1000).toFixed(3)} s）` : '—'} · 采样率 {sample.sample_rate_hz.toLocaleString('en-US')} Hz</div>
        </header>
        <div className="ai-eval-line ai-eval-stft-controls">
          <div className="ai-eval-inline">
            <label className="ai-eval-inline">显示与试听通道<select aria-label="显示与试听通道" value={channelIndex}
              onChange={e => setChannel({ sample_id: sample.sample_id, channel_index: Number(e.target.value) })}>
              {sample.channels.map(({ number }, i) => <option key={i} value={i}>CH{number}（{sample.channel_mapping.mapped_channels.some(ch => ch.source_channel_index === i) ? '已送入 AI' : '未送入 AI'}）</option>)}
            </select></label>
            <label className="ai-eval-inline">色阶<select aria-label="色阶" value={palette} onChange={e => setPalette(e.target.value === 'inferno' ? 'inferno' : 'viridis')}>
              <option value="viridis">viridis · 紫-绿-黄</option><option value="inferno">inferno · 黑-红-金</option>
            </select></label>
          </div>
          <div className="ai-eval-inline">
            <button type="button" className="primary compact ai-eval-stft-play-btn" disabled={!canEval || (playingHere ? stopDisabled : playDisabled)}
              onClick={() => playingHere ? stop() : play(sample, channelIndex)}>{playingHere ? '■ 停止试听' : '▶ 试听当前通道'}</button>
            <button type="button" className="secondary compact" disabled={!canEval} onClick={openExport}>将该批错判导出音频 →</button>
          </div>
        </div>
        <div className="ai-eval-stft-stage">
          {loaded && 'data' in loaded ? <Spectrogram key={key} grid={loaded.data} palette={palette} window={window ?? null}
            playhead={playingHere && playback?.phase === 'playing' ? playbackSeconds(playback.timing) : null} /> : loaded ? <div className="ai-eval-banner ai-eval-error" role="alert">
              <span>STFT 加载失败：{loaded.error}</span><button type="button" className="secondary compact" disabled={!canEval || !!request} onClick={() => {
                setCache(prev => { const next = new Map(prev); next.delete(key!); return next; });
                setRequest({ sample_id: sample.sample_id, channel_index: channelIndex, retryId: loaded.retryId });
              }}>重试加载</button>
            </div> : <div className="ai-eval-banner ai-eval-info" role="status">{canEval ? '正在加载 STFT…' : '只读模式下无法加载新的时频图。'}</div>}
        </div>
      </> : <div role="status">当前队列没有错判样本，可切换到全部样本检查。</div>}
    </div>
  </section>;
}

function playbackSeconds(timing: PlaybackTiming | null) {
  if (!timing) return null;
  // These counters are decimal u64 strings; compare exactly before using them on a pixel axis.
  const source = BigInt(timing.source_frames), device = BigInt(timing.device_frames), copied = BigInt(timing.copied_device_frames);
  const maxU64 = (1n << 64n) - 1n;
  return source > 0n && source <= maxU64 && device > 0n && device <= maxU64 && copied <= device
    ? Number(copied) / timing.device_sample_rate : null;
}

const width = 760, height = 300;
// A small set of RGB anchors interpolates each perceptually ordered palette.
const palettes = {
  viridis: [[68, 1, 84], [59, 82, 139], [33, 145, 140], [94, 201, 98], [253, 231, 37]],
  inferno: [[0, 0, 4], [87, 16, 110], [188, 55, 84], [249, 142, 9], [252, 255, 164]],
};
const edges = (centers: number[], end: number) => [0, ...centers.slice(1).map((n, i) => centers[i] + (n - centers[i]) / 2), end];

const Spectrogram = memo(function Spectrogram({ grid, palette, window, playhead }: {
  grid: StftPayload; palette: Palette; window: AnalysisWindow | null; playhead: number | null;
}) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const [hover, setHover] = useState<{ t: number; f: number } | null>(null);
  const { times, frequencies, levels_db, duration_sec } = grid;
  const nyquist = grid.sample_rate_hz / 2;
  // Round shared boundaries to physical pixels so drawn cells and hover regions agree without seams.
  const x = useMemo(() => edges(times, duration_sec).map(t => Math.round(width * (t / duration_sec))), [times, duration_sec]);
  const y = useMemo(() => edges(frequencies, nyquist).map(f => Math.round(height * (1 - f / nyquist))), [frequencies, nyquist]);
  const [minDb, maxDb] = useMemo(() => {
    const levels = levels_db.flat();
    return [Math.min(...levels), Math.max(...levels)];
  }, [levels_db]);
  useEffect(() => {
    const ctx = canvas.current?.getContext('2d');
    if (!ctx) return;
    const anchors = palettes[palette];
    const span = maxDb - minDb;
    levels_db.forEach((row, f) => row.forEach((level, t) => {
      const position = span ? (level - minDb) / span * (anchors.length - 1) : 0;
      const i = Math.min(anchors.length - 2, Math.floor(position));
      ctx.fillStyle = `rgb(${anchors[i].map((value, c) => Math.round(value + (position - i) * (anchors[i + 1][c] - value))).join(',')})`;
      ctx.fillRect(x[t], y[f + 1], x[t + 1] - x[t], y[f] - y[f + 1]);
    }));
    if (window) {
      ctx.strokeStyle = '#fff'; ctx.lineWidth = 2; ctx.setLineDash([5, 4]);
      ctx.beginPath();
      for (const sec of [window.window_start_sec, window.window_end_sec]) {
        if (sec > duration_sec) continue;
        const boundary = Math.max(1, Math.min(width - 1, width * (sec / duration_sec)));
        ctx.moveTo(boundary, 0); ctx.lineTo(boundary, height);
      }
      ctx.stroke(); ctx.setLineDash([]);
    }
  }, [levels_db, x, y, window, duration_sec, minDb, maxDb, palette]);
  const surface = useMemo(() => <canvas ref={canvas} width={width} height={height} role="img" aria-label="STFT 时频图" onMouseMove={e => {
    const bounds = e.currentTarget.getBoundingClientRect();
    const px = width * (e.clientX - bounds.left) / bounds.width, py = height * (e.clientY - bounds.top) / bounds.height;
    const t = x.findIndex(edge => edge > px) - 1, f = y.findIndex(edge => edge < py) - 1;
    setHover(t >= 0 && f >= 0 ? { t, f } : null);
  }} onMouseLeave={() => setHover(null)} />, [x, y]);
  return <div className="ai-eval-stft-chart">
    <div className="ai-eval-stft-plot">
      {surface}
      {playhead !== null && <span className="ai-eval-stft-playhead" role="img" aria-label={`播放位置 ${Number(playhead.toFixed(3))} s`}
        style={{ left: `min(${100 * Math.min(playhead / duration_sec, 1)}%, calc(100% - 2px))` }} />}
    </div>
    <div className="ai-eval-line ai-eval-stft-axis"><span>0 s</span><span>{duration_sec.toFixed(3)} s</span></div>
    <div className="ai-eval-line ai-eval-stft-readout">
      <span>{hover ? `${times[hover.t]} s · ${frequencies[hover.f]} Hz · ${levels_db[hover.f][hover.t]} dB` : '悬停查看时间、频率和幅值 · 白色虚线为分析窗'}</span>
      <span>频率 0 – {nyquist} Hz · 色阶 {minDb} – {maxDb} dB</span>
    </div>
  </div>;
});
