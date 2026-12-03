const assert = require('node:assert/strict');
const { randomFillSync } = require('node:crypto');
const { realpathSync } = require('node:fs');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { deflateSync } = require('node:zlib');
const { JSDOM } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));
const savedFixture = require('./fixtures/develop-historical-dashboard.json');

let server, ChannelMetricsDialog, AnalysisHeatmap, analysisData, HistoricalStftCache, parseDashboard;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ ChannelMetricsDialog } = await server.ssrLoadModule('/src/ChannelMetricsDialog.tsx'));
  ({ AnalysisHeatmap } = await server.ssrLoadModule('/src/AnalysisCharts.tsx'));
  analysisData = await server.ssrLoadModule('/src/analysisData.ts');
  ({ HistoricalStftCache } = await server.ssrLoadModule('/src/historicalStftCache.ts'));
  ({ parseDevelopHistoricalDashboard: parseDashboard } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts'));
});
after(async () => server?.close());

async function mount(run) {
  const { window } = new JSDOM('<main></main>', { url: 'http://localhost/', pretendToBeVisual: true });
  const { document } = window;
  const globals = { window, document, navigator: window.navigator, Node: window.Node, HTMLElement: window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, writable: true, configurable: true });
  const root = require(realpathSync.native(require.resolve('react-dom/client'))).createRoot(document.querySelector('main'));
  try { await run({ window, document, render: node => act(async () => root.render(node)) }); }
  finally {
    await act(async () => root.unmount());
    window.close();
    for (const key of Object.keys(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
}

const channel = (settings, flags = {}) => ({
  channel_index: 0, recording: true, revision: 'rev-1', fft_golden_mode: 'off', oct_golden_mode: 'off', has_golden_sample: false,
  ...flags, settings: {
    spl_weighting: 'A', spl_time_constant: 0.035, spl_lower_enabled: false, spl_upper_enabled: false,
    spl_average_lower_enabled: false, spl_average_upper_enabled: false, spl_lower_limit: 40, spl_upper_limit: 85,
    spl_average_lower_limit: 40, spl_average_upper_limit: 85, fft_nfft: 1024, fft_weighting: 'A',
    fft_x_axis_scale: 'linear', oct_weighting: 'A', fft_band_limits: [], oct_band_limits: [],
    stft_color_scale_enabled: false, stft_color_scale_min_db: -120, stft_color_scale_max_db: 0,
    stft_score_enabled: false, stft_score_summary_mode: 'min', stft_score_percentile: 10,
    stft_score_loudness_reference_sone: 10, stft_score_modulation_reference: 0.2, ...settings,
  },
});
const dialogProps = { configId: '7', canEdit: true, onClose() {}, onSaved() {} };
const button = (doc, label) => [...doc.querySelectorAll('button')].find(node => node.textContent === label);
const change = (window, field, value) => act(async () => {
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), 'value').set.call(field, value);
  field.dispatchEvent(new window.Event(field.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
});
function metricsRpc(window, initial, writes, saved = () => channel({}, { stft_params_materialized: true })) {
  window.backend = { invokeChannelMetrics: async (method, params) => {
    if (method === 'config.channel_metrics_status') {
      assert.deepEqual(params, { config_id: '7' });
      return { ok: true, value: { config_id: '7', channels: Array.isArray(initial) ? initial : [initial] } };
    }
    assert.equal(method, 'config.update_channel_metrics');
    writes.push(params);
    return { ok: true, value: { config_id: '7', changed: true, channel: saved(params.settings) } };
  } };
}

test('STFT controls show exact limits and live geometry, gate Save, and honor read-only', async () => mount(async ({ window, document, render }) => {
  const writes = [], confirmed = [];
  const props = { ...dialogProps, onSaved: changed => confirmed.push(changed) };
  metricsRpc(window, channel({ stft_win_length: 1024, stft_hop: 512 }), writes,
    settings => channel(settings, { stft_params_materialized: true }));
  await render(h(ChannelMetricsDialog, props));
  const win = document.querySelector('[aria-label="STFT 窗长（win_length）"]');
  const hop = document.querySelector('input[name="stft_hop"]');
  const save = button(document, '保存');
  assert.ok(win && hop, 'window length and hop controls');
  assert.deepEqual([...win.options].map(o => o.value), ['256', '512', '1024', '2048', '4096']);
  assert.deepEqual([win.value, hop.value, hop.type, hop.min, hop.max, hop.step], ['1024', '512', 'number', '64', '1024', '1']);
  assert.match(document.body.textContent, /重叠率 50\.0% · nfft = 1024 · 帧步进 ≈ 10\.67 ms（@ 48 kHz）/);
  assert.equal(document.querySelector('[name="stft_nfft"], [name="stft_overlap"]'), null);
  assert.equal(save.disabled, true, 'absent materialization flag behaves as materialized');
  for (const invalid of ['32', '2048', '128.5', '']) {
    await change(window, hop, invalid);
    assert.equal(hop.getAttribute('aria-invalid'), 'true', invalid);
    assert.ok(hop.classList.contains('invalid'));
    assert.ok(hop.closest('label').querySelector('.channel-metric-field-error'));
    assert.equal(save.disabled, true);
  }
  await change(window, hop, '256');
  assert.equal(hop.hasAttribute('aria-invalid'), false);
  assert.equal(save.disabled, false);
  await change(window, win, '4096');
  await change(window, hop, '64');
  assert.equal(hop.max, '4096');
  assert.match(document.body.textContent, /重叠率 98\.4% · nfft = 4096 · 帧步进 ≈ 1\.33 ms（@ 48 kHz）/);
  assert.equal(document.querySelector('fieldset:has([name="stft_hop"]) .hardware-warning'), null);
  await render(h(ChannelMetricsDialog, { ...props, canEdit: false }));
  assert.ok(win.matches(':disabled') && hop.matches(':disabled') && save.disabled);
  await act(async () => save.click());
  assert.deepEqual(writes, []);
  await render(h(ChannelMetricsDialog, props));
  await act(async () => save.click());
  assert.deepEqual(writes, [{ config_id: '7', channel_index: 0, revision: 'rev-1', settings: { stft_win_length: 4096, stft_hop: 64 } }]);
  assert.deepEqual(confirmed, [true]);
}));

test('legacy STFT score settings do not render or get saved, but Golden band limits remain editable', async () => mount(async ({ window, document, render }) => {
  const writes = [];
  metricsRpc(window, channel({ stft_score_enabled: true, stft_score_summary_mode: 'obsolete',
    stft_score_percentile: null }, { fft_golden_mode: 'delta', oct_golden_mode: 'absolute',
    has_golden_sample: true }), writes);
  await render(h(ChannelMetricsDialog, dialogProps));
  assert.equal(document.querySelector('[name^="stft_score_"]'), null);
  assert.doesNotMatch(document.body.textContent, /STFT 评分/);
  for (const band of ['FFT', '倍频程']) {
    const limits = document.querySelector(`[aria-label="${band} 频带限值"]`);
    assert.match(limits.textContent, /限值以黄金样本为参考/);
    assert.ok(limits.querySelector('button:not(:disabled)'));
  }
  await change(window, document.querySelector('[name="stft_hop"]'), '256');
  await act(async () => button(document, '保存').click());
  assert.equal(writes.length, 1);
  assert.deepEqual(writes[0].settings, { stft_win_length: 1024, stft_hop: 256 });
}));

test('explicit Save materializes an unchanged legacy pair without locking the channel chooser', async () => mount(async ({ window, document, render }) => {
  const writes = [], confirmed = [];
  metricsRpc(window, [channel({ stft_nfft: 2048, stft_overlap: 0.75 }, { stft_params_materialized: false }),
    channel({ stft_nfft: 8192 }, { channel_index: 1, stft_params_materialized: false })], writes,
  settings => channel(settings, { stft_params_materialized: true }));
  await render(h(ChannelMetricsDialog, { ...dialogProps, onSaved: changed => confirmed.push(changed) }));
  const win = document.querySelector('[name="stft_win_length"]');
  const hop = document.querySelector('[name="stft_hop"]');
  const chooser = document.querySelector('[aria-label="物理通道"]');
  const save = button(document, '保存');
  assert.ok(win && hop);
  assert.deepEqual([win.value, hop.value], ['2048', '512']);
  assert.match(document.body.textContent, /重叠率 75\.0% · nfft = 2048 · 帧步进 ≈ 10\.67 ms（@ 48 kHz）/);
  assert.equal(save.disabled, false);
  assert.equal(chooser.disabled, false);
  await change(window, chooser, '1');
  assert.deepEqual([win.value, hop.value], ['4096', '2048']);
  await change(window, chooser, '0');
  await act(async () => save.click());
  assert.deepEqual(writes, [{ config_id: '7', channel_index: 0, revision: 'rev-1', settings: { stft_win_length: 2048, stft_hop: 512 } }]);
  assert.deepEqual(confirmed, [true]);
}));

const selection = { runId: savedFixture.run_id, configId: savedFixture.config_id, causalRevision: savedFixture.causal_revision,
  manualRevision: savedFixture.manual_judgment_revision, successfulAttemptId: savedFixture.latest_successful_attempt_id };
const identity = { runId: selection.runId, attemptId: selection.successfulAttemptId, sourceChannel: 4 };
const compress = bytes => deflateSync(Buffer.from(bytes)).toString('base64');
const response = (params, status) => ({ status, run_id: params.run_id,
  attempt_id: params.expected.latest_successful_attempt_id, source_channel: params.source_channel });
const wireTile = (bytes, overrides) => ({ encoding: 'u8_zlib_b64', col_offset: 0, cols: 2, total_cols: 2, next_col_offset: null,
  rows: 2, time_start_sec: 1.5, time_step_sec: 0.5, freq_start_hz: 0, freq_step_hz: 20, data_min_db: -40, data_max_db: 10,
  levels_u8_zlib_b64: compress(bytes), unit: 'dB', win_length: 1024, hop: 64, color_scale_db: null, ...overrides });
const ready = (params, bytes = [1, 2, 3, 4], overrides) => ({ ...response(params, 'ready'), stft: wireTile(bytes, overrides) });
const paramsFor = (pick = selection, source_channel = 4) => ({ run_id: pick.runId, config_id: pick.configId, source_channel,
  expected: { causal_revision: pick.causalRevision, manual_judgment_revision: pick.manualRevision,
    latest_successful_attempt_id: pick.successfulAttemptId } });
const tick = () => new Promise(resolve => setImmediate(resolve));
const deferred = () => { let resolve; const promise = new Promise(done => { resolve = done; }); return { promise, resolve }; };
function until(handle, testState) {
  const current = handle.getSnapshot();
  if (testState(current)) return Promise.resolve(current);
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => { unsubscribe(); reject(new Error('STFT request did not settle')); }, 3000);
    const unsubscribe = handle.subscribe(() => {
      const state = handle.getSnapshot();
      if (testState(state)) { clearTimeout(timeout); unsubscribe(); resolve(state); }
    });
  });
}
const settled = handle => until(handle, state => state.status !== 'loading');

