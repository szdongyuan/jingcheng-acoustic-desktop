'use strict';

// Test the native-save adapter with the normal Electron preload and an empty,
// disposable develop run database. No capture or PLC connection is started.
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { test, expect, _electron: electron } = require('@playwright/test');

const desktop = path.dirname(__dirname);
const configuredBackend = process.env.JINGCHEN_DEVELOP_TEST_BACKEND;
if (configuredBackend && !path.isAbsolute(configuredBackend)) throw new Error('JINGCHEN_DEVELOP_TEST_BACKEND 须为绝对路径');
const backend = configuredBackend || path.resolve(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const pair = {
  run_id: '00000000-0000-4000-8000-000000000081',
  audio_id: '00000000-0000-4000-8000-000000000082',
};

test.skip(process.platform !== 'win32', '需要 Windows develop Electron 后端');

test('the native dialog only accepts trusted, same-login audio export requests', async () => {
  test.setTimeout(60_000);
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-develop-faults-'));
  const appPath = fs.mkdtempSync(path.join(root, 'electron-app-'));
  const profile = fs.mkdtempSync(path.join(root, 'electron-profile-'));
  const scratch = path.join(root, 'scratch');
  const application = path.join(root, 'application');
  const databaseDir = path.join(root, 'database');
  fs.mkdirSync(scratch);
  fs.mkdirSync(databaseDir);
  fs.mkdirSync(path.join(application, 'data'), { recursive: true });
  const database = path.join(databaseDir, 'settings.db');
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
    !/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|PYTHON(PATH|STARTUP)|TEMP|TMP)$/i.test(name)));
  Object.assign(env, {
    APP_DB_PATH: database,
    JINGCHEN_BASE_DIR: application,
    JINGCHEN_BACKEND_PATH: backend,
    JINGCHEN_SMOKE_TEST: '1',
    PYTHONDONTWRITEBYTECODE: '1',
    TEMP: scratch,
    TMP: scratch,
  });
  const seeded = spawnSync('python', [path.join(__dirname, 'develop_fault_fixture.py'), 'create', root], {
    env, cwd: root, encoding: 'utf8', windowsHide: true, timeout: 20_000,
  });
  expect(seeded.status, seeded.stderr || seeded.error?.message).toBe(0);
  for (const name of ['dist', 'dist-electron', 'package.json']) {
    fs.cpSync(path.join(desktop, name), path.join(appPath, name), { recursive: true });
  }
  const app = await electron.launch({
    executablePath: require('electron'),
    cwd: root,
    env,
    args: [appPath, '--disable-gpu', '--use-fake-device-for-media-stream', `--user-data-dir=${profile}`],
  });
  const processHandle = app.process();
  try {
    await app.evaluate(({ dialog }) => {
      const picker = { calls: [], hold: false, finish: null, original: dialog.showSaveDialog };
      globalThis.developAudioTestPicker = picker;
      dialog.showSaveDialog = async (...args) => {
        picker.calls.push(args.at(-1));
        if (picker.hold) return new Promise(resolve => { picker.finish = resolve; });
        return { canceled: true, filePath: undefined };
      };
    });
    const window = await app.firstWindow();
    const status = await window.evaluate(() => window.backend.invoke('system.status'));
    expect(status.database.schema).toBe('develop');
    expect(path.resolve(status.database.path).toLowerCase()).toBe(database.toLowerCase());
    await expect(window.getByLabel('权限')).toHaveValue('操作员');
    await expect(window.getByLabel('账号')).toHaveCount(0);
    await expect(window.getByLabel('密码')).toHaveCount(0);
    await window.getByRole('button', { name: '直接登录' }).click();
    await expect(window.getByRole('navigation', { name: '主导航' })).toBeVisible();

    const target = path.join(scratch, 'must-not-be-created.zip');
    const direct = await window.evaluate(async ({ method, request }) => {
      try {
        await window.backend.invoke(method, request);
        return null;
      } catch (error) {
        return error.message;
      }
    }, { method: 'develop.export_run_audio', request: { ...pair, target_zip: target } });
    expect(direct).toContain('不允许此操作');
    const ticket = await window.evaluate(async request => {
      try {
        await window.backend.invoke('develop.export_run_audio_ticket', request);
        return null;
      } catch (error) {
        return error.message;
      }
    }, pair);
    expect(ticket).toContain('不允许此操作');
    const forcePath = await window.evaluate(request => window.backend.exportDevelopRunAudio(request),
      { ...pair, target_zip: target });
    expect(forcePath).toMatchObject({ ok: false, error: { code: 'INVALID_REQUEST', requestMayHaveBeenSent: false } });
    expect(await app.evaluate(() => globalThis.developAudioTestPicker.calls)).toEqual([]);

    const cancelled = await window.evaluate(request => window.backend.exportDevelopRunAudio(request), pair);
    expect(cancelled).toEqual({ ok: true, value: { cancelled: true } });
    expect(await app.evaluate(() => globalThis.developAudioTestPicker.calls)).toEqual([
      expect.objectContaining({ title: '导出运行录音', filters: [{ name: 'ZIP 文件', extensions: ['zip'] }] }),
    ]);

    await app.evaluate(() => { globalThis.developAudioTestPicker.hold = true; });
    const pending = window.evaluate(request => window.backend.exportDevelopRunAudio(request), pair);
    await expect.poll(() => app.evaluate(() => typeof globalThis.developAudioTestPicker.finish)).toBe('function');
    await window.evaluate(async () => {
      await window.backend.invoke('auth.logout');
      await window.backend.invoke('auth.login', {
        username: '', password: '', role: '操作员',
      });
    });
    await app.evaluate((_electron, filePath) =>
      globalThis.developAudioTestPicker.finish({ canceled: false, filePath }), target);
    expect(await pending).toMatchObject({
      ok: false, error: { code: 'AUTH_SESSION_CHANGED', requestMayHaveBeenSent: false },
    });
    expect(fs.existsSync(target)).toBe(false);
  } finally {
    await app.evaluate(({ dialog }) => {
      const picker = globalThis.developAudioTestPicker;
      if (picker) {
        picker.finish?.({ canceled: true, filePath: undefined });
        dialog.showSaveDialog = picker.original;
      }
    });
    await app.close();
  }
  expect(processHandle.exitCode).toBe(0);
});


