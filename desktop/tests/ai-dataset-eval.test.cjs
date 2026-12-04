const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const { once } = require('node:events');
const { mkdtempSync, readFileSync, rmSync, writeFileSync } = require('node:fs');
const path = require('node:path');
const React = require('react');
const { JSDOM } = require('jsdom');

let server, data, AiPage, AiDatasetEvalTab, App;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  data = await server.ssrLoadModule('/src/aiDatasetEvalData.ts');
  ({ AiPage } = await server.ssrLoadModule('/src/AiPage.tsx'));
  const { AiDatasetEvalTab: Tab, datasetEvalTransport } = await server.ssrLoadModule('/src/AiDatasetEvalTab.tsx');
  const { useDatasetExportSession } = await server.ssrLoadModule('/src/AiDatasetExportView.tsx');
  AiDatasetEvalTab = function DatasetTabHarness(props) {
    const exportSession = useDatasetExportSession(props.canDatasetEval, datasetEvalTransport, props.exportScope);
    return React.createElement(Tab, { ...props, exportSession });
  };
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

test('selected audio preview groups all eight outcomes in order and estimates both copy modes', () => {
  const outcomes = ['NG_to_OK', 'OK_to_NG', 'FAILED', 'NOTLABEL_as_NG', 'TP_OK', 'TN_NG', 'NOTLABEL_as_OK', 'PENDING'];
  assert.deepEqual(data.allExportOutcomes, outcomes);
  const mapped = rows[0].channel_mapping.mapped_channels[0];
  const mapping = length => ({ ...rows[0].channel_mapping, mapped_channels: Array(length).fill(mapped) });
  const input = rows.map(row => row.sample_id === 3 ? { ...row, morphology: 'split_channels', source_file_count: 3, channel_mapping: mapping(2) }
    : row.sample_id === 1 ? { ...row, morphology: 'multi_channel_wav', channel_mapping: mapping(2) }
    : row.sample_id === 7 ? { ...row, channel_mapping: mapping(0) } : row).concat(sample(9, 'OK', .9));
  const ids = new Set([8, 4, 2, 1, 6, 7, 5, 3, 999]);
  const preview = (mode, summaryCsv = true, threshold = .65, selected = ids) =>
    data.buildSelectedExportTreePreview(input, selected, threshold, mode, 'D:\\Review', summaryCsv);
  const raw = preview('raw_all_channels');
  assert.deepEqual(raw.categoryCounts, Object.fromEntries(outcomes.map(key => [key, { samples: 1, files: key === 'NG_to_OK' ? 3 : 1 }])));
  assert.equal(raw.totalSamples, 8);
  assert.equal(raw.totalFiles, 10);
  assert.deepEqual(raw.tree.split('\n'), ['D:\\Review', ...outcomes.map(key => `├── ${key}\\  (1 样本 · ${key === 'NG_to_OK' ? 3 : 1} 个 WAV 文件)`), '└── summary.csv  (UTF-8 BOM)']);
  const mappedOnly = preview('ai_selected_only', false);
  assert.equal(mappedOnly.totalFiles, 8);
  assert.equal(mappedOnly.totalSamples, 8);
  assert.deepEqual(mappedOnly.categoryCounts.NG_to_OK, { samples: 1, files: 2 });
  assert.deepEqual(mappedOnly.categoryCounts.TP_OK, { samples: 1, files: 1 });
  assert.deepEqual(mappedOnly.categoryCounts.FAILED, { samples: 1, files: 0 });
  assert.doesNotMatch(mappedOnly.tree, /summary\.csv/);
  assert.deepEqual(preview('raw_all_channels', false, .85).categoryCounts.OK_to_NG, { samples: 2, files: 2 });
  assert.equal(preview('raw_all_channels', false, .65, new Set()).tree, 'D:\\Review\n└── （无匹配的导出项）');
  assert.equal(preview('raw_all_channels', true, .65, new Set()).tree, 'D:\\Review\n└── summary.csv  (UTF-8 BOM)');
});

