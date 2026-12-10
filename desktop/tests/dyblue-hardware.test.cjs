const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const vm = require('node:vm');
const { before, after, test } = require('node:test');
const { JSDOM } = require('jsdom');
const ts = require('typescript');
const { act, createElement: h, StrictMode } = require(fs.realpathSync.native(require.resolve('react')));
const reactClient = fs.realpathSync.native(require.resolve('react-dom/client'));

let server, backend, hardware, model, readings;
before(async () => {
  const vite = pathToFileURL(fs.realpathSync.native(require.resolve('vite/package.json')));
  const { createServer } = await import(new URL('./dist/node/index.js', vite));
  server = await createServer({ root: fs.realpathSync.native(path.resolve(__dirname, '..')),
    server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  backend = await server.ssrLoadModule('/src/backend.ts');
  model = await server.ssrLoadModule('/src/audioChannelModel.ts');
  readings = await server.ssrLoadModule('/src/audioReadings.ts');
  hardware = await server.ssrLoadModule('/src/DevelopManagedInputs.tsx');
});
after(() => server?.close());

const rpc = Object.fromEntries(['managed_inputs', 'channel_workbench_get', 'channel_workbench_save', 'native_binding',
  'bind_native_input', 'enumerate', 'register_managed_input', 'rename_managed_input', 'save_managed_calibration',
  'remove_managed_input', 'calibration_start', 'calibration_status', 'calibration_apply',
  'dyblue_endpoints_get', 'dyblue_endpoints_save'].map(key => [key, `devices.${key}`]));
const rates = [8000, 12800, 16000, 20480, 25600, 32000, 44100, 48000, 51200, 96000, 102400];
const ranges = [10, 5, 2.5, 1, 0.5, 0.1, 0.02];
const repairOnly = '量程变更已同步至磁盘，其余修改未确认，已加载最新状态';
const ok = value => ({ ok: true, value });
const reject = (code, requestMayHaveBeenSent = false) => ({ ok: false, error: { code, message: code, requestMayHaveBeenSent } });
const timeout = () => reject('TIMEOUT', true);
const noop = () => {};
const bump = rev => String(Number(rev) + 1);
const correction = sens => 20 * Math.log10(1 / (sens / 1000) / 0.00002);
const device = (host = 'Dyblue') => ({ host, id: `${host.toLowerCase()}:1`, name: `${host} input`,
  formats: [{ channels: 2, min_sample_rate: 4000, max_sample_rate: 102400, sample_format: 'F32' }] });
const channel = (ch, v = 10, sens = null, rev = 0) => ({ channel_index: ch, full_scale_v_peak: v,
  trusted: sens !== null, correction_db: sens === null ? null : correction(sens), channel_calibration_revision: rev });
const hostNames = { Dyblue: 'dyblue', Wasapi: 'Windows WASAPI', Asio: 'ASIO' };
function asset({ id = '5', alias = '主麦', rev = '1', rate = 51200, used = false, host = 'Dyblue',
  channels = [channel(0), channel(1)] } = {}) {
  return { hardware_id: id, alias, hardware_revision: rev, calibration_revision: '0', in_use: used,
    descriptor: { device_name: device(host).name, hostapi_name: hostNames[host], sample_rate_hz: rate, input_channels: 2 },
    calibration: { channels: channels.map(({ full_scale_v_peak, workbench_conflict, input_type, ...ch }) => ch) }, channel_ranges: channels,
    ...(host === 'Dyblue' && { dyblue_channel_ranges: channels }) };
}
function binding(asset, rev = '7') {
  const host = Object.keys(hostNames).find(host => hostNames[host] === asset.descriptor.hostapi_name);
  return { state: 'bound', binding_revision: rev, binding: { hardware_id: asset.hardware_id, hardware_revision: asset.hardware_revision,
    binding_revision: rev, host, device_id: device(host).id, device_name: device(host).name,
    sample_rate_hz: asset.descriptor.sample_rate_hz, channel_count: 2, sample_formats: ['F32'] } };
}
const row = (id = '主麦', hardwareId = '5', overrides = {}) => ({ id, name: id, protocol: 'Dyblue', enabled: true, hardware_id: hardwareId,
  device_id: hardwareId ? device().id : null, device_name: hardwareId ? device().name : null, physical_channel: 1,
  sample_rate: hardwareId ? 51200 : null, full_scale_v_peak: 10, sensitivity_mv_pa: 1000,
  calibration_source: 'manual', last_calibrated_at_ms: null, sensor_notes: '',
  ...(hardwareId && (overrides.protocol ?? 'Dyblue') === 'Dyblue' && { input_type: 'IEPE' }), ...overrides });
const workbench = (rows = [], known = ['5']) => ({ version: 1, rows, known_hardware_ids: known });

// Stateful external boundary: SQLite assets, binding revisions, workbench and optional replay are independent.
function store({ inputs = [asset()], disk = workbench([row()]) } = {}) {
  const assets = new Map(inputs.map(a => [a.hardware_id, structuredClone(a)]));
  const bindings = new Map(inputs.map(a => [a.hardware_id, binding(a)]));
  const calls = [];
  let id = 5;
  const s = { assets, bindings, calls, disk: structuredClone(disk), overrides: {}, endpoints: [{ ip: '192.168.1.199', port: 30431 }],
    count: method => calls.filter(call => call.method === method).length,
    params: method => calls.filter(call => call.method === method).map(call => call.params) };
  const inventory = () => ({ source: 'managed_audio_input_table', inputs: [...assets.values()] });
  async function dispatch(method, p) {
    calls.push({ method, params: structuredClone(p) });
    const normal = () => {
      const a = assets.get(p.hardware_id);
      switch (method) {
        case rpc.managed_inputs: return ok(inventory());
        case rpc.channel_workbench_get: return ok(s.disk);
        case rpc.channel_workbench_save: s.disk = structuredClone(p); return ok(s.disk);
        case rpc.enumerate: return ok([device(p.host)]);
        case rpc.native_binding: {
          if (!a) return reject('INVALID_ARGUMENT');
          const b = bindings.get(p.hardware_id);
          return ok(b ?? { state: 'unbound', binding: null, binding_revision: null });
        }
        case rpc.register_managed_input: {
          const range = p.host === 'Dyblue' ? 10 : 1;
          const a = asset({ id: String(++id), alias: p.alias, rate: p.sample_rate, host: p.host,
            channels: [channel(0, range), channel(1, range)] });
          assets.set(a.hardware_id, a); return ok({ managed_input: a });
        }
        case rpc.rename_managed_input: {
          assert.equal(p.expected_hardware_revision, a.hardware_revision);
          assert.equal(p.expected_alias, a.alias);
          assert.ok(![...assets.values()].some(other => other !== a && other.alias === p.alias), 'alias must remain unique');
          const updated = { ...a, alias: p.alias }; assets.set(a.hardware_id, updated); return ok({ managed_input: updated });
        }
        case rpc.bind_native_input: {
          assert.equal(p.expected_hardware_revision, a.hardware_revision);
          assert.equal(p.expected_binding_revision, bindings.get(a.hardware_id)?.binding_revision ?? null);
          const b = binding(a, p.expected_binding_revision ? bump(p.expected_binding_revision) : '9');
          bindings.set(a.hardware_id, b); return ok(b);
        }
        case rpc.save_managed_calibration: {
          assert.equal(p.expected_hardware_revision, a.hardware_revision);
          assert.equal(p.expected_calibration_revision, a.calibration_revision);
          const dyblue = a.descriptor.hostapi_name === 'dyblue';
          const range = p.full_scale_v_peak ?? p.dyblue_full_scale_v_peak;
          if (dyblue) assert.ok(ranges.includes(p.dyblue_full_scale_v_peak), 'Dyblue writes must include an exact range');
          const ch = (a.channel_ranges ?? a.dyblue_channel_ranges)[p.channel_index];
          const next = { ...ch, full_scale_v_peak: range ?? ch.full_scale_v_peak,
            ...(p.dyblue_input_type !== undefined && { input_type: p.dyblue_input_type }) };
          const updateChannel = (channels, value) => channels.map(c => c.channel_index === p.channel_index ? value : c);
          let updated = { ...a };
          if (p.range_only) {
            s.disk.rows.filter(r => r.hardware_id === p.hardware_id && r.physical_channel === p.channel_index + 1)
              .forEach(r => { r.full_scale_v_peak = range; });
          } else {
            if (Math.abs(p.correction_db) > (p.snapshot_copy ? 520 : 400) || (!p.snapshot_copy && p.standard_spl != null)) {
              return reject('INVALID_ARGUMENT');
            }
            Object.assign(next, { trusted: p.trusted ?? true, correction_db: p.correction_db, standard_spl: p.standard_spl ?? null,
              channel_calibration_revision: ch.channel_calibration_revision + 1 });
            const { full_scale_v_peak, input_type, ...calibration } = next;
            updated = { ...a, hardware_revision: bump(a.hardware_revision), calibration_revision: bump(a.calibration_revision),
              calibration: { channels: updateChannel(a.calibration.channels, calibration) } };
            if (bindings.has(a.hardware_id)) bindings.set(a.hardware_id, binding(updated, bump(bindings.get(a.hardware_id).binding_revision)));
          }
          if (dyblue && (next.input_type ?? 'IEPE') !== (ch.input_type ?? 'IEPE')) {
            s.disk.rows.filter(r => r.hardware_id === p.hardware_id && r.physical_channel === p.channel_index + 1)
              .forEach(r => { r.input_type = next.input_type; });
          }
          updated.channel_ranges = updateChannel(a.channel_ranges ?? a.dyblue_channel_ranges, next);
          if (dyblue) updated.dyblue_channel_ranges = updated.channel_ranges;
          assets.set(a.hardware_id, updated);
          return ok({ managed_input: updated });
        }
        case rpc.remove_managed_input:
          assert.equal(p.expected_hardware_revision, a.hardware_revision);
          if (a.in_use) return reject('MANAGED_INPUT_IN_USE');
          assets.delete(a.hardware_id); return ok({ hardware_id: a.hardware_id, removed: true });
        case rpc.dyblue_endpoints_get: return ok({ version: 1, endpoints: s.endpoints });
        case rpc.dyblue_endpoints_save: s.endpoints = p.endpoints; return ok({ version: 1, endpoints: s.endpoints });
        case rpc.calibration_start: {
          assert.equal(p.expected_hardware_revision, a.hardware_revision);
          assert.equal(p.expected_calibration_revision, a.calibration_revision);
          assert.equal(p.expected_binding_revision, bindings.get(a.hardware_id).binding_revision);
          return ok({ phase: 'idle' });
        }
        default: throw new Error(`unexpected RPC ${method}`);
      }
    };
    return structuredClone(await (s.overrides[method] ? s.overrides[method](p, normal) : normal()));
  }
  s.dispatch = dispatch;
  return s;
}

async function withDom(api, run) {
  const { window } = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  window.HTMLCanvasElement.prototype.getContext = () => null;
  const globals = { window, document: window.document, navigator: window.navigator, localStorage: window.localStorage, HTMLElement: window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  window.backend = api;
  const root = require(reactClient).createRoot(window.document.querySelector('#root'));
  try { await run(window.document, element => act(async () => root.render(element))); }
  finally {
    await act(async () => root.unmount()); window.close();
    for (const name of Object.keys(globals)) {
      if (previous[name]) Object.defineProperty(globalThis, name, previous[name]); else delete globalThis[name];
    }
  }
}
const base = { supported: true, permitted: true, blocked: false, refresh: 0, canWrite: true, canRemove: true,
  workbenchSupported: true, calibrationCaptureEnabled: true, onBusyChange: noop, onRetry: noop };
async function mount(s, run, props = {}) {
  await withDom({ invokeManagedHardware: s.dispatch, invokeCalibration: s.dispatch }, async (doc, render) => {
    const show = next => render(h(hardware.DevelopManagedInputs, { ...base, ...props, ...next }));
    await show(); await run(doc, show);
  });
}
const field = (doc, label) => {
  const node = doc.querySelector(`[aria-label="${label}"]`);
  assert.ok(node, `missing field ${label}`); return node;
};
const button = (doc, text) => {
  const node = [...doc.querySelectorAll('button')].find(b => b.textContent.trim() === text);
  assert.ok(node, `missing button ${text}`); return node;
};
const click = node => act(async () => { assert.equal(node.disabled, false, node.textContent); node.click(); });
const edit = (node, value) => act(async () => {
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(node), 'value').set.call(node, String(value));
  node.dispatchEvent(new window.Event(node.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
});
const enter = node => act(async () => node.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })));
async function number(node, value) { await edit(node, value); await enter(node); }
const modal = doc => doc.querySelector('[aria-labelledby="audio-calibration-title"]');
async function settings(doc, name = '主麦') {
  await click(field(doc, `${name}校准`)); await click(button(modal(doc), '校准设置…')); return modal(doc);
}
async function dirtyStart(doc, v = 2.5, sens = 50) {
  const box = await settings(doc);
  assert.deepEqual([...field(box, '采集卡量程').options].map(o => +o.value), ranges);
  await edit(field(box, '采集卡量程'), v); await edit(field(box, '灵敏度'), sens);
  await click(button(box, '返回')); await click(button(box, '重新校准')); return box;
}
const cache = () => JSON.parse(localStorage.getItem(model.WORKBENCH_STORAGE_KEY));
const defer = () => { let resolve; const promise = new Promise(r => { resolve = r; }); return { promise, resolve }; };

// Exercise the real preload, with Electron's Error-copy behavior simulated at the boundary.
test('managed hardware replies preserve deterministic and lost-ack errors through contextBridge', async () => {
  const source = fs.readFileSync(path.resolve(__dirname, '../electron/preload.ts'), 'utf8');
  const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText;
  let api, reply;
  const transports = [];
  const ipcRenderer = { invoke: async (...args) => { transports.push(args); return reply; } };
  const contextBridge = { exposeInMainWorld: (_name, value) => {
    api = Object.fromEntries(Object.entries(value).map(([name, fn]) => [name, async (...args) => {
      try { return structuredClone(await fn(...args)); } catch (error) { throw new Error(error.message); }
    }]));
  } };
  vm.runInNewContext(code, { exports: {}, require: name => {
    assert.equal(name, 'electron'); return { ipcRenderer, contextBridge };
  } });
  await withDom(api, async () => {
    for (const expected of [reject('MANAGED_INPUT_IN_USE'), timeout()]) {
      reply = expected;
      await assert.rejects(api.invoke(rpc.remove_managed_input), e => e.code === undefined && e.requestMayHaveBeenSent === undefined);
      assert.deepEqual(await backend.invokeManagedHardwareReply(rpc.remove_managed_input), expected);
      await assert.rejects(backend.invokeManagedHardware(rpc.remove_managed_input), e => e.code === expected.error.code
        && e.requestMayHaveBeenSent === expected.error.requestMayHaveBeenSent
        && backend.isAmbiguousWriteError(e) === expected.error.requestMayHaveBeenSent);
    }
    const count = transports.length;
    assert.equal((await api.invokeManagedHardware('devices.delete')).error.code, 'INVALID_REQUEST');
    assert.equal(transports.length, count);
    ipcRenderer.invoke = async () => { throw new Error('IPC disconnected'); };
    assert.equal((await api.invokeManagedHardware(rpc.channel_workbench_save)).error.requestMayHaveBeenSent, true);
  });
  for (const code of ['INVALID_ARGUMENT', 'MANAGED_INPUT_IN_USE', 'WORKBENCH_RANGE_CONFLICT', 'DYBLUE_RANGE_MISMATCH',
    'STORAGE_ERROR', 'STORAGE_UNAVAILABLE', 'FACTORY_BUSY', 'UNAUTHENTICATED', 'SHUTTING_DOWN']) {
    assert.equal(backend.isAmbiguousWriteError({ code }), false, code);
  }
  for (const code of ['TIMEOUT', 'BRIDGE_UNCERTAIN', 'MANAGED_INPUT_COMMIT_UNCERTAIN', 'NATIVE_BINDING_COMMIT_UNCERTAIN', 'UNKNOWN_TRANSPORT']) {
    assert.equal(backend.isAmbiguousWriteError({ code }), true, code);
  }
});

test('managed hardware fails closed without the structured bridge even when generic invoke is available', async () => {
  const legacy = store();
  await withDom({ invoke: async (method, params) => (await legacy.dispatch(method, params)).value }, async (doc, render) => {
    const reply = await backend.invokeManagedHardwareReply(rpc.managed_inputs);
    assert.equal(reply.ok, false);
    assert.equal(reply.error.code, 'BACKEND_UNAVAILABLE');
    assert.equal(reply.error.requestMayHaveBeenSent, false);
    await assert.rejects(hardware.loadStoredWorkbenchStrict(), { code: 'BACKEND_UNAVAILABLE' });
    await render(h(hardware.DevelopManagedInputs, base));
    assert.match(doc.body.textContent, /读取采集硬件失败.*桥接不可用/);
    assert.equal(button(doc, '新增输入').disabled, true);
    assert.deepEqual(legacy.calls, []);
  });
});

test('strict workbench helpers reject bad reads and writes without adopting the display cache', async () => {
  const adopted = [];
  let reply = reject('STORAGE_ERROR');
  const calls = [];
  await withDom({ invokeManagedHardware: async (method, p) => { calls.push([method, p]); return reply; } }, async () => {
    const stale = workbench([row('旧缓存', null)]);
    localStorage.setItem(model.WORKBENCH_STORAGE_KEY, JSON.stringify(stale));
    await assert.rejects(hardware.loadStoredWorkbenchStrict(), { code: 'STORAGE_ERROR' });
    reply = ok(null);
    await assert.rejects(hardware.loadStoredWorkbenchStrict(), { code: 'INVALID_REPLY', message: /工作台/ });
    reply = ok({ version: 1, rows: [null], known_hardware_ids: [] });
    await assert.rejects(hardware.loadStoredWorkbenchStrict(), /工作台/);
    reply = reject('INVALID_ARGUMENT');
    const next = workbench([row('新值', null)]);
    await assert.rejects(hardware.persistWorkbenchStrict(next, doc => adopted.push(doc)), { code: 'INVALID_ARGUMENT' });
    assert.deepEqual(calls.at(-1), [rpc.channel_workbench_save, next]);
    assert.deepEqual(adopted, []);
    assert.deepEqual(cache(), stale);
  });
});

const inputMode = (doc, name) => field(doc, `${name}输入模式`);
const modePending = '输入模式变更结果待核对，请重新读取。';
function assertModePending(doc) {
  assert.match(button(doc, '重新读取').closest('[role="alert"]').textContent, new RegExp(modePending));
  assert.equal(button(doc, '新增输入').disabled, true);
}

test('legacy Dyblue input mode defaults to IEPE; only Dyblue rows render the mode selector', async () => {
  const legacy = row('网口');
  delete legacy.input_type;
  const s = store({ disk: workbench([legacy,
    row('本机', null, { protocol: 'Wasapi' }), row('驱动', null, { protocol: 'Asio', input_type: null })]) });
  await mount(s, async doc => {
    assert.equal(doc.querySelector('th[data-column="input-mode"]')?.textContent, '输入模式');
    const select = inputMode(doc, '网口');
    assert.equal(select.tagName, 'SELECT');
    assert.deepEqual([...select.options].map(o => [o.value, o.textContent]), [
      ['IEPE', 'IEPE'], ['SingleEnded', '单端电压'], ['Differential', '差分电压'],
    ]);
    assert.equal(select.value, 'IEPE');
    assert.equal(select.disabled, false);
    for (const name of ['本机', '驱动']) {
      const cell = field(doc, `${name}名称`).closest('tr').querySelector('td[data-column="input-mode"]');
      assert.equal(cell.textContent, '—');
      assert.equal(cell.querySelector('select'), null);
    }
    assert.equal(s.disk.rows[0].input_type, 'IEPE');
    assert.equal(s.disk.rows[1].input_type, undefined);
    assert.equal(s.disk.rows[2].input_type, null);
    assert.equal(doc.querySelector('[role="alert"]'), null);
  });
});

test('the input mode model projects authoritative modes and keeps optional modes in the display cache', () => {
  const a = asset({ channels: [{ ...channel(0), input_type: 'Differential' }, channel(1)] });
  delete a.channel_ranges;
  assert.equal(model.authoritativeInputTypeForAssetChannel(a, 0, 'SingleEnded'), 'Differential');
  assert.equal(model.authoritativeInputTypeForAssetChannel(a, 1, 'SingleEnded'), 'SingleEnded');
  assert.equal(model.authoritativeInputTypeForAssetChannel(a, 1, null), 'IEPE');
  assert.equal(model.authoritativeInputTypeForAssetChannel(asset({ host: 'Asio' }), 1, 'SingleEnded'), null);
  const legacy = row();
  delete legacy.input_type;
  const nonDyblue = row('本机', null, { protocol: 'Wasapi', input_type: 'SingleEnded' });
  const projection = model.reconcileWorkbench(workbench([legacy, nonDyblue]), [a], {});
  assert.equal(projection.hasConflict, false);
  assert.deepEqual(projection.doc.rows.map(r => r.input_type), ['Differential', null]);
  const discovered = model.reconcileWorkbench(workbench([], []), [a], {});
  assert.deepEqual(discovered.doc.rows.map(r => r.input_type), ['Differential', 'IEPE']);
  assert.deepEqual(model.parseWorkbenchDocument(discovered.doc), discovered.doc);
  assert.equal(model.newChannelRow([]).input_type, null);
});

test('strict workbench input mode validation accepts only missing, null or canonical strings', async () => {
  let disk;
  await withDom({ invokeManagedHardware: async () => ok(disk) }, async () => {
    for (const mode of [undefined, null, 'IEPE', 'SingleEnded', 'Differential', 'iepe', 'Current', 1, {}]) {
      disk = workbench([row('网口', null, mode === undefined ? {} : { input_type: mode })], []);
      if (mode === undefined || mode === null || ['IEPE', 'SingleEnded', 'Differential'].includes(mode)) {
        assert.deepEqual(await hardware.loadStoredWorkbenchStrict(), disk);
      } else {
        await assert.rejects(hardware.loadStoredWorkbenchStrict(), { code: 'INVALID_REPLY' });
      }
    }
  });
});

for (const [key, mode] of [['channel_ranges', null], ['channel_ranges', 1], ['dyblue_channel_ranges', 'Current']]) {
  test(`managed inventory rejects malformed input mode in ${key}: ${mode}`, async () => {
    const a = asset();
    a[key] = [{ ...channel(0), input_type: mode }, channel(1)];
    const s = store({ inputs: [a] });
    await mount(s, async doc => {
      assert.match(doc.querySelector('[role="alert"]')?.textContent ?? '', /输入硬件列表无效/);
      assert.equal(s.count(rpc.channel_workbench_get), 0);
      assert.equal(button(doc, '新增输入').disabled, true);
    });
  });
}

function boundModeStore() {
  const calibrated = { ...channel(1, 2.5, 75, 2), standard_spl: 94, input_type: 'IEPE' };
  const edited = row('CH2', '5', { physical_channel: 2, full_scale_v_peak: 2.5, sensitivity_mv_pa: 75,
    calibration_source: 'acoustic_capture', last_calibrated_at_ms: 1234, sensor_notes: 'keep' });
  return store({ inputs: [asset({ channels: [channel(0), calibrated] })],
    disk: workbench([row('CH1'), edited, { ...edited, id: 'dup', name: 'CH2 副本' }]) });
}

test('bound input mode writes the current range only, verifies and updates both dropdowns before reload', async () => {
  const s = boundModeStore();
  const originalAsset = structuredClone(s.assets.get('5'));
  const originalDoc = structuredClone(s.disk);
  const write = defer();
  s.overrides[rpc.save_managed_calibration] = async (_p, normal) => { await write.promise; return normal(); };
  await mount(s, async (doc, show) => {
    const start = s.calls.length;
    await edit(inputMode(doc, 'CH2'), 'IEPE');
    assert.equal(s.calls.length, start, 'matching row and asset mode do not write');
    await edit(inputMode(doc, 'CH2'), 'SingleEnded');
    assert.equal(inputMode(doc, 'CH2').value, 'IEPE', 'do not render an optimistic selection');
    assert.equal(inputMode(doc, 'CH2').disabled, true);
    await act(async () => write.resolve());
    assert.deepEqual(s.calls.slice(start).map(c => c.method), [rpc.save_managed_calibration, rpc.channel_workbench_get, rpc.native_binding]);
    assert.deepEqual(s.params(rpc.save_managed_calibration), [{ hardware_id: '5', expected_hardware_revision: '1',
      expected_calibration_revision: '0', channel_index: 1, range_only: true, full_scale_v_peak: 2.5,
      dyblue_full_scale_v_peak: 2.5, dyblue_input_type: 'SingleEnded' }]);
    const assertSelection = () => {
      assert.deepEqual(['CH1', 'CH2', 'CH2 副本'].map(name => inputMode(doc, name).value), ['IEPE', 'SingleEnded', 'SingleEnded']);
      assert.equal(inputMode(doc, 'CH2').disabled, false);
      assert.equal(field(doc, 'CH2量程').value, '2.5');
      assert.equal(field(doc, 'CH2灵敏度').value, '75');
      assert.equal(doc.querySelector('[role="alert"]'), null);
    };
    assertSelection();
    assert.deepEqual(s.disk.rows, originalDoc.rows.map(r => r.physical_channel === 2 ? { ...r, input_type: 'SingleEnded' } : r));
    assert.deepEqual(cache(), s.disk);
    const persisted = s.assets.get('5');
    const expected = originalAsset.channel_ranges.map(ch => ch.channel_index === 1 ? { ...ch, input_type: 'SingleEnded' } : ch);
    assert.deepEqual(persisted, { ...originalAsset, channel_ranges: expected, dyblue_channel_ranges: expected });
    await show({ refresh: 1 });
    assertSelection();
    assert.equal(s.count(rpc.channel_workbench_save), 0);
  });
});

for (const failure of ['missing edited row', 'moved edited row', 'stale duplicate', 'failed readback']) {
  test(`bound input mode requires verified disk state: ${failure}`, async () => {
    const s = boundModeStore();
    const original = structuredClone(s.disk);
    await mount(s, async doc => {
      s.overrides[rpc.channel_workbench_get] = () => {
        const disk = structuredClone(s.disk);
        if (failure === 'missing edited row') disk.rows = disk.rows.filter(r => r.id !== 'CH2');
        if (failure === 'moved edited row') disk.rows.find(r => r.id === 'CH2').physical_channel = 1;
        if (failure === 'stale duplicate') disk.rows.find(r => r.id === 'dup').input_type = 'IEPE';
        return failure === 'failed readback' ? reject('STORAGE_UNAVAILABLE') : ok(disk);
      };
      await edit(inputMode(doc, 'CH2'), 'SingleEnded');
      assertModePending(doc);
      assert.deepEqual(cache(), original, 'do not adopt unverified disk state');
      assert.equal(inputMode(doc, 'CH2').disabled, true);
    });
  });
}

test('unbound input mode saves only the workbench and persists after reload', async () => {
  const draft = row('草稿', null);
  const s = store({ inputs: [], disk: workbench([draft], []) });
  const save = defer();
  s.overrides[rpc.channel_workbench_save] = async (_p, normal) => { await save.promise; return normal(); };
  await mount(s, async (doc, show) => {
    await edit(inputMode(doc, '草稿'), 'Differential');
    assert.equal(inputMode(doc, '草稿').value, 'IEPE');
    assert.equal(inputMode(doc, '草稿').disabled, true);
    await act(async () => save.resolve());
    assert.deepEqual(s.params(rpc.channel_workbench_save), [workbench([{ ...draft, input_type: 'Differential' }], [])]);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
    assert.equal(inputMode(doc, '草稿').value, 'Differential');
    await show({ refresh: 1 });
    assert.equal(inputMode(doc, '草稿').value, 'Differential');
  });
});

for (const bound of [false, true]) for (const code of ['STORAGE_ERROR', 'TIMEOUT']) {
  test(`${bound ? 'bound' : 'unbound'} input mode reports uncertain ${code} and requires reload`, async () => {
    const s = bound ? boundModeStore() : store({ inputs: [], disk: workbench([row('CH2', null)], []) });
    const method = bound ? rpc.save_managed_calibration : rpc.channel_workbench_save;
    await mount(s, async (doc, show) => {
      s.overrides[method] = (_p, normal) => { normal(); return code === 'TIMEOUT' ? timeout() : reject(code); };
      await edit(inputMode(doc, 'CH2'), 'SingleEnded');
      assertModePending(doc);
      assert.equal(s.count(method), 1);
      assert.equal(inputMode(doc, 'CH2').value, 'IEPE');
      assert.equal(inputMode(doc, 'CH2').disabled, true);
      await show({ refresh: 1 });
      assert.equal(inputMode(doc, 'CH2').value, 'SingleEnded');
      assert.equal(inputMode(doc, 'CH2').disabled, false);
      assert.equal(doc.querySelector('[role="alert"]'), null);
    });
  });
}

test('Dyblue sample-rate replacement copies all input modes before remapping rows', async () => {
  const a = asset({ channels: [{ ...channel(0), input_type: 'SingleEnded' },
    { ...channel(1, 2.5, 75), input_type: 'Differential', standard_spl: 94 }] });
  const s = store({ inputs: [a], disk: workbench([
    row('CH1', '5', { input_type: 'SingleEnded' }),
    row('CH2', '5', { physical_channel: 2, full_scale_v_peak: 2.5, input_type: 'Differential',
      sensitivity_mv_pa: 75, calibration_source: 'acoustic_capture' }),
  ]) });
  s.overrides[rpc.channel_workbench_save] = (p, normal) => p.rows.some(r => {
    const range = s.assets.get(r.hardware_id).channel_ranges.find(ch => ch.channel_index === r.physical_channel - 1);
    return (range.input_type ?? 'IEPE') !== (r.input_type ?? 'IEPE');
  }) ? reject('WORKBENCH_RANGE_CONFLICT') : normal();
  await mount(s, async (doc, show) => {
    await edit(field(doc, 'CH1采样率'), 48000);
    assert.match(doc.body.textContent, /采样率已切换至 48000 Hz/);
    assert.deepEqual([...s.assets.keys()], ['6']);
    assert.deepEqual(s.disk.rows.map(r => [r.hardware_id, r.sample_rate, r.input_type]),
      [['6', 48000, 'SingleEnded'], ['6', 48000, 'Differential']]);
    assert.deepEqual(s.params(rpc.save_managed_calibration).map(p => [p.channel_index, p.full_scale_v_peak,
      p.dyblue_input_type, p.range_only, p.snapshot_copy]), [[0, 10, 'SingleEnded', true, undefined], [1, 2.5, 'Differential', false, true]]);
    assert.deepEqual(s.assets.get('6').channel_ranges.map(ch => [ch.full_scale_v_peak, ch.input_type, ch.trusted]),
      [[10, 'SingleEnded', false], [2.5, 'Differential', true]]);
    assert.equal(s.assets.get('6').calibration.channels[1].correction_db, a.calibration.channels[1].correction_db);
    assert.equal(s.assets.get('6').calibration.channels[1].standard_spl, 94);
    await show({ refresh: 1 });
    assert.deepEqual(['CH1', 'CH2'].map(name => inputMode(doc, name).value), ['SingleEnded', 'Differential']);
    assert.equal(doc.querySelector('[role="alert"]'), null);
  });
});

test('protocol, device and physical channel switches synchronize the input mode', async () => {
  const a = asset({ channels: [{ ...channel(0, 10, 50), input_type: 'SingleEnded' },
    { ...channel(1, 2.5, 75), input_type: 'Differential' }] });
  const s = store({ inputs: [a], disk: workbench([row('切换', null, { protocol: 'Wasapi' })]) });
  await mount(s, async doc => {
    const assertMode = expected => {
      assert.equal(s.disk.rows[0].input_type, expected);
      if (expected) assert.equal(inputMode(doc, '切换').value, expected);
      else assert.equal(doc.querySelector('[aria-label="切换输入模式"]'), null);
    };
    await edit(field(doc, '切换协议'), 'Dyblue');
    assertMode('IEPE');
    await edit(field(doc, '切换设备'), device().id);
    assert.equal(s.disk.rows[0].hardware_id, '5');
    assertMode('SingleEnded');
    await edit(field(doc, '切换通道'), 2);
    assert.equal(s.disk.rows[0].physical_channel, 2);
    assertMode('Differential');
    await edit(field(doc, '切换协议'), 'Wasapi');
    assertMode(null);
    await edit(field(doc, '切换协议'), 'Dyblue');
    assertMode('IEPE');
    await edit(field(doc, '切换协议'), 'Asio');
    assertMode(null);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
  });
});

test('publishes Dyblue and native scan results as each finishes; native hosts are serial', async () => {
  const s = store({ inputs: [], disk: workbench([row('网络', null), row('本机', null, { protocol: 'Wasapi' }), row('驱动', null, { protocol: 'Asio' })], []) });
  const jobs = { Wasapi: defer(), Asio: defer(), Dyblue: defer() };
  s.overrides[rpc.enumerate] = ({ host }) => jobs[host].promise;
  await mount(s, async doc => {
    assert.deepEqual(s.params(rpc.enumerate).map(p => p.host), ['Wasapi', 'Dyblue']);
    await act(async () => jobs.Wasapi.resolve(ok([device('Wasapi')])));
    assert.match(field(doc, '本机设备').textContent, /Wasapi input/);
    assert.deepEqual(s.params(rpc.enumerate).map(p => p.host), ['Wasapi', 'Dyblue', 'Asio']);
    await act(async () => jobs.Asio.resolve(ok([device('Asio')])));
    assert.match(field(doc, '驱动设备').textContent, /Asio input/);
    assert.doesNotMatch(field(doc, '网络设备').textContent, /Dyblue input/);
    await act(async () => jobs.Dyblue.resolve(ok([device()])));
    assert.match(field(doc, '网络设备').textContent, /Dyblue input/);
  });
});

const scanHosts = ['Wasapi', 'Dyblue', 'Asio'];
const scannedHosts = s => s.params(rpc.enumerate).map(p => p.host);
const scanStore = () => store({ inputs: [], disk: workbench(scanHosts.map(host => row(host, null, { protocol: host })), []) });
const scanJobs = () => Object.fromEntries(scanHosts.map(host => [host, defer()]));
const finishHost = (jobs, host) => act(async () => jobs[host].resolve(ok([device(host)])));
const scanPage = props => h(hardware.DevelopManagedInputs, { ...base, ...props });
const busyMessages = { Wasapi: '设备正在使用，请稍后重试', Dyblue: '网口设备正在扫描或更新，请稍后重试' };
const scanRejection = (code, message) => ({ ok: false, error: { code, message, requestMayHaveBeenSent: false } });

function assertScanned(doc, hosts = scanHosts) {
  for (const host of hosts) assert.match(field(doc, `${host}设备`).textContent, new RegExp(`${host} input`));
}

test('StrictMode shares one hardware scan and never collides with its own backend leases', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const s = scanStore();
  const jobs = scanJobs();
  const started = new Set();
  s.overrides[rpc.enumerate] = ({ host }) => {
    if (started.has(host)) return scanRejection(host === 'Dyblue' ? 'RESOURCE_BUSY' : 'BACKEND_BUSY', busyMessages[host] ?? busyMessages.Wasapi);
    started.add(host);
    return jobs[host].promise;
  };
  await withDom({ invokeManagedHardware: s.dispatch }, async (doc, render) => {
    await render(h(StrictMode, null, scanPage()));
    assert.deepEqual(scannedHosts(s), ['Wasapi', 'Dyblue']);
    await finishHost(jobs, 'Dyblue');
    assertScanned(doc, ['Dyblue']);
    await finishHost(jobs, 'Wasapi');
    await finishHost(jobs, 'Asio');
    assert.deepEqual(scannedHosts(s), scanHosts);
    assertScanned(doc);
    assert.doesNotMatch(doc.body.textContent, /设备正在使用|网口设备正在扫描或更新/);
    assert.equal(button(doc, '刷新设备').disabled, false);
  });
});

