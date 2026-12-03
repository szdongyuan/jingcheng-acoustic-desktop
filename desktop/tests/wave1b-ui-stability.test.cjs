const assert = require('node:assert/strict');
const { readFileSync, realpathSync } = require('node:fs');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { JSDOM, VirtualConsole } = require('jsdom');
const { act, createElement: h, useState } = require(realpathSync.native(require.resolve('react')));
const { createRoot } = require(realpathSync.native(require.resolve('react-dom/client')));
const dashboard = require('./fixtures/develop-historical-dashboard.json');

let server, App, TestPage, DevelopManualRecorder, DevelopRunHistory, useDevelopFactory;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ default: App, TestPage } = await server.ssrLoadModule('/src/App.tsx'));
  ({ DevelopManualRecorder } = await server.ssrLoadModule('/src/DevelopManualRecorder.tsx'));
  ({ DevelopRunHistory } = await server.ssrLoadModule('/src/DevelopRunHistory.tsx'));
  ({ useDevelopFactory } = await server.ssrLoadModule('/src/developFactory.tsx'));
});
after(async () => { await server?.close(); });

const dbPath = 'C:\\test\\wave1b.db';
const config = { config_id: '7', config_name: '一号工位', record_duration: 5, analysis_duration: 2 };
const otherConfig = { ...config, config_id: '8', config_name: '二号工位' };
const fail = method => assert.fail(`Unexpected RPC: ${method}`);
const button = (scope, text) => {
  const found = [...scope.querySelectorAll('button')].find(node => node.textContent.trim() === text);
  assert.ok(found, `Missing button: ${text}`);
  return found;
};
const click = el => act(async () => { assert.ok(el, 'Missing click target'); el.click(); });
const nav = (doc, label) => button(doc.querySelector('nav'), label);
const byId = (doc, id) => doc.querySelector(`[data-testid="${id}"]`);
const field = (el, value) => act(async () => {
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), 'value').set.call(el, value);
  el.dispatchEvent(new window.Event(el.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
});
const disarm = doc => byId(doc, 'topbar-factory-disarm');
const stage = doc => doc.querySelector('.historical-dashboard-stage');
const choose = (doc, entry) => click(doc.querySelector(`[aria-label="选择运行 ${entry.run_id}"]`));

