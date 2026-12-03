const assert = require('node:assert/strict');
const { readFileSync, realpathSync } = require('node:fs');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { JSDOM, VirtualConsole } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));

let server, ChannelMetricsDialog;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ ChannelMetricsDialog } = await server.ssrLoadModule('/src/ChannelMetricsDialog.tsx'));
});
after(async () => { await server?.close(); });

const makeLimits = () => Object.fromEntries(['spl', 'spl_average', 'loudness', 'loudness_average'].flatMap(prefix => {
  const [lower, upper] = prefix.startsWith('spl') ? [40, 85] : [0, 60];
  return [[`${prefix}_lower_enabled`, false], [`${prefix}_lower_limit`, lower],
    [`${prefix}_upper_enabled`, false], [`${prefix}_upper_limit`, upper]];
}));
const defaults = () => ({ enabled: true, duration_sec: 1.2, start_offset_min_sec: 0.4, start_offset_max_sec: 0.6,
  aggregation_mode: 'max_of_segments', segment3_limits: makeLimits(), segment4_limits: makeLimits() });
const configId = '7';
const channel = (steady = defaults(), settings = {}, revision = 'rev-1') => ({
  channel_index: 1, recording: true, revision, fft_golden_mode: 'off', oct_golden_mode: 'off', has_golden_sample: false,
  settings: { ...makeLimits(), spl_weighting: 'A', spl_time_constant: 0.125, loudness_unit: 'sone',
    stft_nfft: 1024, stft_overlap: 0.5, stft_color_scale_enabled: false, stft_color_scale_min_db: -120, stft_color_scale_max_db: 0,
    stft_score_enabled: false, stft_score_summary_mode: 'min', stft_score_percentile: 10,
    stft_score_loudness_reference_sone: 10, stft_score_modulation_reference: 0.2,
    fft_nfft: 1024, fft_weighting: 'A', fft_x_axis_scale: 'linear', oct_weighting: 'A', fft_band_limits: [], oct_band_limits: [],
    steady_segment_config: steady, ...settings },
});
const status = current => ({ ok: true, value: { config_id: configId, channels: [current] } });
const updated = current => ({ ok: true, value: { config_id: configId, changed: true, channel: current } });
const error = (code, message) => ({ ok: false, error: { code, message, requestMayHaveBeenSent: false } });
const write = (settings, revision = 'rev-1') => ({ config_id: configId, channel_index: 1, revision, settings });
const readMethod = 'config.channel_metrics_status';
const saveMethod = 'config.update_channel_metrics';
function fixture(current, save = () => assert.fail('Unexpected save')) {
  return (method, params) => {
    if (method === readMethod) {
      assert.deepEqual(params, { config_id: configId });
      return status(current);
    }
    assert.equal(method, saveMethod);
    return save(params);
  };
}

