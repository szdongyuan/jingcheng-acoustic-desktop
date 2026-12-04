const { before, after, test } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const React = require('react');
const { JSDOM } = require('jsdom');

let server;
let chart;
let linearTicks, logTicks, formatTickLabel;

before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  chart = await server.ssrLoadModule('/src/AnalysisCharts.tsx');
  ({ linearTicks, logTicks, formatTickLabel } = await server.ssrLoadModule('/src/chartTicks.ts'));
});
after(async () => server?.close());

test('linear ticks choose clean steps for acoustic frequencies and times', () => {
  for (const count of [5, 6]) {
    assert.deepEqual(linearTicks(0, 23700, count), { step: 5000, values: [0, 5000, 10000, 15000, 20000] });
  }
  assert.deepEqual(linearTicks(0, 25600, 6), { step: 5000, values: [0, 5000, 10000, 15000, 20000, 25000] });
  for (const count of [4, 5]) {
    assert.deepEqual(linearTicks(0.0907, 5.98, count), { step: 1, values: [1, 2, 3, 4, 5] });
  }
  assert.deepEqual(linearTicks(0, 3, 4), { step: 1, values: [0, 1, 2, 3] });
});

test('linear ticks choose integer dB labels and prefer a clean step on ties', () => {
  assert.deepEqual(linearTicks(-121, -92.6, 4), { step: 10, values: [-120, -110, -100] });
  assert.deepEqual(linearTicks(-121, -92.6, 5), { step: 5, values: [-120, -115, -110, -105, -100, -95] });
  for (const count of [3, 4]) {
    assert.deepEqual(linearTicks(25, 35, count), { step: 5, values: [25, 30, 35] });
  }
});

test('linear ticks validate ranges, round target counts and normalize floating point boundaries', () => {
  for (const [min, max] of [[NaN, 3], [0, Infinity], [3, 3], [3, 0]]) {
    assert.deepEqual(linearTicks(min, max, 4), { step: 1, values: [] });
  }
  assert.deepEqual(linearTicks(0, 10, 1), { step: 10, values: [0, 10] });
  assert.deepEqual(linearTicks(0, 3, 3.8), { step: 1, values: [0, 1, 2, 3] });
  assert.deepEqual(linearTicks(-0.3, 0.3, 7), { step: 0.1, values: [-0.3, -0.2, -0.1, 0, 0.1, 0.2, 0.3] });
  const min = 0.1 + 0.2;
  const max = 0.7 - Number.EPSILON;
  assert.deepEqual(linearTicks(min, max, 5), { step: 0.1, values: [min, 0.4, 0.5, 0.6, max] });
  assert.deepEqual(linearTicks(0.10001, 0.29999, 3), { step: 0.05, values: [0.15, 0.2, 0.25] });
  assert.deepEqual(linearTicks(0, Number.MIN_VALUE, 6).values, [0, Number.MIN_VALUE]);
});

test('log ticks use decades and clean subdivisions, thinning when space is limited', () => {
  const audible = logTicks(Math.log10(20), Math.log10(20000), 5);
  assert.deepEqual(audible.values, [20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000]);
  assert.deepEqual(audible.logPositions, audible.values.map(Math.log10));
  assert.equal(audible.step, undefined);
  const sparse = logTicks(1, 3, 2);
  assert.deepEqual(sparse, { values: [10, 100, 1000], logPositions: [1, 2, 3] });
  const wide = logTicks(0, 4, 7).values;
  const narrow = logTicks(0, 4, 5).values;
  assert.equal(wide.length, 13);
  assert.ok(narrow.length < wide.length);
  for (const decade of [1, 10, 100, 1000, 10000]) assert.ok(narrow.includes(decade));
});