async function mount(element, backend, run) {
  const virtualConsole = new VirtualConsole();
  const { window } = new JSDOM('<div id="root"></div>', { url: 'http://localhost/', pretendToBeVisual: true, virtualConsole });
  const { document } = window;
  // Charts exercise their normal render paths; JSDOM has no canvas renderer.
  window.HTMLCanvasElement.prototype.getContext = () => null;
  window.localStorage.setItem(`jingchen.workorder.config-ids.v1:${dbPath}`, JSON.stringify([config.config_id]));
  const values = { window, document, navigator: window.navigator, Node: window.Node, HTMLElement: window.HTMLElement,
    requestAnimationFrame: window.requestAnimationFrame.bind(window), cancelAnimationFrame: window.cancelAnimationFrame.bind(window),
    IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { value, writable: true, configurable: true });
  const intervals = new Map();
  let nextTimer = 0;
  window.setInterval = run => { intervals.set(++nextTimer, run); return nextTimer; };
  window.clearInterval = id => { intervals.delete(id); };
  window.backend = { invoke: fail, onEvent: () => () => {}, ...backend };
  const root = createRoot(document.querySelector('#root'));
  const render = el => act(async () => root.render(el));
  const poll = () => act(async () => { for (const run of [...intervals.values()]) run(); });
  try {
    await render(element);
    await run(document, render, poll);
  } finally {
    await act(async () => root.unmount());
    window.close();
    for (const key of Object.keys(values)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
}

async function login(doc, role = '工程师') {
  await field(doc.querySelector('.login-card select'), role);
  if (role !== '操作员') {
    await field(doc.querySelector('[autocomplete="username"]'), '测试用户');
    await field(doc.querySelector('[autocomplete="current-password"]'), '密码');
  }
  await act(async () => doc.querySelector('.login-card').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
}

function appBackend(capabilities, handle) {
  return async (method, params) => {
    if (method === 'system.status') return { database: { path: dbPath, ready: true, schema: 'develop' }, recording: { phase: 'idle' }, capabilities };
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'test.restore_config_selection') return { choices: [config], missing: [] };
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    if (method === 'config.get') return { config, channels: [], ai_binding: null };
    // These saved dashboard fixtures have archived plots, but no pinned WAV.
    if (method === 'runs.historical_stft' && capabilities.develop_historical_dashboard) {
      return params.cancel ? { status: 'cancelled' } : { status: 'audio_missing', run_id: params.run_id,
        attempt_id: params.expected.latest_successful_attempt_id, source_channel: params.source_channel };
    }
    return handle(method, params);
  };
}

const uuid = n => `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;
const entry = (n, overrides) => ({ run_id: uuid(n), accepted_at: '2026-11-24T01:00:00.000Z', config_id: '7', sn: `SN-${n}`,
  state: 'SUCCEEDED', judgment: 'PASS', judgment_source: 'AUTOMATIC', fault_label: null, fault_type: null, fault_types: [],
  ingress_kind: 'CAPTURED', causal_revision: dashboard.causal_revision, manual_judgment_revision: null,
  latest_successful_attempt: { attempt_id: dashboard.latest_successful_attempt_id, audio_matches_run: true },
  audio: { audio_id: uuid(n + 100), channel_count: 2, source_kind: 'CAPTURED_AUDIO', container_format: 'WAV_PCM' }, ...overrides });
const head = entry(3), pinned = entry(2), older = entry(1);
const cursor = { accepted_at: pinned.accepted_at, run_id: pinned.run_id };
const history = (entries, next_cursor = null) => ({ available: true, entries, next_cursor });
const missing = { available: false, reason: 'database_missing', entries: [], next_cursor: null };
const fixtureFor = (params) => ({ ...dashboard, run_id: params.run_id, ...params.expected });
const coded = (code, message) => Object.assign(new Error(message), { code });
const stale = () => coded('RUN_HISTORY_DASHBOARD_STALE', '已选中的运行或分析结果已变化');
const historicalCapabilities = { develop_run_history: true, develop_historical_dashboard: true };

test('Test page history playback starts during PLC armed standby', async () => {
  const starts = [];
  const playbackId = 'history-playback';
  let factory = { phase: 'idle', arm_id: null, can_disarm: false, stations: [] };
  await mount(h(App), { invoke: appBackend({ develop_run_history: true, develop_factory: true, develop_playback: true }, (method, params) => {
    if (method === 'develop.factory_status') return factory;
    if (method === 'runs.history') return history([head]);
    if (method === 'develop.playback_start') {
      starts.push(params);
      return { ...params, playback_id: playbackId };
    }
    if (method === 'develop.playback_status') return { ...starts[0], playback_id: playbackId, phase: 'completed' };
    return fail(method);
  }) }, async (doc, _render, poll) => {
    await login(doc);
    assert.ok(doc.querySelector('.app-shell'), 'must log into the Test page');
    factory = { phase: 'armed', arm_id: 'arm', can_disarm: true, stations: [{ config_id: '7', plc_id: '1', phase: 'ready' }] };
    await poll();
    assert.ok(disarm(doc), 'PLC must remain armed');
    await choose(doc, head);
    const controls = card(doc, head.run_id).querySelector('[aria-label="历史录音回放"]');
    const play = button(controls, '播放录音');
    assert.equal(play.disabled, false);
    await click(play);
    assert.deepEqual(starts, [{ run_id: head.run_id, audio_id: head.audio.audio_id, channel_indices: [0] }]);
    assert.match(controls.textContent, /播放结束/);
  });
});

function useClock(t) {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  return async ms => act(async () => t.mock.timers.tick(ms));
}

test('recorder keeps the same task and feedback slots through overlap and analysis', async t => {
  const advance = useClock(t);
  const first = { phase: 'capturing', run_id: uuid(11), config_id: '7', trigger_source: 'MANUAL' };
  const second = { ...first, run_id: uuid(12), config_id: '8', trigger_source: 'PLC' };
  let capture = { phase: 'idle', runs: [] };
  let analysis = { phase: 'idle' };
  await mount(h('section', { className: 'panel legacy-card control-panel' }, h(DevelopManualRecorder, {
    configs: [config, otherConfig], workorder: { barcode: '', product_model: '' }, available: true, analysisSupported: true,
  })), { invoke: async method => {
    if (method === 'develop.capture_status') {
      if (capture instanceof Error) throw capture;
      return capture;
    }
    if (method === 'develop.analysis_status') return analysis;
    return fail(method);
  } }, async doc => {
    const css = doc.createElement('style');
    css.textContent = readFileSync(path.resolve(__dirname, '../src/styles.css'), 'utf8');
    doc.head.append(css);
    const panel = doc.querySelector('.control-panel');
    const slot = panel.querySelector('.develop-task-selector');
    const feedback = panel.querySelector('.develop-control-feedback');
    assert.ok(slot, 'idle must reserve the task selector');
    assert.ok(feedback, 'idle must reserve feedback');
    const select = slot.querySelector('select');
    const computed = el => window.getComputedStyle(el);
    assert.equal(computed(slot).height, '28px');
    assert.equal(computed(slot).marginTop, '6px');
    assert.equal(computed(feedback).height, '20px');
    assert.equal(computed(feedback).lineHeight, '20px');
    assert.equal(computed(feedback).whiteSpace, 'nowrap');
    assert.equal(computed(feedback).textOverflow, 'ellipsis');
    assert.equal(computed(panel.querySelector('.panel-heading')).flexWrap, 'nowrap');
    function check(badge) {
      assert.equal(panel.querySelector('.develop-task-selector'), slot);
      assert.equal(panel.querySelector('.develop-control-feedback'), feedback);
      assert.equal(panel.querySelectorAll('.control-buttons').length, 1);
      assert.deepEqual([...panel.querySelectorAll('.control-buttons button')].map(el => el.textContent.trim()), ['▷ 开始测试', '□ 停止测试']);
      assert.equal(panel.querySelector('.panel-heading [role="status"]').textContent.trim(), badge);
    }
    check('待录音');
    assert.equal(select.disabled, true);
    assert.equal(select.options[0].textContent, '仅单工位运行');
    assert.equal(feedback.hasAttribute('role'), false);
    capture = { ...first, runs: [first] };
    await advance(500);
    check('录音中');
    assert.equal(select.disabled, true);
    assert.match(select.options[0].textContent, /一号工位/);
    capture = { ...second, runs: [first, second] };
    await advance(150);
    check('录音中');
    assert.equal(select.disabled, false);
    assert.deepEqual([...select.options].map(el => el.value), [first.run_id, second.run_id]);
    await field(select, first.run_id);
    assert.equal(button(panel, '□ 停止测试').disabled, false, 'manual run can be stopped');
    capture = { ...first, phase: 'saving', runs: [] };
    await advance(150);
    check('同步并校验录音');
    capture = { ...capture, phase: 'saved', audio_id: uuid(111), durable_frames: 24000 };
    await advance(150);
    check('录音已保存，待分析');
    assert.equal(panel.querySelector('.develop-capture-recovery'), null);
    analysis = { phase: 'running', run_id: first.run_id, audio_id: capture.audio_id, attempt_id: uuid(211) };
    await advance(500);
    check('分析中');
    analysis = { ...analysis, phase: 'saving' };
    await advance(120);
    check('保存分析结果');
    analysis = { ...analysis, phase: 'succeeded' };
    await advance(120);
    check('分析已保存');
    capture = { ...capture, volatile_recovery_path: 'C:\\recovery.wav', detail: '录音诊断信息' };
    await advance(500);
    assert.equal(feedback.getAttribute('role'), 'status');
    assert.match(feedback.title, /录音诊断信息.*recovery\.wav/);
    assert.match(feedback.textContent, /已写入诊断恢复副本/);
    capture = new Error('录音状态读取失败');
    await advance(500);
    check('分析已保存');
    assert.equal(feedback.getAttribute('role'), 'alert');
    assert.match(feedback.title, /录音状态读取失败/);
    assert.equal(panel.querySelector('.develop-capture-recovery'), null);
    capture = { ...first, phase: 'failed', durable_frames: 100, detail: '仅有部分录音', runs: [] };
    await advance(500);
    check('录音未完成');
    assert.ok(panel.querySelector('.develop-capture-recovery'), 'partial capture still has recovery tools');
  });
});

const runCardCapabilities = { ...historicalCapabilities, develop_manual_recording: true,
  develop_record_analysis: true, develop_live_preview: true };
const live = (n, overrides) => ({ run_id: uuid(n), config_id: '7', trigger_source: 'MANUAL', phase: 'capturing',
  workorder: { sn: `SN-${n}`, model: `M-${n}` }, target_frames: 10, durable_frames: 5,
  live_metrics: { source_channel: 0, spl: { status: 'measured', weighting: 'A', level_db: 72.4, end_frame: '5' },
    loudness: { status: 'measured', value: 1.25, unit: 'sone', end_frame: '5' } }, ...overrides });
const captureList = (...runs) => ({ ...(runs.at(-1) ?? { phase: 'idle' }), runs });
const runIds = doc => [...doc.querySelectorAll('.develop-run-list .develop-run-select')]
  .map(node => node.getAttribute('aria-label').slice('选择运行 '.length));
const card = (doc, id) => doc.querySelector(`[aria-label="选择运行 ${id}"]`)?.closest('article');
const stop = doc => button(doc, '□ 停止测试');
const follow = doc => button(doc, '跟随最新');
const resolve = (deferred, value) => act(async () => deferred.resolve(value));
const enterBarcode = async (doc, value) => {
  const input = doc.querySelector('[placeholder="请输入条码"]');
  doc.querySelector('.develop-workorder-disclosure').open = true;
  await act(async () => input.focus());
  await field(input, value);
  return input;
};
const scan = async (doc, value) => {
  const input = await enterBarcode(doc, value);
  await act(async () => input.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })));
};

for (const trigger of ['manual', 'scanner']) {
  test(`run cards show three consecutive ${trigger} intents and receipts without capture polls or history`, async t => {
    const advance = useClock(t);
    const firstHistory = Promise.withResolvers();
    const withheldPoll = Promise.withResolvers();
    const requests = [];
    const previewCalls = [];
    let reads = 0;
    let historyReads = 0;
    await mount(h(App), { invoke: appBackend({ ...runCardCapabilities, develop_scan_trigger: true }, (method, params) => {
      if (method === 'develop.capture_status') return ++reads === 1 ? captureList() : withheldPoll.promise;
      if (method === 'develop.analysis_status') return { phase: 'idle' };
      if (method === 'runs.history') { historyReads++; return firstHistory.promise; }
      if (method === 'develop.live_preview') {
        previewCalls.push(params.run_id);
        return { phase: 'ended', run_id: params.run_id, config_id: '7' };
      }
      if (method === (trigger === 'manual' ? 'develop.capture_start' : 'develop.capture_scan')) {
        const reply = Promise.withResolvers();
        requests.push({ reply, params });
        return reply.promise;
      }
      return fail(method);
    }) }, async doc => {
      await login(doc);
      const start = () => button(doc, '▷ 开始测试');
      for (let n = 1; n <= 3; n++) {
        if (trigger === 'manual') {
          await click(start());
          await click(start());
        } else {
          await scan(doc, `SN-${n}`);
          await scan(doc, `SN-${n}`);
        }
        assert.equal(requests.length, n, 'only one receipt request in flight');
        const [intent, ...olderIds] = runIds(doc);
        assert.match(intent ?? '', /^pending:/);
        assert.deepEqual(olderIds, Array.from({ length: n - 1 }, (_, i) => uuid(n - 1 - i)));
        assert.match(card(doc, intent).textContent, /正在提交录音.*实时声压级.*实时响度/);
        assert.match(doc.querySelector('.legacy-dashboard').textContent, /正在提交录音/);
        if (trigger === 'scanner') assert.match(card(doc, intent).textContent, new RegExp(`SN-${n}`));
        const receipt = trigger === 'manual'
          ? captureList(...Array.from({ length: n }, (_, i) => live(i + 1, { phase: 'saved', audio_id: uuid(100 + i) })))
          : { run_id: uuid(n) };
        await resolve(requests.at(-1).reply, receipt);
        assert.deepEqual(runIds(doc), [uuid(n), ...olderIds], 'receipt atomically replaces the intent');
        await advance(120);
      }
      assert.ok(reads > 1, 'the woken capture poll is still withheld');
      assert.ok(historyReads > 0);
      await resolve(firstHistory, history([]));
      assert.deepEqual(runIds(doc), [uuid(3), uuid(2), uuid(1)]);
      assert.doesNotMatch(doc.body.textContent, /本批没有运行记录/);
      assert.deepEqual(previewCalls, [], 'preparing, saved and synthetic runs never mount preview');
    });
  });
}

for (const outcome of ['receipt', 'rejection']) {
  test(`run cards transfer or clear a pinned scanner intent on ${outcome}`, async t => {
    const advance = useClock(t);
    const receipt = Promise.withResolvers();
    const previews = [];
    const stops = [];
    const manual = live(2);
    const scanned = live(1, { trigger_source: 'SCANNER', workorder: null });
    let analysis = { phase: 'idle' };
    let polls = 0;
    const poll = Promise.withResolvers();
    await mount(h(App), { invoke: appBackend({ ...runCardCapabilities, develop_scan_trigger: true }, (method, params) => {
      if (method === 'develop.capture_status') return ++polls === 1 ? captureList() : poll.promise;
      if (method === 'develop.analysis_status') return analysis;
      if (method === 'runs.history') return history([]);
      if (method === 'develop.capture_scan') return receipt.promise;
      if (method === 'develop.capture_start') return captureList(scanned, manual);
      if (method === 'develop.capture_stop') { stops.push(params.run_id); return { ...scanned, runs: [scanned, manual] }; }
      if (method === 'develop.live_preview') {
        previews.push(params.run_id);
        return { phase: 'ended', run_id: params.run_id, config_id: '7' };
      }
      return fail(method);
    }) }, async doc => {
      await login(doc);
      await scan(doc, 'WAITING-SCAN');
      const [intent] = runIds(doc);
      await click(button(doc, '▷ 开始测试'));
      assert.deepEqual(runIds(doc), [uuid(2), intent], 'a later receipt does not duplicate the pending scanner run');
      await choose(doc, { run_id: intent });
      assert.match(doc.querySelector('.legacy-dashboard').textContent, /WAITING-SCAN/);
      assert.equal(follow(doc).getAttribute('aria-pressed'), 'false');
      assert.equal(stop(doc).disabled, true);
      assert.deepEqual(previews, [uuid(2)]);
      if (outcome === 'receipt') {
        await resolve(receipt, scanned);
        assert.deepEqual(runIds(doc), [uuid(2), uuid(1)]);
        assert.equal(previews.at(-1), uuid(1));
        assert.equal(card(doc, uuid(1)).querySelector('button').getAttribute('aria-pressed'), 'true');
        assert.match(card(doc, uuid(1)).textContent, /WAITING-SCAN/);
        await click(stop(doc));
        assert.deepEqual(stops, [uuid(1)]);
        analysis = { phase: 'running', run_id: uuid(1), audio_id: uuid(101), attempt_id: uuid(201) };
        await advance(500);
        assert.match(doc.querySelector('.develop-live-status').textContent, /分析中/);
        assert.equal(stop(doc).disabled, true, 'analyzing must be non-stoppable even while the capture snapshot is stale');
      } else {
        await act(async () => receipt.reject(new Error('扫码未提交')));
        assert.deepEqual(runIds(doc), [uuid(2)]);
        assert.match(doc.querySelector('.develop-workorder-fields').textContent, /扫码未提交/);
        assert.equal(stop(doc).disabled, false, 'the rejected temp key no longer pins the controls');
        assert.equal(follow(doc).getAttribute('aria-pressed'), 'false');
        assert.equal(doc.querySelector('.develop-live-status'), null);
      }
    });
  });
}

for (const [label, reply, message] of [
  ['empty history', history([]), /本批没有运行记录/],
  ['database_missing', missing, /未找到运行数据库/],
]) {
  test(`run cards do not settle on ${label} read before a preflight failure`, async t => {
    useClock(t);
    const beforeFailure = Promise.withResolvers();
    const afterFailure = Promise.withResolvers();
    let reads = 0;
    const failure = live(1, { phase: 'failed', live_metrics: null });
    await mount(h(App), { invoke: appBackend({ ...runCardCapabilities, develop_record_analysis: false }, method => {
      if (method === 'develop.capture_status') return captureList();
      if (method === 'develop.capture_start') return captureList(failure);
      if (method === 'runs.history') return ++reads === 1 ? beforeFailure.promise : afterFailure.promise;
      return fail(method);
    }) }, async doc => {
      await login(doc);
      await click(button(doc, '▷ 开始测试'));
      assert.deepEqual(runIds(doc), [uuid(1)]);
      await resolve(beforeFailure, reply);
      assert.equal(reads, 2, 'the queued page-1 read starts only after the stale read finishes');
      assert.deepEqual(runIds(doc), [uuid(1)]);
      await resolve(afterFailure, reply);
      assert.deepEqual(runIds(doc), []);
      assert.match(doc.querySelector('.develop-run-history').textContent, message);
    });
  });
}

test('run cards keep insertion order for three PLC runs while the factory reports only the newest station run', async t => {
  const advance = useClock(t);
  let capture = captureList();
  let station;
  await mount(h(App), { invoke: appBackend({ ...runCardCapabilities, develop_factory: true }, (method, params) => {
    if (method === 'develop.capture_status') return capture;
    if (method === 'develop.analysis_status') return { phase: 'idle' };
    if (method === 'develop.factory_status') return station ? { phase: 'armed', arm_id: 'arm', can_disarm: true, can_local_capture: true, stations: [station] }
      : { phase: 'idle', arm_id: null, can_disarm: false, stations: [] };
    if (method === 'develop.capture_start') return live(4);
    if (method === 'develop.live_preview') return { phase: 'ended', run_id: params.run_id, config_id: '7' };
    if (method === 'runs.history') return history([]);
    return fail(method);
  }) }, async (doc, _render, poll) => {
    await login(doc);
    const plc = (n, overrides) => live(n, { trigger_source: 'PLC', ...overrides });
    station = { config_id: '7', plc_id: '1', phase: 'ready', run_id: uuid(3), run_phase: 'capturing',
      workorder: { sn: 'PLC-SN', model: 'PLC-M', torque: 7 } };
    await poll();
    assert.deepEqual(runIds(doc), [uuid(3)], 'station alone supplies a fallback card');
    const stationCard = card(doc, uuid(3));
    await click(button(doc, '▷ 开始测试'));
    assert.deepEqual(runIds(doc), [uuid(4), uuid(3)]);
    capture = captureList(plc(1), plc(2), plc(3, { workorder: null }), live(4));
    await advance(120);
    assert.deepEqual(runIds(doc), [uuid(4), uuid(3), uuid(2), uuid(1)], 'capture backfills older PLC runs without moving them above a newer start');
    assert.equal(card(doc, uuid(3)), stationCard, 'the station fallback is enriched, not replaced');
    assert.match(card(doc, uuid(3)).textContent, / · PLC-SN · 7\.00 N·m/);
    assert.doesNotMatch(card(doc, uuid(3)).textContent, /配置：|SN：|型号|PLC-M/);
    assert.match(card(doc, uuid(2)).textContent, /录音中.*50%.*实时声压级72\.40 dB SPL.*实时响度1\.25 sone/);
    assert.match(card(doc, uuid(2)).querySelector('dd').title, /A/);
    capture = captureList(plc(1), plc(2), plc(3, { phase: 'saved', live_metrics: null }), live(4));
    await advance(150);
    station = { ...station, run_phase: 'analyzing' };
    await poll();
    assert.match(card(doc, uuid(3)).textContent, /分析中.*72\.40 dB SPL.*1\.25 sone/);
    assert.match(card(doc, uuid(2)).textContent, /录音中/, 'a station phase only enriches the corresponding run');
    capture = captureList(...capture.runs.slice(0, -1), plc(5), live(4), plc(6));
    await advance(150);
    assert.deepEqual(runIds(doc), [uuid(6), uuid(4), uuid(5), uuid(3), uuid(2), uuid(1)],
      'backfill between two known runs stays in their gap, while a new tail becomes the newest card');
  });
});

for (const withPending of [false, true]) {
  test(`run cards reconcile opposing factory station order ${withPending ? 'below a pending scan' : 'without a pending start'}`, async t => {
    const advance = useClock(t);
    const configs = [config, otherConfig];
    const earlier = live(10, { phase: 'preparing' });
    const a = live(11, { config_id: '8', trigger_source: 'PLC', workorder: null });
    const b = live(12, { config_id: '7', trigger_source: 'PLC', workorder: null });
    const stations = [b, a].map(run => ({ config_id: run.config_id, plc_id: run.config_id,
      phase: 'ready', run_id: run.run_id, run_phase: 'capturing',
      workorder: { sn: `PLC-${run.config_id}`, model: `M-${run.config_id}`, torque: Number(run.config_id) },
    }));
    let factory = { phase: 'idle', arm_id: null, can_disarm: false, stations: [] };
    let capture = captureList(earlier);
    const owner = {};
    const scanReceipt = Promise.withResolvers();
    const status = { database: { ready: true, schema: 'develop' }, recording: { phase: 'idle' },
      capabilities: { ...runCardCapabilities, develop_scan_trigger: true } };
    function View({ selectedConfigs }) {
      const developFactory = useDevelopFactory(owner, true);
      const [workorder, setWorkorder] = useState({ barcode: '', product_model: '' });
      return h(TestPage, { status, selectedConfigs, developFactory, workorder, setWorkorder });
    }
    await mount(h(View, { selectedConfigs: withPending ? [config] : configs }), { invoke: async (method, params) => {
      if (method === 'develop.capture_status') return capture;
      if (method === 'develop.factory_status') return factory;
      if (method === 'develop.capture_scan') return scanReceipt.promise;
      if (method === 'develop.analysis_status') return { phase: 'idle' };
      if (method === 'develop.live_preview') return { phase: 'ended', ...params };
      if (method === 'runs.history') return history([]);
      return fail(method);
    } }, async (doc, render, poll) => {
      factory = { phase: 'armed', arm_id: 'arm', can_disarm: true, can_local_capture: true, stations };
      await poll();
      const prefix = [];
      if (withPending) {
        await scan(doc, 'WAITING-SCAN');
        const [intent] = runIds(doc);
        assert.match(intent, /^pending:/);
        prefix.push(intent);
        // Scanner admission requires one selection. Show both stations before the capture poll.
        await render(h(View, { selectedConfigs: configs }));
      }
      assert.deepEqual(runIds(doc), [...prefix, a.run_id, b.run_id, earlier.run_id], 'factory status alone gives provisional order');
      const aCard = card(doc, a.run_id);
      const bCard = card(doc, b.run_id);
      capture = captureList(earlier, a, b);
      await advance(150);
      assert.deepEqual(runIds(doc), [...prefix, b.run_id, a.run_id, earlier.run_id], 'capture insertion order replaces station order');
      assert.equal(card(doc, a.run_id), aCard);
      assert.equal(card(doc, b.run_id), bCard);
      assert.match(aCard.textContent, / · PLC-8 · 8\.00 N·m/);
      assert.match(bCard.textContent, / · PLC-7 · 7\.00 N·m/);
      assert.doesNotMatch(aCard.textContent, /M-8|型号/);
      assert.doesNotMatch(bCard.textContent, /M-7|型号/);
      await advance(150);
      assert.deepEqual(runIds(doc), [...prefix, b.run_id, a.run_id, earlier.run_id], 'capture-anchored order stays stable');
    });
  });
}

test('run cards retain retired saved runs, pin Stop to the exact run, and promote the settled pin after history readback', async t => {
  const advance = useClock(t);
  const previews = [];
  const historical = [];
  const stopCalls = [];
  const readback = Promise.withResolvers();
  const saved = live(2, { phase: 'saved', audio_id: uuid(102), live_metrics: null });
  const active = entry(2, { state: 'ACTIVE', sn: 'DB-SN', latest_successful_attempt: null, audio: null });
  const settled = entry(2, { summary_payload: { rows: [
    { item_key: 'spl_average', actual_display: '70.2 dB SPL' }, { item_key: 'loudness_average', actual_display: '2.5 phon' },
    { item_key: 'spl', actual_display: '80.1 dB SPL' }, { item_key: 'loudness', actual_display: '3.5 phon' },
  ] } });
  let capture = captureList(live(1), live(2), live(3));
  let analysis = { phase: 'idle' };
  let db = history([active, entry(9, { state: 'ACTIVE', latest_successful_attempt: null })]);
  let busyRead = 0;
  await mount(h(App), { invoke: appBackend(runCardCapabilities, (method, params) => {
    if (method === 'develop.capture_status') return capture;
    if (method === 'develop.analysis_status') return analysis;
    if (method === 'develop.capture_stop') { stopCalls.push(params.run_id); return capture; }
    if (method === 'develop.live_preview') {
      previews.push(params.run_id);
      return { phase: 'ended', run_id: params.run_id, config_id: '7' };
    }
    if (method === 'runs.history') {
      if (params.cursor) return history([older]);
      if (db === readback.promise && ++busyRead === 1) throw coded('BACKEND_BUSY', '正在读取');
      return db;
    }
    if (method === 'runs.historical_dashboard') { historical.push(params.run_id); return fixtureFor(params); }
    return fail(method);
  }) }, async doc => {
    await login(doc);
    assert.equal(runIds(doc).filter(id => id === uuid(2)).length, 1, 'ACTIVE row merges with its live card');
    assert.match(card(doc, uuid(9)).textContent, /在途记录 · 状态待核对.*实时声压级--.*实时响度--/);
    await choose(doc, active);
    assert.equal(follow(doc).getAttribute('aria-pressed'), 'false');
    assert.equal(previews.at(-1), uuid(2));
    assert.equal(stop(doc).disabled, false);
    capture = captureList(live(1), saved, live(3), live(4));
    await advance(150);
    assert.equal(previews.at(-1), uuid(2), 'new arrival does not take over a pin');
    assert.equal(stop(doc).disabled, true);
    capture = captureList(live(1), live(3), live(4));
    await advance(150);
    assert.equal(stop(doc).disabled, true, 'retired pin must not fall back to the newest capture');
    await click(stop(doc));
    assert.deepEqual(stopCalls, []);
    assert.match(card(doc, uuid(2)).textContent, /待分析.*72\.40 dB SPL.*1\.25 sone/);
    analysis = { phase: 'queued', run_id: uuid(2), audio_id: uuid(102), attempt_id: uuid(202) };
    await advance(500);
    assert.match(card(doc, uuid(2)).textContent, /等待分析.*72\.40 dB SPL/);
    db = readback.promise;
    analysis = { ...analysis, phase: 'succeeded' };
    await advance(120);
    await advance(120);
    assert.ok(busyRead >= 2);
    assert.match(card(doc, uuid(2)).textContent, /1\.25 sone/, 'keeps live values while history retries and is delayed');
    await resolve(readback, history([settled], cursor));
    assert.equal(runIds(doc).filter(id => id === uuid(2)).length, 1);
    assert.equal(card(doc, uuid(2)).querySelector('.develop-run-averages'), null);
    assert.match(card(doc, uuid(2)).textContent, /声压级70\.20 dB SPL.*响度2\.50 phon.*AI 分析.*第3段.*第4段/);
    assert.doesNotMatch(card(doc, uuid(2)).textContent, /平均声压级|平均响度|峰值声压级|峰值响度|频谱得分/);
    assert.ok(card(doc, uuid(2)).classList.contains('selected'));
    assert.equal(follow(doc).getAttribute('aria-pressed'), 'false');
    assert.equal(historical.at(-1), uuid(2));
    assert.ok(stage(doc));
    await click(button(doc, '下一批'));
    assert.deepEqual(runIds(doc), [older.run_id]);
    assert.equal(historical.at(-1), uuid(2), 'the promoted pin survives paging');
    await click(follow(doc));
    assert.equal(follow(doc).getAttribute('aria-pressed'), 'true');
    assert.equal(runIds(doc)[0], uuid(4), 'following jumps back to page 1');
    assert.equal(previews.at(-1), uuid(4));
    assert.equal(stop(doc).disabled, false);
  });
});

test('run cards reconcile vanished pre-terminal runs only after exact history verification and promote later analysis', async t => {
  const advance = useClock(t);
  const exact = new Map([1, 2, 4].map(n => [uuid(n), Promise.withResolvers()]));
  const pageOne = Promise.withResolvers();
  let capture = captureList(live(1, { phase: 'preparing' }), live(2, { phase: 'preparing' }),
    live(4, { phase: 'preparing', config_id: '8' }));
  let analysis = { phase: 'idle' };
  let analysisReads = 0;
  const exactCalls = [];
  let historyReads = 0;
  await mount(h(App), { invoke: appBackend(runCardCapabilities, (method, params) => {
    if (method === 'develop.capture_status') return capture;
    if (method === 'develop.analysis_status') { analysisReads++; return analysis; }
    if (method === 'develop.live_preview') return { phase: 'ended', run_id: uuid(3), config_id: '7' };
    if (method === 'runs.history') {
      if (params.run_id) { exactCalls.push(params); return exact.get(params.run_id).promise; }
      return ++historyReads === 1 ? history([]) : pageOne.promise;
    }
    return fail(method);
  }) }, async doc => {
    await login(doc);
    assert.deepEqual(runIds(doc), [uuid(2), uuid(1)]);
    const readsBefore = analysisReads;
    capture = captureList(live(3));
    await advance(150);
    assert.ok(analysisReads > readsBefore, 'disappearance wakes analysis immediately');
    assert.deepEqual(runIds(doc), [uuid(3), uuid(2), uuid(1)]);
    await resolve(pageOne, history([entry(9)], cursor));
    assert.deepEqual(exactCalls.map(({ config_ids, run_id, limit }) => ({ config_ids, run_id, limit })), [
      { config_ids: ['7'], run_id: uuid(1), limit: 1 }, { config_ids: ['7'], run_id: uuid(2), limit: 1 },
      { config_ids: ['8'], run_id: uuid(4), limit: 1 },
    ], 'exact reconciliation uses each run’s config, not the page filter');
    await resolve(exact.get(uuid(4)), history([]));
    assert.ok(card(doc, uuid(1)), 'page omission is not database absence');
    await resolve(exact.get(uuid(1)), history([]));
    assert.equal(card(doc, uuid(1)), undefined);
    await resolve(exact.get(uuid(2)), history([entry(2, { state: 'ACTIVE' })]));
    assert.ok(card(doc, uuid(2)), 'an off-page ACTIVE record stays visible');
    analysis = { phase: 'running', run_id: uuid(2), audio_id: uuid(102), attempt_id: uuid(202) };
    await advance(500);
    assert.match(card(doc, uuid(2)).textContent, /分析中/);
  });
});

test('run cards reconcile a vanished run on database_missing but not other unavailable history', async t => {
  const advance = useClock(t);
  const exactCalls = [];
  const unavailable = { ...missing, reason: 'temporary_unavailable' };
  let page = history([]);
  let exact = unavailable;
  let capture = captureList(live(1, { phase: 'preparing' }));
  await mount(h(App), { invoke: appBackend({ ...runCardCapabilities, develop_record_analysis: false }, (method, params) => {
    if (method === 'develop.capture_status') return capture;
    if (method === 'runs.history') {
      if (!params.run_id) return page;
      exactCalls.push(params);
      return exact;
    }
    return fail(method);
  }) }, async doc => {
    await login(doc);
    page = unavailable;
    capture = captureList();
    await advance(150);
    assert.ok(card(doc, uuid(1)), 'an unavailable page is not evidence of absence');
    assert.deepEqual(exactCalls, []);
    page = missing;
    const refresh = () => click(button(doc.querySelector('.develop-run-history'), '刷新'));
    await refresh();
    assert.deepEqual(exactCalls, [{ config_ids: ['7'], run_id: uuid(1), limit: 1 }]);
    assert.ok(card(doc, uuid(1)), 'an unavailable exact lookup is not evidence of absence either');
    exact = missing;
    await refresh();
    assert.equal(exactCalls.length, 2);
    assert.equal(card(doc, uuid(1)), undefined);
    assert.match(doc.querySelector('.develop-run-history').textContent, /未找到运行数据库/);
  });
});

test('run cards hand failed analysis to the ACTIVE row and reopen only for a fresh analysis attempt', async t => {
  const advance = useClock(t);
  const failed = { phase: 'failed', run_id: uuid(1), audio_id: uuid(101), attempt_id: uuid(201) };
  const retry = { ...failed, phase: 'queued', attempt_id: uuid(202) };
  const failedReadback = Promise.withResolvers();
  const active = entry(1, { state: 'ACTIVE', latest_successful_attempt: null, audio: null });
  const saved = live(1, { phase: 'saved', audio_id: uuid(101), live_metrics: null });
  let capture = captureList(live(1), live(2));
  let analysis = { phase: 'idle' };
  let db = history([active]);
  await mount(h(App), { invoke: appBackend(runCardCapabilities, (method, params) => {
    if (method === 'develop.capture_status') return capture;
    if (method === 'develop.analysis_status') return analysis;
    if (method === 'runs.history') return db;
    if (method === 'develop.live_preview') return { phase: 'ended', run_id: params.run_id, config_id: '7' };
    return fail(method);
  }) }, async doc => {
    await login(doc);
    await choose(doc, active);
    capture = captureList(saved, live(2));
    await advance(150);
    capture = captureList(live(2));
    await advance(150);
    db = failedReadback.promise;
    analysis = failed;
    await advance(500);
    assert.match(card(doc, uuid(1)).textContent, /等待历史结果/);
    db = history([active]);
    await resolve(failedReadback, db);
    assert.match(card(doc, uuid(1)).textContent, /在途记录 · 状态待核对/);
    assert.equal(stop(doc).disabled, false, 'an ACTIVE row cannot inherit the dead live pin');
    assert.equal(follow(doc).getAttribute('aria-pressed'), 'false');
    capture = captureList(saved, live(2));
    await advance(500);
    assert.match(card(doc, uuid(1)).textContent, /在途记录 · 状态待核对/, 'old capture and terminal job do not reopen the placeholder');
    capture = captureList(live(2));
    analysis = { ...failed, phase: 'running' };
    await advance(500);
    assert.match(card(doc, uuid(1)).textContent, /在途记录 · 状态待核对/, 'a replay of the same attempt does not reopen it');
    analysis = { ...retry, jobs: [failed, retry] };
    await advance(500);
    assert.deepEqual(runIds(doc), [uuid(2), uuid(1)], 'a retry restores the run at its original position without duplicating the DB row');
    assert.match(card(doc, uuid(1)).textContent, /等待分析.*72\.40 dB SPL/);
    db = history([entry(1, { state: 'FAILED' })]);
    analysis = { ...retry, phase: 'failed', jobs: [failed, { ...retry, phase: 'failed' }] };
    await advance(120);
    assert.match(card(doc, uuid(1)).textContent, /运行失败/);
    analysis = { phase: 'running', run_id: uuid(1), audio_id: uuid(101), attempt_id: uuid(203) };
    await advance(500);
    // A settled result must not re-create a placeholder in the session. Switch
    // to an empty history page to make any incorrectly restored live card visible.
    db = history([]);
    await click(button(doc.querySelector('.develop-run-history'), '刷新'));
    assert.deepEqual(runIds(doc), [uuid(2)]);
  });
});

test('run cards read back a completed retry that follows an archived failed attempt', async t => {
  const advance = useClock(t);
  const saved = live(1, { phase: 'saved', audio_id: uuid(101) });
  const failed = { phase: 'failed', run_id: saved.run_id, audio_id: saved.audio_id, attempt_id: uuid(201) };
  const succeeded = { ...failed, phase: 'succeeded', attempt_id: uuid(202) };
  const active = entry(1, { state: 'ACTIVE', latest_successful_attempt: null, audio: null });
  const settled = entry(1, { latest_successful_attempt: { attempt_id: succeeded.attempt_id, audio_matches_run: true } });
  const retryReadback = Promise.withResolvers();
  let analysis = { phase: 'idle' };
  let db = history([active]);
  let reads = 0;
  await mount(h(App), { invoke: appBackend({ ...runCardCapabilities, develop_historical_dashboard: false }, method => {
    if (method === 'develop.capture_status') return captureList(saved);
    if (method === 'develop.analysis_status') return analysis;
    if (method === 'runs.history') { reads++; return db; }
    return fail(method);
  }) }, async doc => {
    await login(doc);
    assert.match(card(doc, saved.run_id).textContent, /待分析/);
    analysis = failed;
    await advance(500);
    assert.match(card(doc, saved.run_id).textContent, /在途记录 · 状态待核对/);
    const readsBeforeRetry = reads;
    db = retryReadback.promise;
    analysis = { ...succeeded, jobs: [failed, succeeded] };
    await advance(500);
    assert.equal(reads, readsBeforeRetry + 1, 'a retry that finished between polls triggers a history read');
    assert.match(card(doc, saved.run_id).textContent, /在途记录 · 状态待核对/, 'an archived retry does not reopen the placeholder');
    assert.equal(doc.querySelector('.control-panel .status-badge').textContent, '分析已保存');
    db = history([settled]);
    await resolve(retryReadback, db);
    assert.deepEqual(runIds(doc), [saved.run_id]);
    assert.match(card(doc, saved.run_id).textContent, /通过.*声压级/);
    assert.doesNotMatch(card(doc, saved.run_id).textContent, /平均声压级/);
    await advance(500);
    assert.equal(reads, readsBeforeRetry + 1, 'repeated archive entries do not trigger another history read');
    assert.equal(doc.querySelector('.control-panel .status-badge').textContent, '分析已保存');
  });
});

for (const topLevel of [true, false]) {
  test(`recorder displays a successful retry first seen with an older failure ${topLevel ? 'using backend focus' : 'using FIFO order'}`, async t => {
    const advance = useClock(t);
    const saved = live(1, { phase: 'saved', audio_id: uuid(101) });
    const failed = { phase: 'failed', run_id: saved.run_id, audio_id: saved.audio_id, attempt_id: uuid(201) };
    const succeeded = { ...failed, phase: 'succeeded', attempt_id: uuid(202) };
    const analysis = { ...(topLevel ? succeeded : { phase: 'idle' }), jobs: [failed, succeeded] };
    let polls = 0;
    await mount(h(DevelopManualRecorder, { configs: [config], workorder: {}, available: true, analysisSupported: true }), {
      invoke: async method => {
        if (method === 'develop.capture_status') return captureList(saved);
        if (method === 'develop.analysis_status') { polls++; return analysis; }
        return fail(method);
      },
    }, async doc => {
      const badge = doc.querySelector('.status-badge');
      assert.equal(badge.textContent, '分析已保存');
      const initialPolls = polls;
      await advance(500);
      assert.ok(polls > initialPolls);
      assert.equal(badge.textContent, '分析已保存', 'seen archive entries must not change the selected retry');
    });
  });
}

test('recorder observes every terminal attempt once even when display selects a different job', async t => {
  const advance = useClock(t);
  const saved = live(1, { phase: 'saved', audio_id: uuid(101) });
  const failed = { phase: 'failed', run_id: saved.run_id, audio_id: saved.audio_id, attempt_id: uuid(201) };
  const succeeded = { ...failed, phase: 'succeeded', attempt_id: uuid(202) };
  const running = { ...failed, phase: 'running', attempt_id: uuid(203) };
  let analysis = { phase: 'idle' };
  const terminalPhases = [];
  await mount(h(DevelopManualRecorder, { configs: [config], workorder: {}, available: true, analysisSupported: true,
    onTerminalObservation: ({ phase }) => { if (phase !== 'saved') terminalPhases.push(phase); },
  }), { invoke: async method => {
    if (method === 'develop.capture_status') return captureList(saved);
    if (method === 'develop.analysis_status') return analysis;
    return fail(method);
  } }, async doc => {
    analysis = { ...running, jobs: [failed, failed, succeeded, running] };
    await advance(500);
    assert.equal(doc.querySelector('.status-badge').textContent, '分析中');
    assert.deepEqual(terminalPhases, ['failed', 'succeeded']);
    const completed = { ...running, phase: 'no_result' };
    analysis = { ...completed, jobs: [failed, succeeded, completed] };
    await advance(120);
    assert.equal(doc.querySelector('.status-badge').textContent, '分析未形成判定');
    assert.deepEqual(terminalPhases, ['failed', 'succeeded', 'no_result'], 'a lifecycle settlement only notifies once');
    await advance(500);
    assert.deepEqual(terminalPhases, ['failed', 'succeeded', 'no_result']);
  });
});

test('run cards release only the confirmed-missing pin and let the recorder stop a different selected task', async t => {
  const advance = useClock(t);
  const exactPinned = Promise.withResolvers();
  const exactOther = Promise.withResolvers();
  const stops = [];
  const a = live(1, { phase: 'preparing' });
  const b = live(2);
  const c = live(3);
  const other = live(4, { phase: 'preparing' });
  let capture = captureList(a, b, c, other);
  await mount(h(App), { invoke: appBackend({ ...runCardCapabilities, develop_record_analysis: false }, (method, params) => {
    if (method === 'develop.capture_status') return capture;
    if (method === 'runs.history') {
      if (!params.run_id) return history([]);
      if (params.run_id === a.run_id) return exactPinned.promise;
      if (params.run_id === other.run_id) return exactOther.promise;
    }
    if (method === 'develop.live_preview') return { phase: 'ended', run_id: params.run_id, config_id: '7' };
    if (method === 'develop.capture_stop') {
      stops.push(params.run_id);
      return { ...b, runs: capture.runs };
    }
    return fail(method);
  }) }, async doc => {
    await login(doc);
    await choose(doc, a);
    capture = captureList(b, c);
    await advance(150);
    assert.equal(stop(doc).disabled, true, 'a pending exact lookup still protects the pinned run');
    await resolve(exactOther, history([]));
    assert.equal(card(doc, other.run_id), undefined);
    assert.equal(card(doc, a.run_id).querySelector('button').getAttribute('aria-pressed'), 'true');
    assert.equal(stop(doc).disabled, true, 'closing another run does not release the pin');
    await resolve(exactPinned, history([]));
    assert.equal(card(doc, a.run_id), undefined);
    assert.equal(follow(doc).getAttribute('aria-pressed'), 'false');
    const tasks = doc.querySelector('[aria-label="当前录音任务"]');
    await field(tasks, b.run_id);
    assert.equal(stop(doc).disabled, false, 'the exact missing run no longer pins the recorder');
    await click(stop(doc));
    assert.deepEqual(stops, [b.run_id]);
  });
});

for (const role of ['操作员', '工程师']) {
  test(`mounted App exposes scoped PLC controls for ${role} independently of navigation locks`, async () => {
    const armed = { phase: 'armed', arm_id: 'arm-7', can_disarm: true, stations: [{ config_id: '7', plc_id: '8', phase: 'ready' }] };
    const exportReply = Promise.withResolvers();
    const logoutReply = Promise.withResolvers();
    let snapshot = armed;
    let logoutReads = 0;
    const capabilities = { develop_factory: true, develop_run_archive: true, develop_run_audio_export: true };
    await mount(h(App), { invoke: appBackend(capabilities, (method, params) => {
      if (method === 'develop.factory_status') {
        if (!snapshot) throw new Error('PLC 状态读取失败');
        return snapshot;
      }
      if (method === 'auth.logout') { logoutReads++; return logoutReply.promise; }
      if (method === 'runs.archive') return history([head]);
      if (method === 'runs.historical_dashboard') return fixtureFor(params);
      return fail(method);
    }), exportDevelopRunAudio: () => exportReply.promise }, async (doc, _render, poll) => {
      await login(doc, role);
      const topbar = doc.querySelector('.legacy-topbar');
      const plcState = () => topbar.querySelector('[aria-label="PLC 监听状态"]').textContent;
      const recheck = () => byId(topbar, 'topbar-factory-recheck');
      assert.ok(disarm(topbar));
      assert.ok(disarm(topbar).parentElement === topbar.querySelector('[aria-label="PLC 监听状态"]').parentElement,
        'PLC actions are siblings of the status, not part of the status text');
      assert.equal(disarm(topbar).disabled, false);
      assert.equal(plcState(), 'PLC：已连接');
      assert.equal(doc.querySelector('.control-panel').querySelector('.factory-controls'), null);
      assert.equal(doc.querySelector('.control-panel').textContent.includes('断开连接'), false);
      if (role === '工程师') {
        await click(nav(doc, '配置'));
        const banner = byId(doc, 'config-factory-lock-banner');
        assert.ok(banner);
        assert.equal(button(banner, '断开连接').disabled, false);
        await click(byId(banner, 'config-goto-plc'));
        assert.equal(disarm(topbar), null);
        assert.equal(recheck(), null);
        assert.equal([...doc.querySelectorAll('button')].filter(el => el.textContent === '断开连接').length, 1);
        assert.ok(button(doc.querySelector('.develop-plc-page'), '断开连接'));
        await click(nav(doc, '测试'));
      }

      await click(nav(doc, '数据管理'));
      await click(button(doc, '查看分析结果'));
      assert.ok(doc.querySelector('[role="dialog"]'));
      assert.equal(nav(doc, '测试').disabled, true, 'open archive detail sets the config-dialog navigation lock');
      assert.equal(disarm(topbar).disabled, false);
      await click(button(doc.querySelector('[role="dialog"]'), '关闭'));
      await click(doc.querySelector('input[name="archive-run"]'));
      const exportButton = button(doc, '导出');
      assert.equal(exportButton.disabled, false);
      await click(exportButton);
      assert.equal(nav(doc, '测试').disabled, true, 'pending export disables navigation');
      assert.equal(disarm(topbar).disabled, false);
      snapshot = null;
      await poll();
      assert.equal(disarm(topbar).disabled, true, 'unconfirmed PLC cannot be disconnected');
      assert.equal(recheck().disabled, false, 'export must not disable status recheck');
      snapshot = armed;
      await click(recheck());
      assert.equal(disarm(topbar).disabled, false);
      await act(async () => exportReply.resolve({ ok: true, value: { cancelled: true } }));
      await click(nav(doc, '测试'));
      await click(button(topbar, '用户 ▾'));
      await click(button(topbar, '切换用户'));
      assert.equal(logoutReads, 1);
      assert.equal(disarm(topbar).disabled, true, 'logout disables PLC controls');
      snapshot = null;
      await poll();
      assert.equal(recheck().disabled, true);
      await act(async () => logoutReply.resolve({}));
    });
  });
}

for (const transition of ['available', 'configIds', 'cursor']) {
  test(`history drains the current request after a pending ${transition} scope transition`, async () => {
    const calls = [];
    const pending = Promise.withResolvers();
    const latest = entry(4, { config_id: transition === 'configIds' ? '8' : '7', manual_judgment_buttons_visible: true, manual_judgment_target_available: true });
    const pageCursor = { ...cursor, run_id: latest.run_id };
    const oldRequest = transition === 'cursor' ? 3 : 1;
    const view = (props = {}) => h(DevelopRunHistory, { configIds: ['7'], supported: true, available: true, manualJudgmentSupported: true, ...props });
    await mount(view(), { invoke: async (method, params) => {
      if (method === 'runs.manual_judgment_target') return { ...latest, manual_judgment_allowed: true,
        expected: { causal_revision: latest.causal_revision, manual_judgment_revision: null, latest_successful_attempt_id: latest.latest_successful_attempt.attempt_id } };
      assert.equal(method, 'runs.history');
      calls.push(params);
      if (transition === 'cursor' && calls.length === 1) return history([head, pinned], cursor);
      if (transition === 'cursor' && calls.length === 2) return history([older]);
      if (calls.length === oldRequest) return pending.promise;
      return history([latest], pageCursor);
    } }, async (doc, render) => {
      if (transition === 'available') {
        await render(view({ available: false }));
        await render(view());
      } else if (transition === 'configIds') {
        await render(view({ configIds: ['8'] }));
      } else {
        await choose(doc, pinned);
        await click(button(doc, '下一批'));
        assert.match(doc.querySelector('.develop-run-list').textContent, /SN-1/);
        const style = doc.createElement('style');
        style.textContent = readFileSync(path.resolve(__dirname, '../src/DevelopRunHistory.css'), 'utf8');
        doc.head.append(style);
        const list = doc.querySelector('.develop-run-list');
        const idleOpacity = window.getComputedStyle(list).opacity;
        await click(button(doc, '刷新'));
        assert.deepEqual(calls.at(-1).cursor, cursor);
        assert.equal(list.dataset.busy, 'true');
        assert.equal(window.getComputedStyle(list).opacity, idleOpacity, 'background refresh must not dim history cards');
        assert.doesNotMatch(window.getComputedStyle(list).transition, /opacity/);
        assert.equal(button(doc, '上一批').disabled, true);
        assert.equal(button(doc, '跟随最新').getAttribute('aria-pressed'), 'false');
        await click(button(doc, '跟随最新'));
      }
      assert.equal(calls.length, oldRequest, 'only one history read at a time');
      await act(async () => transition === 'configIds' ? pending.reject(new Error('旧配置读取失败')) : pending.resolve(history([older])));
      assert.equal(calls.length, oldRequest + 1, 'settlement must drain the latest queued scope');
      assert.equal(calls.at(-1).cursor, undefined);
      assert.deepEqual(calls.at(-1).config_ids, [latest.config_id]);
      assert.equal(doc.querySelector('.develop-run-list').dataset.busy, 'false');
      assert.doesNotMatch(doc.body.textContent, /SN-1|旧配置读取失败/);
      assert.equal(button(doc, '下一批').disabled, false);
      assert.equal(button(doc, '√ 合格').disabled, false);
    });
  });
}

for (const deletedRun of [pinned, older]) test(`archive deletion refreshes history and statistics with ${deletedRun === pinned ? 'a deleted' : 'an unrelated'} pin`, async t => {
  useClock(t);
  const historyReply = Promise.withResolvers(), statisticsReply = Promise.withResolvers();
  let deleted = false;
  const historyReads = [], statisticsReads = [], boardReads = [];
  const capabilities = { ...historicalCapabilities, develop_today_statistics: true, develop_run_archive: true, develop_run_delete: true };
  await mount(h(App), { invoke: appBackend(capabilities, (method, params) => {
    if (method === 'runs.history') {
      historyReads.push(params);
      return deleted ? historyReply.promise : params.cursor ? history([older]) : history([head, pinned], cursor);
    }
    if (method === 'test.today_statistics') {
      statisticsReads.push(deleted);
      return deleted ? statisticsReply.promise : { available: true, total: 3, ok: 3, ng: 0, abnormal: 0 };
    }
    if (method === 'runs.historical_dashboard') { boardReads.push(params.run_id); return fixtureFor(params); }
    if (method === 'runs.archive') return history(deleted ? [] : [deletedRun]);
    if (method === 'runs.archive_delete') {
      assert.deepEqual(params.run_ids, [deletedRun.run_id]);
      deleted = true;
      return { deleted_run_ids: [deletedRun.run_id], partial_run_ids: [], rejected_run_ids: [], not_found_run_ids: [],
        unattempted_run_ids: [], restart_required: false, items: [] };
    }
    return fail(method);
  }) }, async doc => {
    await login(doc);
    await choose(doc, pinned);
    await click(button(doc, '下一批'));
    assert.ok(stage(doc));
    assert.equal(boardReads.at(-1), pinned.run_id);
    await click(nav(doc, '数据管理'));
    await click(button(doc, '删除'));
    await click(button(doc.querySelector('[role="dialog"]'), '确认永久删除'));
    assert.match(doc.body.textContent, /已删除 1 条运行记录/);
    const beforeReturn = [historyReads.length, statisticsReads.length];
    await click(nav(doc, '测试'));
    const pinSurvives = deletedRun !== pinned;
    assert.equal(Boolean(stage(doc)), pinSurvives, 'only the deleted pin is cleared before history refresh finishes');
    assert.ok(!doc.querySelector('.develop-run-card'), 'old cached page is not restored');
    assert.equal(historyReads.length, beforeReturn[0] + 1);
    assert.equal(historyReads.at(-1).cursor, undefined);
    assert.equal(statisticsReads.length, beforeReturn[1] + 1);
    await act(async () => {
      historyReply.resolve(history([head]));
      statisticsReply.resolve({ available: true, total: 2, ok: 2, ng: 0, abnormal: 0 });
    });
    assert.match(doc.querySelector('.legacy-statistics').textContent, /今日总测试数：2/);
    assert.equal(Boolean(stage(doc)), pinSurvives, 'refresh must not select a different dashboard');
    assert.equal(button(doc, '跟随最新').getAttribute('aria-pressed'), 'false');
    assert.deepEqual(boardReads, [head.run_id, pinned.run_id]);
  });
});

async function withOffPagePin(run, onExact) {
  const dashboardReply = Promise.withResolvers();
  const boardReads = [], exactReads = [];
  await mount(h(App), { invoke: appBackend(historicalCapabilities, (method, params) => {
    if (method === 'runs.history') {
      if (params.run_id) { exactReads.push(params); return onExact?.() ?? fail('unexpected exact run lookup'); }
      return params.cursor ? history([older]) : history([head, pinned], cursor);
    }
    if (method === 'runs.historical_dashboard') {
      boardReads.push(params);
      if (params.run_id === pinned.run_id && params.expected.causal_revision === pinned.causal_revision) return dashboardReply.promise;
      return fixtureFor(params);
    }
    return fail(method);
  }) }, async doc => {
    await login(doc);
    await choose(doc, pinned);
    await click(button(doc, '下一批'));
    assert.match(doc.querySelector('.develop-run-list').textContent, /SN-1/);
    assert.ok(stage(doc), 'the pin remains open when it is off the current page');
    assert.equal(boardReads.at(-1).run_id, pinned.run_id);
    await run({ doc, boardReads, exactReads, dashboardReply });
  });
}

for (const [name, error] of [
  ['message-only', new Error('所选运行记录不存在或已删除')],
  ['structured code', coded('RUN_HISTORY_DASHBOARD_NOT_FOUND', '没有这条记录')],
]) {
  test(`missing dashboard (${name}) clears only the failed pin`, async t => {
    useClock(t);
    await withOffPagePin(async ({ doc, dashboardReply, exactReads }) => {
      await act(async () => dashboardReply.reject(error));
      assert.ok(!stage(doc), 'missing run must clear the pin');
      assert.deepEqual(exactReads, []);
    });
  });
}

const newer = { ...pinned, causal_revision: '13', latest_successful_attempt: { ...pinned.latest_successful_attempt, attempt_id: uuid(202) } };
const exactRequest = { config_ids: ['7'], run_id: pinned.run_id, limit: 1 };

test('revision mismatch promotes the exact off-page revision and reads the new dashboard once', async t => {
  useClock(t);
  const lookup = Promise.withResolvers();
  await withOffPagePin(async ({ doc, boardReads, exactReads, dashboardReply }) => {
    await act(async () => dashboardReply.reject(stale()));
    assert.ok(stage(doc), 'pin stays open while lookup is pending');
    assert.deepEqual(exactReads, [exactRequest]);
    assert.equal(boardReads.filter(read => read.run_id === pinned.run_id).length, 1);
    await act(async () => lookup.resolve(history([newer])));
    assert.deepEqual(boardReads.filter(read => read.run_id === pinned.run_id).map(read => read.expected.causal_revision), ['11', '13']);
    assert.equal(stage(doc).querySelector('[role="alert"]'), null);
    assert.equal(stage(doc).dataset.loading, 'false');
    assert.match(doc.querySelector('.develop-run-list').textContent, /SN-1/);
  }, () => lookup.promise);
});

for (const [name, entries] of [['confirmed absence', []], ['unrecoverable identical revision', [pinned]]]) {
  test(`exact lookup clears the pin after ${name}`, async t => {
    useClock(t);
    await withOffPagePin(async ({ doc, exactReads, dashboardReply }) => {
      await act(async () => dashboardReply.reject(stale()));
      assert.deepEqual(exactReads, [exactRequest]);
      assert.ok(!stage(doc), 'unrecoverable pin must close');
    }, () => history(entries));
  });
}

test('exact lookup BACKEND_BUSY exhaustion preserves the pin and retry can recover it', async t => {
  const advance = useClock(t);
  let busy = true;
  await withOffPagePin(async ({ doc, boardReads, exactReads, dashboardReply }) => {
    await act(async () => dashboardReply.reject(stale()));
    for (const ms of [75, 150, 225]) await advance(ms);
    assert.deepEqual(exactReads, Array.from({ length: 4 }, () => exactRequest));
    assert.match(stage(doc).querySelector('[role="alert"]').textContent, /同时进行的后台查询过多/);
    const retry = button(stage(doc), '重新读取');
    assert.equal(retry.disabled, false);
    busy = false;
    // Re-reading the stale dashboard must allow a new exact lookup for the same key.
    await click(retry);
    assert.equal(exactReads.length, 5);
    assert.deepEqual(boardReads.filter(read => read.run_id === pinned.run_id).map(read => read.expected.causal_revision), ['11', '11', '13']);
    assert.equal(stage(doc).querySelector('[role="alert"]'), null);
  }, () => {
    if (busy) throw new Error('同时进行的后台查询过多，请稍后再试');
    return history([newer]);
  });
});

test('unavailable exact lookup is retryable and does not clear the pin', async t => {
  useClock(t);
  await withOffPagePin(async ({ doc, exactReads, dashboardReply }) => {
    await act(async () => dashboardReply.reject(stale()));
    assert.deepEqual(exactReads, [exactRequest]);
    assert.match(stage(doc).querySelector('[role="alert"]').textContent, /未找到运行数据库/);
    assert.equal(button(stage(doc), '重新读取').disabled, false);
  }, () => missing);
});

test('unchanged off-page pin stays open when paging back and forth', async t => {
  useClock(t);
  await withOffPagePin(async ({ doc, boardReads, exactReads, dashboardReply }) => {
    await act(async () => dashboardReply.resolve(fixtureFor(boardReads.at(-1))));
    const original = stage(doc);
    assert.equal(original.dataset.loading, 'false');
    await click(button(doc, '上一批'));
    await click(button(doc, '下一批'));
    assert.ok(stage(doc) === original, 'preserve the mounted historical dashboard');
    assert.equal(stage(doc).dataset.loading, 'false');
    assert.deepEqual(boardReads.map(read => read.run_id), [head.run_id, pinned.run_id]);
    assert.deepEqual(exactReads, []);
  });
});