async function mount(run, options = {}) {
  const { window } = new JSDOM('<!doctype html><div id="root"></div>', { url: 'http://localhost/' });
  const doc = window.document;
  const globals = { window, document: doc, navigator: window.navigator, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  const calls = [], draws = [];
  window.HTMLCanvasElement.prototype.getContext = function () {
    return new Proxy({}, {
      get: (target, name) => target[name] ?? ((...args) => draws.push([name, ...args, this.getAttribute('aria-label')])),
      set: (target, name, value) => { target[name] = value; draws.push([name, value, this.getAttribute('aria-label')]); return true; },
    });
  };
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
    invokeAiRegistry: options.registry ?? (async () => ok({ toolchain_id: 'tool-1', toolchain: { ...tool, enabled: true }, revision: 'rev-1', linked_count: 0 })),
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
  const render = (props = {}) => React.act(async () => root.render(React.createElement(options.app ? App : options.tab ? AiDatasetEvalTab : AiPage, {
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
const names = doc => [...doc.querySelectorAll('#evalPopulated .ai-eval-table tbody tr td:nth-child(2) strong')].map(cell => cell.textContent);

test('workspace CSS normalizes controls and keeps scrolling and table geometry stable', () => {
  const css = readFileSync(path.join(__dirname, '../src/DevelopManagementPages.css'), 'utf8');
  const { window } = new JSDOM();
  try {
    const style = window.document.createElement('style');
    style.textContent = css.slice(css.indexOf('/* Offline AI dataset evaluation */'));
    window.document.head.append(style);
    const rules = [...style.sheet.cssRules];
    const expectStyle = (selector, property, expected, ruleList = rules) => {
      const rule = ruleList.findLast(rule => rule.selectorText?.split(/,\s*/).includes(selector) && rule.style.getPropertyValue(property));
      assert.equal(rule?.style.getPropertyValue(property), expected, `${selector} needs ${property}: ${expected}`);
    };
    const scope = '.ai-eval-workspace';
    for (const control of ['input:not([type="checkbox"]):not([type="radio"]):not([type="range"])', 'select']) {
      expectStyle(`${scope} ${control}`, 'height', '29px');
    }
    for (const [type, height] of [['radio', 'auto'], ['range', '22px']]) {
      const selector = `${scope} input[type="${type}"]`;
      expectStyle(selector, 'height', height);
      expectStyle(selector, 'padding', '0px');
      expectStyle(selector, 'accent-color', 'var(--ind-accent)');
    }
    for (const label of ['label.ai-eval-inline', '.ai-eval-options label', '.ai-eval-legend label', '.ai-eval-sort-field', 'label.ai-eval-export-category']) {
      expectStyle(`${scope} ${label}`, 'flex-direction', 'row');
    }
    for (const scroller of [scope, '.ai-eval-table-wrap', '.ai-eval-results-table-wrap', '.ai-eval-stft-queue', '.ai-eval-export-preview pre']) {
      expectStyle(scroller, 'scrollbar-gutter', 'stable');
    }
    for (const table of ['.ai-eval-table', '.ai-eval-matrix']) expectStyle(table, 'table-layout', 'fixed');
    expectStyle('.ai-eval-results-table-wrap', 'height', '330px');
    expectStyle('.ai-eval-results-table-wrap .ai-eval-table', 'min-width', '1060px');
    expectStyle('.ai-eval-selection-bar', 'min-height', '34px');
    expectStyle('.ai-eval-box', 'grid-template-columns', 'minmax(0px, 1fr)');
    expectStyle('.ai-eval-summary', 'min-width', '0px');
    expectStyle('.ai-eval-summary', 'overflow', 'hidden');
    expectStyle('.ai-eval-stft-stage', 'min-height', '360px');
    expectStyle('.ai-eval-stft-plot', 'height', '300px');
    expectStyle('.ai-eval-stft-plot canvas', 'height', '100%');
    const narrowLayout = rules.find(rule => rule.conditionText === '(max-width: 860px)');
    assert.ok(narrowLayout, 'the compact STFT layout has an 860px breakpoint');
    expectStyle('.ai-eval-stft-plot', 'height', '220px', [...narrowLayout.cssRules]);
    expectStyle('.ai-eval-stft-stage', 'min-height', '280px', [...narrowLayout.cssRules]);
    expectStyle('.ai-eval-sub-tabs', 'min-height', '36px');
    expectStyle('.ai-eval-playback-pill .compact', 'height', '24px');
  } finally {
    window.close();
  }
});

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

test('setup keeps the directory and fixed-width start control in the grid, with options and full summaries below', async () => {
  await mount(async ({ doc, open, click, field, button, waitFor }) => {
    await open();
    const grid = doc.querySelector('.ai-eval-setup-grid');
    assert.equal(grid.children.length, 4);
    assert.equal(grid.lastElementChild, button(startLabel));
    assert.ok(button(startLabel).classList.contains('ai-eval-start-btn'));
    assert.ok(grid.contains(field(folderLabel)));
    const summaryRow = doc.querySelector('.ai-eval-summary');
    const [options, configSummary, scanBadge] = summaryRow.children;
    assert.ok(options.matches('.ai-eval-options'));
    for (const label of ['仅送入第 1 个通道', '排除 NOTLABEL']) assert.ok(options.contains(field(label)));
    assert.ok(configSummary.matches('.ai-eval-config-summary'));
    assert.ok(scanBadge.matches('.ai-eval-scan-badge'));
    await click('选择测试集目录并扫描');
    await waitFor(() => doc.querySelector('#evalPreview'));
    assert.match(configSummary.textContent, /双通道配置.*CH2, CH4/);
    assert.equal(configSummary.title, configSummary.textContent);
    assert.match(scanBadge.textContent, /已扫描：8 个样本/);
    assert.equal(scanBadge.title, scanBadge.textContent);
    const tables = [...doc.querySelectorAll('#evalPreview .ai-eval-table')];
    assert.deepEqual(tables.map(table => table.querySelectorAll(':scope > colgroup > col').length), [5, 2]);
  });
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

for (const [scenario, restoredBeforePick, reply] of [
  ['while disabled', false, { canceled: false, dataset_dir: 'D:\\stale-dataset' }],
  ['after re-enabling', true, { canceled: false, dataset_dir: 'D:\\stale-dataset' }],
  ['when the old request fails', true, failure('AUTH_SESSION_CHANGED', '上一次目录选择已失效')],
]) {
  test(`dataset picker ignores a stale reply ${scenario}`, async () => {
    const stale = deferred();
    let picks = 0;
    await mount(async ({ doc, open, click, field, calls, render, waitFor }) => {
      await open();
      await click('选择测试集目录并扫描');
      assert.equal(picks, 1);
      await render({ canDatasetEval: false });
      assert.equal(field(folderLabel).disabled, true);
      if (restoredBeforePick) await render({ canDatasetEval: true });
      await React.act(async () => stale.resolve(reply));
      const scanCalls = () => calls.filter(([method]) => method === 'scan');
      assert.deepEqual(scanCalls(), []);
      assert.equal(field(folderLabel).value, '');
      assert.equal(doc.querySelector('#evalPreview'), null);
      assert.doesNotMatch(doc.body.textContent, /上一次目录选择已失效/);

      if (!restoredBeforePick) await render({ canDatasetEval: true });
      await click('选择测试集目录并扫描');
      await waitFor(() => doc.querySelector('#evalPreview'));
      assert.equal(picks, 2);
      assert.deepEqual(scanCalls().map(([, params]) => params.dataset_dir), [dir]);
    }, { rpc(method, params, fallback) {
      if (method === 'pick_dataset_dir' && ++picks === 1) return stale.promise;
      return fallback(method, params);
    } });
  });
}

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
    assert.ok(button('■ 停止推理').matches('.ai-eval-setup-grid > .ai-eval-start-btn'));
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

test('dashboard separates filters from labeled search and sorting, and reserves explicit table columns', async () => {
  await mount(async ({ doc, open, click, field, window, waitFor }) => {
    await open();
    await waitFor(() => names(doc).length === 2);
    const select = field('样本排序');
    const label = select.closest('label.ai-eval-sort-field');
    assert.ok(label, 'the sort select is wrapped by a visible label');
    assert.equal(label.querySelector('span').textContent, '排序方式');
    assert.match(select.title, /漏检\(NG→OK\).*误杀\(OK→NG\).*试算阈值/);
    assert.deepEqual([...select.options].map(option => [option.value, option.textContent]), [
      ['severity', '错判优先（离阈值越远越靠前）'], ['score_asc', '合格分数：从低到高'],
      ['score_desc', '合格分数：从高到低'], ['name', '样本名称：A → Z'],
    ]);
    const toolbar = doc.querySelector('#evalPopulated .ai-eval-table-controls');
    assert.ok(label.matches('.ai-eval-table-controls > .ai-eval-search-sort > label'));
    assert.ok(field('搜索样本名或路径').matches('.ai-eval-search-sort > .ai-eval-search-input'));
    assert.ok(toolbar.firstElementChild.matches('.ai-eval-pills[aria-label="样本筛选"]'));
    const table = doc.querySelector('#evalPopulated .ai-eval-results-table-wrap > table[aria-label="推理样本明细"]');
    assert.ok(table, 'results use their own stable scroll area');
    const columns = () => [...table.querySelectorAll(':scope > colgroup > col')].map(col => col.style.width);
    const widths = ['36px', '22%', '8%', '8%', '11%', '12%', '17%', '200px'];
    assert.deepEqual(columns(), widths);
    await click(/全部样本/, toolbar);
    assert.equal(names(doc).length, rows.length);
    assert.deepEqual(columns(), widths);

    const readout = doc.querySelector('.ai-eval-hist-head .ai-eval-hist-readout');
    assert.ok(readout);
    assert.equal(readout.title, readout.textContent);
    const canvas = doc.querySelector('canvas');
    canvas.getBoundingClientRect = () => ({ left: 0, width: canvas.width });
    await React.act(async () => canvas.dispatchEvent(new window.MouseEvent('mousemove', { bubbles: true, clientX: canvas.width / 2 })));
    assert.match(readout.title, /区间.*真实 OK.*NOTLABEL/);
    assert.equal(readout.title, readout.textContent);
    assert.ok(field('图上显示 NOTLABEL').closest('.ai-eval-legend > label.ai-eval-legend-toggle'));
  }, { job: status() });
});

test('sample selection is page-scoped and persists through search, filter and sort changes', async () => {
  const many = Array.from({ length: 62 }, (_, i) => sample(i + 1, 'OK', .1, { name: `${i === 0 ? 'other' : 'target'}-${String(i + 1).padStart(2, '0')}.wav` }));
  await mount(async ({ doc, field, input, button, click }) => {
    const bar = doc.querySelector('.ai-eval-selection-bar');
    assert.ok(bar?.previousElementSibling.matches('.ai-eval-search-sort'));
    const selectPage = field('全选当前页');
    const toggle = node => React.act(async () => node.click());
    const selected = () => Number(bar.textContent.match(/已选 (\d+) 条/)[1]);
    assert.equal(selected(), 0);
    assert.equal(button('清空选择').disabled, true);
    assert.equal(button('导出已选音频 (0) →').disabled, true);
    const first = field('选择样本 other-01.wav');
    await toggle(first);
    assert.equal(selected(), 1);
    assert.equal(first.closest('tr').dataset.selected, 'true');
    assert.equal(selectPage.checked, false);
    assert.equal(selectPage.indeterminate, true);
    await toggle(first);
    assert.equal(first.closest('tr').hasAttribute('data-selected'), false);
    assert.equal(selectPage.indeterminate, false);
    await toggle(first);
    await toggle(selectPage);
    assert.equal(selected(), 50);
    assert.equal(selectPage.checked, true);
    assert.equal(selectPage.indeterminate, false);
    await click('下一页');
    assert.equal(selectPage.checked, false);
    assert.equal(selectPage.indeterminate, false);
    await toggle(selectPage);
    assert.equal(selected(), 62);
    await toggle(selectPage);
    assert.equal(selected(), 50, 'unchecking page two leaves page one selected');
    await click('上一页');
    assert.equal(selectPage.checked, true);
    await input(field('搜索样本名或路径'), 'target');
    assert.equal(names(doc).length, 50);
    assert.equal(selectPage.indeterminate, true);
    await click('全选当前筛选 (61)');
    assert.equal(selected(), 62, 'includes search matches off-page and preserves existing non-matches');
    await click('下一页');
    assert.equal(names(doc).length, 11);
    assert.equal(selectPage.checked, true);
    await input(field('样本排序'), 'name');
    assert.equal(selectPage.checked, true);
    await click('漏检 NG→OK (0)', doc.querySelector('[aria-label="样本筛选"]'));
    assert.equal(selected(), 62);
    assert.equal(selectPage.checked, false);
    assert.equal(selectPage.disabled, true);
    assert.equal(button('全选当前筛选 (0)').disabled, true);
    assert.equal(doc.querySelector('#evalPopulated .ai-eval-table tbody td').colSpan, 8);
    await click('清空选择');
    assert.equal(selected(), 0);
    assert.equal(doc.querySelector('.ai-eval-selection-bar'), bar);
    await click('全部样本 (62)');
    assert.equal(doc.querySelectorAll('#evalPopulated tbody tr[data-selected]').length, 0);
  }, { tab: true, job: status({ total_samples: 62, completed_samples: 62, succeeded_samples: 62, failed_samples: 0, pending_samples: 0 }), rpc(method, params, fallback) {
    return method === 'results' ? paged(many, params.offset, 50) : fallback(method, params);
  } });
});

test('Electron at 1000px keeps all row actions inside the cell and selection geometry fixed', async t => {
  const { createServer } = await import('vite');
  const { default: react } = await import('@vitejs/plugin-react');
  const { _electron, expect } = require('@playwright/test');
  const root = path.resolve(__dirname, '..');
  const entry = '/dataset-eval-layout.js';
  const renderer = await createServer({
    root, configFile: false, appType: 'custom', logLevel: 'silent',
    server: { host: '127.0.0.1', port: 0, strictPort: false, hmr: false, fs: { allow: ['..'] } },
    plugins: [react(), {
      name: 'dataset-eval-layout-fixture',
      resolveId: id => id === entry ? `\0${entry}` : null,
      load: id => id === `\0${entry}` ? `
        import React from 'react';
        import { createRoot } from 'react-dom/client';
        import '/src/styles.css';
        import '/src/DevelopManagementPages.css';
        import { AiDatasetEvalTab, datasetEvalTransport } from '/src/AiDatasetEvalTab.tsx';
        import { useDatasetExportSession } from '/src/AiDatasetExportView.tsx';
        function Workspace() {
          const exportSession = useDatasetExportSession(true, datasetEvalTransport);
          return React.createElement(AiDatasetEvalTab, { canDatasetEval: true, captureActive: false, exportSession });
        }
        createRoot(document.getElementById('root')).render(React.createElement(Workspace));` : null,
    }],
  });
  let app;
  try {
    // Vite 7's renderer.listen(0) treats 0 as unset and starts at 5173.
    // Bind its HTTP server directly so the OS assigns the loopback port.
    const { httpServer } = renderer;
    const { host, port } = renderer.config.server;
    const listening = once(httpServer, 'listening');
    httpServer.listen(port, host);
    await listening;
    const address = httpServer.address();
    assert.notEqual(address.port, 5173, 'the layout fixture must not use the development port');
    const url = `http://${host}:${address.port}/`;

    const scratch = mkdtempSync(path.join(root, 'node_modules', '.dataset-eval-layout-'));
    t.after(() => rmSync(scratch, { recursive: true, force: true, maxRetries: 3 }));
    const mainPath = path.join(scratch, 'main.cjs');
    writeFileSync(mainPath, `
      const { app, BrowserWindow } = require('electron');
      let window;
      app.whenReady().then(() => {
        window = new BrowserWindow({ width: 1000, height: 1050, useContentSize: true, show: false,
          webPreferences: { contextIsolation: false, nodeIntegration: false } });
        return window.loadURL('about:blank');
      }).catch(error => { console.error(error); app.exit(1); });
    `);
    app = await _electron.launch({ executablePath: require('electron'),
      args: [mainPath, '--disable-gpu', `--user-data-dir=${path.join(scratch, 'profile')}`] });
    const page = await app.firstWindow();
    const replies = {
      status: status(), results: paged(rows, 0, rows.length), scan_status: snapshot('scan-1'), playback_status: idlePlayback,
      'ai.list_toolchains': { toolchains: [tool], page: 1, page_size: 50, total: 1 }, 'config.list': { configs: [], page: 1, page_size: 50, total: 0 },
    };
    await page.addInitScript(replies => {
      window.backend = {
        invoke: async method => replies[method],
        invokeAiDatasetEval: async (method, params) => ({ ok: true, value: method.endsWith('_scan_rows')
          ? (params.kind === 'samples' ? replies.results : { items: [{ path: 'bad.wav', message: 'WAV 文件头损坏' }], total: 1, offset: 0, next_offset: 1, has_more: false })
          : replies[method.slice('ai.dataset_eval_'.length)] }),
      };
    }, replies);
    const html = await renderer.transformIndexHtml('/', `<!doctype html><html><head><meta charset="utf-8"></head>
      <body><div id="root"></div><script type="module" src="${entry}"></script></body></html>`);
    await page.route(url, route => route.fulfill({ contentType: 'text/html', body: html }));
    const pageErrors = [];
    page.on('pageerror', error => pageErrors.push(error.message));
    await page.goto(url);
    assert.equal(await page.evaluate(() => innerWidth), 1000);
    const wrap = page.locator('.ai-eval-results-table-wrap');
    await expect(wrap).toContainText('motor-3.wav').catch(async error => {
      throw new Error(`${error.message}\n${pageErrors.join('\n')}\n${await page.locator('body').innerText()}`);
    });
    const bar = page.locator('.ai-eval-selection-bar');
    await expect(bar).toContainText('已选 0 条');
    const geometry = async () => ({ bar: await bar.boundingBox(), table: await wrap.boundingBox() });
    const before = await geometry();
    assert.ok(before.bar.height >= 34);
    assert.ok(before.bar.x + before.bar.width <= 1000);
    assert.ok(await bar.evaluate(node => node.scrollWidth <= node.clientWidth));
    await page.getByRole('checkbox', { name: '选择样本 motor-3.wav' }).check();
    await expect(bar).toContainText('已选 1 条');
    assert.deepEqual(await geometry(), before);
    await page.getByRole('button', { name: '清空选择' }).click();
    assert.deepEqual(await geometry(), before);
    await wrap.evaluate(node => { node.scrollLeft = node.scrollWidth; });
    const actions = wrap.locator('.ai-eval-row-actions').first();
    assert.deepEqual(await actions.getByRole('button').allTextContents(), ['▶ 试听', 'STFT', '导出']);
    const clippedActions = await actions.evaluate(node => {
      const cell = node.closest('td').getBoundingClientRect();
      const scroller = node.closest('.ai-eval-results-table-wrap');
      const edge = scroller.getBoundingClientRect().left + scroller.clientLeft + scroller.clientWidth;
      return [...node.children].flatMap(button => {
        const { left, right } = button.getBoundingClientRect();
        const { scrollWidth, clientWidth, textContent } = button;
        const { whiteSpace } = getComputedStyle(button);
        return whiteSpace !== 'nowrap' || scrollWidth > clientWidth || left < cell.left || right > Math.min(cell.right, edge)
          ? [{ textContent, left, right, scrollWidth, clientWidth, whiteSpace, cell: [cell.left, cell.right], edge }] : [];
      });
    });
    assert.deepEqual(clippedActions, [], 'all three buttons fit in their cell and can be scrolled fully into view');
  } finally {
    try { await app?.close(); }
    finally { await renderer.close(); }
  }
});

test('confusion matrix communicates the selected filter from either the matrix or the toolbar', async () => {
  await mount(async ({ doc, open, button, click, waitFor }) => {
    await open();
    await waitFor(() => names(doc).length === 2);
    const matrix = doc.querySelector('.ai-eval-matrix');
    const pressed = () => [...matrix.querySelectorAll('button')].map(cell => cell.getAttribute('aria-pressed'));
    assert.deepEqual(pressed(), ['false', 'false', 'false', 'false']);
    await click(/正确拦截/, matrix);
    assert.deepEqual(names(doc), ['motor-4.wav']);
    assert.deepEqual(pressed(), ['false', 'false', 'false', 'true']);
    const filters = doc.querySelector('.ai-eval-pills');
    assert.equal(button(/正确拦截/, filters).getAttribute('aria-pressed'), 'true');
    await click(/漏检 NG→OK/, filters);
    assert.deepEqual(names(doc), ['motor-3.wav']);
    assert.deepEqual(pressed(), ['false', 'false', 'true', 'false']);
    await click(/全部样本/, filters);
    assert.deepEqual(pressed(), ['false', 'false', 'false', 'false']);
    assert.equal(matrix.querySelectorAll(':scope > colgroup > col').length, 3);
  }, { job: status() });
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
    const tabs = doc.querySelector('.ai-eval-sub-tabs');
    const dashboard = doc.querySelector('#evalPopulated');
    const workspaceChildren = [...tabs.parentElement.children];
    assert.equal(tabs.nextElementSibling, dashboard);
    await click('▶ 试听');
    assert.deepEqual(calls.find(([m]) => m === 'play_sample')[1], { job_id: 'job-1', sample_id: 7, channel_index: 0 });
    await waitFor(() => doc.body.textContent.includes('正在播放：motor-7.wav'));
    assert.match(doc.body.textContent, /CH2.*0\.5s \/ 1\.0s/);
    const dock = tabs.querySelector('.ai-eval-playback-dock');
    const playbackStatus = dock?.querySelector('[role="status"]');
    assert.ok(playbackStatus, 'playback status belongs in the sub-tab dock, not a workspace banner');
    assert.match(playbackStatus.textContent, /正在播放：motor-7\.wav/);
    assert.ok([...playbackStatus.querySelectorAll('button')].some(button => button.textContent === '■ 停止试听'));
    assert.deepEqual([...tabs.parentElement.children], workspaceChildren, 'playback must not insert a new row');
    assert.ok(dashboard.querySelector('.ai-eval-row-actions > button.ai-eval-play-btn'));
    assert.equal(dashboard.querySelector('.ai-eval-play-btn').textContent, '■ 停止');
    await click('■ 停止');
    assert.deepEqual(calls.find(([m]) => m === 'stop_playback')[1], { playback_id: 'play-1' });
    await waitFor(() => !doc.body.textContent.includes('正在播放：'));
    assert.equal(dock.querySelector('[role="status"]'), null);
    assert.equal(dashboard.querySelector('.ai-eval-play-btn').textContent, '▶ 试听');
    assert.deepEqual([...tabs.parentElement.children], workspaceChildren);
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

const stftCanvas = 'STFT 时频图';
const stftGrid = { sample_rate_hz: 8000, duration_sec: 10, times: [2.5, 7.5], frequencies: [0, 2000], levels_db: [[-90, -60], [-40, -20]] };
const windowInfo = { window_start_frame: 4000, window_end_frame_exclusive: 68000, window_start_sec: .5, window_end_sec: 8.5, effective_window_duration_ms: 8000 };
const pairedRows = rows.map(row => row.sample_id === 3 ? { ...row, morphology: 'split_channels', window: windowInfo, source_file_count: 2,
  source_files: [`${dir}\\NG\\motor-3_CH2.wav`, `${dir}\\NG\\motor-3_CH4.wav`],
  channels: [...row.channels, { number: 4, file_index: 1, wav_channel_index: 0 }] } : row);
const stftDone = (id, selection, stft = stftGrid) => ({ stft_id: id, ...selection, phase: 'completed', fatal_error: null, stft });
const exportDir = 'D:\\Review';
const exportDone = (export_id, export_dir = exportDir, attrs = {}) => ({ export_id, export_dir, phase: 'completed', fatal_error: null,
  exported_samples: 1, copied_files: 1, category_counts: { OK_to_NG: 1 }, summary_csv_path: null, error_count: 0, ...attrs });

test('normal STFT state steps through the trial-threshold queue, authorizes CH4 and renders hover, palette and window', async () => {
  const tasks = new Map();
  const cleanRows = pairedRows.map(row => row.status === 'failed' ? { ...row, status: 'ok', raw_passed: true } : row);
  let playback = idlePlayback;
  await mount(async ({ doc, window, open, click, button, field, input, draws, calls }) => {
    await open();
    assert.ok(doc.querySelector('#evalPopulated'));
    assert.equal(doc.querySelector('[role="alert"]'), null);
    assert.equal(calls.some(([m]) => m === 'stft_start'), false);
    await click('STFT', doc.querySelector('tr[data-outcome="NG_to_OK"]'));
    const stft = doc.querySelector('#evalStft');
    assert.match(stft.textContent, /待排查样本队列.*真实 NG.*AI 判为 OK.*漏检/);
    assert.match(stft.textContent, /分数：0\.80 \/ 阈值 0\.65/);
    assert.match(stft.textContent, /0\.500.*8\.500.*8,000 Hz/);
    assert.match(stft.textContent, /motor-3_CH2\.wav.*motor-3_CH4\.wav/);
    const paths = stft.querySelector('.ai-eval-stft-paths');
    assert.equal(paths.title, paths.textContent);
    assert.ok(stft.querySelector('.ai-eval-stft-head-row > .ai-eval-stft-score'));
    for (const label of ['← 上一条', '下一条 →']) assert.ok(button(label, stft).matches('.ai-eval-stft-nav > button'));
    assert.ok(button('▶ 试听当前通道', stft).classList.contains('ai-eval-stft-play-btn'));
    assert.equal(stft.querySelector('[aria-current="true"]').querySelector('strong').textContent, 'motor-3.wav');
    assert.equal(button('← 上一条', stft).disabled, true);
    assert.match(field('显示与试听通道').options[0].textContent, /CH2.*已送入 AI/);
    assert.match(field('显示与试听通道').options[1].textContent, /CH4.*未送入 AI/);
    assert.equal(draws.filter(([op, dash, target]) => op === 'setLineDash' && dash.length && target === stftCanvas).length, 1);
    const canvas = stft.querySelector('canvas');
    canvas.getBoundingClientRect = () => ({ left: 0, top: 0, width: canvas.width, height: canvas.height });
    await React.act(async () => canvas.dispatchEvent(new window.MouseEvent('mousemove', { bubbles: true, clientX: canvas.width * .75, clientY: canvas.height * .25 })));
    assert.match(stft.textContent, /7\.5 s.*2000 Hz.*-20 dB/);
    const cellColors = () => draws.filter(([op, value, target]) => op === 'fillStyle' && target === stftCanvas && value.startsWith('rgb('));
    const priorColor = cellColors().at(-1);
    assert.ok(priorColor);
    await input(field('色阶'), 'inferno');
    assert.notDeepEqual(cellColors().at(-1), priorColor);
    assert.equal(tasks.size, 1);
    await input(field('显示与试听通道'), '1');
    assert.deepEqual([...tasks.values()].at(-1), { job_id: 'job-1', sample_id: 3, channel_index: 1 });
    await click('▶ 试听当前通道', stft);
    assert.deepEqual(calls.find(([m]) => m === 'play_sample')[1], { job_id: 'job-1', sample_id: 3, channel_index: 1 });
    await click('■ 停止试听', stft);
    assert.deepEqual(calls.find(([m]) => m === 'stop_playback')[1], { playback_id: 'inspect' });
    await click('下一条 →', stft);
    assert.equal(stft.dataset.sampleId, '2');
    assert.equal(button('下一条 →', stft).disabled, true);
    await click('← 上一条', stft);
    assert.equal(stft.dataset.sampleId, '3');
    await input(field('显示与试听通道'), '1');
    assert.equal(tasks.size, 3, 'revisiting cached channels does not start new work');
    await input(field('样本队列筛选'), 'all');
    assert.equal(stft.querySelectorAll('.ai-eval-stft-queue button').length, 8);
    await click('评估分析与错判清单');
    await input(field('试算合格阈值数值'), '0.85');
    await click('STFT 时频排查');
    const updated = doc.querySelector('#evalStft');
    assert.match(updated.querySelector('header').textContent, /真实 NG.*AI 判为 NG.*一致.*阈值 0\.85/);
    assert.equal(tasks.size, 3, 'trial threshold changes the verdict but does not regenerate audio data');
    await click('将该批错判导出音频 →', updated);
    assert.ok(doc.querySelector('#evalExport'));
  }, { job: status({ succeeded_samples: 7, failed_samples: 0 }), rpc(method, params, fallback) {
    if (method === 'results') return paged(cleanRows, params.offset);
    if (method === 'stft_start') { const stft_id = String(tasks.size + 1); tasks.set(stft_id, params); return { stft_id, phase: 'running' }; }
    if (method === 'stft_status') return stftDone(params.stft_id, tasks.get(params.stft_id));
    if (method === 'play_sample') { playback = { playback_id: 'inspect', ...params, phase: 'playing', message: null, timing: null }; return playback; }
    if (method === 'stop_playback') { playback = { ...playback, phase: 'stopped' }; return { stopped: true }; }
    if (method === 'playback_status') return playback;
    return fallback(method, params);
  } });
});

test('STFT serializes the single backend worker, hides stale replies, and retries decode and invalid-grid failures', async () => {
  const stale = deferred(), latest = deferred();
  const requests = [];
  let oldReads = 0;
  await mount(async ({ doc, calls, open, click, field, input, waitFor }) => {
    await open();
    await click('STFT 时频排查');
    const stft = doc.querySelector('#evalStft');
    assert.match(stft.textContent, /正在加载 STFT/);
    const stage = stft.querySelector('.ai-eval-stft-stage');
    assert.ok(stage, 'STFT reserves the same stage across loading, failure, and success');
    assert.match(stage.querySelector('[role="status"]').textContent, /正在加载 STFT/);
    await input(field('显示与试听通道'), '1');
    await click('下一条 →', stft);
    assert.equal(requests.length, 1);
    await waitFor(() => oldReads === 2);
    await React.act(async () => stale.resolve(stftDone('1', requests[0])));
    assert.equal(stft.dataset.sampleId, '2');
    assert.equal(stft.querySelector('canvas'), null);
    assert.match(stft.textContent, /正在加载 STFT/);
    assert.deepEqual(requests.map(({ sample_id, channel_index }) => [sample_id, channel_index]), [[3, 0], [2, 0]]);
    await React.act(async () => latest.resolve({ stft_id: '2', ...requests[1], phase: 'failed', fatal_error: { code: 'IO_ERROR', message: 'WAV 解码失败' } }));
    assert.match(stft.querySelector('[role="alert"]').textContent, /WAV 解码失败/);
    assert.match(stage.querySelector('[role="alert"]').textContent, /WAV 解码失败/);
    await click('重试加载', stft);
    assert.match(stft.querySelector('[role="alert"]').textContent, /回执无效/);
    await click('重试加载', stft);
    assert.match(stft.querySelector('[role="alert"]').textContent, /回执无效/, 'finite levels outside the f32 wire range are rejected');
    await click('重试加载', stft);
    assert.ok(stft.querySelector('canvas'));
    assert.ok(stage.querySelector('canvas[aria-label="STFT 时频图"]'));
    assert.equal(calls.filter(([m]) => m === 'stft_start').length, 5);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'results') return paged(pairedRows, params.offset);
    if (method === 'stft_start') { requests.push(params); return { stft_id: String(requests.length), phase: 'running' }; }
    if (method === 'stft_status') {
      if (params.stft_id === '1') return ++oldReads === 1 ? { stft_id: '1', ...requests[0], fatal_error: null, phase: 'running' } : stale.promise;
      if (params.stft_id === '2') return latest.promise;
      if (params.stft_id === '3') return stftDone('3', requests[1], { ...stftGrid, levels_db: [[null]] });
      if (params.stft_id === '4') return stftDone('4', requests[1], { ...stftGrid, levels_db: [[1e300, 0], [0, -1e300]] });
      return stftDone(params.stft_id, requests[1]);
    }
    return fallback(method, params);
  } });
});

test('STFT retries a network read with the known task ID instead of starting busy work again', async () => {
  const selection = { job_id: 'job-1', sample_id: 3, channel_index: 0 };
  let reads = 0, starts = 0;
  await mount(async ({ doc, open, click }) => {
    await open();
    await click('STFT 时频排查');
    const view = doc.querySelector('#evalStft');
    assert.match(view.querySelector('[role="alert"]').textContent, /连接中断/);
    await click('重试加载', view);
    assert.ok(view.querySelector('canvas'));
    assert.equal(starts, 1);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'stft_start') return ++starts === 1 ? { stft_id: 'known', phase: 'running' } : failure('DATASET_EVAL_BUSY', '任务仍在运行');
    if (method === 'stft_status') return ++reads === 1 ? failure('BRIDGE_UNCERTAIN', '连接中断') : stftDone('known', selection);
    return fallback(method, params);
  } });
});

test('STFT playhead requires a matching job, sample and channel, the playing phase and valid timing', async () => {
  const selection = { job_id: 'job-1', sample_id: 3, channel_index: 0 };
  const timing = { source_sample_rate: 8000, device_sample_rate: 48000, source_frames: '80000', device_frames: '480000', copied_device_frames: '120000' };
  const playing = { playback_id: 'playing', ...selection, phase: 'playing', message: null, timing };
  let playback = { ...playing, job_id: 'other' };
  await mount(async ({ doc, open, click, calls, waitFor, field, input, draws, button }) => {
    await open();
    await click('STFT 时频排查');
    const view = doc.querySelector('#evalStft');
    const cursor = () => view.querySelector('.ai-eval-stft-playhead');
    assert.equal(cursor(), null);
    const changePlayback = async next => {
      const before = calls.filter(([m]) => m === 'playback_status').length;
      playback = next;
      await waitFor(() => calls.filter(([m]) => m === 'playback_status').length > before);
    };
    for (const next of [{ ...playing, sample_id: 2 }, { ...playing, channel_index: 1 }, { ...playing, timing: null },
      { ...playing, timing: { ...timing, copied_device_frames: '480001' } }]) {
      await changePlayback(next);
      assert.equal(cursor(), null);
    }
    await changePlayback({ ...playing, phase: 'starting' });
    assert.ok(!cursor(), 'starting with timing does not display a playhead');
    assert.equal(button('■ 停止试听', view).disabled, false, 'starting is still stoppable');
    await changePlayback(playing);
    assert.match(cursor().getAttribute('aria-label'), /2\.5 s/);
    const cellsDrawn = () => draws.filter(([op, ...args]) => op === 'fillRect' && args.at(-1) === stftCanvas).length;
    const before = cellsDrawn();
    await changePlayback({ ...playing, timing: { ...timing, copied_device_frames: '144000' } });
    assert.match(cursor().getAttribute('aria-label'), /3 s/);
    assert.equal(cellsDrawn(), before, 'playback ticks do not repaint the spectrogram');
    await input(field('显示与试听通道'), '1');
    assert.equal(cursor(), null);
    await input(field('显示与试听通道'), '0');
    assert.ok(cursor());
    await changePlayback({ ...playing, phase: 'stopping' });
    assert.ok(!cursor(), 'stopping with timing does not display a playhead');
    assert.equal(button('■ 停止试听', view).disabled, true);
    await changePlayback({ ...playing, phase: 'completed' });
    assert.equal(cursor(), null);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'results') return paged(pairedRows, params.offset);
    if (method === 'playback_status') return playback;
    if (method === 'stft_start') return { stft_id: String(params.channel_index), phase: 'running' };
    if (method === 'stft_status') return stftDone(params.stft_id, { ...selection, channel_index: Number(params.stft_id) });
    return fallback(method, params);
  } });
});

test('STFT queue renders at most 40 items and follows the selected sample across page boundaries', async () => {
  const largeRows = Array.from({ length: 125 }, (_, i) => sample(i + 1, 'OK', .1, { name: `motor-${String(i + 1).padStart(3, '0')}.wav` }));
  const largeSummary = { ...summary, total_samples: 125, ok_samples: 125, ng_samples: 0, notlabel_samples: 0, single_channel_samples: 125 };
  let selection;
  await mount(async ({ doc, open, click, button }) => {
    await open();
    await click('STFT 时频排查');
    const view = doc.querySelector('#evalStft');
    const queue = view.querySelector('.ai-eval-stft-queue');
    const active = () => queue.querySelector('[aria-current="true"] strong')?.textContent;
    assert.ok(queue.querySelectorAll('button').length <= 40, 'the full 125-row queue must not be rendered');
    assert.match(view.textContent, /第 1 \/ 4 页/);
    await click(/^motor-040\.wav/, queue);
    assert.equal(active(), 'motor-040.wav');
    await click('下一条 →', view);
    assert.match(view.textContent, /第 2 \/ 4 页/);
    assert.equal(active(), 'motor-041.wav');
    assert.equal(view.querySelector('header h3').textContent, active());
    assert.ok(queue.querySelectorAll('button').length <= 40);
    await click('← 上一条', view);
    assert.match(view.textContent, /第 1 \/ 4 页/);
    assert.equal(active(), 'motor-040.wav');
    assert.equal(button('‹ 上页', view).disabled, true);
    await click('下页 ›', view);
    assert.equal(active(), 'motor-041.wav');
    await click('‹ 上页', view);
    assert.equal(active(), 'motor-001.wav');
  }, { job: status({ total_samples: 125, completed_samples: 125, succeeded_samples: 125, failed_samples: 0, pending_samples: 0 }), rpc(method, params, fallback) {
    if (method === 'results' || (method === 'scan_rows' && params.kind === 'samples')) return paged(largeRows, params.offset, 100);
    if (method === 'scan_status') return snapshot(params.scan_id, { summary: largeSummary });
    if (method === 'stft_start') { selection = params; return { stft_id: String(params.sample_id), phase: 'running' }; }
    if (method === 'stft_status') return stftDone(params.stft_id, selection);
    return fallback(method, params);
  } });
});

test('STFT and export display the exact trial threshold used for a borderline verdict', async () => {
  const borderlineRows = rows.map(row => row.sample_id === 2 ? { ...row, score: .652 } : row);
  const selection = { job_id: 'job-1', sample_id: 2, channel_index: 0 };
  await mount(async ({ doc, open, click, field, input, calls }) => {
    await open();
    assert.equal(doc.querySelector('tr[data-outcome="OK_to_NG"]'), null);
    await input(field('试算合格阈值数值'), '0.654');
    const borderline = [...doc.querySelectorAll('tr[data-outcome="OK_to_NG"]')].find(row => row.textContent.includes('motor-2.wav'));
    assert.match(borderline.textContent, /0\.652.*预测 NG/);
    await click('STFT', borderline);
    const view = doc.querySelector('#evalStft');
    assert.match(view.querySelector('header').textContent, /AI 判为 NG/);
    assert.equal(view.querySelector('.ai-eval-stft-score').textContent, '分数：0.652 / 阈值 0.654');
    await click('将该批错判导出音频 →', view);
    assert.match(doc.querySelector('#evalExport').textContent, /当前导出将依据试算阈值 0\.654 自动筛选/);
    assert.match(doc.querySelector('#evalExport pre').textContent, /OK_to_NG.*2 样本/);
    await input(field('导出目标文件夹'), exportDir);
    await click('开始导出错误音频');
    assert.equal(calls.find(([m]) => m === 'export_errors')[1].threshold, .654);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'results') return paged(borderlineRows, params.offset);
    if (method === 'stft_start') return { stft_id: 'borderline', phase: 'running' };
    if (method === 'stft_status') return stftDone(params.stft_id, selection);
    if (method === 'export_errors') return { export_id: 'precise', phase: 'running' };
    if (method === 'export_status') return exportDone('precise');
    return fallback(method, params);
  } });
});

test('quick export replaces the selection and batch export submits sorted sample IDs with selected-outcome receipts', async () => {
  await mount(async ({ doc, field, input, button, click, calls, waitFor }) => {
    const toggle = label => React.act(async () => field(label).click());
    const scopeTabs = () => doc.querySelector('[role="group"][aria-label="导出范围"]');
    const view = () => doc.querySelector('#evalExport');
    const tree = () => view().querySelector('pre').textContent;
    await toggle('选择样本 motor-2.wav');
    const actions = field('选择样本 motor-3.wav').closest('tr').querySelector('.ai-eval-row-actions');
    assert.deepEqual([...actions.querySelectorAll('button')].map(button => button.textContent), ['▶ 试听', 'STFT', '导出']);
    await click('导出', actions);
    assert.equal(button('按列表勾选导出 (1)', scopeTabs()).getAttribute('aria-pressed'), 'true');
    assert.match(view().textContent, /当前导出将按列表已勾选的 1 条样本导出，并依据试算阈值 0\.65 划分归属文件夹；不会移动或修改原始文件。/);
    assert.match(tree(), /NG_to_OK.*1 样本 · 2 个 WAV 文件/);
    assert.doesNotMatch(tree(), /OK_to_NG/);
    await click('返回列表调整勾选');
    assert.equal(field('选择样本 motor-3.wav').checked, true);
    assert.equal(field('选择样本 motor-2.wav').checked, false);
    await click(/导出错误音频 \(/);
    assert.equal(button('按错判类别导出', scopeTabs()).getAttribute('aria-pressed'), 'true');
    await click('按列表勾选导出 (1)', scopeTabs());
    await click('浏览目录');
    assert.equal(field('导出目标文件夹').value, exportDir);
    await toggle('仅复制送入 AI');
    assert.match(tree(), /NG_to_OK.*1 样本 · 1 个 WAV 文件/);
    await click('清空勾选');
    assert.equal(button('开始导出已选音频').disabled, true);
    assert.equal(button('清空勾选').disabled, true);
    await click('返回列表调整勾选');
    await click('全部样本 (8)');
    await toggle('选择样本 motor-8.wav');
    await toggle('选择样本 motor-1.wav');
    await click('导出已选音频 (2) →');
    assert.equal(button('按列表勾选导出 (2)', scopeTabs()).getAttribute('aria-pressed'), 'true');
    assert.match(view().textContent, /1\. 已勾选列表样本共 2 个样本 · 2 个文件/);
    assert.deepEqual([...view().querySelectorAll('.ai-eval-selected-summary .ai-eval-badge')].map(b => b.textContent), [
      'TP_OK · 1 样本 / 1 文件', 'PENDING · 1 样本 / 1 文件',
    ]);
    assert.match(tree(), /TP_OK[\s\S]*PENDING[\s\S]*summary\.csv/);
    assert.doesNotMatch(tree(), /NG_to_OK|OK_to_NG/);
    await toggle('同时在导出根目录生成');
    assert.doesNotMatch(tree(), /summary\.csv/);
    await click('开始导出已选音频');
    assert.deepEqual(calls.filter(([method]) => method === 'export_errors').map(([, params]) => params), [
      { job_id: 'job-1', threshold: .65, export_dir: exportDir, sample_ids: [1, 8], mode: 'ai_selected_only', summary_csv: false },
    ]);
    await waitFor(() => /导出完成：2 个样本 · 2 个 WAV 文件/.test(view().textContent));
    await click('← 返回 STFT 查看样本');
    await click('将该批错判导出音频 →');
    assert.equal(button('按错判类别导出', scopeTabs()).getAttribute('aria-pressed'), 'true');
  }, { tab: true, job: status(), rpc(method, params, fallback) {
    if (method === 'results') return paged(pairedRows, params.offset);
    if (method === 'pick_export_dir') return { canceled: false, export_dir: exportDir };
    if (method === 'export_errors') return { export_id: 'selected', phase: 'running' };
    if (method === 'export_status') return exportDone('selected', exportDir, { exported_samples: 2, copied_files: 2, category_counts: { TP_OK: 1, PENDING: 1 } });
    return fallback(method, params);
  } });
});

test('a selected export shares the in-flight and lost-ACK locks with category export', async () => {
  const ack = deferred();
  await mount(async ({ doc, click, field, input, button, calls }) => {
    await click('导出', field('选择样本 motor-3.wav').closest('tr'));
    await input(field('导出目标文件夹'), exportDir);
    await click('开始导出已选音频');
    await click('按错判类别导出');
    assert.equal(button('开始导出错误音频').disabled, true);
    await React.act(async () => ack.resolve(failure('BRIDGE_UNCERTAIN', '启动回执丢失', true)));
    assert.match(doc.querySelector('#evalExport [role="alert"]').textContent, /导出启动未确认/);
    assert.equal(button('开始导出错误音频').disabled, true);
    await click('按列表勾选导出 (1)');
    assert.equal(button('开始导出已选音频').disabled, true);
    await click('开始导出已选音频');
    await click('按错判类别导出');
    await click('开始导出错误音频');
    const starts = () => calls.filter(([method]) => method === 'export_errors').map(([, params]) => params);
    assert.deepEqual(starts().map(p => p.sample_ids), [[3]]);
    await click('已核对目标目录，解锁重新导出');
    assert.equal(button('开始导出错误音频').disabled, false);
    await click('开始导出错误音频');
    assert.deepEqual(starts().map(p => [p.sample_ids, p.categories]), [[[3], undefined], [undefined, ['NG_to_OK', 'OK_to_NG']]]);
  }, { tab: true, job: status(), rpc(method, params, fallback) {
    if (method === 'export_errors') return params.sample_ids ? ack.promise : { export_id: 'confirmed', phase: 'running' };
    if (method === 'export_status') return exportDone('confirmed');
    return fallback(method, params);
  } });
});

test('already-loaded results keep inspection and selection but disable selected export without permission', async () => {
  await mount(async ({ doc, field, click, button, render, calls }) => {
    const checkbox = field('选择样本 motor-3.wav');
    await React.act(async () => checkbox.click());
    const row = checkbox.closest('tr');
    assert.equal(button('导出', row).disabled, false);
    assert.equal(button('导出已选音频 (1) →').disabled, false);
    await render({ canDatasetEval: false });
    assert.equal(checkbox.checked, true);
    assert.equal(button('导出', row).disabled, true);
    assert.equal(button('导出已选音频 (1) →').disabled, true);
    await click('导出', row);
    await click('导出已选音频 (1) →');
    assert.ok(doc.querySelector('#evalPopulated'));
    assert.equal(calls.some(([method]) => method === 'export_errors'), false);
  }, { tab: true, job: status() });
});

test('a new job resets selection and export scope even when it has the same sample IDs', async () => {
  await mount(async ({ doc, field, click, button, waitFor }) => {
    await click('导出', field('选择样本 motor-3.wav').closest('tr'));
    assert.equal(button('按列表勾选导出 (1)').getAttribute('aria-pressed'), 'true');
    await click('返回列表调整勾选');
    assert.equal(field('选择样本 motor-3.wav').checked, true);
    await click('重试失败项');
    await waitFor(() => names(doc).length === 2);
    assert.equal(field('选择样本 motor-3.wav').checked, false);
    assert.match(doc.querySelector('.ai-eval-selection-bar').textContent, /已选 0 条/);
    await click('导出错误音频');
    assert.equal(button('按错判类别导出').getAttribute('aria-pressed'), 'true');
    assert.equal(button('按列表勾选导出 (0)').getAttribute('aria-pressed'), 'false');
  }, { tab: true, job: status(), rpc(method, params, fallback) {
    if (method === 'start') return { job_id: 'job-retry', phase: 'running', default_threshold: .65 };
    if (method === 'status' && params.job_id === 'job-retry') return status({ job_id: 'job-retry' });
    return fallback(method, params);
  } });
});

test('error export stays in sync with threshold, selected files and summary, then shows a byte-paged partial receipt', async () => {
  const errors = [{ path: 'one.wav', message: '无法打开' }, { path: 'two.wav', message: '磁盘写入失败' }];
  let reads = 0;
  await mount(async ({ doc, calls, open, click, field, input, button, waitFor }) => {
    await open();
    await click('导出错误音频');
    const tree = () => doc.querySelector('#evalExport pre').textContent;
    assert.match(tree(), /NG_to_OK.*1 样本 · 2 个 WAV 文件/);
    assert.match(tree(), /summary\.csv/);
    assert.equal(button('开始导出错误音频').disabled, true);
    await click('浏览目录');
    assert.equal(field('导出目标文件夹').value, exportDir);
    assert.ok(tree().startsWith(exportDir));
    await React.act(async () => field('仅复制送入 AI').click());
    assert.match(tree(), /NG_to_OK.*1 样本 · 1 个 WAV 文件/);
    await React.act(async () => field('漏检样本').click());
    assert.doesNotMatch(tree(), /NG_to_OK/);
    await React.act(async () => field('误杀样本').click());
    assert.equal(button('开始导出错误音频').disabled, true);
    await React.act(async () => field('推理失败样本').click());
    assert.match(tree(), /FAILED.*1 样本/);
    await React.act(async () => field('NOTLABEL 预测为 NG').click());
    assert.match(tree(), /NOTLABEL_as_NG.*1 样本/);
    await React.act(async () => field('误杀样本').click());
    await React.act(async () => field('同时在导出根目录生成').click());
    assert.doesNotMatch(tree(), /summary\.csv/);
    await click('返回调整阈值');
    await input(field('试算合格阈值数值'), '.85');
    await click('导出错误音频');
    assert.match(doc.querySelector('#evalExport').textContent, /当前导出将依据试算阈值 0\.85/);
    assert.match(tree(), /OK_to_NG.*2 样本 · 2 个 WAV 文件/);
    assert.doesNotMatch(tree(), /NG_to_OK|PENDING/);
    await React.act(async () => field('同时在导出根目录生成').click());
    await click('开始导出错误音频');
    assert.equal(button('开始导出错误音频').disabled, true);
    assert.match(doc.querySelector('#evalExport').textContent, /正在导出错误音频/);
    assert.deepEqual(calls.find(([m]) => m === 'export_errors')[1], { job_id: 'job-1', export_dir: exportDir, threshold: .85,
      mode: 'ai_selected_only', categories: ['OK_to_NG', 'FAILED', 'NOTLABEL_as_NG'], summary_csv: true });
    await waitFor(() => doc.querySelector('#evalExport').textContent.includes('one.wav'));
    assert.doesNotMatch(doc.querySelector('#evalExport').textContent, /two\.wav/);
    const columns = [...doc.querySelectorAll('#evalExport [aria-label="导出文件错误"] table > colgroup > col')];
    assert.deepEqual(columns.map(col => col.style.width), ['45%', '55%']);
    await click('下一页', doc.querySelector('#evalExport'));
    assert.match(doc.querySelector('#evalExport').textContent, /two\.wav.*磁盘写入失败/);
    await click('上一页', doc.querySelector('#evalExport'));
    assert.match(doc.querySelector('#evalExport').textContent, /导出完成.*1 个样本.*1 个 WAV.*summary\.csv/);
    assert.match(doc.querySelector('#evalExport').textContent, /2 条文件错误/);
    assert.deepEqual(calls.filter(([m]) => m === 'export_error_rows').map(([, params]) => params.offset), [0, 1, 0]);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'results') return paged(pairedRows, params.offset);
    if (method === 'pick_export_dir') { assert.deepEqual(params, {}); return { canceled: false, export_dir: exportDir }; }
    if (method === 'export_errors') return { export_id: 'exp', phase: 'running' };
    if (method === 'export_status') return ++reads === 1 ? { export_id: 'exp', export_dir: exportDir, phase: 'running', fatal_error: null }
      : exportDone('exp', exportDir, { summary_csv_path: `${exportDir}\\summary.csv`, error_count: errors.length });
    if (method === 'export_error_rows') { assert.equal(params.export_id, 'exp'); assert.equal(params.limit, 100); return paged(errors, params.offset, 1); }
    return fallback(method, params);
  } });
});

test('export conflict recommends a new folder, and retry after lost status or error-page reads does not copy again', async () => {
  let exports = 0, statusReads = 0, errorReads = 0;
  await mount(async ({ doc, open, click, field, input }) => {
    await open();
    await click('导出错误音频');
    const view = doc.querySelector('#evalExport');
    await input(field('导出目标文件夹'), dir);
    await click('开始导出错误音频');
    assert.match(view.querySelector('[role="alert"]').textContent, /EXPORT_DIR_CONFLICT.*请选择.*其他目录/);
    await input(field('导出目标文件夹'), exportDir);
    await click('重试导出');
    assert.match(view.querySelector('[role="alert"]').textContent, /连接中断/);
    await click('重试读取导出状态');
    assert.match(view.textContent, /导出完成/);
    assert.match(view.querySelector('[role="alert"]').textContent, /分页回执无效/);
    await click('重试读取错误明细');
    assert.match(view.textContent, /lost\.wav/);
    assert.equal(exports, 2);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'export_errors') return { export_id: String(++exports), phase: 'running' };
    if (method === 'export_status') {
      if (params.export_id === '1') return { export_id: '1', export_dir: dir, phase: 'failed', fatal_error: { code: 'EXPORT_DIR_CONFLICT', message: '目录重叠' } };
      return ++statusReads === 1 ? failure('IO_ERROR', '连接中断') : exportDone('2', exportDir, { error_count: 1 });
    }
    if (method === 'export_error_rows') return ++errorReads === 1 ? paged([], 0) : paged([{ path: 'lost.wav', message: '写入失败' }], 0);
    return fallback(method, params);
  } });
});

