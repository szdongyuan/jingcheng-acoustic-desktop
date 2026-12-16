const assert = require('node:assert/strict');
const { realpathSync } = require('node:fs');
const path = require('node:path');
const { before, after, test } = require('node:test');
const { JSDOM } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));

let server, ConfigAiBindingDialog, DevelopRunHistory;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true, watch: null }, appType: 'custom', logLevel: 'silent' });
  ({ ConfigAiBindingDialog } = await server.ssrLoadModule('/src/ConfigAiBindingDialog.tsx'));
  ({ DevelopRunHistory } = await server.ssrLoadModule('/src/DevelopRunHistory.tsx'));
});
after(async () => server?.close());

function mount(t, backend) {
  const { window } = new JSDOM('<main></main>', { url: 'http://localhost/' });
  const { document } = window;
  window.backend = backend;
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  const root = require(realpathSync.native(require.resolve('react-dom/client'))).createRoot(document.querySelector('main'));
  t.after(async () => {
    await act(async () => root.unmount());
    window.close();
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  });
  return node => act(async () => root.render(node));
}
const all = (selector, parent = document) => [...parent.querySelectorAll(selector)];
const field = name => document.querySelector(`[name="${name}"]`);
const button = (label, parent) => all('button', parent).find(b => b.textContent === label);
const save = () => document.querySelector('[data-testid="config-ai-save"]');
const rows = () => all('[aria-label="多 AI 模型绑定列表"] tbody tr');
const radio = strategy => document.querySelector(`input[type=radio][value="${strategy}"]`);
const click = node => act(async () => node.click());
function change(name, value) {
  const node = field(name);
  assert.equal(node.disabled, false);
  return act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(node), 'value').set.call(node, value);
    node.dispatchEvent(new window.Event(node.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
  });
}
function tool(id, overrides = {}) {
  return { toolchain_id: id, display_name: `模型${id}`, version: '1.2', execution_mode: 'resident_process', enabled: true,
    default_timeout_ms: 30000, ...overrides };
}
function model(id, overrides = {}) {
  return { toolchain_id: id, enabled: true, is_deciding: true, decision_threshold: null, timeout_ms: null, ...overrides };
}
const legacy = { config_id: '12', revision: 'r1', enabled: true, toolchain_id: 'a', timeout_ms: 700000,
  toolchains: [tool('a', { default_decision_threshold: 0.65 }), tool('off', { enabled: false }), tool('b'), tool('c')] };
const binding = { ...legacy, decision_threshold: null, strategy: 'all_pass', min_pass_count: null,
  models: [model('a', { timeout_ms: 700000 })], is_legacy_projected: true };
const empty = { ...binding, toolchain_id: null, timeout_ms: null, enabled: false, models: [], is_legacy_projected: false };
const ok = value => ({ ok: true, value });
const failure = code => ({ ok: false, error: { code, message: `错误 ${code}`, requestMayHaveBeenSent: false } });
const receipt = payload => ok({ ...payload, revision: 'r2', changed: true, is_legacy_projected: false });
async function editor(t, initial = binding, update = receipt) {
  const saved = [], writes = [], closed = [];
  let value = initial;
  const render = mount(t, { invokeAiBinding: async (method, params) => {
    if (method === 'config.ai_status') return ok(value);
    assert.equal(method, 'config.update_ai');
    writes.push(params);
    return update(params);
  } });
  const show = (canEdit = true, key = 1) => render(h(ConfigAiBindingDialog, { key, configId: '12', canEdit,
    onSaved: changed => saved.push(changed), onClose: (...args) => closed.push(args) }));
  await show();
  return { saved, writes, closed, show, setStatus(next) { value = next; } };
}
const legacyNotice = '已从旧版单模型配置兼容加载。';
const advisoryNotice = '当前无决定项模型（仅参考，不参与 NG 判定）。';

