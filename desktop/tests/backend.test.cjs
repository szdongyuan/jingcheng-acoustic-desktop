const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { BackendError, RustBackend } = require("../dist-electron/backend.js");
const { isShutdownConfirmed } = require("../dist-electron/shutdown.js");
const { exportConfig, exportDevelopRunAudio, exportDevelopRunData, exportHistoricalReport, exportRecords } = require("../dist-electron/export.js");

const fixture = path.join(__dirname, "fixtures", "backend.cjs");
const start = (options = {}) => new RustBackend({
  executable: process.execPath,
  args: [fixture],
  timeoutMs: 1000,
  ...options,
});

test("audio preload preserves structured uncertainty and restricts operation names", async () => {
  let exposed;
  const calls = [];
  const electron = {
    contextBridge: { exposeInMainWorld(name, value) { assert.equal(name, "backend"); exposed = value; } },
    ipcRenderer: {
      async invoke(...args) { calls.push(args); return { ok: false, error: { code: "TIMEOUT", message: "未确认", requestMayHaveBeenSent: true } }; },
      on() {}, removeListener() {},
    },
  };
  const source = fs.readFileSync(path.join(__dirname, "../dist-electron/preload.js"), "utf8");
  vm.runInNewContext(source, { exports: {}, require(name) { assert.equal(name, "electron"); return electron; } });
  const reply = await exposed.invokePlayback("records.play", { audio_data_id: "9007199254740993" });
  assert.equal(reply.ok, false);
  assert.equal(reply.error.code, "TIMEOUT");
  assert.equal(reply.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls, [["backend:invoke", "records.play", { audio_data_id: "9007199254740993" }]]);
  const denied = await exposed.invokePlayback("auth.logout", {});
  assert.equal(denied.ok, false);
  assert.equal(denied.error.code, "INVALID_REQUEST");
  const capture = await exposed.invokeManualCapture("test.start_manual", { config_id: "9007199254740993", workorder: { barcode: "", product_model: "" } });
  assert.equal(capture.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[1], ["backend:invoke", "test.start_manual", { config_id: "9007199254740993", workorder: { barcode: "", product_model: "" } }]);
  const invalidCapture = await exposed.invokeManualCapture("records.play", {});
  assert.equal(invalidCapture.error.requestMayHaveBeenSent, false);
  const inputParams = { config_id: "9007199254740993", revision: "observed" };
  const input = await exposed.invokeConfigInput("config.update_input", inputParams);
  assert.equal(input.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[2], ["backend:invoke", "config.update_input", inputParams]);
  const invalidInput = await exposed.invokeConfigInput("auth.logout");
  assert.equal(invalidInput.error.requestMayHaveBeenSent, false);
  const metricParams = { config_id: "9007199254740993", channel_index: 5, revision: "observed", settings: { fft_nfft: 8192 } };
  const metrics = await exposed.invokeChannelMetrics("config.update_channel_metrics", metricParams);
  assert.equal(metrics.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[3], ["backend:invoke", "config.update_channel_metrics", metricParams]);
  const deniedMetrics = await exposed.invokeChannelMetrics("config.update_input");
  assert.equal(deniedMetrics.error.requestMayHaveBeenSent, false);
  const importParams = { config_id: "9007199254740993" };
  const imported = await exposed.invokeImportedAudio("test.import_audio_pick_source", importParams);
  assert.equal(imported.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[4], ["backend:invoke", "test.import_audio_pick_source", importParams]);
  const deniedImport = await exposed.invokeImportedAudio("test.import_audio_open_source", { source_path: "outside.wav" });
  assert.equal(deniedImport.error.requestMayHaveBeenSent, false);
  const clipParams = { playback_id: "a".repeat(32), source_token: "b".repeat(32), analysis_id: "c".repeat(32),
    wav_channel: 1, start_frame: "17", end_frame: "113" };
  const clip = await exposed.invokeImportedAudio("test.import_audio_play_clip", clipParams);
  assert.equal(clip.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[5], ["backend:invoke", "test.import_audio_play_clip", clipParams]);
  const deniedRecordPlay = await exposed.invokeImportedAudio("records.play");
  assert.equal(deniedRecordPlay.error.requestMayHaveBeenSent, false);
  const plcParams = { config_id: "9007199254740993", plc_id: "9007199254740995", revision: "observed" };
  const plc = await exposed.invokePlcSettings("config.update_plc", plcParams);
  assert.equal(plc.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[6], ["backend:invoke", "config.update_plc", plcParams]);
  const deniedPlc = await exposed.invokePlcSettings("factory.arm", plcParams);
  assert.equal(deniedPlc.error.requestMayHaveBeenSent, false);
  const meterParams = { config_id: "9007199254740993", revision: "observed", settings: { enabled: false } };
  const meter = await exposed.invokeCurrentMeterConfig("config.update_current_meter", meterParams);
  assert.equal(meter.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[7], ["backend:invoke", "config.update_current_meter", meterParams]);
  const deniedMeter = await exposed.invokeCurrentMeterConfig("config.update_plc", meterParams);
  assert.equal(deniedMeter.error.requestMayHaveBeenSent, false);
  const registryParams = { toolchain_id: "installed-tool" };
  const registry = await exposed.invokeAiRegistry("ai.toolchain_status", registryParams);
  assert.equal(registry.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[8], ["backend:ai-registry", "ai.toolchain_status", registryParams]);
  const deniedAi = await exposed.invokeAiRegistry("ai.package_dir_picker_scope");
  assert.equal(deniedAi.error.requestMayHaveBeenSent, false);
  assert.equal(calls.length, 9);
  const scan = { dataset_dir: "C:\\chosen", config_id: "1", toolchain_id: "installed-tool" };
  const dataset = await exposed.invokeAiDatasetEval("ai.dataset_eval_scan", scan);
  assert.equal(dataset.error.requestMayHaveBeenSent, true);
  assert.deepEqual(calls[9], ["backend:ai-dataset-eval", "ai.dataset_eval_scan", scan]);
  for (const method of ["ai.dataset_eval_picker_scope", "ai.dataset_eval_export_csv_file", "ai.dataset_eval_csv_status", "auth.logout"]) {
    const result = await exposed.invokeAiDatasetEval(method);
    assert.equal(result.error.code, "INVALID_REQUEST");
    assert.equal(result.error.requestMayHaveBeenSent, false);
  }
  assert.equal(calls.length, 10);
  const layoutParams = { config_id: '8', config_generation: 'gen-8' };
  await exposed.invokeDashboardLayout('test.dashboard_layout', layoutParams, 91);
  assert.deepEqual(calls[10], ['backend:invoke', 'test.dashboard_layout', layoutParams, 91]);
});

test("dataset renderer bridge preserves denial and delivery uncertainty", async () => {
  const ts = require("typescript");
  const source = fs.readFileSync(path.join(__dirname, "../src/backend.ts"), "utf8");
  const exports = {};
  const window = { backend: {} };
  vm.runInNewContext(ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText, { exports, window });
  const invoke = () => exports.invokeAiDatasetEval("ai.dataset_eval_start", { scan_id: "s" });
  assert.equal((await invoke()).error.code, "BACKEND_UNAVAILABLE");
  window.backend.invokeAiDatasetEval = async (method, params) => {
    assert.equal(method, "ai.dataset_eval_start");
    assert.equal(params.scan_id, "s");
    return { ok: false, error: { code: "FORBIDDEN", message: "denied", requestMayHaveBeenSent: false } };
  };
  assert.equal((await invoke()).error.code, "FORBIDDEN");
  assert.equal((await invoke()).error.requestMayHaveBeenSent, false);
  window.backend.invokeAiDatasetEval = async () => { throw new Error("disconnected"); };
  assert.equal((await invoke()).error.code, "BRIDGE_UNCERTAIN");
  assert.equal((await invoke()).error.requestMayHaveBeenSent, true);
});

