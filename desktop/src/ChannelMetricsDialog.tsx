import { useCallback, useEffect, useId, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeChannelMetrics } from './backend';
import {
  confirmsMetricsPatch, copySegment3LimitsToSegment4, defaultSteadyDraft, enabledRuleCount, fftSizes, hasHarmonicScoreSettings,
  hasLoudnessSettings, hasStftSettings, loudnessUnits, metricsDraft, metricsPatch, readMetricChannel, readMetricChannels,
  steadyGeometryFields, steadyModeOptions, steadyNumberFields, stftWinLengths, weightingValues,
  type Curve, type CurveKind, type CurvePoint, type FlagField, type LimitDraft, type LimitErrors, type LimitField, type LimitFlag,
  type MetricChannel, type MetricsDraft, type SteadyDraft, type SteadyErrors, type TextField,
} from './channelMetricsData';

type Operation = 'read' | 'save';
type Review = 'stale' | 'uncertain' | 'checked';
type Selection = { channels: MetricChannel[]; channel: MetricChannel | null; draft: MetricsDraft | null };

function Choice({ label, name, disabled, value, options, onChange }: {
  label: string; name?: string; disabled?: boolean; value: string;
  options: readonly (string | readonly [string, string])[]; onChange: (value: string) => void;
}) {
  return <label>{label}<select aria-label={label} name={name} disabled={disabled} value={value} onChange={event => onChange(event.target.value)}>
    {!value && <option value="">请选择</option>}
    {options.map(option => typeof option === 'string'
      ? <option key={option}>{option}</option>
      : <option key={option[0]} value={option[0]}>{option[1]}</option>)}
  </select></label>;
}

function StftSettings({ draft, editing, advancedScore, hopError, onText, onFlag }: {
  draft: MetricsDraft; editing: boolean; advancedScore: boolean; hopError?: string;
  onText: (field: TextField, value: string) => void; onFlag: (field: FlagField, value: boolean) => void;
}) {
  const scoreEnabled = draft.flags.stft_score_enabled;
  const winLength = Number(draft.text.stft_win_length);
  const hop = Number(draft.text.stft_hop);
  const numeric = (field: TextField, label: string, disabled = false) => <label>{label}
    <input name={field} type="number" step="any" disabled={disabled} value={draft.text[field]}
      onChange={event => onText(field, event.target.value)} />
  </label>;
  return <div className="channel-metrics-acoustic">
    <fieldset className="channel-metric-group" disabled={!editing}><legend>STFT 参数</legend>
      <div className="channel-metrics-grid">
        <Choice label="STFT 窗长（win_length）" name="stft_win_length" value={draft.text.stft_win_length}
          options={stftWinLengths} onChange={value => onText('stft_win_length', value)} />
        <ValidatedNumber label="STFT 步长（hop）" name="stft_hop" value={draft.text.stft_hop}
          min={64} max={winLength} step={1} error={hopError} onChange={value => onText('stft_hop', value)} />
      </div>
      {!hopError && <p className="channel-metric-hint">
        重叠率 {((1 - hop / winLength) * 100).toFixed(1)}% · nfft = {winLength} · 帧步进 ≈ {(hop / 48).toFixed(2)} ms（@ 48 kHz）
      </p>}
      <label className="checkbox-label"><input type="checkbox" name="stft_color_scale_enabled" checked={draft.flags.stft_color_scale_enabled}
        onChange={event => onFlag('stft_color_scale_enabled', event.target.checked)} />固定色阶</label>
      <div className="channel-metrics-grid">
        {numeric('stft_color_scale_min_db', 'STFT 色阶下限（dB）')}
        {numeric('stft_color_scale_max_db', 'STFT 色阶上限（dB）')}
      </div>
    </fieldset>
    <fieldset className="channel-metric-group" disabled={!editing}><legend>STFT 评分</legend>
      <label className="checkbox-label"><input type="checkbox" name="stft_score_enabled" checked={scoreEnabled}
        onChange={event => onFlag('stft_score_enabled', event.target.checked)} />启用 STFT 评分</label>
      <div className="channel-metrics-grid">
        <Choice label="STFT 评分汇总方式" name="stft_score_summary_mode" disabled={!scoreEnabled} value={draft.text.stft_score_summary_mode}
          options={[['min', '最低分'], ['mean', '平均分'], ['percentile', '分位数']]} onChange={value => onText('stft_score_summary_mode', value)} />
        {numeric('stft_score_percentile', 'STFT 评分分位数（%）', !scoreEnabled || draft.text.stft_score_summary_mode !== 'percentile')}
      </div>
      <div className="channel-metrics-grid">
        {numeric('stft_score_loudness_reference_sone', 'STFT 响度参考值（sone）', !scoreEnabled)}
        {numeric('stft_score_modulation_reference', 'STFT 响度变化参考值（sone）', !scoreEnabled)}
      </div>
      {advancedScore && <div className="channel-metrics-grid">
        {numeric('stft_score_harmonic_ratio_reference', '谐波能量占比参考值', !scoreEnabled)}
        {numeric('stft_score_frequency_instability_reference', '频率不稳定参考值', !scoreEnabled)}
        {numeric('stft_score_harmonic_start_order', '起始谐波阶次', !scoreEnabled)}
        {numeric('stft_score_harmonic_end_order', '结束谐波阶次', !scoreEnabled)}
      </div>}
    </fieldset>
  </div>;
}

