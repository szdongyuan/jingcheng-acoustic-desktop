const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const { once } = require('node:events');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const { getMakeNsisPath, getNsisPluginsPath } = require('app-builder-lib/out/toolsets/windows');
const writeUninstallFiles = require('../installer/uninstall-files.cjs');

const product = '精诚电机声学检测系统';
const uninstallFilename = 'Uninstall fixture.exe';
const payload = [
  `${product}.exe`, 'resources/app.asar', 'resources/backend/jingchen-backend.exe',
  'resources/licenses/notice.txt', 'locales/zh-CN.pak',
];
const businessFiles = [
  'data/jingchen.db', 'data/jingchen.db-wal', 'data/jingchen.db-shm',
  'data/audio/capture.wav', 'data/audio/capture.manifest.json', 'data/audio/capture.jcr',
  'data/golden_samples/reference.wav', 'data/analysis/tool.exe', 'resources/operator.txt', 'operator.log',
];

function writeFiles(root, names) {
  for (const name of names) {
    const file = path.join(root, name);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, `Fixture for ${name}\n`);
  }
}

function hashes(root, names) {
  return names.map(name => createHash('sha256').update(fs.readFileSync(path.join(root, name))).digest('hex'));
}

function run(executable, args, options = {}) {
  const result = spawnSync(executable, args, { windowsHide: true, encoding: 'utf8', timeout: 30_000, ...options });
  if (result.error) throw result.error;
  return result;
}

function nsisPath(file) {
  return `"${file.replaceAll('$', () => '$$')}"`;
}