test('Dyblue remount replays results and errors settled while detached, then receives the remaining host', async () => {
  const s = scanStore();
  const jobs = scanJobs();
  s.overrides[rpc.enumerate] = ({ host }) => jobs[host].promise;
  await withDom({ invokeManagedHardware: s.dispatch }, async (doc, render) => {
    await render(scanPage());
    await render(null);
    await finishHost(jobs, 'Wasapi');
    await act(async () => jobs.Dyblue.resolve(scanRejection('DEVICE_ERROR', '网口不可达')));
    // The function identity, not the surrounding backend object, owns the active cycle.
    window.backend = { invokeManagedHardware: s.dispatch };
    await render(scanPage());
    assert.deepEqual(scannedHosts(s), scanHosts, 'native scan advances even with no subscribers');
    assertScanned(doc, ['Wasapi']);
    assert.match(doc.querySelector('[role="alert"]').textContent, /dyblue: 网口不可达/);
    assert.doesNotMatch(field(doc, 'Asio设备').textContent, /Asio input/);
    await finishHost(jobs, 'Asio');
    assertScanned(doc, ['Asio']);
    assert.deepEqual(scannedHosts(s), scanHosts);
  });
});

test('Dyblue scan stays on its original bridge when the invoke function changes', async () => {
  const first = scanStore(), second = scanStore();
  const jobs = scanJobs();
  first.overrides[rpc.enumerate] = ({ host }) => jobs[host].promise;
  await withDom({ invokeManagedHardware: first.dispatch }, async (doc, render) => {
    await render(scanPage({ key: 'first' }));
    window.backend.invokeManagedHardware = second.dispatch;
    await render(scanPage({ key: 'second' }));
    assert.deepEqual(scannedHosts(second), scanHosts);
    assertScanned(doc);
    await finishHost(jobs, 'Wasapi');
    await finishHost(jobs, 'Asio');
    await act(async () => jobs.Dyblue.resolve(scanRejection('DEVICE_ERROR', '旧桥接扫描失败')));
    assert.deepEqual(scannedHosts(first), scanHosts);
    assert.deepEqual(scannedHosts(second), scanHosts);
    assert.equal(doc.querySelector('[role="alert"]')?.textContent, undefined, 'the detached bridge must not publish to the new page');
  });
});

