const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const { Worker } = require('node:worker_threads');
const { test, expect } = require('@playwright/test');
const { _electron: electron } = require('playwright');

const repository = path.resolve(__dirname, '..', '..');
const configName = '董源手动录音验收';
const sampleRate = 48_000;
const sourceChannels = [0, 5];
const shutdownTimeout = 40_000;

function realPath(file) {
  return fs.realpathSync(file).toLowerCase();
}

function python(args, env = process.env) {
  const result = spawnSync('python', args, {
    encoding: 'utf8', windowsHide: true, env: { ...env, PYTHONIOENCODING: 'utf-8' },
  });
  expect(result.status, result.stderr || result.stdout || result.error?.message).toBe(0);
  return result.stdout;
}

function processImage(pid) {
  return python(['-c', String.raw`
import ctypes as c
from ctypes import wintypes as w
import sys

kernel = c.WinDLL('kernel32', use_last_error=True)
kernel.OpenProcess.argtypes = [w.DWORD, w.BOOL, w.DWORD]
kernel.OpenProcess.restype = w.HANDLE
kernel.QueryFullProcessImageNameW.argtypes = [w.HANDLE, w.DWORD, w.LPWSTR, c.POINTER(w.DWORD)]
kernel.QueryFullProcessImageNameW.restype = w.BOOL
kernel.CloseHandle.argtypes = [w.HANDLE]
kernel.CloseHandle.restype = w.BOOL
handle = kernel.OpenProcess(0x1000, False, int(sys.argv[1]))
if not handle:
    raise c.WinError(c.get_last_error())
try:
    buffer = c.create_unicode_buffer(32768)
    size = w.DWORD(len(buffer))
    if not kernel.QueryFullProcessImageNameW(handle, 0, buffer, c.byref(size)):
        raise c.WinError(c.get_last_error())
    print(buffer.value)
finally:
    kernel.CloseHandle(handle)
`, String(pid)]).trim();
}

function archiveRows(database, wav = '') {
  return JSON.parse(python(['-c', String.raw`
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import sys

database = Path(sys.argv[1]).resolve(strict=True)
assert database.name == 'fixture.db' and database.parent.name == 'sqlite'
assert database.parents[1].name == 'legacy-fixture'
assert database.parents[2].name.startswith('jingchen-packaged-playwright-')
with closing(sqlite3.connect(database.as_uri() + '?mode=ro', uri=True, timeout=5)) as connection:
    connection.row_factory = sqlite3.Row
    rows = [dict(row) for row in connection.execute('''
        SELECT audio_data_id, barcode, product_model, file_path, sample_rate, analyse_config, record_date
        FROM audio_data_table ORDER BY audio_data_id
    ''')]
if sys.argv[2]:
    for row in rows:
        row['same_wav_file'] = Path(row['file_path']).samefile(sys.argv[2])
print(json.dumps(rows, ensure_ascii=False))
`, database, wav]));
}

function fixtureEnvironment(fixtureRoot, database, scratch) {
  const overrides = /^(APP_DB_PATH|JINGCHEN_BASE_DIR|JINGCHEN_BACKEND_PATH|JINGCHEN_CAPTURE_DIAGNOSTICS|JINGCHEN_E2E_FIXTURE|JINGCHEN_SMOKE_TEST|JINGCHEN_TEST_.*|ELECTRON_RENDERER_URL|ELECTRON_RUN_AS_NODE|VITE_.*|TEMP|TMP)$/i;
  return {
    ...Object.fromEntries(Object.entries(process.env).filter(([name]) => !overrides.test(name))),
    JINGCHEN_BASE_DIR: path.join(fixtureRoot, 'application'), APP_DB_PATH: database, TEMP: scratch, TMP: scratch,
  };
}