test('bounded zlib decoding enforces exact length in both web-stream and Node fallback', async () => {
  assert.equal(typeof analysisData.decodeZlibBase64Bounded, 'function');
  const ds = globalThis.DecompressionStream;
  try {
    for (const stream of [ds, undefined]) {
      globalThis.DecompressionStream = stream;
      const decode = analysisData.decodeZlibBase64Bounded;
      assert.deepEqual(await decode(compress([0, 1, 255]), 3), Uint8Array.of(0, 1, 255));
      await assert.rejects(decode('@@@@', 3));
      await assert.rejects(decode(compress([1, 2]), 3));
      await assert.rejects(decode(compress(new Uint8Array(65536)), 3));
      const zlib = deflateSync(Buffer.from([0, 1, 255]));
      await assert.rejects(decode(zlib.subarray(0, -1).toString('base64'), 3));
      await assert.rejects(decode(Buffer.concat([zlib, Buffer.from([0])]).toString('base64'), 3));
    }
  } finally { globalThis.DecompressionStream = ds; }
});

test('web inflation stops feeding compressed input at the first oversized output chunk', { timeout: 3000 }, async () => {
  const expected = 256;
  const zeros = 4 * 1024 * 1024;
  // Keep a compressible prefix, but make the full wire payload larger than Node's native write buffer.
  const payload = Buffer.alloc(zeros + 256 * 1024);
  randomFillSync(payload.subarray(zeros));
  const compressed = deflateSync(payload);
  const NativeDecompressionStream = globalThis.DecompressionStream;
  const inputChunks = [], outputChunks = [];
  let inputAtOverflow, cancelled = false;
  globalThis.DecompressionStream = class extends NativeDecompressionStream {
    constructor(format) {
      super(format);
      const writer = super.writable.getWriter();
      Object.defineProperty(this, 'writable', { value: new WritableStream({
        write(chunk) { inputChunks.push(chunk.byteLength); return writer.write(chunk); },
        close() { return writer.close(); },
        abort(reason) { return writer.abort(reason); },
      }) });
      const output = super.readable;
      const nativeGetReader = output.getReader.bind(output);
      output.getReader = () => {
        const reader = nativeGetReader();
        const read = reader.read.bind(reader);
        const cancel = reader.cancel.bind(reader);
        reader.read = async () => {
          const result = await read();
          if (!result.done) {
            outputChunks.push(result.value.byteLength);
            if (inputAtOverflow === undefined && outputChunks.reduce((sum, size) => sum + size, 0) > expected) {
              inputAtOverflow = inputChunks.reduce((sum, size) => sum + size, 0);
            }
          }
          return result;
        };
        reader.cancel = reason => { cancelled = true; return cancel(reason); };
        return reader;
      };
    }
  };
  try {
    await assert.rejects(analysisData.decodeZlibBase64Bounded(compressed.toString('base64'), expected), /超过预期长度/);
    assert.ok(cancelled, 'the decoder cancels before rejecting');
    await tick();
    const fed = inputChunks.reduce((sum, size) => sum + size, 0);
    const largestWrite = Math.max(...inputChunks);
    assert.ok(inputChunks.length > 0 && largestWrite <= 4096, `oversized input write: ${largestWrite} bytes`);
    assert.ok(inputChunks[0] < deflateSync(payload.subarray(0, zeros)).length, 'a tiny output budget must split even the highly compressed prefix');
    assert.ok(fed < compressed.byteLength, `fed all ${fed} compressed bytes`);
    assert.ok(fed - inputAtOverflow <= largestWrite, `fed another ${fed - inputAtOverflow} bytes after detecting overflow`);
    assert.ok(outputChunks.reduce((sum, size) => sum + size, 0) > expected);
    assert.ok(outputChunks.slice(0, -1).reduce((sum, size) => sum + size, 0) <= expected, 'no reads after the first overflow');
  } finally {
    globalThis.DecompressionStream = NativeDecompressionStream;
  }
});

