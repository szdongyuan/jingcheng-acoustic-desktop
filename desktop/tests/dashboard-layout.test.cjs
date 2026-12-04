const { before, after, test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const React = require('react');
const { renderToStaticMarkup } = require('react-dom/server');
const { JSDOM } = require('jsdom');

let server;
let dashboard;
let layout;
let parseAnalysisResult;

before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  dashboard = await server.ssrLoadModule('/src/AnalysisDashboard.tsx');
  layout = await server.ssrLoadModule('/src/dashboardLayout.ts');
  ({ parseAnalysisResult } = await server.ssrLoadModule('/src/analysisResult.ts'));
});
after(async () => server?.close());

function panel(id, type, channel, row, column, rowSpan = 1, columnSpan = 1) {
  return { id, type, channel, row, column, row_span: rowSpan, column_span: columnSpan };
}

const heatmap = { times_sec: [0.05, 0.1], frequencies_hz: [250, 500], levels_db: [[-80, -40], [-60, -70]] };
const bands = { frequencies_hz: [250, 500], levels_db: [7, 13] };
const sound = { source_channel: 0, role: 'sound', calibrated: true, stft: heatmap, fft: bands, octave: bands,
  spl_trace: { times_sec: [0.05, 0.1], levels_db: [30, 40], weighting: 'A' },
  loudness: { times_sec: [0.05, 0.1], values: [20, 25], unit: 'phon', max: 25, average: 22, max_sone: 0.4, average_sone: 0.3 } };
const vibration = { source_channel: 5, role: 'vibration', calibrated: false, stft: heatmap, fft: bands, octave: bands,
  vibration: { times_sec: [0.05, 0.1], rms_values: [2, 3], peak_values: [3, 5], frequency_times_sec: [0.05, 0.1],
    fundamental_frequency_values_hz: [50, 51], dominant_frequency_values_hz: [300, 302] } };
const payload = dashboard_layout => ({ sample_rate: 8_000, start_frame: 0, end_frame: 8_000,
  channels: [vibration, sound], dashboard_layout });

function render(result, { imported, fallback } = {}) {
  const status = result ? { phase: 'complete', result } : { phase: 'running' };
  const props = { analysis: { key: 'capture-job', status, retry() {}, partial: false, current: null, ai: null },
    dashboard: fallback, judgment: null, judgmentPending: false, imported: imported && { ...imported, status } };
  return new JSDOM(renderToStaticMarkup(React.createElement(dashboard.AnalysisDashboard, props)));
}

function renderFaultBadge({ label = '测试故障', aiPhase = 'success', checks = [{ source_channel: null, metric: 'ai', status: 'ng' }],
  overall = 'ng', judgment = { label: 'NG', source: 'auto' }, pending = false, partial = false, key = 'job:audio:config',
  saveError, imported, phase = 'complete' } = {}) {
  const result = parseAnalysisResult({ ...payload(null), channels: [sound], judgment: { status: overall, checks } });
  const status = phase === 'complete' ? { phase, result, judgmentSaveError: saveError } : { phase, detail: '分析未确认' };
  const ai = { phase: aiPhase, label, score: 0.25, summary: null, detail: null };
  const props = { analysis: { key, status, retry() {}, partial, current: null, ai }, judgment, judgmentPending: pending,
    imported: imported && { ...imported, status } };
  const css = fs.readFileSync(path.resolve(__dirname, '../src/styles.css'), 'utf8');
  return new JSDOM(`<!doctype html><html><head><style>${css}</style></head><body>${renderToStaticMarkup(React.createElement(dashboard.AnalysisDashboard, props))}</body></html>`);
}

test('confirmed automatic NG shows each concrete AI fault label in the existing badge', () => {
  const labels = Array.from({ length: 10 }, (_, index) => `测试故障类型${index + 1}`);
  labels.push('很长的中文故障标签'.repeat(12));
  for (const label of labels) {
    const dom = renderFaultBadge({ label });
    try {
      const badge = dom.window.document.querySelector('.analysis-summary .label-badge.ng');
      assert.equal(badge.textContent, `自动不合格（NG）（${label}）`);
      const style = dom.window.getComputedStyle(badge);
      assert.equal(style.whiteSpace, 'normal');
      assert.equal(style.overflowWrap, 'anywhere');
      assert.equal(style.maxWidth, '100%');
    } finally { dom.window.close(); }
  }
});

