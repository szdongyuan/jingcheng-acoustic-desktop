import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { errorMessage, invoke, invokeAiDatasetEval, type AiDatasetEvalMethod } from './backend';
import { AiDatasetStftView } from './AiDatasetStftView';
import { AiDatasetExportView, type DatasetExportSession } from './AiDatasetExportView';
import {
  computeEvalMetrics, computeScoreHistogram, count, diagnosticRow, filterAndSortSamples, formatThreshold, isDatasetPlaybackStatus,
  isEvalJobStatus, isEvalSampleResult, isId, isJobPhase, isPlaybackIdentity, isProbability, isScanSample, isScanSnapshot,
  isText, predictSample, readEvalPage, record, sampleOutcome,
  type DatasetPlaybackStatus, type DiagnosticRow, type EvalConfig, type EvalFilter, type EvalJobStatus, type EvalPage,
  type EvalSampleResult, type EvalSort, type Outcome, type ScanSample, type ScanSnapshot,
} from './aiDatasetEvalData';

type Setup = { toolchain_id: string; config_id: string; first_channel_only: boolean; exclude_notlabel: boolean; dataset_dir: string };
type SetupField = 'toolchain_id' | 'config_id' | 'dataset_dir';
type Validation = { field: SetupField; message: string };
type ToolchainChoice = { id: string; name: string; enabled: boolean };
type ConfigChoice = { id: string; name: string; config: EvalConfig | null };
type Catalog = { tools: ToolchainChoice[]; configs: ConfigChoice[] };
type ScanRequest = { id: string; generation: number; restore: boolean };
type ScanRows<T> = { page: EvalPage<T>; previous: number[] };
type Preview = { samples: ScanRows<ScanSample>; warnings: ScanRows<DiagnosticRow> };
type PreviewWarning = { message: string; page?: { kind: keyof Preview; next: boolean } };
type StartIntent = { kind: 'fresh' | 'retry'; sourceJobId: string | null; expectedScan: ScanSnapshot };
type JobRequest = { id?: string; restore: boolean; start?: StartIntent };
type SubTab = 'eval' | 'stft' | 'export';
const initialSetup: Setup = { toolchain_id: '', config_id: '', first_channel_only: false, exclude_notlabel: false, dataset_dir: '' };
const pollDelay = 450;
const pageLimit = 100;
const fallbackThreshold = 0.5;
const activeJob = (phase: EvalJobStatus['phase'] | undefined) => phase === 'running' || phase === 'cancelling';
const activePlayback = (phase: DatasetPlaybackStatus['phase'] | undefined) => phase === 'starting' || phase === 'playing' || phase === 'stopping';
const invalidReply = () => new Error('测试集评估后端回执无效。');

async function rpc(method: AiDatasetEvalMethod, params: Record<string, unknown> = {}): Promise<unknown> {
  const reply = await invokeAiDatasetEval(method, params);
  if (!reply.ok) throw Object.assign(new Error(reply.error.message), reply.error);
  return reply.value;
}

function poll(read: (current: () => boolean) => Promise<boolean>) {
  let active = true;
  let timer: ReturnType<typeof setTimeout>;
  const tick = async () => {
    if (await read(() => active) && active) timer = setTimeout(tick, pollDelay);
  };
  void tick();
  return () => { active = false; clearTimeout(timer); };
}

export const datasetEvalTransport = { rpc, poll };
export type DatasetEvalTransport = typeof datasetEvalTransport;

function toolchainChoice(value: unknown): ToolchainChoice {
  const v = record(value);
  if (!v || !isId(v.toolchain_id) || !(v.display_name === null || isText(v.display_name))
    || !(typeof v.enabled === 'boolean' || Number.isSafeInteger(v.enabled))) throw new Error('AI 工具链列表包含无效记录。');
  return { id: v.toolchain_id, name: v.display_name || v.toolchain_id, enabled: Boolean(v.enabled) };
}

function configChoice(value: unknown): ConfigChoice {
  const v = record(value);
  const id = v?.config_id_exact ?? (count(v?.config_id) ? String(v.config_id) : null);
  if (!v || !isText(id) || !/^[1-9]\d{0,18}$/.test(id) || BigInt(id) > 9223372036854775807n || !isText(v.config_name)) {
    throw new Error('检测配置列表包含无效标识。');
  }
  let channels: unknown = null;
  if (isText(v.selected_channels)) {
    try { channels = JSON.parse(v.selected_channels); } catch { /* This config is invalid and cannot be scanned. */ }
  }
  const duration = v.analysis_duration;
  const allowIncomplete = v.allow_incomplete_recording_analysis;
  const config: EvalConfig | null = Array.isArray(channels) && channels.length > 0 && channels.every(n => count(n) && n <= 65535)
    && new Set(channels).size === channels.length && count(v.analysis_window_offset_ms) && typeof duration === 'number'
    && Number.isFinite(duration) && duration > 0 && Number.isSafeInteger(allowIncomplete)
    ? { config_id: id, selected_channels: channels, analysis_duration: duration, analysis_window_offset_ms: v.analysis_window_offset_ms,
      allow_incomplete_recording_analysis: allowIncomplete !== 0 } : null;
  return { id, name: v.config_name || `配置 ${id}`, config };
}

async function listChoices<T>(method: 'ai.list_toolchains' | 'config.list', key: 'toolchains' | 'configs', parse: (row: unknown) => T, active: () => boolean) {
  const choices: T[] = [];
  for (let page = 1; active(); page++) {
    const v = record(await invoke(method, { page, page_size: 50 }));
    if (!active()) break;
    if (!v || v.page !== page || !count(v.page_size) || v.page_size === 0 || !count(v.total) || !Array.isArray(v[key])) throw invalidReply();
    choices.push(...v[key].map(parse));
    if (page * v.page_size >= v.total) break;
    if (v[key].length !== v.page_size) throw invalidReply();
  }
  return choices;
}

async function scanPage<T>(id: string, kind: 'samples' | 'warnings', check: (value: unknown) => value is T, offset: number) {
  return readEvalPage(await rpc('ai.dataset_eval_scan_rows', { scan_id: id, kind, offset, limit: pageLimit }), check, offset);
}

function jobSetup(scan: ScanSnapshot): Setup {
  return { toolchain_id: scan.toolchain.toolchain_id, config_id: scan.config.config_id, first_channel_only: scan.first_channel_only,
    exclude_notlabel: scan.exclude_notlabel, dataset_dir: scan.dataset_dir };
}

function validationFromBackend(code: unknown, message: string, field: SetupField): Validation | null {
  if (code === 'TOOLCHAIN_DISABLED' || code === 'STALE_AI_TOOLCHAIN' || (code === 'INVALID_ARGUMENT' && message.includes('工具链'))) return { field: 'toolchain_id', message };
  if (code === 'INVALID_ARGUMENT') return { field: message.includes('配置') ? 'config_id' : field, message };
  if (code === 'DATASET_TOO_LARGE' || code === 'IO_ERROR') return { field: 'dataset_dir', message };
  return null;
}

