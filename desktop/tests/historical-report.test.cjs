const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const React = require('react');
const { JSDOM } = require('jsdom');

let server;
let HistoricalReportDialog;

before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ HistoricalReportDialog } = await server.ssrLoadModule('/src/HistoricalReportDialog.tsx'));
});

after(async () => { await server?.close(); });

async function withDialog(props, run) {
  const dom = new JSDOM('<!doctype html><div id="root"></div>', { url: 'http://localhost/' });
  const globals = { window: dom.window, document: dom.window.document, navigator: dom.window.navigator,
    HTMLElement: dom.window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  const root = require('react-dom/client').createRoot(document.querySelector('#root'));
  try {
    await React.act(async () => root.render(React.createElement(HistoricalReportDialog, props)));
    await run(dom.window);
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
}

function button(text) {
  const found = [...document.querySelectorAll('button')].find(element => element.textContent.trim() === text);
  assert.ok(found, `missing button ${text}`);
  return found;
}

function input(label) {
  const found = [...document.querySelectorAll('label')].find(element => element.textContent.trim() === label)?.querySelector('input');
  assert.ok(found, `missing input ${label}`);
  return found;
}

async function fill(window, label, text) {
  const control = input(label);
  await React.act(async () => {
    Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(control, text);
    control.dispatchEvent(new window.Event('input', { bubbles: true }));
  });
}

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

test('historical report uses exact independent filters, paged details, and only the host save operation', async () => {
  const calls = [];
  const saved = [];
  const row = { audio_data_id: 'exact-audio', record_date: '2026-11-20 10:00:00', product_model: '机种B', barcode: 'SN-001',
    channel_label: '通道 1', metric_label: '声压级峰值', metric_value: 0, metric_unit: 'dB', status: 'failed',
    error_message: '校准参数无效', label: 'NG', label_source: 'manual', analyse_config: '冻结配置' };
  const report = { generated_at: '2026-11-21 08:30:01', total_records: 2, valid_record_count: 1, skipped_record_count: 1,
    failed_record_count: 1, label_counts: { ok: 0, ng: 0, not_labeled: 2 }, failure_count: 21, outlier_count: 1, legacy_calibration_records: 1,
    stats: [{ metric_key: 'spl_peak_db', metric_label: '声压级峰值', metric_unit: 'dB', n: 5, mean: 1,
      std: 0.5, min: 0, max: 2, p5: 0.1, p50: 1, p95: 1.9, histogram_bins: [0, 1, 2], histogram_counts: [2, 3],
      normal_x: [0, 1, 2], normal_y: [0.3, 2, 0.3] }] };
  const request = async (method, params) => {
    calls.push([method, params]);
    if (method === 'records.report_models') return { models: [params.query ? '机种B' : ' 机种A '], total: 1, page: params.page, page_size: params.page_size };
    if (method === 'records.report_start') return { request_id: params.request_id, phase: 'complete', processed: 2, total: 2, report };
    assert.equal(method, 'records.report_rows');
    return { rows: [{ ...row, audio_data_id: params.kind === 'outlier' ? 'outlier-row' : `failure-page-${params.page}`, status: params.kind === 'outlier' ? 'ok' : 'failed' }],
      total: params.kind === 'failure' ? 21 : 1, page: params.page, page_size: params.page_size };
  };
  await withDialog({ request, barcodeRegexAvailable: true, onClose() {}, async save(id) { saved.push(id); return { cancelled: saved.length === 1 }; } }, async window => {
    assert.equal(input('OK').checked, true);
    assert.equal(input('NG').checked, true);
    assert.equal(input('未标注').checked, false);
    await React.act(async () => button('全部型号').click());
    await React.act(async () => sleep(30));
    await React.act(async () => input('机种A').click());
    await fill(window, '搜索型号', 'B');
    await React.act(async () => sleep(205));
    await React.act(async () => input('机种B').click());
    await React.act(async () => { input('按时间筛选').click(); input('OK').click(); input('NG').click(); input('正则').click(); });
    await fill(window, '开始时间', '2026-07-01T08:32');
    await fill(window, '结束时间', '2026-07-02T09:42:03');
    await fill(window, 'SN 码', ' ^SN-00[1-4] ');
    await React.act(async () => button('开始统计').click());
    const [, started] = calls.find(([method]) => method === 'records.report_start');
    assert.match(started.request_id, /^[0-9a-f]{32}$/);
    assert.deepEqual(started.filters, { product_models: [' 机种A ', '机种B'], labels: [], start_time: '2026-07-01 08:32:00',
      end_time: '2026-07-02 09:42:03', barcode: '^SN-00[1-4]', barcode_regex: true });
    assert.match(document.querySelector('[aria-label="统计概览"]').textContent, /匹配记录2.*失败记录1.*使用当前声卡校准的旧档案1.*生成时间2026-11-21 08:30:01/);
    assert.ok(document.querySelector('canvas[aria-label^="声压级峰值直方图"]'));
    assert.equal(input('显示正态曲线').checked, true);
    await React.act(async () => input('显示正态曲线').click());
    assert.equal(document.querySelector('.history-normal-legend'), null);
    assert.match(document.querySelector('[aria-label="失败和跳过明细"]').textContent, /failure-page-1.*校准参数无效.*NG人工.*冻结配置/);
    await React.act(async () => button('下一页明细').click());
    assert.match(document.querySelector('[aria-label="失败和跳过明细"]').textContent, /failure-page-2/);
    await React.act(async () => button('离群记录').click());
    assert.match(document.querySelector('[aria-label="离群记录明细"]').textContent, /outlier-row.*通道 1.*声压级峰值0dB/);
    assert.deepEqual(calls.filter(([method]) => method === 'records.report_rows').map(([, params]) => [params.request_id, params.kind, params.page]),
      [[started.request_id, 'failure', 1], [started.request_id, 'failure', 2], [started.request_id, 'outlier', 1]]);
    await React.act(async () => button('保存报告').click());
    assert.doesNotMatch(document.body.textContent, /已保存 HTML/);
    await React.act(async () => button('保存报告').click());
    assert.deepEqual(saved, [started.request_id, started.request_id]);
    assert.match(document.body.textContent, /已保存 HTML 报告和 CSV 明细/);
  });
});

test('historical report resolves a lost start ACK before cancelling once and cleans up a late reply on close', async () => {
  const calls = [];
  const starts = [];
  let cancelRequested = false;
  let closed = false;
  const request = async (method, params) => {
    calls.push([method, params]);
    const status = { request_id: params.request_id, phase: 'running', processed: 1, total: 3 };
    if (method === 'records.report_start') return new Promise((resolve, reject) => starts.push({ status, resolve, reject }));
    if (method === 'records.report_cancel') { cancelRequested = true; return status; }
    assert.equal(method, 'records.report_status');
    return cancelRequested ? { ...status, phase: 'cancelled' } : status;
  };
  await withDialog({ request, barcodeRegexAvailable: false, onClose() { closed = true; }, async save() { throw new Error('unexpected save'); } }, async () => {
    assert.equal([...document.querySelectorAll('label')].some(element => element.textContent === '正则'), false);
    await React.act(async () => button('开始统计').click());
    await React.act(async () => button('取消统计').click());
    assert.equal(calls.length, 1);
    await React.act(async () => starts[0].reject(Object.assign(new Error('回执超时'), { requestMayHaveBeenSent: true })));
    await React.act(async () => sleep(425));
    assert.match(document.querySelector('[aria-label="统计进度"]').textContent, /已取消统计/);
    const first = starts[0].status.request_id;
    assert.deepEqual(calls, [['records.report_start', { request_id: first, filters: { product_models: [], barcode_regex: false, labels: ['OK', 'NG'] } }],
      ['records.report_status', { request_id: first }], ['records.report_cancel', { request_id: first }], ['records.report_status', { request_id: first }]]);

    await React.act(async () => button('开始统计').click());
    const late = starts[1];
    assert.notEqual(late.status.request_id, first);
    await React.act(async () => document.querySelector('[aria-label="关闭统计报告"]').click());
    assert.equal(closed, true);
    await React.act(async () => late.resolve(late.status));
    assert.deepEqual(calls.slice(-2).map(([method, params]) => [method, params.request_id]),
      [['records.report_start', late.status.request_id], ['records.report_cancel', late.status.request_id]]);
  });
});

test('historical report permits one user cancel retry after an unconfirmed ACK and a fresh running status', async () => {
  for (const requestMayHaveBeenSent of [true, false]) {
    const calls = [];
    const statuses = [];
    let cancellations = 0;
    const request = async (method, params) => {
      calls.push([method, params]);
      const running = { request_id: params.request_id, phase: 'running', processed: 1, total: 3 };
      if (method === 'records.report_start') return running;
      if (method === 'records.report_cancel') {
        if (++cancellations === 1) throw Object.assign(new Error('取消回执超时'), { requestMayHaveBeenSent });
        return running;
      }
      assert.equal(method, 'records.report_status');
      return new Promise(resolve => statuses.push((phase = 'running') => resolve({ ...running, phase })));
    };
    await withDialog({ request, barcodeRegexAvailable: false, onClose() {}, async save() { throw new Error('unexpected save'); } }, async () => {
      const cancel = () => button('取消统计');
      await React.act(async () => button('开始统计').click());
      const { request_id } = calls[0][1];
      await React.act(async () => cancel().click());
      assert.equal(cancel().disabled, true);
      await React.act(async () => statuses.shift()()); // This read was already pending when cancel was sent.
      assert.equal(cancel().disabled, true);
      await React.act(async () => { await sleep(425); statuses.shift()(); });
      assert.equal(cancel().disabled, false);
      assert.match(document.body.textContent, /统计仍在运行，可再次取消/);
      assert.equal(button('开始统计').disabled, true);
      assert.equal(cancellations, 1);

      await React.act(async () => { cancel().click(); cancel().click(); });
      assert.equal(cancel().disabled, true);
      await React.act(async () => { await sleep(425); statuses.shift()(); });
      assert.equal(cancel().disabled, true);
      assert.deepEqual(calls.filter(([method]) => method === 'records.report_cancel'), Array(2).fill(['records.report_cancel', { request_id }]));
      await React.act(async () => { await sleep(425); statuses.shift()('cancelled'); });
      assert.match(document.querySelector('[aria-label="统计进度"]').textContent, /已取消统计/);
      assert.equal(calls.filter(([method]) => method === 'records.report_start').length, 1);
    });
  }
});

test('historical report displays scan, measurement and statistics progress, and closes while a save is pending', async () => {
  const pending = [];
  const saves = [];
  let closed = false;
  let settleSave;
  const request = async (method, { request_id }) => {
    if (method === 'records.report_start') return { request_id, phase: 'running', processed: 3, total: null, message: '正在读取符合条件的历史记录' };
    assert.equal(method, 'records.report_status');
    return new Promise(resolve => pending.push(value => resolve({ request_id, ...value })));
  };
  await withDialog({ request, barcodeRegexAvailable: false, onClose() { closed = true; }, save(id) {
    saves.push(id);
    return new Promise(resolve => { settleSave = resolve; });
  } }, async () => {
    const stage = () => document.querySelector('[aria-label="统计进度"]').textContent;
    await React.act(async () => button('开始统计').click());
    assert.match(stage(), /正在读取符合条件的历史记录 已处理 3 条/);
    await React.act(async () => pending.shift()({ phase: 'running', processed: 0, total: 3, message: '正在计算 WAV 指标' }));
    assert.match(stage(), /正在计算 WAV 指标 已处理 0 \/ 3/);
    await React.act(async () => {
      await sleep(425);
      pending.shift()({ phase: 'running', processed: 3, total: 3, message: '正在汇总分布和离群记录' });
    });
    assert.match(stage(), /正在汇总分布和离群记录 已处理 3 \/ 3/);
    await React.act(async () => {
      await sleep(425);
      pending.shift()({ phase: 'complete', processed: 3, total: 3, report: { generated_at: '2026-11-21 10:10:00',
        total_records: 3, valid_record_count: 0, skipped_record_count: 1, failed_record_count: 2,
        label_counts: { ok: 0, ng: 3, not_labeled: 0 }, stats: [], failure_count: 0, outlier_count: 0, legacy_calibration_records: 0 } });
    });
    assert.match(document.querySelector('[aria-label="统计概览"]').textContent, /失败记录2.*使用当前声卡校准的旧档案0/);
    const save = button('保存报告');
    await React.act(async () => { save.click(); save.click(); });
    assert.equal(saves.length, 1);
    const close = document.querySelector('[aria-label="关闭统计报告"]');
    assert.equal(close.disabled, false);
    await React.act(async () => close.click());
    assert.equal(closed, true);
    await React.act(async () => settleSave({ cancelled: false }));
    assert.doesNotMatch(document.body.textContent, /已保存 HTML/);
    assert.equal(saves.length, 1);
  });
});
