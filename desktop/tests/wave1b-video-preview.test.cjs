const assert = require('node:assert/strict');
const { realpathSync } = require('node:fs');
const path = require('node:path');
const { after, before, test } = require('node:test');
const { JSDOM } = require('jsdom');
const { act, createElement: h } = require(realpathSync.native(require.resolve('react')));
const { createRoot } = require(realpathSync.native(require.resolve('react-dom/client')));

const storageKey = 'jingchen.video-preview.size.v1';
const dock = { left: 12, top: 480, bottom: 630, right: 292, width: 280, height: 150 };
let server, VideoPreview, computeClampedFloatingRect;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'), server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  ({ VideoPreview, computeClampedFloatingRect } = await server.ssrLoadModule('/src/VideoPreview.tsx'));
});
after(async () => { await server?.close(); });

for (const [name, size, expected] of [
  ['both axes', { width: 9999, height: 9999 }, { left: 8, top: 52, width: 984, height: 620 }],
  ['width only', { width: 9999, height: null }, { left: 8, top: 480, width: 984, height: 150 }],
  ['height only', { width: null, height: 9999 }, { left: 12, top: 52, width: 280, height: 620 }],
]) {
  test(`floating rect clamps oversized restore (${name})`, () => {
    assert.deepEqual(computeClampedFloatingRect({ slotRect: dock, desiredWidth: size.width, desiredHeight: size.height,
      viewportWidth: 1000, viewportHeight: 680, topbarBottom: 44 }), expected);
  });
}

test('floating rect shrinks below normal minimums when viewport space runs out', () => {
  const rect = (viewportWidth, viewportHeight) => computeClampedFloatingRect({ slotRect: dock,
    desiredWidth: 200, desiredHeight: 110, viewportWidth, viewportHeight, topbarBottom: 44 });
  assert.deepEqual(rect(170, 120), { left: 8, top: 52, width: 154, height: 60 });
  assert.deepEqual(rect(8, 48), { left: 8, top: 52, width: 1, height: 1 });
});

test('floating rect clamps the anchor of a clipped dock slot on both axes', () => {
  assert.deepEqual(computeClampedFloatingRect({ slotRect: { ...dock, left: 980, bottom: 900 }, desiredWidth: 200,
    desiredHeight: 110, viewportWidth: 1000, viewportHeight: 680, topbarBottom: 44 }),
  { left: 792, top: 562, width: 200, height: 110 });
});

async function mount(storedSize, run) {
  const { window } = new JSDOM('<header class="legacy-topbar"></header><div class="legacy-test-left"></div>', { url: 'http://localhost/' });
  const { document } = window;
  const globals = { window, document, navigator: window.navigator, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [name, value] of Object.entries(globals)) Object.defineProperty(globalThis, name, { value, configurable: true });
  const track = new window.EventTarget();
  track.readyState = 'live';
  track.stop = () => { track.readyState = 'ended'; };
  const stream = { getTracks: () => [track], getVideoTracks: () => [track], getAudioTracks: () => [] };
  let calls = 0;
  Object.defineProperty(window.navigator, 'mediaDevices', { value: { getUserMedia: async () => { calls++; return stream; } } });
  window.HTMLMediaElement.prototype.play = async () => {};
  let slotBox = dock;
  let topbarBottom = 44;
  window.HTMLElement.prototype.getBoundingClientRect = function () {
    if (this.matches('.legacy-topbar')) return { bottom: topbarBottom };
    if (this.matches('.video-preview-slot')) return slotBox;
    return new window.DOMRect();
  };
  window.innerWidth = 1000;
  window.innerHeight = 680;
  if (storedSize) window.localStorage.setItem(storageKey, JSON.stringify(storedSize));
  const left = document.querySelector('.legacy-test-left');
  const root = createRoot(left);
  try {
    await act(async () => root.render(h(VideoPreview)));
    const card = left.querySelector('.legacy-video');
    const video = card.querySelector('video');
    const restore = card.querySelector('[aria-label="恢复视频预览大小"]');
    const checkStream = () => {
      assert.equal(left.querySelector('video'), video);
      assert.equal(video.srcObject, stream);
      assert.equal(track.readyState, 'live');
      assert.equal(calls, 1);
    };
    checkStream();
    const scrollTo = (box, target = left, bottom = 44) => {
      slotBox = box;
      topbarBottom = bottom;
      target.dispatchEvent(new window.Event('scroll', { bubbles: target === document }));
    };
    await run({ window, left, card, restore, checkStream, scrollTo });
  } finally {
    await act(async () => root.unmount());
    window.close();
    for (const name of Object.keys(globals)) {
      if (previous[name]) Object.defineProperty(globalThis, name, previous[name]);
      else delete globalThis[name];
    }
  }
  assert.equal(track.readyState, 'ended');
}

