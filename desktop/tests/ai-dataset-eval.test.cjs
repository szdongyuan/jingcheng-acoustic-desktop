const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const React = require('react');
const { JSDOM } = require('jsdom');

let server, data, AiPage, App;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  data = await server.ssrLoadModule('/src/aiDatasetEvalData.ts');
  ({ AiPage } = await server.ssrLoadModule('/src/AiPage.tsx'));
  ({ default: App } = await server.ssrLoadModule('/src/App.tsx'));
});
after(async () => { await server?.close(); });

const tool = { toolchain_id: 'tool-1', display_name: '电机模型', version: 'v1', protocol_version: 1, execution_mode: 'resident_process', enabled: 1,
  default_timeout_ms: 30000, entrypoint: 'local-command', package_dir: 'C:\\tool', params_json: '{}', description: '' };
const configId = '9007199254740993';
const config = { config_id: configId, selected_channels: [1, 3], analysis_window_offset_ms: 500, analysis_duration: 8, allow_incomplete_recording_analysis: false };
const dir = 'C:\\datasets\\motor';
const status = (attrs = {}) => ({ job_id: 'job-1', scan_id: 'scan-1', phase: 'completed', total_samples: 8, completed_samples: 7,
  succeeded_samples: 6, failed_samples: 1, pending_samples: 1, elapsed_ms: 42000, eta_ms: null, current_sample_name: null, default_threshold: .65, fatal_error: null, ...attrs });
const sample = (id, true_label, score, attrs = {}) => ({ sample_id: id, name: `motor-${id}.wav`, true_label, score, status: 'ok', raw_passed: null,
  window: null, duration_ms: 1000, message: null, morphology: 'single_channel_wav', source_files: [`${dir}\\${true_label}\\motor-${id}.wav`],
  source_file_count: 1, source_files_truncated: false, channels: [{ number: 2, file_index: 0, wav_channel_index: 0 }], sample_rate_hz: 8000, audio_frames: 80000,
  unready_reason: null, channel_mapping: { strategy: 'matched_ch', mapped_channels: [{ source_channel_index: 0, source_channel_number: 2, config_channel: 1, ai_channel_index: 0 }] }, ...attrs });
const rows = [sample(1, 'OK', .65, { raw_passed: false }), sample(2, 'OK', .45), sample(3, 'NG', .8), sample(4, 'NG', null, { raw_passed: false }),
  sample(5, 'NOTLABEL', 1), sample(6, 'NOTLABEL', 0), sample(7, 'OK', null, { status: 'failed', message: '进程超时' }),
  sample(8, 'NG', null, { status: 'pending', duration_ms: null })];
const summary = { total_samples: 8, ok_samples: 3, ng_samples: 3, notlabel_samples: 2, split_channels_samples: 0, multi_channel_samples: 0,
  single_channel_samples: 8, excluded_notlabel_samples: 0, excluded_notlabel_files: 0, ignored_files: 2, corrupt_files: 1 };
const snapshot = (scan_id, attrs = {}) => ({ scan_id, phase: 'ready', dataset_dir: dir, first_channel_only: false, exclude_notlabel: false,
  toolchain: { toolchain_id: tool.toolchain_id, execution_mode: 'resident_process', execution_revision: 'rev-1' }, config, summary, warning_count: 1, error: null, ...attrs });
const paged = (items, offset, count = 4) => {
  const next_offset = Math.min(items.length, offset + count);
  return { items: items.slice(offset, next_offset), total: items.length, offset, next_offset, has_more: next_offset < items.length };
};
const idlePlayback = { phase: 'idle', playback_id: null, job_id: null, sample_id: null, channel_index: null, message: null, timing: null };
const ok = value => ({ ok: true, value });
const failure = (code, message, requestMayHaveBeenSent = false) => ({ ok: false, error: { code, message, requestMayHaveBeenSent } });
const deferred = () => { let resolve; const promise = new Promise(r => { resolve = r; }); return { promise, resolve }; };

test('score-first verdicts match Rust, including equality, bad scores, no label, and pending vs failed', () => {
  const predict = (row, threshold = .65) => data.predictSample(row.status, row.score, row.raw_passed, threshold);
  assert.equal(predict(rows[0]), 'OK');
  assert.equal(predict(sample(1, 'OK', .1, { raw_passed: true })), 'NG');
  assert.equal(predict(rows[3]), 'NG');
  assert.equal(predict(sample(1, 'OK', null, { raw_passed: true })), 'OK');
  for (const score of [NaN, Infinity, -.01, 1.01, null]) assert.equal(predict(sample(1, 'OK', score)), 'FAILED');
  assert.equal(predict(rows[0], 1.1), 'FAILED');
  assert.equal(predict(rows[7]), 'PENDING');
  assert.equal(predict(rows[6]), 'FAILED');
  assert.equal(data.classifyOutcome('NOTLABEL', 'NG'), 'NOTLABEL_as_NG');
  assert.equal(data.classifyOutcome('NG', 'PENDING'), 'PENDING');
});

