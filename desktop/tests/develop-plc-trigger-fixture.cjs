'use strict';

// Run only with a disposable Dongyuan overlap fixture and the backend's Cargo
// test executable. The PLC endpoints are local S7 fixtures. The Rust test
// deliberately opens the Dongyuan input and retains its files in fixtureRoot.
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const { randomUUID } = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { createInterface } = require('node:readline');
const { fakeStation } = require('./fake-s7.cjs');
const { MEMORY_BYTES, OFFSETS, SEED, runAlternating, verifyAlternating } = require('./develop-plc-alternating.cjs');

const LOOPBACK = '127.0.0.1';
const TEST_NAME = 'develop_loopback_stations_capture_dongyuan_on_observed_edges';
const PREPARE_TEST = 'prepare_develop_factory_loopback_fixture';
const TEST_DEADLINE_MS = 120_000;
const MODES = new Map([
  [undefined, 'read-only'],
  ['--verify-reset', 'confirmed'],
  ['--lose-reset-ack', 'lost'],
  ['--verify-result', 'result'],
  ['--verify-electron', 'electron'],
  ['--verify-electron-staggered', 'electron-staggered'],
  ['--verify-electron-alternating', 'electron-alternating'],
]);
const RESET_WRITES = [
  { kind: 'bit', address: 1, value: true },
  { kind: 'bit', address: 0, value: false },
];
const WORKORDERS = [
  { station: 'Fixture PLC A', sn: 'PLC-A', model: 'MOTOR-A', speed: 1234.5 },
  { station: 'Fixture PLC B', sn: 'PLC-B', model: 'MOTOR-B', speed: -2345.25 },
];

function realInput(argument, kind) {
  assert.ok(argument && path.isAbsolute(argument), kind + ' must be an absolute path');
  return fs.realpathSync(argument);
}

function regularChild(directory, leaf) {
  const file = path.join(directory, leaf);
  assert.ok(fs.lstatSync(file).isFile(), file + ' must be a regular file');
  return file;
}

function fixtureRuns(root) {
  const fixture = JSON.parse(fs.readFileSync(regularChild(root, 'verification.json'), 'utf8'));
  const runs = fixture.Wasapi?.overlap?.runs;
  assert.ok(Array.isArray(runs) && runs.length === 2, 'fixture needs both verified WASAPI overlap configurations');
  const configs = runs.map(run => run.config_id);
  assert.ok(configs.every(id => typeof id === 'string' && /^[1-9]\d{0,18}$/.test(id)
    && BigInt(id) <= 9223372036854775807n), 'fixture config IDs must be canonical positive SQLite integers');
  assert.notEqual(configs[0], configs[1], 'fixture needs two distinct configurations');
  return runs;
}