for (const trigger of ['manual refresh', 'endpoint save']) test(`forced rescan from ${trigger} waits for the active bridge cycle`, async () => {
  const s = scanStore();
  const jobs = scanJobs();
  const show = includePeer => h('div', null,
    h('div', { id: 'controls' }, scanPage()),
    includePeer && h('div', { id: 'peer' }, scanPage()));
  await withDom({ invokeManagedHardware: s.dispatch }, async (doc, render) => {
    // Open the controls after their initial scan; a peer can start a scan independently.
    await render(show(false));
    const controls = doc.querySelector('#controls');
    if (trigger === 'endpoint save') await click(button(controls, '网口设备'));
    const before = s.count(rpc.enumerate);
    assert.equal(before, 3);
    const pending = new Set(scanHosts);
    s.overrides[rpc.enumerate] = ({ host }, normal) => pending.delete(host) ? jobs[host].promise : normal();
    await render(show(true));
    if (trigger === 'endpoint save') {
      await click(button(doc.querySelector('[role="dialog"]'), '保存'));
      assert.equal(s.count(rpc.dyblue_endpoints_save), 1);
      assert.ok(!doc.querySelector('[role="dialog"]'), 'the saved dialog closes before scanning');
    } else await click(button(controls, '刷新设备'));
    assert.deepEqual(scannedHosts(s).slice(before), ['Wasapi', 'Dyblue']);
    await finishHost(jobs, 'Wasapi');
    await finishHost(jobs, 'Asio');
    assert.deepEqual(scannedHosts(s).slice(before), scanHosts, 'must wait even after both native hosts resolve');
    assert.equal(button(controls, '刷新中…').disabled, true);
    await finishHost(jobs, 'Dyblue');
    assert.deepEqual(scannedHosts(s).slice(before), [...scanHosts, ...scanHosts]);
    assertScanned(controls);
    assert.match(controls.textContent, /已刷新系统设备（共 3 个输入端点）/);
    assert.equal(controls.querySelector('[role="alert"]')?.textContent, undefined);
  });
});

for (const [host, code] of [['Wasapi', 'BACKEND_BUSY'], ['Dyblue', 'RESOURCE_BUSY']]) {
  test(`${host} retries transient busy (${code}) without publishing an error`, async t => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const s = scanStore();
    let attempts = 0;
    s.overrides[rpc.enumerate] = (p, normal) => p.host === host && ++attempts === 1
      ? scanRejection(code, busyMessages[host]) : normal();
    await mount(s, async doc => {
      assert.equal(attempts, 1);
      assert.equal(doc.querySelector('[role="alert"]')?.textContent, undefined);
      assertScanned(doc, host === 'Wasapi' ? ['Dyblue'] : ['Wasapi', 'Asio']);
      await act(async () => t.mock.timers.tick(199));
      assert.equal(attempts, 1);
      await act(async () => t.mock.timers.tick(1));
      assert.equal(attempts, 2);
      assert.deepEqual(scannedHosts(s), host === 'Wasapi' ? ['Wasapi', 'Dyblue', 'Wasapi', 'Asio']
        : ['Wasapi', 'Dyblue', 'Asio', 'Dyblue']);
      assertScanned(doc);
      assert.equal(doc.querySelector('[role="alert"]')?.textContent, undefined);
    });
  });
}

test('persistent busy surfaces the last error after three backoff delays', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const s = scanStore();
  let attempts = 0;
  s.overrides[rpc.enumerate] = ({ host }, normal) => host === 'Dyblue'
    ? scanRejection('RESOURCE_BUSY', `${busyMessages.Dyblue} (${++attempts})`) : normal();
  await mount(s, async doc => {
    for (const [index, delay] of [200, 400, 600].entries()) {
      assert.equal(doc.querySelector('[role="alert"]')?.textContent, undefined);
      await act(async () => t.mock.timers.tick(delay - 1));
      assert.equal(attempts, index + 1);
      await act(async () => t.mock.timers.tick(1));
      assert.equal(attempts, index + 2);
    }
    assert.match(doc.querySelector('[role="alert"]').textContent, /dyblue: .*\(4\)/);
    assert.deepEqual(scannedHosts(s), [...scanHosts, 'Dyblue', 'Dyblue', 'Dyblue']);
    assert.equal(button(doc, '刷新设备').disabled, false);
  });
});

for (const [host, code] of [['Wasapi', 'CAPTURE_BUSY'], ['Dyblue', 'FACTORY_DEVICE_BUSY']]) {
  test(`${host} surfaces genuine busy (${code}) without retrying or masking it`, async t => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const s = scanStore();
    // Even wording recognized by the general backend-busy helper cannot override this code.
    const message = `${busyMessages[host]}（已有后台操作正在完成）`;
    s.overrides[rpc.enumerate] = (p, normal) => p.host === host ? scanRejection(code, message) : normal();
    await mount(s, async doc => {
      assert.equal(doc.querySelector('[role="alert"]').textContent, `${host === 'Wasapi' ? 'WASAPI' : 'dyblue'}: ${message}`);
      assertScanned(doc, scanHosts.filter(other => other !== host));
      await act(async () => t.mock.timers.tick(1200));
      assert.deepEqual(scannedHosts(s), scanHosts);
      assert.equal(button(doc, '刷新设备').disabled, false);
    });
  });
}

test('Dyblue scan preserves bridge envelope validation and reports IPC failures by host', async () => {
  const s = scanStore();
  s.overrides[rpc.enumerate] = ({ host }) => {
    if (host === 'Wasapi') return [device(host)];
    if (host === 'Asio') return ok(null);
    throw new Error('IPC disconnected');
  };
  await mount(s, async doc => {
    assert.equal(doc.querySelector('[role="alert"]').textContent,
      'WASAPI: 采集硬件后端返回了无效结果。；ASIO: 系统设备列表无效；dyblue: IPC disconnected');
    assert.deepEqual(scannedHosts(s), scanHosts);
  });
});

