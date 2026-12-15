const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { createRequire } = require("node:module");
const ts = require("typescript");
const { BackendError } = require("../dist-electron/backend.js");

const channel = "backend:archive-ai-infer";
const rpc = suffix => `runs.archive_ai_${suffix}`;
const publicMethods = ["toolchains", "start", "status", "results", "cancel", "export_csv", "export_xlsx"].map(rpc);
const privateMethods = ["picker_scope", "export_start", "export_status"].map(rpc);
const errorReply = (code, message, requestMayHaveBeenSent = false) => ({
  ok: false, error: { code, message, requestMayHaveBeenSent },
});
const forbidden = errorReply("FORBIDDEN", "不允许此操作");
const success = value => ({ ok: true, value });
const compiled = name => path.join(__dirname, "../dist-electron", `${name}.js`);

function loadPreload(invoke) {
  let exposed;
  const electron = {
    contextBridge: { exposeInMainWorld(name, value) { assert.equal(name, "backend"); exposed = value; } },
    ipcRenderer: { invoke },
  };
  vm.runInNewContext(fs.readFileSync(compiled("preload"), "utf8"), {
    exports: {}, require(name) { assert.equal(name, "electron"); return electron; },
  });
  return exposed;
}

async function loadMain({ invoke = () => assert.fail("unexpected RPC"), save = () => assert.fail("unexpected Save Dialog") } = {}) {
  const handlers = new Map();
  const calls = [];
  const dialogs = [];
  const frame = { url: "app://desktop/index.html" };
  const sender = { mainFrame: frame, setWindowOpenHandler() {}, on() {} };
  const event = { sender, senderFrame: frame };
  class BrowserWindow {
    webContents = sender;
    isDestroyed() { return false; }
    removeMenu() {}
    once() {}
    on() {}
    loadURL() {}
  }
  const electron = {
    app: { isPackaged: false, enableSandbox() {}, requestSingleInstanceLock: () => true, on() {},
      whenReady: () => Promise.resolve(), getAppPath: () => __dirname, setAppUserModelId() {} },
    session: { defaultSession: { webRequest: { onHeadersReceived() {} }, setPermissionRequestHandler() {}, setPermissionCheckHandler() {} } },
    protocol: { registerSchemesAsPrivileged() {}, handle() {} }, Menu: { setApplicationMenu() {} },
    ipcMain: { handle(name, fn) { handlers.set(name, fn); } },
    BrowserWindow,
    dialog: { async showSaveDialog(owner, options) {
      assert.ok(owner instanceof BrowserWindow);
      calls.push(["dialog"]);
      dialogs.push(structuredClone(options));
      return save();
    } },
  };
  const requireMain = createRequire(compiled("main"));
  vm.runInNewContext(fs.readFileSync(compiled("main"), "utf8"), {
    exports: {}, __dirname, process: { ...process, env: {} }, URL, Error,
    Date: class extends Date { constructor() { super(2026, 0, 2, 3, 4, 5); } },
    setTimeout(callback, ms) { calls.push(["wait", ms]); queueMicrotask(callback); },
    require(name) {
      if (name === "electron") return electron;
      if (name === "./data-directory") return { sidecarEnvironment: () => ({}) };
      if (name === "./backend") return { BackendError, RustBackend: class {
        async invoke(method, params) {
          calls.push([method, structuredClone(params)]);
          return invoke(method, params);
        }
      } };
      return requireMain(name);
    },
  });
  await Promise.resolve();
  async function dispatch(name, source, ...args) {
    assert.ok(handlers.has(name), `missing IPC handler: ${name}`);
    return structuredClone(await handlers.get(name)(source, ...args));
  }
  return { calls, dialogs, event, dispatch, request: (...args) => dispatch(channel, event, ...args) };
}

function loadRenderer(backend) {
  const exports = {};
  const source = fs.readFileSync(path.join(__dirname, "../src/backend.ts"), "utf8");
  vm.runInNewContext(ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText, {
    exports, window: { backend },
  });
  return exports.invokeArchiveAiInfer;
}