async function mount(invokeChannelMetrics, run) {
  const virtualConsole = new VirtualConsole();
  const { window } = new JSDOM('<div id="root"></div>', { url: 'http://localhost/', pretendToBeVisual: true, virtualConsole });
  const { document } = window;
  const globals = { window, document, navigator: window.navigator, Node: window.Node, HTMLElement: window.HTMLElement,
    requestAnimationFrame: window.requestAnimationFrame.bind(window), cancelAnimationFrame: window.cancelAnimationFrame.bind(window),
    IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, writable: true, configurable: true });
  window.backend = { invokeChannelMetrics };
  // React detects native input-event support when loading react-dom/client.
  const { createRoot } = require(realpathSync.native(require.resolve('react-dom/client')));
  const root = createRoot(document.querySelector('#root'));
  const saved = [];
  try {
    await act(async () => root.render(h(ChannelMetricsDialog, { configId, canEdit: true, onClose: () => {}, onSaved: changed => saved.push(changed) })));
    await run(document.querySelector('[role="dialog"]'), saved);
  } finally {
    await act(async () => root.unmount());
    window.close();
    for (const key of Object.keys(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
}

const enableLabel = '启用 4 段平稳段计算（自动识别第 3、4 段）';
const modeLabel = '第 3、4 段汇总与判定方式';
const duration = '平稳段时长（秒）';
const offsetMin = '起始偏移下限（秒）';
const offsetMax = '起始偏移上限（秒）';
const maxScope = '取第 3、4 段平稳段较大值';
const averageScope = '第 3、4 段平稳段合并平均';
const offScope = '全分析窗口（已关闭平稳段开关）';
const click = element => act(async () => element.click());
const field = (dialog, label) => {
  const found = [...dialog.querySelectorAll('label')].find(node => [...node.childNodes]
    .filter(child => child.nodeType === 3).map(child => child.textContent).join('').trim() === label);
  assert.ok(found, `Missing label: ${label}`);
  return found.querySelector('input, select');
};
const button = (dialog, text) => {
  const found = [...dialog.querySelectorAll('button')].find(node => node.textContent.trim() === text);
  assert.ok(found, `Missing button: ${text}`);
  return found;
};
const tab = (dialog, number) => {
  const found = [...dialog.querySelectorAll('[role="tab"]')].find(node => node.textContent.startsWith(`第 ${number} 段独立限值`));
  assert.ok(found, `Missing segment ${number} tab`);
  return found;
};
const type = (dialog, label, text) => act(async () => {
  const input = field(dialog, label);
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), 'value').set.call(input, text);
  input.dispatchEvent(new window.Event(input.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
});
const scope = (dialog, text) => assert.equal(dialog.querySelector('.channel-metrics-scope strong')?.textContent, text);
const alert = dialog => dialog.querySelector('.error-banner');
const submit = dialog => dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true }));