test('log ticks zoom down to linear values while keeping logarithmic positions', () => {
  for (const [min, max] of [[0, Infinity], [NaN, 4], [2, 2], [3, 1]]) {
    assert.deepEqual(logTicks(min, max, 5), { values: [], logPositions: [] });
  }
  const logMax = Math.log10(1200);
  const ticks = logTicks(Math.log10(1000), logMax, 5);
  const values = [1000, 1050, 1100, 1150, Math.min(1200, 10 ** logMax)];
  assert.deepEqual(ticks, { step: 50, values, logPositions: values.map(Math.log10) });
  assert.deepEqual(ticks.values.map(value => formatTickLabel(value, ticks.step)), ['1k', '1.05k', '1.1k', '1.15k', '1.2k']);
});

test('tick labels honor step precision, compact magnitudes and never print negative zero', () => {
  for (const [value, step, label] of [
    [Infinity, undefined, '—'], [NaN, undefined, '—'], [-0, undefined, '0'], [-1e-10, 5000, '0'],
    [5000, 5000, '5k'], [2500, 500, '2.5k'], [1250, undefined, '1.25k'], [1250, 50, '1.25k'],
    [-1500000, 500000, '-1.5M'], [2000000, undefined, '2M'],
    [1, 1, '1'], [0.1 + 0.2, 0.1, '0.3'], [-120, 10, '-120'], [0.0907, undefined, '0.091'],
    [0.00000125, 1e-8, '1.25e-6'],
  ]) assert.equal(formatTickLabel(value, step), label, `${value} at step ${step}`);
});

test('fine-scale labels distinguish small linear ticks and 24-bit PCM counts', () => {
  const fine = linearTicks(1e-7, 5e-7, 5);
  assert.deepEqual(fine, { values: [1e-7, 2e-7, 3e-7, 4e-7, 5e-7], step: 1e-7 });
  assert.deepEqual(fine.values.map(value => formatTickLabel(value, fine.step)), ['1e-7', '2e-7', '3e-7', '4e-7', '5e-7']);

  const count = 2 ** -23;
  const pcm = linearTicks(-count, 4 * count, 11);
  assert.deepEqual(pcm.values.map(value => formatTickLabel(value, pcm.step)),
    ['-1e-7', '-5e-8', '0', '5e-8', '1e-7', '1.5e-7', '2e-7', '2.5e-7', '3e-7', '3.5e-7', '4e-7', '4.5e-7']);
  assert.equal(formatTickLabel(-3e-8), '-3e-8');
  assert.equal(formatTickLabel(2.5e-7), '2.5e-7');
});

test('fine-scale precision preserves distinct ticks near offsets and below the usual zero threshold', () => {
  for (const [min, max, expected] of [
    [0.00010001, 0.00010005, ['0.00010001', '0.00010002', '0.00010003', '0.00010004', '0.00010005']],
    [0.00100000001, 0.00100000005, ['1.00000001e-3', '1.00000002e-3', '1.00000003e-3', '1.00000004e-3', '1.00000005e-3']],
    [1e-13, 5e-13, ['1e-13', '2e-13', '3e-13', '4e-13', '5e-13']],
    [1000.0000001, 1000.0000005, ['1.0000000001k', '1.0000000002k', '1.0000000003k', '1.0000000004k', '1.0000000005k']],
    [1000000.0000001, 1000000.0000005,
      ['1.0000000000001M', '1.0000000000002M', '1.0000000000003M', '1.0000000000004M', '1.0000000000005M']],
  ]) {
    const { values, step } = linearTicks(min, max, 5);
    assert.deepEqual(values.map(value => formatTickLabel(value, step)), expected);
  }
});

test('compact unit scaling does not merge distinct ticks near floating-point resolution', () => {
  for (const [min, max, suffix] of [
    [1000.0000000000005, 1000.0000000000014, 'k'],
    [1000000.0000000002, 1000000.0000000012, 'M'],
  ]) {
    const { values, step } = linearTicks(min, max, 5);
    assert.ok(values.length >= 5);
    const labels = values.map(value => formatTickLabel(value, step));
    assert.ok(labels.every(label => label.endsWith(suffix)));
    assert.equal(new Set(labels).size, values.length, labels.join(', '));
  }
});