test('compact editor adds the next available model, moves the full row, toggles roles and mirrors the first deciding model', async t => {
  const { saved, writes } = await editor(t);
  assert.equal(document.querySelector('#config-ai-title').textContent, 'AI 绑定');
  assert.equal(save().textContent, '保存 AI 绑定');
  assert.ok(document.body.textContent.includes(legacyNotice));
  assert.equal(field('toolchain_id').selectedOptions[0].textContent, '模型a · 1.2');
  assert.ok(field('toolchain_id').querySelector('[value=off]').disabled);
  assert.match(rows()[0].textContent, /驻留进程 · 默认阈值 0.65 · 默认超时 30000 ms/);
  assert.deepEqual(all('thead th').map(cell => cell.textContent), ['顺序', '启用', 'AI 模型', '决定项', '阈值 (0~1)', '超时 (ms)', '操作']);
  assert.ok(radio('all_pass').checked);
  await click(button('+ 添加模型'));
  await click(button('+ 添加模型'));
  assert.equal(document.body.textContent.includes(legacyNotice), false);
  assert.ok(button('+ 添加模型').disabled);
  assert.deepEqual(all('select').map(s => s.value), ['a', 'b', 'c']);
  assert.match(rows()[1].textContent, /默认阈值 0.50/);
  assert.ok(button('↑', rows()[0]).disabled && button('↓', rows()[2]).disabled);
  await change('decision_threshold_1', '0.7');
  await change('timeout_ms_1', '3456');
  await click(field('is_deciding_1'));
  assert.match(rows()[1].textContent, /仅参考/);
  await click(button('↑', rows()[1]));
  await click(button('↓', rows()[1]));
  assert.equal(field('timeout_ms_2').value, '700000');
  assert.match(document.body.textContent, /共 3 个 · 启用 3 · 决定项 2/);
  await click(field('model_enabled_1'));
  assert.ok(rows()[1].classList.contains('row-disabled'));
  assert.match(document.body.textContent, /共 3 个 · 启用 2 · 决定项 1/);
  await click(radio('any_pass'));
  assert.equal(field('min_pass_count'), null);
  await click(field('enabled'));
  assert.ok(radio('any_pass').checked);
  assert.equal(rows().length, 3);
  await click(save());
  assert.deepEqual(writes, [{ config_id: '12', revision: 'r1', enabled: false, strategy: 'any_pass', min_pass_count: null,
    toolchain_id: 'a', timeout_ms: 700000, decision_threshold: null, models: [
      model('b', { decision_threshold: 0.7, timeout_ms: 3456, is_deciding: false }), model('c', { enabled: false }), ...binding.models] }]);
  assert.deepEqual(saved, [true]);
  await click(button('移除', rows()[1]));
  assert.deepEqual(all('select').map(s => s.value), ['b', 'a']);
  assert.ok(button('+ 添加模型').disabled);
  await click(field('enabled'));
  assert.equal(button('+ 添加模型').disabled, false);
});

test('compact copy has no master, strategy, live-rule or footer explanations', async t => {
  await editor(t, { ...binding, is_legacy_projected: false });
  assert.equal(document.querySelector('label:has([name=enabled])').textContent.trim(), '启用 AI 分析');
  assert.equal(document.querySelector('[role=radiogroup]').textContent.replace(/\s/g, ''), '全部通过才OK任一通过即OK至少N个通过');
  assert.equal(all('p, tfoot, [role=status], [role=alert]').length, 0);
  assert.doesNotMatch(document.body.textContent, /一票否决|不参与|主评分|PLC|留空使用|当前规则|开启后|关闭后|至少一个|决定项模型全部/);
});

test('checking an empty binding seeds usable legacy selectors; switching off never serializes the placeholder', async t => {
  const { writes, saved } = await editor(t, empty);
  assert.equal(rows().length, 0);
  await click(field('enabled'));
  assert.equal(rows().length, 1);
  assert.equal(field('toolchain_id').value, '');
  assert.ok(field('model_enabled_0').checked && field('is_deciding_0').checked);
  assert.ok(save().disabled && rows()[0].classList.contains('row-error'));
  await click(field('enabled'));
  await click(save());
  assert.deepEqual(writes[0], { config_id: '12', revision: 'r1', enabled: false, models: [], strategy: 'all_pass', min_pass_count: null,
    toolchain_id: null, timeout_ms: null, decision_threshold: null });
  await click(field('enabled'));
  await change('toolchain_id', 'b');
  await change('timeout_ms', '1245');
  await change('decision_threshold', '0');
  await click(save());
  assert.deepEqual(writes[1].models, [model('b', { timeout_ms: 1245, decision_threshold: 0 })]);
  assert.deepEqual(saved, [true, true]);
});