function ValidatedNumber({ label, name, value, error, disabled, min, max, step = 'any', onChange }: {
  label: string; name?: string; value: string; error?: string; disabled?: boolean; min?: number; max?: number;
  step?: number | 'any'; onChange: (value: string) => void;
}) {
  const errorId = useId();
  return <label>{label}<input name={name} type="number" step={step} value={value} disabled={disabled} min={min} max={max}
    className={error ? 'invalid' : undefined} aria-invalid={error ? true : undefined} aria-describedby={error ? errorId : undefined}
    onChange={event => onChange(event.target.value)} />
    {error && <span id={errorId} className="channel-metric-field-error">{error}</span>}
  </label>;
}

function SteadySettings({ draft, stored, editing, errors, onChange }: {
  draft: SteadyDraft | null; stored: MetricChannel['settings']['steady_segment_config']; editing: boolean;
  errors?: SteadyErrors; onChange: (draft: SteadyDraft) => void;
}) {
  const disabledValues = draft?.enabled === false ? stored : undefined;
  return <fieldset className="channel-metric-group" disabled={!editing}>
    <legend>4 段平稳段计算（声压级 &amp; 响度）</legend>
    {draft === null ? <>
      <p className="hardware-warning" role="status">已保存的平稳段设置已损坏。可载入默认值，确认后保存以修复。</p>
      <div className="record-actions"><button className="secondary compact" type="button"
        onClick={() => onChange(defaultSteadyDraft())}>使用默认值修复平稳段设置</button></div>
    </> : <>
      <label className="checkbox-label"><input type="checkbox" checked={draft.enabled}
        onChange={event => onChange({ ...draft, enabled: event.target.checked })} />启用 4 段平稳段计算（自动识别第 3、4 段）</label>
      <p className="channel-metric-hint">开启后，声压级（平均/峰/谷）、响度（平均/峰/谷）及 PLC 上报峰值均仅基于自动识别出的第 3、4 段平稳段计算；若无法分出 4 段或段长不足将直接判 NG。关闭开关则回退为全分析窗口计算。</p>
      <div className="channel-metrics-grid">
        {steadyGeometryFields.map(field => {
          const { label, min, max } = steadyNumberFields[field];
          return <ValidatedNumber key={field} label={label} value={String(disabledValues?.[field] ?? draft[field])} min={min} max={max} disabled={!draft.enabled}
            error={errors?.geometry[field]} onChange={value => onChange({ ...draft, [field]: value })} />;
        })}
        <Choice label="第 3、4 段汇总与判定方式" value={disabledValues?.aggregation_mode ?? draft.aggregation_mode} options={steadyModeOptions} disabled={!draft.enabled}
          onChange={value => {
            const option = steadyModeOptions.find(([mode]) => value === mode);
            if (option) onChange({ ...draft, aggregation_mode: option[0] });
          }} />
      </div>
    </>}
  </fieldset>;
}