export function AiDatasetEvalTab({ canDatasetEval, captureActive, exportSession }: {
  canDatasetEval: boolean; captureActive: boolean; exportSession: DatasetExportSession;
}) {
  const [setup, setSetup] = useState(initialSetup);
  const [catalog, setCatalog] = useState<Catalog | null>(null);
  const [catalogError, setCatalogError] = useState('');
  const [catalogRevision, setCatalogRevision] = useState(0);
  const [scan, setScan] = useState<ScanSnapshot | null>(null);
  const [preview, setPreview] = useState<Preview | null>(null);
  const [previewWarning, setPreviewWarning] = useState<PreviewWarning | null>(null);
  const [previewRevision, setPreviewRevision] = useState(0);
  const [scanRequest, setScanRequest] = useState<ScanRequest | null>(null);
  const [scanning, setScanning] = useState(false);
  const [paging, setPaging] = useState(false);
  const scanGeneration = useRef(0);
  const canDatasetEvalRef = useRef(canDatasetEval);
  const pickerGeneration = useRef(0);
  const [validation, setValidation] = useState<Validation | null>(null);
  const [notice, setNotice] = useState('');
  const [actionError, setActionError] = useState('');
  const [operation, setOperation] = useState('');
  const operationLock = useRef(false);
  const lifetime = useRef(0);
  const [job, setJob] = useState<EvalJobStatus | null>(null);
  const observedJobId = useRef<string | null>(null);
  const [jobRequest, setJobRequest] = useState<JobRequest>({ restore: true });
  const [jobScan, setJobScan] = useState<ScanSnapshot | null>(null);
  const [checkedJob, setCheckedJob] = useState(false);
  const [jobError, setJobError] = useState('');
  const [cancelJobId, setCancelJobId] = useState<string | null>(null);
  const [results, setResults] = useState<EvalSampleResult[]>([]);
  const [finalResults, setFinalResults] = useState(false);
  const [playback, setPlayback] = useState<DatasetPlaybackStatus | null>(null);
  const [playbackRevision, setPlaybackRevision] = useState(0);
  const [playbackError, setPlaybackError] = useState('');
  const [override, setOverride] = useState<number | null>(null);
  const [subTab, setSubTab] = useState<SubTab>('eval');
  const [selectedSampleIds, setSelectedSampleIds] = useState<ReadonlySet<number>>(() => new Set());
  const [exportScope, setExportScope] = useState<'categories' | 'selected'>('categories');
  const [selectedSampleId, setSelectedSampleId] = useState<number | null>(null);
  const [stftShowAll, setStftShowAll] = useState(false);
  const [filter, setFilter] = useState<EvalFilter>('misclassified');
  const busyJob = activeJob(job?.phase);
  const stopRequested = job && cancelJobId === job.job_id;
  const cancelling = job?.phase === 'cancelling' || (busyJob && stopRequested);
  const restoringJobScan = scanRequest?.restore === true;
  const setupLocked = !canDatasetEval || !checkedJob || busyJob || operation === 'start' || restoringJobScan;
  const canStart = !setupLocked && !captureActive && !scanning && !operation && scan?.phase === 'ready' && !validation;
  const showPreview = !!scan && (!job || job.scan_id !== scan.scan_id);
  const needsJobScan = !!job && jobScan?.scan_id !== job.scan_id;
  const canRestoreJobScan = canDatasetEval && needsJobScan && !showPreview && !scanRequest && !scanning && !operation;
  const showResults = checkedJob && !!job && !busyJob && finalResults && !showPreview && !scanning;
  const defaultThreshold = job?.default_threshold ?? null;
  const threshold = override ?? defaultThreshold ?? fallbackThreshold;
  const metrics = useMemo(() => computeEvalMetrics(results, threshold), [results, threshold]);
  const errors = metrics.ngOk + metrics.okNg + metrics.failedCount + metrics.nlNg;

  useEffect(() => () => { lifetime.current++; scanGeneration.current++; }, []);

  useLayoutEffect(() => {
    canDatasetEvalRef.current = canDatasetEval;
    return () => {
      canDatasetEvalRef.current = false;
      pickerGeneration.current++;
    };
  }, [canDatasetEval]);

  useEffect(() => {
    if (!canDatasetEval) return;
    let current = true;
    const active = () => current;
    setCatalogError('');
    void Promise.all([listChoices('ai.list_toolchains', 'toolchains', toolchainChoice, active), listChoices('config.list', 'configs', configChoice, active)])
      .then(([tools, configs]) => {
        if (!current) return;
        setCatalog({ tools, configs });
        setSetup(prev => ({ ...prev, toolchain_id: prev.toolchain_id || tools.find(tool => tool.enabled)?.id || '',
          config_id: prev.config_id || (configs.find(option => option.config) ?? configs[0])?.id || '' }));
      }).catch(error => { if (current) setCatalogError(errorMessage(error)); });
    return () => { current = false; };
  }, [canDatasetEval, catalogRevision]);

  useEffect(() => {
    if (!canDatasetEval) return;
    let id = jobRequest.id;
    const attach = jobRequest.restore;
    let start = jobRequest.start;
    let lastCompleted = 0;
    // Rows are immutable once finished within a job, including the successes carried into a retry.
    // Skip the finished prefix on later polls; a retry may still have pending holes beyond it.
    let finishedPrefix: EvalSampleResult[] = [];
    return poll(async current => {
      try {
        const raw = await rpc('ai.dataset_eval_status', id ? { job_id: id } : {});
        if (!current()) return false;
        const idle = record(raw);
        if (!id && idle?.phase === 'idle' && idle.job_id === null) {
          observedJobId.current = null;
          setJob(null); setJobScan(null); setOverride(null);
          setSelectedSampleIds(new Set()); setExportScope('categories');
          setCheckedJob(true); setJobError('');
          return false;
        }
        if (!isEvalJobStatus(raw) || (id && raw.job_id !== id)) throw invalidReply();
        id = raw.job_id;
        const previousId = observedJobId.current;
        const intent = start;
        start = undefined;
        if (previousId !== id) {
          observedJobId.current = id;
          finishedPrefix = [];
          lastCompleted = 0;
          setResults([]); setFinalResults(false); setCancelJobId(null);
          const expectedScan = intent?.expectedScan;
          const matchesStart = expectedScan?.scan_id === raw.scan_id;
          if (intent?.kind !== 'retry' || intent.sourceJobId !== previousId || !matchesStart) setOverride(null);
          setFilter('misclassified'); setSelectedSampleId(null); setStftShowAll(false); setSubTab('eval');
          setSelectedSampleIds(new Set()); setExportScope('categories');
          if (intent) setActionError('');
          if (matchesStart) {
            // The ready snapshot was already verified; keep the current setup and preview intact.
            setJobScan(expectedScan);
          } else if (attach) {
            const generation = invalidateScan();
            setJobScan(null); setScanning(true); setScanRequest({ id: raw.scan_id, generation, restore: true });
          }
        }
        setJob(raw); setCheckedJob(true);
        const running = activeJob(raw.phase);
        if (!running || lastCompleted !== raw.completed_samples) {
          const loaded = [...finishedPrefix];
          let completed = loaded.length;
          let offset = loaded.length;
          while (offset < raw.total_samples && (!running || completed < raw.completed_samples)) {
            const value = await rpc('ai.dataset_eval_results', { job_id: id, offset, limit: pageLimit });
            if (!current()) return false;
            const page = readEvalPage(value, isEvalSampleResult, offset);
            if (page.total !== raw.total_samples || page.items.some((row, i) => row.sample_id !== offset + i + 1)) throw invalidReply();
            loaded.push(...page.items);
            for (const row of page.items) if (row.status !== 'pending') completed++;
            if (!page.has_more) break;
            offset = page.next_offset;
          }
          if (completed < raw.completed_samples || (!running && completed !== raw.completed_samples)) throw invalidReply();
          if (running) {
            const firstPending = loaded.findIndex(row => row.status === 'pending');
            finishedPrefix = firstPending === -1 ? loaded : loaded.slice(0, firstPending);
          }
          setResults(loaded); setFinalResults(!running);
          lastCompleted = raw.completed_samples;
        }
        setJobError('');
        return running;
      } catch (error) {
        if (current()) setJobError(errorMessage(error));
        return true;
      }
    });
  }, [canDatasetEval, jobRequest]);

  useEffect(() => {
    if (!scanRequest) return;
    const { id, generation, restore } = scanRequest;
    return poll(async current => {
      const fresh = () => current() && generation === scanGeneration.current;
      try {
        const raw = await rpc('ai.dataset_eval_scan_status', { scan_id: id });
        if (!fresh()) return false;
        if (!isScanSnapshot(raw) || raw.scan_id !== id || (restore && raw.phase !== 'ready')) throw invalidReply();
        if (raw.phase === 'scanning') return true;
        if (raw.error) {
          const problem = validationFromBackend(raw.error.code, raw.error.message, 'dataset_dir');
          if (problem) setValidation(problem);
          else setActionError(raw.error.message);
        }
        setScan(raw);
        if (restore) { setSetup(jobSetup(raw)); setJobScan(raw); }
      } catch (error) {
        if (fresh()) setActionError(`${restore ? '恢复扫描状态失败' : '读取扫描状态失败'}：${errorMessage(error)}`);
      }
      if (fresh()) { setScanning(false); setScanRequest(null); }
      return false;
    });
  }, [scanRequest]);

  useEffect(() => {
    if (!scan) return;
    const generation = scanGeneration.current;
    let active = true;
    const fresh = () => active && generation === scanGeneration.current;
    setPaging(true); setPreviewWarning(null);
    void Promise.all([
      scanPage(scan.scan_id, 'samples', isScanSample, 0), scanPage(scan.scan_id, 'warnings', diagnosticRow, 0),
    ]).then(([samples, warnings]) => {
      if (!fresh()) return;
      if (samples.total !== (scan.summary?.total_samples ?? 0) || warnings.total !== scan.warning_count) throw invalidReply();
      setPreview({ samples: { page: samples, previous: [] }, warnings: { page: warnings, previous: [] } });
    }).catch(error => {
      if (fresh()) setPreviewWarning({ message: errorMessage(error) });
    }).finally(() => { if (fresh()) setPaging(false); });
    return () => { active = false; };
  }, [scan, previewRevision]);

  useEffect(() => {
    if (!canDatasetEval) return;
    return poll(async current => {
      try {
        const reply = await rpc('ai.dataset_eval_playback_status');
        if (!current()) return false;
        if (!isDatasetPlaybackStatus(reply)) throw invalidReply();
        setPlayback(reply);
        setPlaybackError(reply.phase === 'failed' ? reply.message ?? '播放未完成。' : '');
        return activePlayback(reply.phase);
      } catch (error) {
        if (current()) setPlaybackError(errorMessage(error));
        return true;
      }
    });
  }, [canDatasetEval, playbackRevision]);

  function invalidateScan() {
    const generation = ++scanGeneration.current;
    setScan(null); setPreview(null); setPreviewWarning(null); setScanning(false); setPaging(false); setScanRequest(null);
    setValidation(null); setActionError(''); setNotice('');
    return generation;
  }

  function selectSamples(rows: readonly EvalSampleResult[], checked: boolean) {
    setSelectedSampleIds(previous => {
      const next = new Set(previous);
      for (const { sample_id } of rows) {
        if (checked) next.add(sample_id);
        else next.delete(sample_id);
      }
      return next;
    });
  }

  const clearSampleSelection = () => setSelectedSampleIds(new Set());
  function openCategoryExport() { setExportScope('categories'); setSubTab('export'); }
  function openSelectedExport() { setExportScope('selected'); setSubTab('export'); }
  function exportSingleSample(sampleId: number) {
    setSelectedSampleIds(new Set([sampleId]));
    openSelectedExport();
  }

  function retryJobScan() {
    if (!job || !canRestoreJobScan) return;
    setActionError('');
    setScanRequest({ id: job.scan_id, generation: ++scanGeneration.current, restore: true });
  }

  function editSetup(changes: Partial<Setup>) {
    invalidateScan();
    setSetup(prev => ({ ...prev, ...changes }));
  }

  async function perform(label: string, action: (active: () => boolean) => Promise<void>) {
    if (!canDatasetEval || operationLock.current) return;
    operationLock.current = true;
    const attempt = lifetime.current;
    const active = () => lifetime.current === attempt;
    setOperation(label); setActionError(''); setNotice('');
    try { await action(active); }
    catch (error) { if (active()) setActionError(`${label === 'play' || label === 'stop playback' ? '播放受阻：' : ''}${errorMessage(error)}`); }
    finally { operationLock.current = false; if (active()) setOperation(''); }
  }

  async function scanDataset(inputs: Setup) {
    const generation = invalidateScan();
    const datasetDir = inputs.dataset_dir.trim();
    const tool = catalog?.tools.find(candidate => candidate.id === inputs.toolchain_id);
    const config = catalog?.configs.find(candidate => candidate.id === inputs.config_id);
    const issue: Validation | null = !tool?.enabled ? { field: 'toolchain_id', message: '请选择已启用的 AI 工具链。' }
      : !config?.config ? { field: 'config_id', message: '请选择具有有效分析窗和录音通道的检测配置。' }
      : /\0/.test(datasetDir) || !/^(?:[a-z]:[\\/]|[\\/]{2}[^\\/]+[\\/][^\\/]+)/i.test(datasetDir)
        ? { field: 'dataset_dir', message: '请选择有效的测试集绝对目录。' } : null;
    if (issue) { setValidation(issue); return; }
    setScanning(true);
    setSubTab('eval');
    try {
      const reply = record(await rpc('ai.dataset_eval_scan', { ...inputs, dataset_dir: datasetDir }));
      if (scanGeneration.current !== generation) return;
      if (!isId(reply?.scan_id) || reply.phase !== 'scanning') throw invalidReply();
      setScanRequest({ id: reply.scan_id, generation, restore: false });
    } catch (error) {
      if (scanGeneration.current !== generation) return;
      setScanning(false);
      const problem = validationFromBackend(record(error)?.code, errorMessage(error), 'dataset_dir');
      if (problem) setValidation(problem);
      else setActionError(`扫描失败：${errorMessage(error)}`);
    }
  }

  function pickDirectory(thenScan: boolean) {
    const scanAtOpen = scanGeneration.current;
    const pickerAtOpen = pickerGeneration.current;
    void perform('pick', async active => {
      const current = () => active() && canDatasetEvalRef.current && pickerAtOpen === pickerGeneration.current
        && scanAtOpen === scanGeneration.current;
      const value = await rpc('ai.dataset_eval_pick_dataset_dir').catch(error => {
        if (current()) throw error;
      });
      if (!current()) return;
      const reply = record(value);
      if (reply?.canceled === true) return;
      if (reply?.canceled !== false || !isId(reply.dataset_dir)) throw invalidReply();
      const dataset_dir = reply.dataset_dir;
      if (thenScan) { setSetup({ ...setup, dataset_dir }); await scanDataset({ ...setup, dataset_dir }); }
      else if (dataset_dir !== setup.dataset_dir) editSetup({ dataset_dir });
    });
  }

  async function changePreviewPage(kind: 'samples' | 'warnings', next: boolean) {
    if (!scan || !preview || paging) return;
    const generation = scanGeneration.current;
    const { page, previous } = preview[kind];
    const offset = next ? page.next_offset : previous.at(-1);
    if (offset === undefined) return;
    setPaging(true); setPreviewWarning(null);
    try {
      const loaded = kind === 'samples' ? await scanPage(scan.scan_id, kind, isScanSample, offset)
        : await scanPage(scan.scan_id, kind, diagnosticRow, offset);
      if (generation !== scanGeneration.current) return;
      if (loaded.total !== page.total) throw invalidReply();
      setPreview({ ...preview, [kind]: { page: loaded, previous: next ? [...previous, page.offset] : previous.slice(0, -1) } });
    } catch (error) {
      if (generation === scanGeneration.current) setPreviewWarning({ message: errorMessage(error), page: { kind, next } });
    } finally {
      if (generation === scanGeneration.current) setPaging(false);
    }
  }

  function checkStart(request: JobRequest) {
    setResults([]); setFinalResults(false); setCheckedJob(false);
    setJobRequest(request);
  }

  function start(retry = false) {
    if (!canStart || !scan || (retry && job?.scan_id !== scan.scan_id)) return;
    void perform('start', async active => {
      // Bind the intent to the readback started by this request, not to the previous job's poller.
      const intent: StartIntent = { kind: retry ? 'retry' : 'fresh', sourceJobId: job?.job_id ?? null, expectedScan: scan };
      const params = retry ? { scan_id: scan.scan_id, retry_failed_from_job_id: intent.sourceJobId } : { scan_id: scan.scan_id };
      try {
        const reply = record(await rpc('ai.dataset_eval_start', params));
        if (!active()) return;
        if (!isId(reply?.job_id) || reply.job_id === intent.sourceJobId || reply.phase !== 'running' || (reply.default_threshold !== null && !isProbability(reply.default_threshold))) {
          throw Object.assign(invalidReply(), { requestMayHaveBeenSent: true });
        }
        checkStart({ id: reply.job_id, restore: false, start: intent });
      } catch (error) {
        if (!active()) return;
        const details = record(error);
        if (details?.requestMayHaveBeenSent === true) {
          checkStart({ restore: true, start: intent });
          throw error;
        }
        const problem = validationFromBackend(details?.code, errorMessage(error), 'config_id');
        if (problem) { invalidateScan(); setValidation(problem); return; }
        throw error;
      }
    });
  }

  function cancel() {
    if (!job || !busyJob || cancelling) return;
    void perform('cancel', async active => {
      const reply = record(await rpc('ai.dataset_eval_cancel', { job_id: job.job_id }));
      if (!active()) return;
      if (reply?.job_id !== job.job_id || !isJobPhase(reply.phase) || reply.phase === 'running') throw invalidReply();
      setCancelJobId(job.job_id);
    });
  }

  function stopPlayback() {
    if (!playback?.playback_id || !activePlayback(playback.phase)) return;
    const { playback_id } = playback;
    void perform('stop playback', async active => {
      try {
        const reply = record(await rpc('ai.dataset_eval_stop_playback', { playback_id }));
        if (!active()) return;
        if (typeof reply?.stopped !== 'boolean') throw invalidReply();
        if (reply.stopped) setPlayback(previous => previous?.playback_id === playback_id && activePlayback(previous.phase)
          ? { ...previous, phase: 'stopping' } : previous);
      } finally { if (active()) setPlaybackRevision(prev => prev + 1); }
    });
  }

  function playSample(row: EvalSampleResult, channel_index = row.channel_mapping.mapped_channels[0]?.source_channel_index ?? 0) {
    if (!job || captureActive || activePlayback(playback?.phase)) return;
    const request = { job_id: job.job_id, sample_id: row.sample_id, channel_index };
    void perform('play', async active => {
      try {
        const reply = await rpc('ai.dataset_eval_play_sample', request);
        if (!active()) return;
        if (!isPlaybackIdentity(reply) || reply.job_id !== request.job_id || reply.sample_id !== request.sample_id || reply.channel_index !== channel_index) throw invalidReply();
        setPlayback({ ...reply, phase: 'starting', message: null, timing: null });
      } finally { if (active()) setPlaybackRevision(prev => prev + 1); }
    });
  }

  function saveCsv() {
    if (!job || jobScan?.scan_id !== job.scan_id) return;
    void perform('csv', async active => {
      const reply = record(await rpc('ai.dataset_eval_save_csv', { job_id: job.job_id, threshold, exclude_notlabel: jobScan.exclude_notlabel }));
      if (!active() || reply?.canceled === true) return;
      if (reply?.canceled !== false || !isId(reply.target_path)) throw invalidReply();
      setNotice(`已导出明细 CSV：${reply.target_path}`);
    });
  }

  function saveReport() {
    if (!job || jobScan?.scan_id !== job.scan_id) return;
    const toolchainName = catalog?.tools.find(tool => tool.id === jobScan.toolchain.toolchain_id)?.name ?? jobScan.toolchain.toolchain_id;
    const configName = catalog?.configs.find(option => option.id === jobScan.config.config_id)?.name ?? `配置 ${jobScan.config.config_id}`;
    void perform('report', async active => {
      const reply = record(await rpc('ai.dataset_eval_export_report', {
        job_id: job.job_id,
        threshold,
        toolchain_name: toolchainName,
        config_name: configName,
      }));
      if (!active() || reply?.canceled === true) return;
      if (reply?.canceled !== false || !isId(reply.target_path)) throw invalidReply();
      setNotice(`已导出评估报告：${reply.target_path}`);
    });
  }

  const selectedConfig = catalog?.configs.find(option => option.id === setup.config_id);
  const config = scan?.config ?? selectedConfig?.config;
  const playbackActive = activePlayback(playback?.phase);
  const playDisabled = !canDatasetEval || !!operation || captureActive || playbackActive;
  const stopDisabled = !canDatasetEval || !!operation || playback?.phase === 'stopping';
  const rowPlaying = (row: EvalSampleResult) => playbackActive && playback?.job_id === job?.job_id && playback?.sample_id === row.sample_id;
  const playingRow = playback?.job_id === job?.job_id ? results.find(row => row.sample_id === playback?.sample_id) : undefined;
  const playbackChannel = playback?.channel_index != null ? playingRow?.channels[playback.channel_index]?.number : undefined;
  const timing = playback?.timing;
  const playbackText = playbackActive && playback
    ? `${playback.phase === 'stopping' ? '正在停止试听' : playback.phase === 'starting' ? '正在准备播放' : '正在播放'}：${playingRow?.name ?? `样本 ${playback.sample_id}`}`
      + (playbackChannel === undefined ? '' : ` · CH${playbackChannel}`)
      + (timing ? ` · ${(Number(timing.copied_device_frames) / timing.device_sample_rate).toFixed(1)}s / ${(Number(timing.device_frames) / timing.device_sample_rate).toFixed(1)}s` : '')
    : null;
  const configSummary = config
    ? `复用配置：${selectedConfig?.name ?? `配置 ${config.config_id}`} · 分析窗：起点 ${config.analysis_window_offset_ms} ms，时长 ${config.analysis_duration} s · `
      + `${config.selected_channels.map(ch => `CH${ch + 1}`).join(', ')} · 优先按 CH 编号匹配，无匹配时按顺序映射${setup.first_channel_only ? '，仅保留第 1 个映射通道' : ''} · `
      + `不完整分析：${config.allow_incomplete_recording_analysis ? '允许' : '拒绝'}`
    : '选择检测配置后复用其分析窗口和通道。';
  const scanSummary = scanning ? (scanRequest?.restore ? '正在恢复扫描预览…' : '正在扫描…') : scan?.summary
    ? `${scan.phase === 'ready' ? '已扫描' : '扫描失败'}：${scan.summary.total_samples} 个样本（OK ${scan.summary.ok_samples} · NG ${scan.summary.ng_samples} · NOTLABEL ${scan.summary.notlabel_samples} · 跳过 ${scan.summary.ignored_files + scan.summary.corrupt_files}）`
    : setup.dataset_dir ? '尚未扫描' : '未选择测试集文件夹';
  const fieldError = (field: SetupField) => ({ className: validation?.field === field ? 'field-error' : undefined,
    'aria-invalid': validation?.field === field || undefined, 'aria-describedby': validation?.field === field ? 'ai-eval-validation' : undefined });
  const nav = (id: SubTab, name: string) => <button type="button" className="secondary compact" aria-pressed={subTab === id}
    disabled={id !== 'eval' && !showResults} onClick={() => setSubTab(id)}>{name}</button>;
  const startDisabled = !canStart;
  const controlsLoading = !catalog || setupLocked;

  return <div className="ai-eval-workspace">
    {!canDatasetEval && <div className="ai-eval-banner ai-eval-warning" role="status">当前账号无测试集批量推理权限，仅工程师与管理员可使用此功能。</div>}
    <div className="ai-eval-box ai-eval-setup">
      <div className="ai-eval-setup-grid">
        <label className="ai-eval-field">AI 工具链（自由选用）<select value={setup.toolchain_id} disabled={controlsLoading} {...fieldError('toolchain_id')}
          onChange={e => editSetup({ toolchain_id: e.target.value })}>
          <option value="">请选择工具链</option>
          {setup.toolchain_id && !catalog?.tools.some(tool => tool.id === setup.toolchain_id) && <option value={setup.toolchain_id} disabled>{setup.toolchain_id}（当前不可用）</option>}
          {catalog?.tools.map(tool => <option key={tool.id} value={tool.id} disabled={!tool.enabled}>{tool.name}{tool.enabled ? '' : '（已停用）'}</option>)}
        </select></label>
        <label className="ai-eval-field">复用检测配置（分析窗与通道）<select value={setup.config_id} disabled={controlsLoading} {...fieldError('config_id')}
          onChange={e => editSetup({ config_id: e.target.value })}>
          <option value="">请选择检测配置</option>
          {setup.config_id && !catalog?.configs.some(option => option.id === setup.config_id) && <option value={setup.config_id} disabled>{setup.config_id}（当前不可用）</option>}
          {catalog?.configs.map(option => <option key={option.id} value={option.id}>{option.name}{option.config ? '' : '（分析窗或通道无效）'}</option>)}
        </select></label>
        <div className="ai-eval-field"><label htmlFor="ai-eval-directory">测试集根目录</label><div className="ai-eval-inline ai-eval-folder">
          <input id="ai-eval-directory" type="text" value={setup.dataset_dir} disabled={setupLocked} {...fieldError('dataset_dir')}
            onChange={e => editSetup({ dataset_dir: e.target.value })} placeholder="包含 OK / NG / NOTLABEL" />
          <button type="button" className="secondary compact" disabled={setupLocked || !!operation} onClick={() => pickDirectory(false)}>选择文件夹</button>
          <button type="button" className="secondary compact" disabled={controlsLoading || scanning || !!operation} onClick={() => void scanDataset(setup)}>扫描</button>
        </div></div>
        {busyJob ? <button type="button" className="secondary compact ai-eval-start-btn ai-eval-stop" disabled={!canDatasetEval || !!operation || !!cancelling}
          onClick={cancel}>{cancelling ? '正在停止…' : '■ 停止推理'}</button>
          : <button type="button" className="primary compact ai-eval-start-btn" disabled={startDisabled} onClick={() => start()}>▶ 开始推理</button>}
      </div>
      <div className="ai-eval-summary">
        <div className="ai-eval-options">
          <label><input type="checkbox" checked={setup.first_channel_only} disabled={setupLocked} onChange={e => editSetup({ first_channel_only: e.target.checked })} />仅送入第 1 个通道</label>
          <label><input type="checkbox" checked={setup.exclude_notlabel} disabled={setupLocked} onChange={e => editSetup({ exclude_notlabel: e.target.checked })} />排除 NOTLABEL</label>
        </div>
        <span className="ai-eval-config-summary" title={configSummary}>{configSummary}</span>
        <span className="ai-eval-badge ai-eval-scan-badge" title={scanSummary}>{scanSummary}</span>
      </div>
    </div>
    {captureActive && canDatasetEval && <div className="ai-eval-banner ai-eval-warning" role="status">当前产线正在录音或工位已布防，暂不能开始推理或试听。</div>}
    {catalog && !catalog.tools.some(tool => tool.enabled) && <div className="ai-eval-banner ai-eval-warning" role="status">没有可用的 AI 工具链，请在「工具链管理」中启用工具链后重新进入。</div>}
    {catalogError && <div className="ai-eval-banner ai-eval-error" role="alert">读取推理选项失败：{catalogError}{' '}
      <button className="secondary compact" type="button" onClick={() => setCatalogRevision(n => n + 1)}>重新读取选项</button></div>}
    {validation && <div id="ai-eval-validation" className="ai-eval-banner ai-eval-error" role="alert">参数校验失败：{validation.message}</div>}
    {jobError && <div className="ai-eval-banner ai-eval-error" role="alert">读取推理任务失败，将自动重试：{jobError}</div>}
    {job?.fatal_error && !busyJob && <div className="ai-eval-banner ai-eval-error" role="alert">{job.phase === 'cancelled' ? '任务取消：' : '推理中断：'}{job.fatal_error.message}</div>}
    {actionError && <div className="ai-eval-banner ai-eval-error" role="alert">{actionError}</div>}
    {needsJobScan && !showPreview && <div className="ai-eval-banner ai-eval-warning" role="status">
      <span>{restoringJobScan ? '正在读取本次推理的配置…' : '未读取到本次推理的配置。'}</span>
      <button type="button" className="secondary compact" disabled={!canRestoreJobScan} onClick={retryJobScan}>重试读取配置</button>
    </div>}
    {previewWarning && <div className="ai-eval-banner ai-eval-warning" role="alert">读取扫描预览失败：{previewWarning.message}
      <button type="button" className="secondary compact" disabled={!canDatasetEval || paging} onClick={() => {
        if (previewWarning.page) void changePreviewPage(previewWarning.page.kind, previewWarning.page.next);
        else setPreviewRevision(n => n + 1);
      }}>重试加载预览</button></div>}
    {playbackError && <div className="ai-eval-banner ai-eval-error" role="alert">播放状态：{playbackError}</div>}
    {notice && <div className="ai-eval-banner ai-eval-info" role="status">{notice}</div>}
    {showResults && job.failed_samples > 0 && <div className="ai-eval-banner ai-eval-error" role="alert">
      <span>部分样本推理失败 ({job.failed_samples} 条)，已保留其他结果。</span>
      <div className="ai-eval-inline">
        <button type="button" className="secondary compact" onClick={() => { setFilter('failed'); setSubTab('eval'); }}>查看失败明细</button>
        <button type="button" className="secondary compact" disabled={startDisabled || job.scan_id !== scan?.scan_id} onClick={() => start(true)}>重试失败项</button>
      </div>
    </div>}
    <div className="ai-eval-sub-tabs" role="group" aria-label="测试集分析视图">
      <div className="ai-eval-sub-tab-group">
        {nav('eval', '评估分析与错判清单')}{nav('stft', 'STFT 时频排查')}{nav('export', '导出错误音频')}
      </div>
      <div className="ai-eval-playback-dock">
        {playbackText !== null && <div className="ai-eval-playback-pill" role="status">
          <span className="ai-eval-playback-text" title={playbackText}>{playbackText}</span>
          <button type="button" className="secondary compact" disabled={stopDisabled} onClick={stopPlayback}>■ 停止试听</button>
        </div>}
      </div>
    </div>
    {canDatasetEval && (!checkedJob || operation === 'start') && <div className="ai-eval-banner ai-eval-info" role="status">正在确认推理任务…</div>}
    {busyJob && job ? <div id="evalRunning" className="ai-eval-box" role="status">
      <div className="ai-eval-line"><strong>{cancelling ? '正在停止推理并清理临时文件…' : '正在批量推理测试集'}</strong>
        <span className="ai-eval-badge">已耗时 {formatTime(job.elapsed_ms)} · 预计剩余 {job.eta_ms === null || cancelling ? '—' : formatTime(job.eta_ms)}</span></div>
      <progress aria-label="推理进度" value={job.completed_samples} max={job.total_samples} />
      <div className="ai-eval-line"><span>进度：<strong>{job.completed_samples} / {job.total_samples}</strong> 样本 · 当前样本：{job.current_sample_name ?? '—'}</span>
        <span>漏检 {metrics.ngOk} 条 · 误杀 {metrics.okNg} 条 · 失败 {job.failed_samples} 条</span></div>
      <div>{defaultThreshold === null ? (override === null ? '暂用 0.50（默认阈值未解析）' : '默认阈值未解析') : `默认阈值 ${formatThreshold(defaultThreshold)}`}
        {override !== null && ` · 试算阈值 ${formatThreshold(override)}`} · 停止后保留已完成的结果。</div>
    </div> : showResults ? <>
      {subTab === 'eval' && <EvalDashboard key={job.job_id} results={results} metrics={metrics} threshold={threshold} defaultThreshold={defaultThreshold}
        setOverride={setOverride} filter={filter} setFilter={setFilter} errors={errors} notlabel={jobScan?.summary?.notlabel_samples ?? metrics.nlOk + metrics.nlNg}
        csvDisabled={!canDatasetEval || !!operation || jobScan?.scan_id !== job.scan_id} saveCsv={saveCsv} saveReport={saveReport}
        canDatasetEval={canDatasetEval} selectedSampleIds={selectedSampleIds} selectSamples={selectSamples} clearSampleSelection={clearSampleSelection}
        openExport={openCategoryExport} openSelectedExport={openSelectedExport} exportSingleSample={exportSingleSample} openStft={row => {
          const outcome = sampleOutcome(row, threshold);
          if (outcome !== 'NG_to_OK' && outcome !== 'OK_to_NG') setStftShowAll(true);
          setSelectedSampleId(row.sample_id); setSubTab('stft');
        }}
        renderPlay={row => <button type="button" className="secondary compact ai-eval-play-btn" disabled={rowPlaying(row) ? stopDisabled : playDisabled}
          onClick={() => rowPlaying(row) ? stopPlayback() : playSample(row)}>{rowPlaying(row) ? '■ 停止' : '▶ 试听'}</button>} />}
      <AiDatasetStftView key={`stft:${job.job_id}`} active={subTab === 'stft'} canEval={canDatasetEval} jobId={job.job_id} results={results}
        trialThreshold={threshold} sampleId={selectedSampleId} selectSample={setSelectedSampleId} showAll={stftShowAll} setShowAll={setStftShowAll}
        playback={playback} playbackActive={playbackActive} playDisabled={playDisabled} stopDisabled={stopDisabled} play={playSample} stop={stopPlayback}
        openExport={openCategoryExport} transport={datasetEvalTransport} />
      <AiDatasetExportView key={`export:${job.job_id}`} active={subTab === 'export'} canEval={canDatasetEval} jobId={job.job_id} results={results}
        scope={exportScope} setScope={setExportScope} selectedSampleIds={selectedSampleIds} clearSampleSelection={clearSampleSelection}
        trialThreshold={threshold} excludeNotlabel={jobScan?.scan_id === job.scan_id ? jobScan.exclude_notlabel : null}
        backToEval={() => setSubTab('eval')} backToStft={() => setSubTab('stft')} transport={datasetEvalTransport} exportSession={exportSession} />
    </> : showPreview ? <ScanPreview scan={scan} preview={preview} start={() => start()} startDisabled={startDisabled} paging={paging} changePage={changePreviewPage} />
    : job && !scanning ? <div className="ai-eval-box" role="status">正在读取推理结果…</div>
    : !scanning && <div id="evalEmpty" className="ai-eval-box ai-eval-empty">
      <h3>请选择本地测试集根目录开始批量评估</h3>
      <p>系统扫描 OK / NG / NOTLABEL 文件夹，支持拆分的通道文件自动配对及单文件多声道 WAV。</p>
      <pre>{'测试集根目录\\\n├── OK\\  motor_CH2.wav + motor_CH4.wav（CH2 + CH4 配对）\n├── NG\\  motor_02.wav（2 声道 WAV）\n└── NOTLABEL\\  unknown.wav'}</pre>
      <button type="button" className="primary compact" disabled={controlsLoading || !!operation} onClick={() => pickDirectory(true)}>选择测试集目录并扫描</button>
    </div>}
  </div>;
}