test('master off locks strategy, N and Add but preserves and saves a disabled at-least-N draft', async t => {
  const { writes, saved } = await editor(t);
  await click(radio('at_least_n'));
  await change('min_pass_count', '2');
  assert.ok(save().disabled);
  await click(field('enabled'));
  assert.ok(all('input[name=strategy]').every(input => input.disabled));
  assert.ok(field('min_pass_count').disabled && button('+ 添加模型').disabled);
  await click(radio('any_pass'));
  assert.ok(radio('at_least_n').checked);
  assert.equal(field('min_pass_count').value, '2');
  assert.equal(save().disabled, false);
  await click(save());
  assert.deepEqual(writes[0], { config_id: '12', revision: 'r1', enabled: false, strategy: 'at_least_n', min_pass_count: 2,
    models: binding.models, toolchain_id: 'a', decision_threshold: null, timeout_ms: 700000 });
  assert.deepEqual(saved, [true]);
  await click(field('enabled'));
  assert.ok(all('input[name=strategy]').every(input => !input.disabled));
  assert.equal(field('min_pass_count').disabled, false);
  assert.equal(button('+ 添加模型').disabled, false);
  assert.ok(save().disabled);
});

test('an empty seeded row uses the only available toolchain slot', async t => {
  await editor(t, { ...empty, toolchains: [tool('a'), tool('off', { enabled: false }), tool('bad', { default_timeout_ms: null })] });
  await click(field('enabled'));
  assert.equal(field('toolchain_id').value, '');
  assert.ok(button('+ 添加模型').disabled);
  await click(button('+ 添加模型'));
  assert.equal(rows().length, 1);
  await click(button('移除'));
  assert.equal(button('+ 添加模型').disabled, false);
  await click(button('+ 添加模型'));
  assert.equal(field('toolchain_id').value, 'a');
  assert.ok(button('+ 添加模型').disabled);
});

test('default hints keep exact threshold precision, null overrides and an unchanged receipt', async t => {
  const initial = { ...empty, models: [model('a')], toolchain_id: 'a', enabled: true,
    toolchains: [tool('a', { execution_mode: 'oneshot_process', default_decision_threshold: 0.655 })] };
  const { saved, writes } = await editor(t, initial, payload => ok({ ...payload, changed: false }));
  assert.match(rows()[0].textContent, /一次性进程 · 默认阈值 0.655 · 默认超时 30000 ms/);
  await click(save());
  assert.deepEqual(writes[0].models, [model('a')]);
  assert.deepEqual(saved, [false]);
});

test('the model limit is 16 even with unused enabled tools', async t => {
  const toolchains = Array.from({ length: 17 }, (_, i) => tool(`t${i}`));
  await editor(t, { ...empty, toolchains, models: toolchains.slice(0, 15).map(m => model(m.toolchain_id)), toolchain_id: 't0' });
  await click(field('enabled'));
  await click(button('+ 添加模型'));
  assert.equal(rows().length, 16);
  assert.equal(field('toolchain_id_15').value, 't15');
  assert.ok(button('+ 添加模型').disabled);
});

