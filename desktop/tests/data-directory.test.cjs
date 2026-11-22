const test = require('node:test');
const assert = require('node:assert/strict');
const { resolveDataDirectory, sidecarEnvironment } = require('../dist-electron/data-directory.js');

test('an absent or empty data root retains the caller-selected development or installed default', () => {
  assert.equal(resolveDataDirectory(undefined, 'C:\\repo', 'win32'), 'C:\\repo');
  assert.equal(resolveDataDirectory('', 'C:\\installed', 'win32'), 'C:\\installed');
  assert.equal(resolveDataDirectory(undefined, '/opt/project', 'linux'), '/opt/project');
});

test('the sidecar inherits the trusted root and the independent database override', () => {
  const inherited = {
    JINGCHEN_BASE_DIR: 'D:\\旧版程序',
    APP_DB_PATH: 'E:\\数据库\\jingchen.db',
    UNRELATED_OPTION: 'retained',
  };
  const child = sidecarEnvironment(inherited, 'C:\\new-install', 'win32');
  assert.equal(child.JINGCHEN_BASE_DIR, inherited.JINGCHEN_BASE_DIR);
  assert.equal(child.APP_DB_PATH, inherited.APP_DB_PATH);
  assert.equal(child.UNRELATED_OPTION, 'retained');
  assert.deepEqual(inherited, {
    JINGCHEN_BASE_DIR: 'D:\\旧版程序',
    APP_DB_PATH: 'E:\\数据库\\jingchen.db',
    UNRELATED_OPTION: 'retained',
  });
  assert.equal(resolveDataDirectory('\\\\server\\share\\old', 'unused', 'win32'), '\\\\server\\share\\old');
  assert.equal(resolveDataDirectory('\\\\?\\C:\\old', 'unused', 'win32'), '\\\\?\\C:\\old');
});

test('relative or drive-relative explicit roots fail instead of silently using another directory', () => {
  for (const invalid of ['relative', '.', ' ', 'C:relative', '\\current-drive', 'C:\\bad\0path', '\\\\?\\C:']) {
    assert.throws(() => sidecarEnvironment({ JINGCHEN_BASE_DIR: invalid }, 'C:\\fallback', 'win32'),
      /JINGCHEN_BASE_DIR.*绝对目录路径/, invalid);
  }
  assert.throws(() => resolveDataDirectory('relative', '/fallback', 'linux'), /绝对目录路径/);
  assert.equal(resolveDataDirectory('/old/data', '/fallback', 'linux'), '/old/data');
});

test('Windows case variants cannot cause a conflicting root to reach the child', () => {
  const child = sidecarEnvironment({ jingchen_base_dir: 'D:\\old', APP_DB_PATH: 'C:\\db.sqlite' }, 'C:\\new', 'win32');
  assert.equal(child.JINGCHEN_BASE_DIR, 'D:\\old');
  assert.equal(child.jingchen_base_dir, undefined);
  assert.equal(child.APP_DB_PATH, 'C:\\db.sqlite');
  assert.throws(() => sidecarEnvironment({ JINGCHEN_BASE_DIR: 'C:\\one', jingchen_base_dir: 'D:\\two' }, 'C:\\new', 'win32'),
    /多个不一致/);
});