function rectOf(card) {
  assert.equal(card.style.bottom, '', 'must not use a bottom inset');
  return ['left', 'top', 'width', 'height'].map(axis => card.style[axis]);
}

for (const [edge, x, y, expected] of [
  ['corner', 1400, -600, ['8px', '52px', '984px', '620px']],
  ['right', 1400, 0, ['8px', '480px', '984px', '150px']],
  ['top', 0, 40, ['12px', '520px', '280px', '110px']],
]) {
  test(`mounted ${edge} drag clamps both axes and reset keeps the camera live`, async () => {
    await mount(null, async ({ window, card, restore, checkStream }) => {
      const handle = card.querySelector(`[data-testid="video-resize-${edge}"]`);
      const pointer = (target, name, dx, dy) => target.dispatchEvent(new window.MouseEvent(name,
        { bubbles: true, button: 0, clientX: 292 + dx, clientY: 480 + dy }));
      await act(async () => {
        pointer(handle, 'pointerdown', 0, 0);
        pointer(window, 'pointermove', x / 2, y / 2);
        // The release coordinate can be newer than the last move event.
        pointer(window, 'pointerup', x, y);
      });
      assert.deepEqual(rectOf(card), expected);
      assert.equal(card.dataset.customSize, 'true');
      assert.ok(window.localStorage.getItem(storageKey));
      checkStream();
      await act(async () => restore.click());
      assert.deepEqual(rectOf(card), ['', '', '', '']);
      assert.equal(card.hasAttribute('data-custom-size'), false);
      assert.equal(restore.disabled, true);
      assert.equal(window.localStorage.getItem(storageKey), null);
      checkStream();
    });
  });
}

test('mounted single-axis restore re-clamps on scroll and shrink without restarting the camera', async () => {
  await mount({ width: 9999, height: null }, async ({ window, card, scrollTo, checkStream }) => {
    assert.deepEqual(rectOf(card), ['8px', '480px', '984px', '150px']);
    await act(async () => scrollTo({ ...dock, top: 810, bottom: 960 }));
    assert.deepEqual(rectOf(card), ['8px', '522px', '984px', '150px']);
    await act(async () => {
      window.innerWidth = 650;
      window.innerHeight = 500;
      window.dispatchEvent(new window.Event('resize'));
    });
    assert.deepEqual(rectOf(card), ['8px', '342px', '634px', '150px']);
    checkStream();
  });
});

test('mounted preview clamps to the client viewport and falls back independently for zero dimensions', async () => {
  await mount({ width: 9999, height: 9999 }, async ({ window, card }) => {
    const viewport = window.document.documentElement;
    for (const [width, height, expectedWidth, expectedHeight] of [
      [983, 663, '967px', '603px'],
      [0, 663, '984px', '603px'],
      [983, 0, '967px', '620px'],
    ]) {
      await act(async () => {
        Object.defineProperties(viewport, {
          clientWidth: { value: width, configurable: true },
          clientHeight: { value: height, configurable: true },
        });
        window.dispatchEvent(new window.Event('resize'));
      });
      assert.deepEqual(rectOf(card), ['8px', '52px', expectedWidth, expectedHeight]);
    }
  });
});

for (const target of ['window', 'document']) {
  test(`mounted preview re-clamps when ${target} scroll returns the topbar`, async () => {
    await mount({ width: 9999, height: 9999 }, async ({ window, card, scrollTo, checkStream }) => {
      const scroller = target === 'window' ? window : window.document;
      await act(async () => scrollTo({ ...dock, top: 400, bottom: 550 }, scroller, -36));
      assert.deepEqual(rectOf(card), ['8px', '8px', '984px', '664px']);
      await act(async () => scrollTo(dock, scroller));
      assert.deepEqual(rectOf(card), ['8px', '52px', '984px', '620px']);
      checkStream();
    });
  });
}
