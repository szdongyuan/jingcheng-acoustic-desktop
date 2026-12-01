const assert = require('node:assert/strict');
const { realpathSync } = require('node:fs');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { deflateSync } = require('node:zlib');
const { JSDOM } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));
const fixture = require('./fixtures/develop-historical-dashboard.json');

let server, resize, HistoricalAnalysisDashboard, AnalysisDashboard, useRecordingAnalysis, HistoricalAnalysisCache, HistoricalStftCache;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  resize = await server.ssrLoadModule('/src/chartResize.ts');
  ({ HistoricalAnalysisDashboard, AnalysisDashboard, useRecordingAnalysis } = await server.ssrLoadModule('/src/AnalysisDashboard.tsx'));
  ({ HistoricalAnalysisCache } = await server.ssrLoadModule('/src/historicalAnalysisCache.ts'));
  ({ HistoricalStftCache } = await server.ssrLoadModule('/src/historicalStftCache.ts'));
});
after(async () => server?.close());

const bounds = { left: 320, top: 72, right: 1120, bottom: 632 };
const rect = (left, top, width, height) => ({ left, top, width, height, right: left + width, bottom: top + height });
test('all eight edges keep the opposite sides fixed and strictly respect viewport bounds and minimums', () => {
  for (const edge of ['n', 's', 'e', 'w', 'nw', 'ne', 'sw', 'se']) {
    const move = sign => resize.resizeFloatingRect(rect(440, 192, 320, 300), edge,
      sign * (edge.includes('w') ? -1000 : 1000), sign * (edge.includes('n') ? -1000 : 1000), bounds);
    for (const [sign, expected] of [[1, [320, 72, 1120, 632]], [-1, [520, 302, 680, 382]]]) {
      const { left, top, width, height } = move(sign);
      assert.deepEqual([left, top, left + width, top + height], [edge.includes('w') ? expected[0] : 440,
        edge.includes('n') ? expected[1] : 192, edge.includes('e') ? expected[2] : 760, edge.includes('s') ? expected[3] : 492], edge);
    }
  }
});

test('clamps a scrolled starting rect and stays finite in tiny and collapsed containers', () => {
  const extent = ({ left, top, width, height }) => [left, top, width, height];
  assert.deepEqual(extent(resize.clampFloatingRect(rect(275, -130, 340, 260), bounds)), [320, 72, 340, 260]);
  for (const [width, height] of [[70, 100], [0, 0]]) {
    const tiny = rect(320, 72, width, height);
    assert.deepEqual(extent(resize.resizeFloatingRect(rect(275, -130, 1, 2), 'nw', 3, 4, tiny)), [320, 72, width, height]);
  }
});

async function mount(run) {
  const { window } = new JSDOM('<main></main>', { url: 'http://localhost/', pretendToBeVisual: true });
  const { document } = window;
  window.innerWidth = 1280;
  let region = rect(320, 72, 800, 560);
  window.HTMLElement.prototype.getBoundingClientRect = function () {
    if (this.matches('.historical-dashboard-stage, .legacy-dashboard-grid')) return region;
    if (this.matches('.legacy-card')) return rect(430, 160, 360, 270);
    return rect(20, 10, 440, 230);
  };
  const captured = [];
  window.HTMLElement.prototype.setPointerCapture = function (id) { captured.push([this.dataset.edge, id]); };
  window.HTMLElement.prototype.hasPointerCapture = () => false;
  const raster = [];
  window.HTMLCanvasElement.prototype.getContext = function () {
    return new Proxy({ measureText: text => ({ width: text.length * 6 }), createLinearGradient: () => ({ addColorStop() {} }),
      createImageData: (w, h) => ({ data: new Uint8ClampedArray(w * h * 4) }),
      drawImage: image => raster.push([this, image.width, image.height]),
    }, { get: (target, key) => key in target ? target[key] : () => {} });
  };
  const globals = { window, document, navigator: window.navigator, Node: window.Node, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, writable: true, configurable: true });
  const root = require(realpathSync.native(require.resolve('react-dom/client'))).createRoot(document.querySelector('main'));
  try {
    await run({ window, document, captured, raster, shrinkTo: (width, height) => { region = rect(320, 72, width, height); },
      render: node => act(async () => root.render(node)) });
  } finally {
    await act(async () => root.unmount());
    window.close();
    for (const key of Object.keys(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
}

const selection = { runId: fixture.run_id, configId: fixture.config_id, causalRevision: fixture.causal_revision,
  manualRevision: fixture.manual_judgment_revision, successfulAttemptId: fixture.latest_successful_attempt_id };
const panel = id => `[data-dashboard-panel="${id}"]`;
const deferred = () => { let resolve; const promise = new Promise(res => { resolve = res; }); return { promise, resolve }; };
function historyCache(saved) {
  return new HistoricalAnalysisCache(async expected => ({ ...saved, run_id: expected.runId }));
}
async function until(check) {
  for (let i = 0; i < 120; i++) {
    if (check()) return;
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)); });
  }
  assert.ok(check(), 'expected UI state was not reached');
}
const savedDashboard = (cache, stftCache, selected = selection) => h(HistoricalAnalysisDashboard, { selection: selected, available: true, cache, stftCache });
const click = node => act(async () => { node.click(); });
const pointer = (window, target, type, clientX, clientY) => act(async () => target.dispatchEvent(new window.PointerEvent(type,
  { bubbles: true, cancelable: true, pointerId: 3, clientX, clientY })));