test('threshold sweep excludes failed, pending and NOTLABEL from labeled rates and puts scores in 20 bins', () => {
  const m = data.computeEvalMetrics([...rows, sample(9, 'NG', .1)], .65);
  assert.deepEqual(m, { okOk: 1, okNg: 1, ngOk: 1, ngNg: 2, nlOk: 1, nlNg: 1, failedCount: 1, pendingCount: 1,
    accuracy: 3 / 5, missRate: 1 / 3, falsePositiveRate: 1 / 2, ngRecall: 2 / 3, ngPrecision: 2 / 3, ngF1: 2 / 3 });
  assert.equal(data.computeEvalMetrics(rows, .4).okOk, 2);
  assert.equal(data.computeEvalMetrics([rows[7]], .4).accuracy, null);
  const bins = data.computeScoreHistogram([...rows, sample(9, 'NG', .05)], true);
  assert.equal(bins.length, 20);
  assert.deepEqual(bins[0], { start: 0, end: .05, ok: 0, ng: 0, notlabel: 1 });
  assert.equal(bins[1].ng, 1);
  assert.equal(bins[13].ok, 1);
  assert.deepEqual(bins[19], { start: .95, end: 1, ok: 0, ng: 0, notlabel: 1 });
  assert.equal(data.computeScoreHistogram(rows, false).reduce((sum, bin) => sum + bin.notlabel, 0), 0);
});

test('filters, path search and sorting are deterministic and export estimates mirror source/mapped counts', () => {
  const ids = (filter, sort = 'severity', search = '') => data.filterAndSortSamples(rows, .65, filter, sort, search).map(row => row.sample_id);
  assert.deepEqual(ids('misclassified'), [3, 2]);
  for (const [filter, expected] of Object.entries({ fn: [3], fp: [2], notlabel: [6, 5], failed: [7], tp_ok: [1], tn_ng: [4] })) {
    assert.deepEqual(ids(filter), expected);
  }
  assert.deepEqual(ids('all', 'name', '\\ng\\'), [3, 4, 8]);
  assert.deepEqual(ids('all', 'score_asc').slice(0, 5), [6, 2, 1, 3, 5]);
  assert.deepEqual(ids('all', 'score_desc').slice(0, 5), [5, 3, 1, 2, 6]);
  const paired = { ...rows[2], morphology: 'split_channels', source_file_count: 3, source_files_truncated: true };
  const multi = { ...rows[1], morphology: 'multi_channel_wav', channel_mapping: { ...rows[1].channel_mapping, mapped_channels: [] } };
  const input = [paired, multi, ...rows.slice(4)];
  const categories = ['NG_to_OK', 'FAILED', 'NOTLABEL_as_NG', 'OK_to_NG'];
  const raw = data.buildExportTreePreview(input, .65, categories, 'raw_all_channels', 'D:\\export', true);
  assert.deepEqual(raw.categoryCounts.NG_to_OK, { samples: 1, files: 3 });
  assert.equal(raw.totalFiles, 6);
  assert.equal(raw.totalSamples, 4);
  assert.match(raw.tree, /D:\\export[\s\S]*NG_to_OK[\s\S]*summary\.csv/);
  assert.doesNotMatch(raw.tree, /PENDING/);
  const selected = data.buildExportTreePreview(input, .65, categories, 'ai_selected_only', '', false);
  assert.equal(selected.totalFiles, 3);
  assert.deepEqual(selected.categoryCounts.OK_to_NG, { samples: 1, files: 0 });
  assert.doesNotMatch(selected.tree, /summary\.csv/);
});