const nativeFixture = process.env.JINGCHEN_DEVELOP_WASAPI_FIXTURE;
const sameWindowsPath = (actual, expected) => path.resolve(actual).toLowerCase() === path.resolve(expected).toLowerCase();
const { createHash } = require('node:crypto');
const hashFile = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');

function cleanDatabaseCopy(source, destination) {
  expect(fs.lstatSync(source).isFile()).toBe(true);
  for (const suffix of ['-wal', '-shm', '-journal']) expect(fs.existsSync(source + suffix)).toBe(false);
  fs.copyFileSync(source, destination, fs.constants.COPYFILE_EXCL);
}

function nativeFacts(database, runDatabase, receipt, options) {
  const code = String.raw`
import json, sqlite3, sys
from contextlib import closing
from pathlib import Path

settings, runtime, run_id, audio_id = sys.argv[1:]
with closing(sqlite3.connect(Path(settings).as_uri() + "?mode=ro", uri=True)) as db:
    db.row_factory = sqlite3.Row
    # The renderer may ask for standby status. This fixture must not open a PLC.
    assert db.execute("SELECT count(*) FROM plc_table WHERE plc_open_state=1").fetchone()[0] == 0
    with closing(sqlite3.connect(Path(runtime).as_uri() + "?mode=ro", uri=True)) as runs:
        runs.row_factory = sqlite3.Row
        row, = runs.execute("""SELECT r.config_id,r.ingress_kind,r.state,r.judgment,r.judgment_source,r.fault_type,
          r.accepted_at,r.config_snapshot_json,r.hardware_snapshot_json,a.source_kind,a.container_format,
          a.final_path,a.sample_rate_hz,a.channel_count,a.frame_count,a.byte_size
          FROM run r JOIN audio a ON a.run_id=r.run_id WHERE r.run_id=? AND a.audio_id=?""",
          (run_id, audio_id)).fetchall()
    name, = db.execute("SELECT config_name FROM test_config_table WHERE config_id=?", (row["config_id"],)).fetchone()
    facts = dict(row)
    config = json.loads(facts.pop("config_snapshot_json"))
    native = json.loads(facts.pop("hardware_snapshot_json"))["capture_artifacts"]
    assert native["run_id"] == run_id and native["audio_id"] == audio_id
    assert facts["state"] == "SUCCEEDED" and facts["ingress_kind"] == "CAPTURED"
    assert facts["source_kind"] == "CAPTURED_AUDIO"
    assert (facts["container_format"], native["sample_format"]) in (
        ("WAV_PCM", "PCM_S16LE"), ("WAV_IEEE_FLOAT", "IEEE_FLOAT32LE"), ("WAV_IEEE_FLOAT", "FLOAT32"))
    assert config["analysis"].get("toolchain") is None
    binding = config["config"].get("ai_binding")
    assert binding is None or binding.get("enabled") in (False, 0)
    workorder = config["workorder"]
    def text(*keys):
        return next((workorder[key].strip() for key in keys
          if isinstance(workorder.get(key), str) and workorder[key].strip()), "")
    print(json.dumps({**facts, "config_name":name, "channel_order":config["channel_mapping"]["channel_order"],
      "sn":text("sn", "sn_code"), "model":text("model", "product_model")}))
`;
  const result = spawnSync('python', ['-X', 'utf8', '-c', code, database, runDatabase, receipt.run_id, receipt.audio_id], options);
  expect(result.status, result.stderr || result.error?.message).toBe(0);
  return JSON.parse(result.stdout);
}

