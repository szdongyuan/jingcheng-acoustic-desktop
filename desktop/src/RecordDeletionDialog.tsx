import { useEffect, useRef, useState } from 'react';
import type { RecordDeletion } from './useRecordDeletion';

const resultLabels = { deleted: '已删除', failed: '删除失败', uncertain: '结果待核对' };

export function RecordDeletionDialog({ deletion }: { deletion: RecordDeletion }) {
  const [allowMissing, setAllowMissing] = useState(false);
  const closeButton = useRef<HTMLButtonElement>(null);
  useEffect(() => { closeButton.current?.focus(); }, []);

  const task = deletion.task;
  if (!task) return null;
  const opened = task.phase === 'preparing' || task.phase === 'prepared' || (task.phase === 'unknown' && !task.sent)
    || (task.withdrawal === 'available' && !task.poll);
  const working = task.phase === 'deleting' || (task.sent && task.poll);
  const ready = task.items?.filter(item => item.ready) ?? [];
  const missing = ready.filter(item => item.hasAudio === false).length;
  const prepared = task.phase === 'prepared';
  const finished = task.result;
  const checks = new Map(task.items?.map(item => [item.id, item]));
  const outcomes = new Map(finished?.items.map(item => [item.id, item]));
  const unfinished = new Set(finished?.notProcessed);
  const canConfirm = deletion.allowed && ready.length > 0 && (missing === 0 || allowMissing);

  return <div className="modal-backdrop">
    <section className="user-modal record-delete-modal" role="dialog" aria-modal="true" aria-labelledby="record-delete-title"
      onKeyDown={event => { if (event.key === 'Escape') deletion.close(); }}>
      <header className="modal-heading"><h2 id="record-delete-title">删除录音</h2></header>
      <div className="user-form">
        {task.phase === 'preparing' && <p role="status">正在核对所选录音…</p>}
        {working && <p role="status">{task.poll ? '正在核对删除进度…' : task.withdrawal === 'pending' ? '正在取消删除…' : '正在提交删除…'}</p>}
        {task.phase === 'failed' && <p role="status">{task.sent ? '删除失败' : '录音核对失败'}</p>}
        {task.phase === 'cancelled' && <p role="status">已取消删除。</p>}
        {task.message && <p className="statistics-error" role={working ? 'status' : 'alert'}>{task.message}</p>}
        {prepared && <p className="confirm-copy">{ready.length
          ? `将删除已核对的 ${ready.length} 条记录${missing ? `，其中 ${missing} 条缺少 WAV 文件` : '及其 WAV 文件'}。此操作不可撤销。`
          : '所选记录均未通过核对，请查看原因。'}</p>}
        {finished && <p role="status">已删除 {finished.items.filter(item => item.status === 'deleted').length} 条。
          {finished.stopped && ' 本次删除已停止。'}</p>}
        <div className="record-delete-rows"><table aria-label="删除记录明细">
          <thead><tr><th>录音记录</th><th>音频路径</th><th>核对和结果</th></tr></thead>
          <tbody>{task.records.map(row => {
            const check = checks.get(row.audio_data_id);
            const outcome = outcomes.get(row.audio_data_id);
            const state = outcome ? resultLabels[outcome.status] : unfinished.has(row.audio_data_id) ? '未处理'
              : check ? check.ready ? (check.hasAudio ? 'WAV 文件存在' : '仅删除入库记录（WAV 文件不存在）') : '未通过核对' : '等待核对';
            const detail = outcome?.issue || check?.issue;
            return <tr key={row.audio_data_id}>
              <td><strong>{row.audio_data_id}</strong>{row.record_date && <span className="cell-note">{row.record_date}</span>}
                {(row.product_model || row.barcode) && <span className="cell-note">{[row.product_model, row.barcode].filter(Boolean).join(' · ')}</span>}</td>
              <td>{row.file_path || '—'}</td><td>{state}{detail && <span className="cell-note">{detail}</span>}</td>
            </tr>;
          })}</tbody>
        </table></div>
        {prepared && missing > 0 && <label className="checkbox-label"><input type="checkbox" checked={allowMissing}
          disabled={!deletion.allowed} onChange={event => setAllowMissing(event.target.checked)} />确认仅删除缺失 WAV 的入库记录</label>}
        <div className="modal-actions">
          <button ref={closeButton} type="button" className="secondary" onClick={deletion.close}>{opened ? '取消' : working ? '隐藏' : '关闭'}</button>
          {task.phase === 'unknown' && <button type="button" className="secondary" disabled={task.poll} onClick={deletion.recheck}>核对删除状态</button>}
          {prepared && <button type="button" className="primary record-delete-confirm" disabled={!canConfirm} onClick={() => void deletion.confirm(allowMissing)}>确认删除</button>}
        </div>
      </div>
    </section>
  </div>;
}
