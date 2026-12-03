const assert = require('node:assert/strict');
const { realpathSync } = require('node:fs');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { JSDOM } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));
const savedFixture = require('./fixtures/develop-historical-dashboard.json');

let server, AnalysisDashboard, HistoricalAnalysisDashboard, AnalysisLines, AnalysisBars, DevelopRunHistory, LiveRunStatusPanel;
let parseAnalysisResult, parseDevelopHistoricalDashboard, HistoricalAnalysisCache;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ AnalysisDashboard, HistoricalAnalysisDashboard } = await server.ssrLoadModule('/src/AnalysisDashboard.tsx'));
  ({ AnalysisLines, AnalysisBars } = await server.ssrLoadModule('/src/AnalysisCharts.tsx'));
  ({ DevelopRunHistory, LiveRunStatusPanel } = await server.ssrLoadModule('/src/DevelopRunHistory.tsx'));
  ({ parseAnalysisResult } = await server.ssrLoadModule('/src/analysisResult.ts'));
  ({ parseDevelopHistoricalDashboard } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts'));
  ({ HistoricalAnalysisCache } = await server.ssrLoadModule('/src/historicalAnalysisCache.ts'));
});
after(async () => server?.close());

const times = [0, 1, 2.25, 3, 4.25, 5, 6, 8];
const spl = [41, 42, 60.25, 61, 63.5, 63, 43, 77];
const loud = [1, 2, 12.25, 13, 16.5, 16, 3, 25];
const reason = '仅检测到 1 段连续音频，需要至少 4 段';
const splBreach = '最高声压 63.50 dB SPL 高于上限 62.00 dB SPL';
const loudnessBreach = '响度 16.50 sone 高于上限 16.00 sone';
const selection = { runId: savedFixture.run_id, configId: savedFixture.config_id, causalRevision: savedFixture.causal_revision,
  manualRevision: savedFixture.manual_judgment_revision, successfulAttemptId: savedFixture.latest_successful_attempt_id };
const acousticPanels = ['spl', 'loudness'].map((type, column) => ({
  id: type, type, channel: 'primary_acoustic', row: 0, column, row_span: 1, column_span: 1,
}));
const layout = { version: 1, rows: 1, columns: 3, panels: [...acousticPanels,
  { id: 'summary', type: 'result_summary', channel: 'none', row: 0, column: 2, row_span: 1, column_span: 1 }] };
const savedLayout = { version: 2, rows: 1, columns: 2, panels: acousticPanels };
const metricNames = ['spl_segment3', 'spl_segment4', 'spl_average_segment3', 'spl_average_segment4',
  'loudness_segment3', 'loudness_segment4', 'loudness_average_segment3', 'loudness_average_segment4'];

function fixture(mode, ng = false) {
  const failed = mode === 'failed';
  const disabled = mode === 'disabled';
  const separate = mode === 'separate_segments';
  const segment = (index, start_sec) => {
    const pass = separate ? index === 3 || !ng : null;
    const peak = index === 3 ? 61 : 63.5;
    const loudness = index === 3 ? 13 : 16.5;
    return { start_sec, end_sec: start_sec + 1.2, offset_from_onset_sec: 0.5,
      spl_min_db: peak - 1, spl_max_db: peak, spl_leq_db: peak - 0.25,
      loudness_min: loudness - 1, loudness_max: loudness, loudness_average: loudness - 0.25,
      loudness_min_sone: loudness - 1, loudness_max_sone: loudness, loudness_average_sone: loudness - 0.25, loudness_unit: 'sone',
      spl_pass: pass, spl_average_pass: pass, loudness_pass: pass, loudness_average_pass: pass,
      ...(separate && { spl_lower_limit: 35 + index, spl_upper_limit: index === 4 && ng ? 62 : 84 + index,
        loudness_lower_limit: 0, loudness_upper_limit: index === 4 && ng ? 16 : 29 + index }) };
  };
  const steady = mode === 'legacy' ? undefined : mode === 'legacy-null' ? null : {
    enabled: !disabled, status: failed ? 'failed' : disabled ? 'disabled' : 'ok',
    aggregation_mode: failed || disabled ? 'max_of_segments' : mode,
    duration_sec: 1.2, start_offset_min_sec: 0.4, start_offset_max_sec: 0.6,
    failure_reason: failed ? reason : null, detected_segment_count: failed ? 1 : disabled ? null : 4,
    segment3: failed || disabled ? null : segment(3, 2), segment4: failed || disabled ? null : segment(4, 4),
  };
  const payload = steady === undefined ? {} : { steady_segment: steady };
  const verdict = failed || ng ? 'FAIL' : 'PASS';
  const checks = (failed ? ['steady_segment'] : separate ? metricNames : []).map(metric => ({
    source_channel: 4, metric, status: failed || (ng && metric.endsWith('4')) ? 'ng' : 'ok', ...(failed && { detail: reason }),
  }));
  const raw = { sample_rate: 1000, start_frame: 0, end_frame: 8000,
    judgment: { status: verdict === 'FAIL' ? 'ng' : 'ok', checks },
    channels: [{ source_channel: 4, role: 'sound', calibrated: true, spl_leq_db: failed ? null : 63.25,
      spl_max_db: failed ? null : 63.5, spl_trace: { times_sec: times, levels_db: spl },
      loudness: { times_sec: times, values: loud, unit: 'sone', max: failed ? null : 16.5, average: failed ? null : 16.25,
        max_sone: failed ? null : 16.5, average_sone: failed ? null : 16.25 }, ...payload }] };
  const chart = metric => !steady ? payload : { steady_segment: {
    status: steady.status, failure_reason: steady.failure_reason, aggregation_mode: steady.aggregation_mode,
    segments: [steady.segment3, steady.segment4].flatMap((s, i) => s ? [{ segment_index: i + 3, start_sec: s.start_sec, end_sec: s.end_sec,
      status: s[`${metric}_pass`] === false ? 'ng' : 'ok',
      ...(separate && { lower_limit: s[`${metric}_lower_limit`], upper_limit: s[`${metric}_upper_limit`] }) }] : []),
  } };
  // Legacy card summaries omit `constrained`; compact summaries never forward `detail`.
  const summary = { ...payload, rows: [['spl', '63.50 dB SPL'], ['spl_average', '63.25 dB SPL'], ['loudness', '16.50 sone'],
    ['loudness_average', '16.25 sone'], ['stft_score', '0.91'], ['ai', '0.08']].map(([item_key, display]) => ({
      item_key, actual_display: failed && /^(spl|loudness)/.test(item_key) ? '--' : display, status: 'OK',
    })) };
  const savedRows = summary.rows.map(row => ({ ...row, constrained: row.item_key === 'ai' || (!separate && row.item_key !== 'stft_score'),
    ...(failed && /^(spl|loudness)/.test(row.item_key) && { actual_display: '--', status: 'NG' }),
  }));
  if (failed) savedRows.push({ item_key: 'steady_segment', actual_display: '--', constrained: true, status: 'NG', detail: reason });
  if (separate) savedRows.push(
    { item_key: 'spl_segment3', actual_display: '61.00 dB SPL', constrained: true, status: 'OK' },
    { item_key: 'spl_segment4', actual_display: '63.50 dB SPL', constrained: true, status: ng ? 'NG' : 'OK', detail: ng ? splBreach : null },
    { item_key: 'loudness_segment4', actual_display: '16.50 sone', constrained: true, status: ng ? 'NG' : 'OK', detail: ng ? loudnessBreach : null },
  );
  const saved = { ...savedFixture, judgment: verdict, original_analysis_judgment: verdict,
    frozen_config: { ...savedFixture.frozen_config, result_dashboard_layout: savedLayout },
    review: { ...savedFixture.review, summary_payload: { ...summary, rows: savedRows }, chart_payload: { 4: {
      spl: { times_sec: times, values_db: spl, ...chart('spl') }, loudness: { times_sec: times, values: loud, unit: 'sone', ...chart('loudness') },
    } } } };
  const history = { available: true, entries: [{ run_id: 'steady', config_id: '7', accepted_at: '2026-11-30', state: 'SUCCEEDED',
    sn: 'SN-1', model: 'M7', torque: 2, judgment: verdict, judgment_source: 'AUTOMATIC', manual_judgment_buttons_visible: true,
    fault_types: [], summary_payload: summary }] };
  return { raw, saved, history };
}