test('duplicate, empty, invalid threshold and changed timeout block save with inline and summary errors, even in disabled drafts', async t => {
  const { writes } = await editor(t);
  await click(button('+ 添加模型'));
  for (const [name, invalid, valid, message] of [
    ['toolchain_id_1', 'a', 'b', /重复/], ['toolchain_id_1', '', 'b', /选择/],
    ['decision_threshold_1', '1.01', '1', /0~1/], ['decision_threshold_1', '-0.1', '', /0~1/],
    ['decision_threshold_1', '1e', '0.2', /0~1/], ['decision_threshold_1', '0x1', '', /0~1/],
    ['timeout_ms_1', '0', '1', /1~600000/], ['timeout_ms_1', '1.2', '', /1~600000/],
    ['timeout_ms_1', '700000', '600000', /1~600000/], ['timeout_ms_1', 'x', '', /1~600000/],
  ]) {
    await change(name, invalid);
    assert.ok(rows()[1].classList.contains('row-error'));
    assert.ok(field(name).classList.contains('invalid'));
    assert.match(rows()[1].textContent, message);
    assert.match(document.querySelector('#cfgValidationSummary').textContent, message);
    assert.ok(save().disabled);
    await change(name, valid);
    assert.equal(save().disabled, false);
  }
  await click(field('enabled'));
  await change('timeout_ms', '700001');
  assert.ok(save().disabled);
  await change('timeout_ms', '700000');
  assert.equal(save().disabled, false);
  await change('toolchain_id', 'c');
  assert.ok(save().disabled);
  assert.deepEqual(writes, []);
});

test('missing, disabled and unusable tools must be repaired on active rows, not discarded when inactive', async t => {
  const { writes } = await editor(t, { ...empty, enabled: true, toolchain_id: 'gone', models: [model('gone'), model('off'), model('bad'), model('a')],
    toolchains: [...legacy.toolchains, tool('bad', { default_timeout_ms: null })] });
  assert.match(field('toolchain_id').selectedOptions[0].textContent, /本地无此工具链/);
  assert.match(field('toolchain_id_1').selectedOptions[0].textContent, /已停用/);
  assert.equal(all('tr.row-error').length, 3);
  assert.ok(save().disabled);
  for (let i = 0; i < 3; i++) await click(field(`model_enabled_${i}`));
  await click(save());
  assert.equal(writes[0].toolchain_id, 'a');
  await click(field('model_enabled_3'));
  assert.ok(save().disabled);
  assert.match(document.querySelector('#cfgValidationSummary').textContent, /启用/);
  await click(field('enabled'));
  assert.equal(save().disabled, false);
});

test('model count and N errors appear beside their controls and in the summary until corrected', async t => {
  await editor(t);
  await click(radio('at_least_n'));
  await click(field('model_enabled_0'));
  const modelError = () => document.querySelector('.config-ai-list-heading small.sub-error');
  const nError = () => field('min_pass_count').closest('label').parentElement.querySelector('small.sub-error');
  const summary = () => document.querySelector('#cfgValidationSummary');
  assert.equal(modelError()?.textContent, '至少启用 1 个模型');
  assert.equal(nError()?.textContent, '至少启用 1 个决定项');
  assert.match(summary().textContent, /至少启用 1 个模型/);
  assert.match(summary().textContent, /至少启用 1 个决定项/);
  await click(field('model_enabled_0'));
  assert.equal(modelError(), null);
  await change('min_pass_count', '2');
  assert.equal(nError()?.textContent, 'N 须为 1~1 的整数');
  assert.match(summary().textContent, /N 须为 1~1 的整数/);
  await change('min_pass_count', '1');
  assert.equal(nError(), null);
  assert.equal(summary(), null);
  assert.equal(save().disabled, false);
});