test('fault label cannot be attributed to another or unconfirmed judgment', () => {
  const aiNg = { source_channel: null, metric: 'ai', status: 'ng' };
  const cases = [
    { judgment: { label: 'NG', source: 'manual' } },
    { judgment: { label: 'NG', source: null } },
    { judgment: { label: 'OK', source: 'auto' } },
    { judgment: null, pending: true },
    { judgment: { label: 'NG', source: 'auto' }, pending: true },
    { overall: 'ok' }, { checks: [] }, { checks: [{ ...aiNg, status: 'ok' }] },
    { checks: [{ ...aiNg, status: 'unavailable' }] }, { checks: [{ ...aiNg, source_channel: 0 }] },
    { checks: [aiNg, { ...aiNg, status: 'ok' }] }, { aiPhase: 'running' }, { aiPhase: 'timeout' },
    { saveError: '入库待核对' }, { key: null }, { partial: true }, { phase: 'failed' },
    ...['', '  ', 'PASS', 'fail', 'OK', 'NG', '通过', '合格', '正常', '不通过', '不合格', '失败', '异常'].map(label => ({ label })),
  ];
  for (const example of cases) {
    const dom = renderFaultBadge(example);
    try {
      const badge = dom.window.document.querySelector('.label-badge.ng');
      if (badge) assert.equal(badge.textContent, example.judgment?.source === 'manual' ? '人工不合格（NG）'
        : example.judgment?.source === null ? '不合格（NG） · 来源未确认' : '自动不合格（NG）', JSON.stringify(example));
    } finally { dom.window.close(); }
  }
});

test('a committed recording review cannot attribute its AI result to the original badge', () => {
  const imported = { key: 'review', recordingKind: 'committed', fileName: 'recording.wav', configName: '冻结配置',
    sourceFrames: '8000', sampleRate: 8000, assignments: [], warnings: [], analyzed: null, range: null,
    overview: new Map(), canChooseRange: false, clipAvailable: false, clip: { canPlay: false, canStop: false },
    reviewAi: { phase: 'success', label: '复核故障', score: 0.1, summary: null, detail: null,
      range: { startFrame: 0, endFrame: 8000 } }, retry() {} };
  const dom = renderFaultBadge({ imported });
  try { assert.equal(dom.window.document.querySelector('.analysis-summary .label-badge.ng'), null); }
  finally { dom.window.close(); }
});

test('configured recording cards use saved positions and actual lane types', () => {
  const layoutWire = { version: 1, columns: 3, rows: 4, panels: [
    panel('summary', 'result_summary', 'none', 0, 0, 1, 2),
    panel('curve', 'loudness', 'primary_acoustic', 0, 2),
    panel('stft', 'stft', 'selected_2', 1, 0),
    panel('spectrum', 'spectrum', 'primary_acoustic', 1, 1),
    panel('octave', 'octave', 'selected_2', 1, 2),
    panel('spl', 'spl', 'selected_2', 2, 0),
    panel('vibration-spectrum', 'vibration_spectrum', 'selected_1', 2, 1),
    panel('vibration-octave', 'vibration_octave', 'vibration', 2, 2),
    panel('vibration-frequency', 'vibration_frequency_stability', 'selected_1', 3, 0),
    panel('vibration-pulse', 'vibration_pulse', 'vibration', 3, 1),
    panel('different-lane', 'vibration_stft', 'selected_2', 3, 2),
  ] };
  const result = parseAnalysisResult(payload(layoutWire));
  const dom = render(result, { fallback: { layout: layout.defaultDashboardLayout } });
  try {
    const grid = dom.window.document.querySelector('.configured-dashboard-grid');
    const card = id => grid.querySelector(`[data-dashboard-panel="${id}"]`);
    assert.deepEqual([...grid.children].map(section => section.dataset.dashboardPanel), layoutWire.panels.map(item => item.id));
    assert.equal(card('summary').style.gridColumn, '1 / span 2');
    assert.equal(card('curve').querySelector('.dashboard-lane').textContent, '通道 1');
    assert.match(card('curve').querySelector('canvas').getAttribute('aria-label'), /响度\s*\(phon\)/);
    assert.match(card('spl').querySelector('canvas').getAttribute('aria-label'), /dB SPL.*A 计权/);
    assert.equal(card('vibration-pulse').querySelector('.dashboard-lane').textContent, '通道 6');
    assert.match(card('vibration-pulse').querySelector('canvas').getAttribute('aria-label'), /振动幅值/);
    assert.equal(card('different-lane').querySelector('canvas'), null);
    assert.match(card('different-lane').textContent, /没有此面板的通道/);
    assert.equal(grid.querySelectorAll('canvas').length, 9);
  } finally { dom.window.close(); }
});