const morphologyLabels = { split_channels: '拆分通道', multi_channel_wav: '多声道 WAV', single_channel_wav: '单声道 WAV' };
function mappingText(row: ScanSample) {
  return row.channel_mapping.mapped_channels.map(ch => `CH${ch.source_channel_number} → AI[${ch.ai_channel_index}]`).join(', ')
    + (row.channel_mapping.strategy === 'ordinal_fallback' ? '（顺序映射）' : '');
}

function ScanPreview({ scan, preview, start, startDisabled, paging, changePage }: {
  scan: ScanSnapshot; preview: Preview | null; start: () => void; startDisabled: boolean; paging: boolean;
  changePage: (kind: 'samples' | 'warnings', next: boolean) => void;
}) {
  const s = scan.summary;
  function pageControls({ page, previous }: ScanRows<unknown>, kind: keyof Preview) {
    return <div className="ai-eval-pager">
      <button type="button" className="secondary compact" disabled={paging || !previous.length} onClick={() => changePage(kind, false)}>上一页</button>
      <span>{page.total ? page.offset + 1 : 0}–{page.next_offset} / {page.total}</span>
      <button type="button" className="secondary compact" disabled={paging || !page.has_more} onClick={() => changePage(kind, true)}>下一页</button>
    </div>;
  }
  return <div id="evalPreview" className="ai-eval-stack">
    {scan.phase === 'ready' && <div className="ai-eval-banner ai-eval-info">目录扫描完成：请核对通道匹配与异常文件。
      <button type="button" className="primary compact" disabled={startDisabled} onClick={start}>确认并开始推理 ({s?.total_samples} 样本)</button></div>}
    {s && <div className="ai-eval-cards">
      <StatCard label="OK 标注样本" value={s.ok_samples} tone="ok">计入误杀统计</StatCard>
      <StatCard label="NG 标注样本" value={s.ng_samples} tone="ng">计入漏检统计</StatCard>
      <StatCard label="NOTLABEL 未标注" value={s.notlabel_samples}>{scan.exclude_notlabel ? `已排除 ${s.excluded_notlabel_samples} 样本 · ${s.excluded_notlabel_files} 文件` : '不计入有标签指标'}</StatCard>
      <StatCard label="通道匹配形态" value={`${s.split_channels_samples} 配对 · ${s.multi_channel_samples} 多声道`}>{s.single_channel_samples} 单声道</StatCard>
      <StatCard label="跳过异常文件" value={s.corrupt_files} tone="warning">另忽略 {s.ignored_files} 个文件</StatCard>
    </div>}
    {!preview && paging && <span role="status">正在加载扫描明细…</span>}
    {preview && <><section className="ai-eval-box">
      <h3>通道配对明细预览</h3>
      <div className="ai-eval-table-wrap"><table className="ai-eval-table">
        <colgroup><col style={{ width: '28%' }} /><col style={{ width: '11%' }} /><col style={{ width: '15%' }} /><col style={{ width: '28%' }} /><col style={{ width: '18%' }} /></colgroup>
        <thead><tr><th>样本名称</th><th>目录标签</th><th>存放形态</th><th>原始通道 → 送入 AI</th><th>状态</th></tr></thead>
        <tbody>{preview.samples.page.items.map(row => <tr key={row.sample_id}>
          <td>{row.name}</td><td>{row.true_label}</td><td>{morphologyLabels[row.morphology]}</td>
          <td>{row.channels.map(ch => `CH${ch.number}`).join(', ')} · {mappingText(row) || '—'}</td>
          <td>{row.unready_reason ? `未就绪：${row.unready_reason}` : '就绪'}</td>
        </tr>)}</tbody></table></div>
      {pageControls(preview.samples, 'samples')}
    </section>
    {preview.warnings.page.total > 0 && <section className="ai-eval-box">
      <h3>扫描警告与跳过文件</h3>
      <div className="ai-eval-table-wrap"><table className="ai-eval-table">
        <colgroup><col style={{ width: '45%' }} /><col style={{ width: '55%' }} /></colgroup>
        <thead><tr><th>文件路径</th><th>状态 / 诊断</th></tr></thead>
        <tbody>{preview.warnings.page.items.map((row, i) => <tr key={preview.warnings.page.offset + i}><td>{row.path}</td><td>警告：{row.message}</td></tr>)}</tbody>
      </table></div>
      {pageControls(preview.warnings, 'warnings')}
    </section>}</>}
  </div>;
}