test('endpoint dialog validates and saves exact endpoint payload, then rescans', async () => {
  const s = store();
  await mount(s, async doc => {
    await click(button(doc, '网口设备'));
    const box = doc.querySelector('[role="dialog"]');
    assert.equal(field(box, '地址 1').value, '192.168.1.199');
    assert.equal(field(box, '端口 1').value, '30431');
    assert.deepEqual(s.params(rpc.dyblue_endpoints_get), [{}]);
    await edit(field(box, '地址 1'), '192.168.0.999');
    await click(button(box, '保存'));
    assert.match(box.textContent, /地址无效/);
    await edit(field(box, '地址 1'), '[2001:db8::1]');
    await edit(field(box, '端口 1'), '65536');
    await click(button(box, '保存'));
    assert.match(box.textContent, /65535/);
    await edit(field(box, '端口 1'), '30431');
    await click(button(box, '添加地址'));
    await edit(field(box, '地址 2'), '2001:0db8:0:0:0:0:0:1');
    await click(button(box, '保存'));
    assert.match(box.textContent, /重复/);
    assert.equal(s.count(rpc.dyblue_endpoints_save), 0);
    await edit(field(box, '地址 2'), 'Device.Example.');
    await click(button(box, '保存'));
    assert.deepEqual(s.params(rpc.dyblue_endpoints_save), [{ endpoints: [{ ip: '2001:db8::1', port: 30431 }, { ip: 'device.example.', port: 30431 }] }]);
    assert.equal(s.count(rpc.enumerate), 6);
  });
});

test('endpoint dialog limits drafts to 16 and duplicate DNS names ignore case and root dot', async () => {
  const s = store();
  s.endpoints = Array.from({ length: 16 }, (_, index) => ({ ip: `device-${index}.example`, port: 30431 }));
  await mount(s, async doc => {
    await click(button(doc, '网口设备'));
    const box = doc.querySelector('[role="dialog"]');
    assert.equal(button(box, '添加地址').disabled, true);
    await edit(field(box, '地址 2'), 'DEVICE-0.EXAMPLE.');
    await click(button(box, '保存'));
    assert.match(box.textContent, /重复/);
    assert.equal(s.count(rpc.dyblue_endpoints_save), 0);
  });
});

test('physical SPL and calibration are invariant across ranges, but chain full scale is not', () => {
  const { correctionDbFromPhysical, sensitivityMvPaFromCorrectionDb, liveSplFromRmsFs, liveSplFromRmsVolts, chainFullScaleSpl } = readings;
  for (const [range, fullScale] of [[0.1, '96.99'], [0.5, '110.97'], [1, '116.99'], [10, '136.99']]) {
    assert.equal(correctionDbFromPhysical(range, 50).toFixed(4), '120.0000');
    assert.equal(sensitivityMvPaFromCorrectionDb(120, range).toFixed(3), '50.000');
    assert.equal(liveSplFromRmsFs(0.05, range, 50).toFixed(2), '93.98');
    assert.equal(liveSplFromRmsFs(0.0001, range, 50).toFixed(2), '40.00');
    assert.equal(chainFullScaleSpl(range, 50).toFixed(2), fullScale);
  }
  assert.equal(correctionDbFromPhysical(undefined, 50), 120);
  assert.equal(sensitivityMvPaFromCorrectionDb(120).toFixed(3), '50.000');
  assert.equal(liveSplFromRmsVolts(0.05, 50), liveSplFromRmsFs(0.05, undefined, 50));
  assert.equal(liveSplFromRmsVolts(0, 50), -Infinity);
  for (const invalid of [null, -1, 0, NaN, Infinity, '1']) {
    assert.equal(correctionDbFromPhysical(invalid, 50), null);
    assert.equal(sensitivityMvPaFromCorrectionDb(120, invalid), null);
    assert.equal(liveSplFromRmsFs(0.05, invalid, 50), null);
    assert.equal(correctionDbFromPhysical(1, invalid), null);
    assert.equal(liveSplFromRmsVolts(0.05, invalid), null);
  }
  assert.equal(liveSplFromRmsVolts(-0.05, 50), null);
});

const badge = (doc, selector) => doc.querySelector(`${selector} .source-badge`);
const tableBadge = doc => badge(doc, 'td[data-column="calibration"]');
const modalBadge = doc => badge(modal(doc), '[aria-label="当前灵敏度"]');
const actionTexts = doc => [...modal(doc).querySelectorAll('.calibration-actions button')].map(b => b.textContent.trim());
const captureSnapshot = (p, phase, values = {}) => ({ ...p, phase, captured_frames: 100, target_frames: 100, ...values });

for (const [host, source, sensitivity, label] of [
  ['Dyblue', 'default', 50, '默认参数'],
  ['Wasapi', 'manual', 1000, '手动参数'],
  ['Asio', 'acoustic_capture', 500.123456789123, '录音校准'],
]) test(`${host} reconciles generic ranges and preserves exact ${source} calibration on table and modal range edits`, async () => {
  const saved = { ...channel(0, 0.5, sensitivity), ...(source === 'acoustic_capture' && { standard_spl: 94 }) };
  if (source !== 'default') saved.correction_db += 0.003456789;
  const input = asset({ host, channels: [saved, channel(1, 10)] });
  if (host === 'Dyblue') input.dyblue_channel_ranges = [channel(0, 10, sensitivity), channel(1)];
  const original = row('主麦', '5', { protocol: host, device_id: device(host).id, device_name: device(host).name,
    sensitivity_mv_pa: sensitivity, calibration_source: source, last_calibrated_at_ms: 1234 });
  const s = store({ inputs: [input], disk: workbench([original, { ...original, id: '副麦', name: '副麦' }]) });
  await mount(s, async (doc, show) => {
    assert.equal(field(doc, '主麦量程').value, '0.5');
    assert.equal(tableBadge(doc).textContent, label);
    const rangeField = field(doc, '主麦量程');
    await (host === 'Dyblue' ? edit(rangeField, 1) : number(rangeField, 1));
    const box = await settings(doc);
    assert.equal(modalBadge(doc).textContent, label);
    assert.match(field(box, '当前灵敏度').textContent, new RegExp(`${sensitivity.toFixed(3)} mV/Pa`));
    await edit(field(box, '采集卡量程'), 2.5);
    await click(button(box, '应用参数'));
    assert.deepEqual(s.params(rpc.save_managed_calibration), [1, 2.5].map(range => ({ hardware_id: '5',
      expected_hardware_revision: '1', expected_calibration_revision: '0', channel_index: 0,
      range_only: true, full_scale_v_peak: range, ...(host === 'Dyblue' && { dyblue_full_scale_v_peak: range }) })));
    assert.deepEqual(s.assets.get('5').calibration, input.calibration);
    assert.deepEqual(s.disk.rows, [original, { ...original, id: '副麦', name: '副麦' }].map(r => ({ ...r, full_scale_v_peak: 2.5 })));
    assert.deepEqual(cache(), s.disk);
    await show({ refresh: 1 });
    assert.equal(tableBadge(doc).textContent, label);
  });
});

test('new row binds with default parameters, then manual and measured calibration change the source', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const s = store({ inputs: [], disk: workbench([], []) });
  let started, polls = 0;
  s.overrides[rpc.calibration_start] = p => {
    started = p;
    return p.purpose === 'test'
      ? ok(captureSnapshot(p, 'recording', { live_rms: null, captured_frames: 24000, target_frames: 288000 }))
      : ok(captureSnapshot(p, 'measured', { correction_db: 120 }));
  };
  s.overrides[rpc.calibration_status] = p => {
    assert.deepEqual(p, { job_id: started.job_id });
    return ++polls === 1
      ? ok(captureSnapshot(started, 'recording', { live_rms: 0.0001, captured_frames: 60000, target_frames: 288000 }))
      : ok(captureSnapshot(started, 'measured', { rms: 0.05, captured_frames: 288000, target_frames: 288000 }));
  };
  s.overrides[rpc.calibration_apply] = () => {
    const a = s.assets.get(started.hardware_id);
    Object.assign(a.calibration.channels[0], { correction_db: 120, standard_spl: 94 });
    return ok(captureSnapshot(started, 'saved', { managed_input: a }));
  };
  await mount(s, async doc => {
    await click(button(doc, '新增输入'));
    const name = '输入 1';
    assert.equal(field(doc, `${name}灵敏度`).value, '50');
    assert.equal(tableBadge(doc).textContent, '默认参数');
    await click(field(doc, `${name}校准`));
    assert.equal(button(modal(doc), '测试录制').disabled, true);
    assert.equal(button(modal(doc), '重新校准').disabled, true);
    assert.match(modal(doc).textContent, /请先在表格「设备」列选择系统输入设备/);
    await click(button(modal(doc), '关闭'));
    await number(field(doc, `${name}量程`), 0.5);
    await edit(field(doc, `${name}设备`), device('Wasapi').id);
    assert.deepEqual(s.params(rpc.save_managed_calibration)[0], { hardware_id: '6', expected_hardware_revision: '1',
      expected_calibration_revision: '0', channel_index: 0, trusted: true, correction_db: 120, range_only: false, full_scale_v_peak: 0.5 });
    assert.equal(field(doc, `${name}量程`).value, '0.5');
    assert.equal(s.disk.rows[0].calibration_source, 'default');
    assert.equal(s.disk.rows[0].last_calibrated_at_ms, null);
    await click(field(doc, `${name}校准`));
    assert.equal(modalBadge(doc).textContent, '默认参数');
    assert.equal(modal(doc).querySelector('[role="status"]').textContent, '待录制');
    assert.deepEqual(actionTexts(doc), ['测试录制', '重新校准', '校准设置…']);
    assert.equal(modal(doc).querySelector('.calibration-tools'), null);
    await click(button(modal(doc), '测试录制'));
    assert.equal(started.weighting, 'A');
    assert.equal(field(modal(doc), '当前电平').textContent, '—');
    assert.equal(modal(doc).querySelector('[role="status"]').textContent, '稳定 1 秒');
    assert.ok(modal(doc).querySelector('progress'));
    assert.deepEqual(actionTexts(doc), ['停止']);
    await act(async () => t.mock.timers.tick(100));
    assert.equal(field(modal(doc), '当前电平').textContent, '40.00 dB(A)');
    assert.equal(modal(doc).querySelector('[role="status"]').textContent, '录制中');
    await act(async () => t.mock.timers.tick(100));
    assert.equal(field(modal(doc), '当前电平').textContent, '93.98 dB(A)');
    assert.equal(modal(doc).querySelector('[role="status"]').textContent, '测试完成');
    await click(button(modal(doc), '关闭'));
    await number(field(doc, `${name}灵敏度`), 75);
    const manual = s.params(rpc.save_managed_calibration).at(-1);
    assert.equal(manual.range_only, false);
    assert.equal(manual.full_scale_v_peak, 0.5);
    assert.equal(manual.correction_db.toFixed(4), correction(75).toFixed(4));
    assert.equal(s.disk.rows[0].calibration_source, 'manual');
    assert.ok(s.disk.rows[0].last_calibrated_at_ms > 0);
    assert.equal(tableBadge(doc).textContent, '手动参数');
    await click(field(doc, `${name}校准`));
    await click(button(modal(doc), '重新校准'));
    assert.deepEqual(actionTexts(doc), ['应用校准', '重新录制', '校准设置…']);
    assert.match(field(modal(doc), '候选灵敏度').textContent, /50\.000 mV\/Pa/);
    await click(button(modal(doc), '应用校准'));
    assert.equal(s.disk.rows[0].calibration_source, 'acoustic_capture');
    assert.equal(tableBadge(doc).textContent, '录音校准');
    assert.equal(modalBadge(doc).textContent, '录音校准');
  });
});

test('settings validates and undoes drafts, and a rejected range save leaves calibration intact', async () => {
  const s = store({ inputs: [asset({ channels: [channel(0, 10, 1000), channel(1)] })] });
  const saved = structuredClone(s.disk);
  const inputs = structuredClone(s.assets);
  await mount(s, async doc => {
    const box = await settings(doc);
    await edit(field(box, '灵敏度'), -5);
    await click(button(box, '应用参数'));
    assert.match(doc.querySelector('[role="alert"]').textContent, /灵敏度必须为大于 0 的有限数字/);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
    await click(button(doc.querySelector('[role=alertdialog]'), '确定'));
    await click(button(box, '撤销编辑'));
    assert.equal(field(box, '灵敏度').value, '1000');
    s.overrides[rpc.save_managed_calibration] = () => scanRejection('STORAGE_ERROR', 'CPAL 写入失败');
    await edit(field(box, '采集卡量程'), 0.5);
    await click(button(box, '应用参数'));
    const alert = doc.querySelector('[role=alertdialog] [role=alert]');
    assert.match(alert.textContent, /写入失败/);
    assert.doesNotMatch(alert.textContent, /CPAL/i);
    assert.deepEqual(s.disk, saved);
    assert.deepEqual(s.assets, inputs);
    assert.equal(button(box, '撤销编辑').disabled, false, 'local drafts remain undoable');
    assert.equal(button(box, '应用参数').disabled, true, 'storage errors may be post-commit and require a reread');
  });
});

test('modal initializes an untrusted default, while an inline range edit does not calibrate it', async () => {
  const s = store({ disk: workbench([row('主麦', '5', { sensitivity_mv_pa: 50, calibration_source: 'default' })]) });
  await mount(s, async doc => {
    assert.equal(tableBadge(doc).textContent, '需复核');
    await edit(field(doc, '主麦量程'), 1);
    assert.equal(s.params(rpc.save_managed_calibration)[0].range_only, true);
    assert.equal(s.assets.get('5').calibration.channels[0].trusted, false);
    const box = await settings(doc);
    await click(button(box, '应用参数'));
    assert.equal(s.params(rpc.save_managed_calibration)[1].range_only, false);
    assert.equal(s.params(rpc.save_managed_calibration)[1].correction_db, 120);
    assert.equal(s.disk.rows[0].calibration_source, 'default');
    assert.equal(s.disk.rows[0].last_calibrated_at_ms, null);
  });
});

for (const [origin, weighting] of [['explicit', 'C'], ['dirty start', 'Z'], ['dirty start', 'A']]) {
  test(`${origin} with ${weighting} weighting and formatting-only sensitivity does not calibrate an untrusted channel`, async () => {
    const s = store({ disk: workbench([row('主麦', '5', { sensitivity_mv_pa: 50, calibration_source: 'default' })]) });
    s.overrides[rpc.calibration_start] = p => ok(captureSnapshot(p, 'measured', { rms: 0.05, v_peak: 10 }));
    await mount(s, async doc => {
      assert.equal(tableBadge(doc).textContent, '需复核');
      const box = await settings(doc);
      const draft = field(box, '计权方式');
      assert.equal(draft.value, 'A');
      if (weighting !== 'A') {
        await edit(draft, weighting);
        await click(button(box, '撤销编辑'));
        assert.equal(draft.value, 'A');
      }
      await edit(field(box, '灵敏度'), '50.0');
      assert.equal(button(box, '撤销编辑').disabled, false, 'string-only edit remains undoable');
      if (weighting !== 'A') await edit(draft, weighting);
      if (origin === 'explicit') {
        await click(button(box, '应用参数'));
        assert.equal(s.count(rpc.save_managed_calibration), 0);
        assert.equal(button(box, '撤销编辑').disabled, true);
      }
      await click(button(box, '返回'));
      await click(button(box, '测试录制'));
      assert.deepEqual(s.params(rpc.calibration_start).map(p => p.weighting), [weighting]);
      assert.equal(s.count(rpc.save_managed_calibration), 0);
      assert.equal(s.count(rpc.channel_workbench_save), 0);
      assert.equal(s.assets.get('5').calibration.channels[0].trusted, false);
      assert.match(box.querySelector('.calibration-context').textContent, new RegExp(`校准器 94 dB · ${weighting} 计权$`));
      assert.equal(field(box, '当前电平').textContent, `93.98 dB(${weighting})`);
    });
  });
}