test('WAV review keeps one complete range toolbar with repeated or absent STFT panels', () => {
  // Review sources are WAV columns and can have a distinct physical order.
  const imported = { key: 'review', recordingKind: 'recovered_partial', recoveredRequestId: 'request-7',
    fileName: 'prefix.wav', configName: 'frozen', sourceFrames: '8000', sampleRate: 8000,
    assignments: [{ wav_channel: 0, kind: 'config', config_channel: 5 }],
    warnings: [], analyzed: { startFrame: 800, endFrame: 6400 }, range: { startFrame: 800, endFrame: 6400 },
    overview: new Map([[0, { sampled: false, stft: { times: [0.25, 0.75], frequencies: [250, 500], levels: [[-60, -40], [-50, -70]], unit: 'dB' } }]]),
    canChooseRange: true, clipAvailable: true, clip: { canPlay: true, canStop: false },
    retry() {}, chooseRange() {}, analyzeRange() {}, playRange() {},
  };
  for (const repeated of [false, true]) {
    const panels = [panel('summary', 'result_summary', 'none', 0, 0)];
    if (repeated) panels.push(panel('brush', 'stft', 'selected_1', 0, 1), panel('second', 'stft', 'primary_acoustic', 0, 2));
    const result = parseAnalysisResult({ ...payload({ version: 1, columns: repeated ? 3 : 1, rows: 1, panels }), channels: [sound] });
    const dom = render(result, { imported });
    try {
      const grid = dom.window.document.querySelector('.configured-dashboard-grid');
      const buttons = [...grid.querySelectorAll('button')];
      assert.equal(buttons.filter(button => button.textContent === '播放片段').length, 1);
      assert.equal(buttons.filter(button => button.textContent === '重新分析选区').length, 1);
      assert.equal(grid.querySelectorAll('[aria-label="WAV 选区"]').length, 1);
      const toolbar = grid.querySelector('.imported-wav-range');
      assert.equal(toolbar.closest('section').dataset.dashboardPanel, repeated ? 'brush' : 'summary');
      assert.equal(toolbar.querySelectorAll('input').length, 2);
      assert.equal(grid.querySelectorAll('canvas').length, repeated ? 2 : 0);
      if (repeated) assert.equal(grid.querySelectorAll('canvas[aria-label^="全文件时频图"]').length, 1);
    } finally { dom.window.close(); }
  }
  const pendingLayout = { version: 1, columns: 1, rows: 1, panels: [panel('recovering', 'result_summary', 'none', 0, 0)] };
  const pending = render(null, { imported: { ...imported, dashboard: { layout: pendingLayout }, analyzed: null, canChooseRange: false },
    fallback: { layout: layout.defaultDashboardLayout } });
  try {
    const grid = pending.window.document.querySelector('.configured-dashboard-grid');
    assert.equal(grid.children.length, 1);
    assert.equal(grid.firstElementChild.dataset.dashboardPanel, 'recovering');
    assert.equal(grid.querySelectorAll('canvas').length, 0);
    assert.match(grid.textContent, /正在进行恢复早停录音框选分析/);
  } finally { pending.window.close(); }
});