function BoundFields({ metric, prefix, draft, errors, onFlag, onText, unit = 'dB SPL' }: {
  metric: 'SPL' | 'Leq' | '响度' | '平均响度'; prefix: 'spl' | 'spl_average' | 'loudness' | 'loudness_average'; draft: LimitDraft;
  unit?: string; errors?: LimitErrors;
  onFlag: (field: LimitFlag, value: boolean) => void; onText: (field: LimitField, value: string) => void;
}) {
  return <div className="channel-metrics-grid">{([['lower', '下限'], ['upper', '上限']] as const).map(([bound, name]) => {
    const flag = `${prefix}_${bound}_enabled` as const;
    const field = `${prefix}_${bound}_limit` as const;
    return <div className="channel-metrics-bound" key={bound}>
      <label className="checkbox-label"><input type="checkbox" checked={draft.flags[flag]}
        onChange={event => onFlag(flag, event.target.checked)} />启用 {metric} {name}</label>
      <ValidatedNumber label={`${metric} ${name}${unit && `（${unit}）`}`} value={draft.text[field]} error={errors?.[field]}
        onChange={value => onText(field, value)} />
    </div>;
  })}</div>;
}

function AcousticLimits({ draft, changes, editing, showLoudness, onSteady, onText, onFlag }: {
  draft: MetricsDraft; changes: ReturnType<typeof metricsPatch>; editing: boolean; showLoudness: boolean;
  onSteady: (draft: SteadyDraft) => void; onText: (field: TextField, value: string) => void; onFlag: (field: FlagField, value: boolean) => void;
}) {
  const [activeSegment, setActiveSegment] = useState<3 | 4>(3);
  const [copiedLimits, setCopiedLimits] = useState<LimitDraft | null>(null);
  const id = useId();
  const steady = draft.steady;
  const separate = steady?.enabled && steady.aggregation_mode === 'separate_segments' ? steady : null;
  const segment = `segment${activeSegment}_limits` as const;
  const scope = separate ? `第 ${activeSegment} 段独立上下限` : steady?.enabled
    ? (steady.aggregation_mode === 'combined_average' ? steadyModeOptions[1][1] : steadyModeOptions[0][1])
    : steady === null ? '平稳段设置待修复' : '全分析窗口（已关闭平稳段开关）';
  const prefix = separate ? `第 ${activeSegment} 段 · ` : '';
  const limits = separate?.[segment] ?? draft;
  const boundProps = {
    draft: limits, errors: separate ? changes.steadyErrors?.[segment] : changes.limitErrors,
    onFlag: (field: LimitFlag, value: boolean) => separate
      ? onSteady({ ...separate, [segment]: { ...limits, flags: { ...limits.flags, [field]: value } } }) : onFlag(field, value),
    onText: (field: LimitField, value: string) => separate
      ? onSteady({ ...separate, [segment]: { ...limits, text: { ...limits.text, [field]: value } } }) : onText(field, value),
  };
  return <div className="channel-metrics-limits">
    {separate && <><div className="channel-metrics-segments">
      <div className="channel-metrics-tabs" role="tablist" aria-label="平稳段独立限值">
        {([3, 4] as const).map(number => <button key={number} type="button" id={`${id}-tab-${number}`} role="tab"
          aria-selected={activeSegment === number} aria-controls={`${id}-panel`} tabIndex={activeSegment === number ? 0 : -1}
          disabled={!editing} onClick={() => setActiveSegment(number)} onKeyDown={event => {
            if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight' && event.key !== 'Home' && event.key !== 'End') return;
            event.preventDefault();
            const next = event.key === 'Home' ? 3 : event.key === 'End' ? 4 : number === 3 ? 4 : 3;
            setActiveSegment(next);
            event.currentTarget.ownerDocument.getElementById(`${id}-tab-${next}`)?.focus();
          }}>
          第 {number} 段独立限值 <span className="seg-count-pill">已启 {enabledRuleCount(separate[`segment${number}_limits`])} 项</span>
        </button>)}
      </div>
      <button className="secondary compact" type="button" disabled={!editing} onClick={() => {
        const next = copySegment3LimitsToSegment4(separate);
        setCopiedLimits(next.segment4_limits);
        onSteady(next);
      }}>复制第 3 段限值到第 4 段</button>
    </div>
      {editing && copiedLimits === separate.segment4_limits &&
        <p className="channel-metric-hint" role="status">已将第 3 段限值复制到第 4 段（尚未保存）</p>}
    </>}
    <div className="channel-metrics-limits" id={separate ? `${id}-panel` : undefined} role={separate ? 'tabpanel' : undefined}
      aria-labelledby={separate ? `${id}-tab-${activeSegment}` : undefined}>
      {steady !== undefined && <p className="channel-metric-hint channel-metrics-scope">
        {separate ? '当前正在编辑：' : '当前生效限值范围：'}<strong>{scope}</strong>
        {separate ? '（第 3、4 段分别校验）' : steady?.enabled && steady.aggregation_mode === 'max_of_segments' ? '（下限校验取较小值）' : ''}
      </p>}
      <div className="channel-metrics-acoustic">
        <fieldset className="channel-metric-group" disabled={!editing}><legend>{prefix}声压级（SPL 峰值）</legend>
          <div className="channel-metrics-grid">
            <Choice label="SPL 计权" value={draft.text.spl_weighting} options={weightingValues} onChange={value => onText('spl_weighting', value)} />
            <label>SPL 时间常数（秒）<input type="number" step="any" value={draft.text.spl_time_constant}
              onChange={event => onText('spl_time_constant', event.target.value)} /></label>
          </div>
          <BoundFields metric="SPL" prefix="spl" {...boundProps} />
        </fieldset>
        <fieldset className="channel-metric-group" disabled={!editing}><legend>{prefix}等效声压级（Leq 平均）</legend>
          <p className="channel-metric-hint">使用同一通道的 SPL 计权。</p>
          <BoundFields metric="Leq" prefix="spl_average" {...boundProps} />
        </fieldset>
        {showLoudness && <>
          <fieldset className="channel-metric-group" disabled={!editing}><legend>{prefix}响度（峰值）</legend>
            <Choice label="响度单位" value={draft.text.loudness_unit} options={loudnessUnits} onChange={value => onText('loudness_unit', value)} />
            <BoundFields metric="响度" prefix="loudness" unit={draft.text.loudness_unit} {...boundProps} />
          </fieldset>
          <fieldset className="channel-metric-group" disabled={!editing}><legend>{prefix}平均响度</legend>
            <p className="channel-metric-hint">限值按所选响度单位保存。</p>
            <BoundFields metric="平均响度" prefix="loudness_average" unit={draft.text.loudness_unit} {...boundProps} />
          </fieldset>
        </>}
      </div>
    </div>
  </div>;
}