test('zero deciding notice, active count and strict at-least-N validation follow the enabled rows', async t => {
  const { writes } = await editor(t);
  await click(field('is_deciding_0'));
  assert.ok(document.body.textContent.includes(advisoryNotice));
  for (const strategy of ['all_pass', 'any_pass']) {
    await click(radio(strategy));
    await click(save());
    assert.equal(writes.at(-1).strategy, strategy);
    assert.equal(writes.at(-1).toolchain_id, 'a');
  }
  await click(radio('at_least_n'));
  assert.ok(save().disabled);
  assert.match(document.querySelector('#cfgValidationSummary').textContent, /决定项/);
  await click(button('+ 添加模型'));
  assert.equal(document.body.textContent.includes(advisoryNotice), false);
  for (const n of ['0', '2', '', '1.5', '-1', '17']) {
    await change('min_pass_count', n);
    assert.ok(field('min_pass_count').classList.contains('invalid') && save().disabled);
  }
  await change('min_pass_count', '2');
  await click(field('is_deciding_0'));
  assert.match(document.querySelector('[role=radiogroup]').textContent, /N =\s*\/ 2/);
  await click(save());
  assert.equal(writes[2].min_pass_count, 2);
  assert.equal(writes[2].strategy, 'at_least_n');
  await click(field('model_enabled_1'));
  assert.ok(save().disabled);
  await click(field('enabled'));
  assert.equal(save().disabled, false, 'auto-disabled drafts remain repairable');
  await click(field('enabled'));
  await change('min_pass_count', '17');
  await click(field('enabled'));
  assert.ok(save().disabled);
  await click(field('enabled'));
  await click(radio('all_pass'));
  assert.equal(save().disabled, false);
});

test('only a true legacy snapshot gets a legacy save, with optional threshold delta; reopen and upgrade to multi', async t => {
  const { writes, saved, show, setStatus } = await editor(t, legacy);
  assert.ok(document.body.textContent.includes(legacyNotice));
  await click(save());
  const payload = { config_id: '12', revision: 'r1', enabled: true, toolchain_id: 'a', timeout_ms: 700000 };
  assert.deepEqual(writes[0], payload);
  await change('decision_threshold', '0.8');
  await click(save());
  assert.deepEqual(writes[1], { ...payload, decision_threshold: 0.8 });
  setStatus({ ...legacy, ...writes[1], revision: 'r2' });
  await show(true, 2);
  assert.equal(field('decision_threshold').value, '0.8');
  await click(field('is_deciding_0'));
  await click(save());
  assert.deepEqual(writes[2].models, [model('a', { timeout_ms: 700000, decision_threshold: 0.8, is_deciding: false })]);
  assert.deepEqual(saved, [true, true, true]);
});

test('a legacy save accepts a matching projected multi-AI receipt', async t => {
  const { writes, saved } = await editor(t, legacy, p => ok({ ...binding, ...p, revision: 'r2', changed: false }));
  await click(save());
  assert.equal('models' in writes[0], false);
  assert.deepEqual(saved, [false]);
});

for (const [state, initial, projection] of [
  ['bound', legacy, binding],
  ['empty', { ...legacy, enabled: false, toolchain_id: null, timeout_ms: null }, empty],
]) {
  test(`${state} legacy save requires the explicit projection flag to match the submitted toolchain`, async t => {
    let flag = !projection.is_legacy_projected;
    const { writes, saved, show } = await editor(t, initial, p => ok({ ...projection, ...p,
      revision: 'r2', changed: true, is_legacy_projected: flag }));
    await click(save());
    assert.equal('models' in writes[0], false);
    assert.equal(writes[0].toolchain_id, initial.toolchain_id);
    assert.deepEqual(saved, []);
    assert.equal(document.querySelector('[role=alert]').textContent, '后端未确认此配置的 AI 绑定保存结果。');
    assert.ok(button('核对已保存 AI 绑定') && save().disabled);

    flag = projection.is_legacy_projected;
    await show(true, 2);
    await click(save());
    assert.deepEqual(saved, [true]);
    assert.equal(button('核对已保存 AI 绑定'), undefined);
  });
}

test('a matching projected receipt without the optional projection flag still confirms a legacy save', async t => {
  const { saved } = await editor(t, legacy, p => ok({ ...p, strategy: 'all_pass', min_pass_count: null,
    models: binding.models, decision_threshold: null, revision: 'r2', changed: true }));
  await click(save());
  assert.deepEqual(saved, [true]);
});