function createOfflinePcm24(file) {
  const rate = 48000;
  const frames = 48000;
  const frameBytes = 6;
  const pcm = Buffer.alloc(44 + frames * frameBytes);
  pcm.write('RIFF', 0, 'ascii');
  pcm.writeUInt32LE(pcm.length - 8, 4);
  pcm.write('WAVEfmt ', 8, 'ascii');
  pcm.writeUInt32LE(16, 16);
  pcm.writeUInt16LE(1, 20);
  pcm.writeUInt16LE(2, 22);
  pcm.writeUInt32LE(rate, 24);
  pcm.writeUInt32LE(rate * frameBytes, 28);
  pcm.writeUInt16LE(frameBytes, 32);
  pcm.writeUInt16LE(24, 34);
  pcm.write('data', 36, 'ascii');
  pcm.writeUInt32LE(pcm.length - 44, 40);
  for (let frame = 0; frame < frames; frame += 1) {
    pcm.writeIntLE((frame * 17) % 10000 - 5000, 44 + frame * frameBytes, 3);
    pcm.writeIntLE(2000 - (frame * 7) % 4000, 47 + frame * frameBytes, 3);
  }
  fs.writeFileSync(file, pcm, { flag: 'wx' });
  return pcm;
}

function verifyNativeZip(target, recordings, options) {
  const code = String.raw`
import hashlib, json, re, struct, sys, unicodedata, zipfile
from pathlib import Path

_INVALID_SN_CHARS = frozenset('<>:"/\\|?*')
_RESERVED_NAMES = frozenset({"CON", "PRN", "AUX", "NUL"} | {f"COM{i}" for i in range(1, 10)} | {f"LPT{i}" for i in range(1, 10)})

def sanitize_sn_segment(sn):
    value = "".join("_" if c in _INVALID_SN_CHARS or unicodedata.category(c) == "Cc" else c for c in sn.strip())
    value = re.sub(r"_+", "_", value).rstrip(" .") or "无SN"
    if value.split(".", 1)[0].upper() in _RESERVED_NAMES:
        value = f"_{value}"
    return value[:48].rstrip(" .") or "无SN"

def record_directory(sequence, sn):
    return f"records/{sequence:06d}_{sanitize_sn_segment(sn)}"

def validate_declared_members(*, root_manifest, record_manifests, members):
    root = json.loads(root_manifest)
    declared = {"export_manifest.json"}
    if root.get("artifacts", {}).get("excel"):
        declared.add(root["artifacts"]["excel"])
    if root.get("artifacts", {}).get("database"):
        declared.add(root["artifacts"]["database"])
    for entry in root.get("records", []):
        mpath = entry["manifest"]
        assert mpath in record_manifests, mpath
        declared.add(mpath)
        rec = json.loads(record_manifests[mpath])
        for ch in rec.get("audio", {}).get("channels", []):
            declared.add(ch["path"])
        if rec.get("current", {}).get("path"):
            declared.add(rec["current"]["path"])
    assert declared == members, (declared ^ members)

def verify_wav(raw, container, rate, frames, channels):
    tag, width, header = (1, 2, 44) if container == "WAV_PCM" else (3, 4, 58)
    assert raw[:4] == b"RIFF" and raw[8:16] == b"WAVEfmt "
    assert struct.unpack_from("<I", raw, 4)[0] + 8 == len(raw)
    align = channels * width
    assert struct.unpack_from("<HHIIHH", raw, 20) == (tag, channels, rate, rate * align, align, width * 8)
    if tag == 3:
        assert raw[38:42] == b"fact" and struct.unpack_from("<II", raw, 42) == (4, frames)
    assert raw[header - 8:header - 4] == b"data"
    size, = struct.unpack_from("<I", raw, header - 4)
    end = header + size
    assert size == frames * align and end <= len(raw)
    if end < len(raw):
        assert raw[end:end + 4] == b"LIST" and raw[end + 8:end + 12] == b"INFO"
        assert end + 8 + struct.unpack_from("<I", raw, end + 4)[0] == len(raw)
    return raw[header:end], width

target, recordings_json = sys.argv[1:]
recordings = json.loads(recordings_json)
members, expected_records, verified = ["export_manifest.json"], [], []
for sequence, item in enumerate(recordings, 1):
    receipt, facts = item["receipt"], item["facts"]
    rate, frames, channels = receipt["sample_rate_hz"], receipt["frames"], receipt["channels"]
    raw = Path(item["source"]).read_bytes()
    assert len(raw) == facts["byte_size"]
    original, _ = verify_wav(raw, facts["container_format"], rate, frames, len(channels))
    assert hashlib.sha256(original).hexdigest() == receipt["pcm16_sha256"]
    directory = record_directory(sequence, facts["sn"])
    record_path = directory + "/manifest.json"
    paths = [f"{directory}/audio/CH{channel+1}.wav" for channel in channels]
    members.extend([record_path, *paths])
    expected_records.append({"sequence":sequence,"run_id":receipt["run_id"],"directory":directory,"manifest":record_path})
    verified.append((receipt, facts, rate, frames, channels, original, record_path, paths))
count, files = len(verified), sum(len(entry[-1]) for entry in verified)
with zipfile.ZipFile(target, "r") as archive:
    assert archive.testzip() is None
    assert archive.namelist() == members
    root = archive.read("export_manifest.json")
    docs = {record["manifest"]:archive.read(record["manifest"]) for record in expected_records}
    validate_declared_members(root_manifest=root, record_manifests=docs, members=set(members))
    root = json.loads(root)
    assert root["schema"] == "jingcheng-run-export-package/v2"
    assert root["options"] == {"excel":False,"audio":True,"database":False,"current_csv":False}
    assert root["counts"] == {"selected_runs":count,"exported_runs":count,"skipped_runs":0,"audio_runs_emitted":count,
      "audio_runs_skipped":0,"audio_files_emitted":files,"current_runs_emitted":0,"current_runs_skipped":0}
    assert root["records"] == expected_records
    for receipt, facts, rate, frames, channels, original, record_path, paths in verified:
        record = json.loads(docs[record_path])
        assert record["schema"] == "jingcheng-run-export-record/v2"
        assert record["run"] == {"run_id":receipt["run_id"],"accepted_at":facts["accepted_at"],"sn":facts["sn"],"model":facts["model"]}
        assert record["outcome"] == {"result":{"PASS":"OK","FAIL":"NG"}[facts["judgment"]],"judgment":facts["judgment"],
          "judgment_source":facts["judgment_source"],"fault_type":facts["fault_type"]}
        assert record["ai"] == {"score":None,"label":None}
        assert record["audio"] == {"selected":True,"status":"exported","reason":None,"sample_rate_hz":rate,"frame_count":frames,
          "channels":[{"position":index,"source_channel":channel,"path":path}
           for index,(channel,path) in enumerate(zip(channels,paths,strict=True),1)]}
        for column, name in enumerate(paths):
            member = archive.read(name)
            actual, width = verify_wav(member, facts["container_format"], rate, frames, 1)
            frame_width = width * len(channels)
            expected = bytearray(width * frames)
            for byte in range(width):
                expected[byte::width] = original[width * column + byte::frame_width]
            assert actual == bytes(expected)
            assert hashlib.sha256(actual).digest() == hashlib.sha256(expected).digest()
`;
  const result = spawnSync('python', ['-X', 'utf8', '-c', code, target, JSON.stringify(recordings)], options);
  expect(result.status, result.stderr || result.error?.message).toBe(0);
}