async function observePackagedBackend(application, proofPath) {
  return application.evaluate(({ app }, proof) => {
    const { createRequire } = process.getBuiltinModule('module');
    const { realpathSync, writeFileSync } = process.getBuiltinModule('fs');
    const path = process.getBuiltinModule('path');
    const requireApp = createRequire(path.join(app.getAppPath(), 'package.json'));
    const { RustBackend } = requireApp('./dist-electron/backend.js');
    let child;
    let shutdownAcknowledged = false;
    const invoke = RustBackend.prototype.invoke;
    RustBackend.prototype.invoke = function (method, ...args) {
      if (method === 'system.status') child = this.child;
      const reply = invoke.call(this, method, ...args);
      if (method !== 'system.shutdown' || this.child !== child) return reply;
      return reply.then(value => {
        shutdownAcknowledged = value?.ok === true;
        return value;
      });
    };
    globalThis.packagedBackendIdentity = () => ({ pid: child?.pid, spawnfile: child?.spawnfile });
    app.once('will-quit', () => {
      writeFileSync(proof, JSON.stringify({
        shutdownAcknowledged, pid: child?.pid, code: child?.exitCode, signal: child?.signalCode, killed: child?.killed,
      }));
    });
    return {
      packaged: app.isPackaged, pid: process.pid,
      executable: realpathSync(process.execPath), resources: realpathSync(process.resourcesPath),
      profile: realpathSync(app.getPath('userData')),
      backendOverride: process.env.JINGCHEN_BACKEND_PATH ?? null,
      rendererOverride: process.env.ELECTRON_RENDERER_URL ?? null,
    };
  }, proofPath);
}

async function requestNormalQuit(application) {
  await Promise.all([
    application.waitForEvent('close', { timeout: shutdownTimeout }),
    application.evaluate(({ app }) => { setImmediate(() => app.quit()); }),
  ]);
}

async function quitSafely({ application, proofPath, backendPid }) {
  const launcher = application.process();
  await requestNormalQuit(application);
  expect(launcher.exitCode).toBe(0);
  expect(launcher.signalCode).toBeNull();
  expect(JSON.parse(fs.readFileSync(proofPath, 'utf8'))).toEqual({
    shutdownAcknowledged: true, pid: backendPid, code: 0, signal: null, killed: false,
  });
}

async function login(page) {
  await page.getByLabel('权限').selectOption('管理员');
  await page.getByLabel('账号').fill('fixture_admin');
  await page.getByLabel('密码').fill('disposable-dongyuan-password');
  await page.getByRole('button', { name: '登 录' }).click();
  await expect(page.getByRole('navigation', { name: '主导航' }).getByRole('button')).toHaveText([
    '测试', '数据管理', '配置', 'AI管理', '硬件',
  ]);
}

function startRecordingLoad(file, budgetMs) {
  const progress = new Int32Array(new SharedArrayBuffer(2 * Int32Array.BYTES_PER_ELEMENT));
  const worker = new Worker(String.raw`
    const { createHash } = require('node:crypto');
    const fs = require('node:fs');
    const { workerData } = require('node:worker_threads');
    const progress = new Int32Array(workerData.progress);
    const block = Buffer.alloc(256 * 1024, 0x39);
    const fd = fs.openSync(workerData.file, 'wx');
    try {
      let nextWrite = performance.now();
      const deadline = nextWrite + workerData.budgetMs;
      while (performance.now() < deadline && !Atomics.load(progress, 0)) {
        if (performance.now() >= nextWrite) {
          fs.writeSync(fd, block);
          fs.fsyncSync(fd);
          Atomics.add(progress, 1, 1);
          nextWrite = performance.now() + 1000;
        }
        createHash('sha256').update(block).digest();
      }
    } finally {
      fs.closeSync(fd);
    }
  `, { eval: true, workerData: { file, budgetMs, progress: progress.buffer } });
  let failure;
  worker.once('error', error => { failure = error; });
  const exit = new Promise(resolve => worker.once('exit', resolve));
  return {
    writes: () => Atomics.load(progress, 1),
    async stop() {
      Atomics.store(progress, 0, 1);
      const code = await exit;
      if (failure) throw failure;
      expect(code).toBe(0);
    },
  };
}