function createSettingsCopy(root, scratch, configs, stations, mode) {
  const original = regularChild(root, 'fixture-settings.db');
  for (const suffix of ['-wal', '-shm', '-journal']) {
    assert.ok(!fs.existsSync(original + suffix), 'settings fixture must be closed before copying');
  }
  const database = path.join(scratch, 'fixture-settings.db');
  fs.copyFileSync(original, database, fs.constants.COPYFILE_EXCL);
  const seed = String.raw`
import sqlite3
import sys
import json
import random
import wave
from array import array
from contextlib import closing
from pathlib import Path

database, host, left_config, right_config, left_port, right_port, mode, fixture_ai, score_seed, offsets_json = sys.argv[1:]
path = Path(database)
if (host != "127.0.0.1" or not path.is_absolute() or
        not path.parent.name.startswith("plc-trigger-fixture-") or
        not path.parent.parent.name.startswith("jingchen-develop-dongyuan-") or
        path.name != "fixture-settings.db"):
    raise ValueError("PLC fixtures require an isolated scratch database and IPv4 loopback")
if mode not in ("read-only", "confirmed", "lost", "result", "staggered", "alternating"):
    raise ValueError("invalid PLC fixture mode")
with closing(sqlite3.connect(path.as_uri() + "?mode=rw", uri=True)) as db, db:
    db.execute("PRAGMA foreign_keys=ON")
    if db.execute("SELECT 1 FROM plc_table LIMIT 1").fetchone() is not None:
        raise ValueError("original fixture must not contain PLC routes")
    db.execute("""CREATE TABLE IF NOT EXISTS plc_field_offset_table(
        plc_id INTEGER PRIMARY KEY, start_signal_offset TEXT, current_value_offset TEXT,
        rotation_speed_offset TEXT, sn_code_offset TEXT, product_model_offset TEXT,
        res_testing_signal_offset TEXT, res_finish_signal_offset TEXT, res_error_code_offset TEXT,
        res_sn_code_offset TEXT, res_result_offset TEXT, res_score_offset TEXT, res_spl_offset TEXT,
        res_loudness_offset TEXT, res_vibrate_data_offset TEXT, res_ai_score_offset TEXT,
        res_product_model_offset TEXT, res_spl_limit_up_offset TEXT, res_spl_limit_down_offset TEXT,
        res_loudness_limit_up_offset TEXT, res_loudness_limit_down_offset TEXT,
        res_vibrate_limit_up_offset TEXT, res_vibrate_limit_down_offset TEXT,
        res_ai_score_limit_down_offset TEXT)""")
    ids = []
    for letter, config, port in zip(("A", "B"), (left_config, right_config),
                                    (int(left_port), int(right_port)), strict=True):
        if not 1024 <= port <= 65535:
            raise ValueError("invalid fixture PLC listener port")
        plc_id = db.execute("""INSERT INTO plc_table(
            plc_name, plc_ip, plc_rack, plc_slot, plc_db_number, plc_poll_interval_ms,
            plc_reconnect_interval_ms, plc_open_state) VALUES (?, ?, 0, 1, 1, 20, 1000, 1)""",
            ("Fixture PLC " + letter, f"{host}:{port}")).lastrowid
        db.execute("""INSERT INTO plc_field_offset_table(
            plc_id, start_signal_offset, rotation_speed_offset, sn_code_offset, product_model_offset)
            VALUES (?, '0.0', '2.0', '6.0', '32.0')""", (plc_id,))
        if mode != "read-only":
            db.execute("""UPDATE plc_field_offset_table SET res_testing_signal_offset='0.1',
                res_finish_signal_offset='0.2', res_result_offset='0.3', res_error_code_offset='72.0',
                res_sn_code_offset='84.0' WHERE plc_id=?""", (plc_id,))
        changed = db.execute("UPDATE test_config_table SET plc_id=? WHERE config_id=? AND plc_id IS NULL",
                             (plc_id, int(config))).rowcount
        if changed != 1:
            raise ValueError("each fixture config must exist and have no prior PLC binding")
        if mode in ("result", "staggered", "alternating"):
            db.execute("UPDATE plc_field_offset_table SET res_spl_offset='108.0' WHERE plc_id=?", (plc_id,))
            if letter == "B":
                db.execute("UPDATE test_config_table SET scan_triggers_test=1 WHERE config_id=?", (int(config),))
            changed = db.execute("""UPDATE channel_config_table
                SET spl_average_upper_enabled=1, spl_average_upper_limit=150.0
                WHERE config_id=?""", (int(config),)).rowcount
            if changed != 2:
                raise ValueError("each overlap configuration must have its two calibrated channel settings")
        if mode == "alternating":
            offsets = json.loads(offsets_json)
            columns = {item[1] for item in db.execute("PRAGMA table_info(plc_field_offset_table)")}
            if set(offsets) != columns - {"plc_id"}:
                raise ValueError("all fixture PLC address fields must be populated")
            fields = ",".join('"' + name + '"=?' for name in offsets)
            db.execute(f"UPDATE plc_field_offset_table SET {fields} WHERE plc_id=?", (*offsets.values(), plc_id))
            selected_json, = db.execute("SELECT selected_channels FROM test_config_table WHERE config_id=?", (int(config),)).fetchone()
            acoustic, vibration = json.loads(selected_json)
            if acoustic == vibration:
                raise ValueError("expected distinct physical inputs for acoustic measurements and vibration")
            db.execute("UPDATE test_config_table SET vibration_view_channel_index=? WHERE config_id=?", (vibration, int(config)))
            changed = db.execute("""UPDATE channel_config_table
                SET stft_score_enabled=1, loudness_unit='sone', loudness_average_upper_enabled=1, loudness_average_upper_limit=500
                WHERE config_id=? AND channel_index=?""", (int(config), acoustic)).rowcount
            if changed != 1:
                raise ValueError("missing acoustic channel configuration")
            if letter == "A":
                package = path.parent / "isolated-stress-ai"
                package.mkdir()
                control = path.parent / "alternating-control"
                control.mkdir()
                (package / "stress_ai.py").write_bytes(Path(fixture_ai).read_bytes())
                entrypoint = f'"{Path(sys.executable).resolve(strict=True)}" -I stress_ai.py --seed {score_seed} --delay-ms 0 --control-dir "{control}"'
                db.execute("""INSERT INTO ai_toolchain_table(
                    toolchain_id, display_name, version, entrypoint, package_dir,
                    protocol_version, execution_mode, default_timeout_ms, params_json, enabled,
                    description, created_time, updated_time)
                    VALUES ('fixture-stress-ai', 'Disposable alternating fixture', '1', ?, ?, 1,
                    'resident_process', 20000, '{}', 1, '', '2026-01-01 00:00:00', '2026-01-01 00:00:00')""", (entrypoint, str(package)))
            db.execute("""INSERT INTO test_config_ai_binding_table(
                config_id, enabled, toolchain_id, timeout_ms, params_json, updated_time)
                VALUES (?, 1, 'fixture-stress-ai', NULL, '{}', '2026-01-01 00:00:00')""", (int(config),))
        if mode == "staggered" and letter == "A":
            db.execute("UPDATE plc_field_offset_table SET res_ai_score_offset='112.0' WHERE plc_id=?", (plc_id,))
            package = path.parent / "isolated-resident-ai"
            package.mkdir()
            (package / "fixture.py").write_text('''
import hashlib, json, pathlib, struct, sys, time
for line in sys.stdin:
    message = json.loads(line)
    assert message["message_type"] == "analyze"
    request = message["request"]
    assert request["request_id"] == message["request_id"]
    assert request["context"]["workorder"]["sn"] == "PLC-A"
    assert request["window_info"] == {"final_window_offset_ms":100, "final_window_duration_ms":500}
    segment = request["segments"][0]
    assert segment["channels"] == [0, 1] and segment["source_channels"] == [1, 0]
    assert segment["metadata"]["window_start_frame"] == 4800
    assert segment["metadata"]["window_end_frame_exclusive"] == 28800
    saved = pathlib.Path(segment["audio_path"]).read_bytes()
    assert saved[:4] == b"RIFF" and saved[38:42] == b"fact" and saved[50:54] == b"data"
    assert struct.unpack_from("<HHI", saved, 20) == (3, 2, 48000)
    size, = struct.unpack_from("<I", saved, 54)
    frames, = struct.unpack_from("<I", saved, 46)
    pcm = saved[58:58 + size]
    assert len(pcm) == size == frames * 8
    assert hashlib.sha256(pcm).hexdigest() == segment["metadata"]["pcm16_sha256"]
    artifacts = pathlib.Path(message["artifacts_dir"])
    (artifacts / "waiting").touch(exist_ok=False)
    deadline = time.monotonic() + 12
    while not (artifacts / "release").is_file():
        assert time.monotonic() < deadline
        time.sleep(0.025)
    response = {"protocol_version":1, "request_id":request["request_id"],
                "test_run_id":request["test_run_id"], "audio_id":segment["segment_id"],
                "ai_result":{"ai_label":"NG", "score":0.9, "extra":{"channel_index":0}}}
    print(json.dumps({"message_type":"result", "request_id":request["request_id"],
                      "response":response}), flush=True)
''', encoding="utf-8")
            entrypoint = f'"{Path(sys.executable).resolve(strict=True)}" -I fixture.py'
            db.execute("""INSERT INTO ai_toolchain_table(
                toolchain_id, display_name, version, entrypoint, package_dir,
                protocol_version, execution_mode, default_timeout_ms, params_json, enabled,
                description, created_time, updated_time)
                VALUES ('fixture-ai', 'Disposable resident fixture', '1', ?, ?, 1,
                'resident_process', 20000, '{"decision_threshold":0.8}', 1, '',
                '2026-01-01 00:00:00', '2026-01-01 00:00:00')""", (entrypoint, str(package)))
            db.execute("""INSERT INTO test_config_ai_binding_table(
                config_id, enabled, toolchain_id, timeout_ms, params_json, updated_time)
                VALUES (?, 1, 'fixture-ai', NULL, '{}', '2026-01-01 00:00:00')""", (int(config),))
            golden_dir = path.parent.parent / "data" / "golden_samples" / f"config_{config}"
            golden_dir.mkdir(parents=True)
            golden = golden_dir / "fixture-reference.wav"
            noise = random.Random(2026)
            with wave.open(str(golden), "wb") as reference:
                reference.setparams((1, 2, 48000, 24000, "NONE", "not compressed"))
                reference.writeframes(array("h", (noise.randrange(-2000, 2001) for _ in range(24000))).tobytes())
            changed = db.execute("""UPDATE channel_config_table SET golden_sample_path=?,
                golden_sample_source_channel=0, golden_sample_start_sample=0,
                golden_sample_num_samples=24000, golden_sample_start_ms=0, golden_sample_duration_ms=500,
                golden_sample_sample_rate=48000, fft_golden_mode='delta', fft_show_golden_overlay=1,
                fft_band_limits=? WHERE config_id=? AND channel_index=1""",
                (str(golden), json.dumps([{"kind":"upper","points":[{"freq":125,"limit":1000},
                                                            {"freq":500,"limit":1000}]}]), int(config))).rowcount
            if changed != 1:
                raise ValueError("missing source channel for golden fixture")
        ids.append(plc_id)
    print(",".join(map(str, ids)))
`;
  const ports = stations.map(station => String(station.port));
  assert.notEqual(ports[0], ports[1], 'PLC listeners must have distinct loopback ports');
  const stub = path.join(__dirname, 'fixtures', 'develop-s7-stress-ai.py');
  const result = spawnSync('python', ['-X', 'utf8', '-c', seed, database, LOOPBACK, ...configs, ...ports, mode, stub, SEED, JSON.stringify(OFFSETS)], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 10_000,
  });
  if (result.error) throw result.error;
  assert.equal(result.status, 0, result.stderr);
  const plcIds = result.stdout.trim().split(',');
  assert.ok(plcIds.length === 2 && plcIds.every(id => /^[1-9]\d*$/.test(id)));
  return { database, plcIds };
}

