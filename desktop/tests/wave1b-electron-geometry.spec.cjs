const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test, expect } = require('@playwright/test');
const { _electron: electron } = require('playwright');

const desktop = path.resolve(__dirname, '..');
const backend = path.join(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const storageKey = 'jingchen.video-preview.size.v1';
test.skip(process.platform !== 'win32', 'Uses the Windows Electron app and development sidecar');

const reply = (method, value) => ({ method, reply: { ok: true, value } });
const capture = value => reply('develop.capture_status', value);
const analysis = value => reply('develop.analysis_status', value);
const factory = value => reply('develop.factory_status', value);
const idleCapture = { phase: 'idle', runs: [] };
const idleFactory = { phase: 'idle', arm_id: null, can_disarm: false, stations: [] };
const config = { config_id: '7', config_name: '一号工位', record_duration: 5, analysis_duration: 2 };
const otherConfig = { ...config, config_id: '8', config_name: '二号工位' };

async function setReplies(app, ...replies) {
  await app.evaluate((_electron, replies) => {
    for (const { method, reply } of replies) globalThis.geometryReplies.set(method, reply);
  }, replies);
}

async function sizeWindow(app, page, width, height) {
  await app.evaluate(({ BrowserWindow }, [width, height]) => {
    const [win] = BrowserWindow.getAllWindows();
    win.setContentSize(width, height);
  }, [width, height]);
  await expect.poll(() => page.evaluate(() => [innerWidth, innerHeight])).toEqual([width, height]);
}

async function login(page, classic, directOperator) {
  if (directOperator) {
    await expect(page.getByLabel('权限')).toHaveValue('操作员');
    await expect(page.locator('.login-card input')).toHaveCount(0);
    await page.getByRole('button', { name: '直接登录' }).click();
  } else {
    await page.getByLabel('权限').selectOption('管理员');
    await page.getByLabel('账号').fill('fixture_admin');
    await page.getByLabel('密码').fill('fixture-password');
    await page.getByRole('button', { name: '登 录' }).click();
  }
  await expect(page.locator(`${classic ? '.legacy-test-layout:not(.develop-test-layout)' : '.develop-test-shell'} .control-panel`)).toBeVisible();
}

async function withElectron(width, run, { classic = false, storedSize, directOperator = false, configure } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-geometry-'));
  const installation = path.join(root, 'installation');
  const application = path.join(installation, 'desktop');
  const profile = path.join(root, 'profile');
  const db = path.join(root, 'missing.db');
  let app;
  try {
    fs.mkdirSync(application, { recursive: true });
    for (const entry of ['dist', 'dist-electron', 'package.json']) {
      fs.cpSync(path.join(desktop, entry), path.join(application, entry), { recursive: true });
    }
    app = await electron.launch({
      executablePath: require('electron'),
      args: [application, '--force-device-scale-factor=1', '--use-fake-device-for-media-stream', `--user-data-dir=${profile}`,
        ...(classic ? ['--disable-features=OverlayScrollbar'] : [])],
      env: { ...process.env, ELECTRON_RENDERER_URL: '', JINGCHEN_BACKEND_PATH: backend,
        JINGCHEN_BASE_DIR: installation, APP_DB_PATH: db, JINGCHEN_CAPTURE_DIAGNOSTICS: '', JINGCHEN_SMOKE_TEST: '1' },
    });
    const page = await app.firstWindow();
    page.setDefaultTimeout(5_000);
    await expect(page).toHaveURL('app://desktop/index.html');
    // Drive production React polling through deterministic IPC replies. Only the
    // backend boundary is replaced; Electron/preload, CSS and camera are real.
    await app.evaluate(({ BrowserWindow, ipcMain }) => {
      const [win] = BrowserWindow.getAllWindows();
      win.webContents.setBackgroundThrottling(false);
      globalThis.geometryReplies = new Map();
      globalThis.geometryCommands = [];
      ipcMain.removeHandler('backend:invoke');
      ipcMain.handle('backend:invoke', (_event, method, params) => {
        if (method === 'auth.login' || method === 'develop.playback_start') globalThis.geometryCommands.push({ method, params });
        if (!globalThis.geometryReplies.has(method)) throw new Error(`Unexpected geometry RPC: ${method}`);
        return globalThis.geometryReplies.get(method);
      });
    });
    await setReplies(app,
      reply('system.status', { database: { path: db, ready: true, ...(classic ? {} : { schema: 'develop' }) }, recording: { phase: 'idle' },
        capabilities: classic ? {} : { develop_manual_recording: true, develop_record_analysis: true, develop_factory: true } }),
      reply('auth.login', directOperator ? { username: '操作员', role: '操作员' } : { username: 'fixture_admin', role: '管理员' }),
      reply('test.restore_config_selection', { choices: [config, otherConfig], missing: [] }),
      reply('test.config_choices', { choices: [config, otherConfig], next_cursor: null, scanned: 2 }),
      reply('test.today_statistics', { total: 0, ok: 0, ng: 0 }),
      reply('config.list', { configs: [config, otherConfig], total: 2, page: 1, page_size: 50 }),
      reply('config.get', { config, channels: [], ai_binding: null }),
      capture(idleCapture), analysis({ phase: 'idle' }), factory(idleFactory));
    await sizeWindow(app, page, width, 680);
    await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].showInactive());
    await page.addInitScript(() => {
      const devices = navigator.mediaDevices;
      const getUserMedia = devices.getUserMedia.bind(devices);
      window.geometryCameraCalls = 0;
      devices.getUserMedia = (...args) => { window.geometryCameraCalls++; return getUserMedia(...args); };
    });
    await configure?.(app, page, db);
    await page.reload();
    if (storedSize) await page.evaluate(({ storageKey, storedSize }) => localStorage.setItem(storageKey, JSON.stringify(storedSize)), { storageKey, storedSize });
    await login(page, classic, directOperator);
    await run(app, page);
  } finally {
    if (app) await app.close();
    fs.rmSync(root, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}

test('direct operator starts Test page history playback while PLC remains armed', async () => {
  const target = { run_id: '00000000-0000-4000-8000-000000000011', audio_id: '00000000-0000-4000-8000-000000000111' };
  const playback = { ...target, playback_id: 'history-playback' };
  await withElectron(1200, async (app, page) => {
    await page.getByRole('button', { name: `选择运行 ${target.run_id}`, exact: true }).click();
    await setReplies(app, factory({ phase: 'armed', arm_id: 'arm-7', can_disarm: true,
      stations: [{ config_id: '7', plc_id: '11', phase: 'ready' }] }));
    await expect(page.getByTestId('topbar-factory-disarm')).toBeEnabled();
    const controls = page.getByRole('group', { name: '历史录音回放' });
    await controls.getByRole('button', { name: '播放录音' }).click();
    await expect(controls.getByRole('status')).toHaveText('播放结束');
    expect(await app.evaluate(() => globalThis.geometryCommands)).toEqual([
      { method: 'auth.login', params: { username: '', password: '', role: '操作员' } },
      { method: 'develop.playback_start', params: target },
    ]);
  }, { directOperator: true, configure: async (app, page, db) => {
    await page.evaluate(db => localStorage.setItem(`jingchen.workorder.config-ids.v1:${db}`, JSON.stringify(['7'])), db);
    await setReplies(app,
      reply('system.status', { database: { path: db, ready: true, schema: 'develop' }, recording: { phase: 'idle' },
        capabilities: { develop_manual_recording: true, develop_factory: true, develop_run_history: true, develop_playback: true } }),
      reply('test.restore_config_selection', { choices: [config], missing: [] }),
      reply('runs.history', { available: true, entries: [{ run_id: target.run_id, config_id: '7', state: 'SUCCEEDED',
        accepted_at: '2026-11-24T01:00:00Z', audio: { audio_id: target.audio_id, channel_count: 1 } }], next_cursor: null }),
      reply('develop.playback_start', playback), reply('develop.playback_status', { ...playback, phase: 'completed' }));
  } });
});

for (const width of [1000, 1200]) {
  test(`Develop control panel and PLC topbar heights stay constant at ${width}x680`, async () => {
    await withElectron(width, async (app, page) => {
      const panel = page.locator('.control-panel');
      const badge = panel.getByRole('status').first();
      const selector = panel.locator('.develop-task-selector select');
      const plc = page.getByRole('status', { name: 'PLC 监听状态' });
      const disarm = page.getByTestId('topbar-factory-disarm');
      const first = { phase: 'capturing', run_id: '00000000-0000-4000-8000-000000000011', config_id: '7', trigger_source: 'MANUAL' };
      const second = { ...first, run_id: '00000000-0000-4000-8000-000000000012', config_id: '8', trigger_source: 'PLC' };
      const saved = { ...first, phase: 'saved', audio_id: '00000000-0000-4000-8000-000000000111', durable_frames: 24000, runs: [] };
      const analyzing = { phase: 'running', run_id: saved.run_id, audio_id: saved.audio_id,
        attempt_id: '00000000-0000-4000-8000-000000000211' };
      const armed = { phase: 'armed', arm_id: 'arm-7', can_disarm: false,
        stations: [{ config_id: '7', plc_id: '11', phase: 'pending' }] };

      const heights = () => page.evaluate(() => Object.fromEntries(['.control-panel', '.legacy-topbar'].map(
        selector => [selector, document.querySelector(selector).getBoundingClientRect().height])));
      await expect(badge).toHaveText('待录音');
      await expect(plc).toHaveText('PLC：未待命');
      await expect(selector).toBeDisabled();
      const baseline = await heights();
      const noJump = async state => expect(await heights(), `${state}: expected 0px height delta`).toEqual(baseline);

      await setReplies(app, capture({ ...first, runs: [first] }), factory(armed));
      await expect(badge).toHaveText('录音中');
      await expect(selector).toBeDisabled();
      await expect(selector.locator('option')).toHaveAttribute('value', first.run_id);
      await expect(disarm).toBeVisible();
      await noJump('one active run');

      await setReplies(app, capture({ ...second, runs: [first, second] }));
      await expect(selector).toBeEnabled();
      await expect(selector.locator('option')).toHaveCount(2);
      await noJump('two active runs');

      await setReplies(app, capture(saved), analysis(analyzing));
      await expect(badge).toHaveText('分析中');
      await noJump('analyzing');

      await setReplies(app, analysis({ ...analyzing, phase: 'succeeded' }));
      await expect(badge).toHaveText('分析已保存');
      await noJump('saved');

      const failureDetail = '无法读取用于分析的录音文件。'.repeat(12);
      await setReplies(app, analysis({ ...analyzing, attempt_id: '00000000-0000-4000-8000-000000000212',
        phase: 'failed', detail: failureDetail }));
      await expect(badge).toHaveText('分析未完成');
      await expect(panel.getByRole('alert')).toHaveText(failureDetail);
      await noJump('failed analysis');

      const waiting = '等待 PLC 复位完成位';
      await setReplies(app, factory({ ...armed, stations: [{ ...armed.stations[0], detail: waiting }] }));
      await expect(disarm).toBeDisabled();
      await expect(page.locator('.legacy-topbar .topbar-plc-note')).toHaveText(waiting);
      await expect(plc).toHaveText('PLC：产线待命中');
      await noJump('Finish-wait');

      const error = (method, message) => ({ method, reply: { ok: false, error: { code: 'FIXTURE_READ_ERROR', message } } });
      await setReplies(app, error('develop.capture_status', '录音状态读取失败'.repeat(12)),
        error('develop.factory_status', 'PLC 状态读取失败'.repeat(12)));
      await expect(panel.getByRole('alert')).toContainText('录音状态读取失败');
      await expect(page.getByTestId('topbar-factory-recheck')).toBeVisible();
      await noJump('error');
    });
  });
}

async function assertDockFill(page) {
  const slot = page.locator('.video-preview-slot');
  await expect(slot).toHaveCount(1);
  const dock = await slot.evaluate(slot => {
    const card = slot.querySelector('.legacy-video');
    const preview = card.querySelector('.video-preview');
    const { height, width } = slot.getBoundingClientRect();
    const style = getComputedStyle(card);
    const previewStyle = getComputedStyle(preview);
    const available = height - card.querySelector('.panel-heading').getBoundingClientRect().height
      - [style.paddingTop, style.paddingBottom, style.borderTopWidth, style.borderBottomWidth, previewStyle.marginTop]
        .reduce((sum, px) => sum + parseFloat(px), 0);
    return {
      height, width, basis: parseFloat(getComputedStyle(slot).flexBasis), card: card.getBoundingClientRect().toJSON(),
      video: preview.getBoundingClientRect().toJSON(), available,
    };
  });
  expect(dock.height).toBeCloseTo(dock.basis, 1);
  expect(dock.card.height).toBe(dock.height);
  expect(dock.card.width).toBe(dock.width);
  expect(dock.video.height).toBeGreaterThan(70);
  expect(dock.video.height).toBeCloseTo(dock.available, 2);
}

async function assertFloating(page, card) {
  await expect(card).toHaveAttribute('data-custom-size', 'true');
  const geometry = await card.evaluate(el => {
    const rect = el.getBoundingClientRect();
    const topbarBottom = document.querySelector('.legacy-topbar').getBoundingClientRect().bottom;
    const style = getComputedStyle(el);
    const viewport = { width: document.documentElement.clientWidth, height: document.documentElement.clientHeight };
    const handles = ['[aria-label="恢复视频预览大小"]', '[data-testid="video-resize-corner"]'].map(selector => {
      const handle = el.querySelector(selector);
      const box = handle.getBoundingClientRect();
      return {
        contained: box.width > 0 && box.height > 0 && box.left >= 0 && box.top >= 0
          && box.right <= viewport.width && box.bottom <= viewport.height,
        topmost: handle.contains(document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2)),
      };
    });
    return { rect: rect.toJSON(), topbarBottom, position: style.position, zIndex: style.zIndex, bottomInset: el.style.bottom, viewport, handles };
  });
  expect(geometry.position).toBe('fixed');
  expect(geometry.zIndex).toBe('35');
  expect(geometry.bottomInset).toBe('');
  expect(geometry.rect.left).toBeGreaterThanOrEqual(8);
  expect(geometry.rect.top).toBeGreaterThanOrEqual(Math.max(8, geometry.topbarBottom + 8));
  expect(geometry.rect.right).toBeLessThanOrEqual(geometry.viewport.width - 8);
  expect(geometry.rect.bottom).toBeLessThanOrEqual(geometry.viewport.height - 8);
  expect(geometry.handles).toEqual(Array(2).fill({ contained: true, topmost: true }));
  return geometry.rect;
}

