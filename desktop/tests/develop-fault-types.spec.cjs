'use strict';

// Configuration and judgment use the real develop database schemas. The two
// completed runs are fixtures. PLCs are separate loopback-only S7 simulators;
// no physical PLC or audio device is opened, and no production trigger runs.
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { test, expect } = require('@playwright/test');
const { _electron: electron } = require('playwright');
const { standbyStation } = require('./develop-s7-standby-fixture.cjs');
const pythonCharts = require('./fixtures/develop-historical-dashboard.json');

const desktop = path.resolve(__dirname, '..');
const backend = process.env.JINGCHEN_DEVELOP_TEST_BACKEND || path.join(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const helper = path.join(__dirname, 'develop_fault_fixture.py');
const password = 'fixture-only-password';
const configurations = [
  { id: 101, name: '故障配置甲', plcId: 11, visible: true },
  { id: 102, name: '故障配置乙', plcId: 22, visible: false },
];
const faults = [
  '振动频率异常', '转子碰擦', '轴承异响', '低频噪声', '高频尖鸣',
  '间歇性冲击', '风扇松动', '转速波动', '电流偏高', '装配失衡',
];

test.skip(process.platform !== 'win32', 'develop Electron sidecar 适用 Windows');

function isolatedEnvironment(root) {
  const inherited = { ...process.env };
  for (const name of Object.keys(inherited)) {
    if (/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|PYTHONPATH|PYTHONSTARTUP|TEMP|TMP)$/i.test(name)) {
      delete inherited[name];
    }
  }
  return {
    ...inherited,
    APP_DB_PATH: path.join(root, 'database', 'settings.db'),
    JINGCHEN_BASE_DIR: path.join(root, 'application'),
    JINGCHEN_BACKEND_PATH: backend,
    JINGCHEN_CAPTURE_DIAGNOSTICS: '',
    JINGCHEN_SMOKE_TEST: '1',
    ELECTRON_RENDERER_URL: '',
    TEMP: path.join(root, 'scratch'),
    TMP: path.join(root, 'scratch'),
    PYTHONDONTWRITEBYTECODE: '1',
    PYTHONUTF8: '1',
    PYTHONIOENCODING: 'utf-8',
  };
}

function runFixture(mode, root, env) {
  const result = spawnSync('python', [helper, mode, root], {
    cwd: root, env, encoding: 'utf8', windowsHide: true,
    timeout: 30_000, maxBuffer: 4 * 1024 * 1024,
  });
  expect(result.status, result.stderr || result.error?.message || 'fixture process failed').toBe(0);
  return JSON.parse(result.stdout);
}

function sameWindowsPath(actual, expected) {
  return path.resolve(actual).toLowerCase() === path.resolve(expected).toLowerCase();
}

async function login(page, role, account) {
  await page.getByLabel('权限').selectOption(role);
  const operatorDirect = role === '操作员';
  if (!operatorDirect) {
    await page.getByLabel('账号').fill(account);
    await page.getByLabel('密码').fill(password);
  }
  const submit = page.getByRole('button', { name: operatorDirect ? '直接登录' : '登 录' });
  await expect(submit).toBeEnabled();
  await submit.click();
  await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();
}

async function switchUser(page) {
  await page.getByRole('button', { name: /用户/ }).click();
  await page.getByRole('button', { name: '切换用户', exact: true }).click();
  await expect(page.getByRole('button', { name: '直接登录' })).toBeVisible();
}

async function openConfig(page, config) {
  const navigation = page.getByRole('navigation', { name: '主导航' });
  await navigation.getByRole('button', { name: '配置', exact: true }).click();
  const row = page.locator('.develop-config-list').getByRole('button', { name: config.name, exact: true });
  await expect(row).toHaveCount(1);
  await row.click();
  await expect(page.getByLabel('配置名称', { exact: true })).toHaveValue(config.name);
  const plc = page.getByRole('region', { name: 'PLC', exact: true });
  await expect(plc.getByRole('combobox', { name: 'PLC', exact: true })).toHaveValue(String(config.plcId));
  const open = page.getByRole('button', { name: '故障类型管理', exact: true });
  await expect(open).toBeEnabled();
  await open.click();
  const dialog = page.getByRole('dialog', { name: '故障类型', exact: true });
  await expect(dialog.getByRole('button', { name: '故障类型管理' })).toBeEnabled();
  await expect(dialog.locator('strong')).toHaveText(config.name);
  return dialog;
}

