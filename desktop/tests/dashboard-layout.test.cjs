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

const sixSlots = { columns: 3, rows: 3, panels: [
  panel('summary', 'result_summary', 'none', 0, 0), panel('acoustic', 'stft', 'primary_acoustic', 0, 1),
  panel('primary-vib', 'vibration_stft', 'vibration', 0, 2),
  ...Array.from({ length: 6 }, (_, i) => panel(`slot-${i + 1}`, i === 2 || i === 3 ? 'vibration_stft' : 'stft',
    `selected_${i + 1}`, 1 + Math.floor(i / 3), i % 3)),
] };
const sixPhysical = [0, 1, 2, 3, 6, 7].map((source_channel, i) => ({ source_channel,
  kind: i === 2 || i === 3 ? 'vibration' : 'acoustic', primary_vibration: i === 3,
  chart_channel: [null, 7, 0, null, 2, 5][i],
}));

test('v1 and v2 validate all six slot bindings and retain explicit physical/WAV metadata', () => {
  for (const version of [1, 2]) {
    const wire = { ...sixSlots, version, panels: sixSlots.panels.filter(p => version === 1 || p.type !== 'result_summary') };
    const parse = version === 1 ? layout.parseDashboardLayout : layout.parseDevelopDashboardLayout;
    assert.deepEqual(parse(wire, 6), wire);
    assert.equal(parse(wire, 5), null);
    assert.equal(parse(wire, 4), null);
    assert.equal(parse({ ...wire, panels: wire.panels.map(p => p.id === 'slot-6' ? { ...p, channel: 'selected_7' } : p) }, 7), null);
  }
  const presentation = layout.parseDashboardPresentation({ dashboard_layout: { ...sixSlots, version: 1 }, dashboard_channels: sixPhysical });
  assert.deepEqual(presentation.channels, sixPhysical);
  const keys = channels => presentation.layout.panels.map(p => layout.resolveDashboardChannel(p, channels));
  assert.deepEqual(keys(sixPhysical), [undefined, 7, undefined, undefined, 7, 0, undefined, 2, 5]);
  const mapped = sixPhysical.map(lane => lane.primary_vibration ? { ...lane, chart_channel: 4 } : lane);
  assert.equal(keys(mapped)[2], 4, 'use the non-first designated primary');
  assert.equal(keys(mapped.map(({ primary_vibration, ...lane }) => lane))[2], 0, 'legacy payload uses first vibration lane');
  assert.equal(keys(mapped.map(lane => ({ ...lane, primary_vibration: false })))[2], undefined, 'an explicit no-primary payload stays blank');
  const twoPrimaries = mapped.map(lane => ({ ...lane, primary_vibration: lane.kind === 'vibration' }));
  assert.deepEqual(layout.parseDashboardPresentation({ dashboard_layout: presentation.layout, dashboard_channels: twoPrimaries }).channels, []);
  for (const bad of [{ chart_channel: -1 }, { primary_vibration: 'true' }, { chart_channel: 1.5 }]) {
    assert.deepEqual(layout.parseDashboardPresentation({ dashboard_layout: presentation.layout,
      dashboard_channels: [{ ...sixPhysical[0], ...bad }] }).channels, []);
  }
});

