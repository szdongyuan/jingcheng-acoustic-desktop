'use strict';

// Serial real-device develop E2E verification for Iteration 1:
// - Captures Run 1, verifies channel-specific playback dropdown [0, 2] in history card
// - Updates timing WITHOUT restarting backend (verifies idle resident source recycling)
// - Starts long Run 2 and while Run 2 is actively capturing:
//   1) clicks completed Run 1 -> unfollows live view and opens historical charts
//   2) commits manual judgment (异响) on Run 1 during active capture
//   3) clicks 跟随最新 -> returns to live capture view while Run 2 completes cleanly
// - Opens Archive review modal toolbar, inspects inline playback + metadata + prev/next navigation
const { test, expect, _electron: electron } = require('@playwright/test');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { setTimeout: pause } = require('node:timers/promises');

const desktop = path.dirname(__dirname);
const backend = process.env.JINGCHEN_DEVELOP_TEST_BACKEND
  || path.resolve(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const PASSWORD = 'review-disposable-password';
const SAMPLE_RATE = 48000;

test.skip(process.platform !== 'win32', 'Dongyuan WASAPI hardware E2E requires Windows');

function buildIsolatedEnv(root) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!value) continue;
    if (/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|PYTHONPATH|PYTHONSTARTUP|TEMP|TMP)$/i.test(key)) continue;
    env[key] = value;
  }
  const application = path.join(root, 'application');
  const scratch = path.join(root, 'scratch');
  return Object.assign(env, {
    APP_DB_PATH: path.join(root, 'database', 'settings.db'),
    JINGCHEN_BASE_DIR: application,
    JINGCHEN_BACKEND_PATH: backend,
    JINGCHEN_SMOKE_TEST: '1',
    TEMP: scratch,
    TMP: scratch,
  });
}

function seedIsolatedDatabase(root) {
  const seedScript = `
import hashlib, json, sqlite3, sys
sys.path.insert(0, ${JSON.stringify(path.join(desktop, 'tests'))})
from fixture_schema import CONFIG_TABLES, create_run_tables, create_settings_tables, ensure_builtin_malfunction_type, get_mac_address, insert_row

db_path, run_db_path = sys.argv[1:]
mac = get_mac_address()
conn = sqlite3.connect(db_path)
try:
    conn.execute("PRAGMA foreign_keys=ON")
    create_settings_tables(conn, CONFIG_TABLES)
    with conn:
        digest = hashlib.sha1((mac + "fixture_admin" + ${JSON.stringify(PASSWORD)}).encode()).hexdigest()
        insert_row(conn, "users_table", user_name="fixture_admin", password=digest, access_level="Admin")
        insert_row(
            conn, "test_config_table",
            config_id=101, config_name="复核并发测试配置",
            record_duration=0.8, analysis_duration=0.6,
            analysis_window_offset_ms=50, allow_incomplete_recording_analysis=0,
            scan_triggers_test=0, plc_id=None,
            selected_channels=json.dumps([0, 2]), vibration_view_channel_index=2,
            fault_types_json="[]", manual_judgment_buttons_visible=1,
        )
        for ch in [0, 2]:
            insert_row(
                conn, "channel_config_table",
                config_id=101, channel_index=ch,
                stft_score_enabled=1, loudness_unit="sone",
                spl_average_upper_enabled=1, spl_average_upper_limit=150.0,
                loudness_average_upper_enabled=1, loudness_average_upper_limit=500.0,
                fft_band_limits="[]", oct_band_limits="[]",
            )
        ensure_builtin_malfunction_type(conn)
finally:
    conn.close()

run_conn = sqlite3.connect(run_db_path)
try:
    run_conn.execute("PRAGMA foreign_keys=ON")
    create_run_tables(run_conn)
    run_conn.commit()
finally:
    run_conn.close()
`;
  const run = spawnSync('python', [
    '-X', 'utf8', '-c', seedScript,
    path.join(root, 'database', 'settings.db'),
    path.join(root, 'application', 'data', 'run_v2.db'),
  ], { encoding: 'utf8', windowsHide: true, timeout: 15_000 });
  if (run.error) throw run.error;
  assert.equal(run.status, 0, run.stderr);
}