test('defaults and mode captions retain the channel controls and patch only the edited setting', async () => {
  const steady = defaults();
  const next = { ...steady, aggregation_mode: 'combined_average' };
  const writes = [];
  await mount(fixture(channel(steady), params => { writes.push(params); return updated(channel(next)); }), async (dialog, saved) => {
    assert.match(dialog.textContent, /4 段平稳段计算（声压级 & 响度）/);
    assert.match(dialog.textContent, /直接判 NG/);
    assert.doesNotMatch(dialog.textContent, /Highlight Changes|Change Manifest|Before|After/);
    for (const region of ['物理通道', 'STFT 参数', 'FFT', '倍频程', '取消']) assert.ok(dialog.textContent.includes(region));
    assert.doesNotMatch(dialog.textContent, /STFT 评分/);
    assert.equal(field(dialog, enableLabel).checked, true);
    assert.deepEqual([duration, offsetMin, offsetMax].map(label => field(dialog, label).value), ['1.2', '0.4', '0.6']);
    assert.equal(field(dialog, modeLabel).value, 'max_of_segments');
    scope(dialog, maxScope);
    const grids = [...dialog.querySelectorAll('.channel-metrics-acoustic')];
    const limits = grids.find(grid => grid.textContent.includes('SPL 下限'));
    assert.equal(limits.querySelectorAll('fieldset').length, 4);
    const style = dialog.ownerDocument.createElement('style');
    style.textContent = readFileSync(path.resolve(__dirname, '../src/styles.css'), 'utf8');
    dialog.ownerDocument.head.append(style);
    assert.match(window.getComputedStyle(limits).gridTemplateColumns, /repeat\(2,/);
    assert.equal(dialog.querySelector('[role="tablist"]'), null);
    assert.equal(button(dialog, '保存').disabled, true);
    await type(dialog, modeLabel, 'combined_average');
    scope(dialog, averageScope);
    assert.equal(field(dialog, 'SPL 上限（dB SPL）').value, '85');
    await click(button(dialog, '撤销本通道修改'));
    scope(dialog, maxScope);
    assert.equal(button(dialog, '保存').disabled, true);
    await type(dialog, modeLabel, 'combined_average');
    await click(button(dialog, '保存'));
    assert.deepEqual(writes, [write({ steady_segment_config: { aggregation_mode: 'combined_average' } })]);
    assert.deepEqual(saved, [true]);
  });
});

test('separate tabs count enabled bounds, copy the draft and save independently diffed limits', async () => {
  const steady = defaults();
  Object.assign(steady.segment3_limits, { spl_upper_enabled: true, spl_upper_limit: 72 });
  Object.assign(steady.segment4_limits, { spl_upper_enabled: true, spl_upper_limit: 65, spl_average_upper_enabled: true });
  const writes = [];
  const next = { ...steady, aggregation_mode: 'separate_segments',
    segment3_limits: { ...steady.segment3_limits, spl_upper_limit: 71 },
    segment4_limits: { ...steady.segment3_limits, spl_upper_limit: 70 } };
  await mount(fixture(channel(steady), params => { writes.push(params); return updated(channel(next)); }), async (dialog, saved) => {
    await type(dialog, modeLabel, 'separate_segments');
    assert.equal(field(dialog, modeLabel).selectedOptions[0].textContent, '第 3、4 段分别判定（独立上下限）');
    scope(dialog, '第 3 段独立上下限');
    assert.equal(tab(dialog, 3).getAttribute('aria-selected'), 'true');
    const count = (number, count) => assert.equal(tab(dialog, number).querySelector('.seg-count-pill').textContent, `已启 ${count} 项`);
    count(3, 1);
    count(4, 2);
    await type(dialog, 'SPL 上限（dB SPL）', '71');
    await act(async () => tab(dialog, 3).dispatchEvent(new window.KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true })));
    assert.equal(dialog.ownerDocument.activeElement, tab(dialog, 4));
    scope(dialog, '第 4 段独立上下限');
    assert.equal(field(dialog, 'SPL 上限（dB SPL）').value, '65');
    assert.equal(field(dialog, '启用 Leq 上限').checked, true);
    await click(button(dialog, '复制第 3 段限值到第 4 段'));
    scope(dialog, '第 4 段独立上下限');
    assert.equal(field(dialog, 'SPL 上限（dB SPL）').value, '71');
    assert.equal(field(dialog, '启用 Leq 上限').checked, false);
    count(4, 1);
    assert.match(dialog.textContent, /已将第 3 段限值复制到第 4 段（尚未保存）/);
    await type(dialog, 'SPL 上限（dB SPL）', '70');
    assert.doesNotMatch(dialog.textContent, /已将第 3 段限值复制到第 4 段/);
    await click(tab(dialog, 3));
    assert.equal(field(dialog, 'SPL 上限（dB SPL）').value, '71');
    await click(button(dialog, '保存'));
    assert.deepEqual(writes, [write({ steady_segment_config: { aggregation_mode: 'separate_segments',
      segment3_limits: { spl_upper_limit: 71 }, segment4_limits: { spl_upper_limit: 70, spl_average_upper_enabled: false } } })]);
    assert.deepEqual(saved, [true]);
  });
});