async function mount(run, options = {}) {
  const { window } = new JSDOM('<!doctype html><div id="root"></div>', { url: 'http://localhost/' });
  const doc = window.document;
  const globals = { window, document: doc, navigator: window.navigator, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  const calls = [], draws = [];
  window.HTMLCanvasElement.prototype.getContext = () => new Proxy({}, { get: (_target, name) => (...args) => draws.push([name, ...args]) });
  const configRow = { ...config, config_id: 9007199254740992, config_id_exact: configId, config_name: '双通道配置', selected_channels: '[1,3]', allow_incomplete_recording_analysis: 0 };
  const defaultRpc = (method, params) => {
    if (method === 'status') return options.job || { job_id: null, phase: 'idle' };
    if (method === 'results') return paged(rows, params.offset);
    if (method === 'scan_status') return snapshot(params.scan_id);
    if (method === 'scan_rows') return paged(params.kind === 'samples' ? rows : [{ path: 'bad.wav', message: 'WAV 文件头损坏' }], params.offset);
    if (method === 'playback_status') return idlePlayback;
    if (method === 'pick_dataset_dir') return { canceled: false, dataset_dir: dir };
    if (method === 'scan') return { scan_id: 'scan-1', phase: 'scanning' };
    throw new Error(`Unexpected dataset RPC: ${method}`);
  };
  const listRpc = method => {
    if (method === 'ai.list_toolchains') return { toolchains: [tool, { ...tool, toolchain_id: 'tool-2', display_name: '备用模型' },
      { ...tool, toolchain_id: 'disabled', display_name: '旧模型', enabled: 0 }], page: 1, page_size: 50, total: 3 };
    assert.equal(method, 'config.list');
    return { configs: [configRow, { ...configRow, config_id_exact: '2', config_name: '无通道配置', selected_channels: '[]' }], page: 1, page_size: 50, total: 2 };
  };
  window.backend = {
    invoke: async (method, params) => options.invoke ? options.invoke(method, params, listRpc) : listRpc(method),
    onEvent: () => () => {},
    invokeAiRegistry: async () => ok({ toolchain_id: 'tool-1', toolchain: { ...tool, enabled: true }, revision: 'rev-1', linked_count: 0 }),
    invokeAiDatasetEval: async (method, params) => {
      assert.match(method, /^ai\.dataset_eval_/);
      const name = method.slice('ai.dataset_eval_'.length);
      calls.push([name, params]);
      const value = await (options.rpc ? options.rpc(name, params, defaultRpc) : defaultRpc(name, params));
      return value?.ok === false ? value : ok(value);
    },
  };
  const { createRoot } = require('react-dom/client');
  const root = createRoot(doc.getElementById('root'));
  const button = (name, scope = doc) => {
    const el = [...scope.querySelectorAll('button')].find(el => typeof name === 'string' ? el.textContent.trim() === name : name.test(el.textContent.trim()));
    assert.ok(el, `Missing button: ${name}`);
    return el;
  };
  const field = label => {
    const node = [...doc.querySelectorAll('input,select')].find(node => node.getAttribute('aria-label') === label || [...node.labels].some(l => l.textContent.trim().startsWith(label)));
    assert.ok(node, `Missing field: ${label}`);
    return node;
  };
  const input = (node, value) => React.act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(node), 'value').set.call(node, value);
    node.dispatchEvent(new window.Event(node.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
  });
  const click = (name, scope) => React.act(async () => button(name, scope).click());
  const waitFor = async predicate => {
    for (let i = 0; i < 65 && !predicate(); i++) await React.act(async () => { await new Promise(r => setTimeout(r, 20)); });
    assert.ok(predicate(), `UI did not reach expected state: ${[...doc.querySelectorAll('[role="alert"]')].map(alert => alert.textContent).join(' / ')}`);
  };
  const render = (props = {}) => React.act(async () => root.render(React.createElement(options.app ? App : AiPage, {
    datasetEvalSupported: true, canDatasetEval: true, ...options.props, ...props,
  })));
  try {
    await render();
    await run({ window, doc, root, render, calls, draws, button, click, field, input, waitFor, open: () => click('测试集推理') });
  } finally {
    await React.act(async () => root.unmount());
    window.close();
    for (const [key, descriptor] of previous) if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
  }
}

const startLabel = '▶ 开始推理';
const scanButton = '扫描';
const folderLabel = '测试集根目录';
const names = doc => [...doc.querySelectorAll('#evalPopulated .ai-eval-table tbody tr td:first-child strong')].map(cell => cell.textContent);

test('toolchain management is default, dirty tab navigation is guarded, and unsupported status omits evaluation', async () => {
  await mount(async ({ doc, click, open, input, calls }) => {
    const editor = () => doc.querySelector('[data-testid="ai-toolchain-editor"]');
    assert.ok(editor());
    assert.equal(doc.querySelector('.ai-eval-top-tabs [aria-pressed="true"]').textContent, '工具链管理');
    assert.equal(calls.length, 0);
    await input(editor().querySelector('[name="display_name"]'), '未保存');
    await open();
    assert.ok(doc.querySelector('[role="dialog"]'));
    assert.equal(doc.querySelector('#evalEmpty'), null);
    await click('取消', doc.querySelector('[role="dialog"]'));
    assert.equal(editor().querySelector('[name="display_name"]').value, '未保存');
    await open();
    await click('放弃修改', doc.querySelector('[role="dialog"]'));
    assert.ok(doc.querySelector('#evalEmpty'));
    assert.match(doc.body.textContent, /测试集评估 · 不写入产线数据库/);
    assert.doesNotMatch(doc.body.textContent, /PROTOTYPE TOOLBAR|Highlight Changes/);
    await click('工具链管理');
    assert.equal(editor().querySelector('[name="display_name"]').value, tool.display_name);
  }, { props: { canManage: true, canWrite: true } });
  await mount(async ({ doc, calls }) => {
    assert.equal(doc.querySelector('.ai-eval-top-tabs'), null);
    assert.equal(calls.length, 0);
  }, { props: { datasetEvalSupported: undefined } });
});

for (const stage of ['scan', 'scan_status', 'scan_rows']) {
  test(`changing setup fences late ${stage} replies until a fresh scan is previewed`, async () => {
    const stale = deferred();
    let scans = 0;
    const scanId = 'scan-stale';
    await mount(async ({ doc, open, click, field, input, button, calls, waitFor }) => {
      await open();
      assert.ok(doc.querySelector('#evalEmpty'));
      await click('选择文件夹');
      await click(scanButton);
      await waitFor(() => calls.some(([method]) => method === stage));
      await input(field(folderLabel), 'D:\\new-data');
      assert.equal(button(startLabel).disabled, true);
      await React.act(async () => stale.resolve(stage === 'scan' ? { scan_id: scanId, phase: 'scanning' }
        : stage === 'scan_status' ? snapshot(scanId) : paged(rows, 0)));
      assert.equal(doc.querySelector('#evalPreview'), null);
      assert.equal(button(startLabel).disabled, true);
      await click(scanButton);
      await waitFor(() => doc.querySelector('#evalPreview'));
      assert.equal(button(startLabel).disabled, false);
      assert.match(doc.querySelector('#evalPreview').textContent, /WAV 文件头损坏/);
      const pairing = doc.querySelector('#evalPreview table');
      assert.match(pairing.textContent, /CH2[\s\S]*AI\[0\]/);
      await click('下一页', pairing.parentElement.parentElement);
      assert.match(pairing.textContent, /motor-5/);
      assert.equal(calls.filter(([name]) => name === 'scan').at(-1)[1].config_id, configId);
      await React.act(async () => field('排除 NOTLABEL').click());
      assert.equal(doc.querySelector('#evalPreview'), null);
      assert.equal(button(startLabel).disabled, true);
    }, { rpc(method, params, fallback) {
      if (method === 'scan') {
        scans++;
        if (scans === 1) return stage === 'scan' ? stale.promise : { scan_id: scanId, phase: 'scanning' };
        assert.equal(params.dataset_dir, 'D:\\new-data');
        return { scan_id: 'fresh', phase: 'scanning' };
      }
      if (params.scan_id === scanId && method === stage && (stage !== 'scan_rows' || params.kind === 'samples')) return stale.promise;
      return fallback(method, params);
    } });
  });
}