function verifiedSource(fixture, receipt) {
  expect(receipt.analysis?.fixture_judgment).toMatch(/^(PASS|FAIL)$/);
  expect(receipt.config_id).toMatch(/^[1-9]\d*$/);
  expect(receipt.run_id).toMatch(/^([a-f0-9-]{36}|[A-Za-z0-9][A-Za-z0-9_-]{0,47}_\d{8}_\d{6}_[A-Z0-9]{6})$/);
  expect(receipt.audio_id).toMatch(/^[a-f0-9-]{36}$/);
  expect(path.isAbsolute(receipt.path)).toBe(true);
  expect(fs.lstatSync(receipt.path).isFile()).toBe(true);
  const source = fs.realpathSync(receipt.path);
  expect(sameWindowsPath(path.dirname(source), path.join(fixture, 'data', 'run_audio'))).toBe(true);
  const journal = path.join(path.dirname(source), path.parse(source).name + '.JCR');
  expect(fs.lstatSync(journal).isFile()).toBe(true);
  return { source, journal, receipt };
}

test('data management filters, reviews and exports the exact verified native recording', async () => {
  test.skip(!nativeFixture, '需要已录制并分析的独立董源 WASAPI 夹具');
  test.setTimeout(90_000);
  expect(path.isAbsolute(nativeFixture)).toBe(true);
  const fixture = fs.realpathSync(nativeFixture);
  expect(path.basename(fixture)).toMatch(/^jingchen-develop-dongyuan-[a-z0-9_]+$/i);
  const verification = path.join(fixture, 'verification.json');
  const receipt = JSON.parse(fs.readFileSync(verification, 'utf8')).Wasapi;
  const recordings = [verifiedSource(fixture, receipt)];
  if (receipt.scanner?.analysis) recordings.push(verifiedSource(fixture, receipt.scanner));

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-run-audio-export-'));
  const appPath = fs.mkdtempSync(path.join(root, 'electron-app-'));
  const profile = fs.mkdtempSync(path.join(root, 'electron-profile-'));
  const runtime = path.join(root, 'data');
  fs.mkdirSync(runtime);
  const originalSettings = path.join(fixture, 'fixture-settings.db');
  const originalRunDb = path.join(fixture, 'data', 'run_v2.db');
  const database = path.join(root, 'settings.db');
  const runDb = path.join(runtime, 'run_v2.db');
  cleanDatabaseCopy(originalSettings, database);
  cleanDatabaseCopy(originalRunDb, runDb);
  fs.cpSync(path.join(fixture, 'data', 'run_results'), path.join(runtime, 'run_results'), { recursive: true });
  // The SQLite snapshots continue to reference the original anchored WAV/JCR.
  // No process in the fixture uses the original configuration or run DB path.
  const guarded = [verification, originalSettings, originalRunDb, ...recordings.flatMap(({ source, journal }) => [source, journal])];
  const before = guarded.map(hashFile);
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
    !/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|PYTHON(PATH|STARTUP)|TEMP|TMP)$/i.test(name)));
  Object.assign(env, {
    APP_DB_PATH: database,
    JINGCHEN_BASE_DIR: root,
    JINGCHEN_BACKEND_PATH: backend,
    JINGCHEN_SMOKE_TEST: '1',
    PYTHONDONTWRITEBYTECODE: '1',
    TEMP: root,
    TMP: root,
  });
  const python = { env, cwd: path.dirname(desktop), encoding: 'utf8', windowsHide: true, timeout: 20_000 };
  for (const recording of recordings) {
    const { receipt, source } = recording;
    const facts = nativeFacts(database, runDb, receipt, python);
    expect(String(facts.config_id)).toBe(receipt.config_id);
    expect(facts.judgment).toBe(receipt.analysis.fixture_judgment);
    expect(facts.channel_order).toEqual(receipt.channels);
    expect(sameWindowsPath(facts.final_path, source)).toBe(true);
    expect([facts.sample_rate_hz, facts.frame_count, facts.channel_count])
      .toEqual([receipt.sample_rate_hz, receipt.frames, receipt.channels.length]);
    recording.facts = facts;
  }
  const { facts } = recordings[0];
  for (const name of ['dist', 'dist-electron', 'package.json']) {
    fs.cpSync(path.join(desktop, name), path.join(appPath, name), { recursive: true });
  }
  const output = path.join(root, 'verified-record.zip');
  const batchOutput = path.join(root, 'verified-records.zip');
  const offlineSource = path.join(root, 'offline-pcm24.wav');
  const offlinePcm = createOfflinePcm24(offlineSource);
  const app = await electron.launch({
    executablePath: require('electron'), cwd: root, env,
    args: [appPath, '--disable-gpu', '--use-fake-device-for-media-stream', `--user-data-dir=${profile}`],
  });
  const processHandle = app.process();
  try {
    await app.evaluate(({ dialog }, filePath) => {
      const original = dialog.showSaveDialog;
      const picker = { calls: [], original, filePath };
      globalThis.developAudioTestPicker = picker;
      dialog.showSaveDialog = async (...args) => {
        picker.calls.push(args.at(-1));
        return { canceled: false, filePath: picker.filePath };
      };
    }, output);
    const window = await app.firstWindow();
    const status = await window.evaluate(() => window.backend.invoke('system.status'));
    expect(status.database.schema).toBe('develop');
    expect(sameWindowsPath(status.database.path, database)).toBe(true);
    expect(status.capabilities.develop_run_audio_export).toBe(true);
    await window.getByRole('button', { name: '直接登录' }).click();
    await expect(window.getByRole('navigation', { name: '主导航' })).toBeVisible();

    await window.getByRole('button', { name: '数据管理', exact: true }).click();
    const archive = window.getByRole('region', { name: '数据管理', exact: true });
    const label = `选择运行 ${receipt.run_id}`;
    const selectRun = runId => archive.getByRole('checkbox', { name: `选择运行 ${runId}`, exact: true });
    const query = archive.getByRole('button', { name: '查询', exact: true });
    const sn = archive.getByLabel('SN 码', { exact: true });
    await sn.fill('NO-RECORD-FOR-THIS-SN');
    await query.click();
    await expect(archive.getByText('没有符合条件的运行。', { exact: true })).toBeVisible();
    expect(facts.sn).not.toBe('');
    await sn.fill(facts.sn.toLowerCase());
    const localSecond = new Date(Date.parse(facts.accepted_at) + 8 * 3600_000).toISOString().slice(0, 19);
    const start = archive.getByRole('checkbox', { name: '开始', exact: true });
    const end = archive.getByRole('checkbox', { name: '结束', exact: true });
    await start.check();
    await end.check();
    await archive.getByLabel('开始时间', { exact: true }).fill(localSecond);
    await archive.getByLabel('结束时间', { exact: true }).fill(localSecond);
    await archive.locator('.develop-management-pagination select').selectOption('100');
    await query.click();
    const selected = selectRun(receipt.run_id);
    await selected.check();
    const row = archive.getByRole('row').filter({ has: window.getByRole('checkbox', { name: label, exact: true }) });
    await row.getByRole('button', { name: '查看分析结果', exact: true }).click();
    const history = window.getByRole('dialog', { name: '历史分析结果', exact: true });
    await expect(history.locator('canvas').first()).toBeVisible({ timeout: 15_000 });
    await history.getByRole('button', { name: '关闭', exact: true }).click();

    await row.getByRole('button', { name: `回放运行 ${receipt.run_id}`, exact: true }).click();
    const replay = window.getByRole('dialog', { name: '录音回放', exact: true });
    await expect(replay.getByRole('button', { name: '播放录音', exact: true })).toBeEnabled();
    await replay.getByRole('button', { name: '关闭', exact: true }).click();

    const save = archive.getByRole('button', { name: '导出', exact: true });
    await expect(save).toBeEnabled();
    expect(fs.existsSync(output)).toBe(false);
    await save.click();
    // This status is rendered only after main validates the returned
    // run/audio IDs and exact path against the user's native dialog result.
    await expect(archive.getByText('录音 ZIP 已保存。', { exact: true })).toBeVisible({ timeout: 25_000 });
    expect(await app.evaluate(() => globalThis.developAudioTestPicker.calls)).toEqual([
      expect.objectContaining({ title: '导出运行录音', filters: [{ name: 'ZIP 文件', extensions: ['zip'] }] }),
    ]);
    expect(fs.lstatSync(output).isFile()).toBe(true);
    verifyNativeZip(output, recordings.slice(0, 1), python);

    if (recordings.length > 1) {
      await app.evaluate((_electron, filePath) => { globalThis.developAudioTestPicker.filePath = filePath; }, batchOutput);
      await sn.fill('');
      await start.uncheck();
      await end.uncheck();
      await query.click();
      await expect(archive.getByText('已选 0 条', { exact: true })).toBeVisible();
      for (const recording of recordings) await selectRun(recording.receipt.run_id).check();
      await expect(archive.getByText('已选 2 条', { exact: true })).toBeVisible();
      expect(fs.existsSync(batchOutput)).toBe(false);
      await save.click();
      await expect(archive.getByText('已将 2 条录音保存到同一个 ZIP。', { exact: true })).toBeVisible({ timeout: 25_000 });
      expect(fs.lstatSync(batchOutput).isFile()).toBe(true);
      verifyNativeZip(batchOutput, recordings, python);
    }

    expect(status.capabilities.develop_offline_import).toBe(true);
    await app.evaluate(({ dialog }, filePath) => {
      globalThis.developOriginalOpenDialog = dialog.showOpenDialog;
      dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [filePath] });
    }, offlineSource);
    await archive.getByRole('button', { name: '导入音频分析', exact: true }).click();
    const importing = window.getByRole('dialog', { name: '导入 WAV', exact: true });
    const configuration = importing.getByRole('combobox', { name: /目标配置/ });
    await expect(configuration).toBeEnabled();
    await configuration.selectOption(receipt.config_id);
    await importing.getByRole('button', { name: '选择 WAV 文件', exact: true }).click();
    await expect(importing.getByText('PCM 24 位', { exact: true })).toBeVisible();
    const assignments = importing.locator('.imported-audio-mapping select');
    await expect(assignments).toHaveCount(2);
    for (const channel of [0, 1]) {
      await assignments.nth(channel).selectOption('chart');
    }
    await importing.getByRole('button', { name: '导入 WAV', exact: true }).click();
    await expect(importing.getByText('录音已保存，待分析', { exact: true })).toBeVisible({ timeout: 20_000 });
    await importing.getByRole('button', { name: '关闭', exact: true }).last().click();
    const fetched = await window.evaluate(() => window.backend.invoke('runs.archive'));
    const imported = fetched.entries.find(row => row.ingress_kind === 'IMPORTED');
    expect(imported).toMatchObject({ config_id: receipt.config_id,
      audio: { source_kind: 'IMPORTED_SOURCE', container_format: 'WAV_PCM', sample_rate_hz: 48000, channel_count: 2, frame_count: '48000' } });
    const readImportedRun = () => window.evaluate(async runId => {
      const result = await window.backend.invoke('runs.archive');
      return result.entries.find(row => row.run_id === runId);
    }, imported.run_id);
    await expect.poll(readImportedRun, { timeout: 25_000 }).toMatchObject({
      state: 'NO_RESULT', judgment: null,
      latest_attempt: { attempt_kind: 'INITIAL', audio_id: imported.audio.audio_id, state: 'NO_RESULT', audio_matches_run: true },
    });
    const initialAttempt = (await readImportedRun()).latest_attempt.attempt_id;
    const managedWav = path.join(runtime, 'run_audio', `${imported.run_id}.wav`);
    expect(fs.readFileSync(managedWav)).toEqual(offlinePcm);
    expect(fs.readFileSync(offlineSource)).toEqual(offlinePcm);

    expect(status.capabilities.develop_import_preview).toBe(true);
    await sn.fill('');
    await start.uncheck();
    await end.uncheck();
    await query.click();
    const importedRow = archive.getByRole('row').filter({
      has: window.getByRole('checkbox', { name: `选择运行 ${imported.run_id}`, exact: true }),
    });
    await importedRow.getByRole('button', { name: '声学预览', exact: true }).click();
    const preview = window.getByRole('dialog', { name: '离线录音声学预览', exact: true });
    await expect(preview.locator('canvas').first()).toBeVisible({ timeout: 30_000 });
    await preview.getByRole('button', { name: '关闭', exact: true }).click();
    expect(await readImportedRun()).toMatchObject({
      audio: imported.audio, state: 'NO_RESULT', latest_attempt: { attempt_id: initialAttempt },
    });
    expect(fs.readFileSync(managedWav)).toEqual(offlinePcm);
  } finally {
    try {
      await app.evaluate(({ dialog }) => {
        if (globalThis.developAudioTestPicker) dialog.showSaveDialog = globalThis.developAudioTestPicker.original;
        if (globalThis.developOriginalOpenDialog) dialog.showOpenDialog = globalThis.developOriginalOpenDialog;
      });
    } finally {
      await app.close();
      expect(guarded.map(hashFile)).toEqual(before);
    }
  }
  expect(processHandle.exitCode).toBe(0);
  console.log('Verified native audio-only ZIP', output);
  if (recordings.length > 1) console.log('Verified native batch audio ZIP', batchOutput);
});