function readVerifiedCheckpoint(saved, output, expectedFrames) {
  const journalPath = path.join(output, path.basename(saved.manifest_path));
  const wavPath = path.join(output, path.basename(saved.planned_wav_path));
  const { bound_capture: { binding, manifest } } = JSON.parse(fs.readFileSync(journalPath, 'utf8'));
  const frames = manifest.durable_frames;
  if (manifest.phase !== 'capturing' || frames <= 0 || frames >= expectedFrames) return 0;
  expect(binding.request_id).toBe(saved.request_id);
  expect(manifest.header_durable).toBe(true);
  expect(manifest.header_bytes).toBe(58);
  const prefix = Buffer.alloc(frames * sourceChannels.length * 4);
  const fd = fs.openSync(wavPath, 'r');
  try {
    expect(fs.readSync(fd, prefix, 0, prefix.length, manifest.header_bytes)).toBe(prefix.length);
  } finally {
    fs.closeSync(fd);
  }
  expect(manifest.payload_digest).toEqual({ frames, sha256: [...createHash('sha256').update(prefix).digest()] });
  return frames;
}

function readRecording(saved, output, configId, order, frames) {
  const journalPath = path.join(output, path.basename(saved.manifest_path));
  const wavPath = path.join(output, path.basename(saved.planned_wav_path));
  const journal = fs.readFileSync(journalPath);
  const wav = fs.readFileSync(wavPath);
  const { bound_capture: { binding, manifest } } = JSON.parse(journal.toString('utf8'));
  expect(binding.request_id).toBe(saved.request_id);
  expect(manifest).toMatchObject({
    audio_data_id: saved.audio_data_id, phase: 'metadata_committed', audio_complete: true, header_durable: true,
    sample_rate: sampleRate, source_channels: sourceChannels, header_bytes: 58,
    expected_frames: frames, received_frames: frames, written_frames: frames, durable_frames: frames,
    config_snapshot: { config_id: Number(configId), config_name: configName },
    workorder_snapshot: { ...order, trigger_source: 'manual' },
    timing: { approved: true, bounds: {
      timing_quality: 'fresh_source_start', attach_sample: 0, retained_start: 2400, target_frames: frames,
    } },
  });
  const data = wav.subarray(manifest.header_bytes);
  expect(wav.toString('ascii', 0, 4)).toBe('RIFF');
  expect(wav.readUInt32LE(4)).toBe(wav.length - 8);
  expect(wav.readUInt16LE(20)).toBe(3);
  expect(wav.readUInt16LE(22)).toBe(sourceChannels.length);
  expect(wav.readUInt32LE(24)).toBe(sampleRate);
  expect(wav.toString('ascii', 38, 42)).toBe('fact');
  expect(wav.readUInt32LE(46)).toBe(frames);
  expect(wav.toString('ascii', 50, 54)).toBe('data');
  expect(data.length).toBe(frames * sourceChannels.length * 4);
  expect(wav.readUInt32LE(54)).toBe(data.length);
  const sha256 = createHash('sha256').update(data).digest();
  expect(manifest.payload_digest).toEqual({ frames, sha256: [...sha256] });
  return { wavPath, journalPath, wav, journal, sha256: sha256.toString('hex') };
}