test('configured live dashboard binds cards to the frozen physical channels', async () => {
  const dashboardLayout = { version: 1, columns: 2, rows: 2, panels: [
    panel('summary', 'result_summary', 'none', 0, 0),
    panel('relative-vibration', 'vibration_stft', 'vibration', 0, 1),
    panel('sound-pressure', 'spl', 'selected_2', 1, 0),
    panel('unsupported', 'vibration_pulse', 'selected_1', 1, 1),
  ] };
  const presentation = layout.parseDashboardPresentation({ dashboard_layout: dashboardLayout, dashboard_channels: [
    { source_channel: 5, kind: 'vibration' }, { source_channel: 0, kind: 'acoustic' },
  ] });
  const dom = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  const globals = { window: dom.window, document: dom.window.document, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  dom.window.backend = { invoke: async method => {
    assert.equal(method, 'test.live_preview');
    return { job_id: 'capture', config_id: '7', phase: 'capturing', revision: '1', snapshot: { sample_rate: 8000, channels: [
      { source_channel: 5, waveform: [], stft: heatmap, spl: null },
      { source_channel: 0, waveform: [], stft: null, spl: { status: 'measured', weighting: 'C', level_db: 48.5, end_frame: '8192' } },
    ] } };
  } };
  const { createRoot } = require('react-dom/client');
  const root = createRoot(dom.window.document.getElementById('root'));
  try {
    await React.act(async () => root.render(React.createElement(dashboard.LiveRecordingDashboard,
      { jobId: 'capture', configId: '7', dashboard: presentation })));
    const card = id => dom.window.document.querySelector(`[data-dashboard-panel="${id}"]`);
    assert.equal(card('sound-pressure').querySelector('.dashboard-lane').textContent, '通道 1');
    assert.match(card('sound-pressure').textContent, /48\.5 dB\(C\)/);
    assert.equal(card('relative-vibration').querySelector('.dashboard-lane').textContent, '通道 6');
    assert.match(card('relative-vibration').querySelector('canvas').getAttribute('aria-label'), /实时时频图.*相对 dB/);
    assert.equal(card('unsupported').querySelector('canvas'), null);
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [name, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  }
});

test('normalized layout rejects overlap and can display a configured slot missing at runtime', () => {
  const panels = [panel('summary', 'result_summary', 'none', 0, 0), panel('second', 'spl', 'selected_2', 0, 1)];
  const wire = { version: 1, columns: 2, rows: 1, panels };
  assert.equal(layout.parseDashboardLayout(wire, 1), null);
  const status = layout.parseDashboardPresentation({ dashboard_layout: wire, dashboard_channels: [{ source_channel: 4, kind: 'acoustic' }] });
  assert.equal(layout.resolveDashboardChannel(status.layout.panels[1], status.channels), undefined);
  assert.equal(layout.parseDashboardLayout({ ...wire, panels: [panels[0], { ...panels[1], column: 0 }] }), null);
  const reversed = { ...layout.defaultDashboardLayout, panels: [...layout.defaultDashboardLayout.panels].reverse() };
  assert.equal(layout.isDefaultDashboardLayout(reversed), false);
});

test('develop v2 layouts match the original reference and never become v1 editable layouts', () => {
  const fixture = JSON.parse(fs.readFileSync(path.resolve(__dirname, '../../rust-backend/tests/fixtures/develop_dashboard_layout_reference.json'), 'utf8'));
  for (const entry of fixture) {
    const parsed = layout.parseDevelopDashboardLayout(entry.raw, entry.selected_count);
    if (entry.error) assert.equal(parsed, null, entry.name);
    else assert.deepEqual(parsed, entry.expected, entry.name);
    if (parsed) assert.equal(layout.parseDashboardLayout(parsed, entry.selected_count), null, entry.name);
  }
  assert.equal(layout.parseDevelopDashboardLayout({ version: 2, rows: 65, columns: 1, panels: [] }), null);
  assert.equal(layout.parseDevelopDashboardLayout(' '.repeat(32769)), null);
  assert.equal(layout.parseDevelopDashboardLayout('{"version":2,' + ' '.repeat(32768) + '"rows":1,"columns":1,"panels":[]}'), null);
  assert.equal(layout.parseDevelopDashboardLayout({ version: 2, rows: true, columns: 1, panels: [] }), null);
});

test('develop v2 presentation preserves custom panels and an intentionally empty layout', () => {
  const wire = { version: 2, columns: 2, rows: 1, panels: [
    panel('左振动', 'vibration_stft', 'vibration', 0, 0),
    panel('右频谱', 'spectrum', 'primary_acoustic', 0, 1),
  ] };
  const presentation = layout.parseDashboardPresentation({ dashboard_layout: wire, dashboard_channels: [
    { source_channel: 0, kind: 'acoustic' }, { source_channel: 5, kind: 'vibration' },
  ] });
  assert.deepEqual(presentation.layout, wire);
  assert.equal(layout.resolveDashboardChannel(presentation.layout.panels[0], presentation.channels), 5);
  const props = { analysis: { key: null, status: null, retry() {}, partial: false, current: null, ai: null },
    dashboard: presentation, judgment: null, judgmentPending: false, developDefault: true };
  const custom = new JSDOM(renderToStaticMarkup(React.createElement(dashboard.AnalysisDashboard, props)));
  try {
    assert.deepEqual([...custom.window.document.querySelectorAll('[data-dashboard-panel]')].map(node => node.dataset.dashboardPanel), ['左振动', '右频谱']);
    assert.equal(custom.window.document.querySelector('[data-dashboard-type="result_summary"]'), null);
  } finally { custom.window.close(); }
  const empty = layout.parseDashboardPresentation({ dashboard_layout: { version: 2, columns: 1, rows: 1, panels: [] }, dashboard_channels: [] });
  const emptyDom = new JSDOM(renderToStaticMarkup(React.createElement(dashboard.AnalysisDashboard, { ...props, dashboard: empty })));
  try { assert.equal(emptyDom.window.document.querySelectorAll('[data-dashboard-panel]').length, 0); }
  finally { emptyDom.window.close(); }
  const savedV1 = new JSDOM(renderToStaticMarkup(React.createElement(dashboard.AnalysisDashboard,
    { ...props, dashboard: { layout: layout.defaultDashboardLayout, channels: [] } })));
  try {
    assert.equal(savedV1.window.document.querySelectorAll('[data-dashboard-panel]').length, 6);
    assert.ok(savedV1.window.document.querySelector('[data-dashboard-type="result_summary"]'));
  } finally { savedV1.window.close(); }
});

async function withMountedChart(run) {
  const chart = await server.ssrLoadModule('/src/AnalysisCharts.tsx');
  const dom = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  const { window } = dom;
  const globals = { window, document: window.document, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  let width = 400;
  const labels = [];
  const xLabels = [];
  const textCalls = [];
  const context = {
    clearRect() { labels.length = 0; xLabels.length = 0; textCalls.length = 0; },
    fillText(text, x, y, maxWidth) {
      labels.push(text);
      textCalls.push({ text, x, y, maxWidth });
      if (y === 206 && this.textBaseline === 'top') xLabels.push(text);
    },
    measureText(text) { return { width: String(text).length * 6 }; },
    createLinearGradient: () => ({ addColorStop() {} }),
  };
  for (const method of ['setTransform', 'fillRect', 'strokeRect', 'beginPath', 'rect', 'clip', 'moveTo', 'lineTo', 'stroke', 'save', 'restore', 'translate', 'rotate']) {
    context[method] = () => {};
  }
  window.HTMLCanvasElement.prototype.getBoundingClientRect = () => ({ left: 0, top: 0, width, height: 240 });
  window.HTMLCanvasElement.prototype.getContext = () => context;
  const { createRoot } = require('react-dom/client');
  const root = createRoot(window.document.getElementById('root'));
  const canvas = () => window.document.querySelector('canvas');
  const render = (name, props) => React.act(async () => root.render(React.createElement(chart[name], props)));
  const dispatch = async (target, type, props) => {
    const Constructor = type === 'wheel' ? window.WheelEvent : type === 'keydown' ? window.KeyboardEvent : window.MouseEvent;
    const event = new Constructor(type, { cancelable: true, bubbles: true, ...props });
    if (type.startsWith('pointer')) Object.defineProperty(event, 'pointerId', { value: 1 });
    await React.act(async () => target.dispatchEvent(event));
    return event;
  };
  try {
    await run({ canvas, render, labels, xLabels, textCalls, document: window.document, dispatch, resize(value) { width = value; } });
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [name, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  }
}

test('chart viewport supports anchored wheel, middle pan, box reset and changes of data identity', async () => {
  await withMountedChart(async ({ canvas, render, xLabels, textCalls, document, dispatch }) => {
    const settings = { label: '波形', x: [0, 50, 100], series: [{ label: '幅值', values: [-1, 5, 1] }],
      xUnit: '秒', yUnit: '幅值', viewportKey: 'live-lane' };
    const fullTicks = ['0', '20', '40', '60', '80', '100'];
    const wheelTicks = ['20', '40', '60', '80'];
    const assertTick40Position = (min, width) => {
      const tick = textCalls.find(call => call.text === '40' && call.y === 206);
      assert.ok(Math.abs(tick.x - (45 + 343 * (40 - min) / width)) < 1e-9);
    };
    await render('AnalysisLines', settings);
    assert.deepEqual(xLabels, fullTicks);
    const gutterWheel = await dispatch(canvas(), 'wheel', { clientX: 20, clientY: 100, deltaY: -120 });
    assert.equal(gutterWheel.defaultPrevented, false);
    assert.deepEqual(xLabels, fullTicks);

    const centerWheel = await dispatch(canvas(), 'wheel', { clientX: 216.5, clientY: 100, deltaY: -120 });
    assert.equal(centerWheel.defaultPrevented, true);
    assert.deepEqual(xLabels, wheelTicks);
    assertTick40Position(7.5, 85);
    await dispatch(canvas(), 'pointerdown', { button: 1, clientX: 200, clientY: 100 });
    await dispatch(canvas(), 'pointermove', { clientX: 245, clientY: 110 });
    assert.ok(canvas().classList.contains('analysis-chart-panning'));
    await dispatch(canvas(), 'pointerup', { button: 1, clientX: 245, clientY: 110 });
    const pannedMin = 7.5 - 85 * 45 / 343;
    assert.deepEqual(xLabels, ['0', '20', '40', '60', '80']);
    assertTick40Position(pannedMin, 85);
    await dispatch(canvas(), 'pointerdown', { clientX: 130, clientY: 50 });
    await dispatch(canvas(), 'pointermove', { clientX: 300, clientY: 140 });
    assert.ok(document.querySelector('.analysis-chart-rubber-band'));
    await dispatch(canvas(), 'pointerup', { clientX: 300, clientY: 140 });
    assert.equal(document.querySelector('.analysis-chart-rubber-band'), null);
    assert.deepEqual(xLabels, ['20', '30', '40', '50']);
    assertTick40Position(pannedMin + 85 * (130 - 45) / 343, 85 * (300 - 130) / 343);

    canvas().focus();
    await dispatch(canvas(), 'keydown', { key: 'F10', shiftKey: true });
    const action = document.querySelector('[role="menuitem"]');
    assert.equal(action.textContent, '重置视图');
    assert.equal(document.activeElement, action);
    await React.act(async () => action.click());
    assert.deepEqual(xLabels, fullTicks);
    assertTick40Position(0, 100);
    assert.equal(document.activeElement, canvas());

    await dispatch(canvas(), 'wheel', { clientX: 216.5, clientY: 100, deltaY: -120 });
    await render('AnalysisLines', { ...settings, x: [10, 60, 110] });
    assert.deepEqual(xLabels, wheelTicks);
    assertTick40Position(7.5, 85);
    await render('AnalysisLines', { ...settings, x: [180, 230, 280] });
    const relocatedTicks = ['180', '200', '220', '240', '260', '280'];
    assert.deepEqual(xLabels, relocatedTicks);
    await render('AnalysisLines', { ...settings, x: [190, 240, 290] });
    assert.deepEqual(xLabels, ['200', '220', '240', '260', '280']);
    await dispatch(canvas(), 'wheel', { clientX: 216.5, clientY: 100, deltaY: -120 });
    await render('AnalysisLines', { ...settings, x: [180, 230, 280], viewportKey: 'another-lane' });
    assert.deepEqual(xLabels, relocatedTicks);
  });
});

test('zoomed heatmap keeps current axis, clamps zoom-out/pan to full STFT bounds without empty margins, and keeps exact frame brushes', async () => {
  await withMountedChart(async ({ canvas, render, labels, xLabels, document, dispatch, resize }) => {
    const selections = [];
    const settings = { times: [1, 3, 6, 9], frequencies: [0, 50], levels: [[1, 2, 3, 4], [4, 3, 2, 1]], levelUnit: 'dB',
      current: { unit: 'A', points: [{ time: 1, value: 1 }, { time: 8, value: 4 }] },
      selection: { frameCount: 1000, sampleRate: 100, selected: { startFrame: 200, endFrame: 400 }, analyzed: { startFrame: 100, endFrame: 500 },
        onSelect: range => selections.push(range) } };
    await render('AnalysisHeatmap', settings);
    assert.equal(document.querySelector('figcaption.analysis-scale'), null, 'STFT omits redundant bottom 幅值 dB caption when no status/outlying reading exists');
    assert.ok(labels.includes('电流 (A)'));
    const initialFullTicks = [...xLabels];
    assert.deepEqual(initialFullTicks, ['0', '5', '10']);
    // Zooming out from full STFT view stays clamped at full [0..10s] without adding blank whitespace margins.
    await dispatch(canvas(), 'wheel', { clientX: 160, clientY: 100, deltaY: 360 });
    assert.deepEqual(xLabels, initialFullTicks);
    // width=400, colorScaleInset=48, currentScaleInset=68 -> plot.left=45, plot.right=284, plot.width=239
    await dispatch(canvas(), 'wheel', { clientX: 284, clientY: 100, deltaY: -120 });
    assert.deepEqual(xLabels, ['2', '4', '6', '8', '10']);
    assert.ok(labels.includes('电流 (A)'));
    assert.ok(Math.abs(parseFloat(document.querySelector('.analysis-heatmap-selected').style.left) - 50 / 850 * 100) < 0.001);

    await dispatch(canvas(), 'pointerdown', { shiftKey: true, clientX: 95, clientY: 40 });
    await dispatch(canvas(), 'pointermove', { shiftKey: true, clientX: 284, clientY: 170 });
    await dispatch(canvas(), 'pointerup', { shiftKey: true, clientX: 284, clientY: 170 });
    assert.deepEqual(selections, []);
    assert.equal(document.querySelector('.analysis-heatmap-selected').style.left, '0%');
    const zoomedStart = 150 + 850 * (95 - 45) / 239;
    await dispatch(canvas(), 'pointerdown', { clientX: 170, clientY: 100 });
    await dispatch(canvas(), 'pointermove', { clientX: 340, clientY: 100 });
    await dispatch(canvas(), 'pointerup', { clientX: 340, clientY: 100 });
    assert.deepEqual(selections, [{ startFrame: Math.round(zoomedStart + (1000 - zoomedStart) * (170 - 45) / 239), endFrame: 1000 }]);

    await dispatch(canvas(), 'pointerdown', { clientX: 170, clientY: 100 });
    resize(420);
    await dispatch(canvas(), 'pointerup', { clientX: 290, clientY: 100 });
    assert.equal(selections.length, 1);

    // Zooming all the way back out restores exact [0..10s] bounds without surrounding whitespace.
    await dispatch(canvas(), 'wheel', { clientX: 160, clientY: 100, deltaY: 360 });
    await dispatch(canvas(), 'wheel', { clientX: 160, clientY: 100, deltaY: 360 });
    assert.deepEqual(xLabels, initialFullTicks);
  });
});

test('logarithmic viewport and Golden move use their plotted coordinates', async () => {
  await withMountedChart(async ({ canvas, render, xLabels, textCalls, dispatch }) => {
    await render('AnalysisLines', { label: '频谱', x: [1, 10, 100, 1000, 10000],
      series: [{ label: '声压', values: [0, 10, 20, 10, 0] }], xUnit: 'Hz', yUnit: 'dB', logFrequency: true });
    await dispatch(canvas(), 'wheel', { clientX: 130.75, clientY: 100, deltaY: -120 });
    assert.deepEqual(xLabels, ['2', '5', '10', '20', '50', '100', '200', '500', '1k', '2k']);
    for (const [text, logHz] of [['10', 1], ['100', 2]]) {
      const tick = textCalls.find(call => call.text === text && call.y === 206);
      const expectedX = 45 + (logHz - 0.15) / (3.55 - 0.15) * 343;
      assert.ok(Math.abs(tick.x - expectedX) < 1e-9, `${text} Hz: ${tick.x} vs ${expectedX}`);
    }

    const starts = [];
    await render('AnalysisLines', { label: '源波形概览', x: [0, 5, 10], series: [{ label: '幅值', values: [-1, 1, 0] }],
      xUnit: '秒', yUnit: '幅值', viewportKey: 'golden-source', selection: {
        domain: { min: 0, max: 10 }, start: 2, end: 4, onMove: value => starts.push(value),
      } });
    await dispatch(canvas(), 'wheel', { clientX: 216.5, clientY: 100, deltaY: -120 });
    await dispatch(canvas(), 'pointerdown', { clientX: 216.5, clientY: 100 });
    await dispatch(canvas(), 'pointerup', { clientX: 250, clientY: 100 });
    assert.equal(starts[0], 4);
    assert.ok(Math.abs(starts.at(-1) - (4 + 8.5 * 33.5 / 343)) < 1e-9);
    assert.deepEqual(xLabels, ['2', '4', '6', '8']);
  });
});

test('spectrum CSV uses exact native scopes and ignores a late result after reanalysis', async () => {
  await withMountedChart(async ({ canvas, render, document, dispatch }) => {
    const token = 'a'.repeat(32);
    const run = 'b'.repeat(32);
    const calls = [];
    const saved = [];
    const nativeRows = 'frequency_hz,level_db\r\n0,-30\r\n40,-10\r\n';
    let completeFirst;
    document.defaultView.backend = {
      invokeSpectrumCsv(method, params) {
        calls.push({ method, params });
        if (calls.length === 1) return new Promise(resolve => { completeFirst = resolve; });
        return Promise.resolve({ ok: true, value: { csv: nativeRows } });
      },
      async writeChartOutput(request) { saved.push(request); return { ok: true, value: { canceled: false } }; },
    };
    const base = { label: '频谱', x: [40, 80, 160], series: [{ label: '测量', values: [-10, -20, -30] }],
      xUnit: 'Hz', yUnit: 'dB', logFrequency: true, viewportKey: 'same-source-and-window' };
    const open = () => dispatch(canvas(), 'contextmenu', { clientX: 200, clientY: 100 });
    const button = label => [...document.querySelectorAll('[role="menuitem"]')].find(item => item.textContent === label);
    const choose = async label => { await open(); await dispatch(button(label), 'click'); };

    await render('AnalysisLines', { ...base, nativeSpectrum: { source: { source_token: token, analysis_id: run }, sourceChannel: 0, metric: 'fft' } });
    const originalCanvas = canvas();
    await dispatch(canvas(), 'wheel', { clientX: 45, clientY: 100, deltaY: -120 });
    await choose('导出可见范围 CSV');
    const visible = calls[0].params.visible_hz;
    const expectedMax = 10 ** (Math.log10(40) + 0.85 * (Math.log10(160) - Math.log10(40)));
    assert.equal(visible[0], 40);
    assert.ok(Math.abs(visible[1] - expectedMax) < 1e-10);
    assert.deepEqual(calls[0], { method: 'test.import_audio_spectrum_csv', params: {
      source_token: token, analysis_id: run, source_channel: 0, metric: 'fft', visible_hz: visible,
    } });
    assert.match(document.querySelector('[role="status"]').textContent, /准备频谱 CSV/);

    await render('AnalysisLines', { ...base, nativeSpectrum: { source: { source_token: token, analysis_id: 'c'.repeat(32) }, sourceChannel: 0, metric: 'fft' } });
    assert.equal(canvas(), originalCanvas);
    await React.act(async () => completeFirst({ ok: true, value: { csv: 'obsolete rows' } }));
    assert.deepEqual(saved, []);

    await render('AnalysisLines', { ...base, nativeSpectrum: { source: { job_id: 'stopped-1', request_id: 'reserved-1' }, sourceChannel: 5, metric: 'octave' } });
    await choose('导出全部 CSV');
    assert.deepEqual(calls[1], { method: 'test.analysis_spectrum_csv', params: {
      job_id: 'stopped-1', request_id: 'reserved-1', source_channel: 5, metric: 'octave',
    } });
    assert.deepEqual(saved.map(item => [item.action, item.content]), [['save_csv', nativeRows]]);

    await render('AnalysisLines', { ...base, nativeSpectrum: { source: { job_id: 'complete-1', audio_data_id: 'wav-1' }, sourceChannel: 5, metric: 'fft' } });
    await choose('导出全部 CSV');
    assert.deepEqual(calls[2], { method: 'test.analysis_spectrum_csv', params: {
      job_id: 'complete-1', audio_data_id: 'wav-1', source_channel: 5, metric: 'fft',
    } });

    await render('AnalysisLines', { ...base, nativeSpectrum: null });
    await open();
    assert.equal(button('导出全部 CSV'), undefined);
    assert.ok(button('保存图片为 PNG'));
  });
});
