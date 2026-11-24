import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { AnalysisLines } from './AnalysisCharts';
import { dictionary } from './analysisData';
import { invokeGolden } from './backend';
import {
  defaultGoldenPolicy, frameCount, frameTime, goldenPreviewPoints, readGoldenChannel,
  readGoldenSource, readGoldenStatus, readGoldenWaveform, sameGoldenPolicy,
  type GoldenMode, type GoldenPolicy, type GoldenSource, type GoldenStatus, type GoldenWaveform,
} from './goldenSampleData';

type Operation = 'read' | 'choose' | 'save';
type BindingAction = 'keep' | 'clear' | 'replace';
type CachedWaveform = { key: string; view: GoldenWaveform };

function releaseSource(source: GoldenSource | null) {
  if (source) void invokeGolden('config.golden_release_source', { source_token: source.token });
}

export function GoldenSampleDialog({ configId, canEdit, initialChannel, onClose, onSaved }: {
  configId: string; canEdit: boolean; initialChannel?: number; onClose: (checkResult: boolean) => void; onSaved: () => void;
}) {
  const [status, setStatus] = useState<GoldenStatus | null>(null);
  const [channelIndex, setChannelIndex] = useState<number | null>(null);
  const [policy, setPolicy] = useState(defaultGoldenPolicy);
  const [action, setAction] = useState<BindingAction>('keep');
  const [source, setSource] = useState<GoldenSource | null>(null);
  const [sourceChannel, setSourceChannel] = useState(0);
  const [startText, setStartText] = useState('0');
  const [label, setLabel] = useState('');
  const [busy, setBusy] = useState<Operation | null>(null);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [needsRead, setNeedsRead] = useState<'stale' | 'uncertain' | null>(null);
  const [overview, setOverview] = useState<CachedWaveform | null>(null);
  const [crop, setCrop] = useState<CachedWaveform | null>(null);
  const [previewError, setPreviewError] = useState('');
  const sourceOwner = useRef<GoldenSource | null>(null);
  const overviewCache = useRef<CachedWaveform | null>(null);
  const previewInFlight = useRef<Promise<void> | null>(null);
  const lifecycle = useRef(0);
  const operation = useRef<Operation | null>(null);

  const setSourceOwner = useCallback((next: GoldenSource | null) => {
    const previous = sourceOwner.current;
    sourceOwner.current = next;
    if (previous?.token !== next?.token) releaseSource(previous);
    overviewCache.current = null;
    setOverview(null);
    setCrop(null);
    setPreviewError('');
    setSource(next);
    setSourceChannel(0);
    setStartText('0');
    setLabel(next?.fileName ?? '');
  }, []);

  const run = useCallback(async (kind: Operation, perform: (current: () => boolean) => Promise<void>) => {
    if (operation.current !== null) return;
    const generation = lifecycle.current;
    const current = () => lifecycle.current === generation;
    operation.current = kind;
    setBusy(kind);
    setError('');
    setNotice('');
    try {
      // A WAV read may already be in progress when the user presses Save.
      await previewInFlight.current;
      if (current()) await perform(current);
    } finally {
      if (current()) {
        operation.current = null;
        setBusy(null);
      }
    }
  }, []);

  const read = useCallback((preferred: number | null, reconcile: boolean) => run('read', async current => {
    const reply = await invokeGolden('config.golden_status', { config_id: configId });
    if (!current()) return;
    if (!reply.ok) { setError(reply.error.message); return; }
    const next = readGoldenStatus(reply.value, configId);
    if (!next) { setError('后端未返回此配置的黄金样本状态。'); return; }
    const selected = next.channels.find(channel => channel.index === preferred) ?? next.channels[0];
    setStatus(next);
    setChannelIndex(selected?.index ?? null);
    setPolicy(selected?.policy ?? defaultGoldenPolicy);
    setAction('keep');
    setSourceOwner(null);
    setNeedsRead(null);
    if (reconcile) setNotice('已重新读取当前绑定，请核对保存结果。');
  }), [configId, run, setSourceOwner]);

  useEffect(() => {
    lifecycle.current += 1;
    void read(initialChannel ?? null, false);
    return () => {
      lifecycle.current += 1;
      operation.current = null;
      releaseSource(sourceOwner.current);
      sourceOwner.current = null;
    };
  }, [initialChannel, read]);

  const channel = status?.channels.find(item => item.index === channelIndex);
  const required = status?.analysisFrames ?? null;
  const sampleRate = status?.sampleRate ?? null;
  const start = frameCount(startText);
  const sourceError = !source ? '' : sampleRate === null || required === null ? '请先保存有效的输入采样率和分析时长。'
    : source.sampleRate !== sampleRate ? 'WAV 采样率须与配置一致。'
    : source.frames < required ? 'WAV 长度不足以覆盖分析窗口。' : '';
  const maxStart = source && required !== null && source.frames >= required ? source.frames - required : null;
  const end = source && !sourceError && required !== null && maxStart !== null && start !== null && start <= maxStart ? start + required : null;
  const overviewKey = source ? `${source.token}:${sourceChannel}` : '';
  const cropKey = end !== null ? `${overviewKey}:${start}:${end}` : '';

  useEffect(() => {
    if (!canEdit || busy || needsRead || !source) return;
    let active = true;
    async function refresh(wav: GoldenSource) {
      await previewInFlight.current;
      if (!active || operation.current !== null) return;
      async function load() {
        const query = (first: bigint, last: bigint) => invokeGolden('config.golden_source_preview', {
          source_token: wav.token, source_channel: sourceChannel, start_frame: first.toString(), end_frame: last.toString(), points: goldenPreviewPoints,
        });
        setPreviewError('');
        let all = overviewCache.current?.key === overviewKey ? overviewCache.current.view : null;
        if (!all) {
          const reply = await query(0n, wav.frames);
          if (!active || operation.current !== null) return;
          all = reply.ok ? readGoldenWaveform(reply.value, wav, sourceChannel, 0n, wav.frames) : null;
          if (all) { overviewCache.current = { key: overviewKey, view: all }; setOverview(overviewCache.current); }
          else setPreviewError(reply.ok ? '未收到对应源通道的波形。' : reply.error.message);
        }
        if (start === null || end === null) return;
        if (all && start === 0n && end === wav.frames) { setCrop({ key: cropKey, view: all }); return; }
        const reply = await query(start, end);
        if (!active || operation.current !== null) return;
        const clip = reply.ok ? readGoldenWaveform(reply.value, wav, sourceChannel, start, end) : null;
        if (clip) setCrop({ key: cropKey, view: clip });
        else setPreviewError(reply.ok ? '未收到对应选区的波形。' : reply.error.message);
      }
      const request = load();
      previewInFlight.current = request;
      try { await request; }
      finally { if (previewInFlight.current === request) previewInFlight.current = null; }
    }
    // While dragging, queue only the most recent selection.
    const timer = window.setTimeout(() => { void refresh(source); }, 80);
    return () => { active = false; window.clearTimeout(timer); };
  }, [canEdit, busy, needsRead, source, sourceChannel, start, end, overviewKey, cropKey]);

  const editing = canEdit && busy === null && needsRead === null && channel !== undefined;
  const bindingAvailable = action === 'replace' ? end !== null : action === 'keep' && channel?.binding != null;
  const comparisonNeedsSample = policy.fft_mode !== 'off' || policy.octave_mode !== 'off';
  const needsBinding = comparisonNeedsSample || policy.fft_overlay || policy.octave_overlay;
  const canSave = editing && (action !== 'keep' || !sameGoldenPolicy(policy, channel.policy))
    && (action !== 'replace' || end !== null) && (action === 'clear' || !needsBinding || bindingAvailable);
  const close = () => onClose(needsRead !== null);

  function chooseSource() {
    if (!editing || sampleRate === null || required === null) return;
    void run('choose', async current => {
      const reply = await invokeGolden('config.golden_pick_source');
      const choice = reply.ok ? dictionary(reply.value) : null;
      const next = choice?.canceled === false ? readGoldenSource(choice.source) : null;
      if (!current()) { releaseSource(next); return; }
      if (!reply.ok) { setError(reply.error.message); return; }
      if (choice?.canceled === true) return;
      if (!next) { setError('后端未返回可用的 WAV 源文件。'); return; }
      setSourceOwner(next);
      setAction('replace');
    });
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canSave || !channel) return;
    const binding = action === 'replace' && source && start !== null
      ? { kind: 'replace', source_token: source.token, source_channel: sourceChannel, start_frame: start.toString(), label: label.trim() || source.fileName }
      : { kind: action };
    void run('save', async current => {
      const reply = await invokeGolden('config.golden_apply', { config_id: configId, channel_index: channel.index, revision: channel.revision, policy, binding });
      if (!current()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setNeedsRead('uncertain');
        else if (reply.error.code === 'STALE_CONFIG') setNeedsRead('stale');
        return;
      }
      const saved = readGoldenChannel(reply.value);
      if (!saved || saved.index !== channel.index || !sameGoldenPolicy(saved.policy, policy)
        || (action === 'clear' && saved.binding !== null)
        || (action === 'replace' && (saved.binding?.sourceChannel !== sourceChannel || saved.binding?.start !== start
          || saved.binding?.frames !== required || saved.binding?.sampleRate !== sampleRate))) {
        setNeedsRead('uncertain');
        setError('后端未确认此通道的保存结果。');
        return;
      }
      onSaved();
    });
  }

  const all = overview?.key === overviewKey ? overview.view : null;
  const selected = crop?.key === cropKey ? crop.view : null;
  const selection = source && end !== null && start !== null && maxStart !== null ? {
    domain: { min: 0, max: Number(source.frames) / source.sampleRate },
    start: Number(start) / source.sampleRate, end: Number(end) / source.sampleRate,
    onMove: editing && maxStart > 0n ? (seconds: number) => {
      const next = BigInt(Math.max(0, Math.round(seconds * source.sampleRate)));
      setStartText((next > maxStart ? maxStart : next).toString());
    } : undefined,
  } : undefined;

  function modeFields(metric: 'fft' | 'octave', name: string) {
    const modeKey = `${metric}_mode` as const;
    const overlayKey = `${metric}_overlay` as const;
    return <div className="golden-mode">
      <label>{name} 黄金模式<select value={policy[modeKey]} disabled={!editing || action === 'clear'} onChange={event => {
        const next = event.target.value as GoldenMode;
        setPolicy(previous => ({ ...previous, [modeKey]: next, [overlayKey]: next === 'delta' ? false : previous[overlayKey] }));
      }}>
        <option value="off">关闭</option><option value="absolute" disabled={!bindingAvailable}>绝对幅值</option>
        <option value="delta" disabled={!bindingAvailable}>差值</option>
      </select></label>
      <label className="checkbox-label"><input type="checkbox" checked={policy[overlayKey]}
        disabled={!editing || !bindingAvailable || policy[modeKey] === 'delta'} onChange={event => {
          const checked = event.target.checked;
          setPolicy(previous => ({ ...previous, [overlayKey]: checked }));
        }} />叠加 {name} 黄金样本</label>
    </div>;
  }

  return <div className="modal-backdrop"><section className="user-modal golden-modal" role="dialog" aria-modal="true" aria-labelledby="golden-dialog-title">
    <header className="modal-heading"><h2 id="golden-dialog-title">黄金样本管理</h2><button type="button" aria-label="关闭" disabled={busy === 'save' || busy === 'choose'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {notice && <p className="success-banner" role="status">{notice}</p>}
      {needsRead && <p className="hardware-warning" role="status">{needsRead === 'uncertain' ? '提交结果未确认，请先核对绑定。' : '配置已变化，请先核对绑定。'}</p>}
      {!canEdit && <p className="hardware-warning" role="status">录音状态或权限变化，编辑暂不可用。</p>}
      {!status && busy === 'read' && <p role="status">正在读取黄金样本配置…</p>}
      {status && !channel && <p>当前配置没有可绑定的物理通道。</p>}
      {channel && <>
        <div className="golden-selection"><label>配置通道<select value={channel.index} disabled={!editing} onChange={event => {
          const next = status?.channels.find(item => String(item.index) === event.target.value);
          if (!next) return;
          setChannelIndex(next.index); setPolicy(next.policy); setAction('keep'); setSourceOwner(null); setError(''); setNotice('');
        }}>{status?.channels.map(item => <option key={item.index} value={item.index}>通道 {item.index + 1}</option>)}</select></label>
        <dl className="golden-meta"><dt>配置采样率</dt><dd>{sampleRate !== null ? `${sampleRate} Hz` : '未设置'}</dd><dt>分析窗口</dt><dd>{required !== null && sampleRate !== null ? `${required} 帧 · ${frameTime(required, sampleRate)}` : '未设置'}</dd></dl></div>
        <div className="golden-binding"><strong>当前绑定</strong>
          {channel.binding ? <dl className="golden-meta">
            <dt>样本</dt><dd>{channel.binding.label || '未命名'}</dd>
            <dt>源通道</dt><dd>{channel.binding.sourceChannel !== null ? channel.binding.sourceChannel + 1 : '—'}</dd>
            <dt>起始采样点</dt><dd>{channel.binding.start?.toString() ?? '—'}</dd>
            <dt>长度</dt><dd>{channel.binding.frames !== null ? `${channel.binding.frames} 帧` : '—'}</dd>
          </dl> : <p>未绑定</p>}
          <div className="record-actions"><button className="secondary" type="button" disabled={!editing || sampleRate === null || required === null} onClick={chooseSource}>{busy === 'choose' ? '正在选择…' : '选择 WAV 文件'}</button>
            {channel.binding && action !== 'clear' && <button className="secondary" type="button" disabled={!editing} onClick={() => {
              setSourceOwner(null); setAction('clear');
              setPolicy({ ...channel.policy, fft_overlay: false, octave_overlay: false }); setError('');
            }}>清除绑定</button>}
            {action !== 'keep' && <button className="secondary" type="button" disabled={!editing} onClick={() => {
              setSourceOwner(null); setAction('keep'); setPolicy(channel.policy); setError('');
            }}>撤销更改</button>}
          </div>
          {action === 'clear' ? <p role="status">保存后清除绑定并关闭叠加。
            {comparisonNeedsSample && '保留黄金对比模式，依赖黄金样本的限值在重新绑定前保持待判定。'}
          </p> : !channel.binding && comparisonNeedsSample &&
            <p className="hardware-warning" role="status">请重新绑定黄金样本。依赖黄金样本的限值当前待判定。</p>}
        </div>
        {source && <div className="golden-source">
          <dl className="golden-meta"><dt>WAV 文件</dt><dd>{source.fileName}</dd><dt>长度</dt><dd>{source.frames.toString()} 帧 · {source.sampleRate} Hz</dd></dl>
          <div className="golden-window-controls">
            <label>样本名称<input value={label} disabled={!editing} onChange={event => setLabel(event.target.value)} /></label>
            <label>源通道<select value={sourceChannel} disabled={!editing} onChange={event => setSourceChannel(Number(event.target.value))}>
              {Array.from({ length: source.channels }, (_, index) => <option key={index} value={index}>通道 {index + 1}</option>)}</select></label>
            <label>起始采样点<input inputMode="numeric" maxLength={20} value={startText} disabled={!editing || !!sourceError}
              onChange={event => setStartText(event.target.value)} aria-invalid={!sourceError && end === null} /></label>
          </div>
          {sourceError ? <p className="hardware-warning" role="status">{sourceError}</p> : end === null ?
            <p className="hardware-warning" role="status">起点应为 0 至 {maxStart?.toString() ?? '—'} 之间的整数。</p> :
            <p role="status">选区 {frameTime(start!, source.sampleRate)} 至 {frameTime(end, source.sampleRate)}{maxStart && maxStart > 0n ? '。可拖动源波形上的选区。' : ''}</p>}
          {previewError && <p className="hardware-warning" role="status">{previewError}</p>}
          {all && <AnalysisLines label={all.decimated ? '源波形概览（抽样）' : '源波形概览'} x={all.waveform.time}
            xUnit="时间（秒）" yUnit="幅值" selection={selection} viewportKey={overviewKey}
            series={[{ label: '最小幅值', values: all.waveform.low }, { label: '最大幅值', values: all.waveform.high }]} />}
          {selected && !(start === 0n && end === source.frames) && <AnalysisLines label="所选片段波形" x={selected.waveform.time}
            xUnit="片段内时间（秒）" yUnit="幅值" viewportKey={cropKey}
            series={[{ label: '最小幅值', values: selected.waveform.low }, { label: '最大幅值', values: selected.waveform.high }]} />}
        </div>}
        <div className="golden-modes">{modeFields('fft', 'FFT')}{modeFields('octave', '倍频程')}</div>
      </>}
      <div className="modal-actions">
        {(needsRead || (!status && busy === null)) && <button className="secondary" type="button" disabled={!canEdit || busy !== null} onClick={() => void read(channelIndex, needsRead !== null)}>核对绑定</button>}
        <button className="secondary" type="button" disabled={busy === 'save' || busy === 'choose'} onClick={close}>取消</button>
        <button className="primary" type="submit" disabled={!canSave}>{busy === 'save' ? '正在保存…' : '保存'}</button>
      </div>
    </form>
  </section></div>;
}
