const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { format } = require('node:util');
const React = require('react');
const { JSDOM } = require('jsdom');

let server, ArchiveAiInferenceDialog, DevelopArchive;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ ArchiveAiInferenceDialog } = await server.ssrLoadModule('/src/ArchiveAiInferenceDialog.tsx'));
  ({ DevelopArchive } = await server.ssrLoadModule('/src/DevelopArchive.tsx'));
});
after(async () => { await server?.close(); });

const runId = '00000000-0000-4000-8000-000000000081';
const otherId = '00000000-0000-4000-8000-000000000082';
const tool = { toolchain_id: 'motor', display_name: '电机模型', version: 'v1', execution_mode: 'resident_process', enabled: true,
  default_timeout_ms: 15000, default_threshold: .60 };
const disabled = { ...tool, toolchain_id: 'old', display_name: '旧模型', enabled: false };
const tools = { toolchains: [tool, disabled] };
const completed = { job_id: 'job-1', phase: 'completed', toolchain_id: 'motor', toolchain_name: '电机模型', toolchain_version: 'v1',
  channel_mode: 'primary_acoustic', explicit_channel: null, effective_threshold: .60, threshold_is_override: false, threshold_varies: false,
  total_runs: 2, completed_runs: 2, succeeded_runs: 1, new_ok_count: 0, new_ng_count: 1, ok_to_ng_count: 1, ng_to_ok_count: 0,
  skipped_count: 1, failed_count: 0, cancelled_count: 0, current_sn: null, current_run_id: null, elapsed_ms: 8100, fatal_error: null };
const running = { ...completed, phase: 'running', completed_runs: 1, skipped_count: 0, current_sn: '', current_run_id: otherId };
const rows = [{ sequence: 1, run_id: runId, accepted_at: '2026-01-01T00:00:00Z', sn: 'SN001', model: 'Motor-A', used_channel_display: 'CH1 (主声学)',
  original_judgment: 'PASS', original_ai_score: .74, status: 'ok', effective_threshold: .60, new_score: .48, new_judgment: 'FAIL', new_label: '轴承异响', diff_kind: 'ok_to_ng', duration_ms: 80, note: '推理完成' },
{ sequence: 2, run_id: otherId, accepted_at: '2026-01-01T00:00:00Z', sn: 'SN002', model: 'Motor-B', used_channel_display: '',
  original_judgment: 'FAIL', original_ai_score: null, status: 'skipped', effective_threshold: null, new_score: null, new_judgment: null, new_label: null, diff_kind: 'skipped', duration_ms: 0, note: '原记录未包含物理通道 CH4' }];
const page = (items = rows, offset = 0, next_offset = offset + items.length, filtered_total = next_offset) => ({
  total: 2, filtered_total, offset, next_offset, has_more: next_offset < filtered_total, items,
});
const ok = value => ({ ok: true, value });
const fail = (message, code = 'TEST', requestMayHaveBeenSent = false) => ({ ok: false, error: { code, message, requestMayHaveBeenSent } });
const deferred = () => { let resolve; const promise = new Promise(r => { resolve = r; }); return { promise, resolve }; };
const ack = { job_id: 'job-1', phase: 'running', total_runs: 2, toolchain_id: 'motor', toolchain_name: '电机模型',
  channel_mode: 'primary_acoustic', explicit_channel: null, effective_threshold_override: null, default_threshold: .60 };