function fixtureEnvironment(root, scratch, settings) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
    !/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|RUST_TEST_THREADS|NODE_OPTIONS|TEMP|TMP)$/i.test(name)));
  return {
    ...env,
    APP_DB_PATH: settings,
    JINGCHEN_BASE_DIR: root,
    TEMP: scratch,
    TMP: scratch,
  };
}

function rustFixtureEnvironment(root, scratch, settings, configs, mode) {
  const env = fixtureEnvironment(root, scratch, settings);
  env.JINGCHEN_DEVELOP_TRIGGER_TEST_CONFIGS = configs.join(',');
  if (mode !== 'read-only') env.JINGCHEN_DEVELOP_TRIGGER_TEST_RESET = mode;
  return env;
}

function raiseStartBits(stations) {
  for (const station of stations) {
    assert.equal(station.problem, null);
    assert.equal(station.activeConnections, 1);
    assert.ok(station.readCount > 0 && !station.bit(0), 'station needs a low baseline');
    assert.deepEqual(station.writes, [], 'station must not write before its first rising edge');
  }
  for (const station of stations) station.setBit(0, true);
}

async function runBackend(executable, root, scratch, settings, configs, stations, mode) {
  const env = rustFixtureEnvironment(root, scratch, settings, configs, mode);
  const stdout = path.join(scratch, 'backend-stdout.txt');
  const stderr = path.join(scratch, 'backend-stderr.txt');
  const log = fs.openSync(stdout, 'wx');
  try {
    const errorLog = fs.openSync(stderr, 'wx');
    let child;
    try {
      child = spawn(executable, [TEST_NAME, '--ignored', '--nocapture'], {
        cwd: root,
        env,
        windowsHide: true,
        stdio: ['ignore', 'pipe', errorLog],
      });
    } finally {
      fs.closeSync(errorLog);
    }

    let triggered = false;
    let failure;
    const fail = error => {
      failure ??= error;
      child.kill();
    };
    // Rust libtest can print the test name and the marker on the same line.
    const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
    lines.on('line', line => {
      try {
        fs.writeSync(log, line + '\n');
        if (!/\bDEVELOP_PLC_READY\b/.test(line) || failure) return;
        assert.ok(!triggered, 'the backend emitted multiple PLC-ready markers');
        for (const station of stations) assert.equal(station.connectionCount, 1);
        raiseStartBits(stations);
        triggered = true;
      } catch (error) {
        fail(error);
      }
    });
    child.stdout.on('error', fail);
    const timeout = setTimeout(() => fail(new Error('Dongyuan PLC recording test timed out')), TEST_DEADLINE_MS);
    const exit = await new Promise(resolve => {
      child.on('error', error => { failure ??= error; });
      child.once('close', (code, signal) => resolve({ code, signal }));
    }).finally(() => {
      clearTimeout(timeout);
      lines.close();
    });
    if (failure) throw failure;
    assert.deepEqual(exit, { code: 0, signal: null }, 'see ' + stderr + ' and ' + stdout);
    assert.ok(triggered, 'test exited without a PLC-ready marker. See ' + stdout);
    return { stdout, stderr };
  } finally {
    fs.closeSync(log);
  }
}

