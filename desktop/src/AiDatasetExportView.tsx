import { useCallback, useEffect, useMemo, useState } from 'react';
import { errorMessage } from './backend';
import {
  allExportOutcomes, buildExportTreePreview, buildSelectedExportTreePreview, count, diagnosticRow, errorRow,
  exportCategories, formatThreshold, isId, readEvalPage, record,
  type DiagnosticRow, type EvalError, type EvalPage, type EvalSampleResult, type ExportCategory, type ExportErrorsResult, type ExportMode,
} from './aiDatasetEvalData';
import type { DatasetEvalTransport } from './AiDatasetEvalTab';

type Receipt = Extract<ExportErrorsResult, { phase: 'completed' }>;
type ExportInput = { job_id: string; threshold: number; export_dir: string; mode: ExportMode; summary_csv: boolean }
  & ({ categories: ExportCategory[]; sample_ids?: never } | { sample_ids: number[]; categories?: never });
type Run = { input: ExportInput; id?: string };
type ExportProblem = { error: EvalError } & (
  | { unconfirmed: true; target: string; resume?: never }
  | { unconfirmed?: false; resume?: Run }
);
type ExportEntry = { target: string; problem?: ExportProblem; receipt?: Receipt };
type ExportSessionState = { run: Run | null; byJob: ReadonlyMap<string, ExportEntry> };
const emptyExportSession: ExportSessionState = { run: null, byJob: new Map() };
type PagePosition = { offset: number; previous: number[] };
const categoryLabels: Record<ExportCategory, string> = {
  NG_to_OK: '漏检样本（NG 判为 OK）', OK_to_NG: '误杀样本（OK 判为 NG）',
  FAILED: '推理失败样本（损坏 / 时长不足 / 超时）', NOTLABEL_as_NG: 'NOTLABEL 预测为 NG（疑似不良待复核）',
};
const absolutePath = (path: unknown): path is string => isId(path) && !path.includes('\0') && /^(?:[a-z]:[\\/]|[\\/]{2}[^\\/]+[\\/][^\\/]+)/i.test(path);
const invalidExport = () => new Error('错误音频导出后端回执无效。');

function readReceipt(status: Record<string, unknown>, id: string, exportDir: string): Receipt {
  const { exported_samples, copied_files, summary_csv_path, error_count } = status;
  const category_counts = record(status.category_counts);
  if (!count(exported_samples) || !count(copied_files) || !count(error_count) || !(summary_csv_path === null || absolutePath(summary_csv_path))
    || !category_counts || Object.entries(category_counts).some(([key, value]) => !allExportOutcomes.some(valid => valid === key) || !count(value))) throw invalidExport();
  return { export_id: id, export_dir: exportDir, phase: 'completed', fatal_error: null, exported_samples, copied_files, summary_csv_path, error_count, category_counts };
}