async function mount(run, { component = 'dialog', props = {}, rpc, invoke } = {}) {
  const { window } = new JSDOM('<!doctype html><div id="root"></div>', { url: 'http://localhost/', pretendToBeVisual: true });
  const { document: doc } = window;
  const globals = { window, document: doc, navigator: window.navigator, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: window.requestAnimationFrame.bind(window), cancelAnimationFrame: window.cancelAnimationFrame.bind(window) };
  const previous = Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  const calls = [], active = [], modal = [], close = [];
  window.backend = {
    invoke: invoke ?? (async () => { throw new Error('Unexpected generic RPC'); }),
    invokeArchiveAiInfer: async (method, params) => {
      assert.match(method, /^runs\.archive_ai_/);
      const name = method.split('archive_ai_')[1];
      calls.push([name, params]);
      const override = await rpc?.(name, params);
      if (override !== undefined) return override;
      switch (name) {
        case 'toolchains': return ok(tools);
        case 'start': return ok({ ...ack, channel_mode: params.channel_mode, explicit_channel: params.explicit_channel ?? null, effective_threshold_override: params.threshold_override ?? null });
        case 'status': return ok(params.job_id ? completed : { phase: 'idle', job_id: null });
        case 'results': return ok(page());
        default: return fail(`Unexpected RPC: ${name}`);
      }
    },
  };
  const root = require('react-dom/client').createRoot(doc.getElementById('root'));
  const button = (name, scope = doc) => {
    const node = [...scope.querySelectorAll('button')].find(el => typeof name === 'string' ? el.textContent.trim() === name : name.test(el.textContent.trim()));
    assert.ok(node, `Missing button: ${name}`);
    return node;
  };
  const field = label => {
    const node = [...doc.querySelectorAll('input,select')].find(el => el.getAttribute('aria-label') === label || [...(el.labels ?? [])].some(l => l.textContent.trim().startsWith(label)));
    assert.ok(node, `Missing field: ${label}`);
    return node;
  };
  const type = (node, value) => React.act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(node), 'value').set.call(node, value);
    node.dispatchEvent(new window.Event(node.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
  });
  const click = (name, scope) => React.act(async () => button(name, scope).click());
  const escape = () => React.act(async () => doc.activeElement.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })));
  const waitFor = async predicate => {
    for (let i = 0; i < 100 && !predicate(); i++) await React.act(async () => { await new Promise(r => setTimeout(r, 20)); });
    assert.ok(predicate(), [...doc.querySelectorAll('[role="alert"]')].map(el => el.textContent).join(' / ') || 'UI did not reach expected state');
  };
  const render = (extra = {}) => React.act(async () => root.render(React.createElement(component === 'dialog' ? ArchiveAiInferenceDialog : DevelopArchive, {
    runIds: [runId, otherId], originalJudgments: ['PASS', null], onClose: () => close.push(true),
    onActiveChange: value => active.push(value), onExportingChange: value => active.push(value), onImportDialogChange: value => modal.push(value),
    supported: true, available: true, exportSupported: true, dataExportSupported: true, deleteSupported: true,
    importSupported: true, importPreviewSupported: true, faultTypesSupported: true, selectIdsSupported: true,
    ...props, ...extra,
  })));
  const rendererErrors = [];
  window.addEventListener('error', event => {
    rendererErrors.push(event.error ?? event.message);
    event.preventDefault();
  });
  window.addEventListener('unhandledrejection', event => {
    rendererErrors.push(event.reason);
    event.preventDefault();
  });
  const consoleError = console.error;
  console.error = (...args) => { rendererErrors.push(format(...args)); };
  try {
    try {
      await render();
      await run({ doc, calls, active, modal, close, render, button, field, type, click, escape, waitFor,
        clear: () => React.act(async () => root.render(null)), text: () => doc.body.textContent });
    } finally {
      await React.act(async () => root.unmount());
    }
    assert.deepEqual(rendererErrors, [], 'Unexpected renderer errors');
  } finally {
    console.error = consoleError;
    window.close();
    for (const [key, descriptor] of previous) if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
  }
}

const startLabel = /^开始推理/;
const modelLabel = 'AI 模型工具链';
const thresholdLabel = '本次推理阈值';
const searchLabel = '搜索 SN / 运行编号 / 产品型号';

test('setup shows the read-only scope, the single model catalog and three channel policies', async () => mount(async ({ doc, text, field, type, button, escape, close }) => {
  assert.equal(doc.querySelector('[role="dialog"]').getAttribute('aria-modal'), 'true');
  for (const copy of ['已选历史运行：2 条', 'OK 1 条 / NG 0 条 / 未判定 1 条', '只读对比 · 不改原存档', '本次批量推理结果仅展示在当前结果视图中',
    '绝不会覆盖或修改', '推理得分 ≥ 阈值判为 OK，< 阈值判为 NG', '1. 选择模型与通道', '2. 批量推理进度', '3. 对比结果与导出']) assert.ok(text().includes(copy), copy);
  assert.equal(field(modelLabel).multiple, false);
  assert.deepEqual([...field(modelLabel).options].slice(1).map(o => [o.value, o.text, o.disabled]), [['motor', '电机模型', false], ['old', '旧模型（已停用）', true]]);
  await type(field(modelLabel), 'motor');
  assert.match(text(), /模型状态已启用.*默认判定阈值0\.60.*单条超时上限15,000 ms/);
  assert.equal(field('主声学通道（默认推荐）').checked, true);
  assert.equal(doc.querySelectorAll('[type="radio"]').length, 3);
  assert.equal(field(thresholdLabel).disabled, true);
  assert.equal(button(startLabel).disabled, false);
  assert.doesNotMatch(text(), /PROTOTYPE TOOLBAR|Before\/After|Highlight Changes|Change Manifest|切换看/);
  await escape();
  assert.deepEqual(close, [true]);
}));