test('legacy import review honors frozen slots, WAV chart indices, and chart-only acoustic fallback', async () => {
  const { readImportedResult } = await server.ssrLoadModule('/src/importedAudioData.ts');
  const dashboard_layout = { ...sixSlots, version: 1 };
  const expectCharts = (metadata, assignments, expected) => {
    const source = { sampleRate: 8000, frames: '8000', selectedChannels: sixPhysical.map(lane => lane.source_channel) };
    const channels = assignments.map(assignment => ({ ...(assignment.config_channel === 2 ? vibration : sound), source_channel: assignment.wav_channel }));
    const reply = readImportedResult({ ...payload(dashboard_layout), channels, ai_run: false, assignments, warnings: [], dashboard_channels: metadata },
      { source, assignments });
    assert.deepEqual(reply.analysis.dashboard.channels, metadata);
    const dom = render(reply.analysis, { imported: { key: 'import', assignments, warnings: [], clip: { canPlay: false, canStop: false }, overview: new Map(), retry() {} } });
    try {
      const cards = [...dom.window.document.querySelectorAll('[data-dashboard-panel]')];
      assert.deepEqual(cards.slice(1).map(card => card.querySelector('.dashboard-lane')?.textContent), expected);
      assert.deepEqual(cards.slice(1).map(card => !!card.querySelector('canvas')), expected.map(Boolean));
    } finally { dom.window.close(); }
  };
  expectCharts(sixPhysical, [0, 2, 5, 7].map((wav_channel, i) => ({ wav_channel, kind: 'config', config_channel: [2, 6, 7, 1][i] })),
    ['CH2 / WAV 8', undefined, undefined, 'CH2 / WAV 8', 'CH3 / WAV 1', undefined, 'CH7 / WAV 3', 'CH8 / WAV 6']);
  expectCharts(sixPhysical.map(lane => ({ ...lane, chart_channel: null })), [{ wav_channel: 4, kind: 'chart' }],
    ['仅图表 / WAV 5', undefined, undefined, undefined, undefined, undefined, undefined, undefined]);
});

test('recorded review opens six frozen physical lanes in saved WAV order', async () => {
  const { readRecordedReviewDraft } = await server.ssrLoadModule('/src/importedAudioData.ts');
  const selected = [7, 3, 6, 2, 1, 0];
  const descriptor = { config_id: '7', config_name: 'frozen', source_token: 'token', file_name: 'run.wav', sample_rate: 8000,
    wav_channels: 6, frames: '8000', default_start_seconds: 0, default_duration_seconds: 1,
    selected_channels: selected, default_start_frame: '0', default_end_frame: '8000' };
  const read = raw => readRecordedReviewDraft(raw, 'token', { kind: 'committed', jobId: 'capture', configId: '7', audioId: 'run' }, null);
  assert.deepEqual(read(descriptor)?.assignments, selected.map((config_channel, wav_channel) => ({ kind: 'config', config_channel, wav_channel })));
  assert.equal(read({ ...descriptor, wav_channels: 7, selected_channels: [...selected, 4] }), null);
});