async function drag(page, handle, y) {
  const box = await handle.boundingBox();
  const width = await page.evaluate(() => innerWidth);
  const x = box.x + box.width / 2;
  const startY = box.y + box.height / 2;
  await page.mouse.move(x, startY);
  await page.mouse.down();
  await page.mouse.move(x + 24, startY + (y === undefined ? 0 : -24));
  await page.mouse.move(width + 200, y ?? startY, { steps: 5 });
  await page.mouse.up();
}

test('Electron floats live video above the page, clamps it at the viewport, and keeps modals above it', async () => {
  test.setTimeout(60_000);
  await withElectron(1200, async (app, page) => {
    const card = page.locator('.legacy-test-left .legacy-video');
    const restore = card.getByRole('button', { name: '恢复视频预览大小' });
    const video = card.locator('video');
    const videoReady = () => expect.poll(() => video.evaluate(el => el.videoWidth > 0 && el.getVideoPlaybackQuality().totalVideoFrames > 1)).toBe(true);
    await videoReady();
    await video.evaluate(el => { window.geometryVideo = el; window.geometryStream = el.srcObject; window.geometryTrack = el.srcObject.getVideoTracks()[0]; });
    const sameCamera = () => video.evaluate(el => ({ same: el === window.geometryVideo && el.srcObject === window.geometryStream
      && el.srcObject.getVideoTracks()[0] === window.geometryTrack, state: window.geometryTrack.readyState, calls: window.geometryCameraCalls }));
    const liveCamera = { same: true, state: 'live', calls: 1 };
    const siblings = () => page.evaluate(() => ['.control-panel', 'section:has(> .legacy-statistics)', '.video-preview-slot'].map(
      selector => document.querySelector(selector).getBoundingClientRect().toJSON()));
    await assertDockFill(page);
    const docked = await siblings();

    await drag(page, card.getByTestId('video-resize-right'));
    const wide = await assertFloating(page, card);
    expect(wide.right).toBe(1192);
    expect(wide.height).toBe(docked[2].height);
    await page.getByRole('button', { name: /用户 ▾/ }).click();
    await page.getByRole('button', { name: '修改密码', exact: true }).click();
    const modal = page.getByRole('dialog', { name: '修改密码' });
    await expect(modal).toBeVisible();
    expect(await page.evaluate(() => ['.legacy-topbar', '.legacy-video'].map(selector => {
      const box = document.querySelector(selector).getBoundingClientRect();
      return document.elementFromPoint(box.left + 16, box.top + 16)?.matches('.modal-backdrop');
    }))).toEqual([true, true]);
    await modal.getByRole('button', { name: '关闭', exact: true }).click();

    await drag(page, card.getByTestId('video-resize-corner'), -200);
    const large = await assertFloating(page, card);
    expect(large.height).toBeGreaterThan(wide.height);
    expect(await siblings()).toEqual(docked);
    expect(await sameCamera()).toEqual(liveCamera);

    await sizeWindow(app, page, 1000, 680);
    await expect.poll(() => card.evaluate(el => el.getBoundingClientRect().right)).toBe(992);
    await assertFloating(page, card);
    expect(await sameCamera()).toEqual(liveCamera);

    await restore.click();
    await assertDockFill(page);
    expect(await sameCamera()).toEqual(liveCamera);

    const nav = page.getByRole('navigation', { name: '主导航' });
    for (const size of [{ width: 9999, height: 9999 }, { width: 9999, height: null }]) {
      await nav.getByRole('button', { name: '数据管理', exact: true }).click();
      await expect(card).toHaveCount(0);
      await page.evaluate(({ storageKey, size }) => localStorage.setItem(storageKey, JSON.stringify(size)), { storageKey, size });
      await nav.getByRole('button', { name: '测试', exact: true }).click();
      await videoReady();
      const restored = await assertFloating(page, card);
      expect(restored.right).toBe(992);
      if (size.height === null) {
        expect(restored.height).toBe(await page.locator('.video-preview-slot').evaluate(el => el.getBoundingClientRect().height));
      } else {
        expect(restored.bottom).toBe(672);
      }
      await restore.click();
      await assertDockFill(page);
    }
    await video.evaluate(el => { window.geometryTrack = el.srcObject.getVideoTracks()[0]; });
    await nav.getByRole('button', { name: '数据管理', exact: true }).click();
    await expect(card).toHaveCount(0);
    await expect.poll(() => page.evaluate(() => window.geometryTrack.readyState)).toBe('ended');
  });
});