test('a lost export start ACK blocks a second copy until the target directory has been acknowledged', async () => {
  let starts = 0;
  await mount(async ({ doc, open, click, field, input, button, calls }) => {
    await open();
    await click('导出错误音频');
    await input(field('导出目标文件夹'), exportDir);
    await click('开始导出错误音频');
    const view = doc.querySelector('#evalExport');
    const warning = view.querySelector('[role="alert"]');
    assert.match(warning.textContent, /无法确认导出是否已启动.*请先检查.*目标目录/);
    assert.ok(warning.textContent.includes(exportDir));
    await click('返回调整阈值');
    await click('导出错误音频');
    assert.equal([...doc.querySelectorAll('#evalExport button')].some(el => el.textContent === '重试导出'), false);
    assert.equal(button('开始导出错误音频').disabled, true);
    await click('开始导出错误音频');
    assert.equal(starts, 1);
    assert.equal(calls.some(([m]) => m === 'export_status'), false);
    await click('已核对目标目录，解锁重新导出');
    assert.equal(button('开始导出错误音频').disabled, false);
    assert.equal(starts, 1, 'acknowledgement alone does not trigger a copy');
    await click('开始导出错误音频');
    assert.equal(starts, 2);
    assert.match(doc.querySelector('#evalExport').textContent, /导出完成/);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'export_errors') return ++starts === 1 ? failure('BRIDGE_UNCERTAIN', '启动回执丢失', true) : { export_id: 'confirmed', phase: 'running' };
    if (method === 'export_status') return exportDone('confirmed');
    return fallback(method, params);
  } });
});

