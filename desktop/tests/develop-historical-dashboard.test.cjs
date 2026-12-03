const { before, after, test } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs');
const os = require('node:os');
const fixture = require('./fixtures/develop-historical-dashboard.json');

let server;
let parse;
let HistoricalAnalysisCache;
before(async () => {
  const { createServer } = await import('vite');
  const cacheDir = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-historical-dashboard-'));
  server = await createServer({ root: path.resolve(__dirname, '..'), cacheDir, server: { middlewareMode: true },
    appType: 'custom', logLevel: 'silent' });
  ({ parseDevelopHistoricalDashboard: parse } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts'));
  ({ HistoricalAnalysisCache } = await server.ssrLoadModule('/src/historicalAnalysisCache.ts'));
});
after(async () => server?.close());

const selection = {
  runId: fixture.run_id, configId: fixture.config_id, causalRevision: fixture.causal_revision,
  manualRevision: fixture.manual_judgment_revision, successfulAttemptId: fixture.latest_successful_attempt_id,
};

function panel(view, type) {
  return view.panels.find(entry => entry.panel.type === type);
}

test('projects exact old Python figures, time axes, workorder and frozen layout', () => {
  // This fixture uses excerpts emitted by the Python build_chart_payload,
  // _attach_stft_payload and _compact_chart_numeric_arrays functions.
  const view = parse(fixture, selection);
  assert.equal(view.configName, '冻结的原版配置');
  assert.deepEqual(view.workorder, { sn: 'HIST-01', model: '定子' });
  assert.deepEqual(view.layout, fixture.frozen_config.result_dashboard_layout);
  assert.deepEqual(view.analysisWindow, fixture.review.analysis_window);
  assert.equal(view.currentJudgment, 'FAIL');
  assert.equal(view.originalJudgment, 'PASS');
  assert.deepEqual(view.summary, fixture.review.summary_payload);

  const sound = fixture.review.chart_payload['4'];
  const vibration = fixture.review.chart_payload['7'].vibration;
  const stft = panel(view, 'stft');
  assert.equal(stft.channel, 4);
  assert.equal(stft.plot.kind, 'heatmap');
  assert.deepEqual(stft.plot.props.levels, sound.stft.magnitude_db);
  assert.deepEqual(stft.plot.props.times, sound.stft.times_sec);
  assert.deepEqual(stft.plot.props.frequencies, sound.stft.frequencies_hz);
  assert.deepEqual(stft.plot.props.colorScaleDb, [-100, 0]);
  assert.deepEqual(stft.plot.props.current.points.map(point => point.value), sound.current_trace.values_a);

  const fft = panel(view, 'spectrum').plot.props;
  assert.equal(fft.logFrequency, true);
  const nonzero = sound.fft.frequencies_hz.map((value, index) => [value, index]).filter(([value]) => value > 0);
  assert.deepEqual(fft.x, nonzero.map(([value]) => value));
  assert.deepEqual(fft.series[0].values, nonzero.map(([, index]) => sound.fft.levels_db[index]));
  assert.equal(panel(view, 'octave').plot.kind, 'bars');
  assert.deepEqual(panel(view, 'octave').plot.props.x, sound.octave.center_freqs_hz);
  assert.deepEqual(panel(view, 'spl').plot.props.x, sound.spl.times_sec);
  assert.deepEqual(panel(view, 'spl').plot.props.series[0].values, sound.spl.values_db);
  assert.deepEqual(panel(view, 'loudness').plot.props.series[0].values, sound.loudness.values);
  const frequency = panel(view, 'vibration_frequency_stability');
  assert.equal(frequency.channel, 7);
  assert.deepEqual(frequency.plot.props.x, vibration.frequency_times_sec);
  assert.deepEqual(frequency.plot.props.series[0].values, vibration.fundamental_frequency_values_hz);
  assert.deepEqual(frequency.plot.props.series[1].values, vibration.spectral_centroid_values_hz);
  const pulse = panel(view, 'vibration_pulse').plot.props;
  assert.deepEqual(pulse.x, vibration.times_sec);
  assert.deepEqual(pulse.series.map(trace => trace.values), [vibration.rms_values, vibration.peak_values]);
});

test('rejects stale identity and preserves empty, corrupt, and unmapped plots', () => {
  for (const mismatch of [{ configId: '8' }, { causalRevision: '12' }, { manualRevision: null }, { successfulAttemptId: null }]) {
    assert.equal(parse(fixture, { ...selection, ...mismatch }), null);
  }
  const pending = { ...fixture, charts_state: 'not_saved', review: { ...fixture.review, chart_payload: {} } };
  assert.equal(parse(pending, selection).panels.every(entry => entry.plot === null), true);
  assert.deepEqual(parse(pending, selection).summary, fixture.review.summary_payload);

  const invalid = structuredClone(fixture);
  delete invalid.review.chart_payload['4'].current_trace;
  invalid.review.chart_payload['4'].stft.magnitude_db.pop();
  invalid.review.chart_payload['7'].vibration.frequency_times_sec = [];
  const view = parse(invalid, selection);
  assert.equal(panel(view, 'stft').plot, null);
  assert.equal(panel(view, 'vibration_frequency_stability').plot, null);
  assert.notEqual(panel(view, 'vibration_pulse').plot, null);

  const otherChannel = structuredClone(fixture);
  otherChannel.frozen_config.selected_channels = [5, 7];
  assert.equal(panel(parse(otherChannel, selection), 'spectrum').plot, null);
});

test('reads imported chart configuration, mapped order and original labels', () => {
  const imported = structuredClone(fixture);
  imported.ingress_kind = 'IMPORTED';
  imported.review.config_payload = { ...imported.frozen_config, selected_channels: [12, 7, 4] };
  imported.review.review = { import: { display_channel_labels: { '4': '映射至 In5 / WAV 2' } } };
  const view = parse(imported, selection);
  assert.equal(panel(view, 'stft').channel, 4);
  assert.equal(panel(view, 'stft').channelLabel, '映射至 In5 / WAV 2');
  assert.equal(panel(view, 'vibration_pulse').channel, 7);
});

function replyFor(expected) {
  return { ...fixture, run_id: expected.runId, config_id: expected.configId,
    causal_revision: expected.causalRevision, manual_judgment_revision: expected.manualRevision,
    latest_successful_attempt_id: expected.successfulAttemptId };
}

test('keeps the ten most recently used saved dashboards and switches warm results without a second read', async () => {
  const reads = [];
  const cache = new HistoricalAnalysisCache(async expected => { reads.push(expected.runId); return replyFor(expected); });
  const selections = Array.from({ length: 11 }, (_, index) => ({ ...selection, runId: `history-${index + 1}` }));
  for (const entry of selections.slice(0, 10)) await cache.read(entry);
  const first = cache.peek(selections[0]);
  assert.equal((await cache.read(selections[0])), first);
  assert.equal(reads.length, 10);
  await cache.read(selections[10]);
  assert.equal(cache.peek(selections[0]), first);
  assert.equal(cache.peek(selections[1]), null);
  assert.equal(selections.filter(entry => cache.peek(entry)).length, 10);

  const otherLogin = new HistoricalAnalysisCache(async expected => replyFor(expected));
  assert.equal(otherLogin.peek(selections[0]), null);
  assert.equal(cache.peek({ ...selections[0], manualRevision: '112' }), null);
});

test('shares an in-flight dashboard and discards exact replies invalidated by revision changes or scope revocation', async () => {
  const pending = [];
  const cache = new HistoricalAnalysisCache(expected => new Promise(resolve => pending.push({ expected, resolve })));
  const first = cache.read(selection);
  assert.strictEqual(cache.read(selection), first);
  await Promise.resolve();
  assert.equal(pending.length, 1);

  cache.invalidate(selection.runId);
  const revised = { ...selection, manualRevision: '19' };
  const second = cache.read(revised);
  await Promise.resolve();
  pending[0].resolve(replyFor(pending[0].expected));
  assert.equal(await first, null);
  assert.equal(cache.peek(selection), null);
  pending[1].resolve(replyFor(pending[1].expected));
  const saved = await second;
  assert.equal(cache.peek(revised), saved);

  const olderRevision = cache.read(selection);
  await Promise.resolve();
  const newerRevision = cache.read(revised);
  await Promise.resolve();
  pending[2].resolve(replyFor(pending[2].expected));
  assert.equal(await olderRevision, null);
  cache.clear();
  pending[3].resolve(replyFor(pending[3].expected));
  assert.equal(await newerRevision, null);
  assert.equal(cache.peek(revised), null);
});

test('leaves unavailable and mismatched results uncached and does not retry abandoned requests', async () => {
  let attempt = 0;
  let active = true;
  const cache = new HistoricalAnalysisCache(async expected => {
    attempt++;
    if (attempt === 1) return { ...replyFor(expected), charts_state: 'not_saved' };
    if (attempt === 2) return replyFor({ ...expected, causalRevision: '13' });
    active = false;
    throw new Error('已有后台查询或判定正在执行');
  });
  assert.equal((await cache.read(selection)).chartsState, 'not_saved');
  assert.equal(cache.peek(selection), null);
  await assert.rejects(cache.read(selection), /历史结果与所选运行不一致/);
  assert.equal(cache.peek(selection), null);
  assert.equal(await cache.read(selection, () => active), null);
  assert.equal(attempt, 3);
});

test('supports capacity 24, promotes manual judgment in place, and prefetches quietly yielding to foreground', async () => {
  let calls = 0;
  const reads = [];
  const cache24 = new HistoricalAnalysisCache(async expected => {
    calls += 1;
    reads.push(expected.runId);
    return replyFor(expected);
  }, 24);
  const batch = Array.from({ length: 25 }, (_, index) => ({ ...selection, runId: `cap-${index + 1}` }));
  for (const item of batch.slice(0, 24)) await cache24.read(item);
  // Touch cap-1 so cap-2 becomes LRU before inserting cap-25.
  await cache24.read(batch[0]);
  await cache24.read(batch[24]);
  assert.ok(cache24.peek(batch[0]));
  assert.equal(cache24.peek(batch[1]), null);
  assert.ok(cache24.peek(batch[24]));
  assert.equal(calls, 25);

  // Promoting manual judgment updates cached dashboard in place without a second read.
  const promotedNext = { ...batch[0], manualRevision: '13' };
  assert.equal(cache24.promoteManualJudgment(promotedNext, 'PASS', null), true);
  assert.equal(cache24.peek(batch[0]), null);
  const warmed = cache24.peek(promotedNext);
  assert.equal(warmed?.manualRevision, promotedNext.manualRevision, 'the snapshot identity must match the promoted cache key');
  assert.equal(warmed?.currentJudgment, 'PASS');
  assert.equal(warmed?.faultType, null);
  assert.equal(await cache24.read(promotedNext), warmed);
  assert.equal(calls, 25);
  assert.equal(cache24.promoteManualJudgment({ ...batch[0], causalRevision: '999', manualRevision: '14' }, 'FAIL', '异响'), false);

  // Prefetch warms uncached entries quietly and yields while foreground read is in flight.
  const pending = [];
  let failPrefetch = false;
  const fgReads = [];
  const bgCache = new HistoricalAnalysisCache(expected => {
    if (expected.runId === 'fg-run') {
      fgReads.push(expected.runId);
      return new Promise(resolve => pending.push(() => resolve(replyFor(expected))));
    }
    if (failPrefetch && expected.runId === 'bg-2') return Promise.reject(new Error('transient'));
    return Promise.resolve(replyFor(expected));
  }, 24);
  const fgPromise = bgCache.read({ ...selection, runId: 'fg-run' });
  await Promise.resolve();
  assert.deepEqual(fgReads, ['fg-run']);

  let active = true;
  failPrefetch = true;
  const bgItems = ['bg-1', 'bg-2', 'bg-3'].map(id => ({ ...selection, runId: id }));
  bgCache.prefetch(bgItems, () => active);
  // While fg-run is pending, prefetch must defer instead of launching bg-1.
  await new Promise(resolve => setTimeout(resolve, 140));
  assert.equal(bgCache.peek(bgItems[0]), null);

  await Promise.resolve();
  pending.shift()();
  await fgPromise;
  // After fg settles, prefetch sequentially warms bg-1 and bg-3 while swallowing bg-2 error cleanly.
  await new Promise(resolve => setTimeout(resolve, 420));
  assert.ok(bgCache.peek(bgItems[0]));
  assert.equal(bgCache.peek(bgItems[1]), null);
  assert.ok(bgCache.peek(bgItems[2]));
  active = false;
});

test('octave plot emits bars with precomputed effective limits and safe legacy frozen_config limit fallback', () => {
  // 1) Modern payload with authoritative lower_limits_db / upper_limits_db (even in absolute mode without golden_overlay_levels_db).
  const modern = structuredClone(fixture);
  Object.assign(modern.review.chart_payload['4'].octave, {
    center_freqs_hz: [25, 31.5, 40],
    levels_db: [30, 34, 38],
    golden_mode: 'absolute',
    lower_limits_db: [null, 28, 30],
    upper_limits_db: [null, 40, 44],
  });
  const modernOct = panel(parse(modern, selection), 'octave').plot;
  assert.equal(modernOct.kind, 'bars');
  assert.deepEqual(modernOct.props.series, [
    { label: '测量', values: [30, 34, 38] },
    { label: '下限', values: [null, 28, 30] },
    { label: '上限', values: [null, 40, 44] },
  ]);

  // 2) Legacy payload predating lower_limits_db/upper_limits_db:
  //    - off mode -> derives bounds from frozen_config.channels[].oct_band_limits
  //    - delta mode -> derives bounds from frozen_config.channels[].oct_band_limits
  //    - absolute mode WITH golden_overlay_levels_db -> adds golden_overlay + relative offset
  //    - absolute mode WITHOUT golden_overlay_levels_db -> omits limit lines cleanly!
  const legacyBase = () => {
    const data = structuredClone(fixture);
    data.frozen_config.channels[0].oct_band_limits = [
      { kind: 'lower', points: [{ freq: 25, limit: -4 }, { freq: 40, limit: -4 }] },
      { kind: 'upper', points: [{ freq: 25, limit: 6 }, { freq: 40, limit: 6 }] },
    ];
    data.review.chart_payload['4'].octave = {
      center_freqs_hz: [25, 31.5, 40],
      levels_db: [30, 34, 38],
      golden_mode: 'off',
    };
    return data;
  };

  const legacyOff = legacyBase();
  legacyOff.frozen_config.channels[0].oct_band_limits = [
    { kind: 'upper', points: [{ freq: 25, limit: 50 }, { freq: 40, limit: 65 }] },
  ];
  assert.deepEqual(panel(parse(legacyOff, selection), 'octave').plot.props.series, [
    { label: '测量', values: [30, 34, 38] },
    { label: '上限', values: [50, 56.5, 65] },
  ]);

  const legacyDelta = legacyBase();
  legacyDelta.frozen_config.channels[0].oct_golden_mode = 'delta';
  legacyDelta.review.chart_payload['4'].octave.golden_mode = 'delta';
  legacyDelta.review.chart_payload['4'].octave.levels_db = [1, 2, 3];
  assert.deepEqual(panel(parse(legacyDelta, selection), 'octave').plot.props.series, [
    { label: '与黄金样本的差值', values: [1, 2, 3] },
    { label: '下限', values: [-4, -4, -4] },
    { label: '上限', values: [6, 6, 6] },
  ]);

  const legacyAbsWithOverlay = legacyBase();
  legacyAbsWithOverlay.frozen_config.channels[0].oct_golden_mode = 'absolute';
  legacyAbsWithOverlay.review.chart_payload['4'].octave.golden_mode = 'absolute';
  legacyAbsWithOverlay.review.chart_payload['4'].octave.golden_overlay_levels_db = [29, 32, 35];
  assert.deepEqual(panel(parse(legacyAbsWithOverlay, selection), 'octave').plot.props.series, [
    { label: '测量', values: [30, 34, 38] },
    { label: '黄金样本', values: [29, 32, 35] },
    { label: '下限', values: [25, 28, 31] },
    { label: '上限', values: [35, 38, 41] },
  ]);

  const legacyAbsWithoutOverlay = legacyBase();
  legacyAbsWithoutOverlay.frozen_config.channels[0].oct_golden_mode = 'absolute';
  legacyAbsWithoutOverlay.review.chart_payload['4'].octave.golden_mode = 'absolute';
  assert.deepEqual(panel(parse(legacyAbsWithoutOverlay, selection), 'octave').plot.props.series, [
    { label: '测量', values: [30, 34, 38] },
  ]);
});
