const { before, after, test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const React = require('react');
const { JSDOM } = require('jsdom');

// The npm test command lists entry points explicitly; include PLC recovery here.
require('./develop-factory-recovery.test.cjs');

let server;
let component;
let testPage;
let cacheDir;
before(async () => {
  const { createServer } = await import('vite');
  cacheDir = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-plc-test-'));
  server = await createServer({ root: path.resolve(__dirname, '..'), cacheDir,
    server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ DevelopPlcStandby: component } = await server.ssrLoadModule('/src/DevelopPlcStandby.tsx'));
  ({ TestPage: testPage } = await server.ssrLoadModule('/src/App.tsx'));
});

test('develop home uses its first configured station and reserves a disabled task selector without a capability banner', async () => {
  const dom = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  const globals = { window: dom.window, document: dom.window.document, navigator: dom.window.navigator, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  const starts = [];
  dom.window.backend = { invoke: async (method, params) => {
    if (method === 'develop.capture_status') return { phase:'idle' };
    if (method === 'develop.capture_start') {
      starts.push(params.config_id);
      return { phase:'preparing', run_id:'local-recording', config_id:params.config_id };
    }
    throw new Error(`unexpected ${method}`);
  } };
  const { createRoot } = require('react-dom/client');
  const root = createRoot(dom.window.document.getElementById('root'));
  try {
    await React.act(async () => root.render(React.createElement(testPage, {
      selectedConfigs: [{ config_id:'1', config_name:'配置 A' }, { config_id:'2', config_name:'配置 B' }],
      status: { database:{ ready:true, schema:'develop' }, recording:{ phase:'unavailable' },
        capabilities:{ develop_manual_recording:true } },
    })));
    const doc = dom.window.document;
    assert.equal(doc.querySelector('.legacy-dashboard .notice'), null);
    assert.equal(doc.querySelector('.test-config-selector'), null);
    const [taskSelector, ...extraSelectors] = doc.querySelectorAll('.control-panel select');
    assert.deepEqual(extraSelectors, []);
    assert.equal(taskSelector.getAttribute('aria-label'), '当前录音任务');
    assert.equal(taskSelector.disabled, true);
    assert.deepEqual([...taskSelector.options].map(option => option.textContent), ['仅单工位运行']);
    const manual = doc.querySelector('.develop-workorder-disclosure');
    assert.equal(manual.open, false);
    await React.act(async () => manual.querySelector('summary').click());
    assert.equal(manual.open, true);
    assert.equal(manual.querySelector('[placeholder="请输入条码"]').disabled, false);
    assert.equal(manual.querySelector('[placeholder="请输入产品型号"]').disabled, false);
    const start = [...doc.querySelectorAll('.control-panel button')].find(button => button.textContent.includes('开始测试'));
    assert.equal(start.disabled, false);
    await React.act(async () => start.click());
    assert.deepEqual(starts, ['1']);
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [name, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor); else delete globalThis[name];
    }
  }
});

test('develop statistics show abnormal counts and serialize refreshes without stale replies', async () => {
  const dom = new JSDOM('<div id="root"></div>', { url:'http://localhost/' });
  const globals = { window:dom.window, document:dom.window.document, navigator:dom.window.navigator, IS_REACT_ACT_ENVIRONMENT:true };
  const previous = Object.keys(globals).map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable:true });
  let finishFirst;
  let calls = 0;
  let invalid = false;
  dom.window.backend = { invoke:async method => {
    if (method === 'test.config_choices') return { choices:[], next_cursor:null, scanned:0 };
    if (method === 'test.today_statistics') {
      calls += 1;
      if (calls === 1) return new Promise(resolve => { finishFirst = resolve; });
      return { available:true, total:4, ok:1, ng:1, abnormal:invalid ? 1 : 2 };
    }
    throw new Error(`unexpected ${method}`);
  } };
  const { createRoot } = require('react-dom/client');
  const root = createRoot(dom.window.document.getElementById('root'));
  try {
    await React.act(async () => root.render(React.createElement(testPage, { status: {
      database:{ ready:true, schema:'develop' }, recording:{ phase:'unavailable' },
      capabilities:{ develop_today_statistics:true },
    } })));
    const card = [...dom.window.document.querySelectorAll('.legacy-test-left > section')]
      .find(section => section.querySelector('h2')?.textContent === '今日数据统计');
    const refresh = [...card.querySelectorAll('button')].find(button => button.textContent === '刷新');
    assert.equal(calls,1);
    await React.act(async () => { refresh.click(); refresh.click(); refresh.click(); });
    assert.equal(calls,1);
    await React.act(async () => finishFirst({ available:true, total:99, ok:99, ng:0, abnormal:0 }));
    assert.equal(calls,2);
    assert.match(card.textContent,/今日总测试数：4/);
    assert.match(card.textContent,/录制异常数：2/);
    assert.doesNotMatch(card.textContent,/99/);
    invalid = true;
    await React.act(async () => refresh.click());
    assert.match(card.textContent,/今日统计回执无效/);
    assert.match(card.textContent,/录制异常数：—/);
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [name, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor); else delete globalThis[name];
    }
  }
});
after(async () => {
  await server?.close();
  if (cacheDir && path.dirname(path.resolve(cacheDir)) === path.resolve(os.tmpdir())
      && path.basename(cacheDir).startsWith('jingchen-plc-test-')) fs.rmSync(cacheDir, { recursive: true, force: true });
});

test('two selected configurations show only their bound standby observations and unread workorders', async () => {
  const dom = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  const globals = { window: dom.window, document: dom.window.document, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  const calls = [];
  let resolveOld;
  dom.window.backend = { invoke(method, params) {
    calls.push([method, params]);
    if (params.selections[0]?.config_id === '1') return new Promise(resolve => { resolveOld = resolve; });
    return Promise.resolve({ observation: 'current', rows: [
      { config_id:'2', plc_id:'12', station:'PLC B', phase:'connected' },
      { config_id:'3', plc_id:'13', station:'PLC C', phase:'connecting' },
    ] });
  } };
  const { createRoot } = require('react-dom/client');
  const root = createRoot(dom.window.document.getElementById('root'));
  const config = id => ({ config_id:id, config_name:`配置 ${id}` });
  const render = selected => React.act(async () => root.render(React.createElement(component, { selected, supported:true, available:true })));
  try {
    await render([config('1')]);
    await render([config('2'), config('3')]);
    const text = () => dom.window.document.body.textContent;
    assert.match(text(), /PLC B/);
    assert.match(text(), /待机已连接/);
    assert.match(text(), /PLC C/);
    assert.match(text(), /正在连接/);
    assert.equal((text().match(/未读取/g) || []).length >= 6, true);
    assert.doesNotMatch(text(), /生产触发尚未开启/);
    assert.equal(dom.window.document.querySelectorAll('button').length, 0);
    await React.act(async () => resolveOld({ observation:'current', rows:[
      { config_id:'1', plc_id:'11', station:'旧 PLC', phase:'connected' },
    ] }));
    assert.doesNotMatch(text(), /旧 PLC/);
    assert.equal(calls.every(([method]) => method === 'develop.plc_standby'), true);
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [name, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor); else delete globalThis[name];
    }
  }
});
