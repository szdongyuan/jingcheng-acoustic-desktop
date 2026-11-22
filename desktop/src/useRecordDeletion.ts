import { useCallback, useEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { invokeRecordDeletion } from './backend';

export type RecordSnapshot = {
  audio_data_id: string;
  file_path: string;
  sample_rate: number;
  record_date: string | null;
  product_model: string | null;
  barcode: string | null;
  labels: string | null;
  label_source: string | null;
  analyse_config: string | null;
};

type DeletePhase = 'preparing' | 'prepared' | 'deleting' | 'complete' | 'failed' | 'cancelled' | 'unknown';
type DeleteItem = { id: string; ready: boolean; hasAudio: boolean | null; issue: string };
type ItemResult = { id: string; status: 'deleted' | 'failed' | 'uncertain'; issue: string };
type DeleteResult = { items: ItemResult[]; stopped: boolean; notProcessed: string[] };
type DeleteTask = {
  owner: object;
  requestId: string;
  records: RecordSnapshot[];
  phase: DeletePhase;
  items: DeleteItem[] | null;
  result: DeleteResult | null;
  message: string;
  sent: boolean;
  poll: boolean;
  withdrawal: 'available' | 'pending' | null;
};

function issueOf(raw: Record<string, unknown>) {
  return typeof raw.message === 'string' && raw.message ? raw.message : typeof raw.code === 'string' ? raw.code : '';
}

function exactSnapshot(row: RecordSnapshot): RecordSnapshot | null {
  if (typeof row.audio_data_id !== 'string' || !row.audio_data_id || typeof row.file_path !== 'string'
    || !Number.isSafeInteger(row.sample_rate)
    || ![row.record_date, row.product_model, row.barcode, row.labels, row.label_source, row.analyse_config]
      .every(value => value === null || typeof value === 'string')) return null;
  const { audio_data_id, file_path, sample_rate, record_date, product_model, barcode, labels, label_source, analyse_config } = row;
  return { audio_data_id, file_path, sample_rate, record_date, product_model, barcode, labels, label_source, analyse_config };
}

function preparedItems(raw: unknown, records: RecordSnapshot[]): DeleteItem[] | null {
  if (!Array.isArray(raw) || raw.length !== records.length) return null;
  const paths = new Map(records.map(record => [record.audio_data_id, record.file_path]));
  const items: DeleteItem[] = [];
  for (const value of raw) {
    const item = dictionary(value);
    if (!item) return null;
    const { audio_data_id: id, file_path: path, ready, has_audio_file: hasAudio } = item;
    if (typeof id !== 'string' || !paths.has(id) || path !== paths.get(id) || typeof ready !== 'boolean'
      || (typeof hasAudio !== 'boolean' && (hasAudio !== null || ready))) return null;
    paths.delete(id);
    items.push({ id, ready, hasAudio, issue: issueOf(item) });
  }
  return items;
}

function deleteResult(raw: unknown, prepared: DeleteItem[]): DeleteResult | null {
  const result = dictionary(raw);
  if (!result || !Array.isArray(result.results) || !Array.isArray(result.not_processed) || typeof result.stopped !== 'boolean') return null;
  const ready = new Set(prepared.filter(item => item.ready).map(item => item.id));
  const items: ItemResult[] = [];
  for (const rawItem of result.results) {
    const item = dictionary(rawItem);
    const id = item?.audio_data_id;
    const status = item?.status;
    if (!item || typeof id !== 'string' || !ready.delete(id) || (status !== 'deleted' && status !== 'failed' && status !== 'uncertain')) return null;
    items.push({ id, status, issue: issueOf(item) });
  }
  const notProcessed: string[] = [];
  for (const id of result.not_processed) {
    if (typeof id !== 'string' || !ready.delete(id)) return null;
    notProcessed.push(id);
  }
  return ready.size === 0 ? { items, notProcessed, stopped: result.stopped } : null;
}

function mergeStatus(task: DeleteTask, raw: unknown, readback = false): DeleteTask | null {
  const value = dictionary(raw);
  if (!value || value.request_id !== task.requestId) return null;
  const { phase } = value;
  if (phase !== 'preparing' && phase !== 'prepared' && phase !== 'deleting' && phase !== 'complete' && phase !== 'failed' && phase !== 'cancelled') return null;
  if ((phase === 'deleting' || phase === 'complete') && !task.sent) return null;
  if (phase === 'preparing' && task.sent) return null;
  if (phase === 'failed' && task.sent && (value.code === 'COMMIT_UNCERTAIN' || value.code === 'RECOVERY_REQUIRED')) {
    return { ...task, phase: 'unknown', message: issueOf(value), poll: false, withdrawal: null };
  }
  const items = value.items === undefined ? task.items : preparedItems(value.items, task.records);
  if ((!items && value.items !== undefined) || (phase === 'prepared' && !items)) return null;
  if (phase === 'prepared' && task.sent) {
    if (!readback) return null;
    return { ...task, phase: 'unknown', items, message: '核对时删除尚未开始。可以取消本次任务。', poll: false, withdrawal: 'available' };
  }
  const result = phase === 'complete' && items ? deleteResult(value.result, items) : null;
  if (phase === 'complete' && !result) return null;
  return { ...task, phase, items, result, message: issueOf(value), poll: phase === 'preparing' || phase === 'deleting',
    withdrawal: phase === 'deleting' && task.withdrawal ? 'pending' : null };
}

function taskActive(task: DeleteTask | null) {
  return !!task && (['preparing', 'prepared', 'deleting'].includes(task.phase) || task.poll || task.withdrawal !== null);
}

function cancel(requestId: string) {
  void invokeRecordDeletion('records.delete_cancel', { request_id: requestId });
}

export function useRecordDeletion(owner: object | null, supported: boolean, allowed: boolean) {
  const [task, setTask] = useState<DeleteTask | null>(null);
  const [open, setOpen] = useState(false);
  const [error, setError] = useState('');
  const [revision, setRevision] = useState(0);
  const current = useRef<DeleteTask | null>(null);
  const ownerRef = useRef(owner);
  const active = task?.owner === owner ? task : null;
  const visible = open && active !== null;

  const publish = useCallback((next: DeleteTask | null) => {
    const previous = current.current;
    current.current = next;
    setTask(next);
    if (next?.phase === 'cancelled' && previous?.withdrawal) setOpen(false);
    if (!next?.sent) return;
    const changed = next.result?.items.some(item => item.status === 'deleted' || item.status === 'uncertain');
    const unknown = next.phase === 'unknown' && next.withdrawal !== 'available' && !next.poll && (previous?.phase !== 'unknown' || previous.poll);
    if ((changed && previous?.phase !== 'complete') || unknown) setRevision(value => value + 1);
  }, []);

  useEffect(() => {
    ownerRef.current = owner;
    setOpen(false);
    setError('');
    return () => { ownerRef.current = null; current.current = null; };
  }, [owner]);

  const pollId = active?.poll ? active.requestId : null;
  useEffect(() => {
    if (!pollId) return;
    let running = true;
    let timer: number | undefined;
    let busyReads = 0;
    async function read() {
      const reply = await invokeRecordDeletion('records.delete_status', { request_id: pollId });
      const waiting = current.current;
      if (!running || !waiting || waiting.requestId !== pollId || !waiting.poll) return;
      if (!reply.ok && reply.error.code === 'BACKEND_BUSY' && busyReads++ < 4) {
        timer = window.setTimeout(read, 300);
        return;
      }
      const next = reply.ok ? mergeStatus(waiting, reply.value, true) : null;
      if (next) {
        busyReads = 0;
        publish(next);
        if (next.poll) timer = window.setTimeout(read, 300);
      } else {
        const withdrawal = waiting.withdrawal && (reply.ok || reply.error.code !== 'STALE_DELETE_REQUEST') ? 'pending' : null;
        publish({ ...waiting, phase: 'unknown', message: reply.ok ? '无法核对当前删除任务的回执。' : reply.error.message, poll: false, withdrawal });
      }
    }
    void read();
    return () => { running = false; window.clearTimeout(timer); };
  }, [pollId, publish]);

  const busy = taskActive(active);

  async function prepare(rows: RecordSnapshot[]) {
    if (!owner || !allowed || visible || taskActive(current.current)) return;
    const records = rows.map(exactSnapshot);
    if (!records.length || records.some(record => !record) || new Set(rows.map(row => row.audio_data_id)).size !== rows.length) {
      setError('所选记录的字段不完整或记录 ID 重复，请刷新记录后重新选择。');
      return;
    }
    setError('');
    const requestId = Array.from(window.crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join('');
    const pending: DeleteTask = { owner, requestId, records: records as RecordSnapshot[], phase: 'preparing', items: null,
      result: null, message: '', sent: false, poll: false, withdrawal: null };
    publish(pending);
    setOpen(true);
    const reply = await invokeRecordDeletion('records.delete_prepare', { request_id: requestId, records: pending.records });
    if (current.current !== pending) {
      if (ownerRef.current === owner && (reply.ok || reply.error.requestMayHaveBeenSent)) cancel(requestId);
      return;
    }
    const next = reply.ok ? mergeStatus(pending, reply.value) : null;
    if (next && (next.phase !== 'failed' || next.message)) publish(next);
    else if (!reply.ok && !reply.error.requestMayHaveBeenSent) publish({ ...pending, phase: 'failed', message: reply.error.message });
    else publish({ ...pending, message: '正在核对删除准备状态…', poll: true });
  }

  async function confirm(allowMissing: boolean) {
    const prepared = current.current;
    if (!allowed || !prepared || prepared.owner !== owner || prepared.phase !== 'prepared' || prepared.sent) return;
    const ready = prepared.items?.filter(item => item.ready) ?? [];
    const missing = ready.some(item => item.hasAudio === false);
    if (!ready.length || (missing && !allowMissing)) return;
    const pending: DeleteTask = { ...prepared, phase: 'deleting', sent: true, message: '', poll: false };
    publish(pending);
    const reply = await invokeRecordDeletion('records.delete', {
      request_id: pending.requestId, confirmed: true, ...(missing && { allow_missing_wav: true }),
    });
    if (current.current !== pending) return;
    const next = reply.ok ? mergeStatus(pending, reply.value) : null;
    if (next && (next.phase !== 'failed' || next.message)) publish(next);
    else if (!reply.ok && !reply.error.requestMayHaveBeenSent && reply.error.code !== 'COMMIT_UNCERTAIN' && reply.error.code !== 'RECOVERY_REQUIRED') {
      cancel(pending.requestId);
      publish({ ...pending, phase: 'failed', message: reply.error.message });
    } else publish({ ...pending, message: '正在核对删除回执…', poll: true });
  }

  async function withdraw(prepared: DeleteTask) {
    const pending: DeleteTask = { ...prepared, phase: 'deleting', withdrawal: 'pending', message: '', poll: false };
    publish(pending);
    const reply = await invokeRecordDeletion('records.delete_cancel', { request_id: pending.requestId });
    if (current.current !== pending) return;
    const next = reply.ok ? mergeStatus(pending, reply.value) : null;
    if (next && (next.phase !== 'failed' || next.message)) publish(next);
    else publish({ ...pending, message: reply.ok || reply.error.code !== 'DELETE_IN_PROGRESS' ? '正在核对取消回执…' : reply.error.message, poll: true });
  }

  function close() {
    const pending = current.current;
    if (pending?.withdrawal === 'available' && !pending.poll) {
      void withdraw(pending);
      return;
    }
    setOpen(false);
    if (!pending || pending.sent || !['preparing', 'prepared', 'unknown'].includes(pending.phase)) return;
    publish(null);
    cancel(pending.requestId);
  }

  function recheck() {
    const waiting = current.current;
    if (waiting?.phase === 'unknown' && !waiting.poll) publish({ ...waiting, poll: true });
  }

  return { supported, allowed, task: active, visible, busy, error, revision, prepare, confirm, close, recheck,
    show: () => { if (active) setOpen(true); } };
}

export type RecordDeletion = ReturnType<typeof useRecordDeletion>;