test("archive AI preload rejects unknown and private methods and forwards only allowlisted calls", async () => {
  const calls = [];
  const bridge = loadPreload(async (...args) => { calls.push(structuredClone(args)); return success(null); });
  assert.equal(typeof bridge.invokeArchiveAiInfer, "function", "missing preload bridge");
  for (const method of [...privateMethods, rpc("unknown"), "auth.logout", null]) {
    assert.deepEqual(structuredClone(await bridge.invokeArchiveAiInfer(method)),
      errorReply("INVALID_REQUEST", "无效的批量 AI 推理操作"));
  }
  assert.deepEqual(calls, []);
  for (const method of publicMethods) assert.deepEqual(await bridge.invokeArchiveAiInfer(method), success(null));
  assert.deepEqual(calls, publicMethods.map(method => [channel, method, {}]));
});

test("archive AI main rejects foreign frames, non-allowlisted operations, and all generic routes", async () => {
  const main = await loadMain();
  for (const event of [
    { ...main.event, sender: {} },
    { ...main.event, senderFrame: { url: "app://desktop/index.html" } },
    { ...main.event, senderFrame: null },
  ]) {
    assert.deepEqual(await main.dispatch(channel, event, rpc("start"), {}), forbidden);
  }
  for (const method of [...privateMethods, "auth.logout", rpc("unknown"), 7]) {
    assert.deepEqual(await main.request(method, {}), forbidden);
  }
  for (const method of [...privateMethods, ...publicMethods, rpc("unknown")]) {
    assert.deepEqual(await main.dispatch("backend:invoke", main.event, method, {}),
      { ok: false, error: { code: "FORBIDDEN", message: "不允许此操作" } });
  }
  assert.deepEqual(main.calls, []);
});

test("archive AI start preserves success, backend denials and delivery uncertainty through the renderer wrapper", async () => {
  const params = { run_ids: ["run-1"], toolchain_id: "model", channel_mode: "primary_acoustic" };
  const ack = { job_id: "job", phase: "running", total_runs: 1 };
  let failure;
  const main = await loadMain({ invoke(method) {
    assert.equal(method, rpc("start"));
    if (failure) throw failure;
    return ack;
  } });
  const bridge = loadPreload((name, ...args) => main.dispatch(name, main.event, ...args));
  const renderer = loadRenderer(bridge);
  assert.equal(typeof renderer, "function", "missing renderer bridge");
  const start = async () => structuredClone(await renderer(rpc("start"), params));
  assert.deepEqual(await start(), success(ack));
  failure = new BackendError("CAPTURE_BUSY", "当前正在录音");
  assert.deepEqual(await start(), errorReply("CAPTURE_BUSY", "当前正在录音"));
  failure = new BackendError("TIMEOUT", "开始推理未确认", true);
  assert.deepEqual(await start(), errorReply("TIMEOUT", "开始推理未确认", true));
  assert.deepEqual(main.calls, Array.from({ length: 3 }, () => [rpc("start"), params]));

  assert.deepEqual(structuredClone(await loadRenderer(undefined)(rpc("toolchains"))),
    errorReply("BACKEND_UNAVAILABLE", "AI 批量推理桥接不可用，请重新启动应用。"));
});

test("archive AI export validates job_id and authorizes the native dialog before showing it", async () => {
  let authorized = false;
  const main = await loadMain({ invoke(method) {
    assert.equal(method, rpc("picker_scope"));
    if (!authorized) throw new BackendError("FORBIDDEN", "仅管理员或工程师可导出");
    return { session: "" };
  } });
  for (const params of [undefined, null, {}, { job_id: 1 }, { job_id: "" }]) {
    assert.equal((await main.request(rpc("export_csv"), params)).error.code, "INVALID_REQUEST");
  }
  assert.deepEqual(main.calls, []);
  assert.deepEqual(await main.request(rpc("export_csv"), { job_id: "job" }),
    errorReply("FORBIDDEN", "仅管理员或工程师可导出"));
  authorized = true;
  assert.equal((await main.request(rpc("export_csv"), { job_id: "job" })).error.code, "INVALID_REPLY");
  assert.deepEqual(main.calls, [[rpc("picker_scope"), {}], [rpc("picker_scope"), {}]]);
});

