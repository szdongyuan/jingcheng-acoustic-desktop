'use strict';

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { createHash } = require('node:crypto');
const { spawnSync } = require('node:child_process');
const { test, expect, _electron: electron } = require('@playwright/test');

const desktop = path.dirname(__dirname);
const backend = path.resolve(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const archiveHeaders = ['选择', '运行编号', '接收时间', 'SN', '产品型号', '扭矩', 'AI评分', '判定', '判定来源', '故障类型', '查看分析结果', '回放', '删除'];
const archiveActions = ['刷新', '导入音频分析', '全选', '选当前页', '清空选择', '导出', 'AI 模型推理', '批量修改故障类型', '批量删除'];
const mockV1 = String.raw`
import json, struct, sys, time, wave
for line in sys.stdin:
    msg = json.loads(line)
    request = msg['request']
    assert request['protocol_version'] == 1 and request['context']['archive_ai'] is True
    assert request['params']['decision_threshold'] == 0.60
    segment, = request['segments']
    assert segment['channels'] == [0] and segment['source_channels'] == [0]
    assert request['window_info'] == dict(final_window_offset_ms=0, final_window_duration_ms=3.0)
    with wave.open(segment['audio_path'], 'rb') as wav:
        assert wav.getnchannels() == 1 and wav.getnframes() == 3
        assert struct.unpack('<hhh', wav.readframes(3)) == (102, 103, 104)
    n = int(request['test_run_id'].split('_')[-1])
    score, raw_label = (0.60, 'NG') if n % 2 == 0 else (0.48, 'OK')
    time.sleep(0.085)
    print(json.dumps(dict(message_type='result', request_id=msg['request_id'], response=dict(
        protocol_version=1, request_id=request['request_id'], ai_result=dict(score=score, ai_label=raw_label)))), flush=True)
`;
const seed = String.raw`
import json, sqlite3, struct, sys, wave
from contextlib import closing
sys.path.insert(0, sys.argv[1])
from develop_fault_fixture import create, fixture_paths, insert_row

p = fixture_paths(sys.argv[2])
create(p)
package = p['root'] / 'v1-tool'
package.mkdir()
(package / 'mock.py').write_text(sys.argv[3], encoding='utf-8')
with closing(sqlite3.connect(p['database'])) as db, db:
    db.execute('UPDATE ai_toolchain_table SET display_name=?, entrypoint=?, package_dir=?, execution_mode=?, default_timeout_ms=?, params_json=?',
        ('隔离 V1 模型', f'"{sys.executable}" -I mock.py', str(package), 'resident_process', 5000, '{"decision_threshold": 0.7}'))
    insert_row(db, 'ai_toolchain_table', toolchain_id='disabled', display_name='停用模型', enabled=0,
        entrypoint='not-executed', package_dir=str(package))
    assert db.execute('SELECT count(*) FROM plc_table WHERE plc_open_state=1').fetchone() == (0,)

with closing(sqlite3.connect(p['run_db'])) as db, db:
    db.execute('PRAGMA foreign_keys=ON')
    for table in ['analysis_attempt', 'audio', 'run']:
        db.execute('DELETE FROM ' + table)
    for n in range(1, 24):
        run_id = f'ARCHIVE{n:03d}_20260101_0000{n:02d}_{n:06d}'
        stamp = f'2026-01-01T00:00:{n:02d}.000000Z'
        judgment = 'FAIL' if n % 2 == 0 else 'PASS'
        snapshot = json.dumps(dict(workorder=dict(sn=f'ARCHIVE-SN-{n:03d}', model='隔离电机'),
            config=dict(vibration_channel_indices=[0 if n == 23 else 1]),
            channel_mapping=dict(schema='audio-channel-map/v1', channel_order=[0]),
            analysis=dict(window_start_seconds=0.002, window_end_seconds=0.005)))
        wav_path = p['application'] / 'data' / f'source-{n}.wav'
        with wave.open(str(wav_path), 'wb') as wav:
            wav.setparams((1, 2, 1000, 8, 'NONE', 'not compressed'))
            wav.writeframes(struct.pack('<8h', *range(100, 108)))
        audio_id = f'00000000-0000-4000-8000-{1000 + n:012d}'
        insert_row(db, 'run', run_id=run_id, ingress_kind='CAPTURED', trigger_source='PLC',
            config_id=101, hardware_id=5, causal_revision=1, config_snapshot_json=snapshot,
            hardware_snapshot_json='{}', calibration_snapshot_json='{}', state='SUCCEEDED',
            judgment=judgment, judgment_source='MANUAL', fault_type='历史故障不得改' if judgment == 'FAIL' else None,
            manual_judgment_revision=1, judged_at=stamp, terminal_code='COMPLETED', accepted_at=stamp, terminal_at=stamp, updated_at=stamp)
        insert_row(db, 'audio', audio_id=audio_id, save_job_id=f'00000000-0000-4000-8000-{2000 + n:012d}',
            run_id=run_id, source_kind='CAPTURED_AUDIO', source_identity=run_id, content_revision=1,
            final_path=str(wav_path), container_format='WAV_PCM', sample_rate_hz=1000, channel_count=1, frame_count=8,
            duration_ms=8, byte_size=wav_path.stat().st_size, closed_verified_at=stamp, created_at=stamp)
        insert_row(db, 'analysis_attempt', attempt_id=f'00000000-0000-4000-8000-{3000 + n:012d}', run_id=run_id,
            audio_id=audio_id, attempt_kind='INITIAL', state='SUCCEEDED', judgment=judgment,
            result_payload_json='{"result":{"ai_score":0.77}}', queued_at=stamp, started_at=stamp, terminal_at=stamp, updated_at=stamp)
`;
const inspect = String.raw`
import json, sqlite3, sys
from pathlib import Path
with sqlite3.connect(Path(sys.argv[1]).as_uri() + '?mode=ro', uri=True) as db:
    print(json.dumps(db.execute('SELECT run_id, judgment, judgment_source, fault_type FROM run ORDER BY run_id').fetchall()))
`;
const verifyReports = String.raw`
import csv, sys, zipfile
from pathlib import Path
csv_path, xlsx_path = map(Path, sys.argv[1:])
assert csv_path.read_bytes().startswith(b'\xef\xbb\xbf')
with csv_path.open(encoding='utf-8-sig', newline='') as source:
    rows = list(csv.DictReader(source))
assert len(rows) == 23
rows = {row['SN']: row for row in rows}
assert rows['ARCHIVE-SN-001']['原存档判定'] == 'OK'
assert rows['ARCHIVE-SN-001']['新AI判定'] == 'NG'
assert rows['ARCHIVE-SN-002']['原存档判定'] == 'NG'
assert rows['ARCHIVE-SN-002']['新AI判定'] == 'OK'
assert float(rows['ARCHIVE-SN-002']['本次阈值']) == 0.6
with zipfile.ZipFile(xlsx_path) as workbook:
    assert workbook.testzip() is None
    names = workbook.read('xl/workbook.xml').decode()
    assert '对比明细' in names and '汇总统计' in names
    assert b'ARCHIVE-SN-001' in workbook.read('xl/worksheets/sheet1.xml')
`;

function python(code, args, env, cwd) {
  const result = spawnSync('python', ['-X', 'utf8', '-c', code, ...args], { cwd, env, encoding: 'utf8', windowsHide: true, timeout: 25_000 });
  expect(result.status, result.stderr || result.error?.message || 'Python fixture failed').toBe(0);
  return result.stdout;
}

async function shell(page) {
  return page.evaluate(() => {
    const selectors = ['.legacy-topbar', '.industrial-statusbar', '.develop-archive-actions', '.develop-archive-filters', '.develop-archive-table', '.develop-management-pagination'];
    return Object.fromEntries(selectors.map(selector => {
      const el = document.querySelector(selector);
      const { x, y, width, height } = el.getBoundingClientRect();
      return [selector, { x, y, width, height, overflow: el.scrollWidth - el.clientWidth }];
    }));
  });
}

async function expectModalLayout(page, modal) {
  const problems = await modal.evaluate(el => {
    const bad = [];
    const bounds = el.getBoundingClientRect();
    if (bounds.left < 0 || bounds.top < 0 || bounds.right > innerWidth || bounds.bottom > innerHeight) bad.push('modal outside viewport');
    if (document.scrollingElement.scrollWidth > innerWidth) bad.push('document horizontally scrolls');
    for (const node of [el, ...el.querySelectorAll('header, .archive-ai-body, footer, table, .archive-ai-table')]) {
      if (node.scrollWidth > node.clientWidth + 1) bad.push(`${node.tagName} horizontally scrolls`);
    }
    for (const node of el.querySelectorAll('header button, footer button, th, select, input, [role="progressbar"]')) {
      const r = node.getBoundingClientRect();
      if (r.width && (r.left < bounds.left - 1 || r.right > bounds.right + 1 || r.top < bounds.top - 1 || r.bottom > bounds.bottom + 1)) bad.push(`${node.textContent || node.tagName} clipped`);
    }
    return bad;
  });
  expect(problems).toEqual([]);
  expect(await page.evaluate(() => document.querySelectorAll('[role="dialog"]').length)).toBe(1);
}

test.skip(process.platform !== 'win32', '需要 Windows develop Electron 后端');
for (const [width, height] of [[1440, 900], [1280, 760]]) {
  test(`archive inference and native report wiring preserve the shell at ${width}×${height}`, async ({}, testInfo) => {
    test.setTimeout(65_000);
    expect(fs.existsSync(backend), 'Run npm --prefix desktop run build:backend:dev first').toBe(true);
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-develop-faults-'));
    let app;
    try {
      const appPath = path.join(root, 'electron-app');
      const application = path.join(root, 'application');
      const scratch = path.join(root, 'scratch');
      const database = path.join(root, 'database', 'settings.db');
      const runDb = path.join(application, 'data', 'run_v2.db');
      for (const dir of [appPath, scratch, path.dirname(database), path.dirname(runDb)]) fs.mkdirSync(dir, { recursive: true });
      const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
        !/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|PYTHON(PATH|STARTUP)|TEMP|TMP)$/i.test(name)));
      Object.assign(env, { APP_DB_PATH: database, JINGCHEN_BASE_DIR: application, JINGCHEN_BACKEND_PATH: backend,
        JINGCHEN_SMOKE_TEST: '1', PYTHONDONTWRITEBYTECODE: '1', TEMP: scratch, TMP: scratch });
      python(seed, [__dirname, root, mockV1], env, root);
      const judgments = () => JSON.parse(python(inspect, [runDb], env, root));
      const dbBefore = judgments();
      expect(dbBefore).toHaveLength(23);
      const protectedFiles = [runDb, ...Array.from({ length: 23 }, (_, i) => path.join(path.dirname(runDb), `source-${i + 1}.wav`))];
      const hashes = () => protectedFiles.map(p => createHash('sha256').update(fs.readFileSync(p)).digest('hex'));
      for (const name of ['dist', 'dist-electron', 'package.json']) fs.cpSync(path.join(desktop, name), path.join(appPath, name), { recursive: true });
      const csv = path.join(root, 'comparison.csv');
      const xlsx = path.join(root, 'comparison.xlsx');
      app = await electron.launch({ executablePath: require('electron'), cwd: root, env,
        args: [appPath, '--disable-gpu', '--use-fake-device-for-media-stream', `--user-data-dir=${path.join(root, 'profile')}`] });
      const page = await app.firstWindow();
      // Only the OS picker boundary is intercepted; preload, IPC, the real backend,
      // AI child, and both atomic exporters run without replacement.
      await app.evaluate(({ BrowserWindow, dialog }, options) => {
        const win = BrowserWindow.getAllWindows()[0];
        win.webContents.setBackgroundThrottling(false);
        if (win.isMaximized()) win.unmaximize();
        win.setContentSize(options.width, options.height);
        if (!win.isVisible()) win.showInactive();
        globalThis.pickerCalls = [];
        const targets = [null, options.csv, options.xlsx];
        dialog.showSaveDialog = async (owner, settings) => {
          globalThis.pickerCalls.push({ ...settings, owned: owner === win });
          const filePath = targets.shift();
          return filePath ? { canceled: false, filePath } : { canceled: true };
        };
      }, { width, height, csv, xlsx });
      await expect.poll(() => page.evaluate(() => [innerWidth, innerHeight])).toEqual([width, height]);
      const status = await page.evaluate(() => window.backend.invoke('system.status'));
      expect(status.database.schema).toBe('develop');
      expect(path.resolve(status.database.path).toLowerCase()).toBe(database.toLowerCase());
      expect(status.capabilities.develop_archive_ai_inference).toBe(true);
      await page.getByLabel('权限').selectOption('工程师');
      await page.getByLabel('账号').fill('fixture_engineer');
      await page.getByLabel('密码').fill('fixture-only-password');
      await page.getByRole('button', { name: '登 录' }).click();
      const nav = page.getByRole('navigation', { name: '主导航' });
      await nav.getByRole('button', { name: '数据管理', exact: true }).click();
      const archive = page.getByRole('region', { name: '数据管理', exact: true });
      const inArchive = name => archive.getByRole('button', { name, exact: true });
      const archiveTable = archive.getByRole('table', { name: '运行记录' });
      await expect(archiveTable.getByRole('columnheader')).toHaveText(archiveHeaders);
      await expect(archive.locator('.develop-archive-actions button')).toHaveText(archiveActions);
      await expect(archive.getByRole('form', { name: '数据管理查询' })).toBeVisible();
      await expect(inArchive('AI 模型推理')).toHaveAttribute('title', '请先勾选至少 1 条历史运行记录');
      await archive.getByLabel('每页').selectOption('20');
      await expect(archiveTable.locator('tbody tr')).toHaveCount(20);
      await expect(archiveTable.locator('tbody tr').first().locator('td').nth(6)).toHaveText('0.770');
      await inArchive('全选').click();
      await expect(archive.getByText('已选 23 条', { exact: true })).toBeVisible();
      await inArchive('下一页').click();
      await expect(archiveTable.getByRole('checkbox', { checked: true })).toHaveCount(3);
      const before = await shell(page);
      for (const [selector, r] of Object.entries(before)) {
        expect(r.width, selector).toBeGreaterThan(0);
        expect(r.x + r.width, selector).toBeLessThanOrEqual(width);
        expect(r.y + r.height, selector).toBeLessThanOrEqual(height);
        expect(r.overflow, selector).toBeLessThanOrEqual(1);
      }
      const beforeHashes = hashes();
      await inArchive('AI 模型推理').click();
      const modal = page.getByRole('dialog', { name: 'AI 模型批量推理' });
      const action = name => modal.getByRole('button', { name, exact: true });
      await expect(modal.getByText(/已选历史运行：23 条/)).toBeVisible();
      const model = modal.getByRole('combobox', { name: 'AI 模型工具链' });
      await model.selectOption('fixture-tool');
      await expect(model.locator('option[value="disabled"]')).toBeDisabled();
      await expect(modal.getByRole('radio', { name: '主声学通道（默认推荐）' })).toBeChecked();
      await modal.getByRole('radio', { name: '按物理通道号指定（CH1–CH8）' }).check();
      await modal.getByRole('combobox', { name: '指定通道' }).selectOption('8');
      await modal.getByRole('radio', { name: '复用原配置推理通道' }).check();
      await modal.getByRole('radio', { name: '主声学通道（默认推荐）' }).check();
      await modal.getByRole('checkbox', { name: '临时覆盖本次推理阈值' }).check();
      await modal.getByRole('spinbutton', { name: '本次推理阈值' }).fill('0.60');
      await expectModalLayout(page, modal);
      await testInfo.attach('setup', { body: await page.screenshot(), contentType: 'image/png' });
      expect(await shell(page)).toEqual(before);
      await action('开始推理 (23 条)').click();
      const progress = modal.getByRole('progressbar');
      await expect(progress).toBeVisible();
      await expect(progress).toHaveAttribute('aria-valuenow', /^[1-9]\d?$/);
      await expect(action('关闭')).toBeDisabled();
      await expect(nav.getByRole('button', { name: '测试', exact: true })).toBeDisabled();
      await expect(page.getByRole('button', { name: '用户 ▾', exact: true })).toBeDisabled();
      await page.keyboard.press('Escape');
      await expect(modal).toBeVisible();
      await expectModalLayout(page, modal);
      await expect(modal.getByText('✓ 历史原存档未发生任何修改')).toBeVisible({ timeout: 18_000 });
      await expect(modal.getByText('0.60（临时覆盖）', { exact: true })).toBeVisible();
      for (const name of ['全部 (23)', '仅看差异 (22)', '原 OK → 新 NG (11)', '原 NG → 新 OK (11)', '跳过 / 失败 (1)']) await expect(action(name)).toBeVisible();
      const table = modal.getByRole('table', { name: 'AI 批量推理对比明细' });
      await expect(table.getByRole('columnheader')).toHaveCount(9);
      await expect(table.getByText('ARCHIVE-SN-023', { exact: true })).toBeVisible();
      await expectModalLayout(page, modal);
      await testInfo.attach('results', { body: await page.screenshot(), contentType: 'image/png' });
      await action('下一页').click();
      await expect(table.getByText('ARCHIVE-SN-001', { exact: true })).toBeVisible();
      await action('跳过 / 失败 (1)').click();
      await expect(table.getByText('原记录没有可用的声学通道')).toBeVisible();
      await action('全部 (23)').click();
      await modal.getByRole('searchbox').fill('archive-sn-002');
      const match = table.getByRole('row').filter({ hasText: 'ARCHIVE-SN-002' });
      await expect(match).toContainText('原 NG → 新 OK');
      await expect(match).toContainText('0.77');
      await expect(match).toContainText('0.60');
      await action('导出对比 CSV').click();
      await expect(action('导出对比 CSV')).toBeEnabled();
      await expect(modal.getByText('✓ 已保存对比报告')).toHaveCount(0);
      expect(fs.existsSync(csv)).toBe(false);
      for (const name of ['导出对比 CSV', '导出对比 Excel (.xlsx)']) {
        await action(name).click();
        await expect(modal.getByText('✓ 已保存对比报告')).toBeVisible({ timeout: 15_000 });
      }
      const calls = await app.evaluate(() => globalThis.pickerCalls);
      expect(calls.map(call => [call.owned, call.title, call.filters[0].extensions])).toEqual(
        ['csv', 'csv', 'xlsx'].map(ext => [true, '导出 AI 批量推理对比报告', [ext]]));
      for (const call of calls) expect(call.defaultPath).toMatch(new RegExp(`^AI批量推理对比_\\d{8}_\\d{6}\\.${call.filters[0].extensions[0]}$`));
      python(verifyReports, [csv, xlsx], env, root);
      await action('关闭').click();
      await expect(modal).toHaveCount(0);
      await expect(inArchive('AI 模型推理')).toBeFocused();
      expect(await shell(page)).toEqual(before);
      await expect(archiveTable.getByRole('columnheader')).toHaveText(archiveHeaders);
      await expect(archive.locator('.develop-archive-actions button')).toHaveText(archiveActions);
      expect(judgments()).toEqual(dbBefore);
      expect(hashes()).toEqual(beforeHashes);
      const proc = app.process();
      await app.close();
      app = undefined;
      expect(proc.exitCode).toBe(0);
    } finally {
      try { await app?.close(); }
      finally { fs.rmSync(root, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 }); }
    }
  });
}