for (const [reason, metadata] of [
  ['explicit threshold', { decision_threshold: 0.8 }],
  ['strategy', { ...binding, strategy: 'any_pass' }],
  ['minimum count', { ...binding, strategy: 'at_least_n', min_pass_count: 1 }],
  ['model role', { ...binding, models: [{ ...binding.models[0], is_deciding: false }] }],
  ['model override', { ...binding, models: [{ ...binding.models[0], timeout_ms: 12345 }] }],
  ['additional model', { ...binding, models: [...binding.models, model('b')] }],
]) {
  test(`a contradictory ${reason} in a legacy save receipt requires readback`, async t => {
    const { saved, writes } = await editor(t, legacy, p => ok({ ...p, ...metadata,
      revision: 'r2', changed: true, is_legacy_projected: true }));
    await click(save());
    assert.deepEqual(writes, [{ config_id: '12', revision: 'r1', enabled: true, toolchain_id: 'a', timeout_ms: 700000 }]);
    assert.deepEqual(saved, []);
    assert.equal(document.querySelector('[role=alert]').textContent, '后端未确认此配置的 AI 绑定保存结果。');
    assert.ok(button('核对已保存 AI 绑定') && save().disabled && field('enabled').disabled);
  });
}

test('partial multi keys, invalid rows, oversized arrays, malformed catalog defaults or strategies never downgrade to legacy', async t => {
  const { setStatus, show } = await editor(t, legacy);
  const badRows = [null, { ...model('a'), is_deciding: 1 }, model(' '), model('a', { timeout_ms: undefined }),
    model('a', { timeout_ms: 0 }), model('a', { decision_threshold: undefined }), model('a', { decision_threshold: NaN }),
    model('a', { decision_threshold: 1.1 }), model('a', { enabled: 'true' }), model('a', { extra: true })];
  const invalid = [{ ...legacy, models: [] }, { ...legacy, strategy: 'all_pass' }, { ...legacy, min_pass_count: null },
    { ...binding, models: null }, { ...binding, models: [model('a'), model('a')] },
    { ...binding, models: Array.from({ length: 17 }, (_, i) => model(`tc${i}`)) },
    ...badRows.map(row => ({ ...binding, models: [row] })), { ...binding, strategy: 'other' },
    { ...binding, min_pass_count: 1 }, { ...binding, toolchains: [tool('a', { default_decision_threshold: '0.5' })] },
    ...[0, null, 1.1, 17, 2].map(min_pass_count => ({ ...binding, strategy: 'at_least_n', min_pass_count }))];
  for (const [index, value] of invalid.entries()) {
    setStatus(value);
    await show(true, index + 2);
    assert.match(document.body.textContent, /后端未返回此配置的 AI 绑定。/, JSON.stringify(value));
    assert.equal(field('enabled'), null);
    assert.ok(save().disabled);
  }
});

test('hardware lock disables all controls; duplicate submits, rejected saves, stale and uncertain readback retain the draft', async t => {
  let finish;
  const { writes, saved, show, setStatus, closed } = await editor(t, binding, () => new Promise(resolve => { finish = resolve; }));
  const locked = () => assert.ok(all('input, select, tbody button').every(control => control.disabled) && button('+ 添加模型').disabled && save().disabled);
  await click(button('+ 添加模型'));
  await change('timeout_ms_1', '5432');
  await show(false);
  locked();
  assert.match(document.body.textContent, /录音或 PLC/);
  await show();
  await act(async () => {
    const form = document.querySelector('form');
    for (let i = 0; i < 2; i++) form.dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true }));
  });
  locked();
  assert.equal(writes.length, 1);
  await act(async () => finish(failure('INVALID_ARGUMENT')));
  assert.match(document.body.textContent, /错误 INVALID_ARGUMENT/);
  assert.equal(field('timeout_ms_1').value, '5432');
  await click(save());
  await act(async () => finish(failure('STALE_CONFIG')));
  locked();
  setStatus({ ...binding, models: null });
  await click(button('重新读取 AI 绑定'));
  assert.equal(field('timeout_ms_1').value, '5432');
  locked();
  setStatus({ ...binding, revision: 'new' });
  await click(button('重新读取 AI 绑定'));
  assert.equal(rows().length, 1);
  await click(save());
  assert.equal(writes[2].revision, 'new');
  await act(async () => finish(failure('COMMIT_UNCERTAIN')));
  locked();
  await click(button('核对已保存 AI 绑定'));
  locked();
  await click(button('完成'));
  assert.deepEqual(closed, [[false, true]]);
  assert.deepEqual(saved, []);
});

