// Browserless integration: the legacy DB and its golden files may live under
// different parents. Both sides use temporary fixtures and a real Rust RPC.
const test = require('node:test');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { sidecarEnvironment } = require('../dist-electron/data-directory.js');
const { RustBackend } = require('../dist-electron/backend.js');

test('a separate APP_DB_PATH and legacy managed data root preserve the bound golden WAV',
  { skip: process.platform !== 'win32', timeout: 90_000 }, async () => {
    const tempRoot = fs.realpathSync(os.tmpdir());
    const temp = fs.mkdtempSync(path.join(tempRoot, 'jingchen-data-root-'));
    const dbDir = path.join(temp, 'database');
    const database = path.join(dbDir, 'fixture.db');
    // The fixture records this path in the old database as an absolute path.
    const legacyRoot = path.join(dbDir, 'installation');
    const newRoot = path.join(temp, 'new-installation');
    const golden = path.join(legacyRoot, 'data', 'golden_samples', 'config_1', 'offline-reference.wav');
    const rejected = path.join(temp, 'wrong-root.dy');
    const target = path.join(temp, 'legacy-root.dy');
    const executable = path.resolve(__dirname, '..', '..', 'rust-backend', 'target', 'debug', 'jingchen-backend.exe');
    const hash = bytes => createHash('sha256').update(bytes).digest('hex');
    const python = (args, env) => spawnSync('python', args, {
      encoding: 'utf8', windowsHide: true, env,
    });
    fs.mkdirSync(dbDir);
    fs.mkdirSync(path.join(newRoot, 'data', 'golden_samples'), { recursive: true });
    try {
      const fixtureEnv = { ...process.env, APP_DB_PATH: database, JINGCHEN_BASE_DIR: legacyRoot };
      const fixture = python([path.join(__dirname, 'create_fixture.py'), database, '--imported-audio'], fixtureEnv);
      assert.equal(fixture.status, 0, fixture.stderr || fixture.error?.message);
      assert.ok(fs.existsSync(golden));
      const before = hash(fs.readFileSync(golden));
      const start = root => new RustBackend({
        executable,
        timeoutMs: 30_000,
        env: sidecarEnvironment({ ...process.env, APP_DB_PATH: database,
          JINGCHEN_BASE_DIR: root, JINGCHEN_CAPTURE_DIAGNOSTICS: '' }, newRoot, 'win32'),
      });
      async function exportWith(root, output) {
        const backend = start(root);
        try {
          assert.equal((await backend.invoke('system.status')).database.ready, true);
          await backend.invoke('auth.login', { username: 'fixture_admin', password: 'fixture-password', role: '管理员' });
          return await backend.invoke('config.export', { config_id: '1', target_path: output, include_golden_samples: true });
        } finally {
          try { await backend.shutdown(); } catch { backend.stop(); }
        }
      }
      await assert.rejects(exportWith(newRoot, rejected), /黄金样本/);
      assert.equal(fs.existsSync(rejected), false);
      const result = await exportWith(legacyRoot, target);
      assert.equal(result.cancelled, false);
      assert.equal(result.golden_samples, 1);
      const verify = python(['-c',
        'import hashlib,sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); print(hashlib.sha256(z.read("golden_samples/channel_5.wav")).hexdigest())', target],
      fixtureEnv);
      assert.equal(verify.status, 0, verify.stderr || verify.error?.message);
      assert.equal(verify.stdout.trim(), before);
      assert.equal(hash(fs.readFileSync(golden)), before);
    } finally {
      const actual = fs.realpathSync(temp);
      if (path.dirname(actual) === tempRoot && path.basename(actual).startsWith('jingchen-data-root-')) {
        fs.rmSync(actual, { recursive: true, force: true, maxRetries: 5, retryDelay: 150 });
      }
    }
  });