test('develop historical import resolves exact physical slots and reads the matching saved WAV charts', async () => {
  const { parseDevelopHistoricalDashboard } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts');
  const fixture = structuredClone(require('./fixtures/develop-historical-dashboard.json'));
  const selection = { runId: fixture.run_id, configId: fixture.config_id, causalRevision: fixture.causal_revision,
    manualRevision: fixture.manual_judgment_revision, successfulAttemptId: fixture.latest_successful_attempt_id };
  fixture.ingress_kind = 'IMPORTED';
  fixture.audio = { audio_id: 'wav', channel_count: 8, container_format: 'WAV_PCM' };
  fixture.frozen_config = { ...fixture.frozen_config, selected_channels: [0, 2, 3, 6, 7, 1],
    vibration_channel_indices: [2, 3], vibration_view_channel_index: 3,
    result_dashboard_layout: { ...sixSlots, version: 2, panels: [sixSlots.panels[1], sixSlots.panels[2],
      panel('omitted', 'stft', 'selected_1', 1, 0), panel('secondary', 'vibration_stft', 'selected_2', 1, 1), panel('last', 'stft', 'selected_6', 1, 2),
      panel('spl', 'spl', 'primary_acoustic', 2, 0)] } };
  fixture.review.config_payload = { ...fixture.frozen_config, selected_channels: [1, 7, 6, 2] };
  fixture.frozen_channel_mapping = { schema: 'audio-import-map/v2', source_channel_count: 8, assignments: sixPhysical.flatMap(lane =>
    lane.chart_channel === null ? [] : [{ mode: 'config', wav_channel_index: lane.chart_channel, channel_index: lane.source_channel }]) };
  fixture.review.chart_payload = Object.fromEntries([0, 2, 5, 7].map(key => [key, { stft: { ...heatmap, magnitude_db: [[key, key], [key, key]] } }]));
  fixture.review.summary_payload = { rows: [{ item_key: 'spl_average', channel_label: 'CH3', actual_value: 62.1 }] };
  const history = parseDevelopHistoricalDashboard(fixture, selection);
  assert.deepEqual(history.panels.map(p => p.channel), [6, null, null, 2, 1, 6]);
  assert.deepEqual(history.panels.map(p => p.channelLabel), ['CH7 / WAV 3', null, null, 'CH3 / WAV 1', 'CH2 / WAV 8', 'CH7 / WAV 3']);
  assert.deepEqual(history.panels.map(p => p.plot?.props.levels?.[0][0]), [2, undefined, undefined, 0, 7, undefined]);
  assert.deepEqual(history.panels[5].metricPills, [{ text: '平均 62.1 dB' }], 'the summary also uses the WAV chart key');
  assert.equal(history.playback.defaultChannelId, 2);
  const { HistoricalAnalysisCache } = await server.ssrLoadModule('/src/historicalAnalysisCache.ts');
  const { HistoricalStftCache } = await server.ssrLoadModule('/src/historicalStftCache.ts');
  const requests = [];
  const stftCache = new HistoricalStftCache(async (_method, params) => {
    if (params.cancel) return { status: 'cancelled' };
    requests.push(params.source_channel);
    return { status: 'unavailable' };
  });
  await withMountedChart(async ({ renderElement }) => {
    await renderElement(React.createElement(dashboard.HistoricalAnalysisDashboard, { available: true, selection,
      cache: new HistoricalAnalysisCache(async () => fixture), stftCache }));
    assert.deepEqual(requests, [2, 0, 7], 'HD STFT must request the WAV column, not the physical channel');
  });
});

test('legacy v1 imported history renders saved physical charts in frozen order, unlike an invalid v2 map', async () => {
  const { parseDevelopHistoricalDashboard } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts');
  const fixture = structuredClone(require('./fixtures/develop-historical-dashboard.json'));
  const selection = { runId: fixture.run_id, configId: fixture.config_id, causalRevision: fixture.causal_revision,
    manualRevision: fixture.manual_judgment_revision, successfulAttemptId: fixture.latest_successful_attempt_id };
  fixture.ingress_kind = 'IMPORTED';
  fixture.audio = { audio_id: 'wav', channel_count: 2, container_format: 'WAV_PCM' };
  fixture.frozen_config = { ...fixture.frozen_config, selected_channels: [7, 2], vibration_view_channel_index: 2,
    result_dashboard_layout: { version: 2, rows: 1, columns: 2, panels: [
      panel('first', 'spectrum', 'selected_1', 0, 0), panel('second', 'vibration_spectrum', 'selected_2', 0, 1),
    ] } };
  fixture.frozen_channel_mapping = { schema: 'audio-channel-map/v1', channel_order: [7, 2] };
  fixture.review.config_payload = { ...fixture.frozen_config, selected_channels: [2, 7] };
  fixture.review.review = { import: { display_channel_labels: { '7': '声学传感器 · CH8', '2': '振动传感器 · CH3' } } };
  fixture.review.chart_payload = { '7': { fft: { ...bands, levels_db: [-71, -72] } }, '2': { fft: { ...bands, levels_db: [21, 22] } } };
  const restored = parseDevelopHistoricalDashboard(fixture, selection).panels;
  assert.deepEqual(restored.map(p => p.channel), [7, 2]);
  assert.deepEqual(restored.map(p => p.channelLabel), ['声学传感器 · CH8', '振动传感器 · CH3']);
  assert.deepEqual(restored.map(p => p.plot?.props.series[0].values), [[-71, -72], [21, 22]]);
  assert.deepEqual(restored.map(p => p.chartChannel), [null, null], 'v1 imports only replay saved plots, without v2-only HD requests');
  for (const invalid of [{ schema: 'audio-import-map/v2', channel_order: [7, 2] },
    { schema: 'audio-channel-map/v1', channel_order: [2, 7] }]) {
    assert.ok(parseDevelopHistoricalDashboard({ ...fixture, frozen_channel_mapping: invalid }, selection).panels.every(p => p.plot === null));
  }
});