test('historical and legacy decoders enforce the exact envelopes, dimensions, and offsets', async () => {
  const { parseQuantizedStftTile: parse, assembleQuantizedStftTiles: assemble, decodeLegacyAnalysisStft: legacy } = analysisData;
  assert.equal(typeof parse, 'function');
  const full = ready(paramsFor());
  for (const patch of [{ run_id: 'wrong' }, { attempt_id: 'wrong' }, { source_channel: 1 }, { status: 'valid' }]) {
    assert.throws(() => parse({ ...full, ...patch }, identity, 0));
  }
  for (const patch of [{ encoding: 'unknown' }, { rows: 0 }, { rows: 2050 }, { total_cols: 8193 }, { rows: 2049, total_cols: 8192 },
    { col_offset: 1 }, { cols: 0 }, { cols: 3 }, { next_col_offset: undefined }, { cols: 1, next_col_offset: 0 },
    { time_step_sec: 0 }, { freq_step_hz: Infinity }, { freq_start_hz: -1 }, { data_min_db: 11 }, { color_scale_db: [1, 0] },
    { win_length: 600 }, { hop: 32 }]) {
    assert.throws(() => parse({ ...full, stft: { ...full.stft, ...patch } }, identity, 0), JSON.stringify(patch));
  }
  const { unit, color_scale_db, encoding, ...tile } = wireTile([0, 255, 1, 64]);
  const status = { stft_state: 'ready', stft: { 4: { unit, color_scale_db, tile } } };
  const grid = await legacy(status, 4);
  assert.deepEqual(grid.times, [1.5, 2]);
  assert.deepEqual(grid.frequencies, [0, 20]);
  assert.deepEqual(grid.quantized.data, Uint8Array.of(0, 255, 1, 64));
  assert.equal(await legacy({ stft_state: 'loading' }, 4), null);
  assert.equal(await legacy(status, 5), null);
  await assert.rejects(legacy({ ...status, stft: { 4: { unit, color_scale_db, tile: { ...tile, cols: 1, next_col_offset: 1 } } } }, 4));
  const piece = parse(ready(paramsFor(), [1, 2], { cols: 1, next_col_offset: 1 }), identity, 0);
  await assert.rejects(assemble([piece]), /STFT/);
  await assert.rejects(assemble([piece, piece]), /STFT/);
});

