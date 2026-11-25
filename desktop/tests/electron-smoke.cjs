const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const assert = require("node:assert/strict");

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function openDebugger(url) {
  const socket = new WebSocket(url);
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", reject, { once: true });
  });
  let nextId = 1;
  const pending = new Map();
  socket.addEventListener("message", (event) => {
    const message = JSON.parse(event.data);
    if (!pending.has(message.id)) return;
    const { resolve, reject, timer } = pending.get(message.id);
    pending.delete(message.id);
    clearTimeout(timer);
    if (message.error) reject(new Error(message.error.message));
    else resolve(message.result);
  });
  socket.addEventListener("close", () => {
    for (const request of pending.values()) {
      clearTimeout(request.timer);
      request.reject(new Error("Electron debugger disconnected"));
    }
    pending.clear();
  });
  return {
    command(method, params = {}) {
      const id = nextId++;
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          pending.delete(id);
          reject(new Error(`Electron debugger command timed out: ${method}`));
        }, 10_000);
        pending.set(id, { resolve, reject, timer });
        socket.send(JSON.stringify({ id, method, params }));
      });
    },
    close() { socket.close(); },
  };
}

async function main() {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "jingchen-smoke-"));
  const useFixture = process.env.JINGCHEN_E2E_FIXTURE === "1";
  const databasePath = path.join(temp, useFixture ? "fixture.db" : "missing.db");
  const dataRoot = path.join(temp, "application");
  fs.mkdirSync(dataRoot);
  if (useFixture) {
    const fixture = spawnSync("python", [path.join(__dirname, "create_fixture.py"), databasePath], {
      encoding: "utf8", windowsHide: true,
      env: { ...process.env, APP_DB_PATH: databasePath, JINGCHEN_BASE_DIR: dataRoot },
    });
    if (fixture.status !== 0) throw new Error(`无法创建测试数据库：${fixture.stderr || fixture.error?.message || "未知错误"}`);
  }
  const electron = require("electron");
  const child = spawn(electron, [
    path.resolve(__dirname, ".."),
    "--use-fake-device-for-media-stream",
    "--remote-debugging-port=0",
    `--user-data-dir=${temp}`,
  ], {
    windowsHide: true,
    stdio: ["ignore", "pipe", "pipe"],
    env: {
      ...process.env,
      ELECTRON_RENDERER_URL: "",
      JINGCHEN_SMOKE_TEST: "1",
      APP_DB_PATH: databasePath,
      JINGCHEN_BASE_DIR: dataRoot,
    },
  });
  let stderr = "";
  child.stderr.on("data", (chunk) => { stderr += chunk.toString(); });
  const exited = new Promise((resolve) => child.once("close", (code) => resolve(code)));
  let debuggerClient;
  try {
    const deadline = Date.now() + 30_000;
    let devtoolsUrl;
    while (Date.now() < deadline && !devtoolsUrl && child.exitCode === null) {
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) devtoolsUrl = match[1];
      else await wait(100);
    }
    assert.ok(devtoolsUrl, `Electron debugging endpoint unavailable: ${stderr}`);
    const endpoint = new URL(devtoolsUrl);
    let page;
    while (Date.now() < deadline && !page) {
      const pages = await fetch(`http://${endpoint.host}/json/list`).then((response) => response.json());
      page = pages.find((item) => item.type === "page" && item.url.startsWith("app://desktop/"));
      if (!page) await wait(100);
    }
    assert.ok(page, `Application page unavailable: ${stderr}`);
    debuggerClient = await openDebugger(page.webSocketDebuggerUrl);
    let value;
    while (Date.now() < deadline) {
      const response = await debuggerClient.command("Runtime.evaluate", {
        expression: `({bridge:typeof window.backend?.invoke, text:document.body.innerText,
          role:document.querySelector('.login-card select')?.value,
          credentials:document.querySelectorAll('.login-card input').length})`,
        returnByValue: true,
      });
      value = response.result.value;
      if (value?.bridge === "function" && value.text.includes("智能电机检测") && value.text.includes("直接登录")) break;
      await wait(100);
    }
    assert.equal(value?.bridge, "function", `preload unavailable: ${stderr}`);
    assert.match(value.text, /智能电机检测/, `React application did not render: ${stderr}`);
    assert.match(value.text, /直接登录/, `Direct operator login did not render: ${stderr}`);
    assert.equal(value.role, '操作员');
    assert.equal(value.credentials, 0);
    const response = await debuggerClient.command("Runtime.evaluate", {
      expression: "window.backend.invoke('system.status')",
      awaitPromise: true,
      returnByValue: true,
    });
    assert.ok(!response.exceptionDetails, JSON.stringify(response.exceptionDetails));
    assert.equal(response.result.value.database.ready, useFixture);
    if (useFixture) {
      await debuggerClient.command('Runtime.evaluate', {
        expression: `(() => {
          const select = document.querySelector('.login-card select');
          select.value = '管理员';
          select.dispatchEvent(new Event('change', { bubbles: true }));
        })()`,
      });
      await debuggerClient.command("Runtime.evaluate", {
        expression: `(() => {
          const inputs = document.querySelectorAll('.login-card input');
          const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
          set.call(inputs[0], 'fixture_admin'); inputs[0].dispatchEvent(new Event('input', { bubbles: true }));
          set.call(inputs[1], 'fixture-password'); inputs[1].dispatchEvent(new Event('input', { bubbles: true }));
        })()`,
      });
      await wait(100);
      await debuggerClient.command("Runtime.evaluate", {
        expression: "document.querySelector('.login-submit').click()",
      });
      let layout;
      while (Date.now() < deadline) {
        const result = await debuggerClient.command("Runtime.evaluate", {
          expression: `(() => {
            const nav = document.querySelector('.legacy-nav');
            const left = document.querySelector('.legacy-test-left');
            const right = document.querySelector('.legacy-dashboard');
            if (!nav || !left || !right) return null;
            const l = left.getBoundingClientRect(), r = right.getBoundingClientRect();
            return { tabs: [...nav.querySelectorAll('button')].map(b => b.textContent.trim()),
              cards: [...left.querySelectorAll('h2')].map(h => h.textContent.trim()),
              left: { x:l.x, width:l.width }, right: { x:r.x, width:r.width } };
          })()`, returnByValue: true,
        });
        layout = result.result.value;
        if (layout) break;
        await wait(100);
      }
      assert.deepEqual(layout?.tabs, ["测试", "数据管理", "配置", "AI管理", "硬件"]);
      assert.deepEqual(layout?.cards, ["工单输入", "控制面板", "今日数据统计", "视频预览"]);
      assert.ok(layout.right.x >= layout.left.x + layout.left.width && layout.right.width > 0,
        `测试页左右布局异常：${JSON.stringify(layout)}`);
      let configChoice = '';
      while (Date.now() < deadline) {
        const result = await debuggerClient.command('Runtime.evaluate', {
          expression: "document.querySelector('.test-config-selector')?.innerText || ''", returnByValue: true,
        });
        configChoice = result.result.value;
        if (configChoice.includes('测试配置')) break;
        await wait(100);
      }
      assert.match(configChoice, /测试配置/);
      await debuggerClient.command('Runtime.evaluate', { expression: "document.querySelector('.test-config-choice input').click()" });
      const selectedConfig = await debuggerClient.command('Runtime.evaluate', {
        expression: "document.querySelector('.test-config-selection')?.innerText || ''", returnByValue: true,
      });
      assert.match(selectedConfig.result.value, /已选 1 项/);
      await debuggerClient.command("Runtime.evaluate", {
        expression: "[...document.querySelectorAll('.legacy-nav button')].find(b => b.textContent.trim() === '数据管理').click()",
      });
      let summary;
      while (Date.now() < deadline) {
        const result = await debuggerClient.command("Runtime.evaluate", {
          expression: `(() => ({
            text: document.querySelector('.page-label-summary')?.textContent || '',
            fullReportDisabled: [...document.querySelectorAll('button')].find(b => b.textContent.trim() === '统计报告')?.disabled,
          }))()`, returnByValue: true,
        });
        summary = result.result.value;
        if (summary?.text.includes('本页标签统计（3 条）')) break;
        await wait(100);
      }
      assert.match(summary?.text || '', /本页标签统计（3 条）：OK 1 · NG 1 · 未标注\/其他 1/);
      assert.equal(summary?.fullReportDisabled, process.platform !== 'win32');
      if (process.platform === 'win32') {
        const clicked = await debuggerClient.command("Runtime.evaluate", {
          expression: `(() => {
            const button = document.querySelector('button[aria-label="播放录音 fixture-ok"]');
            if (!button || button.disabled) return false;
            button.click();
            return true;
          })()`, returnByValue: true,
        });
        assert.equal(clicked.result.value, true, '历史录音播放按钮未就绪');
        const playbackDeadline = Date.now() + 5_000;
        let playbackNotice = '';
        do {
          const notice = await debuggerClient.command("Runtime.evaluate", {
            expression: "document.querySelector('.playback-notice')?.innerText || ''", returnByValue: true,
          });
          playbackNotice = notice.result.value;
          if (playbackNotice.includes('播放失败')) break;
          await wait(50);
        } while (Date.now() < playbackDeadline);
        assert.match(playbackNotice, /播放失败.*录音文件缺失/);

        await debuggerClient.command('Runtime.evaluate', {
          expression: "[...document.querySelectorAll('.legacy-record-toolbar button')].find(b => b.textContent.trim() === '录音核验').click()",
        });
        await debuggerClient.command('Runtime.evaluate', {
          expression: `(() => {
            const input = document.querySelector('[aria-labelledby=record-recovery-title] input');
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, 'smoke-not-reserved');
            input.dispatchEvent(new Event('input', { bubbles: true }));
          })()`,
        });
        await debuggerClient.command('Runtime.evaluate', {
          expression: "document.querySelector('[aria-labelledby=record-recovery-title] form').dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))",
        });
        const recoveryDeadline = Date.now() + 5_000;
        let recoveryResult = '';
        do {
          const result = await debuggerClient.command('Runtime.evaluate', {
            expression: "document.querySelector('[aria-labelledby=record-recovery-title]')?.innerText || ''", returnByValue: true,
          });
          recoveryResult = result.result.value;
          if (recoveryResult.includes('未找到该请求的录音预留收据')) break;
          await wait(50);
        } while (Date.now() < recoveryDeadline);
        assert.match(recoveryResult, /未找到该请求的录音预留收据/);
        await debuggerClient.command('Runtime.evaluate', {
          expression: "document.querySelector('button[aria-label=关闭录音核验]').click()",
        });
      }
      await debuggerClient.command("Runtime.evaluate", {
        expression: "[...document.querySelectorAll('.legacy-nav button')].find(b => b.textContent.trim() === '配置').click()",
      });
      let configReady = false;
      while (Date.now() < deadline && !configReady) {
        const result = await debuggerClient.command("Runtime.evaluate", {
          expression: "!![...document.querySelectorAll('button')].find(b => b.textContent.trim() === '新建配置' && !b.disabled)",
          returnByValue: true,
        });
        configReady = result.result.value;
        if (!configReady) await wait(100);
      }
      assert.equal(configReady, true, "配置页面未能启用新建操作");
      await debuggerClient.command("Runtime.evaluate", {
        expression: `[...document.querySelectorAll('button')].find(b => b.textContent.trim() === '新建配置').click()`,
      });
      const navigationLocked = await debuggerClient.command("Runtime.evaluate", {
        expression: "[...document.querySelectorAll('.legacy-nav button')].every(b => b.disabled)", returnByValue: true,
      });
      assert.equal(navigationLocked.result.value, true, "配置对话框打开时导航应保持锁定");
      await debuggerClient.command("Runtime.evaluate", {
        expression: `(() => {
          const input = document.querySelector('[role=dialog] input');
          Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, '烟测新配置');
          input.dispatchEvent(new Event('input', { bubbles: true }));
        })()`,
      });
      await wait(100);
      await debuggerClient.command("Runtime.evaluate", {
        expression: "document.querySelector('[role=dialog] form').dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))",
      });
      let createdText = "";
      while (Date.now() < deadline) {
        const result = await debuggerClient.command("Runtime.evaluate", { expression: "document.body.innerText", returnByValue: true });
        createdText = result.result.value || "";
        if (createdText.includes("已新建配置") && createdText.includes("烟测新配置")) break;
        await wait(100);
      }
      assert.match(createdText, /已新建配置/);
      assert.match(createdText, /烟测新配置/);
      await debuggerClient.command("Runtime.evaluate", {
        expression: "[...document.querySelectorAll('button')].find(b => b.textContent.trim() === '重命名').click()",
      });
      await debuggerClient.command("Runtime.evaluate", {
        expression: `(() => {
          const input = document.querySelector('[role=dialog] input');
          Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, '烟测已改名');
          input.dispatchEvent(new Event('input', { bubbles: true }));
        })()`,
      });
      await wait(100);
      await debuggerClient.command("Runtime.evaluate", {
        expression: "document.querySelector('[role=dialog] form').dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))",
      });
      let renamedText = "";
      while (Date.now() < deadline) {
        const result = await debuggerClient.command("Runtime.evaluate", { expression: "document.body.innerText", returnByValue: true });
        renamedText = result.result.value || "";
        if (renamedText.includes("配置名称已保存") && renamedText.includes("烟测已改名")) break;
        await wait(100);
      }
      assert.match(renamedText, /配置名称已保存/);
      assert.match(renamedText, /烟测已改名/);
      let timingReady = false;
      while (Date.now() < deadline && !timingReady) {
        const result = await debuggerClient.command('Runtime.evaluate', {
          expression: "!![...document.querySelectorAll('button')].find(b => b.textContent.trim() === '编辑时长' && !b.disabled)", returnByValue: true,
        });
        timingReady = result.result.value;
        if (!timingReady) await wait(100);
      }
      assert.equal(timingReady, true, '配置时长编辑未就绪');
      await debuggerClient.command('Runtime.evaluate', {
        expression: "[...document.querySelectorAll('button')].find(b => b.textContent.trim() === '编辑时长').click()",
      });
      await debuggerClient.command('Runtime.evaluate', {
        expression: `(() => {
          const inputs = document.querySelectorAll('[role=dialog] input');
          const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
          for (const [index, value] of [[0, '6'], [1, '4'], [2, '200']]) {
            set.call(inputs[index], value); inputs[index].dispatchEvent(new Event('input', { bubbles: true }));
          }
          inputs[3].click();
        })()`,
      });
      await debuggerClient.command('Runtime.evaluate', {
        expression: "document.querySelector('[role=dialog] form').dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))",
      });
      let timingText = '';
      while (Date.now() < deadline) {
        const result = await debuggerClient.command('Runtime.evaluate', { expression: 'document.body.innerText', returnByValue: true });
        timingText = result.result.value || '';
        if (timingText.includes('录音和分析时长已保存')) break;
        await wait(100);
      }
      assert.match(timingText, /录音和分析时长已保存/);
      const savedTiming = await debuggerClient.command('Runtime.evaluate', {
        expression: `window.backend.invoke('config.list', {page: 1, page_size: 50})
          .then(list => window.backend.invoke('config.get', {config_id: list.configs.find(row => row.config_name === '烟测已改名').config_id}))
          .then(value => value.config)`, awaitPromise: true, returnByValue: true,
      });
      assert.ok(!savedTiming.exceptionDetails, JSON.stringify(savedTiming.exceptionDetails));
      assert.equal(savedTiming.result.value.record_duration, 6);
      assert.equal(savedTiming.result.value.analysis_duration, 4);
      assert.equal(savedTiming.result.value.analysis_window_offset_ms, 200);
      assert.equal(savedTiming.result.value.allow_incomplete_recording_analysis, 1);
      let exportReady = false;
      while (Date.now() < deadline && !exportReady) {
        const result = await debuggerClient.command('Runtime.evaluate', {
          expression: "!![...document.querySelectorAll('button')].find(b => b.textContent.trim() === '导出配置' && !b.disabled)", returnByValue: true,
        });
        exportReady = result.result.value;
        if (!exportReady) await wait(100);
      }
      assert.equal(exportReady, true, '配置导出未就绪');
      await debuggerClient.command('Runtime.evaluate', {
        expression: "[...document.querySelectorAll('button')].find(b => b.textContent.trim() === '导出配置').click()",
      });
      const exportDialog = await debuggerClient.command('Runtime.evaluate', {
        expression: "document.querySelector('[role=dialog]')?.innerText || ''", returnByValue: true,
      });
      assert.match(exportDialog.result.value, /仅配置包会省略黄金 WAV 和 AI 文件/);
      assert.match(exportDialog.result.value, /导入后重新绑定样本/);
      await debuggerClient.command('Runtime.evaluate', {
        expression: "[...document.querySelectorAll('[role=dialog] button')].find(b => b.textContent.trim() === '取消').click()",
      });
      // The native file picker is exercised separately at the host boundary.
      // Exercise the real Rust RPC and legacy ZIP bytes against this fixture.
      const { RustBackend } = require('../dist-electron/backend.js');
      const executable = path.resolve(__dirname, '..', '..', 'rust-backend', 'target', 'debug', process.platform === 'win32' ? 'jingchen-backend.exe' : 'jingchen-backend');
      const direct = new RustBackend({ executable, env: { ...process.env, APP_DB_PATH: databasePath, JINGCHEN_BASE_DIR: dataRoot, JINGCHEN_CAPTURE_DIAGNOSTICS: '1' }, timeoutMs: 15_000 });
      const exportPath = path.join(temp, 'config-export.dy');
      try {
        assert.deepEqual(await direct.invoke('auth.login', { username: '', password: '', role: '操作员' }),
          { username: '操作员', role: '操作员' });
        await assert.rejects(direct.invoke('config.export', { config_id: savedTiming.result.value.config_id, target_path: exportPath }), error => error.code === 'FORBIDDEN');
        if (process.platform === 'win32') {
          await assert.rejects(direct.invoke('records.play', { audio_data_id: 'missing-record' }), error => error.code === 'FORBIDDEN');
          await assert.rejects(direct.invoke('capture.recovery_lookup', { request_id: 'not-reserved' }), error => error.code === 'FORBIDDEN');
        }
        assert.equal(fs.existsSync(exportPath), false);
        await direct.invoke('auth.login', { username: 'fixture_admin', password: 'fixture-password', role: '管理员' });
        assert.equal((await direct.invoke('system.status', {})).capabilities.records_barcode_regex, true);
        const regexRecords = await direct.invoke('records.list', { filters: { barcode: '(?<=SN-)%[0-9]+$', barcode_regex: true } });
        assert.equal(regexRecords.total, 1);
        assert.equal(regexRecords.records[0].audio_data_id, 'fixture-ok');
        await assert.rejects(direct.invoke('records.list', { filters: { barcode: '[', barcode_regex: true } }), /正则表达式无效/);
        if (process.platform === 'win32') {
          const capabilities = (await direct.invoke('system.status', {})).capabilities;
          assert.equal(capabilities.recording, true);
          assert.equal(capabilities.manual_capture, true);
          assert.equal(capabilities.capture_diagnostics, true);
          assert.equal(capabilities.recording_recovery_lookup, true);
          const missingReceipt = await direct.invoke('capture.recovery_lookup', { request_id: 'not-reserved', verify_wav: true });
          assert.equal(missingReceipt.found, false);
          assert.equal(missingReceipt.request_id, 'not-reserved');
          const input = { config_id: String(savedTiming.result.value.config_id), workorder: {} };
          await assert.rejects(direct.invoke('capture.prepare', { ...input, pretrigger: true, start_from_first_sample: true }), error => error.code === 'INVALID_ARGUMENT');
          for (const startFromFirstSample of [false, true]) {
            const recording = await direct.invoke('capture.prepare', { ...input, start_from_first_sample: startFromFirstSample });
            assert.equal(typeof recording.job_id, 'string');
            const recordingDeadline = Date.now() + 5_000;
            let recordingState;
            do {
              recordingState = await direct.invoke('capture.status', {});
              if (recordingState.phase === 'failed') break;
              await wait(25);
            } while (Date.now() < recordingDeadline);
            assert.equal(recordingState.phase, 'failed');
            assert.equal(recordingState.job_id, recording.job_id);
            assert.equal(recordingState.start_from_first_sample, startFromFirstSample);
            assert.match(recordingState.detail, /绑定|配置/);
            await assert.rejects(direct.invoke('capture.trigger', recording), error => error.code === 'CAPTURE_NOT_ARMED');
          }
          assert.equal(fs.existsSync(path.join(temp, 'recording-diagnostics')), false);
          assert.deepEqual(await direct.invoke('records.playback_status', {}), { playback_id: null, phase: 'idle' });
          const playback = await direct.invoke('records.play', { audio_data_id: 'missing-record' });
          const playbackDeadline = Date.now() + 5_000;
          let playbackState;
          do {
            playbackState = await direct.invoke('records.playback_status', {});
            if (playbackState.phase === 'failed') break;
            await new Promise(resolve => setTimeout(resolve, 25));
          } while (Date.now() < playbackDeadline);
          assert.equal(playbackState.phase, 'failed');
          assert.equal(playbackState.playback_id, playback.playback_id);
          assert.equal(playbackState.audio_data_id, 'missing-record');
          assert.match(playbackState.message, /录音记录不存在/);
          assert.deepEqual(await direct.invoke('records.stop_playback', { playback_id: playback.playback_id }), { stopped: false });
          await direct.invoke('auth.logout', {});
          await assert.rejects(direct.invoke('records.playback_status', {}), error => error.code === 'UNAUTHENTICATED');
          await direct.invoke('auth.login', { username: 'fixture_admin', password: 'fixture-password', role: '管理员' });
          assert.deepEqual(await direct.invoke('records.playback_status', {}), { playback_id: null, phase: 'idle' });
        }
        assert.deepEqual(await direct.invoke('config.export', { config_id: savedTiming.result.value.config_id, target_path: exportPath }), { cancelled: false });
        const inspected = spawnSync('python', ['-c', 'import json,sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); print(json.dumps({"manifest":json.loads(z.read("manifest.json")),"payload":json.loads(z.read("config/config.json"))},ensure_ascii=False))', exportPath], { encoding: 'utf8', windowsHide: true });
        assert.equal(inspected.status, 0, inspected.stderr || inspected.error?.message);
        const archive = JSON.parse(inspected.stdout);
        assert.equal(archive.manifest.contents.golden_samples, false);
        assert.equal(archive.manifest.contents.ai_toolchain, false);
        assert.equal(archive.payload.config.config_name, '烟测已改名');
        assert.equal(archive.payload.config.record_duration, 6);
        assert.equal(archive.payload.config.analysis_duration, 4);
      } finally {
        try { await direct.shutdown(); } catch { direct.stop(); }
      }
      await debuggerClient.command("Runtime.evaluate", {
        expression: "[...document.querySelectorAll('.legacy-nav button')].find(b => b.textContent.trim() === 'AI管理').click()",
      });
      let aiText = "";
      while (Date.now() < deadline) {
        const page = await debuggerClient.command("Runtime.evaluate", { expression: "document.body.innerText", returnByValue: true });
        aiText = page.result.value || "";
        if (aiText.includes("烟测工具链")) break;
        await wait(100);
      }
      assert.match(aiText, /烟测工具链/);
      assert.doesNotMatch(aiText, /private-fixture/);
      await debuggerClient.command("Runtime.evaluate", {
        expression: "[...document.querySelectorAll('.legacy-nav button')].find(b => b.textContent.trim() === '硬件').click()",
      });
      let hardwareText = "";
      while (Date.now() < deadline) {
        const page = await debuggerClient.command("Runtime.evaluate", { expression: "document.body.innerText", returnByValue: true });
        hardwareText = page.result.value || "";
        if (hardwareText.includes("烟测输入")) break;
        await wait(100);
      }
      assert.match(hardwareText, /烟测输入/);
      const binding = await debuggerClient.command("Runtime.evaluate", {
        expression: "window.backend.invoke('devices.binding_status', {hardware_id: 1})",
        awaitPromise: true, returnByValue: true,
      });
      assert.ok(!binding.exceptionDetails, JSON.stringify(binding.exceptionDetails));
      assert.equal(binding.result.value.bound, false);
      assert.equal(binding.result.value.mic_cal.In1.deviation_value, '0.5');
      assert.equal(typeof binding.result.value.revision, 'string');
      await debuggerClient.command('Runtime.evaluate', { expression: "document.querySelector('.legacy-user-button').click()" });
      await debuggerClient.command('Runtime.evaluate', { expression: "[...document.querySelectorAll('.user-menu-panel button')].find(b => b.textContent.trim() === '切换用户').click()" });
      let loginReady = false;
      while (Date.now() < deadline && !loginReady) {
        const result = await debuggerClient.command('Runtime.evaluate', {
          expression: `(() => {
            const form = document.querySelector('.login-card');
            const submit = form?.querySelector('.login-submit');
            return form?.querySelector('select')?.value === '操作员' && !form.querySelector('input')
              && !submit.disabled && submit.innerText.includes('直接登录');
          })()`, returnByValue: true,
        });
        loginReady = result.result.value;
        if (!loginReady) await wait(100);
      }
      assert.equal(loginReady, true, '切换用户后未显示直接登录');
      await debuggerClient.command('Runtime.evaluate', { expression: "document.querySelector('.login-submit').click()" });
      let operatorView;
      while (Date.now() < deadline) {
        const result = await debuggerClient.command('Runtime.evaluate', {
          expression: `(() => ({ text: document.querySelector('.test-config-selector')?.innerText || '',
            disabled: [...document.querySelectorAll('.legacy-nav button')].map(b => b.disabled) }))()`, returnByValue: true,
        });
        operatorView = result.result.value;
        if (operatorView.text.includes('测试配置') && operatorView.text.includes('已选 1 项')) break;
        await wait(100);
      }
      assert.match(operatorView?.text || '', /测试配置/);
      assert.match(operatorView?.text || '', /已选 1 项/);
      assert.deepEqual(operatorView?.disabled, [false, true, true, true, true]);
      await debuggerClient.command('Runtime.evaluate', { expression: "document.querySelector('.legacy-user-button').click()" });
      const operatorMenu = await debuggerClient.command('Runtime.evaluate', {
        expression: "[...document.querySelectorAll('.user-menu-panel button')].map(button => button.innerText.trim())", returnByValue: true,
      });
      assert.deepEqual(operatorMenu.result.value, ['切换用户']);
      await debuggerClient.command('Runtime.evaluate', { expression: "document.querySelector('.legacy-user-button').click()" });
      const operatorSelection = await debuggerClient.command('Runtime.evaluate', {
        expression: "[...document.querySelectorAll('.test-config-selected > span')].map(choice => choice.textContent.trim())", returnByValue: true,
      });
      assert.deepEqual(operatorSelection.result.value, ['测试配置（ID 1）']);
      const forbiddenConfig = await debuggerClient.command('Runtime.evaluate', {
        expression: "window.backend.invoke('config.get',{config_id:1}).then(()=>'unexpected', e=>String(e.message))",
        awaitPromise: true, returnByValue: true,
      });
      assert.match(forbiddenConfig.result.value, /FORBIDDEN|权限/);
      if (process.platform === 'win32') {
        const deniedInput = await debuggerClient.command('Runtime.evaluate', {
          expression: "window.backend.invokeConfigInput('config.input_status',{config_id:'1'})",
          awaitPromise: true, returnByValue: true,
        });
        assert.equal(deniedInput.result.value?.ok, false);
        assert.equal(deniedInput.result.value?.error.code, 'FORBIDDEN');
        const deniedMetrics = await debuggerClient.command('Runtime.evaluate', {
          expression: "window.backend.invokeChannelMetrics('config.channel_metrics_status',{config_id:'1'})",
          awaitPromise: true, returnByValue: true,
        });
        assert.equal(deniedMetrics.result.value?.ok, false);
        assert.equal(deniedMetrics.result.value?.error.code, 'FORBIDDEN');
        await debuggerClient.command('Runtime.evaluate', {
          expression: "[...document.querySelectorAll('.control-panel button')].find(b => b.textContent.trim() === '检查首选配置').click()",
        });
        let checkResult = '';
        while (Date.now() < deadline) {
          const result = await debuggerClient.command('Runtime.evaluate', {
            expression: "document.querySelector('.test-config-preflight [role=alert]')?.innerText || ''",
            returnByValue: true,
          });
          checkResult = result.result.value;
          if (checkResult) break;
          await wait(100);
        }
        assert.match(checkResult, /未绑定|未选择|没有.*硬件|缺少.*硬件/);
      }
    }
    await debuggerClient.command("Page.close");
    debuggerClient.close();
    debuggerClient = undefined;
    const exitCode = await Promise.race([exited, wait(10_000).then(() => "timeout")]);
    assert.equal(exitCode, 0, `safe shutdown failed: ${exitCode}; ${stderr}`);
    console.log(useFixture ? "Electron login, legacy layout, config creation/rename/timing/export, AI metadata, hardware binding and safe shutdown passed" : "Electron, React, preload IPC, Rust status and safe shutdown passed");
  } finally {
    debuggerClient?.close();
    if (child.exitCode === null) {
      child.kill();
      await Promise.race([exited, wait(3000)]);
    }
    // Delete only the temporary directory created above, after verifying its parent.
    const tempRoot = fs.realpathSync(os.tmpdir());
    const actual = fs.realpathSync(temp);
    if (path.dirname(actual) === tempRoot && path.basename(actual).startsWith("jingchen-smoke-")) {
      // Chromium cache subprocesses can release their Windows handles just
      // after the browser process has exited.
      fs.rmSync(actual, { recursive: true, force: true, maxRetries: 5, retryDelay: 150 });
    }
  }
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
