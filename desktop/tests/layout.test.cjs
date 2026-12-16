const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const React = require('react');
const { renderToStaticMarkup } = require('react-dom/server');
const { JSDOM } = require('jsdom');

let server;
let pages;
let audioLayout;
let stylesheet;

before(async () => {
  const { createServer } = await import('vite');
  const root = path.resolve(__dirname, '..');
  server = await createServer({ root, server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  pages = await server.ssrLoadModule('/src/App.tsx');
  audioLayout = await server.ssrLoadModule('/src/audioHardwareLayout.ts');
  stylesheet = fs.readFileSync(path.join(root, 'src', 'styles.css'), 'utf8');
});

after(async () => { await server?.close(); });

function documentFor(element) {
  const html = renderToStaticMarkup(element);
  return new JSDOM(`<!doctype html><html><head><style>${stylesheet}</style></head><body>${html}</body></html>`).window.document;
}

test('top navigation retains the original order and operator permissions', () => {
  const base = {
    user: { username: 'test', role: '管理员' }, page: 'test', status: null,
    exportActive: false, userMenuOpen: false, onMenuChange() {}, onPageChange() {}, onLogout() {}, onUserDialog() {},
  };
  const document = documentFor(React.createElement(pages.LegacyTopbar, base));
  const header = document.querySelector('header.legacy-topbar');
  assert.ok(header);
  const buttons = [...header.querySelectorAll('nav[aria-label="主导航"] > button')];
  assert.deepEqual(buttons.map(button => button.textContent), ['测试', '数据管理', '配置', 'AI管理', '硬件']);
  assert.equal(buttons[0].className, 'active');
  assert.ok(buttons.every(button => !button.disabled));
  assert.equal(document.defaultView.getComputedStyle(header.querySelector('nav')).display, 'flex');

  const operator = documentFor(React.createElement(pages.LegacyTopbar, { ...base, user: { username: 'operator', role: '操作员' },
    status: { database: { ready: true }, capabilities: { process_plc: true } },
    processPlcLink: { phase: 'reconnecting', detail: null, revision: 'current', requested: true } }));
  assert.deepEqual([...operator.querySelectorAll('nav > button')].map(button => button.disabled), [false, true, true, true, true]);
  assert.equal(operator.querySelector('[data-testid="process-plc-topbar"]').textContent, '工艺：重连中');
  const adminMenu = documentFor(React.createElement(pages.LegacyTopbar, { ...base, userMenuOpen: true }));
  assert.deepEqual([...adminMenu.querySelectorAll('.user-menu-panel button')].map(button => button.textContent), ['切换用户', '添加用户', '删除用户', '修改密码']);
  const operatorMenu = documentFor(React.createElement(pages.LegacyTopbar, { ...base, userMenuOpen: true, user: { username: 'operator', role: '操作员' } }));
  assert.deepEqual([...operatorMenu.querySelectorAll('.user-menu-panel button')].map(button => button.textContent), ['切换用户']);
  const locked = documentFor(React.createElement(pages.LegacyTopbar, { ...base, exportActive: true }));
  assert.ok([...locked.querySelectorAll('nav > button')].every(button => button.disabled));
  assert.equal(locked.querySelector('.legacy-user-button').disabled, true);
});

test('test page keeps four left cards and the right result dashboard', () => {
  const document = documentFor(React.createElement(pages.TestPage, { status: null }));
  const layout = document.querySelector('.legacy-test-layout');
  assert.equal(document.defaultView.getComputedStyle(layout).display, 'grid');
  const left = layout.querySelector(':scope > .legacy-test-left');
  const right = layout.querySelector(':scope > .legacy-dashboard');
  assert.ok(left && right);
  assert.equal(left.querySelectorAll(':scope > .video-preview-slot > section.legacy-video').length, 1);
  assert.deepEqual([...left.querySelectorAll(':scope > section, :scope > .video-preview-slot > section')]
    .map(card => card.querySelector('h2')?.textContent), ['工单输入', '控制面板', '今日数据统计', '视频预览']);
  const dashboard = right.querySelector('.legacy-dashboard-grid');
  assert.equal(document.defaultView.getComputedStyle(dashboard).display, 'grid');
  assert.deepEqual([...dashboard.querySelectorAll(':scope > section')].map(card => card.querySelector('h2')?.textContent), ['检测结果', '时频图（频率Hz，幅值dB）', '频谱（dB）', '倍频程（dB）', '振动频率稳定性', '振动脉冲']);
});

function cameraFixture(window, open) {
  Object.defineProperty(window.navigator, 'mediaDevices', { value: {
    getUserMedia(constraints) {
      assert.deepEqual(constraints, {
        audio: false, video: { width: { ideal: 1280 }, height: { ideal: 720 }, frameRate: { ideal: 30 } },
      });
      return open();
    },
  }, configurable: true });
  Object.defineProperty(window.HTMLMediaElement.prototype, 'play', { value: async () => {}, configurable: true });
}

function cameraStream(window) {
  const track = new window.EventTarget();
  track.readyState = 'live';
  track.stop = () => { track.readyState = 'ended'; };
  return { track, stream: { getTracks: () => [track], getVideoTracks: () => [track], getAudioTracks: () => [] } };
}

test('camera preview preserves the live stream through recording and judgment and releases it on navigation and logout', async () => {
  let snapshot = { phase: 'idle', job_id: null };
  let saved = recordingJudgment('job-1', 'audio-1', null, null);
  const base = manualUiBackend(async (method, params) => {
    if (method === 'test.capture_status') return { ok: true, value: snapshot };
    if (method === 'test.start_manual') {
      snapshot = manualSnapshot('capturing');
      return { ok: true, value: { job_id: 'job-1' } };
    }
    assert.equal(method, 'test.stop_manual');
    assert.deepEqual(params, { job_id: 'job-1' });
    snapshot = manualSnapshot('record_committed', { audio_data_id: 'audio-1' });
    return { ok: true, value: { stop_requested: true } };
  }, () => {
    snapshot = { phase: 'idle', job_id: null };
    return { ok: true };
  });
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'idle' },
      capabilities: { recording: true, manual_capture: true, record_analysis: true, manual_judgment: true } };
    if (method === 'test.analysis_status') return { ...analysisFixture(), config_id: '2' };
    return base(method, params);
  };
  backend.invokeManualCapture = base.invokeManualCapture;
  backend.invokeJudgment = async (method, params) => {
    if (method === 'test.judgment_status') return saved;
    assert.equal(method, 'test.judge_manual');
    assert.deepEqual(params, { job_id: 'job-1', label: 'OK' });
    saved = recordingJudgment('job-1', 'audio-1', 'OK', 'manual');
    return saved;
  };
  await withMountedPage(React.createElement(React.StrictMode, null, React.createElement(pages.default)), backend, async (document, window) => {
    const cameras = [];
    const video = () => document.querySelector('.legacy-video video[aria-label="摄像头画面"]');
    const status = () => document.querySelector('.legacy-video [aria-label="摄像头状态"]').textContent;
    const click = (within, label) => React.act(async () => audioImportButton(within, label).click());
    const nav = label => click(document.querySelector('.legacy-nav'), label);
    cameraFixture(window, async () => {
      const camera = cameraStream(window);
      cameras.push(camera);
      return camera.stream;
    });
    assert.equal(video(), null);
    assert.equal(cameras.length, 0);
    await loginDesktop(document, window);
    const firstVideo = video();
    assert.equal(cameras.length, 1);
    assert.equal(status(), '摄像头预览中');
    assert.equal(firstVideo.srcObject, cameras[0].stream);
    assert.ok(firstVideo.autoplay && firstVideo.muted && firstVideo.playsInline);
    await React.act(async () => document.querySelector('.test-config-choice input').click());
    await click(document.querySelector('.control-panel'), '▷ 手动开始');
    assert.equal(document.querySelector('.control-panel .status-badge').textContent, '正在录音');
    assert.equal(video().srcObject, cameras[0].stream);
    await click(document.querySelector('.control-panel'), '□ 停止测试');
    await React.act(async () => judgmentControl(document, '手工合格').click());
    assert.match(document.querySelector('.legacy-dashboard').textContent, /人工合格（OK）/);
    assert.equal(video().srcObject, cameras[0].stream);
    assert.equal(cameras.length, 1);

    await nav('数据管理');
    assert.equal(video(), null);
    assert.equal(firstVideo.srcObject, null);
    assert.equal(cameras[0].track.readyState, 'ended');
    await nav('测试');
    assert.equal(cameras.length, 2);
    assert.equal(video().srcObject, cameras[1].stream);
    await React.act(async () => document.querySelector('.legacy-user-button').click());
    await click(document.querySelector('.user-menu-panel'), '切换用户');
    assert.equal(video(), null);
    assert.equal(cameras[1].track.readyState, 'ended');
    await loginDesktop(document, window, 'operator', '操作员');
    assert.equal(cameras.length, 3);
    assert.equal(video().srcObject, cameras[2].stream);
  });
});

test('camera preview releases a late stream, retries unavailable devices and handles disconnection', async () => {
  const backend = manualUiBackend(async method => {
    assert.equal(method, 'test.capture_status');
    return { ok: true, value: { phase: 'idle', job_id: null } };
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const pending = [];
    const panel = () => document.querySelector('.legacy-video');
    const video = () => panel()?.querySelector('video');
    const status = () => panel().querySelector('[aria-label="摄像头状态"]').textContent;
    const click = (within, label) => React.act(async () => audioImportButton(within, label).click());
    const nav = label => click(document.querySelector('.legacy-nav'), label);
    const retry = () => click(panel(), '重试摄像头');
    cameraFixture(window, () => new Promise((resolve, reject) => pending.push({ resolve, reject })));
    await loginDesktop(document, window);
    assert.equal(status(), '正在打开摄像头…');
    assert.equal(pending.length, 1);
    await nav('数据管理');
    const late = cameraStream(window);
    await React.act(async () => pending[0].resolve(late.stream));
    assert.equal(late.track.readyState, 'ended');
    assert.equal(panel(), null);

    await nav('测试');
    assert.equal(pending.length, 2);
    await React.act(async () => pending[1].reject(new window.DOMException('missing', 'NotFoundError')));
    assert.equal(status(), '未找到摄像头。');
    await retry();
    assert.equal(pending.length, 3);
    const connected = cameraStream(window);
    await React.act(async () => pending[2].resolve(connected.stream));
    assert.equal(video().srcObject, connected.stream);
    await React.act(async () => {
      connected.track.stop();
      connected.track.dispatchEvent(new window.Event('ended'));
    });
    assert.equal(status(), '摄像头已断开。');
    assert.equal(video().srcObject, null);
    assert.equal(panel().querySelector('[aria-label="放大视频预览"]'), null);
    assert.equal(panel().querySelector('[aria-label="恢复视频预览大小"]').disabled, true);
    await retry();
    assert.equal(pending.length, 4);
    const hidden = cameraStream(window);
    await React.act(async () => {
      window.dispatchEvent(new window.Event('pagehide'));
      pending[3].resolve(hidden.stream);
    });
    assert.equal(hidden.track.readyState, 'ended');
    assert.equal(video().srcObject, null);
  });
});

test('camera preview shrinks and resizes by border drag and resets cleanly with 恢复', async () => {
  const backend = manualUiBackend(async method => {
    assert.equal(method, 'test.capture_status');
    return { ok: true, value: { phase: 'idle', job_id: null } };
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const camera = cameraStream(window);
    cameraFixture(window, async () => camera.stream);
    await loginDesktop(document, window);
    assert.equal(document.querySelector('[aria-label="放大视频预览"]'), null);
    const card = () => document.querySelector('.legacy-video');
    const restore = () => document.querySelector('[aria-label="恢复视频预览大小"]');
    const topHandle = () => document.querySelector('[data-testid="video-resize-top"]');
    const rightHandle = () => document.querySelector('[data-testid="video-resize-right"]');
    assert.equal(restore().disabled, true);
    card().getBoundingClientRect = () => ({ left: 0, top: 500, right: 320, bottom: 720, width: 320, height: 220 });

    // Drag top border down by 110px -> shrinks height to 110px.
    await React.act(async () => {
      topHandle().dispatchEvent(new window.MouseEvent('pointerdown', { bubbles: true, button: 0, clientX: 100, clientY: 500 }));
      window.dispatchEvent(new window.MouseEvent('pointermove', { bubbles: true, clientX: 100, clientY: 610 }));
      window.dispatchEvent(new window.MouseEvent('pointerup', { bubbles: true, clientX: 100, clientY: 610 }));
    });
    assert.equal(card().style.height, '110px');
    assert.equal(restore().disabled, false);

    // Drag right border left to shrink width to 200px.
    await React.act(async () => {
      rightHandle().dispatchEvent(new window.MouseEvent('pointerdown', { bubbles: true, button: 0, clientX: 320, clientY: 600 }));
      window.dispatchEvent(new window.MouseEvent('pointermove', { bubbles: true, clientX: 200, clientY: 600 }));
      window.dispatchEvent(new window.MouseEvent('pointerup', { bubbles: true, clientX: 200, clientY: 600 }));
    });
    assert.equal(card().style.width, '200px');
    assert.equal(card().style.height, '110px');

    // Click 恢复 -> restores default sizing and keeps camera stream alive.
    await React.act(async () => restore().click());
    assert.equal(card().style.width, '');
    assert.equal(card().style.height, '');
    assert.equal(restore().disabled, true);
    assert.equal(camera.track.readyState, 'live');
    assert.equal(document.querySelector('.legacy-video video[aria-label="摄像头画面"]').srcObject, camera.stream);
  });
});

async function withMountedPage(component, backend, run) {
  const dom = new JSDOM('<!doctype html><html><body><div id="root"></div></body></html>', { url: 'http://localhost/' });
  const names = ['window', 'document', 'navigator', 'HTMLElement', 'IS_REACT_ACT_ENVIRONMENT'];
  const previous = new Map(names.map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]));
  for (const [name, value] of Object.entries({ window: dom.window, document: dom.window.document, navigator: dom.window.navigator, HTMLElement: dom.window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true })) {
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
  }
  dom.window.backend = { invoke: backend, invokePlayback: backend.invokePlayback, invokeRecordDeletion: backend.invokeRecordDeletion,
    invokeConfigDeletion: backend.invokeConfigDeletion,
    invokeManualCapture: backend.invokeManualCapture, invokeCalibration: backend.invokeCalibration,
    invokeManagedHardware: backend.invokeManagedHardware,
    invokeFactory: backend.invokeFactory, invokePlcSettings: backend.invokePlcSettings, invokeJudgment: backend.invokeJudgment, invokeGolden: backend.invokeGolden,
    invokeConfigPackage: backend.invokeConfigPackage, invokeConfigInput: backend.invokeConfigInput, invokeConfigOutput: backend.invokeConfigOutput,
    invokeConfigScan: backend.invokeConfigScan, invokeDashboardLayout: backend.invokeDashboardLayout,
    invokeAiBinding: backend.invokeAiBinding, invokeAiRegistry: backend.invokeAiRegistry,
    invokeCurrentMeterConfig: backend.invokeCurrentMeterConfig,
    invokeChannelMetrics: backend.invokeChannelMetrics, invokeImportedAudio: backend.invokeImportedAudio,
    onEvent: backend.onEvent || (() => () => {}) };
  const { createRoot } = require('react-dom/client');
  const root = createRoot(dom.window.document.getElementById('root'));
  try {
    await React.act(async () => { root.render(component); });
    await run(dom.window.document, dom.window, root);
  } finally {
    await React.act(async () => { root.unmount(); });
    dom.window.close();
    for (const name of names) {
      const descriptor = previous.get(name);
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  }
}

function archiveFixtureRow(index) {
  const uuid = number => `00000000-0000-4000-8000-${String(number).padStart(12, '0')}`;
  return { run_id: uuid(index), config_id: '7', config_name: '样品配置', sn: `ITEM-${index}`, model: 'DX-2',
    accepted_at: '2026-11-01T01:00:00.123Z', state: 'SUCCEEDED', judgment: 'PASS', judgment_source: 'AUTOMATIC',
    fault_label: null, ingress_kind: 'CAPTURED', causal_revision: '2', manual_judgment_revision: null,
    latest_successful_attempt: null, audio: { audio_id: uuid(1000 + index), source_kind: 'CAPTURED_AUDIO',
      container_format: 'WAV_PCM', sample_rate_hz: 48000, channel_count: 2 } };
}

test('develop archive preserves selection across pages and verifies the exact ZIP request', async () => {
  const { DevelopArchive } = await server.ssrLoadModule('/src/DevelopArchive.tsx');
  const first = archiveFixtureRow(1);
  const second = archiveFixtureRow(2);
  const noAudio = { ...archiveFixtureRow(3), audio: null };
  const cursor = { accepted_at: first.accepted_at, run_id: first.run_id };
  const allRequests = [];
  const exports = [];
  const exporting = [];
  const backend = async (method, params) => {
    assert.equal(method, 'runs.archive');
    const { cursor: after, filters, limit } = params;
    if (limit === 101) {
      allRequests.push(params);
      return { available: true, entries: [first, second, noAudio], next_cursor: null };
    }
    if (filters.model_exact === 'OTHER') return { available: true, entries: [], next_cursor: null };
    return { available: true, entries: after ? [second] : [first], next_cursor: after ? null : cursor };
  };
  const page = React.createElement(DevelopArchive, { supported: true, available: true, exportSupported: true,
    onExportingChange: active => exporting.push(active), onImportDialogChange() {} });
  await withMountedPage(page, backend, async (document, window) => {
    window.backend.exportDevelopRunAudio = async request => {
      exports.push(request);
      return { ok: true, value: { cancelled: false, selections: request.selections } };
    };
    const click = name => React.act(async () => goldenButton(document, name).click());
    const box = row => document.querySelector(`[aria-label="选择运行 ${row.run_id}"]`);
    const readCount = () => document.querySelector('.develop-archive-selected').textContent;
    const model = document.querySelector('[aria-label="产品型号"]');
    const applyModel = async value => {
      await React.act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(model, value);
        model.dispatchEvent(new window.Event('input', { bubbles: true }));
      });
      await click('查询');
    };
    await applyModel('DX-2');
    await click('选当前页');
    assert.equal(box(first).checked, true);
    await click('下一页');
    assert.equal(box(second).checked, false);
    await React.act(async () => box(second).click());
    assert.equal(readCount(), '已选 2 条');
    await click('上一页');
    assert.equal(box(first).checked, true);
    const size = document.querySelector('[aria-label="每页"]');
    await React.act(async () => {
      size.value = '20';
      size.dispatchEvent(new window.Event('change', { bubbles: true }));
    });
    await click('查询');
    assert.equal(readCount(), '已选 2 条');
    const selections = [first, second].map(row => ({ run_id: row.run_id, audio_id: row.audio.audio_id }));
    await click('导出');
    assert.deepEqual(exports, [{ selections }]);
    assert.deepEqual(exporting, [true, false]);
    assert.match(document.querySelector('.success-banner').textContent, /已将 2 条录音保存到同一个 ZIP/);

    await click('全选');
    assert.deepEqual(allRequests, [{ filters: { sn: undefined, model_exact: 'DX-2', fault_type: undefined,
      judgments: undefined, accepted_from_utc: undefined, accepted_before_utc: undefined }, cursor: null, limit: 101 }]);
    assert.equal(readCount(), '已选 3 条');
    const issues = document.querySelector('.develop-archive-selection-issues');
    assert.match(issues.textContent, /缺少已登记音频/);
    assert.ok(issues.textContent.includes(noAudio.run_id));
    assert.equal(goldenButton(document, '导出').disabled, true);
    await applyModel('OTHER');
    assert.equal(readCount(), '已选 0 条');
    assert.equal(document.querySelector('.develop-archive-selection-issues'), null);
  });
});

test('develop archive rejects partial all-selection and requires reselection when the registered audio changes', async () => {
  const { DevelopArchive } = await server.ssrLoadModule('/src/DevelopArchive.tsx');
  let current = archiveFixtureRow(1);
  const exports = [];
  const backend = async (_method, { limit }) => ({ available: true, entries: [current],
    next_cursor: limit === 101 ? { accepted_at: current.accepted_at, run_id: current.run_id } : null });
  const page = React.createElement(DevelopArchive, { supported: true, available: true, exportSupported: true,
    onExportingChange() {}, onImportDialogChange() {} });
  await withMountedPage(page, backend, async (document, window) => {
    window.backend.exportDevelopRunAudio = async request => {
      exports.push(request);
      return { ok: true, value: { cancelled: false, ...request } };
    };
    const click = name => React.act(async () => goldenButton(document, name).click());
    const box = () => document.querySelector('input[name="archive-run"]');
    await React.act(async () => box().click());
    await click('全选');
    assert.match(document.querySelector('[role="alert"]').textContent, /超过 100 条/);
    assert.equal(box().checked, true);
    assert.equal(goldenButton(document, '导出').disabled, false);

    current = { ...current, audio: archiveFixtureRow(2).audio };
    await click('刷新');
    assert.match(document.querySelector('.develop-archive-selection-issues').textContent, /录音登记已变化/);
    assert.equal(goldenButton(document, '导出').disabled, true);
    await click('导出');
    assert.deepEqual(exports, []);
    await React.act(async () => box().click());
    await React.act(async () => box().click());
    await click('导出');
    assert.deepEqual(exports, [{ run_id: current.run_id, audio_id: current.audio.audio_id }]);
    await click('清空选择');
    assert.equal(box().checked, false);
    assert.equal(goldenButton(document, '导出').disabled, true);
  });
});

test('develop archive uses authoritative fault versions and reloads uncertain updates without resending them', async () => {
  const { DevelopArchive } = await server.ssrLoadModule('/src/DevelopArchive.tsx');
  let rows = [
    { ...archiveFixtureRow(1), fault_type: null },
    { ...archiveFixtureRow(2), state: 'FAILED', judgment: null, judgment_source: 'NONE', fault_type: null, audio: null },
  ];
  let lookups = 0;
  const options = [];
  const writes = [];
  const token = row => (row.manual_judgment_revision ? 'c' : row.audio ? 'a' : 'b').repeat(64);
  function target(row) {
    return { run_id: row.run_id, state: row.state, causal_revision: row.causal_revision,
      manual_judgment_revision: row.manual_judgment_revision, judgment: row.judgment,
      judgment_source: row.judgment_source, fault_type: row.fault_type,
      revision: token(row), fault_types: ['良品', '轴承异响'] };
  }
  const page = React.createElement(DevelopArchive, { supported: true, available: true, exportSupported: false, faultTypesSupported: true,
    importSupported: false, importPreviewSupported: false, onExportingChange() {}, onImportDialogChange() {} });
  await withMountedPage(page, async method => {
    assert.equal(method, 'runs.archive');
    lookups++;
    return { available: true, entries: rows, next_cursor: null };
  }, async (document, window) => {
    window.backend.invokeArchiveFaultTypes = async (method, params) => {
      if (method === 'runs.archive_fault_type_options') {
        options.push(params.run_ids);
        return { ok: true, value: { targets: params.run_ids.map(id => target(rows.find(row => row.run_id === id))), fault_types: ['良品', '轴承异响'] } };
      }
      assert.equal(method, 'runs.archive_update_fault_type');
      writes.push(params);
      if (params.targets.length === 1) {
        rows = [{ ...rows[0], judgment: 'FAIL', judgment_source: 'MANUAL', manual_judgment_revision: '3', fault_type: '轴承异响', fault_label: '轴承异响' }, rows[1]];
        return { ok: true, value: { outcome: 'committed', updated: 1, targets: [target(rows[0])] } };
      }
      return { ok: false, error: { code: 'ARCHIVE_FAULT_TYPE_COMMIT_UNCERTAIN', message: '状态待核对', requestMayHaveBeenSent: false } };
    };
    const checkpoint = () => writes.length;
    const click = (name, container = document) => React.act(async () => goldenButton(container, name).click());
    const dialog = () => document.querySelector('[role="dialog"]');
    const rowButton = () => document.querySelector(`[aria-label="修改故障类型 ${rows[0].run_id}"]`);
    await React.act(async () => rowButton().click());
    assert.deepEqual(options[0], [rows[0].run_id]);
    assert.equal(checkpoint(), 0);
    await click('轴承异响', document.querySelector('[aria-label="选择本条故障类型"]'));
    assert.deepEqual(writes[0], { targets: [{ run_id: rows[0].run_id, revision: 'a'.repeat(64) }], fault_type: '轴承异响' });
    assert.match(rowButton().textContent, /轴承异响/);

    await click('选当前页');
    await click('批量修改故障类型');
    assert.deepEqual(options[1], rows.map(row => row.run_id));
    const choice = () => dialog().querySelector('select');
    async function chooseGood() {
      await React.act(async () => {
        choice().value = '良品';
        choice().dispatchEvent(new window.Event('change', { bubbles: true }));
      });
      await click('修改', dialog());
    }
    await chooseGood();
    assert.match(dialog().textContent, /将所选 2 条记录修改为「合格（OK）」/);
    await click('取消', dialog());
    assert.equal(dialog(), null);
    assert.equal(checkpoint(), 1);
    assert.equal(document.querySelectorAll('input[name="archive-run"]:checked').length, 2);

    await click('批量修改故障类型');
    await chooseGood();
    const beforeReadback = lookups;
    await click('确认修改', dialog());
    assert.deepEqual(writes[1], { targets: rows.map(row => ({ run_id: row.run_id, revision: token(row) })), fault_type: '良品' });
    assert.equal(dialog(), null);
    assert.match(document.querySelector('[role="alert"]').textContent, /保存结果待核对/);
    assert.equal(lookups, beforeReadback + 1);
    assert.equal(document.querySelectorAll('input[name="archive-run"]:checked').length, 0);
    assert.equal(checkpoint(), 2);
  });
});

test('today statistics show live data and clear stale values on failure', async () => {
  let fail = false;
  await withMountedPage(React.createElement(pages.TestPage, { status: { recording: { phase: 'unavailable' } } }), async method => {
    assert.equal(method, 'test.today_statistics');
    if (fail) throw new Error('数据库暂不可用');
    return { total: 12, ok: 7, ng: 5 };
  }, async document => {
    const card = [...document.querySelectorAll('.legacy-test-left > section')][2];
    assert.match(card.textContent, /今日总测试数：12/);
    assert.match(card.textContent, /OK数：7/);
    fail = true;
    await React.act(async () => { card.querySelector('button').click(); });
    assert.match(card.textContent, /读取失败：数据库暂不可用/);
    assert.match(card.textContent, /今日总测试数：—/);
  });
});

test('statistics refresh pauses during capture and ignores a prior in-flight response', async () => {
  let resolveRequest;
  let requests = 0;
  await withMountedPage(React.createElement(pages.TestPage, { status: { recording: { phase: 'idle' } } }), async method => {
    assert.equal(method, 'test.today_statistics'); requests += 1;
    return new Promise(resolve => { resolveRequest = resolve; });
  }, async (document, _window, root) => {
    assert.equal(requests, 1);
    await React.act(async () => { root.render(React.createElement(pages.TestPage, { status: { recording: { phase: 'running' } } })); });
    await React.act(async () => { resolveRequest({ total: 42, ok: 42, ng: 0 }); });
    const card = [...document.querySelectorAll('.legacy-test-left > section')][2];
    assert.match(card.textContent, /统计刷新已暂停/);
    assert.match(card.textContent, /今日总测试数：—/);
    assert.equal(card.querySelector('button').disabled, true);
    assert.equal(requests, 1);
  });
});

test('the test page checks the primary configuration and discards results after it changes', async () => {
  const status = { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { recording: false, config_check: true } };
  const first = { config_id: '9007199254740993', config_name: '第一项' };
  const second = { config_id: '2', config_name: '第二项' };
  const page = selectedConfigs => React.createElement(pages.TestPage, { status, selectedConfigs });
  const calls = [];
  let resolveFirst;
  await withMountedPage(page([first, second]), async (method, params) => {
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.check_config') {
      calls.push(params);
      if (params.config_id === first.config_id) return new Promise(resolve => { resolveFirst = resolve; });
      return { ...second, channel_count: 2, sample_rate: 48000, record_seconds: 5 };
    }
    throw new Error(`unexpected method ${method}`);
  }, async (document, _window, root) => {
    const check = () => document.querySelector('.test-config-preflight button');
    await React.act(async () => { check().click(); });
    await React.act(async () => { root.render(page([second, first])); });
    await React.act(async () => { check().click(); });
    await React.act(async () => { resolveFirst({ ...first, channel_count: 1, sample_rate: 44100, record_seconds: 5 }); });
    assert.deepEqual(calls, [{ config_id: first.config_id }, { config_id: second.config_id }]);
    const text = document.querySelector('.test-config-preflight').textContent;
    assert.match(text, /第二项.*48000 Hz.*设备在线状态和分析条件待验证/);
    assert.doesNotMatch(text, /第一项/);
  });
});

test('test page chooses multiple configurations using exact string IDs and bounded pages', async () => {
  const status = { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { recording: false } };
  const calls = [];
  await withMountedPage(React.createElement(pages.TestPage, { status }), async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    assert.equal(method, 'test.config_choices');
    if (params.search === '不存在') throw new Error('临时读取错误');
    if (params.cursor === null) return { choices: [
      { config_id: '2', config_name: '配置 A' }, { config_id: '9007199254740993', config_name: '配置 B' },
    ], next_cursor: '9007199254740993', scanned: 2 };
    assert.equal(params.cursor, '9007199254740993');
    return { choices: [{ config_id: '9223372036854775807', config_name: '配置 C' }], next_cursor: null, scanned: 1 };
  }, async (document, window) => {
    const selector = () => document.querySelector('.test-config-selector');
    let boxes = selector().querySelectorAll('.test-config-choice input');
    assert.equal(boxes.length, 2);
    await React.act(async () => { boxes[0].click(); boxes[1].click(); });
    assert.match(selector().textContent, /已选 2 项/);
    assert.match(selector().textContent, /配置 B（ID 9007199254740993）/);
    await React.act(async () => { [...selector().querySelectorAll('button')].find(button => button.textContent === '下一批').click(); });
    boxes = selector().querySelectorAll('.test-config-choice input');
    assert.equal(boxes.length, 1);
    await React.act(async () => { boxes[0].click(); });
    assert.match(selector().textContent, /配置 C（ID 9223372036854775807）/);
    await React.act(async () => { selector().querySelector('[aria-label="上移 配置 C"]').click(); });
    assert.deepEqual([...selector().querySelectorAll('.test-config-selected span')].map(item => item.textContent.split('（')[0]), ['配置 A','配置 C','配置 B']);
    await React.act(async () => { selector().querySelector('[aria-label="移除 配置 A"]').click(); });
    assert.match(selector().textContent, /配置 C（ID 9223372036854775807）/);
    assert.doesNotMatch(selector().textContent, /首项为首选|· 首选|检测功能尚未接入/);
    const search = selector().querySelector('input[type="search"]');
    await React.act(async () => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(search, '不存在');
      search.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    await React.act(async () => { selector().querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.match(selector().textContent, /读取配置失败：临时读取错误/);
    assert.match(selector().textContent, /已选 2 项/);
    assert.ok([...document.querySelectorAll('.control-panel button')].every(button => button.disabled));
    assert.ok(calls.filter(([method]) => method === 'test.config_choices').every(([,params]) => params.page_size === 20));
  });
});

test('workorder selection restores validated IDs in saved order and preserves manual edits after relogin', async () => {
  const path = 'C:\\workorder\\one.db';
  const key = `jingchen.workorder.config-ids.v1:${path}`;
  const large = '9007199254740993';
  const saved = [large, '17', large, '02', '2'];
  const restored = { choices: [{ config_id: large, config_name: '恢复配置 B' }, { config_id: '2', config_name: '配置 A' }], missing: ['17'] };
  const calls = [];
  const mutations = [];
  let finishRestore;
  const base = manualUiBackend(async (method, params) => {
    if (method !== 'test.capture_status') mutations.push([method, params]);
    return { ok: true, value: { phase: 'idle', job_id: null } };
  });
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true, path }, recording: { phase: 'idle' },
      capabilities: { recording: true, manual_capture: true, config_check: true } };
    if (method === 'test.restore_config_selection') {
      calls.push([method, params]);
      if (calls.filter(([name]) => name === method).length === 1) return restored;
      return new Promise(resolve => { finishRestore = () => resolve(restored); });
    }
    if (method === 'test.check_config') {
      calls.push([method, params]);
      return { ...restored.choices[0], channel_count: 2, sample_rate: 48000, record_seconds: 5 };
    }
    return base(method, params);
  };
  backend.invokeManualCapture = base.invokeManualCapture;
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    window.localStorage.setItem(key, JSON.stringify(saved));
    const configured = () => [...document.querySelectorAll('.test-config-selected > span')].map(item => item.textContent);
    const barcode = () => document.querySelector('[placeholder="请输入条码"]');
    const product = () => document.querySelector('[placeholder="请输入产品型号"]');
    await loginDesktop(document, window);
    assert.deepEqual(calls[0], ['test.restore_config_selection', { config_ids: [large, '17', '2'] }]);
    assert.deepEqual(configured().map(text => text.split('（')[0]), ['恢复配置 B', '配置 A']);
    assert.match(document.querySelector('.test-config-persistence').textContent, /2 个无效.*找不到配置 ID 17/);
    await React.act(async () => audioImportButton(document, '检查首选配置').click());
    assert.deepEqual(calls.at(-1), ['test.check_config', { config_id: large }]);
    assert.deepEqual(mutations, []);
    assert.deepEqual(JSON.parse(window.localStorage.getItem(key)), saved);

    await changeImportedField(window, barcode(), 'SESSION-SN');
    await changeImportedField(window, product(), 'SESSION-MODEL');
    await React.act(async () => document.querySelector('.legacy-user-button').click());
    await React.act(async () => audioImportButton(document, '切换用户').click());
    assert.deepEqual(JSON.parse(window.localStorage.getItem(key)), saved);
    await loginDesktop(document, window);
    assert.equal(barcode().value, '');
    assert.equal(product().value, '');
    assert.match(document.querySelector('.test-config-selector').textContent, /正在恢复上次选择的配置/);
    await React.act(async () => document.querySelector('.test-config-choice input').click());
    assert.deepEqual(JSON.parse(window.localStorage.getItem(key)), ['2']);
    await React.act(async () => finishRestore());
    assert.deepEqual(configured(), ['配置 A（ID 2）']);
    assert.equal(document.querySelector('.test-config-persistence'), null);
  });
});

test('workorder selection ignores a previous database restore and never rewrites failed saved choices', async () => {
  const firstPath = 'C:\\workorder\\first.db';
  const secondPath = 'C:\\workorder\\second.db';
  const firstKey = `jingchen.workorder.config-ids.v1:${firstPath}`;
  const secondKey = `jingchen.workorder.config-ids.v1:${secondPath}`;
  const listeners = new Set();
  const calls = [];
  let finishOld;
  let changedFirst = false;
  const status = path => ({ database: { path, ready: true }, recording: { phase: 'idle' }, capabilities: {} });
  const backend = async (method, params) => {
    if (method === 'system.status') return status(firstPath);
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'test.config_choices') return { choices: [], scanned: 0, next_cursor: null };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    assert.equal(method, 'test.restore_config_selection');
    calls.push(params);
    if (params.config_ids[0] === '-8') {
      if (changedFirst) return { choices: [{ config_id: '7', config_name: '其他配置' }], missing: [] };
      return new Promise(resolve => { finishOld = () => resolve({ choices: [{ config_id: '-8', config_name: '第一个数据库' }], missing: [] }); });
    }
    return { choices: [{ config_id: '2', config_name: '第二个数据库' }], missing: [] };
  };
  backend.onEvent = listener => { listeners.add(listener); return () => listeners.delete(listener); };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    window.localStorage.setItem(firstKey, JSON.stringify(['-8']));
    window.localStorage.setItem(secondKey, JSON.stringify(['2']));
    const switchDatabase = path => React.act(async () => { for (const listener of listeners) listener({ event: 'system.status', data: status(path) }); });
    await loginDesktop(document, window);
    await switchDatabase(secondPath);
    assert.equal(document.querySelector('.test-config-selected > span').textContent, '第二个数据库（ID 2）');
    await React.act(async () => finishOld());
    assert.equal(document.querySelector('.test-config-selected > span').textContent, '第二个数据库（ID 2）');
    changedFirst = true;
    await switchDatabase(firstPath);
    assert.equal(document.querySelector('.test-config-selected'), null);
    assert.match(document.querySelector('.test-config-persistence').textContent, /无法恢复上次选择的配置.*与所选配置不符/);
    assert.deepEqual(calls, [{ config_ids: ['-8'] }, { config_ids: ['2'] }, { config_ids: ['-8'] }]);
    assert.deepEqual(JSON.parse(window.localStorage.getItem(firstKey)), ['-8']);
    assert.deepEqual(JSON.parse(window.localStorage.getItem(secondKey)), ['2']);
  });
});

test('new search wins over a late configuration response and empty batches can advance', async () => {
  const status = { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { recording: false } };
  let resolveOld;
  await withMountedPage(React.createElement(pages.TestPage, { status }), async (method, params) => {
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    assert.equal(method, 'test.config_choices');
    if (params.search === '旧') return new Promise(resolve => { resolveOld = resolve; });
    if (params.search === '新' && params.cursor === null) return { choices: [], next_cursor: '500', scanned: 500 };
    if (params.search === '新' && params.cursor === '500') return { choices: [{ config_id: '501', config_name: '新配置' }], next_cursor: null, scanned: 1 };
    return { choices: [], next_cursor: null, scanned: 0 };
  }, async (document, window) => {
    const selector = document.querySelector('.test-config-selector');
    const input = selector.querySelector('input[type="search"]');
    const search = async value => {
      await React.act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(input, value);
        input.dispatchEvent(new window.Event('input', { bubbles: true }));
      });
      await React.act(async () => { selector.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    };
    await search('旧');
    await search('新');
    assert.match(selector.textContent, /本批没有匹配项，可继续查找下一批/);
    await React.act(async () => { [...selector.querySelectorAll('button')].find(button => button.textContent === '下一批').click(); });
    assert.match(selector.textContent, /新配置/);
    await React.act(async () => { resolveOld({ choices: [{ config_id: '1', config_name: '过期配置' }], next_cursor: null, scanned: 1 }); });
    assert.match(selector.textContent, /新配置/);
    assert.doesNotMatch(selector.textContent, /过期配置/);
  });
});

test('test configuration queries follow capture availability and discard results when paused', async () => {
  const calls = [];
  const primary = { config_id: '1', config_name: '首选配置' };
  const render = recording => React.createElement(pages.TestPage, {
    status: { database: { ready: true }, recording, capabilities: { recording: true, config_check: true } },
    selectedConfigs: [primary],
  });
  let resolveChoices;
  let resolveCheck;
  await withMountedPage(render({ phase: 'idle', resources_busy: false }), async method => {
    calls.push(method);
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    if (method === 'test.check_config') return new Promise(resolve => { resolveCheck = resolve; });
    assert.equal(method, 'test.config_choices');
    if (!resolveChoices) return new Promise(resolve => { resolveChoices = resolve; });
    return { choices: [{ config_id: '2', config_name: '已刷新配置' }], next_cursor: null, scanned: 1 };
  }, async (document, _window, root) => {
    const search = () => document.querySelector('input[aria-label="搜索配置名称"]');
    const selector = () => document.querySelector('.test-config-selector');
    const preflight = () => document.querySelector('.test-config-preflight');
    assert.equal(search().disabled, false);
    assert.equal(preflight().querySelector('button').disabled, false);
    await React.act(async () => { preflight().querySelector('button').click(); });
    assert.deepEqual([...calls].sort(), ['test.check_config', 'test.config_choices', 'test.today_statistics']);

    await React.act(async () => { root.render(render({ phase: 'idle', resources_busy: true })); });
    await React.act(async () => {
      resolveChoices({ choices: [{ config_id: '3', config_name: '过期配置' }], next_cursor: null, scanned: 1 });
      resolveCheck({ ...primary, channel_count: 1, sample_rate: 48000, record_seconds: 5 });
    });
    assert.match(selector().textContent, /配置查询已暂停/);
    assert.doesNotMatch(selector().textContent, /过期配置/);
    assert.doesNotMatch(preflight().textContent, /已核对/);
    assert.equal(document.querySelector('.legacy-statistics').closest('section').querySelector('button').disabled, true);
    for (const recording of [{ phase: 'running', resources_busy: false }, { phase: 'unknown' }, undefined]) {
      await React.act(async () => { root.render(render(recording)); });
      assert.equal(search().disabled, true);
      assert.equal(preflight().querySelector('button').disabled, true);
      assert.equal(calls.length, 3);
    }

    await React.act(async () => { root.render(render({ phase: 'stopped', resources_busy: false })); });
    assert.equal(search().disabled, false);
    assert.equal(preflight().querySelector('button').disabled, false);
    assert.match(selector().textContent, /已刷新配置/);
    assert.doesNotMatch(preflight().textContent, /已核对/);
    assert.deepEqual(calls.slice(3).sort(), ['test.config_choices', 'test.today_statistics']);
  });
});

test('configuration chooser rejects numeric IDs instead of rounding them', async () => {
  const status = { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { recording: false } };
  await withMountedPage(React.createElement(pages.TestPage, { status }), async method => {
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    return { choices: [{ config_id: 9007199254740992, config_name: '不应选择' }], next_cursor: null, scanned: 1 };
  }, async document => {
    const selector = document.querySelector('.test-config-selector');
    assert.match(selector.textContent, /读取配置失败：配置列表响应无效/);
    assert.equal(selector.querySelectorAll('.test-config-choice input').length, 0);
    assert.match(selector.textContent, /已选 0 项/);
  });
});

test('renamed configuration is flagged without rewriting the selected snapshot', async () => {
  let load = 0;
  const status = { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { recording: false } };
  await withMountedPage(React.createElement(pages.TestPage, { status }), async method => {
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    load += 1;
    return { choices: [{ config_id: '7', config_name: load === 1 ? '旧名称' : '新名称' }], next_cursor: null, scanned: 1 };
  }, async (document, window) => {
    const selector = document.querySelector('.test-config-selector');
    await React.act(async () => { selector.querySelector('.test-config-choice input').click(); });
    await React.act(async () => { selector.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.match(selector.querySelector('.test-config-selection').textContent, /旧名称/);
    assert.match(selector.textContent, /名称已变化，请移除后重新选择/);
    await React.act(async () => { selector.querySelector('[aria-label="移除 旧名称"]').click(); });
    await React.act(async () => { selector.querySelector('.test-config-choice input').click(); });
    assert.match(selector.querySelector('.test-config-selection').textContent, /新名称/);
    assert.doesNotMatch(selector.textContent, /名称已变化/);
  });
});

test('switching users clears selected configurations and ignores the prior session response', async () => {
  let username = '';
  let resolveOld;
  const status = { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { recording: false } };
  await withMountedPage(React.createElement(pages.default), async (method, params) => {
    if (method === 'system.status') return status;
    if (method === 'auth.login') { username = params.username; return { username, role: params.role }; }
    if (method === 'auth.logout') { username = ''; return { ok: true }; }
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    if (method === 'ai.list_toolchains') return { toolchains: [], total: 0, page: 1, page_size: 50 };
    if (method === 'test.config_choices') {
      if (username === 'first' && params.search === '旧请求') return new Promise(resolve => { resolveOld = resolve; });
      return username === 'first'
        ? { choices: [{ config_id: '1', config_name: '旧用户配置' }], next_cursor: null, scanned: 1 }
        : { choices: [{ config_id: '2', config_name: '新用户配置' }], next_cursor: null, scanned: 1 };
    }
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    const setInput = (element, value) => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(element, value);
      element.dispatchEvent(new window.Event('input', { bubbles: true }));
    };
    await loginDesktop(document, window, 'first');
    await React.act(async () => { document.querySelector('.test-config-choice input').click(); });
    assert.match(document.querySelector('.test-config-selection').textContent, /旧用户配置/);
    await React.act(async () => { [...document.querySelectorAll('.legacy-nav button')].find(button => button.textContent === 'AI管理').click(); });
    await React.act(async () => { [...document.querySelectorAll('.legacy-nav button')].find(button => button.textContent === '测试').click(); });
    assert.match(document.querySelector('.test-config-selection').textContent, /旧用户配置/);
    await React.act(async () => { setInput(document.querySelector('input[aria-label="搜索配置名称"]'), '旧请求'); });
    await React.act(async () => { document.querySelector('.test-config-search').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    await React.act(async () => { document.querySelector('.legacy-user-button').click(); });
    await React.act(async () => { [...document.querySelectorAll('.user-menu-panel button')].find(button => button.textContent === '切换用户').click(); });
    await loginDesktop(document, window, '', '操作员');
    const selection = () => document.querySelector('.test-config-selector');
    assert.match(selection().textContent, /新用户配置/);
    assert.match(selection().textContent, /已选 0 项/);
    assert.doesNotMatch(selection().textContent, /旧用户配置/);
    assert.deepEqual([...document.querySelectorAll('.legacy-nav button')].map(button => button.disabled), [false, true, true, true, true]);
    await React.act(async () => { resolveOld({ choices: [{ config_id: '3', config_name: '过期配置' }], next_cursor: null, scanned: 1 }); });
    assert.match(selection().textContent, /新用户配置/);
    assert.doesNotMatch(selection().textContent, /过期配置/);
  });
});

test('an uncertain configuration export remains visible after backend disconnection', async () => {
  let listener;
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { recording: false } };
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    throw new Error(`unexpected method ${method}`);
  };
  backend.onEvent = callback => { listener = callback; return () => { listener = undefined; }; };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await loginDesktop(document, window);
    assert.ok(document.querySelector('.app-shell'));
    await React.act(async () => {
      listener({ event: 'backend.disconnected', data: { message: '连接中断' } });
      listener({ event: 'config.export_uncertain', data: { target: 'C:\\chosen\\config.dy' } });
      listener({ event: 'records.export_uncertain', data: { target: 'C:\\chosen\\audio.zip' } });
    });
    assert.ok(document.querySelector('.login-card'));
    assert.match(document.body.textContent, /导出结果未确认/);
    assert.match(document.body.textContent, /C:\\chosen\\config\.dy/);
    assert.match(document.body.textContent, /录音归档导出结果未确认/);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '重新检查').click(); });
    assert.match(document.body.textContent, /导出结果未确认/);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '已了解').click(); });
    assert.doesNotMatch(document.body.textContent, /配置包导出结果未确认/);
    assert.match(document.body.textContent, /录音归档导出结果未确认/);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '已了解').click(); });
    assert.doesNotMatch(document.body.textContent, /导出结果未确认/);
  });
});

test('record page labels describe only the returned page and never reuse stale statistics', async () => {
  let pageTwo;
  let calls = 0;
  const methods = [];
  const row = (id, labels) => ({ audio_data_id: id, file_path: `${id}.wav`, product_model: 'M1',
    sample_rate: 48000, record_date: '2026-01-01T00:00:00', labels, label_source: 'auto', barcode: null, analyse_config: null });
  await withMountedPage(React.createElement(pages.RecordsPage, { onExportingChange() {} }), async (method, params) => {
    methods.push(method);
    if (method === 'records.models') return [];
    assert.equal(method, 'records.list');
    calls += 1;
    if (calls === 1) return { records: [row('1', 'OK'), row('2', 'NG')], total: 51, page: 1, page_size: 50,
      page_label_counts: { count: 2, ok: 1, ng: 1, not_labeled: 0 }, page_label_counts_error: null };
    if (calls === 2) return new Promise(resolve => { pageTwo = resolve; });
    assert.equal(params.page, 2);
    if (calls === 3) return { records: [row('3', null)], total: 51, page: 2, page_size: 50,
      page_label_counts: null, page_label_counts_error: '标签字段过长' };
    if (calls === 4) return { records: [row('3', null)], total: 51, page: 2, page_size: 50,
      page_label_counts: { count: 2, ok: 1, ng: 0, not_labeled: 1 }, page_label_counts_error: null };
    throw new Error('数据库读取失败');
  }, async document => {
    const summary = () => document.querySelector('.page-label-summary');
    assert.match(summary().textContent, /本页标签统计（2 条）：OK 1 · NG 1 · 未标注\/其他 0/);
    assert.match(document.body.textContent, /共 51 条记录/);
    assert.equal([...document.querySelectorAll('button')].find(button => button.textContent === '统计报告').disabled, true);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '下一页').click(); });
    assert.match(summary().textContent, /正在读取/);
    assert.doesNotMatch(summary().textContent, /OK 1/);
    await React.act(async () => { pageTwo({ records: [row('3', null)], total: 51, page: 2, page_size: 50,
      page_label_counts: { count: 1, ok: 0, ng: 0, not_labeled: 1 }, page_label_counts_error: null }); });
    assert.match(summary().textContent, /本页标签统计（1 条）：OK 0 · NG 0 · 未标注\/其他 1/);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '刷新').click(); });
    assert.match(summary().textContent, /本页标签统计不可用：标签字段过长/);
    assert.doesNotMatch(summary().textContent, /未标注\/其他 1/);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '刷新').click(); });
    assert.match(summary().textContent, /本页标签统计不可用/);
    assert.doesNotMatch(summary().textContent, /OK 1/);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '刷新').click(); });
    assert.equal(summary(), null);
    assert.match(document.body.textContent, /数据库读取失败/);
    assert.deepEqual([...new Set(methods)], ['records.models', 'records.list']);
  });
});

function deletionRow(id, overrides = {}) {
  return { audio_data_id: id, file_path: `C:\\录音\\${id}.WAV`, sample_rate: 48000, record_date: '2026-07-01T08:30:00.425+08:00',
    product_model: '验收机种', barcode: ' SN-1 ', labels: ' NG ', label_source: null, analyse_config: ' 配置一 ', ...overrides };
}

function deletionUiBackend(records, transport) {
  const listeners = new Set();
  const status = { database: { ready: true }, recording: { phase: 'idle' }, capabilities: { records_delete: true } };
  const backend = async (method, params) => {
    if (method === 'system.status') return status;
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'auth.logout') return {};
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'records.models') return [];
    assert.equal(method, 'records.list');
    return records(params);
  };
  backend.invokeRecordDeletion = transport;
  backend.onEvent = callback => { listeners.add(callback); return () => listeners.delete(callback); };
  backend.recording = recording => { for (const callback of listeners) callback({ event: 'system.status', data: { ...status, recording } }); };
  return backend;
}

function deletionItem(row, ready, has_audio_file, message) {
  return { audio_data_id: row.audio_data_id, file_path: row.file_path, ready, has_audio_file, message };
}

test('record deletion prepares exact row fields and cancels a pending or stale selection without deleting', async () => {
  const exact = deletionRow('9007199254740993', { record_date: null, product_model: null });
  const row = { ...exact, config_content: '不应传入删除核对' };
  const calls = [];
  let settlePrepare;
  const backend = deletionUiBackend(({ page, page_size }) => ({ records: [row], total: 1, page, page_size }), async (method, params) => {
    calls.push([method, params]);
    if (method === 'records.delete_cancel') return { ok: true, value: { request_id: params.request_id, phase: 'cancelled' } };
    assert.equal(method, 'records.delete_prepare');
    const result = { ok: true, value: { request_id: params.request_id, phase: 'prepared', items: [deletionItem(row, false, null, '记录字段已经变化')] } };
    if (calls.length === 1) return new Promise(resolve => { settlePrepare = () => resolve(result); });
    return result;
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await loginDesktop(document, window, 'engineer', '工程师');
    const nav = name => audioImportButton(document.querySelector('.legacy-nav'), name);
    await React.act(async () => nav('数据管理').click());
    const dialog = () => document.querySelector('[role="dialog"][aria-labelledby="record-delete-title"]');
    const remove = () => document.querySelector(`[aria-label="删除录音 ${row.audio_data_id}"]`);
    await React.act(async () => backend.recording({ phase: 'capturing', resources_busy: true }));
    assert.equal(remove().disabled, true);
    await React.act(async () => backend.recording({ phase: 'idle' }));
    await React.act(async () => remove().click());
    const { request_id, records } = calls[0][1];
    assert.match(request_id, /^[0-9a-f]{32}$/);
    assert.deepEqual(records, [exact]);
    assert.match(dialog().textContent, /正在核对所选录音/);
    await React.act(async () => audioImportButton(dialog(), '取消').click());
    assert.equal(dialog(), null);
    assert.deepEqual(calls.at(-1), ['records.delete_cancel', { request_id }]);
    await React.act(async () => settlePrepare());
    assert.deepEqual(calls.at(-1), ['records.delete_cancel', { request_id }]);
    assert.equal(dialog(), null);

    await React.act(async () => remove().click());
    assert.match(dialog().textContent, /未通过核对记录字段已经变化/);
    assert.equal(audioImportButton(dialog(), '确认删除').disabled, true);
    await React.act(async () => audioImportButton(dialog(), '取消').click());
    assert.equal(calls.some(([method]) => method === 'records.delete'), false);
  });
});

test('batch record deletion confirms missing WAV explicitly and reconciles a single lost commit across navigation', async () => {
  const rows = ['record-wav', 'record-missing', 'record-next', 'record-stale'].map(id => deletionRow(id));
  const prepared = rows.map((row, index) => deletionItem(row, index < 3, index === 3 ? null : index !== 1, index === 3 ? '录音已更新' : undefined));
  const calls = [];
  let visibleRows = rows;
  let committed = false;
  let settleStatus;
  const backend = deletionUiBackend(({ page, page_size }) => ({ records: visibleRows, total: visibleRows.length, page, page_size }), async (method, params) => {
    calls.push([method, params]);
    const { request_id } = params;
    if (method === 'records.delete_prepare') return { ok: true, value: { request_id, phase: 'prepared' } };
    if (method === 'records.delete') {
      committed = true;
      return { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '提交回执超时', requestMayHaveBeenSent: true } };
    }
    assert.equal(method, 'records.delete_status');
    if (!committed) return { ok: true, value: { request_id, phase: 'prepared', items: prepared } };
    return new Promise(resolve => { settleStatus = () => {
      visibleRows = rows.slice(1);
      resolve({ ok: true, value: { request_id, phase: 'complete', result: {
        results: [{ audio_data_id: 'record-wav', status: 'deleted' }, { audio_data_id: 'record-missing', status: 'uncertain', message: '请核对暂存文件' }],
        stopped: true, not_processed: ['record-next'],
      } } });
    }; });
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await loginDesktop(document, window);
    const nav = name => audioImportButton(document.querySelector('.legacy-nav'), name);
    const dialog = () => document.querySelector('[role="dialog"][aria-labelledby="record-delete-title"]');
    await React.act(async () => nav('数据管理').click());
    await React.act(async () => audioImportButton(document, '全选').click());
    await React.act(async () => audioImportButton(document, '删除选中').click());
    assert.deepEqual(calls[0][1].records, rows);
    assert.match(dialog().textContent, /将删除已核对的 3 条记录/);
    assert.match(dialog().textContent, /WAV 文件存在.*仅删除入库记录（WAV 文件不存在）.*未通过核对录音已更新/);
    const confirm = audioImportButton(dialog(), '确认删除');
    assert.equal(confirm.disabled, true);
    await React.act(async () => dialog().querySelector('input[type="checkbox"]').click());
    assert.equal(confirm.disabled, false);
    await React.act(async () => { confirm.click(); confirm.click(); });
    assert.deepEqual(calls.filter(([method]) => method === 'records.delete'), [['records.delete', {
      request_id: calls[0][1].request_id, confirmed: true, allow_missing_wav: true,
    }]]);
    await React.act(async () => audioImportButton(dialog(), '隐藏').click());
    assert.equal(dialog(), null);
    await React.act(async () => nav('测试').click());
    assert.match(document.body.textContent, /工单输入/);
    await React.act(async () => settleStatus());
    await React.act(async () => nav('数据管理').click());
    assert.equal(document.querySelector('[aria-label="删除录音 record-wav"]'), null);
    await React.act(async () => audioImportButton(document, '查看删除结果').click());
    assert.match(dialog().textContent, /已删除 1 条.*本次删除已停止/);
    assert.match(dialog().textContent, /结果待核对请核对暂存文件.*未处理.*未通过核对录音已更新/);
    assert.equal(calls.filter(([method]) => method === 'records.delete').length, 1);
  });
});

test('record deletion cancels a confirmed-but-still-prepared task and reconciles a race into deletion', async () => {
  for (const raced of [false, true]) {
    const rows = [deletionRow('original'), deletionRow('next')];
    const calls = [];
    let phase = 'prepared';
    let items;
    const uncertain = { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '回执超时', requestMayHaveBeenSent: true } };
    const backend = deletionUiBackend(({ page, page_size }) => {
      const records = phase === 'complete' ? rows.slice(1) : rows;
      return { records, total: records.length, page, page_size };
    }, async (method, params) => {
      calls.push([method, params]);
      const { request_id } = params;
      if (method === 'records.delete_prepare') {
        items = params.records.map(row => deletionItem(row, true, true));
        return { ok: true, value: { request_id, phase: 'prepared', items } };
      }
      if (method === 'records.delete') return uncertain;
      if (method === 'records.delete_cancel') {
        phase = raced ? 'deleting' : 'cancelled';
        return raced ? { ok: false, error: { code: 'DELETE_IN_PROGRESS', message: '删除已开始', requestMayHaveBeenSent: false } } : uncertain;
      }
      assert.equal(method, 'records.delete_status');
      return { ok: true, value: { request_id, phase,
        ...(phase === 'prepared' && { items }),
        ...(phase === 'complete' && { result: { results: [{ audio_data_id: 'original', status: 'deleted' }], stopped: false, not_processed: [] } }),
      } };
    });
    await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
      await loginDesktop(document, window);
      await React.act(async () => audioImportButton(document.querySelector('.legacy-nav'), '数据管理').click());
      const dialog = () => document.querySelector('[aria-labelledby="record-delete-title"]');
      const remove = id => document.querySelector(`[aria-label="删除录音 ${id}"]`);
      await React.act(async () => remove('original').click());
      const admitted = calls[0][1].request_id;
      await React.act(async () => audioImportButton(dialog(), '确认删除').click());
      assert.match(dialog().textContent, /核对时删除尚未开始/);
      assert.equal([...dialog().querySelectorAll('button')].some(button => button.textContent === '确认删除'), false);
      await React.act(async () => audioImportButton(dialog(), '取消').click());
      assert.deepEqual(calls.at(-2), ['records.delete_cancel', { request_id: admitted }]);
      assert.deepEqual(calls.at(-1), ['records.delete_status', { request_id: admitted }]);

      if (raced) {
        assert.match(dialog().textContent, /正在核对删除进度/);
        await React.act(async () => audioImportButton(dialog(), '隐藏').click());
        assert.equal(remove('next').disabled, true);
        phase = 'complete';
        await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 325)); });
        assert.equal(remove('original'), null);
      }
      assert.equal(dialog(), null);
      assert.equal(remove('next').disabled, false);
      assert.equal(calls.filter(([method]) => method === 'records.delete').length, 1);
      await React.act(async () => remove('next').click());
      assert.equal(calls.at(-1)[0], 'records.delete_prepare');
      assert.notEqual(calls.at(-1)[1].request_id, admitted);
    });
  }
});

test('definite record deletion refreshes and returns to the last available page', async () => {
  const first = deletionRow('first');
  const last = deletionRow('last');
  const pagesRead = [];
  const calls = [];
  let deleted = false;
  const backend = deletionUiBackend(({ page, page_size }) => {
    pagesRead.push(page);
    return { records: page === 1 ? [first] : deleted ? [] : [last], total: deleted ? 50 : 51, page, page_size };
  }, async (method, params) => {
    calls.push([method, params]);
    if (method === 'records.delete_prepare') return { ok: true, value: { request_id: params.request_id, phase: 'prepared', items: [deletionItem(last, true, true)] } };
    assert.equal(method, 'records.delete');
    deleted = true;
    return { ok: true, value: { request_id: params.request_id, phase: 'complete', result: {
      results: [{ audio_data_id: 'last', status: 'deleted' }], stopped: false, not_processed: [],
    } } };
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await loginDesktop(document, window);
    await React.act(async () => audioImportButton(document.querySelector('.legacy-nav'), '数据管理').click());
    await React.act(async () => audioImportButton(document, '下一页').click());
    assert.match(document.querySelector('.pagination').textContent, /第 2 \/ 2 页/);
    await React.act(async () => document.querySelector('[aria-label="删除录音 last"]').click());
    await React.act(async () => audioImportButton(document.querySelector('[role="dialog"]'), '确认删除').click());
    assert.deepEqual(calls[1], ['records.delete', { request_id: calls[0][1].request_id, confirmed: true }]);
    assert.deepEqual(pagesRead, [1, 2, 2, 1]);
    assert.match(document.querySelector('.pagination').textContent, /第 1 \/ 1 页/);
    assert.equal(document.querySelector('[aria-label="删除录音 last"]'), null);
  });
});

test('record barcode regex is capability-gated and filter drafts do not change the selection', async () => {
  const calls = [];
  const row = { audio_data_id: 'exact-id', file_path: 'audio.wav', product_model: 'M', sample_rate: 48000,
    record_date: '2026-01-01T00:00:00', labels: null, label_source: null, barcode: 'SN1', analyse_config: null };
  const backend = async (method, params) => {
    if (method === 'records.models') return [];
    assert.equal(method, 'records.list'); calls.push(params);
    return { records: [row], total: 1, page: 1, page_size: 50 };
  };
  const component = available => React.createElement(pages.RecordsPage, { onExportingChange() {}, barcodeRegexAvailable: available });
  const button = (document, label) => [...document.querySelectorAll('button')].find(item => item.textContent === label);
  await withMountedPage(component(false), backend, async (document, window, root) => {
    assert.equal(calls[0].filters.barcode_regex, false);
    await React.act(async () => { document.querySelector('[aria-label="选择记录 exact-id"]').click(); });
    await React.act(async () => { button(document, '条件筛选').click(); });
    assert.equal(document.querySelector('.barcode-regex-option'), null);
    await React.act(async () => { button(document, '取消').click(); });
    assert.equal(document.querySelector('[aria-label="选择记录 exact-id"]').checked, true);
    assert.equal(calls.length, 1);
    await React.act(async () => { root.render(component(true)); });
    const callsBeforeDraft = calls.length;
    await React.act(async () => { button(document, '条件筛选').click(); });
    const dialog = document.querySelector('.filter-modal');
    const input = dialog.querySelector('input[placeholder^="SN码"]');
    const checkbox = dialog.querySelector('.barcode-regex-option input');
    assert.equal(checkbox.checked, false);
    const pattern = '  (?i)serial\\d{2}  ';
    await React.act(async () => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(input, pattern);
      input.dispatchEvent(new window.Event('input', { bubbles: true }));
      checkbox.click();
    });
    assert.equal(checkbox.checked, true);
    assert.equal(calls.length, callsBeforeDraft);
    assert.equal(document.querySelector('[aria-label="选择记录 exact-id"]').checked, true);
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.equal(calls.at(-1).filters.barcode, pattern);
    assert.equal(calls.at(-1).filters.barcode_regex, true);
    assert.equal(document.querySelector('[aria-label="选择记录 exact-id"]').checked, false);
    await React.act(async () => { button(document, '条件筛选').click(); });
    assert.equal(document.querySelector('.barcode-regex-option input').checked, true);
    assert.equal(document.querySelector('input[placeholder^="SN码"]').value, pattern);
  });
});

test('record regex errors are visible and a revoked capability cannot change matching silently', async () => {
  const calls = [];
  let pending;
  const backend = async (method, params) => {
    if (method === 'records.models') return [];
    assert.equal(method, 'records.list'); calls.push(params);
    if (params.filters.barcode_regex && params.filters.barcode === '[') throw new Error('SN 正则表达式无效');
    if (params.filters.barcode_regex) return new Promise(resolve => { pending = resolve; });
    return { records: [], total: 0, page: 1, page_size: 50 };
  };
  const component = available => React.createElement(pages.RecordsPage, { onExportingChange() {}, barcodeRegexAvailable: available });
  const button = (document, label) => [...document.querySelectorAll('button')].find(item => item.textContent === label);
  const submit = async (document, window, text) => {
    const dialog = document.querySelector('.filter-modal');
    const input = dialog.querySelector('input[placeholder^="SN码"]');
    await React.act(async () => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(input, text);
      input.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
  };
  await withMountedPage(component(true), backend, async (document, window, root) => {
    await React.act(async () => { button(document, '条件筛选').click(); });
    await React.act(async () => { document.querySelector('.barcode-regex-option input').click(); });
    await submit(document, window, '[');
    assert.match(document.body.textContent, /SN 正则表达式无效/);
    await React.act(async () => { button(document, '条件筛选').click(); });
    assert.equal(document.querySelector('.barcode-regex-option input').checked, true);
    assert.equal(document.querySelector('input[placeholder^="SN码"]').value, '[');
    await submit(document, window, '^SN');
    assert.ok(pending);
    const callsBeforeRevocation = calls.length;
    await React.act(async () => { root.render(component(false)); });
    assert.match(document.body.textContent, /正则筛选当前不可用/);
    await React.act(async () => { pending({ records: [{ audio_data_id: 'stale' }], total: 1, page: 1, page_size: 50 }); });
    assert.doesNotMatch(document.body.textContent, /stale/);
    assert.equal(calls.length, callsBeforeRevocation);
    await React.act(async () => { button(document, '条件筛选').click(); });
    assert.equal(document.querySelector('.barcode-regex-option'), null);
    assert.match(document.querySelector('.filter-modal').textContent, /请确认普通筛选/);
    await submit(document, window, '^SN');
    assert.equal(calls.at(-1).filters.barcode_regex, false);
    assert.equal(calls.at(-1).filters.barcode, '^SN');
  });
});

test('hardware scan distinguishes discovered devices, driver errors and empty results', async () => {
  let asioEmpty = false;
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'unavailable' } } }), async (method, params) => {
    if (method === 'devices.list') return [];
    assert.equal(method, 'devices.enumerate');
    if (params.host === 'Asio') {
      if (!asioEmpty) throw new Error('驱动不可用');
      return [];
    }
    return [{ host: 'Wasapi', id: 'wasapi-1', name: '测试声卡', formats: [{ channels: 2, min_sample_rate: 44100, max_sample_rate: 48000, sample_format: 'F32' }] }];
  }, async (document, window) => {
    const refresh = [...document.querySelectorAll('.legacy-hardware-discovery button')].find(button => button.textContent === '刷新系统设备');
    await React.act(async () => { refresh.click(); });
    const device = document.querySelectorAll('.legacy-hardware-discovery select')[1];
    await React.act(async () => { device.value = 'wasapi-1'; device.dispatchEvent(new window.Event('change', { bubbles: true })); });
    assert.match(document.body.textContent, /测试声卡/);
    assert.match(document.body.textContent, /44100 – 48000 Hz/);
    const host = document.querySelector('.legacy-hardware-discovery select');
    await React.act(async () => { host.value = 'Asio'; host.dispatchEvent(new window.Event('change', { bubbles: true })); });
    await React.act(async () => { refresh.click(); });
    assert.match(document.body.textContent, /ASIO 设备扫描失败：驱动不可用/);
    asioEmpty = true;
    await React.act(async () => { refresh.click(); });
    assert.match(document.body.textContent, /该驱动下未发现输入设备/);
    assert.doesNotMatch(document.body.textContent, /设备扫描失败/);
  });
});

test('hardware scan matches saved bindings by stable ID and reports stale or mismatched results', async () => {
  const calls = [];
  const row = (id, alias, name, hostapi = 'Windows WASAPI') => ({ hardware_id: id, alias, name, hostapi, samplerate: 48000, channel_count: 2 });
  const managed = [row(1, '匹配', '同名声卡'), row(2, '同名不同身份', '同名声卡'), row(3, '旧设备', '旧声卡'),
    row(4, '格式变化', '格式声卡'), row(5, '重复标识', '重复声卡'), row(6, '已变更', '新名字'), row(7, '另一驱动', 'ASIO 声卡', 'ASIO')];
  const bound = (r, device_id) => ({ hardware_id: String(r.hardware_id), name: r.name, hostapi: r.hostapi,
    samplerate: r.samplerate, channel_count: r.channel_count, bound: true, device_id, reason: null });
  const catalog = [bound(managed[0], 'id-one'), bound(managed[1], 'id-missing'),
    { ...bound(managed[2], null), bound: false, reason: '本机需要重新绑定' }, bound(managed[3], 'id-format'),
    bound(managed[4], 'id-duplicate'), { ...bound(managed[5], 'id-old'), name: '旧名字' }];
  const format = { channels: 2, min_sample_rate: 44100, max_sample_rate: 48000, sample_format: 'F32' };
  const device = (id, name, formats = [format]) => ({ host: 'Wasapi', id, name, formats });
  const discovered = [device('id-one', '同名声卡'), device('id-format', '格式声卡', [{ ...format, channels: 1 }]),
    device('id-duplicate', '重复声卡'), device('id-duplicate', '重复声卡'), device('id-old', '新名字')];
  const component = phase => React.createElement(pages.DevicesPage, { status: { recording: { phase } } });
  const backend = async (method, params) => {
    calls.push([method, params]);
    if (method === 'devices.list' && params?.binding_catalog) return { items: catalog };
    if (method === 'devices.list') return managed;
    if (method === 'devices.enumerate') return discovered;
    throw new Error(`unexpected method ${method}`);
  };
  await withMountedPage(component('idle'), backend, async (document, _window, root) => {
    const state = alias => document.querySelector(`input[aria-label="选择 ${alias}"]`).closest('tr').querySelector('.label-badge').textContent;
    assert.equal(state('匹配'), '未扫描');
    assert.equal(calls.filter(([method]) => method === 'devices.enumerate').length, 0);
    await React.act(async () => { audioImportButton(document, '刷新系统设备').click(); });
    assert.equal(state('匹配'), '已识别');
    assert.equal(state('同名不同身份'), '未发现设备');
    assert.equal(state('旧设备'), '需要重新绑定');
    assert.equal(state('格式变化'), '设备或格式不匹配');
    assert.equal(state('重复标识'), '设备标识不唯一');
    assert.equal(state('已变更'), '设备资料已变化');
    assert.equal(state('另一驱动'), '未扫描');
    assert.deepEqual(calls.find(([method, params]) => method === 'devices.list' && params?.binding_catalog)[1], { binding_catalog: true, host: 'Wasapi' });
    assert.equal(calls.filter(([method]) => method === 'devices.enumerate').length, 1);
    assert.equal(calls.some(([method]) => method === 'devices.binding_status'), false);
    await React.act(async () => root.render(component('capturing')));
    assert.equal(state('匹配'), '扫描结果已过期');
    await React.act(async () => root.render(component('idle')));
    assert.equal(state('匹配'), '扫描结果已过期');
    assert.equal(calls.filter(([method]) => method === 'devices.enumerate').length, 1);
  });
});

test('hardware scan reports failures and discards a catalog arriving after recording begins', async () => {
  const row = { hardware_id: 1, alias: '设备', name: 'Card', hostapi: 'Windows WASAPI', samplerate: 48000, channel_count: 2 };
  const format = { channels: 2, min_sample_rate: 48000, max_sample_rate: 48000, sample_format: 'F32' };
  let failScan = true;
  let failCatalog = false;
  let finishCatalog;
  const component = phase => React.createElement(pages.DevicesPage, { status: { recording: { phase } } });
  const backend = async (method, params) => {
    if (method === 'devices.list' && !params?.binding_catalog) return [row];
    if (method === 'devices.enumerate') {
      if (failScan) throw new Error('驱动不可用');
      return [{ host: 'Wasapi', id: 'id-1', name: 'Card', formats: [format] }];
    }
    if (method === 'devices.list' && params?.binding_catalog) {
      if (failCatalog) throw new Error('数据库忙');
      return new Promise(resolve => { finishCatalog = resolve; });
    }
    throw new Error(`unexpected method ${method}`);
  };
  await withMountedPage(component('idle'), backend, async (document, _window, root) => {
    const state = () => document.querySelector('input[aria-label="选择 设备"]').closest('tr').querySelector('.label-badge').textContent;
    const scan = () => audioImportButton(document, '刷新系统设备').click();
    await React.act(async () => scan());
    assert.equal(state(), '扫描失败');
    failScan = false; failCatalog = true;
    await React.act(async () => scan());
    assert.equal(state(), '绑定核验失败');
    failCatalog = false;
    await React.act(async () => scan());
    assert.equal(state(), '扫描中');
    await React.act(async () => root.render(component('capturing')));
    await React.act(async () => finishCatalog({ items: [{ hardware_id: '1', name: 'Card', hostapi: 'Windows WASAPI',
      samplerate: 48000, channel_count: 2, bound: true, device_id: 'id-1', reason: null }] }));
    assert.equal(state(), '扫描结果已过期');
    await React.act(async () => root.render(component('idle')));
    assert.equal(state(), '扫描结果已过期');
  });
});

test('hardware CRUD uses the selected format and never rescans after writes', async () => {
  const calls = [];
  let managed = [{ hardware_id: 1, alias: '原设备', name: '旧声卡', hostapi: 'ASIO', samplerate: 48000, channel_count: 2 }];
  const findButton = (document, title) => [...document.querySelectorAll('button')].find(button => button.textContent === title);
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'unavailable' } } }), async (method, params) => {
    calls.push([method, params]);
    if (method === 'devices.list') return [...managed];
    if (method === 'devices.enumerate') return [{ host: 'Wasapi', id: 'stable-1', name: '新声卡', formats: [{ channels: 2, min_sample_rate: 44100, max_sample_rate: 48000, sample_format: 'F32' }] }];
    if (method === 'devices.add') { managed = [...managed, { hardware_id: 2, alias: params.alias, name: '新声卡', hostapi: 'Windows WASAPI', samplerate: params.sample_rate, channel_count: params.channels }]; return { hardware_id: 2 }; }
    if (method === 'devices.rename') { managed = managed.map(row => row.hardware_id === params.hardware_id ? { ...row, alias: params.alias } : row); return { hardware_id: params.hardware_id, alias: params.alias }; }
    if (method === 'devices.delete') { managed = managed.filter(row => row.hardware_id !== params.hardware_id); return { deleted: true }; }
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    assert.equal(calls.filter(call => call[0] === 'devices.enumerate').length, 0);
    await React.act(async () => { findButton(document, '刷新系统设备').click(); });
    let selects = document.querySelectorAll('.legacy-hardware-discovery select');
    await React.act(async () => { selects[1].value = 'stable-1'; selects[1].dispatchEvent(new window.Event('change', { bubbles: true })); });
    selects = document.querySelectorAll('.legacy-hardware-discovery select');
    await React.act(async () => { selects[2].value = '0'; selects[2].dispatchEvent(new window.Event('change', { bubbles: true })); });
    const alias = document.querySelector('.legacy-hardware-discovery input:not([type=number])');
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    await React.act(async () => { setter.call(alias, '新增设备'); alias.dispatchEvent(new window.Event('input', { bubbles: true })); });
    await React.act(async () => { findButton(document, '添加设备').click(); });
    assert.deepEqual(calls.find(call => call[0] === 'devices.add')[1], { host: 'Wasapi', device_id: 'stable-1', alias: '新增设备', sample_rate: 48000, channels: 2 });
    assert.match(document.body.textContent, /输入设备已加入硬件管理/);
    const radio = document.querySelector('input[aria-label="选择 原设备"]');
    await React.act(async () => { radio.click(); });
    await React.act(async () => { setter.call(alias, '改名设备'); alias.dispatchEvent(new window.Event('input', { bubbles: true })); });
    await React.act(async () => { findButton(document, '保存别名').click(); });
    assert.deepEqual(calls.find(call => call[0] === 'devices.rename')[1], { hardware_id: 1, alias: '改名设备' });
    await React.act(async () => { findButton(document, '移除设备').click(); });
    assert.match(document.querySelector('[role=dialog]').textContent, /改名设备/);
    await React.act(async () => { findButton(document, '确认移除').click(); });
    assert.deepEqual(calls.find(call => call[0] === 'devices.delete')[1], { hardware_id: 1 });
    assert.equal(calls.filter(call => call[0] === 'devices.enumerate').length, 1);
  });
});

test('develop topbar splits Hardware into Acquisition Hardware and PLC Hardware menu items', async () => {
  const chosen = [];
  const base = {
    user: { username: 'admin', role: '管理员' }, page: 'test',
    status: { database: { ready: true, schema: 'develop' }, capabilities: { develop_run_archive: true, process_plc: true } },
    exportActive: false, userMenuOpen: false, onMenuChange() {}, onPageChange(next) { chosen.push(next); }, onLogout() {}, onUserDialog() {},
  };
  await withMountedPage(React.createElement(pages.LegacyTopbar, base), async () => ({}), async (document, window, root) => {
    const nav = document.querySelector('nav[aria-label="主导航"]');
    const trigger = nav.querySelector('button.nav-dropdown-trigger');
    assert.equal(trigger.textContent, '硬件');
    assert.equal(trigger.getAttribute('aria-expanded'), 'false');
    assert.equal(document.querySelector('[role="menu"][aria-label="硬件菜单"]'), null);
    await React.act(async () => trigger.click());
    const menu = document.querySelector('[role="menu"][aria-label="硬件菜单"]');
    assert.ok(menu);
    assert.deepEqual([...menu.querySelectorAll('[role="menuitem"]')].map(item => item.textContent), ['采集硬件', 'PLC硬件']);
    await React.act(async () => menu.querySelectorAll('[role="menuitem"]')[0].click());
    assert.deepEqual(chosen, ['devices']);
    assert.equal(document.querySelector('[role="menu"][aria-label="硬件菜单"]'), null);
    await React.act(async () => root.render(React.createElement(pages.LegacyTopbar, { ...base, page: 'plc' })));
    assert.ok(nav.querySelector('button.nav-dropdown-trigger').className.includes('active'));
    await React.act(async () => nav.querySelector('button.nav-dropdown-trigger').click());
    await React.act(async () => document.querySelectorAll('[role="menuitem"]')[1].click());
    assert.deepEqual(chosen, ['devices', 'plc']);
    await React.act(async () => nav.querySelector('button.nav-dropdown-trigger').click());
    await React.act(async () => document.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })));
    assert.equal(document.querySelector('[role="menu"][aria-label="硬件菜单"]'), null);
    await React.act(async () => root.render(React.createElement(pages.LegacyTopbar, { ...base, user: { username: 'op', role: '操作员' } })));
    assert.equal(nav.querySelector('button.nav-dropdown-trigger').disabled, true);
  });
});

function managedHardwareBackend(handle) {
  return Object.assign(async method => { throw new Error(`unexpected generic RPC ${method}`); }, {
    invokeManagedHardware: async (method, params) => ({ ok: true, value: structuredClone(await handle(method, params)) }),
  });
}

test('develop hardware splits Acquisition Hardware table from dedicated PLC Hardware page and respects locks and roles', async () => {
  const asset = { hardware_id: '5', hardware_revision: '1', calibration_revision: '0', alias: '参考输入',
    descriptor: { device_name: '参考输入设备', hostapi_name: 'Windows WASAPI', sample_rate_hz: 48000, input_channels: 2 },
    calibration: { channels: [{ channel_index: 0, trusted: false, correction_db: null },
      { channel_index: 1, trusted: true, correction_db: 93.97940008672037 }] } };
  const calls = [];
  const backend = managedHardwareBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'devices.managed_inputs') return { source: 'managed_audio_input_table', inputs: [asset] };
    if (method === 'devices.channel_workbench_get') return { version: 1, known_hardware_ids: [], rows: [] };
    if (method === 'devices.channel_workbench_save') return params;
    assert.equal(method, 'devices.native_binding');
    assert.deepEqual(params, { hardware_id: '5' });
    return { state: 'unbound', binding: null, binding_revision: null };
  });
  const view = (role, section = 'audio') => React.createElement(pages.DevicesPage, { role, section, factoryLocked: true,
    status: { database: { schema: 'develop' }, recording: { phase: 'idle' },
      capabilities: {
        develop_native_input_binding: true,
        develop_managed_input_write: true,
        develop_managed_input_remove: true,
        develop_channel_workbench: true,
      } },
    plcProduction: React.createElement('button', null, '结束生产接管'),
  });
  await withMountedPage(view('工程师', 'audio'), backend, async (document, _window, root) => {
    const table = document.querySelector('table[aria-label="采集输入硬件"]');
    assert.ok(table);
    assert.deepEqual([...table.querySelectorAll('th')].map(cell => cell.textContent),
      ['名称', '设备', '通道', '链路量程', '灵敏度', '采集卡量程', '输入模式', '校准', '协议', '采样率', '状态', '操作']);
    assert.doesNotMatch(document.body.textContent, /回环|输出通道|PLC设置|CPAL/i);
    assert.equal(document.querySelector('input[aria-label="参考输入 CH1名称"]').value, '参考输入 CH1');
    assert.equal(document.querySelector('input[aria-label="参考输入 CH1灵敏度"]').value, '50');
    assert.equal(document.querySelector('input[aria-label="参考输入 CH2灵敏度"]').value, '1000');
    assert.equal(document.querySelector('input[aria-label="参考输入 CH1量程"]').value, '1');
    assert.equal(document.querySelector('button[aria-label="参考输入 CH1校准"]').disabled, true);
    assert.equal(document.querySelector('tr.audio-blank-row') !== null, true);
    assert.equal(calls.some(([method]) => method === 'devices.enumerate'), false, 'must not enumerate audio devices while factoryLocked');
    await React.act(async () => root.render(view('工程师', 'plc')));
    assert.equal(document.querySelector('table[aria-label="采集输入硬件"]'), null);
    assert.equal(document.querySelector('.develop-plc-page .plc-settings h2').textContent, 'PLC硬件');
    assert.equal(goldenButton(document.querySelector('.develop-plc-production-panel'), '结束生产接管').disabled, false);
    await React.act(async () => root.render(view('操作员', 'audio')));
    assert.equal(document.querySelector('table[aria-label="采集输入硬件"]'), null);
    assert.doesNotMatch(document.body.textContent, /参考输入/);
  });
});

test('input mode follows card range on default and first legacy layout loads, then keeps user preferences', () => {
  const { normalizeAudioLayout, visibleAudioColumns } = audioLayout;
  const defaults = normalizeAudioLayout();
  const defaultColumns = visibleAudioColumns(defaults);
  const inputMode = defaultColumns[defaultColumns.findIndex(column => column.id === 'card-range') + 1];
  assert.deepEqual(inputMode, { id: 'input-mode', label: '输入模式', width: 112, min: 96, visible: true });
  assert.equal(defaults.widths['input-mode'], 112);

  const legacyOrder = ['status', 'name', 'card-range', 'device', 'protocol', 'calibration', 'rate',
    'sensitivity', 'channel', 'chain-range', 'enabled', 'actions'];
  const legacy = { order: legacyOrder, visible: legacyOrder.filter(id => id !== 'enabled' && id !== 'card-range'),
    widths: { 'card-range': 160, status: 104 } };
  const upgraded = normalizeAudioLayout(legacy);
  assert.deepEqual(upgraded.order, [...legacyOrder.slice(0, 3), 'input-mode', ...legacyOrder.slice(3)]);
  assert.ok(upgraded.visible.includes('input-mode'));
  assert.ok(!upgraded.visible.includes('card-range'));
  assert.equal(upgraded.widths['card-range'], 160);

  const withoutRange = normalizeAudioLayout({ ...legacy, order: legacyOrder.filter(id => id !== 'card-range') });
  assert.equal(withoutRange.order.indexOf('input-mode'), defaults.order.indexOf('input-mode'));

  const customized = { order: ['input-mode', ...legacyOrder], visible: legacy.visible,
    widths: { ...upgraded.widths, 'input-mode': 147 } };
  const reloaded = normalizeAudioLayout(JSON.parse(JSON.stringify(customized)));
  assert.deepEqual(reloaded.order, customized.order);
  assert.ok(!visibleAudioColumns(reloaded).some(column => column.id === 'input-mode'));
  assert.equal(reloaded.widths['input-mode'], 147);
});

test('acquisition hardware table supports one-click rebind, inline range/sensitivity calibration preserving binding, modal calibration, notes, blank-row add, and column menu', async () => {
  let asset = {
    hardware_id: '1', hardware_revision: '26', calibration_revision: '25', alias: '董源 6CH 声卡',
    descriptor: { device_name: '麦克风 (Dongyuan)', hostapi_name: 'Windows WASAPI', sample_rate_hz: 48000, input_channels: 2 },
    calibration: {
      channels: [
        { channel_index: 0, trusted: true, correction_db: 93.97940008672037 },
        { channel_index: 1, trusted: false, correction_db: null },
      ],
    },
  };
  let workbenchDoc = { version: 1, known_hardware_ids: [], rows: [] };
  let bindingState = {
    state: 'stale', binding: null, binding_revision: '4',
    detail: '受管输入描述或硬件版本已改变，需要重新确认设备绑定',
  };
  const bindCalls = [];
  const calCalls = [];
  const scannedWasapi = [{
    host: 'Wasapi', id: 'wasapi:dongyuan-1', name: '麦克风 (Dongyuan)',
    formats: [{ channels: 2, min_sample_rate: 48000, max_sample_rate: 48000, sample_format: 'F32' }],
  }];
  const backend = managedHardwareBackend(async (method, params) => {
    if (method === 'devices.managed_inputs') return { source: 'managed_audio_input_table', inputs: [asset] };
    if (method === 'devices.channel_workbench_get') return workbenchDoc;
    if (method === 'devices.channel_workbench_save') {
      workbenchDoc = params;
      return params;
    }
    if (method === 'devices.native_binding') return bindingState;
    if (method === 'devices.enumerate') return params.host === 'Wasapi' ? scannedWasapi : [];
    if (method === 'devices.bind_native_input') {
      bindCalls.push(params);
      const nextRev = String(Number(params.expected_binding_revision ?? '0') + 1);
      bindingState = {
        state: 'bound',
        binding_revision: nextRev,
        binding: {
          hardware_id: asset.hardware_id, hardware_revision: asset.hardware_revision, binding_revision: nextRev,
          host: params.host, device_id: params.device_id, device_name: '麦克风 (Dongyuan)',
          sample_rate_hz: 48000, channel_count: 2, sample_formats: ['F32'],
        },
      };
      return bindingState;
    }
    if (method === 'devices.save_managed_calibration') {
      calCalls.push(params);
      if (params.range_only) {
        const channels = asset.channel_ranges ?? asset.calibration.channels.map(ch => ({ ...ch, full_scale_v_peak: 1 }));
        asset = { ...asset, channel_ranges: channels.map(ch => ch.channel_index === params.channel_index
          ? { ...ch, full_scale_v_peak: params.full_scale_v_peak } : ch) };
        workbenchDoc = { ...workbenchDoc, rows: workbenchDoc.rows.map(row => row.hardware_id === params.hardware_id
          && row.physical_channel === params.channel_index + 1 ? { ...row, full_scale_v_peak: params.full_scale_v_peak } : row) };
        return { managed_input: asset };
      }
      asset = {
        ...asset,
        hardware_revision: String(Number(asset.hardware_revision) + 1),
        calibration_revision: String(Number(asset.calibration_revision) + 1),
        calibration: {
          channels: asset.calibration.channels.map(ch =>
            ch.channel_index === params.channel_index ? { ...ch, trusted: true, correction_db: params.correction_db } : ch,
          ),
        },
      };
      if (bindingState.state === 'bound' && bindingState.binding) {
        bindingState = {
          ...bindingState,
          binding: {
            ...bindingState.binding,
            hardware_revision: asset.hardware_revision,
          },
        };
      }
      return { managed_input: asset };
    }
    throw new Error(`unexpected ${method}`);
  });
  const page = React.createElement(pages.DevicesPage, {
    role: '管理员', section: 'audio', factoryLocked: false,
    status: {
      database: { schema: 'develop' }, recording: { phase: 'idle' },
      capabilities: {
        develop_native_input_binding: true,
        develop_managed_input_write: true,
        develop_managed_input_remove: true,
        develop_channel_workbench: true,
        develop_mic_calibration: true,
      },
    },
  });
  await withMountedPage(page, backend, async (document, window) => {
    assert.doesNotMatch(document.body.textContent, /CPAL/i);
    assert.match(document.body.textContent, /待确认/);
    const confirmBtn = goldenButton(document, '确认');
    assert.ok(confirmBtn && !confirmBtn.disabled);
    await React.act(async () => confirmBtn.click());
    assert.equal(bindCalls.length, 1);
    assert.equal(bindCalls[0].expected_hardware_revision, '26');
    assert.equal(bindCalls[0].expected_binding_revision, '4');
    assert.match(document.body.textContent, /已映射/);
    assert.doesNotMatch(document.body.textContent, /待确认|绑定已过期/);

    // Edit card range inline to 2 V without changing calibration or invalidating the binding.
    const ch2Row = document.querySelector('tr[aria-label="董源 6CH 声卡 CH2通道行"]');
    const rangeInput = ch2Row.querySelector('input[aria-label="董源 6CH 声卡 CH2量程"]');
    await changeImportedField(window, rangeInput, '2');
    await React.act(async () => {
      rangeInput.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
    });
    assert.equal(calCalls.length, 1);
    assert.deepEqual(calCalls[0], { hardware_id: '1', expected_hardware_revision: '26', expected_calibration_revision: '25',
      channel_index: 1, range_only: true, full_scale_v_peak: 2 });
    assert.equal(asset.calibration.channels[1].trusted, false);
    assert.equal(bindCalls.length, 1, 'range-only saves must preserve the existing binding');
    assert.doesNotMatch(document.body.textContent, /待确认|绑定已过期/);
    assert.match(ch2Row.querySelector('td[data-column="chain-range"]').textContent, /123\.01 dB SPL/);

    // Edit sensitivity inline to 500 mV/Pa -> updates correction_db and preserves binding
    const sensInput = ch2Row.querySelector('input[aria-label="董源 6CH 声卡 CH2灵敏度"]');
    await changeImportedField(window, sensInput, '500');
    await React.act(async () => {
      sensInput.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
    });
    assert.equal(calCalls.length, 2);
    assert.deepEqual(calCalls[1], { hardware_id: '1', expected_hardware_revision: '26', expected_calibration_revision: '25',
      channel_index: 1, range_only: false, full_scale_v_peak: 2, trusted: true, correction_db: 100 });
    assert.doesNotMatch(document.body.textContent, /待确认|绑定已过期/);

    // Open calibration modal -> physical waveform, live SPL area and capture settings.
    window.HTMLCanvasElement.prototype.getContext = () => null;
    await React.act(async () => document.querySelector('button[aria-label="董源 6CH 声卡 CH2校准"]').click());
    const dialog = document.querySelector('[role="dialog"][aria-labelledby="audio-calibration-title"]');
    assert.ok(dialog);
    assert.equal(dialog.querySelector('canvas.calibration-waveform').getAttribute('aria-label'), '波形 ±2.00 V · 6 秒');
    assert.match(dialog.querySelector('.calibration-context').textContent, /校准器 94 dB · A 计权$/);
    assert.ok(dialog.querySelector('select[aria-label="校准通道"]'));
    assert.ok(dialog.querySelector('p[aria-label="当前灵敏度"]'));
    assert.ok(dialog.querySelector('p[aria-label="采集链量程"]'));
    assert.ok(goldenButton(dialog, '测试录制'));
    assert.ok(goldenButton(dialog, '重新校准'));
    await React.act(async () => goldenButton(dialog, '校准设置…').click());
    assert.equal(dialog.querySelector('h3').textContent, '校准设置');
    assert.ok(dialog.querySelector('input[aria-label="采集卡量程"]'));
    assert.ok(dialog.querySelector('input[aria-label="灵敏度"]'));
    assert.ok(dialog.querySelector('select[aria-label="校准器级别"]'));
    assert.ok(dialog.querySelector('input[aria-label="频率"]'));
    assert.ok(dialog.querySelector('input[aria-label="级别修正"]'));
    assert.ok(dialog.querySelector('input[aria-label="有效录制时长"]'));
    const weighting = dialog.querySelector('.calibration-fields select[aria-label="计权方式"]');
    assert.ok(weighting);
    assert.equal(weighting.value, 'A');
    assert.deepEqual([...weighting.options].map(option => [option.value, option.textContent]), [
      ['A', 'A 计权 (dB(A))'], ['C', 'C 计权 (dB(C))'], ['Z', 'Z 计权 (dB(Z))'],
    ]);
    await React.act(async () => goldenButton(dialog, '应用参数').click());
    assert.equal(calCalls.length, 2, 'applying unchanged settings must not rewrite saved calibration');
    assert.equal(document.querySelector('[role="dialog"][aria-labelledby="audio-calibration-title"]').querySelector('button[aria-label="关闭对话框"]') !== null, true);
    await React.act(async () => dialog.querySelector('button[aria-label="关闭对话框"]').click());
    assert.equal(document.querySelector('[role="dialog"][aria-labelledby="audio-calibration-title"]'), null);

    // Right-click data row opens 添加备注 -> opens 通道备注 dialog
    const ch1Row = document.querySelector('tr[aria-label="董源 6CH 声卡 CH1通道行"]');
    await React.act(async () => ch1Row.dispatchEvent(new window.MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 40, clientY: 40 })));
    const dataMenu = document.querySelector('[role="menu"][aria-label="采集硬件行操作"]');
    assert.ok(dataMenu);
    await React.act(async () => goldenButton(dataMenu, '添加备注').click());
    const noteDialog = document.querySelector('[role="dialog"][aria-label="通道备注"]');
    assert.ok(noteDialog);
    const noteArea = noteDialog.querySelector('textarea[aria-label="通道备注"]');
    await React.act(async () => {
      Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, 'value').set.call(noteArea, '工位A主麦');
      noteArea.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    await React.act(async () => goldenButton(noteDialog, '应用').click());
    assert.equal(document.querySelector('[role="dialog"][aria-label="通道备注"]'), null);
    assert.equal(workbenchDoc.rows[0].sensor_notes, '工位A主麦');

    // Right-click blank row opens 新增输入 -> appends new channel row with defaults (1 V / 50 mV/Pa)
    const blankRow = document.querySelector('tr.audio-blank-row');
    await React.act(async () => blankRow.dispatchEvent(new window.MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 40, clientY: 40 })));
    const blankMenu = document.querySelector('[role="menu"][aria-label="采集硬件行操作"]');
    await React.act(async () => goldenButton(blankMenu, '新增输入').click());
    const addedSens = document.querySelector('input[aria-label="输入 3灵敏度"]');
    const addedRange = document.querySelector('input[aria-label="输入 3量程"]');
    assert.equal(addedSens.value, '50');
    assert.equal(addedRange.value, '1');
    assert.equal(workbenchDoc.rows.at(-1).calibration_source, 'default');

    // Right-click table header opens column visibility menu and toggles optional 启用 column
    const firstHeader = document.querySelector('table[aria-label="采集输入硬件"] th');
    await React.act(async () => firstHeader.dispatchEvent(new window.MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 20, clientY: 20 })));
    const colMenu = document.querySelector('[role="menu"][aria-label="输入列"]');
    assert.ok(colMenu);
    const enabledItem = colMenu.querySelector('button[aria-label="启用"]');
    assert.equal(enabledItem.getAttribute('aria-checked'), 'false');
    await React.act(async () => enabledItem.click());
    assert.ok(document.querySelector('table[aria-label="采集输入硬件"] th[data-column="enabled"]'));
    assert.doesNotMatch(document.body.textContent, /CPAL/i);
  });
});

function plcHardwarePage(factoryLocked = false, role = '工程师', linksSupported = false) {
  return React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' },
    capabilities: { plc_settings: true, plc_links: linksSupported } }, role, factoryLocked });
}

function plcSettingsBackend(transport) {
  const backend = async method => { assert.equal(method, 'devices.list'); return []; };
  backend.invokePlcSettings = transport;
  return backend;
}

function plcProfileSummary(state) {
  return { profiles: state ? [{ plc_id: state.plc_id, name: state.profile.name, ip: state.profile.ip }] : [] };
}

test('hardware PLC editor opens read-only, validates typed offsets and checks revisions and reference count', async () => {
  const plcId = '9007199254740993';
  const calls = [];
  let state = null;
  let stale = false;
  let revision = 0;
  const backend = plcSettingsBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'plc.profiles') return { ok: true, value: plcProfileSummary(state) };
    if (method === 'plc.profile_status') {
      assert.equal(params.plc_id, plcId);
      return { ok: true, value: state };
    }
    if (method === 'plc.save_profile') {
      if (stale) {
        stale = false;
        state = { ...state, revision: `revision-${++revision}`, profile: { ...state.profile, name: '异步更新',
          offsets: { ...state.profile.offsets, res_loudness_offset: '180.0' } } };
        return { ok: false, error: { code: 'STALE_PLC_PROFILE', message: 'PLC 设置已变化', requestMayHaveBeenSent: false } };
      }
      state = { plc_id: plcId, revision: `revision-${++revision}`, binding_count: 2, profile: params.profile };
      return { ok: true, value: { plc_id: plcId, revision: state.revision, changed: true } };
    }
    assert.equal(method, 'plc.delete_profile');
    assert.deepEqual(params, { plc_id: plcId, revision: state.revision });
    assert.equal(state.binding_count, 0);
    state = null;
    return { ok: true, value: { deleted: true } };
  });
  await withMountedPage(plcHardwarePage(true), backend, async (document, window, root) => {
    const panel = document.querySelector('.plc-settings');
    const dialog = () => document.querySelector('.plc-profile-modal');
    const modalButton = label => audioImportButton(dialog(), label);
    const panelButton = label => audioImportButton(panel, label);
    const setField = (label, value) => changeImportedField(window, [...dialog().querySelectorAll('label')].find(item => item.textContent.trim() === label).querySelector('input'), value);
    assert.equal(panelButton('新增 PLC').disabled, true);
    assert.equal(panelButton('刷新 PLC 列表').disabled, true);
    assert.deepEqual(calls, []);
    await React.act(async () => root.render(plcHardwarePage()));
    await React.act(async () => panelButton('新增 PLC').click());
    await React.act(async () => modalButton('取消').click());
    assert.deepEqual(calls, [['plc.profiles', {}]]);
    await React.act(async () => panelButton('新增 PLC').click());
    assert.equal(modalButton('保存 PLC').disabled, true);
    await setField('工位名称', '声学工位');
    await setField('PLC 地址', '192.0.2.70');
    await setField('启动位地址', '1.8');
    assert.equal(modalButton('保存 PLC').disabled, true);
    assert.match(dialog().textContent, /启动位地址无效/);
    await setField('启动位地址', '1.0');
    await setField('完成位地址', '1.1');
    await setField('SN 地址', '20.0');
    const save = modalButton('保存 PLC');
    await React.act(async () => { save.click(); save.click(); });
    assert.deepEqual(calls.filter(([method]) => method === 'plc.save_profile'), [['plc.save_profile', { plc_id: null, revision: null, profile: {
      name: '声学工位', ip: '192.0.2.70', rack: 0, slot: 1, db_number: 1, poll_interval_ms: 200, reconnect_interval_ms: 3000,
      offsets: { start_signal_offset: '1.0', res_finish_signal_offset: '1.1', sn_code_offset: '20.0' },
    } }]]);
    assert.equal(dialog(), null);
    assert.equal(panel.querySelector('select').value, plcId);
    await React.act(async () => panelButton('编辑 PLC').click());
    assert.deepEqual(calls.at(-1), ['plc.profile_status', { plc_id: plcId }]);
    await setField('SN 地址', '');
    stale = true;
    await React.act(async () => modalButton('保存 PLC').click());
    assert.equal(calls.at(-1)[1].profile.offsets.sn_code_offset, null);
    assert.match(dialog().textContent, /PLC 设置已变化/);
    assert.equal(modalButton('保存 PLC').disabled, true);
    await React.act(async () => modalButton('重新读取 PLC 设置').click());
    assert.equal(dialog().querySelector('input').value, '异步更新');
    await setField('工位名称', '最终工位');
    await React.act(async () => modalButton('保存 PLC').click());
    const [, latest] = calls.filter(([method]) => method === 'plc.save_profile').at(-1);
    assert.equal(latest.plc_id, plcId);
    assert.equal(latest.revision, 'revision-2');
    assert.equal(latest.profile.offsets.res_loudness_offset, '180.0');

    await React.act(async () => panelButton('删除 PLC').click());
    assert.match(dialog().textContent, /已绑定 2 个检测配置，请先解除绑定/);
    assert.equal(modalButton('确认删除 PLC').disabled, true);
    await React.act(async () => modalButton('取消').click());
    assert.equal(calls.some(([method]) => method === 'plc.delete_profile'), false);
    state = { ...state, binding_count: 0 };
    const beforeLock = calls.length;
    await React.act(async () => root.render(plcHardwarePage(true)));
    assert.equal(panelButton('新增 PLC').disabled, true);
    assert.equal(panelButton('删除 PLC').disabled, true);
    assert.equal(panelButton('刷新 PLC 列表').disabled, true);
    assert.equal(panel.querySelector('select').value, plcId);
    assert.equal(panel.querySelector('select').disabled, true);
    assert.equal(calls.length, beforeLock);
    await React.act(async () => root.render(plcHardwarePage()));
    assert.deepEqual(calls.slice(beforeLock), [['plc.profiles', {}]]);
    await React.act(async () => panelButton('删除 PLC').click());
    assert.match(dialog().textContent, /最终工位/);
    await React.act(async () => modalButton('确认删除 PLC').click());
    assert.equal(dialog(), null);
    assert.match(panel.textContent, /PLC 工位已删除/);
    assert.equal(panelButton('删除 PLC').disabled, true);
  });
});

test('uncertain PLC writes only allow read-back of the list or the exact edited station', async () => {
  const plcId = '8';
  const calls = [];
  let state = null;
  let revision = 0;
  const backend = plcSettingsBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'plc.profiles') return { ok: true, value: plcProfileSummary(state) };
    if (method === 'plc.profile_status') {
      assert.deepEqual(params, { plc_id: plcId });
      return { ok: true, value: state };
    }
    assert.equal(method, 'plc.save_profile');
    state = { plc_id: plcId, revision: `revision-${++revision}`, binding_count: 0, profile: params.profile };
    return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '写入确认丢失', requestMayHaveBeenSent: false } };
  });
  await withMountedPage(plcHardwarePage(), backend, async (document, window, root) => {
    const panel = document.querySelector('.plc-settings');
    const dialog = () => document.querySelector('.plc-profile-modal');
    const button = label => audioImportButton(dialog(), label);
    const click = label => React.act(async () => button(label).click());
    await React.act(async () => audioImportButton(panel, '新增 PLC').click());
    const [name, ip] = dialog().querySelectorAll('input');
    await changeImportedField(window, name, '未确认工位');
    await changeImportedField(window, ip, '192.0.2.80');
    await click('保存 PLC');
    assert.match(dialog().textContent, /PLC 保存结果待核对/);
    assert.equal(button('保存 PLC').disabled, true);
    await click('核对 PLC 设置');
    assert.deepEqual(calls.at(-1), ['plc.profiles', {}]);
    assert.equal(button('保存 PLC').disabled, true);
    await click('取消');
    assert.equal(panel.querySelector('select').value, plcId);
    await React.act(async () => audioImportButton(panel, '编辑 PLC').click());
    await changeImportedField(window, dialog().querySelector('input'), '保存的新名称');
    await click('保存 PLC');
    const beforeLock = calls.length;
    await React.act(async () => root.render(plcHardwarePage(true)));
    assert.equal(button('核对 PLC 设置').disabled, true);
    assert.equal(calls.length, beforeLock);
    await React.act(async () => root.render(plcHardwarePage()));
    assert.deepEqual(calls.slice(beforeLock), [['plc.profiles', {}]]);
    assert.equal(button('保存 PLC').disabled, true);
    await click('核对 PLC 设置');
    assert.deepEqual(calls.at(-1), ['plc.profile_status', { plc_id: plcId }]);
    assert.equal(dialog().querySelector('input').value, '保存的新名称');
    assert.equal(button('保存 PLC').disabled, true);
    assert.equal(calls.filter(([method]) => method === 'plc.save_profile').length, 2);
  });
});

test('PLC startup preference saves exact changes and leaves an unsupported legacy profile editable', async () => {
  const plcId = '9007199254740993';
  const writes = [];
  let state = null;
  const backend = plcSettingsBackend(async (method, params) => {
    if (method === 'plc.profiles') return { ok: true, value: { ...plcProfileSummary(state), startup_supported: true } };
    if (method === 'plc.profile_status') {
      assert.deepEqual(params, { plc_id: plcId });
      return { ok: true, value: state };
    }
    if (method === 'plc.link_status') return { ok: true, value: { links: [], detail: null } };
    assert.equal(method, 'plc.save_profile');
    writes.push(params);
    const revision = `revision-${writes.length}`;
    state = { plc_id: plcId, revision, binding_count: 0, profile: { ...state?.profile, ...params.profile } };
    return { ok: true, value: { plc_id: plcId, revision, changed: true } };
  });
  await withMountedPage(plcHardwarePage(false, '工程师', true), backend, async (document, window) => {
    const panel = document.querySelector('.plc-settings');
    const dialog = () => document.querySelector('.plc-profile-modal');
    const checkbox = () => dialog().querySelector('input[type=checkbox]');
    const click = (container, name) => React.act(async () => audioImportButton(container, name).click());
    await click(panel, '新增 PLC');
    assert.equal(checkbox().checked, false);
    assert.equal(checkbox().closest('label').textContent.trim(), '开机连接');
    assert.match(dialog().textContent, /下次登录时采用此设置/);
    const [name, ip] = dialog().querySelectorAll('input');
    await changeImportedField(window, name, '开机工位');
    await changeImportedField(window, ip, '127.0.0.1:1102');
    await React.act(async () => checkbox().click());
    await click(dialog(), '保存 PLC');
    assert.equal(writes[0].revision, null);
    assert.equal(writes[0].profile.connect_on_startup, true);
    assert.equal(panel.querySelector('select').value, plcId);

    await click(panel, '编辑 PLC');
    assert.equal(checkbox().checked, true);
    await React.act(async () => checkbox().click());
    await click(dialog(), '保存 PLC');
    assert.equal(writes[1].revision, 'revision-1');
    assert.equal(writes[1].profile.connect_on_startup, false);

    state.profile.connect_on_startup = null;
    await click(panel, '编辑 PLC');
    assert.equal(checkbox(), null);
    assert.match(dialog().textContent, /不支持保存开机连接设置/);
    await changeImportedField(window, dialog().querySelector('input'), '旧库工位');
    await click(dialog(), '保存 PLC');
    assert.equal(writes[2].revision, 'revision-2');
    assert.equal(Object.hasOwn(writes[2].profile, 'connect_on_startup'), false);
  });
});

test('PLC startup preference is unavailable when creating the first station in a schema without that field', async () => {
  const writes = [];
  let state = null;
  const backend = plcSettingsBackend(async (method, params) => {
    if (method === 'plc.profiles') return { ok: true, value: { ...plcProfileSummary(state), startup_supported: false } };
    if (method === 'plc.link_status') return { ok: true, value: { links: [], detail: null } };
    assert.equal(method, 'plc.save_profile');
    writes.push(params);
    state = { plc_id: '9', revision: 'revision-1', profile: params.profile };
    return { ok: true, value: { plc_id: state.plc_id, revision: state.revision, changed: true } };
  });
  await withMountedPage(plcHardwarePage(false, '工程师', true), backend, async (document, window) => {
    const panel = document.querySelector('.plc-settings');
    await React.act(async () => audioImportButton(panel, '新增 PLC').click());
    const dialog = document.querySelector('.plc-profile-modal');
    assert.equal(dialog.querySelector('input[type=checkbox]'), null);
    assert.match(dialog.textContent, /不支持保存开机连接设置/);
    const [name, ip] = dialog.querySelectorAll('input');
    await changeImportedField(window, name, '旧库新工位');
    await changeImportedField(window, ip, '127.0.0.1:1102');
    await React.act(async () => audioImportButton(dialog, '保存 PLC').click());
    assert.equal(writes.length, 1);
    assert.equal(writes[0].plc_id, null);
    assert.equal(Object.hasOwn(writes[0].profile, 'connect_on_startup'), false);
    assert.equal(panel.querySelector('select').value, '9');
    assert.equal(audioImportButton(panel, '连接 PLC').disabled, false);
  });
});

test('PLC link controls read back an uncertain write, follow reconnects and scope commands to the selected station', async () => {
  const firstId = '9007199254740993';
  const secondId = '8';
  const profile = { name: '声学工位', ip: '127.0.0.1:1102', rack: 0, slot: 1, db_number: 1,
    poll_interval_ms: 200, reconnect_interval_ms: 3000, offsets: {}, connect_on_startup: false };
  const calls = [];
  let revision = 'revision-connect';
  let links = [];
  let finishProfile = null;
  const snapshot = () => ({ ok: true, value: { links, detail: null } });
  const backend = plcSettingsBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'plc.profiles') return { ok: true, value: { profiles: [
      { plc_id: firstId, name: '声学工位', ip: profile.ip }, { plc_id: secondId, name: '备用工位', ip: profile.ip },
    ] } };
    if (method === 'plc.link_status') return snapshot();
    if (method === 'plc.profile_status') {
      assert.deepEqual(params, { plc_id: firstId });
      const reply = { ok: true, value: { plc_id: firstId, revision, binding_count: 0, profile } };
      if (revision !== 'revision-pending') return reply;
      return new Promise(resolve => { finishProfile = () => resolve(reply); });
    }
    assert.equal(method, 'plc.set_link');
    if (params.connected) {
      links = [{ plc_id: firstId, phase: 'connected', detail: null }];
      return { ok: false, error: { code: 'TIMEOUT', message: '回执丢失', requestMayHaveBeenSent: true } };
    }
    links = [];
    return snapshot();
  });
  await withMountedPage(plcHardwarePage(false, '工程师', true), backend, async (document, window, root) => {
    const panel = document.querySelector('.plc-settings');
    const status = () => panel.querySelector('[aria-label="PLC 连接状态"]').textContent;
    const button = name => audioImportButton(panel, name);
    const click = name => React.act(async () => button(name).click());
    assert.equal(status(), '未连接');
    assert.deepEqual(calls, [['plc.profiles', {}], ['plc.link_status', {}]]);
    const connect = button('连接 PLC');
    await React.act(async () => { connect.click(); connect.click(); });
    assert.deepEqual(calls.slice(2), [
      ['plc.profile_status', { plc_id: firstId }],
      ['plc.set_link', { plc_id: firstId, revision: 'revision-connect', connected: true }],
      ['plc.link_status', {}],
    ]);
    assert.equal(status(), '已连接');
    assert.match(panel.textContent, /已核对 PLC 连接状态/);
    assert.equal(button('连接 PLC').disabled, true);
    assert.equal(button('断开 PLC').disabled, false);

    links = [{ plc_id: firstId, phase: 'connecting', detail: '远端已断开' }];
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 1050)));
    assert.equal(status(), '正在连接或重连 · 远端已断开');
    revision = 'revision-disconnect';
    await click('断开 PLC');
    assert.deepEqual(calls.at(-1), ['plc.set_link', { plc_id: firstId, revision, connected: false }]);
    assert.equal(status(), '未连接');

    revision = 'revision-pending';
    await click('连接 PLC');
    assert.ok(finishProfile);
    links = [{ plc_id: secondId, phase: 'factory', detail: null }];
    await changeImportedField(window, panel.querySelector('select'), secondId);
    await React.act(async () => finishProfile());
    assert.equal(calls.filter(([method]) => method === 'plc.set_link').length, 2);
    assert.equal(status(), '由测试页监听');
    assert.equal(button('连接 PLC').disabled, true);
    assert.equal(button('断开 PLC').disabled, true);
    const beforeLock = calls.length;
    await React.act(async () => root.render(plcHardwarePage(true, '工程师', true)));
    assert.equal(status(), '由测试页监听');
    assert.equal(button('核对 PLC 连接').disabled, true);
    assert.equal(calls.length, beforeLock);
  });
});

test('process PLC checks an uncertain save and observes an exact pending read while production is armed', async () => {
  const offsets = Object.fromEntries([
    'load_cw_scan_offset', 'load_cw_load_offset', 'load_pause_offset', 'load_ccw_scan_offset', 'load_ccw_load_offset',
    'load_to_noload_waiting_time_offset', 'switch_sound_cw_1_offset', 'switch_sound_ccw_1_offset',
    'switch_sound_cw_2_offset', 'switch_sound_ccw_2_offset', 'noload_cw_offset', 'noload_pause_offset', 'noload_ccw_offset',
  ].map(key => [key, '']));
  let saved = { revision: 'original', settings: { process_ip: '127.0.0.1:1102', process_db_number: '1', process_reconnect_interval_ms: '2000', offsets } };
  const calls = [];
  let key;
  let replyRead;
  const backend = plcSettingsBackend(async (method, params) => {
    calls.push(method);
    if (method === 'plc.process_settings') return { ok: true, value: saved };
    if (method === 'plc.process_save') {
      assert.deepEqual(params, { revision: 'original', settings: { offsets: { load_pause_offset: '12.0' } } });
      saved = { revision: 'saved', settings: { ...saved.settings, offsets: { ...offsets, load_pause_offset: '12.0' } } };
      return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '回执丢失', requestMayHaveBeenSent: false } };
    }
    if (method === 'plc.process_read_start') {
      assert.equal(params.revision, 'saved');
      assert.match(params.request_id, /^[0-9a-f]{32}$/);
      key = params;
      return { ok: true, value: { ...params, phase: 'reading' } };
    }
    assert.equal(method, 'plc.process_read_status');
    assert.deepEqual(params, key);
    return new Promise(resolve => { replyRead = resolve; });
  });
  const page = (revision, factoryLocked = false, role = '工程师') => React.createElement(pages.DevicesPage, {
    status: { recording: { phase: 'idle' }, capabilities: { process_plc: true } }, role, factoryLocked,
    processPlc: { link: { phase: 'connected', detail: null, requested: true, revision }, refresh() {} },
  });
  await withMountedPage(page('original', false, '操作员'), backend, async (document, window, root) => {
    const open = () => document.querySelector('[data-testid="process-plc-open"]');
    const dialog = () => document.querySelector('[role="dialog"][aria-labelledby="process-plc-title"]');
    const button = name => audioImportButton(dialog(), name);
    const click = name => React.act(async () => button(name).click());
    assert.equal(open(), null);
    assert.deepEqual(calls, []);
    await React.act(async () => root.render(page('original')));
    await React.act(async () => open().click());
    assert.equal(dialog().querySelectorAll('input').length, 16);
    await changeImportedField(window, dialog().querySelector('input[name="load_pause_offset"]'), '12.0');
    assert.equal(button('读取当前数据').disabled, true);
    await click('保存工艺 PLC');
    assert.match(dialog().querySelector('[role="alert"]').textContent, /保存结果待核对/);
    assert.equal(button('保存工艺 PLC').disabled, true);
    assert.deepEqual(calls, ['plc.process_settings', 'plc.process_save']);
    await click('核对已保存设置');
    assert.equal(dialog().querySelector('input[name="load_pause_offset"]').value, '12.0');
    assert.equal(button('读取当前数据').disabled, true);
    await React.act(async () => root.render(page('saved')));
    await click('读取当前数据');
    assert.ok(replyRead);
    await React.act(async () => root.render(page('saved', true)));
    assert.equal(dialog().querySelector('[aria-label="工艺 PLC 连接状态"]').textContent, '已连接');
    assert.equal(button('读取当前数据').disabled, true);
    assert.equal(button('断开工艺 PLC').disabled, true);
    await React.act(async () => replyRead({ ok: true, value: { ...key, phase: 'complete', values: { load_pause_offset: 0 }, detail: null } }));
    assert.equal(dialog().querySelector('[data-testid="process-plc-values"] [data-field="load_pause_offset"] td').textContent, '0');
    assert.deepEqual(calls, ['plc.process_settings', 'plc.process_save', 'plc.process_settings', 'plc.process_read_start', 'plc.process_read_status']);
  });
});

test('hardware page never scans or modifies devices during active recording', async () => {
  const calls = [];
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'running' } } }), async method => {
    calls.push(method);
    if (method === 'devices.list') return [];
    throw new Error(`unexpected method ${method}`);
  }, async document => {
    const refresh = [...document.querySelectorAll('button')].find(button => button.textContent === '刷新系统设备');
    assert.equal(refresh.disabled, true);
    assert.match(document.body.textContent, /录音期间暂不扫描或修改设备/);
    assert.deepEqual(calls, ['devices.list']);
  });
});

test('hardware page blocks scanning when capture status is unknown', async () => {
  const calls = [];
  await withMountedPage(React.createElement(pages.DevicesPage, { status: null }), async method => {
    calls.push(method);
    if (method === 'devices.list') return [];
    throw new Error(`unexpected method ${method}`);
  }, async document => {
    assert.equal([...document.querySelectorAll('button')].find(button => button.textContent === '刷新系统设备').disabled, true);
    assert.match(document.body.textContent, /无法确认录音状态/);
    assert.deepEqual(calls, ['devices.list']);
  });
});

test('hardware channel and manual calibration updates use selected physical indices', async () => {
  const calls = [];
  let calibration = { In1: { is_selected: 1, deviation_value: '0.5', binding_index: 0, extra: 'preserve' }, In2: { is_selected: 1, deviation_value: '0', binding_index: 1 } };
  const row = { hardware_id: 7, alias: '声卡', name: 'Card', hostapi: 'ASIO', samplerate: 48000, channel_count: 2, mic_cal: JSON.stringify(calibration) };
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'unavailable' } } }), async (method, params) => {
    calls.push([method, params]);
    if (method === 'devices.list') return [row];
    if (method === 'devices.set_channel_enabled') { calibration = { ...calibration, In1: { ...calibration.In1, is_selected: params.enabled ? 1 : 0 } }; return { hardware_id: 7, mic_cal: calibration }; }
    if (method === 'devices.set_calibration') { calibration = { ...calibration, In2: { ...calibration.In2, deviation_value: params.deviation } }; return { hardware_id: 7, mic_cal: calibration }; }
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await React.act(async () => { document.querySelector('input[aria-label="选择 声卡"]').click(); });
    const checkbox = document.querySelector('.hardware-channels input');
    assert.equal(checkbox.checked, true);
    await React.act(async () => { checkbox.click(); });
    assert.deepEqual(calls.find(call => call[0] === 'devices.set_channel_enabled')[1], { hardware_id: 7, channel_index: 0, enabled: false });
    assert.equal(checkbox.checked, false);
    assert.equal(calibration.In1.extra, 'preserve');
    const channel = document.querySelector('.manual-calibration select');
    await React.act(async () => { channel.value = '1'; channel.dispatchEvent(new window.Event('change', { bubbles: true })); });
    const deviation = document.querySelector('.manual-calibration input');
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    await React.act(async () => { setter.call(deviation, '-1.25'); deviation.dispatchEvent(new window.Event('input', { bubbles: true })); });
    const save = [...document.querySelectorAll('.manual-calibration button')].find(button => button.textContent === '保存');
    await React.act(async () => { save.click(); });
    assert.deepEqual(calls.find(call => call[0] === 'devices.set_calibration')[1], { hardware_id: 7, channel_index: 1, deviation: '-1.25' });
    assert.match(document.body.textContent, /通道校准值已保存/);
  });
});

function recordedCalibrationPage(resourcesBusy = false, onCalibrationSettled) {
  return React.createElement(pages.DevicesPage, { role: '工程师', onCalibrationSettled, status: {
    capabilities: { recorded_calibration: true, plc_settings: true },
    recording: { phase: 'idle', resources_busy: resourcesBusy },
  } });
}

function calibrationSnapshot(phase, identity = {}, fields = {}) {
  return { phase, job_id: null, hardware_id: null, channel_index: null, reference_db: null,
    captured_frames: 0, target_frames: 0, deviation_pa_per_v: null, rms: null, error: null, ...identity, ...fields };
}

test('recorded calibration locks hardware and verifies an exact start and save when their replies are lost', async () => {
  const hardwareId = 9_007_199_254_740_991;
  const calls = [];
  let snapshot = calibrationSnapshot('idle');
  let micCal = { In1: { is_selected: 1, deviation_value: '0.5', binding_index: 0, extra: 'preserve' },
    In2: { is_selected: 1, deviation_value: '1', binding_index: 1 } };
  let saveTimeout = true;
  let identity;
  const backend = async (method, params) => {
    calls.push([method, params]);
    assert.equal(method, 'devices.list');
    return [{ hardware_id: hardwareId, alias: '参考工位', name: 'Card', hostapi: 'ASIO', samplerate: 48000,
      channel_count: 2, mic_cal: JSON.stringify(micCal) }];
  };
  backend.invokePlcSettings = async (method, params) => {
    calls.push([method, params]);
    assert.equal(method, 'plc.profiles');
    return { ok: true, value: { profiles: [], startup_supported: true } };
  };
  backend.invokeCalibration = async (method, params) => {
    calls.push([method, params]);
    if (method === 'devices.calibration_status') {
      assert.deepEqual(params, identity ? { job_id: identity.job_id } : {});
      return { ok: true, value: snapshot };
    }
    if (method === 'devices.calibration_start') {
      assert.match(params.job_id, /^[a-f0-9]{32}$/);
      assert.deepEqual(params, { job_id: params.job_id, hardware_id: hardwareId, channel_index: 1, reference_db: 114 });
      identity = { ...params };
      snapshot = calibrationSnapshot('recording', identity, { captured_frames: 24_000, target_frames: 240_000 });
      return { ok: false, error: { code: 'TIMEOUT', message: '启动回执丢失', requestMayHaveBeenSent: true } };
    }
    assert.equal(method, 'devices.calibration_apply');
    assert.deepEqual(params, { job_id: identity.job_id });
    if (saveTimeout) {
      saveTimeout = false;
      return { ok: false, error: { code: 'TIMEOUT', message: '保存回执丢失', requestMayHaveBeenSent: true } };
    }
    micCal = { ...micCal, In2: { ...micCal.In2, deviation_value: snapshot.deviation_pa_per_v } };
    snapshot = { ...snapshot, phase: 'saved' };
    return { ok: false, error: { code: 'TIMEOUT', message: '保存回执丢失', requestMayHaveBeenSent: true } };
  };
  await withMountedPage(recordedCalibrationPage(), backend, async (document, window, root) => {
    const panel = document.querySelector('.recorded-calibration');
    const status = () => panel.querySelector('[aria-label="录音校准状态"]').textContent;
    const button = name => audioImportButton(panel, name);
    const manual = () => document.querySelector('.manual-calibration');
    assert.equal(button('录音校准').disabled, true);
    await React.act(async () => document.querySelector('input[aria-label="选择 参考工位"]').click());
    await changeImportedField(window, manual().querySelector('select'), '1');
    await changeImportedField(window, panel.querySelector('select'), '114');
    const start = button('录音校准');
    await React.act(async () => { start.click(); start.click(); });
    assert.equal(calls.filter(([method]) => method === 'devices.calibration_start').length, 1);
    assert.deepEqual(calls.at(-1), ['devices.calibration_status', { job_id: identity.job_id }]);
    assert.equal(status(), '正在录音校准');
    assert.match(panel.textContent, /参考工位 · In2 · 114 dB/);
    assert.equal(panel.querySelector('progress[aria-label="录音校准进度"]').value, 24_000);
    assert.equal(audioImportButton(document, '刷新系统设备').disabled, true);
    assert.equal(audioImportButton(document, '新增 PLC').disabled, true);
    assert.equal(audioImportButton(manual(), '保存').disabled, true);

    await React.act(async () => root.render(recordedCalibrationPage(true)));
    assert.equal(button('取消录音校准').disabled, false);
    snapshot = calibrationSnapshot('measured', identity, { captured_frames: 240_000, target_frames: 240_000,
      deviation_pa_per_v: '2.5', rms: 4 });
    await React.act(async () => button('核对录音校准').click());
    assert.equal(status(), '校准测量完成');
    assert.match(panel.textContent, /2\.5 Pa\/V/);
    assert.equal(button('保存实测校准值').disabled, true);
    await React.act(async () => root.render(recordedCalibrationPage()));

    await changeImportedField(window, manual().querySelector('select'), '0');
    assert.equal(button('保存实测校准值').disabled, true);
    assert.equal(manual().querySelector('input').value, '0.5');
    await changeImportedField(window, manual().querySelector('select'), '1');
    const save = button('保存实测校准值');
    await React.act(async () => { save.click(); save.click(); });
    assert.equal(calls.filter(([method]) => method === 'devices.calibration_apply').length, 1);
    assert.match(panel.textContent, /已核对，实测校准值尚未保存/);
    assert.equal(manual().querySelector('input').value, '1');
    await React.act(async () => save.click());
    assert.equal(calls.filter(([method]) => method === 'devices.calibration_apply').length, 2);
    assert.equal(status(), '实测校准值已保存');
    assert.equal(manual().querySelector('input').value, '2.5');
    assert.equal(micCal.In1.extra, 'preserve');
    assert.equal(calls.filter(([method]) => method === 'devices.list').length, 3);
  });
});

test('recorded calibration resumes and cancels a live exact job even when the hardware list is busy', async () => {
  const identity = { job_id: 'b'.repeat(32), hardware_id: 7, channel_index: 1, reference_db: 114 };
  const progress = { captured_frames: 24000, target_frames: 240000 };
  const calls = [];
  let phase = 'recording';
  let oldStatus;
  let holdStatus = false;
  let resourceRefreshes = 0;
  const onCalibrationSettled = () => { resourceRefreshes += 1; };
  const backend = async method => {
    calls.push([method, {}]);
    assert.equal(method, 'devices.list');
    if (phase !== 'cancelled') throw new Error('声卡资源正忙');
    return [{ hardware_id: 7, alias: '恢复设备', name: 'Card', hostapi: 'ASIO', samplerate: 48000, channel_count: 2 }];
  };
  backend.invokeCalibration = async (method, params) => {
    calls.push([method, params]);
    if (method === 'devices.calibration_status') {
      if (params.job_id) assert.deepEqual(params, { job_id: identity.job_id });
      if (holdStatus) {
        holdStatus = false;
        return new Promise(resolve => { oldStatus = resolve; });
      }
      return { ok: true, value: calibrationSnapshot(phase, identity, progress) };
    }
    assert.equal(method, 'devices.calibration_cancel');
    assert.deepEqual(params, { job_id: identity.job_id });
    phase = 'closing';
    return { ok: true, value: calibrationSnapshot(phase, identity, progress) };
  };
  await withMountedPage(recordedCalibrationPage(true, onCalibrationSettled), backend, async (document, _window, root) => {
    const panel = () => document.querySelector('.recorded-calibration');
    const button = name => audioImportButton(panel(), name);
    const click = name => React.act(async () => button(name).click());
    const status = () => panel().querySelector('[aria-label="录音校准状态"]').textContent;
    assert.match(document.body.textContent, /读取受管设备失败/);
    assert.match(panel().textContent, /设备 ID 7 · In2 · 114 dB/);
    assert.equal(status(), '正在录音校准');
    holdStatus = true;
    await click('核对录音校准');
    assert.ok(oldStatus);
    await React.act(async () => root.render(null));
    await React.act(async () => root.render(recordedCalibrationPage(true, onCalibrationSettled)));
    await React.act(async () => oldStatus({ ok: true, value: calibrationSnapshot('cancelled', identity, progress) }));
    assert.equal(status(), '正在录音校准');
    assert.equal(calls.filter(([method, params]) => method === 'devices.calibration_status' && !params.job_id).length, 2);
    await click('取消录音校准');
    assert.deepEqual(calls.at(-1), ['devices.calibration_cancel', { job_id: identity.job_id }]);
    assert.equal(status(), '正在关闭校准录音');
    phase = 'cancelled';
    await click('核对录音校准');
    assert.equal(status(), '已取消录音校准');
    assert.equal(button('取消录音校准').disabled, true);
    assert.doesNotMatch(document.body.textContent, /读取受管设备失败/);
    assert.ok(document.querySelector('input[aria-label="选择 恢复设备"]'));
    assert.equal(calls.filter(([method]) => method === 'devices.list').length, 3);
    assert.equal(resourceRefreshes, 1);
  });
});

test('recorded calibration can discard an exact unsaved measurement and keeps the stored channel value', async () => {
  const identity = { job_id: 'c'.repeat(32), hardware_id: 7, channel_index: 0, reference_db: 94 };
  const progress = { captured_frames: 240000, target_frames: 240000 };
  const calls = [];
  const backend = async method => {
    assert.equal(method, 'devices.list');
    return [{ hardware_id: 7, alias: '校准声卡', name: 'Card', hostapi: 'ASIO', samplerate: 48000, channel_count: 1,
      mic_cal: { In1: { deviation_value: '3', binding_index: 0, is_selected: 1 } } }];
  };
  backend.invokeCalibration = async (method, params) => {
    calls.push([method, params]);
    if (method === 'devices.calibration_status') {
      return { ok: true, value: calibrationSnapshot('measured', identity, { ...progress, deviation_pa_per_v: '5', rms: 0.2 }) };
    }
    assert.equal(method, 'devices.calibration_cancel');
    assert.deepEqual(params, { job_id: identity.job_id });
    return { ok: true, value: calibrationSnapshot('cancelled', identity, progress) };
  };
  await withMountedPage(recordedCalibrationPage(), backend, async document => {
    await React.act(async () => document.querySelector('input[aria-label="选择 校准声卡"]').click());
    const panel = document.querySelector('.recorded-calibration');
    assert.match(panel.textContent, /5 Pa\/V/);
    assert.equal(document.querySelector('.manual-calibration input').value, '3');
    await React.act(async () => audioImportButton(panel, '放弃本次测量').click());
    assert.deepEqual(calls, [['devices.calibration_status', {}], ['devices.calibration_cancel', { job_id: identity.job_id }]]);
    assert.doesNotMatch(panel.textContent, /5 Pa\/V/);
    assert.equal(document.querySelector('.manual-calibration input').value, '3');
    assert.equal(audioImportButton(panel, '录音校准').disabled, false);
  });
});

test('malformed legacy calibration is displayed as an error and cannot be overwritten', async () => {
  const calls = [];
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'unavailable' } } }), async method => {
    calls.push(method);
    if (method === 'devices.list') return [{ hardware_id: 7, alias: '异常设备', name: 'Card', hostapi: 'ASIO', samplerate: 48000, channel_count: 2, mic_cal: '{bad' }];
    throw new Error(`unexpected method ${method}`);
  }, async document => {
    await React.act(async () => { document.querySelector('input[aria-label="选择 异常设备"]').click(); });
    assert.match(document.body.textContent, /校准数据无效，未作任何修改/);
    assert.equal(document.querySelectorAll('.hardware-channels input').length, 0);
    assert.deepEqual(calls, ['devices.list']);
  });
});

test('hardware deletion failure keeps the device and displays the reason', async () => {
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'unavailable' } } }), async method => {
    if (method === 'devices.list') return [{ hardware_id: 7, alias: '使用中设备', name: 'Card', hostapi: 'ASIO', samplerate: 48000, channel_count: 2, mic_cal: '{}' }];
    if (method === 'devices.delete') throw new Error('该输入设备仍被测试配置使用');
    throw new Error(`unexpected method ${method}`);
  }, async document => {
    await React.act(async () => { document.querySelector('input[aria-label="选择 使用中设备"]').click(); });
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '移除设备').click(); });
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '确认移除').click(); });
    assert.match(document.body.textContent, /该输入设备仍被测试配置使用/);
    assert.ok(document.querySelector('input[aria-label="选择 使用中设备"]'));
  });
});

function bindingFixture(host = 'Wasapi') {
  const calibration = { In1: { binding_index: 0, is_selected: 1, deviation_value: '0.5' }, In2: { binding_index: 1, is_selected: 0, deviation_value: '1.25' } };
  return {
    row: { hardware_id: 7, alias: '产线声卡', name: '声卡 A', hostapi: host === 'Asio' ? 'ASIO' : 'Windows WASAPI', samplerate: 48000, channel_count: 2, mic_cal: JSON.stringify(calibration) },
    device: { host, id: host === 'Asio' ? 'Driver A' : 'wasapi-device-id', name: '声卡 A', formats: [{ channels: 2, min_sample_rate: 44100, max_sample_rate: 48000, sample_format: 'F32' }] },
    snapshot: { hardware_id: 7, name: '声卡 A', hostapi: host === 'Asio' ? 'ASIO' : 'Windows WASAPI', sample_rate: 48000, channels: 2, mic_cal: calibration, revision: 'revision-1', bound: false, reason: '需要重新绑定', calibration_valid: true },
  };
}

async function prepareBinding(document, window, host = 'Wasapi') {
  const hostSelect = document.querySelector('.legacy-hardware-discovery select');
  if (host !== 'Wasapi') await React.act(async () => { hostSelect.value = host; hostSelect.dispatchEvent(new window.Event('change', { bubbles: true })); });
  await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '刷新系统设备').click(); });
  const device = document.querySelectorAll('.legacy-hardware-discovery select')[1];
  await React.act(async () => { device.value = host === 'Asio' ? 'Driver A' : 'wasapi-device-id'; device.dispatchEvent(new window.Event('change', { bubbles: true })); });
  await React.act(async () => { document.querySelector('input[aria-label="选择 产线声卡"]').click(); });
  await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '重新绑定').click(); });
}

test('rebinding requires an explicit confirmation of the exact calibration snapshot', async () => {
  const fixture = bindingFixture();
  const calls = [];
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } } }), async (method, params) => {
    calls.push([method, params]);
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [fixture.device];
    if (method === 'devices.binding_status') return fixture.snapshot;
    if (method === 'devices.bind') return { hardware_id: 7, bound: true };
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await prepareBinding(document, window);
    const dialog = document.querySelector('[role=dialog]');
    assert.match(dialog.textContent, /声卡 A/);
    assert.match(dialog.textContent, /48000 Hz；通道数：2/);
    assert.match(dialog.textContent, /In1/);
    assert.match(dialog.textContent, /0\.5/);
    assert.match(dialog.textContent, /1\.25/);
    const confirm = [...dialog.querySelectorAll('button')].find(button => button.textContent === '确认绑定');
    assert.equal(confirm.disabled, true);
    assert.equal(calls.some(call => call[0] === 'devices.bind'), false);
    await React.act(async () => { dialog.querySelector('input[type=checkbox]').click(); });
    assert.equal(confirm.disabled, false);
    await React.act(async () => { confirm.click(); });
    assert.deepEqual(calls.find(call => call[0] === 'devices.bind')[1], { hardware_id: 7, host: 'Wasapi', device_id: 'wasapi-device-id', confirm_calibration: true, revision: 'revision-1' });
  });
});

test('binding conflict discards the confirmation and requires a fresh snapshot', async () => {
  const fixture = bindingFixture();
  let reads = 0;
  let writes = 0;
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } } }), async (method) => {
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [fixture.device];
    if (method === 'devices.binding_status') { reads += 1; return { ...fixture.snapshot, revision: `revision-${reads}` }; }
    if (method === 'devices.bind') { writes += 1; throw new Error('校准已变更'); }
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await prepareBinding(document, window);
    let dialog = document.querySelector('[role=dialog]');
    await React.act(async () => { dialog.querySelector('input[type=checkbox]').click(); });
    await React.act(async () => { [...dialog.querySelectorAll('button')].find(button => button.textContent === '确认绑定').click(); });
    assert.match(dialog.textContent, /请重新读取校准快照后确认/);
    assert.equal(dialog.querySelector('input[type=checkbox]'), null);
    assert.equal([...dialog.querySelectorAll('button')].find(button => button.textContent === '确认绑定').disabled, true);
    await React.act(async () => { [...dialog.querySelectorAll('button')].find(button => button.textContent === '重新读取校准快照').click(); });
    dialog = document.querySelector('[role=dialog]');
    assert.equal(reads, 2);
    assert.equal(writes, 1);
    assert.equal(dialog.querySelector('input[type=checkbox]').checked, false);
    assert.equal([...dialog.querySelectorAll('button')].find(button => button.textContent === '确认绑定').disabled, true);
  });
});

test('status changes invalidate a binding confirmation before it can be submitted', async () => {
  const fixture = bindingFixture();
  const calls = [];
  const dialogStates = [];
  const onBindingDialogChange = open => dialogStates.push(open);
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } }, onBindingDialogChange }), async method => {
    calls.push(method);
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [fixture.device];
    if (method === 'devices.binding_status') return fixture.snapshot;
    throw new Error(`unexpected method ${method}`);
  }, async (document, window, root) => {
    await prepareBinding(document, window);
    assert.equal(dialogStates.at(-1), true);
    await React.act(async () => { document.querySelector('[role=dialog] input[type=checkbox]').click(); });
    await React.act(async () => { root.render(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'running' } }, onBindingDialogChange })); });
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.equal(dialogStates.at(-1), false);
    assert.match(document.body.textContent, /请重新读取校准快照后确认/);
    assert.equal(calls.includes('devices.bind'), false);
  });
});

test('ASIO binding warns that the driver ID does not identify a physical device', async () => {
  const fixture = bindingFixture('Asio');
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } } }), async method => {
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [fixture.device];
    if (method === 'devices.binding_status') return fixture.snapshot;
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await prepareBinding(document, window, 'Asio');
    assert.match(document.querySelector('[role=dialog]').textContent, /不能唯一识别物理声卡/);
  });
});

test('invalid calibration snapshot cannot be confirmed', async () => {
  const fixture = bindingFixture();
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } } }), async method => {
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [fixture.device];
    if (method === 'devices.binding_status') return { ...fixture.snapshot, calibration_valid: false, calibration_error: '通道映射重复' };
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await prepareBinding(document, window);
    const dialog = document.querySelector('[role=dialog]');
    assert.match(dialog.textContent, /通道映射重复/);
    assert.equal(dialog.querySelector('input[type=checkbox]').disabled, true);
    assert.equal([...dialog.querySelectorAll('button')].find(button => button.textContent === '确认绑定').disabled, true);
  });
});

test('mismatched discovered hardware cannot be confirmed', async () => {
  const fixture = bindingFixture();
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } } }), async method => {
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [{ ...fixture.device, name: '另一台设备' }];
    if (method === 'devices.binding_status') return fixture.snapshot;
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await prepareBinding(document, window);
    const dialog = document.querySelector('[role=dialog]');
    assert.match(dialog.textContent, /所选系统设备与已保存的名称、驱动、采样率或通道数不匹配/);
    assert.equal(dialog.querySelector('input[type=checkbox]').disabled, true);
    assert.equal([...dialog.querySelectorAll('button')].find(button => button.textContent === '确认绑定').disabled, true);
  });
});

test('boolean legacy channel states are displayed correctly before confirmation', async () => {
  const fixture = bindingFixture();
  const calibration = { In1: { ...fixture.snapshot.mic_cal.In1, is_selected: true }, In2: { ...fixture.snapshot.mic_cal.In2, is_selected: false } };
  fixture.row.mic_cal = JSON.stringify(calibration);
  fixture.snapshot.mic_cal = calibration;
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } } }), async method => {
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [fixture.device];
    if (method === 'devices.binding_status') return fixture.snapshot;
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await prepareBinding(document, window);
    const tableRows = [...document.querySelectorAll('.binding-table tbody tr')];
    assert.equal(tableRows[0].children[2].textContent, '启用');
    assert.equal(tableRows[1].children[2].textContent, '停用');
    assert.equal(document.querySelector('[role=dialog] input[type=checkbox]').disabled, false);
    const channelChecks = [...document.querySelectorAll('.hardware-channels input')];
    assert.deepEqual(channelChecks.map(input => input.checked), [true, false]);
  });
});

test('a late binding snapshot is discarded when capture state changes', async () => {
  const fixture = bindingFixture();
  let resolveSnapshot;
  const calls = [];
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } } }), async method => {
    calls.push(method);
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [fixture.device];
    if (method === 'devices.binding_status') return new Promise(resolve => { resolveSnapshot = resolve; });
    throw new Error(`unexpected method ${method}`);
  }, async (document, window, root) => {
    await prepareBinding(document, window);
    assert.ok(document.querySelector('[role=dialog]'));
    await React.act(async () => { root.render(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'running' } } })); });
    await React.act(async () => { resolveSnapshot(fixture.snapshot); });
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.equal(calls.includes('devices.bind'), false);
  });
});

test('duplicate system IDs are visible but cannot be selected for binding', async () => {
  const fixture = bindingFixture();
  await withMountedPage(React.createElement(pages.DevicesPage, { status: { recording: { phase: 'idle' } } }), async method => {
    if (method === 'devices.list') return [fixture.row];
    if (method === 'devices.enumerate') return [fixture.device, { ...fixture.device, name: '另一个同 ID 设备' }];
    throw new Error(`unexpected method ${method}`);
  }, async document => {
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '刷新系统设备').click(); });
    const choices = [...document.querySelectorAll('.legacy-hardware-discovery select')[1].options].filter(option => option.value === fixture.device.id);
    assert.equal(choices.length, 2);
    assert.ok(choices.every(option => option.disabled));
    assert.match(choices[0].textContent, /设备 ID 重复/);
  });
});

test('configuration detail reads the selected full snapshot without editing it', async () => {
  const calls = [];
  await withMountedPage(React.createElement(pages.ConfigsPage), async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.list') return { configs: [{ config_id: 7, config_name: '生产配置' }], total: 1, page: 1, page_size: 50 };
    assert.equal(method, 'config.get');
    return { config: { config_id: 7, config_name: '生产配置', selected_channels: '[1,0]' }, channels: [{ channel_config_id: 11, channel_index: 0, fft_band_limits: '{old}' }], ai_binding: { toolchain_id: 'legacy' } };
  }, async document => {
    assert.deepEqual(calls.find(call => call[0] === 'config.get')[1], { config_id: '7' });
    const detail = document.querySelector('.detail-panel');
    assert.match(detail.textContent, /生产配置/);
    assert.match(detail.textContent, /通道 1/);
    assert.match(detail.textContent, /\{old\}/);
    assert.match(detail.textContent, /legacy/);
    assert.equal([...detail.querySelectorAll('button')].find(button => button.textContent === '编辑时长').disabled, true);
  });
});

test('configuration export explains omitted assets and sends only the selected ID', async () => {
  const calls = [];
  const states = [];
  const button = (root, text) => [...root.querySelectorAll('button')].find(item => item.textContent === text);
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'idle' } }, onDialogChange: value => states.push(value) }), async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.list') return { configs: [{ config_id: 7, config_name: '生产配置' }], total: 1, page: 1, page_size: 50 };
    if (method === 'config.get') return { config: { config_id: 7, config_name: '生产配置' }, channels: [], ai_binding: { enabled: 1 } };
    if (method === 'config.export') return { cancelled: false };
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await React.act(async () => { button(document, '导出配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    assert.equal(button(document, '导入配置'), undefined);
    assert.equal(dialog.querySelector('input[type=checkbox]'), null);
    assert.match(dialog.textContent, /仅配置包会省略黄金 WAV 和 AI 文件/);
    assert.match(dialog.textContent, /导入后重新绑定样本/);
    assert.equal(states.at(-1), true);
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.deepEqual(calls.find(call => call[0] === 'config.export')[1], { config_id: '7' });
    assert.match(document.body.textContent, /配置包已导出/);
    assert.equal(states.at(-1), false);
  });
});

function goldenConfigPage(recording = { phase: 'idle' }, role = '工程师') {
  return React.createElement(pages.ConfigsPage, { role, status: { recording, capabilities: { golden_config: true } } });
}

function goldenConfigFixture(operations) {
  const config = { config_id: 7, config_name: '生产配置', selected_channels: '[5,0]' };
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    if (method === 'config.get') { assert.deepEqual(params, { config_id: '7' }); return { config, channels: [], ai_binding: null }; }
    throw new Error(`unexpected method ${method}`);
  };
  backend.invokeGolden = operations;
  return backend;
}

function goldenChannel(changes = {}) {
  return { channel_index: 5, revision: 'rev-5', binding: { label: '当前参考.wav', source_channel: 0, start_frame: '80', frames: '4800', sample_rate: 48000 },
    policy: { fft_mode: 'absolute', fft_overlay: true, octave_mode: 'off', octave_overlay: false }, ...changes };
}

const goldenStatus = channel => ({ config_id: '7', sample_rate: 48000, analysis_frames: 4800, channels: [channel, goldenChannel({ channel_index: 0, revision: 'rev-0', binding: null })] });
const goldenButton = (root, name) => [...root.querySelectorAll('button')].find(item => item.textContent === name);
const goldenSuccess = value => ({ ok: true, value });

function packageConfigPage(recording = { phase: 'idle' }, onDialogChange) {
  const capabilities = { config_package_import: true, config_package_golden_export: true };
  return React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording, capabilities }, onDialogChange });
}

function packageConfigFixture({ operations, onList, onExport }) {
  const config = { config_id: 7, config_name: '生产配置' };
  const backend = async (method, params) => {
    if (method === 'config.list') { onList?.(); return { configs: [config], total: 1, page: 1, page_size: 50 }; }
    if (method === 'config.get') { assert.deepEqual(params, { config_id: '7' }); return { config, channels: [], ai_binding: null }; }
    if (method === 'config.export' && onExport) { onExport(params); return { cancelled: false }; }
    throw new Error(`unexpected method ${method}`);
  };
  backend.invokeConfigPackage = operations;
  return backend;
}

function packagePreview(changes = {}) {
  return {
    token: 'package-token', revision: 'rev-1', config_id: '7', file_name: '生产配置.dy', config_name: '生产配置',
    contents: { config: true, golden_samples: true, ai_toolchain: true, ai_package: true },
    ai_toolchain_id: 'ai-tool', reusable_ai: true, warnings: ['可使用本地 AI 工具链。'], ...changes,
  };
}

const developPackageConfig = { config_id: '7', config_name: '生产配置', record_duration: 5, analysis_duration: 2,
  analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0, updated_time: null };
const packageList = configs => ({ configs, total: configs.length, page: 1, page_size: 50 });
const packageDetail = config => ({ config, channels: [], ai_binding: null });
const configToolbar = document => document.querySelector('.develop-config-toolbar');
const toolbarExport = document => audioImportButton(configToolbar(document), '导出');
const packageDialog = document => document.querySelector('[role="dialog"]');

function developPackagePage({ role = '工程师', factoryLocked = false, recording = { phase: 'idle' } } = {}) {
  return React.createElement(pages.ConfigsPage, { role, factoryLocked, status: { database: { schema: 'develop' }, recording,
    capabilities: { config_delete: true, config_package_import: true, config_package_golden_export: true, config_package_ai: true } } });
}

function developPackageBackend({ list = () => packageList([developPackageConfig]), detail = () => packageDetail(developPackageConfig) } = {}) {
  return async (method, params) => {
    if (method === 'config.list') return list();
    assert.equal(method, 'config.get');
    return detail(params.config_id);
  };
}

const clickConfigPackage = (scope, label) => React.act(async () => audioImportButton(scope, label).click());

test('develop configuration package toolbar exports the selected config with optional assets', async () => {
  const backend = developPackageBackend();
  const calls = [];
  backend.invokeAiBinding = async (method, params) => {
    calls.push([method, params]);
    return goldenSuccess({ config_id: '7', enabled: true, toolchain_id: 'ai-tool', toolchains: [{ toolchain_id: 'ai-tool' }] });
  };
  backend.invokeConfigPackage = async (method, params) => {
    calls.push([method, params]);
    return goldenSuccess({ cancelled: false, ai_toolchain: true, ai_program_files: 2 });
  };
  await withMountedPage(developPackagePage(), backend, async document => {
    const toolbar = configToolbar(document);
    assert.deepEqual([...toolbar.querySelectorAll('button')].map(button => button.textContent), ['新建', '删除', '导入', '导出']);
    assert.equal(toolbarExport(document).disabled, false);
    await clickConfigPackage(toolbar, '导出');
    const dialog = packageDialog(document);
    assert.equal(dialog?.querySelector('h2').textContent, '导出配置包');
    assert.equal(toolbarExport(document).disabled, true, 'background action is disabled while a dialog is open');
    const options = ['包含黄金样本', '包含 AI 工具链', '包含 AI 程序'].map(label => inputControl(dialog, label));
    assert.ok(options.every(option => !option.checked));
    assert.equal(options[2].disabled, true);
    await React.act(async () => { options[0].click(); options[1].click(); });
    assert.equal(options[2].disabled, false);
    await React.act(async () => options[2].click());
    await clickConfigPackage(dialog, '选择保存位置');
    assert.deepEqual(calls, [
      ['config.ai_status', { config_id: '7' }],
      ['config.export', { config_id: '7', include_golden_samples: true, include_ai_toolchain: true, include_ai_package: true }],
    ]);
    assert.equal(packageDialog(document), null);
    assert.equal(document.querySelector('.develop-config-header [role="status"]').textContent, '配置包已导出。');
    assert.equal(toolbarExport(document).disabled, false);
  });
});

test('develop export rechecks factory and recording locks while the dialog is open', async () => {
  const backend = developPackageBackend();
  const calls = [];
  backend.invokeConfigPackage = async (method, params) => {
    calls.push([method, params]);
    return goldenSuccess({ cancelled: false });
  };
  const idle = developPackagePage();
  await withMountedPage(idle, backend, async (document, window, root) => {
    await clickConfigPackage(configToolbar(document), '导出');
    const dialog = packageDialog(document);
    const button = audioImportButton(dialog, '选择保存位置');
    const golden = inputControl(dialog, '包含黄金样本');
    const submit = () => dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true }));
    assert.equal(button.disabled, false);

    // Block even a config-only export, without relying on the optional asset guards.
    for (const blocked of [developPackagePage({ factoryLocked: true }), developPackagePage({ recording: { phase: 'idle', resources_busy: true } })]) {
      await React.act(async () => { root.render(blocked); });
      assert.equal(button.disabled, true);
      await React.act(async () => { submit(); });
      assert.deepEqual(calls, []);
      assert.equal(packageDialog(document), dialog);
      await React.act(async () => { root.render(idle); });
      assert.equal(button.disabled, false);
    }

    await React.act(async () => golden.click());
    await React.act(async () => { root.render(developPackagePage({ recording: { phase: 'recording', resources_busy: true } })); });
    assert.equal(packageDialog(document), dialog);
    assert.equal(button.disabled, true);
    assert.equal(golden.checked, true);
    await React.act(async () => { root.render(idle); });
    assert.equal(golden.checked, true);
    await clickConfigPackage(dialog, '选择保存位置');
    assert.deepEqual(calls, [['config.export', { config_id: '7', include_golden_samples: true }]]);
  });
});

test('develop configuration package export resolves unsaved edits before opening', async () => {
  let savedConfig = developPackageConfig;
  const backend = developPackageBackend({ detail: () => packageDetail(savedConfig) });
  const save = Promise.withResolvers();
  const saves = [];
  backend.invokeConfigInput = async (method, params) => { saves.push([method, params]); return save.promise; };
  await withMountedPage(developPackagePage(), backend, async (document, window) => {
    const name = inputControl(document.querySelector('.develop-config-editor'), '配置名称');
    await changeImportedField(window, name, '未保存名称');
    await clickConfigPackage(configToolbar(document), '导出');
    assert.equal(packageDialog(document)?.querySelector('h2').textContent, '配置有未保存的更改');
    await clickConfigPackage(packageDialog(document), '取消');
    assert.equal(packageDialog(document), null);
    assert.equal(name.value, '未保存名称');
    assert.deepEqual(saves, []);

    await clickConfigPackage(document, '保存配置');
    assert.equal(saves[0]?.[0], 'config.update_develop_global');
    assert.equal(toolbarExport(document).disabled, true, 'saving disables export even with no open dialog');
    await clickConfigPackage(configToolbar(document), '导出');
    assert.equal(packageDialog(document), null);
    await React.act(async () => {
      savedConfig = { ...developPackageConfig, config_name: '未保存名称' };
      save.resolve(goldenSuccess({ config_id_exact: '7', changed: true, warnings: [] }));
    });
    await changeImportedField(window, name, '第二次未保存');
    await clickConfigPackage(configToolbar(document), '导出');
    assert.equal(packageDialog(document)?.querySelector('h2').textContent, '配置有未保存的更改');
    await clickConfigPackage(packageDialog(document), '放弃更改');
    assert.equal(packageDialog(document)?.querySelector('h2').textContent, '导出配置包');
    assert.equal(name.value, savedConfig.config_name);
    assert.equal(saves.length, 1);
  });
});

test('develop configuration package import opens the .dy dialog and selects the imported configuration', async () => {
  const imported = { ...developPackageConfig, config_id: '8', config_name: '导入的生产配置' };
  const configs = [developPackageConfig];
  const backend = developPackageBackend({ list: () => packageList(configs), detail: id => packageDetail(configs.find(config => config.config_id === id)) });
  const calls = [];
  backend.invokeConfigPackage = async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.package_pick_import') return goldenSuccess({ canceled: false, package: packagePreview({
      config_id: null, config_name: imported.config_name, ai_toolchain_id: null, reusable_ai: false,
      contents: { config: true, golden_samples: true, ai_toolchain: false, ai_package: false }, warnings: [],
    }) });
    if (method === 'config.package_release') return goldenSuccess({ released: true });
    assert.equal(method, 'config.package_apply');
    configs.push(imported);
    return goldenSuccess({ status: 'created', config_id: '8', config_name: imported.config_name, ai_binding_status: 'cleared', warnings: [] });
  };
  await withMountedPage(developPackagePage(), backend, async document => {
    await clickConfigPackage(configToolbar(document), '导入');
    assert.equal(packageDialog(document)?.querySelector('h2').textContent, '导入配置包');
    await clickConfigPackage(packageDialog(document), '选择 .dy 文件');
    await clickConfigPackage(packageDialog(document), '确认导入');
    assert.deepEqual(calls, [
      ['config.package_pick_import', {}],
      ['config.package_apply', { token: 'package-token', revision: 'rev-1', action: 'create', ai_action: 'clear' }],
      ['config.package_release', { token: 'package-token' }],
    ]);
    assert.equal(packageDialog(document), null);
    assert.equal(document.querySelector('.develop-config-list [aria-pressed="true"]').textContent, imported.config_name);
    assert.equal(document.querySelector('.develop-config-header [role="status"]').textContent, '已导入配置（ID 8）。');
    assert.equal(toolbarExport(document).disabled, false);
  });
});

test('develop configuration package export requires loaded selection, idle resources and maintenance access', async () => {
  const list = Promise.withResolvers();
  const detail = Promise.withResolvers();
  const backend = developPackageBackend({ list: () => list.promise, detail: () => detail.promise });
  await withMountedPage(developPackagePage(), backend, async (document, _window, root) => {
    assert.equal(toolbarExport(document).disabled, true, 'list loading');
    await React.act(async () => list.resolve(packageList([developPackageConfig])));
    assert.equal(toolbarExport(document).disabled, true, 'selected detail loading');
    await React.act(async () => detail.resolve(packageDetail(developPackageConfig)));
    assert.equal(toolbarExport(document).disabled, false);
    for (const props of [{ factoryLocked: true }, { role: '操作员' },
      { recording: { phase: 'idle', resources_busy: true } }, { recording: { phase: 'running' } }]) {
      await React.act(async () => root.render(developPackagePage(props)));
      assert.equal(toolbarExport(document).disabled, true, JSON.stringify(props));
      await clickConfigPackage(configToolbar(document), '导出');
      assert.equal(packageDialog(document), null);
    }
  });
  await withMountedPage(developPackagePage(), developPackageBackend({ list: () => packageList([]) }), async document => {
    assert.equal(toolbarExport(document).disabled, true, 'no selected config');
  });
});

test('AI configuration archive gates program export and asks for explicit local overwrite', async () => {
  const writes = [];
  const calls = [];
  let picks = 0;
  const backend = packageConfigFixture({ operations: async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.export') {
      writes.push(params);
      return goldenSuccess({ cancelled: false, ai_toolchain: true, ai_program_files: 2 });
    }
    if (method === 'config.package_pick_import') {
      const pick = ++picks;
      const configOnly = pick === 1;
      const conflict = pick === 3;
      return goldenSuccess({ canceled: false, package: packagePreview({
        config_id: conflict ? '7' : null, revision: conflict ? 'updated' : 'initial',
        contents: { config: true, golden_samples: true, ai_toolchain: !configOnly, ai_package: !configOnly },
        installable_ai: !configOnly, ai_conflict: configOnly || conflict, ai_program_files: configOnly ? 0 : 2,
        ai_linked_count: conflict ? 3 : configOnly ? 0 : 1, reusable_ai: configOnly || conflict,
        entrypoint: 'private-command',
      }) });
    }
    if (method === 'config.package_release') return goldenSuccess({ released: true });
    assert.equal(method, 'config.package_apply');
    writes.push(params);
    return goldenSuccess({ status: 'overwritten', config_id: '7', config_name: '生产配置', ai_binding_status: 'replaced_toolchain', warnings: [] });
  } });
  backend.invokeAiBinding = async (method, params) => {
    assert.equal(method, 'config.ai_status');
    assert.deepEqual(params, { config_id: '7' });
    return goldenSuccess({ config_id: '7', enabled: true, toolchain_id: 'ai-tool', toolchains: [{ toolchain_id: 'ai-tool' }] });
  };
  const status = { recording: { phase: 'idle' }, capabilities: { config_package_ai: true, config_package_import: true } };
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '工程师', status }), backend, async document => {
    const click = (root, text) => React.act(async () => goldenButton(root, text).click());
    await click(document, '导出配置');
    let dialog = document.querySelector('[role=dialog]');
    const metadata = dialog.querySelector('input[name="include_ai_toolchain"]');
    const program = dialog.querySelector('input[name="include_ai_package"]');
    assert.ok(program.disabled);
    await React.act(async () => metadata.click());
    assert.ok(!program.disabled);
    await React.act(async () => program.click());
    await click(dialog, '选择保存位置');
    assert.deepEqual(writes, [{ config_id: '7', include_ai_toolchain: true, include_ai_package: true }]);

    await click(document, '导入配置');
    dialog = document.querySelector('[role=dialog]');
    const option = text => [...dialog.querySelectorAll('label')].find(label => label.textContent === text).querySelector('input');
    await click(dialog, '选择 .dy 文件');
    assert.equal(option('清除 AI 绑定').checked, true);
    assert.equal(option('使用本地 AI 工具链').disabled, false);
    await click(dialog, '选择 .dy 文件');
    assert.equal(option('安装随包 AI 工具链').checked, true);
    assert.match(dialog.textContent, /2 个文件/);
    assert.match(dialog.textContent, /已有 1 个配置关联此 ID/);
    assert.doesNotMatch(dialog.textContent, /private-command/);
    await click(dialog, '选择 .dy 文件');
    await React.act(async () => option('覆盖已有配置').click());
    assert.equal(option('使用本地 AI 工具链').checked, true);
    assert.equal(option('覆盖本地 AI 工具链').checked, false);
    await React.act(async () => option('覆盖本地 AI 工具链').click());
    assert.match(dialog.textContent, /目前有 3 个配置关联该工具链/);
    await click(dialog, '确认导入');
    assert.deepEqual(writes[1], { token: 'package-token', revision: 'updated', action: 'overwrite', ai_action: 'install' });
    assert.equal(calls.filter(([name]) => name === 'config.package_apply').length, 1);
    assert.match(document.body.textContent, /已覆盖本地 AI 工具链/);
  });
});

test('configuration package conflict requires an explicit choice and releases its preview after one submission', async () => {
  const calls = [];
  const states = [];
  let settleApply;
  const pendingApply = new Promise(resolve => { settleApply = resolve; });
  const backend = packageConfigFixture({ operations: async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.package_pick_import') return { ok: true, value: { canceled: false, package: packagePreview() } };
    if (method === 'config.package_apply') return pendingApply;
    assert.equal(method, 'config.package_release');
    return { ok: true, value: { released: true } };
  } });
  await withMountedPage(packageConfigPage(undefined, value => states.push(value)), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '导入配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    assert.equal(states.at(-1), true);
    assert.equal(dialog.querySelector('h2').textContent, '导入配置包');
    await React.act(async () => { goldenButton(dialog, '选择 .dy 文件').click(); });
    assert.match(dialog.textContent, /生产配置\.dy/);
    assert.match(dialog.textContent, /黄金样本包含/);
    assert.match(dialog.textContent, /随包 AI 程序/);
    assert.equal(goldenButton(dialog, '确认导入').disabled, true);
    const submit = () => dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true }));
    await React.act(async () => { submit(); });
    assert.deepEqual(calls, [['config.package_pick_import', {}]]);
    const option = text => [...dialog.querySelectorAll('label')].find(label => label.textContent === text).querySelector('input');
    await React.act(async () => { option('覆盖已有配置').click(); });
    assert.equal(option('使用本地 AI 工具链').checked, true);
    await React.act(async () => { option('保留已有配置').click(); });
    assert.doesNotMatch(dialog.textContent, /清除 AI 绑定/);
    await React.act(async () => { submit(); submit(); });
    assert.equal(goldenButton(dialog, '取消').disabled, true);
    assert.deepEqual(calls[1], ['config.package_apply', { token: 'package-token', revision: 'rev-1', action: 'keep', ai_action: 'clear' }]);
    assert.equal(calls.length, 2);
    await React.act(async () => { settleApply({ ok: true, value: {
      status: 'kept_existing', config_id: '7', config_name: '生产配置', ai_binding_status: 'unchanged', warnings: [],
    } }); });
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.equal(states.at(-1), false);
    assert.match(document.body.textContent, /已保留已有配置（ID 7）/);
    assert.deepEqual(calls[2], ['config.package_release', { token: 'package-token' }]);
  });
});

test('configuration package stale status resets the name conflict and defaults unavailable AI to clear', async () => {
  const writes = [];
  const backend = packageConfigFixture({ operations: async (method, params) => {
    if (method === 'config.package_pick_import') return { ok: true, value: { canceled: false, package: packagePreview({ config_id: null, reusable_ai: false }) } };
    if (method === 'config.package_status') { assert.deepEqual(params, { token: 'package-token' }); return { ok: true, value: packagePreview({ revision: 'rev-2', reusable_ai: false }) }; }
    if (method === 'config.package_release') return { ok: true, value: { released: true } };
    assert.equal(method, 'config.package_apply');
    writes.push(params);
    if (writes.length === 1) return { ok: false, error: { code: 'STALE_CONFIG', message: '配置已变化。', requestMayHaveBeenSent: false } };
    return { ok: true, value: { status: 'overwritten', config_id: '7', config_name: '生产配置', ai_binding_status: 'cleared', warnings: ['导入配置已清除 AI 工具链绑定。'] } };
  } });
  await withMountedPage(packageConfigPage(), backend, async document => {
    await React.act(async () => { goldenButton(document, '导入配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    const option = text => [...dialog.querySelectorAll('label')].find(label => label.textContent === text).querySelector('input');
    await React.act(async () => { goldenButton(dialog, '选择 .dy 文件').click(); });
    assert.equal(option('使用本地 AI 工具链').disabled, true);
    assert.equal(option('清除 AI 绑定').checked, true);
    assert.equal(goldenButton(dialog, '确认导入').disabled, false);
    await React.act(async () => { goldenButton(dialog, '确认导入').click(); });
    assert.equal(goldenButton(dialog, '确认导入').disabled, true);
    await React.act(async () => { goldenButton(dialog, '核对配置').click(); });
    assert.equal(option('覆盖已有配置').checked, false);
    await React.act(async () => { option('覆盖已有配置').click(); });
    assert.equal(option('清除 AI 绑定').checked, true);
    assert.equal(goldenButton(dialog, '确认导入').disabled, false);
    await React.act(async () => { goldenButton(dialog, '确认导入').click(); });
    assert.deepEqual(writes, [
      { token: 'package-token', revision: 'rev-1', action: 'create', ai_action: 'clear' },
      { token: 'package-token', revision: 'rev-2', action: 'overwrite', ai_action: 'clear' },
    ]);
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.match(document.body.textContent, /已覆盖配置（ID 7）/);
    assert.match(document.body.textContent, /导入配置已清除 AI 工具链绑定/);
  });
});

test('configuration package delivery uncertainty only allows reads and refreshes the list when closed', async () => {
  let listReads = 0;
  const calls = [];
  const backend = packageConfigFixture({ onList: () => { listReads += 1; }, operations: async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.package_pick_import') return { ok: true, value: { canceled: false, package: packagePreview({ config_id: null }) } };
    if (method === 'config.package_apply') return { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '操作结果待核对。', requestMayHaveBeenSent: true } };
    if (method === 'config.package_status') return { ok: true, value: packagePreview({ revision: 'rev-2', retry_forbidden: false }) };
    assert.equal(method, 'config.package_release');
    return { ok: true, value: { released: true } };
  } });
  await withMountedPage(packageConfigPage(), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '导入配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    await React.act(async () => { goldenButton(dialog, '选择 .dy 文件').click(); });
    await React.act(async () => { goldenButton(dialog, '确认导入').click(); });
    assert.equal(goldenButton(dialog, '确认导入').disabled, true);
    assert.equal(goldenButton(dialog, '选择 .dy 文件').disabled, true);
    await React.act(async () => { goldenButton(dialog, '核对配置').click(); });
    assert.match(dialog.textContent, /已读取当前配置状态/);
    assert.equal(goldenButton(dialog, '确认导入').disabled, true);
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    await React.act(async () => { goldenButton(dialog, '关闭并刷新').click(); });
    assert.deepEqual(calls, [
      ['config.package_pick_import', {}],
      ['config.package_apply', { token: 'package-token', revision: 'rev-1', action: 'create', ai_action: 'reuse' }],
      ['config.package_status', { token: 'package-token' }],
      ['config.package_release', { token: 'package-token' }],
    ]);
    assert.equal(listReads, 2);
    assert.match(document.body.textContent, /请核对刷新后的配置列表和详情/);
  });
});

test('an uncertain package import notice survives the dialog unmount and backend disconnection', async () => {
  for (const disconnectFirst of [true, false]) {
    let listener;
    let settleApply;
    const pendingApply = new Promise(resolve => { settleApply = resolve; });
    const configBackend = packageConfigFixture({ operations: async method => {
      if (method === 'config.package_pick_import') return { ok: true, value: { canceled: false, package: packagePreview() } };
      if (method === 'config.package_apply') return pendingApply;
      assert.equal(method, 'config.package_release');
      return { ok: true, value: { released: true } };
    } });
    const backend = async (method, params) => {
      if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { config_package_import: true } };
      if (method === 'auth.login') return { username: params.username, role: params.role };
      if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
      if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
      return configBackend(method, params);
    };
    backend.onEvent = callback => { listener = callback; return () => { listener = undefined; }; };
    backend.invokeConfigPackage = configBackend.invokeConfigPackage;
    await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
      await loginDesktop(document, window);
      await React.act(async () => { goldenButton(document.querySelector('.legacy-nav'), '配置').click(); });
      await React.act(async () => { goldenButton(document, '导入配置').click(); });
      const dialog = document.querySelector('[role=dialog]');
      await React.act(async () => { goldenButton(dialog, '选择 .dy 文件').click(); });
      const overwrite = [...dialog.querySelectorAll('label')].find(label => label.textContent === '覆盖已有配置');
      await React.act(async () => { overwrite.querySelector('input').click(); });
      await React.act(async () => { goldenButton(dialog, '确认导入').click(); });
      const message = '配置包导入结果未确认，任务可能仍在执行。';
      const disconnect = () => React.act(async () => { listener({ event: 'backend.disconnected', data: { message: '连接中断' } }); });
      const reportUncertainty = () => React.act(async () => {
        listener({ event: 'config.package_import_uncertain', data: { message } });
        settleApply({ ok: false, error: { code: 'BACKEND_UNAVAILABLE', message: '连接中断。', requestMayHaveBeenSent: true } });
      });
      if (disconnectFirst) {
        await disconnect();
        assert.notEqual(document.querySelector('.login-card'), null);
        assert.equal(document.querySelector('[role=dialog]'), null);
        await reportUncertainty();
      } else {
        await reportUncertainty();
        assert.match(dialog.textContent, /导入结果尚未确认/);
        assert.equal(document.body.textContent.includes(message), false);
        await disconnect();
      }
      const login = document.querySelector('.login-card');
      assert.match(login.textContent, /配置包导入结果未确认，任务可能仍在执行/);
      assert.match(login.textContent, /请登录后核对配置列表和详情/);
      await React.act(async () => { goldenButton(login, '重新检查').click(); });
      assert.match(login.textContent, /配置包导入结果未确认/);
      await React.act(async () => { goldenButton(login, '已了解').click(); });
      assert.doesNotMatch(login.textContent, /配置包导入结果未确认/);
    });
  }
});

function plcBindingPage(factoryLocked = false, role = '工程师') {
  return React.createElement(pages.ConfigsPage, { role, factoryLocked, status: {
    recording: { phase: 'idle' }, capabilities: { config_plc_edit: true },
  } });
}

function plcBindingFixture(rows, operations, detailReads = []) {
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: rows, total: rows.length, page: 1, page_size: 50 };
    if (method === 'config.get') {
      detailReads.push(params.config_id);
      const config = rows.find(row => String(row.config_id_exact ?? row.config_id) === params.config_id);
      assert.ok(config);
      return { config, channels: [], ai_binding: null };
    }
    throw new Error(`unexpected method ${method}`);
  };
  backend.invokePlcSettings = operations;
  return backend;
}

test('PLC binding uses exact neighboring configuration and profile IDs', async () => {
  const first = '9007199254740992';
  const second = '9007199254740993';
  const plc = '9007199254740997';
  const rows = [first, second].map((id, index) => ({ config_id: Number(id), config_id_exact: id, config_name: `配置 ${index + 1}` }));
  assert.equal(rows[0].config_id, rows[1].config_id);
  const detailReads = [];
  const operations = [];
  const backend = plcBindingFixture(rows, async (method, params) => {
    operations.push([method, params]);
    if (method === 'config.plc_status') return { ok: true, value: { config_id: second, plc_id: null,
      revision: 'binding-1', requires_plc: false, profiles: [{ plc_id: plc, name: '精确工位', ip: '192.0.2.10' }] } };
    assert.equal(method, 'config.update_plc');
    return { ok: true, value: { config_id: second, plc_id: plc, revision: 'binding-2', changed: true } };
  }, detailReads);
  await withMountedPage(plcBindingPage(), backend, async (document, window, root) => {
    assert.deepEqual(detailReads, [first]);
    await React.act(async () => { document.querySelectorAll('.item-list .list-item')[1].click(); });
    assert.deepEqual(detailReads, [first, second]);
    assert.match(document.querySelector('.detail-hero').textContent, new RegExp(second));
    assert.equal(goldenButton(document, '重命名').disabled, false);
    await React.act(async () => { root.render(plcBindingPage(true)); });
    assert.equal(goldenButton(document, 'PLC 绑定').disabled, true);
    await React.act(async () => { root.render(plcBindingPage(false, '操作员')); });
    assert.equal(goldenButton(document, 'PLC 绑定').disabled, true);
    await React.act(async () => { root.render(plcBindingPage()); });
    await React.act(async () => { goldenButton(document, 'PLC 绑定').click(); });
    const dialog = document.querySelector('[role=dialog]');
    const select = dialog.querySelector('select');
    await React.act(async () => { select.value = plc; select.dispatchEvent(new window.Event('change', { bubbles: true })); });
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.deepEqual(operations, [
      ['config.plc_status', { config_id: second }],
      ['config.update_plc', { config_id: second, revision: 'binding-1', plc_id: plc }],
    ]);
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.equal(detailReads.at(-1), second);
  });
});

test('PLC binding refreshes stale revisions and only reads after an uncertain unbind', async () => {
  let reads = 0;
  let writes = 0;
  const operations = [];
  const backend = plcBindingFixture([{ config_id: 7, config_name: '工位配置' }], async (method, params) => {
    operations.push([method, params]);
    if (method === 'config.plc_status') {
      reads += 1;
      return { ok: true, value: { config_id: '7', plc_id: reads === 3 ? null : '1', revision: `binding-${reads}`,
        requires_plc: reads === 1, profiles: [{ plc_id: '1', name: '工位 A', ip: '' }, { plc_id: '2', name: '工位 B', ip: '' }] } };
    }
    assert.equal(method, 'config.update_plc');
    writes += 1;
    return writes === 1 ? { ok: false, error: { code: 'STALE_CONFIG', message: '绑定已变化', requestMayHaveBeenSent: false } }
      : { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '回复中断', requestMayHaveBeenSent: true } };
  });
  await withMountedPage(plcBindingPage(), backend, async (document, window, root) => {
    await React.act(async () => { goldenButton(document, 'PLC 绑定').click(); });
    const dialog = document.querySelector('[role=dialog]');
    const select = dialog.querySelector('select');
    assert.equal(select.options[0].disabled, true);
    await React.act(async () => { select.value = '2'; select.dispatchEvent(new window.Event('change', { bubbles: true })); });
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { goldenButton(dialog, '重新读取 PLC 绑定').click(); });
    assert.equal(select.value, '1');
    assert.equal(select.options[0].disabled, false);
    await React.act(async () => { select.value = ''; select.dispatchEvent(new window.Event('change', { bubbles: true })); });
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    const beforeLock = operations.length;
    await React.act(async () => root.render(plcBindingPage(true)));
    assert.equal(goldenButton(dialog, '核对已保存绑定').disabled, true);
    await React.act(async () => { goldenButton(dialog, '核对已保存绑定').click(); });
    assert.equal(operations.length, beforeLock);
    await React.act(async () => root.render(plcBindingPage()));
    assert.equal(operations.length, beforeLock);
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { goldenButton(dialog, '核对已保存绑定').click(); });
    assert.match(dialog.textContent, /以下为当前已保存的 PLC 绑定/);
    assert.equal(select.value, '');
    assert.equal(select.disabled, true);
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.deepEqual(operations, [
      ['config.plc_status', { config_id: '7' }],
      ['config.update_plc', { config_id: '7', revision: 'binding-1', plc_id: '2' }],
      ['config.plc_status', { config_id: '7' }],
      ['config.update_plc', { config_id: '7', revision: 'binding-2', plc_id: null }],
      ['config.plc_status', { config_id: '7' }],
    ]);
  });
});

test('PLC limits show automatic status and reconcile a lost submission by its exact ID without a resend', async () => {
  const id = '9007199254740993';
  const plc = '9007199254740997';
  const receipts = new Map();
  const calls = [];
  let submitted;
  let result = null;
  const backend = plcBindingFixture([{ config_id: Number(id), config_id_exact: id, config_name: '限值配置' }], async (method, params) => {
    calls.push([method, params]);
    assert.equal(params.config_id, id);
    if (method === 'config.plc_status') return { ok: true, value: { config_id: id, plc_id: plc,
      revision: 'saved-binding', requires_plc: false, profiles: [{ plc_id: plc, name: '工位 A', ip: '' }, { plc_id: '2', name: '工位 B', ip: '' }] } };
    if (method === 'plc.limit_status') {
      if (params.request_id) assert.equal(params.request_id, submitted);
      const job = params.request_id ? result : { request_id: 'a'.repeat(32), plc_id: plc, phase: 'published', acknowledged: 3, detail: null };
      return { ok: true, value: { config_id: id, job } };
    }
    assert.equal(method, 'plc.sync_limits');
    assert.equal(params.revision, 'saved-binding');
    assert.match(params.request_id, /^[0-9a-f]{32}$/);
    assert.equal(submitted, undefined);
    submitted = params.request_id;
    return { ok: false, error: { code: 'TIMEOUT', message: '回执丢失', requestMayHaveBeenSent: true } };
  });
  const page = (factoryLocked = false, role = '工程师') => React.createElement(pages.ConfigsPage, {
    role, factoryLocked, plcLimitReceipts: receipts,
    status: { recording: { phase: 'idle' }, capabilities: { config_plc_edit: true, plc_limit_sync: true } },
  });
  await withMountedPage(page(false, '操作员'), backend, async (document, window, root) => {
    const open = () => goldenButton(document, 'PLC 绑定');
    const dialog = () => document.querySelector('[role="dialog"]');
    const find = id => dialog().querySelector(`[data-testid="${id}"]`);
    assert.equal(open().disabled, true);
    assert.deepEqual(calls, []);
    await React.act(async () => root.render(page()));
    await React.act(async () => open().click());
    assert.match(find('plc-limit-status').textContent, /限值已下发.*已确认 3 项/);
    await changeImportedField(window, dialog().querySelector('select'), '2');
    assert.equal(find('plc-limit-sync').disabled, true);
    await changeImportedField(window, dialog().querySelector('select'), plc);
    const sync = find('plc-limit-sync');
    assert.equal(sync.disabled, false);
    await React.act(async () => { sync.click(); sync.click(); });
    assert.match(find('plc-limit-status').textContent, /未找到原下发回执，结果待确认/);
    assert.equal(receipts.get(id), submitted);
    await React.act(async () => goldenButton(dialog(), '取消').click());
    await React.act(async () => root.render(page(true)));
    await React.act(async () => open().click());
    assert.equal(dialog().querySelector('select'), null);
    assert.equal(find('plc-limit-sync').disabled, true);
    assert.equal(find('plc-limit-recheck').disabled, false);
    result = { request_id: submitted, plc_id: plc, phase: 'partial', acknowledged: 1, detail: '后续字段写入失败' };
    await React.act(async () => find('plc-limit-recheck').click());
    assert.match(find('plc-limit-status').textContent, /限值仅部分下发.*已确认 1 项.*后续字段写入失败/);
    assert.equal(receipts.has(id), false);
    assert.equal(calls.filter(([method]) => method === 'plc.sync_limits').length, 1);
    assert.equal(calls.filter(([method, params]) => method === 'plc.limit_status' && params.request_id === submitted).length, 3);
  });
});

test('PLC limit preflight invalidates only the exact outstanding binding once', async () => {
  const id = '7';
  const plcId = '1';
  const automaticId = 'a'.repeat(32);
  const sent = [];
  let bindingReads = 0;
  const stale = requestId => ({ request_id: requestId, plc_id: plcId, phase: 'failed', acknowledged: 0,
    error_code: 'STALE_CONFIG', detail: '配置已经更新' });
  const published = requestId => ({ request_id: requestId, plc_id: plcId, phase: 'published', acknowledged: 2, detail: null });
  const response = job => ({ ok: true, value: { config_id: id, job } });
  const backend = plcBindingFixture([{ config_id: 7, config_name: '工位限值' }], async (method, params) => {
    assert.equal(params.config_id, id);
    if (method === 'config.plc_status') return { ok: true, value: { config_id: id, plc_id: plcId,
      revision: `binding-${++bindingReads}`, requires_plc: false, profiles: [{ plc_id: plcId, name: '工位', ip: '' }] } };
    if (method === 'plc.limit_status') {
      if (!params.request_id) return response(stale(automaticId));
      if (params.request_id === sent[0].request_id) return response(stale(params.request_id));
      assert.equal(params.request_id, sent[1].request_id);
      return response(published(params.request_id));
    }
    assert.equal(method, 'plc.sync_limits');
    sent.push(params);
    return response(sent.length === 1 ? { request_id: params.request_id, plc_id: plcId, phase: 'queued', acknowledged: 0, detail: null }
      : published(params.request_id));
  });
  const page = React.createElement(pages.ConfigsPage, {
    role: '工程师', status: { recording: { phase: 'idle' }, capabilities: { config_plc_edit: true, plc_limit_sync: true } },
  });
  await withMountedPage(page, backend, async document => {
    await React.act(async () => goldenButton(document, 'PLC 绑定').click());
    const dialog = document.querySelector('[role="dialog"]');
    const find = key => dialog.querySelector(`[data-testid="${key}"]`);
    assert.match(find('plc-limit-status').textContent, /限值下发失败/);
    assert.equal(find('plc-limit-sync').disabled, false);
    await React.act(async () => find('plc-limit-sync').click());
    assert.equal(find('plc-limit-sync').disabled, true);
    await React.act(async () => goldenButton(dialog, '重新读取 PLC 绑定').click());
    assert.equal(find('plc-limit-sync').disabled, false);
    await React.act(async () => find('plc-limit-recheck').click());
    assert.match(find('plc-limit-status').textContent, /限值下发失败/);
    assert.equal(find('plc-limit-sync').disabled, false);
    await React.act(async () => find('plc-limit-sync').click());
    assert.match(find('plc-limit-status').textContent, /限值已下发.*已确认 2 项/);
    assert.deepEqual(sent.map(call => call.revision), ['binding-1', 'binding-2']);
    assert.notEqual(sent[0].request_id, sent[1].request_id);
    assert.equal(bindingReads, 2);
  });
});

test('current meter editor validates protocol settings and reconciles uncertain writes by exact configuration', async () => {
  const id = '9007199254740993';
  const config = { config_id: Number(id), config_id_exact: id, config_name: '电流验收' };
  const methods = [];
  const defaults = { enabled: false, source: 'modbus_tcp', host: '', port: 502, unit_id: 1,
    register_type: 'input', register_address: 0, register_count: 1, data_type: 'uint16', byte_order: 'big', word_order: 'big',
    scale: 0.001, offset: 0, poll_interval_ms: 200, timeout_ms: 1000 };
  let configured = false;
  let saved = defaults;
  let revision = 1;
  const page = (factoryLocked = false) => React.createElement(pages.ConfigsPage, { role: '工程师', factoryLocked,
    status: { recording: { phase: 'idle' }, capabilities: { config_current_meter_edit: true } } });
  const backend = plcBindingFixture([config], () => assert.fail('unexpected PLC binding call'));
  backend.invokeCurrentMeterConfig = async (method, params) => {
    methods.push([method, params]);
    assert.equal(params.config_id, id);
    if (method === 'config.current_meter_status') return { ok: true, value: { config_id: id, revision: `meter-${revision}`, settings: saved,
      ...(revision === 1 && { warning: '旧电流表字段无法读取，已为修复加载默认设置。' }),
      plc: { plc_id: '12', name: '试验工位', configured, issue: configured ? null : '此 PLC 缺少电流地址' } } };
    assert.equal(method, 'config.update_current_meter');
    assert.equal(params.revision, `meter-${revision}`);
    if (!configured) {
      configured = true;
      revision++;
      return { ok: false, error: { code: 'STALE_CONFIG', message: 'PLC 地址已变化', requestMayHaveBeenSent: false } };
    }
    saved = params.settings;
    revision++;
    return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '保存回执超时', requestMayHaveBeenSent: false } };
  };
  await withMountedPage(page(true), backend, async (document, window, root) => {
    assert.equal(goldenButton(document, '电流表').disabled, true);
    assert.deepEqual(methods, []);
    await React.act(async () => root.render(page()));
    await React.act(async () => goldenButton(document, '电流表').click());
    const dialog = document.querySelector('[aria-labelledby="current-meter-title"]');
    const field = label => [...dialog.querySelectorAll('label')].find(item => item.firstChild.textContent.trim() === label).querySelector('input,select');
    const button = label => goldenButton(dialog, label);
    const click = label => React.act(async () => button(label).click());
    assert.match(dialog.textContent, /旧电流表字段无法读取，已为修复加载默认设置/);
    assert.equal(button('保存').disabled, false);
    await React.act(async () => dialog.querySelector('input[type=checkbox]').click());
    await changeImportedField(window, field('电流来源'), 'plc');
    assert.match(dialog.textContent, /此 PLC 缺少电流地址/);
    assert.equal(button('保存').disabled, true);
    await changeImportedField(window, field('电流来源'), 'modbus_tcp');
    await changeImportedField(window, field('IP 地址'), '192.0.2.20');
    await changeImportedField(window, field('数据类型'), 'float32');
    assert.equal(button('保存').disabled, true);
    await changeImportedField(window, field('寄存器数量'), '2');
    await changeImportedField(window, field('字顺序'), 'little');
    await click('保存');
    assert.deepEqual(methods.at(-1)[1].settings, { ...defaults, enabled: true, host: '192.0.2.20', data_type: 'float32', register_count: 2, word_order: 'little' });
    assert.equal(button('保存').disabled, true);
    await click('重新读取电流表设置');
    await React.act(async () => dialog.querySelector('input[type=checkbox]').click());
    await changeImportedField(window, field('电流来源'), 'plc');
    await click('保存');
    assert.deepEqual(saved, { ...defaults, enabled: true, source: 'plc' });
    const beforeLock = methods.length;
    await React.act(async () => root.render(page(true)));
    assert.equal(button('核对电流表设置').disabled, true);
    await React.act(async () => root.render(page()));
    assert.equal(methods.length, beforeLock);
    await click('核对电流表设置');
    assert.deepEqual(methods.at(-1), ['config.current_meter_status', { config_id: id }]);
    assert.match(dialog.textContent, /以下为当前已保存的电流表设置/);
    assert.equal(field('电流来源').value, 'plc');
    assert.equal(field('电流来源').disabled, true);
    assert.equal(button('保存').disabled, true);
    await click('完成');
    assert.equal(document.querySelector('[aria-labelledby="current-meter-title"]'), null);
    assert.equal(methods.filter(([method]) => method === 'config.update_current_meter').length, 2);
  });
});

function inputConfigPage(recording = { phase: 'idle' }, role = '工程师') {
  return React.createElement(pages.ConfigsPage, { role, status: { recording, capabilities: { config_input_edit: true } } });
}

function inputConfigFixture(operations, onList) {
  const config = { config_id: 7, config_name: '生产配置' };
  const backend = async (method, params) => {
    if (method === 'config.list') { onList?.(); return { configs: [config], total: 1, page: 1, page_size: 50 }; }
    if (method === 'config.get') { assert.deepEqual(params, { config_id: '7' }); return { config, channels: [], ai_binding: null }; }
    throw new Error(`unexpected method ${method}`);
  };
  backend.invokeConfigInput = operations;
  return backend;
}

const originalInput = {
  hardware_id: '23', selected_channels: [2, 0], vibration_view_channel_index: 2, monitor_channel_index: 0, monitor_gain_db: 0,
  capture_highpass_20hz_enabled: true, capture_highpass_cutoff_hz: 20,
};
const alternateInputId = '9007199254740993';

function inputConfigStatus(changes = {}) {
  const channels = Array.from({ length: 3 }, (_, index) => ({ index, enabled: index !== 1, calibration_valid: index !== 1 }));
  return {
    config_id: '7', revision: 'input-rev-1', current: originalInput,
    devices: [
      { hardware_id: '23', alias: '本地输入', name: '董源输入', hostapi: 'Windows WASAPI', sample_rate: 48000, channel_count: 3, bound: true, channels, incompatible_golden: 0 },
      { hardware_id: alternateInputId, alias: '备用输入', name: '备用声卡', hostapi: 'ASIO', sample_rate: 44100, channel_count: 3, bound: false, channels, incompatible_golden: 2 },
    ],
    warnings: [], ...changes,
  };
}

function inputControl(dialog, name) {
  return [...dialog.querySelectorAll('label')].find(label => label.firstChild?.textContent === name || label.textContent === name).querySelector('select, input');
}

async function changeInputSelect(dialog, window, name, value) {
  const select = inputControl(dialog, name);
  await React.act(async () => { select.value = value; select.dispatchEvent(new window.Event('change', { bubbles: true })); });
}

const captureHighpassLabel = '启用音频通道高通滤波';
const captureHighpassCutoffLabel = '高通截止频率（Hz）';

function assertCaptureHighpassControl(scope, vibrationOptions) {
  const row = inputControl(scope, '监听增益（dB）').closest('label').nextElementSibling;
  assert.ok(row?.matches('.config-input-grid'));
  const [label, cutoffLabel] = [...row.querySelectorAll('label')];
  assert.equal(label?.textContent, captureHighpassLabel);
  assert.ok(label.matches('label.checkbox-label'));
  const checkbox = label.querySelector('input[type="checkbox"]');
  assert.ok(checkbox);
  assert.deepEqual([...label.children], [checkbox]);
  assert.equal(cutoffLabel?.firstChild?.textContent, captureHighpassCutoffLabel);
  const cutoffInput = cutoffLabel.querySelector('input[type="number"]');
  assert.ok(cutoffInput);
  assert.equal(cutoffInput.min, '5');
  assert.equal(cutoffInput.max, '2000');
  assert.equal(scope.querySelector('.hpf-hint, .status-pill'), null);
  assert.match(row.nextElementSibling.textContent, /仅作用于声学通道，所有振动通道均自动豁免/);
  assert.deepEqual([...inputControl(scope, primaryInput).options].map(option => option.textContent), vibrationOptions);
  return checkbox;
}

const primaryInput = 'PLC 回传 / 主振动通道';
const inputOrder = scope => [...scope.querySelectorAll('.config-input-order-row strong')].map(el => el.textContent);
const channelBox = (scope, number) => scope.querySelector(`input[aria-label="CH${number}"]`);
const orderAction = (scope, number, label) => scope.querySelector(`button[aria-label="CH${number} ${label}"]`);
const inputClick = el => React.act(async () => { assert.ok(el); el.click(); });

function sixChannelInput(status, current = {}) {
  status.current = { ...originalInput, selected_channels: [0, 1, 2, 3, 6, 7],
    vibration_channel_indices: [], vibration_view_channel_index: null, ...current };
  const device = status.devices[0];
  device.channel_count = 8;
  device.channels = Array.from({ length: 8 }, (_, index) => ({ index, calibration_valid: index !== 4 && index !== 5,
    ...(index >= 6 && { workbench_label: `输入 ${index - 1}` }) }));
  return status;
}

test('six-channel modal renders physical channel names and submits ordered roles and manual primary once', async () => {
  const reading = Promise.withResolvers();
  const saving = Promise.withResolvers();
  const writes = [];
  const current = sixChannelInput(inputConfigStatus());
  const backend = inputConfigFixture((method, params) => {
    if (method === 'config.input_status') return reading.promise;
    assert.equal(method, 'config.update_input');
    writes.push(params);
    return saving.promise;
  });
  await withMountedPage(inputConfigPage(), backend, async (document, window) => {
    await inputClick(goldenButton(document, '录音输入'));
    const modal = document.querySelector('.config-input-modal');
    assert.match(modal.textContent, /正在读取录音输入…/);
    assert.equal(goldenButton(modal, '保存').disabled, true);
    await React.act(async () => reading.resolve({ ok: true, value: current }));
    assert.match(modal.querySelector('legend').textContent, /通道选择（已选 6 \/ 6 路，勾选物理通道）/);
    assert.deepEqual(inputOrder(modal), ['CH1', 'CH2', 'CH3', 'CH4', 'CH7', 'CH8']);
    for (const n of [5, 6]) {
      assert.equal(channelBox(modal, n).disabled, true);
      assert.match(channelBox(modal, n).closest('label').textContent, /待校准/);
    }
    assert.equal(channelBox(modal, 8).disabled, false);
    assert.match(channelBox(modal, 7).closest('label').textContent, /硬件表：输入 5/);
    assert.match(channelBox(modal, 8).closest('label').textContent, /硬件表：输入 6/);
    assert.match(inputControl(modal, '监听通道').options[8].textContent, /CH8.*输入 6/);
    assert.match(modal.textContent, /仅作用于声学通道，所有振动通道均自动豁免/);
    assert.doesNotMatch(modal.textContent, /交换通道顺序|振动视图通道|PROTOTYPE TOOLBAR|Highlight Changes|Change Manifest/);
    assert.equal(inputControl(modal, primaryInput).disabled, true);
    await inputClick(orderAction(modal, 8, '上移'));
    await inputClick(orderAction(modal, 1, '下移'));
    await inputClick(orderAction(modal, 3, '振动'));
    assert.equal(inputControl(modal, primaryInput).value, '2');
    assert.match(inputControl(modal, primaryInput).selectedOptions[0].textContent, /唯一振动通道自动默认/);
    await inputClick(orderAction(modal, 4, '振动'));
    await changeInputSelect(modal, window, primaryInput, '3');
    assert.match(orderAction(modal, 4, '振动').closest('.config-input-order-row').textContent, /PLC 回传 \/ 主振动/);
    await inputClick(goldenButton(modal, '保存'));
    await React.act(async () => modal.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
    assert.equal(goldenButton(modal, '正在保存…').disabled, true);
    assert.equal(orderAction(modal, 4, '振动').disabled, true);
    assert.deepEqual(writes, [{ config_id: '7', revision: current.revision, input: { ...current.current,
      selected_channels: [1, 0, 2, 3, 7, 6], vibration_channel_indices: [2, 3], vibration_view_channel_index: 3,
      clear_incompatible_golden: false } }]);
    await React.act(async () => saving.resolve({ ok: true, value: { config_id: '7', changed: true, warnings: [] } }));
    assert.equal(document.querySelector('.config-input-modal'), null);
  });
});

test('arming PLC keeps the loaded channel editor visible but locks its controls and saves', async () => {
  const fixture = developConfigEditorFixture(() => assert.fail('armed PLC must not write'));
  sixChannelInput(fixture.input, { vibration_channel_indices: [2, 3], vibration_view_channel_index: 3 });
  const view = locked => React.cloneElement(fixture.page(locked), { status: { ...fixture.page().props.status,
    capabilities: { ...fixture.page().props.status.capabilities, config_channel_metrics_edit: true, golden_config: true } } });
  await withMountedPage(view(false), fixture.backend, async (document, _window, root) => {
    assert.equal(channelBox(document, 1).disabled, false);
    await React.act(async () => root.render(view(true)));
    assert.match(document.querySelector('[data-testid="config-factory-lock-banner"]').textContent, /PLC 自动检测已开启/);
    assert.deepEqual(inputOrder(document), ['CH1', 'CH2', 'CH3', 'CH4', 'CH7', 'CH8']);
    for (const field of [channelBox(document, 1), orderAction(document, 4, '上移'), orderAction(document, 3, '声学'),
      inputControl(document, primaryInput), inputControl(document, '监听通道'), goldenButton(document, '保存配置'),
      goldenButton(document, 'CH4 声学参数'), goldenButton(document, 'CH4 黄金样本')]) assert.equal(field.disabled, true);
    await React.act(async () => root.render(view(false)));
    assert.equal(channelBox(document, 1).disabled, false);
  });
});

test('cold-mounting configuration while PLC is armed loads all six channels in read-only mode', async () => {
  const fixture = developConfigEditorFixture(() => assert.fail('armed PLC must not write'));
  sixChannelInput(fixture.input, { vibration_channel_indices: [2, 3], vibration_view_channel_index: 3 });
  await withMountedPage(fixture.page(true), fixture.backend, async document => {
    assert.deepEqual(fixture.calls, [['config.input_status', { config_id: fixture.id }]]);
    assert.match(document.querySelector('[data-testid="config-factory-lock-banner"]').textContent, /PLC 自动检测已开启/);
    assert.deepEqual(inputOrder(document), ['CH1', 'CH2', 'CH3', 'CH4', 'CH7', 'CH8']);
    const boxes = [...document.querySelectorAll('.develop-config-channel-choices input')];
    assert.deepEqual(boxes.map(box => box.checked), [true, true, true, true, false, false, true, true]);
    assert.ok(boxes.every(box => box.disabled));
    assert.equal(document.querySelectorAll('.develop-config-channel-row .role-pill-vibration').length, 2);
    assert.equal(inputControl(document, primaryInput).value, '3');
    for (const control of [orderAction(document, 4, '声学'), orderAction(document, 4, '上移'), orderAction(document, 4, '移除'),
      inputControl(document, primaryInput), inputControl(document, '监听通道'), goldenButton(document, '保存配置')]) assert.equal(control.disabled, true);
  });
});

for (const method of ['checkbox', 'remove button']) {
  test(`removing the last acoustic channel by ${method} promotes the first remaining channel`, async () => {
    const fixture = developConfigEditorFixture(({ input }) => {
      fixture.input.current = input.input;
      return goldenSuccess({ config_id_exact: fixture.id, changed: true, warnings: [] });
    });
    fixture.input.current = { ...originalInput, selected_channels: [0, 2, 1], vibration_channel_indices: [2, 1], vibration_view_channel_index: 2 };
    await withMountedPage(fixture.page(), fixture.backend, async document => {
      await inputClick(method === 'checkbox' ? channelBox(document, 1) : orderAction(document, 1, '移除'));
      assert.deepEqual(inputOrder(document), ['CH3', 'CH2']);
      assert.equal(orderAction(document, 3, '声学').getAttribute('aria-pressed'), 'true');
      assert.equal(orderAction(document, 2, '振动').getAttribute('aria-pressed'), 'true');
      assert.equal(inputControl(document, primaryInput).value, '1');
      await inputClick(goldenButton(document, '保存配置'));
      assert.deepEqual(fixture.calls.filter(([method]) => method === 'config.update_develop_global'), [
        ['config.update_develop_global', { config_id: fixture.id, input: { revision: fixture.input.revision, input: { ...originalInput,
          selected_channels: [2, 1], vibration_channel_indices: [1], vibration_view_channel_index: 1,
          clear_incompatible_golden: false, expected_hardware_revision: '3' } } }],
      ]);
      await inputClick(orderAction(document, 3, '移除'));
      assert.equal(orderAction(document, 2, '声学').getAttribute('aria-pressed'), 'true');
      assert.equal(inputControl(document, primaryInput).value, '');
      await inputClick(channelBox(document, 2));
      assert.deepEqual(inputOrder(document), []);
      assert.equal(inputControl(document, primaryInput).disabled, true);
      assert.equal(goldenButton(document, '保存配置').disabled, true);
    });
  });
}

test('develop channel editor validates the last acoustic lane and reconciles primary selection on changes', async () => {
  const fixture = developConfigEditorFixture(() => assert.fail('invalid edit must not write'));
  sixChannelInput(fixture.input, { selected_channels: [2, 3, 5], vibration_channel_indices: [2, 3], vibration_view_channel_index: 3 });
  await withMountedPage(fixture.page(), fixture.backend, async (document) => {
    assert.equal(document.querySelectorAll('.develop-config-channel-row .role-pill-vibration').length, 2);
    assert.match(document.querySelector('.develop-config-channel-row .plc-tag').parentElement.textContent, /CH4.*PLC 回传/);
    assert.match(document.body.textContent, /所选物理通道 CH6.*校准/);
    await inputClick(orderAction(document, 6, '振动'));
    assert.match(document.querySelector('[role="alert"]').textContent, /至少保留 1 路声学通道.*CH6/);
    assert.equal(orderAction(document, 6, '声学').getAttribute('aria-pressed'), 'true');
    await inputClick(orderAction(document, 4, '声学'));
    const primary = inputControl(document, primaryInput);
    assert.equal(primary.value, '2');
    assert.equal(document.querySelector('[role="alert"]'), null);
    await inputClick(orderAction(document, 3, '移除'));
    assert.equal(primary.disabled, true);
    assert.match(primary.textContent, /未标记振动通道/);
    await inputClick(channelBox(document, 4));
    await inputClick(channelBox(document, 6));
    assert.match(document.body.textContent, /尚未勾选任何通道/);
    assert.match(document.body.textContent, /请先选择输入设备及录音通道/);
    assert.equal(goldenButton(document, '保存配置').disabled, true);
  });
});

test('capture high-pass status defaults to ON and 20 Hz when omitted and round-trips booleans and cutoffs', async () => {
  const { readInputStatus } = await server.ssrLoadModule('/src/ConfigInputDialog.tsx');
  const { capture_highpass_20hz_enabled, capture_highpass_cutoff_hz, ...legacyCurrent } = originalInput;
  const read = current => readInputStatus(inputConfigStatus({ current }), '7', false);
  assert.equal(read(legacyCurrent)?.current.capture_highpass_20hz_enabled, true);
  assert.equal(read(legacyCurrent)?.current.capture_highpass_cutoff_hz, 20);
  for (const enabled of [false, true]) {
    assert.equal(read({ ...legacyCurrent, capture_highpass_20hz_enabled: enabled })?.current.capture_highpass_20hz_enabled, enabled);
  }
  for (const cutoff of [5, 20, 120.5, 2000]) {
    assert.equal(read({ ...legacyCurrent, capture_highpass_cutoff_hz: cutoff })?.current.capture_highpass_cutoff_hz, cutoff);
  }
});

test('capture high-pass status rejects an explicitly undefined key', async () => {
  const { readInputStatus } = await server.ssrLoadModule('/src/ConfigInputDialog.tsx');
  assert.equal(readInputStatus(inputConfigStatus({ current: { ...originalInput, capture_highpass_20hz_enabled: undefined } }), '7', false), null);
  assert.equal(readInputStatus(inputConfigStatus({ current: { ...originalInput, capture_highpass_cutoff_hz: undefined } }), '7', false), null);
});

test('capture high-pass status rejects malformed explicit values', async () => {
  const { readInputStatus } = await server.ssrLoadModule('/src/ConfigInputDialog.tsx');
  for (const value of [null, 'false', 0]) {
    const current = { ...originalInput, capture_highpass_20hz_enabled: value };
    assert.equal(readInputStatus(inputConfigStatus({ current }), '7', false), null);
  }
  for (const cutoff of [null, '20', 0, 4.99, 2000.01, Number.NaN, Number.POSITIVE_INFINITY]) {
    const current = { ...originalInput, capture_highpass_cutoff_hz: cutoff };
    assert.equal(readInputStatus(inputConfigStatus({ current }), '7', false), null);
  }
});

test('capture high-pass bypass requires a toggle or cutoff change and identical parsed input settings without golden clearance', async () => {
  const { readInputStatus, inputDraftFrom, prepareConfigInputEdit } = await server.ssrLoadModule('/src/ConfigInputDialog.tsx');
  const status = inputConfigStatus();
  status.devices[0].incompatible_golden = 1;
  const snapshot = readInputStatus(status, '7', false);
  const draft = inputDraftFrom(snapshot.current, false);
  const toggled = { ...draft, capture_highpass_20hz_enabled: false, monitor_gain_db: '0.00' };
  const retuned = { ...draft, capture_highpass_cutoff_hz: '120', monitor_gain_db: '0.00' };
  const prepare = edit => prepareConfigInputEdit(snapshot, edit, false);
  assert.equal(prepare(toggled)?.input.clear_incompatible_golden, false);
  assert.equal(prepare(retuned)?.input.clear_incompatible_golden, false);
  assert.equal(prepare(retuned)?.input.capture_highpass_cutoff_hz, 120);
  for (const badCutoff of ['', '4', '2001']) {
    assert.equal(prepare({ ...draft, capture_highpass_cutoff_hz: badCutoff }), null);
  }
  assert.equal(prepare(draft), null, 'a no-op does not bypass golden confirmation');
  for (const change of [{ monitor_gain_db: '-3' }, { monitor_channel_index: null }, { vibration_view_channel_index: null }]) {
    assert.equal(prepare({ ...toggled, ...change }), null, `must confirm golden clearance for ${JSON.stringify(change)}`);
    assert.equal(prepare({ ...retuned, ...change }), null, `must confirm golden clearance for ${JSON.stringify(change)}`);
  }
  assert.equal(prepare({ ...toggled, clear_incompatible_golden: true })?.input.clear_incompatible_golden, true);
});

test('legacy capture high-pass saves OFF, ON, and custom cutoff with unchanged channels after the catalog shrinks from four to two', async () => {
  const { capture_highpass_20hz_enabled, capture_highpass_cutoff_hz, ...legacyCurrent } = originalInput;
  const current = { ...legacyCurrent, selected_channels: [3, 0], vibration_view_channel_index: 3, monitor_channel_index: 3 };
  const [device, alternate] = inputConfigStatus().devices;
  const devices = [{ ...device, channel_count: 2, channels: device.channels.slice(0, 2) }, alternate];
  const writes = [];
  let saved = current;
  const backend = inputConfigFixture(async (method, params) => {
    if (method === 'config.input_status') return { ok: true, value: inputConfigStatus({ current: saved, devices, revision: `rev-${writes.length}` }) };
    assert.equal(method, 'config.update_input');
    writes.push(params);
    saved = params.input;
    return { ok: true, value: { config_id: '7', changed: true, warnings: [] } };
  });
  await withMountedPage(inputConfigPage(), backend, async (document, window, root) => {
    const click = (scope, name) => React.act(async () => goldenButton(scope, name).click());
    const open = async () => {
      await click(document, '录音输入');
      return document.querySelector('.config-input-modal');
    };
    let dialog = await open();
    let checkbox = assertCaptureHighpassControl(dialog, ['CH4（当前硬件无此通道）（唯一振动通道自动默认）']);
    let cutoffField = inputControl(dialog, captureHighpassCutoffLabel);
    assert.equal(checkbox.checked, true);
    assert.equal(checkbox.disabled, false);
    assert.equal(cutoffField.value, '20');
    assert.equal(cutoffField.disabled, false);
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => checkbox.click());
    assert.equal(checkbox.checked, false);
    assert.equal(cutoffField.disabled, true);
    await inputClick(orderAction(dialog, 4, '下移'));
    assert.equal(goldenButton(dialog, '保存').disabled, true, 'a real input edit still validates the stale channels');
    await inputClick(orderAction(dialog, 4, '上移'));
    assert.equal(goldenButton(dialog, '保存').disabled, false);
    await click(dialog, '保存');

    dialog = await open();
    checkbox = inputControl(dialog, captureHighpassLabel);
    cutoffField = inputControl(dialog, captureHighpassCutoffLabel);
    assert.equal(checkbox.checked, false);
    assert.equal(cutoffField.disabled, true);
    await React.act(async () => root.render(inputConfigPage({ phase: 'idle', resources_busy: true })));
    assert.equal(checkbox.disabled, true);
    await React.act(async () => checkbox.click());
    assert.equal(checkbox.checked, false);
    await React.act(async () => root.render(inputConfigPage()));
    assert.equal(checkbox.disabled, false);
    await React.act(async () => checkbox.click());
    assert.equal(checkbox.checked, true);
    assert.equal(cutoffField.disabled, false);
    await React.act(async () => {
      const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
      setter.call(cutoffField, '100'); cutoffField.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    await click(dialog, '保存');

    assert.deepEqual(writes, [
      { config_id: '7', revision: 'rev-0', input: { ...current, vibration_channel_indices: [3], capture_highpass_20hz_enabled: false, capture_highpass_cutoff_hz: 20, clear_incompatible_golden: false } },
      { config_id: '7', revision: 'rev-1', input: { ...current, vibration_channel_indices: [3], capture_highpass_20hz_enabled: true, capture_highpass_cutoff_hz: 100, clear_incompatible_golden: false } },
    ]);
    assert.equal(document.querySelector('.config-input-modal'), null);
  });
});

test('legacy capture high-pass preserves seven saved channels until the user reselects recording channels', async () => {
  const { current, devices } = sixChannelInput(inputConfigStatus(), { selected_channels: [0, 1, 3, 4, 5, 6, 7],
    vibration_channel_indices: [3, 7], vibration_view_channel_index: 3 });
  const writes = [];
  let saved = current;
  const backend = inputConfigFixture(async (method, params) => {
    if (method === 'config.input_status') return { ok: true, value: inputConfigStatus({ current: saved, devices, revision: `rev-${writes.length}` }) };
    assert.equal(method, 'config.update_input');
    writes.push(params);
    saved = params.input;
    return { ok: true, value: { config_id: '7', changed: true, warnings: [] } };
  });
  await withMountedPage(inputConfigPage(), backend, async document => {
    const open = async () => {
      await inputClick(goldenButton(document, '录音输入'));
      return document.querySelector('.config-input-modal');
    };
    let dialog = await open();
    const save = () => goldenButton(dialog, '保存');
    const highpass = assertCaptureHighpassControl(dialog, ['CH4', 'CH8（硬件表：输入 6）']);
    assert.match(dialog.textContent, /原配置含多于六路录音通道/);
    assert.deepEqual(inputOrder(dialog), ['CH1', 'CH2', 'CH4', 'CH5', 'CH6', 'CH7', 'CH8']);
    assert.equal(channelBox(dialog, 3).disabled, true);
    assert.equal(channelBox(dialog, 4).disabled, false);
    assert.equal(save().disabled, true);
    await inputClick(highpass);
    assert.equal(save().disabled, false, 'a filter-only change can save the untouched seven-channel selection');
    await inputClick(orderAction(dialog, 7, '上移'));
    assert.equal(save().disabled, true, 'a channel edit may not save an oversized selection');
    await inputClick(orderAction(dialog, 7, '下移'));
    await inputClick(save());
    const preserved = { ...current, capture_highpass_20hz_enabled: false, clear_incompatible_golden: false };
    assert.deepEqual(writes, [{ config_id: '7', revision: 'rev-0', input: preserved }]);

    dialog = await open();
    await inputClick(inputControl(dialog, captureHighpassLabel));
    for (const index of current.selected_channels) await inputClick(channelBox(dialog, index + 1));
    assert.equal(save().disabled, true, 'a channel edit with no recording channels cannot be saved');
    await inputClick(channelBox(dialog, 1));
    assert.deepEqual(inputOrder(dialog), ['CH1']);
    await inputClick(channelBox(dialog, 4));
    assert.equal(save().disabled, false);
    await inputClick(save());
    assert.deepEqual(writes[1], { config_id: '7', revision: 'rev-1', input: {
      ...preserved, selected_channels: [0, 3], vibration_channel_indices: [], vibration_view_channel_index: null, capture_highpass_20hz_enabled: true,
    } });
  });
});

test('recording input saves physical channel order, preserves the follow-first monitor choice, and confirms incompatible golden bindings', async () => {
  const writes = [];
  const backend = inputConfigFixture(async (method, params) => {
    if (method === 'config.input_status') { assert.deepEqual(params, { config_id: '7' }); return { ok: true, value: inputConfigStatus() }; }
    assert.equal(method, 'config.update_input');
    writes.push(params);
    if (writes.length === 1) return { ok: false, error: { code: 'STORAGE_BUSY', message: '存储繁忙。', requestMayHaveBeenSent: false } };
    return { ok: true, value: { config_id: '7', changed: true, warnings: ['已清除不兼容的黄金样本绑定。'] } };
  });
  await withMountedPage(inputConfigPage(), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '录音输入').click(); });
    const dialog = document.querySelector('.config-input-modal');
    assert.equal(dialog.querySelector('h2').textContent, '录音输入');
    assert.match(dialog.querySelector('legend').textContent, /通道选择（已选 2 \/ 6 路/);
    assert.deepEqual(inputOrder(dialog), ['CH3', 'CH1']);
    assert.equal(channelBox(dialog, 3).checked, true);
    assert.equal(channelBox(dialog, 1).checked, true);
    await changeInputSelect(dialog, window, '受管输入硬件', alternateInputId);
    assert.match(dialog.textContent, /完成本机绑定后开始录音/);
    assert.match(dialog.textContent, /依赖黄金样本的判定项将保持待判定/);
    assert.deepEqual(inputOrder(dialog), []);
    await inputClick(channelBox(dialog, 2));
    assert.deepEqual(inputOrder(dialog), ['CH2'], 'each physical channel has one checkbox and one slot');
    await inputClick(channelBox(dialog, 1));
    await inputClick(orderAction(dialog, 2, '振动'));
    await inputClick(orderAction(dialog, 2, '下移'));
    assert.match(dialog.textContent, /所选物理通道 CH2 尚未完成可信校准/);
    assert.equal(inputControl(dialog, primaryInput).value, '1');
    assert.equal(inputControl(dialog, '监听通道').value, '');
    await React.act(async () => {
      const field = inputControl(dialog, '监听增益（dB）');
      const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
      setter.call(field, '-5.5'); field.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    const confirmation = inputControl(dialog, '清除不兼容的黄金样本绑定');
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { confirmation.click(); });
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.match(dialog.textContent, /存储繁忙/);
    assert.equal(confirmation.checked, true);
    assert.deepEqual(inputOrder(dialog), ['CH1', 'CH2']);
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    const expected = { config_id: '7', revision: 'input-rev-1', input: {
      hardware_id: alternateInputId, selected_channels: [0, 1], vibration_channel_indices: [1], vibration_view_channel_index: 1,
      monitor_channel_index: null, monitor_gain_db: -5.5, capture_highpass_20hz_enabled: true, capture_highpass_cutoff_hz: 20, clear_incompatible_golden: true,
    } };
    assert.deepEqual(writes, [expected, expected]);
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.match(document.body.textContent, /录音输入已保存/);
    assert.match(document.body.textContent, /已清除不兼容的黄金样本绑定/);
  });
});

test('recording input requires a fresh snapshot after a stale save and can explicitly unbind hardware', async () => {
  let reads = 0;
  const writes = [];
  const backend = inputConfigFixture(async (method, params) => {
    if (method === 'config.input_status') {
      reads += 1;
      return { ok: true, value: reads === 1 ? inputConfigStatus() : inputConfigStatus({ revision: 'input-rev-2', current: { ...originalInput, selected_channels: [1, 2], monitor_gain_db: -3 } }) };
    }
    assert.equal(method, 'config.update_input');
    writes.push(params);
    if (writes.length === 1) return { ok: false, error: { code: 'STALE_CONFIG', message: '配置已变更。', requestMayHaveBeenSent: false } };
    return { ok: true, value: { config_id: '7', changed: true, warnings: [] } };
  });
  await withMountedPage(inputConfigPage(), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '录音输入').click(); });
    const dialog = document.querySelector('.config-input-modal');
    await inputClick(orderAction(dialog, 3, '下移'));
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { goldenButton(dialog, '重新读取录音输入').click(); });
    assert.deepEqual(inputOrder(dialog), ['CH2', 'CH3']);
    await changeInputSelect(dialog, window, '受管输入硬件', '');
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.equal(reads, 2);
    assert.deepEqual(writes[0].input.selected_channels, [0, 2]);
    assert.equal(writes[0].input.monitor_channel_index, 0);
    assert.deepEqual(writes[1], { config_id: '7', revision: 'input-rev-2', input: {
      hardware_id: null, selected_channels: [], vibration_channel_indices: [], vibration_view_channel_index: null,
      monitor_channel_index: null, monitor_gain_db: -3, capture_highpass_20hz_enabled: true, capture_highpass_cutoff_hz: 20, clear_incompatible_golden: false,
    } });
    assert.equal(document.querySelector('[role=dialog]'), null);
  });
});

test('recording input verifies an uncertain result without reissuing the save and obeys capture resource gates', async () => {
  const methods = [];
  let listReads = 0;
  const backend = inputConfigFixture(async method => {
    methods.push(method);
    if (method === 'config.input_status') return { ok: true, value: inputConfigStatus() };
    assert.equal(method, 'config.update_input');
    return { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '操作可能仍在执行。', requestMayHaveBeenSent: true } };
  }, () => { listReads += 1; });
  await withMountedPage(inputConfigPage({ phase: 'idle', resources_busy: true }), backend, async (document, _window, root) => {
    assert.equal(goldenButton(document, '录音输入').disabled, true);
    await React.act(async () => { root.render(inputConfigPage({ phase: 'idle' }, '操作员')); });
    assert.equal(goldenButton(document, '录音输入').disabled, true);
    await React.act(async () => { root.render(inputConfigPage()); });
    await React.act(async () => { goldenButton(document, '录音输入').click(); });
    const dialog = document.querySelector('.config-input-modal');
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { goldenButton(dialog, '核对已保存设置').click(); });
    assert.match(dialog.textContent, /以下为当前已保存的录音输入/);
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { goldenButton(dialog, '关闭并刷新').click(); });
    assert.deepEqual(methods, ['config.input_status', 'config.update_input', 'config.input_status']);
    assert.equal(listReads, 2);
    assert.match(document.body.textContent, /请重新打开录音输入/);
  });
});

function developConfigEditorFixture(save) {
  const id = '9007199254740993';
  const initial = { config_name: '原配置', record_duration: 5, analysis_duration: 2, analysis_window_offset_ms: 0,
    allow_incomplete_recording_analysis: 0, updated_time: '2026-11-21 15:00:00' };
  const config = { ...initial, config_id: Number(id), config_id_exact: id, plc_id: 1, selected_channels: '[2,0]' };
  const input = inputConfigStatus({ config_id: id, revision: 'b'.repeat(64) });
  input.devices = input.devices.map((device, index) => ({ ...device, hardware_revision: String(index + 3), incompatible_golden_channels: [] }));
  const plc = { config_id: id, plc_id: '1', revision: 'a'.repeat(64), requires_plc: true,
    profiles: [{ plc_id: '1', name: '原工位', ip: '' }, { plc_id: '9007199254740996', name: '代用工位', ip: '' }] };
  const calls = [];
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: [{ ...config }], total: 1, page: 1, page_size: 50 };
    assert.equal(method, 'config.get');
    assert.deepEqual(params, { config_id: id });
    return { config: { ...config }, channels: [], ai_binding: null };
  };
  backend.invokeConfigInput = async (method, params) => {
    calls.push([method, params]);
    assert.equal(params.config_id, id);
    if (method === 'config.input_status') return { ok: true, value: { ...input } };
    assert.equal(method, 'config.update_develop_global');
    return save(params);
  };
  backend.invokePlcSettings = async (method, params) => {
    calls.push([method, params]);
    assert.equal(method, 'config.plc_status');
    assert.equal(params.config_id, id);
    return { ok: true, value: { ...plc } };
  };
  const leaveGuard = { current: null };
  const page = (locked = false, role = '工程师') => React.createElement(pages.ConfigsPage, { role, leaveGuard, factoryLocked: locked,
    status: { database: { schema: 'develop' }, recording: { phase: 'idle' }, capabilities: { config_input_edit: true, config_plc_edit: true } } });
  return { id, initial, config, input, plc, calls, backend, leaveGuard, page };
}

test('develop readback keeps same-config edits and sub-dialog writes locked through delay, error and validated retry', async () => {
  const fixture = developConfigEditorFixture(() => ({ ok: false,
    error: { code: 'COMMIT_UNCERTAIN', message: '配置写入待核对', requestMayHaveBeenSent: true } }));
  let detail = null;
  let plcRead = null;
  const deletionCalls = [];
  const bridge = async (method, params) => method === 'config.get' && detail ? detail.promise : fixture.backend(method, params);
  Object.assign(bridge, fixture.backend, {
    invokePlcSettings: (...args) => plcRead ? plcRead.promise : fixture.backend.invokePlcSettings(...args),
    invokeDashboardLayout: () => assert.fail('readback must block opening the layout'),
    invokeConfigDeletion: (method, params) => { deletionCalls.push([method, params]); return { ok: false, error: { code: 'TEST', message: 'test' } }; },
  });
  const view = React.cloneElement(fixture.page(), { status: { ...fixture.page().props.status,
    capabilities: { ...fixture.page().props.status.capabilities, config_dashboard_layout_edit: true, config_delete: true } } });
  await withMountedPage(view, bridge, async document => {
    const writes = () => fixture.calls.filter(([method]) => method === 'config.update_develop_global');
    const layout = () => document.querySelector('[data-testid="dashboard-layout-open"]');
    const remove = () => document.querySelector('[data-testid="config-delete-open"]');
    await inputClick(orderAction(document, 3, '下移'));
    await inputClick(layout());
    assert.match(document.body.textContent, /配置写入待核对/);
    assert.equal(layout().disabled, true);
    detail = Promise.withResolvers();
    await inputClick(goldenButton(document, '重新读取配置'));
    assert.equal(layout().disabled, true);
    assert.equal(channelBox(document, 1).disabled, true);
    assert.equal(remove().disabled, true, 'delete must stay locked during readback');
    await inputClick(remove());
    await inputClick(layout());
    await React.act(async () => detail.reject(new Error('暂时无法读取账本')));
    assert.match(document.body.textContent, /暂时无法读取账本/);
    assert.ok(goldenButton(document, '重新读取配置'));
    assert.equal(remove().disabled, true, 'failed readback must not unlock deletion');
    await inputClick(remove());
    assert.deepEqual(deletionCalls, []);
    detail = Promise.withResolvers();
    plcRead = Promise.withResolvers();
    await inputClick(goldenButton(document, '重新读取配置'));
    await React.act(async () => detail.resolve(await fixture.backend('config.get', { config_id: fixture.id })));
    assert.equal(channelBox(document, 1).disabled, true, 'wait for both input and PLC snapshots');
    assert.equal(layout().disabled, true);
    assert.equal(remove().disabled, true);
    await React.act(async () => plcRead.resolve({ ok: true, value: fixture.plc }));
    assert.equal(channelBox(document, 1).disabled, false);
    assert.equal(layout().disabled, false);
    assert.equal(remove().disabled, false);
    assert.deepEqual(deletionCalls, []);
    assert.equal(writes().length, 1);
  });
});

test('readback lock survives leaving and remounting the Config page within the same session', async () => {
  const fixture = developConfigEditorFixture(() => ({ ok: false,
    error: { code: 'COMMIT_UNCERTAIN', message: '配置写入待核对', requestMayHaveBeenSent: true } }));
  const deletionCalls = [];
  const packageWrites = [];
  let failDetail = false;
  let plcRead = null;
  const bridge = async (method, params) => {
    if (method === 'config.get' && failDetail) throw new Error('配置详情临时不可读');
    return fixture.backend(method, params);
  };
  Object.assign(bridge, fixture.backend, {
    invokePlcSettings: (...args) => plcRead ? plcRead.promise : fixture.backend.invokePlcSettings(...args),
    invokeConfigDeletion: (method, params) => { deletionCalls.push([method, params]); return { ok: false, error: { code: 'TEST', message: 'test' } }; },
    invokeConfigPackage: (method, params) => {
      if (method === 'config.package_pick_import') return goldenSuccess({ canceled: false, package: packagePreview({ config_id: fixture.id }) });
      if (method === 'config.package_release') return goldenSuccess({ released: true });
      packageWrites.push([method, params]);
      return { ok: false, error: { code: 'TEST', message: 'test' } };
    },
  });
  const view = React.cloneElement(fixture.page(), { plcLimitReceipts: new Map(), status: { ...fixture.page().props.status,
    capabilities: { ...fixture.page().props.status.capabilities, config_delete: true, config_package_import: true } } });
  await withMountedPage(view, bridge, async (document, window, root) => {
    const button = label => goldenButton(document, label);
    const remove = () => document.querySelector('[data-testid="config-delete-open"]');
    const render = page => React.act(async () => root.render(page));
    const remount = async page => { await render(null); await render(page); };
    await inputClick(orderAction(document, 3, '下移'));
    await inputClick(button('保存配置'));
    assert.match(document.body.textContent, /配置写入待核对/);
    failDetail = true;
    await inputClick(button('重新读取配置'));
    assert.match(document.body.textContent, /配置详情临时不可读/);

    failDetail = false;
    await remount(view);
    assert.equal(remove().disabled, true, 'ordinary mount reads do not clear a failed readback');
    assert.equal(channelBox(document, 1).disabled, true);
    await inputClick(remove());
    await inputClick(button('导入'));
    await inputClick(button('选择 .dy 文件'));
    assert.equal(inputControl(packageDialog(document), '覆盖已有配置').disabled, true);
    await React.act(async () => packageDialog(document).querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
    await inputClick(button('取消'));

    await remount(React.cloneElement(view, { plcLimitReceipts: new Map() }));
    assert.equal(remove().disabled, false, 'a new authenticated session has independent locks');
    await remount(view);
    assert.equal(remove().disabled, true);
    plcRead = Promise.withResolvers();
    await inputClick(button('重新读取配置'));
    assert.equal(remove().disabled, true, 'config and input readback are insufficient without PLC confirmation');
    await React.act(async () => plcRead.resolve(goldenSuccess(fixture.plc)));
    assert.equal(remove().disabled, false);
    assert.equal(channelBox(document, 1).disabled, false);
    await remount(view);
    assert.equal(remove().disabled, false, 'confirmed revision clears the session lock');
    await inputClick(button('导入'));
    await inputClick(button('选择 .dy 文件'));
    assert.equal(inputControl(packageDialog(document), '覆盖已有配置').disabled, false);
    assert.deepEqual(deletionCalls, []);
    assert.deepEqual(packageWrites, []);
    assert.equal(fixture.calls.filter(([method]) => method === 'config.update_develop_global').length, 1);
  });
});

test('package import preview blocks overwriting only the config locked after failed readback', async () => {
  const fixture = developConfigEditorFixture(() => ({ ok: false,
    error: { code: 'STALE_CONFIG', message: '配置已变化', requestMayHaveBeenSent: false } }));
  let failReadback = false;
  let target = fixture.id;
  const applyCalls = [];
  const otherId = '43';
  const bridge = async (method, params) => {
    if (method === 'config.list') {
      const value = await fixture.backend(method, params);
      return packageList([...value.configs, { ...fixture.config, config_id: 43, config_id_exact: otherId, config_name: '其它配置' }]);
    }
    if (method === 'config.get' && params.config_id === otherId) return packageDetail({ ...fixture.config, config_id: 43, config_id_exact: otherId });
    if (method === 'config.get' && failReadback) throw new Error('配置详情临时不可读');
    return fixture.backend(method, params);
  };
  Object.assign(bridge, fixture.backend, {
    invokeConfigInput: (method, params) => params.config_id === otherId
      ? goldenSuccess({ ...fixture.input, config_id: otherId }) : fixture.backend.invokeConfigInput(method, params),
    invokePlcSettings: (method, params) => params.config_id === otherId
      ? goldenSuccess({ ...fixture.plc, config_id: otherId }) : fixture.backend.invokePlcSettings(method, params),
    invokeConfigPackage: (method, params) => {
      if (method === 'config.package_pick_import') return goldenSuccess({ canceled: false, package: packagePreview({ config_id: target }) });
      if (method === 'config.package_release') return goldenSuccess({ released: true });
      assert.equal(method, 'config.package_apply');
      applyCalls.push(params);
      return { ok: false, error: { code: 'STORAGE_BUSY', message: '存储繁忙', requestMayHaveBeenSent: false } };
    },
  });
  const view = React.cloneElement(fixture.page(), { status: { ...fixture.page().props.status,
    capabilities: { ...fixture.page().props.status.capabilities, config_package_import: true } } });
  await withMountedPage(view, bridge, async (document, window) => {
    await inputClick(orderAction(document, 3, '下移'));
    await inputClick(goldenButton(document, '保存配置'));
    failReadback = true;
    await inputClick(goldenButton(document, '重新读取配置'));
    assert.match(document.body.textContent, /配置详情临时不可读/);
    await inputClick(goldenButton(document, '其它配置'));
    assert.equal(document.querySelector('[aria-label="已保存配置"] [aria-pressed="true"]').textContent, '其它配置');
    await inputClick(goldenButton(document, '导入'));
    const dialog = packageDialog(document);
    const pick = () => inputClick(goldenButton(dialog, '选择 .dy 文件'));
    const apply = () => goldenButton(dialog, '确认导入');
    const overwrite = () => inputControl(dialog, '覆盖已有配置');
    await pick();
    assert.equal(overwrite().disabled, true, 'matching a locked config is blocked even while a different config is selected');
    assert.match(dialog.textContent, /重新读取配置/);
    await inputClick(overwrite());
    await React.act(async () => dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })));
    assert.deepEqual(applyCalls, []);
    await inputClick(inputControl(dialog, '保留已有配置'));
    assert.equal(apply().disabled, false, 'keeping the original is not a mutation');
    target = otherId;
    await pick();
    assert.equal(overwrite().disabled, false);
    await inputClick(overwrite());
    await inputClick(apply());
    assert.deepEqual(applyCalls, [{ token: 'package-token', revision: 'rev-1', action: 'overwrite', ai_action: 'reuse' }]);
  });
});

test('develop global save reloads all six physical slots and a non-first primary among five vibration channels', async () => {
  const fixture = developConfigEditorFixture(({ input }) => {
    fixture.input.current = input.input;
    return { ok: true, value: { config_id_exact: fixture.id, changed: true, warnings: [] } };
  });
  sixChannelInput(fixture.input);
  await withMountedPage(fixture.page(), fixture.backend, async (document, window) => {
    await inputClick(orderAction(document, 8, '上移'));
    for (const n of [1, 3, 4, 7, 8]) await inputClick(orderAction(document, n, '振动'));
    await changeInputSelect(document, window, primaryInput, '6');
    await inputClick(goldenButton(document, '保存配置'));
    assert.deepEqual(fixture.calls.filter(([method]) => method === 'config.update_develop_global'), [
      ['config.update_develop_global', { config_id: fixture.id, input: { revision: fixture.input.revision, input: { ...originalInput,
        selected_channels: [0, 1, 2, 3, 7, 6], vibration_channel_indices: [0, 2, 3, 7, 6], vibration_view_channel_index: 6,
        clear_incompatible_golden: false, expected_hardware_revision: '3' } } }],
    ]);
    assert.deepEqual(inputOrder(document), ['CH1', 'CH2', 'CH3', 'CH4', 'CH8', 'CH7']);
    assert.equal(document.querySelectorAll('.develop-config-channel-row .role-pill-vibration').length, 5);
    assert.equal(inputControl(document, primaryInput).value, '6');
    assert.equal(goldenButton(document, '保存配置').disabled, true);
    assert.equal(fixture.calls.filter(([method]) => method === 'config.input_status').length, 2);
  });
});

test('shrinking six to four autosaves the exact global input and surfaces the layout repair warning', async () => {
  const warning = '已修复超出录音通道数量的结果面板绑定。';
  const fixture = developConfigEditorFixture(({ input }) => {
    fixture.input.current = input.input;
    return { ok: true, value: { config_id_exact: fixture.id, changed: true, warnings: [warning] } };
  });
  sixChannelInput(fixture.input, { vibration_channel_indices: [2, 3], vibration_view_channel_index: 3 });
  const view = React.cloneElement(fixture.page(), { status: { ...fixture.page().props.status, capabilities: {
    ...fixture.page().props.status.capabilities, config_dashboard_layout_edit: true, config_channel_metrics_edit: true, golden_config: true,
  } } });
  fixture.backend.invokeDashboardLayout = async method => {
    assert.equal(method, 'config.dashboard_layout_status');
    return { ok: true, value: { config_id: fixture.id, revision: 'repaired', layout: null, uses_default: true,
      selected_channels: [0, 1, 2, 3], vibration_channels: [2, 3], vibration_channel: 3 } };
  };
  await withMountedPage(view, fixture.backend, async document => {
    const rows = document.querySelectorAll('.develop-config-channel-row');
    assert.equal(rows.length, 6);
    assert.match(rows[5].textContent, /通道 6 · CH8.*输入 6.*声学通道.*CH8 声学参数.*CH8 黄金样本/);
    assert.match(rows[3].textContent, /CH4.*振动通道.*PLC 回传/);
    await inputClick(orderAction(document, 8, '移除'));
    await inputClick(orderAction(document, 7, '移除'));
    await inputClick(document.querySelector('[data-testid="dashboard-layout-open"]'));
    assert.ok(document.querySelector('[data-testid="dashboard-layout-dialog"]'));
    assert.match(document.querySelector('.develop-config-header-notices').textContent, new RegExp(warning));
    assert.match(document.querySelector('[data-testid="dashboard-layout-dialog"]').textContent, new RegExp(warning));
    assert.deepEqual(fixture.calls.filter(([method]) => method === 'config.update_develop_global'), [
      ['config.update_develop_global', { config_id: fixture.id, input: { revision: fixture.input.revision, input: { ...originalInput,
        selected_channels: [0, 1, 2, 3], vibration_channel_indices: [2, 3], vibration_view_channel_index: 3,
        clear_incompatible_golden: false, expected_hardware_revision: '3' } } }],
    ]);
  });
});

test('develop capture high-pass cannot save when the saved device is missing from the catalog', async () => {
  const { input, calls, backend, page } = developConfigEditorFixture(() => assert.fail('must not save with no hardware revision'));
  input.devices = input.devices.filter(device => device.hardware_id !== input.current.hardware_id);
  await withMountedPage(page(), backend, async document => {
    const scope = document.querySelector('.develop-config-audio-fields');
    const device = inputControl(scope, '受管输入硬件');
    const highpass = inputControl(scope, captureHighpassLabel);
    const save = goldenButton(document, '保存配置');
    assert.equal(device.value, input.current.hardware_id);
    assert.equal(device.selectedOptions[0].disabled, true);
    assert.equal(highpass.checked, true);
    await React.act(async () => highpass.click());
    assert.equal(highpass.checked, false);
    assert.equal(save.disabled, true);
    await React.act(async () => save.click());
    assert.equal(calls.some(([method]) => method === 'config.update_develop_global'), false);
  });
});

test('develop capture high-pass saves OFF and ON despite an existing incompatible golden and survives a device switch', async () => {
  const fixture = developConfigEditorFixture(async ({ input }) => {
    fixture.input.current = input.input;
    return { ok: true, value: { config_id_exact: fixture.id, changed: true, warnings: [] } };
  });
  const { id, input, calls, backend, page } = fixture;
  input.devices[0].incompatible_golden_channels = [2];
  input.devices[1].incompatible_golden_channels = [0];
  await withMountedPage(page(), backend, async (document, window) => {
    const scope = document.querySelector('.develop-config-audio-fields');
    const highpass = assertCaptureHighpassControl(scope, ['CH3（唯一振动通道自动默认）']);
    const save = () => goldenButton(document, '保存配置');
    const click = element => React.act(async () => element.click());
    assert.equal(highpass.checked, true);
    assert.equal(save().disabled, true);
    for (const enabled of [false, true]) {
      await click(highpass);
      assert.equal(highpass.checked, enabled);
      assert.equal(inputControl(scope, '清除不兼容的黄金样本绑定').checked, false);
      assert.equal(save().disabled, false);
      await click(save());
      assert.equal(highpass.checked, enabled);
      assert.equal(save().disabled, true);
    }
    const writes = () => calls.filter(([method]) => method === 'config.update_develop_global');
    assert.deepEqual(writes(), [false, true].map(enabled => ['config.update_develop_global', { config_id: id,
      input: { revision: input.revision, input: { ...originalInput, vibration_channel_indices: [2], capture_highpass_20hz_enabled: enabled,
        expected_hardware_revision: '3', clear_incompatible_golden: false } },
    }]));

    await click(highpass);
    await click(orderAction(scope, 3, '下移'));
    assert.equal(save().disabled, true, 'changing the recording order still needs golden confirmation');
    await changeInputSelect(scope, window, '受管输入硬件', alternateInputId);
    assert.equal(highpass.checked, false);
    await click(channelBox(scope, 1));
    assert.equal(save().disabled, true, 'changing the device still needs golden confirmation');
    await click(inputControl(scope, '清除不兼容的黄金样本绑定'));
    assert.equal(save().disabled, false);
    await click(save());
    assert.deepEqual(writes()[2], ['config.update_develop_global', { config_id: id, input: { revision: input.revision, input: {
      hardware_id: alternateInputId, expected_hardware_revision: '4', selected_channels: [0], vibration_channel_indices: [], vibration_view_channel_index: null,
      monitor_channel_index: null, monitor_gain_db: 0, capture_highpass_20hz_enabled: false, capture_highpass_cutoff_hz: 20, clear_incompatible_golden: true,
    } } }]);
  });
});

test('develop configuration saves timing, physical channel order, and exact PLC binding in one request', async () => {
  let finish;
  const fixture = developConfigEditorFixture(async request => new Promise(resolve => {
    finish = () => {
      fixture.config.config_name = request.timing.config_name;
      fixture.config.analysis_window_offset_ms = request.timing.timing.analysis_window_offset_ms;
      fixture.input.current = request.input.input;
      fixture.plc.plc_id = request.plc.plc_id;
      resolve({ ok: true, value: { config_id_exact: fixture.id, changed: true, warnings: ['已核对新通道。'] } });
    };
  }));
  const { id, initial, input, plc, calls, backend, page, leaveGuard } = fixture;
  await withMountedPage(page(), backend, async (document, window) => {
    const root = document.querySelector('.develop-config-editor');
    const boxes = () => [...root.querySelectorAll('.develop-config-channel-choices input')];
    const plcSelect = () => document.querySelector('[aria-labelledby="develop-config-plc"] select');
    const setValue = async (label, value) => React.act(async () => {
      const field = inputControl(root, label);
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(field, value);
      field.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    const saved = () => calls.filter(([method]) => method === 'config.update_develop_global');
    assert.deepEqual(boxes().map(box => box.checked), [true, false, true]);
    assert.equal(plcSelect().options[0].disabled, true);
    assert.equal(goldenButton(document, '保存配置').disabled, true);
    await React.act(async () => boxes()[2].click());
    await React.act(async () => boxes()[1].click());
    await inputClick(orderAction(root, 2, '振动'));
    await changeImportedField(window, plcSelect(), plc.profiles[1].plc_id);
    await setValue('配置名称', '新版配置');
    await setValue('起始分析时间（毫秒）', '200');
    assert.deepEqual(saved(), []);
    await React.act(async () => {
      goldenButton(document, '保存配置').click();
      root.dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true }));
    });
    assert.deepEqual(saved(), [['config.update_develop_global', { config_id: id,
      timing: { config_name: '新版配置', expected: initial, timing: { record_seconds: '5', analysis_seconds: '2',
        analysis_window_offset_ms: 200, allow_incomplete_recording_analysis: false } },
      input: { revision: input.revision, input: { hardware_id: '23', expected_hardware_revision: '3', selected_channels: [0, 1],
        vibration_channel_indices: [1], vibration_view_channel_index: 1, monitor_channel_index: 0, monitor_gain_db: 0, capture_highpass_20hz_enabled: true, capture_highpass_cutoff_hz: 20,
        clear_incompatible_golden: false } },
      plc: { revision: plc.revision, plc_id: plc.profiles[1].plc_id },
    }]]);
    assert.equal(plcSelect().disabled, true);
    assert.equal(inputControl(root, captureHighpassLabel).disabled, true);
    assert.equal(goldenButton(document, '正在保存…').disabled, true);
    let navigated = false;
    await React.act(async () => leaveGuard.current(() => { navigated = true; }));
    assert.equal(navigated, false);
    assert.equal(document.querySelector('[role="dialog"]'), null);
    await React.act(async () => finish());
    assert.match(document.querySelector('.success-banner').textContent, /配置已保存.*已核对新通道/);
    assert.equal(plcSelect().value, plc.profiles[1].plc_id);
    assert.equal(goldenButton(document, '保存配置').disabled, true);
    assert.equal(saved().length, 1);
  });
});

test('develop configuration guards inline drafts and re-reads an uncertain save without repeating it', async () => {
  const fixture = developConfigEditorFixture(async () => ({ ok: false,
    error: { code: 'BACKEND_TIMEOUT', message: '配置保存结果待核对。', requestMayHaveBeenSent: true } }));
  const { id, plc, calls, backend, page, leaveGuard } = fixture;
  await withMountedPage(page(true), backend, async (document, window, root) => {
    const field = () => document.querySelector('[aria-labelledby="develop-config-plc"] select');
    const writes = () => calls.filter(([method]) => method === 'config.update_develop_global');
    const click = (label, within = document) => React.act(async () => goldenButton(within, label).click());
    const armedRead = [['config.input_status', { config_id: id }]];
    assert.deepEqual(calls, armedRead);
    await React.act(async () => root.render(page(false, '操作员')));
    assert.deepEqual(calls, armedRead, 'no extra reads or writes as operator');
    await React.act(async () => root.render(page()));
    await changeImportedField(window, field(), plc.profiles[1].plc_id);
    let navigated = false;
    await React.act(async () => leaveGuard.current(() => { navigated = true; }));
    await click('取消', document.querySelector('[role="dialog"]'));
    assert.equal(field().value, plc.profiles[1].plc_id);
    assert.equal(navigated, false);
    await click('取消更改');
    assert.equal(field().value, '1');
    assert.deepEqual(writes(), []);

    await changeImportedField(window, field(), plc.profiles[1].plc_id);
    await click('保存配置');
    assert.deepEqual(writes(), [['config.update_develop_global', { config_id: id, plc: { revision: plc.revision, plc_id: plc.profiles[1].plc_id } }]]);
    assert.equal(field().disabled, true);
    assert.match(document.querySelector('[role="alert"]').textContent, /配置保存结果待核对/);
    assert.equal(goldenButton(document, '保存配置').disabled, true);
    await click('重新读取配置');
    assert.equal(field().value, '1');
    assert.equal(field().disabled, false);
    assert.equal(goldenButton(document, '保存配置').disabled, true);
    assert.equal(writes().length, 1);
    assert.equal(calls.filter(([method]) => method === 'config.plc_status').length, 2);
  });
});

function outputConfigPage(recording = { phase: 'idle' }, { role = '工程师', factoryLocked = false, onOutputUncertain } = {}) {
  return React.createElement(pages.ConfigsPage, { role, factoryLocked, onOutputUncertain,
    status: { recording, capabilities: { config_output_edit: true } } });
}

const outputConfigId = '9007199254740993';

function outputConfigFixture(operation) {
  const config = { config_id: 9007199254740992, config_id_exact: outputConfigId, config_name: '声音输出配置' };
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    assert.equal(method, 'config.get');
    assert.deepEqual(params, { config_id: outputConfigId });
    return { config, channels: [], ai_binding: null };
  };
  backend.invokeConfigOutput = operation;
  return backend;
}

function outputDevice(host, id, rates, name = '同名输出') {
  return { host, id, name, formats: rates.map(([min, max]) => (
    { channels: 2, min_sample_rate: min, max_sample_rate: max, sample_format: 'F32' }
  )) };
}

test('audio output binds the exact same-named endpoint, enforces WASAPI ranges and clears an unavailable binding', async () => {
  const legacy = { device_name: '同名输出', hostapi: 'Windows WASAPI', sample_rate: 44100, device_id: null, state: 'legacy' };
  const first = outputDevice('Wasapi', 'wasapi:output-a', [[48000, 48000]]);
  const second = outputDevice('Wasapi', 'wasapi:output-b', [[44100, 48000], [96000, 192000]]);
  const duplicate = outputDevice('Wasapi', 'wasapi:duplicate', [[48000, 48000]]);
  let devices = [first, second, duplicate, duplicate];
  let saved = { config_id: outputConfigId, revision: 'output-rev-0', output: legacy };
  const calls = [];
  const backend = outputConfigFixture(async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.output_status') return { ok: true, value: saved };
    if (method === 'devices.enumerate_output') { assert.deepEqual(params, { host: 'Wasapi' }); return { ok: true, value: devices }; }
    assert.equal(method, 'config.update_output');
    const revision = params.output === null ? 'output-rev-2' : 'output-rev-1';
    saved = { config_id: outputConfigId, revision, output: params.output === null ? null : {
      device_name: second.name, device_id: params.output.device_id, sample_rate: params.output.sample_rate,
      hostapi: 'WASAPI', state: 'bound',
    } };
    return { ok: true, value: saved };
  });
  await withMountedPage(outputConfigPage(), backend, async (document, window) => {
    const dialog = () => document.querySelector('.config-output-modal');
    const click = (parent, label) => React.act(async () => audioImportButton(parent, label).click());
    const field = name => inputControl(dialog(), name);
    const set = (name, value) => changeImportedField(window, field(name), value);
    await click(document, '音频输出');
    assert.equal(dialog().querySelector('h2').textContent, '音频输出设置');
    assert.deepEqual(calls, [['config.output_status', { config_id: outputConfigId }]]);
    assert.match(dialog().textContent, /旧版设备资料/);
    assert.equal(field('输出模式').value, 'device');
    assert.equal(field('输出设备').value, '');
    assert.equal(audioImportButton(dialog(), '保存音频输出').disabled, true);
    await click(dialog(), '刷新输出设备');
    const options = [...field('输出设备').options];
    assert.ok(options.some(option => option.textContent.includes(first.id)));
    assert.ok(options.some(option => option.textContent.includes(second.id)));
    assert.ok(options.filter(option => option.value === duplicate.id).every(option => option.disabled));
    await set('输出设备', second.id);
    assert.equal(field('输出采样率（Hz）').value, '48000');
    await set('输出采样率（Hz）', '64000');
    assert.match(dialog().textContent, /支持的采样率/);
    assert.equal(audioImportButton(dialog(), '保存音频输出').disabled, true);
    await set('输出采样率（Hz）', '96000');
    await click(dialog(), '保存音频输出');
    assert.deepEqual(calls.at(-1), ['config.update_output', {
      config_id: outputConfigId, revision: 'output-rev-0', output: { host: 'Wasapi', device_id: second.id, sample_rate: 96000 },
    }]);
    assert.equal(dialog(), null);
    assert.match(document.body.textContent, /音频输出设置已保存/);

    devices = [first];
    await click(document, '音频输出');
    assert.match(dialog().textContent, /本机已绑定/);
    assert.equal(field('输出设备').value, second.id);
    assert.equal(field('输出设备').disabled, true);
    await click(dialog(), '刷新输出设备');
    assert.match(dialog().textContent, /已绑定设备当前未出现在可唯一识别的输出列表中/);
    assert.equal(field('输出设备').value, second.id);
    assert.equal(audioImportButton(dialog(), '保存音频输出').disabled, true);
    await set('输出模式', 'default');
    assert.match(dialog().textContent, /保存后将清除指定输出/);
    await click(dialog(), '保存音频输出');
    assert.deepEqual(calls.at(-1), ['config.update_output', { config_id: outputConfigId, revision: 'output-rev-1', output: null }]);
    assert.equal(dialog(), null);
  });
});

test('audio output keeps ASIO rates discrete and reconciles an uncertain exact update through read-only status', async () => {
  const asio = outputDevice('Asio', 'asio:stable', [[44100, 44100], [48000, 48000], [96000, 192000]]);
  let saved = { config_id: outputConfigId, revision: 'output-rev-1', output: null };
  let writes = 0;
  const calls = [];
  const backend = outputConfigFixture(async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.output_status') {
      assert.deepEqual(params, { config_id: outputConfigId });
      return { ok: true, value: saved };
    }
    if (method === 'devices.enumerate_output') {
      assert.deepEqual(params, { host: 'Asio' });
      return { ok: true, value: [asio] };
    }
    assert.equal(method, 'config.update_output');
    writes += 1;
    assert.deepEqual(params, { config_id: outputConfigId, revision: `output-rev-${writes}`,
      output: { host: 'Asio', device_id: asio.id, sample_rate: 44100 } });
    if (writes === 1) {
      saved = { ...saved, revision: 'output-rev-2' };
      return { ok: false, error: { code: 'STALE_CONFIG', message: '配置已经变化。', requestMayHaveBeenSent: false } };
    }
    saved = { ...saved, revision: 'output-rev-3',
      output: { state: 'bound', hostapi: 'ASIO', device_name: asio.name, device_id: asio.id, sample_rate: 44100 } };
    return { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '保存回执丢失。', requestMayHaveBeenSent: true } };
  });
  await withMountedPage(outputConfigPage(undefined, { factoryLocked: true }), backend, async (document, window, root) => {
    const dialog = () => document.querySelector('.config-output-modal');
    const click = (parent, label) => React.act(async () => audioImportButton(parent, label).click());
    const field = name => inputControl(dialog(), name);
    const set = (name, value) => changeImportedField(window, field(name), value);
    assert.equal(audioImportButton(document, '音频输出').disabled, true);
    await React.act(async () => root.render(outputConfigPage(undefined, { role: '操作员' })));
    assert.equal(audioImportButton(document, '音频输出').disabled, true);
    assert.deepEqual(calls, []);
    await React.act(async () => root.render(outputConfigPage()));
    await click(document, '音频输出');
    async function selectAsio() {
      assert.equal(field('输出模式').value, 'default');
      await set('输出模式', 'device');
      await set('输出驱动', 'Asio');
      await click(dialog(), '刷新输出设备');
      await set('输出设备', asio.id);
      assert.deepEqual([...field('输出采样率（Hz）').options].map(option => option.value), ['', '44100', '48000']);
      await set('输出采样率（Hz）', '44100');
    }
    await selectAsio();
    await click(dialog(), '保存音频输出');
    assert.equal(audioImportButton(dialog(), '保存音频输出').disabled, true);
    await click(dialog(), '重新读取音频输出');
    await selectAsio();
    const save = audioImportButton(dialog(), '保存音频输出');
    await React.act(async () => { save.click(); save.click(); });
    assert.equal(writes, 2);
    assert.equal(audioImportButton(dialog(), '保存音频输出').disabled, true);
    const before = calls.length;
    await React.act(async () => root.render(outputConfigPage({ phase: 'idle', resources_busy: true })));
    assert.equal(audioImportButton(dialog(), '核对音频输出').disabled, true);
    await click(dialog(), '核对音频输出');
    assert.equal(calls.length, before);
    await React.act(async () => root.render(outputConfigPage()));
    await click(dialog(), '核对音频输出');
    assert.deepEqual(calls.slice(before), [['config.output_status', { config_id: outputConfigId }]]);
    assert.match(dialog().textContent, /以下为当前已保存的音频输出/);
    assert.match(dialog().textContent, /ASIO · 44100 Hz/);
    assert.equal(audioImportButton(dialog(), '保存音频输出').disabled, true);
    await click(dialog(), '完成');
    assert.equal(dialog(), null);
    assert.equal(writes, 2);
  });
});

test('scan trigger settings protect the exact revision, legacy schema and uncertain save', async () => {
  const configId = '9007199254740993';
  const config = { config_id: 9007199254740992, config_id_exact: configId, config_name: '扫码配置' };
  const render = (recording = { phase: 'idle' }, role = '工程师', factoryLocked = false) => React.createElement(pages.ConfigsPage, {
    role, factoryLocked, status: { recording, capabilities: { config_scan_edit: true } },
  });
  const calls = [];
  let snapshot = { config_id: configId, available: false, enabled: false, revision: null };
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    assert.equal(method, 'config.get');
    assert.deepEqual(params, { config_id: configId });
    return { config, channels: [], ai_binding: null };
  };
  backend.invokeConfigScan = async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.scan_status') {
      assert.deepEqual(params, { config_id: configId });
      return { ok: true, value: snapshot };
    }
    assert.equal(method, 'config.update_scan');
    if (params.revision === 'rev-1') {
      assert.deepEqual(params, { config_id: configId, enabled: true, revision: 'rev-1' });
      snapshot = { ...snapshot, revision: 'rev-2' };
      return { ok: false, error: { code: 'STALE_CONFIG', message: '配置已变更', requestMayHaveBeenSent: false } };
    }
    assert.deepEqual(params, { config_id: configId, enabled: true, revision: 'rev-2' });
    snapshot = { ...snapshot, revision: 'rev-3', enabled: true };
    return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '保存回执丢失', requestMayHaveBeenSent: false } };
  };
  await withMountedPage(render(undefined, '操作员'), backend, async (document, _window, root) => {
    const open = () => audioImportButton(document, '扫码触发');
    const dialog = () => document.querySelector('[aria-labelledby="scan-trigger-title"]');
    const button = name => audioImportButton(dialog(), name);
    const click = name => React.act(async () => button(name).click());
    assert.equal(open().disabled, true);
    await React.act(async () => root.render(render(undefined, '工程师', true)));
    assert.equal(open().disabled, true);
    assert.deepEqual(calls, []);
    await React.act(async () => root.render(render()));
    await React.act(async () => open().click());
    assert.match(dialog().textContent, /缺少扫码触发字段/);
    assert.equal(button('保存扫码触发').disabled, true);
    await click('取消');
    snapshot = { ...snapshot, available: true, revision: 'rev-1' };
    await React.act(async () => open().click());
    const checkbox = () => dialog().querySelector('input[type=checkbox]');
    await React.act(async () => checkbox().click());
    await click('保存扫码触发');
    assert.equal(button('保存扫码触发').disabled, true);
    await click('重新读取扫码触发');
    assert.equal(checkbox().checked, false);
    await React.act(async () => checkbox().click());
    const save = button('保存扫码触发');
    await React.act(async () => { save.click(); save.click(); });
    assert.equal(button('保存扫码触发').disabled, true);
    const before = calls.length;
    await React.act(async () => root.render(render({ phase: 'idle', resources_busy: true })));
    assert.equal(button('核对扫码触发').disabled, true);
    await click('核对扫码触发');
    assert.equal(calls.length, before);
    await React.act(async () => root.render(render()));
    await click('核对扫码触发');
    assert.equal(checkbox().checked, true);
    assert.equal(checkbox().disabled, true);
    assert.equal(button('保存扫码触发').disabled, true);
    assert.deepEqual(calls.slice(before), [['config.scan_status', { config_id: configId }]]);
    await click('完成');
    assert.equal(dialog(), null);
    assert.equal(calls.filter(([method]) => method === 'config.update_scan').length, 2);
  });
});

test('AI binding preserves exact revisions and repairs a legacy binding with readback only after uncertainty', async () => {
  const id = '9007199254740993';
  const row = { config_id: Number(id), config_id_exact: id, config_name: 'AI 验收' };
  let binding = { config_id: id, revision: 'ai-1', enabled: true, toolchain_id: 'missing-legacy', timeout_ms: 700000,
    toolchains: [
      { toolchain_id: 'installed', display_name: '已安装工具链', version: '1', execution_mode: 'resident_process', default_timeout_ms: 30000, enabled: true },
      { toolchain_id: 'disabled', display_name: '旧工具链', version: '', execution_mode: 'oneshot_process', default_timeout_ms: null, enabled: false },
    ] };
  const calls = [];
  const backend = plcBindingFixture([row], undefined);
  backend.invokeAiBinding = async (method, params) => {
    calls.push([method, params]);
    assert.equal(params.config_id, id);
    if (method === 'config.ai_status') return { ok: true, value: binding };
    assert.equal(method, 'config.update_ai');
    if (params.revision === 'ai-1') {
      assert.deepEqual(params, { config_id: id, revision: 'ai-1', enabled: false, toolchain_id: 'missing-legacy', timeout_ms: 700000 });
      binding = { ...binding, revision: 'ai-2' };
      return { ok: false, error: { code: 'STALE_CONFIG', message: '旧配置已变化', requestMayHaveBeenSent: false } };
    }
    assert.deepEqual(params, { config_id: id, revision: 'ai-2', enabled: true, toolchain_id: 'installed', timeout_ms: null });
    binding = { ...binding, ...params, revision: 'ai-3' };
    return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '保存回执丢失', requestMayHaveBeenSent: false } };
  };
  const page = (role = '工程师', factoryLocked = false, busy = false) => React.createElement(pages.ConfigsPage, {
    role, factoryLocked, status: { recording: { phase: 'idle', resources_busy: busy }, capabilities: { config_ai_edit: true } },
  });
  await withMountedPage(page('操作员'), backend, async (document, window, root) => {
    const open = () => document.querySelector('[data-testid="config-ai-open"]');
    const dialog = () => document.querySelector('[aria-labelledby="config-ai-title"]');
    const field = name => dialog().querySelector(`[name="${name}"]`);
    const save = () => dialog().querySelector('[data-testid="config-ai-save"]');
    const click = name => React.act(async () => audioImportButton(dialog(), name).click());
    assert.equal(open().disabled, true);
    await React.act(async () => root.render(page('工程师', true)));
    assert.equal(open().disabled, true);
    assert.deepEqual(calls, []);
    await React.act(async () => root.render(page()));
    await React.act(async () => open().click());
    assert.equal(save().disabled, true);
    assert.match(field('toolchain_id').selectedOptions[0].textContent, /本地无此工具链/);
    await React.act(async () => field('enabled').click());
    assert.equal(save().disabled, false);
    await React.act(async () => save().click());
    assert.equal(save().disabled, true);
    await click('重新读取 AI 绑定');
    await changeImportedField(window, field('toolchain_id'), 'installed');
    await changeImportedField(window, field('timeout_ms'), '700001');
    assert.equal(save().disabled, true);
    await changeImportedField(window, field('timeout_ms'), '');
    await React.act(async () => { save().click(); save().click(); });
    assert.equal(save().disabled, true);
    assert.match(dialog().textContent, /保存结果待核对/);
    const before = calls.length;
    await React.act(async () => root.render(page('工程师', false, true)));
    assert.equal(audioImportButton(dialog(), '核对已保存 AI 绑定').disabled, true);
    await click('核对已保存 AI 绑定');
    assert.equal(calls.length, before);
    await React.act(async () => root.render(page()));
    await click('核对已保存 AI 绑定');
    assert.equal(field('toolchain_id').value, 'installed');
    assert.equal(field('enabled').checked, true);
    assert.equal(save().disabled, true);
    assert.deepEqual(calls.slice(before), [['config.ai_status', { config_id: id }]]);
    await click('完成');
    assert.equal(dialog(), null);
    assert.equal(calls.filter(([method]) => method === 'config.update_ai').length, 2);
  });
});

test('recording input uncertainty remains visible after the backend disconnects', async () => {
  let listener;
  let settleSave;
  const pendingSave = new Promise(resolve => { settleSave = resolve; });
  const configBackend = inputConfigFixture(async method => {
    if (method === 'config.input_status') return { ok: true, value: inputConfigStatus() };
    assert.equal(method, 'config.update_input');
    return pendingSave;
  });
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { config_input_edit: true } };
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    return configBackend(method, params);
  };
  backend.onEvent = callback => { listener = callback; return () => { listener = undefined; }; };
  backend.invokeConfigInput = configBackend.invokeConfigInput;
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await loginDesktop(document, window);
    await React.act(async () => { goldenButton(document.querySelector('.legacy-nav'), '配置').click(); });
    await React.act(async () => { goldenButton(document, '录音输入').click(); });
    const dialog = document.querySelector('.config-input-modal');
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.equal(goldenButton(dialog, '正在保存…').disabled, true);
    await React.act(async () => { listener({ event: 'backend.disconnected', data: { message: '连接中断' } }); });
    assert.equal(document.querySelector('[role=dialog]'), null);
    await React.act(async () => {
      listener({ event: 'config.input_update_uncertain', data: { message: '录音输入保存结果未确认。' } });
      settleSave({ ok: false, error: { code: 'BACKEND_UNAVAILABLE', message: '连接中断。', requestMayHaveBeenSent: true } });
    });
    const login = document.querySelector('.login-card');
    assert.match(login.textContent, /录音输入保存结果未确认。.*请登录后核对已保存的录音输入/);
    await React.act(async () => { goldenButton(login, '已了解').click(); });
    assert.doesNotMatch(login.textContent, /录音输入保存结果未确认/);
  });
});

test('golden sample package export is opt-in and waits for idle recording resources', async () => {
  const exports = [];
  const backend = packageConfigFixture({ onExport: params => exports.push(params) });
  const idle = { phase: 'idle' };
  await withMountedPage(packageConfigPage(idle), backend, async (document, window, root) => {
    await React.act(async () => { goldenButton(document, '导出配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    const checkbox = dialog.querySelector('input[type=checkbox]');
    assert.equal(checkbox.checked, false);
    assert.match(checkbox.parentElement.textContent, /包含黄金样本/);
    await React.act(async () => { checkbox.click(); });
    assert.match(dialog.textContent, /导出已绑定的黄金样本/);
    await React.act(async () => { root.render(packageConfigPage({ ...idle, resources_busy: true })); });
    assert.equal(goldenButton(dialog, '选择保存位置').disabled, true);
    const submit = () => dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true }));
    await React.act(async () => { submit(); });
    assert.deepEqual(exports, []);
    await React.act(async () => { root.render(packageConfigPage(idle)); });
    await React.act(async () => { submit(); });
    assert.deepEqual(exports, [{ config_id: '7', include_golden_samples: true }]);
    await React.act(async () => { root.render(packageConfigPage({ ...idle, resources_busy: true })); });
    assert.equal(goldenButton(document, '导入配置').disabled, true);
    await React.act(async () => { goldenButton(document, '导出配置').click(); });
    const newExport = document.querySelector('[role=dialog]');
    assert.equal(newExport.querySelector('input[type=checkbox]').checked, false);
    assert.equal(newExport.querySelector('input[type=checkbox]').disabled, true);
  });
});

test('structured configuration export preserves uncertainty and blocks a second export', async () => {
  const calls = [];
  const backend = packageConfigFixture({ operations: async (method, params) => {
    calls.push([method, params]);
    return { ok: false, error: { code: 'BRIDGE_UNCERTAIN', message: '无法联系后端。', requestMayHaveBeenSent: true } };
  } });
  await withMountedPage(packageConfigPage(), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '导出配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    await React.act(async () => { goldenButton(dialog, '选择保存位置').click(); });
    assert.match(dialog.textContent, /结果尚未确认，请检查目标目录/);
    assert.equal(goldenButton(dialog, '选择保存位置').disabled, true);
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.deepEqual(calls, [['config.export', { config_id: '7' }]]);
  });
});

test('golden import previews a bounded waveform and saves the exact physical channel and sample interval', async () => {
  const calls = [];
  const frames = '9007199254749000';
  const start = '9007199254741429';
  const end = (BigInt(start) + 4800n).toString();
  const backend = goldenConfigFixture(async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.golden_status') return goldenSuccess(goldenStatus(goldenChannel()));
    if (method === 'config.golden_pick_source') return goldenSuccess({ canceled: false, source: { token: 'wav-2', file_name: '新参考.wav', sample_rate: 48000, channels: 2, frames } });
    if (method === 'config.golden_source_preview') return goldenSuccess({ ...params, decimated: true,
      points: [{ frame: params.start_frame, min: -0.5, max: 0.5 }, { frame: (BigInt(params.end_frame) - 1n).toString(), min: -0.25, max: 0.25 }] });
    if (method === 'config.golden_apply') return goldenSuccess(goldenChannel({ revision: 'rev-6', policy: params.policy,
      binding: { label: params.binding.label, source_channel: params.binding.source_channel, start_frame: params.binding.start_frame, frames: '4800', sample_rate: 48000 } }));
    if (method === 'config.golden_release_source') return goldenSuccess({ released: true });
    throw new Error(`unexpected method ${method}`);
  });
  await withMountedPage(goldenConfigPage(), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '黄金样本').click(); });
    const dialog = document.querySelector('[role=dialog]');
    assert.match(dialog.textContent, /当前参考\.wav/);
    assert.equal(dialog.querySelector('.golden-selection select').value, '5');
    await React.act(async () => { goldenButton(dialog, '选择 WAV 文件').click(); });
    const source = dialog.querySelector('.golden-window-controls select');
    const startInput = dialog.querySelector('[inputmode=numeric]');
    await React.act(async () => {
      source.value = '1'; source.dispatchEvent(new window.Event('change', { bubbles: true }));
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(startInput, start);
      startInput.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    const mode = dialog.querySelector('.golden-modes select');
    await React.act(async () => {
      mode.value = 'delta'; mode.dispatchEvent(new window.Event('change', { bubbles: true }));
      await new Promise(resolve => setTimeout(resolve, 110));
    });
    const fftOverlay = dialog.querySelector('.golden-modes input');
    assert.equal(fftOverlay.disabled, true);
    assert.equal(fftOverlay.checked, false);
    assert.equal(dialog.querySelectorAll('canvas[role=img]').length, 2);
    assert.deepEqual(calls.filter(call => call[0] === 'config.golden_source_preview').at(-1)[1], {
      source_token: 'wav-2', source_channel: 1, start_frame: start, end_frame: end, points: 256,
    });
    assert.deepEqual(calls.find(call => call[0] === 'config.golden_pick_source')[1], {});
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.deepEqual(calls.find(call => call[0] === 'config.golden_apply')[1], {
      config_id: '7', channel_index: 5, revision: 'rev-5',
      policy: { fft_mode: 'delta', fft_overlay: false, octave_mode: 'off', octave_overlay: false },
      binding: { kind: 'replace', source_token: 'wav-2', source_channel: 1, start_frame: start, label: '新参考.wav' },
    });
    assert.ok(calls.some(call => call[0] === 'config.golden_release_source' && call[1].source_token === 'wav-2'));
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.match(document.body.textContent, /黄金样本设置已保存/);
  });
});

test('an uncertain golden save can only be reconciled by reading the current binding', async () => {
  let writes = 0;
  let reads = 0;
  const clearedPolicy = { fft_mode: 'absolute', fft_overlay: false, octave_mode: 'off', octave_overlay: false };
  const backend = goldenConfigFixture(async (method, params) => {
    if (method === 'config.golden_status') {
      assert.deepEqual(params, { config_id: '7' });
      reads += 1;
      return goldenSuccess(goldenStatus(goldenChannel(reads === 1 ? {} : { revision: 'rev-6', binding: null,
        policy: clearedPolicy })));
    }
    assert.equal(method, 'config.golden_apply');
    writes += 1;
    assert.deepEqual(params.binding, { kind: 'clear' });
    assert.deepEqual(params.policy, clearedPolicy);
    return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '提交存储状态不明', requestMayHaveBeenSent: true } };
  });
  await withMountedPage(goldenConfigPage(), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '黄金样本').click(); });
    const dialog = document.querySelector('[role=dialog]');
    await React.act(async () => { goldenButton(dialog, '清除绑定').click(); });
    assert.match(dialog.textContent, /当前参考\.wav/);
    assert.match(dialog.textContent, /依赖黄金样本的限值在重新绑定前保持待判定/);
    assert.equal(dialog.querySelector('.golden-modes select').value, 'absolute');
    assert.equal(dialog.querySelector('.golden-modes select').disabled, true);
    assert.equal(goldenButton(dialog, '保存').disabled, false);
    const submit = () => dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true }));
    await React.act(async () => { submit(); });
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    assert.match(dialog.textContent, /提交结果未确认/);
    await React.act(async () => { submit(); goldenButton(dialog, '核对绑定').click(); });
    assert.equal(writes, 1);
    assert.equal(reads, 2);
    assert.match(dialog.textContent, /已重新读取当前绑定.*未绑定/);
    assert.match(dialog.textContent, /依赖黄金样本的限值当前待判定/);
    assert.equal(dialog.querySelector('.golden-modes select').value, 'absolute');
    assert.doesNotMatch(dialog.textContent, /当前参考\.wav/);
  });
});

test('a rejected golden edit keeps its old binding and recording activity blocks further edits', async () => {
  let writes = 0;
  const backend = goldenConfigFixture(async method => {
    if (method === 'config.golden_status') return goldenSuccess(goldenStatus(goldenChannel()));
    assert.equal(method, 'config.golden_apply');
    writes += 1;
    return { ok: false, error: { code: 'STALE_CONFIG', message: '配置已变化', requestMayHaveBeenSent: false } };
  });
  await withMountedPage(goldenConfigPage(), backend, async (document, window, root) => {
    await React.act(async () => { goldenButton(document, '黄金样本').click(); });
    const dialog = document.querySelector('[role=dialog]');
    await React.act(async () => { goldenButton(dialog, '清除绑定').click(); });
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.equal(writes, 1);
    assert.match(dialog.textContent, /当前参考\.wav/);
    assert.match(dialog.textContent, /先核对绑定/);
    await React.act(async () => { root.render(goldenConfigPage({ phase: 'capturing', resources_busy: true })); });
    assert.equal(goldenButton(dialog, '选择 WAV 文件').disabled, true);
    assert.equal(goldenButton(dialog, '核对绑定').disabled, true);
    assert.equal(goldenButton(dialog, '保存').disabled, true);
  });
});

test('configuration timing editor saves a checked snapshot and refreshes the detail', async () => {
  let config = { config_id: 7, config_name: '生产配置', record_duration: 5, analysis_duration: 3,
    analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0, updated_time: 'old' };
  const calls = [];
  const button = (root, text) => [...root.querySelectorAll('button')].find(item => item.textContent === text);
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'idle' } } }), async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    if (method === 'config.get') return { config, channels: [], ai_binding: null };
    if (method === 'config.update_timing') {
      config = { ...config, record_duration: Number(params.timing.record_seconds),
        analysis_duration: Number(params.timing.analysis_seconds),
        analysis_window_offset_ms: params.timing.analysis_window_offset_ms,
        allow_incomplete_recording_analysis: Number(params.timing.allow_incomplete_recording_analysis), updated_time: 'new' };
      return { config_id: 7, changed: true };
    }
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await React.act(async () => { button(document, '编辑时长').click(); });
    const dialog = document.querySelector('[role=dialog]');
    const inputs = dialog.querySelectorAll('input');
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    await React.act(async () => {
      setter.call(inputs[0], '6.00'); inputs[0].dispatchEvent(new window.Event('input', { bubbles: true }));
      setter.call(inputs[1], '4.00'); inputs[1].dispatchEvent(new window.Event('input', { bubbles: true }));
      setter.call(inputs[2], '200'); inputs[2].dispatchEvent(new window.Event('input', { bubbles: true }));
      inputs[3].click();
    });
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    const params = calls.find(call => call[0] === 'config.update_timing')[1];
    assert.deepEqual(params.expected, { config_name: '生产配置', record_duration: 5, analysis_duration: 3,
      analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0, updated_time: 'old' });
    assert.deepEqual(params.timing, { record_seconds: '6.00', analysis_seconds: '4.00',
      analysis_window_offset_ms: 200, allow_incomplete_recording_analysis: true });
    assert.match(document.body.textContent, /录音和分析时长已保存/);
    assert.match(document.querySelector('.detail-panel').textContent, /分析时长4/);
  });
});

test('stale timing edits cannot be resubmitted until the configuration is refreshed', async () => {
  let config = { config_id: 7, config_name: '生产配置', record_duration: 5, analysis_duration: 3.001,
    analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0, updated_time: 'old' };
  let writes = 0;
  const button = (root, text) => [...root.querySelectorAll('button')].find(item => item.textContent === text);
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '管理员', status: { recording: { phase: 'idle' } } }), async (method, params) => {
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    if (method === 'config.get') return { config, channels: [], ai_binding: null };
    if (method === 'config.update_timing') {
      writes += 1;
      assert.equal(params.timing.analysis_seconds, '3.001');
      config = { ...config, record_duration: 7, updated_time: 'new' };
      throw new Error('配置已被其他操作修改，请刷新后重试');
    }
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await React.act(async () => { button(document, '编辑时长').click(); });
    const dialog = document.querySelector('[role=dialog]');
    assert.equal(dialog.querySelectorAll('input')[1].value, '3.001');
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.match(dialog.textContent, /配置已被其他操作修改/);
    assert.equal(button(dialog, '保存').disabled, true);
    await React.act(async () => { button(dialog, '取消').click(); });
    assert.match(document.body.textContent, /配置已刷新/);
    assert.equal(writes, 1);
  });
});

test('timing editor refuses a detail response for a different selected configuration', async () => {
  const first = { config_id: 7, config_name: '配置一', record_duration: 5, analysis_duration: 3,
    analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0, updated_time: 'old' };
  const second = { ...first, config_id: 8, config_name: '配置二' };
  let resolveSecond;
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'idle' } } }), async (method, params) => {
    if (method === 'config.list') return { configs: [first, second], total: 2, page: 1, page_size: 50 };
    if (method === 'config.get' && params.config_id === '7') return { config: first, channels: [], ai_binding: null };
    if (method === 'config.get' && params.config_id === '8') return new Promise(resolve => { resolveSecond = resolve; });
    throw new Error(`unexpected method ${method}`);
  }, async document => {
    const edit = () => [...document.querySelectorAll('button')].find(item => item.textContent === '编辑时长');
    assert.equal(edit().disabled, false);
    await React.act(async () => { [...document.querySelectorAll('.list-item')].find(item => item.textContent.includes('配置二')).click(); });
    assert.equal(edit().disabled, true);
    await React.act(async () => { resolveSecond({ config: first, channels: [], ai_binding: null }); });
    assert.equal(edit().disabled, true);
    assert.doesNotMatch(document.querySelector('.detail-panel').textContent, /配置一/);
  });
});

test('configuration creation and rename use real RPCs and refresh the selected row', async () => {
  let rows = [{ config_id: 7, config_name: '生产配置' }];
  const calls = [];
  const dialogStates = [];
  const button = (root, text) => [...root.querySelectorAll('button')].find(item => item.textContent === text);
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'unavailable' } }, onDialogChange: value => dialogStates.push(value) }), async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.list') return { configs: rows, total: rows.length, page: params.page, page_size: 50 };
    if (method === 'config.get') return { config: rows.find(row => String(row.config_id) === params.config_id), channels: [], ai_binding: null };
    if (method === 'config.create') { rows = [...rows, { config_id: 8, config_name: params.config_name.trim() }]; return { config_id: 8 }; }
    if (method === 'config.rename') { rows = rows.map(row => String(row.config_id) === params.config_id ? { ...row, config_name: params.config_name.trim() } : row); return { config_id: params.config_id, changed: true }; }
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await React.act(async () => { button(document, '新建配置').click(); });
    assert.equal(dialogStates.at(-1), true);
    let dialog = document.querySelector('[role=dialog]');
    let input = dialog.querySelector('input');
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    await React.act(async () => { setter.call(input, ' 新配置 '); input.dispatchEvent(new window.Event('input', { bubbles: true })); });
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.deepEqual(calls.find(call => call[0] === 'config.create')[1], { config_name: ' 新配置 ' });
    assert.equal(dialogStates.at(-1), false);
    assert.match(document.body.textContent, /已新建配置（ID 8）/);
    assert.match(document.querySelector('.detail-panel').textContent, /新配置/);
    await React.act(async () => { button(document, '重命名').click(); });
    dialog = document.querySelector('[role=dialog]'); input = dialog.querySelector('input');
    await React.act(async () => { setter.call(input, ' 已改名 '); input.dispatchEvent(new window.Event('input', { bubbles: true })); });
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.deepEqual(calls.find(call => call[0] === 'config.rename')[1], { config_id: '8', config_name: ' 已改名 ' });
    assert.match(document.querySelector('.detail-panel').textContent, /已改名/);
  });
});

test('configuration create response, detail, rename, timing and export preserve an exact large ID', async () => {
  const exactId = '9223372036854775807';
  const calls = [];
  const rows = [];
  const backend = async (method, params) => {
    calls.push([method, params]);
    switch (method) {
      case 'config.list': return { configs: rows, total: rows.length, page: 1, page_size: 50 };
      case 'config.get':
        assert.deepEqual(params, { config_id: exactId });
        return { config: rows[0], channels: [], ai_binding: null };
      case 'config.create':
        rows.push({ config_id: exactId, config_name: params.config_name, record_duration: 5, analysis_duration: 3,
          analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0, updated_time: 'first' });
        return { config_id: exactId };
      case 'config.rename':
        rows[0] = { ...rows[0], config_name: params.config_name };
        return { config_id: exactId, changed: true };
      case 'config.update_timing':
        assert.equal(params.expected.config_name, '新名称');
        rows[0] = { ...rows[0], record_duration: Number(params.timing.record_seconds) };
        return { config_id: exactId, changed: true };
      default: throw new Error('unexpected method ' + method);
    }
  };
  backend.invokeConfigPackage = async (method, params) => {
    calls.push([method, params]);
    return goldenSuccess({ cancelled: false });
  };
  const page = React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'idle' } } });
  await withMountedPage(page, backend, async (document, window) => {
    const click = (name, within = document) => React.act(async () => goldenButton(within, name).click());
    const dialog = () => document.querySelector('[role=dialog]');
    await click('新建配置');
    await changeImportedField(window, dialog().querySelector('input'), '大编号配置');
    await click('保存', dialog());
    assert.match(document.querySelector('.detail-panel').textContent, new RegExp(exactId));
    await click('重命名');
    await changeImportedField(window, dialog().querySelector('input'), '新名称');
    await click('保存', dialog());
    await click('编辑时长');
    await changeImportedField(window, dialog().querySelector('input[type=number]'), '8');
    await click('保存', dialog());
    await click('导出配置');
    await click('选择保存位置', dialog());
    for (const operation of ['config.rename', 'config.update_timing', 'config.export']) {
      assert.equal(calls.find(([method]) => method === operation)[1].config_id, exactId);
    }
    assert.equal(rows[0].record_duration, 8);
    assert.match(document.body.textContent, /配置包已导出/);
  });
});

function deletionConfigsPage({ role = '工程师', factoryLocked = false, phase = 'idle', onConfigDeleted, onConfigDeletionUncertain } = {}) {
  return React.createElement(pages.ConfigsPage, { role, factoryLocked, onConfigDeleted, onConfigDeletionUncertain,
    status: { recording: { phase }, capabilities: { config_delete: true } } });
}

function deletionConfigsBackend(rows, transport) {
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: rows, total: rows.length, page: 1, page_size: 50 };
    assert.equal(method, 'config.get');
    return { config: rows.find(row => row.config_id_exact === params.config_id), channels: [], ai_binding: null };
  };
  backend.invokeConfigDeletion = transport;
  return backend;
}

test('configuration deletion gates the exact name and reconciles a lost commit without deleting the adjacent ID', async () => {
  const first = { config_id: 9007199254740992, config_id_exact: '9007199254740992', config_name: '相邻工位' };
  const selected = { config_id: 9007199254740992, config_id_exact: '9007199254740993', config_name: '待删除工位' };
  const rows = [first, selected];
  const confirmation = 'd'.repeat(48);
  const calls = [];
  const deleted = [];
  let settle;
  let statusReads = 0;
  const backend = deletionConfigsBackend(rows, async (method, params) => {
    calls.push([method, params]);
    assert.equal(params.config_id, selected.config_id_exact);
    if (method === 'config.delete_prepare') return goldenSuccess({
      config_id: params.config_id, config_name: selected.config_name, confirmation, channels_removed: 2, ai_binding_removed: true,
    });
    assert.equal(params.confirmation, confirmation);
    if (method === 'config.delete') return new Promise(resolve => { settle = resolve; });
    assert.equal(method, 'config.delete_status');
    return goldenSuccess({ config_id: ++statusReads === 1 ? first.config_id_exact : params.config_id, phase: 'missing' });
  });
  const page = overrides => deletionConfigsPage({ onConfigDeleted: id => deleted.push(id), ...overrides });
  await withMountedPage(page({ role: '操作员' }), backend, async (document, window, root) => {
    const open = () => document.querySelector('[data-testid="config-delete-open"]');
    const dialog = () => document.querySelector('[data-testid="config-delete-dialog"]');
    const confirm = () => document.querySelector('[data-testid="config-delete-commit"]');
    const check = () => document.querySelector('[data-testid="config-delete-check"]');
    assert.equal(open().disabled, true);
    await React.act(async () => root.render(page({ factoryLocked: true })));
    assert.equal(open().disabled, true);
    await React.act(async () => root.render(page()));
    await React.act(async () => [...document.querySelectorAll('.list-item')].find(button => button.textContent.includes(selected.config_name)).click());
    await React.act(async () => open().click());
    assert.match(dialog().textContent, /待删除工位.*9007199254740993.*关联通道设置 2 项.*AI 绑定.*黄金样本文件继续保留/);
    assert.deepEqual(calls.map(([method]) => method), ['config.delete_prepare']);
    await React.act(async () => root.render(page({ phase: 'capturing' })));
    assert.equal(confirm().disabled, true);
    await React.act(async () => root.render(page()));
    assert.equal(confirm().disabled, false);
    await React.act(async () => {
      const submit = () => dialog().querySelector('form').dispatchEvent(new window.Event('submit', { cancelable: true, bubbles: true }));
      submit(); submit();
    });
    assert.deepEqual(calls.map(([method]) => method), ['config.delete_prepare', 'config.delete']);
    assert.equal(confirm().disabled, true);
    await React.act(async () => {
      rows.splice(1, 1);
      settle({ ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '删除回执丢失', requestMayHaveBeenSent: true } });
    });
    await React.act(async () => check().click());
    assert.deepEqual(deleted, []);
    assert.equal(confirm().disabled, true);
    await React.act(async () => check().click());
    assert.equal(dialog(), null);
    assert.deepEqual(deleted, [selected.config_id_exact]);
    assert.deepEqual(calls.map(([method]) => method), ['config.delete_prepare', 'config.delete', 'config.delete_status', 'config.delete_status']);
    assert.match(document.querySelector('.item-list').textContent, /相邻工位/);
    assert.doesNotMatch(document.querySelector('.item-list').textContent, /待删除工位/);
  });
});

test('configuration deletion keeps same-version and changed readbacks read-only', async () => {
  const config = { config_id: 7, config_id_exact: '7', config_name: '在用配置' };
  let phase = 'unchanged';
  let writes = 0;
  let prepares = 0;
  const removed = [];
  const backend = deletionConfigsBackend([config], async (method, params) => {
    if (method === 'config.delete_prepare') return goldenSuccess({
      config_id: params.config_id, config_name: config.config_name, confirmation: 'proof-' + (++prepares),
    });
    assert.equal(params.confirmation, 'proof-' + prepares);
    if (method === 'config.delete') {
      writes += 1;
      return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '回执丢失', requestMayHaveBeenSent: true } };
    }
    assert.equal(method, 'config.delete_status');
    return goldenSuccess({ config_id: params.config_id, phase });
  });
  await withMountedPage(deletionConfigsPage({ onConfigDeleted: id => removed.push(id) }), backend, async (document) => {
    for (const expected of ['unchanged', 'changed']) {
      phase = expected;
      await React.act(async () => document.querySelector('[data-testid="config-delete-open"]').click());
      const dialog = document.querySelector('[data-testid="config-delete-dialog"]');
      await React.act(async () => dialog.querySelector('[data-testid="config-delete-commit"]').click());
      await React.act(async () => dialog.querySelector('[data-testid="config-delete-check"]').click());
      assert.match(dialog.textContent, expected === 'unchanged' ? /仍有同版配置/ : /凭证不一致/);
      assert.equal(dialog.querySelector('[data-testid="config-delete-commit"]').disabled, true);
      await React.act(async () => goldenButton(dialog, '关闭').click());
      assert.match(document.querySelector('.item-list').textContent, /在用配置/);
    }
    assert.equal(writes, 2);
    assert.equal(prepares, 2);
    assert.deepEqual(removed, []);
  });
});

test('configuration write errors are visible and uncertain commits require a refresh before retry', async () => {
  let rows = [{ config_id: 7, config_name: '生产配置' }];
  const calls = [];
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '管理员', status: { recording: { phase: 'idle' } } }), async (method, params) => {
    calls.push(method);
    if (method === 'config.list') return { configs: rows, total: rows.length, page: params.page, page_size: 50 };
    if (method === 'config.get') return { config: rows.find(row => String(row.config_id) === params.config_id), channels: [], ai_binding: null };
    if (method === 'config.create') { rows = [...rows, { config_id: 8, config_name: '新配置' }]; throw new Error('配置提交结果未确认，请重新查询'); }
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '新建配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    const input = dialog.querySelector('input');
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    await React.act(async () => { setter.call(input, '新配置'); input.dispatchEvent(new window.Event('input', { bubbles: true })); });
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.match(dialog.textContent, /配置提交结果未确认/);
    assert.equal([...dialog.querySelectorAll('button')].find(button => button.textContent === '保存').disabled, true);
    await React.act(async () => { [...dialog.querySelectorAll('button')].find(button => button.textContent === '取消').click(); });
    assert.match(document.body.textContent, /请核对刷新后的配置列表/);
    assert.match(document.querySelector('.list-panel').textContent, /新配置/);
    assert.equal(calls.filter(method => method === 'config.create').length, 1);
  });
});

test('configuration writes are disabled for operators and uncertain or active capture state', async () => {
  const calls = [];
  const response = async (method, params) => {
    calls.push(method);
    if (method === 'config.list') return { configs: [{ config_id: 1, config_name: '现有配置' }], total: 1, page: params.page, page_size: 50 };
    if (method === 'config.get') return { config: { config_id: 1, config_name: '现有配置' }, channels: [], ai_binding: null };
    throw new Error(`unexpected method ${method}`);
  };
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '操作员', status: { recording: { phase: 'idle' } } }), response, async (document, _window, root) => {
    const create = () => [...document.querySelectorAll('button')].find(button => button.textContent === '新建配置');
    assert.equal(create().disabled, true);
    await React.act(async () => { root.render(React.createElement(pages.ConfigsPage, { role: '工程师', status: null })); });
    assert.equal(create().disabled, true);
    await React.act(async () => { root.render(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'running' } } })); });
    assert.equal(create().disabled, true);
    await React.act(async () => { root.render(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'idle' } } })); });
    await React.act(async () => { create().click(); });
    assert.ok(document.querySelector('[role=dialog]'));
    await React.act(async () => { root.render(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'running' } } })); });
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.equal(calls.includes('config.create'), false);
  });
});

test('a configuration write error remains visible if recording state changes while it is in flight', async () => {
  let rejectWrite;
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'idle' } } }), async (method, params) => {
    if (method === 'config.list') return { configs: [], total: 0, page: params.page, page_size: 50 };
    if (method === 'config.create') return new Promise((_resolve, reject) => { rejectWrite = reject; });
    throw new Error(`unexpected method ${method}`);
  }, async (document, window, root) => {
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '新建配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    const input = dialog.querySelector('input');
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    await React.act(async () => { setter.call(input, '新配置'); input.dispatchEvent(new window.Event('input', { bubbles: true })); });
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    await React.act(async () => { root.render(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'running' } } })); });
    await React.act(async () => { rejectWrite(new Error('配置提交结果未确认，请重新查询')); });
    assert.ok(document.querySelector('[role=dialog]'));
    assert.match(document.querySelector('[role=dialog]').textContent, /配置提交结果未确认/);
    assert.equal([...document.querySelectorAll('[role=dialog] button')].find(button => button.textContent === '保存').disabled, true);
  });
});

test('a timed-out configuration write cannot be resubmitted before checking the list', async () => {
  await withMountedPage(React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'idle' } } }), async (method, params) => {
    if (method === 'config.list') return { configs: [], total: 0, page: params.page, page_size: 50 };
    if (method === 'config.create') throw new Error('后端请求 config.create 超时，操作可能仍在执行，请先查询状态');
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '新建配置').click(); });
    const dialog = document.querySelector('[role=dialog]');
    const input = dialog.querySelector('input');
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    await React.act(async () => { setter.call(input, '新配置'); input.dispatchEvent(new window.Event('input', { bubbles: true })); });
    await React.act(async () => { dialog.querySelector('form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    assert.match(dialog.textContent, /操作可能仍在执行/);
    assert.equal([...dialog.querySelectorAll('button')].find(button => button.textContent === '保存').disabled, true);
  });
});

test('a pending configuration response cannot alter the next login session', async () => {
  let resolveWrite;
  const dialogStates = [];
  const onDialogChange = value => dialogStates.push(value);
  const page = () => React.createElement(pages.ConfigsPage, { role: '工程师', status: { recording: { phase: 'idle' } }, onDialogChange });
  await withMountedPage(page(), async (method, params) => {
    if (method === 'config.list') return { configs: [], total: 0, page: params.page, page_size: 50 };
    if (method === 'config.create') return new Promise(resolve => { resolveWrite = resolve; });
    throw new Error(`unexpected method ${method}`);
  }, async (document, window, root) => {
    const create = () => [...document.querySelectorAll('button')].find(button => button.textContent === '新建配置');
    await React.act(async () => { create().click(); });
    let input = document.querySelector('[role=dialog] input');
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    await React.act(async () => { setter.call(input, '旧会话'); input.dispatchEvent(new window.Event('input', { bubbles: true })); });
    await React.act(async () => { document.querySelector('[role=dialog] form').dispatchEvent(new window.Event('submit', { bubbles: true, cancelable: true })); });
    await React.act(async () => { root.render(React.createElement('div', null, '已退出')); });
    assert.equal(dialogStates.at(-1), false);
    await React.act(async () => { root.render(page()); });
    await React.act(async () => { create().click(); });
    assert.equal(dialogStates.at(-1), true);
    await React.act(async () => { resolveWrite({ config_id: 99 }); });
    assert.equal(dialogStates.at(-1), true);
    assert.ok(document.querySelector('[role=dialog]'));
    assert.doesNotMatch(document.body.textContent, /ID 99/);
  });
});

test('AI page displays only safe metadata, supports pagination and keeps edits disabled', async () => {
  const calls = [];
  await withMountedPage(React.createElement(pages.AiPage), async (method, params) => {
    calls.push([method, params]);
    assert.equal(method, 'ai.list_toolchains');
    const id = params.page === 1 ? 'first' : 'second';
    return { total: 51, page: params.page, page_size: 50, toolchains: [{ toolchain_id: id, display_name: `工具链 ${id}`, version: 'v1', protocol_version: 1, execution_mode: 'resident_process', default_timeout_ms: 30000, enabled: 1, created_time: 'created', updated_time: 'updated', params_json: 'hidden-marker' }] };
  }, async document => {
    assert.match(document.body.textContent, /工具链 first/);
    assert.match(document.body.textContent, /resident_process/);
    assert.doesNotMatch(document.body.textContent, /hidden-marker/);
    assert.equal([...document.querySelectorAll('button')].find(button => button.textContent === '新建').disabled, true);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '下一页').click(); });
    assert.match(document.body.textContent, /工具链 second/);
    assert.deepEqual(calls.map(call => call[1].page), [1, 2]);
  });
});

test('AI page reports lookup failure rather than claiming an empty list', async () => {
  await withMountedPage(React.createElement(pages.AiPage), async () => { throw new Error('查询失败'); }, async document => {
    assert.match(document.body.textContent, /读取 AI 工具链失败：查询失败/);
    assert.doesNotMatch(document.body.textContent, /暂无 AI 工具链/);
  });
});

test('AI registry uses exact edits and verifies a stale save and uncertain deletion without replay', async () => {
  const toolchain = { toolchain_id: 'exact-tool', display_name: '本机工具链', version: 'v1', entrypoint: 'local-command',
    package_dir: 'C:\\registered\\tool', protocol_version: 1, execution_mode: 'oneshot_process',
    default_timeout_ms: 30000, params_json: '{"setting":3,"decision_threshold":0.75}', enabled: true, description: '' };
  let current = { toolchain_id: toolchain.toolchain_id, toolchain, revision: 'rev-1', linked_count: 1 };
  const writes = [];
  const ambiguities = [];
  const backend = async method => {
    assert.equal(method, 'ai.list_toolchains');
    return { toolchains: current ? [current.toolchain] : [], total: current ? 1 : 0, page: 1, page_size: 50 };
  };
  backend.invokeAiRegistry = async (method, params) => {
    if (method === 'ai.toolchain_status') {
      assert.deepEqual(params, { toolchain_id: 'exact-tool' });
      return current ? goldenSuccess(current)
        : { ok: false, error: { code: 'AI_TOOLCHAIN_NOT_FOUND', message: '已删除', requestMayHaveBeenSent: false } };
    }
    if (method === 'ai.pick_package_dir') return goldenSuccess({ canceled: false, package_dir: 'C:\\new-location' });
    writes.push([method, params]);
    if (method === 'ai.save_toolchain') {
      current = { ...current, revision: 'rev-2', toolchain: { ...toolchain, display_name: '并发改动' }, linked_count: 2 };
      return { ok: false, error: { code: 'STALE_AI_TOOLCHAIN', message: '工具链版本已变化', requestMayHaveBeenSent: false } };
    }
    assert.equal(method, 'ai.delete_toolchain');
    current = null;
    return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '删除回执丢失', requestMayHaveBeenSent: true } };
  };
  const aiPage = canWrite => React.createElement(pages.AiPage, { canManage: true, canWrite, onUncertain: () => ambiguities.push('reported') });
  await withMountedPage(aiPage(true), backend, async (document, window, root) => {
    const field = name => document.querySelector('[data-testid="ai-toolchain-editor"] [name="' + name + '"]');
    const click = (text, root = document) => React.act(async () => goldenButton(root, text).click());
    assert.equal(field('toolchain_id').readOnly, true);
    assert.equal(field('entrypoint').value, 'local-command');
    assert.equal(field('decision_threshold').value, '0.75');
    assert.deepEqual(JSON.parse(field('params_json').value), { setting: 3 });
    await click('浏览');
    assert.equal(field('package_dir').value, 'C:\\new-location');
    await React.act(async () => {
      const input = field('display_name');
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(input, '编辑稿');
      input.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    await React.act(async () => root.render(aiPage(false)));
    assert.equal(goldenButton(document, '保存').disabled, true);
    assert.equal(field('display_name').value, '编辑稿');
    await React.act(async () => root.render(aiPage(true)));
    const fillThreshold = async value => React.act(async () => {
      const input = field('decision_threshold');
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(input, value);
      input.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    await fillThreshold('1.5');
    await click('保存');
    assert.equal(writes.length, 0);
    assert.match(document.body.textContent, /合格分数阈值须为 0 到 1/);
    await fillThreshold('0.82');
    await click('保存');
    assert.deepEqual(writes[0], ['ai.save_toolchain', { toolchain_id: 'exact-tool', revision: 'rev-1',
      toolchain: { ...toolchain, display_name: '编辑稿', package_dir: 'C:\\new-location', params_json: '{"setting":3,"decision_threshold":0.82}' } }]);
    assert.equal(goldenButton(document, '保存').disabled, true);
    await click('核对工具链');
    assert.equal(field('display_name').value, '并发改动');
    await click('删除');
    const dialog = document.querySelector('[role="dialog"]');
    assert.match(dialog.textContent, /已关联 2 个配置。删除会清除这些绑定/);
    await click('确认删除', dialog);
    assert.deepEqual(writes[1], ['ai.delete_toolchain', { toolchain_id: 'exact-tool', revision: 'rev-2' }]);
    assert.deepEqual(ambiguities, ['reported']);
    assert.equal(goldenButton(document, '删除').disabled, true);
    await click('核对工具链');
    assert.equal(writes.length, 2);
    assert.equal(field('toolchain_id'), null);
    assert.match(document.body.textContent, /当前登记中没有该工具链/);
  });
});

function playbackUiBackend(transport, playbackAvailable = true, barcodeRegexAvailable = false) {
  const listeners = new Set();
  const status = { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { playback: playbackAvailable, records_barcode_regex: barcodeRegexAvailable } };
  const rows = ['9007199254740993', 'second'].map(id => ({ audio_data_id: id, file_path: `${id}.wav`, product_model: 'M',
    sample_rate: 48000, record_date: '2026-01-01T00:00:00', labels: null, label_source: null, barcode: null, analyse_config: null }));
  const backend = async (method, params) => {
    if (method === 'system.status') return status;
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'auth.logout') return { ok: true };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'records.models') return [];
    if (method === 'records.list') return { records: rows, total: rows.length, page: 1, page_size: 50 };
    throw new Error(`unexpected method ${method}`);
  };
  backend.invokePlayback = transport;
  backend.onEvent = callback => { listeners.add(callback); return () => listeners.delete(callback); };
  backend.emit = data => { for (const callback of listeners) callback({ event: 'playback.status', data }); };
  return backend;
}

async function loginDesktop(document, window, username = 'admin', role = '管理员') {
  const form = document.querySelector('.login-card');
  await changeImportedField(window, form.querySelector('select'), role);
  if (role !== '操作员') {
    const [account, password] = form.querySelectorAll('input');
    await changeImportedField(window, account, username);
    await changeImportedField(window, password, 'password');
  }
  await React.act(async () => form.querySelector('.login-submit').click());
}

test('login defaults to direct operator access and clears credentials when returning to it', async () => {
  let ready = false;
  const requests = [];
  const operatorLogin = Promise.withResolvers();
  await withMountedPage(React.createElement(pages.default), async (method, params) => {
    if (method === 'system.status') return { database: { ready }, recording: { phase: 'idle' } };
    if (method === 'auth.login') {
      requests.push(params);
      if (params.role === '操作员') return operatorLogin.promise;
      throw new Error('测试登录失败');
    }
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    throw new Error(`unexpected method ${method}`);
  }, async (document, window) => {
    const form = document.querySelector('.login-card');
    const role = form.querySelector('select');
    const submit = form.querySelector('.login-submit');
    const credentials = () => [...form.querySelectorAll('input')];
    const labels = () => credentials().map(input => input.labels[0].textContent);
    assert.equal(role.value, '操作员');
    assert.deepEqual([...role.options].map(option => option.value), ['操作员', '工程师', '管理员']);
    assert.deepEqual(labels(), []);
    assert.match(submit.textContent, /^直接登录/);
    assert.equal(submit.disabled, true);
    await React.act(async () => submit.click());
    assert.deepEqual(requests, []);

    ready = true;
    await React.act(async () => goldenButton(form, '重新检查').click());
    assert.equal(submit.disabled, false);
    await changeImportedField(window, role, '工程师');
    assert.deepEqual(labels(), ['账号', '密码']);
    assert.match(submit.textContent, /^登 录/);
    assert.equal(submit.disabled, true);
    let [account, password] = credentials();
    await changeImportedField(window, account, '   ');
    await changeImportedField(window, password, ' pass ');
    assert.equal(submit.disabled, true);
    await changeImportedField(window, account, '  engineer  ');
    assert.equal(submit.disabled, false);
    await React.act(async () => submit.click());
    assert.deepEqual(requests, [{ username: 'engineer', password: ' pass ', role: '工程师' }]);

    await changeImportedField(window, role, '管理员');
    assert.deepEqual(labels(), ['账号', '密码']);
    assert.match(submit.textContent, /^登 录/);
    await changeImportedField(window, role, '操作员');
    assert.deepEqual(labels(), []);
    await changeImportedField(window, role, '管理员');
    assert.deepEqual(credentials().map(input => input.value), ['', '']);
    assert.equal(submit.disabled, true);
    [account, password] = credentials();
    await changeImportedField(window, account, 'admin');
    await changeImportedField(window, password, 'another password');
    await changeImportedField(window, role, '操作员');
    assert.match(submit.textContent, /^直接登录/);
    assert.equal(submit.disabled, false);
    await React.act(async () => submit.click());
    assert.deepEqual(requests.at(-1), { username: '', password: '', role: '操作员' });
    assert.match(submit.textContent, /^正在登录…/);
    assert.equal(submit.disabled, true);
    await React.act(async () => operatorLogin.resolve({ username: '操作员', role: '操作员' }));
    assert.ok(document.querySelector('.app-shell'));
  });
});

async function openRecordsAfterLogin(document, window, username = 'admin', role = '管理员') {
  await loginDesktop(document, window, username, role);
  await React.act(async () => { [...document.querySelectorAll('.legacy-nav button')].find(button => button.textContent === '数据管理').click(); });
}

function manualUiBackend(transport, logout = () => ({ ok: true })) {
  const backend = async (method, params) => {
    switch (method) {
      case 'system.status': return { database: { ready: true }, recording: { phase: 'idle' }, capabilities: { recording: true, manual_capture: true } };
      case 'auth.login': return { username: params.username, role: params.role };
      case 'auth.logout': return logout();
      case 'test.config_choices': return { choices: [
        { config_id: '2', config_name: '配置 A' }, { config_id: '9007199254740993', config_name: '配置 B' },
      ], next_cursor: null, scanned: 2 };
      case 'test.today_statistics': return { total: 0, ok: 0, ng: 0 };
      case 'records.models': return [];
      case 'records.list': return { records: [], total: 0, page: 1, page_size: 50 };
      default: throw new Error(`unexpected method ${method}`);
    }
  };
  backend.invokeManualCapture = transport;
  return backend;
}

function manualSnapshot(phase, values = {}) {
  return { job_id: 'job-1', phase, request_id: 'request-1', received_frames: '6000', durable_frames: '4800', ...values };
}

function analysisTestPage(jobId, audioId, configId = '7', phase = 'record_committed', judgment = false) {
  const prop = {
    status: { database: { ready: true }, recording: { phase: 'idle' }, capabilities: { recording: true, manual_capture: true, record_analysis: true, manual_judgment: judgment } },
    selectedConfigs: [{ config_id: configId, config_name: '验收配置' }],
    capture: { state: { phase, jobId, audioDataId: audioId }, blocked: false },
  };
  return React.createElement(pages.TestPage, prop);
}

function analysisFixture(jobId = 'job-1', audioId = 'audio-1') {
  return { job_id: jobId, audio_data_id: audioId, config_id: '7', phase: 'complete', result: {
    audio_data_id: audioId, sample_rate: 48000, start_frame: 12000, end_frame: 60000,
    channels: [{
      source_channel: 0, role: 'sound', calibrated: true,
      waveform: [{ time_sec: 0.25, min: -0.2, max: 0.2 }, { time_sec: 1, min: -0.4, max: 0.5 }],
      fft: { frequencies_hz: [0, 500, 1000], levels_db: [null, 42, 39], unit: 'dB_SPL', weighting: 'Z' },
      stft: { times_sec: [0.25, 1], frequencies_hz: [200, 500], levels_db: [[20, null], [40, 36]] },
      octave: { frequencies_hz: [250, 500, 1000], levels_db: [25, 45, 33], unit: 'dB_SPL', weighting: 'A' },
      spl_leq_db: 45.39, spl_trace: { times_sec: [0.25, 1], levels_db: [null, 44.3] }, vibration: null, warnings: [],
    }, {
      source_channel: 5, role: 'vibration', calibrated: false, waveform: [], fft: null, stft: null,
      octave: null, spl_leq_db: null, spl_trace: null, warnings: ['该通道幅值未校准'],
      vibration: { times_sec: [0.25, 1], rms_values: [0.1, 0.12], peak_values: [0.2, 0.26],
        frequency_times_sec: [0.25, 1], dominant_frequency_values_hz: [110, 114], fundamental_frequency_values_hz: [110, 110] },
    }],
  } };
}

function audioImportPage({ configs = [{ config_id: '7', config_name: '验收配置' }], phase = 'idle', capture, recording = false, clipPlayback = false } = {}) {
  return React.createElement(pages.TestPage, {
    status: { database: { ready: true }, recording: { phase }, capabilities: {
      imported_audio_analysis: true, imported_audio_clip_playback: clipPlayback, record_analysis: recording, manual_judgment: recording,
    } },
    selectedConfigs: configs, capture,
  });
}

function audioImportSource(configId = '7') {
  return { ok: true, value: { canceled: false, source: {
    source_token: 'wav-source', config_id: configId, config_name: '验收配置', file_name: '离线样本.wav',
    sample_rate: 8000, wav_channels: 3, frames: '8000', selected_channels: [5],
    default_start_seconds: 0.75, default_duration_seconds: 0.4,
  } } };
}

function completeAudioImport(analysisId, request) {
  const start = request.frame_range ? Number(request.frame_range.start_frame) : Math.floor(request.start_seconds * 8000);
  const end = request.frame_range ? Number(request.frame_range.end_frame)
    : Math.min(8000, Math.floor((request.start_seconds + request.duration_seconds) * 8000));
  const assignments = request.assignments.filter(assignment => assignment.kind !== 'ignore');
  return { ok: true, value: { source_token: 'wav-source', analysis_id: analysisId, phase: 'complete', result: {
    sample_rate: 8000, start_frame: start, end_frame: end, ai_run: false, assignments,
    warnings: !request.frame_range && request.start_seconds + request.duration_seconds > 1 ? [{ code: 'window_clamped', message: '分析窗口已截到文件末尾。' }] : [],
    overview: assignments.map(assignment => ({ wav_channel: assignment.wav_channel, sampled: assignment.wav_channel === 1, stft: {
      times_sec: [0.125, 0.5, 0.875], frequencies_hz: [250, 500], levels_db: [[5, 8, 7], [8, 12, 11]],
    } })),
    channels: assignments.map(assignment => ({ source_channel: assignment.wav_channel, role: 'sound',
      calibrated: request.use_calibration && assignment.kind === 'config', warnings: [], waveform: [
        { time_sec: start / 8000, min: -0.3, max: 0.3 }, { time_sec: (end - 1) / 8000, min: -0.4, max: 0.4 },
      ], stft: { times_sec: [start / 8000], frequencies_hz: [250, 500], levels_db: [[8], [12]] },
    })),
    judgment: { status: 'ok', checks: assignments.filter(assignment => assignment.kind === 'config').map(assignment => ({
      source_channel: assignment.wav_channel, metric: 'fft', status: 'ok',
    })) },
  } } };
}

function importedAudioBackend() {
  return async method => {
    if (method === 'test.today_statistics') return { total: 1, ok: 0, ng: 0 };
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    assert.equal(method, 'test.analysis_status');
    return analysisFixture();
  };
}

function audioImportButton(root, name) {
  const button = [...root.querySelectorAll('button')].find(element => element.textContent.trim() === name);
  assert.ok(button, `missing button ${name}`);
  return button;
}

async function changeImportedField(window, input, value) {
  const select = input.tagName === 'SELECT';
  const type = select ? window.HTMLSelectElement : window.HTMLInputElement;
  await React.act(async () => {
    Object.getOwnPropertyDescriptor(type.prototype, 'value').set.call(input, value);
    input.dispatchEvent(new window.Event(select ? 'change' : 'input', { bubbles: true }));
  });
}

async function brushImportedOverview(dashboard, window, fromX, toX) {
  const canvas = dashboard.querySelector('canvas[aria-label^="全文件时频图"]');
  assert.ok(canvas);
  canvas.getBoundingClientRect = () => ({ left: 0, top: 0, width: 493, height: 200 });
  function pointer(type, x) {
    const event = new window.MouseEvent(type, { bubbles: true, clientX: x, clientY: 60 });
    Object.defineProperty(event, 'pointerId', { value: 7 });
    canvas.dispatchEvent(event);
  }
  await React.act(async () => {
    pointer('pointerdown', fromX);
    pointer('pointermove', toX);
    pointer('pointerup', toX);
  });
}

test('imported WAV maps channels, displays its temporary review and reanalyzes the same source', async () => {
  const calls = [];
  const runs = new Map();
  let busy = true;
  const backend = importedAudioBackend();
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.import_audio_pick_source') return audioImportSource();
    if (method === 'test.import_audio_release') return { ok: true, value: { released: true } };
    if (method === 'test.import_audio_analyze') {
      assert.match(params.analysis_id, /^[0-9a-f]{32}$/);
      assert.equal(runs.has(params.analysis_id), false);
      runs.set(params.analysis_id, params);
      return { ok: true, value: { source_token: 'wav-source', analysis_id: params.analysis_id } };
    }
    assert.equal(method, 'test.import_audio_status');
    if (busy) {
      busy = false;
      return { ok: false, error: { code: 'BACKEND_BUSY', message: '正在处理其他请求', requestMayHaveBeenSent: false } };
    }
    const reply = completeAudioImport(params.analysis_id, runs.get(params.analysis_id));
    const result = reply.value.result;
    result.channels[0].loudness = { times_sec: [result.start_frame / 8000], values: [1.25], unit: 'sone',
      max: 1.25, average: 1.25, max_sone: 1.25, average_sone: 1.25 };
    return reply;
  };
  await withMountedPage(audioImportPage(), backend, async (document, window) => {
    const dashboard = document.querySelector('.legacy-dashboard');
    const dialog = () => document.querySelector('[role=dialog]');
    await React.act(async () => audioImportButton(document, '导入音频分析').click());
    assert.equal(dialog().querySelector('[aria-label="分析配置"]').value, '7');
    await React.act(async () => audioImportButton(dialog(), '选择 WAV 文件').click());
    const mapping = index => dialog().querySelector(`[aria-label="WAV 通道 ${index} 用途"]`);
    assert.equal(mapping(1).value, 'chart');
    await changeImportedField(window, mapping(1), 'config:5');
    assert.equal(mapping(2).querySelector('[value="config:5"]').disabled, true);
    await changeImportedField(window, mapping(3), 'ignore');
    assert.equal(dialog().querySelector('[type=checkbox]').checked, true);
    assert.match(dialog().textContent, /超出文件末尾/);
    await React.act(async () => audioImportButton(dialog(), '开始分析').click());
    const [first] = runs.values();
    assert.deepEqual(first, { source_token: 'wav-source', analysis_id: first.analysis_id,
      start_seconds: 0.75, duration_seconds: 0.4, use_calibration: true,
      assignments: [{ wav_channel: 0, kind: 'config', config_channel: 5 }, { wav_channel: 1, kind: 'chart' }, { wav_channel: 2, kind: 'ignore' }],
    });
    assert.equal(dialog(), null);
    assert.match(dashboard.textContent, /正在分析导入音频/);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 320)));
    const statusReads = calls.filter(([method]) => method === 'test.import_audio_status');
    assert.deepEqual(statusReads, Array(2).fill(['test.import_audio_status', { source_token: 'wav-source', analysis_id: first.analysis_id }]));
    assert.match(dashboard.textContent, /导入音频分析已完成.*CH6 \/ WAV 1.*仅图表 \/ WAV 2/);
    assert.match(dashboard.textContent, /临时 WAV离线样本.wav.*0.75–1 s.*AI 判定未运行/);
    assert.match(dashboard.textContent, /分析窗口已截到文件末尾/);
    assert.ok(dashboard.querySelector('canvas[aria-label*="WAV 波形"]'));
    assert.equal(dashboard.querySelectorAll('select option').length, 2);
    assert.ok(dashboard.querySelector('canvas[aria-label^="响度趋势"]'));
    assert.match(dashboard.textContent, /平均响度1\.25 sone/);
    assert.doesNotMatch(dashboard.textContent, /峰值响度/);
    await changeImportedField(window, dashboard.querySelector('select'), '1');
    assert.equal(dashboard.querySelector('canvas[aria-label^="响度趋势"]'), null);
    assert.doesNotMatch(dashboard.textContent, /平均响度|峰值响度/);
    await React.act(async () => audioImportButton(document, '重新分析').click());
    assert.equal(mapping(1).value, 'config:5');
    assert.equal(mapping(3).value, 'ignore');
    const [start, duration] = dialog().querySelectorAll('[type=number]');
    await changeImportedField(window, start, '0.25');
    await changeImportedField(window, duration, '0.5');
    await React.act(async () => audioImportButton(dialog(), '开始分析').click());
    const second = [...runs.values()][1];
    assert.notEqual(second.analysis_id, first.analysis_id);
    assert.deepEqual(second, { ...first, analysis_id: second.analysis_id, start_seconds: 0.25, duration_seconds: 0.5 });
    assert.match(dashboard.textContent, /0.25–0.75 s/);
    assert.doesNotMatch(dashboard.textContent, /分析窗口已截到文件末尾/);
    assert.equal(calls.filter(([method]) => method === 'test.import_audio_pick_source').length, 1);
    await React.act(async () => audioImportButton(document, '关闭导入结果').click());
    assert.deepEqual(calls.at(-1), ['test.import_audio_release', { source_token: 'wav-source' }]);
    assert.match(dashboard.textContent, /暂无检测结果/);
  });
});

test('whole-file WAV brushing keeps exact frame boundaries through rerun and playback', async () => {
  const calls = [];
  const runs = new Map();
  let pollCount = 0;
  let plays = 0;
  let playingReads = 0;
  let stopping = false;
  const backend = importedAudioBackend();
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.import_audio_pick_source') return audioImportSource();
    if (method === 'test.import_audio_release') return { ok: true, value: { released: true } };
    if (method === 'test.import_audio_analyze') {
      runs.set(params.analysis_id, params);
      return { ok: true, value: { source_token: params.source_token, analysis_id: params.analysis_id } };
    }
    if (method === 'test.import_audio_status') {
      const reply = completeAudioImport(params.analysis_id, runs.get(params.analysis_id));
      const { overview, channels, start_frame, sample_rate } = reply.value.result;
      overview[0].stft.color_scale_db = [-110, 10];
      channels[0].stft.color_scale_db = [-110, 10];
      channels[0].stft_score = { times_sec: [(start_frame + 16) / sample_rate], scores: [82.5],
        summary_score: 82.5, summary_mode: 'percentile', percentile: 25 };
      return reply;
    }
    if (method === 'test.import_audio_play_clip') {
      plays += 1;
      const { source_token, analysis_id, playback_id } = params;
      return { ok: true, value: { source_token, analysis_id, playback_id } };
    }
    if (method === 'test.import_audio_stop_clip') {
      stopping = true;
      return { ok: true, value: { stopped: true } };
    }
    assert.equal(method, 'test.import_audio_clip_status');
    if (plays === 2) return { ok: true, value: { ...params, phase: 'completed', timing: {
      source_sample_rate: 8000, device_sample_rate: 8000, source_frames: '4000', device_frames: '4000', copied_device_frames: '4000',
    } } };
    if (stopping) return { ok: true, value: { ...params, phase: pollCount++ ? 'stopped' : 'stopping' } };
    return { ok: true, value: { ...params, phase: 'playing', timing: {
      source_sample_rate: 8000, device_sample_rate: 44100, source_frames: '4000', device_frames: '22050',
      copied_device_frames: playingReads++ ? '5000' : 5000,
    } } };
  };
  await withMountedPage(audioImportPage({ clipPlayback: true }), backend, async (document, window) => {
    const dialog = () => document.querySelector('[role=dialog]');
    await React.act(async () => audioImportButton(document, '导入音频分析').click());
    await React.act(async () => audioImportButton(dialog(), '选择 WAV 文件').click());
    await changeImportedField(window, dialog().querySelector('[aria-label="WAV 通道 1 用途"]'), 'config:5');
    await React.act(async () => audioImportButton(dialog(), '开始分析').click());
    const dashboard = document.querySelector('.legacy-dashboard');
    const select = dashboard.querySelector('select');
    const status = label => dashboard.querySelector(`[role="status"][aria-label="${label}"]`).textContent;
    const playbackRate = () => dashboard.querySelector('[aria-label="片段播放采样率"]');
    const fixedScaleCaptionCount = () => dashboard.querySelectorAll('[data-testid="stft-color-scale"]').length;
    const score = () => dashboard.querySelector('[data-testid="stft-score-summary"]')?.textContent;
    assert.equal(fixedScaleCaptionCount(), 0);
    assert.equal(score(), undefined);
    assert.ok(dashboard.querySelector('canvas[aria-label^="全文件时频图"]'));
    await React.act(async () => audioImportButton(dashboard, '显示分析区间时频图').click());
    assert.equal(fixedScaleCaptionCount(), 0);
    assert.equal(score(), undefined);
    await React.act(async () => audioImportButton(dashboard, '显示全文件时频图').click());
    await changeImportedField(window, select, '1');
    assert.equal(score(), undefined);
    assert.equal(fixedScaleCaptionCount(), 0);
    assert.match(dashboard.textContent, /文件全长 1 s · 8000 帧 · 概览采用抽样绘制/);
    await React.act(async () => audioImportButton(dashboard, '显示分析区间时频图').click());
    assert.ok(dashboard.querySelector('canvas[aria-label^="分析区间时频图"]'));
    await React.act(async () => audioImportButton(dashboard, '显示全文件时频图').click());
    await brushImportedOverview(dashboard, window, 295, 95);
    assert.equal(status('WAV 选区'), '起始帧 1000 · 结束帧 5000（不含）');
    assert.equal(status('本次分析帧区间'), '本次分析 · 起始帧 6000 · 结束帧 8000（不含）');
    await React.act(async () => audioImportButton(dashboard, '重新分析选区').click());
    const [first, second] = runs.values();
    assert.notEqual(second.analysis_id, first.analysis_id);
    assert.deepEqual(second, { ...first, analysis_id: second.analysis_id, start_seconds: 0.125, duration_seconds: 0.5,
      frame_range: { start_frame: '1000', end_frame: '5000' } });
    assert.equal(status('本次分析帧区间'), '本次分析 · 起始帧 1000 · 结束帧 5000（不含）');
    await React.act(async () => audioImportButton(dashboard, '播放片段').click());
    const [, played] = calls.find(([method]) => method === 'test.import_audio_play_clip');
    assert.match(played.playback_id, /^[0-9a-f]{32}$/);
    const id = { source_token: 'wav-source', analysis_id: second.analysis_id, playback_id: played.playback_id };
    assert.deepEqual(played, { ...id, wav_channel: 1, start_frame: '1000', end_frame: '5000' });
    assert.equal(playbackRate(), null);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 275)));
    assert.equal(playbackRate()?.textContent.trim(), '8,000 Hz → 44,100 Hz');
    await changeImportedField(window, dashboard.querySelector('select'), '0');
    assert.equal(fixedScaleCaptionCount(), 0);
    assert.equal(score(), undefined);
    await brushImportedOverview(dashboard, window, 145, 345);
    assert.equal(status('WAV 选区'), '起始帧 2000 · 结束帧 6000（不含）');
    assert.match(status('片段播放状态'), /正在播放片段.*WAV 2 · 起始帧 1000 · 结束帧 5000（不含）/);
    await React.act(async () => audioImportButton(dashboard, '停止播放').click());
    assert.deepEqual(calls.at(-1), ['test.import_audio_stop_clip', id]);
    assert.equal(audioImportButton(dashboard, '播放片段').disabled, true);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 275)));
    assert.match(status('片段播放状态'), /正在停止播放.*WAV 2 · 起始帧 1000 · 结束帧 5000（不含）/);
    assert.equal(audioImportButton(dashboard, '播放片段').disabled, true);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 275)));
    assert.match(status('片段播放状态'), /片段已停止/);
    assert.equal(playbackRate()?.textContent.trim(), '8,000 Hz → 44,100 Hz');
    assert.equal(audioImportButton(dashboard, '播放片段').disabled, false);
    assert.deepEqual(calls.filter(([method]) => method === 'test.import_audio_clip_status'), Array(4).fill(['test.import_audio_clip_status', id]));
    await React.act(async () => audioImportButton(dashboard, '播放片段').click());
    assert.equal(plays, 2);
    assert.match(status('片段播放状态'), /片段播放结束/);
    assert.equal(playbackRate(), null);
  });
});

function recordedReviewPage({ job = 'job-1', audio = 'audio-1', config = '7', phase = 'record_committed', enabled = true, factory } = {}) {
  return React.createElement(pages.TestPage, {
    status: { database: { ready: true }, recording: { phase: 'idle' }, capabilities: {
      recording: true, manual_capture: true, record_analysis: true, manual_judgment: true,
      record_review: enabled, imported_audio_clip_playback: true,
    } },
    selectedConfigs: [{ config_id: config, config_name: '验收配置' }],
    capture: { state: { phase, jobId: job, audioDataId: audio, origin: 'manual', configId: '7' }, blocked: phase !== 'record_committed' },
    factory,
  });
}

function recordedReviewSource(token) {
  return { ...audioImportSource().value.source, source_token: token, file_name: 'saved.WAV',
    config_name: '冻结录音配置', wav_channels: 2, selected_channels: [5, 0], default_start_seconds: 0.25, default_duration_seconds: 0.5,
    default_start_frame: '2000', default_end_frame: '6000' };
}

function completeRecordedReview(params, job, audio, request) {
  const source = recordedReviewSource(params.source_token);
  const result = completeAudioImport(params.analysis_id, request ?? {
    start_seconds: source.default_start_seconds, duration_seconds: source.default_duration_seconds, use_calibration: true,
    assignments: source.selected_channels.map((config_channel, wav_channel) => ({ wav_channel, kind: 'config', config_channel })),
  });
  result.value.result.channels[0].role = 'vibration';
  return { ok: true, value: { ...result.value, ...params, source, recording_job_id: job, audio_data_id: audio } };
}

function partialReviewPage({ job = 'early-job', request = 'early-request', config = '7', phase = 'partial', eligible = true, factory } = {}) {
  return React.createElement(pages.TestPage, {
    status: { database: { ready: true }, recording: { phase: 'idle' }, capabilities: {
      recording: true, manual_capture: true, record_analysis: true, manual_judgment: true,
      record_review: true, imported_audio_clip_playback: true,
    } },
    selectedConfigs: [{ config_id: config, config_name: '验收配置' }],
    capture: { state: { phase, jobId: job, requestId: request, origin: 'manual', configId: '7', audioDataId: null,
      receivedFrames: '8024', durableFrames: '8000', partialAnalysis: 'complete', partialReviewAvailable: eligible },
    blocked: phase !== 'partial' },
    factory,
  });
}

function completePartialReview(params, job, requestId, editedWindow) {
  const reply = completeRecordedReview(params, job, null, editedWindow);
  delete reply.value.audio_data_id;
  reply.value.request_id = requestId;
  reply.value.source.file_name = 'early.WAV';
  reply.value.source.recording = { kind: 'partial', job_id: job, request_id: requestId };
  return reply;
}

function partialReviewBackend() {
  const fallback = importedAudioBackend();
  return async (method, params) => {
    if (method !== 'test.partial_analysis_status') return fallback(method, params);
    const response = partialAnalysisFixture(params.job_id, params.request_id);
    response.result.sample_rate = 8000;
    response.result.start_frame = 2000;
    response.result.end_frame = 6000;
    return response;
  };
}

test('partial review keeps frozen WAV frames and request identity through reanalysis, playback and return', async () => {
  const calls = [];
  const opens = [];
  const analyses = [];
  const backend = partialReviewBackend();
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    switch (method) {
      case 'test.partial_review_open':
        opens.push(params);
        if (opens.length === 1) return { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '首个回执丢失', requestMayHaveBeenSent: true } };
        return goldenSuccess({ source_token: params.analysis_id, analysis_id: params.analysis_id });
      case 'test.import_audio_analyze':
        analyses.push(params);
        return goldenSuccess({ source_token: params.source_token, analysis_id: params.analysis_id });
      case 'test.import_audio_status': {
        const reply = completePartialReview(params, 'early-job', 'early-request', analyses.find(run => run.analysis_id === params.analysis_id));
        reply.value.result.judgment.checks.push({ source_channel: null, metric: 'ai', status: 'unavailable', detail: 'AI 项目' });
        return reply;
      }
      case 'test.import_audio_play_clip':
        return goldenSuccess({ source_token: params.source_token, analysis_id: params.analysis_id, playback_id: params.playback_id });
      case 'test.import_audio_clip_status': return goldenSuccess({ ...params, phase: 'playing' });
      case 'test.import_audio_stop_clip': return goldenSuccess({ stopped: true });
      case 'test.import_audio_release': return goldenSuccess({ released: true });
      default: throw new Error('unexpected method ' + method);
    }
  };
  await withMountedPage(partialReviewPage({ eligible: false }), backend, async (document, window, root) => {
    const dashboard = document.querySelector('.legacy-dashboard');
    const original = () => dashboard.querySelector('[data-testid="partial-analysis-status"]');
    const open = () => dashboard.querySelector('[data-testid="partial-review-open"]');
    const reviewState = () => dashboard.querySelector('[data-testid="partial-review-status"]');
    const click = (name, container = dashboard) => React.act(async () => audioImportButton(container, name).click());
    assert.equal(original().textContent, '早停录音分析已完成');
    assert.equal(open(), null);
    const factory = { available: true, confirmed: true, locked: true, label: '监听中',
      snapshot: factorySnapshot('ready', { config_id: '7', plc_active: false }) };
    await React.act(async () => root.render(partialReviewPage({ factory })));
    assert.equal(open().disabled, true);
    await React.act(async () => root.render(partialReviewPage()));
    await React.act(async () => open().click());
    assert.equal(opens.length, 2);
    assert.match(opens[0].analysis_id, /^[a-f0-9]{32}$/);
    assert.deepEqual(opens[0], { job_id: 'early-job', request_id: 'early-request', analysis_id: opens[0].analysis_id });
    assert.deepEqual(opens[0], opens[1]);
    const source_token = opens[0].analysis_id;
    assert.equal(reviewState().textContent, '早停录音框选分析已完成');
    assert.match(dashboard.textContent, /临时复核early\.WAV.*文件全长 1 s · 8000 帧/);
    assert.doesNotMatch(dashboard.textContent, /AI 判定|判定状态|合格（OK）/);
    assert.equal(judgmentControl(document, '手工合格').disabled, true);
    assert.ok(dashboard.querySelector('canvas[aria-label^="全文件时频图"]'));
    assert.deepEqual([...dashboard.querySelectorAll('.recorded-frame-fields input')].map(input => input.value), ['2000', '6000']);
    await changeImportedField(window, dashboard.querySelector('select'), '1');
    await brushImportedOverview(dashboard, window, 295, 95);
    await click('重新分析选区');
    const [rerun] = analyses;
    assert.notEqual(rerun.analysis_id, source_token);
    const range = { start_frame: '1000', end_frame: '5000' };
    assert.deepEqual(rerun, { source_token, analysis_id: rerun.analysis_id, start_seconds: 0.125, duration_seconds: 0.5,
      use_calibration: true, frame_range: range, assignments: [{ wav_channel: 0, kind: 'config', config_channel: 5 },
        { wav_channel: 1, kind: 'config', config_channel: 0 }] });
    assert.match(dashboard.querySelector('[aria-label="本次分析帧区间"]').textContent, /1000.*5000/);
    await click('播放片段');
    const [, played] = calls.find(([method]) => method === 'test.import_audio_play_clip');
    const clip = { source_token, analysis_id: rerun.analysis_id, playback_id: played.playback_id };
    assert.deepEqual(played, { ...clip, wav_channel: 1, ...range });
    assert.match(dashboard.querySelector('[aria-label="片段播放状态"]').textContent, /正在播放片段/);
    await click('返回原早停分析', document);
    assert.deepEqual(calls.slice(-2), [['test.import_audio_stop_clip', clip],
      ['test.import_audio_release', { source_token, recording_job_id: 'early-job', request_id: 'early-request' }]]);
    assert.equal(reviewState(), null);
    assert.equal(original().textContent, '早停录音分析已完成');
  });
});

test('partial review releases lost admission and rejects another receipt, unverified frame count or changed pinned channels', async () => {
  const calls = [];
  let admitOld;
  const replies = [];
  const backend = partialReviewBackend();
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.import_audio_release') return goldenSuccess({ released: true });
    if (method === 'test.partial_review_open') {
      const ack = goldenSuccess({ source_token: params.analysis_id, analysis_id: params.analysis_id });
      if (params.job_id === 'early-job') return new Promise(resolve => { admitOld = () => resolve(ack); });
      return ack;
    }
    assert.equal(method, 'test.import_audio_status');
    return new Promise(resolve => replies.push(change => {
      const reply = completePartialReview(params, 'next-job', 'next-request');
      change(reply.value);
      resolve(reply);
    }));
  };
  await withMountedPage(partialReviewPage(), backend, async (document, _window, root) => {
    const open = () => document.querySelector('[data-testid="partial-review-open"]');
    const reviewStatus = () => document.querySelector('[data-testid="partial-review-status"]');
    const fields = () => document.querySelector('.recorded-frame-fields');
    const reply = update => React.act(async () => replies.shift()(update));
    await React.act(async () => open().click());
    const [, { analysis_id }] = calls[0];
    const release = ['test.import_audio_release', { source_token: analysis_id, recording_job_id: 'early-job', request_id: 'early-request' }];
    await React.act(async () => root.render(partialReviewPage({ config: '8' })));
    assert.deepEqual(calls.at(-1), release);
    assert.equal(open(), null);
    await React.act(async () => root.render(partialReviewPage({ job: 'next-job', request: 'next-request' })));
    await React.act(async () => open().click());
    await React.act(async () => admitOld());
    assert.deepEqual(calls.at(-1), release);
    const mismatch = [
      value => { value.request_id = 'early-request'; },
      value => { value.source.recording.request_id = 'early-request'; },
      value => { value.source.frames = '8001'; },
    ];
    for (const change of mismatch) {
      await reply(change);
      assert.match(reviewStatus().textContent, /早停录音框选分析待确认/);
      assert.equal(fields(), null);
      await React.act(async () => audioImportButton(document, '查看分析状态').click());
    }
    await reply(value => { value.phase = 'running'; });
    assert.match(reviewStatus().textContent, /正在进行早停录音框选分析/);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 325)));
    await reply(value => {
      value.source.selected_channels.reverse();
      for (const assignment of value.result.assignments) assignment.config_channel = value.source.selected_channels[assignment.wav_channel];
    });
    assert.match(reviewStatus().textContent, /早停录音框选分析待确认/);
    assert.equal(fields(), null);
    await React.act(async () => audioImportButton(document, '查看分析状态').click());
    await reply(() => {});
    assert.equal(reviewStatus().textContent, '早停录音框选分析已完成');
  });
});

test('recorded review retries the same admission, brushes and plays frozen WAV columns, and restores original judgment controls', async () => {
  const calls = [];
  const opens = [];
  const analyses = [];
  const backend = importedAudioBackend();
  backend.invokeJudgment = async (method, params) => {
    assert.equal(method, 'test.judgment_status');
    return recordingJudgment(params.job_id, 'audio-1', 'OK', 'auto');
  };
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.record_review_open') {
      opens.push(params);
      if (opens.length === 1) return { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '任务回执超时', requestMayHaveBeenSent: true } };
      return { ok: true, value: { source_token: params.analysis_id, analysis_id: params.analysis_id } };
    }
    if (method === 'test.import_audio_analyze') {
      analyses.push(params);
      return { ok: true, value: { source_token: params.source_token, analysis_id: params.analysis_id } };
    }
    if (method === 'test.import_audio_status') {
      return completeRecordedReview(params, 'job-1', 'audio-1', analyses.find(run => run.analysis_id === params.analysis_id));
    }
    if (method === 'test.import_audio_play_clip') {
      const { source_token, analysis_id, playback_id } = params;
      return { ok: true, value: { source_token, analysis_id, playback_id } };
    }
    if (method === 'test.import_audio_clip_status') return { ok: true, value: { ...params, phase: 'playing' } };
    if (method === 'test.import_audio_stop_clip') return { ok: true, value: { stopped: true } };
    assert.equal(method, 'test.import_audio_release');
    return { ok: true, value: { released: true } };
  };
  await withMountedPage(recordedReviewPage(), backend, async (document, window) => {
    const dashboard = document.querySelector('.legacy-dashboard');
    const manual = judgmentControl(document, '手工不合格');
    assert.equal(manual.disabled, false);
    await changeImportedField(window, dashboard.querySelector('select'), '5');
    await React.act(async () => audioImportButton(dashboard, '框选分析').click());
    assert.equal(opens.length, 2);
    assert.match(opens[0].analysis_id, /^[0-9a-f]{32}$/);
    assert.deepEqual(opens[0], { job_id: 'job-1', audio_data_id: 'audio-1', analysis_id: opens[0].analysis_id });
    assert.deepEqual(opens[1], opens[0]);
    const source_token = opens[0].analysis_id;
    assert.match(dashboard.textContent, /录音框选分析已完成.*临时复核saved\.WAV.*冻结录音配置/);
    assert.equal(manual.disabled, true);
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.deepEqual([...dashboard.querySelectorAll('select option')].map(option => option.textContent), ['通道 6 / WAV 1（振动）', '通道 1 / WAV 2']);
    await changeImportedField(window, dashboard.querySelector('select'), '1');
    await brushImportedOverview(dashboard, window, 295, 95);
    const range = { start_frame: '1000', end_frame: '5000' };
    assert.equal(dashboard.querySelector('[aria-label="WAV 选区"]').textContent, '起始帧 1000 · 结束帧 5000（不含）');
    await React.act(async () => audioImportButton(dashboard, '重新分析选区').click());
    const [rerun] = analyses;
    assert.notEqual(rerun.analysis_id, opens[0].analysis_id);
    assert.deepEqual(rerun, { source_token, analysis_id: rerun.analysis_id,
      start_seconds: 0.125, duration_seconds: 0.5, use_calibration: true, frame_range: range,
      assignments: [{ wav_channel: 0, kind: 'config', config_channel: 5 }, { wav_channel: 1, kind: 'config', config_channel: 0 }] });
    assert.equal(dashboard.querySelector('[aria-label="本次分析帧区间"]').textContent, '本次分析 · 起始帧 1000 · 结束帧 5000（不含）');
    await React.act(async () => audioImportButton(dashboard, '播放片段').click());
    const [, played] = calls.find(([method]) => method === 'test.import_audio_play_clip');
    const clip = { source_token, analysis_id: rerun.analysis_id, playback_id: played.playback_id };
    assert.deepEqual(played, { ...clip, wav_channel: 1, ...range });
    assert.match(dashboard.querySelector('[aria-label="片段播放状态"]').textContent, /正在播放片段/);

    await React.act(async () => audioImportButton(document, '返回原分析').click());
    assert.deepEqual(calls.slice(-2), [['test.import_audio_stop_clip', clip],
      ['test.import_audio_release', { source_token, recording_job_id: 'job-1', audio_data_id: 'audio-1' }]]);
    assert.match(dashboard.textContent, /录音分析已完成/);
    assert.equal(dashboard.querySelector('select').value, '5');
    assert.equal(manual.disabled, false);
  });
});

test('recorded review releases a late admission on replacement and rejects mismatched recording and config replies', async () => {
  const calls = [];
  let resolveOld;
  let reads = 0;
  const backend = async (method, params) => {
    if (method === 'test.today_statistics') return { total: 1, ok: 1, ng: 0 };
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    assert.equal(method, 'test.analysis_status');
    return analysisFixture(params.job_id, params.job_id === 'job-1' ? 'audio-1' : 'audio-2');
  };
  backend.invokeJudgment = async (method, params) => {
    assert.equal(method, 'test.judgment_status');
    return recordingJudgment(params.job_id, params.job_id === 'job-1' ? 'audio-1' : 'audio-2', 'OK', 'auto');
  };
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.record_review_open') {
      const ack = { ok: true, value: { source_token: params.analysis_id, analysis_id: params.analysis_id } };
      if (params.job_id === 'job-1') return new Promise(resolve => { resolveOld = () => resolve(ack); });
      return ack;
    }
    if (method === 'test.import_audio_release') return { ok: true, value: { released: true } };
    assert.equal(method, 'test.import_audio_status');
    const result = completeRecordedReview(params, 'job-2', ++reads === 1 ? 'unrelated' : 'audio-2');
    if (reads === 2) result.value.source.config_id = '8';
    return result;
  };
  await withMountedPage(recordedReviewPage(), backend, async (document, _window, root) => {
    const dashboard = document.querySelector('.legacy-dashboard');
    const open = () => audioImportButton(dashboard, '框选分析');
    await React.act(async () => open().click());
    assert.match(dashboard.textContent, /正在核对录音框选任务/);
    await React.act(async () => root.render(recordedReviewPage({ job: 'job-2', audio: 'audio-2' })));
    await React.act(async () => resolveOld());
    const releaseOld = ['test.import_audio_release', { source_token: calls[0][1].analysis_id, recording_job_id: 'job-1', audio_data_id: 'audio-1' }];
    assert.deepEqual(calls.slice(1), [releaseOld, releaseOld]);
    assert.match(dashboard.textContent, /录音分析已完成/);

    await React.act(async () => open().click());
    assert.match(dashboard.textContent, /其他录音框选任务/);
    assert.equal(judgmentControl(document, '手工不合格').disabled, true);
    const retry = () => audioImportButton(dashboard, '查看分析状态');
    await React.act(async () => retry().click());
    assert.match(dashboard.textContent, /与原录音或其物理通道不一致/);
    await React.act(async () => retry().click());
    assert.match(dashboard.textContent, /录音框选分析已完成/);

    await React.act(async () => root.render(recordedReviewPage({ job: 'job-2', audio: 'audio-2', phase: 'capturing' })));
    const second = calls.find(([method, params]) => method === 'test.record_review_open' && params.job_id === 'job-2')[1];
    assert.deepEqual(calls.at(-1), ['test.import_audio_release', { source_token: second.analysis_id, recording_job_id: 'job-2', audio_data_id: 'audio-2' }]);
    assert.doesNotMatch(document.body.textContent, /返回原分析|框选分析已完成|播放片段/);
  });
});

test('verified recorded review keeps exact frame editing after failed windows and restores current and AI on recovery', async () => {
  const calls = [];
  const analyses = [];
  const backend = async (method, params) => {
    if (method === 'test.today_statistics') return { total: 1, ok: 1, ng: 0 };
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    assert.equal(method, 'test.analysis_status');
    return { ...analysisFixture(params.job_id), current: currentFixture([[0.25, 0], [0.75, 1.1]], { unit: 'A', phase: 'finished' }) };
  };
  backend.invokeJudgment = async method => {
    assert.equal(method, 'test.judgment_status');
    return recordingJudgment('job-1', 'audio-1', 'NG', 'manual');
  };
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.record_review_open') return { ok: true, value: { source_token: params.analysis_id, analysis_id: params.analysis_id } };
    if (method === 'test.import_audio_analyze') {
      analyses.push(params);
      return { ok: true, value: { source_token: params.source_token, analysis_id: params.analysis_id } };
    }
    if (method === 'test.import_audio_release') return { ok: true, value: { released: true } };
    assert.equal(method, 'test.import_audio_status');
    const { result, ...scope } = completeRecordedReview(params, 'job-1', 'audio-1', analyses.at(-1)).value;
    if (analyses.length < 2) return { ok: true, value: { ...scope, phase: 'failed', detail: '分析窗口超出处理容量' } };
    result.judgment.checks.push({ source_channel: null, metric: 'ai', status: 'unavailable', detail: '冻结配置要求 AI 判定' });
    return { ok: true, value: { ...scope, result } };
  };
  await withMountedPage(recordedReviewPage(), backend, async (document, window) => {
    const dashboard = document.querySelector('.legacy-dashboard');
    const fields = () => [...dashboard.querySelectorAll('.recorded-frame-fields input')];
    const rerun = () => audioImportButton(dashboard, '重新分析选区');
    const current = () => dashboard.querySelector('figure[aria-label="电流趋势"] canvas');
    await React.act(async () => audioImportButton(dashboard, '框选分析').click());
    assert.match(dashboard.textContent, /录音框选分析失败.*分析窗口超出处理容量/);
    assert.deepEqual(fields().map(input => [input.parentElement.textContent, input.value]), [['起始帧', '2000'], ['结束帧（不含）', '6000']]);
    assert.match(current().getAttribute('aria-label'), /^电流趋势/);
    assert.equal(dashboard.textContent.includes('播放片段'), false);
    assert.equal(judgmentControl(document, '手工合格').disabled, true);

    await changeImportedField(window, fields()[0], '6000');
    assert.equal(rerun().disabled, true);
    await changeImportedField(window, fields()[0], '0');
    await changeImportedField(window, fields()[1], '5001');
    await React.act(async () => rerun().click());
    assert.match(dashboard.textContent, /录音框选分析失败/);
    assert.deepEqual(fields().map(input => input.value), ['0', '5001']);
    assert.equal(dashboard.textContent.includes('播放片段'), false);
    await changeImportedField(window, fields()[1], '5000');
    await React.act(async () => rerun().click());

    const source_token = calls[0][1].analysis_id;
    assert.deepEqual(analyses.map(request => [request.source_token, request.frame_range]), [
      [source_token, { start_frame: '0', end_frame: '5001' }], [source_token, { start_frame: '0', end_frame: '5000' }],
    ]);
    assert.equal(calls.filter(([method]) => method === 'test.record_review_open').length, 1);
    assert.match(dashboard.textContent, /录音框选分析已完成/);
    assert.match(dashboard.querySelector('[aria-label="限值判定明细"]').textContent, /AI 判定 · 自动判定不可用 · 冻结配置要求 AI 判定/);
    assert.match(current().getAttribute('aria-label'), /^全文件时频图.*右轴电流 \(A\)/);
    assert.equal(audioImportButton(dashboard, '播放片段').disabled, false);
    await React.act(async () => audioImportButton(document, '返回原分析').click());
    assert.match(dashboard.textContent, /录音分析已完成.*人工不合格（NG）/);
  });
});

test('committed recorded review runs AI only by explicit exact-window action and keeps the original decision', async () => {
  const submitted = [];
  let initialReady = false;
  let terminal = false;
  let statusReads = 0;
  const backend = importedAudioBackend();
  backend.invokeJudgment = async method => {
    assert.equal(method, 'test.judgment_status');
    return recordingJudgment('job-1', 'audio-1', 'NG', 'manual');
  };
  backend.invokeImportedAudio = async (method, params) => {
    if (method === 'test.record_review_open') return goldenSuccess({ source_token: params.analysis_id, analysis_id: params.analysis_id });
    if (method === 'test.import_audio_release') return goldenSuccess({ released: true });
    if (method === 'test.import_audio_analyze') {
      submitted.push(params);
      if (submitted.filter(request => request.run_ai).length === 1 && params.run_ai) {
        return { ok: false, error: { code: 'BACKEND_TIMEOUT', requestMayHaveBeenSent: true, message: '任务回执超时' } };
      }
      return goldenSuccess({ source_token: params.source_token, analysis_id: params.analysis_id });
    }
    assert.equal(method, 'test.import_audio_status');
    const request = submitted.find(item => item.analysis_id === params.analysis_id);
    const response = completeRecordedReview(params, 'job-1', 'audio-1', request);
    const { value } = response;
    value.source.ai_rerun_supported = true;
    value.result.dashboard_layout = { version: 1, rows: 1, columns: 1, panels: [
      { id: 'summary', type: 'result_summary', channel: 'none', row: 0, column: 0, row_span: 1, column_span: 1 },
    ] };
    value.ai_rerun_ready = request?.run_ai ? terminal : initialReady;
    if (request) value.review_ai = { ...request.frame_range, module_status: 'success', ai_label: 'FORGED', score: 0.99, saved: true };
    if (request?.run_ai) {
      statusReads += 1;
      value.review_ai = terminal
        ? { ...request.frame_range, module_status: 'success', ai_label: 'PASS', score: 0.8, summary: '复核完成', saved: true }
        : { ...request.frame_range, module_status: 'running', saved: false };
      value.result.ai_run = terminal;
      value.result.judgment = { status: terminal ? 'ok' : 'unavailable', checks: [
        { source_channel: null, metric: 'ai', status: terminal ? 'ok' : 'unavailable' },
      ] };
    }
    return response;
  };
  await withMountedPage(recordedReviewPage(), backend, async (document, window) => {
    const dashboard = document.querySelector('.legacy-dashboard');
    const button = () => dashboard.querySelector('[data-testid="record-review-run-ai"]');
    const aiStatus = () => dashboard.querySelector('[data-testid="record-review-ai-status"]');
    const fields = () => [...dashboard.querySelectorAll('.recorded-frame-fields input')];
    await React.act(async () => audioImportButton(dashboard, '框选分析').click());
    assert.equal(button(), null);
    assert.equal(aiStatus(), null);
    assert.equal(submitted.length, 0);
    initialReady = true;
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 825)));
    assert.equal(button().closest('section').dataset.dashboardPanel, 'summary');
    await changeImportedField(window, fields()[0], '1001');
    await changeImportedField(window, fields()[1], '5003');
    await React.act(async () => audioImportButton(dashboard, '重新分析选区').click());
    assert.equal(Object.hasOwn(submitted[0], 'run_ai'), false);
    assert.equal(aiStatus(), null);
    assert.doesNotMatch(dashboard.textContent, /FORGED/);

    await React.act(async () => button().click());
    assert.equal(submitted.length, 3);
    const [acoustic, first, retry] = submitted;
    assert.notEqual(first.analysis_id, acoustic.analysis_id);
    assert.deepEqual(first, { ...acoustic, analysis_id: first.analysis_id, run_ai: true });
    assert.deepEqual(retry, first);
    assert.deepEqual(first.frame_range, { start_frame: '1001', end_frame: '5003' });
    assert.match(aiStatus().textContent, /正在运行 AI.*1001.*5003/);
    assert.match(dashboard.textContent, /录音框选分析已完成/);
    assert.doesNotMatch(dashboard.textContent, /临时综合判定/);
    assert.equal(judgmentControl(document, '手工合格').disabled, true);

    terminal = true;
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 350)));
    assert.equal(statusReads, 2);
    assert.match(aiStatus().textContent, /AI 分析完成.*PASS.*评分 0\.8.*请求区间.*1001.*5003.*旧工具链可能按整毫秒边界分析/);
    assert.match(dashboard.textContent, /临时综合判定合格（OK）/);
    await React.act(async () => audioImportButton(document, '返回原分析').click());
    assert.equal(aiStatus(), null);
    assert.match(dashboard.textContent, /录音分析已完成.*人工不合格（NG）/);
  });
});

test('recorded window AI refuses an unmatched frame or unconfirmed success and discards a late receipt on replacement', async () => {
  const sent = [];
  const releases = [];
  let lateStatus;
  const backend = importedAudioBackend();
  backend.invokeImportedAudio = async (method, params) => {
    if (method === 'test.record_review_open') return goldenSuccess({ source_token: params.analysis_id, analysis_id: params.analysis_id });
    if (method === 'test.import_audio_release') { releases.push(params); return goldenSuccess({ released: true }); }
    if (method === 'test.import_audio_analyze') { sent.push(params); return goldenSuccess(params); }
    assert.equal(method, 'test.import_audio_status');
    const request = sent.find(item => item.analysis_id === params.analysis_id);
    const answer = completeRecordedReview(params, 'job-1', 'audio-1', request);
    answer.value.source.ai_rerun_supported = true;
    answer.value.ai_rerun_ready = true;
    if (!request) return answer;
    answer.value.review_ai = { ...request.frame_range, module_status: 'success', ai_label: 'BAD', score: 0.98, saved: true };
    if (request === sent[0]) {
      answer.value.review_ai.end_frame = '7000';
      return answer;
    }
    if (request === sent[1]) {
      answer.value.review_ai.saved = false;
      return answer;
    }
    return new Promise(resolve => { lateStatus = () => resolve(answer); });
  };
  await withMountedPage(recordedReviewPage(), backend, async (document, _window, renderer) => {
    const dashboard = document.querySelector('.legacy-dashboard');
    const button = () => dashboard.querySelector('[data-testid="record-review-run-ai"]');
    const aiStatus = () => dashboard.querySelector('[data-testid="record-review-ai-status"]');
    await React.act(async () => audioImportButton(dashboard, '框选分析').click());
    await React.act(async () => button().click());
    assert.match(aiStatus().textContent, /AI 状态待确认/);
    assert.match(aiStatus().textContent, /请求区间.*2000.*6000/);
    assert.doesNotMatch(aiStatus().textContent, /整毫秒/);
    assert.doesNotMatch(dashboard.textContent, /BAD|0\.98|临时综合判定/);
    await React.act(async () => button().click());
    assert.match(aiStatus().textContent, /AI 结果保存待核对/);
    assert.doesNotMatch(dashboard.textContent, /BAD|0\.98|临时综合判定/);
    await React.act(async () => button().click());
    await React.act(async () => renderer.render(recordedReviewPage({ job: 'another', audio: 'new-audio', phase: 'capturing' })));
    await React.act(async () => lateStatus());
    assert.equal(aiStatus(), null);
    assert.equal(button(), null);
    assert.deepEqual(releases, [{ source_token: sent[2].source_token, recording_job_id: 'job-1', audio_data_id: 'audio-1' }]);
  });
});

test('recorded review releases both lost acknowledgments and yields its provisional source to PLC arm', async () => {
  const calls = [];
  let resolveLate;
  let delayed = false;
  const backend = importedAudioBackend();
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.import_audio_release') return { ok: true, value: { released: true } };
    assert.equal(method, 'test.record_review_open');
    if (delayed) return new Promise(resolve => { resolveLate = resolve; });
    return { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '任务回执超时', requestMayHaveBeenSent: true } };
  };
  const factory = { available: true, confirmed: true, canArm: true, locked: false, snapshot: factorySnapshot('idle'), label: '未监听',
    async arm(configId) { calls.push(['factory.arm', configId]); } };
  await withMountedPage(recordedReviewPage({ factory }), backend, async document => {
    const dashboard = document.querySelector('.legacy-dashboard');
    const open = () => audioImportButton(dashboard, '框选分析');
    const release = source_token => ['test.import_audio_release', { source_token, recording_job_id: 'job-1', audio_data_id: 'audio-1' }];
    await React.act(async () => open().click());
    assert.equal(calls.length, 3);
    assert.deepEqual(calls[0], calls[1]);
    assert.deepEqual(calls[2], release(calls[0][1].analysis_id));
    assert.match(dashboard.textContent, /录音框选分析失败.*任务回执超时/);
    assert.equal(dashboard.querySelector('.recorded-frame-fields'), null);
    await React.act(async () => audioImportButton(document, '返回原分析').click());

    delayed = true;
    await React.act(async () => open().click());
    const next = calls.at(-1)[1].analysis_id;
    assert.notEqual(next, calls[0][1].analysis_id);
    const arm = audioImportButton(document, '启动 PLC 监听');
    assert.equal(arm.disabled, false);
    await React.act(async () => arm.click());
    assert.deepEqual(calls.slice(-2), [release(next), ['factory.arm', '7']]);
    await React.act(async () => resolveLate({ ok: true, value: { source_token: 'unrelated-source', analysis_id: next } }));
    assert.deepEqual(calls.at(-1), release(next));
    assert.doesNotMatch(dashboard.textContent, /正在核对录音框选任务|录音框选分析已完成/);
  });
});

test('uncertain imported clip reconciles its exact request before replay and stops when the review closes', async () => {
  const calls = [];
  let analysis;
  let reads = 0;
  const backend = importedAudioBackend();
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.import_audio_pick_source') return audioImportSource();
    if (method === 'test.import_audio_analyze') {
      analysis = params;
      return { ok: true, value: { source_token: params.source_token, analysis_id: params.analysis_id } };
    }
    if (method === 'test.import_audio_status') return completeAudioImport(params.analysis_id, analysis);
    if (method === 'test.import_audio_play_clip') {
      return { ok: false, error: { code: 'TIMEOUT', message: '播放回执超时', requestMayHaveBeenSent: true } };
    }
    if (method === 'test.import_audio_stop_clip') return { ok: true, value: { stopped: true } };
    if (method === 'test.import_audio_release') return { ok: true, value: { released: true } };
    assert.equal(method, 'test.import_audio_clip_status');
    reads++;
    if (reads === 1) return { ok: true, value: { ...params, playback_id: '0'.repeat(32), phase: 'completed', timing: {
      source_sample_rate: 8000, device_sample_rate: 44100, source_frames: '2000', device_frames: '11025', copied_device_frames: '11025',
    } } };
    if (reads === 2) return { ok: false, error: { code: 'BACKEND_BUSY', message: '后端繁忙', requestMayHaveBeenSent: false } };
    return { ok: true, value: { ...params, phase: 'playing' } };
  };
  await withMountedPage(audioImportPage({ clipPlayback: true }), backend, async document => {
    const dialog = () => document.querySelector('[role=dialog]');
    await React.act(async () => audioImportButton(document, '导入音频分析').click());
    await React.act(async () => audioImportButton(dialog(), '选择 WAV 文件').click());
    await React.act(async () => audioImportButton(dialog(), '开始分析').click());
    const dashboard = document.querySelector('.legacy-dashboard');
    const play = audioImportButton(dashboard, '播放片段');
    await React.act(async () => play.click());
    assert.match(dashboard.textContent, /播放状态待核对.*返回的播放状态与当前任务不符.*WAV 1 · 起始帧 6000 · 结束帧 8000（不含）/);
    assert.equal(dashboard.querySelector('[aria-label="片段播放采样率"]'), null);
    assert.equal(play.disabled, true);
    const [, { source_token, analysis_id, playback_id }] = calls.find(([method]) => method === 'test.import_audio_play_clip');
    const id = { source_token, analysis_id, playback_id };
    assert.deepEqual(calls.at(-1), ['test.import_audio_clip_status', id]);
    await React.act(async () => audioImportButton(dashboard, '核对播放状态').click());
    assert.equal(play.disabled, true);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 320)));
    assert.match(dashboard.textContent, /正在播放片段/);
    assert.deepEqual(calls.filter(([method]) => method === 'test.import_audio_clip_status'), Array(3).fill(['test.import_audio_clip_status', id]));
    assert.equal(calls.filter(([method]) => method === 'test.import_audio_play_clip').length, 1);
    await React.act(async () => audioImportButton(document, '关闭导入结果').click());
    assert.deepEqual(calls.slice(-2), [['test.import_audio_stop_clip', id], ['test.import_audio_release', { source_token }]]);
    assert.doesNotMatch(dashboard.textContent, /播放片段/);
  });
});

test('multiple enabled configs require an explicit choice and live capture releases a late picker', async () => {
  const calls = [];
  let settlePicker;
  const backend = importedAudioBackend();
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.import_audio_pick_source') return new Promise(resolve => { settlePicker = resolve; });
    assert.equal(method, 'test.import_audio_release');
    return { ok: true, value: { released: true } };
  };
  const configs = [{ config_id: '7', config_name: '首选配置' }, { config_id: '8', config_name: '复核配置' }];
  await withMountedPage(audioImportPage({ configs }), backend, async (document, window, root) => {
    await React.act(async () => audioImportButton(document, '导入音频分析').click());
    const dialog = document.querySelector('[role=dialog]');
    const choose = audioImportButton(dialog, '选择 WAV 文件');
    assert.equal(choose.disabled, true);
    await changeImportedField(window, dialog.querySelector('[aria-label="分析配置"]'), '8');
    assert.equal(choose.disabled, false);
    await React.act(async () => choose.click());
    assert.deepEqual(calls, [['test.import_audio_pick_source', { config_id: '8' }]]);
    await React.act(async () => root.render(audioImportPage({ configs, phase: 'capturing' })));
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.equal(audioImportButton(document, '导入音频分析').disabled, true);
    await React.act(async () => settlePicker(audioImportSource('8')));
    assert.deepEqual(calls.at(-1), ['test.import_audio_release', { source_token: 'wav-source' }]);
    assert.equal(document.querySelector('[role=dialog]'), null);
  });
});

test('uncertain imported analyze never presents an earlier review as new or overwrites recording controls', async () => {
  const backend = importedAudioBackend();
  const calls = [];
  const runs = [];
  backend.invokeJudgment = async method => {
    assert.equal(method, 'test.judgment_status');
    return { ok: true, value: { job_id: 'job-1', audio_data_id: 'audio-1', label: 'OK', label_source: 'auto' } };
  };
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.import_audio_pick_source') return audioImportSource();
    if (method === 'test.import_audio_release') return { ok: true, value: { released: true } };
    if (method === 'test.import_audio_analyze') {
      runs.push(params);
      if (runs.length > 1) return { ok: false, error: { code: 'BACKEND_TIMEOUT', message: '任务确认超时', requestMayHaveBeenSent: true } };
      return { ok: true, value: { source_token: 'wav-source', analysis_id: params.analysis_id } };
    }
    assert.equal(method, 'test.import_audio_status');
    const earlier = runs[Math.max(0, runs.length - 2)];
    return completeAudioImport(earlier.analysis_id, earlier);
  };
  const capture = { state: { phase: 'record_committed', jobId: 'job-1', audioDataId: 'audio-1' }, blocked: false };
  await withMountedPage(audioImportPage({ capture, recording: true }), backend, async (document, window) => {
    const dashboard = document.querySelector('.legacy-dashboard');
    assert.match(dashboard.textContent, /录音分析已完成/);
    await changeImportedField(window, dashboard.querySelector('select'), '5');
    const manual = judgmentControl(document, '手工合格');
    assert.equal(manual.disabled, false);
    const dialog = () => document.querySelector('[role=dialog]');
    await React.act(async () => audioImportButton(document, '导入音频分析').click());
    await React.act(async () => audioImportButton(dialog(), '选择 WAV 文件').click());
    await React.act(async () => audioImportButton(dialog(), '开始分析').click());
    assert.match(dashboard.textContent, /导入音频分析已完成/);
    assert.equal(manual.disabled, true);
    for (const start of ['0.25', '0.125']) {
      await React.act(async () => audioImportButton(document, '重新分析').click());
      await changeImportedField(window, dialog().querySelector('[type=number]'), start);
      await React.act(async () => audioImportButton(dialog(), '开始分析').click());
      assert.deepEqual(calls.at(-1), ['test.import_audio_status', { source_token: 'wav-source', analysis_id: runs.at(-1).analysis_id }]);
      assert.match(dashboard.textContent, /后端返回了其他导入任务/);
      assert.doesNotMatch(dashboard.textContent, /导入音频分析已完成/);
      assert.equal(manual.disabled, true);
    }
    assert.equal(new Set(runs.map(run => run.analysis_id)).size, 3);
    await React.act(async () => audioImportButton(document, '关闭导入结果').click());
    assert.match(dashboard.textContent, /录音分析已完成/);
    assert.equal(dashboard.querySelector('select').value, '5');
    assert.equal(manual.disabled, false);
  });
});

test('imported WAV stays pinned across tabs, stops a late-starting clip and releases when switching users', async () => {
  const calls = [];
  const stops = [];
  let request;
  let playback;
  let settlePlayback;
  let stopped = false;
  let statusReads = 0;
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'idle' }, capabilities: { imported_audio_analysis: true, imported_audio_clip_playback: true } };
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'auth.logout') return { ok: true };
    if (method === 'test.config_choices') return { choices: [{ config_id: '7', config_name: '验收配置' }], next_cursor: null, scanned: 1 };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    if (method === 'records.models') return [];
    if (method === 'records.list') return { records: [], total: 0, page: 1, page_size: 50 };
    throw new Error(`unexpected method ${method}`);
  };
  backend.invokeImportedAudio = async (method, params) => {
    calls.push(method);
    if (method === 'test.import_audio_pick_source') return audioImportSource();
    if (method === 'test.import_audio_analyze') {
      request = params;
      return { ok: true, value: { source_token: 'wav-source', analysis_id: params.analysis_id } };
    }
    if (method === 'test.import_audio_play_clip') {
      playback = params;
      return new Promise(resolve => { settlePlayback = resolve; });
    }
    if (method === 'test.import_audio_stop_clip') {
      stops.push(params);
      if (stops.length === 1) return { ok: false, error: { code: 'PLAYBACK_NOT_FOUND', message: '播放尚未启动', requestMayHaveBeenSent: false } };
      if (stops.length === 2) return { ok: false, error: { code: 'BACKEND_BUSY', message: '后端繁忙', requestMayHaveBeenSent: false } };
      stopped = true;
      return { ok: true, value: { stopped: true } };
    }
    if (method === 'test.import_audio_clip_status') return { ok: true, value: { ...params, phase: stopped ? 'stopped' : 'playing' } };
    if (method === 'test.import_audio_release') return { ok: true, value: { released: true } };
    assert.equal(method, 'test.import_audio_status');
    if (++statusReads === 1) return { ok: true, value: { source_token: 'wav-source', analysis_id: params.analysis_id, phase: 'running' } };
    return completeAudioImport(params.analysis_id, request);
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await loginDesktop(document, window);
    await React.act(async () => document.querySelector('.test-config-choice input').click());
    const dialog = () => document.querySelector('[role=dialog]');
    await React.act(async () => audioImportButton(document, '导入音频分析').click());
    await React.act(async () => audioImportButton(dialog(), '选择 WAV 文件').click());
    await React.act(async () => audioImportButton(dialog(), '开始分析').click());
    assert.match(document.querySelector('.legacy-dashboard').textContent, /正在分析导入音频/);
    const nav = document.querySelector('.legacy-nav');
    await React.act(async () => audioImportButton(nav, '数据管理').click());
    assert.equal(document.querySelector('.legacy-dashboard'), null);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 320)));
    assert.equal(statusReads, 1);
    assert.equal(calls.includes('test.import_audio_release'), false);
    await React.act(async () => audioImportButton(nav, '测试').click());
    assert.match(document.querySelector('.legacy-dashboard').textContent, /导入音频分析已完成.*离线样本.wav/);
    await React.act(async () => audioImportButton(document, '重新分析').click());
    assert.match(dialog().textContent, /离线样本.wav/);
    assert.equal(dialog().querySelector('[type=number]').value, '0.75');
    assert.equal(calls.filter(method => method === 'test.import_audio_pick_source').length, 1);
    await React.act(async () => audioImportButton(dialog(), '取消').click());
    const dashboard = () => document.querySelector('.legacy-dashboard');
    await brushImportedOverview(dashboard(), window, 95, 295);
    await React.act(async () => audioImportButton(dashboard(), '播放片段').click());
    assert.match(dashboard().textContent, /正在启动播放.*WAV 1 · 起始帧 1000 · 结束帧 5000（不含）/);
    const id = { source_token: 'wav-source', analysis_id: request.analysis_id, playback_id: playback.playback_id };
    assert.deepEqual(playback, { ...id, wav_channel: 0, start_frame: '1000', end_frame: '5000' });
    await React.act(async () => audioImportButton(nav, '数据管理').click());
    assert.deepEqual(stops, [id]);
    assert.equal(dashboard(), null);
    await React.act(async () => settlePlayback({ ok: true, value: id }));
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 550)));
    assert.deepEqual(stops, Array(3).fill(id));
    assert.equal(calls.includes('test.import_audio_release'), false);
    await React.act(async () => audioImportButton(nav, '测试').click());
    assert.match(dashboard().textContent, /导入音频分析已完成.*离线样本.wav/);
    assert.equal(dashboard().querySelector('[aria-label="WAV 选区"]').textContent, '起始帧 1000 · 结束帧 5000（不含）');
    assert.match(dashboard().querySelector('[aria-label="片段播放状态"]').textContent, /片段已停止/);
    assert.equal(audioImportButton(dashboard(), '播放片段').disabled, false);
    await React.act(async () => document.querySelector('.legacy-user-button').click());
    await React.act(async () => audioImportButton(document.querySelector('.user-menu-panel'), '切换用户').click());
    assert.ok(document.querySelector('.login-card'));
    assert.equal(calls.filter(method => method === 'test.import_audio_release').length, 1);
  });
});

function liveTestPage(jobId = 'job-1', phase = 'capturing', configId = '7', enabled = true) {
  return React.createElement(pages.TestPage, {
    status: { database: { ready: true }, recording: { phase }, capabilities: { manual_capture: true, live_preview: enabled } },
    selectedConfigs: [{ config_id: configId, config_name: '验收配置' }],
    capture: { state: { phase, jobId, audioDataId: null }, blocked: true },
  });
}

function liveFixture(jobId = 'job-1', revision = '9007199254740993') {
  return { job_id: jobId, config_id: '7', phase: 'capturing', revision, snapshot: {
    sample_rate: 48000,
    channels: [{ source_channel: 0,
      waveform: [{ time_sec: 0.25, min: -0.2, max: 0.2 }, { time_sec: 1, min: -0.4, max: 0.5 }],
      stft: { times_sec: [0.25, 1], frequencies_hz: [200, 500], levels_db: [[-25, -35], [-18, -29]] },
    }, { source_channel: 5,
      waveform: [{ time_sec: 0.25, min: -0.1, max: 0.3 }], stft: null,
    }],
  } };
}

test('live preview polls serially and preserves its latest revision until the backend ends the preview', async () => {
  const pending = [];
  const calls = [];
  const preview = liveFixture();
  preview.snapshot.channels[0].stft.color_scale_db = [-90, -5];
  preview.snapshot.channels[0].spl = { status: 'measured', weighting: 'Z', level_db: 61.26, end_frame: '48001' };
  preview.snapshot.channels[1].spl = null;
  await withMountedPage(liveTestPage(), async (method, params) => {
    assert.equal(method, 'test.live_preview');
    calls.push(params);
    return new Promise(resolve => { pending.push(resolve); });
  }, async (document, window) => {
    const charts = document.querySelector('.legacy-dashboard-grid');
    const plot = label => [...charts.querySelectorAll('canvas')].find(canvas => canvas.getAttribute('aria-label').includes(label));
    const waitForPoll = async () => { await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 145)); }); };
    assert.match(charts.textContent, /等待实时预览/);
    await waitForPoll();
    assert.deepEqual(calls, [{ job_id: 'job-1' }]);
    await React.act(async () => { pending.shift()(preview); });
    assert.match(charts.textContent, /实时录音预览.*通道 1.*通道 6.*48000 Hz/);
    const cards = [...charts.querySelectorAll(':scope > section')];
    assert.equal(cards.length, 6);
    assert.ok(cards[1].contains(plot('实时时频图')));
    assert.ok(cards[5].contains(plot('实时录音波形')));
    assert.match(plot('实时时频图').getAttribute('aria-label'), /相对 dB/);
    assert.equal(cards[1].querySelectorAll('[data-testid="stft-color-scale"]').length, 0);
    assert.equal(cards[0].querySelector('.live-spl-reading').textContent, '61.3 dB(Z)');

    const channel = charts.querySelector('select');
    await React.act(async () => {
      channel.value = '5';
      channel.dispatchEvent(new window.Event('change', { bubbles: true }));
    });
    assert.ok(plot('实时录音波形'));
    assert.equal(plot('实时时频图'), undefined);
    assert.equal(cards[1].querySelector('[data-testid="stft-color-scale"]'), null);
    assert.equal(cards[0].querySelector('.live-spl-reading'), null);

    await waitForPoll();
    assert.deepEqual(calls, [{ job_id: 'job-1' }, { job_id: 'job-1', after: '9007199254740993' }]);
    await React.act(async () => { pending.shift()({ ...liveFixture(), snapshot: null }); });
    assert.ok(plot('实时录音波形'));
    assert.equal(channel.value, '5');
    await waitForPoll();
    await React.act(async () => { pending.shift()({ ...liveFixture(), phase: 'ended', snapshot: null }); });
    assert.equal(charts.querySelectorAll('canvas').length, 0);
    assert.match(charts.textContent, /等待录音状态确认/);
    await waitForPoll();
    assert.equal(calls.length, 3);
  });
});

function currentFixture(points, options = {}) {
  return { phase: 'sampling', unit: 'mA', time_quality: 'estimated', detail: null,
    points: points.map(([time_sec, value]) => ({ time_sec, value })), ...options };
}

test('live current trace uses the STFT time axis, a second scale and explicit gaps', async () => {
  const replies = [];
  const first = liveFixture();
  first.snapshot.current = currentFixture([[0.1, 999999], [0.25, 0], [0.375, 2], [0.5, null], [0.625, 1], [0.75, 3], [0.875, null], [1, 0]]);
  await withMountedPage(liveTestPage(), async method => {
    assert.equal(method, 'test.live_preview');
    return new Promise(resolve => replies.push(resolve));
  }, async (document, window) => {
    const figure = () => document.querySelector('figure[aria-label="电流趋势"]');
    const status = () => document.querySelector('[aria-label="电流采样状态"]');
    await React.act(async () => replies.shift()(first));
    const overlay = figure().querySelector('canvas');
    assert.match(overlay.getAttribute('aria-label'), /^实时时频图.*右轴电流 \(mA\)/);
    assert.match(status().textContent, /电流采样中.*时间为估算值/);

    let path = [];
    const strokes = [];
    const text = [];
    const context = new Proxy({
      createLinearGradient() { return { addColorStop() {} }; },
      beginPath() { path = []; },
      moveTo(x, y) { path.push(['move', x, y]); },
      lineTo(x, y) { path.push(['line', x, y]); },
      stroke() { if (this.strokeStyle === '#ffaf45') strokes.push(path.slice()); },
      fillText(value) { text.push(String(value)); },
      measureText(value) { return { width: String(value).length * 6 }; },
    }, { get: (target, key) => target[key] ?? (() => {}) });
    overlay.getBoundingClientRect = () => ({ width: 500, height: 200 });
    overlay.getContext = () => context;
    window.dispatchEvent(new window.Event('resize'));
    assert.deepEqual(strokes[0].map(([kind, x]) => [kind, x]), [
      ['move', 45], ['line', 101.5], ['move', 214.5], ['line', 271], ['move', 384],
    ]);
    assert.ok(text.includes('电流 (mA)'));
    assert.ok(text.includes('3'));
    assert.ok(text.includes('0'));
    assert.equal(text.includes('1000k'), false);

    await changeImportedField(window, document.querySelector('.legacy-dashboard-grid select'), '5');
    assert.match(figure().querySelector('canvas').getAttribute('aria-label'), /^电流趋势/);
    await React.act(async () => {
      await new Promise(resolve => setTimeout(resolve, 145));
      replies.shift()({ ...first, snapshot: null });
    });
    assert.ok(figure());
    const invalid = liveFixture('job-1', '9007199254740994');
    invalid.snapshot.current = currentFixture([[1, 0], [0.5, 1]]);
    await React.act(async () => {
      await new Promise(resolve => setTimeout(resolve, 145));
      replies.shift()(invalid);
    });
    assert.equal(figure(), null);
    assert.equal(status(), null);
    assert.ok(document.querySelector('canvas[aria-label^="实时录音波形"]'));
  });
});

test('live current updates without new audio and keeps sampling while audio is unavailable', async () => {
  const pending = [];
  const calls = [];
  const audio = liveFixture();
  audio.snapshot.current = currentFixture([[0.25, 99]]);
  audio.snapshot.channels[0].spl = { status: 'measured', weighting: 'Z', level_db: 62, end_frame: '48001' };
  const unchanged = { ...audio, snapshot: null };
  const unavailable = { ...unchanged, phase: 'unavailable', revision: null };
  await withMountedPage(liveTestPage(), async (method, params) => {
    assert.equal(method, 'test.live_preview');
    calls.push(params);
    return new Promise(resolve => pending.push(resolve));
  }, async document => {
    const reading = () => document.querySelector('[aria-label="实时电流读数"]');
    const waveform = () => document.querySelector('canvas[aria-label^="实时录音波形"]');
    const currentPlot = () => document.querySelector('figure[aria-label="电流趋势"] canvas');
    const spl = () => document.querySelector('.live-spl-reading');
    async function publish(reply) {
      await React.act(async () => {
        if (!pending.length) await new Promise(resolve => setTimeout(resolve, 145));
        assert.equal(pending.length, 1);
        pending.shift()(reply);
      });
    }

    await publish({ ...unchanged, revision: null, current: currentFixture([[0.25, 4]]) });
    assert.equal(reading().textContent, '4 mA');
    assert.match(currentPlot().getAttribute('aria-label'), /^电流趋势/);
    assert.equal(waveform(), null);
    await publish({ ...audio, current: currentFixture([[0.25, 3]]) });
    assert.equal(reading().textContent, '3 mA');
    assert.match(currentPlot().getAttribute('aria-label'), /^实时时频图.*右轴电流/);
    const wave = waveform();
    assert.ok(wave);

    await publish({ ...unchanged, current: currentFixture([[0.25, 3], [0.5, 0]]) });
    assert.equal(reading().textContent, '0 mA');
    assert.equal(waveform(), wave);
    await publish({ ...unchanged, audio_stale: true, current: currentFixture([[0.5, 0], [0.75, null]]) });
    assert.equal(reading().textContent, '当前采样点缺失');
    assert.match(currentPlot().getAttribute('aria-label'), /^电流趋势/);
    assert.equal(waveform(), null);
    assert.equal(spl(), null);

    await publish({ ...unavailable, current: currentFixture([[0.9, 0.5]], { unit: 'A' }) });
    assert.deepEqual(calls.at(-1), { job_id: 'job-1', after: audio.revision });
    assert.equal(reading().textContent, '0.5 A');
    assert.match(currentPlot().getAttribute('aria-label'), /^电流趋势/);
    await publish({ ...unavailable, current: null });
    assert.equal(reading(), null);
    assert.equal(currentPlot(), null);

    await publish({ ...audio, revision: String(BigInt(audio.revision) + 1n), current: currentFixture([[1, 1]]) });
    assert.equal(reading().textContent, '1 mA');
    assert.ok(waveform());
    assert.ok(spl());
    await publish({ ...unavailable, phase: 'ended', current: currentFixture([[1, 1]]) });
    assert.equal(reading(), null);
    assert.equal(currentPlot(), null);
    const completedCalls = calls.length;
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 145)); });
    assert.equal(calls.length, completedCalls);
  });
});

test('develop preview renders loudness from the eighth acoustic lane without raising the legacy limit', async () => {
  const { LiveRecordingDashboard } = await server.ssrLoadModule('/src/AnalysisDashboard.tsx');
  const audio = liveFixture();
  const channels = Array.from({ length: 8 }, (_, source_channel) => ({ ...audio.snapshot.channels[0], source_channel }));
  const loudness = channels.map(({ source_channel }) => ({ source_channel, status: 'measured', unit: 'phon', value: 40 + source_channel, end_frame: '48001' }));
  const render = develop => React.createElement(LiveRecordingDashboard, { key: String(develop), develop, jobId: 'multi-loudness', configId: '7' });
  await withMountedPage(render(true), async (method, params) => {
    const develop = method === 'develop.live_preview';
    assert.ok(develop || method === 'test.live_preview');
    return { ...audio, ...params, loudness, snapshot: { ...audio.snapshot, channels: develop ? channels : channels.slice(0, 2) } };
  }, async (document, window, root) => {
    await changeImportedField(window, document.querySelector('.analysis-summary-heading select'), '7');
    assert.equal(document.querySelector('[aria-label="实时响度读数"]')?.textContent, '47 phon');
    await React.act(async () => root.render(render(false)));
    assert.equal(document.querySelector('[aria-label="实时响度读数"]'), null);
  });
});

test('develop configuration only explains the disabled Save button when the main form is clean and editable', async () => {
  const { DevelopConfigEditor } = await server.ssrLoadModule('/src/DevelopConfigEditor.tsx');
  const props = { config: {}, fields: { name: '配置', record: '1', analysis: '1', offset: '0', allowIncomplete: false },
    settings: [], channelSettings: [] };
  const show = overrides => documentFor(React.createElement(DevelopConfigEditor, { ...props, ...overrides }));
  const hint = document => document.querySelector('.develop-config-save-hint');
  const clean = show({});
  assert.equal(goldenButton(clean, '保存配置').disabled, true);
  assert.equal(goldenButton(clean, '保存配置').title, '当前无未保存的页内修改；声学参数、黄金样本等弹窗设置已即时保存');
  assert.equal(hint(clean)?.textContent, '当前无未保存修改（弹窗设置已即时保存）');
  for (const overrides of [{ dirty: true }, { disabled: true }, { saveBlocked: true }, { error: '错误' }, { editProblem: '检查修改' }, { needsReadback: true }]) {
    assert.equal(hint(show(overrides)), null);
  }
  assert.equal(goldenButton(show({ dirty: true }), '保存配置').disabled, false);
});

test('live loudness follows the selected sound lane and clears across stale, invalid, failed and replaced jobs', async () => {
  const pending = [];
  const audio = liveFixture();
  audio.snapshot.channels[1].spl = null;
  const unchanged = { ...audio, snapshot: null };
  const measured = { source_channel: 0, status: 'measured', unit: 'sone', value: 0, end_frame: '48001' };
  await withMountedPage(liveTestPage(), async (method, params) => {
    assert.equal(method, 'test.live_preview');
    return new Promise((resolve, reject) => pending.push({ job: params.job_id, resolve, reject }));
  }, async (document, window, root) => {
    const reading = () => document.querySelector('[aria-label="实时响度读数"]');
    const waveform = () => document.querySelector('canvas[aria-label^="实时录音波形"]');
    const spectrogram = () => document.querySelector('canvas[aria-label^="实时时频图"]');
    const lane = () => document.querySelector('.legacy-dashboard-grid select');
    async function read(settle) {
      await React.act(async () => {
        if (!pending.length) await new Promise(resolve => setTimeout(resolve, 145));
        assert.equal(pending.length, 1);
        settle(pending.shift());
      });
    }
    const publish = reply => read(({ job, resolve }) => {
      assert.equal(job, reply.job_id);
      resolve(reply);
    });

    await publish({ ...unchanged, revision: null, loudness: [measured] });
    assert.equal(reading().textContent, '0 sone');
    assert.equal(reading().previousElementSibling.textContent, '实时响度');
    assert.equal(reading().closest('[aria-live], [role="status"]'), null);
    assert.equal(waveform(), null);
    await publish({ ...audio, loudness: [measured] });
    assert.ok(spectrogram());
    await changeImportedField(window, lane(), '5');
    assert.equal(reading(), null);
    assert.ok(waveform());

    await publish({ ...unchanged, loudness: [{ ...measured, unit: 'phon', value: 44.25, end_frame: '9007199254740993' }] });
    assert.equal(lane().value, '5');
    assert.equal(reading(), null);
    await changeImportedField(window, lane(), '0');
    assert.equal(reading().textContent, '44.25 phon');
    for (const [reason, text] of [
      ['awaiting_samples', '等待连续采样'], ['uncalibrated', '麦克风校准不可用'], ['invalid_settings', '响度设置无效'],
      ['stale', '响度读数已过期，等待新采样'], ['calculation_failed', '当前样本无法计算响度'],
    ]) {
      await publish({ ...unchanged, loudness: [{ source_channel: 0, status: 'unavailable', reason }] });
      assert.equal(reading().textContent, text);
      assert.ok(spectrogram());
    }
    for (const end_frame of ['0', '18446744073709551616']) {
      await publish({ ...unchanged, loudness: [{ ...measured, end_frame }] });
      assert.equal(reading(), null);
      assert.ok(waveform());
    }
    await publish({ ...unchanged, loudness: [measured] });
    assert.equal(reading().textContent, '0 sone');
    await read(({ reject }) => reject(new Error('backend disconnected')));
    assert.equal(reading(), null);
    assert.equal(waveform(), null);

    await publish({ ...audio, loudness: [measured] });
    assert.equal(reading().textContent, '0 sone');
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 145)); });
    await React.act(async () => root.render(liveTestPage('job-2')));
    assert.equal(reading(), null);
    await publish({ ...audio, loudness: [{ ...measured, value: 3.75 }] });
    assert.equal(reading(), null);
    await publish(liveFixture('job-2'));
    assert.equal(reading(), null);
    assert.ok(waveform());
  });
});

test('live sound pressure follows the selected physical channel and current usable samples', async () => {
  const pending = [];
  let revision = 9007199254740992n;
  function atRevision(first, second) {
    const frame = liveFixture('job-1', String(++revision));
    frame.snapshot.channels[0].spl = first;
    if (second !== undefined) frame.snapshot.channels[1].spl = second;
    return frame;
  }
  await withMountedPage(liveTestPage(), async method => {
    assert.equal(method, 'test.live_preview');
    return new Promise(resolve => { pending.push(resolve); });
  }, async (document, window, root) => {
    const reading = () => document.querySelector('.live-spl-reading');
    const waveform = () => document.querySelector('canvas[aria-label^="实时录音波形"]');
    const spectrogram = () => document.querySelector('canvas[aria-label^="实时时频图"]');
    async function publish(reply) {
      await React.act(async () => {
        if (pending.length === 0) await new Promise(resolve => setTimeout(resolve, 145));
        assert.equal(pending.length, 1);
        pending.shift()(reply);
      });
    }
    async function selectChannel(value) {
      await React.act(async () => {
        const select = document.querySelector('.legacy-dashboard-grid select');
        select.value = value;
        select.dispatchEvent(new window.Event('change', { bubbles: true }));
      });
    }

    const measured = atRevision(
      { status: 'measured', weighting: 'A', level_db: 72.64, end_frame: '48001' },
      { status: 'measured', weighting: 'C', level_db: 66.26, end_frame: '9007199254740993' },
    );
    await publish(measured);
    assert.equal(reading().textContent, '72.6 dB(A)');
    assert.equal(reading().previousElementSibling.textContent, '实时声压级');
    assert.equal(reading().closest('[aria-live], [role="status"]'), null);
    await selectChannel('5');
    assert.equal(reading().textContent, '66.3 dB(C)');
    await publish({ ...measured, snapshot: null });
    assert.equal(reading().textContent, '66.3 dB(C)');

    await publish(atRevision({ status: 'unavailable', reason: 'no_signal' }, { status: 'unavailable', reason: 'awaiting_samples' }));
    assert.equal(reading().textContent, '等待连续采样');
    assert.ok(waveform());
    await selectChannel('0');
    assert.equal(reading().textContent, '当前采样窗口无有效声压信号');

    await publish(atRevision({ status: 'unavailable', reason: 'uncalibrated' }, { status: 'unavailable', reason: 'invalid_settings' }));
    assert.equal(reading().textContent, '麦克风校准不可用');
    await selectChannel('5');
    assert.equal(reading().textContent, '声压级设置无效');

    await publish(atRevision({ status: 'measured', weighting: 'A', level_db: 12, end_frame: '18446744073709551616' }));
    assert.equal(reading(), null); // An older lane reply without SPL still displays waveform data.
    assert.ok(waveform());
    await selectChannel('0');
    assert.equal(reading(), null);
    assert.ok(waveform());
    assert.ok(spectrogram());

    await publish(atRevision({ status: 'measured', weighting: 'Z', level_db: 48.21, end_frame: '120000' }));
    assert.equal(reading().textContent, '48.2 dB(Z)');
    await React.act(async () => root.render(liveTestPage('job-2')));
    assert.equal(reading(), null);
    await publish({ ...liveFixture('job-2'), phase: 'ended', revision: null, snapshot: null });
    assert.equal(reading(), null);
  });
});

test('live preview ignores late frames across job changes and stops polling after capture', async () => {
  let finishFirst;
  let finishSecond;
  const calls = [];
  await withMountedPage(liveTestPage(), async (method, params) => {
    assert.equal(method, 'test.live_preview');
    calls.push(params);
    return new Promise(resolve => {
      if (params.job_id === 'job-1') finishFirst = resolve;
      if (params.job_id === 'job-2') finishSecond = resolve;
    });
  }, async (document, _window, root) => {
    await React.act(async () => { root.render(liveTestPage('job-2')); });
    assert.deepEqual(calls, [{ job_id: 'job-1' }]);
    await React.act(async () => { finishFirst(liveFixture()); });
    assert.deepEqual(calls, [{ job_id: 'job-1' }, { job_id: 'job-2' }]);
    assert.equal(document.querySelectorAll('.legacy-dashboard-grid canvas').length, 0);
    await React.act(async () => { root.render(liveTestPage('job-2', 'partial')); });
    await React.act(async () => { finishSecond(liveFixture('job-2')); });
    assert.equal(document.querySelectorAll('.legacy-dashboard-grid canvas').length, 0);
    assert.doesNotMatch(document.querySelector('.legacy-dashboard-grid').textContent, /实时/);
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 145)); });
    assert.equal(calls.length, 2);
  });
});

test('a disabled preview stops polling while the recording remains active', async () => {
  let calls = 0;
  await withMountedPage(liveTestPage(), async method => {
    assert.equal(method, 'test.live_preview');
    calls += 1;
    return { ...liveFixture(), phase: 'unavailable', revision: null, snapshot: null };
  }, async document => {
    assert.match(document.querySelector('.legacy-dashboard-grid').textContent, /实时预览暂不可用/);
    assert.equal(document.querySelector('.status-badge').textContent, '正在录音');
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 145)); });
    assert.equal(calls, 1);
  });
});

test('live preview discards mismatched configuration and rejects oversized graph axes', async () => {
  const recovered = liveFixture();
  recovered.snapshot.channels[1].waveform = [];
  const replies = [
    { ...liveFixture(), config_id: '8' },
    liveFixture(),
    recovered,
  ];
  replies[1].snapshot.channels[0].stft.frequencies_hz = Array.from({ length: 73 }, (_, index) => index);
  replies[1].snapshot.channels[0].stft.levels_db = Array.from({ length: 73 }, () => [-30, -40]);
  await withMountedPage(liveTestPage(), async (method, params) => {
    assert.equal(method, 'test.live_preview');
    assert.deepEqual(params, { job_id: 'job-1' });
    return replies.shift();
  }, async document => {
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 145)); });
    assert.equal(replies.length, 1);
    assert.match(document.querySelector('.legacy-dashboard-grid').textContent, /实时预览暂不可用/);
    assert.equal(document.querySelectorAll('.legacy-dashboard-grid canvas').length, 0);
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 145)); });
    assert.equal(replies.length, 0);
    assert.equal(document.querySelectorAll('.legacy-dashboard-grid canvas').length, 2);
  });
});

test('saved current samples display before STFT and stay scoped to the exact recording', async () => {
  const replies = [];
  const trace = currentFixture([[0.25, 1], [0.5, 0], [0.75, null], [1, 2]], { phase: 'finished', unit: null });
  await withMountedPage(analysisTestPage('job-1', 'audio-1'), async (method, params) => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    return new Promise(resolve => replies.push([params.job_id, resolve]));
  }, async (document, _window, root) => {
    const figure = () => document.querySelector('figure[aria-label="电流趋势"]');
    const status = () => document.querySelector('[aria-label="电流采样状态"]');
    const reading = () => document.querySelector('[aria-label="最近电流读数"]');
    const [firstJob, first] = replies.shift();
    assert.equal(firstJob, 'job-1');
    await React.act(async () => first({ job_id: 'job-1', audio_data_id: 'audio-1', config_id: '7', phase: 'queued', current: trace }));
    assert.match(figure().querySelector('canvas').getAttribute('aria-label'), /^电流趋势.*纵轴电流$/);
    await React.act(async () => {
      await new Promise(resolve => setTimeout(resolve, 425));
      replies.shift()[1]({ ...analysisFixture(), current: trace });
    });
    assert.match(figure().querySelector('canvas').getAttribute('aria-label'), /^时频图.*右轴电流$/);
    assert.match(status().textContent, /电流采样已结束.*单位未指定.*时间为估算值/);
    assert.ok(figure().contains(status()));
    await React.act(async () => root.render(analysisTestPage('job-2', 'audio-2')));
    assert.equal(figure(), null);
    assert.equal(status(), null);
    const [secondJob, second] = replies.shift();
    assert.equal(secondJob, 'job-2');
    await React.act(async () => second({ ...analysisFixture('job-2', 'audio-2'),
      current: currentFixture([[0.1, 9.5], [0.375, null], [1.125, 0], [1.25, null]], { phase: 'finished', unit: 'A' }) }));
    assert.equal(figure(), null);
    assert.match(reading().textContent, /最近电流 0 A · 1\.125 s（时频窗口外）/);
    assert.match(status().textContent, /时间为估算值/);
    assert.match(document.querySelector('canvas[aria-label^="时频图"]').getAttribute('aria-label'), /^时频图(?!.*右轴电流)/);
    await React.act(async () => root.render(analysisTestPage('job-3', 'audio-3')));
    assert.equal(reading(), null);
    const [thirdJob, third] = replies.shift();
    assert.equal(thirdJob, 'job-3');
    await React.act(async () => third({ ...analysisFixture('job-3', 'audio-3'), current: currentFixture([], {
      phase: 'unavailable', unit: null, detail: '电流表连接失败',
    }) }));
    assert.equal(figure(), null);
    assert.match(status().textContent, /电流采样不可用.*电流表连接失败/);
    assert.ok(document.querySelector('canvas[aria-label^="时频图"]'));
  });
});

test('saved recording analysis polls until complete and switches charts by physical channel without changing the layout', async () => {
  const calls = [];
  const completed = analysisFixture();
  completed.result.channels[0].stft.color_scale_db = [25, 35];
  const score = { times_sec: [0.5, 1], scores: [81, 86], summary_score: 83.5, summary_mode: 'mean' };
  completed.result.channels[0].stft_score = score;
  completed.result.channels[1].stft_score = score;
  await withMountedPage(analysisTestPage('job-1', 'audio-1'), async (method, params) => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 1, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    calls.push(params);
    return calls.length === 1 ? { job_id: 'job-1', audio_data_id: 'audio-1', config_id: '7', phase: 'running' } : completed;
  }, async (document, window, root) => {
    const charts = document.querySelector('.legacy-dashboard-grid');
    assert.match(charts.textContent, /正在分析录音/);
    assert.equal(charts.querySelectorAll('canvas').length, 0);
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 430)); });
    assert.deepEqual(calls, [{ job_id: 'job-1' }, { job_id: 'job-1' }]);
    assert.match(charts.textContent, /录音分析已完成.*48000 Hz.*0\.25–1\.25 s.*45\.4 dB SPL.*待判定/);
    assert.deepEqual([...charts.querySelectorAll(':scope > section h2')].map(node => node.textContent),
      ['检测结果', '时频图（频率Hz，幅值dB）', '频谱（dB）', '倍频程（dB）', '声压级（dB SPL）', '录音波形']);
    assert.equal(charts.querySelectorAll('canvas[role="img"]').length, 5);
    const timeFrequency = charts.querySelector('canvas[aria-label^="时频图"]');
    const painted = [];
    const labels = [];
    const context = { fillRect() { painted.push(this.fillStyle); }, fillText(label) { labels.push(label); },
      measureText(value) { return { width: String(value).length * 6 }; },
      createLinearGradient() { return { addColorStop() {} }; } };
    for (const method of ['setTransform', 'clearRect', 'save', 'restore', 'translate', 'rotate', 'beginPath', 'rect', 'clip', 'moveTo', 'lineTo', 'stroke']) context[method] = () => {};
    timeFrequency.getBoundingClientRect = () => ({ width: 440, height: 170 });
    timeFrequency.getContext = () => context;
    await React.act(async () => window.dispatchEvent(new window.Event('resize')));
    assert.deepEqual(painted.slice(1, 4), ['rgb(20 39 67)', 'rgb(244 220 100)', 'rgb(244 220 100)']);
    assert.ok(labels.includes('25') && labels.includes('35'));
    assert.equal(charts.querySelectorAll('[data-testid="stft-color-scale"]').length, 0);
    assert.equal(charts.querySelector('[data-testid="stft-score-summary"]'), null);
    assert.equal(charts.querySelector('.stft-score'), null);
    assert.doesNotMatch(charts.querySelector(':scope > section:nth-child(2) .panel-heading').textContent, /STFT|评分/);
    assert.match([...charts.querySelectorAll('canvas')].map(element => element.getAttribute('aria-label')).join(), /频谱.*dB SPL.*Z 计权/);
    const channel = charts.querySelector('select');
    await React.act(async () => {
      channel.value = '5';
      channel.dispatchEvent(new window.Event('change', { bubbles: true }));
    });
    assert.match(charts.textContent, /通道 6（振动）.*未校准/);
    assert.doesNotMatch(charts.textContent, /45\.4 dB SPL/);
    assert.equal(charts.querySelector('[data-testid="stft-score-summary"]'), null);
    assert.equal(charts.querySelectorAll('canvas[role="img"]').length, 2);
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 430)); });
    assert.equal(calls.length, 2);
    await React.act(async () => { root.render(analysisTestPage('job-1', 'audio-1', '8')); });
    assert.match(charts.textContent, /首选配置暂无本次分析结果/);
    assert.equal(charts.querySelectorAll('canvas').length, 0);
  });
});

test('recording AI outcomes stay scoped and an AI failure leaves the WAV charts available', async () => {
  const replies = [];
  await withMountedPage(analysisTestPage('job-1', 'audio-1'), async (method, params) => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    return new Promise(resolve => replies.push([params.job_id, resolve]));
  }, async (document, _window, root) => {
    const ai = () => document.querySelector('[data-testid="recording-ai-status"]');
    const charts = () => document.querySelectorAll('.legacy-dashboard-grid canvas').length;
    const first = replies.shift();
    assert.equal(first[0], 'job-1');
    await React.act(async () => first[1]({ ...analysisFixture(), ai: { module_status: 'running', ai_label: null, score: null, summary: null, detail: null } }));
    assert.match(ai().textContent, /正在运行 AI/);
    assert.equal(charts(), 5);
    await React.act(async () => {
      await new Promise(resolve => setTimeout(resolve, 425));
      const poll = replies.shift();
      assert.equal(poll[0], 'job-1');
      poll[1]({ ...analysisFixture(), ai: { module_status: 'timeout', ai_label: '旧标签', score: 0.9, summary: '内部输出', detail: '超过运行时限' } });
    });
    assert.match(ai().textContent, /AI 分析超时.*超过运行时限/);
    assert.doesNotMatch(ai().textContent, /旧标签|内部输出|0\.9/);
    assert.equal(charts(), 5);
    await React.act(async () => root.render(analysisTestPage('job-2', 'audio-2')));
    assert.equal(ai(), null);
    const second = replies.shift();
    assert.equal(second[0], 'job-2');
    await React.act(async () => second[1]({ ...analysisFixture('job-2', 'audio-2'),
      ai: { module_status: 'success', ai_label: '需复核', score: 0, summary: '有效结果', detail: null } }));
    assert.match(ai().textContent, /AI 分析完成.*需复核.*评分 0.*有效结果/);
    assert.equal(charts(), 5);
    await React.act(async () => root.render(analysisTestPage('job-3', 'audio-3')));
    await React.act(async () => replies.shift()[1]({ ...analysisFixture('job-2', 'audio-2'),
      ai: { module_status: 'success', ai_label: '先前任务', score: 1 } }));
    assert.equal(ai(), null);
  });
});

test('recorded loudness shares the SPL card, follows its physical channel and preserves healthy graphs on decode failure', async () => {
  const loudness = { times_sec: [0.375, 0.625, 0.875], values: [45, 62.5, 58], unit: 'phon',
    max: 62.5, average: 55.25, max_sone: 4.75, average_sone: 2.9 };
  const backend = async (method, params) => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    const result = analysisFixture(params.job_id, params.job_id === 'job-1' ? 'audio-1' : 'audio-2');
    result.result.channels[0].loudness = params.job_id === 'job-1' ? loudness : { ...loudness, values: [Infinity] };
    result.result.channels[1].loudness = loudness;
    result.result.judgment = { status: 'ok', checks: [{ source_channel: 0, metric: 'loudness', status: 'ok' },
      { source_channel: 0, metric: 'loudness_average', status: 'ok' }] };
    return result;
  };
  await withMountedPage(analysisTestPage('job-1', 'audio-1'), backend, async (document, window, root) => {
    const charts = document.querySelector('.legacy-dashboard-grid');
    const cards = () => [...charts.querySelectorAll(':scope > section')];
    const loudnessCanvas = () => charts.querySelector('canvas[aria-label^="响度趋势"]');
    assert.equal(cards().length, 6);
    assert.match(cards()[0].textContent, /等效声压级45\.4 dB SPL.*平均响度55\.25 phon/);
    assert.doesNotMatch(cards()[0].textContent, /峰值声压级|峰值响度/);
    assert.match(cards()[0].querySelector('[aria-label="限值判定明细"]').textContent, /响度.*合格.*平均响度.*合格/);
    assert.ok(cards()[4].querySelector('canvas[aria-label^="声压级"]'));
    assert.match(cards()[4].querySelector('.panel-heading').textContent, /平均 45\.4 dB/);
    assert.doesNotMatch(cards()[4].querySelector('.panel-heading').textContent, /峰|Leq/);
    await React.act(async () => audioImportButton(cards()[4], '显示响度').click());
    assert.equal(cards()[4].querySelector('h2').textContent, '响度（phon）');
    assert.match(cards()[4].querySelector('.panel-heading').textContent, /平均 55\.25 phon/);
    assert.doesNotMatch(cards()[4].querySelector('.panel-heading').textContent, /峰/);
    assert.match(loudnessCanvas().getAttribute('aria-label'), /横轴时间 \(s\).*响度 \(phon\)/);
    await React.act(async () => audioImportButton(cards()[4], '显示声压级').click());
    assert.ok(cards()[4].querySelector('canvas[aria-label^="声压级"]'));
    await changeImportedField(window, charts.querySelector('select'), '5');
    assert.equal(loudnessCanvas(), null);
    assert.doesNotMatch(cards()[0].textContent, /峰值响度/);
    assert.equal(cards()[4].querySelector('h2').textContent, '振动频率稳定性');
    await React.act(async () => root.render(analysisTestPage('job-2', 'audio-2')));
    assert.equal(loudnessCanvas(), null);
    assert.ok(cards()[4].querySelector('canvas[aria-label^="声压级"]'));
    assert.doesNotMatch(cards()[0].textContent, /峰值响度/);
  });
});

test('recorded spectra label a measured golden overlay and a zero dB difference reference', async () => {
  const result = analysisFixture();
  const first = result.result.channels[0];
  first.fft.golden_mode = 'absolute';
  first.fft.golden_levels_db = [null, 38, 42];
  first.octave.golden_mode = 'delta';
  first.octave.levels_db = [-5, 1, 3];
  first.octave.unit = 'dB';
  await withMountedPage(analysisTestPage('job-1', 'audio-1'), async method => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 1, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    return result;
  }, async document => {
    const cards = [...document.querySelectorAll('.legacy-dashboard-grid > section')];
    assert.match(cards[2].querySelector('figcaption').textContent, /^测量黄金样本$/);
    assert.match(cards[2].querySelector('canvas').getAttribute('aria-label'), /dB SPL/);
    assert.doesNotMatch(cards[2].querySelector('canvas').getAttribute('aria-label'), /对数/);
    assert.match(cards[3].querySelector('figcaption').textContent, /^与黄金样本的差值黄金样本参考（0 dB）$/);
    assert.match(cards[3].querySelector('canvas').getAttribute('aria-label'), /dB 差值/);
  });
});

test('recorded logarithmic FFT uses positive frequencies and excludes DC from both series', async () => {
  const result = analysisFixture();
  Object.assign(result.result.channels[0].fft, {
    axis_scale: 'log', frequencies_hz: [0, 10, 100, 1000],
    levels_db: [1234, 40, 42, 39], golden_mode: 'absolute', golden_levels_db: [5678, 35, 38, 42],
  });
  await withMountedPage(analysisTestPage('job-1', 'audio-1'), async method => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 1, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    return result;
  }, async (document, window) => {
    const canvas = document.querySelector('.legacy-dashboard-grid canvas[aria-label*="频谱"]');
    assert.match(canvas.getAttribute('aria-label'), /横轴频率 \(Hz，对数\)/);
    const labels = [];
    const textCalls = [];
    const noop = () => {};
    canvas.getBoundingClientRect = () => ({ width: 260, height: 180 });
    canvas.getContext = () => ({
      setTransform: noop, clearRect: noop,
      fillText(text, x, y, maxWidth) {
        labels.push(text);
        textCalls.push({ text, x, y, maxWidth });
      },
      measureText(label) { return { width: String(label).length * 6 }; },
      beginPath: noop, moveTo: noop, lineTo: noop, stroke: noop, fillRect: noop, rect: noop, clip: noop,
      save: noop, restore: noop, translate: noop, rotate: noop,
    });
    window.dispatchEvent(new window.Event('resize'));
    assert.deepEqual(labels.slice(0, 5), ['10', '50', '100', '500', '1k']);
    assert.deepEqual(labels.slice(5, 7), ['35', '40']);
    const yTicks = textCalls.slice(5, 7);
    assert.deepEqual(yTicks.map(({ x, y }) => [x, y]), [
      [39, 140],
      [39, 140 - (40 - 35) / (42 - 35) * 131],
    ]);
    assert.ok(!labels.includes('31.6') && !labels.includes('316'));
  });
});

test('an ineligible partial recording skips analysis and late saved results cannot replace a newer job', async () => {
  let returnOld;
  const calls = [];
  await withMountedPage(analysisTestPage('job-1', 'audio-1', '7', 'partial'), async (method, params) => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 1, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    calls.push(params);
    if (params.job_id === 'job-1') return new Promise(resolve => { returnOld = resolve; });
    return { job_id: 'job-2', audio_data_id: 'audio-2', config_id: '7', phase: 'failed', detail: '录音文件暂不可读取' };
  }, async (document, _window, root) => {
    assert.deepEqual(calls, []);
    await React.act(async () => { root.render(analysisTestPage('job-1', 'audio-1')); });
    assert.equal(typeof returnOld, 'function');
    await React.act(async () => { root.render(analysisTestPage('job-2', 'audio-2')); });
    const charts = document.querySelector('.legacy-dashboard-grid');
    assert.match(charts.textContent, /录音分析失败.*录音文件暂不可读取/);
    assert.match(document.querySelector('.control-panel .status-badge').textContent, /录音已入库/);
    await React.act(async () => { returnOld(analysisFixture()); });
    assert.equal(charts.querySelectorAll('canvas').length, 0);
    assert.match(charts.textContent, /录音分析失败.*录音文件暂不可读取/);
    assert.deepEqual(calls, [{ job_id: 'job-1' }, { job_id: 'job-2' }]);
  });
});

function partialAnalysisFixture(jobId, requestId, configId = '7') {
  const { audio_data_id, ...result } = analysisFixture().result;
  return { job_id: jobId, request_id: requestId, config_id: configId, phase: 'complete', result };
}

test('a verified early stop displays provisional analysis, sealed current and framing only for the live session', async () => {
  let capture = { job_id: null, phase: 'idle' };
  let sequence = 0;
  const reads = [];
  const pending = [];
  const base = manualUiBackend(async method => {
    if (method === 'test.start_manual') {
      sequence += 1;
      capture = manualSnapshot('capturing', { job_id: 'early-job-' + sequence, request_id: 'early-request-' + sequence,
        config_id: '2', origin: 'manual', received_frames: '60001', durable_frames: '60000' });
      return goldenSuccess({ job_id: capture.job_id });
    }
    if (method === 'test.stop_manual') {
      capture = { ...capture, phase: 'partial', partial_analysis: 'queued', audio_data_id: null };
      return goldenSuccess({ stop_requested: true });
    }
    assert.equal(method, 'test.capture_status');
    return goldenSuccess(capture);
  }, () => { capture = { job_id: null, phase: 'idle' }; return { ok: true }; });
  const backend = async (method, params) => {
    if (method === 'system.status') {
      const status = await base(method, params);
      return { ...status, capabilities: { ...status.capabilities, record_analysis: true, manual_judgment: true, record_review: true } };
    }
    return base(method, params);
  };
  backend.invokeManualCapture = async (method, params) => {
    if (method !== 'test.partial_analysis_status') return base.invokeManualCapture(method, params);
    reads.push(params);
    if (reads.length === 1) {
      return { ok: false, error: { code: 'BACKEND_BUSY', message: '正在处理恢复核验', requestMayHaveBeenSent: false } };
    }
    return new Promise(resolve => pending.push(result => resolve(goldenSuccess(result))));
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const status = () => document.querySelector('[data-testid="partial-analysis-status"]');
    const click = text => React.act(async () => judgmentControl(document, text).click());
    assert.deepEqual(reads, []);
    await loginDesktop(document, window);
    await React.act(async () => document.querySelector('.test-config-choice input').click());
    await click('手动开始');
    await click('停止测试');
    assert.deepEqual(reads, [{ job_id: 'early-job-1', request_id: 'early-request-1' }]);
    assert.match(status().textContent, /早停录音分析排队中/);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 425)));
    assert.deepEqual(reads[1], reads[0]);
    await React.act(async () => pending.shift()({ ...reads[0], config_id: '2', phase: 'running' }));
    assert.match(status().textContent, /正在进行早停录音分析/);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 425)));
    assert.deepEqual(reads[2], reads[0]);
    const reply = partialAnalysisFixture('early-job-1', 'early-request-1', '2');
    reply.result.judgment = { status: 'ok', checks: [
      { source_channel: 0, metric: 'fft', status: 'ok', detail: '临时频谱测量' },
      { source_channel: null, metric: 'ai', status: 'ng', detail: '不应显示的 AI 判定' },
    ] };
    reply.current = currentFixture([[0.5, 0], [0.9, 1.5]], { phase: 'finished' });
    reply.ai = { module_status: 'success', ai_label: '不应显示的 AI 标签', score: 100 };
    await React.act(async () => pending.shift()(reply));
    assert.equal(status().textContent, '早停录音分析已完成');
    assert.equal(document.querySelector('.control-panel .status-badge').textContent, '部分录音已保存');
    assert.match(document.querySelector('.manual-capture-notice').textContent, /已接收 60001 帧 · 已同步 60000 帧.*预留请求 ID early-request-1/);
    const dashboard = document.querySelector('.legacy-dashboard');
    assert.match(dashboard.textContent, /临时分析结果.*12000–60000 帧.*临时限值计算符合限值/);
    assert.doesNotMatch(dashboard.textContent, /判定状态|AI 判定|合格（OK）|不应显示的 AI/);
    assert.ok(dashboard.querySelector('canvas[aria-label*="时频图"]'));
    assert.ok(dashboard.querySelector('figure[aria-label="电流趋势"]'));
    assert.equal(judgmentControl(document, '手工合格').disabled, true);
    assert.equal(goldenButton(dashboard, '框选分析'), undefined);

    await click('手动开始');
    assert.equal(status(), null);
    await click('停止测试');
    assert.deepEqual(reads.at(-1), { job_id: 'early-job-2', request_id: 'early-request-2' });
    await React.act(async () => document.querySelector('.legacy-user-button').click());
    await React.act(async () => goldenButton(document.querySelector('.user-menu-panel'), '切换用户').click());
    assert.equal(status(), null);
    await loginDesktop(document, window, 'next');
    await React.act(async () => pending.shift()(partialAnalysisFixture('early-job-2', 'early-request-2', '2')));
    assert.equal(status(), null);
    assert.equal(reads.length, 4);
  });
});

test('early stop analysis checks exact job, request, config and durable frames before displaying a result', async () => {
  const reads = [];
  const pending = [];
  const capture = { phase: 'partial', origin: 'manual', jobId: 'early-job', requestId: 'early-request',
    configId: '7', audioDataId: null, partialAnalysis: 'queued', durableFrames: '60000', receivedFrames: '60001', detail: '' };
  const page = (state = capture, selected = ['7'], controlsEnabled = true) => React.createElement(pages.TestPage, {
    status: { database: { ready: true }, recording: { phase: 'idle' }, capabilities: { record_analysis: true } },
    selectedConfigs: selected.map(id => ({ config_id: id, config_name: '分析配置 ' + id })), controlsEnabled,
    capture: { state, blocked: false },
  });
  await withMountedPage(page({ ...capture, partialAnalysis: null }), async (method, params) => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 0, ok: 0, ng: 0 };
    assert.equal(method, 'test.partial_analysis_status');
    reads.push(params);
    return new Promise((resolve, reject) => pending.push({ resolve, reject }));
  }, async (document, _window, root) => {
    const status = () => document.querySelector('[data-testid="partial-analysis-status"]');
    const chart = () => document.querySelector('.legacy-dashboard canvas');
    const render = screen => React.act(async () => root.render(screen));
    const resolve = reply => React.act(async () => pending.shift().resolve(reply));
    await render(page(capture, ['7'], false));
    await render(page(capture, ['8']));
    assert.deepEqual(reads, []);
    await render(page());
    const verified = partialAnalysisFixture('early-job', 'early-request');
    await React.act(async () => pending.shift().reject(Object.assign(new Error('早停分析尚不可用'), { code: 'PARTIAL_ANALYSIS_NOT_READY' })));
    assert.match(status().textContent, /早停录音分析待确认/);
    await React.act(async () => new Promise(resolve => setTimeout(resolve, 425)));
    assert.equal(reads.length, 1);
    await React.act(async () => goldenButton(document, '查看分析状态').click());
    const invalidReplies = [
      { ...verified, job_id: 'old-job' },
      { ...verified, request_id: 'old-request' },
      { ...verified, config_id: '8' },
      { ...verified, result: { ...verified.result, end_frame: 60001 } },
      { ...verified, result: { ...verified.result, audio_data_id: 'archived-audio' } },
    ];
    for (const reply of invalidReplies) {
      await resolve(reply);
      assert.match(status().textContent, /早停录音分析待确认/);
      assert.equal(chart(), null);
      await React.act(async () => goldenButton(document, '查看分析状态').click());
    }
    assert.deepEqual(reads, Array(invalidReplies.length + 2).fill({ job_id: 'early-job', request_id: 'early-request' }));
    await render(page(capture, ['8']));
    await resolve(verified);
    assert.equal(status(), null);
    assert.equal(chart(), null);
    await render(page());
    await render(page({ ...capture, phase: 'capturing', jobId: 'next-job', requestId: 'next-request', partialAnalysis: null }));
    await resolve(verified);
    assert.equal(status(), null);
    assert.equal(chart(), null);
    assert.equal(reads.length, invalidReplies.length + 3);

    const routed = { ...capture, origin: 'scan', jobId: 'scan-job', requestId: 'scan-request' };
    await render(page(routed, ['8', '7']));
    assert.deepEqual(reads.at(-1), { job_id: 'scan-job', request_id: 'scan-request' });
    await resolve(partialAnalysisFixture('scan-job', 'scan-request'));
    assert.equal(status().textContent, '早停录音分析已完成');
    await render(page(routed, ['8']));
    assert.equal(status(), null);
  });
});

function recordingJudgment(jobId, audioId, label, source) {
  return { ok: true, value: { job_id: jobId, audio_data_id: audioId, label, label_source: source } };
}

function judgmentControl(document, text) {
  return [...document.querySelectorAll('.control-panel button')].find(button => button.textContent.includes(text));
}

test('manual judgment waits for analysis, replaces the saved automatic label and only clears the recorded barcode', async () => {
  let capture = { job_id: null, phase: 'idle' };
  let saved = recordingJudgment('job-1', 'audio-1', 'OK', 'auto');
  let finishAnalysis;
  const calls = [];
  const base = manualUiBackend(async method => {
    if (method === 'test.start_manual') {
      capture = manualSnapshot('record_committed', { audio_data_id: 'audio-1' });
      return { ok: true, value: { job_id: 'job-1' } };
    }
    assert.equal(method, 'test.capture_status');
    return { ok: true, value: capture };
  });
  const backend = async (method, params) => {
    if (method === 'system.status') {
      const status = await base(method, params);
      return { ...status, capabilities: { ...status.capabilities, record_analysis: true, manual_judgment: true } };
    }
    if (method === 'test.analysis_status') return new Promise(resolve => { finishAnalysis = resolve; });
    if (method === 'test.today_statistics') return { total: 1, ok: Number(saved.value.label === 'OK'), ng: Number(saved.value.label === 'NG') };
    return base(method, params);
  };
  backend.invokeManualCapture = base.invokeManualCapture;
  backend.invokeJudgment = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.judge_manual') saved = recordingJudgment(params.job_id, 'audio-1', params.label, 'manual');
    return saved;
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const button = text => judgmentControl(document, text);
    const badge = () => document.querySelector('.analysis-summary .label-badge');
    await loginDesktop(document, window);
    const barcode = document.querySelector('[placeholder="请输入条码"]');
    const model = document.querySelector('[placeholder="请输入产品型号"]');
    const setInput = (input, value) => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(input, value);
      input.dispatchEvent(new window.Event('input', { bubbles: true }));
    };
    await React.act(async () => {
      document.querySelector('.test-config-choice input').click();
      setInput(barcode, ' SN-1 ');
      setInput(model, 'MODEL-1');
    });
    assert.equal(button('手工合格').disabled, true);
    await React.act(async () => { button('手动开始').click(); });
    assert.deepEqual(calls, []);
    assert.equal(button('手工不合格').disabled, true);
    const output = analysisFixture();
    output.config_id = '2';
    output.result.judgment = { status: 'ok', checks: [{ source_channel: 5, metric: 'fft', status: 'ok' }] };
    output.ai = { module_status: 'success', ai_label: '合格', score: 0.9, summary: null, detail: null };
    await React.act(async () => { finishAnalysis(output); });
    assert.equal(badge().textContent, '自动合格（OK）');
    assert.match(document.querySelector('[aria-label="限值判定明细"]').textContent, /通道 6.*频谱.*合格（OK）/);
    assert.equal(button('手工不合格').disabled, false);
    await React.act(async () => { button('手工不合格').click(); button('手工不合格').click(); });
    assert.match(document.querySelector('[data-testid="recording-ai-status"]').textContent, /AI 分析完成.*评分 0\.9/);
    assert.deepEqual(calls, [
      ['test.judgment_status', { job_id: 'job-1' }], ['test.judge_manual', { job_id: 'job-1', label: 'NG' }],
    ]);
    assert.equal(badge().textContent, '人工不合格（NG）');
    assert.equal(barcode.value, '');
    assert.equal(model.value, 'MODEL-1');
    assert.match(document.querySelector('.legacy-statistics').textContent, /OK数：0.*NG数：1/);
    await React.act(async () => { setInput(barcode, 'NEXT-1'); button('手工合格').click(); });
    assert.equal(badge().textContent, '人工合格（OK）');
    assert.equal(barcode.value, 'NEXT-1');
  });
});

test('an uncertain judgment is reconciled by exact read-back without replaying the mutation', async () => {
  const calls = [];
  let reads = 0;
  let writes = 0;
  const backend = async method => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 1, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    return { job_id: 'job-1', audio_data_id: 'audio-1', config_id: '7', phase: 'failed', detail: '未能分析录音' };
  };
  backend.invokeJudgment = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.judge_manual') {
      const first = writes++ === 0;
      return { ok: false, error: { code: first ? 'BACKEND_BUSY' : 'JUDGMENT_OUTCOME_UNKNOWN',
        message: first ? '其他任务占用数据库' : '提交结果未确认', requestMayHaveBeenSent: false } };
    }
    reads += 1;
    if (reads === 1) return recordingJudgment('job-1', 'audio-1', null, null);
    if (reads === 2) return { ok: false, error: { code: 'BACKEND_BUSY', message: '仍在提交', requestMayHaveBeenSent: false } };
    return recordingJudgment('job-1', reads === 3 ? 'other-audio' : 'audio-1', 'NG', 'manual');
  };
  await withMountedPage(analysisTestPage('job-1', 'audio-1', '7', 'record_committed', true), backend, async document => {
    const button = text => judgmentControl(document, text);
    const notice = () => document.querySelector('.judgment-notice');
    assert.equal(button('手工不合格').disabled, false);
    await React.act(async () => { button('手工不合格').click(); });
    assert.match(notice().textContent, /人工判定未完成.*其他任务占用数据库/);
    assert.equal(button('手工不合格').disabled, false);
    await React.act(async () => { button('手工不合格').click(); });
    assert.match(notice().textContent, /判定结果待核对.*提交结果未确认/);
    assert.equal(button('手工不合格').disabled, true);
    await React.act(async () => { button('核对判定结果').click(); });
    assert.match(notice().textContent, /判定结果待核对.*仍在提交/);
    await React.act(async () => { button('核对判定结果').click(); });
    assert.match(notice().textContent, /判定结果待核对.*后端未确认此录音/);
    assert.doesNotMatch(document.querySelector('.legacy-dashboard').textContent, /人工不合格（NG）/);
    await React.act(async () => { button('核对判定结果').click(); });
    assert.match(notice().textContent, /人工判定已保存/);
    assert.match(document.querySelector('.analysis-state').textContent, /录音分析失败.*人工不合格（NG）/);
    assert.equal(writes, 2);
    assert.deepEqual(calls.slice(-3), Array(3).fill(['test.judgment_status', { job_id: 'job-1' }]));
  });
});

test('a late manual judgment cannot replace a newer recording or enable actions for another configuration', async () => {
  let finishOld;
  const reads = [];
  const backend = async (method, params) => {
    if (method === 'test.config_choices') return { choices: [], next_cursor: null, scanned: 0 };
    if (method === 'test.today_statistics') return { total: 1, ok: 0, ng: 0 };
    assert.equal(method, 'test.analysis_status');
    return analysisFixture(params.job_id, params.job_id === 'job-1' ? 'audio-1' : 'audio-2');
  };
  backend.invokeJudgment = async (method, params) => {
    if (method === 'test.judge_manual') return new Promise(resolve => { finishOld = resolve; });
    reads.push(params.job_id);
    return recordingJudgment(params.job_id, params.job_id === 'job-1' ? 'audio-1' : 'audio-2', 'OK', 'auto');
  };
  await withMountedPage(analysisTestPage('job-1', 'audio-1', '7', 'record_committed', true), backend, async (document, _window, root) => {
    await React.act(async () => { judgmentControl(document, '手工不合格').click(); });
    assert.match(document.querySelector('.judgment-notice').textContent, /正在保存人工判定/);
    await React.act(async () => { root.render(analysisTestPage('job-2', 'audio-2', '7', 'record_committed', true)); });
    await React.act(async () => { finishOld(recordingJudgment('job-1', 'audio-1', 'NG', 'manual')); });
    assert.equal(document.querySelector('.analysis-summary .label-badge').textContent, '自动合格（OK）');
    assert.equal(document.querySelector('.judgment-notice'), null);
    await React.act(async () => { root.render(analysisTestPage('job-2', 'audio-2', '8', 'record_committed', true)); });
    assert.equal(judgmentControl(document, '手工不合格').disabled, true);
    assert.match(document.querySelector('.legacy-dashboard').textContent, /首选配置暂无本次分析结果/);
    assert.deepEqual(reads, ['job-1', 'job-2']);
  });
});

test('focused SN Enter reconciles only its exact scan and uses the admitted non-primary configuration', async () => {
  const primary = '2';
  const routed = '9007199254740993';
  const selection = [primary, routed];
  const station = { config_id: primary, plc_id: '4', station: '一号工位', phase: 'ready', detail: null, last_result: null };
  let plc = factorySnapshot('idle', { config_ids: [], stations: [], can_start_manual: true, plc_active: false });
  const captureCalls = [];
  const previewJobs = [];
  const analysisJobs = [];
  let scanId;
  let match = false;
  let phase = 'capturing';
  let finishDisarm;
  const base = manualUiBackend(async (method, params) => {
    captureCalls.push([method, params]);
    if (method === 'test.start_scan') {
      scanId = params.scan_id;
      assert.match(scanId, /^[0-9a-f]{32}$/);
      assert.deepEqual(params, { config_ids: selection, workorder: { barcode: '零件/SN-0001', product_model: '型号 A' }, scan_id: scanId, arm_id: 'arm-1' });
      return { ok: false, error: { code: 'TIMEOUT', message: '扫码启动回执丢失', requestMayHaveBeenSent: true } };
    }
    if (method === 'test.stop_manual') {
      assert.deepEqual(params, { job_id: 'scan-job' });
      phase = 'record_committed';
      return { ok: true, value: { stop_requested: true } };
    }
    assert.equal(method, 'test.capture_status');
    if (!scanId) return { ok: true, value: { job_id: null, phase: 'idle' } };
    assert.deepEqual(params, { scan_id: scanId });
    return { ok: true, value: manualSnapshot(phase, { job_id: match ? 'scan-job' : 'different-job',
      origin: 'scan', scan_id: match ? scanId : '0'.repeat(32), config_id: routed, recorded_barcode: '零件/SN-0001',
      ...(phase === 'record_committed' && { audio_data_id: 'scan-audio' }) }) };
  });
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'idle' }, capabilities: {
      recording: true, manual_capture: true, plc: true, scan_trigger: true, live_preview: true, record_analysis: true,
    } };
    if (method === 'test.live_preview') { previewJobs.push(params.job_id); return { ...liveFixture(params.job_id), config_id: routed }; }
    if (method === 'test.analysis_status') { analysisJobs.push(params.job_id); return { ...analysisFixture(params.job_id, 'scan-audio'), config_id: routed }; }
    return base(method, params);
  };
  backend.invokeManualCapture = base.invokeManualCapture;
  backend.invokeFactory = async (method, params) => {
    if (method === 'factory.status') return { ok: true, value: plc };
    if (method === 'factory.disarm') return new Promise(resolve => { finishDisarm = resolve; });
    assert.equal(method, 'factory.arm');
    assert.deepEqual(params, { config_ids: selection });
    plc = factorySnapshot('ready', { config_id: primary, config_ids: selection, stations: [station], can_start_manual: true, plc_active: false });
    return { ok: true, value: plc };
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const panel = document.querySelector.bind(document, '.control-panel');
    const button = name => audioImportButton(panel(), name);
    const badge = () => panel().querySelector('.status-badge').textContent;
    const lane = () => panel().querySelector('[aria-label="扫码录音配置"]')?.textContent;
    const barcode = () => document.querySelector('[placeholder="请输入条码"]');
    const model = () => document.querySelector('[placeholder="请输入产品型号"]');
    const enter = (target = barcode(), options = {}) => target.dispatchEvent(new window.KeyboardEvent('keydown', {
      key: 'Enter', bubbles: true, cancelable: true, ...options,
    }));
    const writes = () => captureCalls.filter(([method]) => method !== 'test.capture_status');
    await loginDesktop(document, window, 'operator', '操作员');
    await React.act(async () => {
      const boxes = document.querySelectorAll('.test-config-choice input');
      boxes[0].click(); boxes[1].click();
    });
    await React.act(async () => button('启动 PLC 监听').click());
    await changeImportedField(window, model(), ' 型号 A ');
    await React.act(async () => { barcode().focus(); enter(); });
    await changeImportedField(window, barcode(), ' 零件/SN-0001 ');
    await React.act(async () => {
      model().focus(); enter(model()); enter();
      barcode().focus(); enter(barcode(), { repeat: true }); enter(barcode(), { isComposing: true });
      barcode().readOnly = true; enter(); barcode().readOnly = false;
      button('停止 PLC 监听').click(); enter();
    });
    assert.deepEqual(writes(), []);
    assert.ok(finishDisarm);
    await React.act(async () => finishDisarm({ ok: false, error: { code: 'FACTORY_BUSY', message: '监听暂时无法停止', requestMayHaveBeenSent: false } }));
    await React.act(async () => { barcode().focus(); enter(); enter(); });
    assert.equal(writes().length, 1);
    assert.deepEqual(captureCalls.at(-1), ['test.capture_status', { scan_id: scanId }]);
    assert.match(panel().textContent, /返回的录音任务与本次扫码不符/);
    assert.equal(lane(), undefined);
    assert.equal(button('□ 停止测试').disabled, true);
    assert.deepEqual(previewJobs, []);
    match = true;
    await React.act(async () => button('核对录音状态').click());
    assert.equal(badge(), '正在录音');
    assert.match(lane(), /配置 B/);
    assert.deepEqual(previewJobs, ['scan-job']);
    assert.equal(barcode().disabled, true);
    await React.act(async () => enter());
    assert.equal(writes().length, 1);
    await React.act(async () => button('□ 停止测试').click());
    assert.deepEqual(writes().at(-1), ['test.stop_manual', { job_id: 'scan-job' }]);
    assert.deepEqual(analysisJobs, ['scan-job']);
    assert.match(document.querySelector('.legacy-dashboard').textContent, /录音分析已完成/);
    assert.equal(button('▷ 手动开始').disabled, false);
  });
});

test('historical scan receipts keep their exact recovery ID and busy readback cannot advance the scan', async () => {
  const starts = [];
  const reads = [];
  let oldRead;
  const error = (code, message) => ({ ok: false, error: { code, message, requestMayHaveBeenSent: false } });
  const base = manualUiBackend(async (method, params) => {
    if (method === 'test.start_scan') {
      starts.push(params);
      assert.match(params.scan_id, /^[0-9a-f]{32}$/);
      return error(starts.length === 1 ? 'SCAN_ALREADY_ACCEPTED' : 'SCAN_ADMISSION_INCOMPLETE', '扫码请求已有登记');
    }
    assert.equal(method, 'test.capture_status');
    if (!params.scan_id) {
      assert.deepEqual(params, {});
      return { ok: true, value: { job_id: null, phase: 'idle' } };
    }
    reads.push(params.scan_id);
    const receipt = `request_scan_${params.scan_id}`;
    if (params.scan_id === starts[0].scan_id) {
      if (reads.length === 1) return error('CAPTURE_BUSY', '另一个录音正在进行');
      if (reads.length === 3) return new Promise(resolve => { oldRead = resolve; });
      return error('SCAN_ALREADY_ACCEPTED', `此次扫码已登记，请核对原录音，预留编号 ${receipt}`);
    }
    assert.equal(params.scan_id, starts[1].scan_id);
    return error('SCAN_ADMISSION_INCOMPLETE', `此次扫码已登记输入代次，未发现 WAV 预留，编号 ${receipt}`);
  });
  const backend = async (method, params) => method === 'system.status'
    ? { database: { ready: true }, recording: { phase: 'idle' }, capabilities: { recording: true, manual_capture: true, scan_trigger: true } }
    : base(method, params);
  backend.invokeManualCapture = base.invokeManualCapture;
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const panel = () => document.querySelector('.control-panel');
    const button = name => audioImportButton(panel(), name);
    const badge = () => panel().querySelector('.status-badge').textContent;
    const barcode = () => document.querySelector('[placeholder="请输入条码"]');
    const enter = () => React.act(async () => {
      barcode().focus();
      barcode().dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
    });
    const check = () => React.act(async () => button('核对录音状态').click());
    await loginDesktop(document, window);
    await React.act(async () => document.querySelector('.test-config-choice input').click());
    await changeImportedField(window, barcode(), '前一件');
    await enter();
    const first = starts[0].scan_id;
    assert.deepEqual(reads, [first]);
    assert.equal(badge(), '录音状态待确认');
    assert.match(panel().textContent, /另一个录音正在进行/);
    assert.equal(barcode().disabled, true);
    await enter();
    assert.equal(starts.length, 1);

    await check();
    assert.equal(badge(), '扫码登记待核对');
    assert.ok(panel().textContent.includes(`请核对原录音，预留编号 request_scan_${first}`));
    assert.equal(barcode().disabled, false);
    assert.equal(button('□ 停止测试').disabled, true);
    await check();
    assert.ok(oldRead);
    await changeImportedField(window, barcode(), '下一件');
    await enter();
    const second = starts[1].scan_id;
    assert.notEqual(second, first);
    assert.deepEqual(starts.map(({ config_ids, workorder, arm_id }) => ({ config_ids, barcode: workorder.barcode, arm_id })), [
      { config_ids: ['2'], barcode: '前一件', arm_id: null }, { config_ids: ['2'], barcode: '下一件', arm_id: null },
    ]);
    await React.act(async () => oldRead({ ok: true, value: { job_id: null, phase: 'idle' } }));
    assert.equal(badge(), '扫码登记待核对');
    assert.ok(panel().textContent.includes(`未发现 WAV 预留，编号 request_scan_${second}`));
    assert.doesNotMatch(panel().textContent, /后端未找到本次扫码录音任务/);
    await check();
    assert.equal(barcode().disabled, false);
    assert.deepEqual(reads, [first, first, first, second, second]);
    assert.equal(starts.length, 2);
  });
});

test('in-recording monitor status follows the exact job and a failed monitor can coexist with a saved recording', async () => {
  let starts = 0;
  const calls = [];
  let snapshot = { job_id: null, phase: 'idle' };
  const backend = manualUiBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.start_manual') {
      starts += 1;
      snapshot = starts === 1
        ? manualSnapshot('capturing', { monitor: { phase: 'starting', message: null } })
        : manualSnapshot('capturing', { job_id: 'job-2' });
      return { ok: true, value: { job_id: snapshot.job_id } };
    }
    if (method === 'test.stop_manual') {
      assert.deepEqual(params, { job_id: snapshot.job_id });
      snapshot = { ...snapshot, phase: 'record_committed', audio_data_id: `audio-${starts}`,
        ...(starts === 2 && { monitor: { phase: 'stopped', message: null } }) };
      return { ok: true, value: { stop_requested: true } };
    }
    assert.equal(method, 'test.capture_status');
    return { ok: true, value: snapshot };
  }, () => {
    snapshot = { job_id: null, phase: 'idle' };
    return { ok: true };
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const panel = () => document.querySelector('.control-panel');
    const monitor = () => panel().querySelector('[aria-label="录中监听状态"]');
    const badge = () => panel().querySelector('.status-badge').textContent;
    const button = name => audioImportButton(panel(), name);
    const click = name => React.act(async () => button(name).click());
    const poll = () => React.act(async () => new Promise(resolve => setTimeout(resolve, 350)));
    await loginDesktop(document, window);
    await React.act(async () => document.querySelector('.test-config-choice input').click());
    assert.equal(monitor(), null);
    await click('▷ 手动开始');
    assert.match(monitor().textContent, /正在启动监听/);
    assert.equal(badge(), '正在录音');
    snapshot = { ...snapshot, monitor: { phase: 'listening', message: null } };
    await poll();
    assert.match(monitor().textContent, /正在监听/);
    snapshot = { ...snapshot, monitor: { phase: 'listening', message: 7 } };
    await poll();
    assert.equal(monitor(), null);
    assert.equal(badge(), '正在录音');
    assert.match(panel().textContent, /已接收 6000 帧 · 已同步 4800 帧/);
    snapshot = { ...snapshot, monitor: { phase: 'unavailable', message: '配置的监听设备已离线。' } };
    await poll();
    assert.match(monitor().textContent, /监听不可用.*配置的监听设备已离线/);
    assert.equal(button('□ 停止测试').disabled, false);
    await click('□ 停止测试');
    assert.deepEqual(calls.filter(([method]) => method === 'test.stop_manual'), [['test.stop_manual', { job_id: 'job-1' }]]);
    assert.equal(badge(), '录音已入库');
    assert.match(panel().textContent, /录音记录 audio-1/);
    assert.match(monitor().textContent, /监听不可用.*配置的监听设备已离线/);

    await click('▷ 手动开始');
    assert.equal(badge(), '正在录音');
    assert.equal(monitor(), null);
    await click('□ 停止测试');
    assert.match(monitor().textContent, /监听已停止/);
    await React.act(async () => document.querySelector('.legacy-user-button').click());
    await React.act(async () => audioImportButton(document.querySelector('.user-menu-panel'), '切换用户').click());
    await loginDesktop(document, window, 'next-user', '工程师');
    assert.equal(monitor(), null);
    assert.equal(badge(), '待启动');
  });
});

test('manual capture keeps the workorder and session across navigation and waits for backend finalization', async () => {
  const calls = [];
  let snapshot = { job_id: null, phase: 'idle' };
  let started = 0;
  const backend = manualUiBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.start_manual') {
      started += 1;
      const identifiers = { job_id: `job-${started}`, request_id: `request-${started}` };
      snapshot = started === 1 ? manualSnapshot('capturing', identifiers)
        : started === 2 ? manualSnapshot('record_committed', { ...identifiers, audio_data_id: 'audio-2' })
        : started === 3 ? manualSnapshot('commit_pending', { ...identifiers, detail: '业务入库结果待核对' })
          : manualSnapshot('recovery_pending', identifiers);
      return { ok: true, value: { job_id: identifiers.job_id } };
    }
    if (method === 'test.stop_manual') {
      snapshot = manualSnapshot('finalizing');
      return { ok: true, value: { stop_requested: true } };
    }
    assert.equal(method, 'test.capture_status');
    return { ok: true, value: snapshot };
  }, () => {
    assert.equal(snapshot.phase, 'capturing');
    throw new Error('录音尚未完成，请稍后切换用户。');
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const nav = text => [...document.querySelectorAll('.legacy-nav button')].find(button => button.textContent === text);
    const button = text => [...document.querySelectorAll('.control-panel button')].find(button => button.textContent.includes(text));
    const badge = () => document.querySelector('.control-panel .status-badge');
    assert.deepEqual(calls, []);
    await loginDesktop(document, window);
    assert.deepEqual(calls.map(([method]) => method), ['test.capture_status']);
    assert.equal(button('手动开始').disabled, true);
    await React.act(async () => {
      const boxes = document.querySelectorAll('.test-config-choice input');
      boxes[1].click(); boxes[0].click();
      const set = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
      for (const [placeholder, value] of [['请输入条码', ' SN-1  '], ['请输入产品型号', ' M1  ']]) {
        const input = document.querySelector(`[placeholder="${placeholder}"]`);
        set.call(input, value); input.dispatchEvent(new window.Event('input', { bubbles: true }));
      }
    });
    await React.act(async () => { button('手动开始').click(); button('手动开始').click(); });
    assert.deepEqual(calls.filter(([method]) => method === 'test.start_manual'), [['test.start_manual', {
      config_id: '9007199254740993', workorder: { barcode: 'SN-1', product_model: 'M1' },
    }]]);
    assert.equal(badge().textContent, '正在录音');
    assert.ok(button('手动开始').disabled);
    assert.equal(document.querySelector('[placeholder="请输入条码"]').disabled, true);
    await React.act(async () => { document.querySelector('.legacy-user-button').click(); });
    await React.act(async () => { [...document.querySelectorAll('.user-menu-panel button')].find(button => button.textContent === '切换用户').click(); });
    assert.match(document.querySelector('.page-content .error-banner').textContent, /退出失败.*录音尚未完成/);
    assert.equal(badge().textContent, '正在录音');
    assert.equal(button('停止测试').disabled, false);
    assert.equal(calls.some(([method]) => method === 'test.stop_manual'), false);
    await React.act(async () => { nav('数据管理').click(); });
    assert.ok(document.querySelector('.records-panel'));
    await React.act(async () => { nav('测试').click(); });
    assert.equal(badge().textContent, '正在录音');
    assert.equal(document.querySelector('[placeholder="请输入条码"]').value, ' SN-1  ');
    await React.act(async () => { button('停止测试').click(); });
    assert.deepEqual(calls.filter(([method]) => method === 'test.stop_manual'), [['test.stop_manual', { job_id: 'job-1' }]]);
    assert.equal(badge().textContent, '正在校验和保存');
    assert.doesNotMatch(document.querySelector('.control-panel').textContent, /录音已入库/);
    snapshot = manualSnapshot('partial', { detail: '操作员停止' });
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 325)); });
    assert.equal(badge().textContent, '部分录音已保存');
    assert.match(document.querySelector('.manual-capture-notice').textContent, /预留请求 ID request-1/);
    assert.doesNotMatch(document.querySelector('.control-panel').textContent, /录音已入库/);
    const beforeIdle = calls.length;
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 325)); });
    assert.equal(calls.length, beforeIdle);
    await React.act(async () => { button('手动开始').click(); });
    assert.equal(badge().textContent, '录音已入库');
    assert.match(document.querySelector('.manual-capture-notice').textContent, /录音记录 audio-2/);
    await React.act(async () => { button('手动开始').click(); });
    assert.equal(badge().textContent, '录音已保存，入库待核对');
    assert.match(document.querySelector('.manual-capture-notice').textContent, /预留请求 ID request-3.*业务入库结果待核对/);
    assert.equal(button('手动开始').disabled, false);
    await React.act(async () => { button('核对录音状态').click(); });
    assert.equal(started, 3);
    assert.equal(badge().textContent, '录音已保存，入库待核对');
    await React.act(async () => { button('手动开始').click(); });
    assert.equal(badge().textContent, '待恢复');
    assert.equal(button('手动开始').disabled, true);
    await React.act(async () => { button('核对录音状态').click(); });
    assert.equal(started, 4);
    assert.equal(button('手动开始').disabled, true);
  });
});

test('only a live recovery recheck polls and releases controls after the same job settles', async () => {
  const { useManualCapture } = await server.ssrLoadModule('/src/manualCapture.ts');
  const session = { user: 'first' };
  const requests = [];
  let sequence = 0;
  let snapshot = { job_id: null, phase: 'idle' };
  let delayNext = false;
  let resolveDelayed;
  const backend = manualUiBackend(async (method, params) => {
    requests.push([method, params]);
    if (method === 'test.start_manual') {
      const jobId = `retry-job-${++sequence}`;
      snapshot = manualSnapshot('recovery_pending', {
        job_id: jobId, request_id: `retry-request-${sequence}`,
        ...(sequence === 1 ? { recovery_verifying: true } : {}),
      });
      return { ok: true, value: { job_id: jobId } };
    }
    assert.equal(method, 'test.capture_status');
    if (delayNext) {
      delayNext = false;
      return new Promise(resolve => { resolveDelayed = resolve; });
    }
    return { ok: true, value: snapshot };
  });
  function Harness({ login }) {
    const capture = useManualCapture(login, true);
    return React.createElement('div', null,
      React.createElement('output', { 'data-testid': 'retry-state', 'data-phase': capture.state.phase,
        'data-verifying': String(capture.state.recoveryVerifying), 'data-blocked': String(capture.blocked) }),
      React.createElement('button', { disabled: capture.blocked,
        onClick: () => void capture.start('7', { barcode: '', product_model: '' }) }, 'start'),
      React.createElement('button', { onClick: () => void capture.refresh() }, 'refresh'));
  }
  const page = login => React.createElement(Harness, { login });
  await withMountedPage(page(session), backend, async (document, window, root) => {
    const timers = new Map();
    let nextTimer = 0;
    window.setInterval = (callback, delay) => { const id = ++nextTimer; timers.set(id, { callback, delay }); return id; };
    window.clearInterval = id => { timers.delete(id); };
    const status = () => document.querySelector('[data-testid="retry-state"]');
    const click = name => React.act(async () => audioImportButton(document, name).click());
    const tick = async () => {
      assert.deepEqual([...timers.values()].map(timer => timer.delay), [1000]);
      const { callback } = [...timers.values()][0];
      await React.act(async () => { callback(); });
    };

    await click('start');
    assert.equal(status().dataset.phase, 'recovery_pending');
    assert.equal(status().dataset.verifying, 'true');
    assert.equal(status().dataset.blocked, 'true');
    snapshot = manualSnapshot('commit_pending', { job_id: 'retry-job-1', request_id: 'different-request', recovery_verifying: false });
    await tick();
    assert.equal(status().dataset.phase, 'recovery_pending');
    assert.equal(status().dataset.blocked, 'true');
    assert.equal(timers.size, 0);
    await click('refresh'); // Repeating the unrelated receipt cannot unlock it.
    assert.equal(status().dataset.phase, 'recovery_pending');
    assert.equal(status().dataset.blocked, 'true');
    snapshot = manualSnapshot('recovery_pending', { job_id: 'retry-job-1', request_id: 'retry-request-1', recovery_verifying: true });
    await click('refresh');
    snapshot = manualSnapshot('commit_pending', { job_id: 'retry-job-1', request_id: 'retry-request-1', recovery_verifying: false });
    await tick();
    assert.equal(status().dataset.phase, 'commit_pending');
    assert.equal(status().dataset.blocked, 'false');
    assert.equal(timers.size, 0);

    await click('start'); // An older backend may omit the flag altogether.
    assert.equal(status().dataset.phase, 'recovery_pending');
    assert.equal(status().dataset.verifying, 'false');
    assert.equal(status().dataset.blocked, 'true');
    assert.equal(timers.size, 0);
    snapshot = { job_id: null, phase: 'idle' };
    await click('refresh');
    assert.equal(status().dataset.phase, 'recovery_pending');
    assert.equal(status().dataset.blocked, 'true');
    assert.equal(timers.size, 0);
    snapshot = manualSnapshot('recovery_pending', { job_id: 'retry-job-2', request_id: 'retry-request-2', recovery_verifying: true });
    await click('refresh');
    snapshot = { ...snapshot, recovery_verifying: false };
    await tick();
    assert.equal(status().dataset.phase, 'recovery_pending');
    assert.equal(status().dataset.verifying, 'false');
    assert.equal(timers.size, 0);

    snapshot = { ...snapshot, recovery_verifying: true };
    await click('refresh');
    delayNext = true;
    const before = requests.filter(([method]) => method === 'test.capture_status').length;
    const { callback } = [...timers.values()][0];
    await React.act(async () => { callback(); callback(); });
    assert.equal(requests.filter(([method]) => method === 'test.capture_status').length, before + 1);
    assert.equal(typeof resolveDelayed, 'function');
    snapshot = { job_id: null, phase: 'idle' };
    await React.act(async () => { root.render(page({ user: 'next' })); });
    await React.act(async () => { resolveDelayed({ ok: true, value: manualSnapshot('commit_pending', {
      job_id: 'retry-job-2', request_id: 'retry-request-2', recovery_verifying: false,
    }) }); });
    assert.equal(status().dataset.phase, 'idle');
    assert.equal(status().dataset.blocked, 'false');
    assert.equal(timers.size, 0);
  });
});

test('an uncertain manual start requires a fresh status and ignores responses after logout', async () => {
  let attempts = 0;
  let resolveStatus;
  let reconciled = false;
  const backend = manualUiBackend(async method => {
    if (method === 'test.start_manual') {
      attempts += 1;
      return { ok: false, error: { code: 'TIMEOUT', message: '录音请求超时', requestMayHaveBeenSent: true } };
    }
    assert.equal(method, 'test.capture_status');
    return reconciled ? new Promise(resolve => { resolveStatus = resolve; }) : { ok: true, value: { job_id: null, phase: 'idle' } };
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const button = text => [...document.querySelectorAll('.control-panel button')].find(button => button.textContent.includes(text));
    await loginDesktop(document, window, 'operator', '操作员');
    await React.act(async () => { document.querySelector('.test-config-choice input').click(); });
    await React.act(async () => { button('手动开始').click(); });
    assert.equal(attempts, 1);
    assert.match(document.querySelector('.manual-capture-notice').textContent, /启动结果待确认.*录音请求超时/);
    assert.equal(button('手动开始').disabled, true);
    assert.equal(button('停止测试').disabled, true);
    reconciled = true;
    await React.act(async () => { button('核对录音状态').click(); });
    assert.equal(typeof resolveStatus, 'function');
    await React.act(async () => { document.querySelector('.legacy-user-button').click(); });
    await React.act(async () => { [...document.querySelectorAll('.user-menu-panel button')].find(button => button.textContent === '切换用户').click(); });
    assert.ok(document.querySelector('.login-card'));
    await React.act(async () => { resolveStatus({ ok: true, value: manualSnapshot('recovery_pending', { detail: '旧会话故障' }) }); });
    reconciled = false;
    await loginDesktop(document, window);
    assert.doesNotMatch(document.body.textContent, /旧会话故障|request-1/);
    assert.equal(document.querySelector('.control-panel .status-badge').textContent, '待启动');
  });
});

function factorySnapshot(phase, values = {}) {
  return { phase, arm_id: phase === 'idle' ? null : 'arm-1', config_id: phase === 'idle' ? null : '9007199254740993',
    plc_id: phase === 'idle' ? null : '4', station: phase === 'idle' ? null : '一号工位',
    job_id: null, workorder: null, detail: null, can_disarm: phase !== 'idle' && phase !== 'disarming', last_result: null, ...values };
}

test('operator can check the selected PLC standby links without arming them', async () => {
  const checks = [];
  const base = manualUiBackend(async () => ({ ok: true, value: { job_id: null, phase: 'idle' } }));
  const backend = async (method, params) => method === 'system.status'
    ? { database: { ready: true }, recording: { phase: 'idle' }, capabilities: { plc: true, manual_capture: true } }
    : base(method, params);
  backend.invokeManualCapture = base.invokeManualCapture;
  let connected = true;
  backend.invokeFactory = async (method, params) => {
    assert.equal(method, 'factory.status');
    const ids = params?.config_ids;
    if (!ids) return { ok: true, value: factorySnapshot('idle') };
    checks.push(params);
    return { ok: true, value: factorySnapshot('idle', { idle_selection: {
      check_revision: params.check_revision,
      rows: ids.map(id => id === '2'
        ? { config_id: id, plc_id: '4', station: '一号工位', phase: connected ? 'connected' : 'disconnected' }
        : { config_id: id, plc_id: null, station: null, phase: 'unbound' }),
    } }) };
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await loginDesktop(document, window, 'operator', '操作员');
    await React.act(async () => document.querySelectorAll('.test-config-choice input')[1].click());
    await React.act(async () => document.querySelectorAll('.test-config-choice input')[0].click());
    const panel = document.querySelector('.control-panel');
    const list = panel.querySelector('[aria-label="所选配置的 PLC 待机连接"]');
    assert.deepEqual([...list.querySelectorAll('li strong')].map(node => node.textContent), ['配置 B', '配置 A']);
    assert.match(list.textContent, /配置 B配置未绑定 PLC/);
    assert.match(list.textContent, /配置 A · 一号工位待机已连接/);
    assert.deepEqual(checks.at(-1).config_ids, ['9007199254740993', '2']);
    const previous = checks.at(-1).check_revision;
    connected = false;
    const refresh = audioImportButton(panel, '核对所选工位连接');
    await React.act(async () => refresh.click());
    assert.ok(checks.at(-1).check_revision > previous);
    assert.match(list.textContent, /配置 A · 一号工位未连接/);
    assert.equal(document.querySelector('[aria-label="PLC 监听状态"]').textContent, 'PLC：未监听');
  });
});

test('PLC listening reconciles requests, observes autonomous recordings across tabs and stops the exact job', async () => {
  const configId = '9007199254740993';
  const commands = [];
  const captureCalls = [];
  const previewCalls = [];
  const analysisCalls = [];
  let plc = factorySnapshot('idle');
  let statusUnavailable = false;
  let capture = manualSnapshot('record_committed', { origin: 'manual', config_id: configId, job_id: 'old-manual', audio_data_id: 'old-audio' });
  const base = manualUiBackend(async (method, params) => {
    captureCalls.push([method, params]);
    if (method === 'test.stop_manual') {
      capture = { ...capture, phase: 'partial', stop_requested: true };
      return { ok: true, value: { stop_requested: true } };
    }
    assert.equal(method, 'test.capture_status');
    return { ok: true, value: capture };
  });
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'idle' }, capabilities: {
      plc: true, recording: true, manual_capture: true, live_preview: true, record_analysis: true, imported_audio_analysis: true,
    } };
    if (method === 'test.live_preview') {
      previewCalls.push(params);
      return { ...liveFixture(params.job_id), config_id: configId };
    }
    if (method === 'test.analysis_status') {
      analysisCalls.push(params);
      return { ...analysisFixture(params.job_id, capture.audio_data_id), config_id: configId };
    }
    return base(method, params);
  };
  backend.invokeManualCapture = base.invokeManualCapture;
  backend.invokeFactory = async (method, params) => {
    if (method === 'factory.status') return statusUnavailable
      ? { ok: false, error: { code: 'TIMEOUT', message: 'PLC 状态超时', requestMayHaveBeenSent: true } }
      : { ok: true, value: plc };
    commands.push([method, params]);
    if (method === 'factory.arm') plc = factorySnapshot('ready');
    else {
      assert.equal(method, 'factory.disarm');
      plc = factorySnapshot('disarming');
    }
    return { ok: false, error: { code: 'TIMEOUT', message: 'PLC 回执超时', requestMayHaveBeenSent: true } };
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const panel = () => document.querySelector('.control-panel');
    const control = label => audioImportButton(panel(), label);
    const nav = label => audioImportButton(document.querySelector('.legacy-nav'), label);
    const topbar = () => document.querySelector('[aria-label="PLC 监听状态"]').textContent;
    const badge = () => panel().querySelector('.status-badge').textContent;
    const barcode = () => document.querySelector('[placeholder="请输入条码"]');
    const model = () => document.querySelector('[placeholder="请输入产品型号"]');
    const waitForPoll = async () => React.act(async () => new Promise(resolve => setTimeout(resolve, 380)));
    await loginDesktop(document, window);
    assert.equal(topbar(), 'PLC：未监听');
    assert.equal(control('启动 PLC 监听').disabled, true);
    await React.act(async () => {
      const boxes = document.querySelectorAll('.test-config-choice input');
      boxes[1].click();
      boxes[0].click();
    });
    assert.equal(control('启动 PLC 监听').disabled, true);
    await React.act(async () => document.querySelector('[aria-label="移除 配置 A"]').click());
    await changeImportedField(window, barcode(), 'manually-entered');
    await changeImportedField(window, model(), 'manual-model');
    const arm = control('启动 PLC 监听');
    assert.equal(arm.disabled, false);
    await React.act(async () => { arm.click(); arm.click(); });
    assert.deepEqual(commands, [['factory.arm', { config_id: configId }]]);
    assert.equal(topbar(), 'PLC：等待启动信号');
    assert.match(panel().querySelector('[aria-label="PLC 工厂状态"]').textContent, /一号工位/);
    assert.equal(control('▷ 手动开始').disabled, true);
    assert.equal(control('导入音频分析').disabled, true);
    assert.equal(document.querySelector('[aria-label="移除 配置 B"]').disabled, true);
    assert.equal(barcode().value, '');
    statusUnavailable = true;
    await waitForPoll();
    assert.equal(topbar(), 'PLC：状态待核对');
    assert.equal(control('停止 PLC 监听').disabled, true);
    assert.equal(control('▷ 手动开始').disabled, true);
    assert.match(panel().textContent, /PLC 状态超时/);
    statusUnavailable = false;
    await React.act(async () => control('核对 PLC 状态').click());
    assert.equal(topbar(), 'PLC：等待启动信号');
    await React.act(async () => nav('数据管理').click());
    plc = factorySnapshot('recording', { job_id: 'plc-job-1', workorder: { sn: 'PLC-001', model: 'M-001' } });
    await waitForPoll();
    assert.equal(topbar(), 'PLC：正在录音');
    assert.equal(panel(), null);
    capture = manualSnapshot('capturing', { origin: 'plc', config_id: configId, job_id: 'plc-job-1', recorded_barcode: 'PLC-001' });
    await waitForPoll();
    await React.act(async () => nav('测试').click());
    assert.equal(badge(), '正在录音');
    assert.equal(barcode().value, 'PLC-001');
    assert.equal(model().value, 'M-001');
    assert.equal(barcode().disabled, true);
    assert.deepEqual(previewCalls[0], { job_id: 'plc-job-1' });
    assert.ok(document.querySelector('canvas[aria-label^="实时录音波形"]'));

    capture = { ...capture, phase: 'record_committed', audio_data_id: 'plc-audio-1' };
    plc = { ...plc, phase: 'ready', last_result: { outcome: 'ok', audio_data_id: 'plc-audio-1', error_code: '0' } };
    await waitForPoll();
    assert.match(panel().textContent, /最近 PLC 结果 OK · 录音记录 plc-audio-1/);
    assert.match(document.querySelector('.legacy-dashboard').textContent, /录音分析已完成/);
    assert.ok(analysisCalls.some(params => params.job_id === 'plc-job-1'));

    plc = { ...plc, phase: 'starting', job_id: null, workorder: { sn: 'PLC-002', model: 'M-002' } };
    await waitForPoll();
    assert.equal(badge(), '准备录音');
    assert.doesNotMatch(document.querySelector('.legacy-dashboard').textContent, /录音分析已完成/);
    assert.equal(control('□ 停止测试').disabled, true);
    capture = manualSnapshot('capturing', { origin: 'plc', config_id: configId, job_id: 'plc-job-2', recorded_barcode: 'PLC-002' });
    plc = { ...plc, phase: 'recording', job_id: 'plc-job-2' };
    await waitForPoll();
    assert.equal(badge(), '正在录音');
    assert.equal(barcode().value, 'PLC-002');
    await React.act(async () => control('□ 停止测试').click());
    assert.deepEqual(captureCalls.filter(([method]) => method !== 'test.capture_status'), [['test.stop_manual', { job_id: 'plc-job-2' }]]);
    assert.equal(badge(), '部分录音已保存');

    await React.act(async () => control('停止 PLC 监听').click());
    assert.deepEqual(commands, [['factory.arm', { config_id: configId }], ['factory.disarm', { arm_id: 'arm-1' }]]);
    assert.equal(topbar(), 'PLC：正在停止监听');
    assert.equal(control('▷ 手动开始').disabled, true);
    plc = factorySnapshot('idle');
    await waitForPoll();
    assert.equal(topbar(), 'PLC：未监听');
    assert.equal(control('▷ 手动开始').disabled, false);
    assert.equal(barcode().value, 'manually-entered');
    assert.equal(model().value, 'manual-model');
  });
});

test('multistation PLC listening verifies the ordered scope and shows the non-primary recording through competing edges', async () => {
  const primary = '9007199254740993';
  const duplicate = '3';
  const secondary = '2';
  const configIds = [primary, duplicate, secondary];
  const first = { config_id: primary, plc_id: '4', station: '一号工位', phase: 'ready', detail: null, last_result: null };
  const second = { config_id: secondary, plc_id: '6', station: '二号工位', phase: 'ready', detail: null, last_result: null };
  const idle = factorySnapshot('idle', { config_ids: [], stations: [] });
  const scope = (phase, focus, stations, rest = {}) => factorySnapshot(phase, {
    config_ids: configIds, config_id: focus.config_id, plc_id: focus.plc_id, station: focus.station, stations, ...rest,
  });
  let plc = idle;
  let capture = manualSnapshot('record_committed', { origin: 'manual', config_id: primary, job_id: 'old-job', audio_data_id: 'old-audio' });
  const commands = [];
  const previews = [];
  const analyses = [];
  const base = manualUiBackend(async method => {
    assert.equal(method, 'test.capture_status');
    return { ok: true, value: capture };
  });
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'idle' }, capabilities: {
      plc: true, recording: true, manual_capture: true, live_preview: true, record_analysis: true,
    } };
    if (method === 'test.config_choices') return { choices: [
      { config_id: secondary, config_name: '配置 A' }, { config_id: duplicate, config_name: 'PLC 重复配置' }, { config_id: primary, config_name: '配置 B' },
    ], next_cursor: null, scanned: 3 };
    if (method === 'test.live_preview') {
      previews.push(params.job_id);
      return { ...liveFixture(params.job_id), config_id: secondary };
    }
    if (method === 'test.analysis_status') {
      analyses.push(params.job_id);
      return { ...analysisFixture(params.job_id, capture.audio_data_id), config_id: capture.config_id };
    }
    return base(method, params);
  };
  backend.invokeManualCapture = base.invokeManualCapture;
  backend.invokeFactory = async (method, params) => {
    if (method === 'factory.status') return { ok: true, value: plc };
    commands.push([method, params]);
    if (method === 'factory.arm') {
      plc = factorySnapshot('ready'); // An unscoped response cannot verify a modern group.
      return { ok: true, value: scope('ready', first, [first, second], { config_ids: [primary, secondary, duplicate] }) };
    }
    assert.equal(method, 'factory.disarm');
    plc = idle;
    return { ok: true, value: idle };
  };

  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const panel = () => document.querySelector('.control-panel');
    const control = label => audioImportButton(panel(), label);
    const summary = () => panel().querySelector('[aria-label="PLC 工厂状态"]');
    const list = () => panel().querySelector('[aria-label="PLC 工位状态"]');
    const currentStation = () => list()?.querySelector('[aria-current="true"]');
    const barcode = () => document.querySelector('[placeholder="请输入条码"]');
    const wait = ms => React.act(async () => new Promise(resolve => setTimeout(resolve, ms)));
    await loginDesktop(document, window);
    await React.act(async () => {
      const boxes = document.querySelectorAll('.test-config-choice input');
      boxes[2].click();
      boxes[1].click();
      boxes[0].click();
    });
    const arm = control('启动 PLC 监听');
    assert.equal(arm.disabled, false);
    await React.act(async () => { arm.click(); arm.click(); });
    assert.deepEqual(commands, [['factory.arm', { config_ids: configIds }]]);
    assert.match(summary().textContent, /状态待核对/);
    assert.equal(control('启动 PLC 监听').disabled, true);
    assert.equal(control('▷ 手动开始').disabled, true);
    assert.equal(list(), null);

    plc = scope('ready', first, [first, second]);
    await React.act(async () => control('核对 PLC 状态').click());
    assert.equal(summary().textContent, '等待启动信号 · 2 个工位');
    assert.deepEqual([...list().querySelectorAll('li strong')].map(row => row.textContent), ['一号工位', '二号工位']);
    assert.equal(control('▷ 手动开始').disabled, true);

    // Stations may omit duplicate bindings but must follow the original order.
    plc = scope('ready', first, [second, first]);
    await wait(375);
    assert.match(summary().textContent, /状态待核对/);
    assert.equal(control('停止 PLC 监听').disabled, true);
    assert.equal(list(), null);

    const losing = { ...first, phase: 'waiting_low', detail: '录音资源忙，等待启动位和完成位复位' };
    const starting = { ...second, phase: 'starting' };
    const workorder = { sn: 'SN-SECOND', model: 'MODEL-SECOND' };
    plc = scope('starting', starting, [losing, starting], { workorder });
    await React.act(async () => control('核对 PLC 状态').click());
    assert.equal(panel().querySelector('.status-badge').textContent, '准备录音');
    assert.match(currentStation().textContent, /二号工位.*配置 ID 2 · 当前任务/);
    assert.match(list().firstElementChild.textContent, /录音资源忙/);
    assert.equal(barcode().value, 'SN-SECOND');
    assert.doesNotMatch(document.querySelector('.legacy-dashboard').textContent, /录音分析已完成/);

    const recording = { ...second, phase: 'recording' };
    capture = manualSnapshot('capturing', { origin: 'plc', config_id: primary, job_id: 'station-two-job', recorded_barcode: 'WRONG' });
    plc = scope('recording', recording, [losing, recording], { workorder, job_id: 'station-two-job' });
    await wait(375);
    assert.deepEqual(previews, []);
    assert.equal(barcode().value, 'SN-SECOND');
    capture = { ...capture, config_id: secondary, recorded_barcode: 'SN-SECOND' };
    await wait(360);
    assert.ok(document.querySelector('canvas[aria-label^="实时录音波形"]'));
    assert.equal(panel().querySelector('.status-badge').textContent, '正在录音');
    assert.ok(previews.every(job => job === 'station-two-job'));

    const result = { outcome: 'ok', audio_data_id: 'station-two-audio', error_code: '0' };
    capture = { ...capture, phase: 'record_committed', audio_data_id: 'station-two-audio' };
    const ended = { ...second, phase: 'waiting_low', last_result: result };
    plc = scope('ready', ended, [first, ended], { workorder, job_id: 'station-two-job', last_result: result });
    await wait(380);
    assert.equal(summary().textContent, '等待启动信号 · 2 个工位');
    assert.match(currentStation().textContent, /二号工位.*最近任务.*最近 PLC 结果 OK · 录音记录 station-two-audio/);
    assert.ok(analyses.includes('station-two-job'));
    assert.match(document.querySelector('.legacy-dashboard').textContent, /录音分析已完成/);

    await React.act(async () => control('停止 PLC 监听').click());
    assert.deepEqual(commands, [['factory.arm', { config_ids: configIds }], ['factory.disarm', { arm_id: 'arm-1' }]]);
    assert.equal(list(), null);
  });
});

test('idle modern PLC arm permits a manual recording and stop without absorbing the next PLC job', async () => {
  const primary = '9007199254740993';
  const secondary = '2';
  const first = { config_id: primary, plc_id: '4', station: '一号工位', phase: 'ready', detail: null, last_result: null };
  const second = { config_id: secondary, plc_id: '6', station: '二号工位', phase: 'ready', detail: null, last_result: null };
  const scope = (phase, values = {}) => factorySnapshot(phase, {
    config_ids: phase === 'idle' ? [] : [primary, secondary], stations: phase === 'idle' ? [] : [first, second],
    can_start_manual: phase !== 'recording', plc_active: phase === 'recording', ...values,
  });
  let plc = scope('idle');
  let capture = { phase: 'idle', job_id: null };
  const commands = [];
  const writes = [];
  const previewJobs = [];
  let manualStarts = 0;
  let finishDisarm;
  const base = manualUiBackend(async (method, params) => {
    if (method === 'test.capture_status') return { ok: true, value: capture };
    writes.push([method, params]);
    if (method === 'test.start_manual') return ++manualStarts === 1
      ? { ok: false, error: { code: 'TIMEOUT', message: '手动启动回执超时', requestMayHaveBeenSent: true } }
      : { ok: true, value: { job_id: 'local-manual' } };
    assert.equal(method, 'test.stop_manual');
    capture = { ...capture, phase: 'partial', stop_requested: true };
    return { ok: true, value: { stop_requested: true } };
  });
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'idle' }, capabilities: {
      recording: true, manual_capture: true, plc: true, live_preview: true, record_analysis: true, imported_audio_analysis: true,
    } };
    if (method === 'test.live_preview') {
      previewJobs.push(params.job_id);
      return { ...liveFixture(params.job_id), config_id: capture.config_id };
    }
    if (method === 'test.analysis_status') return { ...analysisFixture(params.job_id, capture.audio_data_id), config_id: capture.config_id };
    return base(method, params);
  };
  backend.invokeManualCapture = base.invokeManualCapture;
  backend.invokeFactory = async (method, params) => {
    if (method === 'factory.status') return { ok: true, value: plc };
    commands.push([method, params]);
    if (method === 'factory.disarm') return new Promise(resolve => { finishDisarm = resolve; });
    assert.equal(method, 'factory.arm');
    plc = scope('ready');
    return { ok: true, value: plc };
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const panel = () => document.querySelector('.control-panel');
    const control = label => audioImportButton(panel(), label);
    const badge = () => panel().querySelector('.status-badge').textContent;
    const barcode = () => document.querySelector('[placeholder="请输入条码"]');
    const model = () => document.querySelector('[placeholder="请输入产品型号"]');
    const poll = () => React.act(async () => new Promise(resolve => setTimeout(resolve, 380)));
    await loginDesktop(document, window);
    await React.act(async () => {
      const boxes = document.querySelectorAll('.test-config-choice input');
      boxes[1].click(); boxes[0].click();
    });
    await React.act(async () => control('启动 PLC 监听').click());
    assert.deepEqual(commands, [['factory.arm', { config_ids: [primary, secondary] }]]);
    assert.equal(control('▷ 手动开始').disabled, false);
    assert.equal(control('导入音频分析').disabled, true);
    assert.equal(document.querySelector('[aria-label="移除 配置 B"]').disabled, true);
    await changeImportedField(window, barcode(), ' MANUAL-SN ');
    await changeImportedField(window, model(), ' MANUAL-MODEL ');

    const plcOrder = { sn: 'PLC-FIRST', model: 'PLC-MODEL' };
    const plcRun = (job_id, workorder) => scope('recording', { config_id: secondary, plc_id: second.plc_id, station: second.station,
      job_id, workorder, stations: [first, { ...second, phase: 'recording' }] });
    capture = manualSnapshot('capturing', { origin: 'plc', config_id: secondary, job_id: 'finished-plc', recorded_barcode: plcOrder.sn });
    plc = plcRun('finished-plc', plcOrder);
    await poll();
    assert.equal(barcode().value, plcOrder.sn);
    assert.equal(barcode().disabled, true);
    assert.equal(control('▷ 手动开始').disabled, true);

    capture = { ...capture, phase: 'record_committed', audio_data_id: 'old-plc-audio' };
    plc = { ...plc, phase: 'ready', plc_active: false, can_start_manual: true, stations: [first, second] };
    await poll();
    assert.equal(badge(), '录音已入库');
    assert.equal(barcode().value, ' MANUAL-SN ');
    assert.equal(model().value, ' MANUAL-MODEL ');
    assert.equal(control('▷ 手动开始').disabled, false);

    const start = control('▷ 手动开始');
    await React.act(async () => { control('停止 PLC 监听').click(); start.click(); });
    assert.deepEqual(commands.at(-1), ['factory.disarm', { arm_id: 'arm-1' }]);
    assert.deepEqual(writes, []);
    assert.equal(start.disabled, true);
    assert.equal(barcode().disabled, true);
    await React.act(async () => finishDisarm({ ok: false, error: { code: 'FACTORY_BUSY', message: '监听暂时无法停止', requestMayHaveBeenSent: false } }));
    assert.equal(start.disabled, false);

    await React.act(async () => start.click());
    const manual = ['test.start_manual', { config_id: primary, workorder: { barcode: 'MANUAL-SN', product_model: 'MANUAL-MODEL' } }];
    assert.deepEqual(writes, [manual]);
    assert.match(panel().textContent, /启动结果待确认.*手动启动回执超时/);
    assert.equal(start.disabled, true);
    await React.act(async () => control('核对录音状态').click());
    assert.match(panel().textContent, /后端当前没有新的录音任务/);
    assert.equal(start.disabled, false);
    assert.deepEqual(writes, [manual]);

    await React.act(async () => { control('▷ 手动开始').click(); control('▷ 手动开始').click(); });
    assert.deepEqual(writes, [manual, manual]);
    assert.equal(badge(), '准备录音');
    assert.equal(control('□ 停止测试').disabled, false);

    // Both status endpoints can still expose the previous PLC receipt while the manual ACK is already visible.
    capture = manualSnapshot('capturing', { origin: 'manual', config_id: primary, job_id: 'local-manual', recorded_barcode: 'MANUAL-SN' });
    await poll();
    assert.equal(badge(), '正在录音');
    assert.equal(barcode().value, ' MANUAL-SN ');
    assert.ok(previewJobs.includes('local-manual'));
    await React.act(async () => control('□ 停止测试').click());
    assert.deepEqual(writes.at(-1), ['test.stop_manual', { job_id: 'local-manual' }]);
    assert.equal(badge(), '部分录音已保存');

    const newOrder = { sn: 'NEXT-PLC', model: 'NEXT-MODEL' };
    capture = manualSnapshot('capturing', { origin: 'plc', config_id: secondary, job_id: 'new-plc', recorded_barcode: newOrder.sn });
    plc = plcRun('new-plc', newOrder);
    await poll();
    assert.equal(badge(), '正在录音');
    assert.equal(barcode().value, newOrder.sn);
    assert.ok(previewJobs.includes('new-plc'));
    assert.equal(writes.length, 3);
  });
});

test('application passes the backend barcode regex capability to the records page', async () => {
  const backend = playbackUiBackend(async () => { throw new Error('not used'); }, false, true);
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await openRecordsAfterLogin(document, window);
    await React.act(async () => { [...document.querySelectorAll('button')].find(button => button.textContent === '条件筛选').click(); });
    assert.ok(document.querySelector('.barcode-regex-option input[type=checkbox]'));
  });
});

function recoveryToolbarButton(document) {
  return [...document.querySelectorAll('.legacy-record-toolbar button')].find(button => button.textContent === '录音核验');
}

function recoveryDialog(document) {
  return document.querySelector('.record-recovery-modal');
}

async function fillRecoveryRequest(document, window, requestId) {
  const input = recoveryDialog(document).querySelector('input[type=text]');
  await React.act(async () => {
    Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(input, requestId);
    input.dispatchEvent(new window.Event('input', { bubbles: true }));
  });
}

async function submitRecoveryLookup(document) {
  await React.act(async () => { recoveryDialog(document).querySelector('button[type=submit]').click(); });
}

test('recording lookup shows exact synchronized frames and independent database evidence', async () => {
  const calls = [];
  let metadata;
  let outcome = 'found';
  await withMountedPage(React.createElement(pages.RecordsPage, { recoveryAvailable: true, onExportingChange() {} }), async (method, params) => {
    if (method === 'records.models') return [];
    if (method === 'records.list') return { records: [], total: 0, page: 1, page_size: 50 };
    assert.equal(method, 'capture.recovery_lookup');
    calls.push(params);
    if (outcome === 'missing') return { found: false, request_id: params.request_id };
    if (outcome === 'failure') throw new Error('原录音文件身份不符');
    return { found: true, request_id: params.request_id, phase: 'partial', expected_frames: '9007199254740993',
      durable_frames: '9007199254740991', header_durable: true, audio_complete: false, wav_verified: params.verify_wav,
      manifest_path: '保留清单.json', wav_path: '保留录音.wav', failure: '输入中断', metadata_state: metadata };
  }, async (document, window) => {
    await React.act(async () => { recoveryToolbarButton(document).click(); });
    const report = () => recoveryDialog(document).querySelector('.record-recovery-result');
    await fillRecoveryRequest(document, window, '../错误');
    await submitRecoveryLookup(document);
    assert.equal(calls.length, 0);
    await fillRecoveryRequest(document, window, 'request_21-A');
    await submitRecoveryLookup(document);
    assert.deepEqual(calls[0], { request_id: 'request_21-A', verify_wav: false });
    assert.match(report().textContent, /部分录音保留.*9007199254740991 \/ 9007199254740993/);
    assert.match(report().textContent, /尚无完整录音确认.*本次未核验.*入库状态未确认/);
    assert.match(report().textContent, /保留清单.json.*保留录音.wav.*输入中断/);

    await React.act(async () => { recoveryDialog(document).querySelector('input[type=checkbox]').click(); });
    const states = [
      ['no_row', /当前未找到对应业务记录/],
      ['unattributed_match', /业务记录一致，提交来源未确认/],
      ['unattributed_conflict', /业务记录存在冲突，提交来源未确认/],
      ['committed_present', /提交凭证匹配，业务记录一致/],
      ['committed_missing', /已有提交凭证，当前业务记录缺失/],
      ['committed_conflict', /已有提交凭证，当前业务记录存在冲突/],
      ['witness_mismatch', /提交凭证与录音证据不匹配/],
    ];
    for (const [state, label] of states) {
      metadata = state;
      await submitRecoveryLookup(document);
      assert.match(report().textContent, label);
      assert.match(report().textContent, /原文件、文件头和已同步前缀通过核验/);
    }
    assert.ok(calls.slice(1).every(params => params.verify_wav === true));

    outcome = 'missing';
    await submitRecoveryLookup(document);
    assert.match(report().textContent, /当前数据库未找到该请求的录音预留收据/);
    assert.doesNotMatch(report().textContent, /核验通过|提交凭证/);
    outcome = 'failure';
    await submitRecoveryLookup(document);
    assert.match(recoveryDialog(document).querySelector('[role=alert]').textContent, /原录音文件身份不符/);
    assert.equal(report(), null);
  });
});

test('recording lookup follows capability and role and ignores cancelled or prior session replies', async () => {
  const base = playbackUiBackend(async () => { throw new Error('not used'); }, false);
  const pending = [];
  let available = false;
  const backend = async (method, params) => {
    if (method === 'system.status') return { database: { ready: true }, recording: { phase: 'unavailable' }, capabilities: { recording_recovery_lookup: available } };
    if (method === 'capture.recovery_lookup') return new Promise(resolve => pending.push({ params, resolve }));
    return base(method, params);
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const logout = async () => {
      await React.act(async () => { document.querySelector('.legacy-user-button').click(); });
      await React.act(async () => { [...document.querySelectorAll('.user-menu-panel button')].find(button => button.textContent === '切换用户').click(); });
    };
    const open = async () => React.act(async () => { recoveryToolbarButton(document).click(); });
    await openRecordsAfterLogin(document, window);
    assert.equal(recoveryToolbarButton(document), undefined);
    available = true;
    await logout();
    await openRecordsAfterLogin(document, window, 'engineer', '工程师');

    await open();
    await fillRecoveryRequest(document, window, 'old-request');
    await submitRecoveryLookup(document);
    await React.act(async () => { [...recoveryDialog(document).querySelectorAll('button')].find(button => button.textContent === '取消').click(); });
    assert.equal(recoveryDialog(document), null);
    await open();
    await resolveLookup(0, '已取消的请求回执');
    assert.doesNotMatch(recoveryDialog(document).textContent, /已取消的请求回执/);

    await fillRecoveryRequest(document, window, 'engineer-request');
    await submitRecoveryLookup(document);
    await logout();
    assert.equal(recoveryDialog(document), null);
    await openRecordsAfterLogin(document, window, 'operator', '操作员');
    assert.equal([...document.querySelectorAll('.legacy-nav button')].find(button => button.textContent === '数据管理').disabled, true);
    assert.equal(recoveryToolbarButton(document), undefined);
    await logout();
    await openRecordsAfterLogin(document, window, 'next-admin');
    await open();
    await resolveLookup(1, '已退出账号的请求回执');
    assert.doesNotMatch(recoveryDialog(document).textContent, /已退出账号的请求回执/);
    assert.equal(recoveryDialog(document).querySelector('input').value, '');

    async function resolveLookup(index, detail) {
      const { params, resolve } = pending[index];
      await React.act(async () => { resolve({ found: false, request_id: params.request_id, detail }); });
    }
  });
});

test('interrupted recording discovery continues past an empty page and resets the commit filter', async () => {
  const base = playbackUiBackend(async () => { throw new Error('not used'); }, false);
  const pageCalls = [];
  const lookups = [];
  const interrupted = { request_id: 'interrupted_take', reserved_at: '2026-11-21 04:30:00', state: 'unchecked' };
  const witnessed = { request_id: 'with_commit_witness', reserved_at: '2026-11-21 05:00:00', state: 'commit_unverified' };
  const responses = [
    { index_state: 'ready', items: [], next_cursor: 'older-page' },
    { index_state: 'ready', items: [interrupted], next_cursor: null },
    { index_state: 'ready', items: [witnessed], next_cursor: null },
  ];
  let finishRefresh;
  const backend = async (method, params) => {
    if (method === 'system.status') return {
      database: { ready: true }, recording: { phase: 'idle' },
      capabilities: { recording_recovery_lookup: true, recording_pending_recovery: true },
    };
    if (method === 'capture.pending_recovery_page') {
      const index = pageCalls.length;
      pageCalls.push(params);
      if (index < responses.length) return responses[index];
      assert.equal(index, 3);
      return new Promise(resolve => { finishRefresh = resolve; });
    }
    if (method === 'capture.recovery_lookup') {
      lookups.push(params);
      return { found: true, request_id: params.request_id, phase: 'capturing', expected_frames: '576000',
        durable_frames: '96000', header_durable: true, audio_complete: false,
        wav_verified: false, metadata_state: 'no_row' };
    }
    return base(method, params);
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const listing = () => recoveryDialog(document).querySelector('[data-testid="pending-recovery-list"]');
    const rows = () => [...listing().querySelectorAll('[data-testid="pending-recovery-row"]')];
    const filter = () => [...listing().querySelectorAll('label')].find(label => label.textContent.trim() === '包含已有提交凭证')
      .querySelector('input[type=checkbox]');
    const request = () => recoveryDialog(document).querySelector('input[type=text]');
    const result = () => recoveryDialog(document).querySelector('.record-recovery-result');
    const clickButton = (scope, name) => React.act(async () => audioImportButton(scope, name).click());
    const open = () => React.act(async () => recoveryToolbarButton(document).click());

    await openRecordsAfterLogin(document, window);
    await open();
    assert.equal(filter().checked, false);
    assert.equal(request().value, '');
    assert.deepEqual(pageCalls, []);
    await clickButton(listing(), '查找中断录音');
    assert.deepEqual(pageCalls, [{ cursor: null, include_committed: false }]);
    assert.equal(rows().length, 0);
    assert.equal(audioImportButton(listing(), '下一页').disabled, false);
    await clickButton(listing(), '下一页');
    assert.deepEqual(pageCalls[1], { cursor: 'older-page', include_committed: false });
    assert.equal(rows().length, 1);
    assert.match(rows()[0].textContent, /interrupted_take/);
    assert.equal(request().value, '');
    assert.deepEqual(lookups, []);
    await clickButton(rows()[0], '核对录音');
    assert.deepEqual(lookups, [{ request_id: interrupted.request_id, verify_wav: false }]);
    assert.equal(request().value, interrupted.request_id);
    assert.match(result().textContent, /录音检查点.*96000 \/ 576000.*本次未核验/);

    await React.act(async () => filter().click());
    assert.deepEqual(pageCalls[2], { cursor: null, include_committed: true });
    assert.equal(rows().length, 1);
    assert.match(rows()[0].textContent, /with_commit_witness.*已有提交凭证，尚未核对/);
    assert.deepEqual(lookups, [{ request_id: interrupted.request_id, verify_wav: false }]);

    await clickButton(listing(), '刷新中断录音');
    assert.deepEqual(pageCalls[3], { cursor: null, include_committed: true });
    assert.equal(typeof finishRefresh, 'function');
    await React.act(async () => document.querySelector('.legacy-user-button').click());
    await clickButton(document.querySelector('.user-menu-panel'), '切换用户');
    assert.equal(recoveryDialog(document), null);
    await openRecordsAfterLogin(document, window, 'next-engineer', '工程师');
    await open();
    await React.act(async () => finishRefresh(responses[2]));
    assert.equal(filter().checked, false);
    assert.equal(rows().length, 0);
    assert.equal(request().value, '');
    assert.equal(result(), null);
    assert.equal(pageCalls.length, 4);
  });
});

const recoveredCandidate = { request_id: 'request-from-earlier-launch', config_name: '原录音冻结配置',
  record_date: '2026-11-21T04:30:00Z', durable_frames: '8000', sample_rate: 8000 };

function recoveredReviewStatus(params, editedWindow) {
  const reply = completePartialReview(params, null, recoveredCandidate.request_id, editedWindow);
  delete reply.value.recording_job_id;
  reply.value.source.recording = { kind: 'recovered_partial', request_id: recoveredCandidate.request_id };
  reply.value.source.config_id = '9007199254740993';
  reply.value.source.config_name = recoveredCandidate.config_name;
  reply.value.config_id = reply.value.source.config_id;
  return reply;
}

const recoveredCapabilities = { database: { ready: true }, recording: { phase: 'idle' },
  capabilities: { recording_recovery_lookup: true, record_review: true, imported_audio_clip_playback: true } };

test('recovery catalog advances through an empty page and reviews the exact past request independently of config selection', async () => {
  const pageCalls = [];
  const calls = [];
  let analyzed;
  let reads = 0;
  const base = playbackUiBackend(async () => { throw new Error('not used'); }, false);
  const backend = async (method, params) => {
    if (method === 'system.status') return recoveredCapabilities;
    if (method === 'test.config_choices') {
      return { choices: [{ config_id: '7', config_name: '当前选择' }], next_cursor: null, scanned: 1 };
    }
    if (method === 'capture.partial_recovery_page') {
      pageCalls.push(params);
      return params.cursor === null ? { items: [], next_cursor: 'older-page' } : { items: [recoveredCandidate], next_cursor: null };
    }
    return base(method, params);
  };
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    switch (method) {
      case 'test.recovered_partial_review_open': return goldenSuccess({ source_token: params.analysis_id, analysis_id: params.analysis_id });
      case 'test.import_audio_status': {
        const reply = recoveredReviewStatus(params, analyzed);
        if (++reads === 1) reply.value.config_id = '7';
        return reply;
      }
      case 'test.import_audio_analyze':
        analyzed = params;
        return goldenSuccess({ source_token: params.source_token, analysis_id: params.analysis_id });
      case 'test.import_audio_play_clip':
        return goldenSuccess({ source_token: params.source_token, analysis_id: params.analysis_id, playback_id: params.playback_id });
      case 'test.import_audio_clip_status': return goldenSuccess({ ...params, phase: 'playing' });
      case 'test.import_audio_stop_clip': return goldenSuccess({ stopped: true });
      case 'test.import_audio_release': return goldenSuccess({ released: true });
      default: throw new Error('unexpected method ' + method);
    }
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const click = (name, within = document) => React.act(async () => audioImportButton(within, name).click());
    const status = () => document.querySelector('[data-testid="recovered-review-status"]');
    await openRecordsAfterLogin(document, window, 'engineer', '工程师');
    await click('录音核验');
    assert.deepEqual(pageCalls, []);
    await click('读取早停录音', recoveryDialog(document));
    assert.match(recoveryDialog(document).textContent, /本页暂无可复核/);
    await click('下一页', recoveryDialog(document));
    assert.deepEqual(pageCalls, [{ cursor: null }, { cursor: 'older-page' }]);
    const row = document.querySelector('[data-testid="partial-recovery-row"]');
    assert.match(row.textContent, /request-from-earlier-launch.*8000.*8000 Hz/);
    await click('打开早停复核', row);
    assert.equal(recoveryDialog(document), null);
    const [method, params] = calls[0];
    assert.equal(method, 'test.recovered_partial_review_open');
    assert.deepEqual(params, { request_id: recoveredCandidate.request_id, analysis_id: params.analysis_id });
    assert.match(params.analysis_id, /^[a-f0-9]{32}$/);
    assert.match(status().textContent, /恢复早停录音框选分析待确认/);
    await click('查看分析状态');
    assert.equal(status().textContent, '恢复早停录音框选分析已完成');
    const dashboard = document.querySelector('.legacy-dashboard');
    assert.match(dashboard.textContent, /预留请求 ID request-from-earlier-launch.*原录音冻结配置/);
    assert.doesNotMatch(dashboard.textContent, /判定状态|AI 判定|合格（OK）/);
    await React.act(async () => document.querySelector('.test-config-choice input').click());
    assert.equal(status().textContent, '恢复早停录音框选分析已完成');
    await brushImportedOverview(dashboard, window, 295, 95);
    await click('重新分析选区', dashboard);
    assert.equal(analyzed.source_token, params.analysis_id);
    assert.deepEqual(analyzed.frame_range, { start_frame: '1000', end_frame: '5000' });
    await click('播放片段', dashboard);
    const [, played] = calls.find(([operation]) => operation === 'test.import_audio_play_clip');
    assert.deepEqual(played, { source_token: params.analysis_id, analysis_id: analyzed.analysis_id, playback_id: played.playback_id,
      wav_channel: 0, start_frame: '1000', end_frame: '5000' });
    await click('返回数据管理');
    assert.equal(document.querySelector('.legacy-nav .active').textContent, '数据管理');
    assert.deepEqual(calls.slice(-2), [
      ['test.import_audio_stop_clip', { source_token: params.analysis_id, analysis_id: analyzed.analysis_id, playback_id: played.playback_id }],
      ['test.import_audio_release', { source_token: params.analysis_id, request_id: recoveredCandidate.request_id }],
    ]);
  });
});

test('verified exact-request recovery is opt-in and releases a late admission on logout', async () => {
  const calls = [];
  let delayed;
  const base = playbackUiBackend(async () => { throw new Error('not used'); }, false);
  const backend = async (method, params) => {
    if (method === 'system.status') return recoveredCapabilities;
    if (method === 'capture.recovery_lookup') return {
      ...params, found: true, phase: 'partial', expected_frames: '9000', durable_frames: '8000',
      header_durable: true, audio_complete: false, wav_verified: params.verify_wav, review_available: true,
    };
    return base(method, params);
  };
  backend.invokeImportedAudio = async (method, params) => {
    calls.push([method, params]);
    if (method === 'test.import_audio_release') return goldenSuccess({ released: true });
    assert.equal(method, 'test.recovered_partial_review_open');
    return new Promise(resolve => { delayed = () => resolve(goldenSuccess({ analysis_id: params.analysis_id, source_token: params.analysis_id })); });
  };
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    const click = (name, within = document) => React.act(async () => audioImportButton(within, name).click());
    await openRecordsAfterLogin(document, window);
    await click('录音核验');
    await fillRecoveryRequest(document, window, recoveredCandidate.request_id);
    await React.act(async () => recoveryDialog(document).querySelector('input[type=checkbox]').click());
    await submitRecoveryLookup(document);
    assert.deepEqual(calls, []);
    assert.match(recoveryDialog(document).textContent, /原文件、文件头和已同步前缀通过核验/);
    await click('打开早停复核', recoveryDialog(document));
    const [method, params] = calls[0];
    assert.equal(method, 'test.recovered_partial_review_open');
    assert.deepEqual(params, { request_id: recoveredCandidate.request_id, analysis_id: params.analysis_id });
    await React.act(async () => document.querySelector('.legacy-user-button').click());
    await click('切换用户', document.querySelector('.user-menu-panel'));
    const release = ['test.import_audio_release', { source_token: params.analysis_id, request_id: recoveredCandidate.request_id }];
    assert.deepEqual(calls.at(-1), release);
    await loginDesktop(document, window, 'later-login', '操作员');
    await React.act(async () => delayed());
    assert.deepEqual(calls.at(-1), release);
    assert.equal(document.querySelector('[data-testid="recovered-review-status"]'), null);
    assert.equal(recoveryToolbarButton(document), undefined);
    assert.equal(calls.filter(([operation]) => operation === 'test.import_audio_status').length, 0);
  });
});

test('playback buttons follow the capability and preserve exact record IDs', async () => {
  let requests = 0;
  const backend = playbackUiBackend(async () => { requests += 1; throw new Error('must not call'); }, false);
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await openRecordsAfterLogin(document, window);
    const buttons = [...document.querySelectorAll('.record-play-button')];
    assert.equal(buttons.length, 2);
    assert.ok(buttons.every(button => button.disabled));
    assert.deepEqual(buttons.map(button => button.getAttribute('aria-label')), ['播放录音 9007199254740993', '播放录音 second']);
    assert.equal(requests, 0);
  });
});

test('playback reconciles an early event and waits for terminal stop confirmation', async () => {
  const calls = [];
  let startReply, stopReply;
  const backend = playbackUiBackend((method, params) => {
    calls.push([method, params]);
    if (method === 'records.play') return new Promise(resolve => { startReply = resolve; });
    if (method === 'records.stop_playback') return new Promise(resolve => { stopReply = resolve; });
    throw new Error(`unexpected method ${method}`);
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await openRecordsAfterLogin(document, window);
    await React.act(async () => { document.querySelector('.record-play-button').click(); });
    assert.deepEqual(calls[0], ['records.play', { audio_data_id: '9007199254740993' }]);
    assert.match(document.querySelector('.playback-notice').textContent, /正在启动播放/);
    assert.ok([...document.querySelectorAll('.record-play-button')].every(button => button.disabled));
    await React.act(async () => {
      backend.emit({ playback_id: 'p1', audio_data_id: '9007199254740993', phase: 'playing' });
      startReply({ ok: true, value: { playback_id: 'p1' } });
    });
    assert.match(document.querySelector('.playback-notice').textContent, /正在播放/);
    const stop = document.querySelector('[aria-label="停止播放 9007199254740993"]');
    assert.equal(stop.disabled, false);
    await React.act(async () => { stop.click(); });
    assert.deepEqual(calls[1], ['records.stop_playback', { playback_id: 'p1' }]);
    await React.act(async () => { stopReply({ ok: true, value: { stopped: true } }); });
    assert.match(document.querySelector('.playback-notice').textContent, /等待设备确认/);
    await React.act(async () => { backend.emit({ playback_id: 'p1', audio_data_id: '9007199254740993', phase: 'stopped' }); });
    assert.match(document.querySelector('.playback-notice').textContent, /已停止播放/);
    assert.equal(document.querySelector('[aria-label="播放录音 9007199254740993"]').disabled, false);
  });
});

test('uncertain playback and stop require status reconciliation before another start', async () => {
  const calls = [];
  let statusCalls = 0;
  const backend = playbackUiBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'records.play') return { ok: false, error: { code: 'TIMEOUT', message: '超时', requestMayHaveBeenSent: true } };
    if (method === 'records.stop_playback') return { ok: false, error: { code: 'TIMEOUT', message: '停止超时', requestMayHaveBeenSent: true } };
    if (method === 'records.playback_status') {
      statusCalls += 1;
      return statusCalls === 1
        ? { ok: true, value: { playback_id: 'p2', audio_data_id: '9007199254740993', phase: 'playing' } }
        : { ok: true, value: { playback_id: null, phase: 'idle' } };
    }
    throw new Error(method);
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await openRecordsAfterLogin(document, window);
    await React.act(async () => { document.querySelector('.record-play-button').click(); });
    assert.match(document.querySelector('.playback-notice').textContent, /播放请求结果未确认/);
    assert.ok([...document.querySelectorAll('.record-play-button')].every(button => button.disabled));
    const query = () => [...document.querySelectorAll('.playback-notice button')].find(button => button.textContent === '查询播放状态');
    await React.act(async () => { query().click(); });
    assert.match(document.querySelector('.playback-notice').textContent, /正在播放/);
    await React.act(async () => { document.querySelector('[aria-label="停止播放 9007199254740993"]').click(); });
    assert.match(document.querySelector('.playback-notice').textContent, /停止结果未确认/);
    await React.act(async () => { query().click(); });
    assert.match(document.querySelector('.playback-notice').textContent, /当前没有播放；此前播放结果未确认/);
    assert.equal(document.querySelector('[aria-label="播放录音 9007199254740993"]').disabled, false);
    assert.equal(calls.filter(([method]) => method === 'records.play').length, 1);
  });
});

test('a definitive playback rejection is visible and does not masquerade as a timeout', async () => {
  const backend = playbackUiBackend(async method => {
    assert.equal(method, 'records.play');
    return { ok: false, error: { code: 'PLAYBACK_BUSY', message: '请先停止当前播放', requestMayHaveBeenSent: false } };
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await openRecordsAfterLogin(document, window);
    await React.act(async () => { document.querySelector('.record-play-button').click(); });
    assert.match(document.querySelector('.playback-notice').textContent, /播放失败.*请先停止当前播放/);
    assert.doesNotMatch(document.querySelector('.playback-notice').textContent, /结果未确认/);
    assert.equal(document.querySelector('[aria-label="播放录音 9007199254740993"]').disabled, false);
  });
});

test('playback ignores stale status replies and prior login responses', async () => {
  const starts = [];
  let resolveStatus;
  const backend = playbackUiBackend((method, params) => {
    if (method === 'records.play') return new Promise(resolve => starts.push({ resolve, params }));
    if (method === 'records.playback_status') return new Promise(resolve => { resolveStatus = resolve; });
    throw new Error(method);
  });
  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await openRecordsAfterLogin(document, window, 'first');
    await React.act(async () => { document.querySelector('.record-play-button').click(); });
    await React.act(async () => { document.querySelector('.legacy-user-button').click(); });
    await React.act(async () => { [...document.querySelectorAll('.user-menu-panel button')].find(button => button.textContent === '切换用户').click(); });
    await openRecordsAfterLogin(document, window, 'second');
    await React.act(async () => { document.querySelector('.record-play-button').click(); });
    assert.equal(starts.length, 2);
    await React.act(async () => {
      backend.emit({ playback_id: 'old', audio_data_id: '9007199254740993', phase: 'failed', message: '旧会话' });
      starts[0].resolve({ ok: true, value: { playback_id: 'old' } });
      starts[1].resolve({ ok: true, value: { playback_id: 'new' } });
    });
    assert.doesNotMatch(document.body.textContent, /旧会话/);
    assert.equal(document.querySelector('[aria-label="停止播放 9007199254740993"]').textContent, '停止');
    await React.act(async () => { backend.emit({ playback_id: 'new', audio_data_id: '9007199254740993', phase: 'playing' }); });
    await React.act(async () => { document.querySelector('.playback-notice button').click(); });
    await React.act(async () => {
      backend.emit({ playback_id: 'new', audio_data_id: '9007199254740993', phase: 'completed' });
      resolveStatus({ ok: true, value: { playback_id: 'new', audio_data_id: '9007199254740993', phase: 'playing' } });
    });
    assert.match(document.querySelector('.playback-notice').textContent, /播放已结束/);
    assert.doesNotMatch(document.querySelector('.playback-notice').textContent, /正在播放/);
  });
});

const pairedMetricsLimits = [
  { freq: 100, lower: -12, upper: 18 }, { freq: 200, lower: -11, upper: 17 },
  { freq: 200, lower: -10, upper: 16 }, { freq: 400, lower: -8, upper: 15 },
];

function metricChannel(channel_index, fields = {}) {
  return {
    channel_index, recording: channel_index === 0, revision: `metric-channel-${channel_index}`,
    settings: {
      spl_weighting: 'A', spl_time_constant: 0.125, spl_lower_enabled: false, spl_lower_limit: 40,
      spl_upper_enabled: false, spl_upper_limit: 85, spl_average_lower_enabled: false, spl_average_lower_limit: 40,
      spl_average_upper_enabled: false, spl_average_upper_limit: 85, fft_nfft: 4_096, fft_weighting: 'Z',
      fft_x_axis_scale: 'linear', fft_band_limits: pairedMetricsLimits, oct_weighting: 'A', oct_band_limits: [],
    },
    fft_golden_mode: 'delta', oct_golden_mode: 'off', has_golden_sample: false, ...fields,
  };
}

function metricsPage(recording = { phase: 'idle' }, role = '工程师', factoryLocked = false) {
  return React.createElement(pages.ConfigsPage, { role, factoryLocked, status: { recording, capabilities: { config_channel_metrics_edit: true } } });
}

function metricsFixture(operations) {
  const config = { config_id: 7, config_name: '生产配置' };
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    if (method === 'config.get') {
      assert.deepEqual(params, { config_id: '7' });
      return { config, channels: [], ai_binding: null };
    }
    throw new Error(`unexpected method ${method}`);
  };
  backend.invokeChannelMetrics = operations;
  return backend;
}

function metricsField(dialog, label) {
  return [...dialog.querySelectorAll('select[aria-label], input[aria-label]')].find(field => field.getAttribute('aria-label') === label)
    ?? inputControl(dialog, label);
}

async function setMetricsField(dialog, window, label, value) {
  const field = metricsField(dialog, label);
  await React.act(async () => {
    if (field.tagName === 'SELECT') {
      field.value = value;
      field.dispatchEvent(new window.Event('change', { bubbles: true }));
    } else {
      const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
      setter.call(field, value);
      field.dispatchEvent(new window.Event('input', { bubbles: true }));
    }
  });
}

test('channel metrics edits only requested scalar fields and keeps the previous physical channel and legacy curves intact', async () => {
  const channels = [metricChannel(5), metricChannel(0)];
  const writes = [];
  const backend = metricsFixture(async (method, params) => {
    if (method === 'config.channel_metrics_status') {
      assert.deepEqual(params, { config_id: '7' });
      return { ok: true, value: { config_id: '7', channels } };
    }
    assert.equal(method, 'config.update_channel_metrics');
    writes.push(params);
    const original = channels[0];
    return { ok: true, value: { config_id: '7', changed: true, channel: {
      ...original, revision: 'saved-channel-5', settings: { ...original.settings, ...params.settings },
    } } };
  });
  await withMountedPage(metricsPage(), backend, async (document, window, root) => {
    await React.act(async () => { goldenButton(document, '声学参数').click(); });
    const dialog = document.querySelector('.channel-metrics-modal');
    assert.equal(dialog.querySelector('h2').textContent, '声学参数');
    assert.equal(metricsField(dialog, '物理通道').value, '0');
    await setMetricsField(dialog, window, '物理通道', '5');
    assert.match(dialog.textContent, /此通道当前未参与录音/);
    assert.match(dialog.textContent, /限值以黄金样本为参考。绑定匹配样本后可进行判定/);
    assert.equal(metricsField(dialog, 'FFT 曲线 1 频点 2 频率').value, '200');
    assert.equal(metricsField(dialog, 'FFT 曲线 1 频点 3 限值').value, '-10');
    assert.equal(metricsField(dialog, 'FFT 曲线 2 频点 3 限值').value, '16');

    await setMetricsField(dialog, window, 'Leq 上限（dB SPL）', '90.5');
    await React.act(async () => { metricsField(dialog, '启用 Leq 上限').click(); });
    await setMetricsField(dialog, window, 'SPL 计权', 'C');
    await setMetricsField(dialog, window, 'FFT 横轴', 'log');
    assert.equal(metricsField(dialog, '物理通道').disabled, true);
    assert.equal(metricsField(dialog, '启用 SPL 上限').checked, false);
    await React.act(async () => { root.render(metricsPage({ phase: 'recording', resources_busy: true })); });
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    assert.equal(metricsField(dialog, 'FFT 横轴').matches(':disabled'), true);
    assert.equal(writes.length, 0);
    await React.act(async () => { root.render(metricsPage()); });
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.deepEqual(writes, [{ config_id: '7', channel_index: 5, revision: 'metric-channel-5', settings: {
      spl_weighting: 'C', spl_average_upper_enabled: true, spl_average_upper_limit: 90.5, fft_x_axis_scale: 'log',
    } }]);
    assert.equal(document.querySelector('[role=dialog]'), null);
    assert.match(document.body.textContent, /声学参数已保存/);
  });
});

test('loudness bounds use selected units and only save affected values on the chosen physical lane', async () => {
  const original = metricChannel(5);
  const fields = { loudness_unit: 'sone', loudness_lower_enabled: false, loudness_lower_limit: 0,
    loudness_upper_enabled: true, loudness_upper_limit: 999999, loudness_average_lower_enabled: false,
    loudness_average_lower_limit: -1, loudness_average_upper_enabled: false, loudness_average_upper_limit: 60 };
  original.settings = { ...original.settings, ...fields };
  const writes = [];
  const backend = metricsFixture(async (method, params) => {
    if (method === 'config.channel_metrics_status') return { ok: true, value: { config_id: '7', channels: [original, metricChannel(0)] } };
    assert.equal(method, 'config.update_channel_metrics');
    writes.push(params);
    return { ok: true, value: { config_id: '7', changed: true, channel: {
      ...original, revision: 'saved-loudness-5', settings: { ...original.settings, ...params.settings },
    } } };
  });
  await withMountedPage(metricsPage(), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '声学参数').click(); });
    const dialog = document.querySelector('.channel-metrics-modal');
    const save = goldenButton(dialog, '保存');
    await setMetricsField(dialog, window, '物理通道', '5');
    assert.equal(metricsField(dialog, '响度 上限（sone）').value, '999999');
    await setMetricsField(dialog, window, '响度单位', 'phon');
    assert.equal(metricsField(dialog, '响度 上限（phon）').value, '999999');
    assert.equal(save.disabled, true);
    assert.match(dialog.textContent, /phon 限值超出可换算范围/);
    await setMetricsField(dialog, window, '响度 上限（phon）', '80');
    await setMetricsField(dialog, window, '平均响度 上限（phon）', '-1');
    assert.equal(save.disabled, true);
    await setMetricsField(dialog, window, '平均响度 上限（phon）', '64.5');
    await React.act(async () => metricsField(dialog, '启用 响度 下限').click());
    await setMetricsField(dialog, window, '响度 下限（phon）', '80');
    assert.equal(save.disabled, true);
    assert.match(dialog.textContent, /响度 下限须小于上限/);
    await setMetricsField(dialog, window, '响度 下限（phon）', '0');
    await React.act(async () => metricsField(dialog, '启用 平均响度 上限').click());
    assert.equal(save.disabled, false);
    await React.act(async () => save.click());
    assert.deepEqual(writes, [{ config_id: '7', channel_index: 5, revision: 'metric-channel-5', settings: {
      loudness_unit: 'phon', loudness_lower_enabled: true, loudness_upper_limit: 80,
      loudness_average_upper_limit: 64.5, loudness_average_upper_enabled: true,
    } }]);
    assert.equal(document.querySelector('.channel-metrics-modal'), null);
  });
});

test('STFT editor validates enabled fixed bounds and patches only edited values', async () => {
  const channel = metricChannel(0);
  channel.settings = { ...channel.settings, stft_nfft: 1024, stft_overlap: 0.5,
    stft_color_scale_enabled: false, stft_color_scale_min_db: -120, stft_color_scale_max_db: 0,
    stft_score_enabled: true, stft_score_summary_mode: 'min', stft_score_percentile: null,
    stft_score_loudness_reference_sone: 10, stft_score_modulation_reference: null };
  const writes = [];
  const backend = metricsFixture(async (method, params) => {
    if (method === 'config.channel_metrics_status') return goldenSuccess({ config_id: '7', channels: [channel] });
    assert.equal(method, 'config.update_channel_metrics');
    writes.push(params);
    return goldenSuccess({ config_id: '7', changed: true, channel: {
      ...channel, revision: 'saved-stft-settings', settings: { ...channel.settings, ...params.settings },
    } });
  });
  await withMountedPage(metricsPage(), backend, async (document, window) => {
    await React.act(async () => goldenButton(document, '声学参数').click());
    const dialog = document.querySelector('.channel-metrics-modal');
    const save = goldenButton(dialog, '保存');
    const type = (label, value) => setMetricsField(dialog, window, label, value);
    assert.equal(metricsField(dialog, 'STFT 窗长（win_length）').value, '1024');
    assert.equal(dialog.querySelector('[name^="stft_score_"]'), null);
    assert.doesNotMatch(dialog.textContent, /STFT 评分/);
    await type('STFT 窗长（win_length）', '4096');
    await type('STFT 步长（hop）', '4097');
    assert.equal(save.disabled, true);
    assert.match(dialog.textContent, /STFT 步长须为 64–4096 之间的整数/);
    await type('STFT 步长（hop）', '1024');
    await type('STFT 色阶上限（dB）', '-140');
    assert.equal(save.disabled, false);
    await React.act(async () => dialog.querySelector('[name="stft_color_scale_enabled"]').click());
    assert.equal(save.disabled, true);
    assert.match(dialog.textContent, /下限小于上限/);
    await type('STFT 色阶上限（dB）', '-2');
    assert.equal(save.disabled, false);
    await React.act(async () => save.click());
    assert.deepEqual(writes, [{ config_id: '7', channel_index: 0, revision: 'metric-channel-0', settings: {
      stft_win_length: 4096, stft_hop: 1024, stft_color_scale_enabled: true, stft_color_scale_max_db: -2,
    } }]);
  });
});

test('channel metrics can insert and delete points and save multiple FFT and octave curves with ordered vertical steps', async () => {
  const writes = [];
  const channel = metricChannel(0);
  const backend = metricsFixture(async (method, params) => {
    if (method === 'config.channel_metrics_status') return { ok: true, value: { config_id: '7', channels: [channel] } };
    assert.equal(method, 'config.update_channel_metrics');
    writes.push(params);
    return { ok: true, value: { config_id: '7', changed: true, channel: {
      ...channel, revision: 'saved-curves', settings: { ...channel.settings, ...params.settings },
    } } };
  });
  await withMountedPage(metricsPage(), backend, async (document, window) => {
    await React.act(async () => { goldenButton(document, '声学参数').click(); });
    const dialog = document.querySelector('.channel-metrics-modal');
    const point = async (label, freq, limit) => {
      await setMetricsField(dialog, window, `${label} 频率`, freq);
      await setMetricsField(dialog, window, `${label} 限值`, limit);
    };
    const control = label => dialog.querySelector(`button[aria-label="${label}"]`);
    await React.act(async () => { control('FFT 曲线 1 频点 3 上方插入').click(); });
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    assert.match(dialog.textContent, /至少两个不同的正频率/);
    await point('FFT 曲线 1 频点 3', '200', '-10.5');
    await React.act(async () => { control('FFT 曲线 1 添加频点').click(); });
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { control('删除 FFT 曲线 1 频点 6').click(); });
    assert.equal(metricsField(dialog, 'FFT 曲线 1 频点 4 限值').value, '-10');

    await React.act(async () => { goldenButton(dialog, '添加 FFT 上限曲线').click(); });
    await point('FFT 曲线 3 频点 1', '600', '28');
    await point('FFT 曲线 3 频点 2', '800', '28');
    await React.act(async () => { goldenButton(dialog, '添加 倍频程 下限曲线').click(); });
    await point('倍频程 曲线 1 频点 1', '250', '16');
    await point('倍频程 曲线 1 频点 2', '250', '16');
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await point('倍频程 曲线 1 频点 2', '500', '17');
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.deepEqual(writes, [{ config_id: '7', channel_index: 0, revision: 'metric-channel-0', settings: {
      fft_band_limits: [
        { kind: 'lower', points: [
          { freq: 100, limit: -12 }, { freq: 200, limit: -11 }, { freq: 200, limit: -10.5 },
          { freq: 200, limit: -10 }, { freq: 400, limit: -8 },
        ] },
        { kind: 'upper', points: pairedMetricsLimits.map(({ freq, upper }) => ({ freq, limit: upper })) },
        { kind: 'upper', points: [{ freq: 600, limit: 28 }, { freq: 800, limit: 28 }] },
      ],
      oct_band_limits: [{ kind: 'lower', points: [{ freq: 250, limit: 16 }, { freq: 500, limit: 17 }] }],
    } }]);
    assert.equal(document.querySelector('[role=dialog]'), null);
  });
});

const dashboardConfigId = '9007199254740993';

function dashboardConfigPage(factoryLocked = false, role = '工程师') {
  return React.createElement(pages.ConfigsPage, {
    role, factoryLocked, status: { recording: { phase: 'idle' }, capabilities: { config_dashboard_layout_edit: true } },
  });
}

function dashboardConfigBackend(request) {
  const config = { config_id: 9007199254740992, config_id_exact: dashboardConfigId, config_name: '结果布局验收' };
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: [config], total: 1, page: 1, page_size: 50 };
    assert.equal(method, 'config.get');
    assert.deepEqual(params, { config_id: dashboardConfigId });
    return { config, channels: [], ai_binding: null };
  };
  backend.invokeDashboardLayout = request;
  return backend;
}

function dashboardStatus(layout, revision, usesDefault = false) {
  return { config_id: dashboardConfigId, revision, layout, selected_channels: [5, 0], vibration_channel: 5, uses_default: usesDefault };
}

test('dashboard layout editor checks spans, preserves pointer grab offset and saves exact panel order and channel', async () => {
  const calls = [];
  const initial = {
    version: 1, rows: 2, columns: 3, panels: [
      { id: 'summary', type: 'result_summary', channel: 'none', row: 0, column: 0, row_span: 1, column_span: 1 },
      { id: 'wide-spectrum', type: 'spectrum', channel: 'primary_acoustic', row: 1, column: 0, row_span: 1, column_span: 2 },
    ],
  };
  const backend = dashboardConfigBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.dashboard_layout_status') return goldenSuccess(dashboardStatus(initial, 'layout-1'));
    assert.equal(method, 'config.update_dashboard_layout');
    return goldenSuccess({ ...dashboardStatus(params.layout, 'layout-2'), changed: true });
  });
  await withMountedPage(dashboardConfigPage(false, '操作员'), backend, async (document, window, root) => {
    const open = () => document.querySelector('[data-testid="dashboard-layout-open"]');
    assert.equal(open().disabled, true);
    await React.act(async () => root.render(dashboardConfigPage(true)));
    assert.equal(open().disabled, true);
    await React.act(async () => root.render(dashboardConfigPage()));
    await React.act(async () => open().click());
    assert.deepEqual(calls, [['config.dashboard_layout_status', { config_id: dashboardConfigId }]]);
    const dialog = document.querySelector('[data-testid="dashboard-layout-dialog"]');
    const field = name => dialog.querySelector('[name="' + name + '"]');
    const card = id => dialog.querySelector('[data-panel-id="' + id + '"]');
    const change = (name, value) => changeImportedField(window, field(name), value);
    const click = name => React.act(async () => audioImportButton(dialog, name).click());
    const grid = dialog.querySelector('[data-testid="dashboard-layout-preview"]');
    const box = () => ({ left: 0, top: 0, right: 300, bottom: 96, width: 300, height: 96 });
    grid.getBoundingClientRect = box;
    grid.parentElement.getBoundingClientRect = box;
    const pointer = (type, x, y) => {
      const event = new window.MouseEvent(type, { bubbles: true, button: 0, clientX: x, clientY: y });
      Object.defineProperty(event, 'pointerId', { value: 9 });
      card('wide-spectrum').dispatchEvent(event);
    };
    await React.act(async () => { pointer('pointerdown', 150, 70); pointer('pointerup', 160, 70); });
    assert.equal(card('wide-spectrum').style.gridColumn, '1 / span 2');
    assert.equal(field('panel_id').value, 'wide-spectrum');
    assert.equal(audioImportButton(dialog, '保存布局').disabled, true);

    await change('layout_columns', '1');
    assert.equal(field('layout_columns').value, '3');
    assert.match(dialog.textContent, /移入保留的列/);
    await click('添加行');
    await change('panel_row', '1');
    await click('应用位置');
    assert.match(dialog.textContent, /重叠/);
    assert.equal(card('wide-spectrum').style.gridRow, '2 / span 1');
    await change('panel_row', '2');
    await change('panel_column', '2');
    await change('row_span', '2');
    assert.equal(audioImportButton(dialog, '保存布局').disabled, true);
    await click('应用位置');
    assert.equal(card('wide-spectrum').style.gridRow, '2 / span 2');
    assert.equal(card('wide-spectrum').style.gridColumn, '2 / span 2');
    await change('panel_channel', 'selected_2');
    assert.equal(card('wide-spectrum').querySelector('small').textContent, '第 2 路 · CH1（声学）');
    assert.equal(card('wide-spectrum').title, '第 2 选中通道 · CH1（声学）');
    await change('delete_row', '2');
    await click('删除行');
    assert.match(dialog.textContent, /占用该行的面板/);
    await change('panel_type', 'spl');
    await click('添加面板');
    await click('上移顺序');
    await change('panel_id', 'summary');
    assert.equal(audioImportButton(dialog, '移除面板').disabled, true);
    assert.equal(calls.length, 1);
    await React.act(async () => root.render(dashboardConfigPage(true)));
    assert.equal(audioImportButton(dialog, '保存布局').disabled, true);
    await React.act(async () => root.render(dashboardConfigPage()));
    await click('保存布局');
    assert.deepEqual(calls[1], ['config.update_dashboard_layout', {
      config_id: dashboardConfigId, revision: 'layout-1', layout: {
        version: 1, rows: 3, columns: 3, panels: [
          initial.panels[0],
          { id: 'spl', type: 'spl', channel: 'primary_acoustic', row: 0, column: 1, row_span: 1, column_span: 1 },
          { ...initial.panels[1], column: 1, row_span: 2, channel: 'selected_2' },
        ],
      },
    }]);
    assert.match(document.body.textContent, /结果展示布局已保存/);
  });
});

test('dashboard layout save uses explicit readback for stale or lost receipts without replaying a write', async () => {
  const { defaultDashboardLayout } = await server.ssrLoadModule('/src/dashboardLayout.ts');
  const calls = [];
  let stored = dashboardStatus(defaultDashboardLayout, 'layout-1', true);
  let writes = 0;
  const backend = dashboardConfigBackend(async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.dashboard_layout_status') return goldenSuccess(stored);
    assert.equal(method, 'config.update_dashboard_layout');
    if (++writes === 1) {
      stored = { ...stored, revision: 'layout-2' };
      return { ok: false, error: { code: 'STALE_CONFIG', message: '已有其他修改', requestMayHaveBeenSent: false } };
    }
    stored = dashboardStatus(params.layout, 'layout-3');
    return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '保存回执超时', requestMayHaveBeenSent: true } };
  });
  await withMountedPage(dashboardConfigPage(), backend, async document => {
    await React.act(async () => document.querySelector('[data-testid="dashboard-layout-open"]').click());
    const dialog = document.querySelector('[data-testid="dashboard-layout-dialog"]');
    const click = name => React.act(async () => audioImportButton(dialog, name).click());
    const save = () => audioImportButton(dialog, '保存布局');
    assert.match(dialog.textContent, /当前使用默认布局/);
    await click('保存布局');
    assert.equal(save().disabled, true);
    assert.match(dialog.textContent, /布局或通道设置已变化/);
    await click('重新读取布局');
    await click('添加行');
    await click('保存布局');
    assert.equal(save().disabled, true);
    assert.match(dialog.textContent, /保存结果待核对/);
    assert.deepEqual(calls.map(([method]) => method), [
      'config.dashboard_layout_status', 'config.update_dashboard_layout', 'config.dashboard_layout_status', 'config.update_dashboard_layout',
    ]);
    await click('核对已保存布局');
    assert.deepEqual(calls.at(-1), ['config.dashboard_layout_status', { config_id: dashboardConfigId }]);
    assert.equal(save().disabled, true);
    assert.match(dialog.textContent, /以下为当前已保存的结果展示布局.*3 行/);
    await click('完成');
    assert.equal(writes, 2);
    assert.match(document.body.textContent, /结果展示布局已核对/);
  });
});

test('channel metrics keeps stale writes separate from uncertain commits and never replays an uncertain save', async () => {
  let reads = 0;
  const writes = [];
  const original = metricChannel(0);
  const backend = metricsFixture(async (method, params) => {
    if (method === 'config.channel_metrics_status') {
      reads += 1;
      return { ok: true, value: { config_id: '7', channels: [{ ...original, revision: `revision-${reads}`, settings: {
        ...original.settings, spl_time_constant: reads === 3 ? 0.65 : reads === 2 ? 0.25 : 0.125,
      } }] } };
    }
    assert.equal(method, 'config.update_channel_metrics');
    writes.push(params);
    if (writes.length === 1) return { ok: false, error: { code: 'STALE_CONFIG', message: '配置已更新。', requestMayHaveBeenSent: false } };
    return { ok: false, error: { code: 'COMMIT_UNCERTAIN', message: '结果未确认。', requestMayHaveBeenSent: true } };
  });
  const locked = () => metricsPage(undefined, '工程师', true);
  await withMountedPage(locked(), backend, async (document, window, root) => {
    assert.equal(goldenButton(document, '声学参数').disabled, true);
    assert.equal(reads, 0);
    await React.act(async () => root.render(metricsPage()));
    await React.act(async () => { goldenButton(document, '声学参数').click(); });
    const dialog = document.querySelector('.channel-metrics-modal');
    await setMetricsField(dialog, window, 'SPL 时间常数（秒）', '0.4');
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.match(dialog.textContent, /重新读取后请核对并重新修改/);
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    await React.act(async () => { goldenButton(dialog, '重新读取声学参数').click(); });
    assert.equal(metricsField(dialog, 'SPL 时间常数（秒）').value, '0.25');
    await setMetricsField(dialog, window, 'SPL 时间常数（秒）', '0.65');
    await React.act(async () => { goldenButton(dialog, '保存').click(); });
    assert.match(dialog.textContent, /保存结果未确认/);
    const beforeLock = reads;
    await React.act(async () => root.render(locked()));
    assert.equal(goldenButton(dialog, '核对已保存设置').disabled, true);
    await React.act(async () => { goldenButton(dialog, '核对已保存设置').click(); });
    assert.equal(reads, beforeLock);
    await React.act(async () => root.render(metricsPage()));
    assert.equal(reads, beforeLock);
    assert.match(dialog.textContent, /保存结果未确认/);
    await React.act(async () => { goldenButton(dialog, '核对已保存设置').click(); });
    assert.match(dialog.textContent, /当前已保存的声学参数/);
    assert.equal(metricsField(dialog, 'SPL 时间常数（秒）').value, '0.65');
    assert.equal(goldenButton(dialog, '保存').disabled, true);
    assert.deepEqual(writes, [
      { config_id: '7', channel_index: 0, revision: 'revision-1', settings: { spl_time_constant: 0.4 } },
      { config_id: '7', channel_index: 0, revision: 'revision-2', settings: { spl_time_constant: 0.65 } },
    ]);
    await React.act(async () => { goldenButton(dialog, '关闭并刷新').click(); });
    assert.match(document.body.textContent, /核对已保存的设置/);
    assert.equal(document.querySelector('[role=dialog]'), null);
  });
});

test('develop dashboard layout v2 editor supports multi-row multi-channel layouts without summary panel', async () => {
  const { defaultDevelopDashboardLayout } = await server.ssrLoadModule('/src/dashboardLayout.ts');
  const calls = [];
  const developStatus = {
    database: { schema: 'develop' },
    recording: { phase: 'idle' },
    capabilities: { config_dashboard_layout_edit: true },
  };
  const developConfig = {
    config_id: 9007199254740992, config_id_exact: dashboardConfigId, config_name: '结果布局验收',
    record_duration: 5, analysis_duration: 2, analysis_window_offset_ms: 0,
    allow_incomplete_recording_analysis: 0, updated_time: '2026-11-21 15:00:00',
  };
  const backend = async (method, params) => {
    if (method === 'config.list') return { configs: [developConfig], total: 1, page: 1, page_size: 50 };
    assert.equal(method, 'config.get');
    assert.deepEqual(params, { config_id: dashboardConfigId });
    return { config: developConfig, channels: [], ai_binding: null };
  };
  backend.invokeDashboardLayout = async (method, params) => {
    calls.push([method, params]);
    if (method === 'config.dashboard_layout_status') {
      return goldenSuccess(dashboardStatus(defaultDevelopDashboardLayout, 'dev-layout-1', false));
    }
    assert.equal(method, 'config.update_dashboard_layout');
    return goldenSuccess({ ...dashboardStatus(params.layout, 'dev-layout-2', false), changed: true });
  };
  const developPage = () => React.createElement(pages.ConfigsPage, { role: '工程师', status: developStatus });
  await withMountedPage(developPage(), backend, async (document, window) => {
    await React.act(async () => document.querySelector('[data-testid="dashboard-layout-open"]').click());
    const dialog = document.querySelector('[data-testid="dashboard-layout-dialog"]');
    assert.ok(dialog, 'develop layout dialog should open');
    const field = name => dialog.querySelector('[name="' + name + '"]');
    const click = name => React.act(async () => audioImportButton(dialog, name).click());
    const change = (name, value) => changeImportedField(window, field(name), value);

    // Clear existing default panels and arrange 2 columns x 3 rows:
    // Row 0: Ch1 STFT + Ch2 STFT; Row 1: Ch1 SPL + Ch2 Loudness; Row 2: Ch1 Octave + Ch2 Octave
    for (const id of ['stft_acoustic', 'spectrum_acoustic', 'octave_acoustic', 'vibration_frequency', 'vibration_pulse']) {
      await change('panel_id', id);
      await click('移除面板');
    }
    assert.equal(dialog.querySelectorAll('[data-testid="dashboard-layout-panel"]').length, 0);
    await change('layout_columns', '2');
    await click('添加行');

    const desired = [
      ['stft', 'selected_1'], ['stft', 'selected_2'],
      ['spl', 'selected_1'], ['loudness', 'selected_2'],
      ['octave', 'selected_1'], ['octave', 'selected_2'],
    ];
    for (const [type, channel] of desired) {
      await change('panel_type', type);
      await click('添加面板');
      await change('panel_channel', channel);
    }
    assert.equal(dialog.querySelectorAll('[data-testid="dashboard-layout-panel"]').length, 6);
    await click('保存布局');
    assert.equal(calls.length, 2);
    assert.equal(calls[1][0], 'config.update_dashboard_layout');
    assert.equal(calls[1][1].layout.version, 2);
    assert.deepEqual(calls[1][1].layout.panels.map(panel => [panel.type, panel.channel, panel.row, panel.column]), [
      ['stft', 'selected_1', 0, 0], ['stft', 'selected_2', 0, 1],
      ['spl', 'selected_1', 1, 0], ['loudness', 'selected_2', 1, 1],
      ['octave', 'selected_1', 2, 0], ['octave', 'selected_2', 2, 1],
    ]);
    assert.match(document.body.textContent, /结果展示布局已保存/);
  });
});

test('develop configuration opens sub-dialogs directly without false unsaved prompts and selects per-channel metrics', async () => {
  const { defaultDevelopDashboardLayout } = await server.ssrLoadModule('/src/dashboardLayout.ts');
  const fixture = developConfigEditorFixture(async () => ({ ok: true, value: { config_id_exact: '1', changed: false, warnings: [] } }));
  const { id, config, backend, leaveGuard } = fixture;
  config.selected_channels = '[0,2]';
  backend.invokeAiBinding = async (method, params) => {
    assert.equal(method, 'config.ai_status');
    return {
      ok: true,
      value: {
        config_id: id, enabled: false, toolchain_id: null, timeout_ms: null, revision: 'ai-rev-1',
        toolchains: [{ toolchain_id: 't1', display_name: 'Model A', version: '1.0', enabled: true, default_timeout_ms: 5000 }],
      },
    };
  };
  backend.invokeChannelMetrics = async (method, params) => {
    assert.equal(method, 'config.channel_metrics_status');
    assert.equal(params.config_id, id);
    return { ok: true, value: { config_id: id, channels: [metricChannel(0), metricChannel(2)] } };
  };
  backend.invokeDashboardLayout = async method => {
    assert.equal(method, 'config.dashboard_layout_status');
    return goldenSuccess({ config_id: id, revision: 'l-1', layout: defaultDevelopDashboardLayout, selected_channels: [0, 2], vibration_channel: null, uses_default: false });
  };
  const page = () => React.createElement(pages.ConfigsPage, {
    role: '工程师',
    leaveGuard,
    status: {
      database: { schema: 'develop' },
      recording: { phase: 'idle' },
      capabilities: {
        config_input_edit: true, config_plc_edit: true, config_ai_edit: true,
        config_channel_metrics_edit: true, config_dashboard_layout_edit: true,
      },
    },
  });
  await withMountedPage(page(), backend, async (document, window) => {
    const root = document.querySelector('.develop-config-editor');
    const nameField = inputControl(root, '配置名称');
    await React.act(async () => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(nameField, '仅本地改名未保存');
      nameField.dispatchEvent(new window.Event('input', { bubbles: true }));
    });
    // Opening sub-dialogs must NOT show "配置有未保存的更改".
    await React.act(async () => { document.querySelector('[data-testid="config-ai-open"]').click(); });
    assert.equal(document.querySelector('#config-unsaved-title'), null);
    assert.ok(document.querySelector('[aria-labelledby="config-ai-title"]'));
    await React.act(async () => { goldenButton(document, '取消').click(); });

    // Per-channel metrics quick button opens pre-selected to channel index 2 (输入 3).
    await React.act(async () => { goldenButton(document, 'CH3 声学参数').click(); });
    assert.equal(document.querySelector('#config-unsaved-title'), null);
    const metricsDialog = document.querySelector('.channel-metrics-modal');
    assert.ok(metricsDialog);
    assert.equal(metricsField(metricsDialog, '物理通道').value, '2');
    await React.act(async () => { goldenButton(metricsDialog, '取消').click(); });

    assert.equal(toolbarExport(document).disabled, false, 'closing a sub-dialog restores access to export');

    // Leaving the config via leaveGuard still shows the unsaved changes guard.
    await React.act(async () => { leaveGuard.current(() => {}); });
    assert.ok(document.querySelector('#config-unsaved-title'));
  });
});

test('DevelopRunHistory unfollows during live capture, submits manual judgment, and re-follows on click', async () => {
  const { DevelopRunHistory } = await server.ssrLoadModule('/src/DevelopRunHistory.tsx');
  let entries = [
    {
      run_id: 'run-active',
      config_id: '1',
      config_name: '默认配置',
      sn: 'SN-NEW',
      model: 'M1',
      torque: 9.5,
      torque_source: 'PLC',
      state: 'ACTIVE',
      accepted_at: '2026-11-22 10:00:05 UTC',
      judgment: null,
      judgment_source: 'NONE',
      fault_type: null,
      fault_label: null,
      fault_types: ['异响'],
      manual_judgment_buttons_visible: false,
      manual_judgment_target_available: false,
      causal_revision: '0',
      manual_judgment_revision: null,
      latest_successful_attempt: null,
      ingress_kind: 'CAPTURED',
      trigger_source: 'MANUAL',
      selected_channels: [0, 2],
      audio: null,
      summary_payload: null,
    },
    {
      run_id: 'run-done',
      config_id: '1',
      config_name: '默认配置',
      sn: 'SN-OLD',
      model: 'M1',
      torque: 9.5,
      torque_source: 'PLC',
      state: 'SUCCEEDED',
      accepted_at: '2026-11-22 10:00:00 UTC',
      judgment: 'PASS',
      judgment_source: 'AUTOMATIC',
      fault_type: null,
      fault_label: '良品',
      fault_types: ['异响'],
      manual_judgment_buttons_visible: true,
      manual_judgment_target_available: true,
      causal_revision: '1',
      manual_judgment_revision: null,
      latest_successful_attempt: { attempt_id: 'att-done' },
      ingress_kind: 'CAPTURED',
      trigger_source: 'MANUAL',
      selected_channels: [0, 2],
      audio: { audio_id: 'audio-done', channel_count: 2 },
      summary_payload: null,
    },
  ];
  const calls = [];
  const followChanges = [];
  const backend = async (method, params) => {
    calls.push([method, params]);
    if (method === 'runs.history') {
      return { available: true, reason: null, entries, next_cursor: null };
    }
    if (method === 'runs.manual_judgment_target') {
      const done = entries[1];
      return {
        run_id: done.run_id,
        manual_judgment_allowed: true,
        fault_types: done.fault_types,
        judgment: done.judgment,
        judgment_source: done.judgment_source,
        fault_type: done.fault_type,
        expected: {
          causal_revision: done.causal_revision,
          manual_judgment_revision: done.manual_judgment_revision,
          latest_successful_attempt_id: 'att-done',
        },
      };
    }
    if (method === 'runs.judge_manual') {
      assert.equal(params.run_id, 'run-done');
      assert.equal(params.judgment, 'FAIL');
      assert.equal(params.fault_type, '异响');
      entries = [
        entries[0],
        {
          ...entries[1],
          judgment: 'FAIL',
          judgment_source: 'MANUAL',
          fault_type: '异响',
          fault_label: '异响',
          manual_judgment_revision: '2',
        },
      ];
      return {
        outcome: 'committed',
        run_id: 'run-done',
        causal_revision: '1',
        manual_judgment_revision: '2',
        latest_successful_attempt_id: 'att-done',
        judgment: 'FAIL',
        judgment_source: 'MANUAL',
        fault_type: '异响',
        fault_label: '异响',
        judged_at: '2026-11-22 10:01:00 UTC',
      };
    }
    throw new Error(`unexpected method ${method}`);
  };
  await withMountedPage(
    React.createElement(DevelopRunHistory, {
      configIds: ['1'],
      supported: true,
      available: true,
      manualJudgmentSupported: true,
      liveRunActive: true,
      onFollowLatestChange: enabled => followChanges.push(enabled),
    }),
    backend,
    async document => {
      assert.equal(followChanges.at(-1), true);
      const followButton = () => document.querySelector('button.develop-run-follow');
      assert.equal(followButton().getAttribute('aria-pressed'), 'true');

      await React.act(async () => {
        document.querySelector('button[aria-label="选择运行 run-done"]').click();
      });
      assert.equal(followChanges.at(-1), false);
      assert.equal(followButton().getAttribute('aria-pressed'), 'false');

      const judgeBtn = () => [...document.querySelectorAll('.develop-run-manual-grid button')]
        .find(button => button.textContent.trim() === '异响');
      assert.ok(judgeBtn() && !judgeBtn().disabled);
      await React.act(async () => { judgeBtn().click(); });
      assert.ok(calls.some(([method]) => method === 'runs.judge_manual'));
      assert.match(document.body.textContent, /人工判定已保存/);

      await React.act(async () => { followButton().click(); });
      assert.equal(followChanges.at(-1), true);
      assert.equal(followButton().getAttribute('aria-pressed'), 'true');
    },
  );
});

test('DevelopPlaybackControls defaults to one acoustic channel and preserves manual channel choices', async () => {
  const { DevelopPlaybackControls, useDevelopPlayback } = await server.ssrLoadModule('/src/developPlayback.tsx');
  const startCalls = [];
  const owner = { id: 1 };
  const target = { runId: 'r1', audioId: 'a1', channels: 2, channelIds: [3, 1], defaultChannelId: 1 };
  function Harness({ target }) {
    const controller = useDevelopPlayback(owner, true);
    return React.createElement(DevelopPlaybackControls, { target, controller, available: true, compact: true });
  }
  const backend = async (method, params) => {
    if (method === 'develop.playback_start') {
      startCalls.push(params);
      return { ...params, playback_id: `pb-${startCalls.length}` };
    }
    if (method === 'develop.playback_status') {
      return { ...startCalls.at(-1), phase: 'completed', playback_id: params.playback_id };
    }
    if (method === 'develop.playback_stop') return { stopped: true };
    throw new Error(`unexpected method ${method}`);
  };
  await withMountedPage(React.createElement(Harness, { target }), backend, async (document, window, root) => {
    const select = document.querySelector('select[aria-label="回放声道"]');
    assert.ok(select);
    assert.deepEqual([...select.querySelectorAll('option')].map(opt => [opt.value, opt.textContent]), [
      ['', '全部通道'], ['3', '通道 4'], ['1', '通道 2'],
    ]);
    const play = () => React.act(async () => { goldenButton(document, '播放录音').click(); });
    const choose = value => React.act(async () => {
      select.value = value;
      select.dispatchEvent(new window.Event('change', { bubbles: true }));
    });
    const render = target => React.act(async () => { root.render(React.createElement(Harness, { target })); });

    assert.equal(select.value, '1');
    await play();
    assert.deepEqual(startCalls[0], { run_id: 'r1', audio_id: 'a1', channel_indices: [1] });

    await choose('3');
    await play();
    assert.deepEqual(startCalls[1], { run_id: 'r1', audio_id: 'a1', channel_indices: [3] });

    await choose('');
    await play();
    assert.deepEqual(startCalls[2], { run_id: 'r1', audio_id: 'a1' });
    assert.equal(Object.prototype.hasOwnProperty.call(startCalls[2], 'channel_indices'), false);

    await render({ ...target, runId: 'r2', audioId: 'a2' });
    assert.equal(select.value, '1', 'reset on a different recording with the same default');
    await render({ ...target, runId: 'r2', audioId: 'a2', defaultChannelId: undefined });
    assert.equal(select.value, '3', 'use the first physical channel if no default is supplied');
    await play();
    assert.deepEqual(startCalls[3], { run_id: 'r2', audio_id: 'a2', channel_indices: [3] });

    await render({ runId: 'r3', audioId: 'a3', channels: 1, defaultChannelId: 0 });
    assert.equal(document.querySelector('select[aria-label="回放声道"]'), null);
    await play();
    assert.deepEqual(startCalls[4], { run_id: 'r3', audio_id: 'a3' });
  });
});

test('historical dashboard playback uses frozen captured channels and import mappings', async () => {
  const { parseDevelopHistoricalDashboard } = await server.ssrLoadModule('/src/developHistoricalDashboard.ts');
  const fixture = require('./fixtures/develop-historical-dashboard.json');
  const selection = {
    runId: fixture.run_id, configId: fixture.config_id, causalRevision: fixture.causal_revision,
    manualRevision: fixture.manual_judgment_revision, successfulAttemptId: fixture.latest_successful_attempt_id,
  };
  const captured = { ...fixture,
    frozen_config: { ...fixture.frozen_config, selected_channels: [7, 4] },
    audio: { audio_id: 'recorded-audio', channel_count: 2, container_format: 'WAV_PCM' },
  };
  const playback = data => parseDevelopHistoricalDashboard(data, selection).playback;
  assert.deepEqual(playback(captured).channelIds, [7, 4]);
  assert.equal(playback(captured).defaultChannelId, 4);
  assert.equal(playback({ ...captured, default_playback_channel: 7 }).defaultChannelId, 7);
  assert.equal(playback({ ...captured, default_playback_channel: 0 }).defaultChannelId, 4);
  assert.equal(playback({ ...captured, frozen_config: { ...captured.frozen_config, vibration_view_channel_index: '7' } }).defaultChannelId, 7);

  const imported = { ...captured, ingress_kind: 'IMPORTED' };
  const row = (wav, mode, channel = null) => ({ wav_channel_index: wav, mode, channel_index: channel });
  const withMapping = (assignments, overrides) => ({ ...imported, frozen_channel_mapping: {
    schema: 'audio-import-map/v2', source_channel_count: 2, assignments, ...overrides,
  } });
  const acoustic = row(1, 'config', 4);
  const vibration = row(0, 'config', 7);
  const chart = row(1, 'chart');
  const mapped = playback(withMapping([vibration, acoustic]));
  assert.equal(mapped.channelIds, undefined);
  assert.equal(mapped.defaultChannelId, 1);
  const partial = withMapping([row(0, 'chart'), acoustic]);
  partial.frozen_config = { ...partial.frozen_config, selected_channels: [7, 9, 4] };
  assert.equal(playback(partial).defaultChannelId, 1, 'skip the unmapped acoustic channel and prefer config to chart');
  assert.equal(playback(withMapping([row(0, 'ignore'), chart])).defaultChannelId, 1, 'chart-only fallback');
  assert.equal(playback(withMapping([chart, row(0, 'chart')])).defaultChannelId, 0, 'smallest chart index');
  assert.equal(playback(withMapping([vibration, row(1, 'ignore')])).defaultChannelId, 0, 'no eligible assignment');
  assert.equal(playback(imported).defaultChannelId, 0, 'missing mapping');
  for (const [invalid, reason] of [
    [withMapping([acoustic], { schema: 'audio-import-map/v1' }), 'unsupported schema'],
    [withMapping([acoustic], { source_channel_count: 3 }), 'mismatched source channel count'],
    [withMapping([acoustic], { source_channel_count: '2' }), 'non-numeric source channel count'],
    [withMapping(acoustic), 'assignments are not an array'],
    [withMapping([acoustic, row(2, 'chart')]), 'out-of-range source channel'],
    [withMapping([acoustic, row(1, 'ignore')]), 'duplicate source channel'],
    [withMapping([acoustic, row(0, 'config', 4)]), 'duplicate target channel'],
    [withMapping([acoustic, row(0, 'config', 65536)]), 'out-of-range target channel'],
    [withMapping([acoustic, row(0, 'chart', 7)]), 'chart assignment has a target'],
    [withMapping([acoustic, { wav_channel_index: 0, mode: 'ignore' }]), 'missing channel_index'],
    [withMapping([acoustic, { ...row(0, 'chart'), extra: true }]), 'unknown assignment field'],
  ]) {
    assert.equal(playback(invalid).defaultChannelId, 0, reason);
  }
});

test('default playback skips secondary as well as primary vibration for captured and mapped imports', async () => {
  const { resolveDefaultPlaybackChannel, importedPrimaryAcousticChannel, defaultPlaybackChannelValue } = await server.ssrLoadModule('/src/developPlayback.tsx');
  const selected = [7, 3, 6, 2, 1, 0];
  const roles = [7, 3, 2, 1, 0];
  assert.equal(resolveDefaultPlaybackChannel('CAPTURED', 6, selected, 3, undefined, roles), 6);
  assert.equal(resolveDefaultPlaybackChannel('CAPTURED', 6, selected, 3, 7, roles), 6);
  const mapping = { schema: 'audio-import-map/v2', source_channel_count: 8, assignments: [
    { wav_channel_index: 0, channel_index: 7, mode: 'config' },
    { wav_channel_index: 6, channel_index: 6, mode: 'config' },
    { wav_channel_index: 1, channel_index: null, mode: 'chart' },
  ] };
  assert.equal(importedPrimaryAcousticChannel(mapping, selected, 3, 8, roles), 6);
  const defaultChannelId = resolveDefaultPlaybackChannel('IMPORTED', 8, undefined, null, null);
  assert.equal(defaultChannelId, null, 'no default acoustic WAV column was confirmed by the backend');
  assert.equal(defaultPlaybackChannelValue({ channels: 8, defaultChannelId }), '');
});

test('imported playback honors an in-range default from history and archive', async () => {
  const { resolveDefaultPlaybackChannel } = await server.ssrLoadModule('/src/developPlayback.tsx');
  assert.equal(resolveDefaultPlaybackChannel('IMPORTED', 2, undefined, undefined, 1), 1);
  assert.equal(resolveDefaultPlaybackChannel('IMPORTED', 2, undefined, undefined, 4), 0);
});

test('AiPage uses leaveGuard confirmation for dirty edits instead of locking navigation', async () => {
  const toolchain = {
    toolchain_id: 'tool-1', display_name: '工具一', version: 'v1', entrypoint: 'local-command',
    package_dir: 'C:\\registered\\tool', protocol_version: 1, execution_mode: 'oneshot_process',
    default_timeout_ms: 30000, params_json: '{}', enabled: true, description: '',
  };
  const leaveGuard = { current: null };
  const dialogEvents = [];
  const backend = async method => {
    assert.equal(method, 'ai.list_toolchains');
    return { toolchains: [toolchain], total: 1, page: 1, page_size: 50 };
  };
  backend.invokeAiRegistry = async method => {
    assert.equal(method, 'ai.toolchain_status');
    return goldenSuccess({ toolchain_id: 'tool-1', toolchain, revision: 'rev-1', linked_count: 0 });
  };
  await withMountedPage(
    React.createElement(pages.AiPage, {
      canManage: true,
      canWrite: true,
      leaveGuard,
      onDialogChange: open => dialogEvents.push(open),
    }),
    backend,
    async (document, window) => {
      const nameInput = document.querySelector('[data-testid="ai-toolchain-editor"] [name="display_name"]');
      assert.ok(nameInput);
      await React.act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(nameInput, '已修改名称');
        nameInput.dispatchEvent(new window.Event('input', { bubbles: true }));
      });
      assert.equal(dialogEvents.includes(true), false);

      let proceeded = false;
      await React.act(async () => { leaveGuard.current(() => { proceeded = true; }); });
      assert.equal(proceeded, false);
      assert.ok(document.querySelector('#ai-confirm-title'));
      assert.match(document.querySelector('#ai-confirm-title').textContent, /放弃未保存的修改/);

      const dialog = document.querySelector('[role="dialog"]');
      await React.act(async () => { goldenButton(dialog, '放弃修改').click(); });
      assert.equal(proceeded, true);
    },
  );
});

test('HistoricalAnalysisDashboard renders unified single-row card headings with lane pill and metric pills', async () => {
  const { HistoricalAnalysisDashboard } = await server.ssrLoadModule('/src/AnalysisDashboard.tsx');
  const fixture = require('./fixtures/develop-historical-dashboard.json');
  const selection = {
    runId: fixture.run_id,
    configId: fixture.config_id,
    causalRevision: fixture.causal_revision,
    manualRevision: fixture.manual_judgment_revision,
    successfulAttemptId: fixture.latest_successful_attempt_id,
  };
  const backend = async method => {
    assert.equal(method, 'runs.historical_dashboard');
    return fixture;
  };
  await withMountedPage(
    React.createElement(HistoricalAnalysisDashboard, { selection, available: true }),
    backend,
    async document => {
      const cards = [...document.querySelectorAll('.configured-dashboard-grid .legacy-card')];
      assert.equal(cards.length, fixture.frozen_config.result_dashboard_layout.panels.length);
      let cardsWithMetrics = 0;
      let cardsWithoutMetrics = 0;
      for (const card of cards) {
        const heading = card.querySelector(':scope > .panel-heading.analysis-card-heading');
        assert.ok(heading);
        const group = heading.querySelector(':scope > .analysis-card-title-group');
        assert.ok(group);
        assert.ok(group.querySelector(':scope > h2'));
        const lane = group.querySelector(':scope > span.dashboard-lane');
        if (card.dataset.dashboardType === 'result_summary') {
          assert.equal(lane, null);
        } else {
          assert.ok(lane);
        }
        assert.equal(card.querySelectorAll('p.dashboard-lane').length, 0);
        const pills = heading.querySelector(':scope > .chart-metric-pills');
        if (pills) {
          assert.ok(pills.querySelectorAll('.chart-metric-pill').length > 0);
          cardsWithMetrics += 1;
        } else {
          cardsWithoutMetrics += 1;
        }
      }
      assert.ok(cardsWithMetrics > 0);
      assert.ok(cardsWithoutMetrics > 0);
    },
  );
});

test('HistoricalAnalysisDashboard keeps previous grid mounted with floating notice during loading and error', async () => {
  const { HistoricalAnalysisDashboard } = await server.ssrLoadModule('/src/AnalysisDashboard.tsx');
  const fixture = require('./fixtures/develop-historical-dashboard.json');
  const firstSelection = {
    runId: fixture.run_id,
    configId: fixture.config_id,
    causalRevision: fixture.causal_revision,
    manualRevision: fixture.manual_judgment_revision,
    successfulAttemptId: fixture.latest_successful_attempt_id,
  };
  const secondRunId = '00000000-0000-4000-8000-000000009999';
  const secondSelection = { ...firstSelection, runId: secondRunId };
  let rejectSecond = null;
  let calls = 0;
  const backend = (method, params) => {
    assert.equal(method, 'runs.historical_dashboard');
    calls += 1;
    if (params.run_id === fixture.run_id) return Promise.resolve(fixture);
    assert.equal(params.run_id, secondRunId);
    return new Promise((_, reject) => { rejectSecond = reject; });
  };
  await withMountedPage(
    React.createElement(HistoricalAnalysisDashboard, { selection: firstSelection, available: true }),
    backend,
    async (document, _window, root) => {
      assert.ok(document.querySelector('.configured-dashboard-grid'));
      const stage = () => document.querySelector('.historical-dashboard-stage');
      assert.equal(stage().dataset.loading, 'false');

      await React.act(async () => {
        root.render(React.createElement(HistoricalAnalysisDashboard, { selection: secondSelection, available: true }));
      });
      assert.equal(calls, 2);
      assert.ok(document.querySelector('.configured-dashboard-grid'));
      assert.equal(stage().dataset.loading, 'true');
      const loadingNotice = stage().querySelector('.dashboard-floating-notice[role="status"]');
      assert.ok(loadingNotice);
      assert.match(loadingNotice.textContent, /正在读取已保存的历史分析/);

      await React.act(async () => {
        rejectSecond(new Error('历史摘要查询超时'));
        await Promise.resolve();
      });
      assert.ok(document.querySelector('.configured-dashboard-grid'));
      const errorNotice = stage().querySelector('.dashboard-floating-notice.error[role="alert"]');
      assert.ok(errorNotice);
      assert.match(errorNotice.textContent, /历史摘要查询超时/);
      assert.ok(goldenButton(errorNotice, '重新读取'));
    },
  );
});

test('DevelopArchive renders export notice inline inside section-title without shifting table rows', async () => {
  const { DevelopArchive } = await server.ssrLoadModule('/src/DevelopArchive.tsx');
  const first = archiveFixtureRow(1);
  const backend = async () => ({ available: true, entries: [first], next_cursor: null });
  const page = React.createElement(DevelopArchive, {
    supported: true,
    available: true,
    exportSupported: true,
    importSupported: false,
    importPreviewSupported: false,
    onExportingChange() {},
    onImportDialogChange() {},
  });
  await withMountedPage(page, backend, async (document, window) => {
    window.backend.exportDevelopRunAudio = async request => ({
      ok: true,
      value: { cancelled: false, selections: request.selections },
    });
    await React.act(async () => {
      document.querySelector(`[aria-label="选择运行 ${first.run_id}"]`).click();
    });
    await React.act(async () => {
      goldenButton(document, '导出').click();
    });
    const inlineNotice = document.querySelector(
      '.develop-archive > .section-title .develop-archive-title-notices .success-banner.inline-banner[role="status"]',
    );
    assert.ok(inlineNotice);
    assert.match(inlineNotice.textContent, /录音 ZIP 已保存/);
    assert.equal(document.querySelectorAll('.develop-archive .success-banner').length, 1);
  });
});

test('AnalysisLines and AnalysisHeatmap reuse the same canvas DOM node across viewportKey changes and reset zoom synchronously', async () => {
  const { AnalysisLines, AnalysisHeatmap } = await server.ssrLoadModule('/src/AnalysisCharts.tsx');
  const drawnTexts = [];
  let clearCount = 0;
  const installCanvasSpy = canvas => {
    canvas.getBoundingClientRect = () => ({
      left: 0, top: 0, right: 360, bottom: 220, width: 360, height: 220,
    });
    canvas.getContext = () => ({
      setTransform() {},
      clearRect() { clearCount += 1; },
      fillRect() {},
      strokeRect() {},
      beginPath() {},
      rect() {},
      clip() {},
      moveTo() {},
      lineTo() {},
      stroke() {},
      save() {},
      restore() {},
      translate() {},
      rotate() {},
      fillText(text) { drawnTexts.push(String(text)); },
      measureText(text) { return { width: String(text).length * 6 }; },
      createLinearGradient() { return { addColorStop() {} }; },
      drawImage() {},
    });
  };
  const backend = async () => ({});
  await withMountedPage(
    React.createElement(AnalysisLines, {
      label: '频谱',
      x: [100, 500, 1000],
      series: [{ label: '幅值', values: [-30, -10, -25] }],
      xUnit: '频率 (Hz)',
      yUnit: 'dB',
      logFrequency: true, // Both bounds are decade ticks, so endpoint labels still verify the reset.
      viewportKey: 'run-1',
    }),
    backend,
    async (document, window, root) => {
      const canvas = document.querySelector('canvas');
      assert.ok(canvas);
      installCanvasSpy(canvas);

      // Zoom in manually via wheel event inside the plot area.
      await React.act(async () => {
        canvas.dispatchEvent(new window.WheelEvent('wheel', {
          deltaY: -120, deltaMode: 0, clientX: 180, clientY: 110, bubbles: true, cancelable: true,
        }));
      });
      const zoomedTexts = drawnTexts.splice(0);
      assert.equal(zoomedTexts.includes('1k') && zoomedTexts.includes('100'), false);

      // Switching viewportKey must keep the exact same <canvas> element and paint reset full bounds synchronously.
      const beforeClears = clearCount;
      await React.act(async () => {
        root.render(React.createElement(AnalysisLines, {
          label: '频谱',
          x: [100, 500, 1000],
          series: [{ label: '幅值', values: [-20, -15, -28] }],
          xUnit: '频率 (Hz)',
          yUnit: 'dB',
          logFrequency: true,
          viewportKey: 'run-2',
        }));
      });
      assert.strictEqual(document.querySelector('canvas'), canvas);
      assert.ok(clearCount > beforeClears);
      const resetTexts = drawnTexts.splice(0);
      assert.ok(resetTexts.includes('100'));
      assert.ok(resetTexts.includes('1k'));

      // Verify AnalysisHeatmap also keeps its canvas DOM element across viewportKey switches.
      await React.act(async () => {
        root.render(React.createElement(AnalysisHeatmap, {
          times: [0.1, 0.2],
          frequencies: [250, 500],
          levels: [[-50, -40], [-45, -35]],
          levelUnit: 'dB',
          viewportKey: 'hm-1',
        }));
      });
      const hmCanvas = document.querySelector('canvas');
      assert.ok(hmCanvas);
      await React.act(async () => {
        root.render(React.createElement(AnalysisHeatmap, {
          times: [0.1, 0.2],
          frequencies: [250, 500],
          levels: [[-30, -25], [-20, -15]],
          levelUnit: 'dB',
          viewportKey: 'hm-2',
        }));
      });
      assert.strictEqual(document.querySelector('canvas'), hmCanvas);
    },
  );
});

test('DevelopArchive review modal prefetches adjacent rows into historyCache for instant stepping', async () => {
  const { DevelopArchive } = await server.ssrLoadModule('/src/DevelopArchive.tsx');
  const { HistoricalAnalysisCache } = await server.ssrLoadModule('/src/historicalAnalysisCache.ts');
  const fixture = require('./fixtures/develop-historical-dashboard.json');
  const row1 = {
    ...archiveFixtureRow(1),
    config_id: fixture.config_id,
    causal_revision: fixture.causal_revision,
    manual_judgment_revision: fixture.manual_judgment_revision,
    latest_successful_attempt: { attempt_id: fixture.latest_successful_attempt_id, audio_matches_run: true },
  };
  const row2 = {
    ...archiveFixtureRow(2),
    config_id: fixture.config_id,
    causal_revision: fixture.causal_revision,
    manual_judgment_revision: fixture.manual_judgment_revision,
    latest_successful_attempt: { attempt_id: fixture.latest_successful_attempt_id, audio_matches_run: true },
  };
  const targetFor = row => ({
    runId: row.run_id,
    configId: row.config_id,
    causalRevision: row.causal_revision,
    manualRevision: row.manual_judgment_revision,
    successfulAttemptId: row.latest_successful_attempt.attempt_id,
  });
  const dashboardCalls = [];
  const backend = async (method, params) => {
    if (method === 'runs.archive') {
      return { available: true, entries: [row1, row2], next_cursor: null };
    }
    assert.equal(method, 'runs.historical_dashboard');
    dashboardCalls.push(params.run_id);
    return { ...fixture, run_id: params.run_id };
  };
  const historyCache = new HistoricalAnalysisCache();
  await withMountedPage(
    React.createElement(DevelopArchive, {
      supported: true,
      available: true,
      exportSupported: true,
      importSupported: false,
      importPreviewSupported: false,
      historyCache,
      onExportingChange() {},
      onImportDialogChange() {},
    }),
    backend,
    async document => {
      const inspectButtons = [...document.querySelectorAll('tbody button')].filter(button => button.textContent === '查看分析结果');
      assert.equal(inspectButtons.length, 2);
      await React.act(async () => { inspectButtons[0].click(); });
      assert.ok(document.querySelector('.develop-archive-review-toolbar'));
      // Wait for adjacent 80ms prefetch timer to warm row2 in the background.
      await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 160)); });
      assert.ok(historyCache.peek(targetFor(row1)));
      assert.ok(historyCache.peek(targetFor(row2)));
      const callsBeforeStep = dashboardCalls.length;
      await React.act(async () => { goldenButton(document, '下一条').click(); });
      assert.equal(dashboardCalls.length, callsBeforeStep);
    },
  );
});

test('develop App preserves 3-panel layout, live preview, history cache and auto-shows completed charts across tab switches', async () => {
  const fixture = require('./fixtures/develop-historical-dashboard.json');
  const layout3 = {
    version: 2,
    rows: 1,
    columns: 3,
    panels: [
      { id: 'p-stft', type: 'stft', channel: 'selected_1', row: 0, column: 0, row_span: 1, column_span: 1 },
      { id: 'p-fft', type: 'spectrum', channel: 'selected_1', row: 0, column: 1, row_span: 1, column_span: 1 },
      { id: 'p-oct', type: 'octave', channel: 'selected_1', row: 0, column: 2, row_span: 1, column_span: 1 },
    ],
  };
  const customFixture = {
    ...fixture,
    config_id: '42',
    frozen_config: { ...fixture.frozen_config, selected_channels: [0], result_dashboard_layout: layout3 },
    review: {
      ...fixture.review,
      config_payload: { ...fixture.review.config_payload, selected_channels: [0], result_dashboard_layout: layout3 },
      chart_payload: { '0': fixture.review.chart_payload['4'] },
    },
  };
  const dbPath = 'C:\\test\\develop-session.db';
  let captureLatest = { phase: 'idle' };
  let analysisSnapshot = { phase: 'idle', jobs: [] };
  let runs = [
    {
      run_id: 'run-old',
      config_id: '42',
      config_name: '三图配置',
      sn: 'SN-OLD',
      model: 'M1',
      torque: null,
      torque_source: null,
      state: 'SUCCEEDED',
      accepted_at: '2026-11-23 10:00:00 UTC',
      judgment: 'PASS',
      judgment_source: 'AUTOMATIC',
      fault_type: null,
      fault_label: '良品',
      fault_types: ['异响'],
      manual_judgment_buttons_visible: true,
      manual_judgment_target_available: true,
      causal_revision: '1',
      manual_judgment_revision: null,
      latest_successful_attempt: { attempt_id: 'att-old' },
      ingress_kind: 'CAPTURED',
      trigger_source: 'MANUAL',
      selected_channels: [0],
      audio: { audio_id: 'aud-old', channel_count: 1 },
      summary_payload: null,
    },
  ];
  const historicalCalls = [];
  let previewRevision = 0n;
  const makeLiveHeatmap = () => ({
    times_sec: [0, 0.5, 1.0],
    frequencies_hz: [250, 500, 1000],
    magnitude_db: [[-40, -35, -30], [-38, -32, -28], [-42, -36, -26]],
    unit: '相对 dB',
    color_scale_db: [-100, 0],
  });
  const backend = async (method, params) => {
    if (method === 'system.status') {
      return {
        database: { path: dbPath, ready: true, schema: 'develop' },
        recording: { phase: captureLatest.phase === 'capturing' ? 'capturing' : 'idle', resources_busy: captureLatest.phase === 'capturing' },
        capabilities: {
          develop_manual_recording: true,
          develop_record_analysis: true,
          develop_live_preview: true,
          develop_run_history: true,
          develop_historical_dashboard: true,
          develop_today_statistics: true,
          config_dashboard_layout_read: true,
          config_dashboard_layout_edit: true,
        },
      };
    }
    if (method === 'auth.login') return { username: params.username, role: params.role };
    if (method === 'test.restore_config_selection') {
      return { choices: [{ config_id: '42', config_name: '三图配置' }], missing: [] };
    }
    if (method === 'test.dashboard_layout') {
      return {
        ok: true,
        value: {
          config_id: '42',
          revision: 'layout-rev-1',
          layout: layout3,
          selected_channels: [0],
          vibration_channel: null,
          uses_default: false,
          dashboard_layout: layout3,
          dashboard_channels: [{ source_channel: 0, kind: 'acoustic' }],
        },
      };
    }
    if (method === 'test.today_statistics') {
      return { available: true, total: runs.length, ok: runs.filter(r => r.judgment === 'PASS').length, ng: 0, abnormal: 0 };
    }
    if (method === 'develop.capture_status') {
      const activeRuns = captureLatest.run_id && captureLatest.phase !== 'idle' ? [captureLatest] : [];
      return { ...captureLatest, runs: activeRuns };
    }
    if (method === 'develop.analysis_status') return analysisSnapshot;
    if (method === 'develop.capture_start') {
      const runId = params.__runId || (runs[0]?.run_id === 'run-1' || runs.some(r => r.run_id === 'run-1') ? 'run-2' : 'run-1');
      previewRevision = 0n;
      captureLatest = { phase: 'capturing', run_id: runId, config_id: '42', target_frames: 48000, durable_frames: 24000, received_frames: 24000, trigger_source: 'MANUAL' };
      runs = [
        {
          run_id: runId,
          config_id: '42',
          config_name: '三图配置',
          sn: null,
          model: null,
          torque: null,
          torque_source: null,
          state: 'ACTIVE',
          accepted_at: `2026-11-23 10:0${runs.length}:00 UTC`,
          judgment: null,
          judgment_source: 'NONE',
          fault_type: null,
          fault_label: null,
          fault_types: ['异响'],
          manual_judgment_buttons_visible: false,
          manual_judgment_target_available: false,
          causal_revision: '0',
          manual_judgment_revision: null,
          latest_successful_attempt: null,
          ingress_kind: 'CAPTURED',
          trigger_source: 'MANUAL',
          selected_channels: [0],
          audio: null,
          summary_payload: null,
        },
        ...runs,
      ];
      return { ...captureLatest, runs: [captureLatest] };
    }
    if (method === 'develop.live_preview') {
      if (captureLatest.phase !== 'capturing' || params.run_id !== captureLatest.run_id) {
        return { run_id: params.run_id, config_id: '42', phase: 'ended' };
      }
      previewRevision += 1n;
      return {
        run_id: params.run_id,
        config_id: '42',
        phase: 'capturing',
        revision: previewRevision.toString(),
        loudness: [],
        snapshot: {
          sample_rate: 48000,
          channels: [{ source_channel: 0, waveform: [], stft: makeLiveHeatmap(), spl: { status: 'measured', weighting: 'A', level_db: 72.5, end_frame: '24000' } }],
        },
      };
    }
    if (method === 'runs.history') {
      return { available: true, reason: null, entries: runs, next_cursor: null };
    }
    if (method === 'runs.historical_dashboard') {
      historicalCalls.push(params.run_id);
      return {
        ...customFixture,
        run_id: params.run_id,
        config_id: '42',
        causal_revision: '1',
        manual_judgment_revision: null,
        latest_successful_attempt_id: params.run_id === 'run-old' ? 'att-old' : `att-${params.run_id}`,
      };
    }
    if (method === 'runs.historical_stft') {
      return params.cancel ? { status: 'cancelled' } : { status: 'audio_missing', run_id: params.run_id,
        attempt_id: params.expected.latest_successful_attempt_id, source_channel: params.source_channel };
    }
    if (method === 'config.list') {
      return { configs: [{ config_id: 42, config_id_exact: '42', config_name: '三图配置', record_duration: 1, analysis_duration: 0.8, analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0 }], total: 1, page: 1, page_size: 50 };
    }
    if (method === 'config.get') {
      return { config: { config_id: 42, config_id_exact: '42', config_name: '三图配置', record_duration: 1, analysis_duration: 0.8, analysis_window_offset_ms: 0, allow_incomplete_recording_analysis: 0 }, channels: [], ai_binding: null };
    }
    return {};
  };
  backend.invokeDashboardLayout = async (method, params) => {
    const val = await backend(method, params);
    return val?.ok === true ? val : { ok: true, value: val };
  };

  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    window.localStorage.setItem(`jingchen.workorder.config-ids.v1:${dbPath}`, JSON.stringify(['42']));
    await loginDesktop(document, window);
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 60)); });

    const navBtn = label => [...document.querySelectorAll('.legacy-nav button')].find(b => b.textContent.trim() === label);
    const panelTypes = () => [...document.querySelectorAll('.configured-dashboard-grid [data-dashboard-panel]')].map(el => el.dataset.dashboardType);
    assert.deepEqual(panelTypes(), ['stft', 'spectrum', 'octave']);
    assert.deepEqual(historicalCalls, ['run-old']);

    // 1. Start recording run-1 -> navigates to 配置 -> returns to 测试 while still capturing
    await React.act(async () => goldenButton(document, '▷ 开始测试').click());
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 60)); });
    assert.deepEqual(panelTypes(), ['stft', 'spectrum', 'octave'], 'must keep 3-panel layout while capturing');
    assert.match(document.querySelector('.industrial-statusbar').textContent, /采集：录音中/);

    await React.act(async () => navBtn('配置').click());
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 40)); });
    assert.match(document.querySelector('.industrial-statusbar').textContent, /采集：录音中/);

    await React.act(async () => navBtn('测试').click());
    // Frame 0 on return to 测试 MUST NOT show 5-card default or CAPTURE_BUSY error or blank history message
    assert.deepEqual(panelTypes(), ['stft', 'spectrum', 'octave']);
    assert.doesNotMatch(document.body.textContent, /无法读取已保存的结果布局|正在读取运行历史…|频率稳定性（振动）/);
    assert.ok(document.querySelector('.develop-run-card'));
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 40)); });
    assert.deepEqual(panelTypes(), ['stft', 'spectrum', 'octave']);

    // 2. Finish capture -> analysis running -> analysis succeeded (WITHOUT clicking any history card!)
    captureLatest = { phase: 'saved', run_id: 'run-1', audio_id: 'aud-1', config_id: '42', target_frames: 48000, durable_frames: 48000, trigger_source: 'MANUAL' };
    analysisSnapshot = { phase: 'running', run_id: 'run-1', audio_id: 'aud-1', attempt_id: 'att-run-1', jobs: [{ phase: 'running', run_id: 'run-1', audio_id: 'aud-1', attempt_id: 'att-run-1' }] };
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 220)); });
    assert.match(document.querySelector('.industrial-statusbar').textContent, /采集：分析中/);

    runs = runs.map(entry => entry.run_id === 'run-1'
      ? {
          ...entry,
          state: 'SUCCEEDED',
          judgment: 'PASS',
          judgment_source: 'AUTOMATIC',
          fault_label: '良品',
          manual_judgment_buttons_visible: true,
          manual_judgment_target_available: true,
          causal_revision: '1',
          latest_successful_attempt: { attempt_id: 'att-run-1' },
          audio: { audio_id: 'aud-1', channel_count: 1 },
        }
      : entry);
    analysisSnapshot = { phase: 'succeeded', run_id: 'run-1', audio_id: 'aud-1', attempt_id: 'att-run-1', jobs: [{ phase: 'succeeded', run_id: 'run-1', audio_id: 'aud-1', attempt_id: 'att-run-1' }] };
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 600)); });
    assert.match(document.querySelector('.industrial-statusbar').textContent, /采集：分析已保存/);
    assert.ok(historicalCalls.includes('run-1'), 'must auto-fetch completed run-1 charts without clicking card');
    assert.deepEqual(panelTypes(), ['stft', 'spectrum', 'octave']);
    assert.equal(document.querySelectorAll('.configured-dashboard-grid canvas, .configured-dashboard-grid svg').length >= 3, true);

    // 3. Start run-2, switch to 配置, let run-2 finish while on 配置, then switch back to 测试 -> run-2 charts auto-shown!
    await React.act(async () => goldenButton(document, '▷ 开始测试').click());
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 60)); });
    await React.act(async () => navBtn('配置').click());
    captureLatest = { phase: 'saved', run_id: 'run-2', audio_id: 'aud-2', config_id: '42', target_frames: 48000, durable_frames: 48000, trigger_source: 'MANUAL' };
    runs = runs.map(entry => entry.run_id === 'run-2'
      ? {
          ...entry,
          state: 'SUCCEEDED',
          judgment: 'PASS',
          judgment_source: 'AUTOMATIC',
          fault_label: '良品',
          manual_judgment_buttons_visible: true,
          manual_judgment_target_available: true,
          causal_revision: '1',
          latest_successful_attempt: { attempt_id: 'att-run-2' },
          audio: { audio_id: 'aud-2', channel_count: 1 },
        }
      : entry);
    analysisSnapshot = { phase: 'succeeded', run_id: 'run-2', audio_id: 'aud-2', attempt_id: 'att-run-2', jobs: [{ phase: 'succeeded', run_id: 'run-2', audio_id: 'aud-2', attempt_id: 'att-run-2' }] };
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 260)); });
    assert.match(document.querySelector('.industrial-statusbar').textContent, /采集：分析已保存/);

    await React.act(async () => navBtn('测试').click());
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 600)); });
    assert.ok(historicalCalls.includes('run-2'), 'must auto-fetch run-2 charts upon returning from 配置 without clicking card');
    assert.deepEqual(panelTypes(), ['stft', 'spectrum', 'octave']);
    assert.equal(document.querySelector('.develop-run-card.selected button')?.getAttribute('aria-label'), '选择运行 run-2');
  });
});

test('develop App clears stale resources_busy after capture/login, offers direct PLC disarm on AiPage, and puts enabled checkbox first', async () => {
  let resourcesBusy = true;
  let factoryStatus = {
    phase: 'armed',
    arm_id: 'arm-ai-1',
    can_disarm: true,
    can_local_capture: true,
    detail: null,
    stations: [{ config_id: '42', config_generation: '0123456789abcdef0123456789abcdef', plc_id: '1', phase: 'connecting', run_id: null, run_phase: null, detail: 'PLC 连接中断', workorder: null }],
    pending_receipts: [],
  };
  const toolchain = {
    toolchain_id: 'ai-demo',
    display_name: '测试 AI',
    version: '1.0.0',
    entrypoint: 'runner.exe',
    package_dir: 'C:\\ai',
    protocol_version: 1,
    execution_mode: 'resident_process',
    default_timeout_ms: 10000,
    params_json: '{}',
    enabled: true,
    description: '',
  };
  const backend = async (method, params) => {
    if (method === 'system.status') {
      return {
        database: { path: 'D:\\data\\jingchen.db', ready: true, schema: 'develop' },
        recording: { phase: 'unavailable', resources_busy: resourcesBusy },
        capabilities: {
          config_read: true,
          ai_registry_edit: true,
          develop_manual_recording: true,
          develop_record_analysis: true,
          develop_factory: true,
          develop_run_history: true,
          develop_historical_dashboard: true,
        },
      };
    }
    if (method === 'auth.login') {
      // Simulate recording finishing right as user logs in.
      resourcesBusy = false;
      return { username: params.username, role: params.role };
    }
    if (method === 'test.restore_config_selection') return { choices: [{ config_id: '42', config_name: '一号工位' }], missing: [] };
    if (method === 'test.today_statistics') return { available: true, total: 0, ok: 0, ng: 0 };
    if (method === 'develop.capture_status') return { phase: 'idle', runs: [] };
    if (method === 'develop.analysis_status') return { phase: 'idle' };
    if (method === 'develop.factory_status') return factoryStatus;
    if (method === 'develop.factory_disarm') {
      assert.deepEqual(params, { arm_id: 'arm-ai-1' });
      factoryStatus = { phase: 'idle', arm_id: null, can_disarm: false, can_local_capture: false, detail: null, stations: [], pending_receipts: [] };
      return factoryStatus;
    }
    if (method === 'runs.history') return { available: true, entries: [], next_cursor: null };
    if (method === 'ai.list_toolchains') return { toolchains: [toolchain], total: 1, page: 1, page_size: 50 };
    throw new Error(`unexpected RPC: ${method}`);
  };
  backend.invokeAiRegistry = async (method, params) => {
    assert.equal(method, 'ai.toolchain_status');
    assert.equal(params.toolchain_id, 'ai-demo');
    return { ok: true, value: { toolchain_id: 'ai-demo', revision: 'rev-1', linked_count: 0, toolchain } };
  };
  backend.invokeDashboardLayout = async () => ({
    ok: true,
    value: { config_id: '42', revision: 'r1', uses_default: true, layout: { version: 2, columns: 3, rows: 2, panels: [] } },
  });

  await withMountedPage(React.createElement(pages.default), backend, async (document, window) => {
    await loginDesktop(document, window, 'admin', '管理员');
    const navBtn = label => [...document.querySelectorAll('nav[aria-label="主导航"] button')].find(b => b.textContent.trim() === label);
    await React.act(async () => navBtn('AI管理').click());
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 100)); });

    const editor = document.querySelector('[data-testid="ai-toolchain-editor"]');
    assert.ok(editor, 'AI toolchain editor must render');
    const firstControl = editor.querySelector('fieldset.develop-ai-form input, fieldset.develop-ai-form select, fieldset.develop-ai-form textarea');
    assert.equal(firstControl?.getAttribute('name'), 'enabled', 'enabled checkbox must be the very first field in AI toolchain editor');

    // While PLC auto-monitoring is still armed, AiPage shows an actionable lock banner with a working 断开连接 button.
    const lockBanner = document.querySelector('[data-testid="ai-factory-lock-banner"]');
    assert.ok(lockBanner, 'AiPage must show actionable PLC lock banner when factoryLocked');
    const disarmBtn = [...lockBanner.querySelectorAll('button')].find(b => b.textContent === '断开连接');
    assert.ok(disarmBtn && !disarmBtn.disabled, 'AiPage lock banner must offer enabled 断开连接 button');

    await React.act(async () => disarmBtn.click());
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 100)); });

    assert.equal(document.querySelector('[data-testid="ai-factory-lock-banner"]'), null);
    assert.equal(editor.querySelector('fieldset.develop-ai-form').disabled, false, 'AI toolchain editor must be unlocked once recording is idle and PLC is disarmed');
    assert.doesNotMatch(editor.textContent, /录音或 PLC 监听期间，编辑暂不可用/);
  });
});