async function renderChart(Component, props, { width = 360, height = 320, charWidth = 6, boxes = [] } = {}) {
  const dom = new JSDOM('<div id="root"></div>', { url: 'http://localhost/' });
  const { window } = dom;
  const globals = { window, document: window.document, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.keys(globals).map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  const labels = [];
  const strokes = [];
  let point;
  let segments;
  const context = {
    clearRect() { labels.length = 0; strokes.length = 0; },
    fillText(text, x, y, maxWidth) { labels.push({ text, x, y, maxWidth, align: this.textAlign, baseline: this.textBaseline }); },
    measureText(text) { return { width: text.length * charWidth }; },
    createLinearGradient: () => ({ addColorStop() {} }),
    beginPath() { segments = []; },
    moveTo(x, y) { point = [x, y]; },
    lineTo(x, y) { const next = [x, y]; segments.push([point, next]); point = next; },
    stroke() { strokes.push({ color: this.strokeStyle, segments }); },
  };
  for (const method of ['setTransform', 'fillRect', 'rect', 'clip', 'save', 'restore', 'translate', 'rotate']) context[method] = () => {};
  window.HTMLCanvasElement.prototype.getBoundingClientRect = () => ({ left: 0, top: 0, width, height });
  window.HTMLCanvasElement.prototype.getContext = () => context;
  const { createRoot } = require('react-dom/client');
  const root = createRoot(window.document.getElementById('root'));
  try {
    await React.act(async () => root.render(React.createElement(Component, props)));
    const canvas = window.document.querySelector('canvas');
    for (const [[left, top], [right, bottom]] of boxes) {
      for (const [type, clientX, clientY] of [['pointerdown', left, top], ['pointermove', right, bottom], ['pointerup', right, bottom]]) {
        const event = new window.MouseEvent(type, { button: 0, clientX, clientY, bubbles: true, cancelable: true });
        Object.defineProperty(event, 'pointerId', { value: 1 });
        await React.act(async () => canvas.dispatchEvent(event));
      }
    }
    return { labels: labels.slice(), segments: color => strokes.filter(stroke => stroke.color === color).flatMap(stroke => stroke.segments) };
  } finally {
    await React.act(async () => root.unmount());
    dom.window.close();
    for (const [name, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  }
}

const texts = labels => labels.map(label => label.text);
const heatmap = { times: [0.0907, 1.562, 3.035, 4.507, 5.98], frequencies: [0, 5925, 11850, 17775, 23700],
  levels: [[-121, -110, -104, -96, -92.6], ...Array.from({ length: 4 }, () => [-114, -109, -102, -94, -98])], levelUnit: 'dB' };

test('spectrogram draws nice independent axes and color levels without a grid', async () => {
  const { labels, segments } = await renderChart(chart.AnalysisHeatmap, heatmap);
  assert.deepEqual(texts(labels.filter(label => label.y === 286)), ['1', '2', '3', '4', '5']);
  assert.deepEqual(texts(labels.filter(label => label.x === 39)), ['0', '5k', '10k', '15k', '20k']);
  const colorLabels = labels.filter(label => label.x === 331);
  assert.deepEqual(texts(colorLabels), ['-120', '-115', '-110', '-105', '-100', '-95']);
  for (const badLabel of ['0.0907', '5.98', '5.9k', '11.8k', '17.8k', '23.7k', '-92.6', '-121']) {
    assert.ok(!texts(labels).includes(badLabel), badLabel);
  }
  assert.deepEqual(segments('#e2e8f0'), []);
  const axis = segments('#94a3b8');
  assert.ok(axis.some(([[x1, y1], [x2, y2]]) => x1 === 45.5 && y1 === 9 && x2 === 45.5 && y2 === 280.5));
  assert.ok(axis.some(([[x1, y1], [x2, y2]]) => x1 === 45.5 && y1 === 280.5 && x2 === 312 && y2 === 280.5));
  assert.equal(axis.filter(([[x1, y1], [x2, y2]]) => x1 === x2 && y1 === 280 && y2 === 284).length, 5);
  assert.equal(axis.filter(([[x1, y1], [x2, y2]]) => x1 === 41 && x2 === 45 && y1 === y2).length, 5);
  assert.deepEqual(axis.filter(([[x1], [x2]]) => x1 === 326 && x2 === 329),
    colorLabels.map(({ y }) => [[326, y], [329, y]]));
});

test('a short fixed color scale keeps exact endpoints ahead of nearby interior ticks', async () => {
  const { labels, segments } = await renderChart(chart.AnalysisHeatmap, { ...heatmap, colorScaleDb: [24.95, 35.05] }, { height: 100 });
  const colorLabels = labels.filter(label => label.x === 331);
  assert.deepEqual(texts(colorLabels), ['24.95', '30', '35.05']);
  assert.ok(colorLabels.every(({ maxWidth }) => maxWidth >= 27 && maxWidth <= 29));
  assert.ok(colorLabels.every(({ y }, i) => i === 0 || colorLabels[i - 1].y - y >= 14));
  assert.deepEqual(segments('#94a3b8').filter(([[x1], [x2]]) => x1 === 326 && x2 === 329),
    colorLabels.map(({ y }) => [[326, y], [329, y]]));
});

test('the right current scale uses nice ticks in the original current units and stays well separated from the dB colorbar', async () => {
  const current = { unit: 'A', points: [{ time: 1, value: 0.0907 }, { time: 5, value: 5.98 }] };
  const { labels, segments } = await renderChart(chart.AnalysisHeatmap, { ...heatmap, current });
  // width=360, colorScaleInset=48 (colorX=312, colorbar at x=319..326), currentScaleInset=68 -> plot.right=244
  const currentLabels = labels.filter(label => label.x === 249);
  assert.deepEqual(texts(currentLabels), ['1', '2', '3', '4', '5']);
  for (const { text, y, maxWidth, align } of currentLabels) {
    assert.equal(align, 'left');
    assert.equal(maxWidth, 28);
    assert.ok(Math.abs(y - (280 - 271 * (Number(text) - 0.0907) / (5.98 - 0.0907))) < 1e-9);
  }
  assert.deepEqual(segments('#8a4a0e').filter(([[x1], [x2]]) => x1 === 244 && x2 === 247),
    currentLabels.map(({ y }) => [[244, y], [247, y]]));
  // Rotated '电流 (A)' title sits at plot.right + 41 = 285 (~280..290), leaving >= 28px gap before colorbar at x = 319.
  assert.ok(labels.some(label => label.text === '电流 (A)'));
  const colorLabels = labels.filter(label => label.x === 331);
  assert.ok(colorLabels.length >= 3);
  assert.ok(319 - (244 + 41 + 5) >= 28, 'at least 28px visual separation between rotated current label and dB colorbar');
});

test('shrunk compact STFT heatmap compacts margins, omits secondary titles, and keeps painting below 100px height', async () => {
  const current = { unit: 'A', points: [{ time: 1, value: 0.5 }, { time: 5, value: 2.5 }] };
  const { labels, segments } = await renderChart(chart.AnalysisHeatmap, { ...heatmap, current }, { width: 240, height: 84 });
  assert.ok(labels.length > 0, 'compact heatmap below 100px height must still paint');
  assert.ok(!texts(labels).includes('时间 (s)'), 'compact height omits bottom axis title to save vertical space');
  assert.ok(!texts(labels).includes('频率 (Hz)'), 'compact height omits left axis title');
  assert.ok(!texts(labels).includes('电流 (A)'), 'narrow width omits rotated current title to preserve plot width and colorbar separation');
  // width=240 (<280 -> colorInset=42, colorX=198, barLeft=203), compactCurrentScaleInset=46 -> plot.right=152, plot.left=34 -> plot.width=118
  const axis = segments('#94a3b8');
  assert.ok(axis.some(([[x1, y1], [x2, y2]]) => x1 === 34.5 && y1 === 6 && x2 === 34.5 && y2 === 62.5));
  assert.ok(axis.some(([[x1, y1], [x2, y2]]) => x1 === 34.5 && y1 === 62.5 && x2 === 152 && y2 === 62.5));
  const currentLabels = labels.filter(label => label.x === 157);
  assert.ok(currentLabels.length >= 2);
  // Current tick labels end <= 157 + 24 = 181, leaving >= 22px gap before compact colorbar at x = 203.
  assert.ok(203 - (157 + currentLabels[0].maxWidth) >= 22);
});

const spectrum = { label: '频谱', x: [1, 10, 100, 1000, 10000], series: [{ label: '声压', values: [-40, -30, -20, -10, -30] }],
  xUnit: 'Hz', yUnit: 'dB', logFrequency: true };

test('log spectrum draws clean labels at logarithmic positions with snapped grid lines', async () => {
  const { labels, segments } = await renderChart(chart.AnalysisLines, spectrum, { width: 520 });
  const xLabels = labels.filter(label => label.y === 286);
  assert.deepEqual(texts(xLabels), ['1', '2', '5', '10', '20', '50', '100', '200', '500', '1k', '2k', '5k', '10k']);
  assert.deepEqual(xLabels.filter(label => label.align === 'center' && ['10', '100', '1k'].includes(label.text)).map(label => label.x),
    [160.75, 276.5, 392.25]);
  const grid = segments('#e2e8f0');
  assert.ok(grid.some(([[x1, y1], [x2, y2]]) => x1 === 161.5 && x2 === 161.5 && y1 === 9 && y2 === 280));
  assert.ok(grid.some(([[x1, y1], [x2, y2]]) => x1 === 45 && x2 === 508 && y1 === y2 && y1 % 1 === 0.5));
});

test('two box zooms fit wide y labels in the gutter without moving their plotted coordinates', async () => {
  const { labels } = await renderChart(chart.AnalysisLines,
    { ...spectrum, yBounds: { min: -121, max: -92.6 } },
    { width: 520, height: 480, boxes: [[[100, 119], [450, 124]], [[100, 247], [450, 252]]] });
  const yTicks = labels.filter(({ x, align }) => x === 39 && align === 'right');
  assert.deepEqual(texts(yTicks), ['-100.034', '-100.0335', '-100.033', '-100.0325', '-100.032', '-100.0315', '-100.031', '-100.0305']);

  const valueAt = (y, min, max) => min + (440 - y) / 431 * (max - min);
  const firstMin = valueAt(124, -121, -92.6);
  const firstMax = valueAt(119, -121, -92.6);
  const min = valueAt(252, firstMin, firstMax);
  const max = valueAt(247, firstMin, firstMax);
  for (const { text, y, maxWidth } of yTicks) {
    assert.ok(text.length * 6 > 39, `${text} must need gutter fitting`);
    assert.equal(maxWidth, 37, `${text} must fit with a 2 px left margin`);
    const expectedY = 440 - (Number(text) - min) / (max - min) * 431;
    assert.ok(Math.abs(y - expectedY) < 1e-9, `${text}: ${y} vs ${expectedY}`);
  }
});

test('crowded x labels stay inside the plot with at least six pixels between their boxes', async () => {
  const { labels, segments } = await renderChart(chart.AnalysisLines, spectrum, { width: 180, charWidth: 10 });
  const xLabels = labels.filter(label => label.y === 286);
  assert.ok(xLabels.length >= 2 && xLabels.length < 5);
  let previousRight = 39;
  for (const { text, x, align } of xLabels) {
    const width = text.length * 10;
    const left = x - (align === 'center' ? width / 2 : align === 'right' ? width : 0);
    assert.ok(left >= previousRight + 6);
    previousRight = left + width;
    assert.ok(previousRight <= 168);
  }
  assert.equal(segments('#94a3b8').filter(([[x1, y1], [x2, y2]]) => x1 === x2 && y1 === 280 && y2 === 284).length, xLabels.length);
});