test('an uncalibrated channel can apply weighting and dirty-start acoustic calibration with blank sensitivity', async () => {
  const s = store({ disk: workbench([row('主麦', '5', { sensitivity_mv_pa: null, calibration_source: 'manual' })]) });
  s.overrides[rpc.calibration_start] = p => ok(captureSnapshot(p, 'measured', { correction_db: 120 }));
  await mount(s, async doc => {
    assert.equal(tableBadge(doc).textContent, '未标定');
    const box = await settings(doc);
    assert.equal(field(box, '灵敏度').value, '');
    await click(button(box, '应用参数'));
    const alert = doc.querySelector('[role="alertdialog"]');
    assert.match(alert.textContent, /灵敏度必须为大于 0 的有限数字/);
    await click(button(alert, '确定'));

    await edit(field(box, '计权方式'), 'C');
    await click(button(box, '应用参数'));
    assert.equal(doc.querySelector('[role="alertdialog"] [role="alert"]')?.textContent, undefined,
      'capture-only Apply accepts the unchanged blank');
    assert.equal(button(box, '撤销编辑').disabled, true);
    assert.match(box.querySelector('.calibration-context').textContent, /C 计权$/);
    await edit(field(box, '计权方式'), 'Z');
    await click(button(box, '返回'));
    assert.ok(!actionTexts(doc).includes('测试录制'));
    await click(button(box, '开始校准'));
    assert.equal(doc.querySelector('[role="alertdialog"] [role="alert"]')?.textContent, undefined);
    assert.deepEqual(s.params(rpc.calibration_start).map(p => [p.purpose, p.weighting]), [['calibration', 'Z']]);
    assert.match(field(box, '候选灵敏度').textContent, /50\.000 mV\/Pa/);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
    assert.equal(s.count(rpc.channel_workbench_save), 0);
  });
});

test('test recording rejects a cleared sensitivity draft before starting or saving', async () => {
  const s = halfVoltStore();
  await mount(s, async doc => {
    const box = await settings(doc);
    await edit(field(box, '灵敏度'), '');
    await edit(field(box, '计权方式'), 'C');
    await click(button(box, '返回'));
    await click(button(box, '测试录制'));
    assert.match(doc.querySelector('[role="alertdialog"]').textContent, /灵敏度必须为大于 0 的有限数字/);
    assert.equal(s.count(rpc.calibration_start), 0);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
  });
});

test('calibration rejects an invalid weighting selection before starting or saving', async () => {
  const s = store({ disk: workbench([row('主麦', '5', { sensitivity_mv_pa: 50, calibration_source: 'default' })]) });
  await mount(s, async doc => {
    const box = await settings(doc);
    const select = field(box, '计权方式');
    const invalid = doc.createElement('option');
    invalid.value = 'X';
    select.append(invalid);
    await edit(select, 'X');
    await click(button(box, '返回'));
    await click(button(box, '测试录制'));
    assert.match(doc.querySelector('[role="alertdialog"] [role="alert"]')?.textContent ?? '', /计权方式须为 A、C 或 Z/);
    assert.equal(s.count(rpc.calibration_start), 0);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
  });
});

test('an unassigned calibration row saves a range edit only to the workbench and retains its applied weighting', async () => {
  const unassigned = row('主麦', null, { full_scale_v_peak: null });
  const s = store({ inputs: [], disk: workbench([unassigned], []) });
  await mount(s, async doc => {
    const box = await settings(doc);
    assert.equal(s.disk.rows[0].full_scale_v_peak, null);
    assert.equal(field(box, '采集卡量程').value, '10');
    await edit(field(box, '采集卡量程'), 0.5);
    await edit(field(box, '计权方式'), 'C');
    await click(button(box, '应用参数'));
    assert.deepEqual(s.params(rpc.channel_workbench_save), [workbench([{ ...unassigned, full_scale_v_peak: 0.5 }], [])]);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
    assert.equal(button(box, '撤销编辑').disabled, true);
    assert.match(box.querySelector('.calibration-context').textContent, /C 计权$/);
    await edit(field(box, '计权方式'), 'Z');
    await click(button(box, '撤销编辑'));
    assert.equal(field(box, '计权方式').value, 'C');
  });
});

test('applying a measured candidate keeps capture drafts undoable against the applied settings', async () => {
  const s = store({ inputs: [asset({ channels: [channel(0, 10, 50), channel(1, 10, 50)] })],
    disk: workbench([row('主麦', '5', { sensitivity_mv_pa: 50 }), row('副麦', '5', { physical_channel: 2, sensitivity_mv_pa: 50 })]) });
  s.overrides[rpc.calibration_start] = p => ok(captureSnapshot(p, 'measured', { correction_db: correction(75) }));
  s.overrides[rpc.calibration_apply] = ({ job_id }) => {
    const started = s.params(rpc.calibration_start).at(-1);
    assert.equal(job_id, started.job_id);
    const a = s.assets.get('5');
    Object.assign(a.calibration.channels[1], { correction_db: correction(75), standard_spl: 94 });
    a.calibration_revision = bump(a.calibration_revision);
    a.hardware_revision = bump(a.hardware_revision);
    s.bindings.set('5', binding(a, '8'));
    return ok(captureSnapshot(started, 'saved', { managed_input: a }));
  };
  await mount(s, async doc => {
    const box = await settings(doc);
    await edit(field(box, '计权方式'), 'Z');
    await click(button(box, '应用参数'));
    await edit(field(box, '校准通道'), '副麦');
    assert.equal(field(box, '计权方式').value, 'Z');
    await click(button(box, '返回'));
    await click(button(box, '重新校准'));
    assert.deepEqual(s.params(rpc.calibration_start).map(p => [p.channel_index, p.weighting]), [[1, 'Z']]);
    await click(button(box, '校准设置…'));
    const captureEdits = [
      ['计权方式', 'C', 'Z'], ['校准器级别', '114', '94'], ['频率', '900', '1000'],
      ['级别修正', '2', '0'], ['有效录制时长', '8', '5'],
    ];
    for (const [label, draft] of captureEdits) await edit(field(box, label), draft);
    await edit(field(box, '灵敏度'), '90');
    await edit(field(box, '采集卡量程'), '2.5');
    await click(button(box, '返回'));
    await click(button(box, '应用校准'));
    assert.equal(s.disk.rows[1].calibration_source, 'acoustic_capture');
    await click(button(box, '校准设置…'));
    assert.equal(field(box, '灵敏度').value, '75');
    assert.equal(field(box, '采集卡量程').value, '10');
    for (const [label, draft] of captureEdits) assert.equal(field(box, label).value, draft);
    await click(button(box, '撤销编辑'));
    for (const [label, , applied] of captureEdits) assert.equal(field(box, label).value, applied);
    assert.equal(field(box, '灵敏度').value, '75');
    assert.equal(button(box, '撤销编辑').disabled, true);
  });
});

const halfVoltStore = () => store({ inputs: [asset({ channels: [channel(0, 0.5, 50), channel(1)] })],
  disk: workbench([row('主麦', '5', { full_scale_v_peak: 0.5, sensitivity_mv_pa: 50 })]) });

test('a failed restart does not relabel a retained legacy test recording', async () => {
  const s = halfVoltStore();
  s.overrides[rpc.calibration_start] = ({ weighting, ...p }) => weighting === 'C'
    ? reject('CALIBRATION_BUSY') : ok(captureSnapshot(p, 'measured', { rms: 0.05, target_frames: 0 }));
  await mount(s, async doc => {
    await click(field(doc, '主麦校准'));
    const box = modal(doc);
    await click(button(box, '测试录制'));
    assert.equal(field(box, '当前电平').textContent, '93.98 dB(A)');
    assert.equal(box.querySelector('canvas').getAttribute('aria-label'), '波形 ±0.500 V · 6 秒');
    await click(button(box, '校准设置…'));
    await edit(field(box, '计权方式'), 'C');
    await edit(field(box, '有效录制时长'), '8');
    await click(button(box, '返回'));
    await click(button(box, '测试录制'));
    assert.deepEqual(s.params(rpc.calibration_start).map(p => [p.weighting, p.duration_s]), [['A', 5], ['C', 8]]);
    const alert = doc.querySelector('[role="alertdialog"]');
    assert.match(alert.textContent, /CALIBRATION_BUSY/);
    await click(button(alert, '确定'));
    assert.equal(field(box, '当前电平').textContent, '93.98 dB(A)');
    assert.match(box.querySelector('.calibration-context').textContent, /A 计权$/);
    assert.equal(box.querySelector('canvas').getAttribute('aria-label'), '波形 ±0.500 V · 6 秒');
    await click(button(box, '校准设置…'));
    assert.equal(field(box, '计权方式').value, 'C', 'applied draft is distinct from the retained job');
  });
});

function waveformDraws(doc, measure) {
  let draw;
  doc.defaultView.HTMLCanvasElement.prototype.getContext = type => {
    assert.equal(type, '2d');
    let points;
    return {
      scale: noop,
      ...(measure && { measureText(label) {
        assert.equal(this.font, '11px sans-serif');
        return { width: measure(label) };
      } }),
      fillRect() { draw = { texts: [], strokes: [] }; },
      fillText(...args) { draw.texts.push(args); },
      beginPath() { points = []; },
      moveTo(x) { points.push(x); },
      lineTo: noop,
      stroke() { draw.strokes.push(points); },
    };
  };
  return (tick, duration, samples = [], plotLeft = 58) => {
    const box = modal(doc);
    const canvas = box.querySelector('canvas');
    assert.equal(canvas.getAttribute('aria-label'), `波形 ±${tick} V · ${duration} 秒`);
    const labels = draw.texts.map(([label]) => label);
    assert.ok(labels.includes(`+${tick} V`));
    assert.ok(labels.includes(`−${tick} V`));
    assert.deepEqual(draw.texts.find(([label]) => label === '0 s'), ['0 s', plotLeft, 138]);
    assert.deepEqual(draw.strokes, [...Array.from({ length: 5 }, () => [plotLeft]), samples]);
    assert.equal(labels.includes('尚无采样'), samples.length === 0);
    return draw;
  };
}

for (const vPeak of [0.5, undefined]) test(`waveform clears the retained envelope when applying a new voltage range (${vPeak ?? 'legacy'} snapshot)`, async () => {
  const s = halfVoltStore();
  s.overrides[rpc.calibration_start] = p => ok(captureSnapshot(p, 'measured', {
    ...(vPeak !== undefined && { v_peak: vPeak }), target_frames: 307200, rms: 0.05,
    envelope: [{ min: -0.25, max: 0.5 }, { min: -0.5, max: 0.25 }],
  }));
  await mount(s, async doc => {
    const checkDraw = waveformDraws(doc);
    await click(field(doc, '主麦校准'));
    const box = modal(doc);
    checkDraw('0.500', 6);
    await click(button(box, '测试录制'));
    checkDraw('0.500', 6, [58, 628]);
    await click(button(box, '校准设置…'));
    await edit(field(box, '采集卡量程'), 10);
    await click(button(box, '应用参数'));
    assert.equal(s.disk.rows[0].full_scale_v_peak, 10);
    await click(button(box, '返回'));
    checkDraw('10.0', 6);
    assert.equal(field(box, '当前电平').textContent, '—');
    assert.equal(box.querySelector('[role="status"]').textContent, '待录制');
  });
});

test('a partial range repair invalidates a retained legacy waveform even though saving reports an error', async () => {
  const s = halfVoltStore();
  s.overrides[rpc.calibration_start] = p => ok(captureSnapshot(p, 'measured', {
    rms: 0.05, target_frames: 307200, envelope: [{ min: -0.25, max: 0.5 }],
  }));
  s.overrides[rpc.channel_workbench_save] = () => {
    s.disk.rows[0].full_scale_v_peak = 10;
    return timeout();
  };
  await mount(s, async doc => {
    const checkDraw = waveformDraws(doc);
    await click(field(doc, '主麦校准'));
    const box = modal(doc);
    await click(button(box, '测试录制'));
    checkDraw('0.500', 6, [58]);
    await click(button(box, '校准设置…'));
    await edit(field(box, '采集卡量程'), 10);
    await edit(field(box, '灵敏度'), 75);
    await click(button(box, '应用参数'));
    const alert = doc.querySelector('[role="alertdialog"]');
    assert.match(alert.textContent, new RegExp(repairOnly));
    assert.equal(field(doc, '主麦量程').value, '10');
    assert.equal(field(doc, '主麦灵敏度').value, '50');
    await click(button(alert, '确定'));
    await click(button(box, '返回'));
    checkDraw('10.0', 6);
    assert.equal(field(box, '当前电平').textContent, '—');
  });
});

test('a legacy waveform uses the range committed by a dirty start, not the prior row range', async () => {
  const s = halfVoltStore();
  s.overrides[rpc.calibration_start] = p => ok(captureSnapshot(p, 'measured', {
    rms: 0.05, target_frames: 307200, envelope: [{ min: -0.25, max: 0.5 }],
  }));
  await mount(s, async doc => {
    const checkDraw = waveformDraws(doc);
    const box = await settings(doc);
    await edit(field(box, '采集卡量程'), 10);
    await click(button(box, '返回'));
    await click(button(box, '测试录制'));
    assert.equal(field(doc, '主麦量程').value, '10');
    assert.equal(s.count(rpc.calibration_start), 1);
    checkDraw('10.0', 6, [58]);
  });
});