test('an unconfirmed export stays locked for the same job and directory across a workspace remount', async () => {
  let starts = 0;
  await mount(async ({ doc, open, click, field, input, button, calls }) => {
    await open();
    await click('导出错误音频');
    await input(field('导出目标文件夹'), exportDir);
    await click('开始导出错误音频');
    assert.match(doc.querySelector('#evalExport [role="alert"]').textContent, /导出启动未确认/);
    const workspace = doc.querySelector('.ai-eval-workspace');
    await click('工具链管理');
    assert.equal(workspace.isConnected, false);
    await open();
    await click('导出错误音频');
    const view = doc.querySelector('#evalExport');
    assert.equal(field('导出目标文件夹').value, exportDir);
    assert.match(view.querySelector('[role="alert"]').textContent, /启动回执丢失/);
    assert.ok(view.querySelector('[role="alert"]').textContent.includes(exportDir));
    assert.equal(button('开始导出错误音频', view).disabled, true);
    assert.equal([...view.querySelectorAll('button')].some(el => el.textContent === '重试导出'), false);
    await click('开始导出错误音频', view);
    assert.equal(starts, 1);
    assert.equal(calls.some(([m]) => m === 'export_status'), false);
    await click('已核对目标目录，解锁重新导出', view);
    assert.equal(starts, 1);
    assert.equal(button('开始导出错误音频', view).disabled, false);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'export_errors') { starts++; return failure('BRIDGE_UNCERTAIN', '启动回执丢失', true); }
    return fallback(method, params);
  } });
});

