const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { test } = require('node:test');
const { pathToFileURL } = require('node:url');
const React = require('react');
const { JSDOM } = require('jsdom');
const { build } = require('../package.json');
const { resolveWindowIconPath } = require('../dist-electron/window-icon.js');

const desktopDir = fs.realpathSync.native(path.join(__dirname, '..'));
const iconPath = '../assets/logo.ico';
const faviconPath = path.resolve(desktopDir, '../assets/_png/logo_64.png');

for (const isPackaged of [true, false]) {
  const mode = isPackaged ? 'packaged' : 'development';
  const resourcesPath = path.join(desktopDir, 'release', 'win-unpacked', 'resources');
  const baseDir = path.join(desktopDir, 'dist-electron');
  const candidate = isPackaged ? path.join(resourcesPath, 'icon', 'logo.ico') : path.resolve(desktopDir, iconPath);

  test(`resolves the ${mode} window icon when the file exists`, () => {
    const exists = file => {
      assert.equal(file, candidate);
      return true;
    };
    assert.equal(resolveWindowIconPath({ isPackaged, resourcesPath, baseDir, exists }), candidate);
  });

  test(`ignores a missing ${mode} window icon`, () => {
    const checked = [];
    const exists = file => { checked.push(file); return false; };
    assert.equal(resolveWindowIconPath({ isPackaged, resourcesPath, baseDir, exists }), undefined);
    assert.deepEqual(checked, [candidate]);
  });
}

test('the official ICO and favicon PNG exist', () => {
  assert.ok(fs.statSync(path.resolve(desktopDir, iconPath)).isFile());
  assert.ok(fs.statSync(faviconPath).isFile());
});

test('Windows packaging uses the official ICO for the app, installer and runtime resource', () => {
  assert.equal(build.win.target, 'nsis');
  assert.equal(build.win.icon, iconPath);
  assert.equal(build.nsis.installerIcon, iconPath);
  assert.deepEqual(build.extraResources.find(entry => entry.to === 'icon/logo.ico'), {
    from: iconPath,
    to: 'icon/logo.ico',
  });
});

test('NSIS inherits the installer icon for the uninstaller', () => {
  // An explicit uninstallerIcon creates $INSTDIR\uninstallerIcon.ico outside the packed
  // payload, so uninstall-files.cjs does not list it for removal.
  assert.equal(build.nsis.uninstallerIcon, undefined);
});

test('NSIS omits the unused one-click header icon', () => {
  assert.equal(build.nsis.installerHeaderIcon, undefined);
});

test('Electron sets the Windows app identity before creating the window and supplies the runtime icon', () => {
  const source = fs.readFileSync(path.join(desktopDir, 'electron', 'main.ts'), 'utf8');
  const appId = source.match(/if\s*\(process\.platform === "win32"\)\s*(?:\{\s*)?app\.setAppUserModelId\("com\.jingcheng\.acoustic"\)/);
  assert.ok(appId && appId.index < source.indexOf('createWindow();'), 'set the app ID on Windows before opening the window');

  const iconOptions = source.match(/new BrowserWindow\(\{[^]*?\bicon:\s*resolveWindowIconPath\(\{([^}]+)\}\)/)?.[1];
  assert.ok(iconOptions, 'BrowserWindow should receive the resolved icon');
  assert.match(iconOptions, /isPackaged:\s*app\.isPackaged\b/);
  assert.match(iconOptions, /resourcesPath:\s*process\.resourcesPath\b/);
  assert.match(iconOptions, /baseDir:\s*__dirname\b/);
  assert.match(iconOptions, /exists:\s*(?:fs\.)?existsSync\b/);
});

async function rendererServer(t) {
  const { createServer } = await import('vite');
  const server = await createServer({ root: desktopDir, server: { middlewareMode: true, hmr: false }, appType: 'custom', logLevel: 'silent' });
  t.after(() => server.close());
  return server;
}

test('the renderer adds the brand favicon to the document head', async t => {
  const server = await rendererServer(t);
  const html = fs.readFileSync(path.join(desktopDir, 'index.html'), 'utf8');
  const { window } = new JSDOM(html, { url: 'app://desktop/index.html' });
  const { document } = window;
  globalThis.window = window;
  globalThis.document = document;
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  try {
    await React.act(async () => { await server.ssrLoadModule('/src/main.tsx'); });
    const favicon = document.head.querySelector('link[rel="icon"]');
    assert.ok(favicon, 'the renderer should add a favicon link');
    assert.equal(favicon.href, pathToFileURL(faviconPath).href);
    assert.ok(document.querySelector('#root .login-card'));
  } finally {
    window.close();
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  }
});

test('renderer entry does not access the DOM when document is absent', async t => {
  const server = await rendererServer(t);
  await assert.doesNotReject(server.ssrLoadModule('/src/main.tsx'));
});
