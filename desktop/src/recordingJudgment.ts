import { useCallback, useEffect, useRef, useState } from 'react';
import { invokeJudgment } from './backend';

export type ManualLabel = 'OK' | 'NG';
export type StoredJudgment = { label: string | null; source: string | null };
type JudgmentState = {
  phase: 'checking' | 'ready' | 'saving' | 'unknown' | 'unavailable';
  value: StoredJudgment | null;
  requested?: ManualLabel;
  confirmation?: StoredJudgment;
  detail?: string;
};
type Operation = { jobId: string; audioId: string; state: JudgmentState };

function parseJudgment(raw: unknown, operation: Operation): StoredJudgment | null {
  if (raw === null || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const { job_id, audio_data_id, label, label_source } = raw as Record<string, unknown>;
  if (job_id !== operation.jobId || audio_data_id !== operation.audioId
    || (label !== null && typeof label !== 'string')
    || (label_source !== null && typeof label_source !== 'string')) return null;
  return { label, source: label_source };
}

function savedAs(value: StoredJudgment, label: ManualLabel | undefined) {
  return label !== undefined && value.label === label && value.source === 'manual';
}

export function describeJudgment(value: StoredJudgment | null, pending = false): string {
  if (!value) return pending ? '判定状态待核对' : '待判定';
  if (value.label === null || value.label === '') return '待判定';
  if (value.label !== 'OK' && value.label !== 'NG') return `原标签 ${value.label}`;
  const result = value.label === 'OK' ? '合格（OK）' : '不合格（NG）';
  if (value.source === 'manual') return `人工${result}`;
  if (value.source === 'auto') return `自动${result}`;
  return `${result} · 来源未确认`;
}

export function useRecordingJudgment(jobId: string | null, audioId: string | null, enabled: boolean) {
  const active = useRef<Operation | null>(null);
  const [snapshot, setSnapshot] = useState<{ operation: Operation; state: JudgmentState } | null>(null);

  const publish = useCallback((operation: Operation, state: JudgmentState) => {
    if (active.current !== operation) return;
    operation.state = state;
    setSnapshot({ operation, state });
  }, []);

  const read = useCallback(async (operation: Operation) => {
    const { requested } = operation.state;
    const reply = await invokeJudgment('test.judgment_status', { job_id: operation.jobId });
    const value = reply.ok ? parseJudgment(reply.value, operation) : null;
    if (!value) {
      const detail = reply.ok ? '后端未确认此录音的判定状态。' : reply.error.message;
      publish(operation, { phase: requested ? 'unknown' : 'unavailable', value: null, requested, detail });
      return;
    }
    if (savedAs(value, requested)) {
      publish(operation, { phase: 'ready', value, confirmation: value });
    } else {
      publish(operation, { phase: 'ready', value, detail: requested ? '已核对数据库，本次请求的人工判定未见保存。' : undefined });
    }
  }, [publish]);

  useEffect(() => {
    if (!enabled || !jobId || !audioId) return;
    const operation: Operation = { jobId, audioId, state: { phase: 'checking', value: null } };
    active.current = operation;
    publish(operation, operation.state);
    void read(operation);
    return () => { active.current = null; };
  }, [enabled, jobId, audioId, publish, read]);

  const refresh = () => {
    const operation = active.current;
    if (!enabled || !operation || operation.jobId !== jobId || operation.audioId !== audioId) return;
    if (operation.state.phase !== 'unavailable' && operation.state.phase !== 'unknown') return;
    publish(operation, { ...operation.state, phase: 'checking' });
    void read(operation);
  };

  const submit = async (label: ManualLabel) => {
    const operation = active.current;
    if (!enabled || !operation || operation.jobId !== jobId || operation.audioId !== audioId) return;
    const previous = operation.state;
    if (previous.phase !== 'ready' || !previous.value || savedAs(previous.value, label)) return;
    publish(operation, { phase: 'saving', value: previous.value });
    const reply = await invokeJudgment('test.judge_manual', { job_id: operation.jobId, label });
    if (!reply.ok && !reply.error.requestMayHaveBeenSent && reply.error.code !== 'JUDGMENT_OUTCOME_UNKNOWN') {
      publish(operation, { phase: 'ready', value: previous.value, detail: reply.error.message });
      return;
    }
    const value = reply.ok ? parseJudgment(reply.value, operation) : null;
    if (value && savedAs(value, label)) {
      publish(operation, { phase: 'ready', value, confirmation: value });
    } else {
      const detail = reply.ok ? '后端未确认请求的人工判定。' : reply.error.message;
      publish(operation, { phase: 'unknown', value: null, requested: label, detail });
    }
  };

  const state = enabled && snapshot?.operation.jobId === jobId && snapshot.operation.audioId === audioId ? snapshot.state : null;
  return { state, refresh, submit };
}