test('enabling a threshold override preserves the configured cutoff through submission and results', async () => mount(async ({ doc, field, click, calls, waitFor, text }) => {
  const cutoff = field(thresholdLabel);
  const metadata = doc.querySelector('.archive-ai-model-meta');
  const displayedDefault = cutoff.value;
  await React.act(async () => field('临时覆盖本次推理阈值').click());
  assert.equal(cutoff.value, '0.604');
  assert.equal(displayedDefault, '0.604');
  assert.equal(cutoff.validity.stepMismatch, false);
  assert.match(metadata.textContent, /默认判定阈值0\.604/);
  await click(startLabel);
  assert.equal(calls.find(([name]) => name === 'start')[1].threshold_override, 0.604);
  await waitFor(() => text().includes('SN001'));
  assert.match(doc.querySelector('.archive-ai-result-meta').textContent, /本次阈值：0\.604（临时覆盖）/);
}, { rpc: (name, p) => name === 'toolchains' ? ok({ toolchains: [{ ...tool, default_threshold: 0.604 }] })
  : name === 'status' && p.job_id ? ok({ ...completed, effective_threshold: 0.604, threshold_is_override: true }) : undefined }));

test('comparison keeps scores and per-row thresholds distinct near the cutoff', async () => mount(async ({ doc, click, waitFor }) => {
  await click(startLabel);
  await waitFor(() => doc.querySelectorAll('tbody tr').length === 2);
  const [below, above] = doc.querySelectorAll('tbody tr');
  assert.equal(below.cells[4].querySelector('small').textContent, '0.5998');
  assert.equal(below.cells[5].textContent, '0.599阈值 0.60');
  assert.equal(below.cells[6].querySelector('.label-badge').textContent, 'NG');
  assert.equal(above.cells[5].textContent, '0.6041阈值 0.604');
  assert.equal(above.cells[6].querySelector('.label-badge').textContent, 'OK');
}, { rpc: (name, p) => name === 'status' && p.job_id ? ok({ ...completed, threshold_varies: true, effective_threshold: null,
  succeeded_runs: 2, new_ok_count: 1, ng_to_ok_count: 1, skipped_count: 0 })
  : name === 'results' ? ok(page([{ ...rows[0], original_ai_score: 0.5998, new_score: 0.599 }, {
    ...rows[1], status: 'ok', diff_kind: 'ng_to_ok', effective_threshold: 0.604, new_score: 0.6041, new_judgment: 'PASS', note: '推理完成',
  }])) : undefined }));

test('loading, catalog error, empty models and reread recover without enabling Start early', async () => {
  const pending = deferred();
  let reads = 0;
  await mount(async ({ doc, text, click, button, field }) => {
    assert.match(text(), /正在读取模型列表/);
    assert.equal(button(startLabel).disabled, true);
    await React.act(async () => pending.resolve(fail('配置库暂不可读')));
    assert.match(doc.querySelector('[role="alert"]').textContent, /配置库暂不可读/);
    await click('重新读取模型列表');
    assert.match(text(), /暂无已启用的 AI 模型/);
    assert.equal(doc.querySelector('select'), null);
    assert.equal(button(startLabel).disabled, true);
    await click('重新读取模型列表');
    assert.equal(field(modelLabel).disabled, false);
    assert.equal(button(startLabel).disabled, false);
  }, { rpc: name => name === 'toolchains' ? [pending.promise, ok({ toolchains: [disabled] }), ok(tools)][reads++] : undefined });
});