test('Python import archives use saved physical IDs even when their keys overlap WAV columns', async () => {
  const { parseDevelopHistoricalDashboard } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts');
  const fixture = structuredClone(require('./fixtures/develop-historical-dashboard.json'));
  const selection = { runId: fixture.run_id, configId: fixture.config_id, causalRevision: fixture.causal_revision,
    manualRevision: fixture.manual_judgment_revision, successfulAttemptId: fixture.latest_successful_attempt_id };
  fixture.ingress_kind = 'IMPORTED';
  fixture.audio = { audio_id: 'wav', channel_count: 8, container_format: 'WAV_PCM' };
  fixture.frozen_config = { ...fixture.frozen_config, selected_channels: [7, 2, 6], vibration_view_channel_index: null,
    result_dashboard_layout: { version: 2, rows: 2, columns: 3, panels: [panel('ch8', 'spectrum', 'selected_1', 0, 0),
      panel('ch3', 'spectrum', 'selected_2', 0, 1), panel('omitted', 'spectrum', 'selected_3', 0, 2),
      panel('primary', 'spectrum', 'primary_acoustic', 1, 0)] } };
  // Legacy Python shapes the saved display config to the assignments and publishes labels keyed by its display IDs.
  fixture.frozen_channel_mapping = { schema: 'audio-import-map/v2', source_channel_count: 8, assignments: [
    { wav_channel_index: 2, mode: 'config', channel_index: 7 }, { wav_channel_index: 3, mode: 'chart', channel_index: null },
    { wav_channel_index: 7, mode: 'config', channel_index: 2 },
  ] };
  const labels = { '7': 'CH8 / WAV 3', '2': 'CH3 / WAV 8', '9': '仅图表 / WAV 4' };
  fixture.review.config_payload = { ...fixture.frozen_config, selected_channels: [7, 9, 2] };
  fixture.review.review = { import: { channel_mapping: fixture.frozen_channel_mapping, display_channel_labels: labels, current_available: false } };
  fixture.review.chart_payload = Object.fromEntries([7, 2, 9].map(key => [key, { fft: { ...bands, levels_db: [key, -key] } }]));
  const parse = raw => parseDevelopHistoricalDashboard(raw, selection).panels;
  const plots = panels => panels.map(p => p.plot?.props.series[0].values);
  const legacy = parse(fixture);
  assert.deepEqual(plots(legacy), [[7, -7], [2, -2], undefined, [7, -7]]);
  assert.deepEqual(legacy.map(p => p.channel), [7, 2, null, 7]);
  assert.deepEqual(legacy.map(p => p.chartChannel), [2, 7, null, 2], 'HD addresses the original WAV columns');
  assert.deepEqual(legacy.map(p => p.channelLabel), [labels['7'], labels['2'], null, labels['7']]);

  const rust = structuredClone(fixture);
  rust.review.config_payload = { ...rust.frozen_config }; // The Rust writer saves the unchanged frozen config.
  delete rust.review.review.import.display_channel_labels;
  rust.review.chart_payload['3'] = rust.review.chart_payload['9'];
  delete rust.review.chart_payload['9'];
  assert.deepEqual(plots(parse(rust)), [[2, -2], [7, -7], undefined, [2, -2]]);

  const unlabeled = structuredClone(fixture);
  const [ch8, , ch3] = unlabeled.frozen_channel_mapping.assignments;
  unlabeled.frozen_channel_mapping.assignments = [{ ...ch3, wav_channel_index: 0 }, ch8];
  unlabeled.review.config_payload.selected_channels = [2, 7];
  delete unlabeled.review.review.import.display_channel_labels;
  delete unlabeled.review.chart_payload['9'];
  assert.deepEqual(plots(parse(unlabeled)), [[7, -7], [2, -2], undefined, [7, -7]],
    'the shaped physical IDs and a saved key outside the active WAV columns disambiguate an unlabeled result');

  const chartOnly = structuredClone(fixture);
  chartOnly.frozen_channel_mapping.assignments = [fixture.frozen_channel_mapping.assignments[1]];
  chartOnly.review.config_payload.selected_channels = [9];
  chartOnly.review.review.import.display_channel_labels = { '9': labels['9'] };
  chartOnly.review.chart_payload = { '9': fixture.review.chart_payload['9'] };
  assert.deepEqual(plots(parse(chartOnly)), [undefined, undefined, undefined, [9, -9]]);
  assert.equal(parse(chartOnly)[3].chartChannel, 3);
  assert.equal(parse(chartOnly)[3].channelLabel, labels['9']);

  const mixed = structuredClone(fixture);
  mixed.frozen_config.vibration_view_channel_index = 2;
  mixed.frozen_config.result_dashboard_layout.panels[1].type = 'vibration_spectrum';
  mixed.frozen_channel_mapping.assignments = fixture.frozen_channel_mapping.assignments.slice(1);
  mixed.review.config_payload = { ...mixed.frozen_config, selected_channels: [9, 2] };
  mixed.review.review.import.display_channel_labels = { '2': labels['2'], '9': labels['9'] };
  mixed.review.chart_payload = { '2': fixture.review.chart_payload['2'], '9': fixture.review.chart_payload['9'] };
  const mixedPanels = parse(mixed);
  assert.deepEqual(plots(mixedPanels), [undefined, [2, -2], undefined, [9, -9]],
    'mapped vibration does not stop the chart-only acoustic fallback or fill a fixed slot');
  assert.deepEqual(mixedPanels.map(p => p.chartChannel), [null, 7, null, 3]);
  assert.equal(mixedPanels[3].channelLabel, labels['9']);
});

