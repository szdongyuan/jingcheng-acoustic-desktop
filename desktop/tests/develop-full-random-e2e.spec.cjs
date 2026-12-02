'use strict';

// Serial real-device develop end-to-end verification:
// - Real Dongyuan 6CH WASAPI input + real Dongyuan Speaker WASAPI output (live monitor)
// - Two simulated S7 stations (Config A & Config B) + one Process PLC (DB 2)
// - Torque REAL reads + SN/model rule precedence & DB writeback
// - Two warm resident Python AI toolchains with per-config decision_threshold overrides
// - Disjoint ([0,2] vib 2 vs [1,3] vib 3) + identical ([0,2] vib 2) multi-channel captures
// - Randomized back-to-back PLC triggers (all A->A, B->B, A->B, B->A transitions)
// - 12 fault categories + cross-page Archive batch edit + 1440x1080 UI screenshots
const { test, expect, _electron: electron } = require('@playwright/test');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { setTimeout: pause } = require('node:timers/promises');
const { fakeStation } = require('./fake-s7.cjs');

const desktop = path.dirname(__dirname);
const backend = process.env.JINGCHEN_DEVELOP_TEST_BACKEND
  || path.resolve(desktop, '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
const SCREENSHOT_DIR = 'C:\\Users\\DY\\.gemini\\antigravity\\brain\\7d00ec17-fb82-470f-a39b-0283a9496936\\scratch\\ui_screenshots_goal';
const PASSWORD = 'e2e-disposable-password';
const SAMPLE_RATE = 48000;
const RECORD_DURATION_S = 0.6;
const ANALYSIS_DURATION_S = 0.5;
const EXPECTED_FRAMES = Math.round(SAMPLE_RATE * RECORD_DURATION_S);
const TORQUE_BYTE = 140;

const PLC_OFFSETS = {
  start_signal_offset: '0.0',
  res_testing_signal_offset: '0.1',
  res_finish_signal_offset: '0.2',
  res_result_offset: '0.3',
  rotation_speed_offset: '2.0',
  sn_code_offset: '6.0',
  product_model_offset: '32.0',
  res_error_code_offset: '72.0',
  res_sn_code_offset: '84.0',
  res_spl_offset: '112.0',
  res_ai_score_offset: '116.0',
  res_score_offset: '120.0',
  res_loudness_offset: '124.0',
  res_vibrate_data_offset: '128.0',
  res_spl_limit_up_offset: '148.0',
  res_spl_limit_down_offset: '152.0',
  res_loudness_limit_up_offset: '156.0',
  res_loudness_limit_down_offset: '160.0',
  res_vibrate_limit_up_offset: '164.0',
  res_vibrate_limit_down_offset: '168.0',
  res_ai_score_limit_down_offset: '172.0',
  res_product_model_offset: '180.0',
};

// 18 randomized triggers covering every adjacent transition A->A, B->B, A->B, B->A (9 A + 9 B).
const RANDOM_SEQUENCE = [0, 0, 1, 1, 0, 1, 1, 0, 0, 1, 0, 1, 0, 0, 1, 0, 1, 1];
const CUSTOM_FAULTS = Array.from({ length: 10 }, (_, idx) => `故障${String(idx + 1).padStart(2, '0')}`);

test.skip(process.platform !== 'win32', 'Dongyuan WASAPI hardware E2E requires Windows');

function resolvePythonExe() {
  const probe = spawnSync('python', ['-X', 'utf8', '-c', 'import sys; print(sys.executable)'], {
    encoding: 'utf8', windowsHide: true, timeout: 10_000,
  });
  if (probe.error) throw probe.error;
  assert.equal(probe.status, 0, probe.stderr);
  return fs.realpathSync(probe.stdout.trim());
}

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

function writeResidentWorkerScript(dir, logDir, label, score, delaySec) {
  fs.mkdirSync(dir, { recursive: true });
  fs.mkdirSync(logDir, { recursive: true });
  const scriptPath = path.join(dir, 'worker.py');
  const source = [
    'import hashlib, json, os, struct, sys, time',
    'from pathlib import Path',
    `LABEL = ${JSON.stringify(label)}`,
    `SCORE = ${score}`,
    `DELAY_SEC = ${delaySec}`,
    `LOG_DIR = ${JSON.stringify(logDir)}`,
    'SEQ = 0',
    'for line in sys.stdin:',
    '    line = line.strip()',
    '    if not line:',
    '        continue',
    '    msg = json.loads(line)',
    '    assert msg["message_type"] == "analyze"',
    '    SEQ += 1',
    '    started_ms = time.monotonic() * 1000.0',
    '    started_epoch_ms = time.time() * 1000.0',
    '    req = msg["request"]',
    '    seg = req["segments"][0]',
    '    wav_path = seg["audio_path"]',
    '    wav = Path(wav_path).read_bytes()',
    '    assert wav[:4] == b"RIFF" and wav[38:42] == b"fact" and wav[50:54] == b"data"',
    '    tag, ch, sr, _, align, bits = struct.unpack_from("<HHIIHH", wav, 20)',
    '    assert (tag, align, bits) == (3, ch * 4, 32)',
    '    nf, = struct.unpack_from("<I", wav, 46)',
    '    size, = struct.unpack_from("<I", wav, 54)',
    '    pcm = wav[58:58 + size]',
    '    assert len(pcm) == size == nf * align',
    '    sha = hashlib.sha256(pcm).hexdigest()',
    '    assert ch == len(seg["source_channels"]), (ch, seg["source_channels"])',
    '    assert sha == seg["metadata"]["pcm16_sha256"]',
    '    time.sleep(DELAY_SEC)',
    '    finished_ms = time.monotonic() * 1000.0',
    '    finished_epoch_ms = time.time() * 1000.0',
    '    entry = {',
    '        "seq": SEQ,',
    '        "label": LABEL,',
    '        "pid": os.getpid(),',
    '        "config_id": str(req["context"]["config_id"]),',
    '        "sn": req["context"]["workorder"].get("sn"),',
    '        "model": req["context"]["workorder"].get("model"),',
    '        "channels": seg["channels"],',
    '        "source_channels": seg["source_channels"],',
    '        "audio_path": wav_path,',
    '        "sample_rate": sr,',
    '        "frames": nf,',
    '        "started_ms": started_ms,',
    '        "finished_ms": finished_ms,',
    '        "started_epoch_ms": started_epoch_ms,',
    '        "finished_epoch_ms": finished_epoch_ms,',
    '    }',
    '    out_path = os.path.join(LOG_DIR, f"{SEQ:04d}-{req[\'request_id\']}.json")',
    '    with open(out_path, "x", encoding="utf-8") as fh:',
    '        fh.write(json.dumps(entry, ensure_ascii=False))',
    '    reply = {',
    '        "message_type": "result",',
    '        "request_id": req["request_id"],',
    '        "response": {',
    '            "protocol_version": 1,',
    '            "request_id": req["request_id"],',
    '            "test_run_id": req["test_run_id"],',
    '            "audio_id": seg["segment_id"],',
    '            "ai_result": {',
    '                "ai_label": "OK",',
    '                "score": SCORE,',
    '                "extra": {"channel_index": 0, "worker_pid": os.getpid(), "worker_tag": LABEL},',
    '            },',
    '        },',
    '    }',
    '    sys.stdout.write(json.dumps(reply, separators=(",", ":")) + "\\n")',
    '    sys.stdout.flush()',
  ].join('\n');
  fs.writeFileSync(scriptPath, source + '\n', 'utf8');
  return { scriptPath, logDir };
}

function seedIsolatedDatabase(root, pythonExe, ports, aiDirs) {
  const seedScript = `
import hashlib, json, sqlite3, sys
from contextlib import closing
from pathlib import Path

sys.path.insert(0, ${JSON.stringify(path.join(desktop, 'tests'))})
from fixture_schema import CONFIG_TABLES, create_run_tables, create_settings_tables, ensure_builtin_malfunction_type, get_mac_address, insert_row

db_path, run_db_path, python_exe, port_a, port_b, pkg_a, pkg_b, offsets_json = sys.argv[1:]
offsets = json.loads(offsets_json)
mac = get_mac_address()
conn = sqlite3.connect(db_path)
try:
    conn.execute("PRAGMA foreign_keys=ON")
    create_settings_tables(conn, CONFIG_TABLES)
    with conn:
        digest = hashlib.sha1((mac + "fixture_admin" + ${JSON.stringify(PASSWORD)}).encode()).hexdigest()
        insert_row(conn, "users_table", user_name="fixture_admin", password=digest, access_level="Admin")
        plc_ids = []
        for slot, (label, port) in enumerate([("PLC-A", port_a), ("PLC-B", port_b)], start=1):
            plc_id = insert_row(
                conn, "plc_table",
                plc_name=f"回归工位 {label}", plc_ip=f"127.0.0.1:{int(port)}",
                plc_rack=0, plc_slot=1, plc_db_number=1, plc_poll_interval_ms=20,
                plc_reconnect_interval_ms=1000, plc_open_state=1,
            )
            insert_row(conn, "plc_field_offset_table", plc_id=plc_id, **offsets)
            plc_ids.append(plc_id)

        for tid, name, pkg in [("ai-toolchain-a", "驻留模型 A", pkg_a), ("ai-toolchain-b", "驻留模型 B", pkg_b)]:
            insert_row(
                conn, "ai_toolchain_table",
                toolchain_id=tid, display_name=name, version="1.0",
                entrypoint=f'"{python_exe}" -I worker.py', package_dir=pkg,
                protocol_version=1, execution_mode="resident_process",
                default_timeout_ms=20000, params_json='{"decision_threshold":0.5}', enabled=1,
                description="E2E warm resident worker",
            )

        configs = [
            (101, "随机压测配置 A", plc_ids[0], [0, 2], 2, "ai-toolchain-a", 0.40),
            (102, "随机压测配置 B", plc_ids[1], [1, 3], 3, "ai-toolchain-b", 0.70),
        ]
        for cfg_id, cfg_name, plc_id, chans, vib_ch, tid, thresh in configs:
            insert_row(
                conn, "test_config_table",
                config_id=cfg_id, config_name=cfg_name,
                record_duration=${RECORD_DURATION_S}, analysis_duration=${ANALYSIS_DURATION_S},
                analysis_window_offset_ms=50, allow_incomplete_recording_analysis=0,
                scan_triggers_test=0, plc_id=plc_id,
                selected_channels=json.dumps(chans), vibration_view_channel_index=vib_ch,
                fault_types_json="[]", manual_judgment_buttons_visible=0,
            )
            for ch in chans:
                insert_row(
                    conn, "channel_config_table",
                    config_id=cfg_id, channel_index=ch,
                    stft_score_enabled=1, loudness_unit="sone",
                    spl_average_upper_enabled=1, spl_average_upper_limit=150.0,
                    loudness_average_upper_enabled=1, loudness_average_upper_limit=500.0,
                    fft_band_limits="[]", oct_band_limits="[]",
                )
            insert_row(
                conn, "test_config_ai_binding_table",
                config_id=cfg_id, enabled=1, toolchain_id=tid,
                timeout_ms=20000, params_json=json.dumps({"decision_threshold": thresh}),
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
  const run = spawnSync(pythonExe, [
    '-X', 'utf8', '-c', seedScript,
    path.join(root, 'database', 'settings.db'),
    path.join(root, 'application', 'data', 'run_v2.db'),
    pythonExe,
    String(ports[0]),
    String(ports[1]),
    aiDirs[0],
    aiDirs[1],
    JSON.stringify(PLC_OFFSETS),
  ], { encoding: 'utf8', windowsHide: true, timeout: 15_000 });
  if (run.error) throw run.error;
  assert.equal(run.status, 0, run.stderr);
}

function initPlcStrings(station) {
  station.setBit(0, false);
  station.setBit(1, false);
  station.setBit(2, false);
  station.setBit(3, false);
  station.memory.writeInt16BE(0, 72);
  station.setText(6, 24, '');
  station.setText(32, 36, '');
  station.setText(84, 24, '');
  station.setText(180, 36, '');
  station.writeFloat(TORQUE_BYTE, 0.0);
}

function writeCycleWorkorder(station, { sn, model, speed, torque }) {
  station.memory.writeFloatBE(speed, 2);
  station.setText(6, 24, sn);
  station.setText(32, 36, model);
  station.writeFloat(TORQUE_BYTE, torque);
}

function verifyWavFile(wavPath, expectedChannels, expectedFrames) {
  assert.ok(fs.existsSync(wavPath), `missing saved WAV: ${wavPath}`);
  const buf = fs.readFileSync(wavPath);
  assert.equal(buf.toString('ascii', 0, 4), 'RIFF');
  assert.equal(buf.toString('ascii', 8, 12), 'WAVE');
  assert.equal(buf.readUInt16LE(20), 3, 'IEEE Float32 format');
  const channels = buf.readUInt16LE(22);
  const sampleRate = buf.readUInt32LE(24);
  const bitsPerSample = buf.readUInt16LE(34);
  assert.equal(channels, expectedChannels, 'WAV channel count mismatch');
  assert.equal(sampleRate, SAMPLE_RATE, 'WAV sample rate mismatch');
  assert.equal(bitsPerSample, 32, 'WAV bit depth mismatch');
  assert.equal(buf.toString('ascii', 38, 42), 'fact');
  assert.equal(buf.readUInt32LE(46), expectedFrames);
  assert.equal(buf.toString('ascii', 50, 54), 'data');
  const dataBytes = expectedFrames * channels * 4;
  assert.equal(buf.readUInt32LE(54), dataBytes);
  assert.equal(buf.readUInt32LE(4) + 8, buf.length, `RIFF size mismatch: ${wavPath}`);
  const end = 58 + dataBytes;
  assert.ok(end <= buf.length, `truncated WAV data: ${wavPath}`);
  if (end < buf.length) {
    assert.equal(buf.toString('ascii', end, end + 4), 'LIST');
    assert.equal(end + 8 + buf.readUInt32LE(end + 4), buf.length);
  }
}

function queryRunDb(runDbPath) {
  const script = `
import json, sqlite3, sys
conn = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
conn.row_factory = sqlite3.Row
rows = [dict(r) for r in conn.execute(
    "SELECT run_id, config_id, trigger_source, state, judgment, judgment_source, fault_type, config_snapshot_json FROM run ORDER BY accepted_at ASC, rowid ASC"
).fetchall()]
conn.close()
print(json.dumps(rows, ensure_ascii=False))
`;
  const out = spawnSync('python', ['-X', 'utf8', '-c', script, runDbPath], {
    encoding: 'utf8', windowsHide: true, timeout: 15_000,
  });
  if (out.error) throw out.error;
  assert.equal(out.status, 0, out.stderr);
  return JSON.parse(out.stdout);
}

test('develop 全流程真实董源声卡双工位随机交替与扭矩/工艺PLC/12故障类型闭环验证', async () => {
  test.setTimeout(360_000);
  assert.ok(fs.existsSync(backend), `missing backend executable: ${backend}`);
  const pythonExe = resolvePythonExe();
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-develop-full-e2e-'));
  const application = path.join(root, 'application');
  const appPath = path.join(application, 'desktop');
  const profile = path.join(root, 'profile');
  const env = buildIsolatedEnv(root);

  let plcA;
  let plcB;
  let processPlc;
  let electronApp;
  let electronProcess;
  let failed = false;
  let stopWatcher = false;
  let watcher;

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

    plcA = await fakeStation(256);
    plcB = await fakeStation(256);
    processPlc = await fakeStation(256);
    initPlcStrings(plcA);
    initPlcStrings(plcB);
    processPlc.writeFloat(0, 1.25, 2);
    processPlc.writeFloat(4, 2.5, 2);
    processPlc.writeFloat(8, 3.75, 2);

    const pkgA = path.join(root, 'ai-pkg-a');
    const pkgB = path.join(root, 'ai-pkg-b');
    const logDirA = path.join(root, 'ai-logs', 'a');
    const logDirB = path.join(root, 'ai-logs', 'b');
    const workerA = writeResidentWorkerScript(pkgA, logDirA, 'AI-A', 0.55, 0.85);
    const workerB = writeResidentWorkerScript(pkgB, logDirB, 'AI-B', 0.55, 0.85);
    seedIsolatedDatabase(root, pythonExe, [plcA.port, plcB.port], [pkgA, pkgB]);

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

    const status = await page.evaluate(() => window.backend.invoke('system.status'));
    expect(status.database.schema).toBe('develop');
    expect(status.capabilities).toMatchObject({
      develop_factory: true,
      config_output_edit: true,
      develop_torque: true,
      process_plc: true,
      fault_type_config: true,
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

    // 1. Enumerate & bind real Dongyuan 6CH WASAPI input + Dongyuan Speaker WASAPI output.
    const inputDevices = await rpc('devices.enumerate', { host: 'Wasapi' });
    const dongyuanIn = inputDevices.find(d => /dongyuan/i.test(d.name));
    expect(dongyuanIn, `Dongyuan WASAPI input not found in ${JSON.stringify(inputDevices)}`).toBeTruthy();

    const reg = await rpc('devices.register_managed_input', {
      host: 'Wasapi',
      device_id: dongyuanIn.id,
      alias: '董源 6CH E2E',
      sample_rate: SAMPLE_RATE,
      channels: 6,
    });
    let hwRev = reg.managed_input.hardware_revision;
    let calRev = reg.managed_input.calibration_revision;
    const hwId = reg.managed_input.hardware_id;
    for (let ch = 0; ch < 4; ch += 1) {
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

    // Configure Config A ([0,2], vib=2, monitor ch=0 +6dB) & Config B ([1,3], vib=3, monitor ch=1 +12dB)
    for (const spec of [
      { configId: '101', channels: [0, 2], vib: 2, monCh: 0, gainDb: 6 },
      { configId: '102', channels: [1, 3], vib: 3, monCh: 1, gainDb: 12 },
    ]) {
      const inSnap = await rpc('config.input_status', { config_id: spec.configId });
      await rpc('config.update_input', {
        config_id: spec.configId,
        revision: inSnap.revision,
        input: {
          hardware_id: hwId,
          expected_hardware_revision: hwRev,
          selected_channels: spec.channels,
          vibration_view_channel_index: spec.vib,
          monitor_channel_index: spec.monCh,
          monitor_gain_db: spec.gainDb,
          clear_incompatible_golden: false,
        },
      });
      const outSnap = await rpc('config.output_status', { config_id: spec.configId });
      await rpc('config.update_output', {
        config_id: spec.configId,
        revision: outSnap.revision,
        output: { host: 'Wasapi', device_id: dongyuanOut.id, sample_rate: SAMPLE_RATE },
      });
    }

    // Re-confirm AI bindings via config.update_ai so the ConfigAiBindingDialog threshold override path is exercised.
    for (const [cid, tid, thresh] of [['101', 'ai-toolchain-a', 0.40], ['102', 'ai-toolchain-b', 0.70]]) {
      const aiSnap = await rpc('config.ai_status', { config_id: cid });
      await rpc('config.update_ai', {
        config_id: cid,
        revision: aiSnap.revision,
        enabled: true,
        toolchain_id: tid,
        timeout_ms: 20000,
        decision_threshold: thresh,
      });
    }

    // 2. Configure Torque & Rules on both PLCs.
    for (const plcId of ['1', '2']) {
      await rpc('plc.torque_config_save', { plc_id: plcId, enabled: true, torque_offset: String(TORQUE_BYTE) });
    }
    await rpc('plc.torque_rule_save', { rule_type: 'model', match_value: 'MODEL-B-RULE', torque_value: 18.5 });
    await rpc('plc.torque_rule_save', { rule_type: 'sn', match_value: 'SN-B-PREC', torque_value: 27.25 });

    // 3. Configure Process PLC on DB 2 & verify readback + UI indicator.
    const procInit = await rpc('plc.process_settings');
    const procSaved = await rpc('plc.process_save', {
      revision: procInit.revision,
      settings: {
        process_ip: `127.0.0.1:${processPlc.port}`,
        process_db_number: '2',
        process_reconnect_interval_ms: '1000',
        offsets: {
          load_cw_scan_offset: '0.0',
          load_cw_load_offset: '4.0',
          load_pause_offset: '8.0',
        },
      },
    });
    await rpc('plc.process_set_link', { revision: procSaved.revision, connected: true });
    await expect.poll(async () => (await rpc('plc.process_status')).phase, { timeout: 15_000 }).toBe('connected');
    await expect(page.getByTestId('process-plc-topbar')).toHaveText('工艺：已连接');

    const procReqId = 'a'.repeat(32);
    await rpc('plc.process_read_start', { revision: procSaved.revision, request_id: procReqId });
    let procValues;
    await expect.poll(async () => {
      const res = await rpc('plc.process_read_status', { revision: procSaved.revision, request_id: procReqId });
      if (res.phase === 'complete') {
        procValues = res.values;
        return true;
      }
      return false;
    }, { timeout: 15_000 }).toBe(true);
    expect(procValues).toMatchObject({
      load_cw_scan_offset: 1.25,
      load_cw_load_offset: 2.5,
      load_pause_offset: 3.75,
    });

    // 3b. Register 10 custom faults & enable all 12 categories (良品 + 不良 + 10 custom) before capturing runs.
    for (let i = 0; i < CUSTOM_FAULTS.length; i += 1) {
      await rpc('fault_types.add', {
        number: `F${String(i + 1).padStart(2, '0')}`,
        name: CUSTOM_FAULTS[i],
        notes: `E2E 分类 ${i + 1}`,
      });
    }
    const enabledFaults = ['不良', ...CUSTOM_FAULTS];
    for (const cid of ['101', '102']) {
      const snap = await rpc('config.fault_types', { config_id: cid });
      const { config_name: _unused, ...expected } = snap;
      await rpc('config.update_fault_types', {
        config_id: cid,
        expected,
        fault_types: enabledFaults,
        manual_judgment_buttons_visible: true,
      });
    }

    // 4. Select both configs in UI Config Selector, install PLC protocol, and arm via Hardware page UI.
    const navigation = page.getByRole('navigation', { name: '主导航' });
    await navigation.getByRole('button', { name: '配置', exact: true }).click();
    await page.getByRole('button', { name: '选择使用配置', exact: true }).click();
    const chooser = page.getByRole('dialog', { name: '配置选择', exact: true });
    for (const id of ['101', '102']) {
      await chooser.locator(`[data-config-id="${id}"]`).getByRole('checkbox').check();
    }
    await chooser.getByRole('button', { name: '确定', exact: true }).click();
    await expect(chooser).toHaveCount(0);

    const choicesResp = await rpc('test.config_choices');
    const choiceA = choicesResp.choices.find(c => c.config_id === '101');
    const choiceB = choicesResp.choices.find(c => c.config_id === '102');
    const draftedProtocol = await rpc('develop.factory_protocol_draft', {
      document: {
        schema: 'develop-plc-protocols/v1',
        stations: [
          {
            config_id: '101',
            config_generation: choiceA.config_generation ?? null,
            plc_id: '1',
            revision: '1',
            protocol_reference: 'E2E-STATION-A-V1',
            handshake: 'held_request_until_reset_and_finish',
            timing_authority: 'host_observed_cursor',
            error_encoding: { kind: 'int16' },
            capacities: { input_sn: 24, input_model: 36, output_sn: 24, output_model: 36 },
          },
          {
            config_id: '102',
            config_generation: choiceB.config_generation ?? null,
            plc_id: '2',
            revision: '1',
            protocol_reference: 'E2E-STATION-B-V1',
            handshake: 'held_request_until_reset_and_finish',
            timing_authority: 'host_observed_cursor',
            error_encoding: { kind: 'int16' },
            capacities: { input_sn: 24, input_model: 36, output_sn: 24, output_model: 36 },
          },
        ],
      },
    });
    await rpc('develop.factory_install_protocol', { document: draftedProtocol });

    await navigation.getByRole('button', { name: '硬件', exact: true }).click();
    await page.getByRole('menuitem', { name: 'PLC硬件', exact: true }).click();
    const production = page.locator('.develop-plc-production');
    const connectBtn = production.getByRole('button', { name: '连接 PLC', exact: true });
    const disconnectBtn = production.getByRole('button', { name: '断开连接', exact: true });
    await expect(connectBtn).toBeEnabled();
    await connectBtn.click();
    let lastFactory;
    await expect.poll(async () => {
      const f = await rpc('develop.factory_status');
      lastFactory = f;
      if (f.phase === 'faulted') {
        throw new Error(`develop.factory_arm faulted: ${f.detail ?? JSON.stringify(f)}`);
      }
      return { phase: f.phase, stations: f.stations.map(s => [s.config_id, s.phase]).sort() };
    }, { timeout: 25_000 }).toEqual({
      phase: 'armed',
      stations: [['101', 'ready'], ['102', 'ready']],
    });
    await navigation.getByRole('button', { name: '测试', exact: true }).click();

    // Background PLC Finish watcher: debounces Finish=true && Testing=false across 2 ticks before acknowledging Finish=0.
    const feedbackA = [];
    const feedbackB = [];
    const finishSeen = new Map([[plcA, false], [plcB, false]]);
    watcher = (async () => {
      while (!stopWatcher) {
        for (const [station, sink] of [[plcA, feedbackA], [plcB, feedbackB]]) {
          if (station.bit(2) && !station.bit(1)) {
            if (finishSeen.get(station)) {
              sink.push({
                sn: station.text(84),
                pass: station.bit(3),
                errorCode: station.memory.readInt16BE(72),
                spl: station.readFloat(112),
                aiScore: station.readFloat(116),
              });
              station.setBit(2, false);
              finishSeen.set(station, false);
            } else {
              finishSeen.set(station, true);
            }
          } else {
            finishSeen.set(station, false);
          }
        }
        await pause(20);
      }
    })();

    // Phase A: 18 randomized back-to-back triggers covering A->A, B->B, A->B, B->A.
    const knownRunIds = new Set();
    const expectedOrderA = [];
    const expectedOrderB = [];
    const captureTimeline = [];
    let bCount = 0;

    async function fireTriggerBatch(sequence, phasePrefix) {
      for (let i = 0; i < sequence.length; i += 1) {
        const idx = sequence[i];
        const station = idx === 0 ? plcA : plcB;
        const configId = idx === 0 ? '101' : '102';
        let sn;
        let model;
        let torque;
        if (idx === 0) {
          sn = `${phasePrefix}-A-${String(i).padStart(2, '0')}`;
          model = `MOD-A-${String(i).padStart(2, '0')}`;
          torque = Number((12.75 + i * 0.5).toFixed(2));
          expectedOrderA.push({ sn, model, expectedPass: true, expectedTorque: torque, expectedSource: 'plc' });
        } else {
          bCount += 1;
          const useSnPrecedence = bCount === 2;
          sn = useSnPrecedence ? 'SN-B-PREC' : `${phasePrefix}-B-${String(i).padStart(2, '0')}`;
          model = 'MODEL-B-RULE';
          torque = 0.0;
          const expectedTorque = useSnPrecedence ? 27.25 : 18.5;
          expectedOrderB.push({ sn, model, expectedPass: false, expectedTorque, expectedSource: 'rule_writeback' });
        }

        // Wait if target station Start bit hasn't cleared yet from a prior same-station trigger.
        await expect.poll(() => station.bit(0), { timeout: 10_000, intervals: [10] }).toBe(false);
        const triggeredAtMs = Date.now();
        const speed = idx === 0 ? 1200.5 + i : -1500.25 - i;
        writeCycleWorkorder(station, { sn, model, speed, torque });
        station.setBit(0, true);

        let savedRun;
        let lastDiag;
        try {
          await expect.poll(async () => {
            const [cap, f] = await Promise.all([rpc('develop.capture_status'), rpc('develop.factory_status')]);
            const st = f.stations?.find(s => s.config_id === configId);
            const match = (cap.runs ?? []).find(r => !knownRunIds.has(r.run_id) && r.config_id === configId);
            lastDiag = { i, sn, configId, factoryPhase: f.phase, factoryDetail: f.detail, station: st, match, capPhase: cap.phase, runCount: (cap.runs ?? []).length, bits: [0, 1, 2, 3].map(b => station.bit(b)), problem: station.problem };
            if (f.phase === 'faulted' || st?.phase === 'faulted' || st?.run_phase === 'faulted') {
              throw new Error(`PLC station fault during ${phasePrefix}[${i}] (${sn}): ${JSON.stringify(lastDiag)}`);
            }
            if (match && ['failed', 'canceled', 'interrupted'].includes(match.phase)) {
              throw new Error(`Capture failed during ${phasePrefix}[${i}] (${sn}): ${JSON.stringify(lastDiag)}`);
            }
            if (match && match.phase === 'saved') {
              savedRun = match;
              return true;
            }
            return false;
          }, { timeout: 10_000, intervals: [20, 40, 60] }).toBe(true);
        } catch (err) {
          throw new Error(`${err.message}\nLast diag: ${JSON.stringify(lastDiag)}`);
        }

        captureTimeline.push({ phasePrefix, i, idx, sn, speed, triggeredAtMs, savedAtMs: Date.now(), runId: savedRun.run_id });
        knownRunIds.add(savedRun.run_id);
        expect(savedRun.target_frames).toBe(EXPECTED_FRAMES);
        expect(savedRun.durable_frames).toBe(EXPECTED_FRAMES);
        expect(savedRun.volatile_recovery_blocks).toBe(0);
        verifyWavFile(savedRun.path, 2, EXPECTED_FRAMES);
        expect(station.bit(0)).toBe(false);

        if (idx === 1) {
          // Verify synchronous SN/model rule writeback into PLC DB right before next cycle mutates byte 140.
          const lastB = expectedOrderB[expectedOrderB.length - 1];
          expect(Math.abs(station.readFloat(TORQUE_BYTE) - lastB.expectedTorque)).toBeLessThan(1e-4);
        }
      }
    }

    await fireTriggerBatch(RANDOM_SEQUENCE, 'PA');
    await expect.poll(
      () => [feedbackA.length, feedbackB.length],
      { timeout: 60_000, intervals: [50, 100] },
    ).toEqual([expectedOrderA.length, expectedOrderB.length]);

    for (const [i, fb] of feedbackA.entries()) {
      expect(fb.sn).toBe(expectedOrderA[i].sn);
      expect(fb.pass).toBe(true);
      expect(fb.errorCode).toBe(0);
      expect(Math.abs(fb.aiScore - 0.55)).toBeLessThan(1e-5);
      expect(Number.isFinite(fb.spl)).toBe(true);
    }
    for (const [i, fb] of feedbackB.entries()) {
      expect(fb.sn).toBe(expectedOrderB[i].sn);
      expect(fb.pass).toBe(false);
      expect(fb.errorCode).toBe(0);
      expect(Math.abs(fb.aiScore - 0.55)).toBeLessThan(1e-5);
      expect(Number.isFinite(fb.spl)).toBe(true);
    }

    // Verify dual warm resident AI logs (2 distinct reused PIDs + genuine capture/AI overlap).
    const readLogs = dir => fs.readdirSync(dir)
      .filter(name => name.endsWith('.json'))
      .sort()
      .map(name => JSON.parse(fs.readFileSync(path.join(dir, name), 'utf8')));
    const logsA1 = readLogs(workerA.logDir);
    const logsB1 = readLogs(workerB.logDir);
    expect(logsA1).toHaveLength(expectedOrderA.length);
    expect(logsB1).toHaveLength(expectedOrderB.length);
    const pidsA = new Set(logsA1.map(l => l.pid));
    const pidsB = new Set(logsB1.map(l => l.pid));
    expect(pidsA.size).toBe(1);
    expect(pidsB.size).toBe(1);
    const [warmPidA] = pidsA;
    const [warmPidB] = pidsB;
    expect(warmPidA).not.toBe(warmPidB);
    expect(logsA1.every(l => JSON.stringify(l.source_channels) === '[0,2]')).toBe(true);
    expect(logsB1.every(l => JSON.stringify(l.source_channels) === '[1,3]')).toBe(true);
    const aiBySn = new Map([...logsA1, ...logsB1].map(entry => [entry.sn, entry]));
    const overlappedTriggers = captureTimeline.slice(1).filter((cur, pos) => {
      const prev = captureTimeline[pos];
      const prevAi = aiBySn.get(prev.sn);
      return prevAi && cur.triggeredAtMs < prevAi.finished_epoch_ms;
    });
    expect(overlappedTriggers.length).toBeGreaterThan(0);

    // Live monitor health check: non-blocking playback active/healthy across Dongyuan Speaker.
    const capAfterA = await rpc('develop.capture_status');
    expect(capAfterA.live_monitor).toMatchObject({ enabled: true, dropped_frames: 0, underruns: 0, error: null });
    expect(capAfterA.live_monitor.played_frames).toBeGreaterThan(0);

    // Phase B: Switch Config B to identical channels [0, 2] (vib=2), update protocol, re-arm & run back-to-back A->B.
    await navigation.getByRole('button', { name: '硬件', exact: true }).click();
    await page.getByRole('menuitem', { name: 'PLC硬件', exact: true }).click();
    await disconnectBtn.click();
    await expect.poll(async () => (await rpc('develop.factory_status')).phase, { timeout: 25_000 }).toBe('idle');

    const bInSnap = await rpc('config.input_status', { config_id: '102' });
    await rpc('config.update_input', {
      config_id: '102',
      revision: bInSnap.revision,
      input: {
        hardware_id: hwId,
        expected_hardware_revision: hwRev,
        selected_channels: [0, 2],
        vibration_view_channel_index: 2,
        monitor_channel_index: 0,
        monitor_gain_db: 12,
        clear_incompatible_golden: false,
      },
    });
    const choicesB = await rpc('test.config_choices');
    const cA2 = choicesB.choices.find(c => c.config_id === '101');
    const cB2 = choicesB.choices.find(c => c.config_id === '102');
    const updatedProto = await rpc('develop.factory_protocol_draft', {
      document: {
        schema: 'develop-plc-protocols/v1',
        stations: [
          {
            config_id: '101', config_generation: cA2.config_generation ?? null,
            plc_id: '1', revision: '2', protocol_reference: 'E2E-STATION-A-V2',
            handshake: 'held_request_until_reset_and_finish', timing_authority: 'host_observed_cursor',
            error_encoding: { kind: 'int16' },
            capacities: { input_sn: 24, input_model: 36, output_sn: 24, output_model: 36 },
          },
          {
            config_id: '102', config_generation: cB2.config_generation ?? null,
            plc_id: '2', revision: '2', protocol_reference: 'E2E-STATION-B-V2',
            handshake: 'held_request_until_reset_and_finish', timing_authority: 'host_observed_cursor',
            error_encoding: { kind: 'int16' },
            capacities: { input_sn: 24, input_model: 36, output_sn: 24, output_model: 36 },
          },
        ],
      },
    });
    await rpc('develop.factory_update_protocol', { document: updatedProto });
    await connectBtn.click();
    await expect.poll(async () => (await rpc('develop.factory_status')).phase, { timeout: 25_000 }).toBe('armed');

    await fireTriggerBatch([0, 1], 'PB');
    await expect.poll(
      () => [feedbackA.length, feedbackB.length],
      { timeout: 40_000, intervals: [50, 100] },
    ).toEqual([expectedOrderA.length, expectedOrderB.length]);

    const logsB2 = readLogs(workerB.logDir);
    expect(logsB2.at(-1).source_channels).toEqual([0, 2]);
    expect(logsB2.at(-1).pid).toBe(warmPidB);

    const capAfterB = await rpc('develop.capture_status');
    expect(capAfterB.live_monitor).toMatchObject({ enabled: true, dropped_frames: 0, underruns: 0, error: null });
    await expect(page.getByTestId('develop-monitor-statusbar')).toBeVisible();

    await expect(disconnectBtn).toBeEnabled({ timeout: 20_000 });
    await disconnectBtn.click();
    await expect.poll(async () => (await rpc('develop.factory_status')).phase, { timeout: 25_000 }).toBe('idle');

    // Verify frozen workorder speed and torque, and archived torque for all automated runs.
    const dbRows = queryRunDb(path.join(application, 'data', 'run_v2.db'));
    expect(dbRows).toHaveLength(20);
    const archiveResp = await rpc('runs.archive', { limit: 50, cursor: null, filters: {} });
    const archiveById = new Map((archiveResp.entries ?? []).map(entry => [entry.run_id, entry]));
    const speedByRunId = new Map(captureTimeline.map(({ runId, speed }) => [runId, speed]));
    for (const row of dbRows) {
      const snap = JSON.parse(row.config_snapshot_json);
      const wo = snap.workorder;
      expect(typeof wo.sn).toBe('string');
      expect(typeof wo.model).toBe('string');
      expect(wo.rotation_speed).toBe(speedByRunId.get(row.run_id));
      expect(typeof wo.torque).toBe('number');
      expect(wo.torque_status).toBe('ok');
      const archived = archiveById.get(row.run_id);
      expect(archived).toBeTruthy();
      expect(typeof archived.torque).toBe('number');
      if (row.config_id === 101) {
        expect(wo.torque_source).toBe('plc');
        expect(wo.torque).toBeGreaterThan(10);
      } else {
        expect(wo.torque_source).toBe('rule_writeback');
        expect(wo.torque).toBe(wo.sn === 'SN-B-PREC' ? 27.25 : 18.5);
      }
      expect(Math.abs(archived.torque - wo.torque)).toBeLessThan(1e-3);
    }

    // Phase C: Manual judgment UI for 12 fault categories (良品 + 不良 + 10 custom), cross-page batch edit & 4 UI screenshots.
    // Trigger 1 manual capture on Test page (bringing total runs to 21 -> guarantees 2 pages at 每页 20).
    await navigation.getByRole('button', { name: '测试', exact: true }).click();
    const disclosure = page.locator('.develop-workorder-disclosure');
    if (await disclosure.evaluate(el => !el.open)) {
      await disclosure.locator('summary').click();
    }
    await page.getByLabel('条码 SN', { exact: true }).fill('MANUAL-21');
    await page.getByLabel('产品型号', { exact: true }).fill('MOD-MANUAL');
    await page.getByRole('button', { name: /开始测试/ }).click();
    let manualRunId;
    await expect.poll(async () => {
      const cap = await rpc('develop.capture_status');
      const found = (cap.runs ?? []).find(r => !knownRunIds.has(r.run_id) && r.trigger_source !== 'PLC');
      if (found && found.phase === 'saved') {
        manualRunId = found.run_id;
        return true;
      }
      return false;
    }, { timeout: 25_000 }).toBe(true);
    knownRunIds.add(manualRunId);
    await expect(page.getByText('分析已保存', { exact: true })).toBeVisible({ timeout: 25_000 });

    const history = page.getByRole('complementary', { name: '结果历史' });
    const manualCard = history.locator('.develop-run-card').filter({
      has: page.getByRole('button', { name: `选择运行 ${manualRunId}`, exact: true }),
    });
    await expect(manualCard).toBeVisible();
    await manualCard.getByRole('button', { name: `选择运行 ${manualRunId}`, exact: true }).click();
    const manualGrid = manualCard.locator('.develop-run-manual-grid');
    await expect(manualGrid.getByRole('button')).toHaveCount(12);
    await expect(manualGrid.getByRole('button', { name: '不良', exact: true })).toBeEnabled();
    await manualGrid.getByRole('button', { name: '不良', exact: true }).click();
    await expect(manualCard.locator('.develop-run-conclusion')).toHaveText('不通过');
    await expect(manualCard.getByText('不通过：不良', { exact: true })).toHaveCount(0);
    const firstCustomBtn = manualGrid.getByRole('button', { name: CUSTOM_FAULTS[0], exact: true });
    await expect(firstCustomBtn).toBeEnabled();
    await firstCustomBtn.click();
    await expect(manualCard.locator('.develop-run-conclusion')).toHaveText(`不通过：${CUSTOM_FAULTS[0]}`);

    // Verify 1440x1080 zero outer scroll across all 5 develop pages & capture screenshots.
    fs.mkdirSync(SCREENSHOT_DIR, { recursive: true });
    const assertNoOuterOverflow = async pageLabel => {
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      const outerOverflow = await page.evaluate(() => ({
        scrollHeight: document.documentElement.scrollHeight,
        clientHeight: document.documentElement.clientHeight,
        scrollWidth: document.documentElement.scrollWidth,
        clientWidth: document.documentElement.clientWidth,
      }));
      expect(outerOverflow.scrollHeight, `${pageLabel} vertical overflow`).toBeLessThanOrEqual(outerOverflow.clientHeight + 1);
      expect(outerOverflow.scrollWidth, `${pageLabel} horizontal overflow`).toBeLessThanOrEqual(outerOverflow.clientWidth + 1);
    };
    const captureScreenshot = async filename => {
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      await page.screenshot({ path: path.join(SCREENSHOT_DIR, filename), animations: 'disabled', timeout: 30_000 });
    };
    await assertNoOuterOverflow('测试');
    await captureScreenshot('01-test.png');

    // Navigate to Config, Hardware & AI pages and capture screenshots.
    await navigation.getByRole('button', { name: '配置', exact: true }).click();
    await expect(page.getByRole('region', { name: '测试配置管理', exact: true })).toBeVisible();
    await expect(page.getByLabel('配置名称', { exact: true })).toBeVisible();
    await assertNoOuterOverflow('配置');
    await captureScreenshot('02-config.png');

    await navigation.getByRole('button', { name: '硬件', exact: true }).click();
    await page.getByRole('menuitem', { name: '采集硬件', exact: true }).click();
    await expect(page.getByRole('heading', { name: '采集硬件' })).toBeVisible();
    await expect(page.getByRole('table', { name: '采集输入硬件' })).toBeVisible();
    await assertNoOuterOverflow('采集硬件');
    await captureScreenshot('03-hardware.png');

    await navigation.getByRole('button', { name: '硬件', exact: true }).click();
    await page.getByRole('menuitem', { name: 'PLC硬件', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'PLC硬件' })).toBeVisible();
    await assertNoOuterOverflow('PLC硬件');
    await captureScreenshot('04-plc.png');

    await navigation.getByRole('button', { name: 'AI管理', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'AI管理', exact: true })).toBeVisible();
    await expect(page.locator('.develop-ai-layout')).toBeVisible();
    await expect(page.getByText('正在读取工具链…')).toHaveCount(0);
    await assertNoOuterOverflow('AI管理');
    await captureScreenshot('05-ai.png');

    // Navigate to Data Management: switch page size to 每页 20 so 21 runs span 2 pages, select all 21 cross-page, batch update to 故障05.
    await navigation.getByRole('button', { name: '数据管理', exact: true }).click();
    await expect(page.getByLabel('每页', { exact: true })).toBeEnabled();
    await page.getByLabel('每页', { exact: true }).selectOption('20');
    await expect(page.getByRole('button', { name: '全选', exact: true })).toBeEnabled();
    await expect(page.getByRole('button', { name: '下一页', exact: true })).toBeEnabled();
    await page.getByRole('button', { name: '全选', exact: true }).click();
    await expect(page.getByText('已选 21 条', { exact: true })).toBeVisible({ timeout: 15_000 });
    await page.getByRole('button', { name: '批量修改故障类型', exact: true }).click();
    const batchDialog = page.getByRole('dialog', { name: '批量修改故障类型', exact: true });
    await batchDialog.getByLabel('批量故障类型', { exact: true }).selectOption(CUSTOM_FAULTS[4]);
    await batchDialog.getByRole('button', { name: '修改', exact: true }).click();
    await batchDialog.getByRole('button', { name: '确认修改', exact: true }).click();
    await expect(batchDialog).toHaveCount(0);

    // Confirm updated fault label on Page 1 and Page 2.
    await expect(page.locator('tbody tr').first()).toContainText(CUSTOM_FAULTS[4]);
    await page.getByRole('button', { name: '下一页', exact: true }).click();
    await expect(page.getByText('第 2 页', { exact: true })).toBeVisible();
    await expect(page.locator('tbody tr').first()).toContainText(CUSTOM_FAULTS[4]);
    await assertNoOuterOverflow('数据管理');
    await captureScreenshot('04-data.png');
  } catch (error) {
    failed = true;
    console.error('[E2E failure]', error?.stack || error);
    throw error;
  } finally {
    stopWatcher = true;
    if (watcher) await watcher.catch(() => {});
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
    for (const station of [plcA, plcB, processPlc]) {
      if (station) await station.close().catch(() => {});
    }
    try {
      fs.rmSync(root, { recursive: true, force: true, maxRetries: 15, retryDelay: 200 });
    } catch (cleanupError) {
      console.warn('[E2E cleanup warning]', cleanupError.message);
    }
  }
});
