import type { FormEvent, ReactNode } from 'react';
import type { InputChannel } from './ConfigInputDialog';

export type GlobalFields = { name: string; record: string; analysis: string; offset: string; allowIncomplete: boolean };
type ConfigAction = { label: string; run: () => void; disabled: boolean; testId?: string };

function savedArray(value: unknown): unknown[] {
  if (typeof value === 'string') {
    try { value = JSON.parse(value); } catch { return []; }
  }
  return Array.isArray(value) ? value : [];
}

function Action({ action }: { action: ConfigAction }) {
  return <button className="secondary" type="button" disabled={action.disabled} data-testid={action.testId} onClick={action.run}>
    {action.label}
  </button>;
}

export function DevelopConfigEditor({ config, fields, disabled, loading = false, dirty, saving, error, editProblem, saveBlocked, needsReadback,
  onEdit, onSave, onCancel, onReadback, faultAction, plcAction, outputAction, inputFields, plcField, channelSelection,
  vibrationChannels, primaryVibrationChannel, deviceChannels, onOpenChannelMetrics, onOpenChannelGolden, settings, channelSettings }: {
  config: Record<string, unknown>;
  fields: GlobalFields;
  disabled: boolean;
  loading?: boolean;
  dirty: boolean;
  saving: boolean;
  error: string;
  editProblem: string;
  saveBlocked: boolean;
  needsReadback: boolean;
  onEdit: <Key extends keyof GlobalFields>(key: Key, value: GlobalFields[Key]) => void;
  onSave: () => void;
  onCancel: () => void;
  onReadback: () => void;
  faultAction?: ConfigAction;
  plcAction?: ConfigAction;
  outputAction?: ConfigAction;
  inputFields?: ReactNode;
  plcField?: ReactNode;
  channelSelection?: number[];
  vibrationChannels?: number[];
  primaryVibrationChannel?: number | null;
  deviceChannels?: InputChannel[];
  onOpenChannelMetrics?: (channelIndex: number) => void;
  onOpenChannelGolden?: (channelIndex: number) => void;
  settings: ConfigAction[];
  channelSettings: ConfigAction[];
}) {
  const faultNames = savedArray(config.fault_types_json).filter((value): value is string => typeof value === 'string');
  const channels = channelSelection ?? savedArray(config.selected_channels)
    .filter((value): value is number => typeof value === 'number' && Number.isInteger(value) && value >= 0);
  const primary = primaryVibrationChannel !== undefined ? primaryVibrationChannel
    : (typeof config.vibration_view_channel_index === 'number' ? config.vibration_view_channel_index : null);
  const vibration = vibrationChannels ?? (config.vibration_channel_indices == null
    ? (primary === null ? [] : [primary]) : savedArray(config.vibration_channel_indices));
  const manualJudgment = config.manual_judgment_buttons_visible === true || config.manual_judgment_buttons_visible === 1;
  const plcId = config.plc_id_exact ?? config.plc_id;
  const plcLabel = typeof config.plc_device_label === 'string' ? config.plc_device_label.trim() : '';
  const cleanAndEditable = !dirty && !disabled && !saveBlocked;
  function submit(event: FormEvent) { event.preventDefault(); onSave(); }

  return <form className="develop-config-editor" data-busy={loading ? 'true' : undefined} onSubmit={submit} noValidate>
    <div className="develop-config-sections">
      <section className="develop-config-section" aria-labelledby="develop-global-parameters">
        <div className="develop-config-section-title">
          <h2 id="develop-global-parameters">全局参数</h2>
          <label className="checkbox-label"><input type="checkbox" checked={fields.allowIncomplete} disabled={disabled}
            onChange={event => onEdit('allowIncomplete', event.target.checked)} />允许分析不完整录音</label>
        </div>
        <div className="develop-config-fields">
          <label>配置名称<input value={fields.name} maxLength={4096} disabled={disabled} onChange={event => onEdit('name', event.target.value)} /></label>
          <div className="develop-config-timing-row">
            <label>录音时长（秒）<input type="number" min="0.1" max="3600" step="any" value={fields.record} disabled={disabled} onChange={event => onEdit('record', event.target.value)} /></label>
            <label>分析时长（秒）<input type="number" min="0.1" max="3600" step="any" value={fields.analysis} disabled={disabled} onChange={event => onEdit('analysis', event.target.value)} /></label>
            <label>起始分析时间（毫秒）<input type="number" min="0" max="3600000" step="1" value={fields.offset} disabled={disabled} onChange={event => onEdit('offset', event.target.value)} /></label>
          </div>
        </div>
      </section>
      <section className="develop-config-section" aria-labelledby="develop-judgment-settings">
        <div className="develop-config-section-title">
          <h2 id="develop-judgment-settings">人工标注</h2>
          <span className="subtle-tag">主页人工标注按钮{manualJudgment ? '已显示' : '已隐藏'}</span>
        </div>
        <div className="develop-config-field-action"><span>故障类型</span><output>{faultNames.length ? faultNames.join('、') : '未选择'}</output>
          {faultAction && <Action action={faultAction} />}
        </div>
      </section>
      <section className="develop-config-section" aria-labelledby="develop-config-plc">
        <div className="develop-config-section-title"><h2 id="develop-config-plc">PLC</h2>{plcAction && <Action action={plcAction} />}</div>
        <div className="develop-config-fields">
          {plcField ?? <label>PLC<output>{typeof plcId === 'string' || typeof plcId === 'number' ? `ID ${plcId}${plcLabel ? ` · ${plcLabel}` : ''}` : '未绑定'}</output></label>}
        </div>
      </section>
      {(inputFields || outputAction) && <section className="develop-config-section" aria-labelledby="develop-config-audio">
        <div className="develop-config-section-title"><h2 id="develop-config-audio">输入硬件与监听设置</h2>{outputAction && <Action action={outputAction} />}</div>
        {inputFields && <div className="develop-config-fields develop-config-audio-fields">{inputFields}</div>}
      </section>}
      <div className="develop-config-section-actions">{settings.map(action => <Action key={action.label} action={action} />)}</div>
      {channels.length ? <section className="develop-config-section">
        <h2>通道设置</h2>
        <div className="develop-config-channel-rows">
          {channels.map((channel, index) => {
            const metadata = deviceChannels?.find(item => item.index === channel);
            const isVibration = vibration.includes(channel);
            return <div key={channel} className="develop-config-channel-row">
              <span className="develop-config-channel-label">
                <span>通道 {index + 1} · CH{channel + 1}{metadata?.workbench_label && `（${metadata.workbench_label}）`}</span>
                {metadata?.calibration_valid === false && <span className="channel-calibration-pill">待校准</span>}
                <span className={isVibration ? 'role-pill-vibration' : 'role-pill-acoustic'}>{isVibration ? '振动通道' : '声学通道'}</span>
                {isVibration && primary === channel && <span className="plc-tag">PLC 回传</span>}
              </span>
              <div className="record-actions">
                {onOpenChannelMetrics && <button type="button" className="secondary compact" disabled={saving || disabled}
                  onClick={() => onOpenChannelMetrics(channel)}>CH{channel + 1} 声学参数</button>}
                {onOpenChannelGolden && <button type="button" className="secondary compact" disabled={saving || disabled}
                  onClick={() => onOpenChannelGolden(channel)}>CH{channel + 1} 黄金样本</button>}
              </div>
            </div>;
          })}
        </div>
        <div className="record-actions">{channelSettings.map(action => <Action key={action.label} action={action} />)}</div>
      </section> : <p className="develop-config-input-empty">请先选择输入设备及录音通道</p>}
    </div>
    <div className="develop-config-save">
      {error ? <p className="statistics-error" role="alert">{error}</p> : editProblem && <p className="hardware-warning" role="status">{editProblem}</p>}
      {needsReadback && <button type="button" className="secondary" onClick={onReadback}>重新读取配置</button>}
      {dirty && !needsReadback && <button type="button" className="secondary" disabled={saving} onClick={onCancel}>取消更改</button>}
      {cleanAndEditable && !error && !editProblem && !needsReadback &&
        <span className="develop-config-save-hint">当前无未保存修改（弹窗设置已即时保存）</span>}
      <button type="submit" className="primary" disabled={disabled || saveBlocked || !dirty}
        title={cleanAndEditable ? '当前无未保存的页内修改；声学参数、黄金样本等弹窗设置已即时保存' : undefined}>
        {saving ? '正在保存…' : '保存配置'}
      </button>
    </div>
  </form>;
}