test('two STFT lanes share one sequential queue, deduplicate, and assemble row-major columns', async () => {
  const gate = deferred();
  const calls = [];
  const cache = new HistoricalStftCache(async (method, params) => {
    assert.equal(method, 'runs.historical_stft');
    calls.push(params);
    if (params.source_channel === 1) return ready(params, [7, 8, 9, 0]);
    if (params.col_offset === 0) {
      await gate.promise;
      return ready(params, [1, 11], { cols: 1, total_cols: 3, next_col_offset: 1 });
    }
    return ready(params, [2, 3, 12, 13], { col_offset: 1, total_cols: 3 });
  });
  const first = cache.read(selection, 4);
  assert.equal(first.getSnapshot().status, 'loading');
  assert.equal(cache.read({ ...selection }, 4), first);
  const sibling = cache.read(selection, 1);
  await tick();
  assert.deepEqual(calls, [{ ...paramsFor(), col_offset: 0 }]);
  gate.resolve();
  const a = await settled(first), b = await settled(sibling);
  assert.equal(a.status, 'ready');
  assert.deepEqual(a.data.quantized, { cols: 3, rows: 2, minDb: -40, maxDb: 10, data: Uint8Array.of(1, 2, 3, 11, 12, 13) });
  assert.deepEqual(a.data.times, [1.5, 2, 2.5]);
  assert.equal(b.status, 'ready');
  assert.deepEqual(b.data.quantized.data, Uint8Array.of(7, 8, 9, 0));
  assert.deepEqual(calls.map(p => [p.source_channel, p.col_offset]), [[4, 0], [4, 1], [1, 0]]);
});

test('corrupt or inconsistent tiles fail without caching partial data and retry starts at column zero', async () => {
  for (const patch of [{ levels_u8_zlib_b64: '***=' }, { levels_u8_zlib_b64: compress([1, 2, 3]) }, { next_col_offset: 1 },
    { time_start_sec: 2 }, { hop: 128 }, { color_scale_db: [-30, 0] }]) {
    const calls = [];
    let repaired = false;
    const cache = new HistoricalStftCache(async (_, p) => {
      calls.push(p);
      if (repaired) return ready(p);
      return p.col_offset === 0 ? ready(p, [1, 2], { cols: 1, next_col_offset: 1 })
        : ready(p, [3, 4], { col_offset: 1, cols: 1, ...patch });
    });
    const handle = cache.read(selection, 4);
    const error = await settled(handle);
    assert.equal(error.status, 'error', JSON.stringify(patch));
    assert.ok(error.message);
    repaired = true;
    handle.retry();
    assert.equal((await settled(handle)).status, 'ready');
    assert.deepEqual(calls.map(p => p.col_offset), [0, 1, 0]);
    assert.ok(calls.every(p => !p.check_only));
  }
});