test('tiny WASAPI voltage ticks expand the measured left margin beyond 58 pixels', async () => {
  const host = 'Wasapi';
  const s = store({ inputs: [asset({ host, channels: [channel(0, 0.000001, 50), channel(1)] })],
    disk: workbench([row('主麦', '5', { protocol: host, device_id: device(host).id, device_name: device(host).name,
      full_scale_v_peak: 0.000001, sensitivity_mv_pa: 50 })]) });
  s.overrides[rpc.calibration_start] = p => ok(captureSnapshot(p, 'measured', {
    rms: 0.05, target_frames: 307200, envelope: [{ min: -0.25, max: 0.5 }, { min: -0.5, max: 0.25 }],
  }));
  const widths = new Map([['+0.00000100 V', 68.25], ['−0.00000100 V', 73.25], ['+0.500 V', 42], ['−0.500 V', 44]]);
  await mount(s, async doc => {
    const measured = new Set();
    const checkDraw = waveformDraws(doc, label => {
      measured.add(label);
      return widths.get(label);
    });
    await click(field(doc, '主麦校准'));
    const box = modal(doc);
    await click(button(box, '测试录制'));
    const draw = checkDraw('0.00000100', 6, [86, 628], 86);
    assert.ok(draw.strokes[0][0] > 58);
    for (const [label, x] of draw.texts.filter(([label]) => /^[+−]/.test(label))) {
      assert.ok(measured.has(label));
      assert.ok(x + widths.get(label) < draw.strokes[0][0], `${label} must end before the grid`);
    }
    await click(button(box, '校准设置…'));
    await edit(field(box, '采集卡量程'), 0.5);
    await click(button(box, '应用参数'));
    await click(button(box, '返回'));
    checkDraw('0.500', 6);
  });
});

test('waveform uses the frozen range during capture and hides an incompatible finished envelope', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const s = halfVoltStore();
  let started;
  const values = { target_frames: 307200, envelope: [{ min: -0.25, max: 0.5 }], weighting: 'C', v_peak: 0.02 };
  s.overrides[rpc.calibration_start] = p => {
    started = p;
    return ok(captureSnapshot(p, 'recording', { ...values, live_rms: 0.05 }));
  };
  s.overrides[rpc.calibration_status] = () => ok(captureSnapshot(started, 'measured', { ...values, rms: 0.05 }));
  await mount(s, async doc => {
    const checkDraw = waveformDraws(doc);
    await click(field(doc, '主麦校准'));
    const box = modal(doc);
    await click(button(box, '测试录制'));
    checkDraw('0.0200', 6, [58]);
    assert.equal(field(box, '当前电平').textContent, '93.98 dB(C)', 'valid snapshot weighting takes precedence');
    await act(async () => t.mock.timers.tick(100));
    checkDraw('0.500', 6);
    assert.match(box.querySelector('.calibration-context').textContent, /A 计权$/);
    assert.equal(field(box, '当前电平').textContent, '—', 'an incompatible recording must not be relabeled');
  });
});

test('invalid and null optional snapshot fields fall back to the accepted weighting and row range', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const s = halfVoltStore();
  let started;
  s.overrides[rpc.calibration_start] = p => {
    started = p;
    return ok(captureSnapshot(p, 'recording', { weighting: 'X', v_peak: -1, live_rms: 0.05, target_frames: 307200 }));
  };
  s.overrides[rpc.calibration_status] = () => ok(captureSnapshot(started, 'measured', {
    weighting: null, v_peak: null, rms: 0.05, target_frames: 307200,
  }));
  await mount(s, async doc => {
    const checkDraw = waveformDraws(doc);
    const box = await settings(doc);
    await edit(field(box, '计权方式'), 'Z');
    await click(button(box, '返回'));
    await click(button(box, '测试录制'));
    checkDraw('0.500', 6);
    assert.equal(field(box, '当前电平').textContent, '93.98 dB(Z)');
    await act(async () => t.mock.timers.tick(100));
    checkDraw('0.500', 6);
    assert.equal(field(box, '当前电平').textContent, '93.98 dB(Z)');
  });
});

test('malformed inventory ranges are rejected before the workbench is read or written', async () => {
  const bad = asset({ host: 'Asio', channels: [channel(0, -1), channel(1)] });
  const s = store({ inputs: [bad] });
  await mount(s, async doc => {
    assert.match(doc.querySelector('[role="alert"]').textContent, /输入硬件列表无效/);
    assert.equal(s.count(rpc.channel_workbench_get), 0);
    assert.equal(s.count(rpc.channel_workbench_save), 0);
  });
});

test('range-only commit with unreadable workbench requires reloading and never overwrites calibration', async () => {
  const s = store({ inputs: [asset({ channels: [channel(0, 10, 1000), channel(1)] })] });
  await mount(s, async doc => {
    s.overrides[rpc.channel_workbench_get] = () => reject('STORAGE_ERROR');
    await edit(field(doc, '主麦量程'), 1);
    assert.equal(s.count(rpc.save_managed_calibration), 1);
    assert.equal(s.count(rpc.channel_workbench_save), 0);
    assert.equal(s.disk.rows[0].full_scale_v_peak, 1);
    assert.equal(s.disk.rows[0].sensitivity_mv_pa, 1000);
    assert.equal(field(doc, '主麦量程').disabled, true);
    assert.match(doc.body.textContent, /量程.*请重新读取/);
  });
});

for (const code of ['INVALID_ARGUMENT', 'STALE_REVISION', 'WORKBENCH_INVALID']) test(`pre-commit range rejection ${code} leaves edits enabled`, async () => {
  const s = store({ inputs: [asset({ channels: [channel(0, 10, 1000), channel(1)] })] });
  s.overrides[rpc.save_managed_calibration] = () => reject(code);
  await mount(s, async doc => {
    await edit(field(doc, '主麦量程'), 1);
    assert.match(doc.querySelector('[role="alert"]').textContent, new RegExp(`保存校准失败：${code}`));
    assert.equal(field(doc, '主麦量程').disabled, false);
    assert.equal(s.disk.rows[0].full_scale_v_peak, 10);
    assert.equal(s.count(rpc.managed_inputs), 1);
  });
});

for (const code of ['STORAGE_ERROR', 'STORAGE_UNAVAILABLE']) test(`a committed range with ${code} remains blocked until inventory replays it`, async () => {
  const original = asset({ channels: [{ ...channel(0, 10, 1000), standard_spl: 94 }, channel(1)] });
  const s = store({ inputs: [original], disk: workbench([row('主麦', '5', { calibration_source: 'acoustic_capture' })]) });
  let replay;
  s.overrides[rpc.save_managed_calibration] = (p, normal) => {
    replay = normal;
    const detail = code === 'STORAGE_ERROR' ? '量程同步失败' : '量程变更已记录，通道工作台同步将自动重试：磁盘不可用';
    return scanRejection(code, detail);
  };
  s.overrides[rpc.managed_inputs] = (_, normal) => { if (replay) { replay(); replay = undefined; } return normal(); };
  await mount(s, async (doc, show) => {
    await edit(field(doc, '主麦量程'), 1);
    assert.equal(field(doc, '主麦量程').disabled, true);
    assert.match(doc.body.textContent, /量程变更结果待核对，请重新读取/);
    assert.equal(s.disk.rows[0].full_scale_v_peak, 10);
    await show({ refresh: 1 });
    assert.equal(field(doc, '主麦量程').value, '1');
    assert.equal(field(doc, '主麦量程').disabled, false);
    assert.equal(s.count(rpc.save_managed_calibration), 1);
    assert.equal(s.count(rpc.channel_workbench_save), 0);
    assert.deepEqual(s.assets.get('5').calibration, original.calibration);
  });
});

for (const [initialCalibration, sensitivity, source, initialBadge, lockedBadge] of [
  ['uncalibrated', 1000, 'manual', '需复核', '手动参数'],
  ['matching default', 50, 'default', '默认参数', '默认参数'],
  ['matching manual', 50, 'manual', '手动参数', '手动参数'],
]) test(`acoustic apply stays locked on failed workbench sync and a reread recovers sensitivity and badge (${initialCalibration})`, async () => {
  const s = store({
    inputs: [asset({ channels: [channel(0, 10, initialCalibration === 'uncalibrated' ? null : sensitivity), channel(1)] })],
    disk: workbench([row('主麦', '5', { sensitivity_mv_pa: sensitivity, calibration_source: source })]),
  });
  let started;
  s.overrides[rpc.calibration_start] = p => { started = p; return ok(captureSnapshot(p, 'measured', { correction_db: 120 })); };
  s.overrides[rpc.calibration_apply] = () => {
    const a = s.assets.get('5');
    Object.assign(a.calibration.channels[0], { trusted: true, correction_db: 120, standard_spl: 94 });
    a.calibration_revision = bump(a.calibration_revision);
    a.hardware_revision = bump(a.hardware_revision);
    s.bindings.set('5', binding(a, '8'));
    return ok(captureSnapshot(started, 'saved', { managed_input: a }));
  };
  s.overrides[rpc.channel_workbench_save] = () => scanRejection('STORAGE_ERROR', 'CPAL 磁盘写入失败');
  await mount(s, async (doc, show) => {
    assert.equal(tableBadge(doc).textContent, initialBadge);
    await click(field(doc, '主麦校准'));
    await click(button(modal(doc), '重新校准'));
    await click(button(modal(doc), '应用校准'));
    assert.equal(s.disk.rows[0].sensitivity_mv_pa, sensitivity);
    assert.equal(s.disk.rows[0].calibration_source, source);
    assert.equal(s.assets.get('5').calibration.channels[0].correction_db, 120);
    assert.equal(tableBadge(doc).textContent, lockedBadge, 'the committed trusted asset is adopted while the old row remains locked');
    assert.match(doc.body.textContent, /校准已写入硬件配置，通道列表保存失败，请重新读取/);
    assert.doesNotMatch(doc.querySelector('[role="alertdialog"]').textContent, /CPAL/i);
    assert.equal(field(doc, '主麦灵敏度').disabled, true);
    assert.equal(button(modal(doc), '重新校准').disabled, true);
    assert.equal(s.count(rpc.calibration_apply), 1);
    await click(button(doc.querySelector('[role="alertdialog"]'), '确定'));
    await click(button(modal(doc), '校准设置…'));
    assert.equal(button(modal(doc), '应用参数').disabled, true);
    await click(button(modal(doc), '关闭'));
    delete s.overrides[rpc.channel_workbench_save];
    await show({ refresh: 1 });
    assert.equal(field(doc, '主麦灵敏度').value, '50');
    assert.equal(field(doc, '主麦灵敏度').disabled, false);
    assert.ok(Math.abs(correction(s.disk.rows[0].sensitivity_mv_pa) - 120) < 1e-10);
    if (sensitivity === 50) assert.equal(s.disk.rows[0].sensitivity_mv_pa, 50, 'preserve the exact matching value');
    assert.equal(s.disk.rows[0].calibration_source, 'acoustic_capture');
    assert.equal(tableBadge(doc).textContent, '录音校准');
    await click(field(doc, '主麦校准'));
    assert.equal(modalBadge(doc).textContent, '录音校准');
    await click(button(modal(doc), '重新校准'));
    assert.equal(s.params(rpc.calibration_start).at(-1).expected_calibration_revision, '1');
  });
});

test('reread downgrades the acoustic badge when a manual save clears standard SPL without changing sensitivity', async () => {
  const saved = { ...channel(0, 10, 50), standard_spl: 94 };
  const s = store({ inputs: [asset({ channels: [saved, channel(1)] })],
    disk: workbench([row('主麦', '5', { sensitivity_mv_pa: 50, calibration_source: 'acoustic_capture' })]) });
  await mount(s, async (doc, show) => {
    assert.equal(tableBadge(doc).textContent, '录音校准');
    delete s.assets.get('5').calibration.channels[0].standard_spl;
    await show({ refresh: 1 });
    assert.equal(tableBadge(doc).textContent, '手动参数');
    assert.equal(s.disk.rows[0].sensitivity_mv_pa, 50);
    assert.equal(s.disk.rows[0].calibration_source, 'manual');
    assert.equal(s.count(rpc.save_managed_calibration), 0);
  });
});

test('confirming a rounded sensitivity display does not overwrite the saved calibration', async () => {
  const sensitivity = 500.123456789123;
  const s = store({ inputs: [asset({ channels: [{ ...channel(0, 10, sensitivity), standard_spl: 94 }, channel(1)] })],
    disk: workbench([row('主麦', '5', { sensitivity_mv_pa: sensitivity, calibration_source: 'acoustic_capture' })]) });
  await mount(s, async doc => {
    const input = field(doc, '主麦灵敏度');
    assert.notEqual(Number(input.value), sensitivity, 'the rendered cell has fewer digits than the saved value');
    await enter(input);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
    assert.equal(s.disk.rows[0].sensitivity_mv_pa, sensitivity);
    assert.equal(s.disk.rows[0].calibration_source, 'acoustic_capture');
  });
});

test('an unmapped Dyblue row can explicitly select the default range if its saved range is unset', async () => {
  const s = store({ inputs: [], disk: workbench([row('主麦', null, { full_scale_v_peak: null })], []) });
  await mount(s, async doc => {
    const range = field(doc, '主麦量程');
    assert.equal(range.value, '');
    await edit(range, 10);
    assert.equal(s.disk.rows[0].full_scale_v_peak, 10);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
  });
});

test('remapping to a calibrated device agrees with the destination correction and source', async () => {
  const host = 'Asio';
  const a = asset({ host, channels: [channel(0, 0.5, 49), channel(1)] });
  const s = store({ inputs: [a], disk: workbench([row('主麦', null, { protocol: host, sensitivity_mv_pa: 500,
    calibration_source: 'acoustic_capture', last_calibrated_at_ms: 1234 })]) });
  await mount(s, async doc => {
    await edit(field(doc, '主麦设备'), device(host).id);
    assert.equal(s.disk.rows[0].full_scale_v_peak, 0.5);
    assert.equal(field(doc, '主麦灵敏度').value, '49');
    assert.ok(Math.abs(correction(s.disk.rows[0].sensitivity_mv_pa) - a.calibration.channels[0].correction_db) < 1e-10);
    assert.equal(s.disk.rows[0].calibration_source, 'manual');
    assert.equal(s.disk.rows[0].last_calibrated_at_ms, null);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
  });
});

test('same-channel migrated 500 and 1000 mV/Pa retain exact values and source badges', async () => {
  const a = asset({ channels: [channel(0, 10, 500.0004), { ...channel(1, 0.5, 1000.0004), standard_spl: 94 }] });
  const saved = [row('主麦', '5', { sensitivity_mv_pa: 500 }), row('副麦', '5', {
    physical_channel: 2, sensitivity_mv_pa: 1000, full_scale_v_peak: 0.5, calibration_source: 'acoustic_capture',
  })];
  const s = store({ inputs: [a], disk: workbench(saved) });
  await mount(s, async doc => {
    assert.deepEqual(s.disk.rows, saved);
    assert.equal(s.count(rpc.channel_workbench_save), 0);
    assert.deepEqual([...doc.querySelectorAll('td[data-column="calibration"] .source-badge')].map(b => b.textContent), ['手动参数', '录音校准']);
  });
});