test('validation names the bad field and an empty scan retains backend diagnostics without enabling start', async () => {
  await mount(async ({ doc, open, click, field, input, button, calls }) => {
    await open();
    assert.equal(field('AI 工具链').querySelector('option[value="disabled"]').disabled, true);
    await click(scanButton);
    assert.equal(field(folderLabel).classList.contains('field-error'), true);
    assert.match(doc.querySelector('[role="alert"]').textContent, /参数校验失败/);
    assert.equal(calls.some(([m]) => m === 'scan'), false);
    await input(field(folderLabel), dir);
    await input(field('复用检测配置'), '2');
    await click(scanButton);
    assert.equal(field('复用检测配置').getAttribute('aria-invalid'), 'true');
    assert.match(doc.querySelector('[role="alert"]').textContent, /通道/);
    await input(field('复用检测配置'), configId);
    await click(scanButton);
    assert.match(doc.querySelector('[role="alert"]').textContent, /没有可推理/);
    assert.match(doc.querySelector('#evalPreview').textContent, /WAV 文件头损坏/);
    assert.equal(button(startLabel).disabled, true);
  }, { rpc(method, params, fallback) {
    if (method === 'scan_status') return snapshot(params.scan_id, { phase: 'failed', summary: { ...summary, total_samples: 0 }, error: { code: 'INVALID_ARGUMENT', message: '没有可推理的有效 WAV 样本' } });
    if (method === 'scan_rows' && params.kind === 'samples') return paged([], 0);
    return fallback(method, params);
  } });
});

test('readonly workspace disables setup and does not query evaluation or expose action controls', async () => {
  await mount(async ({ doc, open, button, field, calls }) => {
    await open();
    assert.match(doc.querySelector('[role="status"]').textContent, /当前账号无测试集批量推理权限，仅工程师与管理员可使用此功能/);
    assert.equal(field(folderLabel).disabled, true);
    for (const label of [startLabel, scanButton, '选择文件夹']) assert.equal(button(label).disabled, true);
    assert.equal(calls.length, 0);
  }, { props: { canDatasetEval: false } });
});

test('start respects capture state, uses scan ID, and displays and resolves a null default during polling', async () => {
  let phase = 'running';
  await mount(async ({ doc, open, click, button, calls, waitFor, render, field }) => {
    await open();
    await click('选择测试集目录并扫描');
    await waitFor(() => doc.querySelector('#evalPreview'));
    await render({ captureActive: true });
    assert.equal(button(startLabel).disabled, true);
    await render({ captureActive: false });
    await click(/确认并开始推理/);
    await waitFor(() => doc.querySelector('#evalRunning'));
    assert.deepEqual(calls.find(([m]) => m === 'start')[1], { scan_id: 'scan-1' });
    assert.match(doc.querySelector('#evalRunning').textContent, /0\.50.*未解析/);
    phase = 'completed';
    await waitFor(() => doc.querySelector('#evalPopulated'));
    assert.equal(field('试算合格阈值数值').value, '0.73');
  }, { rpc(method, params, fallback) {
    if (method === 'start') return { job_id: 'job-1', phase: 'running', default_threshold: null };
    if (method === 'status' && params.job_id) return status({ phase, default_threshold: phase === 'running' ? null : .73 });
    return fallback(method, params);
  } });
});

test('remount reattaches from unscoped status, reads pages, shows ETA/counts, and stops through cancelling', async () => {
  let phase = 'running';
  await mount(async ({ doc, open, click, button, field, calls, waitFor, root, render }) => {
    await open();
    await waitFor(() => doc.querySelector('#evalRunning')?.textContent.includes('漏检 1'));
    assert.equal(field(folderLabel).disabled, true);
    assert.equal(field(folderLabel).value, dir);
    assert.match(doc.querySelector('#evalRunning').textContent, /已耗时 00:42.*预计剩余 00:29/);
    assert.match(doc.querySelector('#evalRunning').textContent, /motor-8\.wav.*漏检 1.*误杀 1.*失败 1/);
    await React.act(async () => root.render(null));
    await render();
    await open();
    assert.equal(calls.filter(([m, p]) => m === 'status' && !p.job_id).length, 2);
    assert.ok(calls.some(([m, p]) => m === 'scan_rows' && p.kind === 'samples'));
    assert.ok(calls.some(([m, p]) => m === 'results' && p.offset === 4));
    await click('■ 停止推理');
    assert.deepEqual(calls.find(([m]) => m === 'cancel')[1], { job_id: 'job-1' });
    assert.equal(button(/正在停止/).disabled, true);
    assert.equal(field(folderLabel).disabled, true);
    phase = 'cancelled';
    await waitFor(() => doc.querySelector('#evalPopulated'));
    await click(/全部样本/);
    assert.match(doc.querySelector('#evalPopulated .ai-eval-table tbody').textContent, /待推理.*PENDING/);
    assert.equal(field(folderLabel).disabled, false);
  }, { rpc(method, params, fallback) {
    if (method === 'status') return status({ phase, eta_ms: phase === 'running' ? 29000 : null, current_sample_name: phase === 'running' ? 'motor-8.wav' : null });
    if (method === 'cancel') { phase = 'cancelling'; return { job_id: 'job-1', phase }; }
    return fallback(method, params);
  } });
});