function SpectrumLimits({ name, mode, hasGolden, curves, nextId, onChange }: {
  name: 'FFT' | '倍频程'; mode: MetricChannel['fft_golden_mode']; hasGolden: boolean;
  curves: Curve[] | null; nextId: () => number; onChange: (curves: Curve[]) => void;
}) {
  const newPoint = (): CurvePoint => ({ id: nextId(), frequency: '', limit: '' });

  function addCurve(kind: CurveKind) {
    onChange([...(curves ?? []), { id: nextId(), kind, points: [newPoint(), newPoint()] }]);
  }

  function changeCurve(id: number, change: Partial<Pick<Curve, 'kind' | 'points'>>) {
    onChange((curves ?? []).map(curve => curve.id === id ? { ...curve, ...change } : curve));
  }

  const unit = mode === 'off' ? 'dB SPL' : '相对黄金样本的 dB';
  return <section className="channel-metric-curves" aria-label={`${name} 频带限值`}>
    {mode !== 'off' && <p className="channel-metric-hint">限值以黄金样本为参考。{!hasGolden && '绑定匹配样本后可进行判定。'}</p>}
    {curves === null ? <>
      <p className="hardware-warning">现有{name}曲线无法读取，可以清空后重新填写。</p>
      <div className="record-actions"><button className="secondary compact" type="button" onClick={() => onChange([])}>清空{name}曲线</button></div>
    </> : <>
      {curves.length === 0 && <p className="channel-metric-hint">尚未设置频带限值。</p>}
      {curves.map((curve, index) => {
        const label = `${name} 曲线 ${index + 1}`;
        return <section className="channel-metric-curve" key={curve.id} aria-label={label}>
          <div className="channel-metric-curve-header">
            <Choice label={`${label}类型`} value={curve.kind} options={[["lower", "下限"], ["upper", "上限"]]}
              onChange={kind => changeCurve(curve.id, { kind: kind === 'lower' || kind === 'upper' ? kind : '' })} />
            <button className="secondary compact" type="button" aria-label={`删除 ${label}`} onClick={() => onChange(curves.filter(item => item.id !== curve.id))}>删除曲线</button>
          </div>
          {curve.points.length > 0 && <table aria-label={`${label}频点`}>
            <thead><tr><th scope="col">频率（Hz）</th><th scope="col">限值（{unit}）</th><th scope="col">操作</th></tr></thead>
            <tbody>{curve.points.map((point, index) => {
              const pointLabel = `${label} 频点 ${index + 1}`;
              const changePoint = (key: 'frequency' | 'limit', value: string) => changeCurve(curve.id, {
                points: curve.points.map(item => item.id === point.id ? { ...item, [key]: value } : item),
              });
              return <tr key={point.id}>
                <td><input aria-label={`${pointLabel} 频率`} type="number" step="any" value={point.frequency}
                  onChange={event => changePoint('frequency', event.target.value)} /></td>
                <td><input aria-label={`${pointLabel} 限值`} type="number" step="any" value={point.limit}
                  onChange={event => changePoint('limit', event.target.value)} /></td>
                <td><div className="channel-metric-point-actions">
                  <button className="secondary compact" type="button" aria-label={`${pointLabel} 上方插入`}
                    onClick={() => changeCurve(curve.id, { points: [...curve.points.slice(0, index), newPoint(), ...curve.points.slice(index)] })}>上方插入</button>
                  <button className="secondary compact" type="button" aria-label={`删除 ${pointLabel}`}
                    onClick={() => changeCurve(curve.id, { points: curve.points.filter(item => item.id !== point.id) })}>删除</button>
                </div></td>
              </tr>;
            })}</tbody>
          </table>}
          <div className="record-actions"><button className="secondary compact" type="button" aria-label={`${label} 添加频点`}
            onClick={() => changeCurve(curve.id, { points: [...curve.points, newPoint()] })}>添加频点</button></div>
        </section>;
      })}
      <div className="record-actions channel-metric-new-curves">
        <button className="secondary compact" type="button" onClick={() => addCurve('lower')}>添加 {name} 下限曲线</button>
        <button className="secondary compact" type="button" onClick={() => addCurve('upper')}>添加 {name} 上限曲线</button>
      </div>
    </>}
  </section>;
}