test('trusted inventory repairs a mismatched default and infers acoustic source for untagged parameters', () => {
  const a = asset({ channels: [{ ...channel(0, 10, 0.30049), standard_spl: 94 }, { ...channel(1, 10, 49), standard_spl: 114 }] });
  const saved = [row('主麦', '5', { sensitivity_mv_pa: 0.3, calibration_source: null }),
    row('副麦', '5', { physical_channel: 2, sensitivity_mv_pa: 50, calibration_source: 'default' })];
  const projected = model.reconcileWorkbench(workbench(saved), [a], {}).doc.rows;
  assert.equal(projected[0].sensitivity_mv_pa, 0.3, 'retain a three-decimal display value within 0.02 dB');
  assert.equal(projected[0].calibration_source, 'acoustic_capture');
  assert.ok(Math.abs(correction(projected[1].sensitivity_mv_pa) - a.calibration.channels[1].correction_db) < 1e-10);
  assert.equal(projected[1].calibration_source, 'acoustic_capture');
});

for (const mode of ['physical channel', 'device']) test(`remapping ${mode} uses consistent saved metadata from the destination row`, async () => {
  const primary = asset({ channels: [channel(0, 10, 1000), channel(1, 0.5, 50.01)] });
  const secondary = asset({ id: '6', host: 'Wasapi', channels: [channel(0, 0.5, 50.01), channel(1, 1)] });
  const origin = mode === 'device' ? row('主麦', null, { protocol: 'Wasapi' }) : row();
  const destination = mode === 'device' ? row('副麦', '6', { protocol: 'Wasapi', device_id: device('Wasapi').id, device_name: device('Wasapi').name })
    : row('副麦', '5', { physical_channel: 2 });
  Object.assign(destination, { sensitivity_mv_pa: 50, calibration_source: 'default', full_scale_v_peak: 0.5, last_calibrated_at_ms: 1234 });
  const destinationRows = [destination];
  // With both channels in use, device selection keeps the row's requested CH1.
  if (mode === 'device') destinationRows.push({ ...destination, id: 'CH2', name: 'CH2', physical_channel: 2, full_scale_v_peak: 1 });
  const s = store({ inputs: mode === 'device' ? [secondary] : [primary], disk: workbench([origin, ...destinationRows], ['5', '6']) });
  await mount(s, async doc => {
    if (mode === 'device') await edit(field(doc, '主麦设备'), device('Wasapi').id);
    else await edit(field(doc, '主麦通道'), 2);
    const mapped = s.disk.rows[0];
    assert.equal(mapped.hardware_id, destination.hardware_id);
    assert.equal(mapped.physical_channel, destination.physical_channel);
    assert.equal(mapped.sensitivity_mv_pa, 50);
    assert.equal(mapped.calibration_source, 'default');
    assert.equal(mapped.last_calibrated_at_ms, 1234);
    assert.equal(s.count(rpc.save_managed_calibration), 0);
  });
});

for (const host of ['Wasapi', 'Asio']) test(`first ${host} binding saves the unmapped draft range instead of the register default`, async () => {
  const draft = row('主麦', null, { protocol: host, full_scale_v_peak: 2, sensitivity_mv_pa: 50, calibration_source: 'default' });
  const s = store({ inputs: [], disk: workbench([draft], []) });
  await mount(s, async (doc, show) => {
    await edit(field(doc, '主麦设备'), device(host).id);
    assert.equal(s.count(rpc.register_managed_input), 1);
    assert.equal(s.params(rpc.save_managed_calibration)[0].full_scale_v_peak, 2);
    assert.equal(s.assets.get(s.disk.rows[0].hardware_id).channel_ranges[0].full_scale_v_peak, 2);
    await show({ refresh: 1 });
    assert.equal(field(doc, '主麦量程').value, '2');
  });
});

test('legacy Dyblue range inventory still supplies ranges for discovered uncalibrated rows', () => {
  const a = asset({ channels: [channel(0, 0.1), channel(1, 0.5)] });
  delete a.channel_ranges;
  const projected = model.reconcileWorkbench(workbench([], []), [a], {});
  assert.deepEqual(projected.doc.rows.map(r => [r.full_scale_v_peak, r.sensitivity_mv_pa, r.calibration_source]),
    [[0.1, 50, 'default'], [0.5, 50, 'default']]);
  assert.deepEqual(model.parseWorkbenchDocument(projected.doc), projected.doc);
});

for (const [source, standardSpl, correctionDb] of [['manual', null, correction(1000)], ['acoustic_capture', 94, 120], ['acoustic_capture', 94, 520]]) {
  test(`switching the native sample rate copies ${source} calibration (${correctionDb} dB) and non-default ranges`, async () => {
    const host = 'Wasapi';
    const sensitivity = readings.sensitivityMvPaFromCorrectionDb(correctionDb);
    const calibrated = { ...channel(0, 2.5, sensitivity), correction_db: correctionDb, standard_spl: standardSpl };
    const a = asset({ host, channels: [calibrated, channel(1, 0.5)] });
    const s = store({ inputs: [a], disk: workbench([row('主麦', '5', { protocol: host, full_scale_v_peak: 2.5,
      sensitivity_mv_pa: sensitivity, calibration_source: source })]) });
    await mount(s, async (doc, show) => {
      await edit(field(doc, '主麦采样率'), 48000);
      const replacement = s.assets.get(s.disk.rows[0].hardware_id);
      assert.notEqual(replacement.hardware_id, a.hardware_id);
      assert.deepEqual(replacement.channel_ranges.map(ch => ch.full_scale_v_peak), [2.5, 0.5]);
      assert.equal(replacement.calibration.channels[0].correction_db, calibrated.correction_db);
      assert.equal(replacement.calibration.channels[0].standard_spl, standardSpl);
      assert.equal(s.params(rpc.save_managed_calibration)[0].snapshot_copy, true);
      assert.equal(s.disk.rows[0].calibration_source, source);
      await show({ refresh: 1 });
      assert.equal(field(doc, '主麦量程').value, '2.5');
      assert.equal(field(doc, '主麦灵敏度').value, readings.cleanNumericText(sensitivity));
    });
  });
}

test('Dyblue uses the exact specified rates within the device format bounds', () => {
  assert.deepEqual(model.DYBLUE_SAMPLE_RATES, rates);
  assert.deepEqual(model.supportedRatesForDevice(device(), 2), rates);
  assert.deepEqual(model.supportedRatesForDevice(device(), 3), []);
  const bounded = device();
  Object.assign(bounded.formats[0], { min_sample_rate: 12800, max_sample_rate: 51200 });
  assert.deepEqual(model.supportedRatesForDevice(bounded, 1), [12800, 16000, 20480, 25600, 32000, 44100, 48000, 51200]);
});

test('Dyblue registers at 51200 and switches physical channel range and sensitivity', async () => {
  const s = store({ inputs: [], disk: workbench([row('网络', null)], []) });
  s.overrides[rpc.register_managed_input] = (_p, normal) => {
    const res = normal(); const a = res.value.managed_input;
    const other = asset({ id: a.hardware_id, alias: a.alias, channels: [channel(0), channel(1, 0.5, 75)] });
    s.assets.set(other.hardware_id, other); return ok({ managed_input: other });
  };
  await mount(s, async doc => {
    await edit(field(doc, '网络设备'), device().id);
    assert.deepEqual(s.params(rpc.register_managed_input), [{ host: 'Dyblue', device_id: device().id, alias: '网络', sample_rate: 51200, channels: 2 }]);
    assert.deepEqual([...field(doc, '网络量程').options].map(o => +o.value), ranges);
    await edit(field(doc, '网络通道'), 2);
    assert.equal(s.disk.rows[0].full_scale_v_peak, 0.5);
    assert.ok(Math.abs(s.disk.rows[0].sensitivity_mv_pa - 75) < 1e-8);
  });
});

for (const replay of [false, true]) test(`first refresh preserves unexplained workbench conflicts (replay=${replay})`, async () => {
  const s = store({ inputs: [asset({ channels: [{ ...channel(0, 2.5, 50), workbench_conflict: true }, channel(1)] })],
    disk: workbench([row(), row('副麦', '5', { full_scale_v_peak: 5 })]) });
  s.overrides[rpc.managed_inputs] = async (_p, normal) => {
    await Promise.resolve();
    if (replay) s.disk.rows[0].full_scale_v_peak = 2.5;
    return normal();
  };
  s.overrides[rpc.channel_workbench_get] = (_p, normal) => {
    assert.equal(s.disk.rows[0].full_scale_v_peak, replay ? 2.5 : 10); return normal();
  };
  await mount(s, async doc => {
    assert.match(doc.body.textContent, /量程冲突/);
    assert.equal(field(doc, '主麦量程').value, replay ? '2.5' : '10');
    assert.equal(field(doc, '副麦量程').value, '5');
    assert.equal(s.count(rpc.channel_workbench_save), 0);
    await click(field(doc, '主麦校准'));
    assert.equal(button(modal(doc), '重新校准').disabled, true);
    assert.equal(s.count(rpc.calibration_start), 0);
  });
});

test('reload reads the post-replay disk and awaits saving projected sensitivity before enabling capture', async () => {
  const s = store();
  await mount(s, async (doc, show) => {
    s.assets.set('5', asset({ channels: [channel(0, 2.5, 50), channel(1)] }));
    s.overrides[rpc.managed_inputs] = async (_p, normal) => {
      await Promise.resolve();
      Object.assign(s.disk.rows[0], { full_scale_v_peak: 2.5, calibration_source: null });
      return normal();
    };
    const done = defer();
    s.overrides[rpc.channel_workbench_save] = async (_p, normal) => { await done.promise; return normal(); };
    await show({ refresh: 1 });
    assert.equal(s.count(rpc.channel_workbench_save), 1);
    assert.equal(s.disk.rows[0].sensitivity_mv_pa, 1000);
    assert.equal(field(doc, '主麦校准').disabled, true);
    await act(async () => done.resolve());
    assert.equal(field(doc, '主麦灵敏度').value, '50');
    assert.ok(Math.abs(s.disk.rows[0].sensitivity_mv_pa - 50) < 1e-8);
    await click(field(doc, '主麦校准')); await click(button(modal(doc), '重新校准'));
    assert.equal(s.count(rpc.calibration_start), 1);
  });
});

test('structured inventory requires the exact managed input envelope before reading the workbench', async () => {
  const s = store();
  s.overrides[rpc.managed_inputs] = () => ok({ inputs: [...s.assets.values()] });
  await mount(s, async doc => {
    assert.deepEqual(s.params(rpc.managed_inputs), [{}]);
    assert.match(doc.body.textContent, /输入硬件列表无效/);
    assert.equal(s.count(rpc.channel_workbench_get), 0);
    assert.equal(s.count(rpc.channel_workbench_save), 0);
  });
});

for (const reply of [reject('STORAGE_ERROR'), ok(null)]) test(`refresh rejects ${reply.ok ? 'a null strict GET' : 'a strict GET failure'} without saving or making cached rows editable`, async () => {
  const s = store();
  s.overrides[rpc.channel_workbench_get] = () => reply;
  await withDom({ invokeManagedHardware: s.dispatch }, async (doc, render) => {
    const stale = workbench([row('旧缓存', null)]);
    localStorage.setItem(model.WORKBENCH_STORAGE_KEY, JSON.stringify(stale));
    await render(h(hardware.DevelopManagedInputs, base));
    assert.match(doc.body.textContent, /读取采集硬件失败/);
    assert.equal(button(doc, '新增输入').disabled, true);
    assert.equal(s.count(rpc.channel_workbench_save), 0);
    assert.deepEqual(cache(), stale);
  });
});

for (const ack of ['direct', 'lost']) test(`managed calibration mirrors siblings and starts using committed revisions (${ack})`, async () => {
  const s = store({ disk: workbench([row(), row('副麦', '5', { sensor_notes: '保留' })]) });
  if (ack === 'lost') s.overrides[rpc.channel_workbench_save] = (_p, normal) => { normal(); return timeout(); };
  await mount(s, async doc => {
    await dirtyStart(doc);
    assert.equal(s.count(rpc.save_managed_calibration), 1);
    assert.equal(s.count(rpc.calibration_start), 1);
    assert.equal(s.params(rpc.calibration_start)[0].expected_hardware_revision, '2');
    assert.equal(s.params(rpc.calibration_start)[0].expected_calibration_revision, '1');
    assert.equal(s.params(rpc.calibration_start)[0].expected_binding_revision, '8');
    assert.deepEqual(s.disk.rows.map(r => [r.full_scale_v_peak, r.sensitivity_mv_pa, r.sensor_notes]), [[2.5, 50, ''], [2.5, 50, '保留']]);
    assert.deepEqual(cache(), s.disk);
    await click(button(modal(doc), '校准设置…'));
    assert.equal(button(modal(doc), '撤销编辑').disabled, true);
  });
});

for (const correctionDb of [null, 120, 520]) for (const lost of [false, true]) test(`rolls back only a rejected edit (correction=${correctionDb}, lost=${lost})`, async () => {
  const trusted = correctionDb !== null;
  const sensitivity = readings.sensitivityMvPaFromCorrectionDb(correctionDb);
  const original = { ...channel(0, 10, sensitivity), correction_db: correctionDb, standard_spl: trusted ? 94 : null };
  const s = store({ inputs: [asset({ channels: [original, channel(1)] })],
    disk: workbench([trusted ? row('主麦', '5', { sensitivity_mv_pa: sensitivity,
      calibration_source: 'acoustic_capture' }) : row()]) });
  s.overrides[rpc.channel_workbench_save] = () => lost ? timeout() : reject('WORKBENCH_RANGE_CONFLICT');
  await mount(s, async doc => {
    await dirtyStart(doc, 2.5, 60);
    const calls = s.params(rpc.save_managed_calibration);
    assert.equal(calls.length, 2);
    assert.deepEqual(calls[1], { hardware_id: '5', expected_hardware_revision: '2', expected_calibration_revision: '1',
      channel_index: 0, range_only: false, trusted, correction_db: original.correction_db,
      standard_spl: original.standard_spl, snapshot_copy: true, full_scale_v_peak: 10, dyblue_full_scale_v_peak: 10 });
    assert.notEqual(calls[0].snapshot_copy, true, 'manual edit does not use snapshot bounds');
    assert.equal(calls[0].standard_spl ?? null, null, 'manual edit clears the acoustic reference');
    const restored = s.assets.get('5').calibration.channels[0];
    assert.equal(restored.standard_spl, original.standard_spl);
    assert.equal(restored.correction_db, original.correction_db);
    assert.equal(s.count(rpc.calibration_start), 0);
    assert.equal(s.disk.rows[0].full_scale_v_peak, 10);
    if (lost) assert.ok(s.calls.findLastIndex(c => c.method === rpc.channel_workbench_get) < s.calls.findLastIndex(c => c.method === rpc.save_managed_calibration));
  });
});