test("dataset pickers fence the native selection and CSV writes use only the host path", async () => {
  const handlers = new Map();
  const calls = [];
  const frame = { url: "app://desktop/index.html" };
  const sender = { mainFrame: frame, setWindowOpenHandler() {}, on() {} };
  const event = { sender, senderFrame: frame };
  let session = "1", changeSession = false, deny = false, cancelSave = false, csvFails = false, dialogs = 0, polls = 0;
  const directory = path.resolve("chosen");
  let target = path.join(directory, "detail.wav");
  const electron = {
    app: { isPackaged: false, enableSandbox() {}, requestSingleInstanceLock: () => true, on() {},
      whenReady: () => Promise.resolve(), getAppPath: () => __dirname, setAppUserModelId() {} },
    session: { defaultSession: { webRequest: { onHeadersReceived() {} }, setPermissionRequestHandler() {}, setPermissionCheckHandler() {} } },
    protocol: { registerSchemesAsPrivileged() {}, handle() {} }, Menu: { setApplicationMenu() {} },
    ipcMain: { handle(name, fn) { handlers.set(name, fn); } },
    BrowserWindow: class { webContents = sender; isDestroyed() { return false; } removeMenu() {} once() {} on() {} loadURL() {} },
    dialog: {
      async showOpenDialog(_owner, options) {
        dialogs++; assert.equal(options.properties[0], "openDirectory");
        if (changeSession) session = "2";
        return { canceled: false, filePaths: [directory] };
      },
      async showSaveDialog(_owner, options) {
        dialogs++; assert.equal(options.defaultPath, "AI测试集评估明细.csv");
        return cancelSave ? { canceled: true } : { canceled: false, filePath: target };
      },
    },
  };
  const source = fs.readFileSync(path.join(__dirname, "../dist-electron/main.js"), "utf8");
  const requireMain = require("node:module").createRequire(path.join(__dirname, "../dist-electron/main.js"));
  vm.runInNewContext(source, { exports: {}, __dirname, process: { ...process, env: {} }, URL, setTimeout,
    require(name) {
      if (name === "electron") return electron;
      if (name === "./data-directory") return { sidecarEnvironment: () => ({}) };
      if (name === "./backend") return { BackendError, RustBackend: class {
        async invoke(method, params, _timeout, token) {
          calls.push([method, params]);
          if (method === 'test.dashboard_layout') return { token };
          if (method === "ai.dataset_eval_picker_scope") {
            if (deny) throw new BackendError("FORBIDDEN", "denied");
            return { session };
          }
          if (method === "ai.dataset_eval_export_csv_file") return { csv_id: "csv", phase: "running" };
          if (method === "ai.dataset_eval_csv_status") return csvFails
            ? { phase: "failed", fatal_error: { code: "EXPORT_DIR_CONFLICT", message: "do not overwrite the dataset" } }
            : { phase: ++polls === 1 ? "running" : "completed", target_path: target };
          throw new Error(`unexpected RPC: ${method}`);
        }
      } };
      return requireMain(name);
    },
  });
  await Promise.resolve();
  const invoke = handlers.get("backend:ai-dataset-eval");
  const generic = handlers.get("backend:invoke");
  for (const method of ["scan", "save_csv", "export_report", "picker_scope", "export_csv_file", "csv_status"]) {
    assert.equal((await generic(event, `ai.dataset_eval_${method}`, {})).error.code, "FORBIDDEN");
  }
  assert.equal((await invoke({}, "ai.dataset_eval_scan")).error.code, "FORBIDDEN");
  deny = true;
  assert.equal((await invoke(event, "ai.dataset_eval_pick_dataset_dir")).error.code, "FORBIDDEN");
  assert.equal(dialogs, 0);
  deny = false;
  assert.equal((await invoke(event, "ai.dataset_eval_pick_dataset_dir")).value.dataset_dir, directory);
  changeSession = true;
  assert.equal((await invoke(event, "ai.dataset_eval_pick_export_dir")).error.code, "AUTH_SESSION_CHANGED");
  const request = { job_id: "job", target_path: "untrusted.csv", threshold: 0.6, exclude_notlabel: true };
  cancelSave = true;
  assert.equal((await invoke(event, "ai.dataset_eval_save_csv", request)).value.canceled, true);
  cancelSave = false;
  assert.equal((await invoke(event, "ai.dataset_eval_save_csv", request)).error.code, "INVALID_TARGET");
  assert.equal(calls.some(([method]) => method === "ai.dataset_eval_export_csv_file"), false);
  target = path.join(directory, "detail.CSV");
  assert.equal((await invoke(event, "ai.dataset_eval_save_csv", request)).value.target_path, target);
  assert.equal(polls, 2);
  const [, write] = calls.find(([method]) => method === "ai.dataset_eval_export_csv_file");
  assert.deepEqual({ ...write }, { ...request, target_path: target, session: "2" });
  csvFails = true;
  const failure = await invoke(event, "ai.dataset_eval_save_csv", request);
  assert.equal(failure.error.code, "EXPORT_DIR_CONFLICT");
  assert.equal(failure.error.requestMayHaveBeenSent, false);
  const layoutParams = { config_id: '8', config_generation: 'gen-8' };
  assert.equal((await generic(event, 'test.dashboard_layout', layoutParams, 92)).value.token, 92);
  assert.deepEqual(calls.at(-1), ['test.dashboard_layout', layoutParams]);
  assert.equal((await generic(event, 'test.dashboard_layout', layoutParams, '92')).error.code, 'INVALID_REQUEST');
});

test("routes interleaved events and responses, including split UTF-8", async () => {
  const events = [];
  const backend = start({ onEvent: (event) => events.push(event) });
  try {
    assert.deepEqual(await backend.invoke("echo", { value: 123 }), { value: 123 });
    assert.deepEqual(events, [{ event: "progress", data: { text: "录音" } }]);
    await assert.rejects(backend.invoke("error"), (error) => error.code === "BAD_VALUE" && error.message === "输入错误");
    await backend.shutdown();
  } finally {
    backend.stop();
  }
});

test("timeout does not confuse a late response with a later request", async () => {
  const backend = start();
  try {
    await assert.rejects(backend.invoke("delay", {}, 40), (error) => error.code === "TIMEOUT" && /可能仍在执行/.test(error.message));
    await new Promise((resolve) => setTimeout(resolve, 150));
    assert.deepEqual(await backend.invoke("echo", { next: true }), { next: true });
  } finally {
    backend.stop();
  }
});

test("dashboard layout settlement follows the actual late reply without leaking its token into RPC params", async () => {
  const events = [];
  const backend = start({ args: ['-e', `
    let held;
    const send = data => console.log(JSON.stringify(data));
    require('node:readline').createInterface({ input: process.stdin }).on('line', line => {
      const request = JSON.parse(line);
      if (request.method === 'test.dashboard_layout') held = request;
      else {
        send({ id: request.id, result: held });
        send({ id: held.id, result: 'late' });
      }
    });`], onEvent(event) { events.push(event); } });
  try {
    await assert.rejects(backend.invoke('test.dashboard_layout', { config_id: '8' }, 30, 74), { code: 'TIMEOUT' });
    assert.deepEqual(events, [], 'caller timeout must not settle the backend request');
    assert.deepEqual(await backend.invoke('release'), { id: 1, method: 'test.dashboard_layout', params: { config_id: '8' } });
    // Another exchange fences processing of the first late reply without waiting on a missing event.
    await backend.invoke('release');
    assert.deepEqual(events, [{ event: 'dashboard_layout_settled', data: { id: 1, token: 74 } }]);
  } finally { backend.stop(); }
});