// The session owner outlives navigation. Rust has one export slot per session.
export function useDatasetExportSession(canEval: boolean, { rpc, poll }: DatasetEvalTransport, scope?: object) {
  const [saved, setSaved] = useState(() => ({ scope, session: emptyExportSession }));
  const session = saved.scope === scope ? saved.session : emptyExportSession;
  const { run } = session;

  const setSession = useCallback((update: (previous: ExportSessionState) => ExportSessionState) => {
    setSaved(previous => {
      if (previous.scope !== scope) return previous;
      const session = update(previous.session);
      return session === previous.session ? previous : { scope, session };
    });
  }, [scope]);

  useEffect(() => {
    setSaved(previous => previous.scope === scope ? previous : { scope, session: emptyExportSession });
  }, [scope]);

  useEffect(() => {
    // Once admitted, finish tracking the request even if actions are temporarily disabled.
    // Cancelling the ACK read here would leave no ID and risk submitting the copy twice.
    if (!run) return;
    const { job_id: jobId, export_dir: target } = run.input;
    const id = run.id;
    function finish(outcome: Omit<ExportEntry, 'target'>) {
      setSession(previous => ({ run: null, byJob: new Map(previous.byJob).set(jobId, { target, ...outcome }) }));
    }
    return poll(async current => {
      try {
        if (!id) {
          const ack = record(await rpc('ai.dataset_eval_export_errors', run.input));
          if (!current()) return false;
          if (!isId(ack?.export_id) || ack.phase !== 'running') throw Object.assign(invalidExport(), { requestMayHaveBeenSent: true });
          const identified = { ...run, id: ack.export_id };
          setSession(previous => ({ ...previous, run: identified }));
          return false;
        }
        const status = record(await rpc('ai.dataset_eval_export_status', { export_id: id }));
        if (!current()) return false;
        if (!status || status.export_id !== id || status.export_dir !== target) throw invalidExport();
        if (status.phase === 'running' && status.fatal_error === null) return true;
        if (status.phase === 'completed' && status.fatal_error === null) {
          finish({ receipt: readReceipt(status, id, target) });
        } else if ((status.phase === 'failed' || status.phase === 'cancelled') && errorRow(status.fatal_error)) {
          finish({ problem: { error: status.fatal_error } });
        } else throw invalidExport();
      } catch (error) {
        if (!current()) return false;
        const details = record(error);
        const code = isId(details?.code) ? details.code : '';
        const issue = { code, message: errorMessage(error) };
        // A lost start receipt cannot be read back without an ID. A lost status receipt can.
        finish({ problem: !id && details?.requestMayHaveBeenSent === true
          ? { error: issue, unconfirmed: true, target }
          : { error: issue, resume: id && code !== 'DATASET_EVAL_NOT_FOUND' ? { ...run, id } : undefined } });
      }
      return false;
    });
  }, [run, rpc, poll, setSession]);

  function begin(attempt: Run) {
    if (!canEval) return;
    const { job_id: jobId, export_dir: target } = attempt.input;
    setSession(previous => {
      const entry = previous.byJob.get(jobId);
      if (previous.run || entry?.problem?.unconfirmed) return previous;
      const byJob = new Map(previous.byJob);
      if (!attempt.id && !absolutePath(target)) {
        const problem = { error: { code: '', message: '请选择有效的导出目标绝对路径。' } };
        return { ...previous, byJob: byJob.set(jobId, { ...entry, target, problem }) };
      }
      return { run: attempt, byJob: byJob.set(jobId, { target }) };
    });
  }

  function acknowledge(jobId: string) {
    if (!canEval) return;
    setSession(previous => {
      const entry = previous.byJob.get(jobId);
      if (!entry?.problem?.unconfirmed) return previous;
      return { ...previous, byJob: new Map(previous.byJob).set(jobId, { target: entry.target }) };
    });
  }

  return { ...session, begin, acknowledge };
}

export type DatasetExportSession = ReturnType<typeof useDatasetExportSession>;