function formatTime(ms: number) {
  const seconds = Math.floor(ms / 1000);
  return `${String(Math.floor(seconds / 60)).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`;
}
const percent = (n: number | null) => n === null ? '—' : `${(n * 100).toFixed(1)}%`;

function StatCard({ label, value, children, tone, onClick }: { label: string; value: ReactNode; children: ReactNode; tone?: string; onClick?: () => void }) {
  const className = `ai-eval-card${tone ? ` ai-eval-${tone}` : ''}`;
  const body = <><span>{label}</span><strong>{value}</strong><small>{children}</small></>;
  return onClick ? <button type="button" className={className} onClick={onClick}>{body}</button> : <div className={className}>{body}</div>;
}

const outcomeText: Record<Outcome, string> = { NG_to_OK: '漏检 NG→OK', OK_to_NG: '误杀 OK→NG', NOTLABEL_as_NG: '未标注 · 判为 NG',
  NOTLABEL_as_OK: '未标注 · 判为 OK', FAILED: 'FAILED', PENDING: 'PENDING', TP_OK: '正确放行', TN_NG: '正确拦截' };
const filterOptions: [EvalFilter, string][] = [['misclassified', '全部错判'], ['fn', '漏检 NG→OK'], ['fp', '误杀 OK→NG'],
  ['notlabel', 'NOTLABEL'], ['failed', '推理失败'], ['tp_ok', '正确放行'], ['tn_ng', '正确拦截'], ['all', '全部样本']];