for (const mode of ['stop', 'fail']) {
  test(`dashboard layout ${mode} settles timed-out and pending callers and rejects future dispatches locally`, async () => {
    const events = [];
    const backend = start({ onEvent: event => events.push(event) });
    try {
      await assert.rejects(backend.invoke('test.dashboard_layout', {}, 20, 81), { code: 'TIMEOUT' });
      const pending = assert.rejects(backend.invoke('test.dashboard_layout', {}, 1000, 82), {
        code: mode === 'stop' ? 'BACKEND_STOPPED' : 'BACKEND_UNAVAILABLE', requestMayHaveBeenSent: true,
      });
      if (mode === 'stop') backend.stop();
      else await assert.rejects(backend.invoke('invalid'), { code: 'BACKEND_UNAVAILABLE' });
      await pending;
      await assert.rejects(backend.invoke('test.dashboard_layout', {}, 1000, 83), {
        code: 'BACKEND_UNAVAILABLE', requestMayHaveBeenSent: false,
      });
      assert.equal(events[0]?.event, 'backend.disconnected', 'signal disconnect before releasing the slot');
      assert.deepEqual(events.slice(1), [81, 82].map((token, index) => ({
        event: 'dashboard_layout_settled', data: { id: index + 1, token },
      })));
    } finally { backend.stop(); }
  });
}

test("unexpected exit fails pending and future requests", async () => {
  const events = [];
  const backend = start({ onEvent: (event) => events.push(event) });
  try {
    await assert.rejects(backend.invoke("crash"), (error) => error.code === "BACKEND_UNAVAILABLE");
    await assert.rejects(backend.invoke("echo"), (error) => error.code === "BACKEND_UNAVAILABLE");
    assert.equal(events.at(-1).event, "backend.disconnected");
  } finally {
    backend.stop();
  }
});

test("invalid protocol is reported without treating it as shutdown", async () => {
  const backend = start();
  try {
    await assert.rejects(backend.invoke("invalid"), (error) => error.code === "BACKEND_UNAVAILABLE" && /协议错误/.test(error.message));
    await assert.rejects(backend.invoke("system.shutdown"), (error) => error.code === "BACKEND_UNAVAILABLE");
  } finally {
    backend.stop();
  }
});

test("rejects invalid requests locally", async () => {
  const backend = start();
  try {
    await assert.rejects(backend.invoke("bad method"), (error) => error.code === "INVALID_REQUEST");
    const cyclic = {}; cyclic.self = cyclic;
    await assert.rejects(backend.invoke("echo", cyclic), (error) => error.code === "INVALID_REQUEST");
  } finally {
    backend.stop();
  }
});

test("shutdown requires an explicit positive acknowledgement", () => {
  assert.equal(isShutdownConfirmed({ ok: true }), true);
  for (const result of [null, undefined, {}, { ok: false }, { ok: "true" }, true]) {
    assert.equal(isShutdownConfirmed(result), false);
  }
});

test("an ordinary poll after stdin closes but before stream drainage cannot fail a clean shutdown", { timeout: 5000 }, async () => {
  const backend = start();
  try {
    const child = backend.child;
    let closed = false;
    child.once('close', () => { closed = true; });
    const poll = new Promise((resolve, reject) => child.once('exit', () => {
      // ChildProcess destroys stdin before emitting exit, then emits close
      // once the output streams drain. Invoke within that exact interval.
      try {
        assert.equal(closed, false);
        assert.equal(child.stdin.destroyed, true);
        assert.equal(child.stdin.writable, false);
        resolve(backend.invoke('system.status'));
      } catch (error) { reject(error); }
    }));
    const [request, shutdown] = await Promise.allSettled([poll, backend.shutdown(2000)]);
    assert.equal(request.status, 'rejected');
    assert.equal(request.reason.code, 'SHUTTING_DOWN');
    assert.equal(request.reason.requestMayHaveBeenSent, false);
    if (shutdown.status === 'rejected') throw shutdown.reason;
  } finally { backend.stop(); }
});

test("shutdown is not accepted when the backend exits abnormally after acknowledgement", async () => {
  const backend = start({ args: [fixture, "crash_after_ack"] });
  try {
    await assert.rejects(backend.shutdown(2000), (error) => error.code === "SHUTDOWN_FAILED");
  } finally { backend.stop(); }
});

test("clean exit without an acknowledgement is not a confirmed shutdown", async () => {
  const backend = start({ args: [fixture, "exit_without_ack"] });
  try {
    await assert.rejects(backend.shutdown(2000), (error) => error.code === "BACKEND_STOPPED");
  } finally { backend.stop(); }
});

test("shutdown times out when the backend acknowledges but does not exit", async () => {
  const backend = start({ args: [fixture, "hang_after_ack"] });
  try {
    await assert.rejects(backend.shutdown(500), (error) => error.code === "TIMEOUT");
  } finally { backend.stop(); }
});

test("protocol failure after acknowledgement is not a confirmed shutdown", async () => {
  const backend = start({ args: [fixture, "corrupt_after_ack"] });
  try {
    await assert.rejects(backend.shutdown(2000), (error) => error.code === "SHUTDOWN_FAILED");
  } finally { backend.stop(); }
});

test("a declined shutdown does not stop a running backend", async () => {
  const backend = start({ args: [fixture, "decline_shutdown"] });
  try {
    await assert.rejects(backend.shutdown(2000), (error) => error.code === "SHUTDOWN_UNCONFIRMED");
    assert.deepEqual(await backend.invoke("echo", { available: true }), { available: true });
  } finally { backend.stop(); }
});

test("export uses only the host-selected path and supports cancellation", async () => {
  const calls = [];
  const invoke = async (...args) => { calls.push(args); return { exported: 2 }; };
  const params = { ids: ["first", "second"], target_path: "C:\\untrusted.zip", other: true };
  assert.deepEqual(await exportRecords(params, async () => null, invoke), { cancelled: true });
  assert.equal(calls.length, 0);
  assert.deepEqual(await exportRecords(params, async () => "C:\\chosen\\output.zip", invoke), { exported: 2 });
  assert.deepEqual(calls[0], ["records.export", { ids: ["first", "second"], target_path: "C:\\chosen\\output.zip" }, 30 * 60_000]);
  let dialogShown = false;
  await assert.rejects(exportRecords({ ids: [] }, async () => { dialogShown = true; return null; }, invoke),
    (error) => error.code === "INVALID_REQUEST");
  assert.equal(dialogShown, false);
});

const developRun = "00000000-0000-4000-8000-000000000081";
const developAudio = "00000000-0000-4000-8000-000000000082";
const developPair = { run_id: developRun, audio_id: developAudio };
const developTicket = "isolated-audio-export-ticket";
const developTicketCall = ["develop.export_run_audio_ticket", developPair, 60_000];