test('validates each setup field and clears its error as soon as it is edited', async () => mount(async ({ doc, field, type, click, calls, text }) => {
  await type(field(modelLabel), '');
  await React.act(async () => {
    field('临时覆盖本次推理阈值').click();
    field('按物理通道号指定（CH1–CH8）').click();
  });
  await type(field(thresholdLabel), '1.35');
  await type(field('指定通道'), '');
  await click(startLabel);
  for (const label of [modelLabel, thresholdLabel, '指定通道']) assert.equal(field(label).getAttribute('aria-invalid'), 'true');
  assert.match(text(), /临时阈值须为 0\.00 到 1\.00 之间的数字。/);
  assert.match(doc.querySelector('[role="alert"]').textContent, /无法开始推理/);
  assert.equal(calls.some(([name]) => name === 'start'), false);
  await type(field(modelLabel), 'motor');
  await type(field(thresholdLabel), '');
  await click(startLabel);
  assert.equal(field(thresholdLabel).getAttribute('aria-invalid'), 'true');
  await type(field(thresholdLabel), '0.60');
  await type(field('指定通道'), '4');
  assert.equal(doc.querySelector('[role="alert"]'), null);
  await click(startLabel);
  assert.deepEqual(calls.find(([name]) => name === 'start')[1], {
    run_ids: [runId, otherId], toolchain_id: 'motor', channel_mode: 'explicit_channel', explicit_channel: 4, threshold_override: .60,
  });
}));

test('Start locks close and Escape immediately, then polls progress and safely cancels', async () => {
  const start = deferred(), cancel = deferred();
  let status = running;
  await mount(async ({ doc, text, click, escape, close, button, active, calls, waitFor }) => {
    const submit = button(startLabel);
    await React.act(async () => { submit.click(); submit.click(); });
    assert.equal(calls.filter(([name]) => name === 'start').length, 1);
    assert.equal(button('关闭').disabled, true);
    assert.equal(active.at(-1), true);
    await escape();
    assert.equal(close.length, 0);
    assert.doesNotMatch(text(), /导出对比 CSV/);
    await React.act(async () => start.resolve(ok(ack)));
    await waitFor(() => text().includes(`运行编号：${otherId}`));
    assert.match(text(), /正在执行批量 AI 推理…/);
    assert.match(text(), /1 \/ 2 条 \(50%\).*00:08/);
    assert.equal(doc.querySelector('[role="progressbar"]').getAttribute('aria-valuenow'), '50');
    assert.match(text(), /已完成推理1新模型判 OK0新模型判 NG1跳过 \/ 异常0/);
    await escape();
    assert.equal(close.length, 0);
    await click('取消推理');
    assert.equal(button('正在取消…').disabled, true);
    assert.equal(button('关闭').disabled, true);
    assert.deepEqual(calls.find(([name]) => name === 'cancel')[1], { job_id: ack.job_id });
    await React.act(async () => cancel.resolve(ok({ job_id: ack.job_id, phase: 'cancelling' })));
    status = { ...completed, phase: 'cancelled', completed_runs: 1, skipped_count: 0, cancelled_count: 1 };
    await waitFor(() => text().includes('推理已由用户取消'));
    assert.equal(button('关闭').disabled, false);
    assert.equal(active.at(-1), false);
  }, { rpc: (name, params) => name === 'start' ? start.promise : name === 'cancel' ? cancel.promise : name === 'status' && params.job_id ? ok(status) : undefined });
});