test('terminal dashboard updates verdicts, KPI and canvas locally; failure details, playback, CSV and sub-tabs stay scoped', async () => {
  let playback = idlePlayback;
  await mount(async ({ doc, open, click, field, input, calls, draws, window, waitFor }) => {
    await open();
    await waitFor(() => names(doc).length === 2);
    assert.deepEqual(names(doc), ['motor-3.wav', 'motor-2.wav']);
    assert.match(doc.querySelector('#evalPopulated').textContent, /总体准确率.*50\.0%/);
    assert.match(doc.querySelector('[role="alert"]').textContent, /部分样本推理失败 \(1 条\)/);
    const before = calls.length;
    await input(field('试算合格阈值数值'), '0.85');
    assert.deepEqual(names(doc), ['motor-2.wav', 'motor-1.wav']);
    assert.equal(calls.length, before);
    assert.ok(draws.some(([op, dash]) => op === 'setLineDash' && dash.length > 0));
    const canvas = doc.querySelector('canvas');
    canvas.getBoundingClientRect = () => ({ left: 0, width: canvas.width });
    await React.act(async () => canvas.dispatchEvent(new window.MouseEvent('mousemove', { bubbles: true, clientX: canvas.width / 2 })));
    assert.match(doc.querySelector('#evalPopulated').textContent, /区间.*真实 OK.*NOTLABEL/);
    await React.act(async () => field('图上显示 NOTLABEL').click());
    await click(/恢复默认/);
    assert.deepEqual(names(doc), ['motor-3.wav', 'motor-2.wav']);
    await click(/正确拦截/);
    assert.deepEqual(names(doc), ['motor-4.wav']);
    await click(/全部样本/);
    await input(field('搜索样本名或路径'), '\\NOTLABEL\\');
    await input(field('样本排序'), 'score_desc');
    assert.deepEqual(names(doc), ['motor-5.wav', 'motor-6.wav']);
    await input(field('搜索样本名或路径'), '');
    await click('查看失败明细');
    assert.deepEqual(names(doc), ['motor-7.wav']);
    assert.match(doc.querySelector('#evalPopulated .ai-eval-table tbody').textContent, /进程超时/);
    await click('▶ 试听');
    assert.deepEqual(calls.find(([m]) => m === 'play_sample')[1], { job_id: 'job-1', sample_id: 7, channel_index: 0 });
    await waitFor(() => doc.body.textContent.includes('正在播放：motor-7.wav'));
    assert.match(doc.body.textContent, /CH2.*0\.5s \/ 1\.0s/);
    await click('■ 停止');
    assert.deepEqual(calls.find(([m]) => m === 'stop_playback')[1], { playback_id: 'play-1' });
    await waitFor(() => !doc.body.textContent.includes('正在播放：'));
    await click('⬇ 导出明细 CSV');
    assert.deepEqual(calls.find(([m]) => m === 'save_csv')[1], { job_id: 'job-1', threshold: .65, exclude_notlabel: false });
    assert.match(doc.body.textContent, /detail\.csv/);
    await click('STFT');
    assert.equal(doc.querySelector('#evalStft').dataset.sampleId, '7');
    await click('评估分析与错判清单');
    await click(/导出错误音频 \(4\)/);
    assert.ok(doc.querySelector('#evalExport'));
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'play_sample') {
      const ack = { playback_id: 'play-1', ...params };
      playback = { ...ack, phase: 'playing', message: null, timing: { source_sample_rate: 8000, device_sample_rate: 48000,
        source_frames: '8000', device_frames: '48000', copied_device_frames: '24000' } };
      return ack;
    }
    if (method === 'playback_status') return playback;
    if (method === 'stop_playback') { playback = { ...playback, phase: 'stopped' }; return { stopped: true }; }
    if (method === 'save_csv') return { canceled: false, target_path: 'D:\\export\\detail.csv' };
    return fallback(method, params);
  } });
});