function verifyResult(station, sn, ai = false) {
  const snLength = Buffer.byteLength(sn, 'ascii');
  assert.deepEqual(station.writes, [
    ...RESET_WRITES,
    { kind: 'bytes', byte: 72, length: 2 },
    { kind: 'bytes', byte: 85, length: snLength + 1 },
    { kind: 'bit', address: 3, value: true },
    { kind: 'bytes', byte: 108, length: 4 },
    ...(ai ? [{ kind: 'bytes', byte: 112, length: 4 }] : []),
    { kind: 'bit', address: 2, value: true },
    { kind: 'bit', address: 1, value: false },
  ], 'expected the exact reset and result writes in order');
  const errorCode = station.memory.readInt16BE(72);
  const returnedSn = station.text(84);
  const spl = station.memory.readFloatBE(108);
  const [start, testing, finish, pass] = [0, 1, 2, 3].map(address => station.bit(address));
  assert.equal(errorCode, 0, 'expected a signed INT16 zero error code');
  assert.equal(station.memory[84], 15, 'result must preserve the SN capacity');
  assert.equal(station.memory[85], snLength);
  assert.equal(returnedSn, sn, 'PLC result SN must match this station’s input SN');
  assert.ok(Number.isFinite(spl), 'PLC SPL field must be a finite big-endian REAL');
  assert.deepEqual([start, testing, finish, pass], [false, false, true, true],
    'expected final Start=false, Testing=false, Finish=true and Result=true');
  const aiScore = ai ? station.memory.readFloatBE(112) : null;
  if (ai) assert.ok(Math.abs(aiScore - 0.9) < 1e-6, 'PLC received the wrong AI score');
  return { errorCode, returnedSn, spl, start, testing, finish, pass, aiScore };
}

function prepareElectron(executable, root, scratch, settings, configs, alternating = false) {
  const data = path.join(root, 'data');
  const protocolRegistry = path.join(data, 'develop_plc_protocols.json');
  assert.ok(!fs.lstatSync(protocolRegistry, { throwIfNoEntry: false }),
    'Electron verification requires a fresh fixture with no PLC protocol registry');
  const env = rustFixtureEnvironment(root, scratch, settings, configs, 'result');
  if (alternating) env.JINGCHEN_DEVELOP_TRIGGER_TEST_OUTPUT_MODEL = '1';
  const prepared = spawnSync(executable, [PREPARE_TEST, '--ignored', '--nocapture'], {
    cwd: root,
    env,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 30_000,
  });
  const prepareStdout = path.join(scratch, 'prepare-stdout.txt');
  const prepareStderr = path.join(scratch, 'prepare-stderr.txt');
  fs.writeFileSync(prepareStdout, prepared.stdout ?? '', { flag: 'wx' });
  fs.writeFileSync(prepareStderr, prepared.stderr ?? '', { flag: 'wx' });
  if (prepared.error) throw prepared.error;
  assert.equal(prepared.status, 0, 'PLC protocol fixture preparation failed. See ' + prepareStderr);
  regularChild(data, 'develop_plc_protocols.json');
  const effectsJournal = regularChild(data, 'develop_plc_effects.db');
  return { prepareStdout, prepareStderr, protocolRegistry, effectsJournal };
}