const tablePageSize = 50;

function EvalDashboard({ results, metrics, threshold, defaultThreshold, setOverride, filter, setFilter, errors, notlabel, csvDisabled, saveCsv, saveReport,
  canDatasetEval, selectedSampleIds, selectSamples, clearSampleSelection, openExport, openSelectedExport, exportSingleSample, openStft, renderPlay }: {
  results: EvalSampleResult[]; metrics: ReturnType<typeof computeEvalMetrics>; threshold: number; defaultThreshold: number | null;
  setOverride: (threshold: number | null) => void; filter: EvalFilter; setFilter: (filter: EvalFilter) => void;
  errors: number; notlabel: number; csvDisabled: boolean; saveCsv: () => void; saveReport: () => void;
  canDatasetEval: boolean; selectedSampleIds: ReadonlySet<number>; selectSamples: (rows: readonly EvalSampleResult[], checked: boolean) => void; clearSampleSelection: () => void;
  openExport: () => void; openSelectedExport: () => void; exportSingleSample: (sampleId: number) => void;
  openStft: (row: EvalSampleResult) => void; renderPlay: (row: EvalSampleResult) => ReactNode;
}) {
  const [search, setSearch] = useState('');
  const [sort, setSort] = useState<EvalSort>('severity');
  const [numberDraft, setNumberDraft] = useState<string | null>(null);
  const [page, setPage] = useState(0);
  const rows = useMemo(() => filterAndSortSamples(results, threshold, filter, sort, search), [results, threshold, filter, sort, search]);
  const shownPage = Math.min(page, Math.max(0, Math.ceil(rows.length / tablePageSize) - 1));
  const offset = shownPage * tablePageSize;
  const visibleRows = rows.slice(offset, offset + tablePageSize);
  const selectedCount = selectedSampleIds.size;
  const pageSelected = visibleRows.length > 0 && visibleRows.every(row => selectedSampleIds.has(row.sample_id));
  const pagePartiallySelected = !pageSelected && visibleRows.some(row => selectedSampleIds.has(row.sample_id));
  const pageCheckbox = useRef<HTMLInputElement>(null);
  useEffect(() => { pageCheckbox.current!.indeterminate = pagePartiallySelected; }, [pagePartiallySelected]);
  const changeFilter = (value: EvalFilter) => { setPage(0); setFilter(value); };
  const changeThreshold = (value: number | null) => { setPage(0); setOverride(value); };
  const cell = (key: EvalFilter, count: number, label: string, tone: string) => <td className={`ai-eval-${tone}`}>
    <button type="button" aria-pressed={filter === key} onClick={() => changeFilter(key)}><strong>{count}</strong> {label}</button>
  </td>;
  const m = metrics;
  const filterCounts: Record<EvalFilter, number> = { misclassified: m.ngOk + m.okNg, fn: m.ngOk, fp: m.okNg, notlabel, failed: m.failedCount,
    tp_ok: m.okOk, tn_ng: m.ngNg, all: results.length };
  return <div id="evalPopulated" className="ai-eval-stack">
    <div className="ai-eval-box ai-eval-threshold">
      <div className="ai-eval-threshold-values">
        <label className="ai-eval-threshold-label" htmlFor="ai-eval-threshold-range">试算合格阈值</label>
        <input id="ai-eval-threshold-range" type="range" min="0" max="1" step="0.01" value={threshold}
          onChange={e => { setNumberDraft(null); changeThreshold(e.target.valueAsNumber); }} />
        <input aria-label="试算合格阈值数值" type="number" min="0" max="1" step="0.01" value={numberDraft ?? formatThreshold(threshold)}
          onChange={e => { setNumberDraft(e.target.value); if (isProbability(e.target.valueAsNumber)) changeThreshold(e.target.valueAsNumber); }}
          onBlur={() => setNumberDraft(null)} />
        <button type="button" className="secondary compact" onClick={() => { setNumberDraft(null); changeThreshold(null); }}>恢复默认 ({formatThreshold(defaultThreshold ?? fallbackThreshold)})</button>
        <span className="ai-eval-badge ai-eval-threshold-delta">{defaultThreshold === null ? '默认阈值未解析 · 0.50 为预览值'
          : threshold === defaultThreshold ? '= 默认阈值' : `较默认 ${threshold > defaultThreshold ? '+' : '−'}${Math.abs(threshold - defaultThreshold).toFixed(3)}`}</span>
      </div>
      <div className="ai-eval-threshold-actions">
        <button type="button" className="secondary compact" disabled={csvDisabled} onClick={saveReport} title="支持导出 HTML、PDF 或 Excel (.xlsx) 格式评估报告">⬇ 导出评估报告</button>
        <button type="button" className="secondary compact" disabled={csvDisabled} onClick={saveCsv}>⬇ 导出明细 CSV</button>
        <button type="button" className="primary compact" onClick={openExport}>导出错误音频 ({errors}) →</button>
      </div>
    </div>
    <div className="ai-eval-cards">
      <StatCard onClick={() => changeFilter('all')} label="总体准确率" tone="ok" value={percent(m.accuracy)}>{m.okOk + m.ngNg} / {m.okOk + m.okNg + m.ngOk + m.ngNg} 判定正确</StatCard>
      <StatCard onClick={() => changeFilter('fn')} label="漏检 NG→OK" tone="ng" value={m.ngOk}>漏检率 {percent(m.missRate)}</StatCard>
      <StatCard onClick={() => changeFilter('fp')} label="误杀 OK→NG" tone="warning" value={m.okNg}>误杀率 {percent(m.falsePositiveRate)}</StatCard>
      <StatCard onClick={() => changeFilter('tn_ng')} label="NG 检出召回 / 精确率" value={`${percent(m.ngRecall)} / ${percent(m.ngPrecision)}`}>F1-Score：{m.ngF1?.toFixed(3) ?? '—'}</StatCard>
      <StatCard onClick={() => changeFilter(notlabel ? 'notlabel' : 'failed')} label="NOTLABEL & 失败样本" value={`OK ${m.nlOk} · NG ${m.nlNg}`}>推理失败 {m.failedCount} · 待推理 {m.pendingCount}</StatCard>
    </div>
    <div className="ai-eval-analytics">
      <section className="ai-eval-box">
        <h3>2×2 混淆矩阵（点击筛选）</h3>
        <table className="ai-eval-matrix">
          <colgroup><col style={{ width: '34%' }} /><col style={{ width: '33%' }} /><col style={{ width: '33%' }} /></colgroup>
          <thead><tr><th>真实 / 预测</th><th>预测 OK</th><th>预测 NG</th></tr></thead>
          <tbody><tr><th>真实 OK ({m.okOk + m.okNg})</th>{cell('tp_ok', m.okOk, '正确放行', 'ok')}{cell('fp', m.okNg, '误杀 OK→NG', 'warning')}</tr>
            <tr><th>真实 NG ({m.ngOk + m.ngNg})</th>{cell('fn', m.ngOk, '漏检 NG→OK', 'ng')}{cell('tn_ng', m.ngNg, '正确拦截', 'info')}</tr></tbody>
        </table>
        <small>不含 NOTLABEL、失败及待推理样本。</small>
      </section>
      <ScoreHistogram results={results} threshold={threshold} notlabel={notlabel} />
    </div>
    <section className="ai-eval-box">
      <div className="ai-eval-table-controls">
        <div className="ai-eval-pills" role="group" aria-label="样本筛选">{filterOptions.map(([key, label]) => <button type="button" className="secondary compact" key={key}
          aria-pressed={filter === key} onClick={() => changeFilter(key)}>{label} ({filterCounts[key]})</button>)}</div>
        <div className="ai-eval-search-sort">
          <input className="ai-eval-search-input" type="search" aria-label="搜索样本名或路径" placeholder="搜索样本名 / 路径" value={search} onChange={e => { setSearch(e.target.value); setPage(0); }} />
          <label className="ai-eval-sort-field"><span>排序方式</span>
            <select aria-label="样本排序" title="控制下方样本明细表的排序方式：「错判优先」会把漏检(NG→OK)与误杀(OK→NG)排在最前，并按分数偏离试算阈值越远越靠前排列"
              value={sort} onChange={e => { setSort(e.target.value as EvalSort); setPage(0); }}>
              <option value="severity">错判优先（离阈值越远越靠前）</option>
              <option value="score_asc">合格分数：从低到高</option>
              <option value="score_desc">合格分数：从高到低</option>
              <option value="name">样本名称：A → Z</option>
            </select>
          </label>
        </div>
        <div className="ai-eval-selection-bar">
          <span>已选 {selectedCount} 条</span>
          <button type="button" className="secondary compact" disabled={!rows.length} onClick={() => selectSamples(rows, true)}>全选当前筛选 ({rows.length})</button>
          <button type="button" className="secondary compact" disabled={!selectedCount} onClick={clearSampleSelection}>清空选择</button>
          <button type="button" className="primary compact" disabled={!canDatasetEval || !selectedCount} onClick={openSelectedExport}>导出已选音频 ({selectedCount}) →</button>
        </div>
      </div>
      <div className="ai-eval-table-wrap ai-eval-results-table-wrap"><table className="ai-eval-table" aria-label="推理样本明细">
        <colgroup>
          <col style={{ width: '36px' }} /><col style={{ width: '22%' }} /><col style={{ width: '8%' }} /><col style={{ width: '8%' }} />
          <col style={{ width: '11%' }} /><col style={{ width: '12%' }} /><col style={{ width: '17%' }} /><col style={{ width: '200px' }} />
        </colgroup>
        <thead><tr><th className="ai-eval-check-col"><input type="checkbox" aria-label="全选当前页" ref={pageCheckbox} checked={pageSelected}
          disabled={!visibleRows.length} onChange={() => selectSamples(visibleRows, !pageSelected)} /></th>
          <th>样本 / 原始路径</th><th>真实标签</th><th>合格分数</th><th>AI 判定</th><th>通道映射</th><th>分类 / 诊断</th><th>操作</th></tr></thead>
        <tbody>{visibleRows.map(row => {
          const outcome = sampleOutcome(row, threshold);
          const pred = predictSample(row.status, row.score, row.raw_passed, threshold);
          const selected = selectedSampleIds.has(row.sample_id);
          return <tr key={row.sample_id} data-outcome={outcome} data-selected={selected ? 'true' : undefined}>
            <td className="ai-eval-check-col"><input type="checkbox" aria-label={`选择样本 ${row.name}`} checked={selected}
              onChange={e => selectSamples([row], e.target.checked)} /></td>
            <td><strong>{row.name}</strong>{' '}<span className="ai-eval-badge">{morphologyLabels[row.morphology]}</span>
              <span className="ai-eval-path" title={row.source_files.join('\n')}>{row.source_files[0]}{row.source_file_count > 1 && ` (+${row.source_file_count - 1})`}{row.source_files_truncated && ' · 路径已截限'}</span></td>
            <td>{row.true_label}</td><td>{row.score === null ? '—' : formatThreshold(row.score)}</td>
            <td><span className={`ai-eval-badge ai-eval-${pred === 'FAILED' || pred === 'NG' ? 'ng' : pred === 'OK' ? 'ok' : 'neutral'}`}>
              {pred === 'PENDING' ? '待推理' : pred === 'FAILED' ? '推理失败' : `预测 ${pred}`}</span></td>
            <td>{mappingText(row) || '—'}</td><td>{outcomeText[outcome]}{row.message && ` · ${row.message}`}</td>
            <td><div className="ai-eval-row-actions">{renderPlay(row)}<button type="button" className="secondary compact" onClick={() => openStft(row)}>STFT</button>
              <button type="button" className="secondary compact" disabled={!canDatasetEval} onClick={() => exportSingleSample(row.sample_id)}>导出</button></div></td>
          </tr>;
        })}{rows.length === 0 && <tr><td colSpan={8}>当前筛选条件下没有样本。</td></tr>}</tbody>
      </table></div>
      <div className="ai-eval-pager"><button type="button" className="secondary compact" disabled={!shownPage} onClick={() => setPage(shownPage - 1)}>上一页</button>
        <span>{rows.length ? offset + 1 : 0}–{Math.min(rows.length, offset + tablePageSize)} / {rows.length}</span>
        <button type="button" className="secondary compact" disabled={offset + tablePageSize >= rows.length} onClick={() => setPage(shownPage + 1)}>下一页</button></div>
    </section>
  </div>;
}

