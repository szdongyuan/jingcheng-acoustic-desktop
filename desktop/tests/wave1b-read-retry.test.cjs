const assert = require('node:assert/strict');
const { realpathSync } = require('node:fs');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { after, before, test } = require('node:test');
const { JSDOM } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));
const reactClient = realpathSync.native(require.resolve('react-dom/client'));

let server, backend, PlcSettings, ConfigPlcDialog, ProcessPlcPanel, TorqueConfigDialog, TorqueRulesDialog;
let DevelopPlcCommissioning, DevelopPlcProductionControls;
before(async () => {
  const vite = pathToFileURL(realpathSync.native(require.resolve('vite/package.json')));
  const { createServer } = await import(new URL('./dist/node/index.js', vite));
  server = await createServer({ root: realpathSync.native(path.resolve(__dirname, '..')),
    server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  backend = await server.ssrLoadModule('/src/backend.ts');
  ({ PlcSettings } = await server.ssrLoadModule('/src/PlcSettings.tsx'));
  ({ ConfigPlcDialog } = await server.ssrLoadModule('/src/ConfigPlcDialog.tsx'));
  ({ ProcessPlcPanel } = await server.ssrLoadModule('/src/ProcessPlcPanel.tsx'));
  ({ TorqueConfigDialog, TorqueRulesDialog } = await server.ssrLoadModule('/src/TorqueDialogs.tsx'));
  ({ DevelopPlcCommissioning } = await server.ssrLoadModule('/src/DevelopPlcCommissioning.tsx'));
  ({ DevelopPlcProductionControls } = await server.ssrLoadModule('/src/DevelopPlcProductionControls.tsx'));
});
after(() => server?.close());

const phrases = ['已有后台查询或判定正在执行', '已有后台保存或导出任务正在执行', '同时进行的后台查询过多', '已有后台操作正在完成'];
const ok = value => ({ ok: true, value });
const failure = (code = 'BACKEND_BUSY', message = phrases[0], requestMayHaveBeenSent = false) =>
  ({ ok: false, error: { code, message, requestMayHaveBeenSent } });
const noop = () => {};

test('recognizes all busy copies without confusing unrelated structured failures', () => {
  assert.equal(backend.isBackendBusyError(failure('BACKEND_BUSY', 'busy')), true);
  assert.equal(backend.isBackendBusyError(Object.assign(new Error('busy'), { code: 'BACKEND_BUSY' })), true);
  for (const phrase of phrases) {
    assert.equal(backend.isBackendBusyError(failure('BRIDGE_UNCERTAIN', `IPC: ${phrase}`)), true);
    assert.equal(backend.isBackendBusyError(new Error(`IPC: ${phrase}`)), true);
    assert.equal(backend.isBackendBusyError(failure('FORBIDDEN', phrase)), false);
  }
  assert.equal(backend.isBackendBusyError(new Error('network unavailable')), false);
});

test('retries mixed failures at most three times and preserves the terminal result or exception', async () => {
  const opts = { isActive: () => true, baseDelayMs: 0 };
  const replies = [failure(), failure('BRIDGE_UNCERTAIN', phrases[2]), new Error(phrases[3]), ok(7)];
  assert.deepEqual(await backend.retryReadOnBackendBusy(async () => {
    const next = replies.shift();
    if (next instanceof Error) throw next;
    return next;
  }, opts), ok(7));
  let calls = 0;
  const busy = failure();
  assert.equal(await backend.retryReadOnBackendBusy(async () => { calls++; return busy; }, opts), busy);
  assert.equal(calls, 4);
  const denied = new Error('permission denied');
  calls = 0;
  await assert.rejects(backend.retryReadOnBackendBusy(async () => { calls++; throw denied; }, opts), error => error === denied);
  assert.equal(calls, 1);
});

test('an inactive read does not start or deliver an in-flight reply', async () => {
  let active = true;
  let calls = 0;
  let settle;
  const options = { isActive: () => active };
  const request = () => { calls++; return new Promise(resolve => { settle = resolve; }); };
  const reading = backend.retryReadOnBackendBusy(request, options);
  active = false;
  settle(ok(7));
  assert.equal(await reading, undefined);
  assert.equal(await backend.retryReadOnBackendBusy(request, options), undefined);
  assert.equal(calls, 1);
});

async function mount(component, rpc, work) {
  const { window } = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  const doc = window.document;
  const globals = { window, document: doc, navigator: window.navigator, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  window.backend = { invoke: rpc, invokePlcSettings: rpc, onEvent: () => noop };
  const root = require(reactClient).createRoot(doc.querySelector('#root'));
  const render = element => act(async () => root.render(element));
  const tick = () => act(async () => new Promise(resolve => setTimeout(resolve, 110)));
  try {
    await render(component);
    await work(doc, tick, render);
  } finally {
    await act(async () => root.unmount());
    window.close();
    for (const name of Object.keys(globals)) {
      if (previous[name]) Object.defineProperty(globalThis, name, previous[name]);
      else delete globalThis[name];
    }
  }
}
const click = (scope, text) => act(async () => {
  const node = [...scope.querySelectorAll('button')].find(button => button.textContent.trim() === text);
  assert.ok(node, `missing button: ${text}`);
  assert.equal(node.disabled, false, text);
  node.click();
});
const modal = doc => doc.querySelector('[role="dialog"]');
const submit = form => act(async () => form.dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
const field = (node, value) => act(async () => {
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(node), 'value').set.call(node, value);
  node.dispatchEvent(new window.Event('input', { bubbles: true }));
});
const profile = { name: '工位甲', ip: '127.0.0.1', rack: 0, slot: 1, db_number: 1,
  poll_interval_ms: 200, reconnect_interval_ms: 3000, offsets: {}, connect_on_startup: false };
const catalog = [{ plc_id: '8', name: profile.name, ip: profile.ip }];
const profileReply = ok({ plc_id: '8', revision: 'profile-revision', binding_count: 0, profile });
const bindingReply = ok({ config_id: '7', plc_id: '8', revision: 'binding-revision', requires_plc: false, profiles: catalog });
function busyOnce(count, reply) {
  if (count === 1) throw new Error(phrases[2]);
  return reply;
}

test('PLC inventory, editor, link preflight and uncertain readback retry; link mutation runs once', async () => {
  const calls = [];
  let changing = false;
  let connected = false;
  const counts = new Map();
  await mount(h(PlcSettings, { supported: true, permitted: true, linksSupported: true, blocked: false }), async method => {
    calls.push(method);
    const key = `${method}:${changing}`;
    const count = (counts.get(key) ?? 0) + 1;
    counts.set(key, count);
    if (method === 'plc.profiles') return busyOnce(count, ok({ profiles: catalog }));
    if (method === 'plc.profile_status') return busyOnce(count, profileReply);
    if (method === 'plc.link_status') return busyOnce(count, ok({ links: connected ? [{ plc_id: '8', phase: 'connected', detail: null }] : [], detail: null }));
    assert.equal(method, 'plc.set_link');
    connected = true;
    return failure('BRIDGE_UNCERTAIN', phrases[1], true);
  }, async (doc, tick) => {
    await tick();
    await tick();
    assert.deepEqual(calls, ['plc.profiles', 'plc.profiles', 'plc.link_status', 'plc.link_status']);
    await click(doc, '编辑 PLC');
    await tick();
    assert.ok([...modal(doc).querySelectorAll('input')].some(input => input.value === profile.name));
    await click(modal(doc), '取消');
    changing = true;
    const start = calls.length;
    await click(doc, '连接 PLC');
    await tick();
    await tick();
    assert.deepEqual(calls.slice(start), ['plc.profile_status', 'plc.profile_status', 'plc.set_link', 'plc.link_status', 'plc.link_status']);
    assert.match(doc.body.textContent, /已核对 PLC 连接状态/);
  });
});

test('binding reads retry but a busy update is not replayed', async () => {
  const calls = [];
  await mount(h(ConfigPlcDialog, { configId: '7', canEdit: true, onClose: noop, onSaved: noop }), async method => {
    calls.push(method);
    return method === 'config.plc_status' ? busyOnce(calls.length, bindingReply) : failure();
  }, async (doc, tick) => {
    await tick();
    assert.equal(modal(doc).querySelector('select').value, '8');
    await submit(modal(doc).querySelector('form'));
    await tick();
    assert.deepEqual(calls, ['config.plc_status', 'config.plc_status', 'config.update_plc']);
  });
});

test('process and torque dialogs retry busy reads and stop retrying when removed', async () => {
  const offsets = Object.fromEntries(['load_cw_scan_offset', 'load_cw_load_offset', 'load_pause_offset',
    'load_ccw_scan_offset', 'load_ccw_load_offset', 'load_to_noload_waiting_time_offset', 'switch_sound_cw_1_offset',
    'switch_sound_ccw_1_offset', 'switch_sound_cw_2_offset', 'switch_sound_ccw_2_offset', 'noload_cw_offset',
    'noload_pause_offset', 'noload_ccw_offset'].map(key => [key, '']));
  for (const [method, element, preview, opened] of [
    ['plc.process_settings', h(ProcessPlcPanel, { blocked: false, onDialogChange: noop }), ok({ revision: 'p1', settings: {
      process_ip: '127.0.0.1', process_db_number: '1', process_reconnect_interval_ms: '2000', offsets } }), '工艺 PLC'],
    ['plc.torque_config_get', h(TorqueConfigDialog, { plcId: '8', onClose: noop }), ok({ enabled: true, torque_offset: '120' })],
    ['plc.torque_rules_list', h(TorqueRulesDialog, { onClose: noop }), ok({ rules: [] })],
  ]) {
    let reads = 0;
    await mount(element, async name => {
      assert.equal(name, method);
      return ++reads === 1 ? failure() : preview;
    }, async (doc, tick) => {
      if (opened) await click(doc, opened);
      await tick();
      assert.equal(reads, 2, method);
      assert.equal(modal(doc).querySelector('[role="alert"]'), null, method);
    });
    reads = 0;
    await mount(element, async name => { assert.equal(name, method); reads++; return failure(); }, async (doc, tick, render) => {
      if (opened) await click(doc, opened);
      assert.equal(reads, 1);
      await render(null);
      await tick();
      assert.equal(reads, 1, method);
    });
  }
});

test('commissioning retries protocol status and both station reads, not a failed draft', async () => {
  const proposed = { schema: 'develop-plc-protocols/v1', stations: [{ config_id: '7', plc_id: '8', config_generation: null,
    revision: '1', protocol_reference: '现场程序', handshake: 'held_request_until_reset_and_finish',
    timing_authority: 'host_observed_cursor', error_encoding: { kind: 'int16' },
    capacities: { input_sn: 15, output_sn: 15, input_model: null, output_model: null } }] };
  const sealed = { ...proposed, stations: proposed.stations.map(station => ({ ...station, layout_sha256: 'b'.repeat(64) })) };
  const calls = [];
  let rejectDraft = true;
  const view = h(DevelopPlcCommissioning, { blocked: false, onDialogChange: noop });
  await mount(view, async method => {
    calls.push(method);
    const count = calls.filter(call => call === method).length;
    if (method === 'develop.factory_protocol_status') return busyOnce(count, { installed: false });
    if (method === 'config.plc_status') return busyOnce(count, bindingReply);
    if (method === 'plc.profile_status') return busyOnce(count, profileReply);
    assert.equal(method, 'develop.factory_protocol_draft');
    if (rejectDraft) throw new Error(phrases[1]);
    return sealed;
  }, async (doc, tick) => {
    await click(doc, '现场 PLC 协议');
    await tick();
    await field(modal(doc).querySelector('textarea'), JSON.stringify(proposed));
    await click(modal(doc), '生成只读预览');
    await tick();
    assert.deepEqual(calls, ['develop.factory_protocol_status', 'develop.factory_protocol_status', 'develop.factory_protocol_draft']);
    rejectDraft = false;
    await click(modal(doc), '生成只读预览');
    await tick();
    await tick();
    assert.deepEqual(calls.slice(3), ['develop.factory_protocol_draft', 'config.plc_status', 'config.plc_status', 'plc.profile_status', 'plc.profile_status']);
    assert.match(modal(doc).querySelector('[aria-label="工位预览"]').textContent, /结果 SN 15/);
  });

  for (const update of [false, true]) {
    const mutation = update ? 'develop.factory_update_protocol' : 'develop.factory_install_protocol';
    const receiptReads = [];
    await mount(view, async method => {
      receiptReads.push(method);
      if (method === 'develop.factory_protocol_status') return update
        ? { installed: true, document: sealed, sha256: 'c'.repeat(64), path: 'protocol.json' } : { installed: false };
      if (method === 'develop.factory_protocol_draft') return sealed;
      if (method === 'config.plc_status') return bindingReply;
      if (method === 'plc.profile_status') return profileReply;
      assert.equal(method, mutation);
      throw new Error(phrases[1]);
    }, async (doc, tick) => {
      await click(doc, '现场 PLC 协议');
      if (update) await click(modal(doc), '更新现场协议');
      else await field(modal(doc).querySelector('textarea'), JSON.stringify(proposed));
      await click(modal(doc), '生成只读预览');
      const confirm = modal(doc).querySelector('input[type="checkbox"]');
      assert.equal(confirm.disabled, false);
      await act(async () => confirm.click());
      await click(modal(doc), update ? '确认更新现场协议' : '确认首次登记');
      await tick();
      assert.deepEqual(receiptReads.slice(-2), [mutation, 'develop.factory_protocol_status']);
      assert.equal(receiptReads.filter(method => method === mutation).length, 1);
    });
  }
});

test('limit sync retries only the binding read and submits once per station', async () => {
  const configs = [{ config_id: '7', config_name: '配置甲' }, { config_id: '9', config_name: '配置乙' }];
  const rows = configs.map((config, index) => ({ config_id: config.config_id, plc_id: String(index + 1),
    station: config.config_name, phase: 'disconnected', connect_on_startup: false }));
  const factory = { view: { snapshot: null, confirmed: true, command: null }, arm: noop, refresh: noop };
  const calls = [];
  await mount(h(DevelopPlcProductionControls, { configs, factory, canConnect: true, canSyncLimits: true,
    observation: { rows, observation: 'current', bindingValidated: true } }), async (method, { config_id }) => {
    calls.push([method, config_id]);
    if (method === 'config.plc_status') return calls.filter(([name, id]) => name === method && id === config_id).length === 1
      ? failure('BRIDGE_UNCERTAIN', phrases[3]) : bindingReply;
    assert.equal(method, 'plc.sync_limits');
    return config_id === '7' ? failure() : ok({ job: { phase: 'published' } });
  }, async (doc, tick) => {
    await click(doc, '下发限值');
    await tick();
    await tick();
    assert.deepEqual(calls, ['7', '9'].flatMap(id => [['config.plc_status', id], ['config.plc_status', id], ['plc.sync_limits', id]]));
    assert.match(doc.body.textContent, /部分工位限值下发完成/);
  });
});