export function AiDatasetExportView({ active, canEval, jobId, results, trialThreshold, excludeNotlabel, scope, setScope, selectedSampleIds, clearSampleSelection,
  backToEval, backToStft, transport: { rpc }, exportSession }: {
  active: boolean; canEval: boolean; jobId: string; results: EvalSampleResult[]; trialThreshold: number; excludeNotlabel: boolean | null;
  scope: 'categories' | 'selected'; setScope: (scope: 'categories' | 'selected') => void;
  selectedSampleIds: ReadonlySet<number>; clearSampleSelection: () => void;
  backToEval: () => void; backToStft: () => void; transport: DatasetEvalTransport; exportSession: DatasetExportSession;
}) {
  const { run, byJob, begin, acknowledge } = exportSession;
  const entry = byJob.get(jobId);
  const { receipt, problem } = entry ?? {};
  const resume = problem?.resume;
  const [categories, setCategories] = useState<ExportCategory[]>(['NG_to_OK', 'OK_to_NG']);
  const [directory, setDirectory] = useState(entry?.target ?? '');
  const [mode, setMode] = useState<ExportMode>('raw_all_channels');
  const [summaryCsv, setSummaryCsv] = useState(true);
  const [picking, setPicking] = useState(false);
  const [pickerError, setPickerError] = useState('');
  const [pageRequest, setPageRequest] = useState<PagePosition | null>(null);
  const [errorPage, setErrorPage] = useState<{ page: EvalPage<DiagnosticRow>; previous: number[] } | null>(null);
  const [pageError, setPageError] = useState('');
  const target = directory.trim();
  const selectedCategories = useMemo(() => excludeNotlabel === false ? categories : categories.filter(category => category !== 'NOTLABEL_as_NG'),
    [categories, excludeNotlabel]);
  const preview = useMemo(() => buildExportTreePreview(results, trialThreshold, selectedCategories, mode, target, summaryCsv),
    [results, trialThreshold, selectedCategories, mode, target, summaryCsv]);
  const selectedPreview = useMemo(() => buildSelectedExportTreePreview(results, selectedSampleIds, trialThreshold, mode, target, summaryCsv),
    [results, selectedSampleIds, trialThreshold, mode, target, summaryCsv]);
  const locked = !canEval || !!run;
  const canStart = !locked && !picking && !!target && !resume && !problem?.unconfirmed;
  const selectedScope = scope === 'selected';
  const canRunSelected = canStart && selectedPreview.totalSamples > 0;
  const canRun = selectedScope ? canRunSelected : canStart && preview.totalSamples > 0;

  useEffect(() => {
    if (!active || !canEval) { setPicking(false); return; }
    if (!picking) return;
    let current = true;
    void rpc('ai.dataset_eval_pick_export_dir').then(value => {
      if (!current) return;
      const reply = record(value);
      if (reply?.canceled === true) return;
      if (reply?.canceled !== false || !absolutePath(reply.export_dir)) throw invalidExport();
      setDirectory(reply.export_dir);
    }).catch(error => { if (current) setPickerError(errorMessage(error)); })
      .finally(() => { if (current) setPicking(false); });
    return () => { current = false; };
  }, [active, canEval, picking, rpc]);

  useEffect(() => {
    setErrorPage(null);
    setPageError('');
    setPageRequest(receipt?.error_count ? { offset: 0, previous: [] } : null);
  }, [receipt]);

  useEffect(() => {
    if (!canEval || !receipt || !pageRequest) return;
    let current = true;
    const { offset, previous } = pageRequest;
    setPageError('');
    void rpc('ai.dataset_eval_export_error_rows', { export_id: receipt.export_id, offset, limit: 100 }).then(value => {
      if (!current) return;
      const page = readEvalPage(value, diagnosticRow, offset);
      if (page.total !== receipt.error_count) throw new Error('测试集评估分页回执无效。');
      setErrorPage({ page, previous });
      setPageRequest(null);
    }).catch(error => { if (current) setPageError(errorMessage(error)); });
    return () => { current = false; };
  }, [canEval, receipt, pageRequest, rpc]);

  function start() {
    if (!canRun) return;
    setPickerError('');
    const common = { job_id: jobId, threshold: trialThreshold, mode, export_dir: target, summary_csv: summaryCsv };
    const input: ExportInput = selectedScope ? { ...common, sample_ids: [...selectedSampleIds].sort((a, b) => a - b) }
      : { ...common, categories: selectedCategories };
    begin({ input });
  }

  if (!active) return null;
  return <section id="evalExport" className="ai-eval-stack" aria-label="导出错误音频">
    <div className="ai-eval-scope-tabs" role="group" aria-label="导出范围">
      <button type="button" className="secondary compact" aria-pressed={!selectedScope} onClick={() => setScope('categories')}>按错判类别导出</button>
      <button type="button" className="secondary compact" aria-pressed={selectedScope} onClick={() => setScope('selected')}>按列表勾选导出 ({selectedSampleIds.size})</button>
    </div>
    {selectedScope ? <div className="ai-eval-banner ai-eval-info">
      <span>当前导出将按列表已勾选的 {selectedSampleIds.size} 条样本导出，并依据试算阈值 {formatThreshold(trialThreshold)} 划分归属文件夹；不会移动或修改原始文件。</span>
      <button type="button" className="secondary compact" onClick={backToEval}>返回列表调整勾选</button>
    </div> : <div className="ai-eval-banner ai-eval-info">
      <span>当前导出将依据试算阈值 {formatThreshold(trialThreshold)} 自动筛选错判样本，分类复制音频；不会移动或修改原始文件。</span>
      <button type="button" className="secondary compact" onClick={backToEval}>返回调整阈值</button>
    </div>}
    {run && <div className="ai-eval-banner ai-eval-info" role="status">正在导出{run.input.sample_ids ? '已选' : '错误'}音频… {run.input.export_dir}</div>}
    {problem && <div className={`ai-eval-banner ${problem.unconfirmed ? 'ai-eval-warning' : 'ai-eval-error'}`} role="alert">
      <span>{problem.unconfirmed ? '导出启动未确认' : problem.resume ? '导出状态读取失败' : '导出失败'}：
        {problem.error.code && `${problem.error.code} · `}{problem.error.message}
        {problem.unconfirmed ? <>。无法确认导出是否已启动。请先检查原目标目录 <strong>{problem.target}</strong>，确认后再重新导出。</>
          : !problem.resume && (problem.error.code === 'EXPORT_DIR_CONFLICT' ? '。请选择测试集之外的其他目录。'
            : problem.error.code === 'IO_ERROR' ? '。请检查目标目录是否存在且可写。' : '')}</span>
      {problem.unconfirmed ? <button type="button" className="secondary compact" disabled={!canEval} onClick={() => acknowledge(jobId)}>已核对目标目录，解锁重新导出</button>
        : resume ? <button type="button" className="secondary compact" disabled={locked} onClick={() => begin(resume)}>重试读取导出状态</button>
          : <button type="button" className="secondary compact" disabled={!canRun} onClick={start}>重试导出</button>}
    </div>}
    {receipt && <div className="ai-eval-banner ai-eval-ok" role="status">
      <span>导出完成：{receipt.exported_samples} 个样本 · {receipt.copied_files} 个 WAV 文件 · {receipt.export_dir}
        {receipt.summary_csv_path && ` · summary.csv：${receipt.summary_csv_path}`}</span>
    </div>}
    {receipt && receipt.error_count > 0 && <section className="ai-eval-box" aria-label="导出文件错误">
      <h3>{receipt.error_count} 条文件错误</h3>
      {pageError && <div className="ai-eval-banner ai-eval-warning" role="alert">读取错误明细失败：{pageError}
        <button type="button" className="secondary compact" disabled={!canEval} onClick={() => setPageRequest({ ...pageRequest! })}>重试读取错误明细</button></div>}
      {pageRequest && !pageError && canEval && <span role="status">正在加载错误明细…</span>}
      {errorPage && <>
        <div className="ai-eval-table-wrap"><table className="ai-eval-table">
          <colgroup><col style={{ width: '45%' }} /><col style={{ width: '55%' }} /></colgroup>
          <thead><tr><th>文件路径</th><th>错误原因</th></tr></thead>
          <tbody>{errorPage.page.items.map(({ path, message }, i) => <tr key={errorPage.page.offset + i}><td>{path}</td><td>{message}</td></tr>)}</tbody></table></div>
        <div className="ai-eval-pager">
          <button type="button" className="secondary compact" disabled={!canEval || !!pageRequest || !errorPage.previous.length}
            onClick={() => setPageRequest({ offset: errorPage.previous.at(-1)!, previous: errorPage.previous.slice(0, -1) })}>上一页</button>
          <span>{errorPage.page.offset + 1}–{errorPage.page.next_offset} / {receipt.error_count}</span>
          <button type="button" className="secondary compact" disabled={!canEval || !!pageRequest || !errorPage.page.has_more}
            onClick={() => setPageRequest({ offset: errorPage.page.next_offset, previous: [...errorPage.previous, errorPage.page.offset] })}>下一页</button>
        </div>
      </>}
    </section>}
    <div className="ai-eval-export-layout">
      <div className="ai-eval-box">
        {selectedScope ? <>
          <div className="ai-eval-line"><h3>1. 已勾选列表样本</h3><span className="ai-eval-badge">共 {selectedPreview.totalSamples} 个样本 · {selectedPreview.totalFiles} 个文件</span></div>
          <div className="ai-eval-selected-summary">
            {allExportOutcomes.map(outcome => {
              const { samples, files } = selectedPreview.categoryCounts[outcome];
              return samples > 0 && <span className="ai-eval-badge" key={outcome}>{outcome} · {samples} 样本 / {files} 文件</span>;
            })}
            <button type="button" className="secondary compact" disabled={locked || !selectedSampleIds.size} onClick={clearSampleSelection}>清空勾选</button>
          </div>
        </> : <>
          <div className="ai-eval-line"><h3>1. 选择要导出的错误 / 异常类别</h3><span className="ai-eval-badge">共 {preview.totalSamples} 个样本 · {preview.totalFiles} 个文件</span></div>
          <div className="ai-eval-stack">{exportCategories.map(category => {
            const { samples, files } = preview.categoryCounts[category];
            const unavailable = excludeNotlabel !== false && category === 'NOTLABEL_as_NG';
            return <label className="ai-eval-line ai-eval-export-category" key={category}>
              <span className="ai-eval-inline"><input type="checkbox" checked={selectedCategories.includes(category)} disabled={locked || unavailable} onChange={e => {
                setCategories(exportCategories.filter(item => item === category ? e.target.checked : selectedCategories.includes(item)));
              }} />{categoryLabels[category]}</span><span className="ai-eval-badge">{unavailable
                ? (excludeNotlabel === null ? '待恢复（暂不包含）' : '已排除（未推理）') : `${samples} 样本 / ${files} 文件`}</span>
            </label>;
          })}</div>
        </>}
        <div className="ai-eval-field">
          <h3><label htmlFor="ai-eval-export-dir">2. 导出目标文件夹</label></h3>
          <div className="ai-eval-inline ai-eval-folder"><input id="ai-eval-export-dir" aria-label="导出目标文件夹" type="text" value={directory}
            disabled={locked || picking} onChange={e => setDirectory(e.target.value)} placeholder="请选择与测试集不重叠的绝对目录" />
            <button type="button" className="secondary compact" disabled={locked || picking} onClick={() => { setPickerError(''); setPicking(true); }}>浏览目录</button></div>
          {pickerError && <div className="ai-eval-banner ai-eval-error" role="alert">选择导出目录失败：{pickerError}</div>}
        </div>
        <div className="ai-eval-stack" role="group" aria-labelledby="ai-eval-export-mode">
          <h3 id="ai-eval-export-mode">3. 音频文件复制方式</h3>
          <label className="ai-eval-inline"><input type="radio" name="ai-eval-export-mode" value="raw_all_channels" checked={mode === 'raw_all_channels'}
            disabled={locked} onChange={() => setMode('raw_all_channels')} />原样复制该样本的全部原始文件（保留配对通道）</label>
          <label className="ai-eval-inline"><input type="radio" name="ai-eval-export-mode" value="ai_selected_only" checked={mode === 'ai_selected_only'}
            disabled={locked} onChange={() => setMode('ai_selected_only')} />仅复制送入 AI 的通道（多声道文件只保留所选通道）</label>
        </div>
        <label className="ai-eval-inline"><input type="checkbox" checked={summaryCsv} disabled={locked} onChange={e => setSummaryCsv(e.target.checked)} />
          <span>同时在导出根目录生成 <code>summary.csv</code>（记录标签、得分、阈值及文件映射）</span></label>
      </div>
      <div className="ai-eval-box ai-eval-export-preview">
        <div className="ai-eval-line"><h3>导出目录结构实时预览</h3><span className="ai-eval-badge ai-eval-info">只读复制 · 不覆盖原文件</span></div>
        <pre>{selectedScope ? selectedPreview.tree : preview.tree}</pre>
        <div className="ai-eval-pager">
          <button type="button" className="secondary compact" onClick={backToStft}>← 返回 STFT 查看样本</button>
          <button type="button" className="primary compact" disabled={!canRun} onClick={start}>{selectedScope ? '开始导出已选音频' : '开始导出错误音频'}</button>
        </div>
      </div>
    </div>
  </section>;
}
