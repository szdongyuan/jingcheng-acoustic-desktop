const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { execFile, spawn, spawnSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const { promisify } = require('node:util');
const { test, expect } = require('@playwright/test');
const { _electron: electron } = require('playwright');
const { fakeStation } = require('./fake-s7.cjs');
const { fakeModbusMeter } = require('./fake-modbus-meter.cjs');

const desktop = path.resolve(__dirname, '..');
const backend = path.join(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const calibratedZReading = /^(?:-?\d+\.\d+ dB\(Z\)|当前采样窗口无有效声压信号)$/;
const rawBatchFault = { barcode: 'PW/RAW-BATCH-FAULT', frame: 96_000 };
const mixedPcmFaultBarcode = 'PW/MIXED-PCM-FAULT';
const mixedPcmFaultFrame = 120_000;
const unknownPcmFaultBarcode = 'PW/UNKNOWN-PCM-FAULT';
const unknownPcmFaultFrame = 120_000;

test.skip(process.platform !== 'win32', 'WASAPI 和 ASIO 手动录音在 Windows 上运行');

function monoPcm16Wav(sampleRate, frames) {
  const wav = Buffer.alloc(44 + frames * 2);
  wav.write('RIFF', 0);
  wav.writeUInt32LE(wav.length - 8, 4);
  wav.write('WAVEfmt ', 8);
  wav.writeUInt32LE(16, 16);
  wav.writeUInt16LE(1, 20);
  wav.writeUInt16LE(1, 22);
  wav.writeUInt32LE(sampleRate, 24);
  wav.writeUInt32LE(sampleRate * 2, 28);
  wav.writeUInt16LE(2, 32);
  wav.writeUInt16LE(16, 34);
  wav.write('data', 36);
  wav.writeUInt32LE(wav.length - 44, 40);
  return wav;
}

function resolvePackagedFixture(executable) {
  expect(path.isAbsolute(executable) && path.parse(executable).root.length > 1).toBe(true);
  const launcher = fs.realpathSync(executable);
  expect(path.extname(launcher).toLowerCase()).toBe('.exe');
  expect(fs.statSync(launcher).isFile()).toBe(true);
  const resources = fs.realpathSync(path.join(path.dirname(launcher), 'resources'));
  expect(fs.existsSync(path.join(resources, 'app.asar')) || fs.existsSync(path.join(resources, 'app', 'package.json'))).toBe(true);
  const packagedBackend = fs.realpathSync(path.join(resources, 'backend', 'jingchen-backend.exe'));
  expect(path.relative(path.dirname(launcher), packagedBackend).toLowerCase())
    .toBe(path.join('resources', 'backend', 'jingchen-backend.exe'));
  expect(fs.statSync(packagedBackend).isFile()).toBe(true);
  return { launcher, resources, backend: packagedBackend };
}

async function withFixture(dongyuan, run, fixtureMode = null, {
  isolateScratch = false, rawCaptureFault = null, mixedCaptureFault = false, unknownCaptureFault = false,
  packagedExecutable,
} = {}) {
  const packaged = packagedExecutable ? resolvePackagedFixture(packagedExecutable) : null;
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-playwright-'));
  const hardwareFixture = path.join(root, 'dongyuan');
  const installation = dongyuan ? path.join(hardwareFixture, 'application') : path.join(root, 'installation');
  const application = path.join(installation, 'desktop');
  const database = dongyuan ? path.join(hardwareFixture, 'sqlite', 'fixture.db') : path.join(root, 'isolated.db');
  let app;
  let completed = false;
  try {
    const inherited = { ...process.env };
    for (const name of Object.keys(inherited)) {
      if (/^JINGCHEN_TEST_(RAW_REJECT|MIXED_FAIL|UNKNOWN_FAIL)_(AT_FRAME|BARCODE)$/i.test(name)) delete inherited[name];
      if (packaged && /^(JINGCHEN_BACKEND_PATH|JINGCHEN_BASE_DIR|APP_DB_PATH|JINGCHEN_CAPTURE_DIAGNOSTICS|JINGCHEN_SMOKE_TEST|ELECTRON_RENDERER_URL|ELECTRON_RUN_AS_NODE|TEMP|TMP)$/i.test(name)) {
        delete inherited[name];
      }
    }
    // App data is resolved from the installation, independently of the DB
    // override. Keep both in the test directory, including future success cases.
    const fixtureArgs = dongyuan
      ? [path.join(desktop, '..', 'scripts', 'verify_dongyuan_manual_recording.py'), '--prepare', hardwareFixture, '--backend', packaged?.backend ?? backend, '--test-limit']
      : [path.join(__dirname, 'create_fixture.py'), database, ...(fixtureMode ? [`--${fixtureMode}`] : [])];
    const fixture = spawnSync('python', fixtureArgs, { encoding: 'utf8', windowsHide: true, env: inherited });
    expect(fixture.status, fixture.stderr || fixture.error?.message).toBe(0);
    if (packaged) {
      fs.mkdirSync(installation, { recursive: true });
    } else {
      fs.mkdirSync(application, { recursive: true });
      for (const entry of ['dist', 'dist-electron', 'package.json']) {
        fs.cpSync(path.join(desktop, entry), path.join(application, entry), { recursive: true });
      }
    }
    const scratch = path.join(root, 'scratch');
    const useScratch = isolateScratch || packaged !== null;
    if (useScratch) fs.mkdirSync(scratch);
    const profile = path.join(root, 'profile');
    const environment = {
      ...inherited,
      ...(useScratch && { TEMP: scratch, TMP: scratch }),
      JINGCHEN_BASE_DIR: installation,
      APP_DB_PATH: database,
      JINGCHEN_CAPTURE_DIAGNOSTICS: '',
      ...(!packaged && { ELECTRON_RENDERER_URL: '', JINGCHEN_BACKEND_PATH: backend, JINGCHEN_SMOKE_TEST: '1' }),
    };
    const faultEnvironment = {
      ...(dongyuan && rawCaptureFault && {
        JINGCHEN_TEST_RAW_REJECT_AT_FRAME: String(rawCaptureFault.frame),
        JINGCHEN_TEST_RAW_REJECT_BARCODE: rawCaptureFault.barcode,
      }),
      ...(dongyuan && mixedCaptureFault && {
        JINGCHEN_TEST_MIXED_FAIL_AT_FRAME: String(mixedPcmFaultFrame),
        JINGCHEN_TEST_MIXED_FAIL_BARCODE: mixedPcmFaultBarcode,
      }),
      ...(dongyuan && unknownCaptureFault && {
        JINGCHEN_TEST_UNKNOWN_FAIL_AT_FRAME: String(unknownPcmFaultFrame),
        JINGCHEN_TEST_UNKNOWN_FAIL_BARCODE: unknownPcmFaultBarcode,
      }),
    };
    async function openFixture(beforeLogin, faults = {}) {
      app = await electron.launch({
        executablePath: packaged?.launcher ?? require('electron'),
        args: [...(packaged ? [] : [application]), '--use-fake-device-for-media-stream', `--user-data-dir=${profile}`],
        ...(packaged && { cwd: scratch }),
        env: { ...environment, ...faults },
      });
      const page = await app.firstWindow();
      if (packaged) {
        await expect(page).toHaveURL('app://desktop/index.html');
        const host = await app.evaluate(({ app: packagedApp }) => ({
          packaged: packagedApp.isPackaged, executable: process.execPath, resources: process.resourcesPath,
          profile: packagedApp.getPath('userData'), backendOverride: process.env.JINGCHEN_BACKEND_PATH ?? null,
          rendererOverride: process.env.ELECTRON_RENDERER_URL ?? null,
        }));
        expect(host).toMatchObject({ packaged: true, backendOverride: null, rendererOverride: null });
        expect(fs.realpathSync(host.executable).toLowerCase()).toBe(packaged.launcher.toLowerCase());
        expect(fs.realpathSync(host.resources).toLowerCase()).toBe(packaged.resources.toLowerCase());
        expect(fs.realpathSync(host.profile).toLowerCase()).toBe(fs.realpathSync(profile).toLowerCase());
        const status = await page.evaluate(() => window.backend.invoke('system.status'));
        expect(status).toMatchObject({
          database: { path: expect.any(String), ready: true }, capabilities: { manual_capture: true, scan_trigger: true },
        });
        expect(fs.realpathSync(status.database.path).toLowerCase()).toBe(fs.realpathSync(database).toLowerCase());
      }
      await page.getByLabel('账号').fill('fixture_admin');
      await page.getByLabel('密码').fill(dongyuan ? 'disposable-dongyuan-password' : 'fixture-password');
      const login = page.getByRole('button', { name: '登 录' });
      if (beforeLogin) {
        await expect(login).toBeEnabled();
        await beforeLogin(app);
      }
      await login.click();
      return page;
    }
    const page = await openFixture(undefined, faultEnvironment);
    const relaunch = async beforeLogin => {
      await app.close();
      app = undefined;
      return openFixture(beforeLogin);
    };
    await run(page, path.join(installation, 'data', 'audio'), { app, root, installation, database, relaunch });
    completed = true;
  } finally {
    const preserveFixture = dongyuan || fixtureMode || packaged;
    if (preserveFixture && !completed) console.error(`验收资料已保留在 ${root}`);
    if (app) {
      const launcher = packaged ? app.process() : null;
      await app.close();
      if (launcher) {
        expect(launcher.exitCode).toBe(0);
        expect(launcher.signalCode).toBeNull();
      }
    }
    if (!preserveFixture || completed) fs.rmSync(root, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}

test('Electron 手动录音沿用旧布局并在配置未绑定时明确失败', async () => {
  test.setTimeout(60_000);
  await withFixture(false, async (page, output) => {
    await expect(page.getByRole('navigation', { name: '主导航' }).getByRole('button')).toHaveText([
      '测试', '数据管理', '配置', 'AI管理', '硬件',
    ]);
    const left = page.locator('.legacy-test-left');
    const charts = page.locator('.legacy-dashboard');
    await expect(left.getByRole('heading')).toHaveText(['工单输入', '控制面板', '今日数据统计', '视频预览']);
    const [leftBox, chartBox] = await Promise.all([left.boundingBox(), charts.boundingBox()]);
    expect(chartBox.x).toBeGreaterThanOrEqual(leftBox.x + leftBox.width);

    const start = page.getByRole('button', { name: /手动开始/ });
    await expect(start).toBeDisabled();
    await page.getByRole('checkbox', { name: /测试配置/ }).check();
    await page.getByPlaceholder('请输入条码').fill('PLAYWRIGHT-SN');
    await page.getByPlaceholder('请输入产品型号').fill('测试型号');
    await expect(start).toBeEnabled();
    await start.click();
    await expect(page.getByText(/录音失败/)).toBeVisible();
    await expect(page.locator('.control-panel')).toContainText(/绑定|配置/);
    await expect(page.getByRole('button', { name: /停止测试/ })).toBeDisabled();
    expect(fs.existsSync(output)).toBe(false);

    await page.getByRole('button', { name: '数据管理', exact: true }).click();
    await page.getByRole('button', { name: '录音核验', exact: true }).click();
    const recovery = page.getByRole('dialog', { name: '录音核验' });
    await recovery.getByLabel('预留请求 ID').fill('playwright-no-record');
    await recovery.getByRole('button', { name: '查询', exact: true }).click();
    await expect(recovery).toContainText('未找到该请求的录音预留收据');
    await recovery.getByRole('button', { name: '关闭录音核验' }).click();
    await page.getByRole('button', { name: '测试', exact: true }).click();
    await expect(page.getByText(/录音失败/)).toBeVisible();
  });
});

test('Electron 从旧库查找中断录音时保留原预留结构', async () => {
  test.setTimeout(60_000);
  await withFixture(false, async (page, _output, { database }) => {
    function registryObjects() {
      const result = spawnSync('python', ['-c', [
        'import json, sqlite3, sys',
        'from pathlib import Path',
        'db = Path(sys.argv[1]).resolve()',
        'assert db.name == "isolated.db" and db.parent.name.startswith("jingchen-playwright-")',
        'with sqlite3.connect(db.as_uri() + "?mode=ro", uri=True) as conn:',
        '    rows = conn.execute("SELECT name, sql FROM sqlite_master WHERE name LIKE ? OR name LIKE ? ORDER BY name",',
        '                        ("capture_reservations_%", "capture_metadata_commits_%")).fetchall()',
        '    print(json.dumps(rows))',
      ].join('\n'), database], { encoding: 'utf8', windowsHide: true });
      expect(result.status, result.stderr || result.error?.message).toBe(0);
      return JSON.parse(result.stdout);
    }
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const before = registryObjects();
    expect(before).toEqual([]);
    await page.getByRole('button', { name: '数据管理', exact: true }).click();
    await page.getByRole('button', { name: '录音核验', exact: true }).click();
    const catalog = page.getByRole('dialog', { name: '录音核验' }).getByRole('region', { name: '中断录音' });
    await catalog.getByRole('button', { name: '查找中断录音' }).click();
    await expect(catalog.getByText('当前数据库没有录音预留索引。')).toBeVisible();
    expect(registryObjects()).toEqual(before);
  });
});

test('Electron 重启恢复配置顺序并核对最新名称，等待操作员启动', async () => {
  test.setTimeout(75_000);
  await withFixture(false, async (page, output, { relaunch }) => {
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const later = await page.evaluate(() => window.backend.invoke('config.create', { config_name: '重启选中项' }));
    await page.locator('.test-config-search').getByRole('button', { name: '搜索' }).click();
    await page.getByRole('checkbox', { name: /^测试配置/ }).check();
    await page.getByRole('checkbox', { name: /^重启选中项/ }).check();
    await page.getByRole('button', { name: '上移 重启选中项' }).click();
    const labels = page.locator('.test-config-selected > span');
    await expect(labels).toHaveText([/^重启选中项/, /^测试配置/]);
    await page.getByPlaceholder('请输入条码').fill('仅当前会话');
    await page.getByPlaceholder('请输入产品型号').fill('仅当前型号');
    await page.evaluate(config_id => window.backend.invoke('config.rename', { config_id, config_name: '最新首选名称' }), later.config_id);

    const reopened = await relaunch();
    await expect(reopened.locator('.test-config-selected > span')).toHaveText([/^最新首选名称/, /^测试配置/]);
    await expect(reopened.getByPlaceholder('请输入条码')).toHaveValue('');
    await expect(reopened.getByPlaceholder('请输入产品型号')).toHaveValue('');
    const state = await reopened.evaluate(async () => {
      const [factory, capture] = await Promise.all([window.backend.invoke('factory.status'), window.backend.invoke('test.capture_status')]);
      return { factory: factory.phase, capture: capture.phase };
    });
    expect(state).toEqual({ factory: 'idle', capture: 'idle' });
    expect(fs.existsSync(output)).toBe(false);
  });
});

async function calibrationStatus(page, jobId) {
  const reply = await page.evaluate(job_id => window.backend.invokeCalibration(
    'devices.calibration_status', job_id ? { job_id } : {},
  ), jobId);
  expect(reply.ok, JSON.stringify(reply)).toBe(true);
  return reply.value;
}

test('Electron 录音校准拒绝未绑定设备并保留既有系数', async () => {
  test.setTimeout(65_000);
  await withFixture(false, async (page, output) => {
    await page.getByRole('button', { name: '硬件', exact: true }).click();
    await page.getByRole('radio', { name: '选择 烟测输入', exact: true }).check();
    const deviation = page.getByRole('textbox', { name: '校准值（Pa/V）' });
    await expect(deviation).toHaveValue('0.5');
    await page.getByRole('combobox', { name: '标准声压', exact: true }).selectOption('114');
    await page.getByRole('button', { name: '录音校准', exact: true }).click();
    await expect.poll(() => calibrationStatus(page)).toMatchObject({
      phase: 'failed', hardware_id: 1, channel_index: 0, reference_db: 114,
      captured_frames: 0, deviation_pa_per_v: null,
      error: { code: 'HARDWARE_REBIND_REQUIRED' },
    });
    await expect(page.getByText(/尚未绑定到本机/)).toBeVisible();
    await expect(deviation).toHaveValue('0.5');
    expect(fs.existsSync(output)).toBe(false);
  });
});

test('Electron 董源录音校准验证取消、精确测量窗与生产录音接管', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(135_000);
  await withFixture(true, async (page, output, { database }) => {
    const choices = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    const configId = choices.choices.find(choice => choice.config_name === '董源手动录音验收').config_id;
    const readHardware = () => page.evaluate(async () => (await window.backend.invoke('devices.list'))
      .find(device => device.alias === '董源手动录音验收'));
    const saved = await readHardware();
    await page.getByRole('button', { name: '硬件', exact: true }).click();
    await page.getByRole('radio', { name: '选择 董源手动录音验收', exact: true }).check();
    const reference = page.getByRole('combobox', { name: '标准声压', exact: true });
    const start = page.getByRole('button', { name: '录音校准', exact: true });
    const cancel = page.getByRole('button', { name: '取消录音校准', exact: true });
    const deviation = page.getByRole('textbox', { name: '校准值（Pa/V）' });

    await expect(reference).toHaveValue('94');
    await start.click();
    let active;
    await expect.poll(async () => {
      active = await calibrationStatus(page);
      return active.phase === 'recording' && active.captured_frames > 0;
    }, { intervals: [40, 80, 150], timeout: 7_000 }).toBe(true);
    expect(active).toMatchObject({
      hardware_id: saved.hardware_id, channel_index: 0, reference_db: 94, target_frames: 240000,
    });
    const refused = await page.evaluate(config_id => window.backend.invokeManualCapture('test.start_manual', {
      config_id, workorder: { barcode: 'CAL-BUSY', product_model: 'BUSY' },
    }), configId);
    expect(refused).toMatchObject({ ok: false, error: { code: 'CAPTURE_BUSY' } });
    await cancel.click();
    await expect.poll(() => calibrationStatus(page, active.job_id)).toMatchObject({
      phase: 'cancelled', deviation_pa_per_v: null,
    });
    const rejectedSave = await page.evaluate(job_id => window.backend.invokeCalibration('devices.calibration_apply', { job_id }), active.job_id);
    expect(rejectedSave).toMatchObject({ ok: false, error: { code: 'CALIBRATION_NOT_READY' } });
    expect((await readHardware()).mic_cal).toEqual(saved.mic_cal);
    expect(fs.existsSync(output)).toBe(false);
    expect(archiveRows(database)).toEqual([]);

    await reference.selectOption('114');
    await start.click();
    let complete;
    await expect.poll(async () => {
      complete = await calibrationStatus(page);
      return ['measured', 'failed'].includes(complete.phase) && complete.job_id !== active.job_id;
    }, { timeout: 12_000 }).toBe(true);
    console.log('董源 WASAPI 校准', {
      phase: complete.phase, capturedFrames: complete.captured_frames, targetFrames: complete.target_frames,
      window: [complete.window_start_frame, complete.window_end_frame],
    });
    expect(complete).toMatchObject({
      hardware_id: saved.hardware_id, channel_index: 0, reference_db: 114,
      target_frames: 240000,
    });
    if (complete.phase === 'measured') {
      expect(complete.captured_frames).toBe(240000);
      expect(complete.window_start_frame).toBe(120000);
      expect(complete.window_end_frame).toBe(168000);
      expect(Number(complete.deviation_pa_per_v) * complete.rms).toBeCloseTo(10, 9);
      const save = page.getByRole('button', { name: '保存实测校准值', exact: true });
      await expect(save).toBeEnabled();
      // An external hardware update rotates the revision even when the
      // operator leaves the alias unchanged.
      await page.evaluate(({ hardware_id, alias }) => window.backend.invoke('devices.rename', { hardware_id, alias }), saved);
      await save.click();
      await expect.poll(() => calibrationStatus(page, complete.job_id)).toMatchObject({
        phase: 'failed', deviation_pa_per_v: null, error: { code: 'STALE_CALIBRATION_TARGET' },
      });
      await expect(save).toHaveCount(0);
    } else {
      expect(complete.error.code).toBe('CALIBRATION_SIGNAL_INVALID');
      expect(complete.captured_frames).toBeLessThanOrEqual(240000);
    }
    // The fixture has no calibrated pressure source. The measured value is
    // inspected without writing a sensitivity derived from ambient samples.
    await expect(deviation).toHaveValue('1.0');
    expect((await readHardware()).mic_cal).toEqual(saved.mic_cal);
    expect(archiveRows(database)).toEqual([]);
    expect(fs.existsSync(output)).toBe(false);

    await page.getByRole('button', { name: '测试', exact: true }).click();
    await page.getByRole('checkbox', { name: /董源手动录音验收/ }).check();
    await page.getByPlaceholder('请输入条码').fill('CAL-NEXT');
    await page.getByPlaceholder('请输入产品型号').fill('录音校准后');
    await page.getByRole('button', { name: /手动开始/ }).click();
    let captured;
    await expect.poll(async () => {
      captured = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      return captured.phase;
    }, { timeout: 15_000 }).toBe('record_committed');
    expect(captured).toMatchObject({ recorded_barcode: 'CAL-NEXT', received_frames: '144000', durable_frames: '144000' });
    expect(fs.readdirSync(output).filter(file => file.endsWith('.WAV'))).toHaveLength(1);
    const { bound_capture: { manifest } } = JSON.parse(fs.readFileSync(captured.manifest_path, 'utf8'));
    const wave = fs.readFileSync(path.join(output, path.basename(manifest.wav_path)));
    expect(wave.toString('ascii', 0, 4)).toBe('RIFF');
    const data = wave.indexOf('data', 12);
    expect(data).toBeGreaterThan(0);
    const pcm = wave.subarray(data + 8);
    expect(pcm.length).toBe(144000 * 2 * 4);
    expect(manifest.payload_digest).toEqual({ frames: 144000, sha256: [...createHash('sha256').update(pcm).digest()] });
    expect(archiveRows(database)).toEqual([expect.arrayContaining(['CAL-NEXT', '录音校准后'])]);
  });
});

test('Electron 从隔离归档单条和批量删除，文件替换及权限复核', async () => {
  test.setTimeout(120_000);
  await withFixture(false, async (page, _output, { database }) => {
    const folder = path.dirname(database);
    const first = path.join(folder, 'fixture-ok.wav');
    const second = path.join(folder, 'fixture-ng.wav');
    const missing = path.join(folder, 'fixture-empty.wav');
    const pcm = monoPcm16Wav(48000, 128);
    for (let frame = 0; frame < 128; frame++) pcm.writeInt16LE(frame * 8, 44 + frame * 2);
    fs.writeFileSync(first, pcm, { flag: 'wx' });
    fs.writeFileSync(second, pcm, { flag: 'wx' });
    const legacyNoPath = spawnSync('python', ['-c', [
      'import sqlite3,sys',
      'with sqlite3.connect(sys.argv[1]) as db:',
      '    db.execute("INSERT INTO audio_data_table(audio_data_id,file_path,product_model,sample_rate,record_date) VALUES(?,?,?,?,?)", ("fixture-no-path","","model",48000,"2026-01-01 02:00:00"))',
    ].join('\n'), database], { encoding: 'utf8', windowsHide: true });
    expect(legacyNoPath.status, legacyNoPath.stderr || legacyNoPath.error?.message).toBe(0);

    await page.getByRole('button', { name: '数据管理', exact: true }).click();
    const rowDelete = id => page.getByRole('button', { name: `删除录音 ${id}`, exact: true });
    const modal = page.getByRole('dialog', { name: '删除录音', exact: true });
    const confirm = modal.getByRole('button', { name: '确认删除', exact: true });
    const close = modal.getByRole('button', { name: '关闭', exact: true });
    await expect(rowDelete('fixture-ok')).toBeEnabled();
    const oldRequest = await page.evaluate(async () => {
      const { records } = await window.backend.invoke('records.list', {});
      return window.backend.invokeRecordDeletion('records.delete', { confirmed: true, records: [records[0]] });
    });
    expect(oldRequest.ok).toBe(false);
    expect(fs.existsSync(first)).toBe(true);

    await rowDelete('fixture-ok').click();
    await expect(modal).toContainText('WAV 文件存在');
    const heldAside = path.join(folder, 'fixture-ok-original.wav');
    fs.renameSync(first, heldAside);
    fs.writeFileSync(first, pcm, { flag: 'wx' });
    await confirm.click();
    await expect(modal).toContainText('删除失败', { timeout: 10_000 });
    expect(fs.readFileSync(first)).toEqual(pcm);
    expect(fs.readFileSync(heldAside)).toEqual(pcm);
    await close.click();
    await expect(rowDelete('fixture-ok')).toBeEnabled();

    await rowDelete('fixture-ok').click();
    await expect(modal).toContainText('WAV 文件存在');
    await confirm.click();
    await expect(modal).toContainText('已删除 1 条', { timeout: 10_000 });
    expect(fs.existsSync(first)).toBe(false);
    expect(fs.readFileSync(heldAside)).toEqual(pcm);
    await close.click();
    await expect(rowDelete('fixture-ok')).toHaveCount(0);

    const select = id => page.getByRole('checkbox', { name: `选择记录 ${id}`, exact: true });
    await select('fixture-ng').check();
    await select('fixture-empty').check();
    await select('fixture-no-path').check();
    await page.getByRole('button', { name: '删除选中', exact: true }).click();
    await expect(modal).toContainText('仅删除入库记录（WAV 文件不存在）');
    await expect(confirm).toBeDisabled();
    await modal.getByRole('checkbox', { name: '确认仅删除缺失 WAV 的入库记录', exact: true }).check();
    await confirm.click();
    await expect(modal).toContainText('已删除 3 条', { timeout: 10_000 });
    expect(fs.existsSync(second)).toBe(false);
    expect(fs.existsSync(missing)).toBe(false);
    expect(fs.readdirSync(folder).filter(name => name.startsWith('.audio-delete-'))).toEqual([]);
    await close.click();
    await expect(rowDelete('fixture-ng')).toHaveCount(0);
    await expect(rowDelete('fixture-empty')).toHaveCount(0);
    await expect(rowDelete('fixture-no-path')).toHaveCount(0);
    expect(archiveRows(database)).toEqual([]);

    await page.getByRole('button', { name: /用户/ }).click();
    await page.getByRole('button', { name: '切换用户', exact: true }).click();
    await page.getByLabel('权限').selectOption('操作员');
    await page.getByLabel('账号').fill('fixture_operator');
    await page.getByLabel('密码').fill('fixture-password');
    await page.getByRole('button', { name: '登 录' }).click();
    await expect(page.getByRole('button', { name: '数据管理', exact: true })).toBeDisabled();
    const denied = await page.evaluate(() => window.backend.invokeRecordDeletion('records.delete_prepare', {
      request_id: 'a'.repeat(32), records: [],
    }));
    expect(denied).toMatchObject({ ok: false, error: { code: 'FORBIDDEN' } });
  });
});

test('Electron 历史统计核对筛选、校准、明细和成对导出', async () => {
  test.setTimeout(120_000);
  await withFixture(false, async (page, _output, { app, root, database }) => {
    const fixture = spawnSync('python', ['-c', [
      'import json, math, pathlib, sqlite3, struct, sys, wave',
      'folder = pathlib.Path(sys.argv[1]).parent',
      'frames = b"".join(struct.pack("<h", int((1000 if n < 24000 else 6000) * math.sin(2*math.pi*500*n/48000))) for n in range(48000))',
      'with sqlite3.connect(sys.argv[1]) as db:',
      '    hw = db.execute("SELECT hardware_id FROM input_hardware_table WHERE alias = ?", ("烟测输入",)).fetchone()[0]',
      '    for index, (kind, channel, date, label) in enumerate([',
      '        ("sound",0,"2026-01-02 08:03:00","OK"), ("skip",1,"2026-01-02T08:03:01+08:00","NG"),',
      '        ("missing",0,"2026-01-02 08:03:02","NG"), ("old",0,"2026-01-01 08:03:00","OK")]):',
      '        path = folder / f"statistics-{kind}.wav"',
      '        if kind != "missing":',
      '            with wave.open(str(path), "wb") as wav:',
      '                wav.setparams((1,2,48000,0,"NONE","not compressed"))',
      '                wav.writeframes(frames)',
      '        config = {"selected_channels":[channel],"analysis_duration":0.8,"analysis_window_offset_ms":100,',
      '                  "input_hardware_device_id":hw,"channels":[{"channel_index":channel,"spl_weighting":"Z","stft_nfft":256}]}',
      '        db.execute("INSERT INTO audio_data_table(audio_data_id,file_path,sample_rate,product_model,record_date,labels,barcode,analyse_config,config_content) VALUES (?,?,?,?,?,?,?,?,?)",',
      '                   (f"statistics-{kind}",str(path),48000,"报表%<试验>",date,label,f"+000{index}","<采录配置>",json.dumps(config)))',
    ].join('\n'), database], { encoding: 'utf8', windowsHide: true });
    expect(fixture.status, fixture.stderr || fixture.error?.message).toBe(0);
    const before = archiveRows(database);
    const wavePath = path.join(path.dirname(database), 'statistics-sound.wav');
    const audioBefore = createHash('sha256').update(fs.readFileSync(wavePath)).digest('hex');

    await page.getByRole('button', { name: '数据管理', exact: true }).click();
    await page.getByRole('button', { name: '统计报告', exact: true }).click();
    const report = page.getByRole('dialog', { name: '统计报告', exact: true });
    await report.getByRole('button', { name: '全部型号', exact: true }).click();
    await report.getByLabel('搜索型号').fill('%');
    await report.getByRole('checkbox', { name: '报表%<试验>', exact: true }).check();
    await report.getByRole('button', { name: '已选 1 个型号', exact: true }).click();
    await report.getByRole('checkbox', { name: '按时间筛选' }).check();
    await report.getByLabel('开始时间').fill('2026-01-02T08:00:00');
    await report.getByLabel('结束时间').fill('2026-01-02T08:59:59');
    await report.getByLabel('SN 码').fill('^\\+000\\d$');
    await report.getByRole('checkbox', { name: '正则', exact: true }).check();
    await report.getByRole('button', { name: '开始统计', exact: true }).click();
    await expect(report.getByRole('status', { name: '统计进度' })).toContainText('统计已完成', { timeout: 20_000 });
    const summary = report.locator('.history-summary');
    await expect(summary).toContainText('匹配记录3');
    await expect(summary).toContainText('有效记录1');
    await expect(summary).toContainText('跳过记录1');
    await expect(summary).toContainText('失败记录1');
    await expect(summary).toContainText('使用当前声卡校准的旧档案1');
    for (const metric of ['声压级峰值 dB', '平均声压级 dB', '响度峰值 sone', '平均响度 sone', '频谱最低得分']) {
      await expect(report.getByRole('rowheader', { name: metric, exact: true })).toBeVisible();
    }
    const details = report.getByRole('table', { name: '失败和跳过明细' });
    await expect(details).toContainText('statistics-missing');
    await expect(details).toContainText('statistics-skip');
    await expect(details).toContainText('缺少麦克风校准');

    const pickReport = filePath => app.evaluate(({ dialog }, filePath) => {
      dialog.showSaveDialog = async () => ({ canceled: false, filePath });
    }, filePath);
    const conflicting = path.join(root, 'collision.html');
    const existingCsv = path.join(root, 'collision.csv');
    fs.writeFileSync(existingCsv, '保留原文件', { flag: 'wx' });
    await pickReport(conflicting);
    const save = report.getByRole('button', { name: '保存报告', exact: true });
    await save.click();
    await expect(report.getByRole('alert')).toContainText('已存在');
    expect(fs.readFileSync(existingCsv, 'utf8')).toBe('保留原文件');
    expect(fs.existsSync(conflicting)).toBe(false);

    const destination = path.join(root, 'statistics.html');
    await pickReport(destination);
    await save.click();
    await expect(report.getByText('已保存 HTML 报告和 CSV 明细。')).toBeVisible();
    const html = fs.readFileSync(destination, 'utf8');
    const csvBytes = fs.readFileSync(path.join(root, 'statistics.csv'));
    expect(html).toContain('测量结果正态分布统计报告');
    expect(html).toContain('<svg');
    expect(html).toContain('报表%&lt;试验&gt;');
    expect(html).not.toContain('报表%<试验>');
    expect(csvBytes.subarray(0, 3)).toEqual(Buffer.from([0xef, 0xbb, 0xbf]));
    const csv = csvBytes.subarray(3).toString('utf8');
    expect(csv.split('\r\n')[0].split(',')).toHaveLength(14);
    expect(csv).toContain("'+0000");
    expect(csv).toContain('stft_score');
    expect(csv).not.toContain('statistics-old');
    const skippedRows = csv.split('\r\n').filter(line => line.startsWith('statistics-skip,'));
    expect(skippedRows).toHaveLength(1);
    expect(skippedRows[0]).toContain(',skipped,');
    expect(archiveRows(database)).toEqual(before);
    expect(createHash('sha256').update(fs.readFileSync(wavePath)).digest('hex')).toBe(audioBefore);
    await report.getByRole('button', { name: '关闭统计报告' }).click();
    const untrustedPath = await page.evaluate(async () => {
      try { await window.backend.invoke('records.report_publish', { request_id: 'a'.repeat(32), target_path: 'invalid.html' }); }
      catch (error) { return error.message; }
      return '';
    });
    expect(untrustedPath).toContain('不允许此操作');
  });
});

function seedLongHistoricalRecording(database, {
  duration = 45, includeUncalibrated = false, vibrationPeriod = includeUncalibrated ? 384 : 2,
} = {}) {
  const filename = path.join(path.dirname(database), 'history-long-window.wav');
  const fixture = spawnSync('python', ['-c', [
    'import json, math, pathlib, sqlite3, struct, sys, wave',
    'database, file = (pathlib.Path(value).resolve() for value in sys.argv[1:3])',
    'assert database.is_file() and file.parent == database.parent',
    'duration, include_uncalibrated = int(sys.argv[3]), sys.argv[4] == "true"',
    'rate, sound_period, offset = 48000, 96, 12000',
    'vibration_period = int(sys.argv[5])',
    'period = math.lcm(sound_period, vibration_period)',
    'channels = [5, 0, 1] if include_uncalibrated else [5, 0]',
    'def frame(vibration, sound):',
    '    return struct.pack("<hhh", vibration, sound, 10000) if include_uncalibrated else struct.pack("<hh", vibration, sound)',
    'def cycle(vibration, sound):',
    '    return b"".join(frame(vibration if i % vibration_period >= vibration_period // 2 else -vibration,',
    '                          int(sound * math.sin(math.tau * (i % sound_period) / sound_period))) for i in range(period))',
    'before_after = frame(30000, 0) * offset',
    'repetitions, remainder = divmod(duration * rate, 2 * period)',
    'assert repetitions > 0 and remainder == 0',
    'with file.open("xb") as raw, wave.open(raw, "wb") as target:',
    '    target.setparams((len(channels), 2, rate, 0, "NONE", "not compressed"))',
    '    target.writeframesraw(before_after)',
    '    target.writeframesraw(cycle(8192, 1000) * repetitions)',
    '    target.writeframesraw(cycle(16384, 8000) * repetitions)',
    '    target.writeframes(before_after)',
    'with sqlite3.connect(database) as conn:',
    '    hardware, calibration = conn.execute("SELECT hardware_id, mic_cal FROM input_hardware_table ORDER BY hardware_id LIMIT 1").fetchone()',
    '    calibration = json.loads(calibration)',
    '    assert float(calibration["In1"]["deviation_value"]) != 0.0',
    '    if include_uncalibrated:',
    '        assert float(calibration["In1"]["deviation_value"]) == 0.5 and float(calibration["In2"]["deviation_value"]) == 0.0',
    '    config = {"selected_channels":channels, "vibration_view_channel_index":5, "analysis_duration":duration,',
    '              "analysis_window_offset_ms":250, "input_hardware_device_id":hardware,',
    '              "channels":[{"channel_index":0,"spl_weighting":"A","stft_nfft":256,"stft_score_enabled":True}]}',
    '    conn.execute("INSERT INTO audio_data_table(audio_data_id,file_path,sample_rate,product_model,record_date,labels,label_source,barcode,analyse_config,config_content) VALUES (?,?,?,?,?,?,?,?,?,?)",',
    '                 ("history-long-window",str(file),rate,"长窗口归档", "2026-01-03 08:03:00", "NG", "manual", "PW-LONG-ARCHIVE", "冻结配置", json.dumps(config)))',
  ].join('\n'), database, filename, String(duration), String(includeUncalibrated), String(vibrationPeriod)], { encoding: 'utf8', windowsHide: true });
  expect(fixture.status, fixture.stderr || fixture.error?.message).toBe(0);
  return filename;
}

test('Electron 历史统计测量 120 秒整窗主频、A 计权和逐通道缺测', async () => {
  test.setTimeout(240_000);
  await withFixture(false, async (page, _output, { app, root, database }) => {
    const duration = 120;
    const filename = seedLongHistoricalRecording(database, { duration, includeUncalibrated: true });
    expect(fs.statSync(filename).size).toBe(44 + (duration * 48_000 + 24_000) * 3 * 2);
    const digest = () => createHash('sha256').update(fs.readFileSync(filename)).digest('hex');
    const originalAudio = digest();
    const originalRows = archiveRows(database);
    await page.getByRole('button', { name: '数据管理', exact: true }).click();
    await page.getByRole('button', { name: '统计报告', exact: true }).click();
    const dialog = page.getByRole('dialog', { name: '统计报告', exact: true });
    await dialog.getByLabel('SN 码').fill('PW-LONG-ARCHIVE');
    await dialog.getByRole('button', { name: '开始统计', exact: true }).click();
    await expect(dialog.getByRole('status', { name: '统计进度' })).toContainText('统计已完成', { timeout: 180_000 });
    const summary = dialog.locator('.history-summary');
    await expect(summary).toContainText('匹配记录1');
    await expect(summary).toContainText('有效记录1');
    await expect(summary).toContainText('跳过记录1');
    await expect(summary).toContainText('失败记录0');
    for (const metric of ['声压级峰值 dB', '平均声压级 dB', '响度峰值 sone', '平均响度 sone', '频谱最低得分', '振动 RMS', '振动峰值', '振动峰值因子', '振动主频 Hz']) {
      await expect(dialog.getByRole('rowheader', { name: metric, exact: true })).toBeVisible();
    }
    const details = dialog.getByRole('table', { name: '失败和跳过明细' });
    await expect(details.getByRole('row').filter({ hasText: '缺少麦克风校准' })).toContainText('麦克风(CH2)');

    const destination = path.join(root, 'history-long-window.html');
    await app.evaluate(({ dialog: shellDialog }, filePath) => {
      shellDialog.showSaveDialog = async () => ({ canceled: false, filePath });
    }, destination);
    await dialog.getByRole('button', { name: '保存报告', exact: true }).click();
    await expect(dialog.getByText('已保存 HTML 报告和 CSV 明细。')).toBeVisible();
    const csv = fs.readFileSync(path.join(root, 'history-long-window.csv'), 'utf8');
    const entries = csv.split('\r\n').filter(line => line.startsWith('history-long-window,')).map(line => line.split(','));
    expect(entries).toHaveLength(10);
    const byMetric = new Map(entries.map(row => [row[8], row]));
    const rms = Math.sqrt((0.25 ** 2 + 0.5 ** 2) / 2);
    expect(Number(byMetric.get('vibration_rms')[10])).toBeCloseTo(rms, 10);
    expect(Number(byMetric.get('vibration_peak')[10])).toBeCloseTo(0.5, 10);
    expect(Number(byMetric.get('vibration_peak_factor')[10])).toBeCloseTo(0.5 / rms, 10);
    // Whole-window NumPy FFT reference for the PCM fixture after applying the 0.5 Pa/V gain.
    expect(Number(byMetric.get('spl_average_db')[10])).toBeCloseTo(66.50954774559536, 7);
    expect(byMetric.get('spl_average_db')[7]).toBe('麦克风(CH1)');
    expect(byMetric.get('spl_average_db').slice(11, 13)).toEqual(['dB', 'ok']);
    const frequency = byMetric.get('vibration_main_frequency_hz');
    expect(frequency[7]).toBe('振动(CH6)');
    expect(Number(frequency[10])).toBeCloseTo(125, 2);
    expect(frequency.slice(11, 13)).toEqual(['Hz', 'ok']);
    expect(byMetric.get('__record__').slice(7, 14)).toEqual([
      '麦克风(CH2)', '__record__', '记录状态', '', '', 'skipped', '缺少麦克风校准，无法计算声学指标',
    ]);
    expect(fs.readFileSync(destination, 'utf8')).toContain('<td>麦克风(CH2)</td><td>记录状态</td>');
    expect(archiveRows(database)).toEqual(originalRows);
    expect(digest()).toBe(originalAudio);
  });
});

async function waitForOfflineWorker(electronPid, ownerPid = 0) {
  expect(Number.isSafeInteger(electronPid) && electronPid > 0).toBe(true);
  expect(Number.isSafeInteger(ownerPid) && ownerPid >= 0).toBe(true);
  const backendPath = Buffer.from(backend, 'utf8').toString('base64');
  const script = `
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $expectedImage = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('${backendPath}'))
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    do {
      $processes = @(Get-CimInstance Win32_Process -Filter "Name='jingchen-backend.exe'")
      $sidecars = @($processes | Where-Object {
        $_.ParentProcessId -eq ${electronPid} -and $_.ExecutablePath -eq $expectedImage -and
          (${ownerPid} -eq 0 -or $_.ProcessId -eq ${ownerPid})
      })
      if ($sidecars.Count -gt 1) { exit 3 }
      $sidecar = $sidecars | Select-Object -First 1
      $workers = @($processes | Where-Object {
        $sidecar -and $_.ParentProcessId -eq $sidecar.ProcessId -and $_.ExecutablePath -eq $expectedImage -and
          $_.CommandLine -and $_.CommandLine.EndsWith(' --offline-dsp-worker-v1')
      })
      if ($workers.Count -gt 1) { exit 4 }
      if ($workers.Count -eq 1) { Write-Output $workers[0].ProcessId; exit 0 }
      Start-Sleep -Milliseconds 40
    } while ($deadline.ElapsedMilliseconds -lt 45000)
    exit 2
  `;
  try {
    const { stdout } = await promisify(execFile)(
      'powershell.exe', ['-NoProfile', '-NonInteractive', '-EncodedCommand', Buffer.from(script, 'utf16le').toString('base64')],
      { timeout: 50_000, windowsHide: true },
    );
    return Number(stdout.trim());
  } catch (error) {
    throw new Error(`未能确认 Electron 主进程 ${electronPid} 的整窗子进程（检测程序退出码 ${error.code}）`);
  }
}

function processExists(pid) {
  try {
    return process.kill(pid, 0);
  } catch (error) {
    if (error.code === 'ESRCH') return false;
    throw error;
  }
}

test('Electron 董源开始采集时取消长窗口历史统计并保全录音', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(150_000);
  await withFixture(true, async (page, output, { app, database }) => {
    const filename = seedLongHistoricalRecording(database, { duration: 120 });
    const digest = () => createHash('sha256').update(fs.readFileSync(filename)).digest('hex');
    const originalAudio = digest();
    const originalRows = archiveRows(database);
    const { choices: [choice] } = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    const config = { id: choice.config_id, name: choice.config_name };
    const order = { sn: 'PW/HISTORY-YIELD', model: 'Playwright 历史统计让位' };
    await page.getByRole('checkbox', { name: config.name }).check();
    await page.getByPlaceholder('请输入条码').fill(order.sn);
    await page.getByPlaceholder('请输入产品型号').fill(order.model);
    const reportId = '62'.repeat(16);
    const queued = await page.evaluate(request_id => window.backend.invokeHistoricalReport('records.report_start', {
      request_id, filters: { product_models: ['长窗口归档'], labels: ['NG'] },
    }), reportId);
    expect(queued.ok, JSON.stringify(queued)).toBe(true);
    const reportStatus = async () => {
      const response = await page.evaluate(request_id => window.backend.invokeHistoricalReport('records.report_status', { request_id }), reportId);
      expect(response.ok, JSON.stringify(response)).toBe(true);
      return response.value;
    };
    try {
      await expect.poll(reportStatus, { timeout: 10_000 }).toMatchObject({
        phase: 'running', processed: 0, total: 1, message: '正在计算 WAV 指标',
      });
      const workerPid = await test.step('观察此 Electron 实例的整窗子进程', async () =>
        waitForOfflineWorker(await app.evaluate(() => process.pid)));
      expect(workerPid).toBeGreaterThan(0);
      expect(processExists(workerPid)).toBe(true);
      await page.getByRole('button', { name: /手动开始/ }).click();
      const captureStatus = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
      await expect.poll(captureStatus, { timeout: 5_000 }).toMatchObject({ phase: 'capturing' });
      await expect.poll(reportStatus, { timeout: 5_000 }).toMatchObject({ phase: 'cancelled' });
      await expect.poll(() => processExists(workerPid), { timeout: 5_000 }).toBe(false);
      let committed;
      await expect.poll(async () => { committed = await captureStatus(); return committed; }, { timeout: 15_000 })
        .toMatchObject({ phase: 'record_committed', recorded_barcode: order.sn });
      verifyCompleteRecording(committed, output, config, order, 'manual');
      expect(archiveRows(database)).toEqual(expect.arrayContaining(originalRows));
      expect(digest()).toBe(originalAudio);
    } catch (error) {
      console.error(error);
      await page.evaluate(request_id => window.backend.invokeHistoricalReport('records.report_cancel', { request_id }), reportId);
      await expect.poll(async () => (await reportStatus()).phase, { timeout: 10_000 })
        .toMatch(/^(complete|failed|cancelled)$/);
      throw error;
    }
  });
});

async function bindFixtureCrashOwner(app, { root, installation, database }, request) {
  return app.evaluate((_electron, { packagePath, executable, database, scratch, request }) => {
    const { createRequire } = process.getBuiltinModule('module');
    const { realpathSync } = process.getBuiltinModule('fs');
    const { RustBackend } = createRequire(packagePath)('./dist-electron/backend.js');
    const normalized = file => realpathSync(file).toLowerCase();
    if (normalized(process.env.APP_DB_PATH) !== normalized(database)
        || normalized(process.env.TEMP) !== normalized(scratch)
        || normalized(process.env.TMP) !== normalized(scratch)) {
      throw new Error('崩溃验收未绑定到隔离数据库与临时目录');
    }
    const fixture = { executable: normalized(executable), child: null, crashSent: false };
    globalThis.sidecarCrashFixture = fixture;
    const invoke = RustBackend.prototype.invoke;
    RustBackend.prototype.invoke = function (method, params, ...args) {
      const matched = request.method === method && (method === 'records.report_start'
        ? params?.request_id === request.requestId
        : method === 'test.start_manual' && params?.config_id === request.configId
          && params?.workorder?.barcode === request.workorder.barcode
          && params.workorder.product_model === request.workorder.product_model);
      if (matched) {
        const child = this.child;
        if (!Number.isSafeInteger(child?.pid) || child.killed || child.exitCode !== null
            || child.signalCode !== null || normalized(child.spawnfile) !== fixture.executable) {
          throw new Error('无法确认验收请求使用的隔离侧车');
        }
        fixture.child = child;
        RustBackend.prototype.invoke = invoke;
      }
      return invoke.call(this, method, params, ...args);
    };
    return process.pid;
  }, {
    packagePath: path.join(installation, 'desktop', 'package.json'), executable: backend,
    database, scratch: path.join(root, 'scratch'), request,
  });
}

async function crashFixtureOwner(app, ownerPid, workerPid = null) {
  const closed = await app.evaluate(async ({ dialog }, { ownerPid, workerPid }) => {
    const fixture = globalThis.sidecarCrashFixture;
    const { child } = fixture;
    const { realpathSync } = process.getBuiltinModule('fs');
    if (!Number.isSafeInteger(ownerPid) || child?.pid !== ownerPid || child.killed || child.exitCode !== null
        || child.signalCode !== null || realpathSync(child.spawnfile).toLowerCase() !== fixture.executable) {
      throw new Error('故障注入前未能确认隔离侧车');
    }
    if (workerPid !== null && (!Number.isSafeInteger(workerPid)
        || workerPid <= 0 || workerPid === ownerPid || !process.kill(workerPid, 0))) {
      throw new Error('故障注入前未能确认正在运行的整窗子进程');
    }
    // The dead sidecar cannot acknowledge shutdown. Scope the dialog
    // response to this fault so the relaunched instance exits normally.
    const showMessageBox = dialog.showMessageBox;
    dialog.showMessageBox = async (...args) => {
      const options = args.at(-1);
      if (fixture.crashSent && options?.title === '无法确认安全退出' && options.buttons?.[2] === '强制退出') {
        dialog.showMessageBox = showMessageBox;
        return { response: 2, checkboxChecked: false };
      }
      return showMessageBox.apply(dialog, args);
    };
    const exited = new Promise(resolve => child.once('close', (code, signal) => resolve({ code, signal })));
    if (!child.kill('SIGKILL')) {
      dialog.showMessageBox = showMessageBox;
      throw new Error('隔离侧车未接受终止请求');
    }
    fixture.crashSent = true;
    let timer;
    try {
      return await Promise.race([exited, new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error('等待隔离侧车关闭传输超时')), 8_000);
      })]);
    } finally {
      clearTimeout(timer);
    }
  }, { ownerPid, workerPid });
  expect(closed.signal === 'SIGKILL' || (Number.isInteger(closed.code) && closed.code !== 0)).toBe(true);
}

test('Electron 整窗侧车异常退出后重启恢复报告和董源录音', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(240_000);
  await withFixture(true, async (page, output, { app, root, installation, database, relaunch }) => {
    const wav = seedLongHistoricalRecording(database, { duration: 120, vibrationPeriod: 384 });
    const digest = () => createHash('sha256').update(fs.readFileSync(wav)).digest('hex');
    const originalAudio = digest();
    const originalRows = archiveRows(database);
    const crashReportId = '64'.repeat(16);
    const retryReportId = '65'.repeat(16);
    const filters = { product_models: ['长窗口归档'], labels: ['NG'] };

    const captureStatus = target => target.evaluate(() => window.backend.invoke('test.capture_status'));
    const reportStart = (target, request_id) => target.evaluate(params => window.backend.invokeHistoricalReport(
      'records.report_start', params,
    ), { request_id, filters });
    const reportStatus = (target, request_id) => target.evaluate(id => window.backend.invokeHistoricalReport(
      'records.report_status', { request_id: id },
    ), request_id);

    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    expect(await captureStatus(page)).toMatchObject({ phase: 'idle' });
    const electronPid = await bindFixtureCrashOwner(app, { root, installation, database },
      { method: 'records.report_start', requestId: crashReportId });
    expect(await reportStart(page, crashReportId)).toMatchObject({
      ok: true, value: { request_id: crashReportId, phase: 'running' },
    });
    const ownerPid = await app.evaluate(() => globalThis.sidecarCrashFixture.child?.pid);
    expect(Number.isSafeInteger(ownerPid) && ownerPid > 0).toBe(true);
    const workerPid = await waitForOfflineWorker(electronPid, ownerPid);
    expect(await reportStatus(page, crashReportId)).toMatchObject({
      ok: true, value: { phase: 'running', processed: 0, total: 1, message: '正在计算 WAV 指标' },
    });
    expect(await captureStatus(page)).toMatchObject({ phase: 'idle' });
    await crashFixtureOwner(app, ownerPid, workerPid);
    expect(await reportStatus(page, crashReportId)).toMatchObject({
      ok: false, error: { code: 'BACKEND_UNAVAILABLE' },
    });
    await expect.poll(() => processExists(workerPid), { timeout: 8_000 }).toBe(false);
    expect(archiveRows(database)).toEqual(originalRows);
    expect(digest()).toBe(originalAudio);

    const reopened = await relaunch();
    await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
    expect(await reportStatus(reopened, crashReportId)).toMatchObject({
      ok: false, error: { code: 'REPORT_NOT_FOUND' },
    });
    expect(await reportStart(reopened, retryReportId)).toMatchObject({
      ok: true, value: { request_id: retryReportId },
    });
    let completed;
    await expect.poll(async () => {
      completed = await reportStatus(reopened, retryReportId);
      return completed.value?.phase ?? 'unavailable';
    }, { timeout: 140_000, intervals: [250, 500, 1000] }).not.toBe('running');
    expect(completed).toMatchObject({
      ok: true, value: { request_id: retryReportId, phase: 'complete', total: 1, processed: 1, report: {
        total_records: 1, valid_record_count: 1, skipped_record_count: 0, failed_record_count: 0,
      } },
    });
    const measurements = new Map(completed.value.report.stats.map(metric => [metric.metric_key, metric]));
    expect(measurements.get('vibration_main_frequency_hz')).toMatchObject({ n: 1, metric_unit: 'Hz' });
    expect(measurements.get('vibration_main_frequency_hz').mean).toBeCloseTo(125, 2);
    expect(measurements.get('spl_average_db')).toMatchObject({ n: 1, metric_unit: 'dB' });
    // The Dongyuan fixture applies 1.0 Pa/V to the same PCM used in the calibrated report test.
    expect(measurements.get('spl_average_db').mean).toBeCloseTo(66.50954774559536 + 20 * Math.log10(2), 7);
    expect(archiveRows(database)).toEqual(originalRows);

    const { choices: [choice] } = await reopened.evaluate(() => window.backend.invoke('test.config_choices'));
    const config = { id: choice.config_id, name: choice.config_name };
    const workorder = { sn: 'PW/DSP-CRASH-RELAUNCH', model: 'Playwright 侧车恢复录音' };
    await reopened.getByRole('checkbox', { name: config.name }).check();
    await reopened.getByPlaceholder('请输入条码').fill(workorder.sn);
    await reopened.getByPlaceholder('请输入产品型号').fill(workorder.model);
    await reopened.getByRole('button', { name: /手动开始/ }).click();
    let saved;
    await expect.poll(async () => {
      saved = await captureStatus(reopened);
      return saved;
    }, { timeout: 20_000 }).toMatchObject({ phase: 'record_committed', recorded_barcode: workorder.sn });
    verifyCompleteRecording(saved, output, config, workorder, 'manual');
    const rows = archiveRows(database);
    expect(rows).toHaveLength(originalRows.length + 1);
    expect(rows).toEqual(expect.arrayContaining(originalRows));
    expect(rows.filter(row => row[0] === workorder.sn).map(row => row.slice(0, 2))).toEqual([[workorder.sn, workorder.model]]);
    expect(digest()).toBe(originalAudio);
  }, null, { isolateScratch: true });
});

test('Electron 董源录音中断后只导出已同步前缀', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(120_000);
  await withFixture(true, async (page, output, { app, root, installation, database, relaunch }) => {
    const sampleRate = 48_000;
    const seconds = 12;
    const expectedFrames = sampleRate * seconds;
    const configured = spawnSync('python', ['-c', [
      'import sqlite3, sys',
      'from pathlib import Path',
      'root, database = (Path(value).resolve() for value in sys.argv[1:3])',
      'assert root.name.startswith("jingchen-playwright-") and database == root / "dongyuan" / "sqlite" / "fixture.db"',
      'with sqlite3.connect(database.as_uri() + "?mode=rw", uri=True) as db:',
      '    assert db.execute("UPDATE test_config_table SET record_duration=?", (int(sys.argv[3]),)).rowcount == 1',
    ].join('\n'), root, database, String(seconds)], { encoding: 'utf8', windowsHide: true });
    expect(configured.status, configured.stderr || configured.error?.message).toBe(0);
    const originalRows = archiveRows(database);
    const workorder = { barcode: 'PW/PREFIX-CRASH', product_model: 'Playwright 已同步前缀' };
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [{ config_id: configId, config_name: configName }] } = await page.evaluate(
      () => window.backend.invoke('test.config_choices'),
    );
    await bindFixtureCrashOwner(app, { root, installation, database },
      { method: 'test.start_manual', configId, workorder });
    const started = await page.evaluate(params => window.backend.invokeManualCapture('test.start_manual', params),
      { config_id: configId, workorder });
    expect(started).toMatchObject({ ok: true, value: { job_id: expect.any(String) } });
    const ownerPid = await app.evaluate(() => globalThis.sidecarCrashFixture.child?.pid);
    expect(Number.isSafeInteger(ownerPid) && ownerPid > 0).toBe(true);

    let checkpoint;
    await expect.poll(async () => {
      const status = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      if (status.phase !== 'capturing' || status.job_id !== started.value.job_id
          || status.recorded_barcode !== workorder.barcode || typeof status.request_id !== 'string'
          || !status.manifest_path || !status.planned_wav_path || Number(status.durable_frames) <= 0) {
        return status.phase;
      }
      const wav = path.join(output, path.basename(status.planned_wav_path));
      const journal = path.join(output, path.basename(status.manifest_path));
      try {
        const journalBytes = fs.readFileSync(journal);
        const { bound_capture: { binding, manifest } } = JSON.parse(journalBytes.toString('utf8'));
        if (manifest.phase !== 'capturing' || manifest.durable_frames !== Number(status.durable_frames)
            || !manifest.header_durable || manifest.payload_digest?.frames !== manifest.durable_frames
            || binding.request_id !== status.request_id) return 'waiting for matching checkpoint';
        const align = 4 * manifest.source_channels.length;
        const prefixEnd = manifest.header_bytes + manifest.durable_frames * align;
        const size = fs.statSync(wav).size;
        if (size < prefixEnd + align) return 'waiting for physical tail';
        checkpoint = { requestId: status.request_id, wav, journal, journalBytes, manifest, align, prefixEnd };
        return 'checkpoint and physical tail';
      } catch (error) {
        if (['EACCES', 'EPERM', 'EBUSY', 'ENOENT'].includes(error.code)) return error.code;
        throw error;
      }
    }, { timeout: 10_000, intervals: [25, 40, 60] }).toBe('checkpoint and physical tail');
    await crashFixtureOwner(app, ownerPid);
    expect(fs.readFileSync(checkpoint.journal).equals(checkpoint.journalBytes)).toBe(true);
    const source = fs.readFileSync(checkpoint.wav);
    const { manifest, prefixEnd, align, requestId } = checkpoint;
    expect(manifest).toMatchObject({ sample_rate: sampleRate, source_channels: [0, 5], expected_frames: expectedFrames,
      header_bytes: 58, audio_complete: false });
    expect(manifest.durable_frames).toBeGreaterThan(0);
    expect(manifest.durable_frames).toBeLessThan(expectedFrames);
    expect(source.length).toBeGreaterThanOrEqual(prefixEnd + align);
    const sha256 = data => createHash('sha256').update(data).digest('hex');
    const expectedPayload = source.subarray(manifest.header_bytes, prefixEnd);
    const prefixSha256 = Buffer.from(manifest.payload_digest.sha256).toString('hex');
    expect(sha256(expectedPayload)).toBe(prefixSha256);
    const originalSha256 = sha256(source);
    expect(archiveRows(database)).toEqual(originalRows);

    const recoveredWav = path.join(root, 'recovered-checkpoint.wav');
    const reopened = await relaunch(async restartedApp => {
      await restartedApp.evaluate(({ dialog }, { requestId, recoveredWav }) => {
        const { basename } = process.getBuiltinModule('path');
        const showSaveDialog = dialog.showSaveDialog;
        dialog.showSaveDialog = async (...args) => {
          const options = args.at(-1);
          if (options?.title === '保存已同步录音前缀'
              && basename(options.defaultPath) === `recovered-${requestId}.wav`) {
            return { canceled: false, filePath: recoveredWav };
          }
          return showSaveDialog.apply(dialog, args);
        };
      }, { requestId, recoveredWav });
    });
    await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
    await reopened.getByRole('button', { name: '数据管理', exact: true }).click();
    await reopened.getByRole('button', { name: '录音核验', exact: true }).click();
    const recovery = reopened.getByRole('dialog', { name: '录音核验' });
    const requestInput = recovery.getByLabel('预留请求 ID');
    await expect(requestInput).toBeEmpty();
    await expect(recovery.getByRole('checkbox', { name: '核验 WAV' })).not.toBeChecked();
    const interrupted = recovery.getByRole('region', { name: '中断录音' });
    await interrupted.getByRole('button', { name: '查找中断录音', exact: true }).click();
    const candidates = interrupted.getByRole('table', { name: '中断录音列表' }).getByTestId('pending-recovery-row');
    const candidate = candidates.filter({ hasText: requestId });
    await expect(candidates.first()).toContainText(requestId);
    await expect(candidate).toHaveCount(1);
    await expect(requestInput).toBeEmpty();
    await candidate.getByRole('button', { name: '核对录音', exact: true }).click();
    await expect(requestInput).toHaveValue(requestId);
    const details = recovery.getByRole('status').filter({ hasText: '已同步 / 目标帧' });
    await expect(details.getByText('录音检查点', { exact: true })).toBeVisible();
    await expect(details.getByText(`${manifest.durable_frames} / ${expectedFrames}`, { exact: true })).toBeVisible();
    await expect(details.getByText('当前未找到对应业务记录', { exact: true })).toBeVisible();
    await expect(details.getByText('本次未核验', { exact: true })).toBeVisible();
    await recovery.getByRole('checkbox', { name: '核验 WAV' }).check();
    await recovery.getByRole('button', { name: '查询', exact: true }).click();
    await expect(details.getByText('已同步前缀通过核验', { exact: true })).toBeVisible();
    await recovery.getByRole('button', { name: '保存已同步前缀' }).click();
    await expect(recovery.getByText(`已核验并保存 ${manifest.durable_frames} 帧到`, { exact: false }))
      .toBeVisible({ timeout: 15_000 });

    const recovered = fs.readFileSync(recoveredWav);
    expect(recovered.length).toBe(prefixEnd);
    expect(recovered.toString('ascii', 0, 4)).toBe('RIFF');
    expect(recovered.readUInt32LE(4)).toBe(recovered.length - 8);
    expect(recovered.readUInt16LE(20)).toBe(3);
    expect(recovered.readUInt16LE(22)).toBe(2);
    expect(recovered.readUInt32LE(24)).toBe(sampleRate);
    expect(recovered.readUInt16LE(32)).toBe(align);
    expect(recovered.toString('ascii', manifest.header_bytes - 8, manifest.header_bytes - 4)).toBe('data');
    expect(recovered.readUInt32LE(manifest.header_bytes - 4)).toBe(expectedPayload.length);
    const recoveredPayload = recovered.subarray(manifest.header_bytes);
    expect(recoveredPayload.equals(expectedPayload)).toBe(true);
    expect(sha256(recoveredPayload)).toBe(prefixSha256);
    expect(sha256(fs.readFileSync(checkpoint.wav))).toBe(originalSha256);
    expect(fs.readFileSync(checkpoint.journal).equals(checkpoint.journalBytes)).toBe(true);
    expect(archiveRows(database)).toEqual(originalRows);
    console.log(`恢复副本核验通过，保存 ${manifest.durable_frames} 帧，源 WAV 另有 ${source.length - prefixEnd} 字节尾部`);
    await recovery.getByRole('button', { name: '关闭录音核验', exact: true }).click();
    const followup = { sn: 'PW/PREFIX-RESTART', model: 'Playwright 中断后完整录音' };
    const next = await reopened.evaluate(params => window.backend.invokeManualCapture('test.start_manual', params), {
      config_id: configId,
      workorder: { barcode: followup.sn, product_model: followup.model },
    });
    expect(next).toMatchObject({ ok: true, value: { job_id: expect.any(String) } });
    let completed;
    await expect.poll(async () => {
      completed = await reopened.evaluate(() => window.backend.invoke('test.capture_status'));
      return completed;
    }, { timeout: 30_000 }).toMatchObject({
      phase: 'record_committed', job_id: next.value.job_id, recorded_barcode: followup.sn,
    });
    verifyCompleteRecording(completed, output, {
      id: configId, name: configName, sampleRate, recordSeconds: seconds,
    }, followup, 'manual');
    expect(sha256(fs.readFileSync(checkpoint.wav))).toBe(originalSha256);
  }, null, { isolateScratch: true });
});

const fixtureWindowsFileId = String.raw`
import ctypes as c
from ctypes import wintypes as w

class FileIdInfo(c.Structure):
    _fields_ = [("volume_serial", c.c_uint64), ("file_id", c.c_ubyte * 16)]

kernel = c.WinDLL("kernel32", use_last_error=True)
kernel.CreateFileW.argtypes = [w.LPCWSTR, w.DWORD, w.DWORD, c.c_void_p, w.DWORD, w.DWORD, w.HANDLE]
kernel.CreateFileW.restype = w.HANDLE
kernel.GetFileInformationByHandleEx.argtypes = [w.HANDLE, c.c_int, c.c_void_p, w.DWORD]
kernel.GetFileInformationByHandleEx.restype = w.BOOL
kernel.CloseHandle.argtypes = [w.HANDLE]
kernel.CloseHandle.restype = w.BOOL

def checked(success):
    if not success:
        raise c.WinError(c.get_last_error())

def open_existing_read(path):
    generic_read, share_read_write_delete, open_existing = 0x80000000, 0x7, 3
    handle = kernel.CreateFileW(str(path), generic_read, share_read_write_delete, None, open_existing, 0x80, None)
    checked(handle not in (None, c.c_void_p(-1).value))
    return handle

def file_identity(handle):
    identity = FileIdInfo()
    checked(kernel.GetFileInformationByHandleEx(handle, 18, c.byref(identity), c.sizeof(identity)))
    return identity
`;

const lockFixtureAudioFrame = fixtureWindowsFileId + String.raw`
import json
from pathlib import Path
import sys

class Overlapped(c.Structure):
    _fields_ = [("internal", c.c_size_t), ("internal_high", c.c_size_t),
                ("offset", w.DWORD), ("offset_high", w.DWORD), ("event", w.HANDLE)]

root, wav, journal = (Path(value).resolve(strict=True) for value in sys.argv[1:4])
request_id, placement, *frame_args = sys.argv[4:]
recordings = (root / "dongyuan" / "application" / "data" / "audio").resolve(strict=True)
assert root.name.startswith("jingchen-playwright-") and recordings.is_relative_to(root)
assert wav.parent == journal.parent == recordings and wav.suffix.lower() == ".wav"
checkpoint = json.loads(journal.read_bytes())["bound_capture"]
binding, manifest = checkpoint["binding"], checkpoint["manifest"]

def ordinary_drive_path(value):
    text = str(value)
    separator = chr(92)
    if text.startswith(2 * separator + "?" + separator) and text[5:7] == ":" + separator:
        return Path(text[4:])
    return Path(text)

assert binding["request_id"] == request_id
assert ordinary_drive_path(binding["logical_wav_path"]) == ordinary_drive_path(wav)
assert journal.name == manifest["audio_data_id"] + ".capture.json"
frames = manifest["durable_frames"]
if placement == "append-exact":
    frame, = map(int, frame_args)
    assert manifest["phase"] in ("prepared", "capturing")
    assert frames < frame < manifest["expected_frames"]
else:
    assert not frame_args and placement in ("append", "synced")
    assert manifest["phase"] == "capturing" and manifest["header_durable"] is True
    assert 64 < frames < manifest["expected_frames"] and manifest["payload_digest"]["frames"] == frames
align = 4 * len(manifest["source_channels"])
header_bytes = manifest["header_bytes"]

kernel.GetFileSizeEx.argtypes = [w.HANDLE, c.POINTER(c.c_int64)]
kernel.GetFileSizeEx.restype = w.BOOL
kernel.LockFileEx.argtypes = [w.HANDLE, w.DWORD, w.DWORD, w.DWORD, w.DWORD, c.POINTER(Overlapped)]
kernel.LockFileEx.restype = w.BOOL
kernel.UnlockFileEx.argtypes = [w.HANDLE, w.DWORD, w.DWORD, w.DWORD, c.POINTER(Overlapped)]
kernel.UnlockFileEx.restype = w.BOOL
exclusive_fail_immediately = 0x3
handle = open_existing_read(wav)
try:
    identity = file_identity(handle)
    assert identity.volume_serial == binding["volume_serial"] and list(identity.file_id) == binding["wav_file_id"]
    if placement in ("append", "append-exact"):
        eof = c.c_int64()
        checked(kernel.GetFileSizeEx(handle, c.byref(eof)))
        assert eof.value >= header_bytes + frames * align
        if placement == "append":
            written_frames = (eof.value - header_bytes + align - 1) // align
            frame = written_frames + manifest["sample_rate"] // 2
            assert frame + 1 < manifest["expected_frames"]
        assert eof.value <= header_bytes + frame * align
    else:
        frame = frames // 2
    offset = header_bytes + frame * align
    lock = Overlapped(offset=offset & 0xffffffff, offset_high=offset >> 32)
    checked(kernel.LockFileEx(handle, exclusive_fail_immediately, 0, align, 0, c.byref(lock)))
    try:
        if placement in ("append", "append-exact"):
            checked(kernel.GetFileSizeEx(handle, c.byref(eof)))
            assert eof.value <= offset, "the writer reached the frame before the lock was acquired"
        print(f"LOCKED {frame}" if placement != "synced" else "LOCKED", flush=True)
        assert sys.stdin.readline() == "unlock\n"
    finally:
        checked(kernel.UnlockFileEx(handle, 0, align, 0, c.byref(lock)))
finally:
    checked(kernel.CloseHandle(handle))
print("UNLOCKED", flush=True)
`;

function holdFixtureAudioFrame(root, wav, journal, requestId, placement = 'synced') {
  const readyPattern = placement === 'append' ? /^LOCKED \d+$/ : /^LOCKED$/;
  return holdFixtureLock(lockFixtureAudioFrame, [root, wav, journal, requestId, placement], 'unlock', 'UNLOCKED', readyPattern);
}

function lockFixtureAppendRange(root, wav, journal, requestId, frame) {
  return holdFixtureLock(lockFixtureAudioFrame, [root, wav, journal, requestId, 'append-exact', String(frame)],
    'unlock', 'UNLOCKED', /^LOCKED \d+$/);
}

function holdFixtureLock(script, args, releaseCommand, releasedMessage, readyPattern = /^LOCKED$/) {
  const controller = spawn('python', ['-u', '-c', script, ...args], {
    stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true,
  });
  let stdout = '';
  let diagnostics = '';
  let locked;
  controller.stdout.setEncoding('utf8').on('data', chunk => { stdout += chunk; });
  controller.stderr.setEncoding('utf8').on('data', chunk => { diagnostics += chunk; });
  controller.stdin.on('error', error => { diagnostics += error.message; });
  controller.on('error', error => { diagnostics += error.message; });
  const exited = new Promise(resolve => controller.once('close', (code, signal) => resolve({ code, signal })));
  return {
    async waitForLock() {
      await expect.poll(() => diagnostics || stdout.trim(), { timeout: 4_000, intervals: [25, 50, 100] }).toMatch(readyPattern);
      locked = stdout.trim();
      return locked;
    },
    async release() {
      if (!controller.stdin.destroyed) controller.stdin.end(`${releaseCommand}\n`);
      const status = await exited;
      if (locked) {
        expect(status, diagnostics).toEqual({ code: 0, signal: null });
        expect(stdout.trim().split(/\r?\n/)).toEqual([locked, releasedMessage]);
      }
    },
  };
}

test('Electron 董源终态核验遇字节锁后只读复验并释放录音', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(120_000);
  await withFixture(true, async (page, output, { root, database }) => {
    const sampleRate = 48_000;
    const seconds = 8;
    const frames = sampleRate * seconds;
    const configured = spawnSync('python', ['-c', [
      'import sqlite3, sys',
      'from pathlib import Path',
      'root, database = (Path(value).resolve() for value in sys.argv[1:3])',
      'assert root.name.startswith("jingchen-playwright-") and database == root / "dongyuan" / "sqlite" / "fixture.db"',
      'with sqlite3.connect(database.as_uri() + "?mode=rw", uri=True) as db:',
      '    assert db.execute("UPDATE test_config_table SET record_duration=?", (int(sys.argv[3]),)).rowcount == 1',
    ].join('\n'), root, database, String(seconds)], { encoding: 'utf8', windowsHide: true });
    expect(configured.status, configured.stderr || configured.error?.message).toBe(0);
    const originalRows = archiveRows(database);
    const initial = { sn: 'PW/TERMINAL-VERIFY-LOCK', model: 'Playwright 字节锁复验' };
    const followup = { sn: 'PW/AFTER-TERMINAL-VERIFY', model: 'Playwright 复验后完整录音' };
    const captureStatus = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
    const verifyWav = requestId => page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup',
      { request_id, verify_wav: true }), requestId);
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [{ config_id: configId, config_name: configName }] } = await page.evaluate(
      () => window.backend.invoke('test.config_choices'),
    );
    await page.getByRole('checkbox', { name: configName }).check();
    const startButton = page.getByRole('button', { name: /手动开始/ });
    const start = async order => {
      await page.getByPlaceholder('请输入条码').fill(order.sn);
      await page.getByPlaceholder('请输入产品型号').fill(order.model);
      await startButton.click();
    };
    await start(initial);
    let checkpoint;
    await expect.poll(async () => {
      const status = await captureStatus();
      if (status.phase === 'capturing' && status.recorded_barcode === initial.sn
          && Number(status.durable_frames) > 0 && status.manifest_path && status.planned_wav_path
          && typeof status.job_id === 'string' && typeof status.request_id === 'string') checkpoint = status;
      return checkpoint?.request_id;
    }, { timeout: 10_000, intervals: [25, 50, 75] }).toEqual(expect.any(String));
    const { request_id: requestId, job_id: jobId } = checkpoint;
    const wav = path.join(output, path.basename(checkpoint.planned_wav_path));
    const journal = path.join(output, path.basename(checkpoint.manifest_path));
    const lock = holdFixtureAudioFrame(root, wav, journal, requestId);
    let terminalJournal;
    let terminalManifest;
    try {
      await lock.waitForLock();
      await expect.poll(captureStatus, { timeout: 14_000, intervals: [40, 70, 120] }).toMatchObject({
        job_id: jobId, request_id: requestId, phase: 'recovery_pending', recorded_barcode: initial.sn,
        received_frames: String(frames), durable_frames: String(frames),
        recovery_verifying: true, input_error: null, writing_error: null,
      });
      await expect(page.getByText('待恢复', { exact: true })).toBeVisible();
      await expect(startButton).toBeDisabled();
      terminalJournal = fs.readFileSync(journal);
      const bound = JSON.parse(terminalJournal.toString('utf8')).bound_capture;
      expect(bound.binding.request_id).toBe(requestId);
      terminalManifest = bound.manifest;
      expect(terminalManifest).toMatchObject({
        phase: 'audio_durable', audio_complete: true, header_durable: true, sample_rate: sampleRate,
        source_channels: [0, 5], header_bytes: 58, expected_frames: frames,
        received_frames: frames, written_frames: frames, durable_frames: frames, payload_digest: { frames },
      });
      expect(fs.statSync(wav).size).toBe(terminalManifest.header_bytes + frames * 8);
      expect(archiveRows(database)).toEqual(originalRows);
    } finally {
      await lock.release();
    }

    const unlockedAt = performance.now();
    await expect(page.getByText('录音已保存，入库待核对', { exact: true })).toBeVisible({ timeout: 15_000 });
    const verifiedAfterMs = Math.round(performance.now() - unlockedAt);
    await expect(startButton).toBeEnabled();
    await expect.poll(captureStatus, { timeout: 15_000 }).toMatchObject({
      job_id: jobId, request_id: requestId, phase: 'commit_pending', recorded_barcode: initial.sn,
      durable_frames: String(frames), recovery_verifying: false, audio_data_id: null,
    });
    await expect.poll(() => verifyWav(requestId), { timeout: 10_000 }).toMatchObject({
      found: true, request_id: requestId, audio_data_id: terminalManifest.audio_data_id,
      phase: 'audio_durable', audio_complete: true, header_durable: true, wav_verified: true,
      expected_frames: String(frames), durable_frames: String(frames), metadata_state: 'no_row',
    });
    const preserved = fs.readFileSync(wav);
    expect(preserved.toString('ascii', 0, 4)).toBe('RIFF');
    expect(preserved.readUInt32LE(4)).toBe(preserved.length - 8);
    const header = terminalManifest.header_bytes;
    expect(preserved.readUInt32LE(header - 4)).toBe(frames * 8);
    const sha256 = data => createHash('sha256').update(data).digest('hex');
    expect(sha256(preserved.subarray(header))).toBe(Buffer.from(terminalManifest.payload_digest.sha256).toString('hex'));
    const preservedSha256 = sha256(preserved);
    expect(fs.readFileSync(journal).equals(terminalJournal)).toBe(true);
    expect(archiveRows(database)).toEqual(originalRows);

    await start(followup);
    let completed;
    await expect.poll(async () => {
      completed = await captureStatus();
      return completed;
    }, { timeout: 22_000 }).toMatchObject({
      phase: 'record_committed', recorded_barcode: followup.sn,
    });
    expect(completed.job_id).not.toBe(jobId);
    verifyCompleteRecording(completed, output, {
      id: configId, name: configName, sampleRate, recordSeconds: seconds,
    }, followup, 'manual');
    expect(await verifyWav(completed.request_id)).toMatchObject({
      found: true, wav_verified: true, expected_frames: String(frames), durable_frames: String(frames),
      metadata_state: 'committed_present', audio_data_id: completed.audio_data_id,
    });
    expect(await verifyWav(requestId)).toMatchObject({ found: true, wav_verified: true, metadata_state: 'no_row' });
    expect(sha256(fs.readFileSync(wav))).toBe(preservedSha256);
    expect(fs.readFileSync(journal).equals(terminalJournal)).toBe(true);
    const rows = archiveRows(database);
    expect(rows).toHaveLength(originalRows.length + 1);
    expect(rows).toEqual(expect.arrayContaining(originalRows));
    expect(rows.filter(row => row[0] === initial.sn)).toEqual([]);
    expect(rows.filter(row => row[0] === followup.sn).map(row => row.slice(0, 2))).toEqual([[followup.sn, followup.model]]);
    console.log(`字节锁解除后 ${verifiedAfterMs} 毫秒观察到界面复验结果，两轮各核对 ${frames} 帧`);
  });
});

const fixtureDatabaseScope = String.raw`
from pathlib import Path
import sys

root, database = (Path(value).resolve(strict=True) for value in sys.argv[1:3])
if not root.name.startswith("jingchen-playwright-") or database not in (
    root / "isolated.db", root / "dongyuan" / "sqlite" / "fixture.db"
):
    raise SystemExit("database is outside the recording fixture")
`;

function holdFixtureDatabaseWriteLock(root, database) {
  return holdFixtureLock(fixtureDatabaseScope + String.raw`
from contextlib import closing
import sqlite3

with closing(sqlite3.connect(database.as_uri() + "?mode=rw", uri=True, timeout=0, isolation_level=None)) as db:
    db.execute("BEGIN IMMEDIATE")
    try:
        print("LOCKED", flush=True)
        assert sys.stdin.readline() == "rollback\n"
    finally:
        db.execute("ROLLBACK")
print("ROLLED_BACK", flush=True)
`, [root, database], 'rollback', 'ROLLED_BACK');
}

function assertUnreservedCapture({ root, database, output }, failed) {
  const checked = spawnSync('python', ['-c', fixtureDatabaseScope + String.raw`
from contextlib import closing
import json
import sqlite3

request, barcode = sys.argv[3:]
with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
    counts = {}
    for kind, table in (("generation", "audio_stream_generations_v1"), ("reservation", "capture_reservations_v2"),
                        ("legacy_reservation", "capture_reservations_v1"), ("witness", "capture_metadata_commits_v2")):
        exists = db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?", (table,)).fetchone()
        counts[kind] = db.execute(f"SELECT count(*) FROM {table} WHERE request_id=?", (request,)).fetchone()[0] if exists else 0
    counts["business"] = db.execute("SELECT count(*) FROM audio_data_table WHERE barcode=?", (barcode,)).fetchone()[0]
print(json.dumps(counts))
`, root, database, failed.request_id, failed.recorded_barcode], { encoding: 'utf8', windowsHide: true });
  expect(checked.status, checked.stderr || checked.error?.message).toBe(0);
  expect(JSON.parse(checked.stdout)).toEqual({
    generation: 0, reservation: 0, legacy_reservation: 0, witness: 0, business: 0,
  });
  expect(fs.existsSync(path.join(output, path.basename(failed.planned_wav_path)))).toBe(false);
}

function requestManualRecording(page, configId, order) {
  return page.evaluate(params => window.backend.invokeManualCapture('test.start_manual', params), {
    config_id: configId,
    workorder: { barcode: order.sn, product_model: order.model },
  });
}

async function expectLockedRecordingPreparation(page, { root, database, output }, configId, order) {
  const originalRows = archiveRows(database);
  const recordingFiles = () => fs.existsSync(output) ? fs.readdirSync(output).sort() : [];
  const originalFiles = recordingFiles();
  const lock = holdFixtureDatabaseWriteLock(root, database);
  let failed;
  try {
    await lock.waitForLock();
    const { choices } = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    expect(choices).toContainEqual(expect.objectContaining({ config_id: configId }));
    const started = await requestManualRecording(page, configId, order);
    expect(started).toMatchObject({ ok: true, value: { job_id: expect.any(String) } });
    await expect.poll(async () => {
      failed = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      return failed;
    }, { timeout: 12_000, intervals: [50, 100, 200] }).toMatchObject({
      job_id: started.value.job_id, config_id: configId, origin: 'manual', phase: 'failed', recorded_barcode: order.sn,
      detail: expect.stringMatching(/录音未开始.*stream generation:.*database is locked/i),
      request_id: expect.stringMatching(/^[a-zA-Z0-9_-]+$/), planned_wav_path: expect.any(String),
      manifest_path: null, audio_data_id: null, received_frames: '0', durable_frames: '0', monitor: null,
    });
    expect(recordingFiles()).toEqual(originalFiles);
  } finally {
    await lock.release();
  }
  assertUnreservedCapture({ root, database, output }, failed);
  expect(recordingFiles()).toEqual(originalFiles);
  expect(archiveRows(database)).toEqual(originalRows);
  console.log(`写锁任务 ${failed.job_id} 请求 ${failed.request_id} 失于代次登记（${failed.detail}）。接收及同步均为 0 帧，无代次、预留、WAV、清单或业务行。`);
  return failed;
}

function readFixtureLivePcmArchive(root, database, evidence) {
  return readFixturePcmArchive(root, database, evidence, 'live-pcm-recovery', 'SAMPLES.JCR');
}

function readFixturePcmArchive(root, database, evidence, expectedDirectory, expectedLeaf) {
  const location = /^\\\\\?\\volume\{[a-f0-9-]+\}\\.*\\(live-pcm-recovery|raw-pcm-recovery|projected-pcm-diagnostic)\\([a-f0-9]{64})\\(samples\.jcr|rawinput\.jcr|project\.jcr)$/i.exec(evidence.archive_path);
  expect(location, 'expected a request-specific recovery archive on a Windows volume').not.toBeNull();
  const [, directory, archiveKey, leaf] = location;
  expect(directory).toBe(expectedDirectory);
  expect(leaf.toUpperCase()).toBe(expectedLeaf);
  const located = spawnSync('python', ['-c', fixtureWindowsFileId + fixtureDatabaseScope + String.raw`
import re

directory, archive_key, leaf, file_id = sys.argv[3:]
assert (directory, leaf.lower()) in {
    ("live-pcm-recovery", "samples.jcr"), ("raw-pcm-recovery", "rawinput.jcr"), ("projected-pcm-diagnostic", "project.jcr"),
}
assert re.fullmatch(r"[a-f0-9]{64}", archive_key)
archive_root = (database.parent / directory).resolve(strict=True)
archive_directory = (archive_root / archive_key).resolve(strict=True)
candidate = (archive_directory / leaf).resolve(strict=True)
assert archive_root.parent == database.parent and archive_directory.parent == archive_root
assert candidate.parent == archive_directory and candidate.name.lower() == leaf.lower()
handle = open_existing_read(candidate)
try:
    assert bytes(file_identity(handle).file_id).hex() == file_id
finally:
    checked(kernel.CloseHandle(handle))
`, root, database, directory, archiveKey, leaf, evidence.file_id], { encoding: 'utf8', windowsHide: true });
  expect(located.status, located.stderr || located.error?.message).toBe(0);
  return fs.readFileSync(path.join(path.dirname(database), directory, archiveKey, leaf));
}

function verifyFixturePcmBytes(archive, evidence, magic, samples = BigInt(evidence.frames) * BigInt(evidence.source_channels.length)) {
  expect(archive.toString('ascii', 0, 8)).toMatch(magic);
  const metadataEnd = 20 + archive.readUInt32LE(8);
  const payloadEnd = archive.length - 40;
  expect(archive.readBigUInt64LE(12)).toBe(samples);
  expect(payloadEnd - metadataEnd).toBe(Number(samples) * 4);
  expect(archive.toString('ascii', archive.length - 8)).toBe('JCREND01');
  const digest = createHash('sha256').update(archive.subarray(0, payloadEnd)).digest('hex');
  expect(archive.subarray(payloadEnd, payloadEnd + 32).toString('hex')).toBe(digest);
  expect(evidence.archive_sha256).toBe(digest);
  const payload = archive.subarray(metadataEnd, payloadEnd);
  expect(createHash('sha256').update(payload).digest('hex')).toBe(evidence.payload_sha256);
  return { descriptor: JSON.parse(archive.toString('utf8', 20, metadataEnd)), payload };
}

function verifyFixtureKnownRawBlocks(descriptor, evidence) {
  expect(descriptor.blocks).toHaveLength(evidence.block_count);
  expect(evidence.block_count).toBeGreaterThan(0);
  expect(evidence.commit_states).toEqual({ committed: 0, not_committed: evidence.block_count, unknown: 0 });
  const first = BigInt(evidence.start_frame);
  let boundary = first;
  for (const block of descriptor.blocks) {
    expect(block).toMatchObject({ block_start: Number(boundary), engine_commit_state: 'not_committed' });
    expect(Number.isSafeInteger(block.block_frames)).toBe(true);
    expect(block.block_frames).toBeGreaterThan(0);
    boundary += BigInt(block.block_frames);
  }
  expect(boundary - first).toBe(BigInt(evidence.frames));
  expect(String(boundary)).toBe(evidence.end_frame);
  expect(evidence.end_frame).toBe(evidence.accepted_through);
  expect(String(descriptor.accepted_through)).toBe(evidence.accepted_through);
}

function readFixtureReservedCaptureOrigin(root, database, requestId) {
  const reserved = spawnSync('python', ['-c', fixtureDatabaseScope + String.raw`
from contextlib import closing
import json
import sqlite3

with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
    db.row_factory = sqlite3.Row
    records = db.execute("""
        SELECT r.request_id, r.audio_data_id, r.run_id, lower(hex(r.integrity_sha256)) AS reservation_sha256,
               g.reserved_at AS generation_reserved_at, CAST(g.generation AS TEXT) AS stream_generation
        FROM capture_reservations_v2 AS r
        JOIN audio_stream_generations_v1 AS g ON g.request_id = r.request_id COLLATE BINARY
        WHERE r.request_id = ? COLLATE BINARY
    """, (sys.argv[3],)).fetchall()
    assert len(records) == 1
    print(json.dumps(dict(records[0])))
`, root, database, requestId], { encoding: 'utf8', windowsHide: true });
  expect(reserved.status, reserved.stderr || reserved.error?.message).toBe(0);
  return JSON.parse(reserved.stdout);
}

test('Electron 董源追加写入失败后驻留 PCM 落盘并按原请求复验', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(140_000);
  await withFixture(true, async (page, output, { root, database, relaunch }) => {
    const sampleRate = 48_000;
    const seconds = 10;
    const expectedFrames = sampleRate * seconds;
    const configured = spawnSync('python', ['-c', fixtureDatabaseScope + String.raw`
from contextlib import closing
import sqlite3

with closing(sqlite3.connect(database.as_uri() + "?mode=rw", uri=True)) as db, db:
    assert db.execute("UPDATE test_config_table SET record_duration=?", (int(sys.argv[3]),)).rowcount == 1
`, root, database, String(seconds)], { encoding: 'utf8', windowsHide: true });
    expect(configured.status, configured.stderr || configured.error?.message).toBe(0);
    const originalRows = archiveRows(database);
    const interrupted = { sn: 'PW/LIVE-PCM-WRITE-FAULT', model: 'Playwright 驻留 PCM 追加失败' };
    const followup = { sn: 'PW/LIVE-PCM-AFTER-HANDOFF', model: 'Playwright 原侧车交接后完整录音' };
    const captureStatus = target => target.evaluate(() => window.backend.invoke('test.capture_status'));
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [{ config_id: configId, config_name: configName }] } = await page.evaluate(
      () => window.backend.invoke('test.config_choices'),
    );
    const started = await requestManualRecording(page, configId, interrupted);
    expect(started).toMatchObject({ ok: true, value: { job_id: expect.stringMatching(/^[1-9]\d*$/) } });

    let checkpoint;
    await expect.poll(async () => {
      const status = await captureStatus(page);
      if (status.phase === 'capturing' && status.job_id === started.value.job_id && status.recorded_barcode === interrupted.sn
          && Number(status.durable_frames) > 0 && status.manifest_path && status.planned_wav_path) checkpoint = status;
      return checkpoint?.request_id;
    }, { timeout: 7_000, intervals: [25, 45, 75] }).toEqual(expect.any(String));
    const requestId = checkpoint.request_id;
    const wav = path.join(output, path.basename(checkpoint.planned_wav_path));
    const journal = path.join(output, path.basename(checkpoint.manifest_path));
    const lock = holdFixtureAudioFrame(root, wav, journal, requestId, 'append');
    let lockedFrame;
    let retained;
    try {
      lockedFrame = BigInt((await lock.waitForLock()).split(' ')[1]);
      expect(lockedFrame).toBeGreaterThan(BigInt(checkpoint.durable_frames));
      expect(lockedFrame).toBeLessThan(BigInt(expectedFrames));
      await expect.poll(async () => {
        retained = await captureStatus(page);
        return retained;
      }, { timeout: 24_000, intervals: [50, 100, 200] }).toMatchObject({
        job_id: started.value.job_id, request_id: requestId, recorded_barcode: interrupted.sn,
        audio_data_id: null, writing_error: expect.stringContaining('WAV append failed'),
        live_pcm: { phase: 'saved', evidence: {
          request_id: requestId, audio_data_id: expect.any(String), run_id: expect.any(String), sample_rate: sampleRate,
          sync_confirmed: true,
          stream_generation: expect.stringMatching(/^[1-9]\d*$/), source_channels: [0, 5],
          start_frame: expect.stringMatching(/^\d+$/), end_frame: expect.stringMatching(/^[1-9]\d*$/),
          frames: expect.stringMatching(/^[1-9]\d*$/), durable_frames: expect.stringMatching(/^\d+$/),
          payload_sha256: expect.stringMatching(/^[0-9a-f]{64}$/), archive_sha256: expect.stringMatching(/^[0-9a-f]{64}$/),
          archive_path: expect.any(String), file_id: expect.stringMatching(/^[0-9a-f]{32}$/),
        } },
      });
    } finally {
      await lock.release();
    }
    const persisted = retained.live_pcm.evidence;
    let partial;
    await expect.poll(async () => {
      partial = await captureStatus(page);
      return partial;
    }, { timeout: 20_000 }).toMatchObject({
      job_id: started.value.job_id, request_id: requestId, phase: 'partial', audio_data_id: null,
      live_pcm: { phase: 'saved', evidence: persisted },
    });
    expect(archiveRows(database)).toEqual(originalRows);
    const originalWav = fs.readFileSync(wav);
    const originalJournal = fs.readFileSync(journal);
    const { binding, manifest } = JSON.parse(originalJournal.toString('utf8')).bound_capture;
    expect(binding.request_id).toBe(requestId);
    expect(manifest).toMatchObject({
      audio_data_id: persisted.audio_data_id, run_id: persisted.run_id,
      expected_frames: expectedFrames, source_channels: [0, 5], audio_complete: false,
    });

    const next = await requestManualRecording(page, configId, followup);
    expect(next).toMatchObject({ ok: true, value: { job_id: expect.stringMatching(/^[1-9]\d*$/) } });
    expect(BigInt(next.value.job_id)).toBeGreaterThan(BigInt(started.value.job_id));
    let saved;
    await expect.poll(async () => {
      saved = await captureStatus(page);
      return saved;
    }, { timeout: 24_000 }).toMatchObject({
      job_id: next.value.job_id, phase: 'record_committed', recorded_barcode: followup.sn,
    });
    verifyCompleteRecording(saved, output, { id: configId, name: configName, sampleRate, recordSeconds: seconds }, followup, 'manual');
    expect(saved.durable_frames).toBe(String(expectedFrames));
    expect(saved.request_id).not.toBe(requestId);
    await expect.poll(() => page.evaluate(async job_id => (
      await window.backend.invoke('test.analysis_status', { job_id })
    ).phase, saved.job_id), { timeout: 20_000 }).toMatch(/^(complete|failed)$/);
    const rowsBeforeRestart = archiveRows(database);
    expect(rowsBeforeRestart.filter(row => row[0] === followup.sn).map(row => row.slice(0, 2)))
      .toEqual([[followup.sn, followup.model]]);
    expect(rowsBeforeRestart.filter(row => row[0] !== followup.sn)).toEqual(originalRows);
    console.log(`原侧车任务 ${started.value.job_id} 已归为部分录音，下一任务 ${saved.job_id} 完整入库 ${saved.durable_frames} 帧。`);
    const archivedBeforeRestart = readFixtureLivePcmArchive(root, database, persisted);
    const databaseDigest = () => {
      const snapshot = spawnSync('python', ['-c', fixtureDatabaseScope + String.raw`
from contextlib import closing
import hashlib
import sqlite3

with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
    print(hashlib.sha256("\n".join(db.iterdump()).encode()).hexdigest())
`, root, database], { encoding: 'utf8', windowsHide: true });
      expect(snapshot.status, snapshot.stderr || snapshot.error?.message).toBe(0);
      return snapshot.stdout.trim();
    };
    const databaseBeforeRestart = databaseDigest();

    const reopened = await relaunch();
    await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const lookup = await reopened.evaluate(request_id => window.backend.invoke('capture.live_recovery_lookup', { request_id }), requestId);
    expect(lookup).toMatchObject({ found: true, request_id: requestId, evidence: { ...persisted, sync_confirmed: true } });
    const evidence = lookup.evidence;
    const archive = readFixtureLivePcmArchive(root, database, evidence);
    expect(archive.equals(archivedBeforeRestart)).toBe(true);
    const start = BigInt(evidence.start_frame);
    const end = BigInt(evidence.end_frame);
    const frames = BigInt(evidence.frames);
    expect(end - start).toBe(frames);
    expect(end).toBeLessThanOrEqual(BigInt(expectedFrames));
    expect(start).toBeLessThanOrEqual(lockedFrame);
    expect(end).toBeGreaterThan(lockedFrame);
    const { descriptor, payload } = verifyFixturePcmBytes(archive, evidence, /^JCRAW00[12]$/);
    const align = 4 * evidence.source_channels.length;
    expect(descriptor).toMatchObject({
      kind: 'live', sample_rate: sampleRate, source_channels: [0, 5],
      start_frame: Number(start), frames: Number(frames), owners: [{
        audio_data_id: evidence.audio_data_id, run_id: evidence.run_id, channels: [0, 5],
        durable_frames: Number(evidence.durable_frames),
      }],
    });
    expect(String(descriptor.stream_generation)).toBe(evidence.stream_generation);
    const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');

    const header = manifest.header_bytes;
    const writtenBytes = originalWav.length - header;
    const writtenFrames = writtenBytes / align;
    expect(writtenBytes % align).toBe(0);
    expect(writtenFrames).toBeGreaterThan(Number(start));
    expect(BigInt(writtenFrames)).toBeLessThanOrEqual(lockedFrame);
    const overlapEnd = Math.min(writtenFrames, Number(end));
    const overlap = originalWav.subarray(header + Number(start) * align, header + overlapEnd * align);
    expect(payload.subarray(0, overlap.length).equals(overlap)).toBe(true);
    const prefix = await reopened.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
      request_id, verify_wav: true,
    }), requestId);
    expect(prefix).toMatchObject({
      found: true, request_id: requestId, audio_data_id: evidence.audio_data_id, audio_complete: false,
      phase: 'partial', header_durable: true, metadata_state: 'no_row', durable_frames: partial.durable_frames,
      prefix_sha256: expect.stringMatching(/^[0-9a-f]{64}$/),
    });
    const durable = BigInt(prefix.durable_frames);
    expect(durable).toBeGreaterThan(0n);
    expect(durable).toBeGreaterThanOrEqual(start);
    expect(durable).toBeLessThanOrEqual(end);
    expect(durable).toBeLessThanOrEqual(BigInt(writtenFrames));
    expect(prefix.prefix_wav_verified === true
      || (durable === BigInt(writtenFrames) && prefix.wav_verified === true)).toBe(true);
    const prefixBytes = originalWav.subarray(header, header + Number(durable) * align);
    expect(prefixBytes.length).toBe(Number(durable) * align);
    expect(sha256(prefixBytes)).toBe(prefix.prefix_sha256);
    console.log(`实际追加锁帧 ${lockedFrame} 落在恢复片 [${start}, ${end})。重启后核对原 WAV 前缀 [0, ${durable})、两份摘要及重叠的 ${overlap.length} 字节。`);

    await reopened.getByRole('button', { name: '数据管理', exact: true }).click();
    await reopened.getByRole('button', { name: '录音核验', exact: true }).click();
    const recovery = reopened.getByRole('dialog', { name: '录音核验' });
    await recovery.getByLabel('预留请求 ID').fill(requestId);
    await recovery.getByRole('button', { name: '核验保全样本', exact: true }).click();
    const verified = recovery.getByTestId('live-pcm-recovery-result');
    await expect(verified.getByText('内容和同步凭据已核验', { exact: true })).toBeVisible();
    await expect(verified.getByText(evidence.payload_sha256, { exact: true })).toBeVisible();
    await expect(verified.getByText(`${evidence.start_frame} 至 ${evidence.end_frame}（不含结束帧）`, { exact: true })).toBeVisible();
    await recovery.getByRole('button', { name: '关闭录音核验', exact: true }).click();
    await expect(recovery).toHaveCount(0);
    await reopened.getByRole('button', { name: '测试', exact: true }).click();

    expect(archiveRows(database)).toEqual(rowsBeforeRestart);
    expect(databaseDigest()).toBe(databaseBeforeRestart);
    expect(fs.readFileSync(wav).equals(originalWav)).toBe(true);
    expect(fs.readFileSync(journal).equals(originalJournal)).toBe(true);
    expect(readFixtureLivePcmArchive(root, database, evidence).equals(archive)).toBe(true);
  }, null, { isolateScratch: true });
});

test('Electron 董源未投影原始批次落盘后按原请求核验', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1' || process.env.JINGCHEN_PLAYWRIGHT_RAW_BATCH !== '1',
    '需要显式启用董源实机和 capture-test-faults 调试构建');
  test.setTimeout(120_000);
  await withFixture(true, async (page, output, { root, database, relaunch }) => {
    const sampleRate = 48_000;
    const inputChannels = [0, 1, 2, 3, 4, 5];
    const originalRows = archiveRows(database);
    const interrupted = { sn: rawBatchFault.barcode, model: 'Playwright 保全未投影原始批次' };
    const followup = { sn: 'PW/RAW-BATCH-AFTER-HANDOFF', model: 'Playwright 原侧车原始批次交接后录音' };
    const captureStatus = target => target.evaluate(() => window.backend.invoke('test.capture_status'));
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [{ config_id: configId, config_name: configName }] } = await page.evaluate(
      () => window.backend.invoke('test.config_choices'),
    );
    const started = await requestManualRecording(page, configId, interrupted);
    expect(started).toMatchObject({ ok: true, value: { job_id: expect.stringMatching(/^[1-9]\d*$/) } });

    let retained;
    await expect.poll(async () => {
      retained = await captureStatus(page);
      return retained;
    }, { timeout: 25_000, intervals: [50, 100, 200] }).toMatchObject({
      job_id: started.value.job_id, origin: 'manual', config_id: configId, recorded_barcode: interrupted.sn,
      request_id: expect.stringMatching(/^[a-zA-Z0-9_-]+$/), audio_data_id: null, planned_wav_path: expect.any(String),
      input_error: expect.stringContaining('injected pre-projection input failure'),
      raw_pcm: { phase: 'saved', evidence: {
        request_id: expect.any(String), run_id: expect.any(String), audio_data_id: expect.any(String),
        stream_generation: expect.stringMatching(/^[1-9]\d*$/), start_frame: expect.stringMatching(/^[1-9]\d*$/),
        end_frame: expect.stringMatching(/^[1-9]\d*$/), frames: expect.stringMatching(/^[1-9]\d*$/),
        accepted_through: expect.stringMatching(/^[1-9]\d*$/), block_count: expect.any(Number),
        sample_rate: sampleRate, source_channels: inputChannels,
        commit_states: { committed: 0, not_committed: expect.any(Number), unknown: 0 },
        payload_sha256: expect.stringMatching(/^[a-f0-9]{64}$/), archive_sha256: expect.stringMatching(/^[a-f0-9]{64}$/),
        archive_path: expect.any(String), file_id: expect.stringMatching(/^[a-f0-9]{32}$/), sync_confirmed: true,
      } },
    });
    const requestId = retained.request_id;
    const persisted = retained.raw_pcm.evidence;
    expect(persisted.request_id).toBe(requestId);
    expect(persisted.block_count).toBeGreaterThan(0);
    expect(persisted.commit_states.not_committed).toBe(persisted.block_count);
    expect(persisted.end_frame).toBe(persisted.accepted_through);

    let partial;
    await expect.poll(async () => {
      partial = await captureStatus(page);
      return partial;
    }, { timeout: 20_000 }).toMatchObject({
      job_id: started.value.job_id, request_id: requestId, phase: 'partial', audio_data_id: null,
      raw_pcm: { phase: 'saved', evidence: persisted, handoff_pending: false },
    });
    expect(archiveRows(database)).toEqual(originalRows);
    const wav = path.join(output, path.basename(retained.planned_wav_path));
    const journal = path.join(output, `${persisted.audio_data_id}.capture.json`);
    const originalWav = fs.readFileSync(wav);
    const originalJournal = fs.readFileSync(journal);
    const { binding, manifest } = JSON.parse(originalJournal.toString('utf8')).bound_capture;
    expect(binding.request_id).toBe(requestId);
    expect(manifest).toMatchObject({
      audio_data_id: persisted.audio_data_id, run_id: persisted.run_id, sample_rate: sampleRate,
      source_channels: [0, 5], phase: 'partial', audio_complete: false,
    });
    const archiveBeforeRestart = readFixturePcmArchive(root, database, persisted, 'raw-pcm-recovery', 'RAWINPUT.JCR');

    const next = await requestManualRecording(page, configId, followup);
    expect(next).toMatchObject({ ok: true, value: { job_id: expect.stringMatching(/^[1-9]\d*$/) } });
    expect(BigInt(next.value.job_id)).toBeGreaterThan(BigInt(started.value.job_id));
    let saved;
    await expect.poll(async () => {
      saved = await captureStatus(page);
      return saved;
    }, { timeout: 20_000 }).toMatchObject({
      job_id: next.value.job_id, phase: 'record_committed', recorded_barcode: followup.sn, durable_frames: '144000',
    });
    expect(saved.request_id).not.toBe(requestId);
    verifyCompleteRecording(saved, output, { id: configId, name: configName, sampleRate }, followup, 'manual');
    await expect.poll(() => page.evaluate(async job_id => (
      await window.backend.invoke('test.analysis_status', { job_id })
    ).phase, saved.job_id), { timeout: 20_000 }).toMatch(/^(complete|failed)$/);
    const rowsBeforeRestart = archiveRows(database);
    expect(rowsBeforeRestart.filter(row => row[0] === followup.sn).map(row => row.slice(0, 2)))
      .toEqual([[followup.sn, followup.model]]);
    expect(rowsBeforeRestart.filter(row => row[0] !== followup.sn)).toEqual(originalRows);
    console.log(`原始批次任务 ${started.value.job_id} 在原侧车完成部分录音交接，下一任务 ${saved.job_id} 完整入库 ${saved.durable_frames} 帧。`);

    const reopened = await relaunch();
    await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const lookup = await reopened.evaluate(request_id => window.backend.invoke('capture.raw_recovery_lookup', { request_id }), requestId);
    expect(lookup).toMatchObject({ found: true, request_id: requestId, evidence: persisted });
    const evidence = lookup.evidence;
    expect(evidence).not.toHaveProperty('prefix_sha256');
    const archive = readFixturePcmArchive(root, database, evidence, 'raw-pcm-recovery', 'RAWINPUT.JCR');
    expect(archive.equals(archiveBeforeRestart)).toBe(true);
    const { descriptor } = verifyFixturePcmBytes(archive, evidence, /^JCRAW003$/);
    expect(descriptor).toMatchObject({ version: 3, sample_rate: sampleRate, source_channels: inputChannels });
    expect(String(descriptor.stream_generation)).toBe(evidence.stream_generation);
    expect(String(descriptor.accepted_through)).toBe(evidence.accepted_through);
    const origin = descriptor.origin;
    expect(origin).toMatchObject({
      request_id: requestId, audio_data_id: evidence.audio_data_id, run_id: evidence.run_id,
      generation_reserved_at: expect.stringMatching(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/),
      reservation_sha256: expect.any(Array),
    });
    expect(new Date(origin.generation_reserved_at).toISOString()).toBe(origin.generation_reserved_at);
    expect(origin.reservation_sha256).toHaveLength(32);
    expect(origin.reservation_sha256.every(byte => Number.isInteger(byte) && byte >= 0 && byte <= 255)).toBe(true);
    expect(readFixtureReservedCaptureOrigin(root, database, requestId)).toEqual({
      request_id: origin.request_id, audio_data_id: origin.audio_data_id, run_id: origin.run_id,
      generation_reserved_at: origin.generation_reserved_at, stream_generation: evidence.stream_generation,
      reservation_sha256: Buffer.from(origin.reservation_sha256).toString('hex'),
    });
    expect(descriptor.blocks).toHaveLength(evidence.block_count);
    expect(descriptor.owners).toEqual([expect.objectContaining({
      run_id: evidence.run_id, audio_data_id: evidence.audio_data_id, channels: [0, 5],
      bounds: expect.objectContaining({ retained_start: expect.any(Number), target_frames: 144_000 }),
    })]);
    const retainedStart = descriptor.owners[0].bounds.retained_start;
    const projectedPrefix = Math.min(144_000, Number(evidence.start_frame) - retainedStart);
    expect(projectedPrefix).toBeGreaterThan(0);
    expect(partial.durable_frames).toBe(String(projectedPrefix));
    expect(String(descriptor.blocks[0].block_start)).toBe(evidence.start_frame);
    const acceptedThrough = BigInt(evidence.accepted_through);
    let previousEnd = BigInt(evidence.start_frame);
    let frames = 0n;
    const states = { committed: 0, not_committed: 0, unknown: 0 };
    for (const block of descriptor.blocks) {
      expect(Number.isSafeInteger(block.block_start) && Number.isSafeInteger(block.block_frames)).toBe(true);
      const start = BigInt(block.block_start);
      const count = BigInt(block.block_frames);
      const end = start + count;
      expect(count).toBeGreaterThan(0n);
      expect(start).toBe(previousEnd);
      expect(end).toBeLessThanOrEqual(acceptedThrough);
      const state = block.engine_commit_state ?? 'unknown';
      expect(Object.keys(states)).toContain(state);
      states[state] += 1;
      previousEnd = end;
      frames += count;
    }
    expect(previousEnd).toBe(BigInt(evidence.end_frame));
    expect(previousEnd).toBe(acceptedThrough);
    expect(frames).toBe(BigInt(evidence.frames));
    expect(frames).toBe(acceptedThrough - BigInt(evidence.start_frame));
    expect(states).toEqual(evidence.commit_states);
    const firstUncommitted = descriptor.blocks.find(block => block.engine_commit_state === 'not_committed');
    expect(firstUncommitted.block_start).toBeGreaterThanOrEqual(rawBatchFault.frame);
    expect(firstUncommitted.block_start).toBeLessThan(rawBatchFault.frame + 4096);
    const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');
    const original = await reopened.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
      request_id, verify_wav: true,
    }), requestId);
    expect(original).toMatchObject({
      found: true, request_id: requestId, audio_data_id: evidence.audio_data_id, metadata_state: 'no_row',
      phase: 'partial', audio_complete: false, header_durable: true, durable_frames: partial.durable_frames,
      prefix_sha256: expect.stringMatching(/^[0-9a-f]{64}$/),
    });
    const prefixFrames = Number(original.durable_frames);
    expect(prefixFrames).toBeGreaterThan(0);
    const prefixBytes = prefixFrames * manifest.source_channels.length * 4;
    const prefixEnd = manifest.header_bytes + prefixBytes;
    expect(prefixEnd).toBeLessThanOrEqual(originalWav.length);
    expect(original.prefix_wav_verified === true
      || (prefixEnd === originalWav.length && original.wav_verified === true)).toBe(true);
    expect(sha256(originalWav.subarray(manifest.header_bytes, prefixEnd))).toBe(original.prefix_sha256);

    await reopened.getByRole('button', { name: '数据管理', exact: true }).click();
    await reopened.getByRole('button', { name: '录音核验', exact: true }).click();
    const recovery = reopened.getByRole('dialog', { name: '录音核验' });
    await recovery.getByLabel('预留请求 ID').fill(requestId);
    await recovery.getByRole('button', { name: '核验原始输入', exact: true }).click();
    const result = recovery.getByTestId('raw-pcm-recovery-result');
    await expect(result).toContainText(evidence.payload_sha256);
    await expect(result).toContainText(evidence.start_frame);
    await expect(result).toContainText(evidence.end_frame);
    await recovery.getByRole('button', { name: '关闭录音核验', exact: true }).click();
    await reopened.getByRole('button', { name: '测试', exact: true }).click();
    expect(archiveRows(database)).toEqual(rowsBeforeRestart);
    console.log(`原始批次保全 ${evidence.block_count} 块、${frames} 帧六通道 PCM，绝对范围 [${evidence.start_frame}, ${evidence.end_frame})。重启后核对摘要、原预留和 ${prefixFrames} 帧原 WAV 前缀。`);

    expect(fs.readFileSync(wav).equals(originalWav)).toBe(true);
    expect(fs.readFileSync(journal).equals(originalJournal)).toBe(true);
    expect(readFixturePcmArchive(root, database, evidence, 'raw-pcm-recovery', 'RAWINPUT.JCR').equals(archive)).toBe(true);
  }, null, { isolateScratch: true, rawCaptureFault: rawBatchFault });
});

for (const fault of [
  { stage: '首块', barcode: 'PW/RAW-ZERO-FIRST', frame: 0 },
  { stage: '预热', barcode: 'PW/RAW-ZERO-WARMUP', frame: 960 },
]) {
  test(`Electron 董源零投影原始批次在${fault.stage}故障后保全和续录`, async () => {
    test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1' || process.env.JINGCHEN_PLAYWRIGHT_RAW_ZERO !== '1',
      '需要显式启用董源实机和 capture-test-faults 调试构建');
    test.setTimeout(120_000);
    await withFixture(true, async (page, output, { root, database, relaunch }) => {
      const sampleRate = 48_000;
      const targetFrames = sampleRate * 3;
      const warmupFrames = sampleRate / 20;
      const recordedChannels = [0, 5];
      const inputChannels = [0, 1, 2, 3, 4, 5];
      const interrupted = { sn: fault.barcode, model: `Playwright ${fault.stage}原始批次保全` };
      const followup = { sn: `${fault.barcode}-AFTER`, model: `Playwright ${fault.stage}保全后完整录音` };
      const originalRows = archiveRows(database);
      const captureStatus = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
      const positiveInteger = expect.stringMatching(/^[1-9]\d*$/);
      const sha256 = expect.stringMatching(/^[0-9a-f]{64}$/);
      await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
      const { choices: [{ config_id: configId, config_name: configName }] } = await page.evaluate(
        () => window.backend.invoke('test.config_choices'),
      );
      await page.getByRole('checkbox', { name: configName }).check();
      const startButton = page.getByRole('button', { name: /手动开始/ });
      const start = async order => {
        await page.getByPlaceholder('请输入条码').fill(order.sn);
        await page.getByPlaceholder('请输入产品型号').fill(order.model);
        await expect(startButton).toBeEnabled();
        await startButton.click();
      };

      await start(interrupted);
      let failed;
      await expect.poll(async () => {
        failed = await captureStatus();
        return failed;
      }, { timeout: 25_000, intervals: [50, 100, 200] }).toMatchObject({
        job_id: positiveInteger, origin: 'manual', config_id: configId, recorded_barcode: interrupted.sn,
        phase: 'failed', audio_data_id: null, received_frames: '0', durable_frames: '0', live_pcm: null,
        input_error: expect.stringContaining('injected pre-projection input failure'), writing_error: null,
        request_id: expect.stringMatching(/^[a-zA-Z0-9_-]+$/),
        planned_wav_path: expect.any(String), manifest_path: expect.any(String),
        raw_pcm: { phase: 'saved', handoff_pending: false, evidence: {
          request_id: expect.any(String), run_id: expect.any(String), audio_data_id: expect.any(String),
          stream_generation: positiveInteger, sample_rate: sampleRate, source_channels: inputChannels,
          start_frame: expect.stringMatching(/^\d+$/), end_frame: positiveInteger, frames: positiveInteger,
          accepted_through: positiveInteger, block_count: expect.any(Number),
          payload_sha256: sha256, archive_sha256: sha256, archive_path: expect.any(String),
          file_id: expect.stringMatching(/^[0-9a-f]{32}$/), sync_confirmed: true,
        } },
      });
      const { request_id: requestId, raw_pcm: { evidence } } = failed;
      const notice = page.locator('.manual-capture-notice');
      await expect(notice.getByRole('status', { name: '原始输入保全状态' }))
        .toContainText('原始输入已保存，取窗归属待核对');
      await expect(notice.getByText(`预留请求 ID ${requestId}`, { exact: true })).toBeVisible();
      expect(evidence.request_id).toBe(requestId);
      expect(evidence).not.toHaveProperty('prefix_sha256');
      expect(archiveRows(database)).toEqual(originalRows);

      const wavPath = path.join(output, path.basename(failed.planned_wav_path));
      const journalPath = path.join(output, path.basename(failed.manifest_path));
      const wav = fs.readFileSync(wavPath);
      const journal = fs.readFileSync(journalPath);
      const { binding, manifest } = JSON.parse(journal.toString('utf8')).bound_capture;
      const emptyDigest = createHash('sha256').update(Buffer.alloc(0)).digest();
      expect(binding.request_id).toBe(requestId);
      expect(manifest).toMatchObject({
        audio_data_id: evidence.audio_data_id, run_id: evidence.run_id, phase: 'partial',
        audio_complete: false, header_durable: true, header_bytes: 58,
        sample_rate: sampleRate, source_channels: recordedChannels, expected_frames: targetFrames,
        received_frames: 0, written_frames: 0, durable_frames: 0,
        payload_digest: { frames: 0, sha256: [...emptyDigest] },
        failure: expect.stringContaining('injected pre-projection input failure'),
      });
      expect(wav.length).toBe(manifest.header_bytes);
      expect(wav.toString('ascii', 0, 4)).toBe('RIFF');
      expect(wav.readUInt32LE(4)).toBe(wav.length - 8);
      expect(wav.toString('ascii', 8, 16)).toBe('WAVEfmt ');
      expect(wav.readUInt32LE(16)).toBe(18);
      expect(wav.readUInt16LE(20)).toBe(3);
      expect(wav.readUInt16LE(22)).toBe(recordedChannels.length);
      expect(wav.readUInt32LE(24)).toBe(sampleRate);
      expect(wav.readUInt32LE(28)).toBe(sampleRate * recordedChannels.length * 4);
      expect(wav.readUInt16LE(32)).toBe(recordedChannels.length * 4);
      expect(wav.readUInt16LE(34)).toBe(32);
      expect(wav.readUInt16LE(36)).toBe(0);
      expect(wav.toString('ascii', 38, 42)).toBe('fact');
      expect(wav.readUInt32LE(42)).toBe(4);
      expect(wav.readUInt32LE(46)).toBe(0);
      expect(wav.toString('ascii', 50, 54)).toBe('data');
      expect(wav.readUInt32LE(54)).toBe(0);

      const archive = readFixturePcmArchive(root, database, evidence, 'raw-pcm-recovery', 'RAWINPUT.JCR');
      const { descriptor } = verifyFixturePcmBytes(archive, evidence, /^JCRAW003$/);
      const identity = { request_id: requestId, audio_data_id: evidence.audio_data_id, run_id: evidence.run_id };
      expect(descriptor).toMatchObject({
        version: 3, sample_rate: sampleRate, source_channels: inputChannels,
        origin: { ...identity, generation_reserved_at: expect.any(String), reservation_sha256: expect.any(Array) },
        owners: [{ run_id: evidence.run_id, audio_data_id: evidence.audio_data_id, channels: recordedChannels,
          warmup_frames: warmupFrames, target_frames: targetFrames, durable_frames: 0 }],
      });
      expect(String(descriptor.stream_generation)).toBe(evidence.stream_generation);
      expect(descriptor.origin.reservation_sha256).toHaveLength(32);
      const reservation = readFixtureReservedCaptureOrigin(root, database, requestId);
      expect(reservation).toEqual({ ...identity, stream_generation: evidence.stream_generation,
        generation_reserved_at: descriptor.origin.generation_reserved_at,
        reservation_sha256: Buffer.from(descriptor.origin.reservation_sha256).toString('hex') });
      verifyFixtureKnownRawBlocks(descriptor, evidence);
      const rawStart = Number(evidence.start_frame);
      expect(rawStart).toBeGreaterThanOrEqual(fault.frame);
      expect(rawStart).toBeLessThan(warmupFrames);
      if (fault.frame === 0) {
        expect(rawStart).toBe(0);
        expect(descriptor.owners[0].bounds).toBeNull();
        expect(manifest).not.toHaveProperty('timing');
      } else {
        const bounds = { attach_sample: 0, warmup_frames: warmupFrames, retained_start: warmupFrames,
          target_frames: targetFrames, retained_end: warmupFrames + targetFrames, timing_quality: 'fresh_source_start' };
        const ownerBounds = descriptor.owners[0].bounds;
        expect(ownerBounds).toMatchObject(bounds);
        if (manifest.timing !== undefined) {
          expect(manifest.timing?.bounds).toEqual(ownerBounds);
        }
      }

      await start(followup);
      let saved;
      await expect.poll(async () => {
        saved = await captureStatus();
        return saved;
      }, { timeout: 20_000 }).toMatchObject({
        job_id: positiveInteger, phase: 'record_committed', recorded_barcode: followup.sn,
      });
      expect(BigInt(saved.job_id)).toBeGreaterThan(BigInt(failed.job_id));
      expect(saved.request_id).not.toBe(requestId);
      verifyCompleteRecording(saved, output, { id: configId, name: configName, sampleRate }, followup, 'manual');
      await expect.poll(() => page.evaluate(async job_id => (
        await window.backend.invoke('test.analysis_status', { job_id })
      ).phase, saved.job_id), { timeout: 20_000 }).toMatch(/^(complete|failed)$/);
      const rows = archiveRows(database);
      expect(rows.filter(row => row[0] === followup.sn).map(row => row.slice(0, 2))).toEqual([[followup.sn, followup.model]]);
      expect(rows.filter(row => row[0] !== followup.sn)).toEqual(originalRows);

      const reopened = await relaunch();
      await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
      const zero = await reopened.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
        request_id, verify_wav: true,
      }), requestId);
      expect(zero).toMatchObject({
        found: true, request_id: requestId, audio_data_id: evidence.audio_data_id, phase: 'partial',
        audio_complete: false, header_durable: true, metadata_state: 'no_row', review_available: false,
        received_frames: '0', written_frames: '0', durable_frames: '0', wav_verified: true,
        prefix_wav_verified: false, prefix_sha256: null,
      });
      const raw = await reopened.evaluate(request_id => window.backend.invoke('capture.raw_recovery_lookup', { request_id }), requestId);
      expect(raw).toMatchObject({ found: true, request_id: requestId, evidence });

      await reopened.getByRole('button', { name: '数据管理', exact: true }).click();
      await reopened.getByRole('button', { name: '录音核验', exact: true }).click();
      const recovery = reopened.getByRole('dialog', { name: '录音核验' });
      await recovery.getByLabel('预留请求 ID').fill(requestId);
      await recovery.getByRole('checkbox', { name: '核验 WAV', exact: true }).check();
      await recovery.getByRole('button', { name: '查询', exact: true }).click();
      await expect(recovery.getByText('原文件和空 WAV 文件头通过核验', { exact: true })).toBeVisible();
      await recovery.getByRole('button', { name: '核验原始输入', exact: true }).click();
      const result = recovery.getByTestId('raw-pcm-recovery-result');
      await expect(result.getByText('内容和同步凭据已核验', { exact: true })).toBeVisible();
      await expect(result.getByText(evidence.payload_sha256, { exact: true })).toBeVisible();
      await expect(result.getByText(`${evidence.start_frame} 至 ${evidence.end_frame}（不含结束帧）`, { exact: true })).toBeVisible();
      await recovery.getByRole('button', { name: '关闭录音核验' }).click();

      expect(archiveRows(database)).toEqual(rows);
      expect(readFixtureReservedCaptureOrigin(root, database, requestId)).toEqual(reservation);
      expect(fs.readFileSync(wavPath).equals(wav)).toBe(true);
      expect(fs.readFileSync(journalPath).equals(journal)).toBe(true);
      expect(readFixturePcmArchive(root, database, evidence, 'raw-pcm-recovery', 'RAWINPUT.JCR').equals(archive)).toBe(true);
      console.log(`董源${fault.stage}故障保全六通道原始帧 [${evidence.start_frame}, ${evidence.end_frame})，原 WAV 只有文件头。`
        + `同侧车下一任务入库 ${saved.durable_frames} 帧，重启核验通过。`);
    }, null, { isolateScratch: true, rawCaptureFault: fault });
  });
}

test('Electron 董源同次保全投影 PCM 和原始批次并正常收尾', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1' || process.env.JINGCHEN_PLAYWRIGHT_MIXED_PCM !== '1',
    '需要显式启用董源实机和 capture-test-faults 调试构建');
  test.setTimeout(120_000);
  await withFixture(true, async (page, output, { root, database, relaunch }) => {
    const sampleRate = 48_000;
    const targetFrames = sampleRate * 3;
    const recordedChannels = [0, 5];
    const inputChannels = [0, 1, 2, 3, 4, 5];
    const originalRows = archiveRows(database);
    const interrupted = { sn: mixedPcmFaultBarcode, model: 'Playwright 投影和原始 PCM 同次保全' };
    const followup = { sn: 'PW/MIXED-PCM-AFTER-HANDOFF', model: 'Playwright 两类 PCM 交接后完整录音' };
    const captureStatus = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
    const positiveInteger = expect.stringMatching(/^[1-9]\d*$/);
    const sha256 = expect.stringMatching(/^[0-9a-f]{64}$/);
    const evidence = {
      request_id: expect.any(String), run_id: expect.any(String), audio_data_id: expect.any(String),
      stream_generation: positiveInteger, sample_rate: sampleRate, sync_confirmed: true,
      start_frame: positiveInteger, end_frame: positiveInteger, frames: positiveInteger,
      payload_sha256: sha256, archive_sha256: sha256, archive_path: expect.any(String),
      file_id: expect.stringMatching(/^[0-9a-f]{32}$/),
    };
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [{ config_id: configId, config_name: configName }] } = await page.evaluate(
      () => window.backend.invoke('test.config_choices'),
    );
    const started = await requestManualRecording(page, configId, interrupted);
    expect(started).toMatchObject({ ok: true, value: { job_id: positiveInteger } });

    let partial;
    await expect.poll(async () => {
      partial = await captureStatus();
      return partial;
    }, { timeout: 25_000, intervals: [50, 100, 200] }).toMatchObject({
      job_id: started.value.job_id, origin: 'manual', config_id: configId, recorded_barcode: interrupted.sn,
      phase: 'partial', audio_data_id: null, durable_frames: positiveInteger,
      request_id: expect.stringMatching(/^[a-zA-Z0-9_-]+$/), planned_wav_path: expect.any(String),
      manifest_path: expect.any(String), input_error: expect.stringContaining('cannot retain pending writer command'),
      writing_error: null,
      live_pcm: { phase: 'saved', handoff_pending: false, evidence: {
        ...evidence, source_channels: recordedChannels, durable_frames: positiveInteger,
      } },
      raw_pcm: { phase: 'saved', handoff_pending: false, evidence: {
        ...evidence, source_channels: inputChannels, accepted_through: positiveInteger, block_count: expect.any(Number),
        commit_states: { committed: 0, not_committed: expect.any(Number), unknown: 0 },
      } },
    });
    const { request_id: requestId, live_pcm: { evidence: live }, raw_pcm: { evidence: raw } } = partial;
    const identity = { request_id: requestId, run_id: live.run_id, audio_data_id: live.audio_data_id,
      stream_generation: live.stream_generation };
    expect(live).toMatchObject(identity);
    expect(raw).toMatchObject(identity);
    expect(raw).not.toHaveProperty('prefix_sha256');
    expect(archiveRows(database)).toEqual(originalRows);

    const durable = Number(partial.durable_frames);
    const liveStart = Number(live.start_frame);
    const liveEnd = Number(live.end_frame);
    expect(durable).toBeGreaterThan(liveStart);
    expect(durable).toBeLessThan(liveEnd);
    expect(liveEnd).toBeLessThan(targetFrames);
    expect(liveEnd - liveStart).toBe(Number(live.frames));
    expect(Number(live.durable_frames)).toBeGreaterThanOrEqual(liveStart);
    expect(Number(live.durable_frames)).toBeLessThanOrEqual(durable);
    expect(partial.received_frames).toBe(live.end_frame);

    const wavPath = path.join(output, path.basename(partial.planned_wav_path));
    const journalPath = path.join(output, path.basename(partial.manifest_path));
    const originalWav = fs.readFileSync(wavPath);
    const originalJournal = fs.readFileSync(journalPath);
    const { binding, manifest } = JSON.parse(originalJournal.toString('utf8')).bound_capture;
    expect(binding.request_id).toBe(requestId);
    expect(manifest).toMatchObject({
      phase: 'partial', audio_complete: false, header_durable: true,
      audio_data_id: live.audio_data_id, run_id: live.run_id, sample_rate: sampleRate, source_channels: recordedChannels,
      expected_frames: targetFrames, received_frames: durable, written_frames: durable, durable_frames: durable,
      failure: expect.stringContaining('cannot retain pending writer command'),
    });
    const frameBytes = recordedChannels.length * 4;
    const wavPayload = originalWav.subarray(manifest.header_bytes);
    expect(originalWav.toString('ascii', 0, 4)).toBe('RIFF');
    expect(wavPayload.length).toBe(durable * frameBytes);
    const wavDigest = createHash('sha256').update(wavPayload).digest();
    expect(manifest.payload_digest).toEqual({ frames: durable, sha256: [...wavDigest] });

    const liveArchive = readFixtureLivePcmArchive(root, database, live);
    const rawArchive = readFixturePcmArchive(root, database, raw, 'raw-pcm-recovery', 'RAWINPUT.JCR');
    const { descriptor: liveDescriptor, payload: livePayload } = verifyFixturePcmBytes(liveArchive, live, /^JCRAW00[12]$/);
    const { descriptor: rawDescriptor } = verifyFixturePcmBytes(rawArchive, raw, /^JCRAW003$/);
    const owner = { audio_data_id: live.audio_data_id, run_id: live.run_id, channels: recordedChannels,
      bounds: { retained_start: expect.any(Number), target_frames: targetFrames } };
    expect(liveDescriptor).toMatchObject({
      kind: 'live', sample_rate: sampleRate, source_channels: recordedChannels,
      start_frame: liveStart, frames: Number(live.frames),
      owners: [{ ...owner, durable_frames: Number(live.durable_frames) }],
    });
    expect(String(liveDescriptor.stream_generation)).toBe(live.stream_generation);
    const retainedStart = liveDescriptor.owners[0].bounds.retained_start;
    expect(rawDescriptor).toMatchObject({
      version: 3, sample_rate: sampleRate, source_channels: inputChannels,
      owners: [{ ...owner, bounds: { retained_start: retainedStart, target_frames: targetFrames } }],
      origin: { request_id: requestId, run_id: live.run_id, audio_data_id: live.audio_data_id,
        generation_reserved_at: expect.any(String), reservation_sha256: expect.any(Array) },
    });
    expect(String(rawDescriptor.stream_generation)).toBe(raw.stream_generation);
    expect(rawDescriptor.origin.reservation_sha256).toHaveLength(32);
    const reservation = readFixtureReservedCaptureOrigin(root, database, requestId);
    expect(reservation).toEqual({ ...identity, generation_reserved_at: rawDescriptor.origin.generation_reserved_at,
      reservation_sha256: Buffer.from(rawDescriptor.origin.reservation_sha256).toString('hex') });
    const overlap = wavPayload.subarray(liveStart * frameBytes);
    expect(livePayload.subarray(0, overlap.length).equals(overlap)).toBe(true);
    expect(retainedStart + durable).toBeGreaterThanOrEqual(mixedPcmFaultFrame);
    expect(BigInt(retainedStart) + BigInt(live.end_frame)).toBe(BigInt(raw.start_frame));
    verifyFixtureKnownRawBlocks(rawDescriptor, raw);

    const next = await requestManualRecording(page, configId, followup);
    expect(next).toMatchObject({ ok: true, value: { job_id: positiveInteger } });
    expect(BigInt(next.value.job_id)).toBeGreaterThan(BigInt(started.value.job_id));
    let saved;
    await expect.poll(async () => {
      saved = await captureStatus();
      return saved;
    }, { timeout: 20_000 }).toMatchObject({ job_id: next.value.job_id, phase: 'record_committed' });
    expect(saved.request_id).not.toBe(requestId);
    verifyCompleteRecording(saved, output, { id: configId, name: configName, sampleRate }, followup, 'manual');
    await expect.poll(() => page.evaluate(async job_id => (
      await window.backend.invoke('test.analysis_status', { job_id })
    ).phase, saved.job_id), { timeout: 20_000 }).toMatch(/^(complete|failed)$/);
    const rowsBeforeRestart = archiveRows(database);
    expect(rowsBeforeRestart.filter(row => row[0] === followup.sn).map(row => row.slice(0, 2)))
      .toEqual([[followup.sn, followup.model]]);
    expect(rowsBeforeRestart.filter(row => row[0] !== followup.sn)).toEqual(originalRows);

    const reopened = await relaunch();
    await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const prefix = await reopened.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
      request_id, verify_wav: true,
    }), requestId);
    expect(prefix).toMatchObject({
      found: true, request_id: requestId, audio_data_id: live.audio_data_id, phase: 'partial', audio_complete: false,
      header_durable: true, metadata_state: 'no_row', durable_frames: String(durable), wav_verified: true,
      prefix_sha256: wavDigest.toString('hex'),
    });
    for (const [method, stored] of [['capture.live_recovery_lookup', live], ['capture.raw_recovery_lookup', raw]]) {
      const lookup = await reopened.evaluate(({ method, request_id }) => window.backend.invoke(method, { request_id }), {
        method, request_id: requestId,
      });
      expect(lookup).toMatchObject({ found: true, request_id: requestId, evidence: stored });
    }
    await reopened.getByRole('button', { name: '数据管理', exact: true }).click();
    await reopened.getByRole('button', { name: '录音核验', exact: true }).click();
    const recovery = reopened.getByRole('dialog', { name: '录音核验' });
    await recovery.getByLabel('预留请求 ID').fill(requestId);
    for (const [kind, action, stored] of [['live', '核验保全样本', live], ['raw', '核验原始输入', raw]]) {
      await recovery.getByRole('button', { name: action, exact: true }).click();
      const result = recovery.getByTestId(`${kind}-pcm-recovery-result`);
      await expect(result.getByText('内容和同步凭据已核验', { exact: true })).toBeVisible();
      await expect(result.getByText(stored.payload_sha256, { exact: true })).toBeVisible();
      await expect(result.getByText(`${stored.start_frame} 至 ${stored.end_frame}（不含结束帧）`, { exact: true })).toBeVisible();
    }
    await recovery.getByRole('button', { name: '关闭录音核验' }).click();

    expect(archiveRows(database)).toEqual(rowsBeforeRestart);
    expect(readFixtureReservedCaptureOrigin(root, database, requestId)).toEqual(reservation);
    expect(fs.readFileSync(wavPath).equals(originalWav)).toBe(true);
    expect(fs.readFileSync(journalPath).equals(originalJournal)).toBe(true);
    expect(readFixtureLivePcmArchive(root, database, live).equals(liveArchive)).toBe(true);
    expect(readFixturePcmArchive(root, database, raw, 'raw-pcm-recovery', 'RAWINPUT.JCR').equals(rawArchive)).toBe(true);
    console.log(`原 WAV 正常同步 ${durable} 帧部分录音，投影片 [${liveStart}, ${liveEnd}) 重叠 ${overlap.length} 字节。`
      + `六通道原始输入保全 [${raw.start_frame}, ${raw.end_frame})。同侧车下一笔完整入库 ${saved.durable_frames} 帧，重启核验通过。`);
  }, null, { isolateScratch: true, mixedCaptureFault: true });
});

test('Electron 董源提交状态未知时保全双份样本并在原侧车续录', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1' || process.env.JINGCHEN_PLAYWRIGHT_UNKNOWN_PCM !== '1',
    '需要显式启用董源实机和 capture-test-faults 调试构建');
  test.setTimeout(130_000);
  await verifyUnknownCaptureHandoff(false);
});

test('Electron 董源提交状态未知且 WAV 追加受锁后保全前缀并续录', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1' || process.env.JINGCHEN_PLAYWRIGHT_UNKNOWN_PCM_APPEND_LOCK !== '1',
    '需要显式启用董源实机和 capture-test-faults 调试构建');
  test.setTimeout(130_000);
  await verifyUnknownCaptureHandoff(true);
});

async function verifyUnknownCaptureHandoff(appendLocked) {
  await withFixture(true, async (page, output, { app, root, installation, database, relaunch }) => {
    const sampleRate = 48_000;
    const recordedChannels = [0, 5];
    const inputChannels = [0, 1, 2, 3, 4, 5];
    const frameBytes = recordedChannels.length * 4;
    const lockedFrame = unknownPcmFaultFrame - sampleRate / 20;
    const interrupted = { sn: unknownPcmFaultBarcode, model: 'Playwright 提交状态未知时保全双份样本' };
    const followup = { sn: 'PW/UNKNOWN-PCM-AFTER-HANDOFF', model: 'Playwright 原侧车交接后完整录音' };
    const originalRows = archiveRows(database);
    const captureStatus = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
    const positiveInteger = expect.stringMatching(/^[1-9]\d*$/);
    const sha256 = expect.stringMatching(/^[0-9a-f]{64}$/);
    const archiveEvidence = {
      request_id: expect.any(String), run_id: expect.any(String), audio_data_id: expect.any(String),
      stream_generation: positiveInteger, sample_rate: sampleRate, block_count: expect.any(Number),
      payload_sha256: sha256, archive_sha256: sha256, archive_path: expect.any(String),
      file_id: expect.stringMatching(/^[0-9a-f]{32}$/), sync_confirmed: true,
    };
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [{ config_id: configId, config_name: configName }] } = await page.evaluate(
      () => window.backend.invoke('test.config_choices'),
    );
    await bindFixtureCrashOwner(app, { root, installation, database }, {
      method: 'test.start_manual', configId, workorder: { barcode: interrupted.sn, product_model: interrupted.model },
    });
    await page.getByRole('checkbox', { name: configName }).check();
    const startButton = page.getByRole('button', { name: /手动开始/ });
    const start = async order => {
      await page.getByPlaceholder('请输入条码').fill(order.sn);
      await page.getByPlaceholder('请输入产品型号').fill(order.model);
      await expect(startButton).toBeEnabled();
      await startButton.click();
    };
    await start(interrupted);

    let partial;
    let checkpoint;
    let lock;
    try {
      if (appendLocked) {
        let active;
        await expect.poll(async () => {
          const status = await captureStatus();
          if (status.phase === 'capturing' && status.recorded_barcode === interrupted.sn
              && status.request_id && status.planned_wav_path) active = status;
          return active?.request_id;
        }, { timeout: 7_000, intervals: [25, 45, 75] }).toEqual(expect.any(String));
        const wav = path.join(output, path.basename(active.planned_wav_path));
        let journal;
        await expect.poll(() => {
          if (!fs.existsSync(wav)) return false;
          for (const name of fs.readdirSync(output)) {
            if (!name.endsWith('.capture.json')) continue;
            const candidate = path.join(output, name);
            try {
              const bound = JSON.parse(fs.readFileSync(candidate, 'utf8')).bound_capture;
              if (bound?.binding?.request_id === active.request_id) {
                journal = candidate;
                return true;
              }
            } catch (error) {
              if (!['EACCES', 'EPERM', 'EBUSY', 'ENOENT'].includes(error.code)) throw error;
            }
          }
          return false;
        }, { timeout: 2_000, intervals: [25, 45, 75] }).toBe(true);
        lock = lockFixtureAppendRange(root, wav, journal, active.request_id, lockedFrame);
        expect(await lock.waitForLock()).toBe(`LOCKED ${lockedFrame}`);

        await expect.poll(() => {
          try {
            const { binding, manifest } = JSON.parse(fs.readFileSync(journal, 'utf8')).bound_capture;
            const frames = manifest.durable_frames;
            if (binding.request_id !== active.request_id || manifest.phase !== 'capturing' || !manifest.header_durable
                || frames <= 0 || frames >= lockedFrame || manifest.payload_digest?.frames !== frames) return 0;
            const samples = Buffer.alloc(frames * frameBytes);
            const input = fs.openSync(wav, 'r');
            try {
              expect(fs.readSync(input, samples, 0, samples.length, manifest.header_bytes)).toBe(samples.length);
            } finally {
              fs.closeSync(input);
            }
            expect([...createHash('sha256').update(samples).digest()]).toEqual(manifest.payload_digest.sha256);
            checkpoint = { binding, frames, digest: manifest.payload_digest, samples };
            return frames;
          } catch (error) {
            if (['EACCES', 'EPERM', 'EBUSY', 'ENOENT'].includes(error.code)) return 0;
            throw error;
          }
        }, { timeout: 6_000, intervals: [20, 30, 50] }).toBeGreaterThan(0);
      }

      await expect.poll(async () => {
        partial = await captureStatus();
        return partial;
      }, { timeout: 30_000, intervals: [50, 100, 200] }).toMatchObject({
        job_id: positiveInteger, origin: 'manual', config_id: configId, recorded_barcode: interrupted.sn,
        phase: 'partial', audio_data_id: null, durable_frames: checkpoint ? String(checkpoint.frames) : positiveInteger,
        live_pcm: null, request_id: checkpoint?.binding.request_id ?? expect.stringMatching(/^[a-zA-Z0-9_-]+$/),
        planned_wav_path: expect.any(String), manifest_path: expect.any(String),
        input_error: 'input dispatch panicked; block commit state is unknown',
        writing_error: appendLocked ? expect.stringContaining('WAV append failed') : null,
        raw_pcm: { phase: 'saved', handoff_pending: false, evidence: {
          ...archiveEvidence, source_channels: inputChannels, start_frame: positiveInteger, end_frame: positiveInteger,
          frames: positiveInteger, accepted_through: positiveInteger,
          commit_states: { committed: 0, not_committed: expect.any(Number), unknown: 1 },
        } },
        projected_pcm: { phase: 'saved', evidence: {
          ...archiveEvidence, source_channels: recordedChannels, total_samples: positiveInteger,
        } },
      });
    } finally {
      if (lock) await lock.release();
    }
    const { request_id: requestId, raw_pcm: { evidence: raw }, projected_pcm: { evidence: projected } } = partial;
    const ownerPid = await app.evaluate(() => globalThis.sidecarCrashFixture.child?.pid);
    expect(Number.isSafeInteger(ownerPid) && ownerPid > 0).toBe(true);
    const notice = page.locator('.manual-capture-notice');
    await expect(page.locator('.control-panel').getByText('部分录音已保存', { exact: true })).toBeVisible({ timeout: 6_000 });
    await expect(notice.getByText(/投影样本已保全，提交状态待核对/)).toBeVisible({ timeout: 6_000 });
    if (appendLocked) {
      await expect(notice.getByText('已核验原 WAV 的同步前缀和两份样本保全凭据，提交状态待核对', { exact: true })).toBeVisible();
    }
    const identity = { request_id: requestId, audio_data_id: raw.audio_data_id, run_id: raw.run_id };
    expect(raw).toMatchObject(identity);
    expect(projected).toMatchObject({ ...identity, stream_generation: raw.stream_generation });
    expect(raw).not.toHaveProperty('prefix_sha256');
    expect(projected).not.toHaveProperty('prefix_sha256');

    const rawArchive = readFixturePcmArchive(root, database, raw, 'raw-pcm-recovery', 'RAWINPUT.JCR');
    const projectedArchive = readFixturePcmArchive(root, database, projected, 'projected-pcm-diagnostic', 'PROJECT.JCR');
    const { descriptor: rawDescriptor, payload: rawPayload } = verifyFixturePcmBytes(rawArchive, raw, /^JCRAW003$/);
    const totalProjected = BigInt(projected.total_samples);
    const { descriptor: projectedDescriptor, payload: projectedPayload } = verifyFixturePcmBytes(
      projectedArchive, projected, /^JCPRJ001$/, totalProjected,
    );
    const declaredOwner = { audio_data_id: raw.audio_data_id, run_id: raw.run_id,
      bounds: { retained_start: expect.any(Number) } };
    expect(rawDescriptor).toMatchObject({
      version: 3, sample_rate: sampleRate, source_channels: inputChannels,
      owners: [{ ...declaredOwner, channels: recordedChannels }],
      origin: { ...identity, generation_reserved_at: expect.any(String), reservation_sha256: expect.any(Array) },
    });
    expect(projectedDescriptor).toMatchObject({
      version: 1, sample_rate: sampleRate, source_channels: recordedChannels, owner: declaredOwner,
    });
    expect(String(rawDescriptor.stream_generation)).toBe(raw.stream_generation);
    expect(String(projectedDescriptor.stream_generation)).toBe(raw.stream_generation);
    expect(rawDescriptor.origin.reservation_sha256).toHaveLength(32);
    const reservation = readFixtureReservedCaptureOrigin(root, database, requestId);
    expect(reservation).toEqual({ ...identity, stream_generation: raw.stream_generation,
      generation_reserved_at: rawDescriptor.origin.generation_reserved_at,
      reservation_sha256: Buffer.from(rawDescriptor.origin.reservation_sha256).toString('hex') });

    const firstRaw = rawDescriptor.blocks[0];
    expect(rawDescriptor.blocks).toHaveLength(raw.block_count);
    expect(firstRaw.block_start).toBeGreaterThanOrEqual(unknownPcmFaultFrame);
    expect(String(firstRaw.block_start)).toBe(raw.start_frame);
    expect(firstRaw).not.toHaveProperty('engine_commit_state');
    expect(raw.commit_states.not_committed).toBe(raw.block_count - 1);
    expect(String(rawDescriptor.accepted_through)).toBe(raw.accepted_through);
    let rawBoundary = firstRaw.block_start;
    let rawFrames = 0;
    for (const [index, block] of rawDescriptor.blocks.entries()) {
      expect(Number.isSafeInteger(block.block_start) && Number.isSafeInteger(block.block_frames)).toBe(true);
      expect(block.block_start).toBeGreaterThanOrEqual(rawBoundary);
      expect(block.block_frames).toBeGreaterThan(0);
      if (index > 0) expect(block.engine_commit_state).toBe('not_committed');
      rawBoundary = block.block_start + block.block_frames;
      rawFrames += block.block_frames;
    }
    expect(String(rawFrames)).toBe(raw.frames);
    expect(String(rawBoundary)).toBe(raw.end_frame);
    expect(BigInt(raw.end_frame)).toBeLessThanOrEqual(BigInt(raw.accepted_through));

    // This fixture knows the original projection and callback were for the same test window.
    const retainedStart = projectedDescriptor.owner.bounds.retained_start;
    expect(Number.isSafeInteger(retainedStart)).toBe(true);
    expect(retainedStart).toBe(rawDescriptor.owners[0].bounds.retained_start);
    const rawColumns = recordedChannels.map(channel => inputChannels.indexOf(channel));
    const firstRawSelected = Buffer.alloc(firstRaw.block_frames * frameBytes);
    for (let frame = 0; frame < firstRaw.block_frames; frame++) {
      for (const [column, rawColumn] of rawColumns.entries()) {
        const rawOffset = (frame * inputChannels.length + rawColumn) * 4;
        rawPayload.copy(firstRawSelected, frame * frameBytes + column * 4, rawOffset, rawOffset + 4);
      }
    }
    expect(projectedDescriptor.pending_blocks ?? []).toEqual([]);
    expect(projectedDescriptor.blocks).toHaveLength(projected.block_count);
    let projectedOffset = 0;
    let comparedBytes = 0;
    for (const block of projectedDescriptor.blocks) {
      expect(Number.isSafeInteger(block.start_frame) && Number.isSafeInteger(block.end_frame)).toBe(true);
      expect(block.end_frame).toBeGreaterThan(block.start_frame);
      expect(block.sample_count).toBe((block.end_frame - block.start_frame) * recordedChannels.length);
      const blockStart = retainedStart + block.start_frame;
      const overlapStart = Math.max(blockStart, firstRaw.block_start);
      const overlapEnd = Math.min(retainedStart + block.end_frame, firstRaw.block_start + firstRaw.block_frames);
      if (overlapEnd > overlapStart) {
        const bytes = (overlapEnd - overlapStart) * frameBytes;
        const projectedStart = projectedOffset + (overlapStart - blockStart) * frameBytes;
        const rawStart = (overlapStart - firstRaw.block_start) * frameBytes;
        expect(projectedPayload.subarray(projectedStart, projectedStart + bytes)
          .equals(firstRawSelected.subarray(rawStart, rawStart + bytes))).toBe(true);
        comparedBytes += bytes;
      }
      projectedOffset += block.sample_count * 4;
    }
    expect(projectedOffset).toBe(projectedPayload.length);
    expect(comparedBytes).toBeGreaterThan(0);

    const wavPath = path.join(output, path.basename(partial.planned_wav_path));
    const manifestPath = path.join(output, path.basename(partial.manifest_path));
    const wav = fs.readFileSync(wavPath);
    const journal = fs.readFileSync(manifestPath);
    const { binding, manifest } = JSON.parse(journal.toString('utf8')).bound_capture;
    const durable = Number(partial.durable_frames);
    expect(binding.request_id).toBe(requestId);
    expect(manifest).toMatchObject({
      audio_data_id: raw.audio_data_id, run_id: raw.run_id, phase: 'partial', audio_complete: false, header_durable: true,
      sample_rate: sampleRate, source_channels: recordedChannels, expected_frames: 144_000,
      received_frames: durable, written_frames: durable, durable_frames: durable,
    });
    expect(durable).toBeGreaterThan(0);
    expect(durable).toBeLessThan(manifest.expected_frames);
    expect(retainedStart + durable).toBeLessThanOrEqual(firstRaw.block_start + firstRaw.block_frames);
    expect(wav.toString('ascii', 0, 4)).toBe('RIFF');
    const wavPayload = wav.subarray(manifest.header_bytes);
    const prefix = wavPayload.subarray(0, durable * frameBytes);
    expect(prefix.length).toBe(durable * frameBytes);
    const prefixDigest = createHash('sha256').update(prefix).digest();
    expect(manifest.payload_digest).toEqual({ frames: durable, sha256: [...prefixDigest] });
    if (appendLocked) {
      expect(binding).toEqual(checkpoint.binding);
      expect(retainedStart + lockedFrame).toBe(firstRaw.block_start);
      expect(durable).toBeLessThan(lockedFrame);
      expect(manifest.failure).toContain('WAV append failed');
      expect(manifest.payload_digest).toEqual(checkpoint.digest);
      expect(prefix.equals(checkpoint.samples)).toBe(true);
      expect(wavPayload.length).toBeLessThanOrEqual(lockedFrame * frameBytes);

      let checkedThrough = prefix.length;
      let offset = 0;
      for (const block of projectedDescriptor.blocks) {
        const blockStart = block.start_frame * frameBytes;
        const startByte = Math.max(blockStart, prefix.length);
        const endByte = Math.min(block.end_frame * frameBytes, wavPayload.length);
        if (endByte > startByte) {
          expect(startByte).toBe(checkedThrough);
          const projectedStart = offset + startByte - blockStart;
          expect(projectedPayload.subarray(projectedStart, projectedStart + endByte - startByte)
            .equals(wavPayload.subarray(startByte, endByte))).toBe(true);
          checkedThrough = endByte;
        }
        offset += block.sample_count * 4;
      }
      expect(checkedThrough).toBe(wavPayload.length);
    } else {
      expect(wavPayload.length).toBe(prefix.length);
      expect(wav.readUInt32LE(4)).toBe(wav.length - 8);
      expect(wav.readUInt32LE(manifest.header_bytes - 12)).toBe(durable);
      expect(wav.readUInt32LE(manifest.header_bytes - 4)).toBe(prefix.length);
      const wavOverlap = prefix.subarray(Math.max(0, firstRaw.block_start - retainedStart) * frameBytes);
      const rawOverlapOffset = Math.max(0, retainedStart - firstRaw.block_start) * frameBytes;
      expect(wavOverlap.equals(firstRawSelected.subarray(rawOverlapOffset, rawOverlapOffset + wavOverlap.length))).toBe(true);
    }

    expect(archiveRows(database)).toEqual(originalRows);
    await bindFixtureCrashOwner(app, { root, installation, database }, {
      method: 'test.start_manual', configId, workorder: { barcode: followup.sn, product_model: followup.model },
    });
    await start(followup);
    let saved;
    await expect.poll(async () => {
      saved = await captureStatus();
      return saved;
    }, { timeout: 20_000 }).toMatchObject({
      job_id: positiveInteger, phase: 'record_committed', recorded_barcode: followup.sn,
      input_error: null, writing_error: null, projected_pcm: null,
    });
    expect(await app.evaluate(() => globalThis.sidecarCrashFixture.child?.pid)).toBe(ownerPid);
    expect(BigInt(saved.job_id)).toBeGreaterThan(BigInt(partial.job_id));
    expect(saved.request_id).not.toBe(requestId);
    verifyCompleteRecording(saved, output, { id: configId, name: configName, sampleRate }, followup, 'manual');
    await expect.poll(() => page.evaluate(async job_id => (
      await window.backend.invoke('test.analysis_status', { job_id })
    ).phase, saved.job_id), { timeout: 20_000 }).toMatch(/^(complete|failed)$/);
    const rows = archiveRows(database);
    expect(rows.filter(row => row[0] === followup.sn).map(row => row.slice(0, 2))).toEqual([[followup.sn, followup.model]]);
    expect(rows.filter(row => row[0] !== followup.sn)).toEqual(originalRows);

    const reopened = await relaunch();
    await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const original = await reopened.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
      request_id, verify_wav: true,
    }), requestId);
    expect(original).toMatchObject({
      found: true, request_id: requestId, audio_data_id: raw.audio_data_id, phase: 'partial',
      audio_complete: false, metadata_state: 'no_row', header_durable: true, durable_frames: String(durable),
      prefix_sha256: prefixDigest.toString('hex'), review_available: false,
    });
    if (wavPayload.length > prefix.length) {
      expect(original).toMatchObject({ wav_verified: false, prefix_wav_verified: true });
    } else if (appendLocked) {
      expect(original.wav_verified === true || original.prefix_wav_verified === true).toBe(true);
    } else {
      expect(original.wav_verified).toBe(true);
    }
    for (const [method, evidence] of [['capture.raw_recovery_lookup', raw], ['capture.projected_recovery_lookup', projected]]) {
      const lookup = await reopened.evaluate(({ method, request_id }) => window.backend.invoke(method, { request_id }), {
        method, request_id: requestId,
      });
      expect(lookup).toMatchObject({ found: true, request_id: requestId, evidence });
    }

    await reopened.getByRole('button', { name: '数据管理', exact: true }).click();
    await reopened.getByRole('button', { name: '录音核验', exact: true }).click();
    const recovery = reopened.getByRole('dialog', { name: '录音核验' });
    await recovery.getByLabel('预留请求 ID').fill(requestId);
    await recovery.getByRole('button', { name: '核验原始输入', exact: true }).click();
    const rawResult = recovery.getByTestId('raw-pcm-recovery-result');
    await expect(rawResult.getByText('内容和同步凭据已核验', { exact: true })).toBeVisible();
    await expect(rawResult.getByText(raw.payload_sha256, { exact: true })).toBeVisible();
    await expect(rawResult.getByText('待核对', { exact: true })).toBeVisible();
    await recovery.getByRole('button', { name: '核验投影样本', exact: true }).click();
    const projectedResult = recovery.getByTestId('projected-pcm-recovery-result');
    await expect(projectedResult.getByText('内容和同步凭据已核验', { exact: true })).toBeVisible();
    await expect(projectedResult.getByText(projected.payload_sha256, { exact: true })).toBeVisible();
    await expect(projectedResult.getByText('提交及取窗归属', { exact: true })).toBeVisible();
    await expect(projectedResult.getByText('待核对', { exact: true })).toBeVisible();
    await recovery.getByRole('button', { name: '关闭录音核验' }).click();

    expect(archiveRows(database)).toEqual(rows);
    expect(readFixtureReservedCaptureOrigin(root, database, requestId)).toEqual(reservation);
    expect(fs.readFileSync(wavPath).equals(wav)).toBe(true);
    expect(fs.readFileSync(manifestPath).equals(journal)).toBe(true);
    expect(readFixturePcmArchive(root, database, raw, 'raw-pcm-recovery', 'RAWINPUT.JCR').equals(rawArchive)).toBe(true);
    expect(readFixturePcmArchive(root, database, projected, 'projected-pcm-diagnostic', 'PROJECT.JCR')
      .equals(projectedArchive)).toBe(true);
    console.log(`未知提交原始块 [${firstRaw.block_start}, ${firstRaw.block_start + firstRaw.block_frames})，`
      + `两份归档重叠区比较 ${comparedBytes} 字节，原 WAV 同步 ${durable} 帧。`
      + (appendLocked ? `实际追加锁帧 ${lockedFrame}，复验原 WAV 物理尾部 ${wavPayload.length - prefix.length} 字节。` : '')
      + `同侧车录满并入库 ${saved.durable_frames} 帧，正常重启后按原请求核验通过。`);
  }, null, { isolateScratch: true, unknownCaptureFault: true });
}

test('Electron 董源输入打开后 SQLite 准备受阻，释放后同配置完整录音', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(95_000);
  await withFixture(true, async (page, output, { root, database }) => {
    const originalRows = archiveRows(database);
    const first = { sn: 'PW/PREPARE-SQLITE-LOCK', model: 'Playwright 写锁期间录音准备' };
    const next = { sn: 'PW/PREPARE-SQLITE-RELEASED', model: 'Playwright 写锁解除后录音' };
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [{ config_id: configId, config_name: configName }] } = await page.evaluate(
      () => window.backend.invoke('test.config_choices'),
    );
    const fixture = { root, database, output };
    const failed = await expectLockedRecordingPreparation(page, fixture, configId, first);
    const startedNext = await requestManualRecording(page, configId, next);
    expect(startedNext).toMatchObject({ ok: true, value: { job_id: expect.any(String) } });
    let saved;
    await expect.poll(async () => {
      saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      return saved;
    }, { timeout: 20_000 }).toMatchObject({
      job_id: startedNext.value.job_id, phase: 'record_committed', recorded_barcode: next.sn,
    });
    verifyCompleteRecording(saved, output, { id: configId, name: configName }, next, 'manual');
    const receipt = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup',
      { request_id, verify_wav: true }), saved.request_id);
    expect(receipt).toMatchObject({
      found: true, wav_verified: true, metadata_state: 'committed_present', durable_frames: '144000',
      audio_data_id: saved.audio_data_id,
    });
    const rows = archiveRows(database);
    expect(rows).toHaveLength(originalRows.length + 1);
    expect(rows).toEqual(expect.arrayContaining(originalRows));
    expect(rows.filter(row => row[0] === next.sn).map(row => row.slice(0, 2))).toEqual([[next.sn, next.model]]);
    assertUnreservedCapture(fixture, failed);
    console.log(`同一董源配置下一任务 ${saved.job_id} 入库 ${saved.durable_frames} 帧，原 WAV 摘要与唯一业务行已核对。`);
  }, null, { isolateScratch: true });
});

test('Electron 精确删除配置，拒绝旧确认并在回执丢失后核对档案和选择', async () => {
  test.setTimeout(180_000);
  await withFixture(false, async (page, output, { app, root, installation, database, relaunch }) => {
    const target = '9007199254740993';
    const adjacent = '9007199254740992';
    const initialName = '待退役的精确配置';
    const renamed = '已改名的精确配置';
    const golden = path.join(root, 'kept-golden.wav');
    const archived = path.join(root, 'kept-recording.wav');
    const pcm = monoPcm16Wav(48000, 144_000);
    fs.writeFileSync(golden, pcm, { flag: 'wx' });
    fs.writeFileSync(archived, pcm, { flag: 'wx' });
    const seed = spawnSync('python', ['-c', String.raw`
import json, sqlite3, sys
from pathlib import Path
root, database, golden, archived = (Path(arg).resolve() for arg in sys.argv[1:5])
assert root.name.startswith('jingchen-playwright-') and database == root / 'isolated.db'
assert golden.parent == root and archived.parent == root
sys.path.insert(0, sys.argv[8])
from fixture_schema import insert_row
target, neighbor = (int(arg) for arg in sys.argv[5:7])
conn = sqlite3.connect(str(database))
try:
    conn.execute('PRAGMA foreign_keys=ON')
    with conn:
        for config_id, name in ((target, sys.argv[7]), (neighbor, '相邻配置')):
            insert_row(conn, 'test_config_table', config_id=config_id, config_name=name,
                       selected_channels='[0]' if config_id == target else '[]')
            insert_row(conn, 'channel_config_table', config_id=config_id, channel_index=0, golden_sample_path=str(golden),
                       golden_sample_label='保留的参考', golden_sample_source_channel=0, golden_sample_start_sample=0,
                       golden_sample_num_samples=144000, golden_sample_start_ms=0, golden_sample_duration_ms=3000,
                       golden_sample_sample_rate=48000)
        tool = conn.execute("SELECT toolchain_id FROM ai_toolchain_table WHERE toolchain_id='smoke-tool'").fetchone()
        assert tool is not None
        insert_row(conn, 'test_config_ai_binding_table', config_id=target, toolchain_id=tool[0], enabled=True)
        insert_row(conn, 'audio_data_table', audio_data_id='kept-recording', file_path=str(archived), product_model='历史型号',
                   sample_rate=48000, record_date='2026-11-21T09:00:00+08:00', barcode='KEPT-SN', labels='OK', label_source='manual',
                   config_content=json.dumps({'config_id': target, 'channels': [{'golden_sample_path': str(golden)}]}))
finally:
    conn.close()
`, root, database, golden, archived, target, adjacent, initialName, path.join(desktop, 'tests')], {
      cwd: desktop, windowsHide: true, encoding: 'utf8',
    });
    expect(seed.status, seed.stderr || seed.error?.message).toBe(0);
    const before = archiveRows(database);
    const exported = path.join(root, 'config-exact.dy');
    await app.evaluate(({ dialog }, { exported, packagePath }) => {
      dialog.showSaveDialog = async () => ({ canceled: false, filePath: exported });
      const { createRequire } = process.getBuiltinModule('module');
      const { RustBackend, BackendError } = createRequire(packagePath)('./dist-electron/backend.js');
      const original = RustBackend.prototype.invoke;
      let loseDeleteReply = true;
      RustBackend.prototype.invoke = async function (method, params, ...args) {
        const value = await original.call(this, method, params, ...args);
        if (method === 'config.delete' && value?.deleted === true && loseDeleteReply) {
          loseDeleteReply = false;
          throw new BackendError('BACKEND_TIMEOUT', '模拟删除回执丢失', true);
        }
        return value;
      };
    }, { exported, packagePath: path.join(installation, 'desktop', 'package.json') });

    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const go = name => page.getByRole('button', { name, exact: true }).click();
    const config = name => page.getByRole('button', { name: new RegExp(name) });
    await go('配置');
    await config(initialName).click();
    await page.getByRole('button', { name: '重命名', exact: true }).click();
    const rename = page.getByRole('dialog', { name: '重命名配置' });
    await rename.getByLabel(/配置名称/).fill(renamed);
    await rename.getByRole('button', { name: '保存', exact: true }).click();
    await expect(rename).toHaveCount(0);
    await expect(config(renamed)).toContainText(target);
    await page.getByRole('button', { name: '编辑时长', exact: true }).click();
    const timing = page.getByRole('dialog', { name: '录音和分析时长' });
    await timing.getByLabel('录音时长（秒）').fill('6');
    await timing.getByRole('button', { name: '保存', exact: true }).click();
    await expect(timing).toHaveCount(0);
    await page.getByRole('button', { name: '导出配置', exact: true }).click();
    await page.getByRole('button', { name: '选择保存位置', exact: true }).click();
    await expect(page.getByText('配置包已导出。', { exact: true })).toBeVisible();
    expect(fs.statSync(exported).size).toBeGreaterThan(0);
    const edit = await page.evaluate(config_id => window.backend.invoke('config.get', { config_id }), target);
    expect(edit.config).toMatchObject({ config_id_exact: target, config_name: renamed, record_duration: 6 });

    await go('测试');
    await page.getByRole('checkbox', { name: '相邻配置' }).check();
    await page.getByRole('checkbox', { name: renamed }).check();
    const savedSelection = () => page.evaluate(db => JSON.parse(window.localStorage.getItem(`jingchen.workorder.config-ids.v1:${db}`)), database);
    expect(await savedSelection()).toEqual([adjacent, target]);
    await go('配置');
    await config(renamed).click();
    await page.getByTestId('config-delete-open').click();
    const modal = page.getByTestId('config-delete-dialog');
    const commit = modal.getByTestId('config-delete-commit');
    await expect(modal).toContainText(target);
    await expect(modal).toContainText(renamed);
    const editedOutsideDesktop = spawnSync('python', ['-c', String.raw`
import sqlite3, sys
from pathlib import Path
root, database = (Path(arg).resolve() for arg in sys.argv[1:3])
assert root.name.startswith('jingchen-playwright-') and database == root / 'isolated.db'
with sqlite3.connect(database.as_uri() + '?mode=rw', uri=True) as db:
    assert db.execute('UPDATE test_config_table SET updated_time=? WHERE config_id=?', ('2026-11-21 12:34:56', int(sys.argv[3]))).rowcount == 1
`, root, database, target], { windowsHide: true, encoding: 'utf8' });
    expect(editedOutsideDesktop.status, editedOutsideDesktop.stderr || editedOutsideDesktop.error?.message).toBe(0);
    await commit.click();
    await expect(modal.getByRole('alert')).toContainText('已变化');
    expect(await savedSelection()).toEqual([adjacent, target]);

    await modal.getByRole('button', { name: '重新核对配置', exact: true }).click();
    await expect(modal).toContainText(renamed);
    await commit.click();
    await expect(modal.getByTestId('config-delete-state')).toContainText('删除结果待核对');
    await modal.getByTestId('config-delete-check').click();
    await expect(modal).toHaveCount(0);
    await expect(page.getByText(/配置删除结果未确认/)).toHaveCount(0);
    await expect(config(renamed)).toHaveCount(0);
    expect(await savedSelection()).toEqual([adjacent]);
    expect(fs.readFileSync(golden)).toEqual(pcm);
    expect(fs.readFileSync(archived)).toEqual(pcm);
    expect(archiveRows(database)).toEqual(before);
    const { config_id } = await page.evaluate(() => window.backend.invoke('config.create', { config_name: '退役后新建' }));
    expect(config_id).toBe('9007199254740994');

    // Simulate a previously deployed client explicitly reusing a number.
    const replaced = spawnSync('python', ['-c', String.raw`
import sqlite3, sys
from pathlib import Path
root, database = (Path(arg).resolve() for arg in sys.argv[1:3])
assert root.name.startswith('jingchen-playwright-') and database == root / 'isolated.db'
sys.path.insert(0, sys.argv[4])
from fixture_schema import insert_row
conn = sqlite3.connect(str(database))
try:
    conn.execute('PRAGMA foreign_keys=ON')
    with conn:
        insert_row(conn, 'test_config_table', config_id=int(sys.argv[3]), config_name='旧端复用的编号')
finally:
    conn.close()
`, root, database, target, path.join(desktop, 'tests')], { cwd: desktop, windowsHide: true, encoding: 'utf8' });
    expect(replaced.status, replaced.stderr || replaced.error?.message).toBe(0);
    await page.evaluate(({ database, target, adjacent }) => {
      window.localStorage.setItem(`jingchen.workorder.config-ids.v1:${database}`, JSON.stringify([adjacent, target]));
    }, { database, target, adjacent });
    const reopened = await relaunch();
    await expect(reopened.locator('.test-config-selection')).toContainText('已选 1 项');
    await expect(reopened.locator('.test-config-selected')).toContainText(adjacent);
    await expect(reopened.locator('.test-config-selected')).toHaveCount(1);
    const staleSelection = await reopened.evaluate(async config_id => {
      const config_generations = { [config_id]: null };
      const workorder = { barcode: 'OBSOLETE-SELECTION', product_model: '过期工单' };
      const arm = await window.backend.invokeFactory('factory.arm', { config_id, config_generations });
      const scan = await window.backend.invokeManualCapture('test.start_scan', {
        config_ids: [config_id], scan_id: 'c'.repeat(32), arm_id: null, config_generations, workorder,
      });
      const manual = await window.backend.invokeManualCapture('test.start_manual', { config_id, config_generations, workorder });
      return { arm, scan, manual };
    }, target);
    expect(staleSelection.arm).toMatchObject({ ok: false, error: { code: 'CONFIG_SELECTION_CHANGED' } });
    expect(staleSelection.scan).toMatchObject({ ok: false, error: { code: 'CONFIG_SELECTION_CHANGED' } });
    expect(staleSelection.manual).toMatchObject({ ok: true, value: { job_id: expect.any(String) } });
    await expect.poll(() => reopened.evaluate(() => window.backend.invoke('test.capture_status'))).toMatchObject({
      job_id: staleSelection.manual.value.job_id, phase: 'failed', detail: expect.stringContaining('重新选择'),
    });
    expect(fs.existsSync(output)).toBe(false);
    await reopened.getByRole('checkbox', { name: '旧端复用的编号' }).check();
    expect(await reopened.evaluate(db => JSON.parse(window.localStorage.getItem(`jingchen.workorder.config-ids.v1:${db}`)), database))
      .toEqual([adjacent, { config_id: target, config_generation: expect.stringMatching(/^[a-f0-9]{32}$/) }]);
    const reselected = await relaunch();
    await expect(reselected.locator('.test-config-selection')).toContainText('已选 2 项');
    await expect(reselected.locator('.test-config-selected').last()).toContainText('旧端复用的编号');
    await reselected.getByRole('button', { name: /用户/ }).click();
    await reselected.getByRole('button', { name: '切换用户', exact: true }).click();
    await reselected.getByLabel('权限').selectOption('操作员');
    await reselected.getByLabel('账号').fill('fixture_operator');
    await reselected.getByLabel('密码').fill('fixture-password');
    await reselected.getByRole('button', { name: '登 录' }).click();
    await expect(reselected.getByRole('navigation', { name: '主导航' })).toBeVisible();
    expect(await reselected.evaluate(config_id => window.backend.invokeConfigDeletion('config.delete_prepare', { config_id }), adjacent))
      .toMatchObject({ ok: false, error: { code: 'FORBIDDEN' } });
  });
});

async function openOutputSettings(page, configName) {
  await page.getByRole('button', { name: '配置', exact: true }).click();
  await page.locator('.item-list').getByRole('button')
    .filter({ has: page.getByText(configName, { exact: true }) }).click();
  await page.getByRole('button', { name: '音频输出', exact: true }).click();
  return page.getByRole('dialog', { name: '音频输出设置', exact: true });
}

async function readOutputSettings(page, configId) {
  const result = await page.evaluate(config_id => window.backend.invokeConfigOutput('config.output_status', { config_id }), configId);
  expect(result.ok, JSON.stringify(result)).toBe(true);
  return result.value;
}

async function bindDongyuanWasapiOutput(page, configName, configId) {
  const dialog = await openOutputSettings(page, configName);
  await dialog.getByRole('combobox', { name: '输出模式', exact: true }).selectOption('device');
  await dialog.getByRole('combobox', { name: '输出驱动', exact: true }).selectOption('Wasapi');
  await dialog.getByRole('button', { name: '刷新输出设备', exact: true }).click();
  const deviceOption = dialog.getByRole('option', { name: /Dongyuan Speaker/i });
  await expect(deviceOption).toHaveCount(1);
  const deviceId = await deviceOption.evaluate(option => option.value);
  await dialog.getByRole('combobox', { name: '输出设备', exact: true }).selectOption(deviceId);
  await dialog.getByRole('spinbutton', { name: '输出采样率（Hz）' }).fill('48000');
  await dialog.getByRole('button', { name: '保存音频输出', exact: true }).click();
  await expect(dialog).toHaveCount(0);
  const saved = await readOutputSettings(page, configId);
  expect(saved.output).toMatchObject({
    state: 'bound', device_id: deviceId, device_name: expect.stringMatching(/Dongyuan Speaker/i),
    hostapi: 'Windows WASAPI', sample_rate: 48000,
  });
  return saved.output;
}

test('Electron 原生 ASIO 导入片段转换采样率、完整播放和主动停播', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_ASIO_OUTPUT !== '1', '需要显式启用 ASIO 实机输出');
  test.setTimeout(90_000);
  await withFixture(false, async (page, output, { app, root, installation, database }) => {
    const sampleRate = 32000;
    const frames = 96_037; // Over three seconds, with a fractional device frame at 48 kHz.
    const wav = path.join(root, 'silent-asio-32000.wav');
    const original = monoPcm16Wav(sampleRate, frames);
    fs.writeFileSync(wav, original, { flag: 'wx' });
    const recordsBefore = archiveRows(database);
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    await app.evaluate(({ dialog }, { filePath, packagePath }) => {
      dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [filePath] });
      // Observe the real bridge calls from this isolated main process. The
      // renderer and Rust handle enumeration, start, status and stop normally.
      const { createRequire } = process.getBuiltinModule('module');
      const { RustBackend } = createRequire(packagePath)('./dist-electron/backend.js');
      const trace = { outputs: null, clipStarts: [] };
      globalThis.asioOutputFixtureTrace = trace;
      const invoke = RustBackend.prototype.invoke;
      RustBackend.prototype.invoke = function (method, params, ...args) {
        const reply = invoke.call(this, method, params, ...args);
        if (method === 'test.import_audio_play_clip') trace.clipStarts.push(params);
        if (method === 'devices.enumerate_output' && params?.host === 'Asio') {
          return reply.then(devices => { trace.outputs = devices; return devices; });
        }
        return reply;
      };
    }, { filePath: wav, packagePath: path.join(installation, 'desktop', 'package.json') });
    const readTrace = () => app.evaluate(() => globalThis.asioOutputFixtureTrace);

    const configName = '离线判定配置';
    const configId = '1';
    const editor = await openOutputSettings(page, configName);
    await editor.getByRole('combobox', { name: '输出模式', exact: true }).selectOption('device');
    await editor.getByRole('combobox', { name: '输出驱动', exact: true }).selectOption('Asio');
    await editor.getByRole('button', { name: '刷新输出设备', exact: true }).click();
    await expect.poll(async () => (await readTrace()).outputs, { timeout: 15_000 }).toEqual(expect.any(Array));
    const { outputs } = await readTrace();
    const candidates = outputs.map(device => ({
      device,
      rates: device.formats.filter(format => format.min_sample_rate === format.max_sample_rate)
        .map(format => format.min_sample_rate)
        .filter(rate => rate >= 8000 && rate <= 384000 && rate !== sampleRate),
    })).filter(({ device, rates }) => rates.length && outputs.filter(item => item.id === device.id).length === 1);
    const asio4all = candidates.filter(({ device }) => /ASIO4ALL/i.test(device.name));
    const available = asio4all.length ? asio4all : candidates;
    expect(available, '请选择唯一可用的 ASIO4ALL 输出或唯一支持异采样率的 ASIO 输出').toHaveLength(1);
    const [{ device, rates }] = available;
    const configuredRate = rates.includes(48000) ? 48000 : rates[0];
    await editor.getByRole('combobox', { name: '输出设备', exact: true }).selectOption(device.id);
    await editor.getByRole('combobox', { name: '输出采样率（Hz）', exact: true }).selectOption(String(configuredRate));
    await editor.getByRole('button', { name: '保存音频输出', exact: true }).click();
    await expect(editor).toHaveCount(0);
    expect((await readOutputSettings(page, configId)).output).toMatchObject({
      state: 'bound', hostapi: 'ASIO', device_id: device.id, device_name: device.name, sample_rate: configuredRate,
    });

    await page.getByRole('button', { name: '测试', exact: true }).click();
    await page.getByRole('checkbox', { name: /离线判定配置/ }).check();
    await page.getByRole('button', { name: '导入音频分析', exact: true }).click();
    const setup = page.getByRole('dialog', { name: '导入音频分析' });
    await setup.getByLabel('分析配置').selectOption(configId);
    await setup.getByRole('button', { name: '选择 WAV 文件' }).click();
    await expect(setup).toContainText(path.basename(wav));
    await setup.getByLabel('WAV 通道 1 用途').selectOption('chart');
    await setup.getByLabel('开始时间（秒）').fill('0');
    await setup.getByLabel('分析时长（秒）').fill('4');
    await setup.getByRole('button', { name: '开始分析', exact: true }).click();
    const dashboard = page.locator('.legacy-dashboard');
    await expect(dashboard.getByText('导入音频分析已完成', { exact: true })).toBeVisible({ timeout: 25_000 });
    const playback = dashboard.getByRole('status', { name: '片段播放状态' });
    const conversion = dashboard.getByLabel('片段播放采样率', { exact: true });
    async function playClip(number) {
      await dashboard.getByRole('button', { name: '播放片段', exact: true }).click();
      await expect.poll(async () => (await readTrace()).clipStarts.length).toBe(number);
      const request = (await readTrace()).clipStarts[number - 1];
      expect(request).toMatchObject({ wav_channel: 0, start_frame: '0', end_frame: String(frames) });
      const { source_token, analysis_id, playback_id } = request;
      expect(playback_id).toMatch(/^[0-9a-f]{32}$/);
      return { source_token, analysis_id, playback_id };
    }
    async function checkTiming(identity, phase) {
      const reply = await page.evaluate(params => window.backend.invokeImportedAudio('test.import_audio_clip_status', params), identity);
      expect(reply.ok, JSON.stringify(reply)).toBe(true);
      expect(reply.value).toMatchObject({ ...identity, phase, timing: { source_sample_rate: sampleRate, source_frames: String(frames) } });
      const timing = reply.value.timing;
      expect(timing.device_sample_rate).not.toBe(sampleRate);
      expect(rates).toContain(timing.device_sample_rate);
      const deviceFrames = (BigInt(frames) * BigInt(timing.device_sample_rate) + BigInt(sampleRate) - 1n) / BigInt(sampleRate);
      expect(timing.device_frames).toBe(deviceFrames.toString());
      expect(timing.copied_device_frames).toMatch(/^[0-9]+$/);
      await expect(conversion).toHaveText(`32,000 Hz → ${timing.device_sample_rate.toLocaleString('zh-CN')} Hz`);
      return { deviceFrames, copiedFrames: BigInt(timing.copied_device_frames) };
    }

    const complete = await playClip(1);
    await expect(playback).toContainText('片段播放结束', { timeout: 20_000 });
    const finished = await checkTiming(complete, 'completed');
    expect(finished.copiedFrames).toBe(finished.deviceFrames);
    expect(fs.readFileSync(wav)).toEqual(original);

    const stop = await playClip(2);
    expect(stop).toMatchObject({ source_token: complete.source_token, analysis_id: complete.analysis_id });
    expect(stop.playback_id).not.toBe(complete.playback_id);
    await expect(playback).toContainText('正在播放片段', { timeout: 10_000 });
    await dashboard.getByRole('button', { name: '停止播放', exact: true }).click();
    await expect(playback).toContainText('片段已停止', { timeout: 10_000 });
    const stopped = await checkTiming(stop, 'stopped');
    expect(stopped.copiedFrames).toBeGreaterThan(0n);
    expect(stopped.copiedFrames).toBeLessThan(stopped.deviceFrames);
    await page.getByRole('button', { name: '关闭导入结果', exact: true }).click();
    expect(fs.readFileSync(wav)).toEqual(original);
    expect(archiveRows(database)).toEqual(recordsBefore);
    expect(fs.existsSync(output)).toBe(false);
  }, 'imported-audio');
});

async function asioDeviceLists(page) {
  const devices = await page.evaluate(async () => {
    const inputs = await window.backend.invoke('devices.enumerate', { host: 'Asio' });
    const outputs = await window.backend.invokeConfigOutput('devices.enumerate_output', { host: 'Asio' });
    return { inputs, outputs };
  });
  expect(devices.outputs.ok, JSON.stringify(devices.outputs)).toBe(true);
  return { inputs: devices.inputs, outputs: devices.outputs.value };
}

test('Electron 原生 ASIO 双工监听、完整录音和早停释放', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_ASIO_DUPLEX !== '1', '需要显式启用 ASIO 实机双工');
  const recordSeconds = Number(process.env.JINGCHEN_PLAYWRIGHT_ASIO_DUPLEX_SECONDS || '3');
  expect(Number.isInteger(recordSeconds) && recordSeconds >= 3 && recordSeconds <= 3600).toBe(true);
  const inputOnlySeconds = 3;
  test.setTimeout(190_000 + (recordSeconds - 3) * 1000);
  await withFixture(false, async (page, output, { root, database }) => {
    const configName = 'ASIO 双工验收';
    const alias = 'ASIO 双工输入';
    const sampleRate = Number(process.env.JINGCHEN_PLAYWRIGHT_ASIO_DUPLEX_RATE || '44100');
    expect(Number.isInteger(sampleRate) && sampleRate > 0 && sampleRate <= 384_000).toBe(true);
    const expectedFrames = sampleRate * recordSeconds;
    const before = archiveRows(database);
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { inputs, outputs } = await asioDeviceLists(page);
    const eligible = inputs.filter(device =>
      inputs.filter(input => input.id === device.id).length === 1 &&
      device.formats.some(format => format.channels === 6 && format.min_sample_rate <= sampleRate && format.max_sample_rate >= sampleRate) &&
      outputs.filter(output => output.id === device.id).length === 1 &&
      outputs.some(output => output.id === device.id && output.formats.some(format =>
        format.channels >= 1 && format.min_sample_rate === sampleRate && format.max_sample_rate === sampleRate)));
    const asio4all = eligible.filter(device => /ASIO4ALL/i.test(device.name));
    const candidates = asio4all.length ? asio4all : eligible;
    expect(candidates, `需要唯一的 ASIO4ALL 或同 ID 支持 6 路输入和输出的 ${sampleRate} Hz ASIO 驱动`).toHaveLength(1);
    const [device] = candidates;

    await page.getByRole('button', { name: '硬件', exact: true }).click();
    const discovery = page.locator('.legacy-hardware-discovery');
    await discovery.getByRole('combobox', { name: '驱动', exact: true }).selectOption('Asio');
    await discovery.getByRole('button', { name: '刷新系统设备', exact: true }).click();
    await discovery.getByRole('combobox', { name: '系统输入设备', exact: true }).selectOption(device.id);
    const formats = discovery.getByRole('combobox', { name: '输入格式', exact: true });
    await expect(formats).toBeEnabled();
    const formatsAtRate = await formats.getByRole('option').evaluateAll((options, rate) => options.flatMap(option => {
      const match = option.textContent.trim().match(/^6 通道 · .+ · (\d+)–(\d+) Hz$/);
      return match && Number(match[1]) <= rate && Number(match[2]) >= rate ? [option.value] : [];
    }), sampleRate);
    expect(formatsAtRate.length).toBeGreaterThan(0);
    await formats.selectOption(formatsAtRate[0]);
    await discovery.getByRole('spinbutton', { name: '采样率（Hz）', exact: true }).fill(String(sampleRate));
    await discovery.getByLabel('设备别名').fill(alias);
    await page.getByRole('button', { name: '添加设备', exact: true }).click();
    await expect(page.getByText('输入设备已加入硬件管理。')).toBeVisible();
    const binding = await test.step('读取登记后的 ASIO 输入绑定', () => page.evaluate(async name => {
      const managed = (await window.backend.invoke('devices.list')).find(row => row.alias === name);
      if (!managed) throw new Error('未找到已加入的 ASIO 输入设备');
      return window.backend.invoke('devices.binding_status', { hardware_id: managed.hardware_id });
    }, alias), { timeout: 20_000 });
    expect(binding).toMatchObject({ bound: true, device_id: device.id, hostapi: 'ASIO', sample_rate: sampleRate, channels: 6 });

    await page.getByRole('button', { name: '配置', exact: true }).click();
    await page.getByRole('button', { name: '新建配置', exact: true }).click();
    const create = page.getByRole('dialog', { name: '新建配置' });
    await create.getByLabel('配置名称').fill(configName);
    await create.getByRole('button', { name: '保存', exact: true }).click();
    await expect(create).toHaveCount(0);
    await page.locator('.item-list').getByRole('button').filter({ has: page.getByText(configName, { exact: true }) }).click();
    await page.getByRole('button', { name: '编辑时长', exact: true }).click();
    const timing = page.getByRole('dialog', { name: '录音和分析时长' });
    await timing.getByLabel('录音时长（秒）').fill(String(recordSeconds));
    await timing.getByLabel('分析时长（秒）').fill('3');
    await timing.getByRole('button', { name: '保存', exact: true }).click();
    await expect(timing).toHaveCount(0);
    await page.getByRole('button', { name: '录音输入', exact: true }).click();
    const input = page.getByRole('dialog', { name: '录音输入', exact: true });
    await input.getByLabel('受管输入硬件').selectOption(String(binding.hardware_id));
    await input.getByLabel('录音通道 1', { exact: true }).selectOption('0');
    await input.getByLabel('录音通道 2（可选）', { exact: true }).selectOption('5');
    await input.getByLabel('监听通道').selectOption('3');
    await input.getByLabel('监听增益（dB）').fill('-60');
    await input.getByRole('button', { name: '保存', exact: true }).click();
    await expect(input).toHaveCount(0);
    const choice = await page.evaluate(async name => {
      const list = await window.backend.invoke('test.config_choices', { search: name });
      return list.choices.find(config => config.config_name === name);
    }, configName);
    expect(choice?.config_id).toMatch(/^[1-9]\d*$/);
    const configId = choice.config_id;

    const editor = await openOutputSettings(page, configName);
    await editor.getByRole('combobox', { name: '输出模式', exact: true }).selectOption('device');
    await editor.getByRole('combobox', { name: '输出驱动', exact: true }).selectOption('Asio');
    await editor.getByRole('button', { name: '刷新输出设备', exact: true }).click();
    await editor.getByRole('combobox', { name: '输出设备', exact: true }).selectOption(device.id);
    await editor.getByRole('combobox', { name: '输出采样率（Hz）', exact: true }).selectOption(String(sampleRate));
    await editor.getByRole('button', { name: '保存音频输出', exact: true }).click();
    await expect(editor).toHaveCount(0);
    expect((await readOutputSettings(page, configId)).output).toMatchObject({
      state: 'bound', hostapi: 'ASIO', device_id: device.id, sample_rate: sampleRate,
    });

    await page.getByRole('button', { name: '测试', exact: true }).click();
    await page.getByRole('checkbox', { name: new RegExp(configName) }).check();
    const monitor = page.getByRole('status', { name: '录中监听状态' });
    const captureStatus = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
    async function start(order, expectedMonitor = { phase: 'listening' }) {
      await page.getByPlaceholder('请输入条码').fill(order.sn);
      await page.getByPlaceholder('请输入产品型号').fill(order.model);
      await page.getByRole('button', { name: /手动开始/ }).click();
      let live;
      await expect.poll(async () => {
        live = await captureStatus();
        return live;
      }, { timeout: 10_000 }).toMatchObject({
        origin: 'manual', config_id: configId, recorded_barcode: order.sn, phase: 'capturing', monitor: expectedMonitor,
      });
      return live;
    }

    const order = { sn: 'PW/ASIO-DUPLEX/COMPLETE', model: 'ASIO 双工完整录音' };
    const active = await test.step('从界面启动 ASIO 双工录音', () => start(order));
    await expect(monitor).toContainText('正在监听');
    await expect(page.getByText('录音已入库', { exact: true })).toBeVisible({ timeout: (recordSeconds + 12) * 1000 });
    const saved = await captureStatus();
    expect(saved).toMatchObject({ job_id: active.job_id, monitor: { phase: 'stopped', message: null } });
    const manifest = verifyCompleteRecording(saved, output, { id: configId, name: configName, sampleRate, recordSeconds }, order, 'manual');
    expect(manifest).toMatchObject({
      config_snapshot: { input_hardware_device_id: binding.hardware_id, selected_channels: [0, 5], monitor_channel_index: 3, monitor_gain_db: -60 },
      frozen_output: { kind: 'bound', endpoint: { host: 'Asio', device_id: device.id, sample_rate: sampleRate } },
      legacy: { barcode: order.sn, product_model: order.model },
    });
    const wavPath = path.join(output, path.basename(manifest.wav_path));
    const originalWav = fs.readFileSync(wavPath);
    const archived = archiveRows(database);
    expect(archived.filter(row => row[0] === order.sn).map(row => row.slice(0, 2))).toEqual([[order.sn, order.model]]);
    expect(archived.filter(row => row[0] !== order.sn)).toEqual(before);
    const receipt = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
      request_id, verify_wav: true,
    }), saved.request_id);
    expect(receipt).toMatchObject({
      request_id: saved.request_id, audio_data_id: saved.audio_data_id, found: true, wav_verified: true,
      audio_complete: true, header_durable: true, durable_frames: String(expectedFrames),
    });

    await page.getByRole('button', { name: '配置', exact: true }).click();
    await page.locator('.item-list').getByRole('button').filter({ has: page.getByText(configName, { exact: true }) }).click();
    await page.getByRole('button', { name: '编辑时长', exact: true }).click();
    await timing.getByLabel('分析时长（秒）').fill('0.25');
    await timing.getByLabel('允许分析不完整录音').check();
    await timing.getByRole('button', { name: '保存', exact: true }).click();
    await expect(timing).toHaveCount(0);
    await page.getByRole('button', { name: '测试', exact: true }).click();
    await page.getByRole('checkbox', { name: new RegExp(configName) }).check();
    const earlyOrder = { sn: 'PW/ASIO-DUPLEX/STOP', model: 'ASIO 双工提前停止' };
    const activeAgain = await test.step('启动第二次 ASIO 双工录音', () => start(earlyOrder));
    expect(activeAgain.job_id).not.toBe(saved.job_id);
    await expect.poll(() => page.evaluate(async job_id => {
      const view = await window.backend.invoke('test.live_preview', { job_id });
      return view.snapshot?.channels[0]?.waveform.at(-1)?.time_sec ?? 0;
    }, activeAgain.job_id), { timeout: 2_000 }).toBeGreaterThan(0.35);
    await page.getByRole('button', { name: /停止测试/ }).click();
    await expect(page.getByText('部分录音已保存', { exact: true })).toBeVisible({ timeout: 15_000 });
    const partial = await captureStatus();
    expect(partial).toMatchObject({
      job_id: activeAgain.job_id, phase: 'partial', recorded_barcode: earlyOrder.sn, monitor: { phase: 'stopped', message: null },
    });
    expect(BigInt(partial.durable_frames)).toBeGreaterThan(0n);
    expect(BigInt(partial.durable_frames)).toBeLessThan(BigInt(expectedFrames));
    expect(partial.partial_analysis).toMatch(/^(queued|running|complete)$/);
    const partialReceipt = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
      request_id, verify_wav: true,
    }), partial.request_id);
    expect(partialReceipt).toMatchObject({
      phase: 'partial', metadata_state: 'no_row', audio_complete: false,
      wav_verified: true, header_durable: true, durable_frames: partial.durable_frames,
    });
    await expect(page.getByTestId('partial-analysis-status')).toContainText('早停录音分析已完成');
    const partialResult = await page.evaluate(({ job_id, request_id }) => window.backend.invoke(
      'test.partial_analysis_status', { job_id, request_id }
    ), { job_id: partial.job_id, request_id: partial.request_id });
    expect(partialResult).toMatchObject({
      phase: 'complete', result: { sample_rate: sampleRate, start_frame: 0, end_frame: Math.floor(sampleRate / 4) },
    });
    await page.getByTestId('partial-review-open').click();
    await expect(page.getByTestId('partial-review-status')).toContainText('早停录音框选分析已完成', { timeout: 15_000 });
    await expect(page.getByText(new RegExp(`文件全长.*${partial.durable_frames} 帧`))).toBeVisible();
    await page.getByLabel('结束帧（不含）', { exact: true }).fill(partial.durable_frames);
    await page.getByRole('button', { name: '播放片段', exact: true }).click();
    const clip = page.getByRole('status', { name: '片段播放状态' });
    await expect(clip).toContainText(/正在播放片段|片段播放结束/, { timeout: 8_000 });
    await expect(clip).toContainText(`结束帧 ${partial.durable_frames}`);
    const stop = page.getByRole('button', { name: '停止播放', exact: true });
    if (await stop.isVisible()) await stop.click();
    await expect(clip).toContainText(/片段已停止|片段播放结束/, { timeout: 8_000 });
    await page.getByRole('button', { name: '返回原早停分析', exact: true }).click();
    await expect(page.getByTestId('partial-analysis-status')).toContainText('早停录音分析已完成');
    const released = await asioDeviceLists(page);
    expect(released.inputs.filter(input => input.id === device.id)).toHaveLength(1);
    expect(released.outputs.filter(output => output.id === device.id)).toHaveLength(1);
    expect(fs.readFileSync(wavPath)).toEqual(originalWav);
    expect(archiveRows(database)).toEqual(archived);

    await test.step('使用原 ASIO 输入绑定录完仅输入窗口', async () => {
      const partialWavPath = path.join(output, path.basename(partialReceipt.wav_path));
      const originalPartialWav = fs.readFileSync(partialWavPath);
      const defaultOutput = await openOutputSettings(page, configName);
      await defaultOutput.getByRole('combobox', { name: '输出模式', exact: true }).selectOption('default');
      await defaultOutput.getByRole('button', { name: '保存音频输出', exact: true }).click();
      await expect(defaultOutput).toHaveCount(0);
      expect((await readOutputSettings(page, configId)).output).toBeNull();
      if (recordSeconds !== inputOnlySeconds) {
        await page.getByRole('button', { name: '编辑时长', exact: true }).click();
        await timing.getByLabel('录音时长（秒）').fill(String(inputOnlySeconds));
        await timing.getByRole('button', { name: '保存', exact: true }).click();
        await expect(timing).toHaveCount(0);
      }

      await page.getByRole('button', { name: '测试', exact: true }).click();
      await page.getByRole('checkbox', { name: new RegExp(configName) }).check();
      const fixture = { root, database, output };
      const lockedOrder = { sn: 'PW/ASIO/INPUT-ONLY-SQLITE-LOCK', model: 'ASIO 仅输入准备写锁' };
      const locked = await test.step('ASIO 仅输入打开后遇到 SQLite 写锁', () =>
        expectLockedRecordingPreparation(page, fixture, configId, lockedOrder));
      const inputOnlyOrder = { sn: 'PW/ASIO/INPUT-ONLY', model: 'ASIO 仅输入完整录音' };
      const inputOnlyActive = await start(inputOnlyOrder, null);
      expect(inputOnlyActive.request_id).toMatch(/^[a-zA-Z0-9_-]+$/);
      expect([saved.request_id, partial.request_id, locked.request_id]).not.toContain(inputOnlyActive.request_id);
      await expect(monitor).toHaveCount(0);
      const inputOnlyFrames = sampleRate * inputOnlySeconds;
      let inputOnly;
      await expect.poll(async () => {
        inputOnly = await captureStatus();
        return inputOnly;
      }, { timeout: 20_000 }).toMatchObject({
        job_id: inputOnlyActive.job_id, request_id: inputOnlyActive.request_id, phase: 'record_committed',
        recorded_barcode: inputOnlyOrder.sn, monitor: null,
      });
      const inputOnlyManifest = verifyCompleteRecording(inputOnly, output, {
        id: configId, name: configName, sampleRate, recordSeconds: inputOnlySeconds,
      }, inputOnlyOrder, 'manual');
      expect(inputOnlyManifest.config_snapshot).toMatchObject({
        input_hardware_device_id: binding.hardware_id, input_device_hostapi: 'ASIO', selected_channels: [0, 5],
      });
      expect(inputOnlyManifest.frozen_output).toBeUndefined();
      const inputOnlyReceipt = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
        request_id, verify_wav: true,
      }), inputOnlyActive.request_id);
      expect(inputOnlyReceipt).toMatchObject({
        request_id: inputOnlyActive.request_id, audio_data_id: inputOnly.audio_data_id, found: true,
        wav_verified: true, audio_complete: true, metadata_state: 'committed_present', durable_frames: String(inputOnlyFrames),
      });
      const rows = archiveRows(database);
      expect(rows.filter(row => row[0] === inputOnlyOrder.sn).map(row => row.slice(0, 2)))
        .toEqual([[inputOnlyOrder.sn, inputOnlyOrder.model]]);
      expect(rows.filter(row => row[0] !== inputOnlyOrder.sn)).toEqual(archived);
      assertUnreservedCapture(fixture, locked);
      expect(fs.readFileSync(wavPath).equals(originalWav)).toBe(true);
      expect(fs.readFileSync(partialWavPath).equals(originalPartialWav)).toBe(true);
      console.log(`ASIO 仅输入预留 ${inputOnlyActive.request_id} 同步并入库 ${inputOnlyFrames} 帧，WAV 摘要已核对。`);
    });
  }, null, { packagedExecutable: process.env.JINGCHEN_PLAYWRIGHT_PACKAGED_ASIO_EXE });
});

test('Electron 导入片段沿用已冻结的指定输出，失效设备明确报错', async () => {
  test.setTimeout(90_000);
  await withFixture(false, async (page, output, { app, root, database }) => {
    const legacyName = '验收离线输出，仅用于回归';
    const edit = spawnSync('python', ['-c', [
      'import sqlite3,sys',
      'from pathlib import Path',
      'path=Path(sys.argv[1]).resolve()',
      'assert path.name == "isolated.db" and path.parent.name.startswith("jingchen-playwright-")',
      'with sqlite3.connect(path.as_uri() + "?mode=rw", uri=True) as db:',
      '    assert db.execute("UPDATE test_config_table SET output_device_name=?, output_device_hostapi=?, output_device_samplerate=48000 WHERE config_id=1", (sys.argv[2], "Windows WASAPI")).rowcount == 1',
    ].join('\n'), database, legacyName], { encoding: 'utf8', windowsHide: true });
    expect(edit.status, edit.stderr || edit.error?.message).toBe(0);
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const legacy = await readOutputSettings(page, '1');
    expect(legacy.output).toMatchObject({
      device_name: legacyName, hostapi: 'Windows WASAPI', sample_rate: 48000, device_id: null, state: 'legacy',
    });
    const editor = await openOutputSettings(page, '离线判定配置');
    await expect(editor).toContainText(legacyName);
    await editor.getByRole('button', { name: '取消', exact: true }).click();
    const wav = path.join(root, 'import-analysis.wav');
    const digest = () => createHash('sha256').update(fs.readFileSync(wav)).digest('hex');
    const before = digest();
    await app.evaluate(({ dialog }, filePath) => {
      dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [filePath] });
    }, wav);

    await page.getByRole('button', { name: '测试', exact: true }).click();
    await page.getByRole('checkbox', { name: /离线判定配置/ }).check();
    await page.getByRole('button', { name: '导入音频分析', exact: true }).click();
    const setup = page.getByRole('dialog', { name: '导入音频分析' });
    await setup.getByLabel('分析配置').selectOption('1');
    await setup.getByRole('button', { name: '选择 WAV 文件' }).click();
    await expect(setup).toContainText('import-analysis.wav');
    await setup.getByLabel('WAV 通道 1 用途').selectOption('config:5');
    await setup.getByRole('button', { name: '开始分析', exact: true }).click();
    const dashboard = page.locator('.legacy-dashboard');
    await expect(dashboard.getByText('导入音频分析已完成')).toBeVisible({ timeout: 20_000 });

    const nowDefault = await page.evaluate(({ config_id, revision }) => window.backend.invokeConfigOutput('config.update_output', {
      config_id, revision, output: null,
    }), legacy);
    expect(nowDefault).toMatchObject({ ok: true, value: { config_id: '1', output: null } });
    await dashboard.getByRole('button', { name: '播放片段', exact: true }).click();
    const playback = dashboard.getByRole('status', { name: '片段播放状态' });
    await expect(playback).toContainText(/播放.*失败/);
    await expect(playback).toContainText(/输出设备/);
    expect(fs.existsSync(output)).toBe(false);
    expect(digest()).toBe(before);
  }, 'imported-audio');
});

test('Electron 操作员导入 WAV，映射通道并重新分析临时结果', async () => {
  test.setTimeout(120_000);
  await withFixture(false, async (page, output, { app, root, installation, database }) => {
    const wav = path.join(root, 'import-analysis.wav');
    const golden = path.join(installation, 'data', 'golden_samples', 'config_1', 'offline-reference.wav');
    const configureSpectrum = spawnSync('python', ['-c', [
      'import sqlite3, sys',
      'from pathlib import Path',
      'db = Path(sys.argv[1]).resolve()',
      'assert db.name == "isolated.db" and db.parent.name.startswith("jingchen-playwright-")',
      'with sqlite3.connect(db.as_uri() + "?mode=rw", uri=True) as conn:',
      '    assert conn.execute("UPDATE channel_config_table SET fft_nfft=4096, fft_x_axis_scale=\'log\' WHERE config_id=1 AND channel_index=5").rowcount == 1',
    ].join('\n'), database], { encoding: 'utf8', windowsHide: true });
    expect(configureSpectrum.status, configureSpectrum.stderr || configureSpectrum.error?.message).toBe(0);
    const digest = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
    const databaseDigest = () => {
      const snapshot = spawnSync('python', ['-c', [
        'import hashlib, sqlite3, sys',
        'from pathlib import Path',
        'with sqlite3.connect(Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True) as db:',
        '    print(hashlib.sha256("\\n".join(db.iterdump()).encode()).hexdigest())',
      ].join('\n'), database], { encoding: 'utf8', windowsHide: true });
      expect(snapshot.status, snapshot.stderr).toBe(0);
      return snapshot.stdout.trim();
    };
    const before = { wav: digest(wav), golden: digest(golden), database: databaseDigest() };
    await app.evaluate(({ dialog }, filePath) => {
      dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [filePath] });
    }, wav);
    await page.getByRole('button', { name: /用户/ }).click();
    await page.getByRole('button', { name: '切换用户', exact: true }).click();
    await page.getByLabel('权限').selectOption('操作员');
    await page.getByLabel('账号').fill('fixture_operator');
    await page.getByLabel('密码').fill('fixture-password');
    await page.getByRole('button', { name: '登 录' }).click();
    await expect(page.getByRole('button', { name: '配置', exact: true })).toBeDisabled();
    await page.getByRole('checkbox', { name: /离线判定配置/ }).check();
    await page.getByRole('checkbox', { name: /备用离线配置/ }).check();

    await page.getByRole('button', { name: '导入音频分析', exact: true }).click();
    const setup = page.getByRole('dialog', { name: '导入音频分析' });
    const pick = setup.getByRole('button', { name: '选择 WAV 文件' });
    await expect(pick).toBeDisabled();
    await setup.getByLabel('分析配置').selectOption('1');
    await pick.click();
    await expect(setup).toContainText('import-analysis.wav');
    await setup.getByLabel('WAV 通道 1 用途').selectOption('config:5');
    await expect(setup.getByLabel('WAV 通道 2 用途')).toHaveValue('chart');
    await setup.getByLabel('WAV 通道 3 用途').selectOption('ignore');
    await expect(setup.getByLabel('开始时间（秒）')).toHaveValue('0.75');
    await expect(setup.getByLabel('分析时长（秒）')).toHaveValue('0.4');
    await expect(setup.getByRole('checkbox', { name: '应用配置校准' })).toBeChecked();
    await setup.getByRole('button', { name: '开始分析', exact: true }).click();

    const dashboard = page.locator('.legacy-dashboard');
    await expect(dashboard.getByText('导入音频分析已完成')).toBeVisible({ timeout: 20_000 });
    await expect(dashboard).toContainText(/0\.75\s*[–—至-]\s*1(?:\.0+)?\s*s/);
    await expect(dashboard).toContainText(/裁剪到.*WAV.*末尾|裁剪到 WAV 文件末尾/);
    await expect(dashboard).toContainText(/奈奎斯特|4000\s*Hz/);
    await expect(dashboard).toContainText(/黄金样本.*(?:重采样|转换到导入采样率)/);
    await expect(dashboard).toContainText(/AI\s*(?:判定\s*)?未运行/);
    await expect(dashboard.getByLabel('显示通道').getByRole('option')).toHaveText(['CH6 / WAV 1', '仅图表 / WAV 2']);
    await expect(page.getByRole('button', { name: /手工合格/ })).toBeDisabled();
    await expect(dashboard).toContainText(/峰值响度.*sone/);
    const scoreSummary = dashboard.getByTestId('stft-score-summary');
    await expect(scoreSummary).toContainText('分析区间 STFT 评分');
    await expect(scoreSummary).toContainText('25% 分位数');
    await expect(dashboard.getByTestId('stft-color-scale')).toContainText('固定色阶 -105 至 -5 dB');
    const checks = dashboard.getByRole('list', { name: '限值判定明细' });
    await expect(checks).toContainText(/CH6 \/ WAV 1 · 响度 · 合格/);
    await expect(checks).toContainText(/CH6 \/ WAV 1 · 平均响度 · 合格/);
    await dashboard.getByRole('button', { name: '显示响度', exact: true }).click();
    const loudnessPlot = dashboard.getByRole('img', { name: /^响度趋势/ });
    await expect(loudnessPlot).toBeVisible();
    async function exportPlot(action, filename, plot = loudnessPlot) {
      const target = path.join(root, filename);
      await app.evaluate(({ dialog }, filePath) => {
        dialog.showSaveDialog = async () => ({ canceled: false, filePath });
      }, target);
      await plot.click({ button: 'right' });
      await page.getByRole('menu', { name: '图表操作' }).getByRole('menuitem', { name: action, exact: true }).click();
      await expect.poll(() => fs.statSync(target, { throwIfNoEntry: false })?.size ?? 0).toBeGreaterThan(8);
      return fs.readFileSync(target);
    }
    const fullCsv = (await exportPlot('导出全部 CSV', 'loudness-full.csv')).toString('utf8').trim().split('\r\n');
    expect(fullCsv[0]).toContain('时间');
    expect(fullCsv[0]).toContain('sone');
    const plotBounds = await loudnessPlot.boundingBox();
    await page.mouse.move(plotBounds.x + plotBounds.width / 2, plotBounds.y + plotBounds.height / 2);
    await page.mouse.wheel(0, -320);
    const visibleCsv = (await exportPlot('导出可见范围 CSV', 'loudness-visible.csv')).toString('utf8').trim().split('\r\n');
    expect(visibleCsv[0]).toBe(fullCsv[0]);
    expect(visibleCsv.length).toBeLessThan(fullCsv.length);
    expect(visibleCsv.length).toBeGreaterThan(1);
    expect(fullCsv.slice(1)).toEqual(expect.arrayContaining(visibleCsv.slice(1)));
    const chartPng = await exportPlot('保存图片为 PNG', 'loudness.png');
    expect(chartPng.subarray(0, 8)).toEqual(Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]));
    await loudnessPlot.click({ button: 'right' });
    await page.getByRole('menuitem', { name: '重置视图', exact: true }).click();
    const spectrum = dashboard.getByRole('img', { name: /^频谱.*横轴频率/ });
    await expect(spectrum).toBeVisible();
    const allBins = (await exportPlot('导出全部 CSV', 'native-spectrum-all.csv', spectrum)).toString('utf8').trim().split('\r\n');
    expect(allBins[0]).toBe('frequency_hz,level_db,golden_level_db,lower_limit_db,upper_limit_db,failed');
    expect(allBins).toHaveLength(2050);
    expect(Number(allBins[1].split(',')[0])).toBe(0);
    expect(Number(allBins.at(-1).split(',')[0])).toBe(4000);
    const shownBins = (await exportPlot('导出可见范围 CSV', 'native-spectrum-visible.csv', spectrum)).toString('utf8').trim().split('\r\n');
    expect(shownBins[0]).toBe(allBins[0]);
    expect(shownBins.length).toBeGreaterThan(1);
    expect(shownBins.length).toBeLessThan(allBins.length);
    expect(Number(shownBins[1].split(',')[0])).toBeGreaterThan(0);
    const nativeRows = new Set(allBins.slice(1));
    expect(shownBins.slice(1).every(row => nativeRows.has(row))).toBe(true);
    await dashboard.getByLabel('显示通道').selectOption('1');
    await expect(dashboard.getByText('峰值响度', { exact: true })).toHaveCount(0);
    await expect(scoreSummary).toHaveCount(0);
    await dashboard.getByLabel('显示通道').selectOption('0');

    const overview = dashboard.getByRole('img', { name: /全文件时频图/ });
    await expect(overview).toBeVisible();
    await expect(dashboard).toContainText(/文件全长\s*1\s*s/);
    await dashboard.getByRole('button', { name: '显示分析区间时频图', exact: true }).click();
    await expect(dashboard.getByRole('img', { name: /分析区间时频图/ })).toBeVisible();
    await dashboard.getByRole('button', { name: '显示全文件时频图', exact: true }).click();
    await overview.scrollIntoViewIfNeeded();
    const chart = await overview.boundingBox();
    const x = ratio => chart.x + 45 + ratio * (chart.width - 45 - 48);
    const y = chart.y + 9 + (chart.height - 9 - 40) / 2;
    await page.mouse.move(x(0.43), y);
    await page.mouse.down();
    await page.mouse.move(x(0.19), y, { steps: 6 });
    await page.mouse.up();
    const selection = dashboard.getByRole('status', { name: 'WAV 选区' });
    const pickedFrames = await selection.innerText();
    const frameNumbers = pickedFrames.match(/起始帧\s*([\d,]+).*结束帧\s*([\d,]+)/);
    expect(frameNumbers).not.toBeNull();
    const firstFrame = Number(frameNumbers[1].replaceAll(',', ''));
    const endFrame = Number(frameNumbers[2].replaceAll(',', ''));
    expect(firstFrame).toBeGreaterThan(0);
    expect(firstFrame).toBeLessThan(endFrame);
    expect(endFrame).toBeLessThan(4000);
    await expect(dashboard.getByRole('button', { name: '播放片段', exact: true })).toBeEnabled();
    await dashboard.getByRole('button', { name: '重新分析选区', exact: true }).click();
    await expect(dashboard.getByRole('status', { name: '本次分析帧区间' })).toContainText(pickedFrames);
    await expect(scoreSummary).toContainText('25% 分位数');

    await page.getByRole('button', { name: '重新分析', exact: true }).click();
    await expect(setup.getByLabel('WAV 通道 1 用途')).toHaveValue('config:5');
    await expect(setup.getByLabel('WAV 通道 3 用途')).toHaveValue('ignore');
    await setup.getByLabel('开始时间（秒）').fill('0.25');
    await setup.getByLabel('分析时长（秒）').fill('0.5');
    await setup.getByRole('checkbox', { name: '应用配置校准' }).uncheck();
    await setup.getByRole('button', { name: /开始分析|重新分析/ }).click();
    await expect(dashboard).toContainText(/0\.25\s*[–—至-]\s*0\.75\s*s/);
    await expect(dashboard).toContainText(/已关闭麦克风校准|未应用.*校准/);
    await expect(checks).toContainText(/CH6 \/ WAV 1 · 响度 · 自动判定不可用/);
    await expect(dashboard.getByRole('img', { name: /^响度趋势/ })).toHaveCount(0);
    await expect(scoreSummary).toHaveCount(0);
    const staleClip = await page.evaluate(() => window.backend.invokeImportedAudio('test.import_audio_play_clip', {
      source_token: 'a'.repeat(32), analysis_id: 'b'.repeat(32), playback_id: 'c'.repeat(32),
      wav_channel: 0, start_frame: '17', end_frame: '113',
    }));
    expect(staleClip).toMatchObject({ ok: false, error: { code: 'STALE_IMPORT_SOURCE' } });
    await page.getByRole('button', { name: '关闭导入结果', exact: true }).click();
    await expect(dashboard.getByText('导入音频分析已完成')).toHaveCount(0);
    await expect(page.getByRole('button', { name: '重新分析', exact: true })).toHaveCount(0);
    expect(fs.existsSync(output)).toBe(false);
    expect({ wav: digest(wav), golden: digest(golden), database: databaseDigest() }).toEqual(before);
    for (const method of ['test.import_audio_picker_ticket', 'test.import_audio_open_source']) {
      expect(await page.evaluate(async name => {
        try { await window.backend.invoke(name); return ''; }
        catch (error) { return String(error.message); }
      }, method)).toContain('不允许此操作');
    }
  }, 'imported-audio');
});

test('Electron 导入精确选区测量 2,160,001 帧整窗 C 计权', async () => {
  test.setTimeout(190_000);
  await withFixture(false, async (page, output, { app, root, database }) => {
    const sampleRate = 48_000;
    const startFrame = 12_000;
    const half = 1_080_000;
    const frames = 2 * half + 1;
    const endFrame = startFrame + frames;
    const sourceFrames = endFrame + startFrame;
    const wav = path.join(root, 'import-awkward-c-weighted.wav');
    const audio = monoPcm16Wav(sampleRate, sourceFrames);
    for (let frame = 0; frame < sourceFrames; frame++) {
      const inWindow = frame >= startFrame && frame < endFrame;
      const amplitude = inWindow ? (frame - startFrame < half ? 4096 : 8192) : 28_672;
      const sample = frame % 96 < 48 ? -amplitude : amplitude;
      audio.writeInt16LE(sample, 44 + 2 * frame);
    }
    fs.writeFileSync(wav, audio, { flag: 'wx' });
    const digest = () => createHash('sha256').update(fs.readFileSync(wav)).digest('hex');
    const originalAudio = digest();
    const configured = spawnSync('python', ['-c', [
      'import json, sqlite3, sys',
      'from pathlib import Path',
      'database = Path(sys.argv[1]).resolve()',
      'assert database.name == "isolated.db" and database.parent.name.startswith("jingchen-playwright-")',
      'with sqlite3.connect(database.as_uri() + "?mode=rw", uri=True) as db:',
      '    hardware_id, = db.execute("SELECT input_hardware_device_id FROM test_config_table WHERE config_id=1").fetchone()',
      '    calibration, = db.execute("SELECT mic_cal FROM input_hardware_table WHERE hardware_id=?", (hardware_id,)).fetchone()',
      '    calibration = json.loads(calibration)',
      '    calibration["In6"]["deviation_value"] = "0.5"',
      '    assert db.execute("UPDATE input_hardware_table SET mic_cal=? WHERE hardware_id=?", (json.dumps(calibration), hardware_id)).rowcount == 1',
      '    assert db.execute("""UPDATE channel_config_table SET spl_weighting=\'C\', fft_golden_mode=\'off\',',
      '        fft_band_limits=\'[]\', oct_band_limits=\'[]\', stft_score_enabled=0, stft_nfft=256,',
      '        stft_overlap=0.75 WHERE config_id=1 AND channel_index=5""").rowcount == 1',
    ].join('\n'), database], { encoding: 'utf8', windowsHide: true });
    expect(configured.status, configured.stderr || configured.error?.message).toBe(0);
    const before = archiveRows(database);
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();

    async function analyzeRange(file, totalFrames, start, end, analysisId) {
      await app.evaluate(({ dialog }, filePath) => {
        dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [filePath] });
      }, file);
      const picked = await page.evaluate(() => window.backend.invokeImportedAudio('test.import_audio_pick_source', { config_id: '1' }));
      expect(picked).toMatchObject({ ok: true, value: { canceled: false, source: {
        source_token: expect.stringMatching(/^[0-9a-f]{32}$/), frames: String(totalFrames),
        selected_channels: [5], sample_rate: sampleRate, wav_channels: 1,
      } } });
      const token = { source_token: picked.value.source.source_token, analysis_id: analysisId };
      const request = {
        ...token, start_seconds: start / sampleRate, duration_seconds: (end - start) / sampleRate,
        frame_range: { start_frame: String(start), end_frame: String(end) },
        use_calibration: true, assignments: [{ kind: 'config', wav_channel: 0, config_channel: 5 }],
      };
      const started = await page.evaluate(params => window.backend.invokeImportedAudio('test.import_audio_analyze', params), request);
      expect(started).toMatchObject({ ok: true, value: token });
      let observed;
      await expect.poll(async () => {
        observed = await page.evaluate(params => window.backend.invokeImportedAudio('test.import_audio_status', params), token);
        return observed.value?.phase ?? 'unavailable';
      }, { timeout: 150_000, intervals: [200, 500, 1000] }).not.toMatch(/^(queued|running)$/);
      expect(observed).toMatchObject({ ok: true, value: {
        ...token, phase: 'complete', result: {
          start_frame: start, end_frame: end, sample_rate: sampleRate,
          channels: [{ source_channel: 0, role: 'sound', calibrated: true, spl_leq_db: expect.any(Number) }],
        },
      } });
      return observed.value.result.channels[0];
    }

    const acoustic = await analyzeRange(wav, sourceFrames, startFrame, endFrame, '87'.repeat(16));
    // Original NumPy C-weighting of the calibrated 500 Hz square waves over the exact odd window.
    expect(acoustic.spl_leq_db).toBeCloseTo(73.76476353833307, 7);
    expect(digest()).toBe(originalAudio);

    await test.step('262,144 帧时频图保留单帧瞬态峰值', async () => {
      const pulseFrames = 262_144;
      const pulseWav = path.join(root, 'import-stft-pulse.wav');
      const pulse = monoPcm16Wav(sampleRate, pulseFrames);
      pulse.writeInt16LE(16_384, 44 + 2 * 256);
      fs.writeFileSync(pulseWav, pulse, { flag: 'wx' });
      const result = await analyzeRange(pulseWav, pulseFrames, 0, pulseFrames, '88'.repeat(16));
      expect(result.stft).toMatchObject({ levels_db: expect.any(Array) });
      const peak = Math.max(...result.stft.levels_db.flat().filter(Number.isFinite));
      // The centered calibrated pulse is 0.25 Pa and the periodic Hann window sums to 128.
      expect(peak).toBeCloseTo(20 * Math.log10(0.25 / 128), 10);
    });

    expect(archiveRows(database)).toEqual(before);
    expect(fs.existsSync(output)).toBe(false);
  }, 'imported-audio');
});

test('Electron 精确裁切黄金样本并通过配置包恢复绑定', async () => {
  test.setTimeout(120_000);
  await withFixture(false, async (page, _output, { app, root, installation, database }) => {
    // Legacy golden clips round 106 ms at 44.1 kHz to 4675 frames.
    // The measured window beginning at 1 ms is 4674 frames.
    const sampleRate = 44100;
    const frames = 4675;
    const executeFixtureSql = sql => {
      const result = spawnSync('python', ['-c',
        'import sqlite3,sys\nwith sqlite3.connect(sys.argv[1]) as db: db.execute(sys.argv[2])',
        database, sql], { encoding: 'utf8', windowsHide: true });
      expect(result.status, result.stderr).toBe(0);
    };
    // Stub the native chooser in the Electron main process. The real picker
    // bridge, Rust reader and SQLite writer still run against this fixture.
    await app.evaluate(({ dialog }, filePath) => {
      dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [filePath] });
    }, path.join(root, 'reference-source.wav'));
    await page.getByRole('button', { name: '配置', exact: true }).click();
    await page.getByRole('button', { name: /测试配置/ }).click();
    const open = async () => {
      await page.getByRole('button', { name: '黄金样本', exact: true }).click();
      return page.getByRole('dialog', { name: '黄金样本管理' });
    };
    const pick = async (editor, start) => {
      await editor.getByRole('button', { name: '选择 WAV 文件' }).click();
      await editor.getByLabel('源通道').selectOption('1');
      await editor.getByLabel('起始采样点').fill(String(start));
    };
    const status = async () => page.evaluate(() => window.backend.invoke('config.golden_status', { config_id: '1' }));
    let editor = await open();
    await pick(editor, 1024);
    await expect(editor.getByRole('img', { name: '所选片段波形' })).toBeVisible();
    await editor.getByLabel('FFT 黄金模式').selectOption('absolute');
    await editor.getByRole('checkbox', { name: '叠加 FFT 黄金样本' }).check();
    await editor.getByRole('button', { name: '保存', exact: true }).click();
    await expect(editor).toHaveCount(0);
    expect((await status()).channels[0]).toMatchObject({
      binding: { label: 'reference-source.wav', source_channel: 1, start_frame: 1024, frames, sample_rate: sampleRate },
      policy: { fft_mode: 'absolute', fft_overlay: true },
    });

    const assets = path.join(installation, 'data', 'golden_samples', 'config_1');
    const listWavs = () => fs.readdirSync(assets).filter(name => /\.wav$/i.test(name));
    const files = listWavs();
    expect(files).toHaveLength(1);
    const wav = fs.readFileSync(path.join(assets, files[0]));
    expect(wav.readUInt16LE(20)).toBe(3);
    expect(wav.readUInt16LE(22)).toBe(1);
    expect(wav.readUInt32LE(24)).toBe(sampleRate);
    const data = wav.indexOf('data', 12);
    expect(data).toBeGreaterThan(0);
    expect(wav.readUInt32LE(data + 4)).toBe(frames * 4);
    expect(wav.readFloatLE(data + 8)).toBe(2024 / 32768);
    const bindingCheck = spawnSync('python', ['-c', [
      'import os, sqlite3, sys, wave',
      'from pathlib import Path',
      'with sqlite3.connect(sys.argv[1]) as db:',
      '    db.row_factory = sqlite3.Row',
      '    binding = dict(db.execute("SELECT * FROM channel_config_table WHERE config_id=1 AND channel_index=0").fetchone())',
      'golden_path = Path(binding["golden_sample_path"]).resolve()',
      'root_dir = Path(sys.argv[2]).resolve()',
      'assert str(golden_path).startswith(str(root_dir)) and golden_path.is_file(), binding',
      'assert binding["golden_sample_source_channel"] == 0',
      'assert binding["golden_sample_start_sample"] == 1024',
      'assert binding["golden_sample_sample_rate"] == 44100',
      'with wave.open(str(golden_path), "rb") as w:',
      '    assert w.getframerate() == 44100 and w.getnframes() == binding["golden_sample_num_samples"]',
    ].join('\n'), database, path.dirname(assets)], {
      cwd: desktop, encoding: 'utf8', windowsHide: true,
    });
    expect(bindingCheck.status, bindingCheck.stderr).toBe(0);

    // Saving only comparison settings must keep the same sealed asset.
    editor = await open();
    await editor.getByLabel('FFT 黄金模式').selectOption('delta');
    await expect(editor.getByRole('checkbox', { name: '叠加 FFT 黄金样本' })).toBeDisabled();
    await editor.getByRole('button', { name: '保存', exact: true }).click();
    await expect(editor).toHaveCount(0);
    expect((await status()).channels[0]).toMatchObject({ binding: { start_frame: 1024 }, policy: { fft_mode: 'delta', fft_overlay: false } });
    expect(listWavs()).toEqual(files);

    const packagePath = path.join(root, 'reference-package.dy');
    await app.evaluate(({ dialog }, filePath) => {
      dialog.showSaveDialog = async () => ({ canceled: false, filePath });
    }, packagePath);
    await page.getByRole('button', { name: '导出配置', exact: true }).click();
    const exportDialog = page.getByRole('dialog', { name: '导出配置包' });
    await exportDialog.getByRole('checkbox', { name: '包含黄金样本' }).check();
    await exportDialog.getByRole('button', { name: '选择保存位置' }).click();
    await expect(page.getByText('配置包已导出。')).toBeVisible();
    expect(fs.statSync(packagePath).size).toBeGreaterThan(0);

    editor = await open();
    await pick(editor, 2048);
    executeFixtureSql('UPDATE test_config_table SET analysis_window_offset_ms=2 WHERE config_id=1');
    await editor.getByRole('button', { name: '保存', exact: true }).click();
    await expect(editor).toContainText(/配置.*变化/);
    expect((await status()).channels[0].binding.start_frame).toBe(1024);
    expect(listWavs()).toEqual(files);

    await editor.getByRole('button', { name: /关闭|取消/ }).first().click();
    editor = await open();
    await editor.getByRole('button', { name: '清除绑定' }).click();
    await editor.getByRole('button', { name: '保存', exact: true }).click();
    await expect(editor).toHaveCount(0);
    expect((await status()).channels[0]).toMatchObject({
      binding: null, policy: { fft_mode: 'delta', fft_overlay: false, octave_mode: 'off', octave_overlay: false },
    });
    expect(listWavs()).toEqual(files);

    await app.evaluate(({ dialog }, filePath) => {
      dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [filePath] });
    }, packagePath);
    const chooseImport = async choice => {
      await page.getByRole('button', { name: '导入配置', exact: true }).click();
      const modal = page.getByRole('dialog', { name: '导入配置包' });
      await modal.getByRole('button', { name: '选择 .dy 文件' }).click();
      await expect(modal).toContainText('reference-package.dy');
      const submit = modal.getByRole('button', { name: '确认导入' });
      await expect(submit).toBeDisabled();
      await modal.getByRole('radio', { name: choice }).check();
      return { modal, submit };
    };
    const kept = await chooseImport('保留已有配置');
    await kept.submit.click();
    await expect(kept.modal).toHaveCount(0);
    await expect(page.getByText(/已保留已有配置/)).toBeVisible();
    expect((await status()).channels[0].binding).toBeNull();
    expect(listWavs()).toEqual(files);

    const overwritten = await chooseImport('覆盖已有配置');
    executeFixtureSql(`CREATE TRIGGER fail_golden_import
      BEFORE UPDATE OF golden_sample_path ON channel_config_table
      WHEN NEW.golden_sample_path IS NOT NULL
      BEGIN SELECT RAISE(ABORT, 'fixture rejected the new golden binding'); END`);
    await overwritten.submit.click();
    await expect(overwritten.modal).toContainText('fixture rejected the new golden binding');
    expect((await status()).channels[0].binding).toBeNull();
    expect(listWavs()).toEqual(files);
    executeFixtureSql('DROP TRIGGER fail_golden_import');
    await overwritten.submit.click();
    await expect(overwritten.modal).toHaveCount(0);
    await expect(page.getByText(/已覆盖配置/)).toBeVisible();
    expect((await status()).channels[0]).toMatchObject({
      binding: { label: 'reference-source.wav', source_channel: 1, start_frame: 1024, frames, sample_rate: sampleRate },
      policy: { fft_mode: 'delta', fft_overlay: false },
    });
    const restored = listWavs().filter(name => !files.includes(name));
    expect(restored).toHaveLength(1);
    expect(fs.readFileSync(path.join(assets, restored[0]))).toEqual(wav);
    expect(fs.readFileSync(path.join(assets, files[0]))).toEqual(wav);

    expect(await page.evaluate(async () => {
      try { await window.backend.invoke('config.golden_open_source'); return false; }
      catch { return true; }
    })).toBe(true);
    expect(await page.evaluate(async () => {
      try { await window.backend.invoke('config.package_open_import'); return false; }
      catch { return true; }
    })).toBe(true);
  }, 'golden');
});

test('Electron 董源录音验证实时预览、黄金样本限值与原 WAV', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(150_000);
  await withFixture(true, async (page, output, { database }) => {
    const editFixture = (sql, ...values) => {
      const run = spawnSync('python', ['-c', [
        'import sqlite3,sys',
        'with sqlite3.connect(sys.argv[1]) as db:',
        '    assert db.execute(sys.argv[2], sys.argv[3:]).rowcount == 1',
      ].join('\n'), database, sql, ...values], { encoding: 'utf8', windowsHide: true });
      expect(run.status, run.stderr || run.error?.message).toBe(0);
    };
    editFixture('UPDATE test_config_table SET monitor_gain_db=-60, monitor_channel_index=3 WHERE config_name=?', '董源手动录音验收');
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const choices = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    const configId = choices.choices.find(choice => choice.config_name === '董源手动录音验收').config_id;
    editFixture(`UPDATE channel_config_table SET stft_color_scale_enabled=1,
      stft_color_scale_min_db=-92, stft_color_scale_max_db=-2,
      stft_score_summary_mode='percentile', stft_score_percentile=15
      WHERE config_id=? AND channel_index=0`, configId);
    const boundOutput = await bindDongyuanWasapiOutput(page, '董源手动录音验收', configId);
    await page.getByRole('button', { name: '测试', exact: true }).click();
    await page.getByRole('checkbox', { name: /董源手动录音验收/ }).check();
    await page.getByPlaceholder('请输入条码').fill(' PW/DONGYUAN ');
    await page.getByPlaceholder('请输入产品型号').fill(' Playwright 实录 ');
    await page.getByRole('button', { name: /手动开始/ }).click();
    const liveWaveform = page.getByRole('img', { name: /实时录音波形/ });
    const monitoring = page.getByRole('status', { name: '录中监听状态' });
    await Promise.all([
      expect(liveWaveform).toBeVisible({ timeout: 5_000 }),
      expect(page.getByRole('img', { name: /实时时频图/ })).toBeVisible({ timeout: 5_000 }),
      expect(monitoring).toContainText('正在监听', { timeout: 5_000 }),
    ]);
    const spl = page.locator('.live-spl-reading');
    const loudness = page.getByLabel('实时响度读数', { exact: true });
    await Promise.all([
      expect(spl).toHaveText(calibratedZReading, { timeout: 2_000 }),
      expect(loudness).toHaveText(/^[\d.,]+ sone$/, { timeout: 2_000 }),
    ]);
    let during;
    await expect.poll(async () => {
      during = await page.evaluate(async () => {
        const { job_id } = await window.backend.invoke('test.capture_status');
        const { phase, snapshot, loudness } = await window.backend.invoke('test.live_preview', { job_id });
        return {
          phase, sampleRate: snapshot?.sample_rate, loudness,
          channels: snapshot?.channels.map(({ source_channel, spl }) => ({ source_channel, spl })),
        };
      });
      const reading = during.channels?.[0]?.spl;
      return {
        spl: reading?.status === 'unavailable' ? reading.reason : reading?.status,
        loudness: during.loudness?.find(item => item.source_channel === 0)?.status,
      };
    }, { timeout: 1_200, intervals: [50, 100, 150] }).toMatchObject({
      spl: expect.stringMatching(/^(measured|no_signal)$/), loudness: 'measured',
    });
    expect(during).toMatchObject({ phase: 'capturing', sampleRate: 48000, channels: [
      { source_channel: 0 },
      { source_channel: 5, spl: { status: 'unavailable', reason: 'uncalibrated' } },
    ] });
    const reading = during.channels[0].spl;
    if (reading.status === 'measured') {
      expect(reading.weighting).toBe('Z');
      expect(Number.isFinite(reading.level_db)).toBe(true);
      expect(reading.end_frame).toMatch(/^[1-9]\d*$/);
      expect(BigInt(reading.end_frame)).toBeLessThanOrEqual(144000n);
    }
    expect(during.loudness).toEqual(expect.arrayContaining([
      expect.objectContaining({ source_channel: 5, status: 'unavailable', reason: 'uncalibrated' }),
    ]));
    const loudnessReading = during.loudness.find(item => item.source_channel === 0);
    expect(loudnessReading).toMatchObject({ status: 'measured', unit: 'sone', end_frame: expect.stringMatching(/^[1-9]\d*$/) });
    expect(Number.isFinite(loudnessReading.value)).toBe(true);
    expect(loudnessReading.value).toBeGreaterThanOrEqual(0);
    expect(BigInt(loudnessReading.end_frame)).toBeGreaterThanOrEqual(8192n);
    expect(BigInt(loudnessReading.end_frame)).toBeLessThanOrEqual(144000n);
    const liveChannel = page.getByLabel('显示通道');
    await liveChannel.selectOption('5');
    await Promise.all([
      expect(spl).toHaveText('麦克风校准不可用'),
      expect(loudness).toContainText('麦克风校准'),
    ]);
    await liveChannel.selectOption('0');
    await expect(page.getByText('录音已入库', { exact: true })).toBeVisible({ timeout: 15_000 });
    await expect(monitoring).toContainText('监听已停止');
    await expect(liveWaveform).toHaveCount(0);
    await expect(spl).toHaveCount(0);
    await expect(loudness).toHaveCount(0);
    await expect(page.getByText('已接收 144000 帧 · 已同步 144000 帧')).toBeVisible();
    const saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
    expect(saved).toMatchObject({ phase: 'record_committed', monitor: { phase: 'stopped', message: null } });
    expect(saved.audio_data_id).toMatch(/^audio_[a-f0-9]+$/);
    const wavFiles = fs.readdirSync(output).filter(name => name.endsWith('.WAV'));
    expect(wavFiles).toHaveLength(1);
    const preview = await page.evaluate(job_id => window.backend.invoke('test.live_preview', { job_id }), saved.job_id);
    expect(preview).toMatchObject({ job_id: saved.job_id, phase: 'ended', snapshot: null });

    await expect(page.getByText('录音分析已完成', { exact: true })).toBeVisible({ timeout: 15_000 });
    const displayedChannel = page.getByLabel('显示通道');
    await expect(displayedChannel).toHaveValue('0');
    await displayedChannel.selectOption('5');
    await expect(displayedChannel).toHaveValue('5');
    const waveform = page.getByRole('img', { name: /录音波形/ });
    await expect(waveform).toBeVisible();
    await expect.poll(() => waveform.evaluate(canvas => {
      const pixels = canvas.getContext('2d').getImageData(0, 0, canvas.width, canvas.height).data;
      for (let alpha = 3; alpha < pixels.length; alpha += 4) if (pixels[alpha]) return true;
      return false;
    })).toBe(true);
    const analysis = await page.evaluate(job_id => window.backend.invoke('test.analysis_status', { job_id }), saved.job_id);
    expect(analysis).toMatchObject({ phase: 'complete', job_id: saved.job_id, audio_data_id: saved.audio_data_id,
      result: { sample_rate: 48000, start_frame: 0, end_frame: 144000, judgment: { status: 'ok' } } });
    expect(analysis.result.channels.map(channel => channel.source_channel)).toEqual([0, 5]);
    expect(analysis.result.channels[0].fft).toMatchObject({ golden_mode: 'delta', unit: 'dB' });
    expect(analysis.result.channels[0].octave.golden_levels_db.some(value => value !== null)).toBe(true);
    expect(analysis.result.judgment.checks).toContainEqual({ source_channel: 0, metric: 'fft', status: 'ok' });
    await expect(page.locator('.analysis-summary').getByText('自动合格（OK）', { exact: true })).toBeVisible();
    await page.getByRole('button', { name: /手工不合格/ }).click();
    await expect(page.locator('.analysis-summary').getByText('人工不合格（NG）', { exact: true })).toBeVisible();
    const judgment = await page.evaluate(job_id => window.backend.invoke('test.judgment_status', { job_id }), saved.job_id);
    expect(judgment).toMatchObject({ audio_data_id: saved.audio_data_id, label: 'NG', label_source: 'manual' });

    const file = path.join(output, wavFiles[0]);
    const digest = filePath => createHash('sha256').update(fs.readFileSync(filePath)).digest('hex');
    const wavBefore = digest(file);
    const manifestBefore = digest(saved.manifest_path);
    const { bound_capture: { manifest } } = JSON.parse(fs.readFileSync(saved.manifest_path, 'utf8'));
    expect(manifest.frozen_output).toMatchObject({ kind: 'bound', endpoint: {
      host: 'Wasapi', device_id: boundOutput.device_id, device_name: boundOutput.device_name, sample_rate: 48000,
    } });
    expect(manifest.config_snapshot.output_device_name).toBe(boundOutput.device_name);
    expect(manifest.config_snapshot.monitor_channel_index).toBe(3);
    expect(manifest.config_snapshot).not.toHaveProperty('frozen_output');
    const originalRows = archiveRows(database);
    editFixture('UPDATE test_config_table SET output_device_name=? WHERE config_id=?', '验收时故意失效的当前输出', saved.config_id);
    expect((await readOutputSettings(page, String(saved.config_id))).output).toMatchObject({ state: 'rebind_required' });
    editFixture('UPDATE channel_config_table SET loudness_unit=? WHERE config_id=? AND channel_index=0', 'phon', saved.config_id);
    editFixture(`UPDATE channel_config_table SET stft_color_scale_min_db=-55, stft_color_scale_max_db=-15,
      stft_score_summary_mode='mean' WHERE config_id=? AND channel_index=0`, saved.config_id);
    const wrongRecord = await page.evaluate(job_id => window.backend.invokeImportedAudio('test.record_review_open', {
      job_id, audio_data_id: 'audio_wrong', analysis_id: 'f'.repeat(32),
    }), saved.job_id);
    expect(wrongRecord).toMatchObject({ ok: false, error: { code: 'CAPTURE_NOT_FOUND' } });

    await page.getByRole('button', { name: '框选分析', exact: true }).click();
    const dashboard = page.locator('.legacy-dashboard');
    const reviewed = dashboard.getByText('录音框选分析已完成', { exact: true });
    await expect(reviewed).toBeVisible({ timeout: 15_000 });
    const reviewLanes = dashboard.getByLabel('显示通道');
    await expect(reviewLanes.getByRole('option')).toHaveText(['通道 1 / WAV 1', '通道 6 / WAV 2']);
    await reviewLanes.selectOption('0');
    await expect(dashboard).toContainText(/峰值响度.*sone/);
    const scoreSummary = dashboard.getByTestId('stft-score-summary');
    await expect(scoreSummary).toContainText('15% 分位数');
    await expect(dashboard.getByTestId('stft-color-scale')).toContainText('固定色阶 -92 至 -2 dB');
    await expect(page.getByRole('button', { name: /手工合格/ })).toBeDisabled();

    const overview = dashboard.getByRole('img', { name: /全文件时频图/ });
    await overview.scrollIntoViewIfNeeded();
    const bounds = await overview.boundingBox();
    const y = bounds.y + 9 + (bounds.height - 9 - 40) / 2;
    const firstX = bounds.x + 45 + (bounds.width - 45 - 48) * 0.2;
    await page.mouse.move(firstX, y);
    await page.mouse.down();
    await page.mouse.move(bounds.x + bounds.width - 22, y, { steps: 8 });
    await page.mouse.up();
    const range = await dashboard.getByRole('status', { name: 'WAV 选区' }).innerText();
    const frameNumbers = range.match(/起始帧\s*([\d,]+).*结束帧\s*([\d,]+)/);
    expect(frameNumbers).not.toBeNull();
    expect(Number(frameNumbers[1].replaceAll(',', ''))).toBeGreaterThan(0);
    expect(Number(frameNumbers[2].replaceAll(',', ''))).toBe(144000);
    await dashboard.getByRole('button', { name: '重新分析选区', exact: true }).click();
    await expect(dashboard.getByRole('status', { name: '本次分析帧区间' })).toContainText(range, { timeout: 15_000 });
    await expect(dashboard).toContainText(/峰值响度.*sone/);
    await expect(scoreSummary).toContainText('15% 分位数');

    await dashboard.getByRole('button', { name: '播放片段', exact: true }).click();
    const playback = dashboard.getByRole('status', { name: '片段播放状态' });
    await expect(playback).toContainText('正在播放片段', { timeout: 5_000 });
    await expect(playback).toContainText(range);
    await dashboard.getByRole('button', { name: '停止播放', exact: true }).click();
    await expect(playback).toContainText(/片段已停止|片段播放结束/, { timeout: 5_000 });
    await page.getByRole('button', { name: '返回原分析', exact: true }).click();
    await expect(dashboard.getByText('录音分析已完成', { exact: true })).toBeVisible();
    await expect(dashboard.getByText('人工不合格（NG）', { exact: true })).toBeVisible();
    expect(digest(file)).toBe(wavBefore);
    expect(digest(saved.manifest_path)).toBe(manifestBefore);
    expect(archiveRows(database)).toEqual(originalRows);

    const originalSnapshot = await page.evaluate(async () => (await window.backend.invoke('records.list', {})).records[0]);
    await page.getByRole('button', { name: '框选分析', exact: true }).click();
    await expect(reviewed).toBeVisible({ timeout: 15_000 });
    await dashboard.getByRole('button', { name: '播放片段', exact: true }).click();
    await expect(playback).toContainText('正在播放片段', { timeout: 5_000 });
    await page.getByRole('button', { name: /手动开始/ }).click();
    await expect(liveWaveform).toBeVisible({ timeout: 5_000 });
    await expect(monitoring).toContainText('监听不可用');
    await expect(playback).toHaveCount(0);
    const busyConfigDeletion = await page.evaluate(config_id => window.backend.invokeConfigDeletion('config.delete_prepare', {
      config_id,
    }), configId);
    expect(busyConfigDeletion).toMatchObject({ ok: false, error: { code: 'CAPTURE_BUSY' } });
    const busyDeletion = await page.evaluate(snapshot => window.backend.invokeRecordDeletion('records.delete_prepare', {
      request_id: 'b'.repeat(32), records: [snapshot],
    }), originalSnapshot);
    expect(busyDeletion).toMatchObject({ ok: false, error: { code: 'CAPTURE_BUSY' } });
    const busyReport = await page.evaluate(() => window.backend.invokeHistoricalReport('records.report_start', {
      request_id: 'd'.repeat(32), filters: { labels: ['NG'] },
    }));
    expect(busyReport).toMatchObject({ ok: false, error: { code: 'CAPTURE_BUSY' } });
    await page.getByRole('button', { name: /停止测试/ }).click();
    await expect(page.getByText('部分录音已保存', { exact: true })).toBeVisible({ timeout: 10_000 });
    const second = await page.evaluate(() => window.backend.invoke('test.capture_status'));
    expect(second.job_id).not.toBe(saved.job_id);
    expect(second.phase).toBe('partial');
    expect(second.monitor).toMatchObject({ phase: 'unavailable', message: expect.stringContaining('重新绑定') });
    expect(Number(second.durable_frames)).toBeGreaterThan(0);
    expect(archiveRows(database)).toEqual(originalRows);

    await page.getByRole('button', { name: '数据管理', exact: true }).click();
    const record = page.getByRole('row', { name: /Playwright 实录.*PW\/DONGYUAN/ });
    await expect(record).toContainText('NG');
    await expect(record).toContainText('人工');
    await page.getByRole('button', { name: '统计报告', exact: true }).click();
    const history = page.getByRole('dialog', { name: '统计报告', exact: true });
    await history.getByRole('button', { name: '开始统计' }).click();
    await expect(history.getByRole('status', { name: '统计进度' })).toContainText('统计已完成', { timeout: 20_000 });
    await expect(history.locator('.history-summary')).toContainText('匹配记录1');
    await expect(history.locator('.history-summary')).toContainText('有效记录1');
    await expect(history.locator('.history-summary')).toContainText('使用当前声卡校准的旧档案0');
    await expect(history.getByRole('rowheader', { name: '响度峰值 sone', exact: true })).toBeVisible();
    await history.getByRole('button', { name: '关闭统计报告' }).click();
    await page.getByRole('button', { name: '录音核验', exact: true }).click();
    const recovery = page.getByRole('dialog', { name: '录音核验' });
    await recovery.getByLabel('预留请求 ID').fill(saved.request_id);
    await recovery.getByRole('checkbox', { name: '核验 WAV' }).check();
    await recovery.getByRole('button', { name: '查询', exact: true }).click();
    await expect(recovery).toContainText('原文件、文件头和已同步前缀通过核验');
    await expect(recovery).toContainText('提交凭证匹配，业务记录一致');
    await recovery.getByRole('button', { name: '关闭录音核验', exact: true }).click();
    await record.getByRole('button', { name: `删除录音 ${saved.audio_data_id}`, exact: true }).click();
    const deletion = page.getByRole('dialog', { name: '删除录音', exact: true });
    await expect(deletion).toContainText('WAV 文件存在');
    await deletion.getByRole('button', { name: '确认删除', exact: true }).click();
    await expect(deletion).toContainText('已删除 1 条', { timeout: 10_000 });
    expect(fs.existsSync(file)).toBe(false);
    expect(digest(saved.manifest_path)).toBe(manifestBefore);
    expect(archiveRows(database)).toEqual([]);
    expect(fs.readdirSync(output).filter(name => name.endsWith('.WAV'))).toHaveLength(1);
    const deletionEvidence = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', { request_id }), saved.request_id);
    expect(deletionEvidence).toMatchObject({ found: true, metadata_state: 'committed_missing', durable_frames: '144000' });
  });
});

test('Electron 新建董源配置并按物理通道保存和判定', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(120_000);
  await withFixture(true, async (page, output) => {
    const name = 'Playwright 董源新配置';
    await page.getByRole('button', { name: '配置', exact: true }).click();
    await page.getByRole('button', { name: '新建配置', exact: true }).click();
    const create = page.getByRole('dialog', { name: '新建配置' });
    await create.getByLabel('配置名称').fill(name);
    await create.getByRole('button', { name: '保存', exact: true }).click();
    await expect(create).toHaveCount(0);
    await page.getByRole('button', { name: new RegExp(name) }).click();

    await page.getByRole('button', { name: '编辑时长' }).click();
    const timing = page.getByRole('dialog', { name: '录音和分析时长' });
    await timing.getByLabel('录音时长（秒）').fill('3');
    await timing.getByLabel('分析时长（秒）').fill('3');
    await timing.getByRole('button', { name: '保存', exact: true }).click();
    await expect(timing).toHaveCount(0);

    await page.getByRole('button', { name: '录音输入', exact: true }).click();
    const input = page.getByRole('dialog', { name: '录音输入' });
    const hardware = input.getByLabel('受管输入硬件');
    const dongyuan = hardware.getByRole('option', { name: /董源手动录音验收/ });
    await expect(dongyuan).toHaveCount(1);
    const hardwareId = await dongyuan.getAttribute('value');
    await hardware.selectOption(hardwareId);
    await expect(hardware).toHaveValue(hardwareId);
    await input.getByLabel('录音通道 1').selectOption('5');
    await input.getByLabel('录音通道 2（可选）').selectOption('0');
    await input.getByLabel('振动视图通道').selectOption('5');
    await input.getByLabel('监听通道').selectOption('3');
    await input.getByLabel('监听增益（dB）').fill('-3');
    await input.getByRole('button', { name: '保存', exact: true }).click();
    await expect(input).toHaveCount(0);

    await page.getByRole('button', { name: '声学参数', exact: true }).click();
    const metrics = page.getByRole('dialog', { name: '声学参数', exact: true });
    await metrics.getByLabel('物理通道').selectOption('0');
    await metrics.getByLabel('SPL 计权').selectOption('Z');
    await metrics.getByLabel('SPL 时间常数（秒）').fill('0.2');
    await metrics.getByLabel('启用 SPL 上限').check();
    await metrics.getByLabel('SPL 上限（dB SPL）', { exact: true }).fill('200');
    await metrics.getByLabel('启用 Leq 上限').check();
    await metrics.getByLabel('Leq 上限（dB SPL）', { exact: true }).fill('190');
    await metrics.getByLabel('响度单位').selectOption('phon');
    await metrics.getByRole('checkbox', { name: '启用 响度 上限', exact: true }).check();
    const loudnessLimit = metrics.getByLabel('响度 上限（phon）', { exact: true });
    await loudnessLimit.fill('999999');
    await expect(metrics.getByRole('button', { name: '保存', exact: true })).toBeDisabled();
    await loudnessLimit.fill('180');
    await metrics.getByRole('checkbox', { name: '启用 平均响度 上限', exact: true }).check();
    await metrics.getByLabel('平均响度 上限（phon）', { exact: true }).fill('170');
    await metrics.getByLabel('FFT 点数').selectOption('2048');
    await metrics.getByLabel('FFT 计权').selectOption('C');
    await metrics.getByLabel('FFT 横轴').selectOption('log');
    await metrics.locator('[name="stft_nfft"]').selectOption('8192');
    await metrics.locator('[name="stft_overlap"]').fill('0.75');
    await metrics.locator('[name="stft_color_scale_enabled"]').check();
    await metrics.locator('[name="stft_color_scale_min_db"]').fill('-96');
    await metrics.locator('[name="stft_color_scale_max_db"]').fill('-3');
    await metrics.locator('[name="stft_score_enabled"]').check();
    await metrics.locator('[name="stft_score_summary_mode"]').selectOption('mean');
    await metrics.locator('[name="stft_score_loudness_reference_sone"]').fill('6.5');
    await metrics.locator('[name="stft_score_modulation_reference"]').fill('0.15');
    await metrics.getByLabel('倍频程计权').selectOption('Z');
    const upperCurve = async (metric, start, end) => {
      await metrics.getByRole('button', { name: new RegExp(`^添加\\s*${metric}\\s*上限曲线$`) }).click();
      for (const [index, frequency] of [start, end].entries()) {
        const prefix = `${metric} 曲线 1 频点 ${index + 1}`;
        await metrics.getByLabel(`${prefix} 频率`).fill(String(frequency));
        await metrics.getByLabel(`${prefix} 限值`).fill('250');
      }
    };
    await upperCurve('FFT', 100, 20000);
    await upperCurve('倍频程', 40, 16000);
    await metrics.getByRole('button', { name: '保存', exact: true }).click();
    await expect(metrics).toHaveCount(0);

    await page.getByRole('button', { name: '测试', exact: true }).click();
    await page.getByRole('checkbox', { name: new RegExp(name) }).check();
    await page.getByRole('button', { name: '检查首选配置' }).click();
    await expect(page.getByText(`已核对 ${name} 保存的采集参数。2 通道，48000 Hz，录音 3 秒。`, { exact: false })).toBeVisible();
    await page.getByPlaceholder('请输入条码').fill('PW/NEW-CONFIG');
    await page.getByPlaceholder('请输入产品型号').fill('新配置验收');
    await page.getByRole('button', { name: /手动开始/ }).click();
    const liveChannel = page.getByLabel('显示通道');
    await expect(liveChannel).toHaveValue('5', { timeout: 5_000 });
    const spl = page.locator('.live-spl-reading');
    const liveLoudness = page.getByLabel('实时响度读数', { exact: true });
    await expect(spl).toHaveCount(0);
    await expect(liveLoudness).toHaveCount(0);
    await liveChannel.selectOption('0');
    await Promise.all([
      expect(spl).toHaveText(calibratedZReading, { timeout: 2_000 }),
      expect(liveLoudness).toHaveText(/^[\d.,]+ phon$/, { timeout: 2_000 }),
      expect(page.getByTestId('stft-color-scale')).toContainText('固定色阶 -96 至 -3 相对 dB', { timeout: 2_000 }),
    ]);
    await expect(page.getByText('录音已入库', { exact: true })).toBeVisible({ timeout: 15_000 });
    await expect(page.getByText('已接收 144000 帧 · 已同步 144000 帧')).toBeVisible();

    const saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
    expect(saved.phase).toBe('record_committed');
    const { bound_capture: { manifest } } = JSON.parse(fs.readFileSync(saved.manifest_path, 'utf8'));
    expect(manifest).toMatchObject({
      source_channels: [5, 0], sample_rate: 48000, expected_frames: 144000, durable_frames: 144000,
      config_snapshot: {
        config_name: name, input_hardware_device_id: Number(hardwareId),
        selected_channels: [5, 0], vibration_view_channel_index: 5,
        monitor_channel_index: 3, monitor_gain_db: -3,
      },
    });
    const frozenMetrics = manifest.config_snapshot.channels.find(channel => channel.channel_index === 0);
    expect(frozenMetrics).toMatchObject({
      spl_weighting: 'Z', spl_time_constant: 0.2, spl_upper_enabled: true, spl_upper_limit: 200,
      spl_average_upper_enabled: true, spl_average_upper_limit: 190,
      loudness_unit: 'phon', loudness_upper_enabled: true, loudness_upper_limit: 180,
      loudness_average_upper_enabled: true, loudness_average_upper_limit: 170,
      fft_nfft: 2048, fft_weighting: 'C', fft_x_axis_scale: 'log', oct_weighting: 'Z',
      stft_nfft: 8192, stft_overlap: 0.75,
      stft_color_scale_enabled: true, stft_color_scale_min_db: -96.0, stft_color_scale_max_db: -3.0,
      stft_score_enabled: true, stft_score_summary_mode: 'mean',
      stft_score_loudness_reference_sone: 6.5, stft_score_modulation_reference: 0.15,
      fft_band_limits: [{ kind: 'upper', points: [{ freq: 100, limit: 250 }, { freq: 20000, limit: 250 }] }],
      oct_band_limits: [{ kind: 'upper', points: [{ freq: 40, limit: 250 }, { freq: 16000, limit: 250 }] }],
    });
    const wavNames = fs.readdirSync(output).filter(name => name.endsWith('.WAV'));
    expect(wavNames).toHaveLength(1);
    const wav = fs.readFileSync(path.join(output, wavNames[0]));
    expect(wav.readUInt16LE(22)).toBe(2);
    const data = wav.indexOf('data', 12);
    expect(data).toBeGreaterThan(0);
    const payload = wav.subarray(data + 8);
    expect(payload.length).toBe(144000 * 2 * 4);
    expect(manifest.payload_digest).toEqual({ frames: 144000, sha256: [...createHash('sha256').update(payload).digest()] });

    await expect(page.getByText('录音分析已完成', { exact: true })).toBeVisible({ timeout: 15_000 });
    await page.getByLabel('显示通道').selectOption('0');
    await expect(page.getByRole('img', { name: /频谱.*对数/ })).toBeVisible();
    await expect(page.getByTestId('stft-color-scale')).toContainText('固定色阶 -96 至 -3 dB');
    await expect(page.getByTestId('stft-score-summary')).toContainText('平均分');
    await expect(page.locator('.analysis-summary')).toContainText(/峰值响度.*phon/);
    await page.getByRole('button', { name: '显示响度', exact: true }).click();
    await expect(page.getByRole('img', { name: /^响度趋势/ })).toBeVisible();
    const analysis = await page.evaluate(job_id => window.backend.invoke('test.analysis_status', { job_id }), saved.job_id);
    const soundChannel = analysis.result.channels.find(channel => channel.source_channel === 0);
    expect(soundChannel.fft).toMatchObject({ weighting: 'C', axis_scale: 'log' });
    expect(soundChannel.fft.frequencies_hz[0]).toBeGreaterThan(0);
    expect(soundChannel.octave.weighting).toBe('Z');
    expect(soundChannel.stft.color_scale_db).toEqual([-96, -3]);
    const score = soundChannel.stft_score;
    expect(score).toMatchObject({ summary_mode: 'mean', summary_score: expect.any(Number) });
    const expectedWindows = Math.floor((144_000 - 8192) / 2048) + 1;
    expect(score.times_sec).toHaveLength(expectedWindows);
    expect(score.times_sec[0]).toBeCloseTo(4096 / 48_000, 9);
    expect(score.summary_score).toBeCloseTo(score.scores.reduce((sum, value) => sum + value, 0) / expectedWindows, 9);
    expect(analysis.result.channels.find(channel => channel.source_channel === 5).stft_score).toBeNull();
    expect(analysis.result.judgment.status).toBe('ok');
    for (const metric of ['spl', 'spl_average', 'fft', 'octave', 'loudness', 'loudness_average']) {
      expect(analysis.result.judgment.checks).toContainEqual({ source_channel: 0, metric, status: 'ok' });
    }

    await page.getByRole('button', { name: '数据管理', exact: true }).click();
    await expect(page.getByRole('row', { name: /新配置验收.*PW\/NEW-CONFIG/ })).toContainText('OK');
  });
});

async function plcProfiles(page) {
  let result;
  await expect.poll(async () => {
    result = await page.evaluate(() => window.backend.invokePlcSettings('plc.profiles'));
    return result.ok ? 'ready' : result.error.code;
  }).toBe('ready');
  return result.value.profiles;
}

function legacyPlcStartupFlags(database, nullId = null) {
  const result = spawnSync('python', ['-c', [
    'import json, sqlite3, sys',
    'from pathlib import Path',
    'path = Path(sys.argv[1]).resolve()',
    'assert path.name == "isolated.db" and path.parent.name.startswith("jingchen-playwright-")',
    'mode = "rw" if len(sys.argv) == 3 else "ro"',
    'with sqlite3.connect(path.as_uri() + "?mode=" + mode, uri=True) as db:',
    '    if mode == "rw":',
    '        updated = db.execute("UPDATE plc_table SET plc_open_state=NULL WHERE id=?", (sys.argv[2],))',
    '        assert updated.rowcount == 1',
    '    print(json.dumps(db.execute("SELECT CAST(id AS TEXT), plc_open_state FROM plc_table ORDER BY id").fetchall()))',
  ].join('\n'), database, ...(nullId === null ? [] : [nullId])], { encoding: 'utf8', windowsHide: true });
  expect(result.status, result.stderr || result.error?.message).toBe(0);
  return JSON.parse(result.stdout);
}

test('Electron 登录按 PLC 开机偏好建立被动连接且不访问 DB', async () => {
  test.setTimeout(80_000);
  const startup = await fakeStation();
  let manual;
  try {
    manual = await fakeStation();
    for (const plc of [startup, manual]) {
      plc.setBit(0, true);
      plc.setBit(7, true);
    }
    await withFixture(false, async (page, output, { database, relaunch }) => {
      const hardware = { name: '硬件', exact: true };
      const status = { name: 'PLC 连接状态', exact: true };
      const checkbox = { name: '开机连接', exact: true };
      await page.getByRole('button', hardware).click();
      expect(await plcProfiles(page)).toEqual([]);
      const names = ['Startup loopback', 'Manual loopback'];
      for (const [name, plc] of [[names[0], startup], [names[1], manual]]) {
        await page.getByRole('button', { name: '新增 PLC', exact: true }).click();
        const editor = page.getByRole('dialog', { name: '新增 PLC', exact: true });
        await editor.getByLabel('工位名称').fill(name);
        await editor.getByLabel('PLC 地址').fill('127.0.0.1:' + plc.port);
        await editor.getByLabel('重连间隔（毫秒）').fill('120');
        await editor.getByLabel('启动位地址', { exact: true }).fill('0.0');
        await expect(editor.getByRole('checkbox', checkbox)).not.toBeChecked();
        await editor.getByRole('button', { name: '保存 PLC', exact: true }).click();
        await expect(editor).toHaveCount(0);
        await expect(page.getByLabel('PLC 工位').getByRole('option', { name: new RegExp(name) })).toHaveCount(1);
      }
      const profiles = await plcProfiles(page);
      expect(profiles.map(profile => profile.name)).toEqual(names);
      const [startupId, manualId] = profiles.map(profile => profile.plc_id);
      expect(legacyPlcStartupFlags(database)).toEqual([[startupId, 0], [manualId, 0]]);
      expect(legacyPlcStartupFlags(database, manualId)).toEqual([[startupId, 0], [manualId, null]]);

      const old = await page.evaluate(plc_id => window.backend.invokePlcSettings('plc.profile_status', { plc_id }), startupId);
      expect(old).toMatchObject({ ok: true, value: { profile: { connect_on_startup: false } } });
      await page.getByLabel('PLC 工位').selectOption(startupId);
      await page.getByRole('button', { name: '编辑 PLC', exact: true }).click();
      const editor = page.getByRole('dialog', { name: '编辑 PLC', exact: true });
      const startupPreference = editor.getByRole('checkbox', checkbox);
      await expect(startupPreference).not.toBeChecked();
      await startupPreference.check();
      await editor.getByRole('button', { name: '保存 PLC', exact: true }).click();
      await expect(editor).toHaveCount(0);
      await expect(page.getByRole('status', status)).toHaveText('未连接');
      const saved = await page.evaluate(plc_id => window.backend.invokePlcSettings('plc.profile_status', { plc_id }), startupId);
      expect(saved).toMatchObject({ ok: true, value: { profile: { connect_on_startup: true } } });
      expect(saved.value.revision).not.toBe(old.value.revision);
      const stale = await page.evaluate(async ({ plc_id, revision, profile }) => [
        await window.backend.invokePlcSettings('plc.set_link', { plc_id, revision, connected: true }),
        await window.backend.invokePlcSettings('plc.save_profile', { plc_id, revision, profile }),
      ], old.value);
      expect(stale).toMatchObject([
        { ok: false, error: { code: 'STALE_PLC_PROFILE' } },
        { ok: false, error: { code: 'STALE_PLC_PROFILE' } },
      ]);
      expect(legacyPlcStartupFlags(database)).toEqual([[startupId, 1], [manualId, null]]);
      expect([startup.connectionCount, manual.connectionCount]).toEqual([0, 0]);

      const reopened = await relaunch(() => {
        expect([startup.connectionCount, manual.connectionCount]).toEqual([0, 0]);
      });
      await reopened.getByRole('button', hardware).click();
      const stations = reopened.getByLabel('PLC 工位');
      const linkStatus = reopened.getByRole('status', status);
      const connect = reopened.getByRole('button', { name: '连接 PLC', exact: true });
      const disconnect = reopened.getByRole('button', { name: '断开 PLC', exact: true });
      await stations.selectOption(startupId);
      await expect(linkStatus).toHaveText('已连接');
      expect([startup.connectionCount, startup.activeConnections]).toEqual([1, 1]);
      await reopened.getByRole('button', { name: '编辑 PLC', exact: true }).click();
      const reopenedEditor = reopened.getByRole('dialog', { name: '编辑 PLC', exact: true });
      await reopenedEditor.getByLabel('工位名称').fill('Startup loopback renamed');
      await reopenedEditor.getByRole('button', { name: '保存 PLC', exact: true }).click();
      await expect(reopenedEditor).toHaveCount(0);
      await expect(linkStatus).toHaveText('已连接');
      expect([startup.connectionCount, startup.activeConnections]).toEqual([1, 1]);
      await stations.selectOption(manualId);
      await expect(linkStatus).toHaveText('未连接');
      expect(manual.connectionCount).toBe(0);

      await stations.selectOption(startupId);
      await disconnect.click();
      await expect(linkStatus).toHaveText('未连接');
      await expect.poll(() => startup.activeConnections).toBe(0);
      await reopened.getByRole('button', { name: '刷新 PLC 列表', exact: true }).click();
      await expect(linkStatus).toHaveText('未连接');
      await expect(connect).toBeEnabled();

      await stations.selectOption(manualId);
      await connect.click();
      await expect(linkStatus).toHaveText('已连接');
      expect([manual.connectionCount, manual.activeConnections]).toEqual([1, 1]);
      manual.dropConnections();
      await expect.poll(() => [manual.connectionCount, manual.activeConnections], { timeout: 8_000 }).toEqual([2, 1]);
      await expect(linkStatus).toHaveText('已连接');
      await disconnect.click();
      await expect(linkStatus).toHaveText('未连接');
      await expect.poll(() => manual.activeConnections).toBe(0);
      expect([startup.connectionCount, startup.activeConnections]).toEqual([1, 0]);

      await connect.click();
      await expect(linkStatus).toHaveText('已连接');
      await reopened.getByRole('button', { name: /用户/ }).click();
      await reopened.getByRole('button', { name: '切换用户', exact: true }).click();
      await expect(reopened.getByLabel('账号')).toBeVisible();
      await expect.poll(() => manual.activeConnections).toBe(0);
      const loggedOut = await reopened.evaluate(() => window.backend.invokePlcSettings('plc.link_status'));
      expect(loggedOut).toMatchObject({ ok: false, error: { code: 'UNAUTHENTICATED' } });

      for (const plc of [startup, manual]) {
        expect(plc.problem).toBeNull();
        expect(plc.readCount).toBe(0);
        expect(plc.writes).toEqual([]);
        expect(plc.bit(0)).toBe(true);
        expect(plc.bit(7)).toBe(true);
      }
      expect(legacyPlcStartupFlags(database)).toEqual([[startupId, 1], [manualId, null]]);
      expect(fs.existsSync(output)).toBe(false);
    });
  } finally {
    await Promise.all([startup.close(), manual?.close()]);
  }
});

async function configureCurrentMeter(page, { enabled, source, fields = [] }) {
  await page.getByRole('button', { name: '配置', exact: true }).click();
  await page.getByRole('button', { name: /董源手动录音验收/ }).click();
  await page.getByRole('button', { name: '电流表', exact: true }).click();
  const settings = page.getByRole('dialog', { name: '电流表', exact: true });
  await settings.getByRole('checkbox', { name: '启用电流表' }).setChecked(enabled);
  if (source) await settings.getByLabel('电流来源').selectOption(source);
  for (const [label, value, select] of fields) {
    const field = settings.getByLabel(label, { exact: !select });
    if (select) await field.selectOption(value);
    else await field.fill(value);
  }
  await settings.getByRole('button', { name: '保存', exact: true }).click();
  await expect(settings).toHaveCount(0);
}

async function setPlcBinding(page, plcId, configName = '董源手动录音验收') {
  await page.getByRole('button', { name: '配置', exact: true }).click();
  await page.locator('.item-list').getByRole('button').filter({ has: page.getByText(configName, { exact: true }) }).click();
  await page.getByRole('button', { name: 'PLC 绑定', exact: true }).click();
  const binding = page.getByRole('dialog', { name: 'PLC 绑定' });
  await binding.getByLabel('PLC 配置').selectOption(plcId);
  await binding.getByRole('button', { name: '保存', exact: true }).click();
  await expect(binding).toHaveCount(0);
}

async function provisionPlc(page, port) {
  await page.getByRole('button', { name: '硬件', exact: true }).click();
  const add = page.getByRole('button', { name: '新增 PLC', exact: true });
  await expect(add).toBeEnabled();
  expect(await plcProfiles(page)).toEqual([]);
  const editor = page.getByRole('dialog', { name: '新增 PLC', exact: true });
  await add.click();
  await editor.getByLabel('工位名称').fill('Discarded draft');
  await editor.getByRole('button', { name: '取消', exact: true }).click();
  await expect(editor).toHaveCount(0);
  expect(await plcProfiles(page)).toEqual([]);

  await add.click();
  await editor.getByLabel('工位名称').fill('Loopback S7');
  await editor.getByLabel('PLC 地址').fill('127.0.0.1:' + port);
  await editor.getByLabel('轮询间隔（毫秒）').fill('50');
  await editor.getByLabel('重连间隔（毫秒）').fill('80');
  for (const [label, offset] of [
    ['启动位地址', '0.0'], ['完成位地址', '0.1'], ['结果位地址', '0.2'],
    ['SN 地址', '4'], ['型号地址', '32'], ['异常代码地址', '60'],
    ['结果 SN 地址', '72'], ['结果型号地址', '104'],
  ]) {
    await editor.getByLabel(label, { exact: true }).fill(offset);
  }
  await editor.getByText('电流与限值地址', { exact: true }).click();
  await editor.getByLabel('电流地址', { exact: true }).fill('136');
  await editor.getByText('测量结果地址', { exact: true }).click();
  await editor.getByLabel('响度地址', { exact: true }).fill('140');
  await editor.getByLabel('评分地址', { exact: true }).fill('144');
  await editor.getByRole('button', { name: '保存 PLC', exact: true }).click();
  await expect(editor).toHaveCount(0);
  await expect(page.getByLabel('PLC 工位').getByRole('option', { name: /Loopback S7/ })).toHaveCount(1);
  const profiles = await plcProfiles(page);
  expect(profiles).toMatchObject([{ plc_id: expect.stringMatching(/^[1-9]\d*$/), name: 'Loopback S7', ip: '127.0.0.1:' + port }]);
  const id = profiles[0].plc_id;
  await page.getByLabel('PLC 工位').selectOption(id);
  await page.getByRole('button', { name: '编辑 PLC', exact: true }).click();
  const edit = page.getByRole('dialog', { name: '编辑 PLC', exact: true });
  await expect(edit.getByLabel('结果型号地址', { exact: true })).toHaveValue('104');
  await edit.getByLabel('工位名称').fill('Loopback S7 station');
  await edit.getByRole('button', { name: '保存 PLC', exact: true }).click();
  await expect(edit).toHaveCount(0);
  await expect(page.getByLabel('PLC 工位').getByRole('option', { name: /Loopback S7 station/ })).toHaveCount(1);
  expect(await plcProfiles(page)).toMatchObject([{ plc_id: id, name: 'Loopback S7 station' }]);
  await setPlcBinding(page, id);
  await configureCurrentMeter(page, { enabled: true, source: 'plc' });
  return id;
}

function archiveRows(database) {
  const result = spawnSync('python', ['-c', [
    'import json, sqlite3, sys',
    'with sqlite3.connect(sys.argv[1]) as db:',
    '    print(json.dumps(db.execute("SELECT barcode,product_model,labels,label_source,config_content FROM audio_data_table").fetchall()))',
  ].join('\n'), database], { encoding: 'utf8', windowsHide: true });
  expect(result.status, result.stderr || result.error?.message).toBe(0);
  return JSON.parse(result.stdout);
}

test('Electron 使用首个启用扫码的配置完整录音，并保留工单和触发来源', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(100_000);
  await withFixture(true, async (page, output, { database, relaunch }) => {
    const targetName = '董源手动录音验收';
    const skippedName = '扫码未启用首选';
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const configs = await page.evaluate(async name => {
      const first = await window.backend.invoke('config.create', { config_name: name });
      const list = await window.backend.invoke('test.config_choices', {});
      return { skipped: String(first.config_id), options: list.choices };
    }, skippedName);
    const target = configs.options.find(config => config.config_name === targetName).config_id;
    await page.getByRole('button', { name: '配置', exact: true }).click();
    await page.locator('.item-list').getByRole('button')
      .filter({ has: page.getByText(targetName, { exact: true }) }).click();
    await page.getByRole('button', { name: '扫码触发', exact: true }).click();
    const options = page.getByRole('dialog', { name: '扫码触发设置' });
    const enable = options.getByRole('checkbox', { name: '扫码后自动启动测试' });
    await expect(enable).toBeEnabled();
    await expect(enable).not.toBeChecked();
    await enable.check();
    await options.getByRole('button', { name: '保存扫码触发' }).click();
    await expect(options).toHaveCount(0);

    await page.getByRole('button', { name: /用户/ }).click();
    await page.getByRole('button', { name: '切换用户', exact: true }).click();
    await page.getByLabel('权限').selectOption('操作员');
    await page.getByLabel('账号').fill('fixture_operator');
    await page.getByLabel('密码').fill('disposable-dongyuan-password');
    await page.getByRole('button', { name: '登 录' }).click();
    const denied = await page.evaluate(config_id => window.backend.invokeConfigScan('config.scan_status', { config_id }), target);
    expect(denied).toMatchObject({ ok: false, error: { code: 'FORBIDDEN' } });
    await page.getByRole('button', { name: '测试', exact: true }).click();
    await page.getByRole('checkbox', { name: new RegExp(`^${skippedName}`) }).check();
    const barcode = page.getByPlaceholder('请输入条码');
    const model = page.getByPlaceholder('请输入产品型号');
    await barcode.fill('PW/SCAN-REJECTED');
    await barcode.press('Enter');
    await expect(page.locator('.control-panel')).toContainText(/启用.*扫码|扫码.*启用/);
    expect(fs.existsSync(output)).toBe(false);

    await page.getByRole('checkbox', { name: new RegExp(`^${targetName}`) }).check();
    await expect(page.locator('.test-config-selected > span')).toHaveText([
      new RegExp(`^${skippedName}`), new RegExp(`^${targetName}`),
    ]);
    const sn = 'PW/扫码-二号';
    const product = 'Test Model S-2';
    await model.fill(product);
    await barcode.fill(sn);
    await barcode.press('Enter');
    await expect(page.getByText('录音已入库', { exact: true })).toBeVisible({ timeout: 18_000 });
    await expect(page.getByRole('status', { name: '扫码录音配置' })).toContainText(targetName);
    await expect(page.getByText('已接收 144000 帧 · 已同步 144000 帧')).toBeVisible();
    const saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
    expect(saved).toMatchObject({ origin: 'scan', config_id: target, phase: 'record_committed', recorded_barcode: sn });
    expect(saved.scan_id).toMatch(/^[a-f0-9]{32}$/);
    expect(saved.request_id).toBe(`request_scan_${saved.scan_id}`);
    const { bound_capture: { manifest } } = JSON.parse(fs.readFileSync(saved.manifest_path, 'utf8'));
    expect(manifest).toMatchObject({
      source_channels: [0, 5], sample_rate: 48000, durable_frames: 144000,
      workorder_snapshot: { sn, model: product, trigger_source: 'scan', scan_id: saved.scan_id },
      legacy: { barcode: sn, product_model: product, analyse_config: targetName },
    });
    const wav = fs.readFileSync(manifest.wav_path);
    expect(wav.length).toBe(manifest.header_bytes + 144000 * 2 * 4);
    expect(Array.from(createHash('sha256').update(wav.subarray(manifest.header_bytes)).digest()))
      .toEqual(manifest.payload_digest.sha256);
    expect(archiveRows(database).map(row => row.slice(0, 2))).toEqual([[sn, product]]);

    const reopened = await relaunch();
    await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const attempt = await reopened.evaluate(params => window.backend.invokeManualCapture('test.start_scan', params), {
      config_ids: [configs.skipped, target], scan_id: saved.scan_id, arm_id: null,
      workorder: { barcode: sn, product_model: product },
    });
    expect(attempt).toMatchObject({ ok: false, error: { code: 'SCAN_ALREADY_ACCEPTED' } });
    const status = await reopened.evaluate(scan_id => window.backend.invokeManualCapture('test.capture_status', { scan_id }), saved.scan_id);
    expect(status).toMatchObject({
      ok: false, error: { code: 'SCAN_ALREADY_ACCEPTED', message: expect.stringContaining(saved.request_id) },
    });
    const receipt = await reopened.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
      request_id, verify_wav: true,
    }), saved.request_id);
    expect(receipt).toMatchObject({
      found: true, wav_verified: true, durable_frames: '144000', audio_data_id: saved.audio_data_id,
    });
    expect(fs.readdirSync(output).filter(name => name.toUpperCase().endsWith('.WAV'))).toHaveLength(1);
  });
});

test('Electron 从空表配置 PLC，界面暂停时仍录音并回写', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(150_000);
  const plc = await fakeStation();
  try {
    await withFixture(true, async (page, output, { database }) => {
      const plcId = await provisionPlc(page, plc.port);
      expect(plc.readCount).toBe(0);

      const hardware = page.getByRole('button', { name: '硬件', exact: true });
      const removePlc = page.getByRole('dialog', { name: '删除 PLC', exact: true });
      const openRemove = async () => {
        await hardware.click();
        await page.getByLabel('PLC 工位').selectOption(plcId);
        await page.getByRole('button', { name: '删除 PLC', exact: true }).click();
      };
      await openRemove();
      await expect(removePlc.getByText(/已绑定\s*1\s*个检测配置/)).toBeVisible();
      await expect(removePlc.getByRole('button', { name: '确认删除 PLC', exact: true })).toBeDisabled();
      const refused = await page.evaluate(async id => {
        const reply = await window.backend.invokePlcSettings('plc.profile_status', { plc_id: id });
        return window.backend.invokePlcSettings('plc.delete_profile', { plc_id: id, revision: reply.value.revision });
      }, plcId);
      expect(refused).toMatchObject({ ok: false, error: { code: 'PLC_PROFILE_IN_USE' } });
      await removePlc.getByRole('button', { name: '取消', exact: true }).click();
      plc.setBit(0, true);
      await page.getByRole('button', { name: '连接 PLC', exact: true }).click();
      await expect(page.getByRole('status', { name: 'PLC 连接状态', exact: true })).toHaveText('已连接');
      expect([plc.connectionCount, plc.activeConnections]).toEqual([1, 1]);
      expect(plc.problem).toBeNull();
      expect(plc.readCount).toBe(0);
      expect(plc.writes).toEqual([]);
      await page.getByRole('button', { name: '测试', exact: true }).click();

      const barcode = ' SN/PLC-007 ';
      const model = 'MOTOR-7';
      plc.setText(4, 24, barcode);
      plc.setText(32, 24, model);
      plc.memory.writeFloatBE(1.25, 136);
      plc.setBit(7, true);
      plc.setBit(0, true);
      await page.getByRole('checkbox', { name: /董源手动录音验收/ }).check();
      await page.getByRole('button', { name: '启动 PLC 监听', exact: true }).click();
      const status = page.getByRole('status', { name: 'PLC 工厂状态' });
      await expect(status).toContainText('等待启动位复位');
      await expect.poll(() => plc.readCount).toBeGreaterThan(8);
      await expect.poll(() => [plc.connectionCount, plc.activeConnections]).toEqual([2, 1]);
      expect(plc.writes).toEqual([]);
      expect(fs.existsSync(output)).toBe(false);

      plc.setBit(0, false);
      await expect(status).toContainText('等待启动信号');
      plc.dropConnections();
      plc.setBit(0, true);
      await expect(status).toContainText('等待启动位复位');
      expect(plc.writes).toEqual([]);
      plc.setBit(0, false);
      await expect(status).toContainText('等待启动信号');
      await expect(page.getByRole('button', { name: /手动开始/ })).toBeEnabled();
      const blocked = await page.evaluate(async id => [
        await window.backend.invokePlcSettings('plc.profiles'),
        await window.backend.invokePlcSettings('plc.delete_profile', { plc_id: id, revision: 'not-admitted' }),
        await window.backend.invokeChannelMetrics('config.channel_metrics_status', { config_id: '1' }),
      ], plcId);
      expect(blocked).toMatchObject([
        { ok: false, error: { code: 'FACTORY_ARMED' } },
        { ok: false, error: { code: 'FACTORY_ARMED' } },
        { ok: false, error: { code: 'FACTORY_ARMED' } },
      ]);

      const renderer = await page.context().newCDPSession(page);
      await renderer.send('Emulation.setScriptExecutionDisabled', { value: true });
      try {
        plc.loseNextCurrentReply();
        plc.setBit(0, true);
        await expect.poll(() => plc.bit(0), { timeout: 8_000 }).toBe(false);
        expect(plc.writes[0]).toEqual({ kind: 'bit', address: 0, value: false });
        await expect.poll(() => plc.bit(1), { timeout: 20_000 }).toBe(true);
        expect(plc.problem).toBeNull();
        expect(plc.bit(2)).toBe(true);
        expect(plc.bit(7)).toBe(true);
        expect(plc.text(60)).toBe('0');
        expect(plc.text(72)).toBe(barcode);
        expect(plc.text(104)).toBe(model);
        expect(plc.writes.at(-1)).toEqual({ kind: 'bit', address: 1, value: true });
      } finally {
        await renderer.send('Emulation.setScriptExecutionDisabled', { value: false });
        await renderer.detach();
      }

      await expect(page.getByText('录音已入库', { exact: true })).toBeVisible();
      await expect(page.getByText('录音分析已完成', { exact: true })).toBeVisible();
      await expect(page.locator('figure[aria-label="电流趋势"]')).toBeVisible();
      await expect(page.getByRole('heading', { name: '工单输入', exact: true })).toBeVisible();
      await expect.poll(() => page.evaluate(() => window.backend.invoke('factory.status'))).toMatchObject({
        plc_active: false, workorder: { sn: barcode, model },
      });
      const saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      expect(saved).toMatchObject({
        origin: 'plc', admitted: true, phase: 'record_committed',
        received_frames: '144000', durable_frames: '144000', recorded_barcode: barcode,
      });
      const review = await page.evaluate(job_id => window.backend.invoke('test.analysis_status', { job_id }), saved.job_id);
      expect(review.current).toMatchObject({ phase: 'finished', time_quality: 'estimated', unit: 'A' });
      expect(review.current.points.some(point => point.value === 1.25)).toBe(true);
      expect(plc.lostCurrentReplies).toBe(1);
      const loudness = review.result.channels.flatMap(channel =>
        channel.loudness && Number.isFinite(channel.loudness.max_sone) ? [channel.loudness.max_sone] : []);
      expect(loudness.length).toBeGreaterThan(0);
      expect(plc.memory.readFloatBE(140)).toBe(Math.fround(Math.max(...loudness)));
      const score = review.result.channels.find(channel => channel.source_channel === 0)?.stft_score;
      expect(score).toMatchObject({ summary_mode: 'percentile', percentile: 10, summary_score: expect.any(Number) });
      expect(plc.memory.readFloatBE(144)).toBe(Math.fround(score.summary_score));
      const scoreWrite = plc.writeTrace.find(event => event.kind === 'bytes' && event.byte === 144);
      expect(scoreWrite?.length).toBe(4);
      expect(scoreWrite.sequence).toBeLessThan(plc.writeTrace.at(-1).sequence);
      const manifestBytes = fs.readFileSync(saved.manifest_path, 'utf8');
      const { bound_capture: { manifest } } = JSON.parse(manifestBytes);
      expect(manifest).toMatchObject({
        config_snapshot: { plc_id: Number(plcId) },
        workorder_snapshot: { sn: barcode, model, trigger_source: 'plc', trigger_observation: {
          arm_id: expect.stringMatching(/^[a-f0-9]{32}$/), sequence: '1',
        } },
        durable_frames: 144000,
      });
      const file = fs.readFileSync(path.join(output, fs.readdirSync(output).find(name => name.endsWith('.WAV'))));
      const position = file.indexOf('data', 12);
      expect(position).toBeGreaterThan(0);
      const payload = file.subarray(position + 8);
      expect(payload.length).toBe(144000 * 2 * 4);
      expect(manifest.payload_digest).toEqual({ frames: 144000, sha256: [...createHash('sha256').update(payload).digest()] });

      const archived = archiveRows(database);
      expect(archived.map(row => row.slice(0, 4))).toEqual([[barcode, model, 'OK', 'auto']]);
      expect(JSON.parse(archived[0][4]).plc_id).toBe(Number(plcId));

      const writes = plc.writes.length;
      const reads = plc.readCount;
      plc.setBit(0, true);
      await expect.poll(() => plc.readCount).toBeGreaterThan(reads + 4);
      expect(plc.writes).toHaveLength(writes);
      plc.setBit(0, false);
      plc.setBit(1, false);
      await expect(status).toContainText('等待启动信号');

      const uncertainBarcode = 'SN/PLC-UNKNOWN';
      plc.setText(4, 24, uncertainBarcode);
      plc.loseNextStartAcknowledgement();
      plc.setBit(0, true);
      await expect(status).toContainText('监听故障');
      await expect(page.getByText('录音已保存，入库待核对', { exact: true })).toBeVisible({ timeout: 15_000 });
      const uncertain = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      expect(uncertain).toMatchObject({
        origin: 'plc', phase: 'commit_pending', audio_data_id: null,
        recorded_barcode: uncertainBarcode, durable_frames: '144000',
      });
      expect(plc.bit(1)).toBe(false);
      expect(plc.writes.slice(writes)).toEqual([{ kind: 'bit', address: 0, value: false }]);
      const recovered = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
        request_id, verify_wav: true,
      }), uncertain.request_id);
      expect(recovered).toMatchObject({ found: true, wav_verified: true, durable_frames: '144000', metadata_state: 'no_row' });

      await page.getByRole('button', { name: '停止 PLC 监听', exact: true }).click();
      await expect(status).toContainText('未监听');
      await expect.poll(() => page.evaluate(() => window.backend.invokePlcSettings('plc.link_status')))
        .toMatchObject({ ok: true, value: { links: [{ plc_id: plcId, phase: 'connected' }] } });
      await expect.poll(() => plc.activeConnections).toBe(1);
      const readsAtIdle = plc.readCount;
      expect(fs.readdirSync(output).filter(name => name.endsWith('.WAV'))).toHaveLength(2);

      await configureCurrentMeter(page, { enabled: false });
      await setPlcBinding(page, '');
      await openRemove();
      await removePlc.getByRole('button', { name: '确认删除 PLC', exact: true }).click();
      await expect(removePlc).toHaveCount(0);
      await expect(page.getByLabel('PLC 工位').getByRole('option', { name: '暂无已保存工位', exact: true })).toHaveCount(1);
      expect(await plcProfiles(page)).toEqual([]);
      await expect.poll(() => plc.activeConnections).toBe(0);
      expect(plc.readCount).toBe(readsAtIdle);
      expect(archiveRows(database)).toEqual(archived);
      await expect.poll(() => fs.readFileSync(saved.manifest_path, 'utf8')).toBe(manifestBytes);

      await page.getByRole('button', { name: /用户/ }).click();
      await page.getByRole('button', { name: '切换用户', exact: true }).click();
      await page.getByLabel('权限').selectOption('操作员');
      await page.getByLabel('账号').fill('fixture_operator');
      await page.getByLabel('密码').fill('disposable-dongyuan-password');
      await page.getByRole('button', { name: '登 录' }).click();
      await expect(hardware).toBeDisabled();
      const denied = await page.evaluate(() => window.backend.invokePlcSettings('plc.profiles'));
      expect(denied).toMatchObject({ ok: false, error: { code: 'FORBIDDEN' } });
    });
  } finally {
    await plc.close();
  }
});

function seedFactoryPortfolio(root, database, firstPort, secondPort) {
  const fixture = spawnSync('python', ['-c', String.raw`
import json, sqlite3, sys
from contextlib import closing
from pathlib import Path

root, database = map(lambda value: Path(value).resolve(), sys.argv[1:3])
assert root.name.startswith("jingchen-playwright-")
assert database == root / "dongyuan" / "sqlite" / "fixture.db"
first_port, second_port = map(int, sys.argv[3:5])
assert first_port != second_port

def insert(connection, table, fields):
    assert all(field.isidentifier() for field in fields)
    names = ",".join('"' + field + '"' for field in fields)
    values = ",".join("?" for _ in fields)
    return connection.execute(f"INSERT INTO {table} ({names}) VALUES ({values})", tuple(fields.values())).lastrowid

with closing(sqlite3.connect(database.as_uri() + "?mode=rw", uri=True)) as db, db:
    db.execute("PRAGMA foreign_keys=ON")
    db.row_factory = sqlite3.Row
    configs = db.execute("SELECT * FROM test_config_table").fetchall()
    assert len(configs) == 1 and configs[0]["config_name"] == "董源手动录音验收"
    assert db.execute("SELECT count(*) FROM plc_table").fetchone()[0] == 0
    assert db.execute("SELECT count(*) FROM audio_data_table").fetchone()[0] == 0
    source = dict(configs[0])
    original_id = source.pop("config_id")
    source_channels = db.execute("SELECT * FROM channel_config_table WHERE config_id=?", (original_id,)).fetchall()
    assert len(source_channels) == 2

    def station(name, port, reconnect_ms):
        plc_id = insert(db, "plc_table", dict(plc_name=name, plc_ip=f"127.0.0.1:{port}", plc_rack=0,
            plc_slot=1, plc_db_number=1, plc_poll_interval_ms=50, plc_reconnect_interval_ms=reconnect_ms, plc_open_state=0))
        insert(db, "plc_field_offset_table", dict(plc_id=plc_id, start_signal_offset="0.0", res_finish_signal_offset="0.1",
            res_result_offset="0.2", sn_code_offset="4", product_model_offset="32", res_error_code_offset="60",
            res_sn_code_offset="72", res_product_model_offset="104"))
        return plc_id

    def clone_config(name, plc_id):
        config_id = insert(db, "test_config_table", dict(source, config_name=name, plc_id=plc_id))
        for row in source_channels:
            channel = dict(row)
            channel.pop("channel_config_id")
            # Managed golden files belong to the original config. The clone
            # keeps its calibrated Leq limit and valid physical channels.
            for key in channel:
                if key.startswith("golden_sample_"):
                    channel[key] = None
            channel.update(config_id=config_id, fft_band_limits="[]", fft_golden_mode="off", oct_golden_mode="off",
                fft_show_golden_overlay=0, oct_show_golden_overlay=0)
            insert(db, "channel_config_table", channel)
        return dict(id=str(config_id), name=name, plcId=str(plc_id))

    first = station("Loopback station A", first_port, 15000)
    second = station("Loopback station B", second_port, 80)
    db.execute("UPDATE test_config_table SET plc_id=? WHERE config_id=?", (first, original_id))
    print(json.dumps(dict(
        fallback=dict(id=str(original_id), name=source["config_name"], plcId=str(first)),
        primary=clone_config("PLC 工位 A 优先配置", first),
        secondary=clone_config("PLC 工位 B 配置", second),
    )))
`, root, database, String(firstPort), String(secondPort)], { encoding: 'utf8', windowsHide: true });
  expect(fixture.status, fixture.stderr || fixture.error?.message).toBe(0);
  return JSON.parse(fixture.stdout);
}

async function verifyFactoryStationRecording(page, output, plc, config, order, armId) {
  expect(plc.problem).toBeNull();
  expect(plc.bit(0)).toBe(false);
  expect(plc.bit(1)).toBe(true);
  expect(plc.bit(2)).toBe(true);
  expect(plc.bit(7)).toBe(true);
  expect(plc.text(60)).toBe('0');
  expect(plc.text(72)).toBe(order.sn);
  expect(plc.text(104)).toBe(order.model);
  expect(plc.writes.filter(write => write.kind === 'bit' && write.address === 0)).toEqual([
    { kind: 'bit', address: 0, value: false },
  ]);
  expect(plc.writes[0]).toEqual({ kind: 'bit', address: 0, value: false });
  expect(plc.writes.at(-1)).toEqual({ kind: 'bit', address: 1, value: true });

  const saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
  expect(saved.admitted).toBe(true);
  const manifest = verifyCompleteRecording(saved, output, config, order, 'plc');
  expect(manifest.workorder_snapshot).toMatchObject({
    plc_id: Number(config.plcId), trigger_observation: { arm_id: armId, plc_id: config.plcId },
  });
  const sequence = manifest.workorder_snapshot.trigger_observation.sequence;
  expect(manifest.workorder_snapshot.factory_start_request_id).toBe(`plc_${armId}_${config.plcId}_${sequence}`);
  return manifest;
}

function verifyCompleteRecording(saved, output, config, order, origin) {
  const sampleRate = config.sampleRate ?? 48000;
  const frames = sampleRate * (config.recordSeconds ?? 3);
  expect(saved).toMatchObject({
    origin, phase: 'record_committed', config_id: config.id,
    recorded_barcode: order.sn, received_frames: String(frames), durable_frames: String(frames),
    live_pcm: null, raw_pcm: null,
  });
  const { bound_capture: { manifest } } = JSON.parse(fs.readFileSync(saved.manifest_path, 'utf8'));
  expect(manifest).toMatchObject({
    audio_data_id: saved.audio_data_id, sample_rate: sampleRate, source_channels: [0, 5],
    expected_frames: frames, written_frames: frames, durable_frames: frames,
    config_snapshot: { config_id: Number(config.id), config_name: config.name,
      ...(config.plcId !== undefined && { plc_id: Number(config.plcId) }) },
    workorder_snapshot: { ...order, trigger_source: origin },
  });
  const wav = fs.readFileSync(path.join(output, path.basename(manifest.wav_path)));
  expect(wav.toString('ascii', 0, 4)).toBe('RIFF');
  expect(wav.readUInt16LE(22)).toBe(2);
  expect(wav.readUInt32LE(24)).toBe(sampleRate);
  const data = wav.indexOf('data', 12);
  expect(data).toBeGreaterThan(0);
  const payload = wav.subarray(data + 8);
  expect(payload.length).toBe(frames * 2 * 4);
  expect(manifest.payload_digest).toEqual({ frames, sha256: [...createHash('sha256').update(payload).digest()] });
  return manifest;
}

test('Electron 董源录音容忍坏布局，自定义卡片和复核沿用采集时的配置', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(180_000);
  await withFixture(true, async (page, output, { root, database }) => {
    const seed = spawnSync('python', ['-c', String.raw`
import sqlite3, sys
from pathlib import Path
root, path = (Path(arg).resolve() for arg in sys.argv[1:])
assert root.name.startswith('jingchen-playwright-') and path == root / 'dongyuan/sqlite/fixture.db'
with sqlite3.connect(path.as_uri() + '?mode=rw', uri=True) as db:
    assert db.execute('SELECT count(*) FROM test_config_table').fetchone() == (1,)
    db.execute('UPDATE test_config_table SET result_dashboard_layout=?, record_duration=6.0', ('{invalid',))
`, root, database], { encoding: 'utf8', windowsHide: true });
    expect(seed.status, seed.stderr || seed.error?.message).toBe(0);
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [selected] } = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    const config = { id: selected.config_id, name: selected.config_name, recordSeconds: 6 };
    const go = name => page.getByRole('button', { name, exact: true }).click();
    const dashboard = page.locator('.legacy-dashboard');
    const recordingStatus = (include_dashboard = false) => page.evaluate(include_dashboard =>
      window.backend.invoke('test.capture_status', { include_dashboard }), include_dashboard);

    async function start(order) {
      await page.getByRole('checkbox', { name: config.name }).check();
      await page.getByPlaceholder('请输入条码').fill(order.sn);
      await page.getByPlaceholder('请输入产品型号').fill(order.model);
      await page.getByRole('button', { name: /手动开始/ }).click();
      await expect.poll(() => recordingStatus(), { timeout: 7_000 }).toMatchObject({ phase: 'capturing', recorded_barcode: order.sn });
    }

    async function complete(order) {
      let saved;
      await expect.poll(async () => { saved = await recordingStatus(); return saved; }, { timeout: 15_000 })
        .toMatchObject({ phase: 'record_committed', recorded_barcode: order.sn });
      const manifest = verifyCompleteRecording(saved, output, config, order, 'manual');
      await expect(dashboard.getByText('录音分析已完成', { exact: true })).toBeVisible({ timeout: 20_000 });
      return { saved, manifest };
    }

    async function editLayout() {
      await go('配置');
      await page.getByRole('button', { name: new RegExp(config.name) }).click();
      await page.getByTestId('dashboard-layout-open').click();
      const dialog = page.getByTestId('dashboard-layout-dialog');
      await expect(dialog.getByTestId('dashboard-layout-preview')).toBeVisible();
      return dialog;
    }

    const badLayout = { sn: 'PW/LAYOUT-BAD', model: '旧布局恢复' };
    await start(badLayout);
    const fallback = await complete(badLayout);
    expect(fallback.manifest.config_snapshot.result_dashboard_layout).toMatchObject({ version: 1, columns: 3, rows: 2 });
    const raw = await page.evaluate(id => window.backend.invoke('config.get', { config_id: Number(id) }), config.id);
    expect(raw.config.result_dashboard_layout).toBe('{invalid');

    const editor = await editLayout();
    await expect(editor).toContainText('当前使用默认布局');
    const card = id => editor.locator(`[data-panel-id="${id}"]`);
    await card('stft_acoustic').click();
    await editor.getByRole('button', { name: '移除面板', exact: true }).click();
    await editor.getByRole('button', { name: '添加行', exact: true }).click();
    await card('spectrum_acoustic').click();
    await expect(card('spectrum_acoustic')).toHaveAttribute('aria-pressed', 'true');
    await editor.locator('select[name="panel_channel"]').selectOption('selected_1');
    await editor.locator('select[name="panel_type"]').selectOption('spectrum');
    await editor.getByRole('button', { name: '添加面板', exact: true }).click();
    const extra = await editor.locator('select[name="panel_id"]').inputValue();
    expect(extra).not.toBe('spectrum_acoustic');
    await editor.locator('select[name="panel_channel"]').selectOption('selected_2');
    await editor.locator('input[name="panel_row"]').fill('3');
    await editor.locator('input[name="panel_column"]').fill('1');
    await editor.locator('input[name="column_span"]').fill('2');
    await editor.getByRole('button', { name: '应用位置', exact: true }).click();
    await editor.getByTestId('config-dashboard-layout-save').click();
    await expect(editor).toHaveCount(0);
    const layout = (await page.evaluate(config_id => window.backend.invoke('config.dashboard_layout_status', { config_id }), config.id)).layout;
    expect(layout.panels).toContainEqual({ id: extra, type: 'spectrum', channel: 'selected_2', row: 2, column: 0, row_span: 1, column_span: 2 });
    expect(layout.panels.some(panel => panel.type === 'stft')).toBe(false);

    await go('测试');
    const custom = { sn: 'PW/LAYOUT-FROZEN', model: '自定义结果面板' };
    await start(custom);
    expect(await recordingStatus(true)).toMatchObject({ dashboard_layout: layout, dashboard_channels: [
      { source_channel: 0, kind: 'acoustic' }, { source_channel: 5, kind: 'acoustic' },
    ] });
    const extraCard = dashboard.locator(`[data-dashboard-panel="${extra}"]`);
    await expect(extraCard).toHaveCSS('grid-row-start', '3');
    await expect(extraCard).toHaveCSS('grid-column-end', 'span 2');
    const frozen = await complete(custom);
    expect(frozen.manifest.config_snapshot.result_dashboard_layout).toEqual(layout);
    await expect(dashboard.locator('[data-dashboard-panel="spectrum_acoustic"]')).toContainText('通道 1');
    await expect(extraCard).toContainText('通道 6');
    await expect(extraCard.getByRole('img', { name: /频谱/ })).toBeVisible();

    const editorAfter = await editLayout();
    await editorAfter.getByRole('button', { name: '还原默认布局', exact: true }).click();
    await editorAfter.getByTestId('config-dashboard-layout-save').click();
    await expect(editorAfter).toHaveCount(0);
    await go('测试');
    await expect(extraCard).toContainText('通道 6');
    await dashboard.getByRole('button', { name: '框选分析', exact: true }).click();
    await expect(dashboard.getByText('录音框选分析已完成', { exact: true })).toBeVisible({ timeout: 20_000 });
    await expect(extraCard).toContainText('通道 6 / WAV 2');
    await dashboard.getByLabel('起始帧', { exact: true }).fill('24000');
    await dashboard.getByLabel('结束帧（不含）', { exact: true }).fill('96000');
    await dashboard.getByRole('button', { name: '重新分析选区', exact: true }).click();
    await expect(dashboard.getByRole('status', { name: '本次分析帧区间' })).toContainText('起始帧 24000 · 结束帧 96000（不含）', { timeout: 20_000 });
    await expect(extraCard).toHaveCSS('grid-column-end', 'span 2');
    expect(archiveRows(database).map(row => row[0]).sort()).toEqual([badLayout.sn, custom.sn].sort());
    verifyCompleteRecording(frozen.saved, output, config, custom, 'manual');
  });
});

test('Electron 董源早停按冻结分析窗核验，继续手动与 PLC 录音并在重启后复核', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(180_000);
  const plc = await fakeStation();
  try {
    await withFixture(true, async (page, output, { root, database, relaunch }) => {
      const cleared = spawnSync('python', ['-c', String.raw`
import sqlite3, sys
from pathlib import Path
root, db_path = (Path(arg).resolve() for arg in sys.argv[1:])
assert root.name.startswith("jingchen-playwright-") and db_path == root / "dongyuan/sqlite/fixture.db"
with sqlite3.connect(db_path.as_uri() + "?mode=rw", uri=True) as db:
    assert db.execute("SELECT count(*) FROM test_config_table").fetchone() == (1,)
    db.execute("""UPDATE channel_config_table SET golden_sample_path=NULL, golden_sample_label=NULL,
        golden_sample_source_channel=NULL, golden_sample_start_sample=NULL, golden_sample_num_samples=NULL,
        golden_sample_start_ms=NULL, golden_sample_duration_ms=NULL, golden_sample_sample_rate=NULL,
        fft_golden_mode='off', fft_band_limits='[]', fft_show_golden_overlay=0,
        oct_golden_mode='off', oct_show_golden_overlay=0""")
`, root, database], { encoding: 'utf8', windowsHide: true });
      expect(cleared.status, cleared.stderr || cleared.error?.message).toBe(0);
      await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
      const { choices: [selected] } = await page.evaluate(() => window.backend.invoke('test.config_choices'));
      const config = { id: selected.config_id, name: selected.config_name, recordSeconds: 6 };
      const frozenOutput = await bindDongyuanWasapiOutput(page, config.name, config.id);
      const go = name => page.getByRole('button', { name, exact: true }).click();
      const captureStatus = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
      const partialStatus = capture => page.evaluate(async ({ job_id, request_id }) => {
        try {
          return { value: await window.backend.invoke('test.partial_analysis_status', { job_id, request_id }) };
        } catch (error) {
          return { message: error.message };
        }
      }, { job_id: capture.job_id, request_id: capture.request_id });
      const recover = request_id => page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
        request_id, verify_wav: true,
      }), request_id);
      const digest = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
      const analysis = page.getByTestId('partial-analysis-status');

      async function setTiming(seconds) {
        await go('配置');
        await page.getByRole('button', { name: new RegExp(config.name) }).click();
        await page.getByRole('button', { name: '编辑时长' }).click();
        const dialog = page.getByRole('dialog', { name: '录音和分析时长' });
        await dialog.getByLabel('录音时长（秒）').fill('6');
        await dialog.getByLabel('分析时长（秒）').fill(seconds);
        await dialog.getByLabel('起始分析时间（毫秒）').fill('100');
        await dialog.getByLabel('允许分析不完整录音').check();
        await dialog.getByRole('button', { name: '保存', exact: true }).click();
        await expect(dialog).toHaveCount(0);
        await go('测试');
        await page.getByRole('checkbox', { name: new RegExp(config.name) }).check();
      }

      async function startManual(order) {
        await page.getByPlaceholder('请输入条码').fill(order.sn);
        await page.getByPlaceholder('请输入产品型号').fill(order.model);
        await page.getByRole('button', { name: /手动开始/ }).click();
      }

      async function stopAfterPreview(order) {
        let active;
        await expect.poll(async () => {
          active = await captureStatus();
          return active;
        }).toMatchObject({ phase: 'capturing', recorded_barcode: order.sn });
        await expect.poll(() => page.evaluate(async job_id => {
          const view = await window.backend.invoke('test.live_preview', { job_id });
          return view.snapshot?.channels[0]?.waveform.at(-1)?.time_sec ?? 0;
        }, active.job_id), { timeout: 4_000 }).toBeGreaterThan(0.45);
        await page.getByRole('button', { name: /停止测试/ }).click();
        let saved;
        await expect.poll(async () => { saved = await captureStatus(); return saved; }, { timeout: 15_000 })
          .toMatchObject({ job_id: active.job_id, recorded_barcode: order.sn, phase: 'partial', audio_data_id: null });
        expect(Number(saved.durable_frames)).toBeGreaterThanOrEqual(14_400);
        expect(Number(saved.durable_frames)).toBeLessThan(288_000);
        expect(saved.durable_frames).toBe(saved.received_frames);
        return saved;
      }

      async function verifyPartial(saved) {
        expect(saved.partial_analysis).toMatch(/^(queued|running|complete)$/);
        const receipt = await recover(saved.request_id);
        expect(receipt).toMatchObject({
          phase: 'partial', audio_complete: false, wav_verified: true, header_durable: true,
          metadata_state: 'no_row', durable_frames: saved.durable_frames, review_available: true,
        });
        const wav = path.join(output, path.basename(receipt.wav_path));
        const before = [digest(wav), digest(saved.manifest_path)];
        const { bound_capture: { manifest } } = JSON.parse(fs.readFileSync(saved.manifest_path, 'utf8'));
        const file = fs.readFileSync(wav);
        expect(file.toString('ascii', 0, 4)).toBe('RIFF');
        expect(file.readUInt16LE(22)).toBe(2);
        expect(file.readUInt32LE(24)).toBe(48000);
        const bytes = file.subarray(file.indexOf('data', 12) + 8);
        expect(bytes.length).toBe(Number(saved.durable_frames) * 8);
        expect(manifest.payload_digest).toEqual({
          frames: Number(saved.durable_frames), sha256: [...createHash('sha256').update(bytes).digest()],
        });
        await expect(analysis).toContainText('早停录音分析已完成', { timeout: 15_000 });
        const scoped = await partialStatus(saved);
        expect(scoped).toMatchObject({ value: {
          job_id: saved.job_id, request_id: saved.request_id, config_id: config.id, phase: 'complete',
          result: {
            sample_rate: 48000, start_frame: 4800, end_frame: 14400,
            channels: [{ source_channel: 0 }, { source_channel: 5 }],
          },
        } });
        expect(scoped.value.result).not.toHaveProperty('audio_data_id');
        expect(scoped.value).not.toHaveProperty('ai');
        const exported = await page.evaluate(({ job_id, request_id }) => window.backend.invokeSpectrumCsv('test.analysis_spectrum_csv', {
          job_id, request_id, source_channel: 0, metric: 'octave',
        }), saved);
        expect(exported.ok, JSON.stringify(exported.error)).toBe(true);
        expect(exported.value.csv).toContain('center_frequency_hz,level_db,golden_level_db,lower_limit_db,upper_limit_db,passed\r\n');
        expect([digest(wav), digest(saved.manifest_path)]).toEqual(before);
        await expect(page.getByRole('button', { name: /手工合格/ })).toBeDisabled();
        expect(manifest.frozen_output).toMatchObject({ kind: 'bound', endpoint: { device_id: frozenOutput.device_id } });
        return { wav, before };
      }

      await setTiming('5.2');
      const shortOrder = { sn: 'PW/STOP-SHORT', model: '早停窗未覆盖' };
      await startManual(shortOrder);
      const short = await stopAfterPreview(shortOrder);
      expect(Number(short.durable_frames)).toBeLessThan(254_400);
      expect(short.partial_analysis).toBeUndefined();
      expect(short.partial_review_available).toBeUndefined();
      expect(short.detail).toContain('未覆盖配置的分析窗口');
      expect(await partialStatus(short)).toMatchObject({ message: expect.stringContaining('没有该早停分析') });
      expect(await recover(short.request_id)).toMatchObject({ wav_verified: true, metadata_state: 'no_row', review_available: false });

      await setTiming('0.2');
      const prefixOrder = { sn: 'PW/STOP-COVERS', model: '早停窗已覆盖' };
      await startManual(prefixOrder);
      const prefix = await stopAfterPreview(prefixOrder);
      expect(prefix.partial_review_available).toBe(true);
      const original = await verifyPartial(prefix);
      expect(archiveRows(database)).toEqual([]);

      const completeOrder = { sn: 'PW/STOP-NEXT', model: '下一轮完整录音' };
      const wrongReview = await page.evaluate(job_id => window.backend.invokeImportedAudio('test.partial_review_open', {
        job_id, request_id: 'unrelated-request', analysis_id: 'a'.repeat(32),
      }), prefix.job_id);
      expect(wrongReview).toMatchObject({ ok: false, error: { code: 'CAPTURE_NOT_FOUND' } });
      const dashboard = page.locator('.legacy-dashboard');
      const openReview = page.getByTestId('partial-review-open');
      const reviewStatus = page.getByTestId('partial-review-status');
      const resultRange = dashboard.getByRole('status', { name: '本次分析帧区间' });
      const selectedRange = `起始帧 0 · 结束帧 ${prefix.durable_frames}（不含）`;
      async function selectWholePrefix() {
        await dashboard.getByLabel('起始帧', { exact: true }).fill('0');
        await dashboard.getByLabel('结束帧（不含）', { exact: true }).fill(prefix.durable_frames);
        await expect(dashboard.getByRole('status', { name: 'WAV 选区' })).toHaveText(selectedRange);
      }
      await openReview.click();
      await expect(reviewStatus).toContainText('早停录音框选分析已完成', { timeout: 15_000 });
      await expect(resultRange).toContainText('起始帧 4800 · 结束帧 14400（不含）');
      await expect(dashboard.getByRole('img', { name: /全文件时频图/ })).toBeVisible();
      await selectWholePrefix();
      await dashboard.getByRole('button', { name: '重新分析选区', exact: true }).click();
      await expect(resultRange).toContainText(selectedRange, { timeout: 15_000 });
      await page.getByRole('button', { name: '返回原早停分析', exact: true }).click();
      await expect(analysis).toContainText('早停录音分析已完成');

      await openReview.click();
      await expect(reviewStatus).toContainText('早停录音框选分析已完成', { timeout: 15_000 });
      await selectWholePrefix();
      await page.getByPlaceholder('请输入条码').fill(completeOrder.sn);
      await page.getByPlaceholder('请输入产品型号').fill(completeOrder.model);
      await dashboard.getByRole('button', { name: '播放片段', exact: true }).click();
      const clip = dashboard.getByRole('status', { name: '片段播放状态' });
      await expect(clip).toContainText('正在播放片段', { timeout: 5_000 });
      await expect(clip).toContainText(selectedRange);
      await page.getByRole('button', { name: /手动开始/ }).click();
      await expect(clip).toHaveCount(0);
      await expect.poll(captureStatus, { timeout: 5_000 }).toMatchObject({
        phase: 'capturing', recorded_barcode: completeOrder.sn,
      });
      let complete;
      await expect.poll(async () => { complete = await captureStatus(); return complete; }, { timeout: 18_000 })
        .toMatchObject({ phase: 'record_committed', recorded_barcode: completeOrder.sn });
      verifyCompleteRecording(complete, output, config, completeOrder, 'manual');
      expect(await partialStatus(prefix)).toMatchObject({ message: expect.stringContaining('当前会话没有该录音任务') });
      expect([digest(original.wav), digest(prefix.manifest_path)]).toEqual(original.before);
      await expect(analysis).toHaveCount(0);
      await expect(page.getByText('录音分析已完成', { exact: true })).toBeVisible();
      expect(archiveRows(database).map(row => row[0])).toEqual([completeOrder.sn]);

      await provisionPlc(page, plc.port);
      await go('测试');
      await page.getByRole('checkbox', { name: new RegExp(config.name) }).check();
      await page.getByRole('button', { name: '启动 PLC 监听', exact: true }).click();
      await expect(page.getByRole('status', { name: 'PLC 工厂状态' })).toContainText('等待启动信号');
      const factoryOrder = { sn: 'PW/STOP-PLC', model: 'PARTIAL' };
      plc.setText(4, 24, factoryOrder.sn);
      plc.setText(32, 24, factoryOrder.model);
      plc.setBit(0, true);
      await expect.poll(() => plc.bit(0)).toBe(false);
      const factory = await stopAfterPreview(factoryOrder);
      expect(factory).toMatchObject({ origin: 'plc', admitted: true });
      const originalFactory = await verifyPartial(factory);
      await expect.poll(() => plc.bit(1)).toBe(true);
      expect(plc.text(60)).toBe('1');
      expect(plc.bit(2)).toBe(false);
      expect(plc.writes.at(-1)).toEqual({ kind: 'bit', address: 1, value: true });
      expect(plc.problem).toBeNull();
      expect(archiveRows(database).map(row => row[0])).toEqual([completeOrder.sn]);
      expect(fs.readdirSync(output).filter(name => name.endsWith('.WAV'))).toHaveLength(4);
      const armedReview = await page.evaluate(request_id => window.backend.invokeImportedAudio('test.recovered_partial_review_open', {
        request_id, analysis_id: 'b'.repeat(32),
      }), factory.request_id);
      expect(armedReview).toMatchObject({ ok: false, error: { code: 'FACTORY_ARMED' } });
      await page.getByRole('button', { name: '停止 PLC 监听', exact: true }).click();
      await expect(page.getByRole('status', { name: 'PLC 工厂状态' })).toContainText('未监听');

      // Restore the recording's frozen 200 ms window after an edit to the live configuration and an app restart.
      await setTiming('5.2');
      const reopened = await relaunch();
      await expect(reopened.getByRole('navigation', { name: '主导航' })).toBeVisible();
      await expect.poll(() => reopened.evaluate(() => window.backend.invoke('test.capture_status')))
        .toMatchObject({ phase: 'idle' });
      await reopened.getByRole('button', { name: '数据管理', exact: true }).click();
      await reopened.getByRole('button', { name: '录音核验', exact: true }).click();
      const recoveryDialog = reopened.getByRole('dialog', { name: '录音核验', exact: true });
      await recoveryDialog.getByLabel('预留请求 ID').fill(prefix.request_id);
      await recoveryDialog.getByRole('button', { name: '查询', exact: true }).click();
      await expect(recoveryDialog.getByRole('button', { name: '打开早停复核', exact: true })).toBeVisible();

      const recoveryList = recoveryDialog.getByTestId('partial-recovery-list');
      await recoveryList.getByRole('button', { name: '读取早停录音', exact: true }).click();
      const rows = recoveryList.getByTestId('partial-recovery-row');
      await expect(rows).toHaveCount(2);
      await expect(rows.filter({ hasText: factory.request_id })).toHaveCount(1);
      await rows.filter({ hasText: prefix.request_id }).getByRole('button', { name: '打开早停复核', exact: true }).click();

      const recoveredDashboard = reopened.locator('.legacy-dashboard');
      const recoveredRange = recoveredDashboard.getByRole('status', { name: '本次分析帧区间' });
      await expect(reopened.getByTestId('recovered-review-status'))
        .toContainText('恢复早停录音框选分析已完成', { timeout: 15_000 });
      await expect(recoveredRange).toContainText('起始帧 4800 · 结束帧 14400（不含）');
      await expect(recoveredDashboard.getByRole('img', { name: /全文件时频图/ })).toBeVisible();
      await recoveredDashboard.getByLabel('起始帧', { exact: true }).fill('0');
      await recoveredDashboard.getByLabel('结束帧（不含）', { exact: true }).fill(prefix.durable_frames);
      await recoveredDashboard.getByRole('button', { name: '重新分析选区', exact: true }).click();
      await expect(recoveredRange).toContainText(selectedRange, { timeout: 15_000 });
      await recoveredDashboard.getByRole('button', { name: '播放片段', exact: true }).click();
      const recoveredClip = recoveredDashboard.getByRole('status', { name: '片段播放状态' });
      await expect(recoveredClip).toContainText('正在播放片段', { timeout: 5_000 });
      await expect(recoveredClip).toContainText(selectedRange);
      await expect(reopened.getByRole('button', { name: /手工合格/ })).toBeDisabled();
      await reopened.getByRole('button', { name: '返回数据管理', exact: true }).click();
      await expect(reopened.getByRole('button', { name: '录音核验', exact: true })).toBeVisible();
      expect([digest(original.wav), digest(prefix.manifest_path)]).toEqual(original.before);
      expect([digest(originalFactory.wav), digest(factory.manifest_path)]).toEqual(originalFactory.before);
      expect(archiveRows(database).map(row => row[0])).toEqual([completeOrder.sn]);
    });
  } finally {
    await plc.close();
  }
});

test('Electron 按配置顺序监听双 PLC 工位，竞争触发保留待确认', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(150_000);
  const first = await fakeStation();
  let second;
  try {
    second = await fakeStation();
    await withFixture(true, async (page, output, { root, database }) => {
      const { fallback, primary, secondary } = seedFactoryPortfolio(root, database, first.port, second.port);
      expect(Number(primary.id)).toBeGreaterThan(Number(fallback.id));
      await page.locator('.test-config-selector').getByRole('button', { name: '搜索', exact: true }).click();
      for (const config of [fallback, primary, secondary]) {
        await page.getByRole('checkbox', { name: new RegExp(config.name) }).check();
      }
      await page.getByRole('button', { name: `上移 ${primary.name}`, exact: true }).click();

      const readFactory = () => page.evaluate(() => window.backend.invoke('factory.status'));
      const readCapture = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
      const stationPhase = async plcId => (await readFactory()).stations.find(station => station.plc_id === plcId)?.phase;
      const status = page.getByRole('status', { name: 'PLC 工厂状态' });
      const stations = page.getByRole('list', { name: 'PLC 工位状态' });
      const start = page.getByRole('button', { name: '启动 PLC 监听', exact: true });
      const stop = page.getByRole('button', { name: '停止 PLC 监听', exact: true });
      const manualStart = page.getByRole('button', { name: /手动开始/ });
      const sn = page.getByPlaceholder('请输入条码');
      const model = page.getByPlaceholder('请输入产品型号');

      expect(first.readCount).toBe(0);
      expect(second.readCount).toBe(0);
      await start.click();
      await expect(status).toBeVisible();
      await expect(stations).toContainText('Loopback station A');
      await expect(stations).toContainText('Loopback station B');
      await expect.poll(readFactory).toMatchObject({
        can_start_manual: true, plc_active: false,
        config_ids: [primary.id, fallback.id, secondary.id],
        stations: [
          { plc_id: primary.plcId, config_id: primary.id, phase: 'ready' },
          { plc_id: secondary.plcId, config_id: secondary.id, phase: 'ready' },
        ],
      });
      const { arm_id: armId } = await readFactory();
      expect(armId).toMatch(/^[a-f0-9]{32}$/);
      expect(first.writes).toEqual([]);
      expect(second.writes).toEqual([]);

      const orderA = { sn: ' SN/STATION-A ', model: 'MODEL-A' };
      first.setBit(7, true);
      second.setBit(7, true);
      first.setText(4, 24, orderA.sn);
      first.setText(32, 24, orderA.model);
      first.setBit(0, true);
      await expect.poll(() => first.bit(0), { intervals: [25, 50, 100], timeout: 8_000 }).toBe(false);
      expect(first.writes).toEqual([{ kind: 'bit', address: 0, value: false }]);

      second.setText(4, 24, 'SN/B-REJECTED-WHILE-BUSY');
      second.setText(32, 24, 'MODEL-B-REJECTED');
      second.setBit(0, true);
      await expect.poll(() => stationPhase(secondary.plcId), { intervals: [25, 50, 100] }).toBe('waiting_low');
      expect(await readCapture()).toMatchObject({
        origin: 'plc', phase: 'capturing', config_id: primary.id, recorded_barcode: orderA.sn,
      });
      const refused = await page.evaluate(async config_id => {
        const factory = await window.backend.invoke('factory.status');
        if (!factory.plc_active) throw new Error('PLC 测试在手动启动复核前已结束');
        return window.backend.invokeManualCapture('test.start_manual', {
          config_id, workorder: { barcode: 'PW/MANUAL-WHILE-PLC-BUSY', product_model: 'REJECTED' },
        });
      }, primary.id);
      expect(refused).toMatchObject({ ok: false, error: { code: 'FACTORY_BUSY' } });
      await expect(sn).toHaveValue(orderA.sn);
      await expect(model).toHaveValue(orderA.model);
      await expect(sn).toBeDisabled();
      await expect(model).toBeDisabled();
      await expect(manualStart).toBeDisabled();
      expect(second.bit(0)).toBe(true);
      expect(second.bit(1)).toBe(false);
      expect(second.writes).toEqual([]);

      await expect.poll(() => first.bit(1), { timeout: 25_000 }).toBe(true);
      const recordedA = await verifyFactoryStationRecording(page, output, first, primary, orderA, armId);
      const heldReads = second.readCount;
      await expect.poll(() => second.readCount).toBeGreaterThan(heldReads + 4);
      expect(second.bit(0)).toBe(true);
      expect(second.bit(1)).toBe(false);
      expect(second.writes).toEqual([]);
      await expect.poll(readFactory).toMatchObject({
        arm_id: armId, workorder: orderA, can_start_manual: true, plc_active: false,
      });

      const firstWrites = [...first.writes];
      first.setBit(1, false);
      second.setBit(0, false);
      await expect.poll(() => stationPhase(secondary.plcId)).toBe('ready');
      first.dropConnections();
      await expect.poll(() => stationPhase(primary.plcId)).toBe('connecting');
      const orderB = { sn: 'SN/STATION-B-FRESH', model: 'MODEL-B-FRESH' };
      second.setText(4, 24, orderB.sn);
      second.setText(32, 24, orderB.model);
      second.setBit(0, true);
      await expect.poll(() => second.bit(0), { timeout: 8_000 }).toBe(false);
      expect(await stationPhase(primary.plcId)).toBe('connecting');
      await expect(sn).toHaveValue(orderB.sn);
      await expect(model).toHaveValue(orderB.model);
      await expect.poll(() => second.bit(1), { timeout: 25_000 }).toBe(true);
      const recordedB = await verifyFactoryStationRecording(page, output, second, secondary, orderB, armId);
      expect(first.writes).toEqual(firstWrites);
      expect(recordedB.audio_data_id).not.toBe(recordedA.audio_data_id);
      expect(recordedB.wav_path).not.toBe(recordedA.wav_path);
      expect(fs.readdirSync(output).filter(name => name.endsWith('.WAV'))).toHaveLength(2);
      await expect.poll(readFactory).toMatchObject({
        workorder: orderB,
        stations: [
          { plc_id: primary.plcId, last_result: { outcome: 'ok', audio_data_id: recordedA.audio_data_id } },
          { plc_id: secondary.plcId, last_result: { outcome: 'ok', audio_data_id: recordedB.audio_data_id } },
        ],
      });

      const archiveRoutes = () => archiveRows(database).map(row => {
        const config = JSON.parse(row[4]);
        return [...row.slice(0, 4), String(config.config_id), config.config_name, String(config.plc_id)];
      });
      const rows = archiveRoutes();
      expect(rows).toHaveLength(2);
      expect(rows).toEqual(expect.arrayContaining([
        [orderA.sn, orderA.model, 'OK', 'auto', primary.id, primary.name, primary.plcId],
        [orderB.sn, orderB.model, 'OK', 'auto', secondary.id, secondary.name, secondary.plcId],
      ]));

      const secondWrites = [...second.writes];
      second.setBit(1, false);
      await expect.poll(() => stationPhase(secondary.plcId)).toBe('ready');
      await expect.poll(readFactory).toMatchObject({ arm_id: armId, can_start_manual: true, plc_active: false });
      await expect(sn).toBeEditable();
      await expect(model).toBeEditable();
      const orderManual = { sn: 'PW/MANUAL-ARMED', model: 'MODEL-MANUAL' };
      await sn.fill(orderManual.sn);
      await model.fill(orderManual.model);
      await manualStart.click();
      await expect.poll(readCapture, { intervals: [25, 50, 100], timeout: 8_000 }).toMatchObject({
        origin: 'manual', phase: 'capturing', config_id: primary.id, recorded_barcode: orderManual.sn,
      });

      second.setText(4, 24, 'SN/B-DURING-MANUAL');
      second.setText(32, 24, 'MODEL-B-MANUAL-BUSY');
      second.setBit(0, true);
      await expect.poll(() => stationPhase(secondary.plcId), { intervals: [25, 50, 100] }).toBe('waiting_low');
      expect(await readCapture()).toMatchObject({ origin: 'manual', phase: 'capturing', config_id: primary.id });
      expect(await readFactory()).toMatchObject({
        arm_id: armId, can_start_manual: false, plc_active: false, job_id: null, workorder: null,
      });
      await expect(sn).toHaveValue(orderManual.sn);
      await expect(model).toHaveValue(orderManual.model);
      expect(second.bit(0)).toBe(true);
      expect(second.bit(1)).toBe(false);
      expect(second.writes).toEqual(secondWrites);
      expect(first.writes).toEqual(firstWrites);

      await expect.poll(readCapture, { timeout: 25_000 }).toMatchObject({ origin: 'manual', phase: 'record_committed' });
      const recordedManual = verifyCompleteRecording(await readCapture(), output, primary, orderManual, 'manual');
      expect(recordedManual.workorder_snapshot).toEqual({ ...orderManual, trigger_source: 'manual' });
      expect(new Set([recordedA.audio_data_id, recordedB.audio_data_id, recordedManual.audio_data_id]).size).toBe(3);
      expect(fs.readdirSync(output).filter(name => name.endsWith('.WAV'))).toHaveLength(3);
      await expect.poll(readFactory, { timeout: 25_000 }).toMatchObject({
        arm_id: armId, can_start_manual: true, can_disarm: true, plc_active: false, job_id: null, workorder: null,
      });
      const readsAfterManual = second.readCount;
      await expect.poll(() => second.readCount).toBeGreaterThan(readsAfterManual + 4);
      expect(second.bit(0)).toBe(true);
      expect(second.bit(1)).toBe(false);
      expect(second.writes).toEqual(secondWrites);
      expect(first.writes).toEqual(firstWrites);
      const finalRows = archiveRoutes();
      expect(finalRows).toHaveLength(3);
      expect(finalRows).toEqual(expect.arrayContaining([
        ...rows, [orderManual.sn, orderManual.model, 'OK', 'auto', primary.id, primary.name, primary.plcId],
      ]));
      await stop.click();
      await expect(status).toContainText('未监听');
    });
  } finally {
    await Promise.all([first.close(), second?.close()]);
  }
});

test('Electron Modbus 读数对齐录音，仪表迟迟不回复时仍可提前停止', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(120_000);
  const meter = await fakeModbusMeter();
  try {
    await withFixture(true, async (page, output) => {
      await configureCurrentMeter(page, { enabled: true, source: 'modbus_tcp', fields: [
        ['IP 地址', '127.0.0.1'], ['端口', String(meter.port)],
        ['单元 ID', '7'], ['寄存器地址', '123'],
        ['字节顺序', 'little', true],
        ['轮询间隔（毫秒）', '80'], ['超时（毫秒）', '15000'],
      ] });
      expect(meter.requests).toHaveLength(0);
      await page.getByRole('button', { name: '测试', exact: true }).click();
      await page.getByRole('checkbox', { name: /董源手动录音验收/ }).check();
      const start = page.getByRole('button', { name: /手动开始/ });
      await page.getByPlaceholder('请输入条码').fill('PW/METER');
      await start.click();
      const current = page.locator('figure[aria-label="电流趋势"]');
      await Promise.all([
        expect(current).toBeVisible({ timeout: 5_000 }),
        expect(page.getByLabel('实时响度读数', { exact: true })).toHaveText(/^[\d.,]+ sone$/, { timeout: 2_000 }),
      ]);
      await expect(page.getByRole('status', { name: '电流采样状态' })).toContainText('时间为估算值');
      await expect.poll(() => page.evaluate(async () => {
        const { job_id } = await window.backend.invoke('test.capture_status');
        const { revision } = await window.backend.invoke('test.live_preview', { job_id });
        if (!revision) return false;
        const unchanged = await window.backend.invoke('test.live_preview', { job_id, after: revision });
        return unchanged.phase === 'capturing' && unchanged.revision === revision && unchanged.snapshot === null
          && unchanged.current?.points.some(point => point.value !== null);
      }), { timeout: 1_000, intervals: [50, 100] }).toBe(true);
      await expect(page.getByText('录音已入库', { exact: true })).toBeVisible({ timeout: 15_000 });
      await expect(page.getByText('录音分析已完成', { exact: true })).toBeVisible();
      await expect(current).toBeVisible();
      const review = await page.evaluate(async () => {
        const saved = await window.backend.invoke('test.capture_status');
        const result = await window.backend.invoke('test.analysis_status', { job_id: saved.job_id });
        return { phase: saved.phase, frames: saved.durable_frames, current: result.current };
      });
      expect(review).toMatchObject({ phase: 'record_committed', frames: '144000',
        current: { phase: 'finished', unit: null, time_quality: 'estimated' } });
      expect(review.current.points.map(point => point.value)).toEqual(expect.arrayContaining([0, 10, null]));
      expect(review.current.points.every(point => point.time_sec >= 0 && point.time_sec < 3)).toBe(true);
      expect(meter.requests.length).toBeGreaterThan(6);
      expect(meter.requests.every(item => item.unit === 7 && item.functionCode === 4
        && item.address === 123 && item.count === 1)).toBe(true);
      expect(meter.problem).toBeNull();

      meter.holdReplies();
      await page.getByPlaceholder('请输入条码').fill('PW/METER-STOP');
      await start.click();
      await expect(page.getByRole('img', { name: /实时录音波形/ })).toBeVisible({ timeout: 5_000 });
      await expect.poll(() => meter.heldRequests, { timeout: 2_000 }).toBeGreaterThan(0);
      const stoppedAt = performance.now();
      await page.getByRole('button', { name: /停止测试/ }).click();
      await expect(page.getByText('部分录音已保存', { exact: true })).toBeVisible({ timeout: 6_000 });
      expect(performance.now() - stoppedAt).toBeLessThan(6_000);
      const stopped = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      expect(stopped.phase).toBe('partial');
      expect(stopped.partial_analysis).toBeUndefined();
      expect(Number(stopped.durable_frames)).toBeGreaterThan(0);
      expect(Number(stopped.durable_frames)).toBeLessThan(144000);
      const receipt = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
        request_id, verify_wav: true,
      }), stopped.request_id);
      expect(receipt).toMatchObject({ found: true, wav_verified: true, metadata_state: 'no_row', durable_frames: stopped.durable_frames });
      expect(fs.readdirSync(output).filter(name => name.endsWith('.WAV'))).toHaveLength(2);
    });
  } finally {
    await meter.close();
  }
});

test('Electron 视频预览显示连续画面，切页与切换用户释放视频轨', async () => {
  test.setTimeout(60_000);
  await withFixture(false, async page => {
    const preview = page.locator('.legacy-test-left .legacy-video');
    await expect(preview.getByRole('heading', { name: '视频预览' })).toBeVisible();
    const video = preview.getByLabel('摄像头画面', { exact: true });
    async function currentTrack() {
      await expect(video).toBeVisible();
      await expect.poll(() => video.evaluate(element => ({
        presenting: element.videoWidth > 0 && element.getVideoPlaybackQuality().totalVideoFrames > 1,
        kinds: element.srcObject?.getTracks().map(track => track.kind),
      })), { timeout: 8_000 }).toEqual({ presenting: true, kinds: ['video'] });
      return video.evaluate(element => {
        const [track] = element.srcObject.getVideoTracks();
        window.fixtureVideoTrack = track;
        return track.id;
      });
    }
    const initial = await currentTrack();
    const microphone = await page.evaluate(async () => {
      try {
        const stream = await navigator.mediaDevices.getUserMedia({ audio: true, video: false });
        stream.getTracks().forEach(track => track.stop());
        return 'unexpected audio';
      } catch (error) {
        return error.name;
      }
    });
    expect(microphone).toBe('NotAllowedError');

    await page.getByRole('button', { name: '配置', exact: true }).click();
    await expect(video).toHaveCount(0);
    await expect.poll(() => page.evaluate(() => window.fixtureVideoTrack.readyState)).toBe('ended');
    await page.getByRole('button', { name: '测试', exact: true }).click();
    expect(await currentTrack()).not.toBe(initial);

    await page.getByRole('button', { name: /用户/ }).click();
    await page.getByRole('button', { name: '切换用户', exact: true }).click();
    await expect(page.getByLabel('账号')).toBeVisible();
    await expect(video).toHaveCount(0);
    await expect.poll(() => page.evaluate(() => window.fixtureVideoTrack.readyState)).toBe('ended');
  });
});

test('Electron PLC 限值自动下发、明确拒绝及回执丢失核对', async () => {
  test.setTimeout(100_000);
  const plc = await fakeStation();
  try {
    plc.setBit(7, true);
    plc.setText(104, 24, 'OLD-MODEL');
    await withFixture(false, async (page, output) => {
      const config_id = '1';
      const rpc = (method, params = {}) => page.evaluate(({ method, params }) => window.backend.invokePlcSettings(method, params), { method, params });
      const status = request_id => rpc('plc.limit_status', request_id ? { config_id, request_id } : { config_id });
      const seenBytes = start => plc.writes.slice(start).map(write => write.byte);
      const expectedBytes = [130, 134, 138, 142, 146, 150, 154, 105];
      await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
      const saved = await rpc('plc.save_profile', { plc_id: null, revision: null, profile: {
        name: 'Limit loopback', ip: `127.0.0.1:${plc.port}`, rack: 0, slot: 1, db_number: 1,
        poll_interval_ms: 50, reconnect_interval_ms: 120,
        offsets: {
          start_signal_offset: '0.0', res_finish_signal_offset: '0.1', res_product_model_offset: '104',
          res_spl_limit_up_offset: '130', res_spl_limit_down_offset: '134',
          res_loudness_limit_up_offset: '138', res_loudness_limit_down_offset: '142',
          res_vibrate_limit_up_offset: '146', res_vibrate_limit_down_offset: '150', res_ai_score_limit_down_offset: '154',
        },
      } });
      expect(saved, JSON.stringify(saved)).toMatchObject({ ok: true, value: { plc_id: expect.stringMatching(/^[1-9]\d*$/) } });
      const plc_id = saved.value.plc_id;
      async function connect(connected = true) {
        const station = await rpc('plc.profile_status', { plc_id });
        const reply = await rpc('plc.set_link', { plc_id, revision: station.value.revision, connected });
        expect(reply, JSON.stringify(reply)).toMatchObject({ ok: true });
        if (connected) {
          await expect.poll(() => rpc('plc.link_status')).toMatchObject({ ok: true, value: { links: [{ plc_id, phase: 'connected' }] } });
        }
        await expect.poll(() => plc.activeConnections).toBe(connected ? 1 : 0);
      }
      await connect();
      expect(plc.writes).toEqual([]);
      expect(plc.readCount).toBe(0);
      await page.getByRole('button', { name: '配置', exact: true }).click();
      await page.locator('.item-list').getByRole('button').filter({ hasText: 'MODEL-A' }).click();
      const launch = page.getByRole('button', { name: 'PLC 绑定', exact: true });
      const dialog = page.getByRole('dialog', { name: 'PLC 绑定', exact: true });
      const limit = dialog.getByTestId('plc-limit-status');
      await launch.click();
      await dialog.getByLabel('PLC 配置').selectOption(plc_id);
      await expect(dialog.getByTestId('plc-limit-sync')).toBeDisabled();
      await dialog.getByRole('button', { name: '保存', exact: true }).click();
      await expect(dialog).toHaveCount(0);
      await expect.poll(() => status()).toMatchObject({ ok: true, value: { job: { plc_id, phase: 'published', acknowledged: 8 } } });
      expect(seenBytes(0)).toEqual(expectedBytes);
      expect(expectedBytes.slice(0, -1).map(byte => plc.memory.readFloatBE(byte))).toEqual([86.5, 0, 4, -1, -1, -1, -1]);
      expect(plc.text(104)).toBe('MODEL-A');
      expect(plc.connectionCount).toBe(1);

      const initialJobId = (await status()).value.job.request_id;
      const editMetric = next => page.evaluate(async ({ config_id, next }) => {
        const saved = await window.backend.invokeChannelMetrics('config.channel_metrics_status', { config_id });
        if (!saved.ok) throw new Error(saved.error.message);
        const channel = saved.value.channels.find(channel => channel.channel_index === 3);
        if (!channel) throw new Error('未找到物理通道 4 的指标版本');
        return window.backend.invokeChannelMetrics('config.update_channel_metrics', {
          config_id, revision: channel.revision, channel_index: 3, settings: { spl_upper_limit: next },
        });
      }, { config_id, next });
      const beforeEdit = plc.writes.length;
      const edited = await editMetric(91.25);
      expect(edited, JSON.stringify(edited)).toMatchObject({ ok: true, value: { changed: true } });
      await expect.poll(async () => {
        const job = (await status()).value.job;
        return job.request_id !== initialJobId && job.phase === 'published' && job.acknowledged === 8;
      }).toBe(true);
      expect(seenBytes(beforeEdit)).toEqual(expectedBytes);
      expect(plc.memory.readFloatBE(130)).toBe(91.25);
      expect(await editMetric(91.25)).toMatchObject({ ok: true, value: { changed: false } });
      expect(seenBytes(beforeEdit)).toEqual(expectedBytes);

      await launch.click();
      await expect(limit).toContainText('限值已下发');
      const first = plc.writes.length;
      plc.loseNextByteWriteAcknowledgement(138);
      await dialog.getByTestId('plc-limit-sync').click();
      await expect(limit).toContainText('限值下发结果待确认');
      await expect(limit).toContainText('已确认 2 项');
      await expect(limit).toContainText('res_loudness_limit_up_offset');
      const lost = (await status()).value.job;
      expect(lost).toMatchObject({ phase: 'uncertain', acknowledged: 2,
        confirmed_fields: ['res_spl_limit_up_offset', 'res_spl_limit_down_offset'] });
      expect(seenBytes(first)).toEqual([130, 134, 138]);
      await expect.poll(() => plc.connectionCount).toBe(2);
      await connect();
      const revision = (await rpc('config.plc_status', { config_id })).value.revision;
      expect((await rpc('plc.sync_limits', { config_id, revision, request_id: lost.request_id })).value.job).toEqual(lost);
      expect(seenBytes(first)).toEqual([130, 134, 138]);

      const second = plc.writes.length;
      plc.refuseNextByteWrite(134);
      const deniedId = '22'.repeat(16);
      expect(await rpc('plc.sync_limits', { config_id, revision, request_id: deniedId })).toMatchObject({ ok: true });
      await expect.poll(() => status(deniedId)).toMatchObject({ ok: true, value: { job: { phase: 'partial', acknowledged: 1 } } });
      expect(seenBytes(second)).toEqual([130]);
      await connect(false);
      const beforeRename = plc.writes.length;
      expect(await page.evaluate(() => window.backend.invoke('config.rename', { config_id: 1, config_name: 'MODEL-B' }))).toMatchObject({ changed: true });
      await expect.poll(() => status()).toMatchObject({ ok: true, value: { job: { phase: 'offline', acknowledged: 0 } } });
      expect(plc.text(104)).toBe('MODEL-A');
      await connect();
      expect(seenBytes(beforeRename)).toEqual([]);

      const staleId = '44'.repeat(16);
      expect(await rpc('plc.sync_limits', { config_id, revision, request_id: staleId })).toMatchObject({ ok: true });
      await expect.poll(() => status(staleId)).toMatchObject({ ok: true, value: { job: { phase: 'failed', error_code: 'STALE_CONFIG', acknowledged: 0 } } });
      expect(seenBytes(beforeRename)).toEqual([]);

      const beforeCapacity = plc.writes.length;
      const latest = (await rpc('config.plc_status', { config_id })).value.revision;
      plc.setText(104, 4, 'KEEP');
      const sizeId = '33'.repeat(16);
      expect(await rpc('plc.sync_limits', { config_id, revision: latest, request_id: sizeId })).toMatchObject({ ok: true });
      await expect.poll(() => status(sizeId)).toMatchObject({ ok: true, value: { job: { phase: 'failed', acknowledged: 0, detail: expect.stringContaining('容量不足') } } });
      expect(plc.text(104)).toBe('KEEP');
      expect(seenBytes(beforeCapacity)).toEqual([]);
      const noOffsets = await rpc('plc.save_profile', { plc_id: null, revision: null, profile: {
        name: 'No limit offsets', ip: `127.0.0.1:${plc.port}`, rack: 0, slot: 1, db_number: 2,
        poll_interval_ms: 50, reconnect_interval_ms: 120, offsets: {},
      } });
      expect(noOffsets).toMatchObject({ ok: true });
      expect(await rpc('config.update_plc', { config_id, revision: (await rpc('config.plc_status', { config_id })).value.revision,
        plc_id: noOffsets.value.plc_id })).toMatchObject({ ok: true, value: { changed: true } });
      await expect.poll(() => status()).toMatchObject({ ok: true, value: { job: { plc_id: noOffsets.value.plc_id,
        phase: 'no_offsets', acknowledged: 0 } } });
      expect(seenBytes(beforeCapacity)).toEqual([]);
      expect(plc.writes.every(write => write.kind === 'bytes')).toBe(true);
      expect([plc.bit(0), plc.bit(1), plc.bit(7)]).toEqual([false, false, true]);
      expect(plc.problem).toBeNull();
      expect(fs.existsSync(output)).toBe(false);
    }, 'plc-limits');
  } finally {
    await plc.close();
  }
});

test('Electron 工艺 PLC 独立保存、读 REAL、切换配置和登录恢复', async () => {
  test.setTimeout(100_000);
  const initial = await fakeStation();
  let replacement;
  try {
    replacement = await fakeStation();
    initial.memory.writeFloatBE(1.234567, 136);
    initial.memory.writeFloatBE(-2.75, 140);
    replacement.memory.writeFloatBE(0, 136);
    replacement.memory.writeFloatBE(9.5, 140);
    await withFixture(false, async (page, output, { relaunch }) => {
      const state = target => target.evaluate(() => window.backend.invokePlcSettings('plc.process_status'));
      const settings = target => target.evaluate(() => window.backend.invokePlcSettings('plc.process_settings'));
      await expect(page.getByTestId('process-plc-topbar')).toContainText('工艺：未连接');
      await page.getByRole('button', { name: '硬件', exact: true }).click();
      const open = page.getByTestId('process-plc-open');
      const dialog = page.getByRole('dialog', { name: '工艺 PLC', exact: true });
      const field = name => dialog.locator(`[name="${name}"]`);
      const show = async () => {
        if (!(await dialog.isVisible())) await open.click();
        await expect(field('process_ip')).toBeVisible();
      };
      await show();
      const original = await settings(page);
      expect(original).toMatchObject({ ok: true, value: { settings: { process_ip: '' } } });
      const refused = await page.evaluate(({ port, revision }) => window.backend.invokePlcSettings('plc.process_save', {
        revision,
        settings: { process_ip: `127.0.0.1:${port}`, process_db_number: '1',
          process_reconnect_interval_ms: '200', offsets: { load_cw_scan_offset: '136.7' } },
      }), { port: initial.port, revision: original.value.revision });
      expect(refused).toMatchObject({ ok: false, error: { code: 'INVALID_ARGUMENT' } });
      expect((await settings(page)).value.revision).toBe(original.value.revision);
      expect(initial.connectionCount).toBe(0);

      await field('process_ip').fill(`127.0.0.1:${initial.port}`);
      await field('process_db_number').fill('1');
      await field('process_reconnect_interval_ms').fill('200');
      await field('load_cw_scan_offset').fill('136.0');
      await field('noload_pause_offset').fill('140');
      await dialog.getByRole('button', { name: '保存工艺 PLC' }).click();
      let saved;
      await expect.poll(async () => {
        saved = await settings(page);
        return saved.ok && saved.value.settings.process_ip;
      }).toBe(`127.0.0.1:${initial.port}`);
      await show();
      await dialog.getByRole('button', { name: '连接工艺 PLC' }).click();
      await expect(page.getByTestId('process-plc-topbar')).toContainText('工艺：已连接', { timeout: 10_000 });
      expect(initial.activeConnections).toBe(1);
      await dialog.getByRole('button', { name: '读取当前数据' }).click();
      const values = page.getByTestId('process-plc-values');
      await expect(values).toContainText('1.235');
      await expect(values).toContainText('-2.75');
      expect(initial.readCount).toBeGreaterThanOrEqual(3);
      expect(initial.writes).toEqual([]);

      await field('process_ip').fill(`127.0.0.1:${replacement.port}`);
      await dialog.getByRole('button', { name: '保存工艺 PLC' }).click();
      await expect.poll(() => initial.activeConnections).toBe(0);
      await expect.poll(() => replacement.activeConnections).toBe(1);
      await expect.poll(() => state(page)).toMatchObject({ ok: true, value: { phase: 'connected' } });
      const stale = await page.evaluate(revision => window.backend.invokePlcSettings('plc.process_set_link', {
        revision, connected: true,
      }), saved.value.revision);
      expect(stale).toMatchObject({ ok: false, error: { code: 'STALE_PROCESS_PLC' } });
      await show();
      await dialog.getByRole('button', { name: '读取当前数据' }).click();
      await expect(values).toContainText('9.5');
      await expect(values).toContainText(/\b0(?:\.0+)?\b/);
      await expect(values).not.toContainText('1.235');
      expect(replacement.writes).toEqual([]);
      const earlierConnections = replacement.connectionCount;
      replacement.dropConnections();
      await expect.poll(() => replacement.connectionCount, { timeout: 10_000 }).toBeGreaterThan(earlierConnections);
      await expect.poll(() => state(page)).toMatchObject({ ok: true, value: { phase: 'connected' } });
      await dialog.getByRole('button', { name: '断开工艺 PLC' }).click();
      await expect(page.getByTestId('process-plc-topbar')).toContainText('工艺：未连接');
      await expect.poll(() => replacement.activeConnections).toBe(0);

      const reopened = await relaunch();
      await expect(reopened.getByTestId('process-plc-topbar')).toContainText('工艺：已连接', { timeout: 10_000 });
      await reopened.getByRole('button', { name: /用户/ }).click();
      await reopened.getByRole('button', { name: '切换用户', exact: true }).click();
      await expect.poll(() => replacement.activeConnections).toBe(0);
      await reopened.getByLabel('权限').selectOption('操作员');
      await reopened.getByLabel('账号').fill('fixture_operator');
      await reopened.getByLabel('密码').fill('fixture-password');
      await reopened.getByRole('button', { name: '登 录' }).click();
      await expect(reopened.getByTestId('process-plc-topbar')).toContainText('工艺：已连接', { timeout: 10_000 });
      expect(await settings(reopened)).toMatchObject({ ok: false, error: { code: 'FORBIDDEN' } });
      expect(initial.writes).toEqual([]);
      expect(replacement.writes).toEqual([]);
      expect(initial.problem).toBeNull();
      expect(replacement.problem).toBeNull();
      expect(fs.existsSync(output)).toBe(false);
    });
  } finally {
    await replacement?.close();
    await initial.close();
  }
});

test('Electron PLC 限值 ACK 未决时工厂监听有序交接', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源生产配置验收');
  test.setTimeout(90_000);
  const plc = await fakeStation();
  try {
    await withFixture(true, async (page, output, { database }) => {
      const rpc = (method, params = {}) => page.evaluate(({ method, params }) => window.backend.invokePlcSettings(method, params), { method, params });
      const factory = (method, params = {}) => page.evaluate(({ method, params }) => window.backend.invokeFactory(method, params), { method, params });
      await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
      const configs = await page.evaluate(() => window.backend.invoke('config.list'));
      expect(configs.configs).toHaveLength(1);
      const [config] = configs.configs;
      const config_id = config.config_id_exact;
      const renamed = await page.evaluate(config_id => window.backend.invoke('config.rename', {
        config_id, config_name: 'MODEL-HANDOFF',
      }), config.config_id);
      expect(renamed).toMatchObject({ changed: true });

      const profile = {
        name: 'Limit handoff', ip: `127.0.0.1:${plc.port}`, rack: 0, slot: 1, db_number: 1,
        poll_interval_ms: 50, reconnect_interval_ms: 120,
        offsets: {
          start_signal_offset: '0.0', res_finish_signal_offset: '0.1', res_result_offset: '0.2',
          sn_code_offset: '4', product_model_offset: '32', res_error_code_offset: '60',
          res_sn_code_offset: '72', res_product_model_offset: '104',
          res_spl_limit_up_offset: '130', res_spl_limit_down_offset: '134',
        },
      };
      const saved = await rpc('plc.save_profile', { plc_id: null, revision: null, profile });
      expect(saved).toMatchObject({ ok: true, value: { plc_id: expect.stringMatching(/^[1-9]\d*$/) } });
      const { plc_id } = saved.value;
      const binding = await rpc('config.plc_status', { config_id });
      expect(binding).toMatchObject({ ok: true });
      expect(await rpc('config.update_plc', { config_id, revision: binding.value.revision, plc_id })).toMatchObject({ ok: true, value: { changed: true } });
      // Saving the binding while offline may queue an automatic attempt. Settle
      // it before connecting so only the explicit request reaches the socket.
      await expect.poll(() => rpc('plc.limit_status', { config_id })).toMatchObject({
        ok: true, value: { job: { phase: 'offline', acknowledged: 0 } },
      });
      const station = await rpc('plc.profile_status', { plc_id });
      expect(station).toMatchObject({ ok: true });
      expect(await rpc('plc.set_link', { plc_id, revision: station.value.revision, connected: true })).toMatchObject({ ok: true });
      await expect.poll(() => rpc('plc.link_status')).toMatchObject({ ok: true, value: { links: [{ plc_id, phase: 'connected' }] } });
      expect([plc.connectionCount, plc.activeConnections, plc.readCount]).toEqual([1, 1, 0]);
      expect(plc.writes).toEqual([]);

      plc.setBit(0, true); // The factory must observe a low before any test.
      plc.setBit(7, true); // Neighbor sentinel in the shared handshake byte.
      plc.setText(104, 24, 'KEEP-MODEL');
      plc.memory.writeFloatBE(17.5, 134);
      const current = await rpc('config.plc_status', { config_id });
      expect(current).toMatchObject({ ok: true });
      const request_id = 'ab'.repeat(16);
      const readLimit = () => rpc('plc.limit_status', { config_id, request_id });
      const held = plc.holdNextByteWriteAcknowledgement(130);
      let arm_id;
      try {
        expect(await rpc('plc.sync_limits', { config_id, revision: current.value.revision, request_id })).toMatchObject({ ok: true, value: { job: { request_id } } });
        await expect.poll(() => held.received, { intervals: [10, 25, 50] }).toBe(true);
        const readsBeforeArm = plc.readCount;
        expect(plc.writes).toEqual([{ kind: 'bytes', byte: 130, length: 4 }]);

        // A new profile identity still conflicts if it targets the same
        // physical PLC and DB. The adjacent DB can be saved independently.
        const { blocked, deleteBlocked, independent, armed, pending } = await page.evaluate(async ({ profile, config_id, request_id }) => {
          const saveAlias = (name, db_number) => window.backend.invokePlcSettings('plc.save_profile', {
            plc_id: null, revision: null, profile: { ...profile, name, db_number },
          });
          const blocked = await saveAlias('Same busy DB', 1);
          const deleteBlocked = await window.backend.invokeConfigDeletion('config.delete', {
            config_id, confirmation: 'pending-limits-probe',
          });
          const independent = await saveAlias('Other DB', 2);
          const armed = await window.backend.invokeFactory('factory.arm', { config_id });
          const pending = await window.backend.invokePlcSettings('plc.limit_status', { config_id, request_id });
          return { blocked, deleteBlocked, independent, armed, pending };
        }, { profile, config_id, request_id });
        expect(blocked).toMatchObject({ ok: false, error: { code: 'PLC_LIMIT_BUSY' } });
        expect(deleteBlocked).toMatchObject({ ok: false, error: { code: 'PLC_LIMIT_BUSY' } });
        expect(independent).toMatchObject({ ok: true, value: { plc_id: expect.stringMatching(/^[1-9]\d*$/) } });
        expect(independent.value.plc_id).not.toBe(plc_id);
        expect(armed).toMatchObject({ ok: true, value: { arm_id: expect.any(String), config_id, plc_id, phase: 'connecting', job_id: null } });
        arm_id = armed.value.arm_id;
        expect(pending).toMatchObject({ ok: true, value: { job: { request_id, phase: 'writing', acknowledged: 0 } } });
        // Observe several handoff poll intervals while the original socket
        // still owns an unconfirmed write. No other client may start polling.
        await new Promise(resolve => setTimeout(resolve, 40));
        expect([plc.connectionCount, plc.activeConnections, plc.readCount]).toEqual([1, 1, readsBeforeArm]);
        expect(held.release()).toBe(true);
      } finally {
        held.release();
      }

      await expect.poll(readLimit).toMatchObject({
        ok: true, value: { job: { request_id, phase: 'partial', acknowledged: 1 } },
      });
      await expect.poll(() => factory('factory.status')).toMatchObject({
        ok: true, value: { arm_id, plc_id, phase: 'waiting_low', job_id: null },
      });
      await expect.poll(() => [plc.connectionCount, plc.activeConnections]).toEqual([2, 1]);
      expect(plc.writes).toEqual([{ kind: 'bytes', byte: 130, length: 4 }]);
      expect(plc.memory.readFloatBE(134)).toBe(17.5);
      expect(plc.text(104)).toBe('KEEP-MODEL');
      expect([plc.bit(0), plc.bit(1), plc.bit(7)]).toEqual([true, false, true]);

      plc.setBit(0, false);
      await expect.poll(() => factory('factory.status')).toMatchObject({ ok: true, value: { phase: 'ready', job_id: null } });
      expect(await factory('factory.disarm', { arm_id })).toMatchObject({ ok: true });
      await expect.poll(() => factory('factory.status')).toMatchObject({ ok: true, value: { phase: 'idle' } });
      expect(plc.writes).toEqual([{ kind: 'bytes', byte: 130, length: 4 }]);
      expect(plc.problem).toBeNull();
      expect(archiveRows(database)).toEqual([]);
      expect(fs.existsSync(output)).toBe(false);

      await expect.poll(() => rpc('plc.link_status')).toMatchObject({ ok: true, value: { links: [{ plc_id, phase: 'connected' }] } });
      const limitId = 'cd'.repeat(16);
      const stress = plc.holdNextByteWriteAcknowledgement(130);
      const order = { sn: 'PW/LIMIT-HOLD/RECORD', model: 'MODEL-HANDOFF' };
      let started;
      try {
        const revision = (await rpc('config.plc_status', { config_id })).value.revision;
        expect(await rpc('plc.sync_limits', { config_id, revision, request_id: limitId })).toMatchObject({ ok: true });
        await expect.poll(() => stress.received, { intervals: [10, 25, 50] }).toBe(true);
        started = await page.evaluate(({ config_id, order }) => window.backend.invoke('test.start_manual', {
          config_id, workorder: { barcode: order.sn, product_model: order.model },
        }), { config_id, order });
        await expect.poll(() => page.evaluate(() => window.backend.invoke('test.capture_status')), {
          timeout: 1400, intervals: [10, 25, 50],
        }).toMatchObject({ job_id: started.job_id, phase: 'capturing' });
        expect(await rpc('plc.limit_status', { config_id, request_id: limitId })).toMatchObject({ ok: true, value: { job: { phase: 'writing' } } });
        expect(stress.release()).toBe(true);
      } finally {
        stress.release();
      }
      await expect.poll(() => rpc('plc.limit_status', { config_id, request_id: limitId })).toMatchObject({
        ok: true, value: { job: { phase: 'partial', acknowledged: 1, confirmed_fields: ['res_spl_limit_up_offset'] } },
      });
      let captured;
      await expect.poll(async () => {
        captured = await page.evaluate(() => window.backend.invoke('test.capture_status'));
        return captured;
      }, { timeout: 14_000 }).toMatchObject({ job_id: started.job_id, phase: 'record_committed' });
      verifyCompleteRecording(captured, output, { id: config_id, name: 'MODEL-HANDOFF', plcId: plc_id }, order, 'manual');
      expect(plc.writes).toEqual([{ kind: 'bytes', byte: 130, length: 4 }, { kind: 'bytes', byte: 130, length: 4 }]);
    });
  } finally {
    await plc.close();
  }
});

function seedDongyuanAi(root, database) {
  const packageDir = path.join(root, 'synthetic AI package');
  const script = path.join(packageDir, 'verify_audio.py');
  fs.mkdirSync(packageDir);
  fs.writeFileSync(script, String.raw`
import argparse
import hashlib
import json
import os
import struct
import sys
import time
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("--fixture-mode", choices=["oneshot", "resident"], required=True)
parser.add_argument("--request", type=Path)
parser.add_argument("--response", type=Path)
parser.add_argument("--artifacts-dir", type=Path)
args = parser.parse_args()
assert Path.cwd().resolve() == Path(__file__).resolve().parent

def analyze(request, artifacts, sequence):
    is_oneshot = args.fixture_mode == "oneshot"
    token = "standalone" if is_oneshot else "persistent"
    assert request["protocol_version"] == 1
    assert request["toolchain_id"] == "pw-ai-" + args.fixture_mode
    assert request["params"] == {"fixture_token": token, "decision_threshold": 0.8}
    workorder = request["context"]["workorder"]
    is_factory = workorder["sn"] in {"PW/AI-YIELD-A", "PW/AI-YIELD-B"}
    assert workorder["trigger_source"] == ("plc" if is_factory else "manual")
    assert workorder["model"] == "PW AI synthetic"
    long_window = workorder["sn"] == "PW/AI-LONG-WINDOW"
    record_frames = 1152000 if long_window else 144000
    allowed = {"PW/AI-ONESHOT", "PW/AI-YIELD-B", "PW/AI-REVIEW", "PW/AI-LONG-WINDOW"} if is_oneshot else {"PW/AI-RESIDENT", "PW/AI-TIMEOUT", "PW/AI-YIELD-A", "PW/AI-REVIEW-NEXT"}
    assert workorder["sn"] in allowed
    [segment] = request["segments"]
    assert segment["channels"] == [0, 1]
    assert segment["source_channels"] == [0, 5]
    assert segment["channel_map"] == [
        {"logical_channel": 0, "source_channel": 0}, {"logical_channel": 1, "source_channel": 5}
    ]
    window = request["window_info"]
    rerun = window["window_overridden"]
    first, end = window["start_frame"], window["end_frame"]
    assert segment["sample_rate"] == 48000
    if rerun:
        assert is_oneshot and workorder["sn"] == "PW/AI-REVIEW"
        assert (first, end) in {(24001, 90005), (36001, 80003), (12001, 84009)}
        offset = first // 48
        duration = (end + 47) // 48 - offset
        assert (window["final_window_offset_ms"], window["final_window_duration_ms"], segment["duration_ms"]) == (offset, duration, duration)
    elif long_window:
        assert (first, end, segment["duration_ms"], window["final_window_offset_ms"]) == (12000, 1068000, 22000, 250)
    else:
        assert (first, end, segment["duration_ms"]) == (0, 144000, 3000)
    wav = Path(segment["audio_path"]).read_bytes()
    assert wav[:4] == b"RIFF" and wav[8:12] == b"WAVE"
    assert struct.unpack_from("<I", wav, 4)[0] == len(wav) - 8
    assert struct.unpack_from("<HHIIHH", wav, 20) == (3, 2, 48000, 384000, 8, 32)
    assert wav[38:42] == b"fact" and struct.unpack_from("<I", wav, 46)[0] == record_frames
    assert wav[50:54] == b"data"
    payload = wav[58:]
    assert struct.unpack_from("<I", wav, 54)[0] == len(payload) == record_frames * 8
    witness = {
        "pid": os.getpid(), "sequence": sequence, "mode": args.fixture_mode,
        "barcode": workorder["sn"], "request_id": request["request_id"],
        "run_id": request["test_run_id"], "audio_data_id": segment["segment_id"],
        "frames": record_frames, "source_channels": segment["source_channels"], "params": request["params"],
        "payload_sha256": hashlib.sha256(payload).hexdigest(), "wav_sha256": hashlib.sha256(wav).hexdigest(),
    }
    if rerun:
        witness["window"] = window
    (artifacts / "synthetic-witness.json").write_text(json.dumps(witness), encoding="utf-8")
    if workorder["sn"] in {"PW/AI-TIMEOUT", "PW/AI-YIELD-A"} or (rerun and first == 12001):
        time.sleep(20)
    if rerun and first == 36001:
        return {"protocol_version": 2, "request_id": request["request_id"]}
    return {
        "protocol_version": 1, "request_id": request["request_id"],
        "ai_result": {
            "ai_label": "PASS" if is_oneshot and not rerun else "NG",
            "score": 0.42 if rerun else 0.92 if is_oneshot else 0.71,
            "summary": "fixture " + token, "extra": witness,
            "artifacts": [{"type": "fixture", "relative_path": "synthetic-witness.json"}],
        },
    }

if args.fixture_mode == "oneshot":
    with args.request.open(encoding="utf-8") as source:
        result = analyze(json.load(source), args.artifacts_dir, 1)
    with args.response.open("x", encoding="utf-8") as target:
        json.dump(result, target)
else:
    for sequence, line in enumerate(sys.stdin, start=1):
        message = json.loads(line)
        assert message["message_type"] == "analyze"
        assert message["request_id"] == message["request"]["request_id"]
        result = analyze(message["request"], Path(message["artifacts_dir"]), sequence)
        print(json.dumps({"message_type": "result", "request_id": message["request_id"], "response": result}), flush=True)
`, 'utf8');
  const fixture = spawnSync('python', ['-c', String.raw`
import json, sqlite3, subprocess, sys
from contextlib import closing
from pathlib import Path

root, database, script = (Path(value).resolve() for value in sys.argv[1:4])
assert root.name.startswith("jingchen-playwright-")
assert database == root / "dongyuan" / "sqlite" / "fixture.db"
assert script.parent == root / "synthetic AI package"
with closing(sqlite3.connect(database.as_uri() + "?mode=rw", uri=True)) as db, db:
    db.execute("PRAGMA foreign_keys=ON")
    [(config_id, name)] = db.execute("SELECT config_id, config_name FROM test_config_table").fetchall()
    assert name == "董源手动录音验收"
    for table in ("audio_data_table", "ai_execution_table", "ai_toolchain_table", "test_config_ai_binding_table"):
        assert db.execute("SELECT count(*) FROM " + table).fetchone() == (0,)
    # The standard hardware fixture enables a Leq and an FFT golden limit.
    # Disable both for this case so only the synthetic AI decides the result.
    db.execute("""UPDATE channel_config_table SET spl_average_upper_enabled=0, fft_band_limits='[]',
               fft_golden_mode='off', oct_show_golden_overlay=0 WHERE config_id=?""", (config_id,))
    db.execute("""INSERT INTO test_config_ai_binding_table
                (config_id,enabled,params_json,updated_time)
                VALUES (?,0,'{"fixture_token":"binding only"}',datetime('now','+8 hours'))""", (config_id,))
    for mode, token in (("oneshot", "standalone"), ("resident", "persistent")):
        command = subprocess.list2cmdline([str(Path(sys.executable).resolve()), "-u",
                                           str(script), "--fixture-mode", mode])
        db.execute("""INSERT INTO ai_toolchain_table
                    (toolchain_id,display_name,version,entrypoint,package_dir,protocol_version,execution_mode,
                     default_timeout_ms,params_json,enabled,description,created_time,updated_time)
                    VALUES (?,?, 'fixture-v1',?,?,1,?,10000,?,1,'',datetime('now','+8 hours'),datetime('now','+8 hours'))""",
                   ("pw-ai-" + mode, "Playwright " + mode, command, str(script.parent), mode + "_process",
                    json.dumps({"fixture_token": token, "decision_threshold": 0.8})))
`, root, database, script], { encoding: 'utf8', windowsHide: true });
  expect(fixture.status, fixture.stderr || fixture.error?.message).toBe(0);
}

function readDongyuanAiReceipts(database) {
  const rows = spawnSync('python', ['-c', String.raw`
import json, sqlite3, sys
from pathlib import Path
with sqlite3.connect(Path(sys.argv[1]).resolve().as_uri() + "?mode=ro", uri=True) as db:
    db.row_factory = sqlite3.Row
    print(json.dumps([dict(row) for row in db.execute("""SELECT request_id, test_run_id, CAST(config_id AS TEXT) AS config_id,
         toolchain_id, module_status, is_current_effective, ai_label, score, raw_response_json,
         protocol_version, final_window_duration_ms, extra_json, artifacts_dir FROM ai_execution_table""")]))
`, database], { encoding: 'utf8', windowsHide: true });
  expect(rows.status, rows.stderr || rows.error?.message).toBe(0);
  return JSON.parse(rows.stdout);
}

test('Electron 安装随包 AI 程序后完成董源录音并核对摘要', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(120_000);
  await withFixture(true, async (page, output, { app, root, database, installation }) => {
    const id = 'pw-portable-ai';
    const source = path.join(root, '模型 程序');
    const entry = path.join(source, '推理 脚本.py');
    const model = path.join(source, '模型', '权重 数据.json');
    const archive = path.join(root, 'portable-ai.dy');
    const damaged = path.join(root, 'damaged-ai.dy');
    const managed = path.join(installation, 'data', 'ai_toolchains');
    const goto = name => page.getByRole('button', { name, exact: true }).click();
    const python = (code, ...args) => {
      const result = spawnSync('python', ['-X', 'utf8', '-c', code, ...args], {
        cwd: path.join(desktop, '..'), encoding: 'utf8', windowsHide: true,
      });
      expect(result.status, result.stderr || result.error?.message).toBe(0);
      return result.stdout.trim();
    };
    fs.mkdirSync(path.dirname(model), { recursive: true });
    fs.writeFileSync(model, '{"score":0.97}\n');
    fs.writeFileSync(entry, String.raw`
import argparse, hashlib, json
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("--model", type=Path, required=True)
parser.add_argument("--request", type=Path, required=True)
parser.add_argument("--response", type=Path, required=True)
parser.add_argument("--artifacts-dir", type=Path, required=True)
options = parser.parse_args()
assert Path(__file__).resolve().parent == Path.cwd().resolve()
assert options.model.resolve() == (Path.cwd() / "模型" / "权重 数据.json").resolve()
score = json.loads(options.model.read_text(encoding="utf-8"))["score"]
request = json.loads(options.request.read_text(encoding="utf-8"))
assert request["toolchain_id"] == "pw-portable-ai"
assert request["params"] == {"decision_threshold": 0.8}
assert request["context"]["workorder"]["sn"] == "PW/AI-PORTABLE"
assert request["window_info"]["end_frame"] == 144000
[segment] = request["segments"]
assert segment["channels"] == [0, 1] and segment["source_channels"] == [0, 5]
payload = Path(segment["audio_path"]).read_bytes()
witness = {"wav_sha256": hashlib.sha256(payload).hexdigest(), "cwd": str(Path.cwd())}
(options.artifacts_dir / "portable-witness.json").write_text(json.dumps(witness), encoding="utf-8")
options.response.write_text(json.dumps({
    "protocol_version": 1, "request_id": request["request_id"],
    "ai_result": {"ai_label": "PASS", "score": score, "summary": "portable fixture",
                  "artifacts": [{"type": "fixture", "relative_path": "portable-witness.json"}]},
}), encoding="utf-8")
`, 'utf8');
    const command = JSON.parse(python(String.raw`
import json, sqlite3, subprocess, sys
from pathlib import Path
root, db_path, entry, model = (Path(arg).resolve() for arg in sys.argv[1:])
assert root.name.startswith("jingchen-playwright-") and db_path == root / "dongyuan/sqlite/fixture.db"
with sqlite3.connect(db_path.as_uri() + "?mode=rw", uri=True) as db:
    assert db.execute("SELECT count(*) FROM ai_toolchain_table").fetchone() == (0,)
    db.execute("""UPDATE channel_config_table SET spl_average_upper_enabled=0, fft_band_limits='[]',
               fft_golden_mode='off', oct_show_golden_overlay=0""")
print(json.dumps(subprocess.list2cmdline([sys.executable, "-u", str(entry), "--model=" + str(model)])))
`, root, database, entry, model));
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const { choices: [selected] } = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    const config = { id: selected.config_id, name: selected.config_name };
    const registry = () => page.evaluate(toolchain_id => window.backend.invokeAiRegistry('ai.toolchain_status', { toolchain_id }), id);

    await goto('AI管理');
    await page.getByRole('button', { name: '新建', exact: true }).click();
    const editor = page.getByTestId('ai-toolchain-editor');
    await editor.getByText('工具链标识', { exact: true }).click();
    for (const [field, value] of Object.entries({
      toolchain_id: id, display_name: '随包程序夹具', version: '1',
      entrypoint: command, default_timeout_ms: '8000', decision_threshold: '0.8', params_json: '{}',
    })) {
      await editor.locator(`[name="${field}"]`).fill(value);
    }
    await app.evaluate(({ dialog }, packageDir) => {
      dialog.showOpenDialog = async (_window, options) => {
        if (!options.properties.includes('openDirectory')) throw new Error('Expected a directory picker');
        return { canceled: false, filePaths: [packageDir] };
      };
    }, source);
    await editor.getByRole('button', { name: '浏览' }).click();
    await expect(editor.locator('[name="package_dir"]')).toHaveValue(source);
    await editor.locator('[name="execution_mode"]').selectOption('oneshot_process');
    await editor.locator('[name="enabled"]').check();
    await page.getByRole('button', { name: '保存', exact: true }).click();
    await expect(page.getByText('AI 工具链已保存。')).toBeVisible();
    expect(await registry()).toMatchObject({ ok: true, value: { toolchain: { package_dir: source, entrypoint: command } } });
    expect(JSON.parse((await registry()).value.toolchain.params_json)).toEqual({ decision_threshold: 0.8 });

    await goto('配置');
    await page.getByRole('button', { name: new RegExp(config.name) }).click();
    await page.getByTestId('config-ai-open').click();
    const binding = page.getByRole('dialog', { name: 'AI 绑定' });
    await binding.getByLabel('启用 AI 分析', { exact: true }).check();
    await binding.locator('select[name="toolchain_id"]').selectOption(id);
    await binding.getByRole('button', { name: '保存 AI 绑定' }).click();
    await expect(binding).toHaveCount(0);
    await app.evaluate(({ dialog }, filePath) => {
      dialog.showSaveDialog = async () => ({ canceled: false, filePath });
    }, archive);
    await page.getByRole('button', { name: '导出配置', exact: true }).click();
    const exporter = page.getByRole('dialog', { name: '导出配置包' });
    await exporter.getByRole('checkbox', { name: '包含 AI 工具链' }).check();
    await exporter.getByRole('checkbox', { name: '包含 AI 程序' }).check();
    await exporter.getByRole('button', { name: '选择保存位置' }).click();
    await expect(page.getByText('配置包已导出。')).toBeVisible();
    python(String.raw`
import shutil, struct, sys, zipfile
from pathlib import Path
sys.path.insert(0, str(Path("rust-backend/tests").resolve()))
from config_package_legacy_fixture import services
root, archive, damaged = (Path(arg).resolve() for arg in sys.argv[1:])
db, _, ai, packages = services(root / "legacy-inspection.db", root / "legacy-golden")
try:
    preview = packages.inspect_package(str(archive))
    assert preview.contents["ai_toolchain"] and preview.contents["ai_package"]
    assert preview.ai_toolchain_id == "pw-portable-ai"
finally:
    ai.shutdown()
    db.close()
shutil.copyfile(archive, damaged)
with zipfile.ZipFile(archive) as bundle:
    assert bundle.testzip() is None
    assert sorted(name for name in bundle.namelist() if name.startswith("ai/package/")) == sorted([
        "ai/package/推理 脚本.py", "ai/package/模型/权重 数据.json"
    ])
    header = bundle.getinfo("ai/package/推理 脚本.py").header_offset
with damaged.open("r+b") as file:
    file.seek(header + 26)
    name, extra = struct.unpack("<HH", file.read(4))
    offset = header + 30 + name + extra
    file.seek(offset)
    byte = file.read(1)
    file.seek(offset)
    file.write(bytes([byte[0] ^ 255]))
`, root, archive, damaged);

    async function selectArchive(file) {
      await app.evaluate(({ dialog }, selectedFile) => {
        dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [selectedFile] });
      }, file);
      await page.getByRole('button', { name: '导入配置', exact: true }).click();
      const modal = page.getByRole('dialog', { name: '导入配置包' });
      await modal.getByRole('button', { name: '选择 .dy 文件' }).click();
      await expect(modal).toContainText(path.basename(file));
      await expect(modal).toContainText('2 个文件');
      await modal.getByRole('radio', { name: '覆盖已有配置' }).check();
      return modal;
    }

    let modal = await selectArchive(damaged);
    await expect(modal.getByRole('radio', { name: '使用本地 AI 工具链' })).toBeChecked();
    await modal.getByRole('radio', { name: '覆盖本地 AI 工具链' }).check();
    await modal.getByRole('button', { name: '确认导入' }).click();
    await expect(modal).toContainText('无法读取配置包');
    expect(await registry()).toMatchObject({ ok: true, value: { toolchain: { package_dir: source, entrypoint: command } } });
    expect(fs.readdirSync(managed)).toEqual([]);
    await modal.getByRole('button', { name: '取消', exact: true }).click();

    await goto('AI管理');
    await page.getByRole('button', { name: /随包程序夹具/ }).click();
    await expect(editor.locator('[name="entrypoint"]')).toHaveValue(command);
    await page.getByRole('button', { name: '删除', exact: true }).click();
    const deletion = page.getByRole('dialog', { name: '删除 AI 工具链' });
    await expect(deletion).toContainText('已关联 1 个配置');
    await deletion.getByRole('button', { name: '确认删除' }).click();
    await expect(page.getByText('已删除工具链并解除相关配置的 AI 绑定。')).toBeVisible();
    expect(await registry()).toMatchObject({ ok: false, error: { code: 'AI_TOOLCHAIN_NOT_FOUND' } });
    const previousPath = path.join(root, '已搬移源程序');
    expect(fs.realpathSync(source)).toBe(path.join(fs.realpathSync(root), path.basename(source)));
    expect(path.dirname(previousPath)).toBe(root);
    fs.renameSync(source, previousPath);

    await goto('配置');
    modal = await selectArchive(archive);
    await expect(modal.getByRole('radio', { name: '安装随包 AI 工具链' })).toBeChecked();
    await modal.getByRole('button', { name: '确认导入' }).click();
    await expect(page.getByText(/已安装随包 AI 工具链/)).toBeVisible();
    const installed = await registry();
    expect(installed).toMatchObject({ ok: true, value: { linked_count: 1, toolchain: { enabled: true } } });
    const installedDir = installed.value.toolchain.package_dir;
    expect(path.dirname(installedDir)).toBe(managed);
    expect(installed.value.toolchain.entrypoint).toContain(path.join(installedDir, path.basename(entry)));
    expect(installed.value.toolchain.entrypoint).toContain(path.join(installedDir, '模型', path.basename(model)));
    expect(installed.value.toolchain.entrypoint).not.toContain(source);
    expect(fs.readFileSync(path.join(installedDir, path.basename(entry)))).toEqual(fs.readFileSync(path.join(previousPath, path.basename(entry))));
    expect(fs.readFileSync(path.join(installedDir, '模型', path.basename(model)))).toEqual(fs.readFileSync(path.join(previousPath, '模型', path.basename(model))));
    expect(readDongyuanAiReceipts(database)).toEqual([]);

    const order = { sn: 'PW/AI-PORTABLE', model: 'PW AI synthetic' };
    await goto('测试');
    await page.getByRole('checkbox', { name: new RegExp(config.name) }).check();
    await page.getByPlaceholder('请输入条码').fill(order.sn);
    await page.getByPlaceholder('请输入产品型号').fill(order.model);
    await page.getByRole('button', { name: /手动开始/ }).click();
    let saved;
    await expect.poll(async () => {
      saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      return saved;
    }, { timeout: 15000 }).toMatchObject({ phase: 'record_committed', recorded_barcode: order.sn });
    const manifest = verifyCompleteRecording(saved, output, config, order, 'manual');
    expect(manifest.frozen_ai_tool).toMatchObject({ toolchain_id: id, timeout_ms: 8000 });
    await expect(page.getByTestId('recording-ai-status')).toContainText('AI 分析完成 · PASS', { timeout: 20000 });
    const [audit] = readDongyuanAiReceipts(database);
    expect(audit).toMatchObject({ test_run_id: manifest.run_id, module_status: 'success', toolchain_id: id, score: 0.97 });
    const witness = JSON.parse(fs.readFileSync(path.join(audit.artifacts_dir, 'portable-witness.json'), 'utf8'));
    expect(witness).toEqual({
      cwd: installedDir,
      wav_sha256: createHash('sha256').update(fs.readFileSync(manifest.wav_path)).digest('hex'),
    });
    const receipt = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', { request_id, verify_wav: true }), saved.request_id);
    expect(receipt).toMatchObject({ found: true, wav_verified: true, metadata_state: 'committed_present', durable_frames: '144000' });
  });
});

test('Electron 董源长声学窗完成限值与 AI 自动判定', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(150_000);
  await withFixture(true, async (page, output, { root, database, installation }) => {
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    seedDongyuanAi(root, database);
    const golden = path.join(installation, 'data', 'golden_samples', 'config_1', 'long-reference.wav');
    fs.mkdirSync(path.dirname(golden), { recursive: true });
    const goldenPcm = monoPcm16Wav(48000, 1056000);
    for (let frame = 0; frame < 1056000; frame++) {
      goldenPcm.writeInt16LE(Math.round(4000 * Math.sin(2 * Math.PI * (frame % 48) / 48)), 44 + frame * 2);
    }
    fs.writeFileSync(golden, goldenPcm, { flag: 'wx' });
    const goldenDigest = createHash('sha256').update(goldenPcm).digest('hex');
    const edit = spawnSync('python', ['-c', [
      'import json, sqlite3, sys',
      'from pathlib import Path',
      'db, golden = (Path(value).resolve() for value in sys.argv[1:])',
      'assert db.parent.parent.parent.name.startswith("jingchen-playwright-")',
      'assert golden.is_file() and golden.is_relative_to(db.parent.parent / "application" / "data" / "golden_samples")',
      'with sqlite3.connect(db.as_uri() + "?mode=rw", uri=True) as conn:',
      '    assert conn.execute("UPDATE test_config_table SET record_duration=24, analysis_duration=22, analysis_window_offset_ms=250").rowcount == 1',
      '    assert conn.execute("UPDATE test_config_ai_binding_table SET enabled=1, toolchain_id=?", ("pw-ai-oneshot",)).rowcount == 1',
      '    fft_limit = json.dumps([{"kind":"upper","points":[{"freq":950,"limit":200},{"freq":1050,"limit":200}]}])',
      '    assert conn.execute("""UPDATE channel_config_table SET spl_weighting=\'A\', spl_average_upper_enabled=1, spl_average_upper_limit=200,',
      '        fft_band_limits=?, fft_golden_mode=\'absolute\', fft_show_golden_overlay=1, golden_sample_path=?,',
      '        golden_sample_label=\'22 second reference\', golden_sample_source_channel=0, golden_sample_start_sample=0,',
      '        golden_sample_start_ms=0, golden_sample_num_samples=1056000, golden_sample_duration_ms=22000,',
      '        golden_sample_sample_rate=48000 WHERE channel_index=0""", (fft_limit, str(golden))).rowcount == 1',
    ].join('\n'), database, golden], { encoding: 'utf8', windowsHide: true });
    expect(edit.status, edit.stderr || edit.error?.message).toBe(0);
    const { choices: [choice] } = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    const config = { id: choice.config_id, name: choice.config_name, recordSeconds: 24 };
    const order = { sn: 'PW/AI-LONG-WINDOW', model: 'PW AI synthetic' };
    await page.getByRole('checkbox', { name: config.name }).check();
    await page.getByPlaceholder('请输入条码').fill(order.sn);
    await page.getByPlaceholder('请输入产品型号').fill(order.model);
    await page.getByRole('button', { name: /手动开始/ }).click();

    let saved;
    await expect.poll(async () => { saved = await page.evaluate(() => window.backend.invoke('test.capture_status')); return saved; },
      { timeout: 40_000 }).toMatchObject({ phase: 'record_committed', recorded_barcode: order.sn });
    const manifest = verifyCompleteRecording(saved, output, config, order, 'manual');
    const dashboard = page.locator('.legacy-dashboard');
    await expect(dashboard.getByText('录音分析已完成', { exact: true })).toBeVisible({ timeout: 60_000 });
    await expect(dashboard.getByText('自动合格（OK）', { exact: true })).toBeVisible();
    await expect(dashboard.getByTestId('recording-ai-status')).toContainText('PASS');
    const view = await page.evaluate(job_id => window.backend.invoke('test.analysis_status', { job_id }), saved.job_id);
    expect(view.result).toMatchObject({ start_frame: 12000, end_frame: 1068000, judgment: {
      status: 'ok', checks: expect.arrayContaining([
        expect.objectContaining({ source_channel: 0, metric: 'spl_average', status: 'ok' }),
        expect.objectContaining({ source_channel: 0, metric: 'fft', status: 'ok' }),
        expect.objectContaining({ source_channel: null, metric: 'ai', status: 'ok' }),
      ]),
    } });
    expect(view.result.channels.find(lane => lane.source_channel === 0).fft)
      .toMatchObject({ golden_mode: 'absolute', golden_levels_db: expect.any(Array) });
    const exportScope = { job_id: saved.job_id, audio_data_id: saved.audio_data_id, source_channel: 0, metric: 'fft' };
    const full = await page.evaluate(params => window.backend.invokeSpectrumCsv('test.analysis_spectrum_csv', params), exportScope);
    expect(full.ok, JSON.stringify(full.error)).toBe(true);
    const native = full.value.csv.trim().split('\r\n');
    expect(native[0]).toBe('frequency_hz,level_db,golden_level_db,lower_limit_db,upper_limit_db,failed');
    expect(native.length).toBeGreaterThan(1024);
    expect(Number(native[1].split(',')[0])).toBe(0);
    const activeBand = native.slice(1).map(row => row.split(',')).find(row => Number(row[0]) > 960 && Number(row[0]) < 1040);
    expect(activeBand[2]).not.toBe('');
    expect(Number(activeBand[4])).toBeCloseTo(Number(activeBand[2]) + 200, 10);
    expect(activeBand[5]).toBe('0');
    const mismatched = await page.evaluate(params => window.backend.invokeSpectrumCsv('test.analysis_spectrum_csv', {
      ...params, audio_data_id: 'other-audio',
    }), exportScope);
    expect(mismatched).toMatchObject({ ok: false, error: { code: 'CAPTURE_NOT_FOUND' } });
    const [receipt] = readDongyuanAiReceipts(database);
    expect(receipt).toMatchObject({ test_run_id: manifest.run_id, toolchain_id: 'pw-ai-oneshot',
      module_status: 'success', is_current_effective: 1, ai_label: 'PASS', final_window_duration_ms: 22000 });
    const request = JSON.parse(fs.readFileSync(path.join(path.dirname(receipt.artifacts_dir), 'request.json'), 'utf8'));
    expect(request.window_info).toMatchObject({ window_overridden: false, start_frame: 12000,
      end_frame: 1068000, final_window_offset_ms: 250, final_window_duration_ms: 22000 });
    expect(archiveRows(database)).toEqual([expect.arrayContaining([order.sn, order.model, 'OK', 'auto'])]);
    expect(createHash('sha256').update(fs.readFileSync(golden)).digest('hex')).toBe(goldenDigest);
  });
});

test('Electron 董源框选复核重跑冻结 AI 并为下一次录音让位', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(180_000);
  await withFixture(true, async (page, output, { root, installation, database }) => {
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    seedDongyuanAi(root, database);
    const { choices: [choice] } = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    const config = { id: choice.config_id, name: choice.config_name };
    const go = name => page.getByRole('button', { name, exact: true }).click();
    const status = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
    const dashboard = page.locator('.legacy-dashboard');
    const aiReview = dashboard.getByTestId('record-review-ai-status');
    const runAi = dashboard.getByTestId('record-review-run-ai');
    const sha = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');

    async function bind(toolchain) {
      await go('配置');
      await page.getByRole('button', { name: new RegExp(config.name) }).click();
      await page.getByTestId('config-ai-open').click();
      const dialog = page.getByRole('dialog', { name: 'AI 绑定', exact: true });
      await dialog.getByLabel('启用 AI 分析', { exact: true }).check();
      await dialog.locator('select[name="toolchain_id"]').selectOption(toolchain);
      await dialog.getByRole('button', { name: '保存 AI 绑定', exact: true }).click();
      await expect(dialog).toHaveCount(0);
      await go('测试');
    }

    async function start(order) {
      await page.getByRole('checkbox', { name: config.name }).check();
      await page.getByPlaceholder('请输入条码').fill(order.sn);
      await page.getByPlaceholder('请输入产品型号').fill(order.model);
      await page.getByRole('button', { name: /手动开始/ }).click();
    }

    async function complete(order) {
      let saved;
      await expect.poll(async () => { saved = await status(); return saved; }, { timeout: 15_000 })
        .toMatchObject({ phase: 'record_committed', recorded_barcode: order.sn });
      const manifest = verifyCompleteRecording(saved, output, config, order, 'manual');
      await expect(dashboard.getByText('录音分析已完成', { exact: true })).toBeVisible({ timeout: 20_000 });
      return { saved, manifest };
    }

    async function select(startFrame, endFrame) {
      await dashboard.getByLabel('起始帧', { exact: true }).fill(String(startFrame));
      await dashboard.getByLabel('结束帧（不含）', { exact: true }).fill(String(endFrame));
      const range = `起始帧 ${startFrame} · 结束帧 ${endFrame}（不含）`;
      await expect(dashboard.getByRole('status', { name: 'WAV 选区' })).toHaveText(range);
      return range;
    }

    await bind('pw-ai-oneshot');
    const order = { sn: 'PW/AI-REVIEW', model: 'PW AI synthetic' };
    await start(order);
    const original = await complete(order);
    const originalWave = path.join(output, path.basename(original.manifest.wav_path));
    const originalDigests = [sha(originalWave), sha(original.saved.manifest_path)];
    const originalRows = archiveRows(database);
    expect(originalRows).toEqual([expect.arrayContaining([order.sn, order.model, 'OK', 'auto'])]);
    const [productionReceipt] = readDongyuanAiReceipts(database);
    expect(productionReceipt).toMatchObject({ module_status: 'success', ai_label: 'PASS', is_current_effective: 1 });

    await bind('pw-ai-resident');
    await dashboard.getByRole('button', { name: '框选分析', exact: true }).click();
    await expect(dashboard.getByText('录音框选分析已完成', { exact: true })).toBeVisible({ timeout: 15_000 });
    await expect(runAi).toBeEnabled();
    expect(readDongyuanAiReceipts(database)).toEqual([productionReceipt]);
    const range = await select(24001, 90005);
    await dashboard.getByRole('button', { name: '重新分析选区', exact: true }).click();
    await expect(dashboard.getByRole('status', { name: '本次分析帧区间' })).toContainText(range, { timeout: 15_000 });
    expect(readDongyuanAiReceipts(database)).toEqual([productionReceipt]);
    await runAi.click();
    await expect(aiReview).toContainText('NG', { timeout: 20_000 });
    await expect(aiReview).toContainText('24001');
    await expect(aiReview).toContainText('90005');
    await expect(aiReview).toContainText('旧工具链可能按整毫秒边界分析');
    await expect(dashboard).toContainText('临时综合判定');
    const receipts = readDongyuanAiReceipts(database);
    expect(receipts).toHaveLength(2);
    expect(receipts).toContainEqual({ ...productionReceipt, is_current_effective: 0 });
    const review = receipts.find(row => row.request_id !== productionReceipt.request_id);
    expect(review).toMatchObject({
      test_run_id: original.manifest.run_id, toolchain_id: 'pw-ai-oneshot', module_status: 'success',
      ai_label: 'NG', score: 0.42, is_current_effective: 1, final_window_duration_ms: 1376,
    });
    const request = JSON.parse(fs.readFileSync(path.join(path.dirname(review.artifacts_dir), 'request.json'), 'utf8'));
    expect(request.window_info).toMatchObject({
      window_overridden: true, start_frame: 24001, end_frame: 90005,
      final_window_offset_ms: 500, final_window_duration_ms: 1376,
    });
    expect(request.segments[0]).toMatchObject({ audio_path: original.manifest.wav_path, source_channels: [0, 5] });
    expect(archiveRows(database)).toEqual(originalRows);
    expect([sha(originalWave), sha(original.saved.manifest_path)]).toEqual(originalDigests);

    await select(36001, 80003);
    await runAi.click();
    await expect(aiReview).toContainText(/回执无效|返回无效/, { timeout: 20_000 });
    const failed = readDongyuanAiReceipts(database);
    expect(failed).toHaveLength(3);
    expect(failed).toContainEqual(expect.objectContaining({ module_status: 'protocol_error', is_current_effective: 0 }));
    expect(failed.every(row => row.is_current_effective === 0)).toBe(true);
    expect(archiveRows(database)).toEqual(originalRows);

    const runs = path.join(installation, 'data', 'ai_runs');
    const before = new Set(fs.readdirSync(runs));
    await select(12001, 84009);
    await runAi.click();
    await expect.poll(() => {
      const newRun = fs.readdirSync(runs).find(name => !before.has(name));
      return !!newRun && fs.existsSync(path.join(runs, newRun, 'artifacts', 'synthetic-witness.json'));
    }, { timeout: 7_000 }).toBe(true);
    const next = { sn: 'PW/AI-REVIEW-NEXT', model: order.model };
    await start(next);
    await expect.poll(status, { timeout: 5_000 }).toMatchObject({ phase: 'capturing', recorded_barcode: next.sn });
    const later = await complete(next);
    await expect(aiReview).toHaveCount(0);
    const finalReceipts = readDongyuanAiReceipts(database);
    expect(finalReceipts.filter(row => row.test_run_id === original.manifest.run_id)).toEqual(failed);
    expect(finalReceipts.find(row => row.test_run_id === later.manifest.run_id)).toMatchObject({
      toolchain_id: 'pw-ai-resident', module_status: 'success', ai_label: 'NG', is_current_effective: 1,
    });
    expect(archiveRows(database)).toEqual(expect.arrayContaining(originalRows));
    expect([sha(originalWave), sha(original.saved.manifest_path)]).toEqual(originalDigests);
  });
});

test('Electron 董源录音执行本机 AI 并在超时后保留原录音', async () => {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(120_000);
  await withFixture(true, async (page, output, { root, database }) => {
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    seedDongyuanAi(root, database);
    const { choices } = await page.evaluate(() => window.backend.invoke('test.config_choices'));
    expect(choices).toHaveLength(1);
    const config = { id: choices[0].config_id, name: '董源手动录音验收' };
    expect(choices).toEqual([{ config_id: config.id, config_name: config.name }]);

    async function bind(mode, timeout = null) {
      const id = 'pw-ai-' + mode;
      await page.getByRole('button', { name: '配置', exact: true }).click();
      await page.getByRole('button', { name: /董源手动录音验收/ }).click();
      await page.getByTestId('config-ai-open').click();
      const dialog = page.getByRole('dialog', { name: 'AI 绑定', exact: true });
      await dialog.getByLabel('启用 AI 分析', { exact: true }).check();
      await dialog.locator('select[name="toolchain_id"]').selectOption(id);
      await dialog.locator('input[name="timeout_ms"]').fill(timeout === null ? '' : String(timeout));
      await dialog.getByRole('button', { name: '保存 AI 绑定', exact: true }).click();
      await expect(dialog).toHaveCount(0);
      const reply = await page.evaluate(config_id => window.backend.invokeAiBinding('config.ai_status', { config_id }), config.id);
      expect(reply).toMatchObject({ ok: true, value: { enabled: true, toolchain_id: id, timeout_ms: timeout } });
    }

    async function capture({ name, mode, status, label, check, timeout = 10000 }) {
      const order = { sn: 'PW/AI-' + name, model: 'PW AI synthetic' };
      await page.getByRole('button', { name: '测试', exact: true }).click();
      await page.getByRole('checkbox', { name: /董源手动录音验收/ }).check();
      await page.getByPlaceholder('请输入条码').fill(order.sn);
      await page.getByPlaceholder('请输入产品型号').fill(order.model);
      await page.getByRole('button', { name: /手动开始/ }).click();
      let saved;
      await expect.poll(async () => {
        saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
        return saved;
      }, { timeout: 15_000 }).toMatchObject({ phase: 'record_committed', recorded_barcode: order.sn });
      const manifest = verifyCompleteRecording(saved, output, config, order, 'manual');
      expect(manifest).toMatchObject({
        judgment_ai_required: true,
        frozen_ai_tool: { toolchain_id: 'pw-ai-' + mode, revision: expect.stringMatching(/^[0-9a-f]{64}$/), timeout_ms: timeout },
      });
      const wavPath = path.join(output, path.basename(manifest.wav_path));
      const wavDigest = createHash('sha256').update(fs.readFileSync(wavPath)).digest('hex');
      const ai = page.getByTestId('recording-ai-status');
      await expect(ai).toContainText(status === 'success' ? 'AI 分析完成 · ' + label : 'AI 分析超时', { timeout: 20_000 });
      let analysis;
      await expect.poll(async () => {
        analysis = await page.evaluate(async job_id => {
          const data = await window.backend.invoke('test.analysis_status', { job_id });
          return { phase: data.phase, ai: data.ai, judgment: data.result?.judgment, saveError: data.judgment_save_error };
        }, saved.job_id);
        return analysis.phase;
      }).toBe('complete');
      expect(analysis).toMatchObject({
        phase: 'complete', ai: { module_status: status, ai_label: label },
        judgment: { status: check, checks: [{ metric: 'ai', status: check }] },
      });
      expect(analysis.saveError).toBeUndefined();
      const receipt = await page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
        request_id, verify_wav: true,
      }), saved.request_id);
      expect(receipt).toMatchObject({ found: true, wav_verified: true, metadata_state: 'committed_present', durable_frames: '144000' });
      expect(createHash('sha256').update(fs.readFileSync(wavPath)).digest('hex')).toBe(wavDigest);
      return { order, manifest, wavPath, wavDigest };
    }

    await bind('oneshot');
    const oneshot = await capture({ name: 'ONESHOT', mode: 'oneshot', status: 'success', label: 'PASS', check: 'ok' });
    await bind('resident');
    const resident = await capture({ name: 'RESIDENT', mode: 'resident', status: 'success', label: 'NG', check: 'ng' });
    await bind('resident', 2500);
    const timedOut = await capture({ name: 'TIMEOUT', mode: 'resident', status: 'timeout', label: null, check: 'unavailable', timeout: 2500 });
    expect(timedOut.manifest.frozen_ai_tool.revision).toBe(resident.manifest.frozen_ai_tool.revision);

    const rows = archiveRows(database).map(row => row.slice(0, 4));
    expect(rows).toHaveLength(3);
    expect(rows).toEqual(expect.arrayContaining([
      [oneshot.order.sn, oneshot.order.model, 'OK', 'auto'],
      [resident.order.sn, resident.order.model, 'NG', 'auto'],
      [timedOut.order.sn, timedOut.order.model, null, null],
    ]));
    const audit = readDongyuanAiReceipts(database);
    expect(audit).toHaveLength(3);
    const witness = [oneshot, resident, timedOut].map((capture, index) => {
      const row = audit.find(item => item.test_run_id === capture.manifest.run_id);
      const failed = index === 2;
      expect(row).toMatchObject({
        request_id: expect.stringMatching(/^[0-9a-f]{32}$/), config_id: config.id,
        toolchain_id: capture.manifest.frozen_ai_tool.toolchain_id,
        module_status: failed ? 'timeout' : 'success', is_current_effective: failed ? 0 : 1,
        ai_label: ['PASS', 'NG', null][index], score: [0.92, 0.71, null][index],
        protocol_version: 1, final_window_duration_ms: 3000, artifacts_dir: expect.any(String),
      });
      expect(row.raw_response_json === null).toBe(failed);
      const evidence = JSON.parse(fs.readFileSync(path.join(row.artifacts_dir, 'synthetic-witness.json'), 'utf8'));
      expect(evidence).toMatchObject({
        barcode: capture.order.sn, request_id: row.request_id, run_id: capture.manifest.run_id,
        audio_data_id: capture.manifest.audio_data_id, frames: 144000, source_channels: [0, 5],
        payload_sha256: Buffer.from(capture.manifest.payload_digest.sha256).toString('hex'),
        wav_sha256: capture.wavDigest, params: { fixture_token: index === 0 ? 'standalone' : 'persistent', decision_threshold: 0.8 },
      });
      if (!failed) expect(JSON.parse(row.extra_json)).toEqual(evidence);
      expect(createHash('sha256').update(fs.readFileSync(capture.wavPath)).digest('hex')).toBe(capture.wavDigest);
      return evidence;
    });
    expect(witness.map(item => item.sequence)).toEqual([1, 1, 2]);
    expect(witness[2].pid).toBe(witness[1].pid);
    expect(fs.readdirSync(output).filter(name => name.endsWith('.WAV'))).toHaveLength(3);
  });
});

async function verifyFactoryAiHandoff(acousticUnavailable) {
  test.skip(process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1', '需要显式启用董源实机录音');
  test.setTimeout(110_000);
  const first = await fakeStation();
  let second;
  try {
    second = await fakeStation();
    await withFixture(true, async (page, output, { root, database }) => {
      await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
      seedDongyuanAi(root, database);
      const { primary, secondary } = seedFactoryPortfolio(root, database, first.port, second.port);
      const ai = (method, params) => page.evaluate(({ method, params }) => window.backend.invokeAiBinding(method, params), { method, params });
      const factory = (method, params = {}) => page.evaluate(({ method, params }) => window.backend.invokeFactory(method, params), { method, params });
      const recording = () => page.evaluate(() => window.backend.invoke('test.capture_status'));
      for (const [route, mode, timeout_ms] of [[primary, 'resident', 30_000], [secondary, 'oneshot', null]]) {
        const status = await ai('config.ai_status', { config_id: route.id });
        expect(status).toMatchObject({ ok: true });
        const saved = await ai('config.update_ai', { config_id: route.id, revision: status.value.revision,
          enabled: true, toolchain_id: 'pw-ai-' + mode, timeout_ms });
        expect(saved, JSON.stringify(saved)).toMatchObject({ ok: true, value: { enabled: true, changed: true } });
      }
      const scoreMapping = spawnSync('python', ['-c', String.raw`
import sqlite3, sys
from pathlib import Path
root, database = map(lambda value: Path(value).resolve(), sys.argv[1:3])
assert root.name.startswith("jingchen-playwright-") and database == root / "dongyuan" / "sqlite" / "fixture.db"
with sqlite3.connect(database.as_uri() + "?mode=rw", uri=True) as db:
    assert db.execute("""UPDATE plc_field_offset_table
        SET res_ai_score_offset='136', res_score_offset='148' WHERE plc_id=?""", (int(sys.argv[3]),)).rowcount == 1
    if sys.argv[5] == "true":
        assert db.execute("""UPDATE channel_config_table SET spl_upper_enabled=1, spl_upper_limit=140
            WHERE config_id=? AND channel_index=5""", (int(sys.argv[4]),)).rowcount == 1
`, root, database, secondary.plcId, primary.id, String(acousticUnavailable)], { encoding: 'utf8', windowsHide: true });
      expect(scoreMapping.status, scoreMapping.stderr || scoreMapping.error?.message).toBe(0);
      const start = await factory('factory.arm', { config_ids: [primary.id, secondary.id] });
      expect(start, JSON.stringify(start)).toMatchObject({ ok: true, value: { arm_id: expect.any(String) } });
      const { arm_id } = start.value;
      await expect.poll(() => factory('factory.status')).toMatchObject({ ok: true, value: { stations: [
        { plc_id: primary.plcId, phase: 'ready' }, { plc_id: secondary.plcId, phase: 'ready' },
      ] } });

      const orderA = { sn: 'PW/AI-YIELD-A', model: 'PW AI synthetic' };
      const orderB = { sn: 'PW/AI-YIELD-B', model: 'PW AI synthetic' };
      function offer(plc, order) {
        plc.setText(4, 24, order.sn);
        plc.setText(32, 24, order.model);
        plc.setBit(7, true);
        plc.setBit(0, true);
      }
      offer(first, orderA);
      let savedA;
      await expect.poll(async () => { savedA = await recording(); return savedA; }, { timeout: 14_000 })
        .toMatchObject({ phase: 'record_committed', recorded_barcode: orderA.sn, admitted: true });
      const manifestA = verifyCompleteRecording(savedA, output, primary, orderA, 'plc');
      const runs = path.join(root, 'dongyuan', 'application', 'data', 'ai_runs');
      await expect.poll(() => fs.existsSync(runs) && fs.readdirSync(runs).some(name =>
        fs.existsSync(path.join(runs, name, 'artifacts', 'synthetic-witness.json')))).toBe(true);
      if (acousticUnavailable) {
        await expect.poll(() => factory('factory.status')).toMatchObject({ ok: true, value: {
          plc_active: false, stations: [
            expect.objectContaining({ last_result: expect.objectContaining({ error_code: '2' }) }),
            expect.objectContaining({ plc_id: secondary.plcId, phase: 'ready' }),
          ],
        } });
        const previous = await page.evaluate(job_id => window.backend.invoke('test.analysis_status', { job_id }), savedA.job_id);
        expect(previous.ai).toMatchObject({ module_status: 'running' });
      } else {
        await expect.poll(() => factory('factory.status')).toMatchObject({ ok: true, value: { config_id: primary.id, phase: 'reviewing' } });
        expect(first.bit(1)).toBe(false);
      }

      offer(second, orderB);
      let savedB;
      await expect.poll(async () => { savedB = await recording(); return savedB; }, { timeout: 14_000 })
        .toMatchObject({ phase: 'record_committed', recorded_barcode: orderB.sn, admitted: true });
      expect(first.bit(1)).toBe(true);
      expect(first.bit(2)).toBe(false);
      expect(first.text(60)).toBe('2');
      const firstFinish = first.writeTrace.find(write => write.kind === 'bit' && write.address === 1 && write.value);
      const secondReset = second.writeTrace.find(write => write.kind === 'bit' && write.address === 0 && !write.value);
      expect(firstFinish.sequence).toBeLessThan(secondReset.sequence);
      await expect.poll(() => second.bit(1)).toBe(true);
      const manifestB = await verifyFactoryStationRecording(page, output, second, secondary, orderB, arm_id);
      expect(second.memory.readFloatBE(136)).toBeCloseTo(0.92, 5);
      const analyzed = await page.evaluate(job_id => window.backend.invoke('test.analysis_status', { job_id }), savedB.job_id);
      const stftScore = analyzed.result.channels.find(channel => channel.source_channel === 0)?.stft_score?.summary_score;
      expect(stftScore).toEqual(expect.any(Number));
      expect(second.memory.readFloatBE(148)).toBe(Math.fround(stftScore));
      await expect.poll(() => factory('factory.status')).toMatchObject({ ok: true, value: { can_disarm: true } });
      const receipts = readDongyuanAiReceipts(database);
      if (acousticUnavailable) {
        expect(receipts).toHaveLength(1);
        const pending = fs.readdirSync(runs).map(name => path.join(runs, name, 'pending-receipt.json'))
          .find(filename => fs.existsSync(filename));
        expect(pending).toBeDefined();
      } else {
        expect(receipts).toHaveLength(2);
        expect(receipts.find(row => row.test_run_id === manifestA.run_id)).toMatchObject({ module_status: 'cancelled', is_current_effective: 0, ai_label: null });
      }
      expect(receipts.find(row => row.test_run_id === manifestB.run_id)).toMatchObject({ module_status: 'success', is_current_effective: 1, score: 0.92 });
      expect(archiveRows(database).map(row => row.slice(0, 4))).toEqual(expect.arrayContaining([
        [orderA.sn, orderA.model, null, null], [orderB.sn, orderB.model, 'OK', 'auto'],
      ]));
      expect(first.problem).toBeNull();
      expect(await factory('factory.disarm', { arm_id })).toMatchObject({ ok: true });
      await expect.poll(() => factory('factory.status')).toMatchObject({ ok: true, value: { phase: 'idle' } });
    });
  } finally {
    await Promise.all([first.close(), second?.close()]);
  }
}

test('Electron 另一工位触发时 AI 让位并保留两份董源录音', () => verifyFactoryAiHandoff(false));
test('Electron 声学缺测结果已发布且 AI 仍在执行时接纳下一工位', () => verifyFactoryAiHandoff(true));
