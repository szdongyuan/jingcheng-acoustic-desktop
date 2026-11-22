import { useEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { errorMessage, invoke } from './backend';
import { isRecoveryRequestId } from './importedAudioData';

type RecoveryLookup = { request_id: string } & (
  | { found: false; detail?: string }
  | {
    found: true;
    phase: string;
    expected_frames: string;
    durable_frames: string;
    header_durable: boolean;
    audio_complete: boolean;
    manifest_path: string;
    wav_path: string;
    failure: string | null;
    wav_verified: boolean;
    prefix_wav_verified?: boolean;
    prefix_sha256?: string | null;
    metadata_state?: string;
    review_available?: boolean;
  }
);

type PcmFileEvidence = {
  sample_rate: number;
  source_channels: number[];
  payload_sha256: string;
  archive_path: string;
  sync_confirmed: boolean;
};

type PcmEvidence = PcmFileEvidence & {
  start_frame: string;
  end_frame: string;
  frames: string;
};

const pcmLookupMethods = {
  live: 'capture.live_recovery_lookup',
  raw: 'capture.raw_recovery_lookup',
  projected: 'capture.projected_recovery_lookup',
} as const;
type PcmKind = keyof typeof pcmLookupMethods;
type PcmLookup =
  | { kind: PcmKind; found: false }
  | { kind: 'live'; found: true; evidence: PcmEvidence & { durable_frames: string } }
  | { kind: 'projected'; found: true; evidence: PcmFileEvidence & { block_count: number; total_samples: string } }
  | { kind: 'raw'; found: true; evidence: PcmEvidence & {
      accepted_through: string;
      block_count: number;
      commit_states: { committed: number; not_committed: number; unknown: number };
    } };

type RecoveryCandidate = { request_id: string; config_name: string; record_date: string; durable_frames: string; sample_rate: number };
type RecoveryPage = { cursor: string | null; items: RecoveryCandidate[]; next: string | null };
type PendingRecoveryCandidate = {
  request_id: string;
  reserved_at: string | null;
  state: 'unchecked' | 'legacy_conflict' | 'commit_conflict' | 'commit_unverified';
};
type PendingRecoveryPage = {
  cursor: string | null;
  indexState: 'ready' | 'legacy_only' | 'absent';
  items: PendingRecoveryCandidate[];
  next: string | null;
};

const phaseLabels = new Map([
  ['prepared', '已预留'],
  ['capturing', '录音检查点'],
  ['partial', '部分录音保留'],
  ['audio_durable', '目标音频已同步'],
  ['envelope_durable', '候选窗口已同步'],
  ['metadata_committed', '清单已记录入库'],
]);

const metadataLabels = new Map([
  ['no_row', '当前未找到对应业务记录'],
  ['unattributed_match', '业务记录一致，提交来源未确认'],
  ['unattributed_conflict', '业务记录存在冲突，提交来源未确认'],
  ['committed_present', '提交凭证匹配，业务记录一致'],
  ['committed_missing', '已有提交凭证，当前业务记录缺失'],
  ['committed_conflict', '已有提交凭证，当前业务记录存在冲突'],
  ['witness_mismatch', '提交凭证与录音证据不匹配'],
]);

const pendingIndexLabels: Record<PendingRecoveryCandidate['state'], string> = {
  unchecked: '尚未核对',
  legacy_conflict: '旧版预留冲突',
  commit_conflict: '提交凭证冲突',
  commit_unverified: '已有提交凭证，尚未核对',
};

const exactFrameCount = /^\d{1,20}$/;

function readPcmLookup(kind: PcmKind, raw: unknown, requestId: string): PcmLookup | null {
  const row = dictionary(raw);
  if (row?.request_id !== requestId || typeof row.found !== 'boolean') return null;
  if (!row.found) return { kind, found: false };
  const evidence = dictionary(row.evidence);
  if (!evidence || evidence.request_id !== requestId) return null;
  const { sample_rate, source_channels, payload_sha256, archive_path, sync_confirmed } = evidence;
  if (typeof sample_rate !== 'number' || !Number.isSafeInteger(sample_rate) || sample_rate <= 0
    || !Array.isArray(source_channels) || source_channels.length === 0 || source_channels.length > 65535
    || source_channels.some(channel => !Number.isSafeInteger(channel) || channel < 0 || channel > 65535)
    || typeof payload_sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(payload_sha256)
    || typeof archive_path !== 'string' || !archive_path
    || typeof sync_confirmed !== 'boolean') return null;
  const file = { sample_rate, source_channels, payload_sha256, archive_path, sync_confirmed };
  if (kind === 'projected') {
    const { block_count, total_samples } = evidence;
    if (typeof block_count !== 'number' || !Number.isSafeInteger(block_count) || block_count <= 0
      || typeof total_samples !== 'string' || !exactFrameCount.test(total_samples)
      || BigInt(total_samples) === 0n) return null;
    return { kind, found: true, evidence: { ...file, block_count, total_samples } };
  }
  const { start_frame, end_frame, frames } = evidence;
  if (typeof start_frame !== 'string' || !exactFrameCount.test(start_frame)
    || typeof end_frame !== 'string' || !exactFrameCount.test(end_frame)
    || typeof frames !== 'string' || !exactFrameCount.test(frames)
    || BigInt(frames) === 0n || BigInt(start_frame) + BigInt(frames) > BigInt(end_frame)) return null;
  const common = { ...file, start_frame, end_frame, frames };
  if (kind === 'live') {
    const { durable_frames } = evidence;
    if (typeof durable_frames !== 'string' || !exactFrameCount.test(durable_frames)
      || BigInt(start_frame) + BigInt(frames) !== BigInt(end_frame)) return null;
    return { kind, found: true, evidence: { ...common, durable_frames } };
  }
  const { accepted_through, block_count } = evidence;
  const states = dictionary(evidence.commit_states);
  const count = (value: unknown): value is number =>
    typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 && value <= 8192;
  if (typeof accepted_through !== 'string' || !exactFrameCount.test(accepted_through)
    || BigInt(accepted_through) < BigInt(end_frame) || !count(block_count) || block_count === 0
    || source_channels.some((channel, index) => channel !== index)
    || !states || !count(states.committed) || !count(states.not_committed) || !count(states.unknown)
    || states.committed + states.not_committed + states.unknown !== block_count) return null;
  const { committed, not_committed, unknown } = states;
  return { kind, found: true, evidence: { ...common, accepted_through, block_count,
    commit_states: { committed, not_committed, unknown } } };
}

function readRecoveryPage(raw: unknown, cursor: string | null): RecoveryPage | null {
  const data = dictionary(raw);
  if (!data || !Array.isArray(data.items) || data.items.length > 200) return null;
  const next = data.next_cursor;
  if (next !== null && (typeof next !== 'string' || !next.length || next.length > 1024 || next === cursor)) return null;
  const items: RecoveryCandidate[] = [];
  const seen = new Set<string>();
  for (const value of data.items) {
    const row = dictionary(value);
    if (!row) return null;
    const { request_id, config_name, record_date, durable_frames, sample_rate } = row;
    if (!isRecoveryRequestId(request_id) || seen.has(request_id) || typeof config_name !== 'string' || typeof record_date !== 'string'
      || typeof durable_frames !== 'string' || !exactFrameCount.test(durable_frames) || BigInt(durable_frames) === 0n
      || typeof sample_rate !== 'number' || !Number.isSafeInteger(sample_rate) || sample_rate < 1 || sample_rate > 0xffff_ffff) return null;
    seen.add(request_id);
    items.push({ request_id, config_name, record_date, durable_frames, sample_rate });
  }
  return { cursor, items, next };
}

function readPendingRecoveryPage(raw: unknown, cursor: string | null): PendingRecoveryPage | null {
  const data = dictionary(raw);
  if (!data || !Array.isArray(data.items) || data.items.length > 200
    || (data.index_state !== 'ready' && data.index_state !== 'legacy_only' && data.index_state !== 'absent')) return null;
  const next = data.next_cursor;
  if (next !== null && (typeof next !== 'string' || !next.length || next.length > 1024 || next === cursor)) return null;
  const items: PendingRecoveryCandidate[] = [];
  const seen = new Set<string>();
  for (const value of data.items) {
    const row = dictionary(value);
    if (!row || !isRecoveryRequestId(row.request_id) || seen.has(row.request_id)
      || (row.reserved_at !== null && (typeof row.reserved_at !== 'string' || row.reserved_at.length > 128))
      || (row.state !== 'unchecked' && row.state !== 'legacy_conflict' && row.state !== 'commit_conflict'
        && row.state !== 'commit_unverified')) return null;
    seen.add(row.request_id);
    items.push({ request_id: row.request_id, reserved_at: row.reserved_at, state: row.state });
  }
  return { cursor, indexState: data.index_state, items, next };
}

function localReservationTime(value: string | null): string {
  if (value === null) return '—';
  const time = new Date(`${value.replace(' ', 'T')}Z`);
  return Number.isNaN(time.getTime()) ? '—' : time.toLocaleString('zh-CN', { hourCycle: 'h23' });
}

export function RecordingRecoveryDialog({ onClose, recoveredAvailable = false, onOpenRecovered,
  pendingRecoverySupported = false, pendingRecoveryAvailable = false }: {
  onClose: () => void; recoveredAvailable?: boolean; onOpenRecovered?: (requestId: string) => boolean;
  pendingRecoverySupported?: boolean; pendingRecoveryAvailable?: boolean;
}) {
  const [draft, setDraft] = useState('');
  const [verifyWav, setVerifyWav] = useState(false);
  const [result, setResult] = useState<RecoveryLookup | null>(null);
  const [error, setError] = useState('');
  const [pcm, setPcm] = useState<PcmLookup | null>(null);
  const [pcmError, setPcmError] = useState('');
  const [exporting, setExporting] = useState(false);
  const [exportMessage, setExportMessage] = useState('');
  const [exportError, setExportError] = useState('');
  const [busy, setBusy] = useState(false);
  const [page, setPage] = useState<RecoveryPage | null>(null);
  const [pageBusy, setPageBusy] = useState(false);
  const [pageError, setPageError] = useState('');
  const [pendingRecoveryPage, setPendingRecoveryPage] = useState<PendingRecoveryPage | null>(null);
  const [pendingRecoveryBusy, setPendingRecoveryBusy] = useState(false);
  const [pendingRecoveryError, setPendingRecoveryError] = useState('');
  const [includeCommitted, setIncludeCommitted] = useState(false);
  // The backend serializes all recovery reads and prefix copies through one
  // worker; one synchronous ref prevents clicks in different sections from
  // submitting competing work before React has rendered the busy state.
  const pending = useRef<symbol | null>(null);
  const pageEpoch = useRef(0);
  const pendingRecoveryEpoch = useRef(0);
  const lookupOrigin = useRef<'manual' | 'pending'>('manual');
  const resultPanel = useRef<HTMLDivElement>(null);
  const errorPanel = useRef<HTMLParagraphElement>(null);
  const requestId = draft.trim();
  const canQuery = isRecoveryRequestId(requestId);
  const prefix = result?.found && result.prefix_sha256 && /^[a-f0-9]{64}$/.test(result.prefix_sha256) ? result : null;
  const verifiedWavLabel = result?.found && result.durable_frames === '0'
    ? '原文件和空 WAV 文件头通过核验'
    : '原文件、文件头和已同步前缀通过核验';
  const noWavVerification = verifyWav ? '核验结果未确认' : '本次未核验';
  const queryBusy = busy || pageBusy || pendingRecoveryBusy || exporting;
  useEffect(() => () => { pending.current = null; }, []);
  useEffect(() => {
    pageEpoch.current += 1;
    if (!recoveredAvailable) { setPage(null); setPageError(''); }
  }, [recoveredAvailable]);
  useEffect(() => {
    pendingRecoveryEpoch.current += 1;
    if (!pendingRecoverySupported || !pendingRecoveryAvailable) {
      setPendingRecoveryPage(null);
      setPendingRecoveryError('');
      if (lookupOrigin.current === 'pending') {
        lookupOrigin.current = 'manual';
        setResult(null); setError(''); setExportMessage(''); setExportError('');
      }
    }
  }, [pendingRecoverySupported, pendingRecoveryAvailable]);
  useEffect(() => {
    if (lookupOrigin.current === 'pending') {
      if (result) resultPanel.current?.focus();
      else if (error) errorPanel.current?.focus();
    }
  }, [result, error]);

  function clearResult() {
    setResult(null);
    setError('');
    setPcm(null);
    setPcmError('');
    setExportMessage('');
    setExportError('');
  }

  async function lookupPcm(kind: PcmKind) {
    if (pending.current || !canQuery) return;
    const ticket = Symbol();
    pending.current = ticket;
    setPcm(null);
    setPcmError('');
    setBusy(true);
    try {
      const raw = await invoke(pcmLookupMethods[kind], { request_id: requestId });
      if (pending.current !== ticket) return;
      const reply = readPcmLookup(kind, raw, requestId);
      if (!reply) throw new Error('后端返回了无效的保全样本核验结果。');
      setPcm(reply);
    } catch (err) {
      if (pending.current === ticket) setPcmError(errorMessage(err));
    } finally {
      if (pending.current === ticket) {
        pending.current = null;
        setBusy(false);
      }
    }
  }

  function close() {
    pending.current = null;
    onClose();
  }

  async function loadPage(cursor: string | null) {
    if (!onOpenRecovered || !recoveredAvailable || pending.current) return;
    const ticket = Symbol();
    const epoch = pageEpoch.current;
    pending.current = ticket;
    setPageBusy(true); setPageError('');
    try {
      const reply = await invoke('capture.partial_recovery_page', { cursor });
      if (pending.current !== ticket || pageEpoch.current !== epoch) return;
      const next = readRecoveryPage(reply, cursor);
      if (!next) throw new Error('无法确认早停录音列表。');
      setPage(next);
    } catch (err) {
      if (pending.current === ticket && pageEpoch.current === epoch) setPageError(errorMessage(err));
    } finally {
      if (pending.current === ticket) {
        pending.current = null;
        setPageBusy(false);
      }
    }
  }

  async function loadPendingRecoveryPage(cursor: string | null, includingCommitted = includeCommitted) {
    if (!pendingRecoverySupported || !pendingRecoveryAvailable || pending.current) return;
    const ticket = Symbol();
    const epoch = pendingRecoveryEpoch.current;
    pending.current = ticket;
    setPendingRecoveryBusy(true); setPendingRecoveryError('');
    try {
      const reply = await invoke('capture.pending_recovery_page', { cursor, include_committed: includingCommitted });
      if (pending.current !== ticket || pendingRecoveryEpoch.current !== epoch) return;
      const next = readPendingRecoveryPage(reply, cursor);
      if (!next) throw new Error('无法确认中断录音列表。');
      setPendingRecoveryPage(next);
    } catch (err) {
      if (pending.current === ticket && pendingRecoveryEpoch.current === epoch) setPendingRecoveryError(errorMessage(err));
    } finally {
      if (pending.current === ticket) {
        pending.current = null;
        setPendingRecoveryBusy(false);
      }
    }
  }

  function open(requestId: string) {
    if (!onOpenRecovered || !recoveredAvailable || pending.current) return;
    if (onOpenRecovered(requestId)) close();
    else setPageError('当前录音状态暂时无法开始复核。');
  }

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (pending.current || !canQuery) return;
    lookupOrigin.current = 'manual';
    await lookup(requestId, verifyWav);
  }

  async function lookup(requestId: string, verify: boolean, pendingEpoch?: number) {
    if (pending.current || !isRecoveryRequestId(requestId)) return;
    const lookup = Symbol();
    pending.current = lookup;
    const current = () => pending.current === lookup
      && (pendingEpoch === undefined || pendingRecoveryEpoch.current === pendingEpoch);
    clearResult();
    setBusy(true);
    try {
      const response = await invoke<RecoveryLookup>('capture.recovery_lookup', { request_id: requestId, verify_wav: verify });
      if (!current()) return;
      if (response?.request_id !== requestId || typeof response.found !== 'boolean'
        || (response.found && (typeof response.phase !== 'string' || !response.phase
          || typeof response.durable_frames !== 'string' || !exactFrameCount.test(response.durable_frames)
          || typeof response.expected_frames !== 'string' || !exactFrameCount.test(response.expected_frames)))) {
        throw new Error('后端返回了无效的录音核验结果。');
      }
      setResult(response);
    } catch (err) {
      if (current()) setError(errorMessage(err));
    } finally {
      if (pending.current === lookup) {
        pending.current = null;
        setBusy(false);
      }
    }
  }

  function inspectPending(requestId: string) {
    if (!pendingRecoverySupported || !pendingRecoveryAvailable || pending.current) return;
    lookupOrigin.current = 'pending';
    setDraft(requestId);
    setVerifyWav(false);
    void lookup(requestId, false, pendingRecoveryEpoch.current);
  }

  async function savePrefix() {
    if (!prefix?.prefix_sha256 || pending.current) return;
    const ticket = Symbol();
    pending.current = ticket;
    setExporting(true);
    setExportMessage('');
    setExportError('');
    try {
      const reply = dictionary(await invoke('capture.prefix_export', {
        request_id: prefix.request_id,
        durable_frames: prefix.durable_frames,
        sha256: prefix.prefix_sha256,
      }));
      if (pending.current !== ticket || reply?.cancelled === true) return;
      if (reply?.cancelled !== false || typeof reply.target_path !== 'string' || !reply.target_path
        || reply.durable_frames !== prefix.durable_frames || reply.sha256 !== prefix.prefix_sha256) {
        throw new Error('无法确认恢复副本的保存结果。');
      }
      setExportMessage(`已核验并保存 ${reply.durable_frames} 帧到 ${reply.target_path}`);
    } catch (err) {
      if (pending.current === ticket) setExportError(errorMessage(err));
    } finally {
      if (pending.current === ticket) {
        pending.current = null;
        setExporting(false);
      }
    }
  }

  return <div className="modal-backdrop">
    <section className="user-modal record-recovery-modal" role="dialog" aria-modal="true" aria-labelledby="record-recovery-title"
      onKeyDown={event => { if (event.key === 'Escape') close(); }}>
      <header className="modal-heading">
        <h2 id="record-recovery-title">录音核验</h2>
        <button type="button" aria-label="关闭录音核验" onClick={close}>×</button>
      </header>
      <form className="user-form" onSubmit={submit}>
        <label>预留请求 ID<input type="text" autoFocus required maxLength={128} value={draft} disabled={queryBusy} spellCheck={false}
          onChange={event => { setDraft(event.target.value); clearResult(); }} /></label>
        {requestId && !canQuery && <p className="statistics-error" role="alert">请求 ID 只能包含英文字母、数字、短横线和下划线。</p>}
        <label className="checkbox-label"><input type="checkbox" checked={verifyWav} disabled={queryBusy}
          onChange={event => { setVerifyWav(event.target.checked); clearResult(); }} />核验 WAV</label>
        {busy && <p role="status">正在核对录音证据…</p>}
        {error && <p className="error-banner" role="alert" tabIndex={-1} ref={errorPanel}>查询失败：{error}</p>}
        {result && <div className="record-recovery-result" role="status" tabIndex={-1} ref={resultPanel}>
          {result.found ? <dl>
            <dt>预留请求 ID</dt><dd>{result.request_id}</dd>
            <dt>清单阶段</dt><dd>{phaseLabels.get(result.phase) ?? result.phase}</dd>
            <dt>已同步 / 目标帧</dt><dd>{result.durable_frames} / {result.expected_frames}</dd>
            <dt>WAV 文件头</dt><dd>{result.header_durable === true ? '清单记录已同步' : '未确认已同步'}</dd>
            <dt>目标录音完整性</dt><dd>{result.audio_complete === true ? '清单记录完整' : '尚无完整录音确认'}</dd>
            <dt>WAV 核验</dt><dd>{verifyWav && result.wav_verified === true ? verifiedWavLabel
              : verifyWav && result.prefix_wav_verified === true ? '已同步前缀通过核验'
              : noWavVerification}</dd>
            <dt>数据库状态</dt><dd>{metadataLabels.get(result.metadata_state ?? '') ?? '入库状态未确认'}</dd>
            {typeof result.manifest_path === 'string' && result.manifest_path && <><dt>清单路径</dt><dd>{result.manifest_path}</dd></>}
            {typeof result.wav_path === 'string' && result.wav_path && <><dt>WAV 路径</dt><dd>{result.wav_path}</dd></>}
            {typeof result.failure === 'string' && result.failure && <><dt>清单记录的故障</dt><dd>{result.failure}</dd></>}
          </dl> : <p>{typeof result.detail === 'string' && result.detail ? result.detail : '当前数据库未找到该请求的录音预留收据。'}</p>}
        </div>}
        <div className="record-actions">
          <button type="button" className="secondary" disabled={queryBusy || !canQuery}
            onClick={() => void lookupPcm('live')}>核验保全样本</button>
          <button type="button" className="secondary" disabled={queryBusy || !canQuery}
            onClick={() => void lookupPcm('raw')}>核验原始输入</button>
          <button type="button" className="secondary" disabled={queryBusy || !canQuery}
            onClick={() => void lookupPcm('projected')}>核验投影样本</button>
        </div>
        {pcmError && <p className="error-banner" role="alert">{pcmError}</p>}
        {pcm && <div className="record-recovery-result" role="status" data-testid={`${pcm.kind}-pcm-recovery-result`}>
          {pcm.found ? <dl>
            <dt>{pcm.kind === 'raw' ? '原始输入' : pcm.kind === 'projected' ? '投影样本' : '保全样本'}</dt>
            <dd>{pcm.evidence.sync_confirmed ? '内容和同步凭据已核验' : '内容匹配，文件同步待核对'}</dd>
            {pcm.kind !== 'projected' && <>
              <dt>{pcm.kind === 'raw' ? '流帧区间' : '会话帧区间'}</dt>
              <dd>{pcm.evidence.start_frame} 至 {pcm.evidence.end_frame}（不含结束帧）</dd>
              <dt>已保全帧数</dt><dd>{pcm.evidence.frames} 帧</dd>
            </>}
            {pcm.kind === 'live' ? <>
              <dt>原 WAV 最后确认的同步帧数</dt><dd>{pcm.evidence.durable_frames}</dd>
            </> : pcm.kind === 'raw' ? <>
              <dt>软件已接收帧数</dt><dd>{pcm.evidence.accepted_through}</dd>
              <dt>引擎提交状态</dt><dd>{pcm.evidence.block_count} 块，已提交 {pcm.evidence.commit_states.committed}，未提交 {pcm.evidence.commit_states.not_committed}，待确认 {pcm.evidence.commit_states.unknown}</dd>
              <dt>取窗归属</dt><dd>待核对</dd>
            </> : <>
              <dt>已保全的投影样本</dt><dd>{pcm.evidence.block_count} 块，{pcm.evidence.total_samples} 个采样值</dd>
              <dt>提交及取窗归属</dt><dd>待核对</dd>
            </>}
            <dt>采样率与物理通道</dt><dd>{pcm.evidence.sample_rate} Hz，{pcm.evidence.source_channels.map(channel => channel + 1).join('、')}</dd>
            <dt>样本 SHA-256</dt><dd>{pcm.evidence.payload_sha256}</dd>
            <dt>保全文件</dt><dd>{pcm.evidence.archive_path}</dd>
          </dl> : <p>未找到该请求的保全样本。</p>}
        </div>}
        {prefix && <div className="record-actions"><button type="button" className="secondary" disabled={queryBusy}
          onClick={() => void savePrefix()}>保存已同步前缀</button></div>}
        {exporting && <p role="status">正在核验并复制已同步前缀…</p>}
        {exportMessage && <p className="record-recovery-result" role="status">{exportMessage}</p>}
        {exportError && <p className="error-banner" role="alert">{exportError}</p>}
        {onOpenRecovered && result?.found && result.phase === 'partial' && result.review_available === true
          && result.prefix_wav_verified !== true &&
          <div className="record-actions"><button type="button" className="secondary" disabled={!recoveredAvailable || queryBusy}
            data-testid="partial-recovery-open" onClick={() => open(result.request_id)}>打开早停复核</button></div>}
        {pendingRecoverySupported && <section aria-label="中断录音" data-testid="pending-recovery-list">
          <h3>中断录音</h3>
          <p className="disabled-hint">按预留顺序由新到旧。核对条目可查看清单和已同步帧数。</p>
          <div className="record-actions"><button type="button" className="secondary"
            disabled={!pendingRecoveryAvailable || queryBusy} data-testid="pending-recovery-find"
            onClick={() => void loadPendingRecoveryPage(null)}>
            {pendingRecoveryPage ? '刷新中断录音' : '查找中断录音'}</button></div>
          <label className="checkbox-label"><input type="checkbox" checked={includeCommitted}
            disabled={!pendingRecoveryAvailable || queryBusy}
            onChange={event => {
              const enabled = event.target.checked;
              setIncludeCommitted(enabled);
              if (pendingRecoveryPage) {
                setPendingRecoveryPage(null);
                void loadPendingRecoveryPage(null, enabled);
              }
            }} />包含已有提交凭证</label>
          {!pendingRecoveryAvailable && <p className="disabled-hint">当前状态暂不可查找中断录音。</p>}
          {pendingRecoveryBusy && <p role="status">正在查找中断录音…</p>}
          {pendingRecoveryError && <p className="error-banner" role="alert">查找中断录音失败：{pendingRecoveryError}</p>}
          {pendingRecoveryAvailable && pendingRecoveryPage && <>
            {pendingRecoveryPage.indexState === 'legacy_only' && <p className="disabled-hint" role="status">
              当前数据库只有旧版预留索引。可使用预留请求 ID 核对。</p>}
            {pendingRecoveryPage.indexState === 'absent' && <p className="disabled-hint" role="status">
              当前数据库没有录音预留索引。</p>}
            {pendingRecoveryPage.items.length ? <div className="table-wrap"><table aria-label="中断录音列表">
              <thead><tr><th scope="col">请求 ID</th><th scope="col">预留时间</th><th scope="col">状态</th><th scope="col">操作</th></tr></thead>
              <tbody>{pendingRecoveryPage.items.map(row => <tr key={row.request_id} data-testid="pending-recovery-row">
                <th scope="row" style={{ whiteSpace: 'normal', overflowWrap: 'anywhere' }}>{row.request_id}</th>
                <td>{localReservationTime(row.reserved_at)}</td>
                <td>{pendingIndexLabels[row.state]}</td>
                <td><button type="button" className="secondary compact" data-testid="pending-recovery-inspect"
                  disabled={!pendingRecoveryAvailable || queryBusy} onClick={() => inspectPending(row.request_id)}>核对录音</button></td>
              </tr>)}</tbody>
            </table></div> : pendingRecoveryPage.indexState === 'ready' && <p className="disabled-hint" role="status">
              本页暂无待核对的中断录音。{pendingRecoveryPage.next !== null ? '可继续查看下一页。' : ''}</p>}
            {(pendingRecoveryPage.cursor !== null || pendingRecoveryPage.next !== null) && <div className="pagination"><div>
              <button type="button" className="secondary compact" disabled={!pendingRecoveryAvailable || queryBusy || pendingRecoveryPage.cursor === null}
                onClick={() => void loadPendingRecoveryPage(null)}>第一页</button>
              <button type="button" className="secondary compact" disabled={!pendingRecoveryAvailable || queryBusy || pendingRecoveryPage.next === null}
                onClick={() => { if (pendingRecoveryPage.next !== null) void loadPendingRecoveryPage(pendingRecoveryPage.next); }}>下一页</button>
            </div></div>}
          </>}
        </section>}
        {onOpenRecovered && <section aria-label="已保留的早停录音" data-testid="partial-recovery-list">
          <div className="record-actions"><button type="button" className="secondary" disabled={!recoveredAvailable || queryBusy}
            onClick={() => void loadPage(page?.cursor ?? null)}>{page ? '刷新早停录音' : '读取早停录音'}</button></div>
          {pageBusy && <p role="status">正在读取早停录音…</p>}
          {pageError && <p className="error-banner" role="alert">{pageError}</p>}
          {page && <>
            {page.items.length ? <div className="table-wrap"><table aria-label="早停录音列表">
              <thead><tr><th scope="col">请求 ID</th><th scope="col">配置和录音时间</th><th scope="col">已同步帧</th><th scope="col">操作</th></tr></thead>
              <tbody>{page.items.map(row => <tr key={row.request_id} data-testid="partial-recovery-row">
                <th scope="row" style={{ whiteSpace: 'normal', overflowWrap: 'anywhere' }}>{row.request_id}</th>
                <td>{row.config_name || '—'}<small className="cell-note">{row.record_date || '—'}</small></td>
                <td>{row.durable_frames}<small className="cell-note">{row.sample_rate} Hz</small></td>
                <td><button type="button" className="secondary compact" disabled={!recoveredAvailable || queryBusy}
                  data-testid="partial-recovery-open" onClick={() => open(row.request_id)}>打开早停复核</button></td>
              </tr>)}</tbody>
            </table></div> : <p className="disabled-hint" role="status">本页暂无可复核的早停录音。</p>}
            {(page.cursor !== null || page.next !== null) && <div className="pagination"><div>
              <button type="button" className="secondary compact" disabled={!recoveredAvailable || queryBusy || page.cursor === null}
                onClick={() => void loadPage(null)}>第一页</button>
              <button type="button" className="secondary compact" disabled={!recoveredAvailable || queryBusy || page.next === null}
                onClick={() => { if (page.next !== null) void loadPage(page.next); }}>下一页</button>
            </div></div>}
          </>}
        </section>}
        <div className="modal-actions">
          <button type="button" className="secondary" onClick={close}>{exporting ? '关闭' : '取消'}</button>
          <button type="submit" className="primary" disabled={queryBusy || !canQuery}>查询</button>
        </div>
      </form>
    </section>
  </div>;
}