test('toggle off disables the steady controls and sends only enabled=false even after unsaved steady edits', async () => {
  const steady = { ...defaults(), duration_sec: 2, start_offset_min_sec: 0.5, start_offset_max_sec: 0.9,
    aggregation_mode: 'separate_segments', segment4_limits: { ...makeLimits(), spl_upper_enabled: true, spl_upper_limit: 67 } };
  const writes = [];
  await mount(fixture(channel(steady), params => { writes.push(params); return updated(channel({ ...steady, enabled: false })); }), async (dialog, saved) => {
    await click(tab(dialog, 4));
    await type(dialog, 'SPL 上限（dB SPL）', '69');
    await type(dialog, offsetMax, '1.3');
    await type(dialog, duration, '0.1');
    assert.equal(button(dialog, '保存').disabled, true);
    await click(field(dialog, enableLabel));
    scope(dialog, offScope);
    assert.equal(dialog.querySelector('[role="tablist"]'), null);
    for (const name of [duration, offsetMin, offsetMax, modeLabel]) assert.equal(field(dialog, name).disabled, true);
    assert.deepEqual([duration, offsetMin, offsetMax].map(label => field(dialog, label).value), ['2', '0.5', '0.9']);
    assert.equal(alert(dialog), null);
    assert.equal(field(dialog, 'SPL 上限（dB SPL）').value, '85');
    assert.equal(field(dialog, 'SPL 上限（dB SPL）').matches(':disabled'), false);
    await click(field(dialog, enableLabel));
    assert.equal(field(dialog, offsetMax).value, '1.3');
    assert.equal(field(dialog, modeLabel).value, 'separate_segments');
    await click(tab(dialog, 4));
    assert.equal(field(dialog, 'SPL 上限（dB SPL）').value, '69');
    await click(field(dialog, enableLabel));
    await click(button(dialog, '保存'));
    assert.deepEqual(writes, [write({ steady_segment_config: { enabled: false } })]);
    assert.deepEqual(saved, [true]);
  });
});

test('geometry, both segment limit sets, and single-set bounds validate live and recover', async () => {
  const steady = { ...defaults(), aggregation_mode: 'separate_segments' };
  steady.segment3_limits.spl_lower_enabled = steady.segment3_limits.spl_upper_enabled = true;
  steady.segment4_limits.loudness_average_lower_enabled = steady.segment4_limits.loudness_average_upper_enabled = true;
  await mount(fixture(channel(steady, { loudness_unit: 'phon', spl_lower_enabled: true, spl_upper_enabled: true })), async dialog => {
    async function invalid(label, bad, good, message) {
      await type(dialog, label, bad);
      assert.equal(field(dialog, label).classList.contains('invalid'), true, `${label}: ${bad}`);
      assert.equal(field(dialog, label).getAttribute('aria-invalid'), 'true');
      assert.match(alert(dialog).textContent, message);
      assert.equal(button(dialog, '保存').disabled, true);
      await type(dialog, label, good);
      assert.equal(field(dialog, label).classList.contains('invalid'), false);
      assert.equal(alert(dialog), null);
      assert.equal(button(dialog, '保存').disabled, false);
    }
    await invalid(duration, '0.1', '0.2', /0\.2–10\.0/);
    await invalid(duration, '10.01', '10', /0\.2–10\.0/);
    await invalid(offsetMin, '-0.1', '0', /0\.0–5\.0/);
    await invalid(offsetMax, '5.1', '5', /0\.0–5\.0/);
    await type(dialog, offsetMin, '0.8');
    await invalid(offsetMax, '0.7', '0.8', /起始偏移.*下限/);
    await invalid('SPL 上限（dB SPL）', '40', '41', /第 3 段.*SPL 下限须小于上限/);
    await click(tab(dialog, 4));
    await invalid('平均响度 上限（phon）', '999999', '80', /第 4 段.*phon 限值超出可换算范围/);
    await invalid('响度 下限（phon）', '-1', '0', /第 4 段.*有限非负数/);
    await invalid('平均响度 下限（phon）', '81', '10', /第 4 段.*平均响度 下限须小于上限/);
    await type(dialog, modeLabel, 'max_of_segments');
    await invalid('SPL 下限（dB SPL）', '86', '39', /SPL 下限须小于上限/);
  });
});