test('an incomplete or mismatched multi receipt never confirms the save, even if legacy mirrors match', async t => {
  const mutations = [p => ({ ...p, models: null }), p => ({ ...p, strategy: 'any_pass' }), p => ({ ...p, timeout_ms: 20 }),
    p => ({ ...p, decision_threshold: undefined }), p => ({ ...p, models: p.models.toReversed() }),
    p => ({ ...p, models: [p.models[0], model('b', { is_deciding: false })] }),
    p => ({ ...p, models: [p.models[0], model('b', { timeout_ms: 10 })] }), () => legacy];
  const { saved, show } = await editor(t, binding, p => receipt(mutations.shift()(p)));
  for (let i = 1; mutations.length; i++) {
    await show(true, i);
    await click(button('+ 添加模型'));
    await click(save());
    assert.equal(field('toolchain_id_1').value, 'b');
    if (i === 1) assert.match(document.body.textContent, /后端未返回此配置的 AI 绑定。/);
    assert.ok(button('核对已保存 AI 绑定') && save().disabled);
    assert.deepEqual(saved, []);
  }
});

function outcome(order, score, deciding = true, status = 'success') {
  return { order, toolchain_id: `t${order}`, display_name: `电机轴承模型${order}`, is_deciding: deciding, status, score,
    threshold: ['success', 'missing_score'].includes(status) ? 0.6 : null, passed: score === null ? null : score >= 0.6,
    ai_label: score === null ? null : '原始标签', error_message: score === null ? '运行失败' : null, duration_ms: 182, is_headline: false };
}
function summary(models, headline, strategy = 'all_pass') {
  const deciding = models.filter(m => m.is_deciding);
  return { ai_models: models.map((m, i) => ({ ...m, is_headline: i === headline })), ai_strategy: { strategy,
    min_pass_count: strategy === 'at_least_n' ? 2 : null, deciding_count: deciding.length,
    deciding_passed_count: deciding.filter(m => m.passed).length, advisory_count: models.length - deciding.length,
    headline_toolchain_id: models[headline]?.toolchain_id ?? null } };
}
async function history(t, ...summaries) {
  const entries = summaries.map((extra, i) => ({ run_id: `run${i}`, config_id: '12', state: 'SUCCEEDED', accepted_at: '2026-01-01',
    summary_payload: { rows: [{ item_key: 'ai', actual_value: 0.486, status: 'NG', current_display: '1.2 A' }], ...extra } }));
  const render = mount(t, { invoke: async method => {
    assert.equal(method, 'runs.history');
    return { available: true, entries };
  } });
  await render(h(DevelopRunHistory, { configIds: ['12'], supported: true, available: true }));
  const tables = all('table[aria-label="检测结果明细"]');
  assert.equal(tables.length, summaries.length);
  return tables;
}
const cells = row => [...row.cells].map(cell => cell.textContent);
const multi = summary([outcome(0, 0.862), outcome(1, 0.48), outcome(2, 0.31, false)], 1);

test('history preserves legacy AI cells; a single new advisory or fault stays one AI 分析 row with details', async t => {
  const [legacy, advisory, fault] = await history(t, {}, summary([outcome(0, 0.81, false)], 0), summary([outcome(0, null, true, 'timeout')], null));
  assert.equal(all('.develop-run-ai-strip').length, 0);
  assert.deepEqual(cells(legacy.rows[3]), ['AI 分析', '0.49', '1.20 A', 'NG']);
  assert.deepEqual(cells(advisory.rows[3]), ['AI 分析', '0.810', '-', 'OK·参考']);
  assert.match(advisory.rows[3].title, /电机轴承模型0.*仅参考.*全部通过才 OK.*0.6.*原始标签.*182 ms.*主评分/);
  assert.deepEqual(cells(fault.rows[3]), ['AI 分析', '超时', '-', '异常/NG']);
  assert.match(fault.rows[3].title, /运行失败/);
  assert.equal(fault.rows.length, legacy.rows.length);
});