test('warm cache returns immediately and revalidates valid, deleted, replaced and unreadable audio', async () => {
  for (const outcome of ['valid', 'audio_missing', 'stale', 'permission denied']) {
    const gate = deferred(), calls = [];
    const cache = new HistoricalStftCache(async (_, p) => {
      calls.push(p);
      if (p.check_only) {
        await gate.promise;
        if (outcome === 'permission denied') throw new Error(outcome);
        return response(p, outcome);
      }
      return ready(p, [calls.length, 2, 3, 4]);
    });
    const first = await settled(cache.read(selection, 4));
    const warm = cache.read(selection, 4);
    const seen = [];
    warm.subscribe(() => seen.push(warm.getSnapshot().status));
    assert.equal(warm.getSnapshot().status, 'ready');
    assert.equal(warm.getSnapshot().data, first.data);
    await tick();
    assert.deepEqual(calls[1], { ...paramsFor(), check_only: true });
    gate.resolve();
    if (outcome === 'valid') {
      await tick();
      assert.deepEqual(seen, []);
      assert.equal(warm.getSnapshot().data, first.data);
    } else if (outcome === 'audio_missing') {
      await until(warm, state => state.status === 'fallback');
      assert.equal(cache.read(selection, 4).getSnapshot().status, 'loading', 'deleted data was evicted');
    } else {
      const next = await until(warm, state => state !== first && state.data !== first.data && state.status !== 'loading');
      if (outcome === 'permission denied') {
        assert.deepEqual(next, { status: 'error', message: outcome });
        warm.retry();
      } else {
        assert.equal(next.status, 'ready');
        assert.deepEqual(seen, ['loading', 'ready']);
      }
      assert.equal((await settled(warm)).data.quantized.data[0], 3);
      assert.deepEqual(calls[2], { ...paramsFor(), col_offset: 0 });
    }
  }
});

test('LRU keeps twelve complete grids and promotes recently revalidated channels', async () => {
  const calls = [];
  const cache = new HistoricalStftCache(async (_, p) => {
    calls.push(p);
    return p.check_only ? response(p, 'valid') : ready(p);
  });
  for (let i = 0; i < 12; i++) await settled(cache.read(selection, i));
  assert.equal(cache.read(selection, 0).getSnapshot().status, 'ready');
  await settled(cache.read(selection, 12));
  assert.equal(cache.read(selection, 0).getSnapshot().status, 'ready');
  assert.equal(cache.read(selection, 1).getSnapshot().status, 'loading');
  await tick();
  assert.deepEqual(calls.slice(-4).map(p => [p.source_channel, p.check_only ?? false]), [[0, true], [12, false], [0, true], [1, false]]);
});

test('BACKEND_BUSY backs off for both coded and bridged errors before surfacing a retryable error', async () => {
  const times = [];
  let fixed = false;
  const cache = new HistoricalStftCache(async (_, p) => {
    times.push(performance.now());
    if (fixed) return ready(p);
    if (times.length === 1) throw Object.assign(new Error('busy'), { code: 'BACKEND_BUSY' });
    throw new Error('录音正在使用音频资源，请稍后重试');
  });
  const handle = cache.read(selection, 4);
  assert.equal((await settled(handle)).status, 'error');
  assert.ok(times.length >= 3 && times.length <= 5);
  assert.ok(times[1] > times[0] && times.at(-1) - times.at(-2) >= 25, 'retries are delayed');
  fixed = true;
  handle.retry();
  assert.equal((await settled(handle)).status, 'ready');
});

test('switch and explicit exit do not publish obsolete tiles or start abandoned siblings', async () => {
  const old = deferred(), newer = deferred(), calls = [];
  const replacement = { ...selection, runId: 'another-run' };
  const cache = new HistoricalStftCache(async (method, p) => {
    calls.push([method, p]);
    if (p.cancel) return { status: 'cancelled' };
    await (p.run_id === selection.runId ? old : newer).promise;
    return ready(p);
  });
  const abandoned = cache.read(selection, 4);
  cache.read(selection, 1);
  await tick();
  const fresh = cache.read(replacement, 4);
  await tick();
  await cache.cancelSelection();
  old.resolve(); newer.resolve();
  await tick();
  assert.equal(abandoned.getSnapshot().status, 'loading');
  assert.equal(fresh.getSnapshot().status, 'loading');
  abandoned.retry(); fresh.retry();
  assert.deepEqual(calls, [['runs.historical_stft', { ...paramsFor(), col_offset: 0 }],
    ['runs.historical_stft', { ...paramsFor(replacement), col_offset: 0 }], ['runs.historical_stft', { cancel: true }]]);
});