test('failed retry passes only the current frozen scan and current session job; playback blocks are explicit', async () => {
  await mount(async ({ doc, open, click, calls, waitFor, button, render }) => {
    await open();
    await waitFor(() => names(doc).length === 2);
    await render({ captureActive: true });
    assert.equal(button('重试失败项').disabled, true);
    assert.equal(button('▶ 试听').disabled, true);
    await render({ captureActive: false });
    await click('▶ 试听');
    assert.match(doc.body.textContent, /播放受阻：当前正在录音/);
    await click('重试失败项');
    assert.deepEqual(calls.find(([m]) => m === 'start')[1], { scan_id: 'scan-1', retry_failed_from_job_id: 'job-1' });
    await waitFor(() => doc.querySelector('#evalRunning'));
    assert.match(doc.querySelector('#evalRunning').textContent, /6 \/ 8/);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'play_sample') return failure('CAPTURE_BUSY', '当前正在录音');
    if (method === 'start') return { job_id: 'job-retry', phase: 'running', default_threshold: .65 };
    if (method === 'status' && params.job_id === 'job-retry') return status({ job_id: 'job-retry', phase: 'running', completed_samples: 6, failed_samples: 0, pending_samples: 2 });
    if (method === 'results' && params.job_id === 'job-retry') return paged(rows.map(row => row.status === 'failed' ? { ...row, status: 'pending' } : row), params.offset);
    return fallback(method, params);
  } });
});

test('all recipe changes invalidate a ready preview, including changes that keep the folder', async () => {
  await mount(async ({ doc, open, click, button, field, input }) => {
    await open();
    await click('选择文件夹');
    for (const [label, value] of [['AI 工具链', 'tool-2'], ['仅送入第 1 个通道', null], ['排除 NOTLABEL', null], ['复用检测配置', '2']]) {
      await click(scanButton);
      assert.ok(doc.querySelector('#evalPreview'));
      const node = field(label);
      if (value === null) await React.act(async () => node.click());
      else await input(node, value);
      assert.equal(doc.querySelector('#evalPreview'), null);
      assert.equal(button(startLabel).disabled, true);
    }
  });
});

test('reattached job exposes malformed results pagination and recovers on a subsequent read', async () => {
  let broken = true;
  await mount(async ({ doc, open, waitFor, calls }) => {
    await open();
    assert.match(doc.body.textContent, /读取推理任务失败.*分页回执无效/);
    assert.equal(doc.querySelector('#evalPopulated'), null);
    broken = false;
    await waitFor(() => names(doc).length === 2);
    assert.ok(calls.some(([m, p]) => m === 'results' && p.offset === 4));
    assert.doesNotMatch(doc.body.textContent, /读取推理任务失败/);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'results' && broken) return { total: 8, offset: 0, next_offset: 0, has_more: true, items: [] };
    return fallback(method, params);
  } });
});

test('retry preserves a manually edited threshold even if the new job has no resolved default yet', async () => {
  let phase = 'running';
  await mount(async ({ doc, open, click, field, input, waitFor }) => {
    await open();
    await input(field('试算合格阈值数值'), '0.85');
    await click('重试失败项');
    await waitFor(() => doc.querySelector('#evalRunning'));
    assert.match(doc.querySelector('#evalRunning').textContent, /默认阈值未解析.*试算阈值 0\.85/);
    phase = 'completed';
    await waitFor(() => doc.querySelector('#evalPopulated'));
    assert.equal(field('试算合格阈值数值').value, '0.85');
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'start') return { job_id: 'job-retry', phase: 'running', default_threshold: null };
    if (method === 'status' && params.job_id === 'job-retry') return status({ job_id: 'job-retry', phase, default_threshold: phase === 'running' ? null : .75 });
    return fallback(method, params);
  } });
});

test('live polling reads through finished rows and defers the unrun suffix until it is needed', async () => {
  let completed = 2;
  await mount(async ({ doc, open, calls, waitFor }) => {
    await open();
    assert.match(doc.querySelector('#evalRunning').textContent, /2 \/ 8/);
    assert.deepEqual(calls.filter(([m]) => m === 'results').map(([, p]) => p.offset), [0]);
    completed = 4;
    await waitFor(() => doc.querySelector('#evalRunning').textContent.includes('4 / 8'));
    assert.deepEqual(calls.filter(([m]) => m === 'results').map(([, p]) => p.offset), [0, 2]);
  }, { rpc(method, params, fallback) {
    if (method === 'status') return status({ phase: 'running', completed_samples: completed, succeeded_samples: completed, failed_samples: 0, pending_samples: 8 - completed });
    if (method === 'results') return paged(rows.map((row, i) => i < completed ? row : { ...row, status: 'pending', score: null, raw_passed: null, message: null }), params.offset, 2);
    return fallback(method, params);
  } });
});