test('a legacy invalid loudness unit does not block either channel and can be repaired', async () => {
  for (const unit of ['sone', 'phon']) {
    const legacy = channel(defaults(), { loudness_unit: 'dB' });
    // A missing or SQL NULL column is normally projected as defaults; older replies may omit the key.
    if (unit === 'phon') delete legacy.settings.steady_segment_config;
    const healthy = { ...channel(defaults(), { loudness_unit: 'phon' }), channel_index: 3 };
    const steadyEdit = unit === 'sone' ? { duration_sec: 2 } : null;
    const writes = [];
    await mount((method, params) => {
      if (method === readMethod) return { ok: true, value: { config_id: configId, channels: [legacy, healthy] } };
      assert.equal(method, saveMethod);
      writes.push(params);
      return updated(channel({ ...defaults(), ...steadyEdit }, { loudness_unit: unit, loudness_upper_limit: 64 }));
    }, async (dialog, saved) => {
      assert.equal(alert(dialog)?.textContent, undefined);
      const selector = field(dialog, '物理通道');
      assert.deepEqual([...selector.options].map(option => option.value), ['1', '3']);
      assert.equal(selector.value, '1');
      assert.equal(field(dialog, '响度单位').value, '');
      await type(dialog, '物理通道', '3');
      assert.equal(selector.value, '3');
      assert.equal(field(dialog, '响度单位').value, 'phon');
      await type(dialog, '物理通道', '1');
      assert.equal(field(dialog, '响度单位').selectedOptions[0].textContent, '请选择');
      await type(dialog, 'SPL 计权', 'C');
      assert.equal(button(dialog, '保存').disabled, false, 'unrelated edits do not require a unit');
      await click(button(dialog, '撤销本通道修改'));
      if (steadyEdit) {
        await type(dialog, duration, '2');
        assert.match(alert(dialog)?.textContent ?? '', /请选择响度单位/);
        assert.equal(button(dialog, '保存').disabled, true);
        await act(async () => submit(dialog));
        await click(button(dialog, '撤销本通道修改'));
      }
      assert.equal(field(dialog, '启用 响度 上限').checked, false);
      await type(dialog, '响度 上限', '64');
      assert.match(alert(dialog)?.textContent ?? '', /请选择响度单位/);
      assert.equal(button(dialog, '保存').disabled, true);
      await act(async () => submit(dialog));
      assert.deepEqual(writes, []);
      if (steadyEdit) await type(dialog, duration, '2');
      await type(dialog, '响度单位', unit);
      assert.equal(alert(dialog), null);
      assert.equal(button(dialog, '保存').disabled, false);
      await click(button(dialog, '保存'));
      const expected = { loudness_unit: unit, loudness_upper_limit: 64 };
      if (steadyEdit) expected.steady_segment_config = steadyEdit;
      assert.deepEqual(writes, [write(expected)]);
      assert.deepEqual(saved, [true]);
    });
  }
});

test('independent acoustic field errors stay visible until each field is fixed', async () => {
  await mount(fixture(channel()), async dialog => {
    const upper = 'SPL 上限（dB SPL）';
    const assertFieldError = (label, message) => {
      const input = field(dialog, label);
      assert.equal(input.classList.contains('invalid'), Boolean(message), label);
      if (message) {
        assert.equal(input.getAttribute('aria-invalid'), 'true');
        const feedback = dialog.ownerDocument.getElementById(input.getAttribute('aria-describedby'));
        assert.ok(feedback?.classList.contains('channel-metric-field-error'));
        assert.match(feedback.textContent, message);
      } else {
        assert.equal(input.hasAttribute('aria-describedby'), false);
      }
    };
    const durationError = /0\.2–10\.0/;
    const upperError = /声压级限值须为有限数值/;
    await type(dialog, duration, '12');
    await type(dialog, upper, '');
    assertFieldError(duration, durationError);
    assertFieldError(upper, upperError);
    assert.equal(button(dialog, '保存').disabled, true);
    await type(dialog, duration, '2');
    assertFieldError(duration, null);
    assertFieldError(upper, upperError);
    assert.equal(button(dialog, '保存').disabled, true);
    await type(dialog, duration, '12');
    await type(dialog, upper, '84');
    assertFieldError(duration, durationError);
    assertFieldError(upper, null);
    assert.equal(button(dialog, '保存').disabled, true);
    const hop = 'STFT 步长（hop）';
    const hopError = /STFT 步长须为 64–1024 之间的整数/;
    await type(dialog, hop, '32');
    assertFieldError(duration, durationError);
    assertFieldError(hop, hopError);
    await type(dialog, duration, '2');
    assertFieldError(duration, null);
    assertFieldError(hop, hopError);
    assert.equal(button(dialog, '保存').disabled, true);
    await type(dialog, hop, '512');
    assertFieldError(hop, null);
    assert.equal(alert(dialog), null);
    assert.equal(button(dialog, '保存').disabled, false);
  });
});

