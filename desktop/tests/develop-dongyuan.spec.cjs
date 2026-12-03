// Opt-in end-to-end recording using the isolated WASAPI fixture prepared by
// scripts/verify_develop_dongyuan_recording.py. Chromium media is simulated.
const { test, expect, _electron: electron } = require('@playwright/test');
const fs = require('node:fs');
const path = require('node:path');
const { createHash } = require('node:crypto');
const { spawnSync } = require('node:child_process');
const { standbyStation } = require('./develop-s7-standby-fixture.cjs');

const preparedFixture = process.env.JINGCHEN_DEVELOP_WASAPI_FIXTURE;
const desktop = path.dirname(__dirname);
const backend = process.env.JINGCHEN_DEVELOP_TEST_BACKEND || path.resolve(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');

test.skip(process.platform !== 'win32' || !preparedFixture, 'requires an isolated real Dongyuan WASAPI fixture');

async function selectProductionConfigs(page, ids) {
  const navigation = page.getByRole('navigation', { name: '主导航' });
  await navigation.getByRole('button', { name: '配置', exact: true }).click();
  await page.getByRole('button', { name: '选择使用配置', exact: true }).click();
  const chooser = page.getByRole('dialog', { name: '配置选择', exact: true });
  const selectedIds = await chooser.locator('.production-config-choice.selected [data-config-id]').evaluateAll(rows =>
    rows.map(row => row.getAttribute('data-config-id')));
  for (const id of selectedIds) {
    await chooser.locator(`[data-config-id="${id}"]`).getByRole('checkbox').uncheck();
  }
  for (const id of ids) await chooser.locator(`[data-config-id="${id}"]`).getByRole('checkbox').check();
  await chooser.getByRole('button', { name: '确定', exact: true }).click();
  await expect(chooser).toHaveCount(0);
  await navigation.getByRole('button', { name: '测试', exact: true }).click();
  await expect(page.getByRole('searchbox', { name: '搜索配置名称' })).toHaveCount(0);
}

async function openManualWorkorder(page) {
  const barcode = page.getByLabel('条码 SN', { exact: true });
  if (!await barcode.isVisible()) await page.getByText('手动工单输入', { exact: true }).click();
  return barcode;
}

function bindLoopbackFixtures(database, configs, stations) {
  const update = `
import sqlite3, sys
from contextlib import closing
database, left, right, port_left, port_right = sys.argv[1:]
with closing(sqlite3.connect(database)) as db, db:
    db.execute("PRAGMA foreign_keys=ON")
    for slot, (config, port) in enumerate(zip((left, right), (port_left, port_right)), 1):
        port = int(port)
        assert 1024 <= port <= 65535
        plc_id = db.execute("""INSERT INTO plc_table (plc_name, plc_ip, plc_rack, plc_slot,
            plc_db_number, plc_open_state, plc_reconnect_interval_ms) VALUES (?, ?, 0, ?, 1, 1, 1000)""",
            (f"Fixture PLC {slot}", f"127.0.0.1:{port}", slot)).lastrowid
        assert db.execute("UPDATE test_config_table SET plc_id=? WHERE config_id=?",
                          (plc_id, int(config))).rowcount == 1
`;
  const result = spawnSync('python', ['-c', update, database,
    ...configs.map(config => config.config_id), ...stations.map(station => String(station.port))],
  { encoding: 'utf8', windowsHide: true, timeout: 10_000 });
  expect(result.status, result.error?.message ?? result.stderr).toBe(0);
}

test('develop maintains a registered Dongyuan input and saves its configuration', async ({}, info) => {
  test.setTimeout(60_000);
  const fixture = fs.realpathSync(preparedFixture);
  expect(path.basename(fixture)).toMatch(/^jingchen-develop-dongyuan-[a-z0-9_]+$/i);
  const recording = JSON.parse(fs.readFileSync(path.join(fixture, 'verification.json'), 'utf8')).Wasapi;
  const scratch = fs.mkdtempSync(path.join(fixture, 'hardware-fixture-'));
  const db = path.join(scratch, 'fixture-settings.db');
  fs.copyFileSync(path.join(fixture, 'fixture-settings.db'), db, fs.constants.COPYFILE_EXCL);
  const appPath = path.join(scratch, 'app');
  fs.mkdirSync(appPath);
  fs.mkdirSync(path.join(scratch, 'data'));
  for (const name of ['dist', 'dist-electron', 'package.json']) {
    fs.cpSync(path.join(desktop, name), path.join(appPath, name), { recursive: true });
  }
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
    !/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|TEMP|TMP)$/i.test(name)));
  Object.assign(env, {
    APP_DB_PATH: db, JINGCHEN_BASE_DIR: scratch, JINGCHEN_BACKEND_PATH: backend,
    JINGCHEN_SMOKE_TEST: '1', TEMP: scratch, TMP: scratch,
  });
  const app = await electron.launch({
    executablePath: require('electron'), cwd: scratch, env,
    args: [appPath, '--disable-gpu', '--force-device-scale-factor=1',
      '--use-fake-device-for-media-stream', `--user-data-dir=${path.join(scratch, 'profile')}`],
  });
  try {
    const page = await app.firstWindow();
    const status = await page.evaluate(() => window.backend.invoke('system.status'));
    expect(status.database.schema).toBe('develop');
    expect(path.resolve(status.database.path).toLowerCase()).toBe(db.toLowerCase());
    expect(status.capabilities.develop_managed_input_write).toBe(true);
    expect(status.capabilities.config_input_edit).toBe(true);
    await page.getByLabel('权限').selectOption('管理员');
    await page.getByLabel('账号').fill('fixture_admin');
    await page.getByLabel('密码').fill('disposable-dongyuan-password');
    await page.getByRole('button', { name: '登 录' }).click();
    await page.getByRole('button', { name: '硬件', exact: true }).click();
    await page.getByRole('menuitem', { name: '采集硬件', exact: true }).click();
    const inventory = () => page.evaluate(() => window.backend.invoke('devices.managed_inputs'));
    const previous = (await inventory()).inputs;
    await page.locator('tr.audio-blank-row').click({ button: 'right' });
    await page.getByRole('menuitem', { name: '新增输入', exact: true }).click();
    const addedRow = page.locator('table[aria-label="采集输入硬件"] tbody tr:not(.audio-blank-row)').last();
    const draftNameInput = addedRow.locator('td[data-column="name"] input');
    await draftNameInput.fill('隔离新增董源');
    await draftNameInput.press('Enter');
    const device = page.getByLabel('隔离新增董源设备', { exact: true });
    const dongyuan = device.getByRole('option', { name: /dongyuan/i });
    await expect(dongyuan).toHaveCount(1, { timeout: 15_000 });
    await device.selectOption(await dongyuan.getAttribute('value'));
    const addedRowByName = page.locator('tr[aria-label="隔离新增董源通道行"]');
    await expect(addedRowByName.getByText('已映射', { exact: true })).toBeVisible({ timeout: 20_000 });
    await expect(addedRowByName.getByText('手动参数', { exact: true })).toBeVisible({ timeout: 20_000 });
    const created = (await inventory()).inputs.find(input => input.alias === '隔离新增董源');
    expect(created).toMatchObject({ hardware_revision: '2', calibration_revision: '1', stable_backend_uid: null });
    expect(created.calibration.channels[0].trusted).toBe(true);
    expect(created.calibration.channels.slice(1).every(channel => !channel.trusted && channel.correction_db === null)).toBe(true);
    const binding = hardware_id => page.evaluate(id => window.backend.invoke('devices.native_binding', { hardware_id: id }), hardware_id);
    const bound = await binding(created.hardware_id);
    expect(bound).toMatchObject({ state: 'bound', binding_revision: '1', binding: { hardware_revision: '2' } });

    const aliasInput = page.getByLabel('隔离新增董源名称', { exact: true });
    await aliasInput.fill('隔离重命名董源');
    await aliasInput.press('Enter');
    await expect(page.locator('tr[aria-label="隔离重命名董源通道行"]')).toBeVisible({ timeout: 10_000 });
    await expect.poll(async () => (await inventory()).inputs.find(i => i.hardware_id === created.hardware_id)?.alias).toBe('隔离重命名董源');
    expect(await binding(created.hardware_id)).toEqual(bound);

    await page.getByRole('button', { name: '隔离重命名董源校准', exact: true }).click();
    const calDialog = page.getByRole('dialog', { name: '通道校准', exact: true });
    await expect(calDialog).toBeVisible();
    await calDialog.getByRole('button', { name: '校准设置…', exact: true }).click();
    await calDialog.getByLabel('灵敏度', { exact: true }).fill('500');
    await calDialog.getByRole('button', { name: '应用参数', exact: true }).click();
    await expect(calDialog.getByLabel('当前灵敏度', { exact: true })).toContainText('500', { timeout: 10_000 });
    await calDialog.getByRole('button', { name: '关闭对话框', exact: true }).click();
    await expect(calDialog).toHaveCount(0);
    const after = (await inventory()).inputs;
    const calibrated = after.find(input => input.hardware_id === created.hardware_id);
    expect(calibrated).toMatchObject({ alias: '隔离重命名董源', hardware_revision: '3', calibration_revision: '2' });
    expect(calibrated.calibration.channels[0]).toMatchObject({ trusted: true, channel_calibration_revision: '2' });
    expect(Math.abs(calibrated.calibration.channels[0].correction_db - 99.99999999999999)).toBeLessThan(0.05);
    expect(after.filter(input => input.hardware_id !== created.hardware_id)).toEqual(previous);
    expect(await binding(created.hardware_id)).toMatchObject({
      state: 'bound', binding_revision: '1', binding: { hardware_revision: '3' },
    });

    await page.getByRole('button', { name: '配置', exact: true }).click();
    await page.getByRole('button', { name: /隔离董源 Wasapi 完整录音/ }).click();
    const editor = page.getByRole('region', { name: '测试配置管理', exact: true });
    const input = editor.getByRole('region', { name: '输入硬件与监听设置', exact: true });
    const inputDevice = input.getByLabel('受管输入硬件', { exact: true });
    await expect(inputDevice).toBeVisible();
    const renamedConfig = '隔离董源 Wasapi 受管输入';
    const recordDuration = editor.getByLabel('录音时长（秒）', { exact: true });
    const newDuration = Number(await recordDuration.inputValue()) + 0.5;
    await editor.getByLabel('配置名称', { exact: true }).fill(renamedConfig);
    await recordDuration.fill(String(newDuration));
    await inputDevice.selectOption(created.hardware_id);
    await input.getByRole('checkbox', { name: '输入2', exact: true }).check();
    await input.getByRole('checkbox', { name: '输入1', exact: true }).check();
    const saveConfig = editor.getByRole('button', { name: '保存配置', exact: true });
    await saveConfig.click();
    const inputReceipt = page.getByRole('status').filter({ hasText: '配置已保存。' });
    await expect(inputReceipt).toBeVisible();
    await expect(inputReceipt.getByText('物理输入 2 尚无可信校准，录音前请完成校准。', { exact: true })).toBeVisible();
    const configuration = await page.evaluate(id => window.backend.invoke('config.get', { config_id: id }), recording.config_id);
    expect(configuration.config).toMatchObject({ config_name: renamedConfig, record_duration: newDuration });
    expect(String(configuration.config.input_hardware_device_id)).toBe(created.hardware_id);
    expect(JSON.parse(configuration.config.selected_channels)).toEqual([1, 0]);
    const navigation = page.getByRole('navigation', { name: '主导航' });
    async function confirmRemoveDevice() {
      await navigation.getByRole('button', { name: '硬件', exact: true }).click();
      await page.getByRole('menuitem', { name: '采集硬件', exact: true }).click();
      await page.getByRole('button', { name: '删除隔离重命名董源', exact: true }).click();
    }
    await confirmRemoveDevice();
    await expect(page.getByRole('alert').filter({ hasText: '仍有检测配置引用此设备' })).toBeVisible();
    expect((await inventory()).inputs).toContainEqual(calibrated);
    await navigation.getByRole('button', { name: '配置', exact: true }).click();
    await editor.getByRole('button', { name: renamedConfig, exact: true }).click();
    await inputDevice.selectOption('');
    await saveConfig.click();
    await expect(inputReceipt).toBeVisible();
    await expect(inputDevice).toHaveValue('');
    await confirmRemoveDevice();
    await expect.poll(async () => (await inventory()).inputs.length).toBe(previous.length);
    expect((await inventory()).inputs).toEqual(previous);
    fs.writeFileSync(info.outputPath('develop-managed-dongyuan.json'), JSON.stringify({
      hardwareId: created.hardware_id, bindingRevision: bound.binding_revision,
      hardwareRevision: calibrated.hardware_revision, calibrationRevision: calibrated.calibration_revision,
      channel: calibrated.calibration.channels[0], configId: recording.config_id, selectedChannels: [1, 0],
      removal: 'reference rejected, removal after unbinding confirmed',
    }, null, 2));
  } finally {
    await app.close();
  }
});