test('completed comparison renders six KPIs, nine columns, filters, search and server offsets', async () => mount(async ({ doc, text, click, type, field, button, waitFor, calls }) => {
  await click(startLabel);
  await waitFor(() => text().includes('SN001'));
  assert.match(text(), /按模型返回（每条独立）.*✓ 历史原存档未发生任何修改/);
  assert.match(text(), /参与运行总数2新模型判 OK0新模型判 NG1原 OK → 新 NG1原 NG → 新 OK0跳过 \/ 失败1/);
  assert.deepEqual([...doc.querySelectorAll('th')].map(el => el.textContent), ['运行编号', 'SN', '产品型号', '使用通道', '原存档判定 / 原AI分', '新AI评分', '新AI标签', '对比变化', '状态 / 说明']);
  for (const name of ['全部 (2)', '仅看差异 (1)', '原 OK → 新 NG (1)', '原 NG → 新 OK (0)', '跳过 / 失败 (1)']) button(name);
  assert.equal(doc.querySelector('tbody td [title]').title, runId);
  assert.equal(doc.querySelector('tbody tr').cells[5].textContent, '0.48阈值 0.60');
  assert.equal(doc.querySelector('tbody tr').cells[6].textContent, 'NG轴承异响');
  await click('下一页');
  await waitFor(() => text().includes('SN002'));
  assert.equal(button('下一页').disabled, true);
  await click('上一页');
  await waitFor(() => text().includes('SN001'));
  assert.deepEqual(calls.filter(([name]) => name === 'results').map(([, p]) => p.offset), [0, 1, 0]);
  await click('仅看差异 (1)');
  await type(field(searchLabel), 'Motor-A');
  await waitFor(() => calls.some(([name, p]) => name === 'results' && p.filter === 'diff' && p.search === 'Motor-A' && p.offset === 0));
  assert.equal(button('仅看差异 (1)').getAttribute('aria-pressed'), 'true');
  await click('重新配置推理');
  assert.equal(field(modelLabel).value, 'motor');
}, { rpc: (name, p) => name === 'status' && p.job_id ? ok({ ...completed, threshold_varies: true, effective_threshold: null })
  : name === 'results' ? ok(p.filter === 'all' ? page(rows.slice(p.offset, p.offset + 1), p.offset, p.offset + 1, 2) : page([rows[0]])) : undefined }));

test('cancelled partial results include unexecuted rows in the error filter and remain exportable', async () => mount(async ({ text, click, waitFor, calls, button }) => {
  await click(startLabel);
  await waitFor(() => text().includes('SN001'));
  assert.match(text(), /推理已由用户取消：本次已完成 1 \/ 2 条/);
  assert.match(text(), /跳过 \/ 失败1/);
  await click('跳过 / 失败 (1)');
  await waitFor(() => calls.some(([name, p]) => name === 'results' && p.filter === 'error'));
  assert.match(text(), /已取消（未执行）/);
  assert.doesNotMatch(text(), /SN001/);
  assert.equal(button('导出对比 CSV').disabled, false);
  assert.equal(button('导出对比 Excel (.xlsx)').disabled, false);
}, { rpc: (name, p) => name === 'status' && p.job_id ? ok({ ...completed, phase: 'cancelled', completed_runs: 1, skipped_count: 0, cancelled_count: 1 })
  : name === 'results' ? ok(page(p.filter === 'error' ? [{ ...rows[1], diff_kind: 'cancelled', status: 'cancelled', note: '已取消（未执行）' }] : [rows[0]])) : undefined }));

test('fatal startup failure displays the exact diagnostic and only offers recovery, never export', async () => mount(async ({ doc, text, click, waitFor, field, calls }) => {
  const message = '工具链不可启动：missing-model.exe';
  await click(startLabel);
  await waitFor(() => text().includes(message));
  assert.ok([...doc.querySelectorAll('[role="alert"]')].some(el => el.textContent.includes(message)));
  assert.doesNotMatch(text(), /导出对比 CSV|导出对比 Excel|参与运行总数/);
  assert.equal(doc.querySelector('table'), null);
  assert.equal(calls.some(([name]) => name === 'results'), false);
  await click('重新配置推理');
  assert.equal(field(modelLabel).value, 'motor');
}, { rpc: (name, p) => name === 'status' && p.job_id ? ok({ ...completed, phase: 'failed', fatal_error: { code: 'ARCHIVE_AI_STARTUP_FAILED', message: '工具链不可启动：missing-model.exe' } }) : undefined }));

