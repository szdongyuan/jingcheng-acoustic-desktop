'use strict';

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { test, expect, _electron: electron } = require('@playwright/test');

const desktop = path.dirname(__dirname);
const backend = path.resolve(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const tools = [
  { id: 'bearing', name: '轴承 MotorBearing-Anomaly', threshold: 0.6, timeout: 12000, score: 0.862 },
  { id: 'coil', name: '线圈 StatorWhine-ResNet', threshold: 0.55, timeout: 15000, score: 0.48 },
  { id: 'rotor', name: '转子 RotorImbalance-Conv', threshold: 0.65, timeout: 18000, score: 0.31 },
];
const ordered = [tools[1], tools[2], tools[0]];
const seed = String.raw`
import json, sqlite3, sys
from contextlib import closing
sys.path.insert(0, sys.argv[1])
from develop_fault_fixture import create, fixture_paths, insert_row, REFERENCE
p = fixture_paths(sys.argv[2])
create(p)
tools = json.loads(sys.argv[3])
with closing(sqlite3.connect(p['database'])) as db, db:
    db.execute('PRAGMA foreign_keys=ON')
    db.execute('UPDATE test_config_ai_binding_table SET toolchain_id=NULL')
    db.execute('DELETE FROM ai_toolchain_table')
    for m in tools:
        package = p['root'] / m['id']
        package.mkdir()
        (package / 'model.py').write_text('''import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    result = dict(score=%s, ai_label='fixture')
    response = dict(protocol_version=1, request_id=msg['request']['request_id'], ai_result=result)
    print(json.dumps(dict(message_type='result', request_id=msg['request_id'], response=response)), flush=True)
''' % m['score'], encoding='utf-8')
        insert_row(db, 'ai_toolchain_table', toolchain_id=m['id'], display_name=m['name'], version='1.2', enabled=1,
            entrypoint=f'"{sys.executable}" -I model.py', package_dir=str(package), execution_mode='resident_process',
            default_timeout_ms=5000, params_json='{"decision_threshold":0.7}')
    assert not db.execute('SELECT 1 FROM plc_table WHERE plc_open_state=1').fetchone()

# A historical run is independent of the configuration being edited. Store the
# synthetic review in the run database, not in a mocked preload or renderer.
models = [dict(order=i, toolchain_id=m['id'], display_name=m['name'], is_deciding=m['id']!='rotor',
    score=m['score'], threshold=m['threshold'], passed=m['score']>=m['threshold'], status='success',
    ai_label='fixture', duration_ms=123, error_message=None, is_headline=i==0) for i,m in enumerate(tools)]
strategy = dict(strategy='at_least_n', min_pass_count=2, deciding_count=2, deciding_passed_count=1,
    advisory_count=1, headline_toolchain_id='coil')
rows = [dict(item_key='spl_average', actual_display='64.50 dB SPL', status='OK'),
    dict(item_key='loudness_average', actual_display='3.20 sone', status='OK'),
    dict(item_key='ai', actual_value=0.48, status='NG', constrained=True)]
frozen = dict(schema='analysis-input/v1', config=dict(config_id=101, config_name='故障配置甲', selected_channels=[0,1],
    vibration_view_channel_index=1, input_device_samplerate=48000), workorder=dict(sn='AI-FIXTURE'), channel_mapping={}, analysis={})
review = json.loads(REFERENCE.read_text(encoding='utf-8'))['review']
charts = {'0':review['chart_payload']['4'], '1':review['chart_payload']['7']}
charts['1']['vibration']['channel_index'] = 1
result = dict(displayed_config_id=101, chart_payload=charts, analysis_window=review['analysis_window'],
    summary_payload=dict(rows=rows, ai_models=models, ai_strategy=strategy))
with closing(sqlite3.connect(p['run_db'])) as db, db:
    db.execute('UPDATE run SET config_snapshot_json=?, judgment_source=?, manual_judgment_revision=NULL, fault_type=NULL', (json.dumps(frozen), 'AUTOMATIC'))
    db.execute('UPDATE analysis_attempt SET result_payload_json=?', (json.dumps(dict(judgment='FAIL', result=result)),))
`;

async function checkLayout(container) {
  const problems = await container.evaluate(el => {
    const bad = [];
    const box = el.getBoundingClientRect();
    if (box.left < 0 || box.top < 0 || box.right > innerWidth || box.bottom > innerHeight) bad.push('outside viewport');
    const nodes = el.querySelectorAll('table, tr, th, td, input, button, select, label, .config-ai-scroll, .develop-run-ai-strip, small, .develop-run-ai-role');
    for (const node of [el, ...nodes]) {
      const r = node.getBoundingClientRect();
      if (!r.width || !r.height || r.left < box.left - 1 || r.right > box.right + 1 || r.top < box.top - 1 || r.bottom > box.bottom + 1) {
        bad.push(`clipped ${node.tagName} ${node.textContent}`);
      }
      if (node.scrollWidth > node.clientWidth + 1 || node.scrollHeight > node.clientHeight + 1) bad.push(`overflow ${node.tagName} ${node.textContent}`);
    }
    for (const group of el.querySelectorAll('tr, .develop-run-ai-label, .develop-run-ai-strip, .config-ai-order, .modal-actions, [role=radiogroup]')) {
      let edge = group.getBoundingClientRect().left;
      for (const child of group.children) {
        const r = child.getBoundingClientRect();
        if (r.left < edge - 1 || r.right > group.getBoundingClientRect().right + 1) bad.push(`overlap ${child.textContent}`);
        edge = r.right;
      }
    }
    for (const name of el.querySelectorAll('.develop-run-ai-name')) {
      if (name.clientWidth < 52 || getComputedStyle(name).textOverflow !== 'ellipsis') bad.push('illegible model name');
    }
    return bad;
  });
  expect(problems).toEqual([]);
}

for (const [width, height] of [[1440, 900], [1280, 760]]) {
  test(`multi-AI binding persists and the history card fits at ${width}×${height}`, async () => {
    test.setTimeout(65_000);
    expect(fs.existsSync(backend), 'build:backend:dev required').toBe(true);
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-develop-faults-'));
    let app;
    try {
      const appPath = path.join(root, 'electron-app');
      const application = path.join(root, 'application');
      const scratch = path.join(root, 'scratch');
      const database = path.join(root, 'database', 'settings.db');
      for (const dir of [appPath, scratch, path.dirname(database), path.join(application, 'data')]) fs.mkdirSync(dir, { recursive: true });
      const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
        !/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|PYTHON(PATH|STARTUP)|TEMP|TMP)$/i.test(name)));
      Object.assign(env, { APP_DB_PATH: database, JINGCHEN_BASE_DIR: application, JINGCHEN_BACKEND_PATH: backend,
        JINGCHEN_SMOKE_TEST: '1', PYTHONDONTWRITEBYTECODE: '1', TEMP: scratch, TMP: scratch });
      const result = spawnSync('python', ['-X', 'utf8', '-c', seed, __dirname, root, JSON.stringify(ordered)],
        { cwd: root, env, encoding: 'utf8', windowsHide: true, timeout: 25_000 });
      expect(result.status, result.stderr || result.error?.message).toBe(0);
      for (const name of ['dist', 'dist-electron', 'package.json']) fs.cpSync(path.join(desktop, name), path.join(appPath, name), { recursive: true });
      app = await electron.launch({ executablePath: require('electron'), cwd: root, env,
        args: [appPath, '--disable-gpu', '--use-fake-device-for-media-stream', `--user-data-dir=${path.join(root, 'profile')}`] });
      const errors = [];
      const page = await app.firstWindow();
      page.on('pageerror', error => errors.push(error.message));
      page.on('console', message => { if (message.type() === 'error') errors.push(message.text()); });
      await app.evaluate(({ BrowserWindow }, size) => {
        const win = BrowserWindow.getAllWindows()[0];
        win.webContents.setBackgroundThrottling(false);
        if (win.isMaximized()) win.unmaximize();
        win.setContentSize(size.width, size.height);
        if (!win.isVisible()) win.showInactive();
      }, { width, height });
      await expect.poll(() => page.evaluate(() => [innerWidth, innerHeight])).toEqual([width, height]);
      const status = await page.evaluate(() => window.backend.invoke('system.status'));
      expect(status.database.schema).toBe('develop');
      expect(path.resolve(status.database.path).toLowerCase()).toBe(database.toLowerCase());
      await page.getByLabel('权限').selectOption('管理员');
      await page.getByLabel('账号').fill('fixture_admin');
      await page.getByLabel('密码').fill('fixture-only-password');
      await page.getByRole('button', { name: '登 录' }).click();
      const nav = page.getByRole('navigation', { name: '主导航' });
      await nav.getByRole('button', { name: '配置', exact: true }).click();
      await page.locator('.develop-config-list').getByRole('button', { name: '故障配置甲' }).click();
      const open = page.getByTestId('config-ai-open');
      await open.click();
      const dialog = page.getByRole('dialog', { name: 'AI 绑定', exact: true });
      const master = dialog.getByLabel('启用 AI 分析', { exact: true });
      const save = dialog.getByTestId('config-ai-save');
      const rows = dialog.locator('tbody tr');
      const field = (name, i = 0) => dialog.locator(`[name="${name}${i ? `_${i}` : ''}"]`);
      await master.check();
      await field('toolchain_id').selectOption('bearing');
      await expect(dialog.getByRole('radio', { name: '全部通过才 OK' })).toBeChecked();
      const add = dialog.getByRole('button', { name: '+ 添加模型' });
      await add.click();
      await add.click();
      await expect(rows).toHaveCount(3);
      await expect(dialog.getByRole('columnheader')).toHaveCount(7);
      for (const [i, tool] of tools.entries()) {
        await expect(field('toolchain_id', i)).toHaveValue(tool.id);
        await field('decision_threshold', i).fill(String(tool.threshold));
        await field('timeout_ms', i).fill(String(tool.timeout));
      }
      await field('is_deciding_2').uncheck();
      await rows.nth(1).getByText('↑', { exact: true }).click();
      await rows.nth(1).getByText('↓', { exact: true }).click();
      const least = dialog.getByRole('radio', { name: '至少 N 个通过' });
      await least.check();
      await field('min_pass_count').fill('3');
      await expect(save).toBeDisabled();
      await field('min_pass_count').fill('2');
      await field('decision_threshold', 1).fill('1.1');
      await expect(rows.nth(1)).toHaveClass(/row-error/);
      await expect(dialog.locator('#cfgValidationSummary')).toBeVisible();
      await expect(save).toBeDisabled();
      await checkLayout(dialog);
      await field('decision_threshold', 1).fill('0.65');
      await expect(save).toBeEnabled();
      await save.click();
      await expect(dialog).toHaveCount(0);
      await open.click();
      await expect(master).toBeChecked();
      await expect(least).toBeChecked();
      await expect(field('min_pass_count')).toHaveValue('2');
      await expect(dialog.getByText('共 3 个 · 启用 3 · 决定项 2')).toBeVisible();
      await expect(rows).toHaveCount(3);
      for (const [i, tool] of ordered.entries()) {
        await expect(field('toolchain_id', i)).toHaveValue(tool.id);
        await expect(field('decision_threshold', i)).toHaveValue(String(tool.threshold));
        await expect(field('timeout_ms', i)).toHaveValue(String(tool.timeout));
        await expect(field(`is_deciding_${i}`)).toBeChecked({ checked: tool.id !== 'rotor' });
        await expect(field(`model_enabled_${i}`)).toBeChecked();
      }
      await checkLayout(dialog);
      await dialog.getByRole('button', { name: '取消' }).click();
      await page.getByRole('button', { name: '选择使用配置' }).click();
      const chooser = page.getByRole('dialog', { name: '配置选择' });
      await chooser.getByRole('checkbox', { name: '故障配置甲' }).check();
      await chooser.getByRole('button', { name: '确定', exact: true }).click();
      await expect(chooser).toHaveCount(0);
      await nav.getByRole('button', { name: '测试', exact: true }).click();
      const card = page.getByTestId('develop-run-history').locator('.develop-run-card').filter({ hasText: 'AI-FIXTURE' });
      const table = card.getByRole('table', { name: '检测结果明细' });
      await expect(table).toHaveCount(1);
      await expect(card.locator('.develop-run-ai-strip')).toHaveText(/策略：至少 2 个通过.*PLC 主评分：0\.480/);
      const ai = table.locator('tbody tr').filter({ hasText: 'AI ·' });
      await expect(ai).toHaveCount(3);
      await expect(ai.locator('th')).toHaveText(ordered.map(m => `AI · ${m.name}${m.id === 'rotor' ? '仅参考' : '决定项'}`));
      await expect(ai.locator('td:nth-child(2)')).toHaveText(['0.480', '0.310', '0.862']);
      await expect(ai.locator('td:last-child')).toHaveText(['NG', 'NG·参考', 'OK']);
      const measurements = card.locator('.develop-run-measurements');
      await checkLayout(measurements);
      // Exercise the narrow end of the rail as well as the actual desktop layout.
      await card.evaluate(el => { el.style.width = '300px'; });
      await checkLayout(measurements);
      const proc = app.process();
      await app.close();
      app = undefined;
      expect(proc.exitCode).toBe(0);
      expect(errors).toEqual([]);
    } finally {
      try { await app?.close(); }
      finally { fs.rmSync(root, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 }); }
    }
  });
}