test('three compact rows replace the aggregate in the same table, with headline, roles, tooltips and verdict tones', async t => {
  const [table] = await history(t, multi);
  assert.ok(table.classList.contains('has-multi-ai'));
  assert.equal(table.rows.length, 8);
  assert.equal(all('.develop-run-measurements > *').length, 2);
  assert.match(table.previousElementSibling.textContent, /策略：全部通过才 OK.*PLC 主评分：0.480/);
  const ai = [...table.rows].slice(3, 6);
  assert.deepEqual(ai.map(cells), [
    ['AI · 电机轴承模型0决定项', '0.862', '-', 'OK'], ['AI · 电机轴承模型1决定项', '0.480', '-', 'NG'],
    ['AI · 电机轴承模型2仅参考', '0.310', '-', 'NG·参考']]);
  assert.ok(ai[0].cells[3].classList.contains('pass') && ai[1].cells[3].classList.contains('fail'));
  assert.ok(ai[2].cells[3].classList.contains('advisory'));
  assert.match(ai[1].title, /电机轴承模型1.*决定项.*全部通过才 OK.*阈值.*0.6.*原始标签.*182 ms.*\(主评分\)/);
  assert.doesNotMatch(ai[0].title, /主评分/);
});

test('history distinguishes timeout, missing score and process/protocol faults without inventing a PLC score', async t => {
  const [fault, advisory] = await history(t, summary([outcome(0, null, true, 'timeout'), outcome(1, null, true, 'missing_score'),
    outcome(2, null, false, 'process_error')], null, 'at_least_n'),
    summary([outcome(0, null, false, 'protocol_error'), outcome(1, 0.9, false)], 0, 'any_pass'));
  assert.match(fault.previousElementSibling.textContent, /至少 2 个通过.*PLC 主评分：-/);
  assert.match(advisory.previousElementSibling.textContent, /任一通过即 OK.*PLC 主评分：-/);
  assert.match(advisory.rows[3].title, /主评分/);
  assert.deepEqual([3, 4, 5].map(i => cells(fault.rows[i]).slice(1)), [['超时', '-', '异常/NG'], ['缺分', '-', '异常/NG'], ['异常', '-', '异常·参考']]);
  assert.ok(fault.rows[3].cells[1].classList.contains('fail') && fault.rows[3].cells[3].classList.contains('fail'));
});

test('malformed or oversized history metadata is ignored as a unit; sixteen valid models are accepted', async t => {
  const many = n => summary(Array.from({ length: n }, (_, i) => outcome(i, 0.8)), 0);
  const invalid = [{ ai_models: [] }, many(17), { ...multi, ai_models: null }, { ...multi, ai_strategy: null },
    ...[{ score: Infinity }, { score: -1 }, { threshold: 2 }, { duration_ms: -1 }, { status: 'other' }, { order: 3 },
      { display_name: '界'.repeat(1400) }, { passed: false }, { is_deciding: 'no' }, { ai_label: {} }, { is_headline: true }]
      .map(change => ({ ...multi, ai_models: [{ ...multi.ai_models[0], ...change }, ...multi.ai_models.slice(1)] })),
    ...[{ strategy: 'bogus' }, { min_pass_count: 1 }, { deciding_count: 1 }, { headline_toolchain_id: 't0' }]
      .map(change => ({ ...multi, ai_strategy: { ...multi.ai_strategy, ...change } }))];
  const [valid, ...fallback] = await history(t, many(16), ...invalid);
  assert.equal(valid.rows.length, 21);
  for (const table of fallback) {
    assert.equal(table.previousElementSibling, null);
    assert.deepEqual(cells(table.rows[3]), ['AI 分析', '0.49', '1.20 A', 'NG']);
  }
});