test("archive AI export locks a pending Save Dialog and treats cancellation as success", async () => {
  const opened = Promise.withResolvers();
  const selection = Promise.withResolvers();
  let saveCalls = 0;
  const main = await loadMain({ invoke: () => ({ session: "1" }), save() {
    if (++saveCalls > 1) return { canceled: true };
    opened.resolve();
    return selection.promise;
  } });
  const pending = main.request(rpc("export_csv"), { job_id: "job" });
  await Promise.race([opened.promise, pending]);
  assert.equal((await main.dispatch("backend:invoke", main.event, "config.golden_pick_source", {})).error.code, "BACKEND_BUSY");
  assert.deepEqual(await main.request(rpc("export_xlsx"), { job_id: "job" }),
    errorReply("ARCHIVE_AI_BUSY", "已有导出任务正在进行，请等待完成"));
  selection.resolve({ canceled: true });
  assert.deepEqual(await pending, success({ canceled: true }));
  assert.deepEqual(main.calls, [[rpc("picker_scope"), {}], ["dialog"]]);
  assert.deepEqual(await main.request(rpc("export_xlsx"), { job_id: "job" }), success({ canceled: true }));
});

test("archive AI export rejects missing, relative and wrong-extension targets before reauthorizing", async () => {
  let filePath;
  const main = await loadMain({ invoke: () => ({ session: "1" }), save: () => ({ canceled: false, filePath }) });
  for (filePath of [undefined, "relative.csv", path.resolve("wrong.xlsx"), path.resolve("upper.CSV")]) {
    const result = await main.request(rpc("export_csv"), { job_id: "job" });
    assert.equal(result.error.code, "INVALID_TARGET");
    assert.equal(result.error.requestMayHaveBeenSent, false);
  }
  assert.deepEqual(main.calls, Array.from({ length: 4 }, () => [[rpc("picker_scope"), {}], ["dialog"]]).flat());
});

test("archive AI export rechecks the sender and original scope after the native picker", async () => {
  for (const drift of ["sender", "scope", "logout", "sender during recheck"]) {
    const target = path.resolve("report.xlsx");
    let scopeQueries = 0;
    const main = await loadMain({ invoke(method) {
      assert.equal(method, rpc("picker_scope"));
      if (++scopeQueries === 1) return { session: "1" };
      if (drift === "logout") throw new BackendError("UNAUTHENTICATED", "请先登录");
      if (drift === "sender during recheck") main.event.senderFrame.url = "https://untrusted.example";
      return { session: drift === "scope" ? "2" : "1" };
    }, save() {
      if (drift === "sender") main.event.senderFrame.url = "https://untrusted.example";
      return { canceled: false, filePath: target };
    } });
    const result = await main.request(rpc("export_xlsx"), { job_id: "job" });
    assert.equal(result.error.code, "AUTH_SESSION_CHANGED", drift);
    assert.equal(result.error.requestMayHaveBeenSent, false, drift);
    assert.deepEqual(main.calls, [[rpc("picker_scope"), {}], ["dialog"],
      ...(drift === "sender" ? [] : [[rpc("picker_scope"), {}]])], drift);
  }
});

test("archive AI exports CSV and XLSX to the native target and polls every 100 ms while running", async () => {
  for (const format of ["csv", "xlsx"]) {
    const target = path.resolve(`report.${format}`);
    let polls = 0;
    const main = await loadMain({ invoke(method) {
      if (method === rpc("picker_scope")) return { session: "1" };
      if (method === rpc("export_start")) return { export_id: "export", phase: "running" };
      assert.equal(method, rpc("export_status"));
      assert.ok(++polls <= 2, "polled after completion");
      return { phase: polls === 2 ? "completed" : "running", target_path: target };
    }, save: () => ({ canceled: false, filePath: target }) });
    const result = await main.request(rpc(`export_${format}`), {
      job_id: "job", target_path: path.resolve("renderer-controlled.txt"), format: "txt", session: "fake",
    });
    assert.deepEqual(result, success({ canceled: false, target_path: target, format }));
    assert.equal(main.dialogs.length, 1);
    const [dialog] = main.dialogs;
    assert.equal(dialog.title, "导出 AI 批量推理对比报告");
    assert.equal(path.basename(dialog.defaultPath), `AI批量推理对比_20260102_030405.${format}`);
    assert.deepEqual(dialog.filters.map(filter => filter.extensions), [[format]]);
    assert.deepEqual(main.calls, [
      [rpc("picker_scope"), {}], ["dialog"], [rpc("picker_scope"), {}],
      [rpc("export_start"), { job_id: "job", format, target_path: target, session: "1" }],
      [rpc("export_status"), { export_id: "export" }], ["wait", 100], [rpc("export_status"), { export_id: "export" }],
    ]);
  }
});