test('a pending export keeps its worker and receipt across workspace remounts without reissuing start', async () => {
  const ack = deferred();
  const settled = deferred();
  let statusReads = 0;
  await mount(async ({ doc, open, click, field, input, button, calls, waitFor, render }) => {
    await open();
    await click('导出错误音频');
    await input(field('导出目标文件夹'), exportDir);
    await click('开始导出错误音频');
    await click('工具链管理');
    await open();
    await click('导出错误音频');
    assert.match(doc.querySelector('#evalExport').textContent, /正在导出错误音频/);
    assert.equal(button('开始导出错误音频').disabled, true);
    await render({ canDatasetEval: false });
    assert.equal(button('开始导出错误音频').disabled, true);
    await React.act(async () => ack.resolve({ export_id: 'known', phase: 'running' }));
    await render({ canDatasetEval: true });
    assert.equal(statusReads, 1);
    await click('工具链管理');
    await waitFor(() => statusReads === 2);
    await React.act(async () => settled.resolve(exportDone('known', exportDir, { summary_csv_path: `${exportDir}\\summary.csv` })));
    await open();
    await click('导出错误音频');
    assert.match(doc.querySelector('#evalExport').textContent, /导出完成.*summary\.csv/);
    assert.equal(field('导出目标文件夹').value, exportDir);
    assert.equal(calls.filter(([method]) => method === 'export_errors').length, 1);
    assert.deepEqual(calls.filter(([method]) => method === 'export_status').map(([, params]) => params), [{ export_id: 'known' }, { export_id: 'known' }]);
    await click('工具链管理');
    await render({ canDatasetEval: false });
    await render({ canDatasetEval: true });
    await open();
    await click('导出错误音频');
    assert.match(doc.querySelector('#evalExport').textContent, /导出完成.*summary\.csv/);
    assert.equal(field('导出目标文件夹').value, exportDir);
    await render({ key: 'new-standalone-session' });
    await open();
    await click('导出错误音频');
    assert.doesNotMatch(doc.querySelector('#evalExport').textContent, /导出完成/);
    assert.equal(field('导出目标文件夹').value, '');
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'export_errors') return ack.promise;
    if (method === 'export_status') return ++statusReads === 1
      ? { export_id: 'known', export_dir: exportDir, phase: 'running', fatal_error: null } : settled.promise;
    return fallback(method, params);
  } });
});