test('安装版 Electron 使用包内侧车与旧格式库完成董源录音和重启核验', async () => {
  const packagedExe = process.env.JINGCHEN_PLAYWRIGHT_PACKAGED_EXE;
  test.skip(process.platform !== 'win32' || process.env.JINGCHEN_PLAYWRIGHT_DONGYUAN !== '1' || !packagedExe,
    '需要显式指定 Windows 打包应用 EXE 并启用董源实机');
  const soakMode = process.env.JINGCHEN_PLAYWRIGHT_PACKAGED_SOAK ?? '';
  expect(['', 'idle', 'loaded']).toContain(soakMode);
  const recordSeconds = soakMode ? 120 : 3;
  const frames = sampleRate * recordSeconds;
  test.setTimeout(180_000 + recordSeconds * 1000);
  expect(path.isAbsolute(packagedExe) && path.parse(packagedExe).root.length > 1).toBe(true);
  const executable = fs.realpathSync(packagedExe);
  expect(path.extname(executable).toLowerCase()).toBe('.exe');
  expect(fs.statSync(executable).isFile()).toBe(true);
  const packageDirectory = path.dirname(executable);
  const resources = fs.realpathSync(path.join(packageDirectory, 'resources'));
  const backend = fs.realpathSync(path.join(resources, 'backend', 'jingchen-backend.exe'));
  expect(path.relative(packageDirectory, backend).toLowerCase()).toBe(path.join('resources', 'backend', 'jingchen-backend.exe'));
  expect(fs.statSync(backend).isFile()).toBe(true);

  const tempDirectory = fs.realpathSync(os.tmpdir());
  const root = fs.mkdtempSync(path.join(tempDirectory, 'jingchen-packaged-playwright-'));
  const fixtureRoot = path.join(root, 'legacy-fixture');
  const database = path.join(fixtureRoot, 'sqlite', 'fixture.db');
  const scratch = path.join(root, 'scratch');
  const profile = path.join(root, 'profile');
  const output = path.join(fixtureRoot, 'application', 'data', 'audio');
  fs.mkdirSync(scratch);
  fs.mkdirSync(profile);
  const env = fixtureEnvironment(fixtureRoot, database, scratch);
  let running;
  let load;
  let quitRequested = false;
  let completed = false;
  const startApp = async (proofPath) => {
    quitRequested = false;
    const application = await electron.launch({
      executablePath: executable, cwd: scratch, env,
      args: [`--user-data-dir=${profile}`, '--use-fake-device-for-media-stream'],
    });
    running = application;
    const page = await application.firstWindow();
    await expect(page).toHaveURL('app://desktop/index.html');
    await expect(page.getByRole('button', { name: '直接登录' })).toBeVisible();
    const details = await observePackagedBackend(application, proofPath);
    expect(details).toMatchObject({ packaged: true, backendOverride: null, rendererOverride: null });
    expect(Number.isSafeInteger(details.pid) && details.pid > 0).toBe(true);
    expect(realPath(details.executable)).toBe(realPath(executable));
    expect(realPath(processImage(details.pid))).toBe(realPath(executable));
    expect(realPath(details.resources)).toBe(realPath(resources));
    expect(realPath(details.profile)).toBe(realPath(profile));
    const status = await page.evaluate(() => window.backend.invoke('system.status'));
    expect(status).toMatchObject({
      database: { ready: true, path: expect.any(String) },
      capabilities: { manual_capture: true, scan_trigger: true, capture_diagnostics: false, recording_recovery_lookup: true },
    });
    expect(realPath(status.database.path)).toBe(realPath(database));
    const child = await application.evaluate(() => globalThis.packagedBackendIdentity());
    expect(Number.isSafeInteger(child.pid) && child.pid > 0 && child.pid !== details.pid).toBe(true);
    expect(realPath(child.spawnfile)).toBe(realPath(backend));
    expect(realPath(processImage(child.pid))).toBe(realPath(backend));
    await login(page);
    return { application, page, proofPath, backendPid: child.pid };
  };

  try {
    python([path.join(repository, 'scripts', 'verify_dongyuan_manual_recording.py'),
      '--prepare', fixtureRoot, '--backend', backend, '--test-limit'], env);
    expect(archiveRows(database)).toEqual([]);
    const started = await startApp(path.join(root, 'first-quit.json'));
    const page = started.page;
    await expect(page.locator('.legacy-test-left').getByRole('heading')).toHaveText(['工单输入', '控制面板', '今日数据统计', '视频预览']);
    await expect(page.locator('.legacy-dashboard')).toBeVisible();
    const { choices: [{ config_id: configId, config_name: savedConfigName }] } = await page.evaluate(
      () => window.backend.invoke('test.config_choices'),
    );
    expect(savedConfigName).toBe(configName);
    if (soakMode) {
      const timing = await page.evaluate(async ({ config_id, record_seconds }) => {
        const { config } = await window.backend.invoke('config.get', { config_id });
        const { config_name, record_duration, analysis_duration, analysis_window_offset_ms,
          allow_incomplete_recording_analysis, updated_time } = config;
        return window.backend.invoke('config.update_timing', {
          config_id,
          expected: {
            config_name, record_duration, analysis_duration, analysis_window_offset_ms,
            allow_incomplete_recording_analysis, updated_time,
          },
          timing: {
            record_seconds, analysis_seconds: '3', analysis_window_offset_ms: 0,
            allow_incomplete_recording_analysis: false,
          },
        });
      }, { config_id: configId, record_seconds: String(recordSeconds) });
      expect(timing).toMatchObject({ config_id: configId, changed: true });
      await expect(page.evaluate(config_id => window.backend.invoke('test.check_config', { config_id }), configId))
        .resolves.toMatchObject({ sample_rate: sampleRate, channel_count: sourceChannels.length, record_seconds: recordSeconds });
    }
    const devices = await page.evaluate(() => window.backend.invoke('devices.list'));
    expect(devices).toMatchObject([{
      alias: configName, name: expect.stringMatching(/dongyuan/i), hostapi: expect.stringMatching(/\bwasapi$/i),
      samplerate: sampleRate, channel_count: 6,
    }]);
    const order = { sn: 'PW/PACKAGED-DONGYUAN', model: '打包版实录验收' };
    await page.getByRole('checkbox', { name: configName }).check();
    await page.getByPlaceholder('请输入条码').fill(order.sn);
    await page.getByPlaceholder('请输入产品型号').fill(order.model);
    if (soakMode === 'loaded') {
      load = startRecordingLoad(path.join(scratch, 'concurrent-writes.bin'), recordSeconds * 1000 + 30_000);
      await expect.poll(load.writes, { timeout: 10_000 }).toBeGreaterThan(0);
    }
    const loadWritesBeforeCapture = load?.writes() ?? 0;
    const startedAt = performance.now();
    const elapsedMs = () => Math.round(performance.now() - startedAt);
    await page.getByRole('button', { name: /手动开始/ }).click();
    let saved;
    let previousDurableFrames = 0;
    const observed = {
      capturing_ms: null, preview_ms: null, first_durable_ms: null, checkpoint_updates: 0, verified_checkpoint_frames: 0,
    };
    await expect.poll(async () => {
      saved = await page.evaluate(() => window.backend.invoke('test.capture_status'));
      if (soakMode && saved.job_id) {
        const durable = Number(saved.durable_frames);
        expect(durable).toBeGreaterThanOrEqual(previousDurableFrames);
        expect(durable).toBeLessThanOrEqual(Number(saved.received_frames));
        if (saved.phase === 'capturing') {
          observed.capturing_ms ??= elapsedMs();
          if (observed.preview_ms === null) {
            const preview = await page.evaluate(job_id => window.backend.invoke('test.live_preview', { job_id }), saved.job_id);
            if (preview.snapshot) {
              expect(preview.snapshot.channels.map(channel => channel.source_channel)).toEqual(sourceChannels);
              observed.preview_ms = elapsedMs();
            }
          }
          if (durable > previousDurableFrames) {
            observed.first_durable_ms ??= elapsedMs();
            observed.checkpoint_updates += 1;
            if (observed.verified_checkpoint_frames === 0 && saved.manifest_path && saved.planned_wav_path) {
              observed.verified_checkpoint_frames = readVerifiedCheckpoint(saved, output, frames);
            }
          }
        }
        previousDurableFrames = durable;
      }
      return saved;
    }, { timeout: recordSeconds * 1000 + 25_000, intervals: [100, 125, 250] }).toMatchObject({
      phase: 'record_committed', origin: 'manual', config_id: configId, recorded_barcode: order.sn,
      received_frames: String(frames), durable_frames: String(frames), input_error: null, writing_error: null,
      request_id: expect.any(String), audio_data_id: expect.any(String), manifest_path: expect.any(String), planned_wav_path: expect.any(String),
    });
    if (soakMode) {
      const recordingCommittedMs = elapsedMs();
      const backgroundSyncs = (load?.writes() ?? 0) - loadWritesBeforeCapture;
      if (load) {
        await load.stop();
        load = undefined;
        expect(backgroundSyncs).toBeGreaterThan(recordSeconds / 2);
      }
      expect(observed).toMatchObject({
        capturing_ms: expect.any(Number), preview_ms: expect.any(Number), first_durable_ms: expect.any(Number),
      });
      expect(observed.checkpoint_updates).toBeGreaterThan(10);
      expect(observed.verified_checkpoint_frames).toBeGreaterThan(0);
      console.log(JSON.stringify({
        mode: soakMode, software_observations: observed, recording_committed_ms: recordingCommittedMs,
        background_fsyncs: backgroundSyncs,
      }));
    }
    await expect(page.getByText('录音已入库', { exact: true })).toBeVisible();
    await expect.poll(() => page.evaluate(job_id => window.backend.invoke('test.analysis_status', { job_id })
      .then(status => status.phase), saved.job_id), { timeout: 20_000 }).toMatch(/^(complete|failed)$/);
    const recording = readRecording(saved, output, configId, order, frames);
    const rows = archiveRows(database, recording.wavPath);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({
      audio_data_id: saved.audio_data_id, barcode: order.sn, product_model: order.model,
      same_wav_file: true, sample_rate: sampleRate, analyse_config: configName,
    });

    quitRequested = true;
    await quitSafely(started);
    running = undefined;
    const reopened = await startApp(path.join(root, 'reopened-quit.json'));
    const inactive = await reopened.page.evaluate(() => window.backend.invoke('test.capture_status'));
    expect(inactive).toMatchObject({ job_id: null, phase: 'idle' });
    const receipt = await reopened.page.evaluate(request_id => window.backend.invoke('capture.recovery_lookup', {
      request_id, verify_wav: true,
    }), saved.request_id);
    expect(receipt).toMatchObject({
      found: true, request_id: saved.request_id, audio_data_id: saved.audio_data_id, phase: 'metadata_committed',
      wav_verified: true, audio_complete: true, header_durable: true, metadata_state: 'committed_present',
      expected_frames: String(frames), received_frames: String(frames), written_frames: String(frames), durable_frames: String(frames),
    });
    expect(archiveRows(database, recording.wavPath)).toEqual(rows);
    expect(fs.readFileSync(recording.wavPath).equals(recording.wav)).toBe(true);
    expect(fs.readFileSync(recording.journalPath).equals(recording.journal)).toBe(true);
    quitRequested = true;
    await quitSafely(reopened);
    running = undefined;
    completed = true;
    console.log(`打包版 ${path.basename(executable)} 使用包内生产侧车，董源同步 ${frames} 帧，摘要 ${recording.sha256}，两次正常退出已确认。`);
  } finally {
    if (!completed) console.error(`打包验收资料已保留在 ${root}`);
    try {
      await load?.stop();
    } finally {
      if (running && !quitRequested && running.process().exitCode === null && running.process().signalCode === null) {
        await requestNormalQuit(running);
      }
    }
    if (completed) {
      const resolvedRoot = fs.realpathSync(root);
      expect(path.dirname(resolvedRoot)).toBe(tempDirectory);
      expect(path.basename(resolvedRoot)).toMatch(/^jingchen-packaged-playwright-/);
      fs.rmSync(resolvedRoot, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
    }
  }
});