test('historical import rejects the entire v2 map when a config assignment targets an unselected channel', async () => {
  const { parseDevelopHistoricalDashboard } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts');
  const fixture = structuredClone(require('./fixtures/develop-historical-dashboard.json'));
  const selection = { runId: fixture.run_id, configId: fixture.config_id, causalRevision: fixture.causal_revision,
    manualRevision: fixture.manual_judgment_revision, successfulAttemptId: fixture.latest_successful_attempt_id };
  fixture.ingress_kind = 'IMPORTED';
  fixture.audio = { audio_id: 'wav', channel_count: 2, container_format: 'WAV_PCM' };
  fixture.frozen_config = { ...fixture.frozen_config, selected_channels: [4, 7],
    result_dashboard_layout: { version: 2, rows: 1, columns: 3, panels: [
      panel('primary', 'spectrum', 'primary_acoustic', 0, 0), panel('first', 'spectrum', 'selected_1', 0, 1),
      panel('second', 'vibration_spectrum', 'selected_2', 0, 2),
    ] } };
  fixture.frozen_channel_mapping = { schema: 'audio-import-map/v2', source_channel_count: 2, assignments: [
    { wav_channel_index: 0, mode: 'config', channel_index: 6 }, { wav_channel_index: 1, mode: 'chart', channel_index: null },
  ] };
  fixture.review.config_payload = { ...fixture.frozen_config };
  fixture.review.chart_payload = { '0': { fft: bands }, '1': { fft: bands } };
  const { panels } = parseDevelopHistoricalDashboard(fixture, selection);
  assert.deepEqual(panels.map(p => p.plot), [null, null, null]);
  assert.deepEqual(panels.map(p => p.chartChannel), [null, null, null]);
});