test("archive AI export rejects overlapping exports while polling and unlocks on completion", async () => {
  const polling = Promise.withResolvers();
  const finish = Promise.withResolvers();
  const targetA = path.resolve("first.csv");
  const targetB = path.resolve("next.xlsx");
  let dialogs = 0;
  let pollsA = 0;
  let active;
  const main = await loadMain({ async invoke(method, params) {
    if (method === rpc("picker_scope")) return { session: "1" };
    if (method === rpc("export_start")) {
      active = { id: params.job_id, target: params.target_path };
      return { export_id: active.id, phase: "running" };
    }
    assert.equal(method, rpc("export_status"));
    if (params.export_id === "job-a") {
      if (++pollsA === 1) return { phase: "running" };
      polling.resolve();
      await finish.promise;
    }
    if (active.id !== params.export_id) throw new BackendError("ARCHIVE_AI_NOT_FOUND", "导出任务不存在");
    return { phase: "completed", target_path: active.target };
  }, save: () => ({ canceled: false, filePath: ++dialogs === 1 ? targetA : targetB }) });

  const first = main.request(rpc("export_csv"), { job_id: "job-a" });
  try {
    await Promise.race([polling.promise, first]);
    assert.equal(pollsA, 2);
    const callsWhilePolling = main.calls.slice();
    for (const method of [rpc("export_xlsx"), rpc("export_csv")]) {
      assert.deepEqual(await main.request(method, { job_id: "job-b" }),
        errorReply("ARCHIVE_AI_BUSY", "已有导出任务正在进行，请等待完成"));
    }
    assert.deepEqual(main.calls, callsWhilePolling, "overlapping exports must not open dialogs or send RPCs");
  } finally {
    finish.resolve();
  }
  assert.deepEqual(await first, success({ canceled: false, target_path: targetA, format: "csv" }));
  assert.deepEqual(await main.request(rpc("export_xlsx"), { job_id: "job-b" }),
    success({ canceled: false, target_path: targetB, format: "xlsx" }));
  assert.equal(dialogs, 2);
});

test("archive AI export preserves terminal failures and rejects invalid backend acknowledgements or status", async () => {
  const target = path.resolve("report.xlsx");
  for (const { ack = { export_id: "export", phase: "running" }, status, expected, polled = true } of [
    { status: { phase: "failed", fatal_error: { code: "EXPORT_IO_FAILED", message: "目标文件正被 Excel 占用" } },
      expected: errorReply("EXPORT_IO_FAILED", "目标文件正被 Excel 占用") },
    { status: { phase: "cancelled", fatal_error: { code: "ARCHIVE_AI_CANCELLED", message: "导出已取消" } },
      expected: errorReply("ARCHIVE_AI_CANCELLED", "导出已取消") },
    { status: { phase: "completed", target_path: path.resolve("other.xlsx") } },
    { status: { phase: "failed", fatal_error: null } },
    { ack: { phase: "running" }, polled: false },
    { ack: { export_id: "export", phase: "completed" }, polled: false },
  ]) {
    const main = await loadMain({ invoke(method) {
      if (method === rpc("picker_scope")) return { session: "1" };
      if (method === rpc("export_start")) return ack;
      assert.equal(method, rpc("export_status"));
      return status;
    }, save: () => ({ canceled: false, filePath: target }) });
    const result = await main.request(rpc("export_xlsx"), { job_id: "job" });
    if (expected) assert.deepEqual(result, expected);
    else {
      assert.equal(result.error.code, "INVALID_REPLY");
      assert.equal(result.error.requestMayHaveBeenSent, true);
    }
    assert.equal(main.calls.filter(([method]) => method === rpc("export_status")).length, polled ? 1 : 0);
    assert.equal(main.calls.some(([method]) => method === "wait"), false);
  }
});
