import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { invokePlcSettings } from './backend';
import { isPlcId } from './plcSettingsData';

const phaseLabels = {
  queued: '等待下发', writing: '正在下发', published: '限值已下发', no_offsets: '未配置限值地址',
  offline: 'PLC 未连接', failed: '限值下发失败', cancelled: '限值下发已取消',
  partial: '限值仅部分下发', uncertain: '限值下发结果待确认',
} as const;
type LimitJob = { requestId: string; plcId: string | null; phase: keyof typeof phaseLabels; acknowledged: number; detail: string | null; errorCode: string | null };
type LimitStatus = { requestId: string | null; job: LimitJob | null };

function parseStatus(raw: unknown, configId: string, requestId: string | null): LimitStatus | null {
  const value = dictionary(raw);
  if (!value || value.config_id !== configId) return null;
  if (value.job === null) return { requestId, job: null };
  const job = dictionary(value.job);
  if (!job || typeof job.request_id !== 'string' || !/^[0-9a-f]{32}$/.test(job.request_id)
    || (requestId !== null && job.request_id !== requestId) || (job.plc_id !== null && !isPlcId(job.plc_id))
    || typeof job.phase !== 'string' || !Object.hasOwn(phaseLabels, job.phase)
    || typeof job.acknowledged !== 'number' || !Number.isSafeInteger(job.acknowledged) || job.acknowledged < 0
    || (job.detail !== null && typeof job.detail !== 'string')
    || (job.error_code != null && typeof job.error_code !== 'string')) return null;
  return { requestId, job: { requestId: job.request_id, plcId: job.plc_id, phase: job.phase as LimitJob['phase'],
    acknowledged: job.acknowledged, detail: job.detail, errorCode: job.error_code ?? null } };
}

function activeJob(job: LimitJob | null | undefined) {
  return job?.phase === 'queued' || job?.phase === 'writing';
}

export function ConfigPlcLimitControls({ configId, revision, receipts, onBindingStale }: {
  configId: string;
  /** Only available for an editable, saved and still-selected binding. */
  revision: string | null;
  receipts: Map<string, string>;
  onBindingStale: () => void;
}) {
  const [requestId, setRequestId] = useState<string | null>(() => receipts.get(configId) ?? null);
  const [status, setStatus] = useState<LimitStatus | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [checking, setChecking] = useState(true);
  const [sending, setSending] = useState(false);
  const [readError, setReadError] = useState('');
  const [sendError, setSendError] = useState('');
  const inFlight = useRef<object | null>(null);
  useLayoutEffect(() => () => { inFlight.current = null; }, []);

  const finishManual = useCallback(({ requestId, job }: LimitStatus) => {
    if (!requestId || job?.requestId !== requestId || activeJob(job) || job.phase === 'uncertain'
      || receipts.get(configId) !== requestId) return;
    // Only the outstanding exact receipt may invalidate the binding. A
    // later inspection of the same terminal result must keep a fresh binding.
    receipts.delete(configId);
    if (job.phase === 'failed' && job.errorCode === 'STALE_CONFIG') onBindingStale();
  }, [configId, onBindingStale, receipts]);

  useEffect(() => {
    if (sending) return;
    let active = true;
    let timer: number | undefined;
    async function poll() {
      const params = requestId ? { config_id: configId, request_id: requestId } : { config_id: configId };
      const reply = await invokePlcSettings('plc.limit_status', params);
      if (!active) return;
      setChecking(false);
      const result = reply.ok ? parseStatus(reply.value, configId, requestId) : null;
      if (!result) {
        setReadError(reply.ok ? '后端未确认当前限值下发状态。' : reply.error.message);
        return;
      }
      setReadError('');
      setStatus(result);
      finishManual(result);
      if (activeJob(result.job)) {
        timer = window.setTimeout(() => void poll(), 400);
      }
    }
    setChecking(true);
    void poll();
    return () => { active = false; window.clearTimeout(timer); };
  }, [configId, finishManual, refresh, requestId, sending]);

  const current = status?.requestId === requestId ? status : null;
  const job = current?.job;
  const canSend = !!revision && !!current && !activeJob(job) && !checking && !sending && !readError;

  async function send() {
    if (!canSend || !revision || inFlight.current) return;
    const ticket = {};
    inFlight.current = ticket;
    const id = Array.from(window.crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join('');
    const previousReceipt = receipts.get(configId);
    receipts.set(configId, id);
    setSending(true);
    setSendError('');
    setReadError('');
    try {
      const reply = await invokePlcSettings('plc.sync_limits', { config_id: configId, revision, request_id: id });
      if (inFlight.current !== ticket) return;
      if (!reply.ok && !reply.error.requestMayHaveBeenSent && reply.error.code !== 'COMMIT_UNCERTAIN') {
        if (previousReceipt) receipts.set(configId, previousReceipt);
        else receipts.delete(configId);
        setSendError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG') onBindingStale();
        return;
      }
      const result = reply.ok ? parseStatus(reply.value, configId, id) : null;
      setRequestId(id);
      setStatus(result);
      if (result) finishManual(result);
    } finally {
      if (inFlight.current === ticket) {
        inFlight.current = null;
        setSending(false);
      }
    }
  }

  const statusLabel = sending ? '正在提交限值下发…' : job ? phaseLabels[job.phase]
    : readError ? '限值下发状态待核对' : !current || checking ? (requestId ? '正在核对原限值下发请求…' : '正在查询限值下发状态…')
    : requestId ? '未找到原下发回执，结果待确认' : '暂无限值下发记录';
  const showAcknowledged = job && (job.acknowledged > 0 || ['published', 'partial', 'uncertain'].includes(job.phase));
  return <section className="plc-link-controls" aria-label="PLC 限值下发">
    <p role="status" data-testid="plc-limit-status">{statusLabel}
      {job?.plcId && ` · PLC ${job.plcId}`}{showAcknowledged && ` · 已确认 ${job.acknowledged} 项`}{job?.detail && ` · ${job.detail}`}
    </p>
    {sendError && <p className="statistics-error" role="alert">{sendError}</p>}
    {readError && <p className="statistics-error" role="alert">{readError}</p>}
    <div className="record-actions">
      <button type="button" className="secondary compact" data-testid="plc-limit-sync" disabled={!canSend} onClick={() => void send()}>下发当前限值</button>
      <button type="button" className="secondary compact" data-testid="plc-limit-recheck" disabled={checking || sending}
        onClick={() => { setChecking(true); setRefresh(value => value + 1); }}>核对限值下发</button>
    </div>
  </section>;
}
