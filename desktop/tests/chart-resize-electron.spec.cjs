const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { deflateSync } = require('node:zlib');
const { test, expect } = require('@playwright/test');
const { _electron: electron } = require('playwright');
const saved = require('./fixtures/develop-historical-dashboard.json');

const desktop = path.resolve(__dirname, '..');
const backend = path.join(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
test.skip(process.platform !== 'win32', 'Uses the Windows Electron app and development sidecar');

async function withElectron(run, { classicAnalysis } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-chart-resize-'));
  const installation = path.join(root, 'installation');
  const application = path.join(installation, 'desktop');
  const db = path.join(root, 'missing.db');
  let app;
  try {
    fs.mkdirSync(application, { recursive: true });
    for (const entry of ['dist', 'dist-electron', 'package.json']) {
      fs.cpSync(path.join(desktop, entry), path.join(application, entry), { recursive: true });
    }
    app = await electron.launch({
      executablePath: require('electron'),
      args: [application, '--force-device-scale-factor=1', '--use-fake-device-for-media-stream', `--user-data-dir=${path.join(root, 'profile')}`],
      env: { ...process.env, ELECTRON_RENDERER_URL: '', JINGCHEN_BACKEND_PATH: backend,
        JINGCHEN_BASE_DIR: installation, APP_DB_PATH: db, JINGCHEN_CAPTURE_DIAGNOSTICS: '', JINGCHEN_SMOKE_TEST: '1' },
    });
    const page = await app.firstWindow();
    page.setDefaultTimeout(5_000);
    await expect(page).toHaveURL('app://desktop/index.html');
    const other = { ...saved, run_id: '12345678-1234-4321-8234-123456781002' };
    const dashboard = { ...saved, charts_message: '保存的分析数据 · 锚点校验' };
    const config = { config_id: '7', config_name: '一号工位', record_duration: 5, analysis_duration: 2 };
    const entries = [dashboard, other].map(entry => ({ ...entry, accepted_at: '2026-11-24T01:00:00Z', state: 'SUCCEEDED',
      latest_successful_attempt: { attempt_id: entry.latest_successful_attempt_id } }));
    // Mock only the RPC boundary; render the built application with real Chromium layout and pointer events.
    await app.evaluate(({ BrowserWindow, ipcMain }, { db, config, entries, classicAnalysis }) => {
      const [win] = BrowserWindow.getAllWindows();
      win.webContents.setBackgroundThrottling(false);
      win.setContentSize(1200, 680);
      win.showInactive();
      globalThis.chartStftCalls = [];
      const replies = {
        'system.status': { database: { path: db, ready: true, ...(classicAnalysis ? {} : { schema: 'develop' }) }, recording: { phase: 'idle' },
          capabilities: classicAnalysis ? { recording: true, manual_capture: true, record_analysis: true }
            : { develop_manual_recording: true, develop_record_analysis: true, develop_factory: true,
              develop_run_history: true, develop_historical_dashboard: true } },
        'test.capture_status': { phase: 'record_committed', origin: 'manual', config_id: '7', job_id: 'job-fixture',
          audio_data_id: 'audio-fixture', received_frames: '3000', durable_frames: '3000' },
        'test.analysis_status': classicAnalysis,
        'auth.login': { username: 'fixture_admin', role: '管理员' },
        'test.restore_config_selection': { choices: [config], missing: [] },
        'test.config_choices': { choices: [config], next_cursor: null, scanned: 1 },
        'test.today_statistics': { total: 0, ok: 0, ng: 0 },
        'config.get': { config, channels: [], ai_binding: null },
        'develop.capture_status': { phase: 'idle', runs: [] },
        'develop.analysis_status': { phase: 'idle' },
        'develop.factory_status': { phase: 'idle', arm_id: null, can_disarm: false, stations: [] },
        'runs.history': { available: true, entries, next_cursor: null },
      };
      ipcMain.removeHandler('backend:invoke');
      ipcMain.handle('backend:invoke', (_event, method, params) => {
        if (method === 'runs.historical_dashboard') return { ok: true, value: entries.find(entry => entry.run_id === params.run_id) };
        if (method === 'runs.historical_stft') {
          globalThis.chartStftCalls.push(params);
          return { ok: true, value: params.cancel ? { status: 'cancelled' } : { status: 'audio_missing', run_id: params.run_id,
            source_channel: params.source_channel, attempt_id: params.expected.latest_successful_attempt_id } };
        }
        if (!Object.hasOwn(replies, method)) throw new Error(`Unexpected chart resize RPC: ${method}`);
        return { ok: true, value: replies[method] };
      });
    }, { db, config, entries, classicAnalysis });
    await page.evaluate(db => localStorage.setItem(`jingchen.workorder.config-ids.v1:${db}`, JSON.stringify(['7'])), db);
    await page.reload();
    await page.getByLabel('权限').selectOption('管理员');
    await page.getByLabel('账号').fill('fixture_admin');
    await page.getByLabel('密码').fill('fixture-password');
    await page.getByRole('button', { name: '登 录' }).click();
    if (!classicAnalysis) await page.getByRole('button', { name: `选择运行 ${saved.run_id}`, exact: true }).click();
    await run(app, page, other.run_id);
  } finally {
    if (app) await app.close();
    fs.rmSync(root, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}

const box = locator => locator.evaluate(el => el.getBoundingClientRect().toJSON());

test('scrolled custom grid floats in all eight directions without moving anchored notices, siblings, or canvas state', async () => {
  test.setTimeout(60_000);
  await withElectron(async (app, page, otherRun) => {
    const boundary = page.locator('.legacy-dashboard');
    const grid = boundary.locator('.configured-dashboard-grid');
    await expect(grid).toHaveAttribute('data-layout-rows', '3');
    const stftMethods = () => app.evaluate(() => globalThis.chartStftCalls);
    const card = grid.locator('[data-dashboard-panel="spl"]');
    const canvas = card.locator('canvas');
    const notice = boundary.locator('.dashboard-floating-notice');
    const placeholder = grid.locator('.chart-card-placeholder');
    const restore = card.getByRole('button', { name: '还原', exact: true });
    await expect(notice).toHaveText('保存的分析数据 · 锚点校验');
    await expect(canvas).toBeVisible();
    await boundary.evaluate(el => { el.scrollTop = 160; });
    await expect.poll(() => boundary.evaluate(el => el.scrollTop)).toBe(160);
    await expect(card.locator('.chart-resize-handle')).toHaveCount(8);
    await expect.poll(async () => (await stftMethods()).some(call => call.run_id === saved.run_id)).toBe(true);
    await canvas.evaluate(el => { window.originalCanvas = el; });
    const originalCard = await box(card);
    const originalNotice = await box(notice);
    const siblings = () => grid.locator('[data-dashboard-panel]:not([data-dashboard-panel="spl"])').evaluateAll(
      els => els.map(el => el.getBoundingClientRect().toJSON()));
    const originalSiblings = await siblings();
    const assertAnchor = async () => {
      expect(await notice.evaluate(el => {
        const stage = el.closest('.historical-dashboard-stage');
        const rect = el.getBoundingClientRect(), parent = stage.getBoundingClientRect();
        return { parent: el.offsetParent === stage, parentPosition: getComputedStyle(stage).position,
          top: rect.top - parent.top, right: parent.right - rect.right };
      })).toEqual({ parent: true, parentPosition: 'relative', top: 6, right: 10 });
    };
    const drag = async (edge, target = card) => {
      const handle = target.locator(`[data-edge="${edge}"]`);
      const hit = await box(handle);
      const x = hit.left + hit.width / 2, y = hit.top + hit.height / 2;
      expect(await handle.evaluate((el, [x, y]) => document.elementFromPoint(x, y) === el, [x, y])).toBe(true);
      await page.mouse.move(x, y);
      await page.mouse.down();
      await page.mouse.move(edge.includes('w') ? -100 : edge.includes('e') ? 1350 : x,
        edge.includes('n') ? -100 : edge.includes('s') ? 850 : y, { steps: 5 });
      await page.mouse.up();
      await expect(target).toHaveAttribute('data-floating', 'true');
    };
    const assertContained = async () => {
      const [b, floating] = await Promise.all([box(boundary), box(card)]);
      expect(await card.evaluate(el => [getComputedStyle(el).position, getComputedStyle(el).zIndex])).toEqual(['fixed', '25']);
      expect(floating.left).toBeGreaterThanOrEqual(b.left);
      expect(floating.top).toBeGreaterThanOrEqual(b.top);
      expect(floating.right).toBeLessThanOrEqual(b.right);
      expect(floating.bottom).toBeLessThanOrEqual(b.bottom);
      expect(floating.width).toBeGreaterThanOrEqual(Math.min(240, b.width));
      expect(floating.height).toBeGreaterThanOrEqual(Math.min(190, b.height));
      return [b, floating];
    };
    for (const edge of ['n', 's', 'e', 'w', 'ne', 'se', 'sw', 'nw']) {
      await drag(edge);
      const [b, floating] = await assertContained();
      if (edge.includes('w')) expect(floating.left).toBe(b.left);
      if (edge.includes('n')) expect(floating.top).toBe(b.top);
      // The right padding/scrollbar can give the results-area border box a fraction of a pixel.
      if (edge.includes('e')) expect(b.right - floating.right).toBeLessThan(0.1);
      if (edge.includes('s')) expect(b.bottom - floating.bottom).toBeLessThan(0.1);
      expect(await box(placeholder)).toEqual(originalCard);
      expect(await siblings()).toEqual(originalSiblings);
      expect(await box(notice)).toEqual(originalNotice);
      await assertAnchor();
      expect(await canvas.evaluate(el => el === window.originalCanvas)).toBe(true);
      if (edge === 'nw') break;
      if (edge === 'n') await restore.click();
      else await page.keyboard.press('Escape');
      await expect(placeholder).toHaveCount(0);
      expect(await box(card)).toEqual(originalCard);
    }
    await boundary.evaluate(el => { el.scrollTop = 100; });
    await expect.poll(() => boundary.evaluate(el => el.scrollTop)).toBe(100);
    await assertContained();
    await assertAnchor();
    await expect.poll(() => canvas.evaluate(el => {
      const css = el.getBoundingClientRect();
      return el.width === Math.round(css.width * devicePixelRatio) && el.height === Math.round(css.height * devicePixelRatio);
    })).toBe(true);
    const paint = () => canvas.evaluate(el => el.toDataURL());
    const beforeZoom = await paint();
    await canvas.hover();
    await page.mouse.wheel(0, -360);
    await expect.poll(async () => await paint() !== beforeZoom).toBe(true);
    await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setContentSize(1050, 620));
    await expect.poll(() => page.evaluate(() => innerWidth)).toBe(1050);
    await assertContained();
    await canvas.click({ button: 'right' });
    await expect(page.getByRole('menu', { name: '图表操作' })).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.getByRole('menu', { name: '图表操作' })).toHaveCount(0);
    await expect(placeholder).toHaveCount(0);
    await drag('nw');
    await page.getByRole('button', { name: `选择运行 ${otherRun}`, exact: true }).click();
    await expect(placeholder).toHaveCount(0);
    await expect(card).not.toHaveAttribute('data-floating', 'true');
    await expect.poll(async () => (await stftMethods()).some(call => call.run_id === otherRun)).toBe(true);

    const rightmost = grid.locator('[data-dashboard-panel="vibration_frequency_stability"]');
    const noHorizontalOverflow = () => boundary.evaluate(el => el.scrollWidth <= el.clientWidth);
    await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setContentSize(1200, 620));
    await expect.poll(() => page.evaluate(() => innerWidth)).toBe(1200);
    await boundary.evaluate(el => { el.scrollTop = 160; });
    expect(await noHorizontalOverflow()).toBe(true);
    await drag('e', rightmost);
    await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setContentSize(1000, 620));
    await expect.poll(() => page.evaluate(() => innerWidth)).toBe(1000);
    await expect(rightmost).toHaveAttribute('data-floating', 'true');
    await expect.poll(noHorizontalOverflow).toBe(true);

    const countCancels = async () => (await stftMethods()).filter(call => call.cancel).length;
    const cancels = await countCancels();
    await page.getByRole('navigation', { name: '主导航' }).getByRole('button', { name: '数据管理', exact: true }).click();
    await expect.poll(countCancels).toBeGreaterThan(cancels);
  });
});