test("develop audio export accepts only exact IDs and forwards the dialog's untouched ZIP path", async () => {
  const calls = [];
  const target = path.join(os.tmpdir(), "isolated-record.ZIP");
  let dialogCalls = 0;
  const choose = async () => { dialogCalls += 1; return target; };
  const backend = async (...args) => {
    calls.push(args);
    if (args[0] === "develop.export_run_audio_ticket") return { ticket: developTicket };
    return { ...developPair, path: target };
  };
  await assert.rejects(exportDevelopRunAudio({ ...developPair, target_zip: target }, choose, backend),
    error => error.code === "INVALID_REQUEST");
  await assert.rejects(exportDevelopRunAudio({ ...developPair, audio_id: "another-row" }, choose, backend),
    error => error.code === "INVALID_REQUEST");
  assert.equal(dialogCalls, 0);
  assert.deepEqual(calls, []);
  assert.deepEqual(await exportDevelopRunAudio(developPair, async () => null, backend), { cancelled: true });
  await assert.rejects(exportDevelopRunAudio(developPair, async () => "relative.zip", backend),
    error => error.code === "INVALID_TARGET");
  await assert.rejects(exportDevelopRunAudio(developPair, async () => path.join(os.tmpdir(), "fixture.wav"), backend),
    error => error.code === "INVALID_TARGET");
  assert.deepEqual(calls, [developTicketCall, developTicketCall, developTicketCall]);
  assert.deepEqual(await exportDevelopRunAudio(developPair, choose, backend),
    { ...developPair, cancelled: false, path: target });
  assert.deepEqual(calls.slice(-2), [
    developTicketCall,
    ["develop.export_run_audio", { ...developPair, target_zip: target, ticket: developTicket }, 30 * 60_000],
  ]);
});

test("develop audio export distinguishes unsupported AI from uncertain delivery and never replays", async () => {
  const target = path.join(os.tmpdir(), "never-written.zip");
  const choose = async () => target;
  const replies = [
    [new BackendError("ANALYSIS_AI_UNAVAILABLE", "analysis"), "RUN_AUDIO_EXPORT_AI_UNSUPPORTED", false],
    [new BackendError("CAPTURE_RECOVERY_NOT_NATIVE", "legacy"), "RUN_AUDIO_EXPORT_NOT_NATIVE", false],
    [new BackendError("TIMEOUT", "transport", true), "RUN_AUDIO_EXPORT_UNCERTAIN", true],
    [{ ...developPair, audio_id: developRun, path: target }, "RUN_AUDIO_EXPORT_UNCERTAIN", true],
    [{ ...developPair, path: target + ".other" }, "RUN_AUDIO_EXPORT_UNCERTAIN", true],
  ];
  const calls = [];
  for (const [reply, code, uncertain] of replies) {
    await assert.rejects(exportDevelopRunAudio(developPair, choose, async (...args) => {
      calls.push(args);
      if (args[0] === "develop.export_run_audio_ticket") return { ticket: developTicket };
      if (reply instanceof Error) throw reply;
      return reply;
    }), error => error.code === code && error.requestMayHaveBeenSent === uncertain
      && (!uncertain || error.message.includes(target)));
  }
  assert.equal(calls.filter(([method]) => method === "develop.export_run_audio").length, replies.length);
  await assert.rejects(exportDevelopRunAudio(developPair, async () => { throw new Error("picker must stay closed"); },
    async () => { throw new BackendError("TIMEOUT", "ticket", true); }),
  error => error.code === "TIMEOUT" && error.requestMayHaveBeenSent === false);
});

const batchPairs = count => Array.from({ length: count }, (_, index) => {
  const id = value => `00000000-0000-4000-8000-${value.toString(16).padStart(12, "0")}`;
  return { run_id: id(0x100 + 2 * index), audio_id: id(0x101 + 2 * index) };
});
const batchRecord = pair => ({ ...pair, sample_rate_hz: 48000, frame_count: 1234,
  source_channels: [3, 0], pcm16_sha256: "a".repeat(64) });

test("develop audio batch preserves all 100 exact selections across one native save", async () => {
  const selections = batchPairs(100);
  const request = { selections: selections.map(pair => ({ ...pair })) };
  const target = path.join(os.tmpdir(), "audio-group.ZIP");
  const calls = [];
  let dialogCalls = 0;
  const exported = await exportDevelopRunAudio(request, async () => {
    dialogCalls += 1;
    request.selections[0].audio_id = developAudio;
    return target;
  }, async (...args) => {
    calls.push(args);
    return args[0] === "develop.export_run_audio_ticket" ? { ticket: developTicket }
      : { records: selections.map(batchRecord), path: target };
  });
  assert.equal(dialogCalls, 1);
  assert.deepEqual(exported, { cancelled: false, selections, path: target });
  assert.deepEqual(calls, [
    ["develop.export_run_audio_ticket", { selections }, 60_000],
    ["develop.export_run_audio", { selections, ticket: developTicket, target_zip: target }, 30 * 60_000],
  ]);
});

test("develop audio batch rejects all ambiguous IDs and paths before authorizing the dialog", async () => {
  const [left, right] = batchPairs(2);
  for (const input of [
    { selections: [] },
    { selections: batchPairs(101) },
    { selections: [left, left] },
    { selections: [left, { ...right, run_id: left.run_id }] },
    { selections: [left, { ...right, audio_id: left.audio_id }] },
    { selections: [left, { ...right, run_id: "00000000-0000-4000-8000-000000000AB0" }] },
    { selections: [left, { ...right, target_zip: "untrusted.zip" }] },
    { selections: [left], ...right },
    { selections: [left], target_zip: "untrusted.zip" },
    { selections: [, right] },
  ]) {
    await assert.rejects(exportDevelopRunAudio(input,
      async () => assert.fail("an invalid batch must not open a dialog"),
      async () => assert.fail("an invalid batch must not authorize or save")),
    error => error.code === "INVALID_REQUEST" && error.requestMayHaveBeenSent === false);
  }
});

test("develop audio batch rejects incomplete export receipts without replaying the save", async () => {
  const selections = batchPairs(2);
  const pathName = path.join(os.tmpdir(), "group-evidence.zip");
  const records = selections.map(batchRecord);
  for (const response of [
    { path: pathName, selections },
    { path: pathName, records: records.slice(1) },
    { path: pathName, records: [records[1], records[0]] },
    { path: pathName, records: [records[0], { ...records[1], run_id: records[0].run_id }] },
    { path: pathName, records: [records[0], { ...records[1], frame_count: 0 }] },
    { path: pathName, records: [records[0], { ...records[1], source_channels: [0, 0] }] },
    { path: pathName, records: [records[0], { ...records[1], pcm16_sha256: "no-digest" }] },
    { path: pathName + ".other", records },
  ]) {
    const calls = [];
    await assert.rejects(exportDevelopRunAudio({ selections }, async () => pathName, async (...args) => {
      calls.push(args[0]);
      return args[0] === "develop.export_run_audio_ticket" ? { ticket: developTicket } : response;
    }), error => error.code === "RUN_AUDIO_EXPORT_UNCERTAIN" && error.requestMayHaveBeenSent === true && error.message.includes(pathName));
    assert.deepEqual(calls, ["develop.export_run_audio_ticket", "develop.export_run_audio"]);
  }
});

