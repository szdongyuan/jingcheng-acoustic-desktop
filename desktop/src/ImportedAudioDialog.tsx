import { type FormEvent } from 'react';
import {
  importedFileDuration, validateImportedDraft, type ImportedAssignment,
} from './importedAudioData';
import type { TestConfigChoice } from './TestConfigSelector';
import type { useImportedAudio } from './useImportedAudio';

type ImportEditor = ReturnType<typeof useImportedAudio>;

function assignmentValue(assignment: ImportedAssignment) {
  return assignment.kind === 'config' ? `config:${assignment.config_channel}` : assignment.kind;
}

const durationFormat = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 6 });

export function ImportedAudioDialog({ editor, configs, available }: {
  editor: ImportEditor; configs: TestConfigChoice[]; available: boolean;
}) {
  const { dialog, operation, formError, chooseFile, chooseConfig, updateDraft } = editor;
  if (!dialog) return null;
  const { draft, reanalysis } = dialog;
  const busy = operation !== null;
  const canEdit = available && !busy;
  const validation = draft ? validateImportedDraft(draft) : '';
  const duration = draft ? importedFileDuration(draft.source) : 0;
  const clampsWindow = draft && !draft.frameRange
    && Number(draft.start) + Number(draft.duration) > duration + 2 * Number.EPSILON * duration;
  const usedChannels = new Map(draft?.assignments.flatMap(assignment => assignment.kind === 'config'
    ? [[assignment.config_channel, assignment.wav_channel] as const] : []));
  const configSelected = configs.some(config => config.config_id === dialog.configId);
  const canChooseFile = canEdit && configSelected && !reanalysis;
  const canSubmit = canEdit && Boolean(draft && !validation && (reanalysis || configSelected));

  function changeAssignment(wavChannel: number, value: string) {
    if (!draft || !canEdit) return;
    let assignment: ImportedAssignment;
    if (value === 'chart' || value === 'ignore') {
      assignment = { wav_channel: wavChannel, kind: value };
    } else {
      const configChannel = draft.source.selectedChannels.find(index => `config:${index}` === value);
      if (configChannel === undefined || (usedChannels.has(configChannel) && usedChannels.get(configChannel) !== wavChannel)) return;
      assignment = { wav_channel: wavChannel, kind: 'config', config_channel: configChannel };
    }
    updateDraft({ ...draft, assignments: draft.assignments.map(item => item.wav_channel === wavChannel ? assignment : item) });
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (canSubmit) void editor.analyze();
  }

  return <div className="modal-backdrop"><section className="user-modal imported-audio-modal" role="dialog" aria-modal="true" aria-labelledby="imported-audio-title">
    <header className="modal-heading"><h2 id="imported-audio-title">导入音频分析</h2>
      <button type="button" aria-label="关闭" disabled={busy} onClick={editor.closeDialog}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {formError && <p className="error-banner" role="alert">{formError}</p>}
      {reanalysis ? <dl className="imported-audio-meta"><dt>分析配置</dt><dd>{draft?.source.configName}</dd></dl>
        : <label htmlFor="imported-audio-config">分析配置
          <select id="imported-audio-config" aria-label="分析配置" disabled={!canEdit} value={dialog.configId} onChange={event => chooseConfig(event.target.value)}>
            <option value="">请选择配置</option>
            {configs.map(config => <option key={config.config_id} value={config.config_id}>{config.config_name}</option>)}
          </select></label>}
      {!reanalysis && <div className="record-actions"><button type="button" className="secondary" disabled={!canChooseFile} onClick={() => void chooseFile()}>
        {operation === 'choosing' ? '正在读取 WAV…' : '选择 WAV 文件'}</button></div>}
      {draft && <>
        <dl className="imported-audio-meta">
          <dt>WAV 文件</dt><dd>{draft.source.fileName}</dd>
          <dt>采样率</dt><dd>{draft.source.sampleRate} Hz</dd>
          <dt>通道数</dt><dd>{draft.source.wavChannels}</dd>
          <dt>文件时长</dt><dd>{durationFormat.format(duration)} s</dd>
        </dl>
        <div className="config-input-grid">
          <label>开始时间（秒）<input type="number" step="any" min={0} required disabled={!canEdit} value={draft.start}
            onChange={event => updateDraft({ ...draft, start: event.target.value, frameRange: undefined })} /></label>
          <label>分析时长（秒）<input type="number" step="any" min={0} required disabled={!canEdit} value={draft.duration}
            onChange={event => updateDraft({ ...draft, duration: event.target.value, frameRange: undefined })} /></label>
        </div>
        {validation ? <p className="hardware-warning" role="status">{validation}</p>
          : clampsWindow &&
            <p className="hardware-warning" role="status">分析区间超出文件末尾，将截到 WAV 结束位置。</p>}
        <label className="checkbox-label"><input type="checkbox" disabled={!canEdit} checked={draft.useCalibration}
          onChange={event => updateDraft({ ...draft, useCalibration: event.target.checked })} />应用配置校准</label>
        <fieldset className="imported-audio-mapping">
          <legend>通道映射</legend>
          {draft.assignments.map(assignment => {
            const label = `WAV 通道 ${assignment.wav_channel + 1} 用途`;
            return <label key={assignment.wav_channel}>{label}
              <select aria-label={label} value={assignmentValue(assignment)} disabled={!canEdit}
                onChange={event => changeAssignment(assignment.wav_channel, event.target.value)}>
                {draft.source.selectedChannels.map(channel => <option key={channel} value={`config:${channel}`}
                  disabled={usedChannels.has(channel) && usedChannels.get(channel) !== assignment.wav_channel}>映射到 CH{channel + 1}</option>)}
                <option value="chart">仅图表</option><option value="ignore">忽略</option>
              </select>
            </label>;
          })}
        </fieldset>
      </>}
      <div className="modal-actions">
        <button type="button" className="secondary" onClick={editor.closeDialog} disabled={busy}>取消</button>
        <button type="submit" className="primary" disabled={!canSubmit}>{operation === 'starting' ? '正在准备分析…' : '开始分析'}</button>
      </div>
    </form>
  </section></div>;
}