test('floating a legacy STFT card with its score curve open preserves the intrinsic sibling row heights', async () => {
  const classicAnalysis = { job_id: 'job-fixture', audio_data_id: 'audio-fixture', config_id: '7', phase: 'complete',
    result: { audio_data_id: 'audio-fixture', sample_rate: 1000, start_frame: 0, end_frame: 3000,
      channels: [{ source_channel: 0, role: 'sound', calibrated: true, spl_trace: { times_sec: [0, 1, 2], levels_db: [25, 30, 35] },
        stft_score: { times_sec: [0.5, 1, 1.5], scores: [80, 81, 82], summary_score: 81, summary_mode: 'mean' } }] },
    stft_state: 'ready', stft: { 0: { unit: 'dB', color_scale_db: [-96, -3], tile: {
      encoding: 'u8_zlib_b64', col_offset: 0, cols: 2, total_cols: 2, next_col_offset: null, rows: 2,
      time_start_sec: 1.5, time_step_sec: 0.25, freq_start_hz: 0, freq_step_hz: 20, data_min_db: -40, data_max_db: 10,
      levels_u8_zlib_b64: deflateSync(Buffer.from([1, 50, 100, 255])).toString('base64'), win_length: 4096, hop: 1024,
    } } } };
  await withElectron(async (_app, page) => {
    const grid = page.locator('.legacy-dashboard > .legacy-dashboard-grid');
    const card = grid.locator('section').filter({ has: page.getByTestId('stft-score-summary') });
    const score = card.locator('.stft-score details');
    await expect(card.getByRole('img', { name: /^时频图/ })).toBeVisible();
    const closed = await box(card);
    await score.locator('summary').click();
    await expect(score).toHaveJSProperty('open', true);
    const handle = card.locator('[data-edge="n"]');
    await handle.scrollIntoViewIfNeeded();
    const originalSlot = await box(card);
    expect(originalSlot.height).toBeGreaterThan(closed.height);
    const siblingGeometry = () => grid.locator(':scope > section:not(:has(.stft-score))').evaluateAll(
      siblings => siblings.map(el => el.getBoundingClientRect().toJSON()));
    const originalSiblings = await siblingGeometry();
    const hit = await box(handle);
    const x = hit.left + hit.width / 2, y = hit.top + hit.height / 2;
    expect(await handle.evaluate((el, [x, y]) => document.elementFromPoint(x, y) === el, [x, y])).toBe(true);
    await page.mouse.move(x, y);
    await page.mouse.down();
    await page.mouse.move(x, Math.max(1, y - 40), { steps: 5 });
    await page.mouse.up();
    await expect(card).toHaveAttribute('data-floating', 'true');
    expect(await siblingGeometry()).toEqual(originalSiblings);
    expect(await box(grid.locator('.chart-card-placeholder'))).toEqual(originalSlot);
    await card.getByRole('button', { name: '还原', exact: true }).click();
    await expect(score).toHaveJSProperty('open', true);
    expect(await siblingGeometry()).toEqual(originalSiblings);
  }, { classicAnalysis });
});