test("develop audio preload calls a fixed IPC channel with single and batch selections", async () => {
  let exposed;
  const calls = [];
  const source = fs.readFileSync(path.join(__dirname, "../dist-electron/preload.js"), "utf8");
  vm.runInNewContext(source, {
    exports: {},
    require: () => ({
      contextBridge: { exposeInMainWorld(_name, api) { exposed = api; } },
      ipcRenderer: {
        async invoke(...args) { calls.push(args); return { ok: true, value: { cancelled: true } }; },
      },
    }),
  });
  assert.deepEqual(await exposed.exportDevelopRunAudio(developPair), { ok: true, value: { cancelled: true } });
  const batch = { selections: batchPairs(2) };
  assert.deepEqual(await exposed.exportDevelopRunAudio(batch), { ok: true, value: { cancelled: true } });
  assert.deepEqual(calls, [["develop:export-run-audio", developPair], ["develop:export-run-audio", batch]]);
});

test("configuration export uses only the confirmed host path", async () => {
  const calls = [];
  const invoke = async (...args) => { calls.push(args); return { cancelled: false }; };
  const params = { config_id: 7, target_path: "C:\\untrusted.dy" };
  assert.deepEqual(await exportConfig(params, async () => null, invoke), { cancelled: true });
  assert.equal(calls.length, 0);
  await assert.rejects(exportConfig(params, async () => "C:\\chosen\\wrong.wav", invoke),
    (error) => error.code === "INVALID_TARGET");
  assert.equal(calls.length, 0);
  assert.deepEqual(await exportConfig(params, async () => "C:\\chosen\\config.DY", invoke), { cancelled: false });
  assert.deepEqual(calls[0], ["config.export", { config_id: 7, target_path: "C:\\chosen\\config.DY" }, 30 * 60_000]);
  let dialogShown = false;
  await assert.rejects(exportConfig({ config_id: Number.MAX_SAFE_INTEGER + 1 }, async () => { dialogShown = true; return null; }, invoke),
    (error) => error.code === "INVALID_REQUEST");
  assert.equal(dialogShown, false);
});

test("configuration export validates AI choices before opening a native dialog", async () => {
  const calls = [];
  const target = "C:\\chosen\\AI.dy";
  let dialogs = 0;
  const choose = async () => { dialogs += 1; return target; };
  const invoke = async (...args) => { calls.push(args); return { cancelled: false, ai_toolchain: true, ai_program_files: 2 }; };
  await assert.rejects(exportConfig({ config_id: 7, include_ai_package: true }, choose, invoke), error => error.code === "INVALID_REQUEST");
  await assert.rejects(exportConfig({ config_id: 7, include_ai_toolchain: "true", include_ai_package: false }, choose, invoke), error => error.code === "INVALID_REQUEST");
  assert.equal(dialogs, 0);
  const params = { config_id: 7, include_ai_toolchain: true, include_ai_package: true, target_path: "C:\\ignored.dy" };
  assert.deepEqual(await exportConfig(params, choose, invoke), { cancelled: false, ai_toolchain: true, ai_program_files: 2 });
  assert.deepEqual(calls, [["config.export", { config_id: 7, target_path: target, include_ai_toolchain: true, include_ai_package: true }, 30 * 60_000]]);
});

test("report export checks the exact scope and never replays a malformed save acknowledgment", async () => {
  const requestId = "0".repeat(32);
  const target = path.join(os.tmpdir(), "chosen-report.html");
  const privatePath = path.join(os.tmpdir(), "ignored.html");
  const calls = [];
  const uncertain = [];
  const full = { cancelled: false, html_path: target, csv_path: target.replace(/\.html$/, ".csv") };
  async function invoke(method, params) {
    calls.push([method, params]);
    if (method === "records.report_status") return { request_id: requestId, phase: "complete" };
    return full;
  }
  const params = { request_id: requestId, target_path: privatePath };
  assert.deepEqual(await exportHistoricalReport(params, async () => null, invoke, () => {}), { cancelled: true });
  assert.deepEqual(calls, [["records.report_status", { request_id: requestId }]]);
  calls.length = 0;
  assert.deepEqual(await exportHistoricalReport(params, async () => target, invoke, () => {}), full);
  assert.deepEqual(calls, [
    ["records.report_status", { request_id: requestId }],
    ["records.report_publish", { request_id: requestId, target_path: target }],
  ]);
  calls.length = 0;
  await assert.rejects(exportHistoricalReport(params, async () => target, async (method, args) => {
    if (method === "records.report_status") return invoke(method, args);
    calls.push([method, args]);
    return { cancelled: false };
  }, file => uncertain.push(file)), error => error.code === "REPORT_EXPORT_UNCERTAIN" && error.requestMayHaveBeenSent);
  assert.equal(calls.filter(([method]) => method === "records.report_publish").length, 1);
  assert.deepEqual(uncertain, [target]);
});

test("an interrupted configuration export remains uncertain if the worker later publishes", async () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "jingchen-export-test-"));
  const target = path.join(directory, "config.dy");
  const reports = [];
  const backend = start();
  try {
    await assert.rejects(exportConfig({ config_id: 7 }, async () => target,
      (method, params) => backend.invoke(method, params), value => reports.push(value)),
      error => error.code === "EXPORT_UNCERTAIN" && error.message.includes(target));
    assert.deepEqual(reports, [target]);
    for (let attempt = 0; attempt < 100 && !fs.existsSync(target); attempt += 1) {
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    assert.equal(fs.readFileSync(target, "utf8"), "late package");
    await assert.rejects(exportConfig({ config_id: 7 }, async () => target,
      (method, params) => backend.invoke(method, params), value => reports.push(value)),
      error => error.code === "BACKEND_UNAVAILABLE" && !error.requestMayHaveBeenSent);
    assert.deepEqual(reports, [target]);
  } finally {
    backend.stop();
    if (fs.existsSync(target)) fs.unlinkSync(target);
    fs.rmdirSync(directory);
  }
});

test("an interrupted recording export retains its target when the worker continues", async () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "jingchen-export-test-"));
  const target = path.join(directory, "audio.zip");
  const reports = [];
  const backend = start();
  try {
    await assert.rejects(exportRecords({ ids: ["first"] }, async () => target,
      (method, params) => backend.invoke(method, params), value => reports.push(value)),
      error => error.code === "EXPORT_UNCERTAIN" && error.message.includes(target));
    assert.deepEqual(reports, [target]);
    for (let attempt = 0; attempt < 100 && !fs.existsSync(target); attempt += 1) {
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    assert.equal(fs.readFileSync(target, "utf8"), "late package");
  } finally {
    backend.stop();
    if (fs.existsSync(target)) fs.unlinkSync(target);
    fs.rmdirSync(directory);
  }
});

