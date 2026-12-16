const assert = require('node:assert/strict');
const { realpathSync } = require('node:fs');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { JSDOM } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));
const { createRoot } = require(realpathSync.native(require.resolve('react-dom/client')));
const historicalFixture = require('./fixtures/develop-historical-dashboard.json');

let server, App, TestPage, HistoricalAnalysisDashboard, LiveRecordingDashboard, AnalysisHeatmap, useLivePreview, parseHistorical, defaultLayout, parsePresentation;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ default: App, TestPage } = await server.ssrLoadModule('/src/App.tsx'));
  ({ HistoricalAnalysisDashboard, LiveRecordingDashboard } = await server.ssrLoadModule('/src/AnalysisDashboard.tsx'));
  ({ AnalysisHeatmap } = await server.ssrLoadModule('/src/AnalysisCharts.tsx'));
  ({ useLivePreview } = await server.ssrLoadModule('/src/livePreview.ts'));
  ({ parseDevelopHistoricalDashboard: parseHistorical } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts'));
  ({ defaultDevelopDashboardLayout: defaultLayout, parseDashboardPresentation: parsePresentation } = await server.ssrLoadModule('/src/dashboardLayout.ts'));
});
after(async () => server?.close());

const dbPath = 'multistation-layout.db';
const choices = Array.from({ length: 17 }, (_, i) => ({ config_id: String(i + 1), config_name: `工位 ${i + 1}`,
  config_generation: String(i + 1).padStart(32, '0'), record_duration: 5, analysis_duration: 2,
  analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0, updated_time: null }));