function drawRecorder() {
  const commands = [];
  let path = [];
  const context = { commands, image: null, measureText: value => ({ width: value.length * 6 }),
    createImageData: (cols, rows) => ({ data: new Uint8ClampedArray(cols * rows * 4) }),
    createLinearGradient: () => ({ addColorStop() {} }), putImageData(image) { this.image = image; },
    beginPath() { path = []; }, moveTo(...point) { path.push(point); }, lineTo(...point) { path.push(point); },
    clearRect() { commands.length = 0; },
    stroke() { commands.push([this.strokeStyle, this.lineWidth, path]); },
    fillRect(...rect) { commands.push([this.fillStyle, ...rect]); },
    drawImage(...args) { commands.push(['raster', ...args]); },
  };
  return new Proxy(context, { get: (target, key) => key in target ? target[key] : () => {} });
}

test('quantized heatmap rasterizes bytes, remaps colors, hovers and exports while preserving run-time current alignment', async () => mount(async ({ window, document, render }) => {
  const canvases = new WeakMap(), exports = [];
  Object.defineProperty(window.navigator, 'userAgent', { value: 'Canvas testing' });
  window.HTMLCanvasElement.prototype.getBoundingClientRect = () => ({ left: 0, top: 0, width: 349, height: 240 });
  window.HTMLCanvasElement.prototype.getContext = function () {
    if (!canvases.has(this)) canvases.set(this, drawRecorder());
    return canvases.get(this);
  };
  const png = Uint8Array.of(137, 80, 78, 71);
  window.HTMLCanvasElement.prototype.toBlob = function (callback, type) {
    assert.equal(type, 'image/png');
    assert.equal(canvases.get(this).commands.find(c => c[0] === 'raster')[1], document.querySelector('canvas'));
    callback(new Blob([png], { type }));
  };
  window.backend = { writeChartOutput: async request => { exports.push(request); return { ok: true, value: { status: 'saved' } }; } };
  const props = { times: [1.5, 2, 2.5], frequencies: [0, 20], levelUnit: 'dB',
    quantized: { cols: 3, rows: 2, minDb: -40, maxDb: 10, data: Uint8Array.of(1, 0, 255, 128, 1, 255) },
    current: { unit: 'A', points: [{ time: 1.5, value: 1 }, { time: 2, value: 2 }, { time: 2.25, value: null }, { time: 2.5, value: 1.5 }] } };
  await render(h(AnalysisHeatmap, props));
  const canvas = document.querySelector('canvas');
  const { commands } = canvases.get(canvas);
  const raster = () => commands.find(c => c[0] === 'raster');
  assert.ok(raster(), 'quantized bytes painted through offscreen raster');
  const pixels = () => Array.from(canvases.get(raster()[1]).image.data);
  const before = pixels();
  assert.deepEqual(before.filter((_, i) => i % 4 === 3), [255, 255, 255, 255, 0, 255]);
  assert.deepEqual(before.slice(12, 16), [20, 39, 67, 255]);
  assert.deepEqual(before.slice(-4), [244, 220, 100, 255]);
  assert.deepEqual(commands.filter(c => ['#263143', '#ffaf45'].includes(c[0]) && c.length === 3).map(c => c.slice(0, 2)),
    [['#263143', 1.9], ['#ffaf45', 0.9]]);
  const halo = commands.find(c => c[0] === '#263143' && c.length === 5);
  const dot = commands.find(c => c[0] === '#ffaf45' && c.length === 5);
  assert.deepEqual(halo.slice(3), [3, 3]);
  assert.deepEqual(dot.slice(3), [2, 2]);
  const binWidth = raster()[4] / props.quantized.cols;
  assert.equal(halo[1] + 1.5, raster()[2] + 2.5 * binWidth);
  assert.equal(dot[1] + 1, halo[1] + 1.5);
  assert.equal(commands.find(c => c[0] === '#263143' && c.length === 3)[2][0][0], raster()[2] + 0.5 * binWidth);
  await render(h(AnalysisHeatmap, { ...props, colorScaleDb: [-65, 35] }));
  assert.notDeepEqual(pixels().slice(12, 16), before.slice(12, 16));
  assert.equal(pixels()[19], 0);
  const pointer = (type, x, y, button = 0) => act(async () => canvas.dispatchEvent(new window.PointerEvent(type,
    { bubbles: true, clientX: x, clientY: y, pointerId: 1, button })));
  await pointer('pointermove', 55, 190);
  assert.match(document.querySelector('[role="tooltip"]').textContent, /1\.5 s.*0 Hz.*-40 dB/);
  await pointer('pointermove', 145, 190);
  assert.equal(document.querySelector('[role="tooltip"]'), null, 'transparent cell has no readout');
  await act(async () => canvas.dispatchEvent(new window.WheelEvent('wheel', { clientX: 145, clientY: 100, deltaY: -120, cancelable: true })));
  assert.ok(raster()[4] > 300);
  const zoomedX = raster()[2];
  await pointer('pointerdown', 145, 100, 1);
  await pointer('pointermove', 170, 100, 1);
  await pointer('pointerup', 170, 100, 1);
  assert.notEqual(raster()[2], zoomedX);
  await act(async () => canvas.dispatchEvent(new window.MouseEvent('contextmenu', { clientX: 145, clientY: 100, bubbles: true })));
  await act(async () => button(document, '保存图片为 PNG').click());
  assert.equal(exports[0].action, 'save_png');
  assert.deepEqual(exports[0].content, png);
}));

