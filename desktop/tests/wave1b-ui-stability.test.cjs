const assert = require('node:assert/strict');
const { readFileSync, realpathSync } = require('node:fs');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { JSDOM, VirtualConsole } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));
const { createRoot } = require(realpathSync.native(require.resolve('react-dom/client')));
const dashboard = require('./fixtures/develop-historical-dashboard.json');

let server, App, DevelopManualRecorder, DevelopRunHistory;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ default: App } = await server.ssrLoadModule('/src/App.tsx'));
  ({ DevelopManualRecorder } = await server.ssrLoadModule('/src/DevelopManualRecorder.tsx'));
  ({ DevelopRunHistory } = await server.ssrLoadModule('/src/DevelopRunHistory.tsx'));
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
  await field(doc.querySelector('[autocomplete="username"]'), '测试用户');
  await field(doc.querySelector('[autocomplete="current-password"]'), '密码');
  await act(async () => doc.querySelector('.login-card').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
}

function appBackend(capabilities, handle) {
  return async (method, params) => {
    if (method === 'system.status') return { database: { path: dbPath, ready: true, schema: 'develop' }, recording: { phase: 'idle' }, capabilities };
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'test.restore_config_selection') return { choices: [config], missing: [] };
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    if (method === 'config.get') return { config, channels: [], ai_binding: null };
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
      assert.equal(plcState(), 'PLC：产线待命中');
      assert.equal(doc.querySelector('.control-panel').querySelector('.factory-controls'), null);
      assert.equal(doc.querySelector('.control-panel').textContent.includes('断开检测连接'), false);
      if (role === '工程师') {
        await click(nav(doc, '配置'));
        const banner = byId(doc, 'config-factory-lock-banner');
        assert.ok(banner);
        assert.equal(button(banner, '断开检测连接').disabled, false);
        await click(byId(banner, 'config-goto-plc'));
        assert.equal(disarm(topbar), null);
        assert.equal(recheck(), null);
        assert.equal([...doc.querySelectorAll('button')].filter(el => el.textContent === '断开检测连接').length, 1);
        assert.ok(button(doc.querySelector('.develop-plc-page'), '断开检测连接'));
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
      return { deleted_run_ids: [deletedRun.run_id], partial_run_ids: [], rejected_run_ids: [], not_found_run_ids: [], items: [] };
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
