const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn, spawnSync } = require('node:child_process');
const { test, expect, _electron: electron } = require('@playwright/test');

const desktop = path.dirname(__dirname);
const backend = path.join(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const simulator = path.join(desktop, '..', 'tools', 'dyblue-simulator', 'dyblue_sim.py');
const name = 'Dyblue 94 dB 回环';
const machineId = 'VE3668N-SIM-001';
const password = 'fixture-only-password';
const exact = name => ({ name, exact: true });
const button = (where, name) => where.getByRole('button', exact(name));
const nav = page => page.getByRole('navigation', exact('主导航'));

test.skip(process.platform !== 'win32', 'Uses the built Windows Electron and Rust sidecar');

function python(env, source, ...args) {
  const result = spawnSync('python', ['-c', source, ...args], { env, encoding: 'utf8', windowsHide: true, timeout: 10_000 });
  expect(result.status, result.stderr || result.error?.message).toBe(0);
  return result.stdout;
}

function seedEmptyDatabases(env, data) {
  // Only schemas and a login are fixtures. Hardware, config, audio and results
  // must be created by the real app through its UI and TCP connection.
  python(env, `
import hashlib, sqlite3, sys
from contextlib import closing
sys.path.insert(0, sys.argv[1])
from fixture_schema import (CONFIG_TABLES, create_settings_tables, create_run_tables,
    ensure_builtin_malfunction_type, get_mac_address, insert_row)
with closing(sqlite3.connect(sys.argv[2])) as db, db:
    create_settings_tables(db, CONFIG_TABLES)
    user = 'fixture_admin'
    digest = hashlib.sha1((get_mac_address() + user + sys.argv[4]).encode()).hexdigest()
    insert_row(db, 'users_table', user_name=user, password=digest, access_level='Admin')
    ensure_builtin_malfunction_type(db)
with closing(sqlite3.connect(sys.argv[3])) as db, db:
    create_run_tables(db)
`, __dirname, env.APP_DB_PATH, path.join(data, 'run_v2.db'), password);
}

function publishedResults(env, data) {
  // An interrupted capture may leave a recoverable WAV prefix on disk. It
  // must not appear in the published audio/analysis tables or result archive.
  const published = python(env, `
import json, sqlite3, sys
from contextlib import closing
from pathlib import Path
with closing(sqlite3.connect(Path(sys.argv[1]).as_uri() + '?mode=ro', uri=True)) as db:
    print(json.dumps({
        'audio': db.execute('SELECT run_id, audio_id, frame_count FROM audio ORDER BY audio_id').fetchall(),
        'completed': db.execute("SELECT run_id FROM run WHERE state = 'SUCCEEDED' ORDER BY run_id").fetchall(),
        'analyses': db.execute('SELECT run_id, state FROM analysis_attempt ORDER BY attempt_id').fetchall(),
    }))
`, path.join(data, 'run_v2.db'));
  return { ...JSON.parse(published), files: fs.readdirSync(path.join(data, 'run_results')).sort() };
}

function runTerminal(env, data, runId) {
  return JSON.parse(python(env, `
import json, sqlite3, sys
from contextlib import closing
from pathlib import Path
with closing(sqlite3.connect(Path(sys.argv[1]).as_uri() + '?mode=ro', uri=True)) as db:
    print(json.dumps(db.execute('SELECT state, terminal_code FROM run WHERE run_id = ?', (sys.argv[2],)).fetchone()))
`, path.join(data, 'run_v2.db'), runId));
}

async function runSimulator(root, env, sims, fault = 'none') {
  const readyFile = path.join(root, `ready-${fault.replace(':', '-')}.json`);
  const child = spawn('python', [simulator, '--host', '127.0.0.1', '--port', '0', '--ready-file', readyFile,
    '--channels', '1', '--channel-rms-v', '0.05', '--fault-mode', fault],
  { cwd: root, env, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
  let stdout = '';
  let stderr = '';
  let exited = false;
  const closed = new Promise(resolve => child.once('close', () => { exited = true; resolve(); }));
  child.once('error', error => { stderr += error.message; });
  child.stdout.setEncoding('utf8').on('data', chunk => { stdout += chunk; });
  child.stderr.setEncoding('utf8').on('data', chunk => { stderr += chunk; });
  const sim = {
    get output() { return stdout; },
    async stop() {
      if (!exited) child.kill(); // Windows: terminate only this Python process.
      await closed;
    },
  };
  sims.push(sim);
  await expect.poll(() => {
    if (exited) throw new Error(`Simulator exited during startup: ${stderr}`);
    return fs.existsSync(readyFile);
  }).toBe(true);
  const ready = JSON.parse(fs.readFileSync(readyFile, 'utf8'));
  expect(ready).toMatchObject({ host: '127.0.0.1', machine_id: machineId, model: 'VE3668N', channels: 1 });
  expect(ready.port).toBeGreaterThan(0);
  return Object.assign(sim, ready);
}

async function closeElectron(app) {
  const child = app.process();
  let watchdog;
  try {
    await Promise.race([app.close(), new Promise((_, reject) => {
      watchdog = setTimeout(() => reject(new Error('Isolated Electron fixture did not shut down cleanly')), 12_000);
    })]);
    expect(child.exitCode).toBe(0);
  } catch (error) {
    // Only on failure: a native safe-exit dialog can otherwise leave the
    // disposable Electron process and its sidecar running after the test.
    if (child.exitCode === null) {
      spawnSync('taskkill.exe', ['/PID', String(child.pid), '/T', '/F'], { windowsHide: true, timeout: 5_000 });
    }
    throw error;
  } finally {
    clearTimeout(watchdog);
  }
}

async function openHardware(page) {
  await button(nav(page), '硬件').click();
  await page.getByRole('menuitem', exact('采集硬件')).click();
  return page.getByRole('region', exact('采集硬件'));
}

async function saveEndpoint(page, hardware, sim, add) {
  await button(hardware, '网口设备').click();
  const modal = page.getByRole('dialog', exact('网口设备'));
  if (add) {
    await expect(modal.getByRole('textbox', exact('地址 1'))).toHaveValue('192.168.1.199');
    await button(modal, '添加地址').click();
    await modal.getByRole('textbox', exact('地址 2')).fill(sim.host);
    await button(modal, '移除地址 1').click();
  }
  await expect(modal.getByRole('textbox', exact('地址 1'))).toHaveValue(sim.host);
  await modal.getByRole('textbox', exact('端口 1')).fill(String(sim.port));
  await button(modal, '保存').click();
  await expect(modal).toBeHidden();
}

async function setUpConfig(page, rowName) {
  await button(nav(page), '配置').click();
  await button(page, '新建').click();
  const create = page.getByRole('dialog', exact('新建配置'));
  await create.getByLabel('配置名称').fill(name);
  await button(create, '保存').click();
  await expect(create).toBeHidden();
  const editor = page.getByRole('region', exact('测试配置管理'));
  await button(editor, name).click();
  const hardware = editor.getByRole('combobox', exact('受管输入硬件'));
  await hardware.selectOption({ label: `${rowName} · dyblue · 51200 Hz` });
  await editor.getByRole('checkbox', exact('输入1')).check();
  await editor.getByLabel('录音时长（秒）').fill('2');
  await editor.getByLabel('分析时长（秒）').fill('1');
  await button(editor, '保存配置').click();
  await expect(editor.getByText('配置已保存。', { exact: false })).toBeVisible();

  // Explicitly enable a Z-weighted Leq verdict, so a completed result must
  // include measured calibrated SPL rather than a no-result analysis.
  await button(editor, '输入 1 声学参数').click();
  const metrics = page.getByRole('dialog', exact('声学参数'));
  await metrics.getByLabel('SPL 计权', { exact: true }).selectOption('Z');
  await metrics.getByRole('checkbox', exact('启用 Leq 上限')).check();
  await metrics.getByLabel('Leq 上限（dB SPL）', { exact: true }).fill('120');
  await button(metrics, '保存').click();
  await expect(metrics).toBeHidden();
  await button(page, '选择使用配置').click();
  const chooser = page.getByRole('dialog', exact('配置选择'));
  await chooser.getByRole('checkbox', { name: new RegExp(`^${name}`) }).check();
  await button(chooser, '确定').click();
  await expect(chooser).toBeHidden();
}

async function workorder(page, barcode) {
  const sn = page.getByLabel('条码 SN', { exact: true });
  if (!await sn.isVisible()) await page.getByText('手动工单输入', { exact: true }).click();
  await sn.fill(barcode);
  await page.getByLabel('产品型号', { exact: true }).fill('VE3668N');
}

test('real Dyblue calibration, saved SPL, in-flight TCP drop and offline rescan', async ({}, info) => {
  test.setTimeout(90_000);
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-dyblue-'));
  const installation = path.join(root, 'installation');
  const application = path.join(installation, 'desktop');
  const data = path.join(installation, 'data');
  const profile = path.join(root, 'profile');
  const scratch = path.join(root, 'scratch');
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
    !/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|PYTHONPATH|PYTHONSTARTUP|TEMP|TMP)$/i.test(key)));
  Object.assign(env, {
    JINGCHEN_BASE_DIR: installation, APP_DB_PATH: path.join(root, 'settings.db'),
    JINGCHEN_BACKEND_PATH: backend, JINGCHEN_SMOKE_TEST: '1', ELECTRON_RENDERER_URL: '',
    TEMP: scratch, TMP: scratch, PYTHONDONTWRITEBYTECODE: '1',
  });
  const sims = [];
  let app;
  const observed = {};
  try {
    for (const dir of [application, data, scratch]) fs.mkdirSync(dir, { recursive: true });
    for (const entry of ['dist', 'dist-electron', 'package.json']) {
      fs.cpSync(path.join(desktop, entry), path.join(application, entry), { recursive: true });
    }
    seedEmptyDatabases(env, data);
    const normal = await runSimulator(root, env, sims);
    app = await electron.launch({
      executablePath: require('electron'), cwd: root, env,
      args: [application, '--disable-gpu', '--use-fake-device-for-media-stream', `--user-data-dir=${profile}`],
    });
    const page = await app.firstWindow();
    page.setDefaultTimeout(10_000);
    await expect(page).toHaveURL('app://desktop/index.html');
    await app.evaluate(({ BrowserWindow }) => {
      const [window] = BrowserWindow.getAllWindows();
      window.webContents.setBackgroundThrottling(false);
      window.showInactive(); // allow Playwright's animation-frame actionability checks on Windows
    });
    const status = await page.evaluate(() => window.backend.invoke('system.status'));
    expect(status.database).toMatchObject({ ready: true, schema: 'develop' });
    expect(path.resolve(status.database.path).toLowerCase()).toBe(env.APP_DB_PATH.toLowerCase());
    expect(status.capabilities.develop_manual_recording).toBe(true);
    await page.getByLabel('权限').selectOption('管理员');
    await page.getByLabel('账号').fill('fixture_admin');
    await page.getByLabel('密码').fill(password);
    await button(page, '登 录').click();
    await expect(nav(page)).toBeVisible();

    const rowName = '输入 1';
    const row = page.getByRole('row', exact(`${rowName}通道行`));
    const range = row.getByRole('combobox', exact(`${rowName}量程`));
    const sensitivity = row.getByRole('spinbutton', exact(`${rowName}灵敏度`));
    const device = row.getByRole('combobox', exact(`${rowName}设备`));
    const statusCell = row.locator('[data-column="status"]');
    await test.step('Discover and bind at 51200 Hz, then apply a measured 94 dB calibration at ±2.5 V', async () => {
      const hardware = await openHardware(page);
      await saveEndpoint(page, hardware, normal, true);
      await button(hardware, '新增输入').click();
      const protocol = row.getByRole('combobox', exact(`${rowName}协议`));
      await protocol.selectOption({ label: 'dyblue' });
      const discovered = device.locator(`option[value="dyblue:${machineId}"]`);
      await expect(discovered).toHaveText(`VE3668N (${normal.host}:${normal.port})`);
      await device.selectOption(`dyblue:${machineId}`);
      // The hardware workbench labels an online bound device 已映射.
      await expect(statusCell).toHaveText('已映射');
      await expect(row.getByRole('combobox', exact(`${rowName}采样率`))).toHaveValue('51200');
      await range.selectOption('2.5');
      await expect(range).toHaveValue('2.5');
      await button(row, `${rowName}校准`).click();
      const calibration = page.getByRole('dialog', exact('通道校准'));
      await button(calibration, '校准设置…').click();
      await expect(calibration.getByLabel('采集卡量程')).toHaveValue('2.5');
      await calibration.getByLabel('校准器级别').selectOption('94');
      await expect(calibration.getByLabel('频率', { exact: true })).toHaveValue('1000');
      await button(calibration, '返回').click();
      // 0.05 Vrms / (20 µPa × 10^(94/20)) ≈ 49.88 mV/Pa.
      const started = Date.now();
      await calibration.getByRole('button', { name: /^(开始|重新)校准$/ }).click();
      const apply = button(calibration, '应用校准');
      await expect(apply).toBeEnabled({ timeout: 18_000 });
      const candidate = parseFloat(await calibration.getByLabel('候选灵敏度').innerText());
      expect(candidate).toBeCloseTo(49.88, 0);
      await apply.click();
      await expect(calibration.getByRole('status')).toHaveText('结果已应用');
      observed.calibratedInMs = Date.now() - started;
      await button(calibration, '关闭').click();
      await expect(row.getByText('录音校准', { exact: true })).toBeVisible();
      await button(nav(page), '测试').click();
      await openHardware(page); // remount and load persisted workbench and calibration
      await expect(row.getByText('录音校准', { exact: true })).toBeVisible();
      await expect(range.locator(':checked')).toHaveText('±2.5 V');
      observed.sensitivityMvPa = Number(await sensitivity.inputValue());
      expect(observed.sensitivityMvPa).toBeCloseTo(49.88, 0);
    });

    await test.step('Create and select a single-channel Dyblue test configuration', async () => {
      await setUpConfig(page, rowName);
    });

    const history = page.getByTestId('develop-run-history');
    const cards = history.locator('.develop-run-card');
    const completed = cards.filter({ has: page.locator('.develop-run-conclusion').getByText(/^(通过|不通过)$/) });
    const start = page.getByRole('button', { name: /开始测试/ });
    const panel = page.locator('.control-panel');
    const captureStatus = () => page.evaluate(() => window.backend.invoke('develop.capture_status'));
    let saved;
    let goodRun;
    await test.step('Manually record and verify the saved ~94 dB SPL history card', async () => {
      await button(nav(page), '测试').click();
      await expect(history.getByText('本批没有运行记录。')).toBeVisible();
      await workorder(page, 'DYBLUE-GOOD');
      const started = Date.now();
      await start.click();
      await expect(panel.getByText('分析已保存', { exact: true })).toBeVisible({ timeout: 25_000 });
      await expect(completed).toHaveCount(1);
      await expect(completed).toContainText('· DYBLUE-GOOD');
      await expect(completed).not.toContainText('SN：');
      const average = completed.getByRole('table', { name: '检测结果明细' }).getByRole('row').filter({ hasText: '声压级' }).getByRole('cell').first();
      await expect(average).toHaveText(/^\d+\.\d+ dB SPL$/);
      observed.splDb = parseFloat(await average.innerText());
      expect(observed.splDb).toBeGreaterThanOrEqual(93);
      expect(observed.splDb).toBeLessThanOrEqual(95);
      observed.savedInMs = Date.now() - started;
      goodRun = await captureStatus();
      expect(goodRun).toMatchObject({ phase: 'saved', durable_frames: 102400, audio_id: expect.any(String) });
      observed.completedBeforeDrop = await completed.count();
      saved = publishedResults(env, data);
      expect(saved).toEqual({
        audio: [[goodRun.run_id, goodRun.audio_id, 102400]],
        completed: [[goodRun.run_id]],
        analyses: [[goodRun.run_id, 'SUCCEEDED']],
        files: [expect.stringMatching(/\.json\.zlib$/)],
      });
    });

    async function pointTo(sim) {
      // Update the configured endpoint through the UI. Distinct ephemeral
      // ports avoid a rebinding race; saving retires the old resident source.
      const hardware = await openHardware(page);
      await saveEndpoint(page, hardware, sim, false);
      await expect(device.locator(':checked')).toHaveText(`VE3668N (${sim.host}:${sim.port})`);
      await expect(statusCell).toHaveText('已映射');
      await button(nav(page), '测试').click();
    }

    async function waitForIncompleteCapture() {
      let active;
      await expect.poll(async () => {
        active = await captureStatus();
        return {
          phase: active.phase,
          incompletePrefix: active.received_frames > 0 && active.received_frames < active.target_frames,
        };
      }, { intervals: [20, 40, 50], timeout: 4000 }).toEqual({ phase: 'capturing', incompletePrefix: true });
      return active;
    }

    async function expectFault(started, previousRunId) {
      await expect(panel.getByText('录音未完成', { exact: true })).toBeVisible();
      const error = panel.getByRole('alert');
      await expect(error).toContainText(/故障.*DeviceError/);
      const detail = await error.innerText();
      const elapsedMs = Date.now() - started;
      const failed = await captureStatus();
      expect(failed).toMatchObject({ phase: 'failed', target_frames: 102400, run_id: expect.any(String) });
      expect(failed.run_id).not.toBe(previousRunId);
      expect(failed.audio_id ?? null).toBeNull();
      await button(history, '刷新').click();
      await expect(button(history, '刷新')).toBeEnabled();
      await expect(completed).toHaveCount(observed.completedBeforeDrop);
      await expect(completed).toContainText('· DYBLUE-GOOD');
      expect(publishedResults(env, data)).toEqual(saved);
      return {
        runId: failed.run_id, elapsedMs, detail, completedCount: await completed.count(),
        receivedFrames: failed.received_frames,
      };
    }

    await test.step('Drop the data socket during recording without saving a result', async () => {
      // 500 ms at 51,200 Hz allows the recording window to attach before dropping.
      const dropFrames = 25_600;
      const dropping = await runSimulator(root, env, sims, `drop_after_frames:${dropFrames}`);
      expect(dropping.port).not.toBe(normal.port);
      await pointTo(dropping);
      await workorder(page, 'DYBLUE-DROP-SIMULATED');
      expect(dropping.output).not.toContain('dropped data connection');
      const started = Date.now();
      await start.click();
      const active = await waitForIncompleteCapture();
      await expect.poll(() => dropping.output).toContain(`dropped data connection after ${dropFrames} frames`);
      const failed = await expectFault(started, goodRun.run_id);
      expect(failed.runId).toBe(active.run_id);
      expect(failed.receivedFrames).toBeGreaterThanOrEqual(active.received_frames);
      expect(failed.receivedFrames).toBeLessThan(active.target_frames);
      expect(failed.receivedFrames).toBeLessThanOrEqual(dropFrames);
      expect(runTerminal(env, data, failed.runId)).toEqual(['FAILED', 'CAPTURE_FAILED']);
      observed.simulatorDrop = { wireFrames: dropFrames, activeReceivedFrames: active.received_frames, ...failed };
      await dropping.stop();
    });

    await test.step('Disconnect an active recording manually, then rescan offline', async () => {
      await pointTo(normal);
      await workorder(page, 'DYBLUE-DROP-ACTIVE');
      await start.click();
      const active = await waitForIncompleteCapture();
      observed.framesBeforeDisconnect = active.received_frames;
      const started = Date.now();
      await normal.stop();
      observed.activeDrop = await expectFault(started, observed.simulatorDrop.runId);
      expect(observed.activeDrop.runId).toBe(active.run_id);

      const offlineHardware = await openHardware(page);
      const refresh = button(offlineHardware, '刷新设备');
      await refresh.click();
      await expect(statusCell).toHaveText('离线');
      await expect(device).toHaveValue(`dyblue:${machineId}`);
      // Dyblue publishes independently of the native scans. Let all hosts
      // finish before asking Electron to perform its safe backend shutdown.
      await expect(refresh).toBeEnabled({ timeout: 10_000 });
    });
    console.log(JSON.stringify(observed));
    await info.attach('dyblue-observations', { body: JSON.stringify(observed, null, 2), contentType: 'application/json' });
  } finally {
    try { if (app) await closeElectron(app); }
    finally {
      await Promise.all(sims.map(sim => sim.stop()));
      fs.rmSync(root, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
    }
  }
});