test('failed job metadata restore excludes NOTLABEL from exports until the frozen config is recovered', async () => {
  const retry = deferred();
  let reads = 0;
  let exports = 0;
  await mount(async ({ doc, open, click, field, input, button, calls }) => {
    await open();
    assert.ok(doc.querySelector('#evalPopulated'), 'metadata failure must not hide the completed job');
    assert.match(doc.body.textContent, /扫描快照暂不可读/);
    await click('导出错误音频');
    const notlabel = () => field('NOTLABEL 预测为 NG');
    assert.equal(notlabel().disabled, true);
    assert.match(notlabel().labels[0].textContent, /待恢复（暂不包含）/);
    await React.act(async () => notlabel().click());
    await input(field('导出目标文件夹'), exportDir);
    await click('开始导出错误音频');
    const payloads = () => calls.filter(([method]) => method === 'export_errors').map(([, params]) => params.categories);
    assert.deepEqual(payloads(), [['NG_to_OK', 'OK_to_NG']]);
    await click('重试读取配置');
    assert.equal(button('重试读取配置').disabled, true);
    assert.equal(notlabel().disabled, true);
    assert.equal(field('导出目标文件夹').value, exportDir);
    assert.deepEqual(calls.filter(([method]) => method === 'scan_status').map(([, params]) => params), [{ scan_id: 'scan-1' }, { scan_id: 'scan-1' }]);
    await React.act(async () => retry.resolve(snapshot('scan-1', { exclude_notlabel: false })));
    assert.equal(notlabel().disabled, false);
    assert.match(notlabel().labels[0].textContent, /1 样本 \/ 1 文件/);
    assert.doesNotMatch(doc.body.textContent, /扫描快照暂不可读/);
    await React.act(async () => notlabel().click());
    assert.match(doc.querySelector('#evalExport pre').textContent, /NOTLABEL_as_NG/);
    await click('开始导出错误音频');
    assert.deepEqual(payloads(), [['NG_to_OK', 'OK_to_NG'], ['NG_to_OK', 'OK_to_NG', 'NOTLABEL_as_NG']]);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'scan_status') return ++reads === 1 ? failure('IO_ERROR', '扫描快照暂不可读') : retry.promise;
    if (method === 'export_errors') return { export_id: String(++exports), phase: 'running' };
    if (method === 'export_status') return exportDone(params.export_id);
    return fallback(method, params);
  } });
});