const histogramWidth = 680;
const histogramHeight = 170;
const plotLeft = 35, plotRight = 658, plotBottom = 145, plotTop = 12;
const histogramColors = ['#16803e', '#c9272b', '#64748b'];
function ScoreHistogram({ results, threshold, notlabel }: { results: EvalSampleResult[]; threshold: number; notlabel: number }) {
  const [includeNotlabel, setIncludeNotlabel] = useState(true);
  const [hovered, setHovered] = useState<number | null>(null);
  const canvas = useRef<HTMLCanvasElement | null>(null);
  const showNotlabel = includeNotlabel && notlabel > 0;
  const bins = useMemo(() => computeScoreHistogram(results, showNotlabel), [results, showNotlabel]);
  const binWidth = (plotRight - plotLeft) / bins.length;
  useEffect(() => {
    const ctx = canvas.current?.getContext('2d');
    if (!ctx) return;
    const max = Math.max(1, ...bins.map(bin => Math.max(bin.ok, bin.ng, bin.notlabel)));
    const height = plotBottom - plotTop;
    ctx.clearRect(0, 0, histogramWidth, histogramHeight);
    ctx.font = '11px sans-serif';
    ctx.strokeStyle = '#dce4ee'; ctx.fillStyle = '#475569'; ctx.lineWidth = 1;
    for (let i = 0; i <= 4; i++) {
      const y = plotBottom - height * i / 4;
      ctx.beginPath(); ctx.moveTo(plotLeft, y); ctx.lineTo(plotRight, y); ctx.stroke();
      ctx.fillText(String(Math.round(max * i / 4)), 4, y + 3);
    }
    const barWidth = (binWidth - 4) / (showNotlabel ? 3 : 2);
    bins.forEach((bin, i) => (showNotlabel ? [bin.ok, bin.ng, bin.notlabel] : [bin.ok, bin.ng]).forEach((value, series) => {
      ctx.fillStyle = histogramColors[series];
      const h = value * height / max;
      ctx.fillRect(plotLeft + i * binWidth + 2 + series * barWidth, plotBottom - h, barWidth - 1, h);
    }));
    ctx.fillStyle = '#475569';
    for (let i = 0; i <= 5; i++) ctx.fillText((i / 5).toFixed(2), plotLeft + i * (plotRight - plotLeft) / 5 - 10, histogramHeight - 6);
    const x = plotLeft + threshold * (plotRight - plotLeft);
    ctx.strokeStyle = '#1d5fd6'; ctx.lineWidth = 2; ctx.setLineDash([5, 3]);
    ctx.beginPath(); ctx.moveTo(x, plotTop); ctx.lineTo(x, plotBottom); ctx.stroke(); ctx.setLineDash([]);
  }, [bins, binWidth, threshold, showNotlabel]);
  const bin = hovered === null ? null : bins[hovered];
  const readout = bin ? `区间 ${bin.start.toFixed(2)}–${bin.end.toFixed(2)}：真实 OK ${bin.ok} · 真实 NG ${bin.ng}${showNotlabel ? ` · NOTLABEL ${bin.notlabel}` : ''}`
    : '悬停柱状图查看区间明细';
  return <section className="ai-eval-box">
    <div className="ai-eval-hist-head"><h3>AI 合格分数分布（0.00–1.00）</h3>
      <span className="ai-eval-badge ai-eval-hist-readout" title={readout}>{readout}</span></div>
    <canvas ref={canvas} className="ai-eval-histogram" width={histogramWidth} height={histogramHeight} role="img" aria-label="合格分数的 20 区间直方图"
      onMouseMove={e => {
        const bounds = e.currentTarget.getBoundingClientRect();
        const x = (e.clientX - bounds.left) * histogramWidth / bounds.width;
        setHovered(x >= plotLeft && x <= plotRight ? Math.min(bins.length - 1, Math.floor((x - plotLeft) / binWidth)) : null);
      }} onMouseLeave={() => setHovered(null)} />
    <div className="ai-eval-legend">
      <span className="ai-eval-legend-ok">真实 OK</span><span className="ai-eval-legend-ng">真实 NG</span>
      {showNotlabel && <span className="ai-eval-legend-nl">NOTLABEL</span>}
      <span>蓝色虚线：试算阈值 {formatThreshold(threshold)}</span>
      {notlabel > 0 && <label className="ai-eval-legend-toggle"><input type="checkbox" checked={includeNotlabel} onChange={e => setIncludeNotlabel(e.target.checked)} />图上显示 NOTLABEL</label>}
    </div>
  </section>;
}