function expectNativeWav(wav, frames, channels, rate, tag = 3) {
  expect(wav.toString('ascii', 0, 4)).toBe('RIFF');
  expect(wav.readUInt32LE(4) + 8).toBe(wav.length);
  expect(wav.readUInt16LE(20)).toBe(tag);
  expect(wav.readUInt16LE(22)).toBe(channels);
  expect(wav.readUInt32LE(24)).toBe(rate);
  const width = tag === 3 ? 4 : 2;
  expect(wav.readUInt16LE(34)).toBe(width * 8);
  if (tag === 3) {
    expect(wav.toString('ascii', 38, 42)).toBe('fact');
    expect(wav.readUInt32LE(46)).toBe(frames);
  }
  const start = tag === 3 ? 58 : 44;
  expect(wav.toString('ascii', start - 8, start - 4)).toBe('data');
  const size = frames * channels * width;
  expect(wav.readUInt32LE(start - 4)).toBe(size);
  const end = start + size;
  expect(wav.length).toBeGreaterThanOrEqual(end);
  if (end < wav.length) {
    expect(wav.toString('ascii', end, end + 4)).toBe('LIST');
    expect(end + 8 + wav.readUInt32LE(end + 4)).toBe(wav.length);
  }
  return wav.subarray(start, end);
}