test('export labels an excluded NOTLABEL cohort as unrun and omits it from the request', async () => {
  const labeledRows = rows.filter(row => row.true_label !== 'NOTLABEL').map((row, i) => ({ ...row, sample_id: i + 1 }));
  const labeledSummary = { ...summary, total_samples: 6, notlabel_samples: 0, single_channel_samples: 6, excluded_notlabel_samples: 2, excluded_notlabel_files: 2 };
  await mount(async ({ doc, open, click, field, input, calls }) => {
    await open();
    await click('导出错误音频');
    const view = doc.querySelector('#evalExport');
    const notlabel = field('NOTLABEL 预测为 NG');
    assert.equal(notlabel.disabled, true);
    assert.equal(notlabel.checked, false);
    assert.match(notlabel.labels[0].textContent, /已排除（未推理）/);
    assert.doesNotMatch(view.querySelector('pre').textContent, /NOTLABEL_as_NG/);
    await React.act(async () => notlabel.click());
    await input(field('导出目标文件夹'), exportDir);
    await click('开始导出错误音频');
    assert.deepEqual(calls.find(([m]) => m === 'export_errors')[1].categories, ['NG_to_OK', 'OK_to_NG']);
  }, { job: status({ total_samples: 6, completed_samples: 5, succeeded_samples: 4 }), rpc(method, params, fallback) {
    if (method === 'results' || (method === 'scan_rows' && params.kind === 'samples')) return paged(labeledRows, params.offset);
    if (method === 'scan_status') return snapshot(params.scan_id, { exclude_notlabel: true, summary: labeledSummary });
    if (method === 'export_errors') return { export_id: 'labeled', phase: 'running' };
    if (method === 'export_status') return exportDone('labeled');
    return fallback(method, params);
  } });
});

test('export keeps a zero-count NOTLABEL category selectable when it was not excluded', async () => {
  const allPredictOkRows = rows.map(row => row.true_label === 'NOTLABEL' ? { ...row, score: .9 } : row);
  await mount(async ({ doc, open, click, field }) => {
    await open();
    await click('导出错误音频');
    const notlabel = field('NOTLABEL 预测为 NG');
    assert.equal(notlabel.disabled, false);
    assert.match(notlabel.labels[0].textContent, /0 样本 \/ 0 文件/);
    assert.doesNotMatch(notlabel.labels[0].textContent, /已排除/);
    await React.act(async () => notlabel.click());
    assert.equal(notlabel.checked, true);
    assert.doesNotMatch(doc.querySelector('#evalExport pre').textContent, /NOTLABEL_as_NG/);
  }, { job: status(), rpc(method, params, fallback) {
    if (method === 'results') return paged(allPredictOkRows, params.offset);
    return fallback(method, params);
  } });
});

test('readonly inspection keeps loaded results but ignores a stale export picker and disables new STFT and export actions', async () => {
  const stalePick = deferred();
  await mount(async ({ doc, click, field, input, render, button, calls }) => {
    await click('导出错误音频');
    await input(field('导出目标文件夹'), exportDir);
    await click('浏览目录');
    await render({ canDatasetEval: false });
    assert.equal(button('开始导出错误音频').disabled, true);
    assert.equal(button('浏览目录').disabled, true);
    await React.act(async () => stalePick.resolve({ canceled: false, export_dir: 'D:\\Stale' }));
    assert.equal(field('导出目标文件夹').value, exportDir);
    await click('STFT 时频排查');
    assert.match(doc.querySelector('#evalStft').textContent, /motor-3\.wav/);
    assert.equal(button('▶ 试听当前通道').disabled, true);
    assert.equal(calls.some(([m]) => ['stft_start', 'play_sample', 'export_errors'].includes(m)), false);
  }, { tab: true, job: status(), rpc(method, params, fallback) {
    if (method === 'pick_export_dir') return stalePick.promise;
    return fallback(method, params);
  } });
});

test('an export folder picked before disablement cannot overwrite the destination after re-enabling evaluation', async () => {
  const stalePick = deferred();
  await mount(async ({ click, field, input, render, button }) => {
    await click('导出错误音频');
    await input(field('导出目标文件夹'), exportDir);
    await click('浏览目录');
    assert.equal(button('浏览目录').disabled, true);
    await render({ canDatasetEval: false });
    await render({ canDatasetEval: true });
    await React.act(async () => stalePick.resolve({ canceled: false, export_dir: 'D:\\Stale' }));
    assert.equal(field('导出目标文件夹').value, exportDir);
    assert.equal(button('浏览目录').disabled, false);
  }, { tab: true, job: status(), rpc(method, params, fallback) {
    if (method === 'pick_export_dir') return stalePick.promise;
    return fallback(method, params);
  } });
});

test('export session replacement neither consumes a stale start ACK nor replays a potentially committed export', async () => {
  const ack = deferred();
  const replacement = {};
  let starts = 0;
  await mount(async ({ click, field, input, render, calls, button }) => {
    await click('导出错误音频');
    await input(field('导出目标文件夹'), exportDir);
    await click('开始导出错误音频');
    assert.equal(starts, 1);
    await render({ canDatasetEval: false, exportScope: replacement });
    await React.act(async () => ack.resolve({ export_id: 'stale', phase: 'running' }));
    await render({ canDatasetEval: true, exportScope: replacement });
    assert.equal(starts, 1);
    assert.equal(calls.some(([m]) => m === 'export_status'), false);
    assert.equal(button('开始导出错误音频').disabled, false);
  }, { tab: true, job: status(), rpc(method, params, fallback) {
    if (method === 'export_errors') { starts++; return ack.promise; }
    return fallback(method, params);
  } });
});