test("develop run data export handles xlsx and zip modes, cancellation, and ticket checks", async () => {
  const runIds = batchPairs(2).map(pair => pair.run_id);
  const excelOnly = { include_excel: true, include_audio: false, include_database: false, include_current_csv: false };
  const mixedOpts = { include_excel: true, include_audio: true, include_database: true, include_current_csv: true };
  const zeroCounts = {
    selected_runs: 2, exported_runs: 2, skipped_runs: 0,
    audio_runs_emitted: 0, audio_runs_skipped: 0, audio_files_emitted: 0,
    current_runs_emitted: 0, current_runs_skipped: 0,
  };
  const targetXlsx = path.join(os.tmpdir(), "summary.xlsx");
  const targetZip = path.join(os.tmpdir(), "bundle.zip");

  const xlsxCalls = [];
  const xlsxKinds = [];
  const xlsxReceipt = await exportDevelopRunData({ run_ids: runIds, options: excelOnly }, async kind => {
    xlsxKinds.push(kind);
    return targetXlsx;
  }, async (...args) => {
    xlsxCalls.push(args);
    return args[0] === "develop.export_run_data_ticket"
      ? { ticket: developTicket, output_kind: "xlsx" }
      : { path: targetXlsx, output_kind: "xlsx", counts: zeroCounts };
  });
  assert.deepEqual(xlsxKinds, ["xlsx"]);
  assert.deepEqual(xlsxReceipt, { cancelled: false, path: targetXlsx, output_kind: "xlsx", counts: zeroCounts });
  assert.deepEqual(xlsxCalls, [
    ["develop.export_run_data_ticket", { run_ids: runIds, options: excelOnly }, 60_000],
    ["develop.export_run_data", { run_ids: runIds, options: excelOnly, target_path: targetXlsx, ticket: developTicket }, 30 * 60_000],
  ]);

  const zipCalls = [];
  const zipKinds = [];
  const zipCounts = { ...zeroCounts, audio_runs_emitted: 2, audio_files_emitted: 4, current_runs_emitted: 1, current_runs_skipped: 1 };
  const zipReceipt = await exportDevelopRunData({ run_ids: runIds, options: mixedOpts }, async kind => {
    zipKinds.push(kind);
    return targetZip;
  }, async (...args) => {
    zipCalls.push(args);
    return args[0] === "develop.export_run_data_ticket"
      ? { ticket: developTicket, output_kind: "zip" }
      : { path: targetZip, output_kind: "zip", counts: zipCounts };
  });
  assert.deepEqual(zipKinds, ["zip"]);
  assert.deepEqual(zipReceipt, { cancelled: false, path: targetZip, output_kind: "zip", counts: zipCounts });
  assert.equal(zipCalls[1][1].target_path, targetZip);

  const cancelCalls = [];
  const cancelled = await exportDevelopRunData({ run_ids: runIds, options: mixedOpts }, async () => null, async (...args) => {
    cancelCalls.push(args[0]);
    return { ticket: developTicket, output_kind: "zip" };
  });
  assert.deepEqual(cancelled, { cancelled: true });
  assert.deepEqual(cancelCalls, ["develop.export_run_data_ticket"]);

  await assert.rejects(exportDevelopRunData({ run_ids: runIds, options: excelOnly },
    async () => assert.fail("ticket mismatch must not open dialog"),
    async () => ({ ticket: developTicket, output_kind: "zip" })),
  error => error.code === "INVALID_REPLY");
});

test("develop run data export validates inputs and rejects inconsistent receipts", async () => {
  const [r1, r2] = batchPairs(2).map(pair => pair.run_id);
  const excelOnly = { include_excel: true, include_audio: false, include_database: false, include_current_csv: false };
  const allFalse = { include_excel: false, include_audio: false, include_database: false, include_current_csv: false };
  const overLimitIds = Array.from({ length: 10001 }, (_, idx) =>
    `00000000-0000-4000-8000-${(idx + 1).toString(16).padStart(12, "0")}`);
  for (const invalid of [
    { run_ids: [], options: excelOnly },
    { run_ids: overLimitIds, options: excelOnly },
    { run_ids: [r1, r1], options: excelOnly },
    { run_ids: ["not-a-uuid"], options: excelOnly },
    { run_ids: [r1, r2], options: allFalse },
    { run_ids: [r1], options: excelOnly, extra: true },
  ]) {
    await assert.rejects(exportDevelopRunData(invalid,
      async () => assert.fail("invalid request must not open dialog"),
      async () => assert.fail("invalid request must not invoke backend")),
    error => error.code === "INVALID_REQUEST" && error.requestMayHaveBeenSent === false);
  }

  const target = path.join(os.tmpdir(), "bad-receipt.zip");
  const mixedOpts = { include_excel: true, include_audio: true, include_database: false, include_current_csv: false };
  const validCounts = {
    selected_runs: 1, exported_runs: 1, skipped_runs: 0,
    audio_runs_emitted: 1, audio_runs_skipped: 0, audio_files_emitted: 1,
    current_runs_emitted: 0, current_runs_skipped: 0,
  };
  for (const badReply of [
    { path: target + ".other", output_kind: "zip", counts: validCounts },
    { path: target, output_kind: "xlsx", counts: validCounts },
    { path: target, output_kind: "zip", counts: { ...validCounts, audio_files_emitted: -1 } },
    { path: target, output_kind: "zip", counts: { ...validCounts, current_runs_skipped: undefined } },
  ]) {
    await assert.rejects(exportDevelopRunData({ run_ids: [r1], options: mixedOpts }, async () => target, async method => {
      return method === "develop.export_run_data_ticket" ? { ticket: developTicket, output_kind: "zip" } : badReply;
    }), error => error.code === "RUN_DATA_EXPORT_UNCERTAIN" && error.requestMayHaveBeenSent === true);
  }
});

test("develop run data preload calls a fixed IPC channel", async () => {
  let exposed;
  const calls = [];
  const source = fs.readFileSync(path.join(__dirname, "../dist-electron/preload.js"), "utf8");
  vm.runInNewContext(source, {
    exports: {},
    require: () => ({
      contextBridge: { exposeInMainWorld(_name, api) { exposed = api; } },
      ipcRenderer: {
        async invoke(...args) { calls.push(args); return { ok: true, value: { cancelled: true } }; },
      },
    }),
  });
  const payload = {
    run_ids: [developRun],
    options: { include_excel: true, include_audio: false, include_database: false, include_current_csv: false },
  };
  assert.deepEqual(await exposed.exportDevelopRunData(payload), { ok: true, value: { cancelled: true } });
  assert.deepEqual(calls, [["develop:export-run-data", payload]]);
});

