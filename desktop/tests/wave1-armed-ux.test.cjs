const assert = require('node:assert/strict');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { realpathSync } = require('node:fs');
// Match Vite's canonical drive-letter casing on Windows so React stays a singleton.
const react = realpathSync.native(require.resolve('react'));
const reactClient = realpathSync.native(require.resolve('react-dom/client'));
const React = require(react);
const { JSDOM } = require('jsdom');

const { act, createElement: h } = React;
let server, App, ConfigsPage, DevicesPage, DevelopPlcProductionControls, DevelopArchive, DevelopOfflineImport, DevelopPlcCommissioning, DevelopFactoryStatus, isWaitingForPlcFinish, useDevelopPlayback;

before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ default: App, ConfigsPage, DevicesPage } = await server.ssrLoadModule('/src/App.tsx'));
  ({ DevelopPlcProductionControls } = await server.ssrLoadModule('/src/DevelopPlcProductionControls.tsx'));
  ({ DevelopFactoryStatus, isWaitingForPlcFinish } = await server.ssrLoadModule('/src/developFactory.tsx'));
  ({ DevelopArchive } = await server.ssrLoadModule('/src/DevelopArchive.tsx'));
  ({ useDevelopPlayback } = await server.ssrLoadModule('/src/developPlayback.tsx'));
  ({ DevelopOfflineImport } = await server.ssrLoadModule('/src/DevelopOfflineImport.tsx'));
  ({ DevelopPlcCommissioning } = await server.ssrLoadModule('/src/DevelopPlcCommissioning.tsx'));
});
after(async () => { await server?.close(); });