export function ChannelMetricsDialog({ configId, canEdit, initialChannel, onClose, onSaved }: {
  configId: string; canEdit: boolean; initialChannel?: number; onClose: (checkResult: boolean) => void; onSaved: (changed: boolean) => void;
}) {
  const [selection, setSelection] = useState<Selection | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [error, setError] = useState('');
  const [review, setReview] = useState<Review | null>(null);
  const pending = useRef<Operation | null>(null);
  const generation = useRef(0);
  const counter = useRef(0);
  const nextId = useCallback(() => ++counter.current, []);

  const run = useCallback(async (kind: Operation, action: (active: () => boolean) => Promise<void>) => {
    if (pending.current) return;
    const request = generation.current;
    const active = () => request === generation.current;
    pending.current = kind;
    setOperation(kind);
    setError('');
    try {
      await action(active);
    } finally {
      if (active()) { pending.current = null; setOperation(null); }
    }
  }, []);

  const read = useCallback((preferred?: number, checking = false) => {
    if (!canEdit) return;
    return run('read', async active => {
      const reply = await invokeChannelMetrics('config.channel_metrics_status', { config_id: configId });
      if (!active()) return;
      if (!reply.ok) { setError(reply.error.message); return; }
      const channels = readMetricChannels(reply.value, configId);
      if (!channels) { setError('后端未返回此配置的声学参数。'); return; }
      const channel = channels.find(item => item.channel_index === preferred)
        ?? channels.find(item => item.recording) ?? channels[0] ?? null;
      setSelection({ channels, channel, draft: channel ? metricsDraft(channel.settings, nextId) : null });
      setReview(checking ? 'checked' : null);
    });
  }, [canEdit, configId, nextId, run]);

  useEffect(() => () => { generation.current += 1; pending.current = null; }, []);
  useEffect(() => {
    if (canEdit && selection === null && review === null) void read(initialChannel);
  }, [canEdit, initialChannel, selection, review, read]);

  const channel = selection?.channel;
  const draft = selection?.draft;
  const changes = channel && draft ? metricsPatch(channel.settings, draft, channel.stft_params_materialized) : null;
  const editing = canEdit && !operation && !review;
  const canSave = editing && channel && changes && (changes.dirty || !channel.stft_params_materialized)
    && !changes.error && !changes.hopError;
  const uncertain = review === 'uncertain' || review === 'checked';

  function chooseChannel(value: string) {
    if (!selection || !editing || changes?.dirty) return;
    const channel = selection.channels.find(item => item.channel_index === Number(value));
    if (!channel) return;
    setSelection({ ...selection, channel, draft: metricsDraft(channel.settings, nextId) });
  }

  function changeDraft(next: MetricsDraft) {
    if (selection && editing) setSelection({ ...selection, draft: next });
  }

  function changeText(field: TextField, value: string) {
    if (draft) changeDraft({ ...draft, text: { ...draft.text, [field]: value } });
  }

  function changeFlag(field: FlagField, value: boolean) {
    if (draft) changeDraft({ ...draft, flags: { ...draft.flags, [field]: value } });
  }

  function changeSteady(steady: SteadyDraft) {
    if (draft) changeDraft({ ...draft, steady });
  }

  function changeCurves(field: 'fft_band_limits' | 'oct_band_limits', curves: Curve[]) {
    if (draft) changeDraft({ ...draft, curves: { ...draft.curves, [field]: curves }, editedCurves: new Set(draft.editedCurves).add(field) });
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canSave || !channel || !changes) return;
    void run('save', async active => {
      const reply = await invokeChannelMetrics('config.update_channel_metrics', {
        config_id: configId, channel_index: channel.channel_index, revision: channel.revision, settings: changes.patch,
      });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG') setReview('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setReview('uncertain');
        return;
      }
      const outcome = dictionary(reply.value);
      const saved = readMetricChannel(outcome?.channel);
      if (outcome?.config_id !== configId || typeof outcome.changed !== 'boolean' || !saved
        || saved.channel_index !== channel.channel_index || !confirmsMetricsPatch(saved.settings, changes)
        || (changes.patch.stft_win_length !== undefined && !saved.stft_params_materialized)) {
        setError('后端未确认声学参数的保存结果。');
        setReview('uncertain');
        return;
      }
      onSaved(outcome.changed);
    });
  }

  function close() {
    if (pending.current !== 'save') onClose(uncertain);
  }

  return <div className="modal-backdrop"><section className="user-modal channel-metrics-modal" role="dialog" aria-modal="true" aria-labelledby="channel-metrics-title">
    <header className="modal-heading"><h2 id="channel-metrics-title">声学参数</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit} noValidate>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {changes?.error && !error && <p className="error-banner" role="alert">参数校验未通过：{changes.error}</p>}
      {operation === 'read' && <p role="status">正在读取声学参数…</p>}
      {!canEdit && <p className="hardware-warning" role="status">录音状态、PLC 监听状态或权限已变化，暂时无法读取或保存。</p>}
      {review === 'stale' && <p className="hardware-warning" role="status">配置或通道参数已变化。重新读取后请核对并重新修改。</p>}
      {review === 'uncertain' && <p className="hardware-warning" role="status">保存结果未确认，请核对已保存的声学参数。</p>}
      {review === 'checked' && <p role="status">以下为当前已保存的声学参数。</p>}
      {(!selection || review === 'stale' || review === 'uncertain' || (error && !review)) && operation !== 'read' &&
        <div className="record-actions"><button className="secondary" type="button" disabled={!canEdit || operation !== null}
          onClick={() => void read(channel?.channel_index, uncertain)}>{uncertain ? '核对已保存设置' : '重新读取声学参数'}</button></div>}
      {selection && !channel && <p className="channel-metric-hint">配置暂无物理通道。请先在录音输入中设置通道。</p>}
      {selection && channel && draft && changes && <>
        <div className="channel-metrics-selection">
          <label>物理通道<select aria-label="物理通道" value={channel.channel_index} disabled={!editing || changes?.dirty} onChange={event => chooseChannel(event.target.value)}>
            {selection.channels.map(item => <option key={item.channel_index} value={item.channel_index}>
              通道 {item.channel_index + 1}{item.recording ? ' · 参与录音' : ''}
            </option>)}
          </select></label>
          {changes?.dirty && <button className="secondary" type="button" disabled={!editing}
            onClick={() => { setError(''); changeDraft(metricsDraft(channel.settings, nextId)); }}>撤销本通道修改</button>}
        </div>
        {!channel.recording && <p className="channel-metric-hint">此通道当前未参与录音。</p>}
        {draft.steady !== undefined && <SteadySettings draft={draft.steady} stored={channel.settings.steady_segment_config}
          editing={editing} errors={changes.steadyErrors} onChange={changeSteady} />}
        <AcousticLimits key={channel.channel_index} draft={draft} changes={changes} editing={editing} showLoudness={hasLoudnessSettings(channel.settings)}
          onSteady={changeSteady} onText={changeText} onFlag={changeFlag} />
        {hasStftSettings(channel.settings) && <StftSettings draft={draft} editing={editing} hopError={changes.hopError}
          advancedScore={hasHarmonicScoreSettings(channel.settings)}
          onText={changeText} onFlag={changeFlag} />}
        <fieldset className="channel-metric-group" disabled={!editing}><legend>FFT</legend>
          <div className="channel-metrics-fft">
            <Choice label="FFT 点数" value={draft.text.fft_nfft} options={fftSizes} onChange={value => changeText('fft_nfft', value)} />
            <Choice label="FFT 计权" value={draft.text.fft_weighting} options={weightingValues} onChange={value => changeText('fft_weighting', value)} />
            <Choice label="FFT 横轴" value={draft.text.fft_x_axis_scale} options={[["linear", "线性"], ["log", "对数"]]}
              onChange={value => changeText('fft_x_axis_scale', value)} />
          </div>
          <SpectrumLimits name="FFT" mode={channel.fft_golden_mode} hasGolden={channel.has_golden_sample} curves={draft.curves.fft_band_limits}
            nextId={nextId} onChange={curves => changeCurves('fft_band_limits', curves)} />
        </fieldset>
        <fieldset className="channel-metric-group" disabled={!editing}><legend>倍频程</legend>
          <Choice label="倍频程计权" value={draft.text.oct_weighting} options={weightingValues} onChange={value => changeText('oct_weighting', value)} />
          <SpectrumLimits name="倍频程" mode={channel.oct_golden_mode} hasGolden={channel.has_golden_sample} curves={draft.curves.oct_band_limits}
            nextId={nextId} onChange={curves => changeCurves('oct_band_limits', curves)} />
        </fieldset>
      </>}
      <div className="modal-actions channel-metrics-actions">
        {changes?.error && !error && <p className="hardware-warning" role="status">{changes.error}</p>}
        <button className="secondary" type="button" disabled={operation === 'save'} onClick={close}>{uncertain ? '关闭并刷新' : '取消'}</button>
        <button className="primary" type="submit" disabled={!canSave}>{operation === 'save' ? '正在保存…' : '保存'}</button>
      </div>
    </form>
  </section></div>;
}