test('工具链管理 preserves create, package browse, save and confirmed delete with the dataset workspace enabled', async () => {
  const registryCalls = [];
  let created;
  await mount(async ({ doc, click, input, button, open, calls }) => {
    assert.equal(doc.querySelector('[aria-pressed="true"]').textContent, '工具链管理');
    await open();
    await click('工具链管理');
    await click('新建');
    const field = name => doc.querySelector(`[data-testid="ai-toolchain-editor"] [name="${name}"]`);
    const id = field('toolchain_id').value;
    assert.match(id, /^ai-[a-f0-9]{32}$/);
    assert.equal(field('toolchain_id').readOnly, false);
    assert.equal(button('删除').disabled, true);
    await input(field('display_name'), '新工具链');
    await input(field('entrypoint'), 'local-command');
    await click('浏览');
    assert.equal(field('package_dir').value, 'C:\\new-package');
    await click('保存');
    assert.deepEqual(registryCalls.find(([m]) => m === 'ai.save_toolchain')[1], { toolchain_id: null, revision: null, toolchain: {
      toolchain_id: id, display_name: '新工具链', version: '', entrypoint: 'local-command', package_dir: 'C:\\new-package', protocol_version: 1,
      execution_mode: 'resident_process', default_timeout_ms: 30000, params_json: '{}', enabled: true, description: '',
    } });
    assert.equal(field('toolchain_id').readOnly, true);
    assert.equal(button('保存').disabled, true);
    await click('删除');
    await click('取消', doc.querySelector('[role="dialog"]'));
    assert.equal(registryCalls.some(([m]) => m === 'ai.delete_toolchain'), false);
    await click('删除');
    const confirmation = doc.querySelector('[role="dialog"]');
    assert.match(confirmation.textContent, /删除 AI 工具链/);
    await click('确认删除', confirmation);
    assert.deepEqual(registryCalls.find(([m]) => m === 'ai.delete_toolchain')[1], { toolchain_id: id, revision: 'rev-created' });
    assert.match(doc.body.textContent, /已删除 AI 工具链/);
    assert.equal(calls.some(([m]) => m === 'pick_export_dir'), false);
  }, { props: { canManage: true, canWrite: true }, invoke(method, params, fallback) {
    if (method !== 'ai.list_toolchains' || !created) return fallback(method, params);
    const page = fallback(method, params);
    return { ...page, toolchains: [...page.toolchains, created], total: page.total + 1 };
  }, registry: async (method, params) => {
    registryCalls.push([method, params]);
    if (method === 'ai.pick_package_dir') { assert.deepEqual(params, {}); return ok({ canceled: false, package_dir: 'C:\\new-package' }); }
    if (method === 'ai.delete_toolchain') { created = null; return ok({ deleted: true, linked_count: 0 }); }
    if (method === 'ai.save_toolchain') created = params.toolchain;
    const current = created?.toolchain_id === params.toolchain_id || method === 'ai.save_toolchain' ? created : { ...tool, enabled: true };
    return ok({ toolchain_id: current.toolchain_id, toolchain: current, revision: current === created ? 'rev-created' : 'rev-1', linked_count: 0 });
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

for (const acknowledged of [true, false]) {
  test(`App preserves ${acknowledged ? 'a known export ID across AI管理 → 测试 → AI管理' : 'an unconfirmed export lock across navigation and a failed logout'}`, async () => {
    const settled = deferred();
    const logout = deferred();
    const exportId = 'app-export';
    let statusReads = 0;
    let logoutAttempts = 0;
    await mount(async ({ doc, open, click, button, field, input, waitFor, calls }) => {
      async function login() {
        const form = doc.querySelector('.login-card');
        await input(form.querySelector('select'), '管理员');
        const [username, password] = form.querySelectorAll('input');
        await input(username, 'admin');
        await input(password, 'test-password');
        await click(/登\s*录/, form);
        await waitFor(() => doc.querySelector('.legacy-nav'));
      }
      async function openExport() {
        await click('AI管理', doc.querySelector('.legacy-nav'));
        await open();
        await waitFor(() => doc.querySelector('#evalPopulated'));
        await click('导出错误音频');
        return doc.querySelector('#evalExport');
      }
      const starts = () => calls.filter(([method]) => method === 'export_errors');
      await login();
      const original = await openExport();
      await input(field('导出目标文件夹'), exportDir);
      await click('开始导出错误音频', original);
      assert.equal(starts().length, 1);
      if (acknowledged) {
        assert.equal(statusReads, 1);
        assert.match(original.textContent, /正在导出错误音频/);
      } else {
        assert.match(original.querySelector('[role="alert"]').textContent, /导出启动未确认/);
      }

      await click('测试', doc.querySelector('.legacy-nav'));
      assert.equal(original.isConnected, false);
      if (acknowledged) await waitFor(() => statusReads === 2);
      const returned = await openExport();
      assert.equal(field('导出目标文件夹').value, exportDir);
      assert.equal(button('开始导出错误音频', returned).disabled, true);
      await click('开始导出错误音频', returned);
      assert.equal(starts().length, 1);
      if (acknowledged) {
        assert.match(returned.textContent, /正在导出错误音频/);
        await React.act(async () => settled.resolve(exportDone(exportId)));
        assert.match(returned.textContent, /导出完成/);
        assert.deepEqual(calls.filter(([method]) => method === 'export_status').map(([, params]) => params), [{ export_id: exportId }, { export_id: exportId }]);
      } else {
        const warning = returned.querySelector('[role="alert"]');
        assert.match(warning.textContent, /启动回执丢失.*请先检查原目标目录/);
        assert.ok(warning.textContent.includes(exportDir));
        assert.equal([...returned.querySelectorAll('button')].some(el => el.textContent === '重试导出'), false);
        assert.equal(statusReads, 0);

        const confirm = '已核对目标目录，解锁重新导出';
        await click('用户 ▾');
        await click('切换用户');
        assert.equal(logoutAttempts, 1);
        assert.equal(button('AI管理', doc.querySelector('.legacy-nav')).disabled, true);
        assert.equal(returned.isConnected, true);
        assert.equal(button(confirm, returned).disabled, true);
        assert.equal(button('开始导出错误音频', returned).disabled, true);
        await click(confirm, returned);
        await React.act(async () => logout.resolve());
        assert.match(doc.body.textContent, /退出失败：测试集评估仍在清理/);
        assert.equal(button('AI管理', doc.querySelector('.legacy-nav')).disabled, false);
        assert.equal(doc.querySelector('.login-card'), null);
        assert.match(returned.querySelector('[role="alert"]')?.textContent ?? '', /导出启动未确认/);
        assert.equal(field('导出目标文件夹').value, exportDir);
        assert.equal(button(confirm, returned).disabled, false);
        assert.equal(button('开始导出错误音频', returned).disabled, true);
        await click('开始导出错误音频', returned);
        assert.equal(starts().length, 1);
      }

      if (!doc.querySelector('.user-menu-panel')) await click('用户 ▾');
      await click('切换用户');
      await waitFor(() => doc.querySelector('.login-card'));
      await login(); // Even the same credentials and a reused job ID must not inherit UI export state.
      const fresh = await openExport();
      assert.equal(field('导出目标文件夹').value, '');
      assert.doesNotMatch(fresh.textContent, /导出完成|导出启动未确认/);
      await input(field('导出目标文件夹'), exportDir);
      assert.equal(button('开始导出错误音频', fresh).disabled, false);
      assert.equal(starts().length, 1);
    }, { app: true, job: status(), invoke(method, params, fallback) {
      if (method === 'system.status') return { database: { ready: true, schema: 'develop' }, recording: { phase: 'idle' }, capabilities: { ai_dataset_eval: true } };
      if (method === 'auth.login') return { username: 'admin', role: '管理员' };
      if (method === 'auth.logout') {
        if (++logoutAttempts === 1 && !acknowledged) return logout.promise.then(() => {
          throw Object.assign(new Error('测试集评估仍在清理，请稍后重试'), { code: 'DATASET_EVAL_SHUTDOWN_PENDING' });
        });
        return {};
      }
      return fallback(method, params);
    }, rpc(method, params, fallback) {
      if (method === 'export_errors') return acknowledged ? { export_id: exportId, phase: 'running' }
        : failure('BRIDGE_UNCERTAIN', '启动回执丢失', true);
      if (method === 'export_status') return ++statusReads === 1
        ? { export_id: exportId, export_dir: exportDir, phase: 'running', fatal_error: null } : settled.promise;
      return fallback(method, params);
    } });
  });
}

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

test('EvalDashboard exports evaluation report with active trial threshold and model/config names even when default_threshold is null', async () => {
  await mount(async ({ doc, open, click, button, field, input, calls, waitFor }) => {
    await open();
    await waitFor(() => doc.querySelector('#evalPopulated'));
    assert.equal(button('⬇ 导出评估报告').disabled, false);
    assert.equal(button('⬇ 导出明细 CSV').disabled, false);
    await input(field('试算合格阈值数值'), '0.72');
    await click('⬇ 导出评估报告');
    const reportCall = calls.find(([m]) => m === 'export_report');
    assert.ok(reportCall, 'expected export_report RPC call');
    assert.deepEqual(reportCall[1], {
      job_id: 'job-1',
      threshold: 0.72,
      toolchain_name: '电机模型',
      config_name: '双通道配置',
    });
    await waitFor(() => doc.body.textContent.includes('已导出评估报告：D:\\export\\AI测试集评估报告.pdf'));
  }, {
    job: status({ default_threshold: null }),
    rpc(method, params, fallback) {
      if (method === 'export_report') {
        return { canceled: false, target_path: 'D:\\export\\AI测试集评估报告.pdf', format: 'pdf' };
      }
      return fallback(method, params);
    },
  });
});