async function mount(component, backend, check) {
  const { window } = new JSDOM('<div id="root"></div>', { url: 'http://localhost/', pretendToBeVisual: true });
  const { document } = window;
  const globals = { window, document, navigator: window.navigator, HTMLElement: window.HTMLElement,
    requestAnimationFrame: window.requestAnimationFrame.bind(window), IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [name, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
  }
  const { createRoot } = require(reactClient);
  const root = createRoot(document.querySelector('#root'));
  // Drive polling explicitly so transitions do not depend on wall-clock time.
  const timers = new Map();
  let timerId = 0;
  window.setInterval = callback => { timers.set(++timerId, callback); return timerId; };
  window.clearInterval = id => { timers.delete(id); };
  const timeouts = new Map();
  window.setTimeout = callback => { timeouts.set(++timerId, callback); return timerId; };
  window.clearTimeout = id => { timeouts.delete(id); };
  window.backend = { invoke: unexpected, onEvent: () => () => {}, ...backend };
  const render = element => act(async () => root.render(element));
  const tick = () => act(async () => { for (const callback of timers.values()) callback(); });
  const flushTimeouts = () => act(async () => {
    for (const [id, callback] of [...timeouts]) {
      if (timeouts.delete(id)) callback();
    }
  });
  try {
    await render(component);
    await check(document, render, tick, flushTimeouts);
  } finally {
    await act(async () => root.unmount());
    window.close();
    for (const name of Object.keys(globals)) {
      if (previous[name]) Object.defineProperty(globalThis, name, previous[name]);
      else delete globalThis[name];
    }
  }
}

function unexpected(method) { assert.fail(`unexpected RPC: ${method}`); }
const ok = value => ({ ok: true, value });
const control = (scope, text) => {
  const button = [...scope.querySelectorAll('button')].find(node => node.textContent.trim() === text);
  assert.ok(button, `missing button: ${text}`);
  return button;
};
const byId = (scope, id) => scope.querySelector(`[data-testid="${id}"]`);
const click = element => act(async () => { assert.ok(element, 'missing click target'); element.click(); });
const submit = form => act(async () => form.dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
const field = (element, value) => act(async () => {
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(element), 'value').set.call(element, value);
  element.dispatchEvent(new window.Event(element.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
});
const dialog = doc => doc.querySelector('[role="dialog"]');
const status = { database: { schema: 'develop', ready: true }, recording: { phase: 'idle' } };
const config = { config_id: '7', config_name: '样品配置', record_duration: 5, analysis_duration: 2,
  analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0, updated_time: null };
const configs = { configs: [config], total: 1, page: 1, page_size: 50 };
const detail = { config, channels: [], ai_binding: null };
const stopped = { phase: 'idle', arm_id: null, can_disarm: false, stations: [] };
const armed = { phase: 'armed', arm_id: 'arm-7', can_disarm: true,
  stations: [{ config_id: '7', plc_id: '8', phase: 'ready' }] };
const finish = '等待 PLC 复位完成位';
const blockedFactory = (detail = null) => ({ ...armed, can_disarm: false,
  stations: [{ ...armed.stations[0], run_phase: 'sending_result', detail }] });

async function login(doc, role) {
  await field(doc.querySelector('.login-card select'), role);
  if (role !== '操作员') {
    await field(doc.querySelector('[autocomplete="username"]'), '测试用户');
    await field(doc.querySelector('[autocomplete="current-password"]'), '密码');
  }
  await click(doc.querySelector('.login-submit'));
}

function appBackend(handle, capabilities) {
  return async (method, params) => {
    if (method === 'system.status') return { ...status, capabilities: { develop_factory: true, ...capabilities } };
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'config.list') return configs;
    if (method === 'config.get') return detail;
    return handle(method, params);
  };
}

const topbarArm = doc => byId(doc, 'topbar-factory-arm');
const plcBusyTitle = '当前正在录音、导出或窗口忙碌，结束后可连接 PLC。';
const plcStatusTitle = '正在核对或切换 PLC 连接状态。';
const plcReadyTitle = '连接当前启用配置绑定的 PLC 工位，收到启动信号后自动录音、分析并回传结果。';

function plcObservation(selections, { bound = true, validated = true } = {}) {
  return { observation: 'current', binding_evidence: { state: validated ? 'validated' : 'pending' },
    rows: selections.map(({ config_id }, index) => ({ config_id, plc_id: bound ? String(8 + index) : null,
      station: bound ? `工位 ${index + 1}` : null, phase: bound ? 'disconnected' : 'unbound' })) };
}

function mountPlcApp(handle, check, { choices = [config], capabilities, ...bridge } = {}) {
  const databasePath = 'test-plc.db';
  const configIds = choices.map(choice => choice.config_id);
  const invoke = appBackend((method, params) => {
    if (method === 'test.restore_config_selection') {
      assert.deepEqual(params.config_ids, configIds);
      return { choices, missing: [] };
    }
    return handle(method, params);
  }, { develop_plc_standby: true, ...capabilities });
  return mount(h(App), { ...bridge, invoke: async (method, params) => {
    const reply = await invoke(method, params);
    return method === 'system.status' ? { ...reply, database: { ...reply.database, path: databasePath } } : reply;
  } }, async (doc, _render, tick) => {
    window.localStorage.setItem(`jingchen.workorder.config-ids.v1:${databasePath}`, JSON.stringify(configIds));
    await check(doc, tick);
  });
}

async function openPlcHardware(doc) {
  const nav = doc.querySelector('nav');
  await click(control(nav, '硬件'));
  await click(control(nav, 'PLC硬件'));
}

test('operator topbar PLC connect round-trips through disarm and reconnect', async () => {
  const firstStatus = Promise.withResolvers();
  const firstArm = Promise.withResolvers();
  let snapshot = stopped;
  let statusReads = 0;
  let standbyReads = 0;
  const arms = [], disarms = [];
  await mountPlcApp((method, params) => {
    switch (method) {
      case 'develop.factory_status': return ++statusReads === 1 ? firstStatus.promise : snapshot;
      case 'develop.plc_standby':
        if (params.selections.length) standbyReads++;
        return plcObservation(params.selections);
      case 'develop.factory_arm':
        arms.push(params);
        snapshot = armed;
        return arms.length === 1 ? firstArm.promise : snapshot;
      case 'develop.factory_disarm': disarms.push(params); return (snapshot = stopped);
      default: return unexpected(method);
    }
  }, async doc => {
    await login(doc, '操作员');
    const arm = () => topbarArm(doc);
    const disarm = () => byId(doc, 'topbar-factory-disarm');
    const plcStatus = () => doc.querySelector('.legacy-topbar [aria-label="PLC 监听状态"]').textContent;
    assert.equal(plcStatus(), 'PLC：状态待核对');
    assert.equal(arm(), null, 'no connect button before the first status snapshot');
    await act(async () => firstStatus.resolve(snapshot));
    assert.equal(plcStatus(), 'PLC：未连接');
    assert.equal(disarm(), null);
    assert.equal(arm()?.textContent, '连接 PLC');
    assert.equal(arm().className, 'primary compact');
    assert.equal(arm().disabled, false);
    assert.equal(arm().title, plcReadyTitle);
    await click(arm());
    const request = { selections: [{ config_id: '7', plc_id: '8' }] };
    assert.deepEqual(arms, [request]);
    assert.equal(arm().disabled, true);
    assert.equal(arm().title, plcStatusTitle);
    await click(arm());
    assert.deepEqual(arms, [request]);
    await act(async () => firstArm.resolve(snapshot));
    assert.equal(plcStatus(), 'PLC：已连接');
    assert.equal(arm(), null);
    assert.equal(disarm().textContent, '断开连接');
    assert.equal(disarm().disabled, false);
    const beforeDisarm = standbyReads;
    await click(disarm());
    assert.deepEqual(disarms, [{ arm_id: 'arm-7' }]);
    assert.equal(plcStatus(), 'PLC：未连接');
    assert.equal(disarm(), null);
    assert.ok(standbyReads > beforeDisarm, 'standby binding is read again after disarm');
    assert.equal(arm().disabled, false);
    await click(arm());
    assert.deepEqual(arms, [request, request]);
    assert.equal(plcStatus(), 'PLC：已连接');
    assert.equal(arm(), null);
    assert.equal(disarm().disabled, false);
  });
});

test('topbar PLC connect shows a confirmed preparing-to-faulted transition and allows a retry', async () => {
  const preparing = { ...armed, phase: 'preparing', can_disarm: false,
    stations: [{ ...armed.stations[0], phase: 'preparing' }] };
  const faultDetail = '工位 1 连接超时，请检查网线后重试。';
  const faulted = { ...stopped, phase: 'faulted', pending_receipts: [], detail: faultDetail };
  let snapshot = stopped;
  const arms = [];
  await mountPlcApp((method, params) => {
    switch (method) {
      case 'develop.factory_status': return snapshot;
      case 'develop.plc_standby': return plcObservation(params.selections);
      case 'develop.factory_arm':
        arms.push(params);
        snapshot = arms.length === 1 ? preparing : armed;
        return snapshot;
      default: return unexpected(method);
    }
  }, async (doc, tick) => {
    await login(doc, '操作员');
    const plcStatus = () => doc.querySelector('.legacy-topbar [aria-label="PLC 监听状态"]').textContent;
    const note = () => doc.querySelector('.topbar-plc-note');
    assert.equal(topbarArm(doc)?.disabled, false);
    await click(topbarArm(doc));
    assert.equal(plcStatus(), 'PLC：连接中');
    assert.equal(topbarArm(doc), null);
    assert.equal(note(), null);

    snapshot = faulted;
    await tick();
    assert.equal(plcStatus(), 'PLC：连接异常');
    assert.equal(topbarArm(doc)?.disabled, false);
    assert.equal(note()?.textContent, faultDetail);
    assert.equal(note().getAttribute('role'), 'alert');
    assert.equal(note().title, faultDetail);
    await click(topbarArm(doc));
    const request = { selections: [{ config_id: '7', plc_id: '8' }] };
    assert.deepEqual(arms, [request, request]);
    assert.equal(plcStatus(), 'PLC：已连接');
    assert.equal(note(), null);
  });
});

for (const { name, title, count = 1, observation, standbySupported = true, standbyError } of [
  { name: 'no enabled configs', count: 0, title: '请先在配置中启用检测配置。' },
  { name: 'more than 16 enabled configs', count: 17, title: '启用的检测配置过多，请减少后再连接 PLC。' },
  { name: 'unsupported standby', standbySupported: false, title: '当前模式暂不支持一键连接 PLC。' },
  { name: 'a standby read error', standbyError: '工位核对失败', title: '工位核对失败' },
  { name: 'unvalidated PLC binding', observation: { validated: false }, title: '正在核对 PLC 工位绑定…' },
  { name: 'an unbound config', observation: { bound: false }, title: '当前启用的检测配置未绑定 PLC 工位。' },
  { name: 'more than six stations', count: 7, title: '每组最多连接 6 个 PLC 工位。' },
]) {
  test(`topbar PLC connect is disabled for ${name}`, async () => {
    const choices = Array.from({ length: count }, (_, index) => ({ ...config, config_id: String(7 + index) }));
    let arms = 0;
    await mountPlcApp((method, params) => {
      if (method === 'develop.factory_status') return stopped;
      if (method === 'develop.plc_standby') {
        if (standbyError) throw new Error(standbyError);
        return plcObservation(params.selections, observation);
      }
      if (method === 'develop.factory_arm') { arms++; return armed; }
      return unexpected(method);
    }, async doc => {
      await login(doc, '操作员');
      const arm = topbarArm(doc);
      assert.equal(arm?.disabled, true);
      assert.equal(arm.title, title);
      await click(arm);
      assert.equal(arms, 0);
    }, { choices, capabilities: { develop_plc_standby: standbySupported } });
  });
}

for (const [role, pendingTooltip, pendingNote] of [
  ['操作员', '存在待核对的 PLC 写入，请联系工程师或管理员核对处理。', '存在待核对的 PLC 写入，请联系工程师或管理员核对处理'],
  ['工程师', '存在待核对的 PLC 写入，请先前往 PLC硬件 核对处理。', '存在待核对的 PLC 写入，请前往 PLC硬件 处理'],
]) {
  test(`topbar PLC connect blocks pending writes and gives ${role} a recovery alert`, async () => {
    const pending = { ...stopped, pending_receipts: [{ plc_id: '8', route: 'PLC-8', kind: 'result_commit', run_id: 'run-7' }] };
    const pendingDetail = 'PLC 8 的结果待核对。';
    let snapshot = { ...pending, detail: pendingDetail };
    let arms = 0;
    await mountPlcApp((method, params) => {
      if (method === 'develop.factory_status') return snapshot;
      if (method === 'develop.plc_standby') return plcObservation(params.selections);
      if (method === 'develop.factory_arm') { arms++; return armed; }
      return unexpected(method);
    }, async (doc, tick) => {
      await login(doc, role);
      const arm = topbarArm(doc);
      assert.equal(arm?.disabled, true);
      assert.equal(arm.title, pendingTooltip);
      const note = () => doc.querySelector('.topbar-plc-note');
      assert.equal(note().getAttribute('role'), 'alert');
      assert.equal(note().textContent, pendingDetail);
      await click(arm);
      assert.equal(arms, 0);
      for (const [phase, detail, expectedNote] of [
        ['idle', null, pendingNote],
        ['faulted', pendingDetail, pendingDetail],
        ['faulted', '', pendingNote],
      ]) {
        snapshot = { ...pending, phase, detail };
        await tick();
        assert.equal(note().getAttribute('role'), 'alert');
        assert.equal(note().textContent, expectedNote);
        assert.equal(arm.title, pendingTooltip);
      }
      snapshot = stopped;
      await tick();
      assert.equal(note(), null);
      assert.equal(topbarArm(doc).disabled, false);
    });
  });
}

test('topbar PLC connect waits for an idle status poll failure to be rechecked', async () => {
  let statusFailed = false;
  let arms = 0;
  await mountPlcApp((method, params) => {
    if (method === 'develop.factory_status') {
      if (statusFailed) throw new Error('连接状态读取失败');
      return stopped;
    }
    if (method === 'develop.plc_standby') return plcObservation(params.selections);
    if (method === 'develop.factory_arm') { arms++; return armed; }
    return unexpected(method);
  }, async (doc, tick) => {
    await login(doc, '操作员');
    assert.equal(topbarArm(doc)?.disabled, false);
    statusFailed = true;
    await tick();
    const arm = topbarArm(doc);
    assert.equal(arm.disabled, true);
    assert.equal(arm.title, plcStatusTitle);
    await click(arm);
    assert.equal(arms, 0);
    const recheck = byId(doc, 'topbar-factory-recheck');
    assert.equal(recheck.textContent, '核对 PLC 状态');
    assert.equal(recheck.disabled, false);
    assert.equal(doc.querySelector('.topbar-plc-note').getAttribute('role'), 'status');
    statusFailed = false;
    await click(recheck);
    assert.equal(topbarArm(doc).disabled, false);
    assert.equal(byId(doc, 'topbar-factory-recheck'), null);
  });
});

test('password dialog blocks both PLC connect controls until cancelled', async () => {
  let arms = 0;
  await mountPlcApp((method, params) => {
    if (method === 'develop.factory_status') return stopped;
    if (method === 'develop.plc_standby') return plcObservation(params.selections);
    if (method === 'develop.factory_arm') { arms++; return armed; }
    return unexpected(method);
  }, async doc => {
    await login(doc, '工程师');
    async function checkDialog(getArm) {
      assert.equal(getArm()?.disabled, false);
      await click(control(doc, '用户 ▾'));
      await click(control(doc.querySelector('.user-menu-panel'), '修改密码'));
      assert.equal(dialog(doc)?.querySelector('h2').textContent, '修改密码');
      assert.equal(getArm().disabled, true);
      await click(getArm());
      assert.equal(arms, 0);
      await click(control(dialog(doc), '取消'));
      assert.equal(dialog(doc), null);
      assert.equal(getArm().disabled, false);
    }
    await checkDialog(() => topbarArm(doc));
    await openPlcHardware(doc);
    await checkDialog(() => control(doc.querySelector('.develop-plc-production'), '连接 PLC'));
  });
});

test('manual capture blocks both PLC connect controls while system status stays idle', async () => {
  let capture = { phase: 'idle', runs: [] };
  let arms = 0;
  await mountPlcApp((method, params) => {
    switch (method) {
      case 'develop.factory_status': return stopped;
      case 'develop.plc_standby': return plcObservation(params.selections);
      case 'develop.capture_status': return capture;
      case 'develop.capture_start': {
        const run = { phase: 'capturing', config_id: '7', run_id: 'local-run-7', trigger_source: 'MANUAL' };
        capture = { ...run, runs: [run] };
        return capture;
      }
      case 'develop.factory_arm': arms++; return armed;
      default: return unexpected(method);
    }
  }, async doc => {
    await login(doc, '工程师');
    assert.equal(topbarArm(doc)?.disabled, false);
    await click(control(doc, '▷ 开始测试'));
    assert.equal(capture.phase, 'capturing');
    assert.equal(topbarArm(doc).disabled, true);
    assert.equal(topbarArm(doc).title, plcBusyTitle);
    await click(topbarArm(doc));
    await openPlcHardware(doc);
    const hardwareArm = control(doc.querySelector('.develop-plc-production'), '连接 PLC');
    assert.equal(hardwareArm.disabled, true);
    await click(hardwareArm);
    assert.equal(arms, 0);
  }, { capabilities: { develop_manual_recording: true } });
});

test('PLC hardware shows only its canonical connect button when disconnected', async () => {
  await mountPlcApp((method, params) => {
    if (method === 'develop.factory_status') return stopped;
    if (method === 'develop.plc_standby') return plcObservation(params.selections);
    return unexpected(method);
  }, async doc => {
    await login(doc, '工程师');
    assert.equal(topbarArm(doc)?.disabled, false);
    await openPlcHardware(doc);
    assert.equal(topbarArm(doc), null);
    const buttons = [...doc.querySelectorAll('button')].filter(button => button.textContent === '连接 PLC');
    assert.equal(buttons.length, 1);
    assert.ok(buttons[0].closest('.develop-plc-production'));
    assert.equal(buttons[0].disabled, false);
  });
});

test('测试 topbar exposes disarm and recheck to the operator without hardware or config access', async () => {
  let snapshot = blockedFactory(finish);
  let reads = 0;
  const disarms = [];
  await mount(h(App), { invoke: appBackend((method, params) => {
    if (method === 'develop.factory_status') {
      reads++;
      if (!snapshot) throw new Error('连接状态读取失败');
      return snapshot;
    }
    if (method === 'develop.factory_disarm') { disarms.push(params); return stopped; }
    return unexpected(method);
  }) }, async (doc, _render, tick) => {
    await login(doc, '操作员');
    const topbar = doc.querySelector('.legacy-topbar');
    const disarm = () => byId(topbar, 'topbar-factory-disarm');
    const recheck = () => byId(topbar, 'topbar-factory-recheck');
    const note = () => topbar.querySelector('.topbar-plc-note');
    const plcStatus = () => topbar.querySelector('[aria-label="PLC 监听状态"]').textContent;
    assert.equal(control(doc.querySelector('nav'), '配置').disabled, true);
    assert.equal(control(doc.querySelector('nav'), '硬件').disabled, true);
    assert.ok(disarm(), 'missing topbar disarm');
    assert.ok(disarm().disabled);
    assert.equal(disarm().title, '等待 PLC 复位完成位，完成后可断开连接。');
    assert.equal(note().textContent, finish);
    assert.equal(note().title, finish);
    assert.equal(plcStatus(), 'PLC：已连接');
    await click(disarm());
    assert.deepEqual(disarms, []);
    snapshot = blockedFactory();
    await tick();
    assert.ok(disarm().disabled);
    assert.equal(disarm().title, '录音、分析或结果回传结束后可断开连接。');
    snapshot = null;
    await tick();
    assert.ok(disarm().disabled);
    assert.equal(note().textContent, '连接状态读取失败');
    assert.equal(plcStatus(), 'PLC：状态待核对');
    assert.equal(recheck().textContent, '核对 PLC 状态');
    assert.equal(recheck().disabled, false);
    const beforeRecheck = reads;
    snapshot = armed;
    await click(recheck());
    assert.equal(reads, beforeRecheck + 1);
    assert.equal(recheck(), null);
    assert.equal(disarm().disabled, false);
    assert.equal(disarm().textContent, '断开连接');
    assert.equal(plcStatus(), 'PLC：已连接');
    assert.equal(note(), null);
    await click(disarm());
    assert.deepEqual(disarms, [{ arm_id: 'arm-7' }]);
    assert.equal(disarm(), null);
    assert.equal(plcStatus(), 'PLC：未连接');
    for (const [phase, label] of [['preparing', '连接中'], ['disarming', '正在断开']]) {
      snapshot = { ...armed, phase, can_disarm: false };
      await tick();
      assert.equal(plcStatus(), `PLC：${label}`);
    }
  });
});

test('armed PLC topbar follows station health without losing disarm access', async () => {
  let snapshot = armed;
  await mount(h(App), { invoke: appBackend(method => {
    if (method === 'develop.factory_status') return snapshot;
    return unexpected(method);
  }) }, async (doc, _render, tick) => {
    await login(doc, '操作员');
    const topbar = doc.querySelector('.legacy-topbar');
    const plcStatus = () => topbar.querySelector('[aria-label="PLC 监听状态"]').textContent;
    assert.equal(plcStatus(), 'PLC：已连接');

    for (const [phases, label] of [
      [['connecting'], '连接中'],
      [['faulted'], '连接异常'],
      [['stopped'], '连接异常'],
      [['preparing'], '连接中'],
      [['handoff'], '连接中'],
      [['connecting', 'faulted'], '连接异常'],
      [['stopped', 'connecting'], '连接异常'],
      [['waiting_low', 'waiting_for_low', 'pending'], '已连接'],
      [[], '已连接'],
    ]) {
      snapshot = { ...armed, stations: phases.map((phase, index) => ({
        config_id: String(7 + index), plc_id: String(8 + index), phase,
      })) };
      await tick();
      assert.equal(plcStatus(), `PLC：${label}`, `station phases: ${phases.join(', ') || 'none'}`);
      assert.equal(byId(topbar, 'topbar-factory-disarm')?.disabled, false);
    }
  });
});

function factory(view = {}, actions = {}) {
  return { view: { snapshot: { phase: 'armed', armId: 'arm-7', canDisarm: true, stations: [] }, confirmed: true,
    command: false, statusError: '', commandError: '', ...view }, label: '已连接', locked: true, ...actions };
}

test('PLC hardware retains one canonical disarm button', async () => {
  await mount(h(DevelopPlcProductionControls, { factory: factory(), configs: [], canDisconnect: true }), {}, async doc => {
    assert.equal([...doc.querySelectorAll('button')].filter(button => button.textContent === '断开连接').length, 1);
    assert.equal(byId(doc, 'topbar-factory-disarm'), null);
    assert.equal(byId(doc, 'topbar-factory-recheck'), null);
  });
});

test('PLC hardware explains the group connection on the connect button', async () => {
  const disconnected = factory({ snapshot: { phase: 'idle', armId: null, stations: [] } });
  await mount(h(DevelopPlcProductionControls, { factory: disconnected, configs: [], observation: null }), {}, async doc => {
    const connect = control(doc.querySelector('.develop-plc-production'), '连接 PLC');
    assert.equal(connect.title, '本组工位同时连接和断开。连接后收到 PLC 启动信号会自动录音、分析并回传结果。');
  });
});

test('PLC finish wait only matches the exact non-faulted wait status', () => {
  assert.equal(isWaitingForPlcFinish([{ phase: 'faulted', detail: `${finish}超时` }]), false);
  assert.equal(isWaitingForPlcFinish([{ phase: 'faulted', detail: finish }]), false);
  assert.equal(isWaitingForPlcFinish([{ phase: 'pending', detail: `${finish}超时` }]), false);
  assert.equal(isWaitingForPlcFinish([{ phase: 'pending', detail: finish }]), true);
});

test('factory status explains when a busy PLC can be disconnected', async () => {
  const factoryStatus = (detail, phase = 'pending') => h(DevelopFactoryStatus, { canDisconnect: true, configs: [config],
    factory: factory({ snapshot: { phase: 'armed', armId: 'arm-7', canDisarm: false,
      stations: [{ configId: '7', phase, detail }] } }) });
  await mount(factoryStatus(finish), {}, async (doc, render) => {
    const status = doc.querySelector('.factory-controls');
    assert.equal(control(status, '断开连接').disabled, true);
    assert.equal(status.querySelector('.disabled-hint').textContent, '等待 PLC 复位完成位，完成后可断开连接。');
    await render(factoryStatus(null));
    assert.equal(status.querySelector('.disabled-hint').textContent, '录音、分析或结果回传结束后可断开连接。');
    const fault = `${finish}超时，保留本次启动信号`;
    await render(factoryStatus(fault, 'faulted'));
    assert.equal(status.querySelector('.disabled-hint').textContent, '录音、分析或结果回传结束后可断开连接。');
    assert.ok(status.querySelector('.factory-stations').textContent.includes(fault));
  });
});

const profiles = [{ plc_id: '8', name: '工位甲', ip: '127.0.0.1' }, { plc_id: '9', name: '工位乙', ip: '127.0.0.2' }];
function hardware(factoryLocked = true, resources_busy = false, role = '工程师') {
  return h(DevicesPage, { section: 'plc', role, factoryLocked, status: { ...status, recording: { phase: 'idle', resources_busy },
    capabilities: { plc_settings: true, plc_links: true, develop_torque: true, develop_factory_commissioning: true } } });
}

test('armed PLC inventory loads, selects and refreshes while writes stay disabled', async () => {
  const calls = [];
  await mount(hardware(), { invokePlcSettings: async method => { calls.push(method); return ok({ profiles }); } }, async doc => {
    assert.deepEqual(calls, ['plc.profiles']);
    assert.equal(doc.querySelector('.audio-hardware-count').textContent, '工位 2');
    const select = doc.querySelector('.plc-settings select');
    assert.equal(select.disabled, false);
    const rows = [...doc.querySelectorAll('.plc-station-table tbody tr')];
    assert.deepEqual(rows.map(row => row.cells[1].textContent), ['工位甲', '工位乙']);
    await click(rows[1]);
    assert.equal(select.value, '9');
    await field(select, '8');
    assert.equal(rows[0].getAttribute('aria-selected'), 'true');
    assert.ok([...doc.querySelectorAll('.plc-settings [role="status"]')].some(node => node.textContent ===
      '当前生产检测已开启，PLC 工位列表为只读；断开连接且录音结束后可新增、编辑或删除 PLC 设置。'));
    for (const name of ['新增 PLC', '编辑 PLC', '删除 PLC', '扭矩设置', '扭矩规则', '建立待机连接', '断开待机连接', '现场 PLC 协议']) {
      assert.ok(control(doc, name).disabled, name);
    }
    await click(control(doc, '刷新 PLC 列表'));
    assert.deepEqual(calls, ['plc.profiles', 'plc.profiles']);
  });
});

test('capture blocks PLC inventory reads; an initial load failure can be refreshed', async () => {
  let reads = 0;
  await mount(hardware(false, true), { invokePlcSettings: async method => {
    assert.equal(method, 'plc.profiles');
    if (++reads === 1) return { ok: false, error: { code: 'READ_FAILED', message: '无法读取工位', requestMayHaveBeenSent: false } };
    return ok({ profiles: [] });
  } }, async (doc, render) => {
    assert.equal(reads, 0);
    assert.ok(control(doc, '刷新 PLC 列表').disabled);
    assert.ok(control(doc, '新增 PLC').disabled);
    assert.equal(doc.querySelector('.audio-hardware-count').textContent, '当前不可读取');
    await render(hardware());
    assert.equal(doc.querySelector('.audio-hardware-count').textContent, '读取失败');
    assert.equal(doc.querySelector('.plc-settings [role="alert"]').textContent, '无法读取工位');
    await click(control(doc, '刷新 PLC 列表'));
    assert.equal(doc.querySelector('.audio-hardware-count').textContent, '工位 0');
    assert.equal(reads, 2);
    await render(hardware(true, false, '操作员'));
    assert.equal(doc.querySelector('.plc-settings select'), null);
    assert.equal(reads, 2);
  });
});

test('App pauses PLC inventory for factory and local develop capture while system.status stays idle', async () => {
  const standby = { ...armed, can_local_capture: true };
  const capturing = { ...armed, can_disarm: false, stations: [{ ...armed.stations[0], phase: 'pending',
    run_id: 'run-7', run_phase: 'capturing' }] };
  let snapshot = stopped;
  let localRun = null;
  const reads = [];
  const savedPoll = Promise.withResolvers();
  const captureStatus = () => ({ ...(localRun ?? { phase: 'idle' }), runs: localRun ? [localRun] : [] });
  await mount(h(App), {
    invoke: appBackend((method, params) => {
      switch (method) {
        case 'develop.factory_status': return snapshot;
        case 'test.config_choices': return { choices: [config], next_cursor: null, scanned: 1 };
        case 'test.restore_config_selection': return { choices: [config], missing: [] };
        case 'develop.capture_status':
          if (localRun?.phase === 'saved') savedPoll.resolve();
          return captureStatus();
        case 'develop.capture_start':
          assert.equal(snapshot, standby);
          assert.equal(params.config_id, config.config_id);
          localRun = { phase: 'capturing', config_id: config.config_id, run_id: 'local-run-7', trigger_source: 'MANUAL' };
          return captureStatus();
        default: return unexpected(method);
      }
    }, { plc_settings: true, develop_manual_recording: true }),
    invokePlcSettings: async method => {
      assert.equal(method, 'plc.profiles');
      const captureBusy = snapshot === capturing || localRun?.phase === 'capturing';
      reads.push(captureBusy ? 'capture' : 'standby');
      if (captureBusy) return { ok: false, error: { code: 'CAPTURE_BUSY', message: '请在录音保存后重试' } };
      return ok({ profiles });
    },
  }, async (doc, _render, tick) => {
    await login(doc, '工程师');
    const nav = doc.querySelector('nav');
    await click(control(nav, '配置'));
    await click(control(doc, '选择使用配置'));
    await click(dialog(doc).querySelector('[data-config-id="7"] input'));
    await click(control(dialog(doc), '确定'));
    assert.equal(dialog(doc), null);
    snapshot = standby;
    await tick();
    const openPlcHardware = async () => {
      await click(control(nav, '硬件'));
      await click(control(nav, 'PLC硬件'));
    };
    const refresh = () => control(doc, '刷新 PLC 列表');
    const count = () => doc.querySelector('.plc-settings .audio-hardware-count').textContent;
    await openPlcHardware();
    assert.equal(count(), '工位 2');
    assert.equal(refresh().disabled, false);
    await click(refresh());
    assert.deepEqual(reads, ['standby', 'standby']);

    snapshot = capturing;
    await tick();
    assert.equal(count(), '当前不可读取');
    assert.ok(refresh().disabled);
    await click(refresh());
    await click(control(nav, '测试'));
    await openPlcHardware();
    assert.equal(count(), '当前不可读取');
    assert.deepEqual(reads, ['standby', 'standby']);

    snapshot = standby;
    await tick();
    assert.deepEqual(reads, ['standby', 'standby', 'standby']);
    assert.equal(count(), '工位 2');
    assert.equal(doc.querySelector('.plc-settings [role="alert"]'), null);
    assert.equal(refresh().disabled, false);
    assert.ok(control(doc, '编辑 PLC').disabled, 'armed standby still blocks writes');

    // Starting a local recording leaves the factory snapshot in armed standby.
    await click(control(nav, '测试'));
    await click(control(doc, '▷ 开始测试'));
    assert.equal(localRun?.phase, 'capturing');
    await openPlcHardware();
    assert.deepEqual(reads, ['standby', 'standby', 'standby'], 'do not send plc.profiles during local capture');
    assert.equal(count(), '当前不可读取');
    assert.ok(refresh().disabled);
    await click(refresh());
    assert.deepEqual(reads, ['standby', 'standby', 'standby']);

    await act(async () => {
      localRun = { ...localRun, phase: 'saved', audio_id: 'local-audio-7' };
      const timeout = setTimeout(() => savedPoll.reject(new Error('No saved capture status poll')), 3000);
      try { await savedPoll.promise; } finally { clearTimeout(timeout); }
    });
    assert.deepEqual(reads, ['standby', 'standby', 'standby', 'standby'], 'reload automatically after local capture');
    assert.equal(count(), '工位 2');
    assert.equal(doc.querySelector('.plc-settings [role="alert"]'), null);
    assert.equal(refresh().disabled, false);
  });
});

test('config lock banner maps transition before idle, plus busy, Finish, unconfirmed and fallback states', async () => {
  let disarms = 0, checks = 0, visits = 0;
  const actions = { disarm: () => disarms++, refresh: async () => checks++ };
  const openHardware = () => visits++;
  const page = (developFactory, props) => h(ConfigsPage, { status, role: '工程师', factoryLocked: true,
    developFactory, controlsEnabled: true, onOpenPlcHardware: openHardware, ...props });
  const cases = [
    [factory({ command: true }, actions), '当前 PLC 连接状态正在切换，测试配置已暂时锁定。', true],
    ...['preparing', 'disarming'].map(phase => [factory({ confirmed: phase === 'preparing', snapshot: { phase, armId: 'arm-7', canDisarm: true, stations: [] } }, actions),
      '当前 PLC 连接状态正在切换，测试配置已暂时锁定。', true]),
    [factory({ confirmed: false, snapshot: null }, actions), '当前 PLC 检测状态待核对，测试配置已暂时锁定。', null],
    [factory({ commandError: '断开未确认' }, actions), '当前 PLC 自动检测已开启（已连接），测试配置已锁定为只读；断开连接后可编辑配置。', false],
    [factory({ snapshot: { phase: 'armed', armId: 'arm-7', canDisarm: false, stations: [{ phase: 'pending', detail: finish }] } }, actions),
      '当前工位正在等待 PLC 复位完成位，测试配置已锁定；完成回传后可断开连接。', true],
    [factory({ snapshot: { phase: 'armed', armId: 'arm-7', canDisarm: false, stations: [] } }, actions),
      '当前工位正在执行录音、分析或结果回传，测试配置已锁定；结束后可断开连接。', true],
    [undefined, '当前 PLC 自动检测已开启，测试配置已锁定为只读；请在 PLC硬件 中断开连接后编辑。', null],
  ];
  await mount(page(), { invoke: appBackend(unexpected) }, async (doc, render) => {
    for (const [controller, copy, disarmDisabled] of cases) {
      await render(page(controller));
      const banner = byId(doc, 'config-factory-lock-banner');
      assert.ok(banner, 'missing config lock banner');
      assert.equal(banner.parentElement.classList.contains('develop-config-page'), true);
      assert.equal(banner.getAttribute('role'), 'status');
      assert.ok(banner.textContent.includes(copy), banner.textContent);
      const go = byId(banner, 'config-goto-plc');
      assert.equal(go.disabled, false);
      assert.equal(go.textContent, '前往 PLC硬件');
      const disarm = byId(banner, 'config-factory-disarm');
      if (disarmDisabled !== null) {
        assert.equal(disarm.textContent, '断开连接');
        assert.equal(disarm.disabled, disarmDisabled);
      } else assert.equal(disarm, null);
      if (disarmDisabled === false) {
        assert.equal(banner.querySelector('[role="alert"]').textContent, '断开未确认');
        await click(byId(banner, 'config-factory-disarm'));
        await click(go);
      }
      if (controller?.view.snapshot === null) await click(control(banner, '核对 PLC 状态'));
    }
    assert.deepEqual([disarms, checks, visits], [1, 1, 1]);
    await render(page(factory({}, actions), { controlsEnabled: false }));
    assert.ok(byId(byId(doc, 'config-factory-lock-banner'), 'config-factory-disarm').disabled);
    await render(page(undefined, { factoryLocked: false }));
    assert.equal(byId(doc, 'config-factory-lock-banner'), null);
  });
});

test('config lock notice reflects reconnecting and faulted armed stations', async () => {
  let snapshot = armed;
  await mount(h(App), { invoke: appBackend(method =>
    method === 'develop.factory_status' ? snapshot : unexpected(method)) }, async (doc, _render, tick) => {
    await login(doc, '工程师');
    await click(control(doc.querySelector('nav'), '配置'));
    for (const [phase, label] of [['connecting', '连接中'], ['faulted', '连接异常']]) {
      snapshot = { ...armed, stations: [{ ...armed.stations[0], phase }] };
      await tick();
      const banner = byId(doc, 'config-factory-lock-banner');
      assert.equal(banner.querySelector('p').textContent,
        `当前 PLC 自动检测已开启（${label}），测试配置已锁定为只读；断开连接后可编辑配置。`, phase);
      assert.equal(byId(banner, 'config-factory-disarm').disabled, false);
    }
  });
});

test('config goto PLC hardware uses the real leave guard and prompts just once for a dirty edit', async () => {
  let snapshot = stopped;
  await mount(h(App), { invoke: appBackend(method => method === 'develop.factory_status' ? snapshot : unexpected(method)) }, async (doc, _render, tick) => {
    await login(doc, '工程师');
    await click(control(doc.querySelector('nav'), '配置'));
    const name = doc.querySelector('.develop-config-fields input');
    await field(name, '未保存名称');
    assert.equal(control(doc, '保存配置').disabled, false);
    snapshot = armed;
    await tick();
    await click(byId(byId(doc, 'config-factory-lock-banner'), 'config-goto-plc'));
    assert.equal(doc.querySelectorAll('#config-unsaved-title').length, 1);
    assert.ok(control(dialog(doc), '保存后继续').disabled);
    await click(control(dialog(doc), '放弃更改'));
    assert.equal(doc.querySelector('#config-unsaved-title'), null);
    assert.ok(doc.querySelector('.develop-plc-page'));
  });
});

const uuid = n => `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;
const row = index => ({ run_id: uuid(index), config_id: '7', sn: `样品-${index}`, model: 'DX-2', accepted_at: '2026-11-01T01:00:00.123Z',
  state: 'SUCCEEDED', judgment: 'PASS', judgment_source: 'AUTOMATIC', fault_label: null, fault_type: null, ingress_kind: 'CAPTURED',
  causal_revision: '2', manual_judgment_revision: null, latest_successful_attempt: null,
  audio: { audio_id: uuid(100 + index), source_kind: 'CAPTURED_AUDIO', container_format: 'WAV_PCM', sample_rate_hz: 48000, channel_count: 2 } });
test('archive audio export disables topbar PLC connect until export finishes', async () => {
  const run = row(1);
  const exporting = Promise.withResolvers();
  const exports = [];
  let arms = 0;
  await mountPlcApp((method, params) => {
    if (method === 'develop.factory_status') return stopped;
    if (method === 'develop.plc_standby') return plcObservation(params.selections);
    if (method === 'runs.archive') return { available: true, entries: [run], next_cursor: null };
    if (method === 'develop.factory_arm') { arms++; return armed; }
    return unexpected(method);
  }, async doc => {
    await login(doc, '操作员');
    await click(control(doc.querySelector('nav'), '数据管理'));
    assert.equal(topbarArm(doc)?.disabled, false);
    await click(control(doc, '选当前页'));
    await click(control(doc, '导出'));
    assert.deepEqual(exports, [{ run_id: run.run_id, audio_id: run.audio.audio_id }]);
    assert.equal(topbarArm(doc).disabled, true);
    assert.equal(topbarArm(doc).title, plcBusyTitle);
    await click(topbarArm(doc));
    assert.equal(arms, 0);
    await act(async () => exporting.resolve(ok({ cancelled: false })));
    assert.equal(topbarArm(doc).disabled, false);
  }, { capabilities: { develop_run_archive: true, develop_run_audio_export: true },
    exportDevelopRunAudio: params => { exports.push(params); return exporting.promise; } });
});

const importTitle = 'PLC 已连接，请先断开连接后再导入音频';
const noop = () => {};
const playback = { state: { target: null, phase: 'idle' }, play: () => assert.fail('unexpected playback start'), release: noop };
const archive = overrides => h(DevelopArchive, { supported: true, available: true, exportSupported: true,
  importSupported: true, importPreviewSupported: true, deleteSupported: true, faultTypesSupported: true, playback,
  onExportingChange: noop, onImportDialogChange: noop, ...overrides });
const playbackOwner = {};
function ArchiveWithPlayback(props) {
  return archive({ ...props, playback: useDevelopPlayback(playbackOwner, true) });
}

function playbackBackend(starts) {
  let playback;
  return (method, params) => {
    if (method === 'develop.playback_start') {
      starts.push(params);
      playback = { ...params, playback_id: String(starts.length) };
      return playback;
    }
    if (method === 'develop.playback_status') return { ...playback, phase: 'completed' };
    return unexpected(method);
  };
}

test('archive keeps queries, paging, selection and export usable', async () => {
  const first = { ...row(1), run_id: 'MD3726120204558_20261203_083015_A3F9K2' }, second = row(2);
  const imported = { ...row(3), run_id: 'IMP-SAMPLE_20261203_083016_B4G8M1', ingress_kind: 'IMPORTED', audio: { ...row(3).audio, source_kind: 'IMPORTED_SOURCE' } };
  const cursor = { accepted_at: first.accepted_at, run_id: first.run_id };
  const queries = [], exports = [];
  await mount(archive(), { invoke: async (method, request) => {
    assert.equal(method, 'runs.archive');
    queries.push(request);
    if (request.limit === 101) return { available: true, entries: [first, second, imported], next_cursor: null };
    return request.cursor ? { available: true, entries: [second, imported], next_cursor: null }
      : { available: true, entries: [first], next_cursor: cursor };
  }, exportDevelopRunAudio: async request => { exports.push(request); return ok({ cancelled: false }); } }, async doc => {
    assert.equal(byId(doc, 'archive-factory-lock-banner'), null);
    const headers = [...doc.querySelectorAll('.develop-archive-table thead th')].map(th => th.textContent.trim());
    assert.equal(headers[1], '运行编号');
    assert.equal(headers.includes('运行 UUID'), false);
    const model = doc.querySelector('[aria-label="产品型号"]');
    const size = doc.querySelector('[aria-label="每页"]');
    assert.equal(model.disabled, false);
    assert.equal(size.disabled, false);
    await field(size, '20');
    await field(model, 'DX-2');
    await click(control(doc, '查询'));
    await click(control(doc, '刷新'));
    await click(control(doc, '全选'));
    assert.equal(queries.at(-1).limit, 101);
    await click(control(doc, '清空选择'));
    await click(control(doc, '选当前页'));
    const check = doc.querySelector('input[name="archive-run"]');
    assert.equal(check.disabled, false);
    assert.equal(check.checked, true);
    assert.equal(control(doc, '批量修改故障类型').disabled, false);
    assert.equal(doc.querySelector(`[aria-label="修改故障类型 ${first.run_id}"]`).disabled, false);
    for (const label of ['导入音频分析', '回放', '删除', '批量删除']) {
      const button = control(doc, label);
      assert.equal(button.disabled, false, label);
      assert.equal(button.title, '');
    }
    await click(control(doc, '导出'));
    assert.deepEqual(exports, [{ run_id: first.run_id, audio_id: first.audio.audio_id }]);
    await click(control(doc, '下一页'));
    assert.equal(control(doc, '上一页').disabled, false);
    assert.equal(control(doc, '声学预览').disabled, false);
    assert.equal(control(doc, '查看分析结果').disabled, false);
    assert.equal(queries.at(-1).filters.model_exact, 'DX-2');
    assert.deepEqual(queries.at(-1).cursor, cursor);
    assert.equal(model.value, 'DX-2');
    assert.equal(size.value, '20');
    assert.match(doc.querySelector('.develop-management-pagination').textContent, /第 2 页/);
    for (const label of ['导入音频分析', '回放', '删除', '批量删除']) assert.equal(control(doc, label).disabled, false, label);
  });
});

test('archive exports native Float32 and PCM16 while excluding imported Float32', async () => {
  for (const [format, imported] of [['WAV_PCM', false], ['WAV_IEEE_FLOAT', false], ['WAV_IEEE_FLOAT', true]]) {
    const entry = row(1);
    entry.audio.container_format = format;
    if (imported) {
      entry.ingress_kind = 'IMPORTED';
      entry.audio.source_kind = 'IMPORTED_SOURCE';
    }
    const exports = [];
    await mount(archive(), {
      invoke: async method => {
        assert.equal(method, 'runs.archive');
        return { available: true, entries: [entry], next_cursor: null };
      },
      exportDevelopRunAudio: async request => { exports.push(request); return ok({ cancelled: false }); },
    }, async doc => {
      await click(control(doc, '选当前页'));
      const exportButton = control(doc, '导出');
      assert.equal(exportButton.disabled, imported, format);
      if (!imported) await click(exportButton);
      assert.deepEqual(exports, imported ? [] : [{ run_id: entry.run_id, audio_id: entry.audio.audio_id }]);
    });
  }
});

test('history review stays usable during capture but pauses playback', async () => {
  const fixture = require('./fixtures/develop-historical-dashboard.json');
  let rows = [1, 2].map(index => ({ ...row(index), config_id: fixture.config_id, causal_revision: fixture.causal_revision,
    manual_judgment_revision: fixture.manual_judgment_revision,
    latest_successful_attempt: { attempt_id: fixture.latest_successful_attempt_id, audio_matches_run: true } }));
  const reads = [], writes = [], starts = [];
  const invokePlayback = playbackBackend(starts);
  const types = ['良品', '轴承异响'];
  const target = ({ run_id, state, causal_revision, manual_judgment_revision, judgment, judgment_source, fault_type }) => ({
    run_id, state, causal_revision, manual_judgment_revision, judgment, judgment_source, fault_type, revision: 'a'.repeat(64), fault_types: types,
  });
  await mount(h(ArchiveWithPlayback), { invoke: async (method, params) => {
    if (method === 'runs.archive') return { available: true, entries: rows, next_cursor: null };
    if (method.startsWith('develop.playback_')) return invokePlayback(method, params);
    assert.equal(method, 'runs.historical_dashboard');
    reads.push(params.run_id);
    return { ...fixture, run_id: params.run_id, manual_judgment_revision: params.expected.manual_judgment_revision };
  }, invokeArchiveFaultTypes: async (method, params) => {
    if (method === 'runs.archive_fault_type_options') return ok({ targets: rows.filter(row => params.run_ids.includes(row.run_id)).map(target), fault_types: types });
    assert.equal(method, 'runs.archive_update_fault_type');
    writes.push(params);
    rows = [{ ...rows[0], fault_type: '轴承异响', fault_label: '轴承异响', judgment: 'FAIL', judgment_source: 'MANUAL', manual_judgment_revision: '9' }, rows[1]];
    return ok({ outcome: 'committed', updated: 1, targets: [target(rows[0])] });
  } }, async (doc, render) => {
    await click(control(doc, '查看分析结果'));
    const play = control(dialog(doc), '播放录音');
    const channels = dialog(doc).querySelector('[aria-label="回放声道"]');
    assert.equal(play.disabled, false);
    assert.equal(channels.disabled, false);
    await render(h(ArchiveWithPlayback, { captureActive: true }));
    assert.equal(play.disabled, true);
    assert.equal(channels.disabled, true);
    assert.equal(play.closest('[title]')?.title, '当前正在录音，录音结束后可回放录音');
    await click(play);
    assert.deepEqual(starts, []);
    await click(control(dialog(doc), '下一条'));
    assert.match(dialog(doc).textContent, /样品-2/);
    assert.deepEqual(reads.slice(0, 2), [rows[0].run_id, rows[1].run_id]);
    await click(control(dialog(doc), '上一条'));
    assert.match(dialog(doc).textContent, /样品-1/);
    await click(control(dialog(doc), '修改故障类型'));
    await click(control(doc.querySelector('[aria-label="选择本条故障类型"]'), '轴承异响'));
    assert.deepEqual(writes, [{ targets: [{ run_id: rows[0].run_id, revision: 'a'.repeat(64) }], fault_type: '轴承异响' }]);
    assert.match(dialog(doc).textContent, /故障类型：轴承异响/);
    await render(h(ArchiveWithPlayback));
    assert.equal(play.disabled, false);
    await field(channels, '1');
    await click(play);
    assert.deepEqual(starts, [{ run_id: rows[0].run_id, audio_id: rows[0].audio.audio_id, channel_indices: [1] }]);
    assert.match(dialog(doc).textContent, /播放结束/);
  });
});

test('capture disables playback in an already open dedicated dialog without closing it', async () => {
  const run = row(1);
  const starts = [];
  const invokePlayback = playbackBackend(starts);
  await mount(h(ArchiveWithPlayback), { invoke: async (method, params) => {
    if (method === 'runs.archive') return { available: true, entries: [run], next_cursor: null };
    return invokePlayback(method, params);
  } }, async (doc, render) => {
    await click(control(doc, '回放'));
    const play = control(dialog(doc), '播放录音');
    assert.equal(play.disabled, false);
    for (const props of [{ captureActive: true }, { available: false }]) {
      await render(h(ArchiveWithPlayback, props));
      assert.match(dialog(doc).textContent, /录音回放/);
      assert.equal(play.disabled, true);
      await click(play);
      assert.deepEqual(starts, []);
    }
    await render(h(ArchiveWithPlayback));
    assert.equal(play.disabled, false);
    await click(play);
    assert.deepEqual(starts, [{ run_id: run.run_id, audio_id: run.audio.audio_id, channel_indices: [0] }]);
    await click(control(dialog(doc), '关闭'));
  });
});

const deleteReport = overrides => ({ deleted_run_ids: [], partial_run_ids: [], rejected_run_ids: [], not_found_run_ids: [],
  unattempted_run_ids: [], restart_required: false, items: [], ...overrides });

test('App keeps archive reads usable and guards mutations during PLC capture without disarming', async () => {
  const first = row(1), second = row(2);
  const cursor = { accepted_at: first.accepted_at, run_id: first.run_id };
  const capturing = { ...armed, can_disarm: false, stations: [{ ...armed.stations[0], run_id: uuid(10), run_phase: 'capturing' }] };
  let snapshot = armed;
  let firstDeleted = false;
  const queries = [], mutations = [], exports = [];
  await mount(h(App), { invoke: appBackend((method, params) => {
    if (method === 'develop.factory_status') return snapshot;
    if (method === 'runs.archive') {
      queries.push(params);
      return { available: true, entries: params.cursor || firstDeleted ? [second] : [first], next_cursor: params.cursor || firstDeleted ? null : cursor };
    }
    if (method === 'runs.archive_delete') {
      mutations.push(params);
      firstDeleted = true;
      return deleteReport({ deleted_run_ids: [first.run_id] });
    }
    return unexpected(method);
  }, { develop_run_archive: true, develop_run_audio_export: true, develop_run_delete: true,
    develop_offline_import: true, develop_playback: true, develop_archive_fault_types: true }),
    exportDevelopRunAudio: async request => { exports.push(request); return ok({ cancelled: false }); },
  }, async (doc, _render, tick) => {
    await login(doc, '工程师');
    const disarm = () => byId(doc, 'topbar-factory-disarm');
    assert.ok(disarm(), 'PLC should be armed before opening the archive');
    await click(control(doc.querySelector('nav'), '数据管理'));
    const archivePanel = doc.querySelector('.develop-archive');
    const captureTitles = { 导入音频分析: '导入音频', 回放: '回放录音', 删除: '删除记录', 批量删除: '删除记录' };
    const actions = Object.keys(captureTitles);
    await click(control(archivePanel, '选当前页'));
    for (const action of actions) assert.equal(control(archivePanel, action).disabled, false, action);
    const table = archivePanel.querySelector('table');
    const selected = table.querySelector('input[name="archive-run"]');
    assert.match(table.textContent, /样品-1/);
    assert.equal(selected.checked, true);
    await click(control(archivePanel, '删除'));
    const confirm = control(dialog(doc), '确认永久删除');
    assert.equal(confirm.disabled, false);

    snapshot = capturing;
    await tick();
    assert.equal(disarm().disabled, true);
    await submit(confirm.form);
    assert.deepEqual(mutations, [], 'confirm form must reject a submission made after capture started');
    assert.equal(confirm.disabled, true);
    assert.equal(confirm.title, '当前正在录音，录音结束后可删除记录');
    assert.equal(dialog(doc).querySelector('.disabled-hint[role="status"]')?.textContent, '当前正在录音，录音结束后可继续删除。');
    await click(control(dialog(doc), '取消'));

    for (const [action, title] of Object.entries(captureTitles)) {
      const button = control(archivePanel, action);
      assert.equal(button.disabled, true, action);
      assert.equal(button.title, `当前正在录音，录音结束后可${title}`);
    }
    assert.equal(queries.length, 1, 'entering capture should not reload the archive');
    assert.ok(archivePanel.querySelector('table') === table, 'capture should not remount the table');
    assert.match(table.textContent, /样品-1/);
    assert.equal(selected.checked, true);
    assert.equal(selected.disabled, false);
    for (const action of ['查询', '下一页', '导出', '批量修改故障类型', '查看分析结果']) {
      assert.equal(control(archivePanel, action).disabled, false, action);
    }
    await click(control(archivePanel, '导出'));
    assert.deepEqual(exports, [{ run_id: first.run_id, audio_id: first.audio.audio_id }]);
    await click(control(archivePanel, '查询'));
    assert.equal(queries.length, 2, 'explicit queries still run during capture');
    assert.equal(queries.at(-1).cursor, null);
    await click(control(archivePanel, '下一页'));
    assert.deepEqual(queries.at(-1).cursor, cursor);
    assert.match(table.textContent, /样品-2/);
    await click(control(archivePanel, '上一页'));
    assert.match(table.textContent, /样品-1/);
    const reads = queries.length;

    snapshot = armed;
    await tick();
    assert.equal(disarm().disabled, false);
    assert.equal(queries.length, reads, 'ending capture should not reload the archive');
    for (const action of actions) assert.equal(control(archivePanel, action).disabled, false, action);
    await click(control(archivePanel, '删除'));
    await click(control(dialog(doc), '确认永久删除'));
    assert.deepEqual(mutations, [{ run_ids: [first.run_id] }]);
    assert.match(archivePanel.textContent, /已删除 1 条运行记录/);
  });
});

test('an open row delete confirmation rejects submission while the archive is unavailable', async () => {
  const mutations = [];
  const pending = Promise.withResolvers();
  const run = row(1);
  let rows = [run];
  await mount(archive(), { invoke: async (method, params) => {
    if (method === 'runs.archive') return { available: true, entries: rows, next_cursor: null };
    assert.equal(method, 'runs.archive_delete');
    mutations.push(params);
    return pending.promise;
  } }, async (doc, render) => {
    await click(control(doc, '删除'));
    const confirm = control(dialog(doc), '确认永久删除');
    assert.equal(confirm.disabled, false);
    await render(archive({ available: false }));
    await submit(confirm.form);
    assert.deepEqual(mutations, []);
    assert.equal(confirm.disabled, true);
    assert.equal(dialog(doc).querySelector('.disabled-hint[role="status"]')?.textContent, '当前后端暂不可用，请稍后再试。');
    assert.equal(confirm.title, '');
    await render(archive());
    assert.equal(confirm.disabled, false);
    assert.equal(dialog(doc).querySelector('.disabled-hint')?.textContent, undefined);
    await click(confirm);
    assert.equal(confirm.disabled, true);
    await submit(confirm.form);
    assert.deepEqual(mutations, [{ run_ids: [run.run_id] }]);
    rows = [];
    await act(async () => pending.resolve(deleteReport({ deleted_run_ids: [run.run_id] })));
    assert.equal(dialog(doc), null);
    assert.match(doc.querySelector('.develop-archive .success-banner').textContent, /已删除 1 条运行记录/);
    assert.equal(doc.querySelector(`[aria-label="删除运行 ${run.run_id}"]`), null);
  });
});

for (const commitFirst of [false, true]) {
  test(`armed batch deletion reports capture preemption ${commitFirst ? 'after a commit' : 'without any commits'}`, async () => {
    const first = row(1), second = row(2);
    const mutations = [];
    const pending = Promise.withResolvers();
    let rows = [first, second];
    const skipped = commitFirst ? [second.run_id] : [first.run_id, second.run_id];
    await mount(archive(), { invoke: async (method, params) => {
      if (method === 'runs.archive') return { available: true, entries: rows, next_cursor: null };
      assert.equal(method, 'runs.archive_delete');
      mutations.push(params);
      return pending.promise;
    } }, async (doc, render) => {
      await click(control(doc, '选当前页'));
      assert.equal(control(doc, '批量删除').disabled, false);
      await click(control(doc, '批量删除'));
      const confirm = control(dialog(doc), '确认永久删除');
      assert.equal(confirm.disabled, false);
      await click(confirm);
      assert.deepEqual(mutations, [{ run_ids: [first.run_id, second.run_id] }]);
      await render(archive({ available: false, captureActive: true }));
      if (commitFirst) rows = [second];
      await act(async () => pending.resolve(deleteReport({ deleted_run_ids: commitFirst ? [first.run_id] : [], unattempted_run_ids: skipped })));
      assert.equal(dialog(doc), null);
      await render(archive());
      const report = doc.querySelector(commitFirst ? '.develop-archive .success-banner' : '.develop-archive [role="alert"]');
      assert.ok(report, 'missing capture preemption report');
      assert.ok(report.textContent.includes(`有 ${skipped.length} 条因正在录音暂未删除，请稍后重试`));
      if (commitFirst) assert.match(report.textContent, /已删除 1 条运行记录/);
      assert.deepEqual([...doc.querySelectorAll('input[name="archive-run"]:checked')].map(input => input.getAttribute('aria-label')),
        skipped.map(id => `选择运行 ${id}`));
    });
  });
}

test('an unavailable archive reports capture or backend unavailability rather than standby', async () => {
  await mount(archive({ available: false }), {}, async doc => {
    assert.equal(doc.querySelector('.develop-archive-empty').textContent, '当前录音正在进行或后端暂不可用。');
    assert.equal(byId(doc, 'archive-factory-lock-banner'), null);
  });
});

const picked = { config_id: '7', config_generation: null, config_name: '样品配置', source_token: uuid(5), run_id: 'SAMPLE-WAV_20261203_083015_A3F9K2', audio_id: uuid(7), save_job_id: uuid(8),
  file_name: '样品.wav', sample_rate: 48000, wav_channels: 1, frames: '48000', default_start_seconds: 0, default_duration_seconds: 1,
  default_start_frame: '0', default_end_frame: '48000', selected_channels: [0], container_format: 'WAV_PCM', bits_per_sample: 16, valid_bits_per_sample: 16 };

const importView = (blocked, lockBlocked = false) => h(DevelopOfflineImport, { blocked, lockBlocked, disabledTitle: lockBlocked ? importTitle : undefined });
const readbackButton = doc => control(dialog(doc), '核对导入状态');
const importBackend = (save, read) => async (method, params) => {
  switch (method) {
    case 'test.config_choices': return { choices: [config], next_cursor: null };
    case 'develop.import_audio_pick_source': return { canceled: false, source: picked };
    case 'develop.import_audio_save': return save(params);
    case 'develop.import_audio_status': return read(params);
    default: return unexpected(method);
  }
};
async function chooseImport(doc) {
  await click(control(doc, '导入音频分析'));
  await field(dialog(doc).querySelector('select'), '7');
  await click(control(dialog(doc), '选择 WAV 文件'));
}

test('archive opens offline import and registers the picked WAV', async () => {
  const saves = [];
  const registered = { ...picked, phase: 'registered', receipt: {
    run_id: picked.run_id, audio_id: picked.audio_id, save_job_id: picked.save_job_id, analysis_submitted: false,
    registration: 'registered', sample_rate_hz: picked.sample_rate, channel_count: picked.wav_channels, frame_count: Number(picked.frames), warnings: [],
  } };
  let reads = 0;
  const invokeImport = importBackend(params => { saves.push(params); return registered; }, () => registered);
  await mount(archive(), { invoke: async (method, params) => {
    if (method === 'runs.archive') { reads++; return { available: true, entries: [row(1)], next_cursor: null }; }
    if (method === 'develop.import_audio_release') return { released: true };
    return invokeImport(method, params);
  } }, async doc => {
    await chooseImport(doc);
    const save = control(dialog(doc), '导入 WAV');
    assert.equal(save.disabled, false);
    await click(save);
    assert.deepEqual(saves.map(params => params.source_token), [picked.source_token]);
    assert.match(dialog(doc).textContent, /录音已保存，待分析/);
    assert.equal(reads, 2, 'refresh archive after registration');
  });
});

test('archive capture blocks new WAV imports without blocking readback or release', async () => {
  const selected = { ...picked, phase: 'selected' };
  const saves = [], reads = [], releases = [];
  const invokeImport = importBackend(params => { saves.push(params); return selected; }, params => { reads.push(params); return selected; });
  await mount(archive(), { invoke: async (method, params) => {
    if (method === 'runs.archive') return { available: true, entries: [], next_cursor: null };
    if (method === 'develop.import_audio_release') { releases.push(params); return { ...selected, released: true }; }
    return invokeImport(method, params);
  } }, async (doc, render) => {
    await chooseImport(doc);
    const save = control(dialog(doc), '导入 WAV');
    assert.equal(save.disabled, false);
    await render(archive({ captureActive: true }));
    assert.equal(control(dialog(doc), '更换 WAV 文件').disabled, true);
    assert.equal(save.disabled, true);
    await submit(save.form);
    assert.deepEqual(saves, []);
    await render(archive());
    await click(save);
    assert.equal(saves.length, 1);
    const token = { source_token: picked.source_token };
    assert.deepEqual(reads, [token]);

    await render(archive({ captureActive: true }));
    const readback = readbackButton(doc);
    const discard = control(dialog(doc), '放弃本次选择');
    assert.equal(readback.disabled, false);
    assert.equal(discard.disabled, false);
    await click(readback);
    assert.deepEqual(reads, [token, token]);
    await click(discard);
    assert.deepEqual(releases, [token]);
  });
});

test('offline import disables open-modal mutations and manual readback during the PLC lock', async () => {
  const selected = { ...picked, phase: 'selected' };
  let saves = 0;
  const reads = [];
  await mount(importView(false), { invoke: importBackend(() => { saves++; return selected; }, params => {
    reads.push(params); return selected;
  }) }, async (doc, render) => {
    const opener = control(doc, '导入音频分析');
    await chooseImport(doc);
    assert.equal(control(dialog(doc), '导入 WAV').disabled, false);
    // The explicit lock must guard the modal even independently of the ordinary block.
    await render(importView(false, true));
    assert.ok(control(dialog(doc), '更换 WAV 文件').disabled);
    assert.ok(control(dialog(doc), '导入 WAV').disabled);
    await submit(dialog(doc).querySelectorAll('form')[1]);
    assert.equal(saves, 0);
    await render(importView(false));
    await click(control(dialog(doc), '导入 WAV'));
    assert.equal(saves, 1);
    const target = { source_token: picked.source_token };
    assert.deepEqual(reads, [target]);
    await render(importView(true, true));
    assert.ok(control(dialog(doc), '放弃本次选择').disabled);
    assert.ok(readbackButton(doc).disabled);
    assert.equal(readbackButton(doc).title, 'PLC 已连接，已暂停核对导入状态；断开连接后可继续核对。');
    await click(readbackButton(doc));
    assert.deepEqual(reads, [target]);
    await render(importView(true));
    assert.equal(readbackButton(doc).disabled, false);
    await click(readbackButton(doc));
    assert.deepEqual(reads, [target, target]);
    assert.match(dialog(doc).textContent, /尚未读到保存回执/);
    await render(importView(true, true));
    await click(control(dialog(doc), '关闭'));
    assert.equal(dialog(doc), null);
    assert.ok(opener.disabled);
    assert.equal(opener.title, importTitle);
    await click(opener);
    assert.equal(dialog(doc), null);
    assert.deepEqual(reads, [target, target]);
    await render(importView(true));
    assert.equal(opener.disabled, false);
    await click(opener);
    assert.match(dialog(doc).textContent, /尚未读到保存回执/);
    assert.deepEqual(reads, [target, target, target]);
    assert.equal(saves, 1);
  });
});

test('offline import defers post-save readback until disarm if the PLC locks during save', async () => {
  let finishSave;
  const saving = new Promise(resolve => { finishSave = resolve; });
  const reads = [];
  await mount(importView(false), { invoke: importBackend(() => saving, params => {
    reads.push(params); return { ...picked, phase: 'selected' };
  }) }, async (doc, render, _tick, flushTimeouts) => {
    await chooseImport(doc);
    await click(control(dialog(doc), '导入 WAV'));
    assert.match(dialog(doc).textContent, /正在保存原 WAV/);
    await render(importView(true, true));
    await act(async () => finishSave({ ...picked, phase: 'saving' }));
    await flushTimeouts();
    assert.deepEqual(reads, []);
    assert.ok(readbackButton(doc).disabled);
    assert.ok(dialog(doc).textContent.includes(picked.run_id));

    await render(importView(true));
    assert.deepEqual(reads, [{ source_token: picked.source_token }]);
    assert.match(dialog(doc).textContent, /尚未读到保存回执/);
    assert.equal(dialog(doc).querySelector('[role="alert"]'), null);
  });
});

test('offline import pauses an already scheduled saving poll and resumes it on disarm', async () => {
  let phase = 'saving';
  const reads = [];
  await mount(importView(false), { invoke: importBackend(() => ({ ...picked, phase }), params => {
    reads.push(params); return { ...picked, phase };
  }) }, async (doc, render, _tick, flushTimeouts) => {
    await chooseImport(doc);
    await click(control(dialog(doc), '导入 WAV'));
    const target = { source_token: picked.source_token };
    assert.deepEqual(reads, [target]);
    assert.match(dialog(doc).textContent, /正在保存原 WAV/);
    await flushTimeouts();
    assert.deepEqual(reads, [target, target], 'unlocked saving state polls for a receipt');
    await render(importView(true, true));
    await flushTimeouts();
    assert.deepEqual(reads, [target, target]);
    assert.ok(readbackButton(doc).disabled);

    phase = 'selected';
    await render(importView(true));
    assert.deepEqual(reads, [target, target, target]);
    assert.match(dialog(doc).textContent, /尚未读到保存回执/);
    assert.equal(dialog(doc).querySelector('[role="alert"]'), null);
  });
});

const protocol = (input_sn, output_sn, sealed = false) => ({ schema: 'develop-plc-protocols/v1', stations: [{
  config_id: '7', plc_id: '8', config_generation: null, revision: '1', protocol_reference: '现场程序',
  handshake: 'held_request_until_reset_and_finish', timing_authority: 'host_observed_cursor', error_encoding: { kind: 'int16' },
  capacities: { input_sn, output_sn, input_model: null, output_model: null }, ...(sealed ? { layout_sha256: 'b'.repeat(64) } : {}),
}] });
const commissioning = () => h(DevelopPlcCommissioning, { blocked: false, onDialogChange: noop });

test('editable PLC protocol requires result SN capacity of at least 15 and an input SN', async () => {
  const drafts = [];
  await mount(commissioning(), { invoke: async (method, params) => {
    if (method === 'develop.factory_protocol_status') return { installed: false };
    assert.equal(method, 'develop.factory_protocol_draft');
    drafts.push(params.document);
    return protocol(15, 15, true);
  }, invokePlcSettings: async () => ({ ok: false, error: { message: '工位地址不可用' } }) }, async doc => {
    await click(control(doc, '现场 PLC 协议'));
    const modal = dialog(doc);
    const preview = async (input, output) => {
      await field(modal.querySelector('textarea'), JSON.stringify(protocol(input, output)));
      await click(control(modal, '生成只读预览'));
    };
    await preview(15, 14);
    assert.deepEqual(drafts, []);
    assert.equal(modal.querySelector('[role="alert"]').textContent, '第 1 个工位的结果 SN 容量无效。');
    const capacityHelp = [...modal.querySelectorAll('details li')].find(item => item.querySelector('code')?.textContent === 'output_sn');
    assert.equal(capacityHelp.textContent, 'output_sn 对应结果 SN地址 res_sn_code_offset（15–254）');
    await preview(null, 15);
    assert.deepEqual(drafts, []);
    assert.equal(modal.querySelector('[role="alert"]').textContent, '配置结果 SN 容量时必须同时配置输入 SN 容量');
    await preview(15, 15);
    assert.deepEqual(drafts, [protocol(15, 15)]);
    assert.match(modal.querySelector('[aria-label="工位预览"]').textContent, /结果 SN 15/);
  });
});

test('commissioning displays and edits a stored registry larger than the arm group', async () => {
  const document = protocol(15, 15, true);
  const [station] = document.stations;
  document.stations = Array.from({ length: 256 }, (_, index) => ({
    ...station, config_id: String(index + 1), plc_id: String(index + 10 + (index < 7 ? 1 : 0)),
    config_generation: (index + 1).toString(16).padStart(32, '0'),
    protocol_reference: 'Site protocol '.repeat(6) + 'v5 rev',
    error_encoding: { kind: 's7_string', capacity: 8 },
  }));
  let draft;
  await mount(commissioning(), { invoke: async (method, params) => {
    if (method === 'develop.factory_protocol_draft') {
      draft = params.document;
      throw new Error('fixture ends after draft submission');
    }
    assert.equal(method, 'develop.factory_protocol_status');
    return { installed: true, path: 'develop_plc_protocols.json', sha256: 'a'.repeat(64), document };
  } }, async doc => {
    await click(control(doc, '现场 PLC 协议'));
    const modal = dialog(doc);
    const registered = modal.querySelector('[aria-label="已登记的工位"]');
    assert.ok(registered);
    assert.match(registered.textContent, /配置 8 · PLC 17/);
    assert.match(registered.textContent, /配置 256 · PLC 265/);
    await click(control(modal, '更新现场协议'));
    const editor = modal.querySelector('textarea');
    const source = editor.value;
    assert.equal(editor.maxLength, 512 * 1024);
    assert.ok(Buffer.byteLength(source) > 128 * 1024 && Buffer.byteLength(source) <= 512 * 1024,
      'the full pretty-printed document must fit the draft input');
    const editable = JSON.parse(source);
    assert.deepEqual(editable.stations, document.stations.map(({ layout_sha256, ...wire }) => wire));
    await click(control(modal, '生成只读预览'));
    assert.deepEqual(draft, editable);
  });
});

for (const [input, output] of [[15, 10], [null, 16]]) {
  test(`installed protocol remains readable and repairable with input SN ${input} and result SN ${output}`, async () => {
    const document = protocol(input, output, true);
    await mount(commissioning(), { invoke: async method => {
      assert.equal(method, 'develop.factory_protocol_status');
      return { installed: true, path: 'develop_plc_protocols.json', sha256: 'a'.repeat(64), sn_warning: true, document };
    } }, async doc => {
      await click(control(doc, '现场 PLC 协议'));
      const modal = dialog(doc);
      assert.match(modal.querySelector('[aria-label="已登记的工位"]').textContent, new RegExp(`结果 SN ${output}`));
      assert.ok([...modal.querySelectorAll('[role="status"], [role="alert"]')].some(node => node.textContent.includes('更新现场协议')));
      await click(control(modal, '更新现场协议'));
      assert.deepEqual(JSON.parse(modal.querySelector('textarea').value), protocol(input, output));
    });
  });
}