test('export locks both formats, preserves rows on failure, retries the same format, and ignores Save Dialog cancel', async () => {
  const saving = deferred();
  let writes = 0;
  await mount(async ({ doc, text, click, button, waitFor, calls, active }) => {
    await click(startLabel);
    await waitFor(() => text().includes('SN001'));
    const csv = button('导出对比 CSV');
    const xlsx = button('导出对比 Excel (.xlsx)');
    await React.act(async () => { xlsx.click(); xlsx.click(); csv.click(); });
    assert.equal(active.at(-1), true);
    assert.ok(csv.disabled && xlsx.disabled && button('关闭').disabled);
    assert.equal(calls.filter(([name]) => name.startsWith('export')).length, 1);
    const row = doc.querySelector('tbody tr');
    await React.act(async () => saving.resolve(fail('目标文件正被 Excel 占用', 'EXPORT_IO_FAILED')));
    assert.match(doc.querySelector('[role="alert"]').textContent, /目标文件正被 Excel 占用/);
    assert.equal(doc.querySelector('tbody tr'), row);
    await click('重试导出');
    assert.match(text(), /✓ 已保存对比报告/);
    assert.equal(doc.querySelector('tbody tr'), row);
    assert.equal(active.at(-1), false);
    await click('导出对比 CSV');
    assert.doesNotMatch(text(), /导出对比报告失败|✓ 已保存对比报告/);
    assert.deepEqual(calls.filter(([name]) => name.startsWith('export')).map(([name, p]) => [name, p.job_id]), [
      ['export_xlsx', ack.job_id], ['export_xlsx', ack.job_id], ['export_csv', ack.job_id],
    ]);
  }, { rpc: name => name === 'export_xlsx' ? (++writes === 1 ? saving.promise : ok({ canceled: false, target_path: 'C:\\report.xlsx', format: 'xlsx' }))
    : name === 'export_csv' ? ok({ canceled: true }) : undefined });
});

test('uncertain admission never resubmits or reuses a previous job, and status recovery retains the lock', async () => {
  let reads = 0;
  const terminal = { ...completed, job_id: 'new-job' };
  await mount(async ({ click, text, button, escape, close, waitFor, calls }) => {
    await click(startLabel);
    assert.equal(button('关闭').disabled, true);
    await waitFor(() => text().includes('状态读取失败'));
    await escape();
    assert.equal(close.length, 0);
    await waitFor(() => text().includes('SN002'));
    assert.equal(button('关闭').disabled, false);
    assert.equal(calls.filter(([name]) => name === 'start').length, 1);
    assert.deepEqual(calls.filter(([name]) => name === 'results').map(([, p]) => p.job_id), ['new-job']);
  }, { rpc: name => name === 'start' ? fail('回复丢失', 'BRIDGE_UNCERTAIN', true)
    : name === 'status' ? [ok(completed), fail('暂时无法读取'), ok(terminal)][reads++] : undefined });
});

test('result pages discard stale replies and offer an explicit retry for malformed replies', async () => {
  const stale = deferred();
  let reads = 0;
  await mount(async ({ click, text, waitFor, doc }) => {
    await click(startLabel);
    await waitFor(() => doc.querySelector('table'));
    await click('仅看差异 (1)');
    await waitFor(() => text().includes('读取对比结果失败'));
    await click('重试读取结果');
    await waitFor(() => text().includes('SN001'));
    await React.act(async () => stale.resolve(ok(page([rows[1]]))));
    assert.doesNotMatch(text(), /SN002/);
  }, { rpc: name => name === 'results' ? [stale.promise, ok({ items: null }), ok(page([rows[0]]))][reads++] : undefined });
});

test('unmount releases the navigation lock and discards an in-flight poll', async () => {
  const pending = deferred();
  await mount(async ({ click, waitFor, calls, clear, active }) => {
    await click(startLabel);
    await waitFor(() => calls.some(([name, params]) => name === 'status' && params.job_id));
    await clear();
    assert.deepEqual(active, [true, false]);
    await React.act(async () => {
      pending.resolve(ok(running));
      await new Promise(resolve => setTimeout(resolve, 500));
    });
    assert.equal(calls.filter(([name, p]) => name === 'status' && p.job_id).length, 1);
    assert.equal(calls.some(([name]) => name === 'results'), false);
  }, { rpc: (name, p) => name === 'status' && p.job_id ? pending.promise : undefined });
});

const archiveRow = { run_id: runId, config_id: '1', config_name: '测试配置', sn: 'SN001', model: 'Motor-A', accepted_at: '2026-01-01T00:00:00Z',
  state: 'SUCCEEDED', judgment: 'PASS', judgment_source: 'MANUAL', fault_label: null, ingress_kind: 'CAPTURED', causal_revision: '1',
  manual_judgment_revision: null, latest_successful_attempt: null, audio: null };