async function dragCard(window, card, edge) {
  const handle = card.querySelector(`[data-edge="${edge}"]`);
  await pointer(window, handle, 'pointerdown', 431, 161);
  await pointer(window, handle, 'pointermove', 20, -60);
  await pointer(window, handle, 'pointerup', 20, -60);
}

test('floating keeps the same canvas and sibling in the grid; restores on button, Escape and selection change', async () => mount(async ({ window, document, render, captured, shrinkTo }) => {
  const cache = historyCache(fixture);
  await render(savedDashboard(cache));
  const card = document.querySelector(panel('spl'));
  const canvas = card.querySelector('canvas');
  const sibling = document.querySelector(panel('loudness'));
  assert.deepEqual([...card.querySelectorAll('.chart-resize-handle')].map(handle => handle.dataset.edge).sort(), ['e', 'n', 'ne', 'nw', 's', 'se', 'sw', 'w']);
  const drag = async () => {
    await dragCard(window, card, 'nw');
    assert.equal(card.dataset.floating, 'true');
    const placeholder = document.querySelector('.chart-card-placeholder');
    assert.deepEqual([placeholder.style.gridRow, placeholder.style.gridColumn], ['2 / span 1', '1 / span 1']);
    assert.strictEqual(card.querySelector('canvas'), canvas);
    assert.strictEqual(document.querySelector(panel('loudness')), sibling);
  };
  const restored = () => {
    assert.equal(card.dataset.floating, undefined);
    assert.equal(document.querySelector('.chart-card-placeholder'), null);
    assert.strictEqual(card.querySelector('canvas'), canvas);
  };
  await drag();
  assert.deepEqual(captured, [['nw', 3]]);
  assert.deepEqual([card.style.left, card.style.top, card.style.width, card.style.height], ['320px', '72px', '470px', '358px']);
  shrinkTo(300, 200);
  await act(async () => window.dispatchEvent(new window.Event('resize')));
  assert.deepEqual([card.style.width, card.style.height], ['300px', '200px']);
  shrinkTo(800, 560);
  await click([...card.querySelectorAll('button')].find(button => button.textContent === '还原'));
  restored();
  await drag();
  await act(async () => window.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape' })));
  restored();
  await drag();
  await render(savedDashboard(cache, undefined, { ...selection, runId: 'another-run' }));
  restored();
}));

test('dragging an earlier card restores the later owner, but does not affect a separate dashboard', async () => mount(async ({ window, document, render }) => {
  const cache = historyCache(fixture);
  await render(h('div', null, savedDashboard(cache), savedDashboard(cache)));
  const [first, second] = document.querySelectorAll('.historical-dashboard-stage');
  const earlier = first.querySelector(panel('spl'));
  const later = first.querySelector(panel('loudness'));
  const other = second.querySelector(panel('loudness'));
  const oldCanvas = later.querySelector('canvas');
  await dragCard(window, later, 'n');
  await dragCard(window, other, 'n');
  assert.equal(later.dataset.floating, 'true');
  await dragCard(window, earlier, 'e');
  assert.deepEqual([...first.querySelectorAll('[data-floating="true"]')].map(card => card.dataset.dashboardPanel), ['spl']);
  assert.equal(first.querySelectorAll('.chart-card-placeholder').length, 1);
  assert.equal(other.dataset.floating, 'true');
  assert.strictEqual(later.querySelector('canvas'), oldCanvas);
}));

const currentTrace = { unit: 'A', times_sec: [1.5, 2], values_a: [1, 2] };
const tile = { encoding: 'u8_zlib_b64', col_offset: 0, cols: 3, total_cols: 3, next_col_offset: null, rows: 2,
  time_start_sec: 1.5, time_step_sec: 0.25, freq_start_hz: 0, freq_step_hz: 20, data_min_db: -40, data_max_db: 10, color_scale_db: null,
  levels_u8_zlib_b64: deflateSync(Buffer.from([1, 2, 50, 100, 200, 255])).toString('base64'), win_length: 1024, hop: 64 };
const stftReply = (params, status) => ({ status, run_id: params.run_id, source_channel: params.source_channel,
  attempt_id: params.expected.latest_successful_attempt_id, ...(status === 'ready' && { stft: { ...tile, unit: 'dB' } }) });

function twoLaneDashboard() {
  const saved = structuredClone(fixture);
  saved.frozen_config.result_dashboard_layout.panels.push({ id: 'vib-stft', type: 'vibration_stft', channel: 'vibration', row: 2, column: 1, row_span: 1, column_span: 1 });
  Object.assign(saved.review.chart_payload[4], { current_trace: currentTrace, stft_score: { summary_score: 91.4 } });
  Object.assign(saved.review.chart_payload[7], { current_trace: currentTrace });
  delete saved.review.chart_payload[7].stft;
  saved.review.chart_payload[4].stft = { unit: 'dB', times_sec: Array.from({ length: 160 }, (_, i) => i / 40),
    frequencies_hz: Array.from({ length: 96 }, (_, i) => i * 20), magnitude_db: Array.from({ length: 96 }, () => Array(160).fill(-25)) };
  return saved;
}

test('historical loading is separate from the score, both lanes paint HD, retry is isolated, and warm deletion falls back', async () => mount(async ({ document, render, raster }) => {
  const cache = historyCache(twoLaneDashboard());
  const first = deferred(), retry = deferred(), check = deferred();
  const calls = [];
  let vReads = 0;
  const stftCache = new HistoricalStftCache(async (method, params) => {
    assert.equal(method, 'runs.historical_stft');
    calls.push(params);
    if (params.cancel) return { status: 'cancelled' };
    if (params.check_only) { await check.promise; return stftReply(params, 'audio_missing'); }
    if (params.source_channel === 4) await first.promise;
    else if (++vReads === 1) throw new Error('WAV 暂时被占用');
    else await retry.promise;
    return stftReply(params, 'ready');
  });
  const acoustic = () => document.querySelector(panel('stft'));
  const vibration = () => document.querySelector(panel('vib-stft'));
  const loading = card => {
    assert.equal(card.querySelector('.panel-heading .chart-metric-pill.hd')?.textContent, '异步计算中…');
    assert.match(card.querySelector('.stft-loading-box').textContent, /正在异步计算 1:1 高清时频图…/);
    assert.equal(card.querySelector('canvas'), null);
    assert.doesNotMatch(card.textContent, /电流趋势/);
  };
  await render(savedDashboard(cache, stftCache));
  loading(acoustic());
  loading(vibration());
  assert.match(acoustic().querySelector('.panel-heading').textContent, /评分 91\.4/);
  const sibling = document.querySelector(`${panel('spl')} canvas`);
  assert.ok(sibling);
  assert.deepEqual(calls.map(p => p.source_channel), [4]);
  await act(async () => first.resolve());
  await until(() => vibration().querySelector('[role="alert"]') && acoustic().querySelector('canvas'));
  assert.match(vibration().querySelector('[role="alert"]').textContent, /WAV 暂时被占用/);
  const ready = acoustic().querySelector('canvas');
  assert.match(ready.getAttribute('aria-label'), /右轴电流/);
  await click([...vibration().querySelectorAll('button')].find(button => button.textContent === '重试'));
  loading(vibration());
  assert.strictEqual(acoustic().querySelector('canvas'), ready);
  await act(async () => retry.resolve());
  await until(() => raster.some(([canvas, w, rows]) => canvas === vibration().querySelector('canvas') && w === 3 && rows === 2));
  assert.ok(raster.some(([canvas, w, rows]) => canvas === ready && w === 3 && rows === 2));
  assert.strictEqual(document.querySelector(`${panel('spl')} canvas`), sibling);
  await render(null);
  assert.deepEqual(calls.at(-1), { cancel: true });
  await render(savedDashboard(cache, stftCache));
  assert.ok(acoustic().querySelector('canvas'), 'warm cached HD is available while revalidating');
  assert.equal(calls.at(-1).check_only, true);
  await act(async () => check.resolve());
  await until(() => acoustic().textContent.includes('160 × 96') && !vibration().querySelector('canvas'));
  assert.match(acoustic().textContent, /原音频文件已被删除或移动，已自动回退显示旧存档时频图（160 × 96）/);
  assert.ok(acoustic().querySelector('canvas'));
  assert.equal(vibration().querySelector('.legacy-chart-empty').textContent, '历史记录未保存此图的数据');
  assert.doesNotMatch(vibration().textContent, /电流趋势|160 × 96/);
}));

test('an exact uncached history reply fetches HD without borrowing a retained revision’s charts', async () => mount(async ({ document, render, raster }) => {
  const saved = { ...fixture, charts_state: 'not_saved', review: { ...fixture.review, chart_payload: null } };
  const next = { ...selection, causalRevision: '99', manualRevision: '100', successfulAttemptId: 'new-attempt' };
  const historyReply = deferred(), nextTile = deferred();
  const cache = new HistoricalAnalysisCache(expected => expected.causalRevision === next.causalRevision ? historyReply.promise : Promise.resolve(saved));
  const calls = [];
  const stftCache = new HistoricalStftCache(async (_method, params) => {
    if (params.cancel) return { status: 'cancelled' };
    calls.push(params.expected);
    if (params.expected.causal_revision === next.causalRevision) await nextTile.promise;
    return stftReply(params, 'ready');
  });
  const card = () => document.querySelector(panel('stft'));
  const painted = () => raster.some(([canvas, cols, rows]) => canvas === card().querySelector('canvas') && cols === 3 && rows === 2);
  await render(savedDashboard(cache, stftCache));
  assert.equal(cache.peek(selection), null);
  assert.deepEqual(calls, [{ causal_revision: selection.causalRevision, manual_judgment_revision: selection.manualRevision,
    latest_successful_attempt_id: selection.successfulAttemptId }]);
  await until(painted);
  await render(savedDashboard(cache, stftCache, next));
  assert.equal(calls.length, 1, 'retained charts must not start HD for another revision of the same run');
  await act(async () => historyReply.resolve({ ...saved, causal_revision: next.causalRevision,
    manual_judgment_revision: next.manualRevision, latest_successful_attempt_id: next.successfulAttemptId }));
  assert.deepEqual(calls.at(-1), { causal_revision: next.causalRevision, manual_judgment_revision: next.manualRevision,
    latest_successful_attempt_id: next.successfulAttemptId });
  assert.ok(card().querySelector('.stft-loading-box'));
  await act(async () => nextTile.resolve());
  await until(painted);
}));

test('an out-of-range archived lane reports a chart error without interrupting the valid lane', async () => mount(async ({ document, render }) => {
  const saved = twoLaneDashboard();
  saved.frozen_config.selected_channels = [4, 65536];
  saved.frozen_config.vibration_view_channel_index = 65536;
  const calls = [];
  const stftCache = new HistoricalStftCache(async (_method, params) => {
    if (params.cancel) return { status: 'cancelled' };
    calls.push(params.source_channel);
    return stftReply(params, 'ready');
  });
  await render(savedDashboard(historyCache(saved), stftCache));
  const invalid = document.querySelector(panel('vib-stft'));
  assert.match(invalid.querySelector('[role="alert"]').textContent, /历史 STFT 选择无效/);
  await until(() => document.querySelector(`${panel('stft')} canvas`));
  assert.deepEqual(calls, [4]);
}));

const legacy = { job_id: 'job', audio_data_id: 'audio', config_id: '7', phase: 'complete', current: { phase: 'finished', unit: 'A',
  detail: null, time_quality: 'estimated', points: [{ time_sec: 1.5, value: 1 }, { time_sec: 2, value: 2 }] }, result: { audio_data_id: 'audio', sample_rate: 1000, start_frame: 0, end_frame: 3000,
  judgment: { status: 'ok', checks: [] }, channels: [{ source_channel: 4, role: 'sound', calibrated: true,
    spl_trace: { times_sec: [0, 1, 2], levels_db: [25, 30, 35] }, stft_score: { times_sec: [0.5, 1, 1.5], scores: [80, 81, 82], summary_score: 81, summary_mode: 'mean' } }] } };
const legacyReady = { ...legacy, stft_state: 'ready', stft: { 4: { unit: 'dB', color_scale_db: null, tile } } };
const legacyStftCard = document => [...document.querySelectorAll('.legacy-card')].find(card => card.querySelector('h2').textContent.startsWith('时频图'));
const legacyHeatmap = card => card.querySelector('canvas[aria-label^="时频图"]');
function Legacy({ dashboard } = {}) {
  const analysis = useRecordingAnalysis({ enabled: true, jobId: legacy.job_id, audioId: legacy.audio_data_id, configId: legacy.config_id });
  return h(AnalysisDashboard, { analysis, dashboard, judgment: { label: 'OK', source: 'auto' }, judgmentPending: false });
}

test('floating an expanded legacy score card keeps the measured, unclamped slot across consecutive drags', async () => mount(async ({ window, document, render }) => {
  window.backend = { invoke: async () => legacyReady };
  await render(h(Legacy));
  const card = legacyStftCard(document);
  await until(() => legacyHeatmap(card));
  const details = card.querySelector('.stft-score details');
  await click(details.querySelector('summary'));
  assert.equal(details.open, true);
  const initial = rect(430, 100, 265, 620);
  card.getBoundingClientRect = () => card.dataset.floating ? rect(430, 100, 330, 230) : initial;
  const slot = () => document.querySelector('.chart-card-placeholder');
  const sibling = document.querySelector('canvas[aria-label^="声压级"]');
  for (const edge of ['n', 'e']) {
    await dragCard(window, card, edge);
    assert.deepEqual([slot().style.minWidth, slot().style.minHeight], ['', '620px']);
    assert.strictEqual(document.querySelector('canvas[aria-label^="声压级"]'), sibling);
  }
  await click([...card.querySelectorAll('button')].find(button => button.textContent === '还原'));
  assert.equal(slot(), null);
  assert.equal(details.open, true);
}));

test('legacy complete polls without AI and paints quantized STFT while keeping judgment and sibling charts', async () => mount(async ({ window, document, render, raster }) => {
  const second = deferred();
  let calls = 0;
  window.backend = { invoke: async (method, params) => {
    assert.equal(method, 'test.analysis_status');
    assert.deepEqual(params, { job_id: 'job' });
    if (++calls === 1) return { ...legacy, stft_state: 'loading' };
    await second.promise;
    return legacyReady;
  } };
  await render(h(Legacy));
  const stftCard = legacyStftCard(document);
  assert.equal(stftCard.querySelector('.panel-heading .chart-metric-pill.hd')?.textContent, '异步计算中…');
  assert.match(stftCard.querySelector('.stft-loading-box').textContent, /正在异步计算 1:1 高清时频图…/);
  assert.equal(legacyHeatmap(stftCard), null);
  assert.equal(document.querySelector('.analysis-summary .label-badge').textContent, '自动合格（OK）');
  const sibling = document.querySelector('canvas[aria-label^="声压级"]');
  assert.ok(sibling);
  await until(() => calls === 2);
  await act(async () => second.resolve());
  await until(() => raster.some(([canvas, w, rows]) => canvas === legacyHeatmap(stftCard) && w === 3 && rows === 2));
  assert.equal(stftCard.querySelector('.stft-loading-box, .chart-metric-pill.hd'), null);
  assert.match(legacyHeatmap(stftCard).getAttribute('aria-label'), /右轴电流/);
  assert.strictEqual(document.querySelector('canvas[aria-label^="声压级"]'), sibling);
}));

test('retrying a failed legacy STFT poll leaves completed judgment and sibling charts mounted', async () => mount(async ({ window, document, render, raster }) => {
  const retryReply = deferred();
  let calls = 0;
  window.backend = { invoke: async (method, params) => {
    assert.equal(method, 'test.analysis_status');
    assert.deepEqual(params, { job_id: legacy.job_id });
    if (++calls === 1) return { ...legacy, stft_state: 'loading' };
    if (calls === 2) throw new Error('时频图状态读取暂时失效');
    await retryReply.promise;
    return legacyReady;
  } };
  await render(h(Legacy));
  const card = legacyStftCard(document);
  const sibling = document.querySelector('canvas[aria-label^="声压级"]');
  const judgment = document.querySelector('.analysis-summary .label-badge');
  assert.ok(sibling && judgment);
  const kept = () => {
    assert.strictEqual(document.querySelector('canvas[aria-label^="声压级"]'), sibling);
    assert.strictEqual(document.querySelector('.analysis-summary .label-badge'), judgment);
    assert.equal(judgment.textContent, '自动合格（OK）');
  };
  await until(() => card.querySelector('[role="alert"]'));
  assert.match(card.querySelector('[role="alert"]').textContent, /时频图状态读取暂时失效/);
  kept();
  const retry = [...card.querySelectorAll('button')].find(button => button.textContent === '重试');
  assert.ok(retry, 'the error banner offers a chart-local retry');
  await click(retry);
  assert.equal(calls, 3);
  assert.ok(card.querySelector('.stft-loading-box'));
  kept();
  await act(async () => retryReply.resolve());
  await until(() => raster.some(([canvas, cols, rows]) => canvas === legacyHeatmap(card) && cols === 3 && rows === 2));
  assert.equal(card.querySelector('.stft-loading-box, [role="alert"]'), null);
  kept();
}));

test('retrying a truncated legacy HD tile leaves healthy STFT, sibling plots and judgment mounted', async () => mount(async ({ window, document, render, raster }) => {
  const presentation = {
    layout: { version: 1, rows: 2, columns: 2, panels: [
      { id: 'summary', type: 'result_summary', channel: 'none' },
      { id: 'sound-hd', type: 'stft', channel: 'primary_acoustic' },
      { id: 'vibration-hd', type: 'vibration_stft', channel: 'vibration' },
      { id: 'spl', type: 'spl', channel: 'primary_acoustic' },
    ].map((entry, i) => ({ ...entry, row: Math.floor(i / 2), column: i % 2, row_span: 1, column_span: 1 })) },
    channels: [{ source_channel: 4, kind: 'acoustic' }, { source_channel: 7, kind: 'vibration' }],
  };
  const healthy = legacyReady.stft[4];
  const complete = { ...legacyReady, result: { ...legacyReady.result, channels: [
    ...legacyReady.result.channels, { source_channel: 7, role: 'vibration' },
  ] } };
  const truncated = Buffer.from(tile.levels_u8_zlib_b64, 'base64').subarray(0, -3).toString('base64');
  const malformed = { ...healthy, tile: { ...tile, levels_u8_zlib_b64: truncated } };
  const failedRetry = deferred(), repaired = deferred();
  let calls = 0;
  window.backend = { invoke: async (method, params) => {
    assert.equal(method, 'test.analysis_status');
    assert.deepEqual(params, { job_id: legacy.job_id });
    if (++calls === 1) return { ...complete, stft: { 4: malformed, 7: healthy } };
    if (calls === 2) {
      await failedRetry.promise;
      throw new Error('暂时无法读取时频图');
    }
    await repaired.promise;
    return { ...complete, stft: { 4: healthy, 7: malformed } };
  } };
  await render(h(Legacy, { dashboard: presentation }));
  const failed = document.querySelector(panel('sound-hd'));
  const healthyCard = document.querySelector(panel('vibration-hd'));
  const alert = () => failed.querySelector('[role="alert"]');
  await until(() => alert() && healthyCard.querySelector('canvas'));
  const healthyCanvas = healthyCard.querySelector('canvas');
  const otherCanvas = document.querySelector(`${panel('spl')} canvas`);
  const judgment = document.querySelector(`${panel('summary')} .label-badge`);
  assert.ok(otherCanvas && judgment);
  const unchanged = () => {
    assert.equal(healthyCard.querySelector('canvas') === healthyCanvas, true);
    assert.equal(document.querySelector(`${panel('spl')} canvas`) === otherCanvas, true);
    assert.equal(document.querySelector(`${panel('summary')} .label-badge`) === judgment, true);
    assert.equal(judgment.textContent, '自动合格（OK）');
  };
  const retry = async () => {
    const button = alert()?.querySelector('button');
    assert.equal(button?.textContent, '重试');
    await click(button);
    assert.ok(failed.querySelector('.stft-loading-box'));
    unchanged();
  };
  await retry();
  assert.equal(calls, 2);
  await act(async () => failedRetry.resolve());
  assert.match(alert()?.textContent, /暂时无法读取时频图/);
  unchanged();
  await retry();
  assert.equal(calls, 3);
  await act(async () => repaired.resolve());
  await until(() => raster.some(([canvas, cols, rows]) => canvas === legacyHeatmap(failed) && cols === 3 && rows === 2));
  assert.equal(alert(), null);
  unchanged();
}));