const panels = ['spl', 'loudness', 'stft'].flatMap((type, row) => ['selected_1', 'selected_2'].map((channel, column) =>
  ({ id: `${type}-${column}`, type, channel, row, column, row_span: 1, column_span: 1 })));
const dashboard = (chart_payload, summary_payload = {}) => ({ ...savedFixture,
  frozen_config: { ...savedFixture.frozen_config, selected_channels: [4, 1], vibration_view_channel_index: null,
    result_dashboard_layout: { version: 2, rows: 3, columns: 2, panels } },
  review: { ...savedFixture.review, chart_payload, summary_payload },
});
const pillMap = (charts, summary) => Object.fromEntries(parseDashboard(dashboard(charts, summary), selection)
  .panels.map(panel => [panel.panel.id, panel.metricPills ?? []]));
const scalar = text => ({ text });
const ok = text => ({ text, tone: 'ok' });
const failure = reason => ({ text: '4段分段失败 · NG', tone: 'ng', title: reason });

test('authoritative SPL and loudness fields produce their own primary and secondary scope and value pills', () => {
  const secondary = { steady_status: 'ok', aggregation_mode: 'separate_segments' };
  const charts = { 4: { spl: { steady_status: 'ok', aggregation_mode: 'max_of_segments', leq_db: 61, peak_db: 67.3 },
    loudness: { steady_status: 'ok', aggregation_mode: 'combined_average', average: 1.2, peak: 3.3, unit: 'sone' } },
  1: { spl: { ...secondary, segment3_leq_db: 43.1, segment4_leq_db: 51.5, leq_db: 99, peak_db: 99 },
    loudness: { ...secondary, segment3_average: 27, segment4_average: 35.2, unit: 'phon' } } };
  const summary = { steady_segment_failures: [{ channel_label: 'CH2', reason: 'outdated' }], rows: [] };
  let pills = pillMap(charts, summary);
  assert.deepEqual(pills['spl-0'], [ok('第3/4段平稳'), scalar('平均 61.0 dB')]);
  assert.deepEqual(pills['loudness-0'], [ok('第3/4段合并'), scalar('平均 1.20 sone')]);
  assert.deepEqual(pills['spl-1'], [ok('第3/4段分判'), scalar('3段 43.1 / 4段 51.5 dB')]);
  assert.deepEqual(pills['loudness-1'], [ok('第3/4段分判'), scalar('3段 27.00 / 4段 35.20 phon')]);
  Object.assign(charts[4].spl, { steady_status: 'disabled' });
  Object.assign(charts[4].loudness, { steady_status: 'disabled' });
  for (const chart of Object.values(charts[1])) Object.assign(chart, { steady_status: 'failed', failure_reason: '仅检测到两段' });
  pills = pillMap(charts, summary);
  assert.deepEqual(pills['spl-0'], [scalar('全窗口'), scalar('平均 61.0 dB')]);
  assert.deepEqual(pills['loudness-0'], [scalar('全窗口'), scalar('平均 1.20 sone')]);
  assert.deepEqual(pills['spl-1'], [failure('仅检测到两段')]);
  assert.deepEqual(pills['loudness-1'], [failure('仅检测到两段')]);
});

test('archived CH2 nested steady scope takes precedence and uses only CH2 segment readings', () => {
  const scope = { status: 'ok', aggregation_mode: 'separate_segments', failure_reason: null, segments: [
    { segment_index: 3, start_sec: 1.5, end_sec: 2.7, status: 'ok' },
    { segment_index: 4, start_sec: 3, end_sec: 4.2, status: 'ng' },
  ] };
  const spl = { times_sec: [1.5, 3], values_db: [48, 51], steady_segment: scope };
  const loudness = { times_sec: [1.5, 3], values: [3.7, 6.2], unit: 'sone', steady_segment: scope };
  const rows = [['spl_average_segment3', 48], ['spl_average_segment4', 51],
    ['loudness_average_segment3', 3.7], ['loudness_average_segment4', 6.2]].flatMap(([item_key, actual_value]) => [
    { item_key, channel_label: 'CH1', actual_value: 99 }, { item_key, channel_label: 'CH2', actual_value },
  ]);
  const summary = { rows, steady_segment_channel_label: 'CH1', steady_segment: {
    enabled: false, status: 'disabled', aggregation_mode: 'max_of_segments', duration_sec: 1.2,
    start_offset_min_sec: 0.4, start_offset_max_sec: 0.6, failure_reason: null, detected_segment_count: null,
    segment3: null, segment4: null,
  } };
  const archived = dashboard({ 1: { spl, loudness } }, summary);
  archived.frozen_config.selected_channels = [0, 1];
  const lane = type => parseDashboard(archived, selection).panels.find(p => p.channel === 1 && p.panel.type === type);
  assert.deepEqual(lane('spl').metricPills, [ok('第3/4段分判'), scalar('3段 48.0 / 4段 51.0 dB')]);
  assert.deepEqual(lane('loudness').metricPills, [ok('第3/4段分判'), scalar('3段 3.70 / 4段 6.20 sone')]);

  summary.steady_segment_failures = [{ channel_label: 'CH2', reason: '旧摘要原因' }];
  spl.steady_segment = { ...scope, status: 'failed', failure_reason: 'CH2 仅检测到两段', segments: [] };
  assert.deepEqual(lane('spl').metricPills, [failure('CH2 仅检测到两段')]);
  spl.steady_status = 'disabled';
  assert.deepEqual(lane('spl').metricPills, [scalar('全窗口')]);
  loudness.steady_segment = { ...scope, aggregation_mode: 'unknown' };
  assert.deepEqual(lane('loudness').metricPills, [failure('旧摘要原因')]);
});