test('an invalid FFT curve blocks Save and explains why in the sticky footer', async () => {
  await mount(fixture(channel()), async dialog => {
    const footer = dialog.querySelector('.modal-actions.channel-metrics-actions');
    const feedback = () => footer.querySelector('.hardware-warning[role="status"]');
    await type(dialog, 'FFT 计权', 'C');
    assert.equal(button(footer, '保存').disabled, false);
    await click(button(dialog, '添加 FFT 下限曲线'));
    assert.equal(button(footer, '保存').disabled, true);
    assert.match(feedback()?.textContent ?? '', /FFT 每条曲线须包含至少两个不同的正频率/);
    await click(button(dialog, '删除曲线'));
    assert.equal(feedback(), null);
    assert.equal(button(footer, '保存').disabled, false);
  });
});

test('unit-only changes revalidate hidden segment bounds even while disabled', async () => {
  const steady = { ...defaults(), enabled: false };
  steady.segment4_limits.loudness_average_upper_limit = 999999;
  const writes = [];
  await mount(fixture(channel(steady), params => { writes.push(params); return updated(channel(steady, { spl_weighting: 'C' })); }), async (dialog, saved) => {
    scope(dialog, offScope);
    assert.equal(alert(dialog), null);
    await type(dialog, '响度单位', 'phon');
    assert.match(alert(dialog).textContent, /第 4 段.*phon 限值超出可换算范围/);
    assert.equal(button(dialog, '保存').disabled, true);
    await act(async () => submit(dialog));
    assert.deepEqual(writes, []);
    await type(dialog, '响度单位', 'sone');
    assert.equal(alert(dialog), null);
    await type(dialog, 'SPL 计权', 'C');
    await click(button(dialog, '保存'));
    assert.deepEqual(writes, [write({ spl_weighting: 'C' })]);
    assert.deepEqual(saved, [true]);
  });
  const valid = defaults();
  await mount(fixture(channel(valid), params => {
    assert.deepEqual(params, write({ loudness_unit: 'phon' }));
    return updated(channel(valid, { loudness_unit: 'phon' }));
  }), async (dialog, saved) => {
    await type(dialog, '响度单位', 'phon');
    await click(button(dialog, '保存'));
    assert.deepEqual(saved, [true]);
  });
});

test('pending read and save states disable controls and guard even same-tick submits', async () => {
  const reading = Promise.withResolvers();
  const saving = Promise.withResolvers();
  const writes = [];
  await mount((method, params) => {
    if (method === readMethod) return reading.promise;
    assert.equal(method, saveMethod);
    writes.push(params);
    return saving.promise;
  }, async (dialog, saved) => {
    assert.match(dialog.querySelector('[role="status"]').textContent, /正在读取声学参数…/);
    assert.equal(button(dialog, '保存').disabled, true);
    await act(async () => { submit(dialog); reading.resolve(status(channel())); });
    assert.deepEqual(writes, []);
    await type(dialog, duration, '1.5');
    await act(async () => { submit(dialog); submit(dialog); });
    assert.equal(button(dialog, '正在保存…').disabled, true);
    assert.equal(field(dialog, enableLabel).matches(':disabled'), true);
    assert.equal(field(dialog, 'FFT 点数').matches(':disabled'), true);
    await act(async () => submit(dialog));
    assert.deepEqual(writes, [write({ steady_segment_config: { duration_sec: 1.5 } })]);
    await act(async () => saving.resolve(updated(channel({ ...defaults(), duration_sec: 1.5 }))));
    assert.deepEqual(saved, [true]);
  });
});