for (const retry of [false, true]) {
  test(`lost ${retry ? 'retry' : 'fresh start'} ACK reattaches without counting old rows and ${retry ? 'keeps' : 'resets'} the trial threshold`, async () => {
    let newJob = false;
    let phase = 'running';
    const firstPage = deferred();
    const scanId = retry ? 'scan-1' : 'scan-b';
    const freshDir = 'D:\\datasets\\motor-b';
    const nextRows = rows.map(row => retry
      ? row.status === 'failed' ? { ...row, status: 'ok', score: .7, message: null } : row
      : { ...row, name: `job-b-${row.sample_id}.wav`, source_files: [`${freshDir}\\${row.true_label}\\job-b-${row.sample_id}.wav`] });
    const currentSample = retry ? 'motor-7.wav' : 'job-b-8.wav';
    await mount(async ({ doc, open, click, field, input, calls, waitFor }) => {
      await open();
      await input(field('试算合格阈值数值'), '0.80');
      assert.ok(names(doc).includes('motor-3.wav'));
      if (!retry) {
        await input(field(folderLabel), freshDir);
        await click(scanButton);
      }
      await click(retry ? '重试失败项' : startLabel);
      await waitFor(() => doc.querySelector('#evalRunning')?.textContent.includes(currentSample));
      assert.deepEqual(calls.find(([m]) => m === 'start')[1], retry ? { scan_id: scanId, retry_failed_from_job_id: 'job-1' } : { scan_id: scanId });
      assert.equal(calls.filter(([m, p]) => m === 'status' && !p.job_id).length, 2);
      assert.ok(calls.some(([m, p]) => m === 'results' && p.job_id === 'job_b'));
      assert.equal(doc.querySelector('#evalPopulated'), null);
      assert.match(doc.querySelector('#evalRunning').textContent, /漏检 0 条 · 误杀 0 条/);
      assert.equal(doc.querySelector('#evalRunning').textContent.includes('试算阈值 0.80'), retry);
      phase = 'completed';
      await React.act(async () => firstPage.resolve(paged(nextRows, 0)));
      await waitFor(() => doc.querySelector('#evalPopulated'));
      assert.equal(field('试算合格阈值数值').value, retry ? '0.80' : '0.72');
      if (retry) {
        assert.ok(names(doc).includes('motor-7.wav'));
        assert.doesNotMatch(doc.body.textContent, /进程超时|部分样本推理失败/);
      } else {
        assert.ok(names(doc).includes('job-b-3.wav'));
        assert.ok(names(doc).every(name => name.startsWith('job-b-')));
      }
    }, { job: status(), rpc(method, params, fallback) {
      if (method === 'scan') return { scan_id: scanId, phase: 'scanning' };
      if (method === 'scan_status' && params.scan_id === 'scan-b') return snapshot(scanId, { dataset_dir: freshDir });
      if (method === 'start') { newJob = true; return failure('TIMEOUT', '启动回执超时', true); }
      if (method === 'status' && newJob) return status({ job_id: 'job_b', scan_id: scanId, phase, default_threshold: .72,
        current_sample_name: phase === 'running' ? currentSample : null,
        ...(retry && phase === 'running' ? { completed_samples: 6, failed_samples: 0, pending_samples: 2 }
          : retry ? { succeeded_samples: 7, failed_samples: 0 } : {}) });
      if (method === 'results' && params.job_id === 'job_b') return params.offset === 0 ? firstPage.promise : paged(nextRows, params.offset);
      return fallback(method, params);
    } });
  });
}

test('lost fresh start ACK reuses the confirmed scan for CSV and Retry Failed without re-reading it', async () => {
  let latest = { job_id: null, phase: 'idle' };
  const finishedRows = rows.map(row => row.status === 'pending' ? { ...row, status: 'ok', raw_passed: false, duration_ms: 1000 } : row);
  await mount(async ({ doc, open, click, button, calls, waitFor }) => {
    await open();
    await click('选择测试集目录并扫描');
    assert.equal(button(startLabel).disabled, false);
    const previewReads = calls.filter(([m]) => m === 'scan_rows').length;
    await click(startLabel);
    await waitFor(() => doc.querySelector('#evalPopulated'));
    assert.equal(button('⬇ 导出明细 CSV').disabled, false);
    assert.equal(button('重试失败项').disabled, false);
    assert.equal(calls.filter(([m]) => m === 'scan_status').length, 1);
    assert.equal(calls.filter(([m]) => m === 'scan_rows').length, previewReads);
    await click('⬇ 导出明细 CSV');
    assert.deepEqual(calls.find(([m]) => m === 'save_csv')[1], { job_id: 'job_b', threshold: .65, exclude_notlabel: false });
    await click('重试失败项');
    assert.deepEqual(calls.filter(([m]) => m === 'start').map(([, p]) => p), [
      { scan_id: 'scan-1' }, { scan_id: 'scan-1', retry_failed_from_job_id: 'job_b' },
    ]);
  }, { rpc(method, params, fallback) {
    if (method === 'status') return latest;
    if (method === 'scan_status' && latest.job_id !== null) return failure('BACKEND_BUSY', '暂时无法读取扫描状态');
    if (method === 'start') {
      if (params.retry_failed_from_job_id) {
        latest = status({ job_id: 'job_retry', phase: 'running', failed_samples: 0, succeeded_samples: 7 });
        return { job_id: latest.job_id, phase: latest.phase, default_threshold: latest.default_threshold };
      }
      latest = status({ job_id: 'job_b', completed_samples: 8, succeeded_samples: 7, pending_samples: 0 });
      return failure('TIMEOUT', '启动回执超时', true);
    }
    if (method === 'results') return paged(params.job_id === 'job_retry'
      ? finishedRows.map(row => row.status === 'failed' ? { ...row, status: 'pending', message: null, duration_ms: null } : row)
      : finishedRows, params.offset);
    if (method === 'save_csv') return { canceled: true };
    return fallback(method, params);
  } });
});

test('lost start ACK with no new job keeps the earlier results and its manual threshold', async () => {
  await mount(async ({ doc, open, click, field, input, calls, waitFor }) => {
    await open();
    await input(field('试算合格阈值数值'), '0.80');
    await click(startLabel);
    await waitFor(() => doc.querySelector('#evalPopulated'));
    assert.equal(calls.filter(([m, p]) => m === 'status' && !p.job_id).length, 2);
    assert.equal(field('试算合格阈值数值').value, '0.80');
    assert.ok(names(doc).includes('motor-3.wav'));
    assert.match(doc.body.textContent, /启动回执超时/);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'start') return failure('TIMEOUT', '启动回执超时', true);
    return fallback(method, params);
  } });
});