const [one, two, three] = choices;
const uuid = n => `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;
const ok = value => ({ ok: true, value });
const failed = code => ({ ok: false, error: { code, message: code, requestMayHaveBeenSent: code === 'TIMEOUT' } });
const panel = (id, type, channel, row = 0, column = 0) => ({ id, type, channel, row, column, row_span: 1, column_span: 1 });
const single = id => ({ version: 2, rows: 1, columns: 1, panels: [panel(id, 'stft', 'selected_1')] });
const stationTwo = { version: 2, rows: 2, columns: 3, panels: [
  panel('stft-2', 'stft', 'selected_1'), panel('stft-4', 'stft', 'selected_2', 0, 1), panel('spl-2', 'spl', 'selected_1', 0, 2),
  panel('loudness-2', 'loudness', 'selected_1', 1), panel('spectrum-2', 'spectrum', 'selected_1', 1, 1), panel('octave-2', 'octave', 'selected_1', 1, 2),
] };
const wire = (config, layout = config === two ? stationTwo : single(`station-${config.config_id}`)) => ({
  config_id: config.config_id, config_generation: config.config_generation, dashboard_layout: layout,
  dashboard_channels: [1, 3].map(source_channel => ({ source_channel, kind: 'acoustic' })),
});
const status = { database: { schema: 'develop', path: dbPath, ready: true }, recording: { phase: 'idle' }, capabilities: {
  config_dashboard_layout_edit: true, develop_manual_recording: true, develop_factory: true, develop_live_preview: true,
  develop_run_history: true, develop_historical_dashboard: true,
} };
const loading = '正在读取当前工位的结果布局…';
const dashboard = doc => doc.querySelector('.legacy-dashboard');
const ids = scope => Array.from(scope?.querySelectorAll('[data-dashboard-panel]') ?? [], el => el.dataset.dashboardPanel);
const configIds = calls => calls.map(call => call.params.config_id);
const button = (scope, text) => {
  const control = [...scope.querySelectorAll('button')].find(el => el.textContent.trim() === text);
  assert.ok(control, `Missing button: ${text}`);
  return control;
};
const click = el => act(async () => { assert.ok(el); el.click(); });
const go = (doc, text) => click(button(doc.querySelector('nav'), text));
const submit = el => act(async () => el.dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
const resolve = (deferred, value) => act(async () => deferred.resolve(value));
async function login(doc) {
  for (const [selector, value] of [['.login-card select', '工程师'], ['[autocomplete="username"]', '测试'], ['[autocomplete="current-password"]', '密码']]) {
    const el = doc.querySelector(selector);
    await act(async () => {
      Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), 'value').set.call(el, value);
      el.dispatchEvent(new window.Event(el.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
    });
  }
  await submit(doc.querySelector('.login-card'));
  assert.ok(doc.querySelector('.app-shell'), 'logged into the App');
}

function layoutReads() {
  const calls = [];
  return { calls, read(params, token) {
    const deferred = Promise.withResolvers();
    calls.push({ params, token, ...deferred });
    return deferred.promise;
  } };
}

const stft = { times_sec: [.021, .041], frequencies_hz: [0, 1000], levels_db: [[-10, -14], [-28, -19]] };
const series = [{ time_sec: .005, value: 2 }, { time_sec: .012, value: null }, { time_sec: .018, value: 3 }];
const preview = (runId, configId = '2', frames = { source_start_frame: '9007199254740993', end_frame: '9007199254741298' }) => ({
  run_id: runId, config_id: configId, phase: 'capturing', revision: '1',
  current: { points: series, phase: 'sampling', unit: 'A', detail: null, time_quality: 'estimated' },
  snapshot: { sample_rate: 8000, ...frames, channels: [1, 3].map(source_channel => ({ source_channel, waveform: [], stft })) },
});

async function mount(element, bridge, run, selected = [one, two, three]) {
  const { window } = new JSDOM('<div id="root"></div>', { url: 'http://localhost/', pretendToBeVisual: true });
  const { document } = window;
  const globals = { window, document, navigator: window.navigator, HTMLElement: window.HTMLElement,
    requestAnimationFrame: window.requestAnimationFrame.bind(window), IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  window.localStorage.setItem(`jingchen.workorder.config-ids.v1:${dbPath}`, JSON.stringify(selected));
  const intervals = new Map(), timeouts = new Map(), listeners = new Set(), canvas = new WeakMap();
  let timer = 0;
  window.setInterval = fn => { intervals.set(++timer, fn); return timer; };
  window.clearInterval = id => intervals.delete(id);
  window.setTimeout = (fn, ms) => { timeouts.set(++timer, { fn, ms }); return timer; };
  window.clearTimeout = id => timeouts.delete(id);
  window.HTMLCanvasElement.prototype.getBoundingClientRect = () => ({ left: 0, top: 0, width: 400, height: 240 });
  window.HTMLCanvasElement.prototype.getContext = function () {
    if (!canvas.has(this)) {
      const fills = [];
      canvas.set(this, { fills, clearRect() { fills.length = 0; }, fillRect(x, y, w, height) { fills.push({ color: typeof this.fillStyle === 'string' ? this.fillStyle : 'gradient', x, y, w, height }); },
        measureText: text => ({ width: String(text).length * 6 }), createLinearGradient: () => ({ addColorStop() {} }),
        ...Object.fromEntries(['beginPath', 'clip', 'fillText', 'lineTo', 'moveTo', 'rect', 'restore', 'rotate', 'roundRect', 'save', 'setLineDash', 'setTransform', 'stroke', 'strokeRect', 'translate'].map(key => [key, () => {}])),
      });
    }
    return canvas.get(this);
  };
  const closed = Promise.withResolvers();
  window.backend = { onEvent(listener) { listeners.add(listener); return () => listeners.delete(listener); }, ...bridge,
    invokeDashboardLayout: bridge.invokeDashboardLayout && ((...args) => Promise.race([bridge.invokeDashboardLayout(...args), closed.promise])),
  };
  const container = document.querySelector('#root');
  const root = createRoot(container);
  const render = el => act(async () => root.render(el));
  const emit = (event, data) => { for (const listener of [...listeners]) listener({ event, data }); };
  const poll = () => act(async () => { for (const tick of [...intervals.values()]) tick(); });
  const advance = delay => act(async () => {
    for (const [id, { fn, ms }] of [...timeouts]) if ((ms ?? 0) <= delay && timeouts.delete(id)) fn();
  });
  try {
    await render(element);
    await run({ document, window, render, poll, advance, emit, canvas, container });
  } finally {
    await render(null);
    await resolve(closed, failed('BACKEND_UNAVAILABLE'));
    await act(async () => root.unmount());
    window.close();
    for (const key of Object.keys(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
}

function appSession(selected = [one, two, three], options = {}) {
  const layouts = layoutReads();
  const previews = [];
  let factory = { phase: 'idle', arm_id: null, can_disarm: false, stations: [] };
  const bridge = {
    invokeDashboardLayout(method, params, token) {
      if (method === 'test.dashboard_layout') return layouts.read(params, token);
      return options.edit?.(method, params);
    },
    async invoke(method, params) {
      switch (method) {
        case 'system.status': return { ...status, capabilities: { ...status.capabilities, ...options.capabilities } };
        case 'auth.login': return { username: params.username, role: params.role };
        case 'test.restore_config_selection': return { choices: selected, missing: [] };
        case 'develop.capture_status': return { phase: 'idle', runs: [] };
        case 'develop.factory_status': return factory;
        case 'develop.live_preview': previews.push(params); return preview(params.run_id);
        case 'runs.history': return { available: true, entries: options.entries ?? [], next_cursor: null };
        case 'runs.historical_dashboard': return options.historical?.(params);
        case 'config.list': return { configs: selected, total: selected.length, page: 1, page_size: 50 };
        case 'config.get': return { config: selected.find(item => String(params.config_id) === item.config_id), channels: [], ai_binding: null };
        case 'system.storage': return {};
        default: assert.fail(`Unexpected RPC: ${method}`);
      }
    },
  };
  return { layouts: layouts.calls, previews, start(runId) {
    factory = { phase: 'armed', arm_id: 'arm', can_disarm: true, stations: [
      { config_id: '2', plc_id: '2', config_generation: two.config_generation, phase: 'ready', run_phase: 'capturing', run_id: runId },
    ] };
  }, mount: run => mount(h(App), bridge, run, selected) };
}

function observeGrid(dom) {
  const committed = [];
  const observer = new dom.window.MutationObserver(records => {
    for (const { addedNodes } of records) for (const node of addedNodes) {
      if (node.nodeType !== 1) continue;
      if (node.matches('.legacy-card[role="status"]') && node.textContent === loading) committed.push(loading);
      const grid = node.matches('.configured-dashboard-grid') ? node : node.querySelector('.configured-dashboard-grid');
      if (grid) committed.push(ids(grid));
    }
  });
  observer.observe(dashboard(dom.document), { childList: true, subtree: true });
  return { committed, stop: () => observer.disconnect() };
}

test('first committed Station 2 live grid is loading, polls immediately, then uses all six cards and both STFT overlays', async () => {
  const session = appSession([one, three, two]);
  await session.mount(async dom => {
    const { document: doc, poll, advance } = dom;
    await login(doc);
    assert.deepEqual(configIds(session.layouts), ['1']);
    const observed = observeGrid(dom);
    try {
      session.start(uuid(21));
      await poll();
      assert.equal(observed.committed[0], loading, 'no default grid in the first commit');
      assert.equal(dashboard(doc).querySelector('[role="status"]').textContent, loading);
      assert.deepEqual(ids(dashboard(doc)), []);
      assert.deepEqual(session.previews.map(call => call.run_id), [uuid(21)]);
      await advance(125);
      assert.equal(session.previews.length, 2, 'preview continues while the layout is pending');
      await resolve(session.layouts[0], ok(wire(one)));
      assert.deepEqual(configIds(session.layouts), ['1', '2'], 'active station precedes earlier idle selection');
      await resolve(session.layouts[1], ok(wire(two)));
      assert.deepEqual(ids(dashboard(doc)), stationTwo.panels.map(panel => panel.id));
      assert.deepEqual([...dashboard(doc).querySelectorAll('.dashboard-lane')].map(el => el.textContent), ['通道 2', '通道 4', '通道 2', '通道 2', '通道 2', '通道 2']);
      assert.equal(dashboard(doc).querySelectorAll('[aria-label="电流采样状态"]').length, 1);
      const heatmaps = [...dashboard(doc).querySelectorAll('canvas[aria-label*="右轴电流"]')];
      assert.equal(heatmaps.length, 2);
      for (const el of heatmaps) assert.equal(dom.canvas.get(el).fills.filter(fill => fill.color === '#ffaf45').length, 2);
    } finally { observed.stop(); }
  });
});

for (const order of ['before', 'after']) {
  test(`correlated ${order}-TIMEOUT settlement serializes across navigation and respects off-Test PLC priority`, async () => {
    const session = appSession([one, three, two]);
    await session.mount(async ({ document: doc, emit, poll, advance }) => {
      await login(doc);
      assert.deepEqual(configIds(session.layouts), ['1']);
      const [primary] = session.layouts;
      assert.ok(Number.isSafeInteger(primary.token));
      if (order === 'after') await resolve(primary, failed('TIMEOUT'));
      await go(doc, '配置');
      session.start(uuid(order === 'before' ? 22 : 23));
      await poll();
      assert.equal(dashboard(doc), null);
      assert.deepEqual(configIds(session.layouts), ['1']);
      if (order === 'after') {
        await act(async () => emit('dashboard_layout_settled', { id: 900, token: primary.token + 1 }));
        await advance(250);
        assert.deepEqual(configIds(session.layouts), ['1'], 'unrelated settlement cannot release the IPC slot');
      }
      await act(async () => emit('dashboard_layout_settled', { id: 900, token: primary.token }));
      if (order === 'before') await resolve(primary, failed('TIMEOUT'));
      assert.equal(dashboard(doc), null, 'next request starts before Test remounts');
      assert.deepEqual(configIds(session.layouts), ['1', '2']);
      await resolve(session.layouts[1], ok(wire(two)));
      assert.deepEqual(configIds(session.layouts), ['1', '2', '1']);
      assert.ok(session.layouts[2].token > session.layouts[1].token);
      for (let busy = 0; busy < 7; busy++) {
        const call = session.layouts.at(-1);
        assert.equal(call.params.config_id, '1');
        await resolve(call, failed(busy % 2 ? 'BACKEND_BUSY' : 'CAPTURE_BUSY'));
        if (busy === 0) {
          assert.equal(session.layouts.at(-1).params.config_id, '3', 'idle station can read during busy backoff');
          await resolve(session.layouts.at(-1), ok(wire(three)));
        }
        const count = session.layouts.length;
        await advance(249);
        assert.equal(session.layouts.length, count);
        await advance(250);
        assert.equal(session.layouts.length, count + 1);
      }
      await resolve(session.layouts.at(-1), ok(wire(one, single('fresh-after-timeout'))));
      await go(doc, '测试');
      assert.deepEqual(ids(dashboard(doc)), stationTwo.panels.map(panel => panel.id));
      assert.equal(session.layouts.filter(call => call.params.config_id === '1').length, 9, 'TIMEOUT did not count as a busy attempt');
    });
  });
}

test('standalone Test remount shares a single slot and rejects obsolete and malformed replies before either cache is updated', async () => {
  const layouts = layoutReads();
  const cache = new Map();
  const view = configs => h(TestPage, { status, selectedConfigs: configs, dashboardCache: cache });
  await mount(view([one]), { invokeDashboardLayout: (_, params, token) => layouts.read(params, token),
    invoke: async method => method === 'runs.history' ? { available: true, entries: [], next_cursor: null } : { phase: 'idle', runs: [] },
  }, async ({ document: doc, render }) => {
    await render(null);
    await render(view([two]));
    assert.deepEqual(configIds(layouts.calls), ['1']);
    await resolve(layouts.calls[0], ok(wire(one)));
    assert.equal(cache.size, 0, 'the unmounted scope cannot commit');
    for (const invalid of [{ ...wire(two), config_id: '1' }, { ...wire(two), config_generation: one.config_generation }, { ...wire(two), dashboard_layout: null }]) {
      await resolve(layouts.calls.at(-1), ok(invalid));
      assert.match(dashboard(doc).querySelector('[role="alert"]').textContent, /无法读取/);
      assert.deepEqual(ids(dashboard(doc)), []);
      assert.equal(cache.size, 0);
      await render(null);
      await render(view([two]));
    }
    await resolve(layouts.calls.at(-1), ok(wire(two)));
    assert.deepEqual(ids(dashboard(doc)), stationTwo.panels.map(panel => panel.id));
    assert.deepEqual([...cache.values()].map(value => value.layout), [stationTwo]);
  });
});

for (const code of ['BACKEND_BUSY', 'CAPTURE_BUSY']) {
  test(`layout errors after exactly eight ${code} attempts; no ninth dispatch`, async () => {
    const session = appSession([one]);
    await session.mount(async ({ document: doc, advance }) => {
      await login(doc);
      for (let i = 0; i < 8; i++) {
        assert.equal(session.layouts.length, i + 1);
        await resolve(session.layouts[i], failed(code));
        if (i < 7) assert.match(dashboard(doc).querySelector('[role="status"]')?.textContent ?? '', /正在读取/);
        await advance(250);
      }
      assert.equal(session.layouts.length, 8);
      assert.match(dashboard(doc).querySelector('[role="alert"]').textContent, new RegExp(code));
    });
  });
}

test('disconnect while awaiting a timed-out layout releases the slot without redispatch', async () => {
  const layouts = layoutReads();
  const view = selectedConfigs => h(TestPage, { status, selectedConfigs });
  await mount(view([one, two]), { invokeDashboardLayout: (_, params, token) => layouts.read(params, token),
    invoke: async method => method === 'runs.history' ? { available: true, entries: [], next_cursor: null } : { phase: 'idle', runs: [] },
  }, async ({ document: doc, render, emit, advance }) => {
    assert.equal(layouts.calls.length, 1);
    await resolve(layouts.calls[0], failed('TIMEOUT'));
    await act(async () => emit('backend.disconnected', { message: '测试连接中断' }));
    await advance(500);
    assert.equal(layouts.calls.length, 1);
    assert.match(dashboard(doc).querySelector('[role="alert"]').textContent, /测试连接中断/);
    await render(null);
  });
});

test('Test re-entry revalidates a station whose previous layout read failed', async () => {
  const session = appSession([one]);
  await session.mount(async ({ document: doc }) => {
    await login(doc);
    await resolve(session.layouts[0], failed('LAYOUT_READ_FAILED'));
    assert.match(dashboard(doc).querySelector('[role="alert"]').textContent, /LAYOUT_READ_FAILED/);
    await go(doc, '配置');
    await go(doc, '测试');
    assert.deepEqual(configIds(session.layouts), ['1', '1']);
    assert.match(dashboard(doc).querySelector('[role="status"]').textContent, /正在读取/);
    await resolve(session.layouts[1], ok(wire(one)));
    assert.deepEqual(ids(dashboard(doc)), ['station-1']);
  });
});

for (const mode of ['error', 'disabled']) {
  test(`live preview still polls with ${mode} layout fallback`, async () => {
    const session = appSession([two], { capabilities: { config_dashboard_layout_edit: mode !== 'disabled' } });
    await session.mount(async ({ document: doc, poll, advance }) => {
      await login(doc);
      session.start(uuid(mode === 'error' ? 30 : 31));
      await poll();
      if (mode === 'error') await resolve(session.layouts[0], failed('LAYOUT_READ_FAILED'));
      else assert.equal(session.layouts.length, 0);
      assert.deepEqual(ids(dashboard(doc)), defaultLayout.panels.map(panel => panel.id));
      assert.equal(session.previews.length, 1);
      await advance(125);
      assert.equal(session.previews.length, 2);
    });
  });
}

test('Test re-entry retains a layout evicted from the 16-entry LRU and revalidates in place', async () => {
  const session = appSession(choices);
  await session.mount(async ({ document: doc }) => {
    await login(doc);
    for (const config of choices) {
      const call = session.layouts.at(-1);
      assert.equal(call.params.config_id, config.config_id);
      await resolve(call, ok(wire(config)));
    }
    assert.equal(session.layouts.length, 17);
    await go(doc, '配置');
    await go(doc, '测试');
    assert.equal(session.layouts.length, 18);
    assert.equal(session.layouts[17].params.config_id, '1');
    assert.deepEqual(ids(dashboard(doc)), ['station-1'], 'retain the primary grid even after 16 other layouts were cached');
    await resolve(session.layouts[17], ok(wire(one, single('refreshed'))));
    assert.deepEqual(ids(dashboard(doc)), ['refreshed']);
  });
});

test('confirmed ConfigPage save supersedes a pre-save read with the same generation without dropping the retained grid', async () => {
  let saved;
  const session = appSession([one], { edit(method, params) {
    const snapshot = { config_id: '1', revision: 'r1', uses_default: false, vibration_channel: null, selected_channels: [1, 3] };
    if (method === 'config.dashboard_layout_status') return ok({ ...snapshot, layout: single('station-1') });
    assert.equal(method, 'config.update_dashboard_layout');
    assert.equal(params.revision, 'r1');
    saved = params.layout;
    return ok({ ...snapshot, revision: 'r2', layout: saved, changed: true });
  } });
  await session.mount(async ({ document: doc }) => {
    await login(doc);
    assert.deepEqual(configIds(session.layouts), ['1']);
    await resolve(session.layouts[0], ok(wire(one)));
    await go(doc, '配置');
    await go(doc, '测试');
    const preSave = session.layouts[1];
    assert.ok(preSave, 're-entry must start a refresh');
    assert.deepEqual(ids(dashboard(doc)), ['station-1']);
    await go(doc, '配置');
    await click(doc.querySelector('[data-testid="dashboard-layout-open"]') ?? button(doc, '结果展示布局'));
    const dialog = doc.querySelector('[role="dialog"]');
    await click(button(dialog, '添加行'));
    const save = button(dialog, '保存布局');
    assert.equal(save.disabled, false);
    await submit(save.closest('form'));
    assert.equal(saved.rows, 2);
    assert.equal(session.layouts.length, 2, 'confirmed save does not open a second IPC slot');
    await resolve(preSave, ok(wire(one, single('obsolete-before-save'))));
    assert.equal(session.layouts.length, 3, 'save enqueues a refresh even while Test is unmounted');
    assert.deepEqual(session.layouts[2].params, preSave.params);
    await go(doc, '测试');
    assert.deepEqual(ids(dashboard(doc)), ['station-1']);
    await resolve(session.layouts[2], ok(wire(one, saved)));
    assert.equal(session.layouts.length, 3, 'the pending post-save refresh also satisfies Test re-entry');
    assert.equal(dashboard(doc).querySelector('[data-layout-rows]').dataset.layoutRows, '2');
  });
});

for (const confirmedFirst of [false, true]) {
  test(`Test re-entry discards the refresh predating an off-Test layout readback ${confirmedFirst ? 'after an earlier confirmed save' : 'without a confirmed save'}`, async () => {
    let savedLayout = single('station-1');
    let revision = 1;
    const snapshot = () => ({ config_id: one.config_id, revision: `r${revision}`, layout: savedLayout,
      uses_default: false, vibration_channel: null, selected_channels: [1, 3] });
    const session = appSession([one], { edit(method, params) {
      if (method === 'config.dashboard_layout_status') return ok(snapshot());
      assert.equal(method, 'config.update_dashboard_layout');
      assert.equal(params.revision, `r${revision}`);
      savedLayout = params.layout;
      revision++;
      // An uncertain write committed, but did not trigger onSaved.
      return confirmedFirst && revision === 2 ? ok({ ...snapshot(), changed: true }) : failed('TIMEOUT');
    } });
    await session.mount(async ({ document: doc }) => {
      async function addLayoutRow() {
        await click(doc.querySelector('[data-testid="dashboard-layout-open"]'));
        const dialog = doc.querySelector('[role="dialog"]');
        await click(button(dialog, '添加行'));
        await submit(button(dialog, '保存布局').closest('form'));
        return dialog;
      }
      await login(doc);
      await resolve(session.layouts[0], ok(wire(one)));
      await go(doc, '配置');
      await go(doc, '测试');
      assert.equal(session.layouts.length, 2, 'first Test re-entry starts a refresh');
      await go(doc, '配置');
      if (confirmedFirst) {
        await addLayoutRow();
        await resolve(session.layouts[1], ok(wire(one)));
        assert.equal(session.layouts.length, 3, 'confirmed save starts an off-Test refresh');
      }
      const obsolete = session.layouts.at(-1);
      const beforeReadback = { ...savedLayout, panels: [panel('obsolete-before-readback', 'stft', 'selected_1')] };
      const dialog = await addLayoutRow();
      await click(button(dialog, '核对已保存布局'));
      assert.match(dialog.textContent, /以下为当前已保存的结果展示布局/);
      await click(button(dialog, '完成'));
      assert.match(doc.querySelector('.develop-config-header-notices').textContent, /结果展示布局已核对/);

      const previousCount = session.layouts.length;
      await go(doc, '测试');
      assert.deepEqual(ids(dashboard(doc)), ['station-1']);
      assert.equal(session.layouts.length, previousCount, 'the stale request still owns the IPC slot');
      await resolve(obsolete, ok(wire(one, beforeReadback)));
      assert.deepEqual(ids(dashboard(doc)), ['station-1'], 'the obsolete reply cannot replace the retained grid');
      assert.equal(session.layouts.length, previousCount + 1, 'a single fresh read follows the obsolete reply');
      const fresh = session.layouts.at(-1);
      assert.deepEqual(fresh.params, obsolete.params);
      await resolve(fresh, ok(wire(one, savedLayout)));
      assert.equal(dashboard(doc).querySelector('[data-layout-rows]').dataset.layoutRows, confirmedFirst ? '3' : '2');
      assert.equal(session.layouts.length, previousCount + 1);
    });
  });
}

const historySelection = (config, n) => ({ runId: uuid(n), configId: config.config_id, causalRevision: historicalFixture.causal_revision,
  manualRevision: null, successfulAttemptId: historicalFixture.latest_successful_attempt_id });
const historyEntry = expected => ({ run_id: expected.runId, config_id: expected.configId, accepted_at: '2026-11-24T01:00:00.000Z',
  sn: expected.runId, state: 'SUCCEEDED', judgment: 'PASS', judgment_source: 'AUTOMATIC', fault_label: null, fault_type: null, fault_types: [],
  ingress_kind: 'CAPTURED', causal_revision: expected.causalRevision, manual_judgment_revision: expected.manualRevision,
  latest_successful_attempt: { attempt_id: expected.successfulAttemptId, audio_matches_run: true },
});
const savedHistory = (expected, layout) => ({ ...historicalFixture, ...historyEntry(expected), latest_successful_attempt_id: expected.successfulAttemptId,
  frozen_config: { ...historicalFixture.frozen_config, selected_channels: [1, 3], result_dashboard_layout: layout } });

test('switching Test history stations never retains Station 1 grid, including after Station 2 read error', async () => {
  const first = historySelection(one, 35), second = historySelection(two, 34);
  const waiting = Promise.withResolvers();
  const session = appSession([one, two], { entries: [first, second].map(historyEntry), historical: request =>
    request.run_id === first.runId ? savedHistory(first, single('saved-first-station')) : waiting.promise });
  await session.mount(async ({ document: doc }) => {
    await login(doc);
    await resolve(session.layouts[0], ok(wire(one)));
    const select = expected => click(doc.querySelector(`[aria-label="选择运行 ${expected.runId}"]`));
    await select(first);
    assert.deepEqual(ids(dashboard(doc)), ['saved-first-station']);
    await select(second);
    assert.deepEqual(ids(dashboard(doc)), defaultLayout.panels.map(panel => panel.id), 'station-neutral while both reads are pending');
    await act(async () => waiting.reject(new Error('第二工位的结果无法读取')));
    assert.match(dashboard(doc).querySelector('[role="alert"]').textContent, /第二工位/);
    assert.deepEqual(ids(dashboard(doc)), defaultLayout.panels.map(panel => panel.id));
    await resolve(session.layouts[1], ok(wire(two)));
    assert.deepEqual(ids(dashboard(doc)), stationTwo.panels.map(panel => panel.id), 'fallback only uses Station 2 layout');
  });
});

test('timeRangeSec draws outlying current points but leaves STFT bin bounds unstretched and legacy heatmap unchanged', async () => {
  const props = { times: stft.times_sec, frequencies: stft.frequencies_hz, levels: stft.levels_db, levelUnit: 'dB',
    current: { unit: 'A', points: [{ time: .005, value: 2 }] } };
  await mount(h(AnalysisHeatmap, props), {}, async ({ document: doc, render, canvas }) => {
    const fills = () => canvas.get(doc.querySelector('canvas')).fills;
    const heat = () => fills().filter(fill => /^rgb\(/.test(fill.color));
    let background = fills().find(fill => fill.color === '#f0f6f7');
    assert.equal(heat()[0].x, background.x);
    assert.equal(fills().some(fill => fill.color === '#ffaf45'), false, 'legacy window excludes early current point');
    const legacy = fills().map(fill => ({ ...fill }));
    await render(h(AnalysisHeatmap, { ...props, timeRangeSec: [.1, 0] }));
    assert.deepEqual(fills(), legacy);
    await render(h(AnalysisHeatmap, { ...props, timeRangeSec: [0, .05] }));
    background = fills().find(fill => fill.color === '#f0f6f7');
    const point = fills().find(fill => fill.color === '#ffaf45');
    assert.ok(point, '5 ms point must draw on canvas');
    assert.equal(point.w, 2);
    assert.ok(Math.abs(point.x + point.w / 2 - (background.x + background.w * .005 / .05)) < 1e-7);
    assert.equal(heat()[0].x, Math.floor(background.x + background.w * .021 / .05));
    assert.equal(heat()[1].x + heat()[1].w, Math.ceil(background.x + background.w * .041 / .05));
    await render(h(AnalysisHeatmap, props));
    assert.deepEqual(fills(), legacy);
  });
});

test('preview duration uses exact frame subtraction, is optional, and never changes legacy snapshots', async () => {
  function Probe({ jobId, develop }) {
    const { snapshot } = useLivePreview(jobId, '2', develop);
    return h('output', null, snapshot ? `${snapshot.channels.length}:${snapshot.durationSec}` : 'no snapshot');
  }
  const view = (n, develop = true) => h(Probe, { key: n, jobId: uuid(n), develop });
  let frames;
  await mount(view(41), { invoke: async (method, params) => ({ ...preview(params.run_id, '2', frames), job_id: params.job_id }) },
    async ({ document: doc, render }) => {
      assert.equal(doc.querySelector('output').textContent, `2:${305 / 8000}`);
      const cases = [{}, { source_start_frame: '1', end_frame: 2 }, { source_start_frame: '2', end_frame: '1' },
        { source_start_frame: '0', end_frame: '18446744073709551616' }, { source_start_frame: '0', end_frame: '0' }];
      for (const [index, invalid] of cases.entries()) {
        frames = invalid;
        await render(view(42 + index));
        assert.equal(doc.querySelector('output').textContent, index === cases.length - 1 ? '2:0' : '2:undefined');
      }
      frames = { source_start_frame: '0', end_frame: '640' };
      await render(view(48, false));
      assert.equal(doc.querySelector('output').textContent, '2:undefined');
    });
});

test('six-channel live station renders both vibration lanes and preserves the non-first primary on completion', async () => {
  const { AnalysisDashboard } = await server.ssrLoadModule('/src/AnalysisDashboard.tsx');
  const { parseAnalysisResult } = await server.ssrLoadModule('/src/analysisResult.ts');
  const order = [7, 3, 6, 2, 1, 0];
  const dashboard_layout = { version: 2, rows: 2, columns: 3, panels: order.map((_, i) => panel(`p${i}`,
    i === 1 || i === 3 ? 'vibration_stft' : 'stft', i === 1 ? 'vibration' : i === 3 ? 'selected_2' : `selected_${i + 1}`, Math.floor(i / 3), i % 3)) };
  const dashboard_channels = order.map(source_channel => ({ source_channel, kind: [3, 2].includes(source_channel) ? 'vibration' : 'acoustic',
    primary_vibration: source_channel === 2 }));
  const presentation = parsePresentation({ dashboard_layout, dashboard_channels });
  const channels = dashboard_channels.map(({ source_channel, kind }) => ({ source_channel, waveform: [], stft,
    ...(kind === 'acoustic' && { spl: { status: 'measured', weighting: 'A', level_db: 42, end_frame: '305' } }) }));
  let snapshotChannels = channels;
  const runId = uuid(49);
  const completed = parseAnalysisResult({ dashboard_layout, dashboard_channels, sample_rate: 8000,
    start_frame: 0, end_frame: 305, channels: dashboard_channels.map(({ kind, source_channel }) => ({ source_channel, stft,
      role: kind === 'vibration' ? kind : 'sound', calibrated: true })) });
  const live = (develop, key = String(develop)) => h(LiveRecordingDashboard, { key, jobId: runId, configId: '2', develop, dashboard: presentation });
  await mount(live(true), { invoke: async (method, params) => {
    assert.ok(['develop.live_preview', 'test.live_preview'].includes(method));
    const data = preview(runId, params.config_id);
    return { ...data, current: null, job_id: runId, snapshot: { ...data.snapshot, channels: snapshotChannels } };
  } }, async ({ document: doc, render }) => {
    const card = i => doc.querySelector(`[data-dashboard-panel="p${i}"]`);
    const labels = () => order.map((_, i) => card(i).querySelector('.dashboard-lane').textContent);
    const expected = ['通道 8', '通道 3', '通道 7', '通道 4', '通道 2', '通道 1'];
    assert.deepEqual(labels(), expected);
    assert.ok(order.every((_, i) => card(i).querySelector('canvas')));
    await render(live(false));
    assert.deepEqual(labels(), expected);
    assert.ok(order.every((_, i) => card(i).querySelector('canvas')), 'legacy parser also accepts six preview lanes');
    snapshotChannels = [...channels, { ...channels[0], source_channel: 5 }];
    await render(live(false, 'oversized'));
    assert.ok(order.every((_, i) => !card(i).querySelector('canvas')), 'legacy parser still rejects snapshots beyond six');
    await render(h(AnalysisDashboard, { analysis: { key: runId, status: { phase: 'complete', result: completed }, partial: false },
      dashboard: presentation, developDefault: true, judgmentPending: false }));
    assert.deepEqual(labels(), expected);
    assert.ok(order.every((_, i) => card(i).querySelector('canvas')));
  });
});

test('historical STFT panels independently overlay current using measured or per-channel sound time ranges', async () => {
  const selection = historySelection(two, 51);
  const raw = savedHistory(selection, stationTwo);
  raw.review = { ...raw.review, analysis_window: [0, .05], chart_payload: Object.fromEntries([1, 3].map(channel => [channel, {
    stft: { ...stft, magnitude_db: stft.levels_db }, current_trace: { times_sec: [.005, .018], values_a: [2, 3], unit: 'A' },
    [channel === 1 ? 'spl' : 'loudness']: { x_axis_range_sec: [0, .06] },
  }])) };
  const parsed = parseHistorical(raw, selection);
  assert.equal(parsed.configId, two.config_id);
  assert.deepEqual(parsed.analysisWindow, [0, .05]);
  const plots = result => result.panels.filter(item => item.plot?.kind === 'heatmap').map(item => item.plot.props);
  assert.deepEqual(plots(parsed).map(props => props.timeRangeSec), [[0, .05], [0, .05]]);
  assert.deepEqual(plots(parseHistorical({ ...raw, review: { ...raw.review, analysis_window: null } }, selection)).map(props => props.timeRangeSec), [[0, .06], [0, .06]]);
  await mount(h(HistoricalAnalysisDashboard, { selection, available: true }), { invoke: async () => raw }, async ({ document: doc }) => {
    assert.equal(doc.querySelectorAll('canvas[aria-label*="右轴电流"]').length, 2);
  });
});

test('LiveRecordingDashboard renders live canvas charts across all 10 configured panel types, limit overlays, header pills, and fallback ChartGrid', async () => {
  const allTenLayout = {
    version: 2,
    rows: 4,
    columns: 3,
    panels: [
      panel('p-stft', 'stft', 'primary_acoustic', 0, 0),
      panel('p-spectrum', 'spectrum', 'primary_acoustic', 0, 1),
      panel('p-octave', 'octave', 'primary_acoustic', 0, 2),
      panel('p-spl', 'spl', 'primary_acoustic', 1, 0),
      panel('p-loudness', 'loudness', 'primary_acoustic', 1, 1),
      panel('p-vib-stft', 'vibration_stft', 'vibration', 1, 2),
      panel('p-vib-spec', 'vibration_spectrum', 'vibration', 2, 0),
      panel('p-vib-oct', 'vibration_octave', 'vibration', 2, 1),
      panel('p-vib-freq', 'vibration_frequency_stability', 'vibration', 2, 2),
      panel('p-vib-pulse', 'vibration_pulse', 'vibration', 3, 0),
    ],
  };
  const presentation = parsePresentation({
    dashboard_layout: allTenLayout,
    dashboard_channels: [
      { source_channel: 0, kind: 'acoustic' },
      { source_channel: 1, kind: 'vibration' },
    ],
  });
  assert.ok(presentation);

  const liveChannel0 = {
    source_channel: 0,
    waveform: [{ time_sec: 0, min: -0.5, max: 0.5 }, { time_sec: 0.25, min: -0.4, max: 0.4 }],
    stft,
    spl: { status: 'measured', weighting: 'A', level_db: 94.0, end_frame: '24000' },
    spectrum: {
      frequencies_hz: [100, 500, 1000, 2000],
      levels_db: [22.0, 30.0, 94.0, 28.0],
      lower_limits_db: [null, 74.0, 74.0, 74.0],
      upper_limits_db: [null, 86.0, 86.0, 86.0],
    },
    octave: {
      frequencies_hz: [25, 500, 1000, 2000],
      levels_db: [null, 25.0, 94.0, 23.0],
      lower_limits_db: [null, 74.0, 74.0, 74.0],
      upper_limits_db: [null, 86.0, 86.0, 86.0],
    },
    spl_trace: { times_sec: [0.05, 0.10, 0.15], levels_db: [93.8, 94.0, 94.0], weighting: 'A' },
    loudness_trace: { times_sec: [0.17, 0.42], values: [43.2, 43.41], unit: 'sone' },
    vibration: {
      times_sec: [0.125, 0.25],
      rms_values: [1.0, 1.0],
      peak_values: [1.414, 1.414],
      fundamental_hz: [1000.0, 1000.0],
      dominant_hz: [1000.0, 1000.0],
    },
  };
  const liveChannel1 = {
    source_channel: 1,
    waveform: [{ time_sec: 0, min: -0.2, max: 0.2 }, { time_sec: 0.25, min: -0.2, max: 0.2 }],
    stft,
    spl: null,
    spectrum: {
      frequencies_hz: [60, 120, 180, 1000],
      levels_db: [-12.0, -24.0, -8.0, -45.0],
    },
    octave: {
      frequencies_hz: [31.5, 63, 125, 250],
      levels_db: [-38.0, -11.5, -23.0, -40.0],
    },
    vibration: {
      times_sec: [0.125, 0.25, 0.375],
      rms_values: [0.14, 0.15, 0.14],
      peak_values: [0.22, 0.25, 0.23],
      fundamental_hz: [60.0, 60.0, 60.0],
      dominant_hz: [180.0, 180.0, 180.0],
    },
  };

  let currentReply = runId => ({
    run_id: runId,
    job_id: runId,
    config_id: '2',
    phase: 'capturing',
    revision: '1',
    loudness: [{ source_channel: 0, status: 'measured', unit: 'sone', value: 43.41, end_frame: '24000' }],
    snapshot: {
      sample_rate: 48000,
      source_start_frame: '0',
      end_frame: '24000',
      channels: [liveChannel0, liveChannel1],
    },
  });

  await mount(
    h(LiveRecordingDashboard, { jobId: uuid(60), configId: '2', dashboard: presentation, develop: true, layoutStatus: 'ready' }),
    { invoke: async (_, params) => currentReply(params.run_id ?? params.job_id) },
    async ({ document: doc, render, canvas }) => {
      for (const item of allTenLayout.panels) {
        const section = doc.querySelector(`[data-dashboard-panel="${item.id}"]`);
        assert.ok(section, `missing panel ${item.id}`);
        const plotCanvas = section.querySelector('canvas');
        assert.ok(plotCanvas, `panel ${item.id} (${item.type}) must render a live canvas chart`);
      }

      // 1/3-octave panels use AnalysisBars (vertical bars drawn via fillRect with #1d5fd6 + limit legend)
      const octSection = doc.querySelector('[data-dashboard-panel="p-octave"]');
      const octCanvas = octSection.querySelector('canvas');
      assert.match(octCanvas.getAttribute('aria-label'), /1\/3 倍频程/);
      const barFills = canvas.get(octCanvas).fills.filter(fill => fill.color === '#1d5fd6');
      assert.equal(barFills.length, 3, 'null 25 Hz band skipped, 3 finite 1/3-octave bars drawn');
      assert.match(octSection.textContent, /下限/);
      assert.match(octSection.textContent, /上限/);

      const vibOctCanvas = doc.querySelector('[data-dashboard-panel="p-vib-oct"] canvas');
      assert.equal(canvas.get(vibOctCanvas).fills.filter(fill => fill.color === '#1d5fd6').length, 4);

      // Spectrum panel shows limit legend when lower/upper limits are present
      const specSection = doc.querySelector('[data-dashboard-panel="p-spectrum"]');
      assert.match(specSection.textContent, /下限/);
      assert.match(specSection.textContent, /上限/);

      // SPL & Loudness header pills
      const splHeading = doc.querySelector('[data-dashboard-panel="p-spl"] .analysis-card-heading');
      assert.match(splHeading.textContent, /实时 94\.0 dB\(A\)/);
      const loudHeading = doc.querySelector('[data-dashboard-panel="p-loudness"] .analysis-card-heading');
      assert.match(loudHeading.textContent, /实时 43\.41 sone/);

      // Collapsible details waveform remains intact in develop mode
      const detailsWave = doc.querySelector('.develop-live-preview canvas[aria-label^="实时录音波形"]');
      assert.ok(detailsWave, 'collapsible live waveform must remain intact');

      // Fallback ChartGrid (non-develop default layout) also renders live spectrum, octave bars, trend & waveform
      await render(h(LiveRecordingDashboard, { jobId: uuid(61), configId: '2', develop: false }));
      const fallbackCards = [...doc.querySelectorAll('.legacy-dashboard-grid > section')];
      assert.equal(fallbackCards.length, 6);
      assert.ok(fallbackCards[2].querySelector('canvas'), 'fallback spectrum card renders live canvas');
      assert.match(fallbackCards[3].querySelector('canvas').getAttribute('aria-label'), /1\/3 倍频程/);
      assert.ok(fallbackCards[4].querySelector('canvas'), 'fallback trend card renders live canvas');
      assert.ok(fallbackCards[5].querySelector('canvas[aria-label^="实时录音波形"]'));

      // Fail-closed validation rejects oversized spectrum (> 160 bins)
      currentReply = jobId => ({
        job_id: jobId,
        config_id: '2',
        phase: 'capturing',
        revision: '1',
        snapshot: {
          sample_rate: 48000,
          channels: [{
            ...liveChannel0,
            spectrum: {
              frequencies_hz: Array.from({ length: 161 }, (_, i) => 20 + i * 10),
              levels_db: Array.from({ length: 161 }, () => -60),
            },
          }],
        },
      });
      await render(h(LiveRecordingDashboard, { jobId: uuid(62), configId: '2', develop: false }));
      assert.match(doc.body.textContent, /实时预览暂不可用/);
    },
  );
});

test('delayed-SN PLC capture keeps one pinned live card and uninterrupted preview across NOSN -> SN run_id transition', async () => {
  const captureId = uuid(77);
  const newerCaptureId = uuid(78);
  const initialRunId = 'NOSN_20261203_083015_AAAAAA';
  const finalRunId = 'PLC-SN-8899_20261203_083016_BBBBBB';
  const newerRunId = 'ST1-SN-1001_20261203_083017_CCCCCC';
  const layouts = layoutReads();
  const previews = [];
  let captureRuns = [];
  let factoryState = { phase: 'idle', arm_id: null, can_disarm: false, stations: [] };
  let historyEntries = [];
  const bridge = {
    invokeDashboardLayout(method, params, token) {
      assert.equal(method, 'test.dashboard_layout');
      return layouts.read(params, token);
    },
    async invoke(method, params) {
      switch (method) {
        case 'system.status': return status;
        case 'auth.login': return { username: params.username, role: params.role };
        case 'test.restore_config_selection': return { choices: [one, two], missing: [] };
        case 'develop.capture_status': return { ...(captureRuns.at(-1) ?? { phase: 'idle' }), runs: captureRuns };
        case 'develop.factory_status': return factoryState;
        case 'develop.live_preview': previews.push(params); return preview(params.run_id, params.run_id === newerCaptureId ? '1' : '2');
        case 'runs.history': return { available: true, entries: historyEntries, next_cursor: null };
        case 'runs.historical_dashboard': return {
          ...historicalFixture,
          run_id: params.run_id,
          config_id: '2',
          causal_revision: params.expected.causal_revision,
          manual_judgment_revision: params.expected.manual_judgment_revision,
        };
        default: assert.fail(`Unexpected RPC: ${method}`);
      }
    },
  };

  await mount(h(App), bridge, async ({ document: doc, poll, advance }) => {
    await login(doc);
    await resolve(layouts.calls[0], ok(wire(one)));
    await resolve(layouts.calls[1], ok(wire(two)));

    // 1. Station 2 starts PLC capture with NOSN_..., followed by Station 1 so Station 2 is non-head and pinnable!
    captureRuns = [
      {
        capture_id: captureId,
        run_id: initialRunId,
        config_id: '2',
        trigger_source: 'PLC',
        phase: 'capturing',
        target_frames: 48000,
        durable_frames: 12000,
        workorder: null,
      },
      {
        capture_id: newerCaptureId,
        run_id: newerRunId,
        config_id: '1',
        trigger_source: 'PLC',
        phase: 'capturing',
        target_frames: 48000,
        durable_frames: 4000,
        workorder: { sn: 'ST1-SN-1001', model: 'M-1001' },
      },
    ];
    factoryState = {
      phase: 'armed',
      arm_id: 'arm-delayed-sn',
      can_disarm: false,
      stations: [
        {
          config_id: '2',
          plc_id: '2',
          config_generation: two.config_generation,
          phase: 'pending',
          capture_id: captureId,
          run_id: initialRunId,
          run_phase: 'capturing',
          workorder: null,
        },
        {
          config_id: '1',
          plc_id: '1',
          config_generation: one.config_generation,
          phase: 'pending',
          capture_id: newerCaptureId,
          run_id: newerRunId,
          run_phase: 'capturing',
          workorder: { sn: 'ST1-SN-1001', model: 'M-1001', rotation_speed: 1500 },
        },
      ],
    };
    await advance(500);
    await poll();

    let cards = [...doc.querySelectorAll('.develop-run-card')];
    assert.equal(cards.length, 2);
    const station2Card = cards.find(card => card.textContent.includes('工位 2'));
    assert.ok(station2Card);
    assert.match(station2Card.textContent, /工位 2 · —/);
    // Pin Station 2's non-head card (sets followLatest = false, pinnedLiveRunId = captureId)
    await click(station2Card.querySelector('.develop-run-select'));
    assert.ok(station2Card.classList.contains('selected'));
    previews.length = 0;
    await advance(150);
    assert.ok(previews.length > 0 && previews.every(call => call.run_id === captureId),
      'Pinned LiveRecordingDashboard polls by stable captureId');

    // 2. S7 workorder resolves PLC-SN-8899 mid-capture: run_id changes while capture_id stays identical
    captureRuns = [
      {
        capture_id: captureId,
        run_id: finalRunId,
        config_id: '2',
        trigger_source: 'PLC',
        phase: 'capturing',
        target_frames: 48000,
        durable_frames: 24000,
        workorder: { sn: 'PLC-SN-8899', model: 'M-8899' },
      },
      captureRuns[1],
    ];
    factoryState = {
      ...factoryState,
      stations: [
        {
          ...factoryState.stations[0],
          run_id: finalRunId,
          workorder: { sn: 'PLC-SN-8899', model: 'M-8899', rotation_speed: 1500 },
        },
        factoryState.stations[1],
      ],
    };
    await advance(500);
    await poll();

    cards = [...doc.querySelectorAll('.develop-run-card')];
    assert.equal(cards.length, 2, 'must keep exact two live cards without duplicating or losing Station 2');
    const updatedStation2Card = cards.find(card => card.textContent.includes('工位 2'));
    assert.equal(updatedStation2Card, station2Card, 'DOM node stays mounted under stable captureId key');
    assert.match(updatedStation2Card.textContent, /工位 2 · PLC-SN-8899/);
    assert.doesNotMatch(updatedStation2Card.textContent, /录音状态待核对/, 'must never falsely enter reconciling_disappeared');
    assert.ok(updatedStation2Card.classList.contains('selected'), 'pinned live card must stay selected across run_id transition');
    assert.ok(previews.every(call => call.run_id === captureId), 'live preview continues uninterrupted under captureId');
  }, [one, two]);
});