function canvasSpy() {
  let commands = [];
  let dash = [];
  let segment = [];
  const stack = [];
  const ctx = { get commands() { return commands; }, measureText: value => ({ width: value.length * 6 }),
    clearRect() { commands = []; }, save() { stack.push(dash); }, restore() { dash = stack.pop(); },
    setLineDash(value) { dash = value; }, beginPath() { segment = []; },
    moveTo(...point) { segment.push(point); }, lineTo(...point) { segment.push(point); },
    stroke() { commands.push({ kind: 'stroke', dash, color: this.strokeStyle, points: segment }); },
    fillRect(...rect) { commands.push({ kind: 'rect', color: this.fillStyle, rect }); },
    fillText(text) { commands.push({ kind: 'text', text }); },
  };
  return new Proxy(ctx, { get: (target, key) => key in target ? target[key] : () => {} });
}

async function mount(run) {
  const { window } = new JSDOM('<main></main>', { url: 'http://localhost/', pretendToBeVisual: true });
  const { document } = window;
  const globals = { window, document, navigator: window.navigator, Node: window.Node, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, writable: true, configurable: true });
  const canvases = new WeakMap();
  window.HTMLCanvasElement.prototype.getBoundingClientRect = () => ({ left: 20, top: 10, width: 457, height: 240 });
  window.HTMLCanvasElement.prototype.getContext = function () {
    if (!canvases.has(this)) canvases.set(this, canvasSpy());
    return canvases.get(this);
  };
  const root = require(realpathSync.native(require.resolve('react-dom/client'))).createRoot(document.querySelector('main'));
  const render = node => act(async () => root.render(node));
  try { await run({ render, document, window, canvases }); }
  finally {
    await act(async () => root.unmount());
    window.close();
    for (const key of Object.keys(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
}

function current(data) {
  const result = parseAnalysisResult(data.raw);
  return h(AnalysisDashboard, { analysis: { key: 'steady', partial: false, status: { phase: 'complete', result }, current: null, ai: null },
    dashboard: { layout, channels: [{ source_channel: 4, kind: 'acoustic' }] }, judgment: null, judgmentPending: false });
}
function history() {
  return h(DevelopRunHistory, { supported: true, available: true, configIds: ['7'] });
}
function historical(data) {
  return h(HistoricalAnalysisDashboard, { available: true, selection, cache: new HistoricalAnalysisCache(async () => data.saved) });
}

const historySegmentRows = card => [...card.querySelectorAll('tbody tr')].filter(row => /^第[34]段$/.test(row.cells[0].textContent));
const cellText = row => [...row.cells].map(cell => cell.textContent);

for (const [mode, badge] of [
  ['legacy', null], ['legacy-null', null], ['disabled', '全分析窗口 · 已关闭平稳段开关'],
  ['max_of_segments', '第 3/4 段较大值 · 1.20 s'], ['combined_average', '第 3/4 段合并平均 · 2.40 s'],
]) test(`current summary and history distinguish ${mode}`, async () => mount(async ({ render, document, window }) => {
  const data = fixture(mode);
  data.history.entries[0].config_name = '工位2';
  window.backend = { invoke: async method => { assert.equal(method, 'runs.history'); return data.history; } };
  await render(h('div', null, current(data), history()));
  const currentSummary = document.querySelector('.analysis-summary');
  const card = document.querySelector('.develop-run-card');
  assert.equal(currentSummary.querySelector('.steady-scope')?.textContent ?? null, badge);
  const enabled = mode === 'max_of_segments' || mode === 'combined_average';
  const rows = [...card.querySelectorAll('tbody tr')];
  assert.deepEqual(rows.map(row => row.cells[0].textContent), ['声压级', '响度', 'AI 分析', '第3段', '第4段']);
  assert.equal(card.querySelector('.develop-run-averages'), null);
  const segments = historySegmentRows(card);
  if (enabled) {
    assert.match(currentSummary.textContent, /2\.00–3\.20 s.*4\.00–5\.20 s/);
    assert.deepEqual(segments.map(cellText), [['第3段', '60.8 dB / 12.75 sone', '-', '正常'], ['第4段', '63.3 dB / 16.25 sone', '-', '正常']]);
    assert.ok(segments.every(row => row.cells[3].className === 'pass'));
  } else {
    assert.deepEqual(segments.map(cellText), [['第3段', '--', '-', '-'], ['第4段', '--', '-', '-']]);
    assert.ok(segments.every(row => row.cells[3].className === ''));
  }
  assert.equal(card.querySelector('.steady-summary'), null);
  assert.equal(card.querySelector('.develop-run-config').textContent, '工位2 · SN-1 · 2.00 N·m');
  assert.doesNotMatch(card.textContent, /配置：|SN：|型号|M7|峰值声压级|峰值响度|频谱得分/);
}));

for (const ng of [false, true]) test(`separate segments (${ng ? 'Seg 4 NG' : 'all pass'}) render real thresholds and ranges in both dashboards`, async () => mount(async ({ render, document, window, canvases }) => {
  const data = fixture('separate_segments', ng);
  window.backend = { invoke: async () => data.history };
  await render(h('div', null, current(data), historical(data), history()));
  const section = document.querySelector('.analysis-summary');
  assert.match(section.querySelector('.steady-scope').textContent, /第 3\/4 段分别判定/);
  const groups = [...section.querySelectorAll('.steady-segment-row')];
  assert.equal(groups.length, 2);
  assert.match(groups[0].textContent, /第 3 段.*通过.*61\.00.*13\.00/);
  assert.match(groups[1].textContent, ng ? /第 4 段.*不通过.*63\.50.*16\.50/ : /第 4 段.*通过.*63\.50.*16\.50/);
  assert.match(section.textContent, /PLC 上报峰值取两段较大值/);
  const card = document.querySelector('.develop-run-card');
  const segments = historySegmentRows(card);
  assert.equal(card.querySelector('.steady-summary'), null);
  assert.deepEqual(segments.map(cellText), [['第3段', '60.8 dB / 12.75 sone', '-', 'OK'], ['第4段', '63.3 dB / 16.25 sone', '-', ng ? 'NG' : 'OK']]);
  assert.deepEqual(segments.map(row => row.cells[3].className), ['pass', ng ? 'fail' : 'pass']);
  const details = document.querySelector('[aria-label="限值判定明细"]').textContent;
  for (const segment of [3, 4]) for (const label of ['声压级', '等效声压级', '响度', '平均响度']) assert.ok(details.includes(`第 ${segment} 段${label}`));
  assert.ok(!details.includes('_segment'));
  const currentSplPills = [...document.querySelectorAll('.configured-dashboard-grid:not(.historical-dashboard-stage *) [data-dashboard-type="spl"] .chart-metric-pill')].map(el => el.textContent);
  const currentLoudPills = [...document.querySelectorAll('.configured-dashboard-grid:not(.historical-dashboard-stage *) [data-dashboard-type="loudness"] .chart-metric-pill')].map(el => el.textContent);
  assert.deepEqual(currentSplPills, ['第3/4段分判', '3段 60.8 / 4段 63.3 dB']);
  assert.deepEqual(currentLoudPills, ['第3/4段分判', '3段 12.75 / 4段 16.25 sone']);
  const charts = [...document.querySelectorAll('[data-dashboard-type="spl"] canvas, [data-dashboard-type="loudness"] canvas')];
  assert.equal(charts.length, 4);
  for (const canvas of charts) {
    const sound = canvas.closest('[data-dashboard-type]').dataset.dashboardType === 'spl';
    const commands = canvases.get(canvas).commands;
    const limitLines = commands.filter(c => c.kind === 'stroke' && c.dash.length && c.points.length === 2 && c.points[0][1] === c.points[1][1]);
    assert.equal(limitLines.length, 4, canvas.getAttribute('aria-label'));
    const min = sound ? 38 : 0;
    const max = sound ? (ng ? 87 : 88) : (ng ? 32 : 33);
    for (const [i, limit, x] of [[0, sound ? 38 : 0, 145], [0, sound ? 87 : 32, 145],
      [1, sound ? 39 : 0, 245], [1, sound ? (ng ? 62 : 88) : (ng ? 16 : 33), 245]]) {
      const y = 200 - (limit - min) / (max - min) * 191;
      const line = limitLines.find(c => Math.abs(c.points[0][0] - x) < 0.01 && Math.abs(c.points[1][0] - x - 60) < 0.01 && Math.abs(c.points[0][1] - y) < 0.01);
      assert.ok(line, `band ${i + 3} limit ${limit} at y=${y}`);
      assert.equal(line.color, i === 0 ? '#1d5fd6' : ng ? '#dc2626' : '#15803d');
    }
    assert.deepEqual(commands.filter(c => c.kind === 'rect' && c.rect[3] === 191).map(c => c.color),
      ['#1d5fd622', ng ? '#dc262622' : '#15803d22']);
    assert.equal(commands.filter(c => c.kind === 'stroke' && c.dash.length && c.points.some(([x, y], i) => i % 2 === 1 && x === c.points[i - 1][0] && y === 200)).length, 2);
    const expectedSeg3 = sound ? '第3段 60.8 dB' : '第3段 12.75 sone';
    const expectedSeg4 = (sound ? '第4段 63.3 dB' : '第4段 16.25 sone') + (ng ? ' · NG' : '');
    assert.ok(commands.some(c => c.text === expectedSeg3), `missing ${expectedSeg3}`);
    assert.ok(commands.some(c => c.text === expectedSeg4), `missing ${expectedSeg4}`);
    assert.ok(!commands.some(c => /1\.20s/.test(c.text ?? '')), 'never render segment duration');
    assert.match(canvas.closest('figure').querySelector('figcaption').textContent, /第 3 段平稳区间.*第 4 段平稳区间/);
  }
  const savedLoudness = document.querySelector('.historical-dashboard-stage [data-dashboard-type="loudness"] canvas');
  await act(async () => savedLoudness.dispatchEvent(new window.PointerEvent('pointermove', { bubbles: true, clientX: 280, clientY: 100 })));
  assert.match(savedLoudness.parentElement.querySelector('[role="tooltip"]').textContent, /4\.25 s.*16\.5 sone.*第 4 段平稳段/);
}));

test('history reports unconstrained averages with compact tokens and supports >6 summary rows when segment 4 fails', async () => mount(async ({ render, document, window }) => {
  const data = fixture('separate_segments', true);
  // Push extra segment check rows so summary_payload.rows.length > 6 (up to 32).
  data.history.entries[0].summary_payload.rows = data.saved.review.summary_payload.rows;
  assert.ok(data.history.entries[0].summary_payload.rows.length > 6);
  window.backend = { invoke: async method => { assert.equal(method, 'runs.history'); return data.history; } };
  await render(history());
  const card = document.querySelector('.develop-run-card');
  assert.equal(historySegmentRows(card)[1].cells[3].textContent, 'NG');
  const rows = [...card.querySelectorAll('tbody tr')];
  assert.equal(rows.length, 5);
  const rowFor = label => rows.find(row => row.querySelector('th').textContent === label);
  for (const [label, measured] of [['声压级', '63.25 dB SPL'], ['响度', '16.25 sone']]) {
    const row = rowFor(label);
    assert.equal(row.cells[1].textContent, measured);
    assert.equal(row.cells[3].textContent, '正常');
    assert.equal(row.cells[3].className, '');
  }
  assert.equal(rowFor('AI 分析').cells[1].textContent, '0.08');
  assert.equal(rowFor('AI 分析').cells[3].textContent, 'OK');
  assert.equal(rowFor('AI 分析').cells[3].className, 'pass');
}));

for (const constrained of [true, undefined]) test(`mixed-mode history retains a shared SPL average failure (${constrained === true ? 'constrained' : 'legacy'})`, async () => mount(async ({ render, document, window }) => {
  const data = fixture('separate_segments');
  const [entry] = data.history.entries;
  entry.judgment = 'FAIL';
  entry.selected_channels = [0, 1];
  const rows = entry.summary_payload.rows;
  Object.assign(rows.find(row => row.item_key === 'spl_average'), { actual_display: '78.20 dB SPL', channel_label: 'CH2', status: 'NG',
    ...(constrained !== undefined && { constrained }) });
  Object.assign(rows.find(row => row.item_key === 'loudness_average'), { channel_label: 'CH1', constrained: false });
  window.backend = { invoke: async () => data.history };
  await render(history());
  const card = document.querySelector('.develop-run-card');
  assert.deepEqual(historySegmentRows(card).map(row => row.cells[3].className), ['pass', 'pass']);
  const rowFor = label => [...card.querySelectorAll('tbody tr')].find(row => row.querySelector('th').textContent === label);
  const splCells = rowFor('声压级').cells;
  assert.equal(splCells[1].textContent, '78.20 dB SPL');
  assert.equal(splCells[3].textContent, 'NG');
  assert.equal(splCells[3].className, 'fail');
  const loudnessCells = rowFor('响度').cells;
  assert.equal(loudnessCells[1].textContent, '16.25 sone');
  assert.equal(loudnessCells[3].textContent, '正常');
  assert.equal(loudnessCells[3].className, '');
}));

for (const [primaryFailed, legacyLabel] of [[true, false], [false, false], [true, true]]) test(`history marks 分段不通过 + NG when ${primaryFailed ? 'primary CH1' : 'secondary CH2'} fails segmentation${legacyLabel ? ' in a legacy summary' : ''} while preserving AI verdict`, async () => mount(async ({ render, document, window }) => {
  const data = fixture(primaryFailed ? 'failed' : 'max_of_segments');
  const entry = data.history.entries[0];
  entry.selected_channels = [0, 1];
  entry.judgment = 'FAIL';
  const failureReason = primaryFailed ? reason : 'CH2 连续录音仅检测到两个区段';
  const failed = primaryFailed ? 'CH1' : 'CH2';
  const healthy = primaryFailed ? 'CH2' : 'CH1';
  const summary = entry.summary_payload;
  summary.steady_segment_failures = [{ channel_label: failed, reason: failureReason }];
  const row = key => summary.rows.find(row => row.item_key === key);
  if (legacyLabel) row('stft_score').channel_label = 'CH1';
  else summary.steady_segment_channel_label = 'CH1';
  Object.assign(row('spl_average'), { actual_display: '63.75 dB SPL', status: 'OK', constrained: true, channel_label: healthy });
  Object.assign(row('loudness_average'), { actual_display: '15.20 sone', status: 'OK', constrained: true, channel_label: healthy });
  Object.assign(row('ai'), { actual_display: '0.81', status: 'OK', constrained: true });
  window.backend = { invoke: async method => { assert.equal(method, 'runs.history'); return data.history; } };
  await render(history());
  const card = document.querySelector('.develop-run-card');
  assert.equal(card.querySelector('.steady-summary, .steady-failure, .steady-plc-note, .develop-run-averages'), null);
  const allRows = [...card.querySelectorAll('.develop-run-summary tbody tr')];
  assert.deepEqual(allRows.map(cellText), [
    ['声压级', '分段不通过', '-', 'NG'],
    ['响度', '--', '-', 'NG'],
    ['AI 分析', '0.81', '-', 'OK'],
    ['第3段', '--', '-', 'NG'],
    ['第4段', '--', '-', 'NG'],
  ]);
  assert.deepEqual(allRows.map(r => r.cells[3].className), ['fail', 'fail', 'pass', 'fail', 'fail']);
  assert.ok(allRows[0].cells[1].title.includes(failureReason));
  assert.ok(allRows[0].cells[1].title.includes(failed));
}));

test('selecting a saved Develop run keeps the chart grid without a top results summary', async () => mount(async ({ render, document }) => {
  const legacy = fixture('legacy');
  const ng = fixture('separate_segments', true);
  const nextSelection = { ...selection, runId: 'saved-segment-ng' };
  let finishRead;
  const pending = new Promise(resolve => { finishRead = resolve; });
  ng.saved.review.summary_payload.rows.push(null, { item_key: {}, label: '无效行', detail: '不可显示' });
  const cache = new HistoricalAnalysisCache(async expected => expected.runId === selection.runId ? legacy.saved : pending);
  const load = selected => render(h(HistoricalAnalysisDashboard, { available: true, selection: selected, cache }));
  await load(selection);
  const section = () => document.querySelector('[aria-label="历史结果摘要"]');
  assert.equal(section(), null);
  await load(nextSelection);
  assert.equal(section(), null);
  assert.equal(document.querySelectorAll('.configured-dashboard-grid canvas').length, 2, 'retained charts stay mounted while loading');
  await act(async () => finishRead({ ...ng.saved, run_id: nextSelection.runId }));
  assert.equal(section(), null);
  const grid = document.querySelector('.configured-dashboard-grid');
  assert.equal(grid.parentElement.className, 'historical-dashboard-stage');
  assert.equal(grid.querySelectorAll(':scope > [data-dashboard-panel] canvas').length, 2);
  assert.deepEqual([...grid.querySelectorAll('.panel-heading .chart-metric-pill.ok')].map(pill => pill.textContent), ['第3/4段分判', '第3/4段分判']);
}));

test('saved mixed results render each lane’s own scope and SPL/loudness measurements beside the title', async () => mount(async ({ render, document }) => {
  const primary = fixture('separate_segments');
  const secondary = fixture('separate_segments', true);
  const { saved } = primary;
  saved.judgment = saved.original_analysis_judgment = 'FAIL';
  saved.frozen_config = { ...saved.frozen_config, selected_channels: [0, 1], vibration_view_channel_index: null };
  saved.review.chart_payload = { 0: saved.review.chart_payload[4], 1: secondary.saved.review.chart_payload[4] };
  const summary = saved.review.summary_payload;
  summary.steady_segment_channel_label = 'CH1';
  Object.assign(summary.rows.find(row => row.item_key === 'stft_score'), { channel_label: 'CH1' });
  Object.assign(summary.rows.find(row => row.item_key === 'spl_segment4'), { channel_label: 'CH2', status: 'NG', detail: splBreach });
  Object.assign(summary.rows.find(row => row.item_key === 'loudness_segment4'), { channel_label: '--' });
  saved.frozen_config.result_dashboard_layout = { ...savedLayout, rows: 2, panels: [...acousticPanels,
    ...acousticPanels.map(panel => ({ ...panel, id: `${panel.id}-secondary`, channel: 'selected_2', row: 1 }))] };
  Object.assign(saved.review.chart_payload[0].spl, { segment3_leq_db: 25.1, segment4_leq_db: 28.4 });
  Object.assign(saved.review.chart_payload[0].loudness, { segment3_average: 0.52, segment4_average: 0.81 });
  Object.assign(saved.review.chart_payload[1].spl, { steady_status: 'ok', aggregation_mode: 'max_of_segments', leq_db: 42.1, peak_db: 48.5 });
  Object.assign(saved.review.chart_payload[1].loudness, { steady_status: 'ok', aggregation_mode: 'max_of_segments', average: 7.3, peak: 8.5 });
  await render(historical(primary));
  assert.equal(document.querySelector('[aria-label="历史结果摘要"]'), null);
  const pills = id => [...document.querySelectorAll(`[data-dashboard-panel="${id}"] .panel-heading .chart-metric-pill`)].map(pill => pill.textContent);
  assert.deepEqual(pills('spl'), ['第3/4段分判', '3段 25.1 / 4段 28.4 dB']);
  assert.deepEqual(pills('loudness'), ['第3/4段分判', '3段 0.52 / 4段 0.81 sone']);
  assert.deepEqual(pills('spl-secondary'), ['第3/4段平稳', '平均 42.1 dB']);
  assert.deepEqual(pills('loudness-secondary'), ['第3/4段平稳', '平均 7.30 sone']);
}));

test('saved dashboard shows both channel failure reasons in NG title pill tooltips', async () => mount(async ({ render, document }) => {
  const data = fixture('failed');
  const { saved } = data;
  const secondaryReason = '第 4 段在起始偏移后剩余长度不足 1.20 s';
  saved.frozen_config = { ...saved.frozen_config, selected_channels: [0, 1], vibration_view_channel_index: null };
  const primaryCharts = saved.review.chart_payload[4];
  const secondaryCharts = structuredClone(primaryCharts);
  for (const plot of Object.values(secondaryCharts)) plot.steady_segment.failure_reason = secondaryReason;
  saved.review.chart_payload = { 0: primaryCharts, 1: secondaryCharts };
  const summary = saved.review.summary_payload;
  summary.steady_segment_channel_label = 'CH1';
  summary.steady_segment_failures = [{ channel_label: 'CH1', reason }, { channel_label: 'CH2', reason: secondaryReason }];
  summary.rows.find(row => row.item_key === 'steady_segment').channel_label = 'CH1';
  saved.frozen_config.result_dashboard_layout = { ...savedLayout, rows: 2, panels: [...acousticPanels,
    ...acousticPanels.map(panel => ({ ...panel, id: `${panel.id}-secondary`, channel: 'selected_2', row: 1 }))] };
  await render(historical(data));
  assert.equal(document.querySelector('[aria-label="历史结果摘要"]'), null);
  const pills = [...document.querySelectorAll('.configured-dashboard-grid .panel-heading .chart-metric-pill.ng')];
  assert.deepEqual(pills.map(pill => pill.textContent), Array(4).fill('4段分段失败 · NG'));
  assert.deepEqual(pills.map(pill => pill.title), [reason, reason, secondaryReason, secondaryReason]);
}));

test('saved failure attribution reads legacy failing rows and bounds modern lists', () => {
  const { saved } = fixture('max_of_segments');
  const summary = saved.review.summary_payload;
  summary.rows.push({ item_key: 'steady_segment', channel_label: 'CH1', status: 'OK', detail: '不应判为失败' },
    { item_key: 'steady_segment', channel_label: ' CH2 ', status: 'NG', detail: ` ${reason} ` });
  assert.deepEqual(parseDevelopHistoricalDashboard(saved, selection).steadySegmentFailures, [{ channelLabel: 'CH2', reason }]);
  summary.steady_segment_failures = [null, { channel_label: '--' }, { channel_label: 'x'.repeat(129) },
    { channel_label: ' CH1 ', reason: '\0' }, { channel_label: 'CH1', reason: '重复' },
    ...Array.from({ length: 17 }, (_, i) => ({ channel_label: `CH${i + 2}`, reason: `原因 ${i + 2}` }))];
  const failures = parseDevelopHistoricalDashboard(saved, selection).steadySegmentFailures;
  assert.equal(failures.length, 16);
  assert.deepEqual(failures[0], { channelLabel: 'CH1', reason: null });
  assert.deepEqual(failures.at(-1), { channelLabel: 'CH16', reason: '原因 16' });
  summary.steady_segment_failures = [];
  assert.deepEqual(parseDevelopHistoricalDashboard(saved, selection).steadySegmentFailures, []);
});

test('historical channel attribution prefers explicit metadata, then STFT and the first acoustic channel', () => {
  const { saved } = fixture('max_of_segments');
  const summary = saved.review.summary_payload;
  const stft = summary.rows.find(row => row.item_key === 'stft_score');
  saved.frozen_config = { ...saved.frozen_config, selected_channels: [7, 4, 5], vibration_view_channel_index: 7 };
  stft.channel_label = ' CH6 ';
  summary.steady_segment_channel_label = ' CH5 ';
  assert.equal(parseDevelopHistoricalDashboard(saved, selection).steadySegmentChannelLabel, 'CH5');
  delete summary.steady_segment_channel_label;
  assert.equal(parseDevelopHistoricalDashboard(saved, selection).steadySegmentChannelLabel, 'CH6');
  stft.channel_label = ' -- ';
  assert.equal(parseDevelopHistoricalDashboard(saved, selection).steadySegmentChannelLabel, 'CH5');
});

test('validates present persisted metadata without mistaking a corrupt status for legacy', () => {
  const data = fixture('separate_segments');
  const steady = data.raw.channels[0].steady_segment;
  const view = parseDevelopHistoricalDashboard(data.saved, selection);
  assert.equal(view.steadySegment.segment3.spl_upper_limit, 87);
  assert.equal(view.steadySegment.aggregation_mode, 'separate_segments');
  assert.equal(parseAnalysisResult(data.raw).channels[0].steadySegment.segment4.loudness_upper_limit, 33);
  steady.status = 'unknown';
  assert.equal(parseAnalysisResult(data.raw), null);
  assert.equal(parseDevelopHistoricalDashboard(data.saved, selection), null);
});

test('explicitly disabled history uses full-window limits even with a saved separate mode', async () => mount(async ({ render, document, canvases }) => {
  const data = fixture('disabled');
  const chart = data.saved.review.chart_payload[4].spl;
  chart.steady_segment.aggregation_mode = 'separate_segments';
  // The minimum is determined by the trace and the maximum by the configured limit.
  chart.lower_limit_db = 50;
  chart.upper_limit_db = 90;
  await render(historical(data));
  const canvas = document.querySelector('[data-dashboard-type="spl"] canvas');
  const commands = canvases.get(canvas).commands;
  const thresholds = commands.filter(c => c.kind === 'stroke' && c.dash.length);
  assert.deepEqual(thresholds.map(c => c.points), [[[45, 200 - (50 - 41) / (90 - 41) * 191], [445, 200 - (50 - 41) / (90 - 41) * 191]], [[45, 9], [445, 9]]]);
  assert.equal(commands.filter(c => c.kind === 'rect').length, 0);
}));

test('historical loudness rejects unknown units without dropping other charts', () => {
  const data = fixture('max_of_segments');
  data.saved.review.chart_payload[4].loudness.unit = 'dB SPL';
  const view = parseDevelopHistoricalDashboard(data.saved, selection);
  assert.equal(view.panels.find(entry => entry.panel.type === 'loudness').plot, null);
  assert.equal(view.panels.find(entry => entry.panel.type === 'spl').plot.kind, 'lines');
});

test('failed segmentation shows NG title pills, 分段不通过 card row, zero alert prose and no scalar fallback while both curves remain', async () => mount(async ({ render, document, window, canvases }) => {
  const data = fixture('failed');
  window.backend = { invoke: async () => data.history };
  const parsed = parseAnalysisResult(data.raw).channels[0];
  assert.deepEqual(parsed.loudness.values, loud);
  assert.equal(parsed.loudness.peak, null);
  assert.equal(parsed.loudness.average, null);
  assert.equal(parseDevelopHistoricalDashboard(data.saved, selection).steadySegment.status, 'failed');
  await render(h('div', null, current(data), historical(data), history()));
  const currentSummary = document.querySelector('.analysis-summary');
  const card = document.querySelector('.develop-run-card');
  assert.match(currentSummary.textContent, /4 段分段失败 · 直接判 NG/);
  assert.equal(currentSummary.querySelector('.steady-failure'), null);
  assert.deepEqual([...card.querySelectorAll('tbody tr')].map(cellText), [
    ['声压级', '分段不通过', '-', 'NG'],
    ['响度', '--', '-', 'NG'],
    ['AI 分析', '0.08', '-', 'OK'],
    ['第3段', '--', '-', 'NG'],
    ['第4段', '--', '-', 'NG'],
  ]);
  for (const section of [currentSummary, card]) {
    assert.match(section.textContent, /不通过|NG/);
    assert.ok(!section.textContent.includes('63.50'));
  }
  assert.match(document.querySelector('[aria-label="限值判定明细"]').textContent, /4 段平稳段.*不通过/);
  assert.equal(document.querySelector('[aria-label="历史结果摘要"]'), null);
  assert.doesNotMatch(document.body.textContent, /4 段平稳段分段失败：|PLC 说明：|不回退全分析窗口统计/);
  const ngPills = [...document.querySelectorAll('.panel-heading .chart-metric-pill.ng')];
  assert.equal(ngPills.length, 4, 'both current and historical SPL/loudness headers show 4段分段失败 · NG');
  assert.ok(ngPills.every(pill => pill.textContent === '4段分段失败 · NG'));
  const charts = [...document.querySelectorAll('canvas')];
  assert.equal(charts.length, 4);
  for (const canvas of charts) {
    const commands = canvases.get(canvas).commands;
    assert.equal(canvas.closest('figure').querySelector('[role="alert"]'), null);
    assert.equal(commands.filter(c => c.kind === 'rect').length, 0);
    assert.ok(commands.some(c => c.kind === 'stroke' && c.points.length === times.length && c.color === '#1d5fd6'));
  }
}));

test('SPL includes the exact band endpoint in hover, but loudness excludes it in both dashboards', async () => mount(async ({ render, document, window }) => {
  const data = fixture('max_of_segments');
  const end = data.raw.channels[0].steady_segment.segment3.end_sec;
  const samples = times.map(time => time === 3 ? end : time);
  data.raw.channels[0].spl_trace.times_sec = samples;
  data.raw.channels[0].loudness.times_sec = samples;
  data.saved.review.chart_payload[4].spl.times_sec = samples;
  data.saved.review.chart_payload[4].loudness.times_sec = samples;
  await render(h('div', null, current(data), historical(data)));
  const charts = [...document.querySelectorAll('[data-dashboard-type="spl"] canvas, [data-dashboard-type="loudness"] canvas')];
  assert.equal(charts.length, 4);
  for (const canvas of charts) {
    await act(async () => canvas.dispatchEvent(new window.PointerEvent('pointermove', { bubbles: true,
      clientX: 20 + 45 + (end / 8) * 400, clientY: 100 })));
    const tooltip = canvas.parentElement.querySelector('[role="tooltip"]').textContent;
    assert.ok(tooltip.startsWith(`${end} s`));
    if (canvas.closest('[data-dashboard-type]').dataset.dashboardType === 'spl') assert.match(tooltip, /第 3 段平稳段（计入统计）/);
    else assert.match(tooltip, /非统计区（启停\/间隔\/末尾冲击）/);
  }
}));

test('hover is opt-in, follows visible samples and leaves gesture/CSV behavior intact', async () => mount(async ({ render, document, window }) => {
  const outputs = [];
  window.backend = { writeChartOutput: async request => { outputs.push(request); return { ok: true }; } };
  const data = fixture('separate_segments');
  await render(h('div', null, current(data), h(AnalysisLines, { label: 'plain', x: times, series: [{ label: 'raw', values: spl }], xUnit: 's', yUnit: 'dB' })));
  const canvas = document.querySelector('[data-dashboard-type="spl"] canvas');
  const tip = () => document.querySelector('[role="tooltip"]');
  const event = (type, x, y = 100, button = 0) => new window.PointerEvent(type, { pointerId: 1, bubbles: true, cancelable: true, clientX: x + 20, clientY: y + 10, button });
  const send = (type, x, y, button, target = canvas) => act(async () => target.dispatchEvent(event(type, x, y, button)));
  await send('pointermove', 156, 100, 0, document.querySelector('canvas[aria-label^="plain"]'));
  assert.equal(tip(), null);
  await send('pointermove', 156);
  assert.match(tip().textContent, /2\.25 s.*60\.25 dB SPL.*第 3 段平稳段（计入统计）/);
  assert.equal(document.querySelector('.analysis-hover-crosshair').style.left, '157.5px');
  assert.equal(document.querySelector('.analysis-hover-dot').style.left, '157.5px');
  await send('pointermove', 257);
  assert.match(tip().textContent, /第 4 段平稳段（计入统计）/);
  await send('pointermove', 345);
  assert.match(tip().textContent, /非统计区（启停\/间隔\/末尾冲击）/);
  await send('pointerout', 449);
  assert.equal(tip(), null);
  assert.equal(document.querySelector('.analysis-hover-crosshair'), null);
  const csv = async label => {
    await send('contextmenu', 200, 100, 2);
    const item = [...document.querySelectorAll('[role="menuitem"]')].find(node => node.textContent === label);
    assert.ok(item);
    await act(async () => item.click());
    return outputs.at(-1).content.split('\r\n').slice(1, -1).map(row => Number(row.split(',')[0]));
  };
  await send('pointermove', 156);
  await send('pointerdown', 145, 15);
  await send('pointermove', 345, 195);
  assert.equal(tip(), null);
  assert.ok(document.querySelector('.analysis-chart-rubber-band'));
  await send('pointerup', 345, 195);
  assert.deepEqual(await csv('导出可见范围 CSV'), [2.25, 3, 4.25, 5, 6]);
  await send('pointermove', 70);
  assert.match(tip().textContent, /2\.25 s/);
  await send('pointerdown', 200, 100, 1);
  await send('pointermove', 410, 100, 1);
  assert.equal(tip(), null);
  assert.ok(canvas.classList.contains('analysis-chart-panning'));
  await send('pointerup', 410, 100, 1);
  assert.deepEqual(await csv('导出可见范围 CSV'), [0, 1, 2.25, 3]);
  assert.deepEqual(await csv('导出全部 CSV'), times);
  await render(current(fixture('disabled')));
  await send('pointermove', 156, 100, 0, document.querySelector('[data-dashboard-type="spl"] canvas'));
  assert.match(tip().textContent, /全窗口统计区/);
}));

test('AnalysisBars renders 1/3-octave bars, skips null bands, draws ISO ticks & limit overlays, hovers and exports nativeSpectrum CSV', async () => mount(async ({ render, document, window, canvases }) => {
  const isoFreqs = [25, 31.5, 40, 50, 63, 80, 100, 125, 160, 200, 250, 315, 400, 500, 630, 800, 1000, 1250, 1600, 2000, 2500, 3150, 4000, 5000, 6300, 8000, 10000, 12500, 16000];
  const levels = isoFreqs.map((f, i) => (f === 40 || f === 80 ? null : 30 + (i % 7) * 4));
  const lower = isoFreqs.map(f => (f >= 125 && f <= 4000 ? 22 : null));
  const upper = isoFreqs.map(f => (f >= 125 && f <= 4000 ? 64 : null));
  const golden = isoFreqs.map((f, i) => (f === 40 ? null : 28 + (i % 5) * 3));
  const spectrumCalls = [];
  const written = [];
  window.backend = {
    invokeSpectrumCsv(method, params) {
      spectrumCalls.push({ method, params });
      return Promise.resolve({ ok: true, value: { csv: 'center_frequency_hz,level_db\r\n1000,54\r\n' } });
    },
    writeChartOutput: async req => { written.push(req); return { ok: true }; },
  };
  await render(h(AnalysisBars, {
    label: '倍频程（dB）',
    x: isoFreqs,
    series: [
      { label: '测量', values: levels },
      { label: '黄金样本', values: golden },
      { label: '下限', values: lower },
      { label: '上限', values: upper },
    ],
    yUnit: 'dB SPL（A 计权）',
    nativeSpectrum: { source: { job_id: 'job-oct', audio_data_id: 'aud-oct' }, sourceChannel: 0, metric: 'octave' },
  }));
  const canvas = document.querySelector('canvas');
  const commands = canvases.get(canvas).commands;
  const barRects = commands.filter(c => c.kind === 'rect' && c.rect[2] >= 3 && c.rect[3] > 3);
  // Exactly finite entries produce bars; the 2 null bands (40 Hz & 80 Hz) are skipped cleanly!
  assert.equal(barRects.length, isoFreqs.length - 2);
  // Standard ISO tick labels rendered along X axis.
  const texts = commands.filter(c => c.kind === 'text').map(c => c.text);
  for (const label of ['25', '31.5', '63', '125', '250', '500', '1k', '2k', '4k', '8k', '16k']) {
    assert.ok(texts.includes(label), `expected ISO tick label ${label} in ${JSON.stringify(texts)}`);
  }
  // Upper and lower limit dashed overlay strokes + golden solid overlay stroke are drawn above bars.
  const dashedOverlays = commands.filter(c => c.kind === 'stroke' && c.dash.length > 0 && c.points.length >= 2);
  assert.ok(dashedOverlays.length >= 2, 'upper and lower limit curves drawn as dashed overlays');
  assert.match(document.querySelector('figcaption').textContent, /测量.*黄金样本.*下限.*上限/);

  // Pointer hover highlights nearest finite bar and displays kHz/Hz + dB readout.
  const k1Index = isoFreqs.indexOf(1000);
  const logMin = Math.log10(25) - (Math.log10(31.5) - Math.log10(25)) * 0.5;
  const logMax = Math.log10(16000) + (Math.log10(16000) - Math.log10(12500)) * 0.5;
  const k1ClientX = 20 + 45 + ((Math.log10(1000) - logMin) / (logMax - logMin)) * 400;
  await act(async () => canvas.dispatchEvent(new window.PointerEvent('pointermove', { bubbles: true, clientX: k1ClientX, clientY: 100 })));
  const tooltip = document.querySelector('[role="tooltip"]').textContent;
  assert.match(tooltip, /1 kHz.*1000 Hz/);
  assert.match(tooltip, new RegExp(`${levels[k1Index].toFixed(2)}`));

  // Context menu nativeSpectrum CSV export works identically to AnalysisLines.
  await act(async () => canvas.dispatchEvent(new window.PointerEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 200, clientY: 100, button: 2 })));
  const exportAll = [...document.querySelectorAll('[role="menuitem"]')].find(el => el.textContent === '导出全部 CSV');
  await act(async () => exportAll.click());
  assert.equal(spectrumCalls.length, 1);
  assert.equal(spectrumCalls[0].params.metric, 'octave');
  assert.equal(written.length, 1);
}));

test('LiveRunStatusPanel renders single-line 配置名 · SN码 without 型号 or SN： prefix', async () => mount(async ({ render, document }) => {
  await render(h('div', null,
    h(LiveRunStatusPanel, {
      configName: '工位2',
      run: {
        captureId: 'cap-1', runId: 'MD3726120204558_20261203_120000_ABC123', configId: '2',
        stage: 'preparing', label: '准备录音', workorder: { sn: 'MD3726120204558', model: 'EVOLA N60AS RRMD37' },
        torque: 1.25,
      },
    }),
    h(LiveRunStatusPanel, {
      configName: '工位3',
      run: {
        captureId: 'cap-2', runId: 'NOSN_20261203_120001_DEF456', configId: '3',
        stage: 'preparing', label: '准备录音', workorder: { sn: '', model: 'SHOULD-NOT-SHOW' },
      },
    }),
  ));
  const headers = [...document.querySelectorAll('.develop-live-status .develop-run-config')].map(el => el.textContent);
  assert.deepEqual(headers, ['工位2 · MD3726120204558 · 1.25 N·m', '工位3 · —']);
  assert.doesNotMatch(document.body.textContent, /型号|EVOLA|SHOULD-NOT-SHOW|SN：|配置：/);
}));
