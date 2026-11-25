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
    [0.00000125, 1e-8, '0.000001'],
  ]) assert.equal(formatTickLabel(value, step), label, `${value} at step ${step}`);
});

async function renderChart(Component, props, { width = 360, height = 320, charWidth = 6 } = {}) {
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
    fillText(text, x, y) { labels.push({ text, x, y, align: this.textAlign, baseline: this.textBaseline }); },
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
  assert.ok(colorLabels.every(({ y }, i) => i === 0 || colorLabels[i - 1].y - y >= 14));
  assert.deepEqual(segments('#94a3b8').filter(([[x1], [x2]]) => x1 === 326 && x2 === 329),
    colorLabels.map(({ y }) => [[326, y], [329, y]]));
});

test('the right current scale uses nice ticks in the original current units', async () => {
  const current = { unit: 'A', points: [{ time: 1, value: 0.0907 }, { time: 5, value: 5.98 }] };
  const { labels, segments } = await renderChart(chart.AnalysisHeatmap, { ...heatmap, current });
  const currentLabels = labels.filter(label => label.x === 261);
  assert.deepEqual(texts(currentLabels), ['1', '2', '3', '4', '5']);
  for (const { text, y, align } of currentLabels) {
    assert.equal(align, 'left');
    assert.ok(Math.abs(y - (280 - 271 * (Number(text) - 0.0907) / (5.98 - 0.0907))) < 1e-9);
  }
  assert.deepEqual(segments('#8a4a0e').filter(([[x1], [x2]]) => x1 === 256 && x2 === 259),
    currentLabels.map(({ y }) => [[256, y], [259, y]]));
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