test('archived summaries are used only for the matching CH label; current survives a missing STFT', () => {
  const current = { unit: 'A', times_sec: [1.5, 2], values_a: [1, 2] };
  const charts = { 4: { spl: {}, loudness: { unit: 'sone' }, current_trace: current, stft_score: { summary_score: 0.7 } },
    1: { spl: {}, loudness: { unit: 'phon' } } };
  const row = (item_key, channel_label, actual_value, actual_display) => ({ item_key, channel_label, actual_value, actual_display });
  const rows = [row('spl_average', 'CH5', 60), row('spl', 'CH5', 66), row('loudness_average', 'CH2', 18), row('loudness', 'CH2', 30)];
  const steady = { enabled: false, status: 'disabled', aggregation_mode: 'max_of_segments', duration_sec: 1.2,
    start_offset_min_sec: 0.4, start_offset_max_sec: 0.6, failure_reason: null, detected_segment_count: null,
    segment3: null, segment4: null };
  const summary = { rows, steady_segment_channel_label: 'CH5', steady_segment: steady };
  let pills = pillMap(charts, summary);
  assert.deepEqual(pills['spl-0'], [scalar('全窗口'), scalar('平均 60.0 dB')]);
  assert.deepEqual(pills['loudness-0'], [scalar('全窗口')]);
  assert.deepEqual(pills['spl-1'], []);
  assert.deepEqual(pills['loudness-1'], [scalar('平均 18.00 phon')]);
  const unitlessChart = { ...charts, 1: { ...charts[1], loudness: {} } };
  assert.deepEqual(pillMap(unitlessChart, { rows: [row('loudness_average', 'CH2', null, '27.5 dB')] })['loudness-1'], []);
  assert.deepEqual(pillMap(unitlessChart, { rows: [row('loudness', 'CH2', null, '27.5 phon')] })['loudness-1'], []);
  assert.deepEqual(pillMap(unitlessChart, { rows: [row('loudness_average', 'CH2', null, '27.5 phon')] })['loudness-1'],
    [scalar('平均 27.50 phon')]);
  const segment = { start_sec: 1.5, end_sec: 2.7, offset_from_onset_sec: 0.5, spl_min_db: 40, spl_max_db: 54, spl_leq_db: 49.5,
    loudness_min: 0, loudness_max: 4, loudness_average: 1.3, loudness_min_sone: 0, loudness_max_sone: 4, loudness_average_sone: 1.3,
    loudness_unit: 'sone', spl_pass: null, spl_average_pass: null, loudness_pass: null, loudness_average_pass: null };
  const success = { ...steady, enabled: true, status: 'ok', detected_segment_count: 4, aggregation_mode: 'separate_segments',
    segment3: segment, segment4: { ...segment, start_sec: 3, end_sec: 4.2, spl_leq_db: 50.2, loudness_average: 2.4 } };
  const archived = { ...summary, steady_segment: success, steady_segment_failures: [{ channel_label: 'CH2', reason: '缺少平稳段' }] };
  pills = pillMap(charts, archived);
  assert.deepEqual(pills['spl-0'], [ok('第3/4段分判'), scalar('3段 49.5 / 4段 50.2 dB')]);
  assert.deepEqual(pills['loudness-0'], [ok('第3/4段分判'), scalar('3段 1.30 / 4段 2.40 sone')]);
  assert.deepEqual(pills['spl-1'], [failure('缺少平稳段')]);
  assert.deepEqual(pills['loudness-1'], [failure('缺少平稳段')]);
  const panel = parseDashboard(dashboard(charts, summary), selection).panels.find(p => p.panel.id === 'stft-0');
  assert.deepEqual(panel.current, { unit: 'A', points: [{ time: 1.5, value: 1 }, { time: 2, value: 2 }] });
  assert.equal(panel.metricPills, undefined);
});