const oldButtons = ['刷新', '导入音频分析', '全选', '选当前页', '清空选择', '导出', '批量修改故障类型', '批量删除'];

test('archive preserves the existing shell, integrates after Export, and explains each entry guard', async () => {
  const selectAll = deferred();
  await mount(async ({ doc, text, render, button, click, modal, active, waitFor }) => {
    const options = {};
    const props = next => render(Object.assign(options, next));
    const scope = doc.querySelector('.develop-archive-actions');
    const toolbar = () => [...scope.querySelectorAll('button')].map(el => el.textContent.trim());
    const infer = () => button('AI 模型推理', scope);
    const reason = expected => { assert.equal(infer().disabled, Boolean(expected)); assert.equal(infer().title, expected || '对已选历史录音执行只读 AI 模型批量推理'); };
    assert.deepEqual(toolbar(), oldButtons);
    assert.deepEqual([...doc.querySelectorAll('th')].map(el => el.textContent), ['选择', '运行编号', '接收时间', 'SN', '产品型号', '扭矩', 'AI评分', '判定', '判定来源', '故障类型', '查看分析结果', '回放', '删除']);
    const filter = doc.querySelector('[aria-label="数据管理查询"]');
    const pagination = doc.querySelector('.develop-management-pagination');
    const columns = doc.querySelector('thead');
    await props({ aiInferSupported: true });
    assert.deepEqual(toolbar(), [...oldButtons.slice(0, 6), 'AI 模型推理', ...oldButtons.slice(6)]);
    reason('仅管理员或工程师可执行批量 AI 模型推理');
    await props({ canAiInfer: true, captureActive: true });
    reason('当前正在录音，录音结束后可执行 AI 模型推理');
    await props({ captureActive: false });
    reason('请先勾选至少 1 条历史运行记录');
    await click('全选');
    reason('当前存在进行中的操作或弹窗，请先完成后再试');
    await React.act(async () => selectAll.resolve({ available: true, run_ids: [runId, otherId] }));
    await React.act(async () => doc.querySelector(`[aria-label="修改故障类型 ${runId}"]`).click());
    reason('当前存在进行中的操作或弹窗，请先完成后再试');
    await React.act(async () => doc.querySelector(`[aria-label="修改故障类型 ${runId}"]`).click());
    await click('导出');
    reason('当前存在进行中的操作或弹窗，请先完成后再试');
    await click('取消', doc.querySelector('[role="dialog"]'));
    await click('导入音频分析');
    reason('当前存在进行中的操作或弹窗，请先完成后再试');
    await React.act(async () => doc.querySelector('[role="dialog"] button[aria-label="关闭"]').click());
    await waitFor(() => doc.activeElement === button('导入音频分析', scope));
    await props({ available: false });
    reason('当前存在进行中的操作或弹窗，请先完成后再试');
    await props({ available: true });
    reason(undefined);
    await click('AI 模型推理');
    reason('当前存在进行中的操作或弹窗，请先完成后再试');
    assert.equal(modal.at(-1), true);
    assert.match(text(), /已选历史运行：2 条.*原判定分布：OK 1 条 \/ NG 0 条 \/ 未判定 0 条.*1 条未读取/);
    await click(startLabel);
    assert.equal(active.at(-1), true);
    await waitFor(() => text().includes('SN002'));
    assert.equal(active.at(-1), false);
    await click('关闭', doc.querySelector('[role="dialog"]'));
    assert.equal(modal.at(-1), false);
    assert.equal(doc.querySelector('[aria-label="数据管理查询"]'), filter);
    assert.equal(doc.querySelector('.develop-management-pagination'), pagination);
    assert.equal(doc.querySelector('thead'), columns);
  }, { component: 'archive', invoke: (method) => method === 'runs.archive' ? Promise.resolve({ available: true, entries: [archiveRow], next_cursor: null })
    : method === 'runs.archive_select_ids' ? selectAll.promise
      : method === 'test.config_choices' ? Promise.resolve({ choices: [], next_cursor: null }) : Promise.reject(new Error(`Unexpected RPC: ${method}`)) });
});