test('develop records the selected configuration through the Electron controls', async ({}, info) => {
  test.setTimeout(90_000);
  const root = fs.realpathSync(preparedFixture);
  expect(path.basename(root)).toMatch(/^jingchen-develop-dongyuan-[a-z0-9_]+$/i);
  const fixture = JSON.parse(fs.readFileSync(path.join(root, 'verification.json'), 'utf8')).Wasapi;
  expect(fixture.frames).toBe(48000);
  const profile = fs.mkdtempSync(path.join(root, 'playwright-profile-'));
  const scratch = fs.mkdtempSync(path.join(root, 'playwright-scratch-'));
  const db = path.join(scratch, 'fixture-settings.db');
  fs.copyFileSync(path.join(root, 'fixture-settings.db'), db, fs.constants.COPYFILE_EXCL);
  const appPath = fs.mkdtempSync(path.join(root, 'electron-fixture-'));
  for (const name of ['dist', 'dist-electron', 'package.json']) {
    fs.cpSync(path.join(desktop, name), path.join(appPath, name), { recursive: true });
  }
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
    !/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|TEMP|TMP)$/i.test(name)));
  Object.assign(env, {
    APP_DB_PATH: db, JINGCHEN_BASE_DIR: root, JINGCHEN_BACKEND_PATH: backend,
    JINGCHEN_SMOKE_TEST: '1', TEMP: scratch, TMP: scratch,
  });
  let app;
  const plcs = [];
  try {
    if (fixture.overlap) {
      plcs.push(await standbyStation({ slot: 1 }));
      plcs.push(await standbyStation({ slot: 2 }));
      bindLoopbackFixtures(db, fixture.overlap.runs, plcs);
    }
    app = await electron.launch({
      executablePath: require('electron'), cwd: root, env,
      args: [appPath, '--disable-gpu', '--force-device-scale-factor=1',
        '--use-fake-device-for-media-stream', `--user-data-dir=${profile}`],
    });
    const page = await app.firstWindow();
    await app.evaluate(({ BrowserWindow }) => {
      const w = BrowserWindow.getAllWindows()[0];
      if (w) {
        w.webContents.setBackgroundThrottling(false);
        if (!w.isVisible()) w.showInactive();
      }
    });
    const activeProfile = await app.evaluate(({ app }) => app.getPath('userData'));
    expect(path.resolve(activeProfile).toLowerCase()).toBe(path.resolve(profile).toLowerCase());
    const availability = await page.evaluate(() => window.backend.invoke('system.status'));
    expect(availability.database.schema).toBe('develop');
    expect(path.resolve(availability.database.path).toLowerCase()).toBe(db.toLowerCase());
    expect(availability.capabilities.develop_manual_recording).toBe(true);
    await page.getByLabel('权限').selectOption('管理员');
    await page.getByLabel('账号').fill('fixture_admin');
    await page.getByLabel('密码').fill('disposable-dongyuan-password');
    await page.getByRole('button', { name: '登 录' }).click();
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
    const todayTotal = page.locator('.legacy-statistics span').filter({ hasText: '今日总测试数' });
    await expect(todayTotal).toHaveText(/今日总测试数：\s*\d+/);
    const before = Number((await todayTotal.innerText()).match(/\d+$/)[0]);
    await selectProductionConfigs(page, [fixture.config_id]);
    const barcode = await openManualWorkorder(page);
    await barcode.fill('PLAYWRIGHT-DONGYUAN');
    await page.getByLabel('产品型号', { exact: true }).fill('隔离实录');

    await page.getByRole('button', { name: /开始测试/ }).click();
    let captured;
    await expect.poll(async () => {
      captured = await page.evaluate(() => window.backend.invoke('develop.capture_status'));
      return captured.phase;
    }, { timeout: 15_000 }).toBe('saved');
    expect(captured).toMatchObject({ phase: 'saved', frame_origin: 'resident_cursor', target_frames: 48000,
      durable_frames: 48000, volatile_recovery_blocks: 0 });
    expect(Number.isSafeInteger(captured.source_start_frame) && captured.source_start_frame >= 0).toBe(true);
    expect(Number.isSafeInteger(captured.source_generation) && captured.source_generation > 0).toBe(true);
    const finalPath = fs.realpathSync(captured.path);
    expect(path.dirname(finalPath).toLowerCase()).toBe(path.join(root, 'data', 'run_audio').toLowerCase());
    const wav = fs.readFileSync(finalPath);
    expectNativeWav(wav, 48000, wav.readUInt16LE(22), 48000);
    await page.screenshot({ path: info.outputPath('develop-dongyuan-recorded.png') });
    if (fixture.analysis) {
      await expect(page.getByText('分析已保存', { exact: true })).toBeVisible({ timeout: 30_000 });
      await expect(todayTotal).toHaveText(`今日总测试数：${before + 1}`);
      await expect(page.getByRole('button', { name: '查看已保存分析', exact: true })).toHaveCount(0);
      await expect(page.getByRole('heading', { name: /历史分析/ })).toHaveCount(0);
      await expect(page.locator('.configured-dashboard-grid canvas').first()).toBeVisible({ timeout: 15_000 });
      const recordingCard = page.locator('.develop-run-card').filter({ has: page.getByRole('button', { name: `选择运行 ${captured.run_id}`, exact: true }) });
      await expect(recordingCard).toContainText('· PLAYWRIGHT-DONGYUAN');
      await expect(recordingCard).not.toContainText('型号');
      await expect(recordingCard).not.toContainText('隔离实录');
      await expect(recordingCard.getByRole('table', { name: '检测结果明细' })).toBeVisible();
      if (process.env.JINGCHEN_VERIFY_WASAPI_OUTPUT === '1') {
        expect(availability.capabilities.develop_playback).toBe(true);
        await page.evaluate(pair => window.backend.invoke('develop.playback_start', pair), { run_id: captured.run_id, audio_id: captured.audio_id });
        await expect.poll(async () => (await page.evaluate(() => window.backend.invoke('develop.playback_status'))).phase,
          { timeout: 12_000 }).toBe('completed');
        const played = await page.evaluate(() => window.backend.invoke('develop.playback_status'));
        expect(played).toMatchObject({ run_id: captured.run_id, audio_id: captured.audio_id, phase: 'completed',
          timing: { source_sample_rate: 48000, source_frames: '48000' } });
        expect(played.timing.copied_device_frames).toBe(played.timing.device_frames);
        fs.writeFileSync(info.outputPath('develop-dongyuan-playback.json'), JSON.stringify(played, null, 2));
      }
      expect(fs.readFileSync(finalPath)).toEqual(wav);
      await page.screenshot({ path: info.outputPath('develop-dongyuan-analysis.png') });
    }
    if (fixture.scanner) {
      await barcode.fill('PLAYWRIGHT-SCANNER');
      await barcode.press('Enter');
      let scan;
      await expect.poll(async () => {
        const { runs } = await page.evaluate(() => window.backend.invoke('develop.capture_status'));
        scan = runs.find(run => run.frame_origin === 'scanner_resident_cursor');
        return scan?.phase;
      }, { timeout: 12_000 }).toBe('saved');
      expect(scan).toMatchObject({ config_id: captured.config_id, target_frames: 48000, durable_frames: 48000 });
      expect(scan.run_id).not.toBe(captured.run_id);
      if (fixture.scanner.analysis) {
        await expect.poll(() => page.evaluate(pair => window.backend.invoke('develop.analysis_status', pair),
          { run_id: scan.run_id, audio_id: scan.audio_id }), { timeout: 30_000 })
          .toMatchObject({ run_id: scan.run_id, audio_id: scan.audio_id, phase: 'succeeded', judgment: 'PASS' });
      }
    }
    if (fixture.interruption_recovery?.recovered_copy) {
      const original = fixture.interruption_recovery;
      const choices = await page.evaluate(() => window.backend.invoke('test.config_choices', { search: '停止录音', page_size: 20 }));
      expect(choices.choices).toHaveLength(1);
      await selectProductionConfigs(page, [choices.choices[0].config_id]);
      const run = page.getByRole('button', { name: `选择运行 ${original.run_id}`, exact: true });
      await run.click();
      const card = page.locator('.develop-run-card').filter({ has: run });
      await card.getByRole('button', { name: '核对已同步录音', exact: true }).click();
      await expect(card.getByRole('status')).toContainText(`已核对 ${original.frames} 帧同步样本`);
      const recoveryFolder = path.join(root, 'data', 'run_audio', 'recovered');
      const priorFiles = new Set(fs.readdirSync(recoveryFolder));
      await card.getByRole('button', { name: '另存已同步录音', exact: true }).click();
      await expect(card.getByRole('status')).toContainText(`已另存 ${original.frames} 帧录音`);
      const newFiles = fs.readdirSync(recoveryFolder).filter(name => /\.wav$/i.test(name) && !priorFiles.has(name));
      expect(newFiles).toHaveLength(1);
      const restored = fs.readFileSync(path.join(recoveryFolder, newFiles[0]));
      const tag = restored.readUInt16LE(20);
      expect([1, 3]).toContain(tag);
      const payload = expectNativeWav(restored, original.frames, restored.readUInt16LE(22), restored.readUInt32LE(24), tag);
      expect(createHash('sha256').update(payload).digest('hex')).toBe(original.pcm16_sha256);
    }
    if (fixture.overlap) {
      const [left, right] = fixture.overlap.runs;
      expect(left.frames).toBe(384000);
      expect(right.frames).toBe(192000);
      const names = ['隔离董源 Wasapi 重叠录音 A', '隔离董源 Wasapi 重叠录音 B'];
      await selectProductionConfigs(page, [left.config_id, right.config_id]);
      const stationStatuses = names.map(name => page.getByRole('article', { name: `${name} 工位` }).getByRole('status'));
      for (const station of stationStatuses) {
        await expect(station).toHaveText('待机已连接', { timeout: 15_000 });
      }
      const selections = await page.evaluate(async ids => {
        const { choices } = await window.backend.invoke('test.config_choices', { search: '重叠录音', page_size: 20 });
        return ids.map(config_id => {
          const match = choices.find(choice => choice.config_id === config_id);
          if (!match) throw new Error(`配置不存在 ${config_id}`);
          return { config_id, ...(match.config_generation ? { config_generation: match.config_generation } : {}) };
        });
      }, [left.config_id, right.config_id]);
      const inspectPlc = () => page.evaluate(selections => window.backend.invoke('develop.plc_standby', { selections }), selections);
      const beforeCapture = await inspectPlc();
      expect(beforeCapture.binding_evidence?.state).toBe('validated');
      const originalConnections = plcs.map(plc => plc.connections);

      const controls = page.locator('.control-panel');
      await expect(controls.getByLabel('手动录音配置')).toHaveCount(0);
      const start = controls.getByRole('button', { name: /开始测试/ });
      const stop = controls.getByRole('button', { name: /停止测试/ });
      const task = controls.getByLabel('当前录音任务');
      const statuses = async () => (await page.evaluate(() => window.backend.invoke('develop.capture_status'))).runs;
      const intervals = [40, 80, 120];

      await openManualWorkorder(page);
      await barcode.fill('PLAYWRIGHT-OVERLAP-A');
      await start.click();
      await expect.poll(async () => (await statuses()).some(run => run.config_id === left.config_id
        && run.phase === 'capturing' && run.received_frames > 0), { intervals }).toBe(true);
      await expect(start).toBeEnabled();
      await page.evaluate(config_id => window.backend.invoke('develop.capture_start', {
        config_id, workorder: { barcode: 'PLAYWRIGHT-OVERLAP-B' },
      }), right.config_id);

      let duringOverlap;
      await expect.poll(async () => {
        const runs = await statuses();
        duringOverlap = [left, right].map(config => runs.find(run => run.config_id === config.config_id));
        return duringOverlap.map(run => run?.phase);
      }, { intervals }).toEqual(['capturing', 'capturing']);
      const [leftRun, rightRun] = duringOverlap;
      expect(leftRun.run_id).not.toBe(rightRun.run_id);
      expect(leftRun.frame_origin).toBe('resident_cursor');
      expect(rightRun.frame_origin).toBe('resident_cursor');
      expect(Number.isSafeInteger(leftRun.source_generation) && leftRun.source_generation > 0).toBe(true);
      expect(rightRun.source_generation).toBe(leftRun.source_generation);
      expect(rightRun.source_start_frame).toBeGreaterThan(leftRun.source_start_frame);
      expect(rightRun.source_start_frame).toBeLessThan(leftRun.source_start_frame + leftRun.target_frames);
      if (availability.capabilities.develop_live_preview && fixture.overlap.previews) {
        const live = page.locator('.develop-live-preview');
        await expect(page.locator('.develop-default-dashboard-grid > [data-dashboard-panel]')).toHaveCount(5);
        await live.evaluate(details => { details.open = true; });
        await expect(live.locator('canvas')).toBeVisible({ timeout: 2_500 });
        await expect(live.getByText('48000 Hz', { exact: true })).toBeVisible({ timeout: 2_500 });
        await live.evaluate(details => { details.open = false; });
      }
      const duringCapture = await inspectPlc();
      fs.writeFileSync(info.outputPath('develop-plc-recording-evidence.json'), JSON.stringify({ beforeCapture, duringCapture }, null, 2));
      expect(duringCapture.binding_evidence?.state).toBe('frozen_during_capture');
      for (const station of stationStatuses) {
        await expect(station).toHaveText('待机已连接', { timeout: 2_500 });
      }
      expect(plcs.map(plc => plc.activeConnections)).toEqual([1, 1]);
      expect(plcs.map(plc => plc.connections)).toEqual(originalConnections);
      for (const [index, plc] of plcs.entries()) {
        expect(plc.problem).toBeNull();
        expect(plc.messages.map(message => message.kind)).toEqual(
          Array.from({ length: originalConnections[index] }, () => ['cotp', 'setup']).flat());
      }

      await task.selectOption(leftRun.run_id);
      await expect(task).toHaveValue(leftRun.run_id);
      await stop.click({ timeout: 3_000 });
      let settled;
      await expect.poll(async () => {
        const runs = await statuses();
        settled = [leftRun, rightRun].map(original => runs.find(run => run.run_id === original.run_id));
        return settled.map(run => run?.phase);
      }, { intervals, timeout: 12_000 }).toEqual(['canceled', 'saved']);
      const [stopped, saved] = settled;
      expect(stopped).toMatchObject({ target_frames: left.frames, stop_requested: true, volatile_recovery_blocks: 0 });
      expect(stopped.durable_frames).toBeGreaterThan(0);
      expect(stopped.durable_frames).toBeLessThan(left.frames);
      expect(saved).toMatchObject({ source_generation: rightRun.source_generation, target_frames: right.frames,
        durable_frames: right.frames, stop_requested: false, volatile_recovery_blocks: 0 });
      const peerPath = fs.realpathSync(saved.path);
      expect(path.dirname(peerPath).toLowerCase()).toBe(path.join(root, 'data', 'run_audio').toLowerCase());
      const peer = fs.readFileSync(peerPath);
      expectNativeWav(peer, right.frames, right.channels.length, right.sample_rate_hz);

      await expect(task).toHaveValue(leftRun.run_id);
      await expect(controls.locator('.status-badge')).toHaveText('录音已停止');
      await task.selectOption(rightRun.run_id);
      await expect(controls.locator('.status-badge')).toHaveText('分析未形成判定', { timeout: 30_000 });
      if (fixture.analysis) {
        const earlier = await page.evaluate(pair => window.backend.invoke('develop.analysis_status', pair),
          { run_id: captured.run_id, audio_id: captured.audio_id });
        expect(earlier).toMatchObject({ run_id: captured.run_id, audio_id: captured.audio_id, phase: 'succeeded', judgment: 'PASS' });
      }
      fs.writeFileSync(info.outputPath('develop-dongyuan-overlap-status.json'), JSON.stringify({ duringOverlap, stopped, saved }, null, 2));
    }
  } finally {
    try {
      if (app) {
        const process = app.process();
        await app.close();
        expect(process.exitCode).toBe(0);
      }
    } finally {
      await Promise.all(plcs.map(plc => plc.close()));
    }
  }
});