test('three-column layout previews show concise subtitles and role accents without shortening tooltips or options', async () => {
  const { DashboardLayoutDialog } = await server.ssrLoadModule('/src/DashboardLayoutDialog.tsx');
  await withMountedChart(async ({ document, renderElement }) => {
    document.defaultView.backend = { invokeDashboardLayout: async () => ({ ok: true, value: {
      config_id: '7', revision: 'layout-rev', uses_default: false,
      selected_channels: sixPhysical.map(lane => lane.source_channel), vibration_channels: [2, 3], vibration_channel: 2,
      layout: { ...sixSlots, version: 2, panels: sixSlots.panels.filter(p => p.type !== 'result_summary') },
    } }) };
    await renderElement(React.createElement(DashboardLayoutDialog,
      { configId: '7', develop: true, canEdit: true, onClose() {}, onSaved() {} }));

    const card = id => document.querySelector(`[data-panel-id="${id}"]`);
    for (const [id, subtitle, title, accent] of [
      ['acoustic', '主声学 · CH1', '主声学通道 · CH1', 'is-acoustic'],
      ['primary-vib', '主振动 · CH3（PLC）', '主振动通道 · CH3（PLC）', 'is-vibration'],
      ['slot-4', '第 4 路 · CH4（振动）', '第 4 选中通道 · CH4（振动）', 'is-vibration'],
      ['slot-6', '第 6 路 · CH8（声学）', '第 6 选中通道 · CH8（声学）', 'is-acoustic'],
    ]) {
      const preview = card(id);
      assert.equal(preview.querySelector(':scope > small').textContent, subtitle, id);
      assert.equal(preview.title, title, id);
      assert.ok(preview.classList.contains(accent), id);
    }

    const optionText = value => document.querySelector(`[name="panel_channel"] option[value="${value}"]`).textContent;
    assert.equal(optionText('primary_acoustic'), '主声学通道 · CH1');
    await React.act(async () => card('slot-4').click());
    assert.equal(optionText('vibration'), '主振动通道 · CH3（PLC）');
    assert.equal(optionText('selected_4'), '第 4 选中通道 · CH4（振动）');
    assert.equal(optionText('selected_6'), '第 6 选中通道 · CH8（声学）');
  });
});

test('empty-channel layout previews shorten unavailable subtitles without shortening tooltips or options', async () => {
  const { DashboardLayoutDialog } = await server.ssrLoadModule('/src/DashboardLayoutDialog.tsx');
  await withMountedChart(async ({ document, renderElement }) => {
    document.defaultView.backend = { invokeDashboardLayout: async () => ({ ok: true, value: {
      config_id: '7', revision: 'layout-rev', uses_default: true, layout: null,
      selected_channels: [], vibration_channels: [], vibration_channel: null,
    } }) };
    await renderElement(React.createElement(DashboardLayoutDialog,
      { configId: '7', develop: true, canEdit: true, onClose() {}, onSaved() {} }));

    const unavailableSlots = Array.from({ length: 6 }, (_, i) => [`第 ${i + 1} 选中通道（未选中）`, true]);
    for (const [id, subtitle, fullLabel] of [
      ['spectrum_acoustic', '主声学（无可用）', '主声学通道（无可用声学通道）'],
      ['vibration_frequency', '主振动（未指定）', '主振动通道（未指定）'],
    ]) {
      const card = document.querySelector(`[data-panel-id="${id}"]`);
      assert.equal(card.querySelector(':scope > small').textContent, subtitle, id);
      assert.equal(card.title, fullLabel, id);
      await React.act(async () => card.click());
      const { options, selectedOptions } = document.querySelector('[name="panel_channel"]');
      assert.equal(selectedOptions[0].textContent, fullLabel, id);
      assert.deepEqual([...options].map(option => [option.textContent, option.disabled]), [[fullLabel, false], ...unavailableSlots]);
    }
  });
});