async function closeFailedFixture(app, child) {
  let timer;
  try {
    await Promise.race([app.close(), new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error('isolated app close timed out')), 12000);
    })]);
  } catch (error) {
    console.error('Temporary Electron cleanup:', error.message);
    if (child.exitCode === null && child.signalCode === null) {
      try { child.kill('SIGKILL'); }
      catch (killError) { console.error('Temporary Electron process exit:', killError.message); }
    }
  } finally {
    clearTimeout(timer);
  }
}

async function runElectron(executable, root, scratch, settings, configs, stations, mode, geometry) {
  const desktop = path.dirname(__dirname);
  const staggered = mode === 'electron-staggered';
  const alternating = mode === 'electron-alternating';
  const backend = process.env.JINGCHEN_DEVELOP_TEST_BACKEND
    ? realInput(process.env.JINGCHEN_DEVELOP_TEST_BACKEND, 'production sidecar')
    : regularChild(path.resolve(desktop, '..', 'rust-backend', 'target', 'debug'), 'jingchen-backend.exe');
  const appPath = fs.mkdtempSync(path.join(scratch, 'electron-app-'));
  const profile = fs.mkdtempSync(path.join(scratch, 'electron-profile-'));
  for (const name of ['dist', 'dist-electron', 'package.json']) {
    fs.cpSync(path.join(desktop, name), path.join(appPath, name), { recursive: true });
  }
  const prepared = prepareElectron(executable, root, scratch, settings, configs, alternating);
  for (const station of stations) {
    assert.equal(station.connectionCount, 0, 'protocol fixture preparation must not access a PLC');
  }

  const { _electron: electron, expect } = require('@playwright/test');
  const launchApplication = () => electron.launch({
    executablePath: require('electron'),
    cwd: root,
    env: {
      ...fixtureEnvironment(root, scratch, settings),
      JINGCHEN_BACKEND_PATH: backend,
      JINGCHEN_SMOKE_TEST: '1',
    },
    args: [appPath, '--disable-gpu', '--force-device-scale-factor=1',
      '--use-fake-device-for-media-stream', `--user-data-dir=${profile}`],
    timeout: 20_000,
  });
  const app = await launchApplication();
  const electronProcess = app.process();
  let evidence;
  let failed = false;
  try {
    const page = await app.firstWindow({ timeout: 15_000 });
    page.setDefaultTimeout(15_000);
    const activeProfile = await app.evaluate(({ app }) => app.getPath('userData'));
    expect(path.resolve(activeProfile).toLowerCase()).toBe(profile.toLowerCase());
    const availability = await page.evaluate(() => window.backend.invoke('system.status'));
    expect(availability.database.schema).toBe('develop');
    expect(path.resolve(availability.database.path).toLowerCase()).toBe(settings.toLowerCase());
    expect(availability.capabilities.develop_factory).toBe(true);
    await page.getByLabel('权限').selectOption('管理员');
    await page.getByLabel('账号').fill('fixture_admin');
    await page.getByLabel('密码').fill('disposable-dongyuan-password');
    await page.getByRole('button', { name: '登 录' }).click();
    await expect(page.getByRole('navigation', { name: '主导航' })).toBeVisible();

    const navigation = page.getByRole('navigation', { name: '主导航' });
    const status = () => page.evaluate(() => window.backend.invoke('develop.factory_status'));
    await expect(page.getByRole('button', { name: '启动 PLC 监听', exact: true })).toHaveCount(0);
    for (const station of stations) station.setBit(0, true);
    await navigation.getByRole('button', { name: '配置', exact: true }).click();
    await page.getByRole('button', { name: '选择使用配置', exact: true }).click();
    const chooser = page.getByRole('dialog', { name: '配置选择', exact: true });
    const search = chooser.getByRole('searchbox', { name: '搜索配置名称' });
    await search.fill('重叠录音');
    await search.press('Enter');
    for (const id of configs) {
      await chooser.locator(`[data-config-id="${id}"]`).getByRole('checkbox').check();
    }
    const selected = chooser.locator('.production-config-choice.selected');
    await expect(selected).toHaveCount(configs.length);
    for (const id of configs) await expect(selected.locator(`[data-config-id="${id}"]`)).toHaveCount(1);

    await chooser.getByRole('button', { name: '确定', exact: true }).click();
    await expect(chooser).toHaveCount(0);
    await navigation.getByRole('button', { name: '硬件', exact: true }).click();
    await page.getByRole('menuitem', { name: 'PLC硬件', exact: true }).click();
    const production = page.locator('.develop-plc-production');
    const connect = production.getByRole('button', { name: '连接 PLC', exact: true });
    const disconnect = production.getByRole('button', { name: '断开连接', exact: true });
    await expect(connect).toBeEnabled();
    expect(await status()).toMatchObject({ phase: 'idle', arm_id: null });
    assert.deepEqual(stations.map(station => station.writes), [[], []], 'selecting configs and visiting hardware must not write PLC data');
    await connect.click();
    await expect.poll(async () => {
      const waiting = await status();
      return { localCapture: waiting.can_local_capture, stations: waiting.stations.map(row => [row.config_id, row.phase]).sort() };
    }, { timeout: 20_000, intervals: [100, 200, 500] }).toEqual({
      localCapture: false,
      stations: configs.map(id => [id, 'waiting_low']).sort(),
    });
    assert.deepEqual(stations.map(station => station.writes), [[], []], 'a held-high start bit must not start a new run on connection');
    for (const station of stations) station.setBit(0, false);
    let ready;
    await expect.poll(async () => {
      ready = await status();
      return {
        phase: ready.phase,
        localCapture: ready.can_local_capture,
        stations: ready.stations.map(row => [row.config_id, row.phase]).sort(),
      };
    }, { timeout: 20_000, intervals: [100, 200, 500] }).toEqual({
      phase: 'armed',
      localCapture: true,
      stations: configs.map(id => [id, 'ready']).sort(),
    });
    assert.match(ready.arm_id, /^[a-zA-Z0-9_-]{1,128}$/);
    await navigation.getByRole('button', { name: '测试', exact: true }).click();
    await expect(page.locator('.control-panel').getByRole('button', { name: '断开连接', exact: true })).toHaveCount(0);
    if (alternating) {
      const observed = await runAlternating({ page, root, scratch, configs, geometry, stations, ready, status });
      await navigation.getByRole('button', { name: '硬件', exact: true }).click();
      await page.getByRole('menuitem', { name: 'PLC硬件', exact: true }).click();
      await disconnect.click();
      await expect.poll(status, { timeout: 20000 }).toMatchObject({ phase: 'idle', arm_id: null, stations: [] });
      const proof = await verifyAlternating({ page, root, scratch, observed });
      evidence = { ...prepared, profile, backend, ready, ...observed, ...proof,
        resultReadbacks: stations.map((_, index) => observed.cycles.filter(cycle => cycle.index === index).map(cycle => cycle.feedback)) };
    } else {
      const captureStatus = () => page.evaluate(() => window.backend.invoke('develop.capture_status'));
      const scanConfig = ready.stations.find(row => row.config_id === configs[1]);
      const scan = await page.evaluate(params => window.backend.invoke('develop.capture_scan', params), {
        config_id: scanConfig.config_id, config_generation: scanConfig.config_generation, scan_id: randomUUID(),
        workorder: { sn: 'PLC-IDLE-SCANNER-FIXTURE' },
      });
      let scanned;
      await expect.poll(async () => {
        scanned = (await captureStatus()).runs.find(row => row.run_id === scan.run_id);
        return scanned?.phase;
      }, { timeout: 20_000, intervals: [100, 200, 500] }).toBe('saved');
      await expect.poll(() => page.evaluate(params => window.backend.invoke('develop.analysis_status', params), {
        run_id: scanned.run_id, audio_id: scanned.audio_id,
      }), { timeout: 25_000 }).toMatchObject({ phase: 'succeeded', run_id: scanned.run_id });
      assert.deepEqual(stations.map(station => station.writes), [[], []], 'an idle PLC does not acknowledge or report a scanner run');

      const connectionsAtTrigger = stations.map(station => station.connectionCount);
      let interleave = null;
      if (staggered) {
        raiseStartBits([stations[0]]);
        let waiting;
        await expect.poll(async () => {
          const analysis = await page.evaluate(() => window.backend.invoke('develop.analysis_status'));
          if (analysis.phase !== 'running' || !/^[a-f0-9-]{36}$/.test(analysis.attempt_id)) return false;
          waiting = path.join(root, 'data', 'ai_runs', analysis.attempt_id, 'artifacts');
          return fs.existsSync(path.join(waiting, 'waiting'));
        }, { timeout: 25_000, intervals: [50, 100, 200] }).toBe(true);
        raiseStartBits([stations[1]]);
        await expect.poll(async () => {
          const state = await status();
          interleave = state.stations.map(row => [row.config_id, row.run_phase]);
          return interleave;
        }, { timeout: 5_000, intervals: [25, 50, 75] }).toEqual([
          [configs[0], 'analyzing'], [configs[1], 'capturing'],
        ]);
        fs.writeFileSync(path.join(waiting, 'release'), '', { flag: 'wx' });
      } else {
        raiseStartBits(stations);
      }

      let confirmed;
      await expect.poll(async () => {
        confirmed = await status();
        return {
          phase: confirmed.phase,
          armId: confirmed.arm_id,
          stations: confirmed.stations.map(row => [row.config_id, row.run_phase]).sort(),
        };
      }, { timeout: 90_000, intervals: [150, 300, 500] }).toEqual({
        phase: 'armed',
        armId: ready.arm_id,
        stations: configs.map(id => [id, 'confirmed']).sort(),
      });
      const runIds = confirmed.stations.map(row => row.run_id);
      assert.ok(runIds.every(id => typeof id === 'string'
        && (/^[a-f0-9-]{36}$/.test(id) || /^[A-Za-z0-9][A-Za-z0-9_-]{0,47}_\d{8}_\d{6}_[A-Z0-9]{6}$/.test(id))));
      assert.equal(new Set(runIds).size, configs.length);
      const workorderCards = page.getByLabel('工位待机状态').getByRole('article');
      await expect(workorderCards).toHaveCount(configs.length);
      for (const [index, expected] of WORKORDERS.entries()) {
        const station = confirmed.stations.find(row => row.config_id === configs[index]);
        expect(station.workorder).toEqual({ sn: expected.sn, model: expected.model, rotation_speed: expected.speed,
          torque: null, torque_source: null, torque_status: null });
        const card = workorderCards.nth(index).locator('.develop-plc-workorder');
        await expect(card.getByText(expected.sn, { exact: true })).toBeVisible();
        await expect(card.getByText(expected.model, { exact: true })).toBeVisible();
        await expect(card.getByText(WORKORDERS[1 - index].sn, { exact: true })).toHaveCount(0);
      }
      assert.deepEqual(stations.map(station => station.activeConnections), [1, 1]);
      assert.deepEqual(stations.map(station => station.connectionCount), connectionsAtTrigger,
        'no PLC may reconnect while its effect is in flight');
      const resultReadbacks = stations.map((station, index) => verifyResult(station, WORKORDERS[index].sn, staggered && index === 0));

      expect((await status()).can_local_capture).toBe(false);
      // Only the simulated PLC clears Finish after accepting our result.
      for (const station of stations) station.setBit(2, false);
      await expect.poll(status, { timeout: 6_000 }).toMatchObject({ arm_id: ready.arm_id, can_local_capture: true });
      const earlierRuns = new Set((await captureStatus()).runs.map(row => row.run_id));
      await page.getByRole('button', { name: /开始测试/ }).click();
      let manual;
      await expect.poll(async () => {
        manual = (await captureStatus()).runs.find(row => row.config_id === configs[0] && !earlierRuns.has(row.run_id));
        return manual?.phase;
      }, { timeout: 6_000, intervals: [25, 50, 100] }).toBe('capturing');
      const previousWrites = stations.map(station => station.writes.length);
      stations[0].setBit(0, true);
      await expect.poll(async () => {
        const collision = await status();
        const station = collision.stations.find(row => row.config_id === configs[0]);
        return { localCapture: collision.can_local_capture, phase: station?.run_phase, runId: station?.run_id };
      }, { timeout: 4_000, intervals: [25, 50, 100] }).toEqual({ localCapture: false, phase: 'faulted', runId: null });
      await page.getByRole('button', { name: /停止测试/ }).click();
      await expect.poll(async () => (await captureStatus()).runs.find(row => row.run_id === manual.run_id)?.phase,
        { timeout: 8_000 }).toBe('canceled');
      assert.equal(stations[0].bit(0), true, 'the unadmitted PLC edge must remain held');
      assert.deepEqual(stations.map(station => station.writes.length), previousWrites, 'no PLC bit or result was written for the busy station');

      await navigation.getByRole('button', { name: '硬件', exact: true }).click();
      await page.getByRole('menuitem', { name: 'PLC硬件', exact: true }).click();
      await disconnect.click();
      let idle;
      await expect.poll(async () => {
        idle = await status();
        return idle;
      }, { timeout: 20_000, intervals: [100, 200, 500] }).toEqual({
        phase: 'idle', arm_id: null, can_disarm: false, can_local_capture: false, detail: null, stations: [],
      });
      await expect(page.getByRole('status', { name: 'PLC 工厂状态' })).toHaveCount(0);
      await expect(connect).toBeEnabled();
      assert.equal(stations[0].bit(0), true);
      assert.deepEqual(stations.map(station => station.writes.length), previousWrites);
      evidence = { ...prepared, profile, backend, ready, confirmed, idle, connectionsAtTrigger, interleave, resultReadbacks,
        localScanner: { runId: scanned.run_id, audioId: scanned.audio_id },
        manualCollision: { runId: manual.run_id, preservedStartBit: true, writes: 0 } };
    }
  } catch (error) {
    failed = true;
    if (alternating) console.error('Alternating Electron fixture failed:', error.stack);
    throw error;
  } finally {
    if (failed && alternating) await closeFailedFixture(app, electronProcess);
    else await app.close();
  }
  assert.equal(electronProcess.exitCode, 0, 'Electron did not exit cleanly');
  if (staggered) {
    const writeCounts = stations.map(station => station.writes.length);
    stations.forEach(station => station.setBit(0, true));
    const restarted = await launchApplication();
    const restartedProcess = restarted.process();
    try {
      const page = await restarted.firstWindow({ timeout: 15_000 });
      const availability = await page.evaluate(() => window.backend.invoke('system.status'));
      expect(availability.capabilities.develop_factory_startup).toBe(true);
      await page.getByRole('button', { name: '直接登录' }).click();
      const status = () => page.evaluate(() => window.backend.invoke('develop.factory_status'));
      await expect.poll(async () => (await status()).stations.map(row => row.phase), { timeout: 20_000 })
        .toEqual(['waiting_low', 'waiting_low']);
      const waiting = await status();
      expect(waiting).toMatchObject({ phase: 'armed', can_local_capture: false });
      expect(waiting.stations.map(row => row.config_id)).toEqual(configs);
      assert.deepEqual(stations.map(station => station.writes.length), writeCounts, 'startup must not replay already high start bits');
      stations.forEach(station => station.setBit(0, false));
      await expect.poll(status, { timeout: 10_000 }).toMatchObject({ phase: 'armed', can_local_capture: true });
      const ready = await status();
      assert.deepEqual(stations.map(station => station.writes.length), writeCounts);
      evidence.startup = { waiting, ready, writes: 0 };
    } finally {
      await restarted.close();
    }
    assert.equal(restartedProcess.exitCode, 0, 'automatically connected Electron did not exit cleanly');
  }
  return { electron: evidence };
}