test('failed read and stale save let the user refetch a fresh revision and retry', async () => {
  let reads = 0;
  const writes = [];
  await mount((method, params) => {
    if (method === readMethod) {
      reads++;
      return reads === 1 ? error('BACKEND_UNAVAILABLE', '读取超时')
        : status(channel(defaults(), {}, `rev-${reads}`));
    }
    assert.equal(method, saveMethod);
    writes.push(params);
    return writes.length === 1 ? error('STALE_CONFIG', '配置已更改') : updated(channel({ ...defaults(), duration_sec: 2 }));
  }, async (dialog, saved) => {
    assert.equal(alert(dialog).textContent, '读取超时');
    assert.equal(button(dialog, '保存').disabled, true);
    await click(button(dialog, '重新读取声学参数'));
    assert.equal(alert(dialog), null);
    await type(dialog, duration, '2');
    await click(button(dialog, '保存'));
    assert.equal(alert(dialog).textContent, '配置已更改');
    assert.equal(button(dialog, '保存').disabled, true);
    await click(button(dialog, '重新读取声学参数'));
    assert.equal(field(dialog, duration).value, '1.2');
    await type(dialog, duration, '2');
    await click(button(dialog, '保存'));
    assert.deepEqual(writes, [2, 3].map(n => write({ steady_segment_config: { duration_sec: 2 } }, `rev-${n}`)));
    assert.deepEqual(saved, [true]);
  });
});

test('save errors offer reread or verification according to commit certainty', async () => {
  let reads = 0;
  const writes = [];
  await mount((method, params) => {
    if (method === readMethod) return status(channel(defaults(), {}, `rev-${++reads}`));
    assert.equal(method, saveMethod);
    writes.push(params);
    return writes.length === 1 ? error('BACKEND_UNAVAILABLE', '无法保存声学参数') : error('COMMIT_UNCERTAIN', '无法确认提交');
  }, async (dialog, saved) => {
    await type(dialog, duration, '2');
    await click(button(dialog, '保存'));
    assert.equal(alert(dialog).textContent, '无法保存声学参数');
    await click(button(dialog, '重新读取声学参数'));
    await type(dialog, duration, '2');
    await click(button(dialog, '保存'));
    assert.equal(alert(dialog).textContent, '无法确认提交');
    assert.equal(button(dialog, '保存').disabled, true);
    await click(button(dialog, '核对已保存设置'));
    assert.equal(reads, 3);
    assert.equal(alert(dialog), null);
    assert.deepEqual(writes, [1, 2].map(n => write({ steady_segment_config: { duration_sec: 2 } }, `rev-${n}`)));
    assert.deepEqual(saved, []);
  });
});

test('valid partial stored config resolves omitted values without writing defaults back', async () => {
  const steady = { aggregation_mode: 'separate_segments', segment3_limits: { spl_upper_enabled: true, spl_upper_limit: 79 } };
  await mount(fixture(channel(steady), params => {
    assert.deepEqual(params, write({ steady_segment_config: { segment3_limits: { spl_upper_limit: 75 } } }));
    return updated(channel({ ...defaults(), ...steady, segment3_limits: { ...makeLimits(), ...steady.segment3_limits, spl_upper_limit: 75 } }));
  }), async (dialog, saved) => {
    assert.equal(field(dialog, duration).value, '1.2');
    assert.equal(field(dialog, 'SPL 上限（dB SPL）').value, '79');
    assert.equal(button(dialog, '保存').disabled, true);
    await type(dialog, 'SPL 上限（dB SPL）', '75');
    await click(button(dialog, '保存'));
    assert.deepEqual(saved, [true]);
  });
});