function assertProtected(before, after) {
  expect(after.schema).toBe(before.schema);
  expect(after.protected).toEqual(before.protected);
  expect(after.foreign_key_errors).toEqual([]);
  expect(after.run_db_sha256).toBe(before.run_db_sha256);
  expect(after.audio_sha256).toBe(before.audio_sha256);
}

function expectConfig(snapshot, config, selected, visible) {
  const saved = snapshot.configs.find(row => row.id === config.id);
  expect(saved).toEqual({
    id: config.id, name: config.name, plc_id: config.plcId,
    fault_types: selected, visible,
  });
}

test('develop 两配置故障字典和终态人工判定经 UI 保存及重启核对', async ({}, testInfo) => {
  test.setTimeout(260_000);
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-develop-faults-'));
  const application = path.join(root, 'application');
  const appPath = path.join(application, 'desktop');
  const profile = path.join(root, 'profile');
  const env = isolatedEnvironment(root);
  let applicationProcess;
  let firstStation;
  let secondStation;
  let secondClosed = false;
  let completed = false;
  try {
    firstStation = await standbyStation({ rack: 0, slot: 1 });
    secondStation = await standbyStation({ rack: 0, slot: 2 });
    expect(firstStation.port).not.toBe(secondStation.port);
    env.JINGCHEN_TEST_S7_PORTS = `${firstStation.port},${secondStation.port}`;
    for (const dir of [
      path.join(root, 'database'), path.join(root, 'scratch'),
      path.join(application, 'data'), appPath, profile,
    ]) fs.mkdirSync(dir, { recursive: true });
    for (const entry of ['dist', 'dist-electron', 'package.json']) {
      const source = path.join(desktop, entry);
      expect(fs.existsSync(source), '需要先构建 Electron：' + source).toBe(true);
      fs.cpSync(source, path.join(appPath, entry), { recursive: true });
    }
    expect(fs.existsSync(backend), '需要先构建开发版 Rust sidecar').toBe(true);
    expect(runFixture('create', root, env)).toEqual({ created: true });
    const initial = runFixture('snapshot', root, env);
    expect(initial.configs).toHaveLength(2);
    expectConfig(initial, configurations[0], [], false);
    expectConfig(initial, configurations[1], [], false);
    expect(initial.catalog).toHaveLength(1);
    expect(initial.catalog[0]).toMatchObject({
      id: 2, malfunction_number: 'NG', malfunction_name: '不良',
    });

    async function launch() {
      applicationProcess = await electron.launch({
        executablePath: require('electron'),
        args: [appPath, '--disable-gpu', '--force-device-scale-factor=1',
          '--use-fake-device-for-media-stream', '--user-data-dir=' + profile],
        cwd: root,
        env,
      });
      const page = await applicationProcess.firstWindow();
      await expect(page.getByRole('button', { name: '直接登录' })).toBeVisible();
      const host = await applicationProcess.evaluate(({ app }) => ({
        packaged: app.isPackaged,
        profile: app.getPath('userData'),
        base: process.env.JINGCHEN_BASE_DIR,
        database: process.env.APP_DB_PATH,
        temp: process.env.TEMP,
        tmp: process.env.TMP,
        backend: process.env.JINGCHEN_BACKEND_PATH,
      }));
      expect(host.packaged).toBe(false);
      for (const [actual, expected] of [
        [host.profile, profile], [host.base, application],
        [host.database, env.APP_DB_PATH], [host.temp, env.TEMP],
        [host.tmp, env.TMP], [host.backend, backend],
      ]) expect(sameWindowsPath(actual, expected)).toBe(true);
      const status = await page.evaluate(() => window.backend.invoke('system.status'));
      expect(status.database).toMatchObject({ ready: true, schema: 'develop' });
      expect(sameWindowsPath(status.database.path, env.APP_DB_PATH)).toBe(true);
      expect(status.capabilities).toMatchObject({
        fault_type_config: true, manual_capture: false, plc: false, develop_plc_standby: true, develop_today_statistics: true,
      });
      return page;
    }

    async function close() {
      const child = applicationProcess.process();
      await applicationProcess.close();
      applicationProcess = undefined;
      expect(child.exitCode).toBe(0);
    }

    let page = await launch();
    const unauthenticated = await page.evaluate(() => window.backend.invokeFaultTypes('fault_types.list'));
    expect(unauthenticated).toMatchObject({ ok: false, error: { code: 'UNAUTHENTICATED' } });
    await login(page, '管理员', 'fixture_admin');

    let dialog = await openConfig(page, configurations[0]);
    await dialog.getByRole('button', { name: '故障类型管理' }).click();
    let catalog = page.getByRole('dialog', { name: '故障类型管理', exact: true });
    for (const [index, name] of faults.entries()) {
      const number = 'F' + String(index + 1).padStart(2, '0');
      const notes = '隔离备注 ' + (index + 1);
      await catalog.getByLabel('故障编号').fill(number);
      await catalog.getByLabel('故障名称').fill(name);
      await catalog.getByLabel('故障备注').fill(notes);
      await catalog.getByRole('button', { name: '新增故障类型' }).click();
      const row = catalog.locator('tbody tr').filter({ hasText: name });
      try { await expect(row).toHaveCount(1); }
      catch (error) {
        // Preserve the backend's visible failure (for example a recording
        // storage lease in another process) instead of reporting only a row timeout.
        error.message += `\n故障类型弹窗：${await catalog.innerText()}`;
        throw error;
      }
      await expect(row.locator('td').nth(0)).toHaveText(number);
      await expect(row.locator('td').nth(2)).toHaveText(notes);
      await expect(catalog.getByLabel('故障编号')).toHaveValue('');
    }
    await catalog.getByRole('button', { name: '返回配置' }).click();
    dialog = page.getByRole('dialog', { name: '故障类型', exact: true });
    for (const name of faults) {
      const option = dialog.getByRole('checkbox', { name, exact: true });
      await expect(option).not.toBeChecked();
      await option.check();
    }
    await dialog.getByRole('checkbox', { name: '显示手工判定按钮' }).check();
    await dialog.getByRole('button', { name: '保存故障设置' }).click();
    await expect(dialog).toHaveCount(0);
    let saved = runFixture('snapshot', root, env);
    assertProtected(initial, saved);
    expectConfig(saved, configurations[0], faults, true);
    expectConfig(saved, configurations[1], [], false);

    dialog = await openConfig(page, configurations[1]);
    for (const name of faults) {
      const option = dialog.getByRole('checkbox', { name, exact: true });
      await expect(option).not.toBeChecked(); // first configuration must not leak
      await option.check();
    }
    const visible = dialog.getByRole('checkbox', { name: '显示手工判定按钮' });
    await visible.check();
    await visible.uncheck();
    await dialog.getByRole('button', { name: '保存故障设置' }).click();
    await expect(dialog).toHaveCount(0);
    saved = runFixture('snapshot', root, env);
    assertProtected(initial, saved);
    expectConfig(saved, configurations[0], faults, true);
    expectConfig(saved, configurations[1], faults, false);
    expect(saved.catalog).toHaveLength(11);
    expect(saved.catalog.slice(1).map(row => [
      row.malfunction_number, row.malfunction_name, row.malfunction_notes,
    ])).toEqual(faults.map((name, index) => [
      'F' + String(index + 1).padStart(2, '0'), name, '隔离备注 ' + (index + 1),
    ]));

    await close();
    page = await launch();
    await login(page, '管理员', 'fixture_admin');
    for (const config of configurations) {
      dialog = await openConfig(page, config);
      for (const name of faults) {
        await expect(dialog.getByRole('checkbox', { name, exact: true })).toBeChecked();
      }
      if (config.visible) {
        await expect(dialog.getByRole('checkbox', { name: '显示手工判定按钮' })).toBeChecked();
      } else {
        await expect(dialog.getByRole('checkbox', { name: '显示手工判定按钮' })).not.toBeChecked();
      }
      await dialog.getByRole('button', { name: '取消', exact: true }).click();
    }
    const witness = await page.evaluate(
      () => window.backend.invokeFaultTypes('config.fault_types', { config_id: '101' }),
    );
    expect(witness.ok).toBe(true);
    await switchUser(page);
    await login(page, '操作员');
    await expect(page.getByRole('navigation', { name: '主导航' }).getByRole('button', { name: '配置', exact: true })).toBeDisabled();
    const denied = await page.evaluate(async expected => {
      const call = window.backend.invokeFaultTypes;
      return Promise.all([
        call('fault_types.list'),
        call('config.fault_types', { config_id: '101' }),
        call('fault_types.add', { number: 'DENIED', name: '未授权写入', notes: null }),
        call('config.update_fault_types', {
          config_id: '101', expected, fault_types: [], manual_judgment_buttons_visible: false,
        }),
      ]);
    }, witness.value);
    for (const reply of denied) {
      expect(reply).toMatchObject({ ok: false, error: { code: 'FORBIDDEN' } });
    }
    const afterDenied = runFixture('snapshot', root, env);
    expect(afterDenied).toEqual(saved);
    await switchUser(page);
    await login(page, '工程师', 'fixture_engineer');
    const engineer = await page.evaluate(() => window.backend.invokeFaultTypes('fault_types.list'));
    expect(engineer.ok).toBe(true);
    expect(engineer.value.entries).toHaveLength(11);
    expect(runFixture('snapshot', root, env)).toEqual(saved);
    await close();

    const { run_ids: [firstRun, secondRun] } = runFixture('seed-judgments', root, env);
    const beforeJudgments = runFixture('judgment-snapshot', root, env);
    page = await launch();
    const viewport = { width: 1440, height: 1080 };
    await applicationProcess.evaluate(({ BrowserWindow, session }, size) => {
      const window = BrowserWindow.getAllWindows()[0];
      window.webContents.setBackgroundThrottling(false);
      if (window.isMaximized()) window.unmaximize();
      window.setContentSize(size.width, size.height);
      if (!window.isVisible()) window.showInactive();
      session.defaultSession.setPermissionRequestHandler((_contents, _permission, callback) => callback(false));
      session.defaultSession.setPermissionCheckHandler(() => false);
    }, viewport);
    await expect.poll(() => page.evaluate(() => ({ width: innerWidth, height: innerHeight }))).toEqual(viewport);
    await login(page, '管理员', 'fixture_admin');
    await expect(page.getByRole('searchbox', { name: '搜索配置名称' })).toHaveCount(0);
    await page.getByRole('navigation').getByRole('button', { name: '配置', exact: true }).click();
    await expect(page.getByRole('heading', { name: '全局参数' })).toBeVisible();
    await page.getByRole('button', { name: '选择使用配置' }).click();
    const chooser = page.getByRole('dialog', { name: '配置选择' });
    for (const config of configurations) {
      await chooser.getByRole('checkbox', { name: config.name, exact: true }).check();
    }
    await expect(chooser.locator('.production-config-choice.selected')).toHaveCount(2);
    await expect(chooser.locator('.production-config-choice.selected').first()).toContainText(configurations[0].name);
    await chooser.getByRole('button', { name: '确定', exact: true }).click();
    await expect(chooser).toHaveCount(0);
    await switchUser(page);
    await login(page, '操作员');
    await expect(page.locator('.test-config-selector')).not.toBeVisible();
    const manualSummary = page.locator('.develop-workorder-disclosure > summary');
    await expect(manualSummary).toHaveText('手动工单输入');
    await manualSummary.click();
    await expect(page.getByLabel('条码 SN')).toBeEnabled();
    await expect(page.getByLabel('产品型号')).toBeEnabled();
    await page.getByLabel('条码 SN').fill('LOCAL-FIXTURE-SN');
    await page.getByLabel('产品型号').fill('LOCAL-FIXTURE-MODEL');
    await manualSummary.click();
    await expect(page.getByLabel('条码 SN')).not.toBeVisible();
    const pageExtent = await page.evaluate(() => {
      const body = document.scrollingElement;
      return { height: body.scrollHeight, viewport: body.clientHeight, width: body.scrollWidth, viewportWidth: body.clientWidth };
    });
    expect(pageExtent.height).toBe(pageExtent.viewport);
    expect(pageExtent.width).toBe(pageExtent.viewportWidth);
    await expect(page.getByText('支持手动录音和 PLC 生产触发')).toHaveCount(0);
    await expect(page.getByRole('button', { name: '启动 PLC 监听', exact: true })).toHaveCount(0);
    const stations = configurations.map(config => page.locator('article').filter({ hasText: config.name })
      .filter({ has: page.locator('.develop-plc-workorder') }));
    for (const [index, station] of stations.entries()) {
      await expect(station).toHaveCount(1);
      await expect(station).toContainText(index ? '隔离 PLC 乙' : '隔离 PLC 甲');
      await expect(station.getByRole('status')).toHaveText('待机已连接', { timeout: 20_000 });
      await expect(station).toContainText('条码 SN');
      await expect(station).toContainText('产品型号');
      await expect(station).toContainText('扭矩');
      await expect(station.getByText('未读取', { exact: true })).toHaveCount(3);
    }
    for (const station of [firstStation, secondStation]) {
      await expect.poll(() => station.activeConnections, { timeout: 20_000 }).toBe(1);
      expect(station.messages.some(message => message.kind === 'cotp')).toBe(true);
      expect(station.messages.some(message => message.kind === 'setup')).toBe(true);
      expect(station.problem).toBeNull();
    }
    const factorySupported = await page.evaluate(async () =>
      (await window.backend.invoke('system.status')).capabilities.develop_factory === true);
    if (factorySupported) {
      await expect(page.locator('.legacy-plc')).toContainText('PLC：未连接');
      expect(await page.evaluate(() => window.backend.invoke('develop.factory_status')))
        .toMatchObject({ phase: 'idle', arm_id: null });
    } else {
      await expect(page.locator('.legacy-plc')).toContainText('PLC 生产触发：未接入');
    }
    const history = page.getByRole('complementary', { name: '结果历史' });
    const first = page.getByRole('button', { name: `选择运行 ${firstRun}`, exact: true });
    const second = page.getByRole('button', { name: `选择运行 ${secondRun}`, exact: true });
    await expect(first).toBeVisible();
    await expect(second).toBeVisible();

    // Read the same persisted zlib/SHA artifact through the real sidecar and
    // render its synthetic, original-Python-shaped charts. The two fixtures
    // deliberately have different curves; none claims a physical result.
    const dashboard = page.locator('.legacy-dashboard');
    const spectrum = dashboard.locator('[data-dashboard-type="spectrum"] canvas');
    async function verifyHistorical(config, runId, attempt, expectedFft) {
      const selector = page.getByRole('button', { name: `选择运行 ${runId}`, exact: true });
      const card = history.locator('.develop-run-card').filter({ has: selector });
      await expect(selector).toHaveAttribute('aria-pressed', 'true');
      await expect(card).toContainText(`${config.name} · DEV-JUDGMENT-${config.id}`);
      await expect(card).not.toContainText('SN：');
      await expect(card).not.toContainText('型号');
      await expect(card).toContainText('64.50 dB SPL');
      await expect(card).toContainText('3.20 sone');
      const table = card.getByRole('table', { name: '检测结果明细' });
      await expect(table.getByRole('columnheader')).toHaveText(['项目', '实测值', '电流', '结果']);
      await expect(table.getByRole('rowheader')).toHaveText(['声压级', '响度', 'AI 分析', '第3段', '第4段']);
      await expect(table.getByRole('row').filter({ hasText: '声压级' }).getByRole('cell'))
        .toHaveText(['64.50 dB SPL', '-', '-']);
      await expect(table.getByRole('row').filter({ hasText: '响度' }).getByRole('cell')).toHaveText(['3.20 sone', '-', '-']);
      await expect(table.getByRole('row').filter({ hasText: 'AI 分析' })).toContainText('待复核 · 合成样例');
      await expect(card.getByRole('button', { name: '导出录音 ZIP' })).toHaveCount(0);
      await expect(dashboard.getByRole('heading', { name: /历史分析/ })).toHaveCount(0);
      await expect(dashboard.locator('.configured-dashboard-grid section')).toHaveCount(5);
      await expect(dashboard.locator('.configured-dashboard-grid canvas')).toHaveCount(5);
      let saved;
      await expect.poll(async () => {
        try {
          saved = await page.evaluate(params => window.backend.invoke('runs.historical_dashboard', params), {
            run_id:runId, config_id:String(config.id), expected:{ causal_revision:'8',
              manual_judgment_revision:null, latest_successful_attempt_id:attempt },
          });
          return saved.charts_state;
        } catch { return null; }
      }, { timeout:15_000 }).toBe('saved');
      expect(saved.result_state).toBe('saved');
      expect(saved.frozen_config.selected_channels).toEqual([0, 1]);
      expect(saved.frozen_config.vibration_view_channel_index).toBe(1);
      expect(saved.audio).toMatchObject({ sample_rate_hz:48_000, channel_count:2, frame_count:'14400' });
      expect(saved.review.analysis_window).toEqual([0.05, 0.25]);
      expect(saved.review.chart_payload['0'].fft.levels_db).toEqual(expectedFft);
      expect(saved.review.chart_payload['1'].vibration.channel_index).toBe(1);
      await expect.poll(() => spectrum.evaluate(canvas => {
        const context = canvas.getContext('2d');
        if (!context) return false;
        const pixels = context.getImageData(0, 0, canvas.width, canvas.height).data;
        for (let i = 3; i < pixels.length; i += 4) if (pixels[i]) return true;
        return false;
      }), { timeout:10_000 }).toBe(true);
      return spectrum.evaluate(canvas => canvas.toDataURL('image/png'));
    }
    await first.click();
    const firstCurve = await verifyHistorical(configurations[0], firstRun,
      '00000000-0000-4000-8000-000000000231', pythonCharts.review.chart_payload['4'].fft.levels_db);
    const follow = history.getByRole('button', { name: '跟随最新', exact: true });
    await expect(follow).toHaveAttribute('aria-pressed', 'true');
    await follow.click();
    await expect(follow).toHaveAttribute('aria-pressed', 'false');
    await second.click();
    const secondCurve = await verifyHistorical(configurations[1], secondRun,
      '00000000-0000-4000-8000-000000000232', [29.61922, 22.55424, 10.35327]);
    expect(secondCurve).not.toBe(firstCurve);
    await follow.click();
    await expect(follow).toHaveAttribute('aria-pressed', 'true');
    await expect(first).toHaveAttribute('aria-pressed', 'true');
    await expect(dashboard.getByRole('heading', { name:/历史分析/ })).toHaveCount(0);
    await expect(page.locator('.develop-default-dashboard-grid > section')).toHaveCount(5);
    const card = history.locator('.develop-run-card').filter({ has: first });
    const buttons = card.locator('.develop-run-manual-grid');
    await expect(buttons.getByRole('button')).toHaveText(['√ 合格', ...faults]);
    await expect(buttons.getByRole('button', { name: faults[0], exact: true })).toBeEnabled();
    expect(await buttons.evaluate(node => getComputedStyle(node).gridTemplateColumns.split(' ').length)).toBe(3);
    await expect(page.locator('.develop-default-dashboard-grid > section')).toHaveCount(5);
    const [leftBox, historyBox, chartsBox] = await Promise.all([
      page.locator('.legacy-test-left').boundingBox(), history.boundingBox(), page.locator('.legacy-dashboard').boundingBox(),
    ]);
    const statisticsBox = await page.locator('.legacy-card').filter({ has: page.getByRole('heading', { name:'今日数据统计' }) }).boundingBox();
    await expect(page.locator('.legacy-statistics').getByText('今日总测试数：0', { exact: true })).toBeVisible();
    await expect(page.locator('.legacy-statistics').getByText('录制异常数：0', { exact: true })).toBeVisible();
    const videoBox = await page.locator('.legacy-video').boundingBox();
    expect(leftBox.width).toBeCloseTo(420, 0);
    expect(historyBox.width).toBeCloseTo(360, 0);
    expect(historyBox.x).toBeGreaterThanOrEqual(leftBox.x + leftBox.width);
    expect(chartsBox.x).toBeGreaterThanOrEqual(historyBox.x + historyBox.width);
    expect(statisticsBox.y).toBeLessThan(videoBox.y);
    expect(videoBox.y + videoBox.height).toBeLessThanOrEqual(viewport.height);
    const stationBoxes = await Promise.all(stations.map(station => station.boundingBox()));
    const workorderValues = await page.locator('.develop-plc-workorder strong').all();
    const workorderBoxes = await Promise.all(workorderValues.map(value => value.boundingBox()));
    expect(stationBoxes).toHaveLength(2);
    expect(workorderBoxes).toHaveLength(6);
    expect(stationBoxes[0].x).toBeCloseTo(stationBoxes[1].x, 0);
    expect(stationBoxes[0].width).toBeCloseTo(stationBoxes[1].width, 0);
    for (const box of workorderBoxes) {
      expect(box.x).toBeCloseTo(workorderBoxes[0].x, 0);
      expect(box.width).toBeCloseTo(workorderBoxes[0].width, 0);
    }
    const legacyDirectory = path.join(desktop, 'test-results', 'develop-qt-reference-isolated');
    const legacyGeometryPath = path.join(legacyDirectory, 'geometry.json');
    let legacyGeometry = null;
    if (fs.existsSync(legacyGeometryPath)) {
      legacyGeometry = JSON.parse(fs.readFileSync(legacyGeometryPath, 'utf8'));
      expect(legacyGeometry.window).toMatchObject(viewport);
      expect(legacyGeometry.workorder.x).toBeLessThan(legacyGeometry.history.x);
      expect(legacyGeometry.history.x).toBeLessThan(legacyGeometry.charts.stft_acoustic.x);
      expect(legacyGeometry.history.width).toBe(360);
      await testInfo.attach('develop-qt-reference-simulated-plc', {
        path: path.join(legacyDirectory, '02-test-ten-faults-simulated.png'), contentType: 'image/png',
      });
    }
    const screenshot = testInfo.outputPath('develop-electron-ten-faults-1440x1080.png');
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    const bitmap = await page.screenshot({ path: screenshot, animations: 'disabled' });
    expect({ width: bitmap.readUInt32BE(16), height: bitmap.readUInt32BE(20) }).toEqual(viewport);
    await testInfo.attach('develop-electron-ten-faults', { path: screenshot, contentType: 'image/png' });
    const compact = { width: 1100, height: 720 };
    async function resize(size) {
      await applicationProcess.evaluate(({ BrowserWindow }, dimensions) => {
        BrowserWindow.getAllWindows()[0].setContentSize(dimensions.width, dimensions.height);
      }, size);
      await expect.poll(() => page.evaluate(() => ({ width: innerWidth, height: innerHeight }))).toEqual(size);
    }
    await resize(compact);
    const compactGeometry = await page.evaluate(() => {
      const root = document.scrollingElement;
      const dashboard = document.querySelector('.legacy-dashboard');
      return { width: root.scrollWidth, height: root.scrollHeight, maxScroll: dashboard.scrollHeight - dashboard.clientHeight };
    });
    expect(compactGeometry).toEqual({ ...compact, maxScroll: 0 });
    await expect(page.locator('.develop-default-dashboard-grid > section')).toHaveCount(5);
    await resize(viewport);
    const layoutPath = testInfo.outputPath('develop-electron-layout.json');
    fs.writeFileSync(layoutPath, JSON.stringify({ viewport, workorderColumn: leftBox, stationBoxes, workorderBoxes, statisticsBox, videoBox,
      historyColumn: historyBox, chartsColumn: chartsBox, compactViewport: compactGeometry, legacyReference: legacyGeometry,
      plcObservation: 'two independent loopback handshakes; not production triggers' }, null, 2));
    await testInfo.attach('develop-electron-layout', { path: layoutPath, contentType: 'application/json' });

    for (const name of faults) {
      const fault = buttons.getByRole('button', { name, exact: true });
      await expect(fault).toBeEnabled();
      await fault.click();
      await expect(card.getByText(`不通过：${name}`, { exact: true })).toBeVisible();
    }
    await first.click();
    await expect(card).toContainText(`不通过：${faults[9]}`);
    await expect(card.getByRole('table', { name: '检测结果明细' }).getByRole('row').filter({ hasText: '声压级' }))
      .toContainText('64.50 dB SPL');
    await expect(dashboard.locator('.configured-dashboard-grid canvas')).toHaveCount(5);
    await expect(page.locator('.develop-default-dashboard-grid > section')).toHaveCount(5);
    // A real loopback disconnect must invalidate B's connected observation;
    // A remains independently connected. No application DB operation is sent.
    await secondStation.close();
    secondClosed = true;
    await expect(stations[1].getByRole('status')).toHaveText(/^(正在连接|未连接)$/, { timeout: 12_000 });
    await expect(stations[0].getByRole('status')).toHaveText('待机已连接', { timeout: 12_000 });
    await second.click();
    await expect(history.locator('.develop-run-card').filter({ has: second }).locator('.develop-run-manual-grid')).toHaveCount(0);
    const judged = runFixture('judgment-snapshot', root, env);
    expect(judged.attempts).toBe(beforeJudgments.attempts);
    expect(judged.files).toEqual(beforeJudgments.files);
    expect(judged.runs.find(run => run.run_id === firstRun)).toMatchObject({
      config_id: 101, causal_revision: 8, manual_judgment_revision: 18, judgment_source: 'MANUAL',
      judgment: 'FAIL', fault_type: faults[9],
    });
    expect(judged.runs.filter(run => run.run_id !== firstRun)).toEqual(beforeJudgments.runs.filter(run => run.run_id !== firstRun));

    await close();
    page = await launch();
    await login(page, '操作员');
    const reopenedHistory = page.getByRole('complementary', { name: '结果历史' });
    const reopened = reopenedHistory.locator('.develop-run-card').filter({
      has: page.getByRole('button', { name: `选择运行 ${firstRun}`, exact: true }),
    });
    await expect(reopened.getByText(`不通过：${faults[9]}`, { exact: true })).toBeVisible();
    expect(runFixture('judgment-snapshot', root, env)).toEqual(judged);
    await switchUser(page);
    await login(page, '工程师', 'fixture_engineer');
    const nav = page.getByRole('navigation');
    await nav.getByRole('button', { name: '配置', exact: true }).click();
    await page.locator('.develop-config-list').getByRole('button', { name: configurations[0].name, exact: true }).click();
    const name = page.getByLabel('配置名称', { exact: true });
    await expect(name).toHaveValue(configurations[0].name);
    await name.fill('未确认的更名');
    await nav.getByRole('button', { name: '测试', exact: true }).click();
    const unsaved = page.getByRole('dialog', { name: '配置有未保存的更改' });
    await unsaved.getByRole('button', { name: '取消', exact: true }).click();
    await expect(name).toHaveValue('未确认的更名');
    await expect.poll(() => page.evaluate(async id =>
      (await window.backend.invoke('config.get', { config_id: id })).config.config_name, '101')).toBe(configurations[0].name);
    await name.fill('隔离配置表单验证');
    await page.getByLabel('录音时长（秒）', { exact: true }).fill('6');
    await page.getByLabel('分析时长（秒）', { exact: true }).fill('4');
    await page.getByRole('button', { name: '保存配置', exact: true }).click();
    await expect(page.getByText('配置已保存。', { exact: true })).toBeVisible();
    const savedGlobal = await page.evaluate(id => window.backend.invoke('config.get', { config_id: id }), '101');
    expect(savedGlobal.config).toMatchObject({ config_name: '隔离配置表单验证', record_duration: 6, analysis_duration: 4 });
    expect(runFixture('judgment-snapshot', root, env)).toEqual(judged);
    await close();
    await new Promise(resolve => setImmediate(resolve));
    for (const station of [firstStation, secondStation]) {
      expect(station.problem).toBeNull();
      expect(station.messages.every(message => ['cotp', 'setup'].includes(message.kind))).toBe(true);
    }
    completed = true;
  } finally {
    if (applicationProcess) await applicationProcess.close().catch(() => {});
    if (firstStation) await firstStation.close().catch(() => {});
    if (secondStation && !secondClosed) await secondStation.close().catch(() => {});
    if (firstStation && secondStation) {
      const traces = { a: { messages:firstStation.messages, chunks:firstStation.chunks },
        b: { messages:secondStation.messages, chunks:secondStation.chunks } };
      const tracePath = testInfo.outputPath('loopback-s7-messages.json');
      fs.writeFileSync(tracePath, JSON.stringify(traces, null, 2));
      await testInfo.attach('loopback-s7-messages', { path: tracePath, contentType: 'application/json' });
    }
    if (completed) {
      const resolved = path.resolve(root);
      if (path.dirname(resolved) !== path.resolve(os.tmpdir()) || !path.basename(resolved).startsWith('jingchen-develop-faults-')) {
        throw new Error('refusing to remove a path outside the unique fixture directory');
      }
      fs.rmSync(resolved, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
    } else {
      await testInfo.attach('isolated-fixture-path.txt', { body: root, contentType: 'text/plain' });
      console.error('仅供排查的隔离测试资料保留在 ' + root);
    }
  }
});