test('archive displays AI score column, multi-AI hover tooltip, empty colSpan, and review toolbar AI score', async () => {
  const multiRow = {
    ...archiveRow,
    run_id: '00000000-0000-4000-8000-000000000011',
    sn: 'SN-MULTI',
    judgment: 'FAIL',
    ai_score: 0.48,
    ai_model_scores: [
      { display_name: '轴承模型', is_deciding: true, is_headline: false, status: 'success', score: 0.862, passed: true },
      { display_name: '啸叫模型', is_deciding: true, is_headline: true, status: 'success', score: 0.48, passed: false },
      { display_name: '参考模型', is_deciding: false, is_headline: false, status: 'success', score: 0.31, passed: false },
    ],
  };
  const singleRow = { ...archiveRow, run_id: '00000000-0000-4000-8000-000000000012', sn: 'SN-SINGLE', ai_score: 0.862, ai_model_scores: null };
  const faultMultiRow = {
    ...archiveRow,
    run_id: '00000000-0000-4000-8000-000000000013',
    sn: 'SN-FAULT',
    judgment: 'FAIL',
    ai_score: null,
    ai_model_scores: [
      { display_name: '决定超时', is_deciding: true, is_headline: false, status: 'timeout', score: null, passed: null },
      { display_name: '仅参考缺分', is_deciding: false, is_headline: false, status: 'missing_score', score: null, passed: null },
    ],
  };
  const noneRow = { ...archiveRow, run_id: '00000000-0000-4000-8000-000000000014', sn: 'SN-NONE', ai_score: null, ai_model_scores: null };
  await mount(async ({ doc, render, click }) => {
    const rows = [...doc.querySelectorAll('tbody tr')];
    assert.equal(rows.length, 4);
    const aiCells = rows.map(tr => tr.querySelectorAll('td')[6]);
    assert.equal(aiCells[0].textContent, '0.480');
    assert.equal(
      aiCells[0].title,
      '轴承模型 (决定项): 0.862\n啸叫模型 (决定项·主评分): 0.480\n参考模型 (仅参考): 0.310',
    );
    assert.equal(aiCells[1].textContent, '0.862');
    assert.equal(aiCells[1].title, '');
    assert.equal(aiCells[2].textContent, '—');
    assert.equal(aiCells[2].title, '决定超时 (决定项): 超时\n仅参考缺分 (仅参考): 缺分');
    assert.equal(aiCells[3].textContent, '—');
    assert.equal(aiCells[3].title, '');

    // Open historical review dialog for multiRow and verify toolbar AI评分 + tooltip
    const viewBtn = [...rows[0].querySelectorAll('button')].find(el => el.textContent.trim() === '查看分析结果');
    assert.ok(viewBtn && !viewBtn.disabled, 'expected enabled 查看分析结果 button');
    await React.act(async () => viewBtn.click());
    const meta = doc.querySelector('.develop-archive-review-meta');
    assert.ok(meta, 'expected review modal toolbar');
    const aiMeta = [...meta.querySelectorAll('span')].find(el => el.textContent.startsWith('AI评分：'));
    assert.ok(aiMeta, 'expected AI评分 in review toolbar');
    assert.equal(aiMeta.textContent, 'AI评分：0.480');
    assert.equal(aiMeta.title, aiCells[0].title);
    await click('关闭', doc.querySelector('[role="dialog"]'));
  }, {
    component: 'archive',
    invoke: (method) => {
      if (method === 'runs.archive') return Promise.resolve({ available: true, entries: [multiRow, singleRow, faultMultiRow, noneRow], next_cursor: null });
      if (method === 'runs.historical_dashboard') return Promise.resolve({ available: false, reason: 'missing' });
      return Promise.reject(new Error(`Unexpected RPC: ${method}`));
    },
  });

  // Verify empty table colSpan matches column count with and without delete column
  await mount(async ({ doc, render }) => {
    assert.equal(doc.querySelector('tbody td.develop-archive-empty').colSpan, 13);
    await render({ deleteSupported: false });
    assert.equal(doc.querySelector('tbody td.develop-archive-empty').colSpan, 12);
  }, {
    component: 'archive',
    invoke: (method) => method === 'runs.archive'
      ? Promise.resolve({ available: true, entries: [], next_cursor: null })
      : Promise.reject(new Error(`Unexpected RPC: ${method}`)),
  });
});