test('malformed non-null config cannot masquerade as defaults or a repairable null', async () => {
  const steady = defaults();
  const malformed = [
    { ...steady, aggregation_mode: 'other' },
    { ...steady, duration_sec: 11 },
    { ...steady, segment3_limits: { spl_upper_limit: '80' } },
    { ...steady, segment4_limits: { ...steady.segment4_limits, unknown: 3 } },
  ];
  for (const value of malformed) {
    await mount(fixture(channel(value)), async dialog => {
      assert.match(alert(dialog).textContent, /后端未返回此配置的声学参数/);
      assert.equal(button(dialog, '保存').disabled, true);
      assert.ok(button(dialog, '重新读取声学参数'));
    });
  }
});

test('unconfirmed steady save offers verification and rejects lost fields outside the diff', async () => {
  const steady = { ...defaults(), duration_sec: 2.3, segment3_limits: { ...makeLimits(), spl_upper_enabled: true, spl_upper_limit: 66 } };
  const persisted = { ...steady, enabled: false };
  let reads = 0;
  await mount((method, params) => {
    if (method === readMethod) return status(++reads === 1 ? channel(steady) : channel(persisted, {}, 'rev-2'));
    assert.equal(method, saveMethod);
    assert.deepEqual(params, write({ steady_segment_config: { enabled: false } }));
    return updated(channel({ ...defaults(), enabled: false }));
  }, async (dialog, saved) => {
    await click(field(dialog, enableLabel));
    await click(button(dialog, '保存'));
    assert.match(alert(dialog).textContent, /未确认/);
    assert.deepEqual(saved, []);
    assert.equal(button(dialog, '保存').disabled, true);
    await click(button(dialog, '核对已保存设置'));
    assert.equal(reads, 2);
    assert.equal(alert(dialog), null);
    assert.equal(field(dialog, duration).value, '2.3');
    scope(dialog, offScope);
    assert.match(dialog.textContent, /以下为当前已保存的声学参数/);
  });
});

test('corrupt null is not silently overwritten; explicit repair is revertible and requires valid settings', async () => {
  const writes = [];
  const stillCorrupt = channel(null, { spl_weighting: 'C' }, 'rev-2');
  await mount(fixture(channel(null), params => {
    writes.push(params);
    return updated(stillCorrupt);
  }), async (dialog, saved) => {
    assert.match(dialog.textContent, /平稳段设置.*损坏/);
    assert.equal(button(dialog, '保存').disabled, true);
    assert.deepEqual(writes, []);
    await type(dialog, 'SPL 计权', 'C');
    await type(dialog, '响度单位', 'phon');
    assert.equal(button(dialog, '保存').disabled, true);
    await type(dialog, '响度单位', 'sone');
    await click(button(dialog, '保存'));
    assert.deepEqual(writes, [write({ spl_weighting: 'C' })]);
    assert.deepEqual(saved, [true]);
  });
  await mount(fixture(stillCorrupt, params => {
    writes.push(params);
    return updated(channel({ ...defaults(), duration_sec: 2 }, { spl_weighting: 'C' }));
  }), async (dialog, saved) => {
    const repair = () => click(button(dialog, '使用默认值修复平稳段设置'));
    await repair();
    assert.equal(field(dialog, duration).value, '1.2');
    assert.equal(button(dialog, '保存').disabled, false);
    await click(button(dialog, '撤销本通道修改'));
    assert.equal(button(dialog, '保存').disabled, true);
    await repair();
    await type(dialog, duration, '');
    assert.equal(button(dialog, '保存').disabled, true);
    await type(dialog, duration, '2');
    await click(button(dialog, '保存'));
    assert.deepEqual(writes[1], write({ steady_segment_config: { ...defaults(), duration_sec: 2 } }, 'rev-2'));
    assert.deepEqual(saved, [true]);
  });
});