test('layout dialog previews six-slot roles, warns for acoustic vibration binding and validates mutation readback', async () => {
  const { DashboardLayoutDialog } = await server.ssrLoadModule('/src/DashboardLayoutDialog.tsx');
  const raw = { config_id: '7', revision: 'layout-rev', uses_default: false, selected_channels: [0, 1, 2, 3],
    vibration_channels: [2, 3], vibration_channel: 3, layout: { version: 2, columns: 1, rows: 1,
      panels: [panel('vib', 'vibration_stft', 'vibration', 0, 0)] } };
  await withMountedChart(async ({ document, renderElement }) => {
    let read = Promise.withResolvers();
    const save = Promise.withResolvers();
    const calls = [];
    document.defaultView.backend = { invokeDashboardLayout(method, params) {
      calls.push({ method, params });
      return method === 'config.dashboard_layout_status' ? read.promise : save.promise;
    } };
    const view = canEdit => React.createElement(DashboardLayoutDialog, { configId: '7', develop: true, canEdit, onClose() {},
      onSaved: () => assert.fail('role mismatch is not a confirmed save') });
    const submit = () => React.act(async () => document.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
    const find = label => [...document.querySelectorAll('button')].find(button => button.textContent === label);
    const saveButton = () => document.querySelector('[type="submit"]');
    await renderElement(view(true));
    assert.match(document.body.textContent, /正在读取结果展示布局…/);
    assert.equal(saveButton().disabled, true);
    await React.act(async () => read.resolve({ ok: true, value: raw }));
    assert.match(document.querySelector('.dashboard-layout-channel-legend').textContent, /第 1 路 CH1 · 声学.*第 4 路 CH4 · 振动 \(PLC\)/);
    const field = document.querySelector('[name="panel_channel"]');
    assert.deepEqual([...field.options].map(option => option.disabled), [false, false, false, false, false, true, true]);
    assert.equal(field.options[0].textContent.trim(), '主振动通道 · CH4（PLC）');
    assert.match(field.options[3].textContent, /· CH3（振动）/);
    assert.match(field.options[1].textContent, /· CH1（声学）/);
    const choose = value => React.act(async () => { field.value = value; field.dispatchEvent(new window.Event('change', { bubbles: true })); });
    await choose('selected_1');
    assert.match(document.body.textContent, /CH1 当前为声学通道.*无振动数据/);
    await choose('selected_3');
    assert.doesNotMatch(document.body.textContent, /无振动数据/);
    await renderElement(view(false));
    assert.match(document.body.textContent, /PLC 停止监听后编辑布局/);
    assert.equal(field.disabled, true);
    await submit();
    assert.equal(calls.length, 1);
    await renderElement(view(true));
    await submit();
    await submit();
    assert.equal(calls.length, 2);
    assert.equal(saveButton().textContent, '正在保存…');
    await React.act(async () => save.resolve({ ok: true, value: { ...raw,
      layout: calls[1].params.layout, changed: true, vibration_channels: [1, 2, 3] } }));
    assert.match(document.body.textContent, /后端未确认此配置的布局保存结果/);
    assert.ok(find('核对已保存布局'));
    assert.equal(saveButton().disabled, true);
    read = Promise.withResolvers();
    await React.act(async () => find('核对已保存布局').click());
    await React.act(async () => read.resolve({ ok: true, value: { ...raw, selected_channels: [0, 1, 2, 3, 7, 6] } }));
    assert.match(document.querySelector('.dashboard-layout-channel-legend').textContent, /第 5 路 CH8 · 声学.*第 6 路 CH7 · 声学/);
    assert.match(field.options[6].textContent, /第 6 选中通道 · CH7（声学）/);
    assert.equal(field.options[6].disabled, false);
    assert.match(document.body.textContent, /以下为当前已保存的结果展示布局/);
    assert.equal(saveButton().disabled, true, 'an uncertain save is checked, never resubmitted');
    assert.deepEqual(calls.map(call => call.method), ['config.dashboard_layout_status', 'config.update_dashboard_layout', 'config.dashboard_layout_status']);
  });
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
    await run({ canvas, render, renderElement: element => React.act(async () => root.render(element)), labels, xLabels, textCalls,
      document: window.document, dispatch, resize(value) { width = value; } });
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