test('develop 在途录音期间可查看并人工判定历史记录且支持零重启切换时长及归档复核工具栏', async () => {
  test.setTimeout(120_000);
  assert.ok(fs.existsSync(backend), `missing backend executable: ${backend}`);
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-develop-review-e2e-'));
  const application = path.join(root, 'application');
  const appPath = path.join(application, 'desktop');
  const profile = path.join(root, 'profile');
  const env = buildIsolatedEnv(root);

  let electronApp;
  let electronProcess;
  let failed = false;

  try {
    for (const dir of [
      path.join(root, 'database'),
      path.join(root, 'scratch'),
      path.join(application, 'data'),
      appPath,
      profile,
    ]) fs.mkdirSync(dir, { recursive: true });

    for (const entry of ['dist', 'dist-electron', 'package.json']) {
      fs.cpSync(path.join(desktop, entry), path.join(appPath, entry), { recursive: true });
    }
    seedIsolatedDatabase(root);

    electronApp = await electron.launch({
      executablePath: require('electron'),
      args: [
        appPath, '--disable-gpu', '--force-device-scale-factor=1',
        '--use-fake-device-for-media-stream', `--user-data-dir=${profile}`,
      ],
      cwd: root,
      env,
      timeout: 25_000,
    });
    electronProcess = electronApp.process();

    const page = await electronApp.firstWindow({ timeout: 20_000 });
    page.setDefaultTimeout(20_000);
    await electronApp.evaluate(({ BrowserWindow }) => {
      const win = BrowserWindow.getAllWindows()[0];
      win.webContents.setBackgroundThrottling(false);
      if (win.isMaximized()) win.unmaximize();
      win.setContentSize(1440, 1080);
      if (!win.isVisible()) win.showInactive();
    });

    await page.getByLabel('权限').selectOption('管理员');
    await page.getByLabel('账号').fill('fixture_admin');
    await page.getByLabel('密码').fill(PASSWORD);
    await page.getByRole('button', { name: '登 录' }).click();
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();

    const rpc = (method, params = {}) => page.evaluate(
      ([m, p]) => window.backend.invoke(m, p),
      [method, params],
    );

    const inputDevices = await rpc('devices.enumerate', { host: 'Wasapi' });
    const dongyuanIn = inputDevices.find(d => /dongyuan/i.test(d.name));
    expect(dongyuanIn, `Dongyuan WASAPI input not found in ${JSON.stringify(inputDevices)}`).toBeTruthy();

    const reg = await rpc('devices.register_managed_input', {
      host: 'Wasapi',
      device_id: dongyuanIn.id,
      alias: '董源 6CH 复核',
      sample_rate: SAMPLE_RATE,
      channels: 6,
    });
    let hwRev = reg.managed_input.hardware_revision;
    let calRev = reg.managed_input.calibration_revision;
    const hwId = reg.managed_input.hardware_id;
    for (const ch of [0, 2]) {
      const savedCal = await rpc('devices.save_managed_calibration', {
        hardware_id: hwId,
        expected_hardware_revision: hwRev,
        expected_calibration_revision: calRev,
        channel_index: ch,
        correction_db: 0,
      });
      hwRev = savedCal.managed_input.hardware_revision;
      calRev = savedCal.managed_input.calibration_revision;
    }
    const boundIn = await rpc('devices.bind_native_input', {
      hardware_id: hwId,
      expected_hardware_revision: hwRev,
      expected_binding_revision: null,
      host: 'Wasapi',
      device_id: dongyuanIn.id,
    });
    expect(boundIn.state).toBe('bound');

    const outputDevices = await rpc('devices.enumerate_output', { host: 'Wasapi' });
    const dongyuanOut = outputDevices.find(d => /dongyuan/i.test(d.name));
    expect(dongyuanOut, `Dongyuan WASAPI speaker not found in ${JSON.stringify(outputDevices)}`).toBeTruthy();

    const inSnap = await rpc('config.input_status', { config_id: '101' });
    await rpc('config.update_input', {
      config_id: '101',
      revision: inSnap.revision,
      input: {
        hardware_id: hwId,
        expected_hardware_revision: hwRev,
        selected_channels: [0, 2],
        vibration_view_channel_index: 2,
        monitor_channel_index: 0,
        monitor_gain_db: 0,
        clear_incompatible_golden: false,
      },
    });
    const outSnap = await rpc('config.output_status', { config_id: '101' });
    await rpc('config.update_output', {
      config_id: '101',
      revision: outSnap.revision,
      output: { host: 'Wasapi', device_id: dongyuanOut.id, sample_rate: SAMPLE_RATE },
    });

    await rpc('fault_types.add', { number: 'F01', name: '异响', notes: '复核故障' });
    const faultSnap = await rpc('config.fault_types', { config_id: '101' });
    const { config_name: _unused, ...expectedFault } = faultSnap;
    await rpc('config.update_fault_types', {
      config_id: '101',
      expected: expectedFault,
      fault_types: ['不良', '异响'],
      manual_judgment_buttons_visible: true,
    });

    const navigation = page.getByRole('navigation', { name: '主导航' });
    await navigation.getByRole('button', { name: '配置', exact: true }).click();
    await page.getByRole('button', { name: '选择使用配置', exact: true }).click();
    const chooser = page.getByRole('dialog', { name: '配置选择', exact: true });
    await chooser.locator('[data-config-id="101"]').getByRole('checkbox').check();
    await chooser.getByRole('button', { name: '确定', exact: true }).click();
    await expect(chooser).toHaveCount(0);

    await navigation.getByRole('button', { name: '测试', exact: true }).click();
    await expect(page.getByRole('button', { name: /开始测试/ })).toBeEnabled();

    // Step A: Run 1 (short 0.8s) + verify history playback selector exposes channels [0, 2] -> 通道 1, 通道 3.
    await page.getByRole('button', { name: /开始测试/ }).click();
    let run1Id;
    await expect.poll(async () => {
      const cap = await rpc('develop.capture_status');
      const found = (cap.runs ?? []).find(r => r.phase === 'saved');
      if (found) {
        run1Id = found.run_id;
        return true;
      }
      return false;
    }, { timeout: 25_000 }).toBe(true);
    await expect(page.getByText('分析已保存', { exact: true })).toBeVisible({ timeout: 25_000 });

    const history = page.getByRole('complementary', { name: '结果历史' });
    const run1Card = history.locator('.develop-run-card').filter({
      has: page.getByRole('button', { name: `选择运行 ${run1Id}`, exact: true }),
    });
    await expect(run1Card).toBeVisible();
    await run1Card.getByRole('button', { name: `选择运行 ${run1Id}`, exact: true }).click();
    const playbackSelect = run1Card.getByLabel('回放声道', { exact: true });
    await expect(playbackSelect).toBeVisible();
    await expect(playbackSelect).toHaveValue('0');
    await expect(playbackSelect.locator('option')).toHaveText(['全部通道', '通道 1', '通道 3']);

    // Step B: Update timing to 6.0s without restarting backend, start Run 2, and judge Run 1 during active capture.
    const cfgDetail = await rpc('config.get', { config_id: '101' });
    const cfg = cfgDetail.config;
    await rpc('config.update_timing', {
      config_id: '101',
      expected: {
        config_name: cfg.config_name,
        record_duration: cfg.record_duration,
        analysis_duration: cfg.analysis_duration,
        analysis_window_offset_ms: cfg.analysis_window_offset_ms,
        allow_incomplete_recording_analysis: cfg.allow_incomplete_recording_analysis,
        updated_time: cfg.updated_time ?? null,
      },
      timing: {
        record_seconds: '6.0',
        analysis_seconds: '5.0',
        analysis_window_offset_ms: 50,
        allow_incomplete_recording_analysis: false,
      },
    });

    await page.getByRole('button', { name: /开始测试/ }).click();
    let run2Id;
    await expect.poll(async () => {
      const cap = await rpc('develop.capture_status');
      const found = (cap.runs ?? []).find(r => r.run_id !== run1Id && r.phase === 'capturing');
      if (found) {
        run2Id = found.run_id;
        return true;
      }
      return false;
    }, { timeout: 15_000 }).toBe(true);

    await expect(page.locator('.industrial-statusbar')).toContainText('采集：录音中');
    const followBtn = history.getByRole('button', { name: '跟随最新', exact: true });
    await expect(followBtn).toHaveAttribute('aria-pressed', 'true');

    // Click Run 1 card while Run 2 is actively capturing -> switches off live view & allows manual judgment!
    await run1Card.getByRole('button', { name: `选择运行 ${run1Id}`, exact: true }).click();
    await expect(followBtn).toHaveAttribute('aria-pressed', 'false');
    await expect(run1Card.locator('.develop-run-manual-grid')).toBeVisible();
    const faultBtn = run1Card.locator('.develop-run-manual-grid').getByRole('button', { name: '异响', exact: true });
    await expect(faultBtn).toBeEnabled({ timeout: 10_000 });
    await faultBtn.click();
    await expect(run1Card.getByText('人工判定已保存。')).toBeVisible({ timeout: 10_000 });
    await expect(run1Card.locator('.develop-run-conclusion')).toHaveText('不通过：异响');

    // Confirm Run 2 is still capturing (or completed cleanly) without error, then click 跟随最新 to return to live view.
    const midStatus = await rpc('develop.capture_status');
    const midRun2 = (midStatus.runs ?? []).find(r => r.run_id === run2Id);
    expect(midRun2 && ['capturing', 'saving', 'saved'].includes(midRun2.phase)).toBe(true);

    await followBtn.click();
    await expect(followBtn).toHaveAttribute('aria-pressed', 'true');

    // Wait for Run 2 to finish cleanly and complete initial analysis.
    await expect.poll(async () => {
      const cap = await rpc('develop.capture_status');
      const found = (cap.runs ?? []).find(r => r.run_id === run2Id);
      if (found && found.phase === 'saved') {
        expect(found.target_frames).toBe(Math.round(SAMPLE_RATE * 6.0));
        expect(found.durable_frames).toBe(found.target_frames);
        expect(found.volatile_recovery_blocks).toBe(0);
        return true;
      }
      return false;
    }, { timeout: 30_000 }).toBe(true);
    await expect(page.getByText('分析已保存', { exact: true })).toBeVisible({ timeout: 25_000 });

    // Step C: Archive review modal toolbar + inline playback + prev/next navigation.
    await navigation.getByRole('button', { name: '数据管理', exact: true }).click();
    const viewButtons = page.locator('tbody tr').getByRole('button', { name: '查看分析结果', exact: true });
    await expect(viewButtons).toHaveCount(2);
    await viewButtons.first().click();

    const modal = page.getByRole('dialog', { name: '历史分析结果', exact: true });
    const toolbar = modal.locator('.develop-archive-review-toolbar');
    await expect(toolbar).toBeVisible();
    await expect(toolbar.getByRole('button', { name: '修改故障类型', exact: true })).toBeVisible();
    const archivePlaybackSelect = toolbar.getByLabel('回放声道', { exact: true });
    await expect(archivePlaybackSelect).toBeVisible();
    await expect(archivePlaybackSelect).toHaveValue('0');
    await expect(archivePlaybackSelect.locator('option')).toHaveText(['全部通道', '通道 1', '通道 3']);

    await toolbar.getByRole('button', { name: '下一条', exact: true }).click();
    await expect(toolbar).toContainText('NG');
    await expect(toolbar).toContainText('故障类型：异响');
    await modal.press('ArrowLeft');
    await expect(toolbar).toContainText('故障类型：良品');
    await modal.getByRole('button', { name: '关闭', exact: true }).click();
    await expect(modal).toHaveCount(0);
  } catch (error) {
    failed = true;
    console.error('[Capture Review E2E failure]', error?.stack || error);
    throw error;
  } finally {
    if (electronApp) {
      if (failed) {
        let timer;
        try {
          await Promise.race([
            electronApp.close(),
            new Promise((_, reject) => { timer = setTimeout(() => reject(new Error('close timed out')), 10_000); }),
          ]);
        } catch {
          if (electronProcess && electronProcess.exitCode === null && electronProcess.signalCode === null) {
            try { electronProcess.kill('SIGKILL'); } catch {}
          }
        } finally {
          clearTimeout(timer);
        }
        await pause(300);
      } else {
        await electronApp.close();
        expect(electronProcess.exitCode).toBe(0);
      }
    }
    try {
      fs.rmSync(root, { recursive: true, force: true, maxRetries: 15, retryDelay: 200 });
    } catch (cleanupError) {
      console.warn('[Capture Review E2E cleanup warning]', cleanupError.message);
    }
  }
});
