const { before, after, test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const React = require('react');
const { createRoot } = require('react-dom/client');
const { JSDOM } = require('jsdom');

let server;
let cacheDir;
let Controls;
let useDevelopFactory;
before(async () => {
  const { createServer } = await import('vite');
  cacheDir = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-plc-recovery-test-'));
  server = await createServer({ root: path.resolve(__dirname, '..'), cacheDir,
    server: { middlewareMode: true, hmr: false }, appType: 'custom', logLevel: 'silent' });
  ({ DevelopPlcProductionControls: Controls } = await server.ssrLoadModule('/src/DevelopPlcProductionControls.tsx'));
  ({ useDevelopFactory } = await server.ssrLoadModule('/src/developFactory.tsx'));
});
after(async () => {
  await server?.close();
  if (cacheDir) fs.rmSync(cacheDir, { recursive: true, force: true });
});

const idle = { phase: 'idle', arm_id: null, can_disarm: false, detail: null, stations: [] };
const fault = { ...idle, phase: 'faulted', detail: 'PLC 7 有一次写入结果待核对' };
const pending = [
  { plc_id: '7', route: '127.0.0.1:102/0/1/5', kind: 'reset', run_id: 'run-a' },
  { plc_id: '18', route: '127.0.0.1:102/0/1/8', kind: 'result_commit', run_id: 'run-b' },
];
const recovery = '确认现场正常并重置待核对状态';
const hint = '请确认以上所有现场 PLC 已处于待机状态后重置；原待核对日志会自动归档备份。';

async function withControls(invoke, run) {
  const dom = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  const globals = { window: dom.window, document: dom.window.document, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  dom.window.backend = { invoke };
  const container = dom.window.document.getElementById('root');
  const root = createRoot(container);
  const owner = {};
  let factory;
  function ConnectedControls({ canConnect, canReconcile }) {
    factory = useDevelopFactory(owner, true);
    return React.createElement(Controls, { factory, configs: [], observation: null, canConnect, canReconcile, canDisconnect: true });
  }
  try {
    await run({
      render: (canConnect, canReconcile) => React.act(async () => root.render(React.createElement(ConnectedControls, { canConnect, canReconcile }))),
      refresh: () => React.act(async () => factory.refresh()),
      reconcile: () => React.act(async () => factory.reconcilePending([])),
      button: text => [...container.querySelectorAll('button')].find(button => button.textContent === text),
      text: () => container.textContent,
      statusText: () => container.querySelector('[aria-label="PLC 工厂状态"]')?.textContent,
    });
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [name, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor); else delete globalThis[name];
    }
  }
}

for (const initial of [fault, idle]) {
  test(`factory ${initial.phase} shows all pending PLC routes and requires full-scope confirmation`, async () => {
    let status = { ...initial, pending_receipts: pending };
    let finish;
    const calls = [];
    await withControls(async (method, params) => {
      if (method === 'develop.factory_status') return status;
      if (method === 'develop.factory_reconcile_pending') {
        calls.push(params);
        return new Promise(resolve => { finish = resolve; });
      }
      throw new Error(`unexpected RPC: ${method}`);
    }, async ({ render, button, text, statusText, reconcile }) => {
      await render(false, true);
      if (initial.detail) {
        assert.ok(text().includes(initial.detail));
        assert.equal(statusText(), '连接异常');
      }
      for (const row of pending) assert.ok(text().includes(`PLC ${row.plc_id} (${row.route})`));
      assert.equal(button(recovery), undefined);

      for (const permission of [undefined, false]) {
        await render(true, permission);
        assert.ok(!button(recovery), 'recovery must be hidden without maintenance permission');
        assert.ok(text().includes('请联系工程师或管理员核对现场 PLC 并重置待核对状态。'));
        for (const row of pending) assert.ok(text().includes(`PLC ${row.plc_id} (${row.route})`));
      }

      await render(true, true);
      assert.ok(text().includes(hint));
      const confirm = button(recovery);
      assert.ok(confirm);
      await React.act(async () => { confirm.click(); confirm.click(); });
      assert.deepEqual(calls, [{ expected_routes: pending.map(row => row.route) }]);
      assert.equal(button(recovery), undefined);
      assert.equal(statusText(), '处理中');
      status = { ...idle, pending_receipts: [] };
      await React.act(async () => finish(status));
      assert.ok(!text().includes(fault.detail));
      for (const row of pending) assert.ok(!text().includes(row.route));
      assert.equal(button(recovery), undefined);
      await reconcile();
      assert.equal(calls.length, 1);
    });
  });
}

test('a stale route acknowledgment refreshes the list without replaying reconciliation', async () => {
  let status = { ...idle, pending_receipts: pending.slice(0, 1) };
  const calls = [];
  await withControls(async (method, params) => {
    if (method === 'develop.factory_status') return status;
    if (method === 'develop.factory_reconcile_pending') {
      calls.push(params);
      throw Object.assign(new Error('待核对的 PLC 路由已变化，请刷新后重新核对'), { code: 'PLC_RECEIPT_CHANGED' });
    }
    throw new Error(`unexpected RPC: ${method}`);
  }, async ({ render, button, text }) => {
    await render(true, true);
    assert.ok(button(recovery));
    assert.ok(!text().includes(pending[1].route));
    status = { ...idle, pending_receipts: pending };
    await React.act(async () => button(recovery).click());
    assert.deepEqual(calls, [{ expected_routes: [pending[0].route] }]);
    assert.ok(text().includes('待核对的 PLC 路由已变化，请刷新后重新核对'));
    assert.ok(text().includes(pending[1].route));
    assert.ok(button(recovery), 'the refreshed list requires a new confirmation');
  });
});

test('pending PLC routes become visible on status after disarm', async () => {
  let status = { ...idle, phase: 'armed', arm_id: 'arm-1', can_disarm: true };
  await withControls(async (method, params) => {
    if (method === 'develop.factory_status') return status;
    if (method === 'develop.factory_disarm') {
      assert.deepEqual(params, { arm_id: 'arm-1' });
      status = { ...idle, pending_receipts: pending };
      return idle; // The disarm reply itself need not include the new field.
    }
    throw new Error(`unexpected RPC: ${method}`);
  }, async ({ render, refresh, button, text }) => {
    await render(true, true);
    assert.equal(button(recovery), undefined);
    const disarm = button('断开连接');
    assert.ok(disarm);
    await React.act(async () => disarm.click());
    assert.equal(button(recovery), undefined);
    await refresh();
    assert.ok(button(recovery));
    for (const row of pending) assert.ok(text().includes(`PLC ${row.plc_id} (${row.route})`));
  });
});

test('arming with ungenerated TestConfigChoice accepts backend station config_generation so disarm and unlock never deadlock', async () => {
  let status = { ...idle, pending_receipts: [] };
  const observation = {
    key: '[{"config_id":"1"}]',
    observation: 'current',
    bindingValidated: true,
    error: '',
    rows: [{ config_id: '1', plc_id: '1', station: '右侧', phase: 'connected', connect_on_startup: true }],
  };
  const dom = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  const globals = { window: dom.window, document: dom.window.document, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  dom.window.backend = {
    invoke: async (method, params) => {
      if (method === 'develop.factory_status') return status;
      if (method === 'develop.factory_arm') {
        assert.deepEqual(params, { selections: [{ config_id: '1', plc_id: '1' }] });
        status = { phase: 'preparing', arm_id: 'arm-gen-1', can_disarm: true, detail: null, stations: [] };
        return status;
      }
      if (method === 'develop.factory_disarm') {
        assert.deepEqual(params, { arm_id: 'arm-gen-1' });
        status = { ...idle, pending_receipts: [] };
        return status;
      }
      throw new Error(`unexpected RPC: ${method}`);
    },
  };
  const container = dom.window.document.getElementById('root');
  const root = createRoot(container);
  const owner = {};
  let factory;
  function Probe() {
    factory = useDevelopFactory(owner, true);
    return React.createElement(Controls, {
      factory,
      configs: [{ config_id: '1', config_name: '董源 6CH 默认测试配置' }],
      observation,
      canConnect: true,
      canDisconnect: true,
    });
  }
  try {
    await React.act(async () => root.render(React.createElement(Probe)));
    const connect = [...container.querySelectorAll('button')].find(btn => btn.textContent === '连接 PLC');
    assert.ok(connect && !connect.disabled);
    await React.act(async () => connect.click());
    // Backend activates station and reports its derived 32-hex config_generation.
    status = {
      phase: 'armed',
      arm_id: 'arm-gen-1',
      can_disarm: true,
      can_local_capture: true,
      detail: null,
      stations: [{ config_id: '1', config_generation: '0123456789abcdef0123456789abcdef', plc_id: '1', phase: 'ready', run_id: null, run_phase: null, detail: null, workorder: null }],
      pending_receipts: [],
    };
    await React.act(async () => factory.refresh());
    assert.equal(factory.view.confirmed, true, 'armed snapshot with backend config_generation must stay confirmed');
    assert.equal(factory.view.statusError, '');
    const disarm = [...container.querySelectorAll('button')].find(btn => btn.textContent === '断开连接');
    assert.ok(disarm && !disarm.disabled, 'disconnect button must stay enabled');
    await React.act(async () => disarm.click());
    assert.equal(factory.locked, false, 'factory must unlock cleanly after disarm');
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [name, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor); else delete globalThis[name];
    }
  }
});