test('NSIS leaves running processes and recording data intact', { skip: process.platform !== 'win32' }, async t => {
  const temp = fs.realpathSync(os.tmpdir());
  const root = fs.mkdtempSync(path.join(temp, 'jingchen-nsis-test-'));
  const installRoot = path.join(root, 'installation');
  const packagedRoot = path.join(root, 'payload');
  const trustedUninstaller = path.join(root, 'trusted-uninstaller.exe');
  const externalRoot = path.join(root, 'external recordings');
  const configure = path.join(root, 'probe.nsi');
  const installer = path.join(root, 'probe.exe');
  const uninstaller = path.join(root, 'probe-uninstall.exe');
  const machineRoot = path.join(root, 'machine');
  const include = path.resolve(__dirname, '..', 'installer', 'installer.nsh');
  t.after(() => {
    const resolved = fs.realpathSync(root);
    assert.equal(path.dirname(resolved), temp);
    assert.match(path.basename(resolved), /^jingchen-nsis-test-/);
    fs.rmSync(resolved, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
  });
  const owned = [...payload, uninstallFilename];
  writeFiles(packagedRoot, payload);
  writeFiles(installRoot, [...owned, ...businessFiles]);
  fs.copyFileSync(path.join(installRoot, uninstallFilename), trustedUninstaller);
  const external = ['notice.txt', 'other.wav', 'other.db'];
  writeFiles(externalRoot, external);
  const original = hashes(installRoot, businessFiles);
  const originalExternal = hashes(externalRoot, external);
  const checkBusinessFiles = () => {
    assert.deepEqual(hashes(installRoot, businessFiles), original);
    assert.deepEqual(hashes(externalRoot, external), originalExternal);
  };

  const { path: makensis, env: nsisEnv } = await getMakeNsisPath();
  const plugins = path.join(await getNsisPluginsPath(), 'x86-unicode');
  const stdutils = path.resolve(__dirname, '..', 'node_modules', 'app-builder-lib', 'templates', 'nsis', 'include', 'StdUtils.nsh');
  const priorManifest = process.env.JINGCHEN_NSIS_UNINSTALL_FILES;
  try {
    await writeUninstallFiles({
      appOutDir: packagedRoot, outDir: root, electronPlatformName: 'win32', targets: [{ name: 'nsis' }],
    });
    // Use the production macros without the installer template's registry or shortcut operations.
    fs.writeFileSync(configure, [
      'Unicode true', 'RequestExecutionLevel user', 'SilentInstall silent', 'SilentUnInstall silent',
      'Name "Jingchen installer probe"', `OutFile ${nsisPath(installer)}`,
      `!define PRODUCT_FILENAME "${product}"`, `!define UNINSTALL_FILENAME "${uninstallFilename}"`,
      `!define UNINSTALLER_OUT_FILE ${nsisPath(trustedUninstaller)}`,
      `!define INSTALL_REGISTRY_KEY "Software\\\\JingchenIsolatedProbe\\\\${path.basename(root)}"`,
      `!define UNINSTALL_REGISTRY_KEY "Software\\\\JingchenIsolatedProbe\\\\${path.basename(root)}\\\\Uninstall"`,
      `!include ${nsisPath(stdutils)}`, `!addplugindir /x86-unicode ${nsisPath(plugins)}`,
      'Var hasPerMachineInstallation', 'Var installMode',
      '!macro setInstallModePerAllUsers', '  StrCpy $installMode "all"',
      '  ReadEnvStr $INSTDIR "JINGCHEN_TEST_MACHINE_ROOT"', '!macroend',
      `!include ${nsisPath(include)}`,
      '!insertmacro customHeader',
      'Function .onInit', '  ReadEnvStr $hasPerMachineInstallation "JINGCHEN_TEST_MACHINE"',
      '  StrCpy $installMode "CurrentUser"', `  StrCpy $INSTDIR ${nsisPath(installRoot)}`,
      '  StrCmp "compile-only" "never" 0 +2', '  Call NeverCalledCompileOnly',
      '  ${GetParameters} $0', '  ClearErrors', '  ${GetOptions} $0 "--verify-binding" $1',
      '  ${IfNot} ${Errors}',
      '    ReadEnvStr $0 "JINGCHEN_TEST_REGISTERED"', '    ReadEnvStr $1 "JINGCHEN_TEST_RECORDED"',
      '    ReadEnvStr $2 "JINGCHEN_TEST_DIGEST"', '    ReadEnvStr $3 "JINGCHEN_TEST_ROOT"',
      '    !insertmacro jcValidatePreviousUninstaller "$0" "$1" "$2" "$3" "/currentuser"',
      '    SetErrorLevel 0', '    Quit', '  ${EndIf}',
      '  ${GetParameters} $0', '  ClearErrors', '  ${GetOptions} $0 "--verify-new-binding" $1',
      '  ${IfNot} ${Errors}',
      '    ReadEnvStr $0 "JINGCHEN_TEST_ACTUAL"', '    ReadEnvStr $1 "JINGCHEN_TEST_REFERENCE"',
      '    !insertmacro jcValidateNewUninstaller "$0" "$1"',
      '    SetErrorLevel 0', '    Quit', '  ${EndIf}',
      'FunctionEnd',
      'Function NeverCalledCompileOnly', '  !insertmacro customInstall', 'FunctionEnd',
      'Section', `  StrCpy $INSTDIR ${nsisPath(installRoot)}`, '  !insertmacro customCheckAppRunning',
      `  WriteUninstaller ${nsisPath(uninstaller)}`, 'SectionEnd',
      '!define BUILD_UNINSTALLER', 'Section "un.Probe"', `  StrCpy $INSTDIR ${nsisPath(installRoot)}`,
      '  !insertmacro customCheckAppRunning',
      '  ${GetParameters} $0', '  ClearErrors', '  ${GetOptions} $0 "--guard-only" $1', '  IfErrors 0 done',
      '  !insertmacro customRemoveFiles', '  done:', 'SectionEnd', '',
    ].join('\n'), 'utf8');
    const built = run(makensis, ['-WX', '-INPUTCHARSET', 'UTF8', configure], { env: { ...process.env, ...nsisEnv } });
    assert.equal(built.status, 0, built.stdout + built.stderr);
  } finally {
    if (priorManifest === undefined) delete process.env.JINGCHEN_NSIS_UNINSTALL_FILES;
    else process.env.JINGCHEN_NSIS_UNINSTALL_FILES = priorManifest;
  }
  const install = () => run(installer, ['/S']).status;
  const uninstall = (...args) => run(uninstaller, ['/S', ...args, `_?=${root}`], { windowsVerbatimArguments: true }).status;

  const command = `"${path.join(installRoot, uninstallFilename)}" /currentuser`;
  const recordedDigest = hashes(installRoot, [uninstallFilename])[0].toUpperCase();
  const bindingEnv = {
    ...process.env, JINGCHEN_TEST_REGISTERED: command, JINGCHEN_TEST_RECORDED: command,
    JINGCHEN_TEST_DIGEST: recordedDigest, JINGCHEN_TEST_ROOT: installRoot,
  };
  const verifyBinding = env => run(installer, ['/S', '--verify-binding'], { env: { ...bindingEnv, ...env } }).status;
  const verifyNewBinding = () => run(installer, ['/S', '--verify-new-binding'], {
    env: { ...process.env, JINGCHEN_TEST_ACTUAL: path.join(installRoot, uninstallFilename), JINGCHEN_TEST_REFERENCE: trustedUninstaller },
  }).status;
  assert.equal(verifyNewBinding(), 0, 'installed uninstaller matches embedded trusted bytes');
  assert.equal(verifyBinding({}), 0, 'matching command and uninstaller digest');
  assert.equal(verifyBinding({ JINGCHEN_TEST_RECORDED: `${command} /changed` }), 2, 'changed recorded command');
  assert.equal(verifyBinding({ JINGCHEN_TEST_DIGEST: 'invalid' }), 2, 'invalid recorded digest');
  const differentCommand = `"${path.join(root, uninstallFilename)}" /currentuser`;
  assert.equal(verifyBinding({ JINGCHEN_TEST_REGISTERED: differentCommand, JINGCHEN_TEST_RECORDED: differentCommand }), 2, 'changed command target');
  const originalUninstaller = fs.readFileSync(path.join(installRoot, uninstallFilename));
  fs.writeFileSync(path.join(installRoot, uninstallFilename), 'replaced unsafe uninstaller');
  assert.equal(verifyBinding({}), 2, 'changed uninstaller bytes');
  assert.equal(verifyNewBinding(), 2, 'unexpected installed bytes cannot be marked safe');
  fs.writeFileSync(path.join(installRoot, uninstallFilename), originalUninstaller);

  assert.equal(install(), 0, 'Close any running recording application before starting the installer test');
  assert.equal(uninstall('--guard-only'), 0);

  fs.mkdirSync(path.join(machineRoot, 'resources'), { recursive: true });
  const machineLicenses = path.join(machineRoot, 'resources', 'licenses');
  fs.symlinkSync(externalRoot, machineLicenses, 'junction');
  try {
    assert.equal(run(installer, ['/S'], {
      env: { ...process.env, JINGCHEN_TEST_MACHINE: '1', JINGCHEN_TEST_MACHINE_ROOT: machineRoot },
    }).status, 2, 'silent per-machine preflight checks the selected machine target');
    checkBusinessFiles();
  } finally {
    fs.unlinkSync(machineLicenses);
  }

  for (const [name, status] of [
    [`${product}.exe`, 2], ['JINGCHEN-BACKEND.EXE', 2], ['精成电机.exe', 2], ['精成电机-copy.exe', 0],
  ]) {
    const mock = path.join(root, name);
    fs.copyFileSync(path.join(process.env.SystemRoot, 'System32', 'ping.exe'), mock);
    const holder = spawn(mock, ['-n', '15', '127.0.0.1'], { stdio: 'ignore', windowsHide: true });
    await once(holder, 'spawn');
    try {
      assert.equal(install(), status, name);
      assert.equal(uninstall('--guard-only'), status, name);
      assert.doesNotThrow(() => process.kill(holder.pid, 0), name);
      assert.equal(holder.exitCode, null, name);
      assert.equal(holder.signalCode, null, name);
    } finally {
      if (holder.exitCode === null && holder.signalCode === null) {
        const exited = once(holder, 'exit');
        holder.kill();
        await exited;
      }
    }
  }

  const before = hashes(installRoot, owned);
  assert.equal(uninstall('--delete-app-data'), 2);
  const licenses = path.join(installRoot, 'resources', 'licenses');
  const held = path.join(root, 'original licenses');
  fs.renameSync(licenses, held);
  fs.symlinkSync(externalRoot, licenses, 'junction');
  try {
    assert.equal(install(), 2);
    assert.equal(uninstall('--updated'), 2);
    checkBusinessFiles();
  } finally {
    fs.unlinkSync(licenses);
    fs.renameSync(held, licenses);
  }
  assert.deepEqual(hashes(installRoot, owned), before);

  for (const args of [[], ['--updated'], ['--updated']]) {
    assert.equal(uninstall(...args), 0);
    for (const file of owned) assert.equal(fs.existsSync(path.join(installRoot, file)), false, file);
    checkBusinessFiles();
    if (args.length === 0) writeFiles(installRoot, owned);
  }
});