for (const state of ['repair-only', 'other', 'unreadable']) test(`unconfirmed calibration keeps dirty edits and does not roll back or start (${state})`, async () => {
  const s = store({ disk: workbench([row(), row('副麦')]) });
  s.overrides[rpc.channel_workbench_save] = () => {
    if (state === 'repair-only') s.disk.rows.forEach(r => { r.full_scale_v_peak = 2.5; });
    if (state === 'other') s.disk.rows[1].sensor_notes = '另一个编辑';
    if (state === 'unreadable') s.overrides[rpc.channel_workbench_get] = () => reject('STORAGE_ERROR');
    return timeout();
  };
  await mount(s, async doc => {
    const box = await dirtyStart(doc);
    assert.equal(s.count(rpc.save_managed_calibration), 1);
    assert.equal(s.count(rpc.calibration_start), 0);
    assert.match(doc.querySelector('[role=alertdialog]').textContent, state === 'repair-only' ? new RegExp(repairOnly) : /未确认|待核对/);
    assert.deepEqual(cache(), s.disk);
    assert.equal(field(doc, '主麦量程').value, state === 'repair-only' ? '2.5' : '10');
    assert.equal(field(doc, '主麦灵敏度').value, '1000');
    await click(button(doc.querySelector('[role=alertdialog]'), '确定'));
    await click(button(box, '校准设置…'));
    assert.equal(button(box, '撤销编辑').disabled, false);
    assert.equal(field(box, '灵敏度').value, '50');
  });
});

for (const lost of [false, true]) test(`unassigned inline and modal edits remain workbench-only, including immediate follow-up (lost=${lost})`, async () => {
  const s = store({ inputs: [], disk: workbench([], []) });
  await mount(s, async (doc, show) => {
    await click(button(doc, '新增输入'));
    const name = '输入 1';
    await number(field(doc, `${name}量程`), 3);
    await number(field(doc, `${name}灵敏度`), 80);
    assert.deepEqual([s.disk.rows[0].full_scale_v_peak, s.disk.rows[0].sensitivity_mv_pa], [3, 80]);
    const box = await settings(doc, name);
    await edit(field(box, '采集卡量程'), 2.5); await edit(field(box, '灵敏度'), 55);
    const save = defer();
    s.overrides[rpc.channel_workbench_save] = async (_p, normal) => {
      await save.promise; const res = normal(); delete s.overrides[rpc.channel_workbench_save]; return lost ? timeout() : res;
    };
    await click(button(box, '应用参数'));
    assert.equal(field(doc, `${name}量程`).value, '3');
    assert.equal(cache().rows[0].full_scale_v_peak, 3);
    await act(async () => save.resolve());
    assert.equal(button(box, '撤销编辑').disabled, true);
    assert.equal(cache().rows[0].full_scale_v_peak, 2.5);
    await click(button(box, '返回'));
    assert.equal(button(box, '重新校准').disabled, true);
    await click(button(box, '关闭'));
    await number(field(doc, `${name}灵敏度`), 60);
    assert.deepEqual([s.disk.rows[0].full_scale_v_peak, s.disk.rows[0].sensitivity_mv_pa], [2.5, 60]);
    await show({ refresh: 1 });
    assert.equal(field(doc, `${name}量程`).value, '2.5');
    assert.equal(field(doc, `${name}灵敏度`).value, '60');
    assert.equal(s.count(rpc.save_managed_calibration), 0);
    assert.equal(s.count(rpc.calibration_start), 0);
  });
});

for (const state of ['previous', 'other', 'invalid-get']) test(`unassigned lost-ack write does not clear dirty on ${state} readback`, async () => {
  const s = store({ inputs: [], disk: workbench([row('主麦', null)], []) });
  await mount(s, async doc => {
    const box = await settings(doc);
    await edit(field(box, '采集卡量程'), 2.5);
    s.overrides[rpc.channel_workbench_save] = () => {
      if (state === 'other') s.disk.rows[0].sensor_notes = '已通过其他界面编辑';
      if (state === 'invalid-get') s.overrides[rpc.channel_workbench_get] = () => ok(null);
      return timeout();
    };
    await click(button(box, '应用参数'));
    assert.ok(doc.querySelector('[role=alertdialog]'));
    assert.equal(button(box, '撤销编辑').disabled, false);
    assert.equal(field(doc, '主麦量程').value, '10');
    assert.equal(s.count(rpc.save_managed_calibration), 0);
    assert.equal(s.count(rpc.calibration_start), 0);
    assert.deepEqual(cache(), s.disk);
  });
});

test('short-lived session locks do not replay inventory and overwrite workbench during an open calibration', async () => {
  const s = store();
  await mount(s, async (doc, show) => {
    await click(field(doc, '主麦校准'));
    const calls = s.count(rpc.managed_inputs);
    await show({ blocked: true });
    assert.equal(s.count(rpc.managed_inputs), calls);
    await show({ blocked: false });
    assert.equal(s.count(rpc.managed_inputs), calls);
  });
});

for (const mutation of ['rename', 'calibrate']) test(`enriched ${mutation} reply protects referenced asset when its only row is deleted and reassigned`, async () => {
  const s = store({ inputs: [asset({ channels: [channel(0, 2.5, 50), channel(1)] })],
    disk: workbench([row('主麦', '5', { full_scale_v_peak: 2.5, sensitivity_mv_pa: 50 })]) });
  const method = mutation === 'rename' ? rpc.rename_managed_input : rpc.save_managed_calibration;
  s.overrides[method] = (_p, normal) => {
    const updated = normal().value.managed_input;
    updated.in_use = true;
    return ok({ managed_input: updated });
  };
  await mount(s, async doc => {
    const name = mutation === 'rename' ? '新名称' : '主麦';
    const sens = mutation === 'rename' ? 50 : 75;
    if (mutation === 'rename') await number(field(doc, '主麦名称'), name);
    else await number(field(doc, '主麦灵敏度'), sens);
    await click(field(doc, `删除${name}`));
    assert.equal(s.count(rpc.remove_managed_input), 0);
    assert.deepEqual(s.disk, workbench([]));
    // From a capture consumer's perspective the authoritative range and binding outlive all rows.
    const a = s.assets.get('5');
    assert.equal(a.dyblue_channel_ranges[0].full_scale_v_peak, 2.5);
    assert.ok(s.bindings.has('5'));
    const projected = model.reconcileWorkbench(workbench([], []), [a], { '5': { pending: false, result: s.bindings.get('5') } });
    assert.equal(projected.doc.rows[0].full_scale_v_peak, 2.5);
    assert.ok(Math.abs(projected.doc.rows[0].sensitivity_mv_pa - sens) < 1e-8);
    await click(button(doc, '新增输入'));
    await edit(field(doc, '输入 1协议'), 'Dyblue'); await edit(field(doc, '输入 1设备'), device().id);
    assert.equal(s.count(rpc.register_managed_input), 0);
    assert.equal(s.disk.rows[0].full_scale_v_peak, 2.5);
    assert.ok(Math.abs(s.disk.rows[0].sensitivity_mv_pa - sens) < 1e-8);
  });
});

for (const recovery of ['restored', 'still switched', 'different known IDs', 'unreadable', 'rejected']) {
  test(`rate rollback verifies workbench restoration before cleaning up aliases (${recovery})`, async () => {
    const prev = workbench([row('主麦', '5', { full_scale_v_peak: 2.5, sensitivity_mv_pa: 50 }),
      row('副麦', '5', { physical_channel: 2, full_scale_v_peak: 0.5 })]);
    const s = store({ inputs: [asset({ channels: [channel(0, 2.5, 50), channel(1, 0.5)] })], disk: prev });
    s.overrides[rpc.remove_managed_input] = (p, normal) => p.hardware_id === '5' ? reject('MANAGED_INPUT_IN_USE') : normal();
    let switchedDoc;
    let stagedAssets;
    let stagedBindings;
    s.overrides[rpc.channel_workbench_save] = (p, normal) => {
      if (p.rows.every(row => row.hardware_id === '6')) {
        switchedDoc = structuredClone(normal().value);
        return ok(switchedDoc);
      }
      assert.deepEqual(p, prev, 'the rollback must attempt to restore the exact original document');
      stagedAssets = structuredClone(s.assets);
      stagedBindings = structuredClone(s.bindings);
      if (recovery === 'rejected') return reject('STORAGE_ERROR');
      if (recovery !== 'still switched') normal();
      if (recovery === 'different known IDs') s.disk.known_hardware_ids.push('6');
      if (recovery === 'unreadable') s.overrides[rpc.channel_workbench_get] = () => reject('STORAGE_ERROR');
      return timeout();
    };

    await mount(s, async (doc, show) => {
      const start = s.calls.length;
      await edit(field(doc, '主麦采样率'), 48000);
      assert.equal(s.count(rpc.channel_workbench_save), 2, 'never retry the restore write');
      assert.ok(switchedDoc && stagedAssets && stagedBindings);
      const rollbackCalls = s.calls.slice(start);
      const restoreAt = rollbackCalls.findLastIndex(c => c.method === rpc.channel_workbench_save);
      assert.deepEqual(rollbackCalls[restoreAt - 1], { method: rpc.remove_managed_input, params: {
        hardware_id: '5', expected_hardware_revision: '1',
      } });
      const afterRestore = rollbackCalls.slice(restoreAt + 1);
      if (recovery === 'restored') {
        assert.deepEqual(afterRestore.map(c => c.method), [rpc.channel_workbench_get, rpc.remove_managed_input,
          rpc.rename_managed_input, rpc.native_binding, rpc.bind_native_input, rpc.managed_inputs,
          rpc.channel_workbench_get, rpc.native_binding]);
        assert.deepEqual([...s.assets.keys()], ['5']);
        assert.equal(s.assets.get('5').alias, '主麦');
        assert.equal(s.bindings.get('5').binding_revision, '8');
        assert.match(doc.body.textContent, /已恢复原设备/);
        await show({ refresh: 1 });
        assert.deepEqual(s.disk, prev);
        assert.deepEqual(cache(), prev);
        assert.equal(s.count(rpc.channel_workbench_save), 2, 'reload does not materialize staging rows');
        assert.equal(doc.querySelectorAll('tbody tr:not(.audio-blank-row)').length, prev.rows.length);
        assert.equal(field(doc, '主麦采样率').value, '51200');
      } else {
        assert.deepEqual(afterRestore.map(c => c.method), recovery === 'rejected' ? [] : [rpc.channel_workbench_get]);
        assert.deepEqual(s.assets, stagedAssets);
        assert.deepEqual(s.bindings, stagedBindings);
        assert.match(doc.body.textContent, /切换采样率结果未确认/);
        assert.deepEqual(cache(), recovery === 'unreadable' ? switchedDoc : s.disk);
        assert.equal(field(doc, '主麦采样率').value, recovery === 'different known IDs' ? '51200' : '48000');
      }
    });
  });
}

for (const mode of ['in-use', 'rename-reject', 'save-reject', 'save-lost-old', 'save-lost-new', 'save-unreadable',
  'remove-reject', 'remove-ok-cleanup-pending', 'remove-lost-present', 'remove-lost-deleted', 'remove-uncertain', 'remove-unreadable']) {
  test(`backup alias switching safely resolves ${mode}`, async () => {
    const prev = workbench([row('主麦', '5', { full_scale_v_peak: 2.5, sensitivity_mv_pa: 50 })]);
    const s = store({ inputs: [asset({ used: mode === 'in-use', channels: [channel(0, 2.5, 50), channel(1, 0.5)] })], disk: prev });
    if (mode === 'rename-reject') s.overrides[rpc.rename_managed_input] = (p, normal) => p.hardware_id === '6' ? reject('MANAGED_INPUT_ALIAS_EXISTS') : normal();
    if (mode.startsWith('save-')) s.overrides[rpc.channel_workbench_save] = (_p, normal) => {
      if (mode === 'save-reject') return reject('STORAGE_ERROR');
      if (mode === 'save-lost-new') normal();
      if (mode === 'save-unreadable') s.overrides[rpc.channel_workbench_get] = () => reject('STORAGE_ERROR');
      return timeout();
    };
    if (mode.startsWith('remove-')) s.overrides[rpc.remove_managed_input] = (p, normal) => {
      if (p.hardware_id !== '5') return normal();
      if (mode === 'remove-reject') return reject('MANAGED_INPUT_IN_USE');
      if (mode === 'remove-lost-present') return timeout();
      if (mode === 'remove-unreadable') { s.overrides[rpc.managed_inputs] = () => reject('STORAGE_ERROR'); return timeout(); }
      const res = normal();
      if (mode === 'remove-ok-cleanup-pending') return ok({ ...res.value, sidecar_cleanup_pending: true });
      return mode === 'remove-uncertain' ? reject('MANAGED_INPUT_COMMIT_UNCERTAIN') : timeout();
    };
    await mount(s, async (doc, show) => {
      await edit(field(doc, '主麦采样率'), 48000);
      if (mode === 'in-use') {
        assert.equal(s.count(rpc.register_managed_input), 0);
        assert.match(doc.body.textContent, /引用/); return;
      }
      const untrustedWrite = s.params(rpc.save_managed_calibration).find(p => p.channel_index === 1);
      assert.equal(untrustedWrite.dyblue_full_scale_v_peak, 0.5);
      assert.equal(untrustedWrite.range_only, true);
      const retained = mode.endsWith('unreadable');
      const success = ['save-lost-new', 'remove-ok-cleanup-pending', 'remove-lost-deleted', 'remove-uncertain'].includes(mode);
      if (retained) {
        assert.deepEqual([...s.assets.keys()], ['5', '6']);
        assert.match(doc.body.textContent, /未确认|待核对/);
        assert.equal(s.disk.rows[0].hardware_id, mode === 'save-unreadable' ? '5' : '6');
        assert.equal(s.params(rpc.remove_managed_input).filter(p => p.hardware_id === '6').length, 0);
      } else if (success) {
        assert.deepEqual([...s.assets.keys()], ['6']);
        assert.equal(s.assets.get('6').alias, '主麦');
        assert.deepEqual(s.disk.known_hardware_ids, ['6']);
        assert.deepEqual([s.disk.rows[0].hardware_id, s.disk.rows[0].full_scale_v_peak], ['6', 2.5]);
        assert.equal(s.params(rpc.bind_native_input).at(-1).expected_binding_revision, '10',
          'only the trusted snapshot advances the binding revision');
        await show({ refresh: 1 });
        assert.equal(field(doc, '主麦采样率').value, '48000');
      } else {
        assert.deepEqual([...s.assets.keys()], ['5']);
        assert.deepEqual(s.disk, prev);
        assert.equal(s.assets.get('5').alias, '主麦');
        assert.equal(s.bindings.get('5').binding.device_id, device().id);
        const removedReplacement = s.calls.findIndex(c => c.method === rpc.remove_managed_input && c.params.hardware_id === '6');
        if (mode.startsWith('remove-')) {
          const restore = s.calls.findIndex(c => c.method === rpc.channel_workbench_save && c.params.rows[0].hardware_id === '5');
          assert.ok(restore >= 0 && restore < removedReplacement, 'persist old document before deleting replacement');
        }
        assert.ok(removedReplacement >= 0);
        await show({ refresh: 1 });
        assert.equal(field(doc, '主麦采样率').value, '51200');
      }
    });
  });
}