test("packaged dist-electron/main.js path is preserved and electron/src runId validators match identically", async () => {
  const mainJsPath = path.join(__dirname, "../dist-electron/main.js");
  assert.equal(fs.existsSync(mainJsPath), true, "dist-electron/main.js must stay at its exact packaged path");

  const electronRunId = require("../dist-electron/runId.js");
  const ts = require("typescript");
  const srcRunIdSource = fs.readFileSync(path.join(__dirname, "../src/runId.ts"), "utf8");
  const srcExports = {};
  vm.runInNewContext(
    ts.transpileModule(srcRunIdSource, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText,
    { exports: srcExports },
  );

  const cases = [
    ["12345678-1234-4321-8234-123456789abc", true, true],
    ["MD3726120204558_20261203_083015_A3F9K2", true, false],
    ["NOSN_20240229_235960_000000", true, false],
    ["M-1-_20000229_000000_ZZZZZZ", true, false],
    [`${"A".repeat(48)}_20261231_235959_ABC123`, true, false],
    ["a_20261203_083015_A3F9K2", true, false],
    ["", false, false],
    ["12345678-1234-4321-8234-123456789ABC", false, false],
    ["_SN_20261203_083015_A3F9K2", false, false],
    ["-SN_20261203_083015_A3F9K2", false, false],
    ["SN_20261203_083015_a3f9k2", false, false],
    ["SN_20260229_083015_A3F9K2", false, false],
    ["SN_19000229_083015_A3F9K2", false, false],
    ["SN_20260431_083015_A3F9K2", false, false],
    ["SN_20261203_240000_A3F9K2", false, false],
    ["SN_20261203_086000_A3F9K2", false, false],
    ["SN_20261203_083061_A3F9K2", false, false],
    ["SN_00000101_000000_A3F9K2", false, false],
    [`${"A".repeat(49)}_20261231_235959_ABC123`, false, false],
    [null, false, false],
    [123, false, false],
  ];

  for (const [input, expectedRunId, expectedUuid] of cases) {
    assert.equal(electronRunId.isRunId(input), expectedRunId, `electron isRunId(${String(input)})`);
    assert.equal(srcExports.isRunId(input), expectedRunId, `src isRunId(${String(input)})`);
    assert.equal(electronRunId.isUuid4(input), expectedUuid, `electron isUuid4(${String(input)})`);
    assert.equal(srcExports.isUuid4(input), expectedUuid, `src isUuid4(${String(input)})`);
  }

  // Electron export bridges accept readable run_id alongside UUIDv4 while keeping audio_id strictly UUIDv4
  const readableRun = "MD3726120204558_20261203_083015_A3F9K2";
  const validAudio = "12345678-1234-4321-8234-123456782001";
  const audioCancelled = await exportDevelopRunAudio(
    { run_id: readableRun, audio_id: validAudio },
    async () => null,
    async () => ({ ticket: "ticket-1" }),
  );
  assert.deepEqual(audioCancelled, { cancelled: true });

  await assert.rejects(
    exportDevelopRunAudio(
      { run_id: readableRun, audio_id: readableRun },
      async () => assert.fail("non-UUID audio_id must be rejected"),
      async () => assert.fail("non-UUID audio_id must not invoke backend"),
    ),
    error => error.code === "INVALID_REQUEST",
  );

  const dataCancelled = await exportDevelopRunData(
    {
      run_ids: [readableRun, "12345678-1234-4321-8234-123456781001"],
      options: { include_excel: true, include_audio: false, include_database: false, include_current_csv: false },
    },
    async () => null,
    async () => ({ ticket: "ticket-2", output_kind: "xlsx" }),
  );
  assert.deepEqual(dataCancelled, { cancelled: true });
});

test("ai.dataset_eval_export_report generates HTML, XLSX, and PDF reports with session fencing and dataset-dir protection", async (t) => {
  const zlib = require("node:zlib");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "jc-eval-report-test-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const datasetDir = path.join(root, "dataset");
  const exportDir = path.join(root, "exports");
  fs.mkdirSync(datasetDir, { recursive: true });
  fs.mkdirSync(exportDir, { recursive: true });

  // Verify preload permits ai.dataset_eval_export_report
  let preloadExposed;
  const preloadCalls = [];
  const preloadSource = fs.readFileSync(path.join(__dirname, "../dist-electron/preload.js"), "utf8");
  vm.runInNewContext(preloadSource, {
    exports: {},
    require(name) {
      assert.equal(name, "electron");
      return {
        contextBridge: { exposeInMainWorld(_n, val) { preloadExposed = val; } },
        ipcRenderer: {
          async invoke(...args) { preloadCalls.push(args); return { ok: true, value: { canceled: true } }; },
          on() {},
          removeListener() {},
        },
      };
    },
  });
  const preloadReply = await preloadExposed.invokeAiDatasetEval("ai.dataset_eval_export_report", { job_id: "job-1", threshold: 0.65 });
  assert.equal(preloadReply.ok, true);
  assert.deepEqual(preloadCalls[0], ["backend:ai-dataset-eval", "ai.dataset_eval_export_report", { job_id: "job-1", threshold: 0.65 }]);

  // Verify main.js IPC handler across HTML, XLSX, PDF, and security checks
  const handlers = new Map();
  const frame = { url: "app://desktop/index.html" };
  const sender = { mainFrame: frame, setWindowOpenHandler() {}, on() {} };
  const event = { sender, senderFrame: frame };
  let sessionToken = "sess-1";
  let cancelDialog = false;
  let targetPath = path.join(exportDir, "report.html");
  const pdfChecks = [];

  class MockBrowserWindow {
    constructor(opts) {
      this._opts = opts;
      this._destroyed = false;
      if (!this._isPdfWindow()) {
        this.webContents = sender;
      } else {
        pdfChecks.push(opts);
        this.webContents = {
          async printToPDF(pdfOpts) {
            assert.equal(pdfOpts.pageSize, "A4");
            return Buffer.from("%PDF-1.7\n1 0 obj\n<<>>\nendobj\n%%EOF\n", "utf8");
          },
        };
      }
    }
    _isPdfWindow() {
      return Boolean(this._opts?.webPreferences && this._opts.webPreferences.javascript === false);
    }
    isDestroyed() { return this._destroyed; }
    destroy() { this._destroyed = true; }
    removeMenu() {}
    once() {}
    on() {}
    async loadURL() {}
    async loadFile(htmlPath) {
      const content = fs.readFileSync(htmlPath, "utf8");
      assert.match(content, /AI 模型测试集推理评估报告/);
    }
  }

  const electron = {
    app: {
      isPackaged: false,
      enableSandbox() {},
      requestSingleInstanceLock: () => true,
      on() {},
      whenReady: () => Promise.resolve(),
      getAppPath: () => __dirname,
      setAppUserModelId() {},
    },
    session: {
      defaultSession: {
        webRequest: { onHeadersReceived() {} },
        setPermissionRequestHandler() {},
        setPermissionCheckHandler() {},
      },
      fromPartition(partition, opts) {
        assert.match(partition, /^temp-ai-eval-pdf-/);
        assert.equal(opts?.cache, false);
        return {
          webRequest: {
            onBeforeRequest(fn) {
              let blockedExternal = false;
              fn({ url: "https://example.com/leak.png" }, (res) => { blockedExternal = Boolean(res.cancel); });
              assert.equal(blockedExternal, true);
            },
          },
        };
      },
    },
    protocol: { registerSchemesAsPrivileged() {}, handle() {} },
    Menu: { setApplicationMenu() {} },
    ipcMain: { handle(name, fn) { handlers.set(name, fn); } },
    BrowserWindow: MockBrowserWindow,
    dialog: {
      async showSaveDialog(_owner, options) {
        assert.equal(options.title, "导出 AI 测试集评估报告");
        assert.deepEqual([...options.filters].map((f) => f.extensions[0]), ["html", "pdf", "xlsx"]);
        return cancelDialog ? { canceled: true } : { canceled: false, filePath: targetPath };
      },
    },
  };

  const sampleRows = [
    {
      sample_id: 1,
      name: "ok_sample_<1>.wav",
      true_label: "OK",
      morphology: "single_channel_wav",
      source_files: [path.join(datasetDir, "OK", "ok_sample_1.wav")],
      source_file_count: 1,
      sample_rate_hz: 48000,
      audio_frames: 96000,
      channel_mapping: { strategy: "matched_ch", mapped_channels: [{ source_channel_index: 0, source_channel_number: 1, config_channel: 0, ai_channel_index: 0 }] },
      status: "ok",
      score: 0.42,
      raw_passed: false,
      window: { window_start_sec: 0.5, window_end_sec: 2.0, effective_window_duration_ms: 1500 },
      duration_ms: 35,
      message: null,
    },
    {
      sample_id: 2,
      name: "=SUM(1,2)_ng_miss.wav",
      true_label: "NG",
      morphology: "split_channels",
      source_files: [path.join(datasetDir, "NG", "ng_miss_CH1.wav"), path.join(datasetDir, "NG", "ng_miss_CH2.wav")],
      source_file_count: 2,
      sample_rate_hz: 48000,
      audio_frames: 96000,
      channel_mapping: { strategy: "ordinal_fallback", mapped_channels: [{ source_channel_index: 0, source_channel_number: 1, config_channel: 0, ai_channel_index: 0 }] },
      status: "ok",
      score: 0.88,
      raw_passed: true,
      window: { window_start_sec: 0.5, window_end_sec: 2.0, effective_window_duration_ms: 1500 },
      duration_ms: 41,
      message: null,
    },
    {
      sample_id: 3,
      name: "ng_caught.wav",
      true_label: "NG",
      morphology: "multi_channel_wav",
      source_files: [path.join(datasetDir, "NG", "ng_caught.wav")],
      source_file_count: 1,
      sample_rate_hz: 48000,
      audio_frames: 96000,
      channel_mapping: { strategy: "matched_ch", mapped_channels: [{ source_channel_index: 0, source_channel_number: 2, config_channel: 1, ai_channel_index: 0 }] },
      status: "ok",
      score: 0.15,
      raw_passed: false,
      window: null,
      duration_ms: 28,
      message: null,
    },
  ];

  const mainSource = fs.readFileSync(path.join(__dirname, "../dist-electron/main.js"), "utf8");
  const requireMain = require("node:module").createRequire(path.join(__dirname, "../dist-electron/main.js"));
  vm.runInNewContext(mainSource, {
    exports: {},
    __dirname,
    process: { ...process, env: {} },
    URL,
    setTimeout,
    require(name) {
      if (name === "electron") return electron;
      if (name === "./data-directory") return { sidecarEnvironment: () => ({}) };
      if (name === "./backend") {
        return {
          BackendError,
          RustBackend: class {
            async invoke(method, params) {
              if (method === "ai.dataset_eval_picker_scope") return { session: sessionToken };
              if (method === "ai.dataset_eval_status") {
                return {
                  job_id: params.job_id,
                  scan_id: "scan-r1",
                  phase: "completed",
                  default_threshold: 0.6,
                  total_samples: sampleRows.length,
                  completed_samples: sampleRows.length,
                  succeeded_samples: sampleRows.length,
                  failed_samples: 0,
                  pending_samples: 0,
                  elapsed_ms: 3200,
                };
              }
              if (method === "ai.dataset_eval_scan_status") {
                return {
                  scan_id: "scan-r1",
                  phase: "ready",
                  dataset_dir: datasetDir,
                  first_channel_only: false,
                  exclude_notlabel: false,
                  toolchain: { toolchain_id: "tc-motor", execution_mode: "resident_process" },
                  config: {
                    config_id: "12",
                    selected_channels: [0, 1],
                    analysis_window_offset_ms: 500,
                    analysis_duration: 1.5,
                    allow_incomplete_recording_analysis: false,
                  },
                  summary: {
                    total_samples: 3,
                    ok_samples: 1,
                    ng_samples: 2,
                    notlabel_samples: 0,
                    split_channels_samples: 1,
                    multi_channel_samples: 1,
                    single_channel_samples: 1,
                    excluded_notlabel_samples: 0,
                    ignored_files: 0,
                    corrupt_files: 0,
                  },
                  warning_count: 0,
                };
              }
              if (method === "ai.dataset_eval_results") {
                return {
                  items: sampleRows,
                  total: sampleRows.length,
                  offset: 0,
                  next_offset: sampleRows.length,
                  has_more: false,
                };
              }
              throw new Error(`unexpected RPC: ${method}`);
            }
          },
        };
      }
      return requireMain(name);
    },
  });
  await Promise.resolve();
  const invoke = handlers.get("backend:ai-dataset-eval");
  const req = { job_id: "job-r1", threshold: 0.65, toolchain_name: "声学CNN模型", config_name: "产线工位1" };

  // Parameter validation
  assert.equal((await invoke(event, "ai.dataset_eval_export_report", { job_id: "", threshold: 0.5 })).error.code, "INVALID_REQUEST");
  assert.equal((await invoke(event, "ai.dataset_eval_export_report", { job_id: "job-r1", threshold: 1.5 })).error.code, "INVALID_REQUEST");

  // Cancel
  cancelDialog = true;
  assert.deepEqual({ ...(await invoke(event, "ai.dataset_eval_export_report", req)).value }, { canceled: true });
  cancelDialog = false;

  // Unsupported extension
  targetPath = path.join(exportDir, "report.docx");
  assert.equal((await invoke(event, "ai.dataset_eval_export_report", req)).error.code, "INVALID_TARGET");

  // Conflict with dataset dir
  targetPath = path.join(datasetDir, "report.html");
  assert.equal((await invoke(event, "ai.dataset_eval_export_report", req)).error.code, "EXPORT_DIR_CONFLICT");

  // 1) HTML export
  targetPath = path.join(exportDir, "report.html");
  const htmlReply = await invoke(event, "ai.dataset_eval_export_report", req);
  assert.equal(htmlReply.ok, true);
  assert.equal(htmlReply.value.format, "html");
  const htmlText = fs.readFileSync(targetPath, "utf8");
  assert.match(htmlText, /声学CNN模型/);
  assert.match(htmlText, /产线工位1/);
  assert.match(htmlText, /<svg viewBox=/);
  assert.match(htmlText, /ok_sample_&lt;1&gt;\.wav/);
  assert.match(htmlText, /漏检 NG→OK/);

  // 2) XLSX export + ZIP/XML + formula-injection check
  targetPath = path.join(exportDir, "report.xlsx");
  const xlsxReply = await invoke(event, "ai.dataset_eval_export_report", req);
  assert.equal(xlsxReply.ok, true);
  assert.equal(xlsxReply.value.format, "xlsx");
  const xlsxBuf = fs.readFileSync(targetPath);
  assert.equal(xlsxBuf.readUInt32LE(0), 0x04034b50);
  // Extract all local zip entries and verify XML contents
  const entries = new Map();
  let cursor = 0;
  while (cursor + 30 <= xlsxBuf.length && xlsxBuf.readUInt32LE(cursor) === 0x04034b50) {
    const compSize = xlsxBuf.readUInt32LE(cursor + 18);
    const nameLen = xlsxBuf.readUInt16LE(cursor + 26);
    const extraLen = xlsxBuf.readUInt16LE(cursor + 28);
    const entryName = xlsxBuf.subarray(cursor + 30, cursor + 30 + nameLen).toString("utf8");
    const dataStart = cursor + 30 + nameLen + extraLen;
    const inflated = zlib.inflateRawSync(xlsxBuf.subarray(dataStart, dataStart + compSize)).toString("utf8");
    entries.set(entryName, inflated);
    cursor = dataStart + compSize;
  }
  assert.ok(entries.has("[Content_Types].xml"));
  assert.match(entries.get("xl/workbook.xml"), /评估总览/);
  assert.match(entries.get("xl/workbook.xml"), /错判与异常样本/);
  assert.match(entries.get("xl/workbook.xml"), /全部样本明细/);
  assert.match(entries.get("xl/worksheets/sheet1.xml"), /声学CNN模型/);
  // Formula-injection guard: '=SUM(1,2)_ng_miss.wav' starts with leading apostrophe (&apos;=SUM...)
  assert.match(entries.get("xl/worksheets/sheet2.xml"), /&apos;=SUM\(1,2\)_ng_miss\.wav/);

  // 3) PDF export
  targetPath = path.join(exportDir, "report.pdf");
  const pdfReply = await invoke(event, "ai.dataset_eval_export_report", req);
  assert.equal(pdfReply.ok, true);
  assert.equal(pdfReply.value.format, "pdf");
  assert.equal(pdfChecks.length, 1);
  assert.equal(pdfChecks[0].webPreferences.sandbox, true);
  assert.equal(pdfChecks[0].webPreferences.javascript, false);
  const pdfBytes = fs.readFileSync(targetPath, "utf8");
  assert.match(pdfBytes, /^%PDF-1\.7/);
});