test('Classic keeps an oversized restored preview reachable beside the scrollbar and below the returning topbar', async () => {
  await withElectron(1200, async (_app, page) => {
    const card = page.locator('.legacy-video');
    const topbar = page.locator('.legacy-topbar');
    await expect.poll(() => page.evaluate(() => innerWidth - document.documentElement.clientWidth)).toBeGreaterThan(0);
    await assertFloating(page, card);

    await page.evaluate(() => window.scrollTo(0, document.scrollingElement.scrollHeight));
    await expect.poll(() => topbar.evaluate(el => el.getBoundingClientRect().bottom)).toBeLessThan(0);
    await assertFloating(page, card);

    const handle = await card.getByTestId('video-resize-top').boundingBox();
    const x = handle.x + handle.width / 2;
    await page.mouse.move(x, handle.y + handle.height / 2);
    await page.mouse.down();
    await page.mouse.move(x, 1, { steps: 5 });
    await page.mouse.up();
    await expect.poll(() => card.evaluate(el => el.getBoundingClientRect().top)).toBe(8);

    await page.evaluate(() => window.scrollTo(0, 0));
    await expect.poll(() => page.evaluate(() => scrollY)).toBe(0);
    await expect.poll(() => card.evaluate(el => el.getBoundingClientRect().top
      - document.querySelector('.legacy-topbar').getBoundingClientRect().bottom)).toBeGreaterThanOrEqual(8);
    await assertFloating(page, card);
  }, { classic: true, storedSize: { width: 9999, height: null } });
});