test('restoring a scan keeps CSV and Retry Failed usable when preview paging fails', async () => {
  const warningPage = deferred();
  let attempts = 0;
  await mount(async ({ doc, open, click, button, field, calls, waitFor }) => {
    await open();
    await waitFor(() => doc.querySelector('#evalPopulated'));
    assert.equal(field(folderLabel).value, dir);
    assert.equal(button('⬇ 导出明细 CSV').disabled, false);
    assert.equal(button('重试失败项').disabled, false);
    await React.act(async () => warningPage.resolve(failure('BACKEND_BUSY', '预览暂不可用')));
    assert.match(doc.querySelector('[role="alert"]')?.textContent ?? '', /预览暂不可用/);
    assert.equal(button('重试失败项').disabled, false);
    await click('⬇ 导出明细 CSV');
    assert.deepEqual(calls.find(([m]) => m === 'save_csv')[1], { job_id: 'job-1', threshold: .65, exclude_notlabel: true });
    assert.equal(button('重试加载预览').disabled, false);
    await click('重试加载预览');
    assert.doesNotMatch(doc.body.textContent, /预览暂不可用/);
    assert.equal(attempts, 2);
    assert.equal(calls.filter(([m]) => m === 'scan_status').length, 1);
    assert.equal(calls.filter(([m]) => m === 'scan').length, 0);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'scan_status') return snapshot(params.scan_id, { exclude_notlabel: true });
    if (method === 'scan_rows' && params.kind === 'warnings' && ++attempts === 1) return warningPage.promise;
    if (method === 'save_csv') return { canceled: true };
    return fallback(method, params);
  } });
});

test('a fresh ready scan survives failed initial and later preview pages, with page-only retries', async () => {
  const failedOffsets = new Set();
  await mount(async ({ doc, open, click, button, calls }) => {
    await open();
    await click('选择测试集目录并扫描');
    assert.match(doc.querySelector('#evalPreview')?.textContent ?? '', /OK 标注样本/);
    assert.match(doc.body.textContent, /预览暂不可用/);
    assert.equal(button(startLabel).disabled, false);
    await click('重试加载预览');
    const pairing = doc.querySelector('#evalPreview table');
    assert.match(pairing.textContent, /motor-1/);
    await click('下一页', pairing.parentElement.parentElement);
    assert.match(pairing.textContent, /motor-1/);
    assert.match(doc.body.textContent, /预览暂不可用/);
    await click('重试加载预览');
    assert.match(pairing.textContent, /motor-5/);
    assert.doesNotMatch(doc.body.textContent, /预览暂不可用/);
    assert.equal(button(startLabel).disabled, false);
    assert.equal(calls.filter(([m]) => m === 'scan_status').length, 1);
    assert.deepEqual(calls.filter(([m, p]) => m === 'scan_rows' && p.kind === 'samples').map(([, p]) => p.offset), [0, 0, 4, 4]);
  }, { rpc(method, params, fallback) {
    if (method === 'scan_rows' && params.kind === 'samples' && !failedOffsets.has(params.offset)) {
      failedOffsets.add(params.offset);
      return failure('BACKEND_BUSY', '预览暂不可用');
    }
    return fallback(method, params);
  } });
});

test('App disables dataset Start and Play for an armed but idle PLC and unlocks them after disarm', async () => {
  let armed = true;
  await mount(async ({ doc, open, click, button, input, waitFor, calls }) => {
    const form = doc.querySelector('.login-card');
    await input(form.querySelector('select'), '管理员');
    const [username, password] = form.querySelectorAll('input');
    await input(username, 'admin');
    await input(password, 'test-password');
    await click(/登\s*录/, form);
    await waitFor(() => doc.querySelector('[aria-label="PLC 监听状态"]')?.textContent.includes('已连接'));
    await click('AI管理', doc.querySelector('.legacy-nav'));
    await open();
    await waitFor(() => doc.querySelector('#evalPopulated'));
    assert.equal(button(startLabel).disabled, true);
    assert.equal(button('▶ 试听').disabled, true);
    assert.equal(calls.some(([m]) => m === 'start' || m === 'play_sample'), false);
    await click('断开连接');
    await waitFor(() => !button(startLabel).disabled);
    assert.equal(button('▶ 试听').disabled, false);
  }, { app: true, job: status(), invoke(method, params, fallback) {
    if (method === 'system.status') return { database: { ready: true, schema: 'develop' }, recording: { phase: 'idle' },
      capabilities: { ai_dataset_eval: true, develop_factory: true } };
    if (method === 'auth.login') return { username: 'admin', role: '管理员' };
    if (method === 'develop.factory_disarm') { assert.deepEqual(params, { arm_id: 'arm-1' }); armed = false; }
    if (method === 'develop.factory_status' || method === 'develop.factory_disarm') return armed
      ? { phase: 'armed', arm_id: 'arm-1', can_disarm: true, stations: [{ config_id: configId, plc_id: '4', phase: 'ready', run_phase: null }] }
      : { phase: 'idle', arm_id: null, can_disarm: false, stations: [] };
    return fallback(method);
  } });
});