async function main() {
  const mode = MODES.get(process.argv[4]);
  assert.ok(process.argv.length >= 4 && process.argv.length <= 5 && mode,
    'usage: node desktop/tests/develop-plc-trigger-fixture.cjs <absolute WASAPI fixture root> <absolute Cargo test exe> [--verify-reset | --lose-reset-ack | --verify-result | --verify-electron | --verify-electron-staggered | --verify-electron-alternating]');
  const root = realInput(process.argv[2], 'fixture root');
  assert.ok(/^jingchen-develop-dongyuan-[a-z0-9_]+$/i.test(path.basename(root))
    && fs.statSync(root).isDirectory(), 'invalid disposable Dongyuan fixture root');
  const executable = realInput(process.argv[3], 'Cargo test executable');
  assert.ok(fs.statSync(executable).isFile(), 'missing Cargo test executable');
  const geometry = fixtureRuns(root);
  const configs = geometry.map(run => run.config_id);
  const alternating = mode === 'electron-alternating';
  const data = path.join(root, 'data');
  assert.ok(fs.lstatSync(data).isDirectory(), 'fixture must have a local data directory');
  const runDatabase = regularChild(data, 'run_v2.db');
  const scratch = fs.mkdtempSync(path.join(root, 'plc-trigger-fixture-'));
  console.log('Fixture evidence directory', scratch);
  const stations = [];
  let evidence;
  try {
    for (const order of WORKORDERS) {
      const station = await fakeStation(alternating ? MEMORY_BYTES : undefined);
      stations.push(station);
      station.setBit(0, false);
      station.memory.writeFloatBE(order.speed, 2);
      station.setText(6, 15, order.sn);
      station.setText(32, 36, order.model);
      if (mode !== 'read-only') {
        station.memory.writeInt16BE(0, 72);
        station.setText(84, 15, '');
        if (alternating) station.setText(192, 36, '');
      }
    }
    if (mode === 'lost') stations[0].loseNextStartAcknowledgement();
    const staggered = mode === 'electron-staggered';
    const electronMode = mode === 'electron' || staggered || alternating;
    const resultMode = mode === 'result' || electronMode;
    const settings = createSettingsCopy(root, scratch, configs, stations, alternating ? 'alternating' : staggered ? 'staggered' : resultMode ? 'result' : mode);
    const logs = electronMode
      ? await runElectron(executable, root, scratch, settings.database, configs, stations, mode, geometry)
      : await runBackend(executable, root, scratch, settings.database, configs, stations, mode);
    const resultReadbacks = stations.map((station, index) => {
      assert.equal(station.problem, null);
      if (!electronMode) assert.equal(station.connectionCount, 1, 'each PLC needs exactly one connection');
      if (mode === 'read-only') {
        assert.deepEqual(station.writes, [], 'PLC trigger-only backend issued a write');
        assert.ok(station.bit(0), 'test start bit must remain high');
      } else if (resultMode) {
        return electronMode ? logs.electron.resultReadbacks[index] : verifyResult(station, WORKORDERS[index].sn, staggered && index === 0);
      } else {
        assert.deepEqual(station.writes, RESET_WRITES, 'expected only Testing=true followed by Start=false');
        assert.equal(station.bit(0), false, 'test start bit must be cleared by the reset');
        assert.equal(station.bit(1), true, 'test testing bit must be set by the reset');
      }
    });
    evidence = {
      mode, root, scratch, runDatabase, settingsDatabase: settings.database, ...logs,
      stations: stations.map((station, index) => ({
        ...WORKORDERS[index],
        endpoint: LOOPBACK + ':' + station.port,
        db: 1,
        plcId: settings.plcIds[index],
        configId: configs[index],
        connections: station.connectionCount,
        reads: station.readCount,
        writes: station.writes.length,
        writeTrace: station.writeTrace,
        dropStartResetAcknowledgement: mode === 'lost' && index === 0,
        ...(resultMode ? { resultReadback: resultReadbacks[index] } : {}),
      })),
    };
  } finally {
    const closed = await Promise.allSettled(stations.map(station => station.close()));
    for (const result of closed) {
      if (result.status === 'rejected') throw result.reason;
    }
  }
  const evidencePath = path.join(scratch, 'evidence.json');
  fs.writeFileSync(evidencePath, JSON.stringify(evidence, null, 2) + '\n', { flag: 'wx' });
  console.log(JSON.stringify({ ...evidence, evidencePath }, null, 2));
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
