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

const product = '精成电机声学检测系统';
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
  const installerSources = path.resolve(__dirname, '..', 'installer');
  const include = path.join(root, 'installer.nsh');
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
    // Exercise a deterministic swap after the path checks in a test-only copy.
    // The release installer has no hooks that let a caller alter those checks.
    fs.copyFileSync(path.join(installerSources, 'installer.nsh'), include);
    const dataScript = fs.readFileSync(path.join(installerSources, 'uninstall-data.nsh'), 'utf8').replaceAll('\r\n', '\n');
    const beforeGrant = '  ${EndIf}\n  ${If} $installMode == "all"\n';
    const prepareStart = dataScript.indexOf('!macro jcPrepareDataDirectory\n');
    const grantBranch = dataScript.indexOf(beforeGrant, prepareStart);
    assert.ok(prepareStart >= 0 && grantBranch > prepareStart && grantBranch < dataScript.indexOf('!macroend', prepareStart));
    const injection = grantBranch + beforeGrant.length;
    const controlledSwap = [
      '    ReadEnvStr $0 "JINGCHEN_TEST_SWAP_DATA"',
      '    ${If} $0 == "1"',
      '      ClearErrors',
      '      Rename "$INSTDIR\\data" "$INSTDIR\\data-before-swap"',
      '      IfErrors jc_data_dir_failed',
      '      Rename "$INSTDIR\\data-junction" "$INSTDIR\\data"',
      '      IfErrors jc_data_dir_failed',
      '    ${EndIf}', '',
    ].join('\n');
    fs.writeFileSync(path.join(root, 'uninstall-data.nsh'), dataScript.slice(0, injection) + controlledSwap + dataScript.slice(injection));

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
      '  ${GetParameters} $0', '  ClearErrors', '  ${GetOptions} $0 "--prepare-data" $1',
      '  ${IfNot} ${Errors}',
      '    ReadEnvStr $INSTDIR "JINGCHEN_TEST_ROOT"',
      '    ReadEnvStr $installMode "JINGCHEN_TEST_INSTALL_MODE"',
      '    !insertmacro jcPrepareDataDirectory',
      '    SetErrorLevel 0', '    Quit', '  ${EndIf}',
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
      'Section', `  StrCpy $INSTDIR ${nsisPath(installRoot)}`,
      '  FileOpen $0 "$INSTDIR\\probe-payload-ran" w', '  FileClose $0',
      '  !insertmacro customCheckAppRunning',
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

  const prepareData = (target, mode = 'CurrentUser', swapData = false) => run(installer, ['/S', '--prepare-data'], {
    env: { ...process.env, JINGCHEN_TEST_ROOT: target, JINGCHEN_TEST_INSTALL_MODE: mode, JINGCHEN_TEST_SWAP_DATA: swapData ? '1' : '0' },
  }).status;
  const icacls = path.join(process.env.SystemRoot, 'System32', 'icacls.exe');
  const acl = target => {
    const saved = path.join(root, 'acl.txt');
    const exported = run(icacls, [target, '/save', saved]);
    assert.equal(exported.status, 0, exported.stdout + exported.stderr);
    return fs.readFileSync(saved, 'utf16le').split(/\r?\n/)[1];
  };
  const freshRoot = path.join(root, 'fresh');
  const freshData = path.join(freshRoot, 'data');
  assert.equal(prepareData(freshRoot), 0);
  assert.ok(fs.lstatSync(freshData).isDirectory(), 'per-user install creates a missing data directory');
  const userAcl = acl(path.join(installRoot, 'data'));
  assert.equal(prepareData(installRoot), 0, 'per-user upgrade accepts existing data');
  assert.equal(acl(path.join(installRoot, 'data')), userAcl, 'per-user upgrade leaves permissions unchanged');
  checkBusinessFiles();

  fs.rmdirSync(freshData);
  fs.writeFileSync(freshData, 'not a directory');
  assert.equal(prepareData(freshRoot), 2, 'a data file is not replaced');
  assert.equal(fs.readFileSync(freshData, 'utf8'), 'not a directory');
  fs.unlinkSync(freshData);
  fs.symlinkSync(externalRoot, freshData, 'junction');
  try {
    const externalAcl = acl(externalRoot);
    assert.equal(prepareData(freshRoot, 'all'), 2, 'a data junction is not granted permissions');
    assert.equal(acl(externalRoot), externalAcl);
    checkBusinessFiles();
  } finally {
    fs.unlinkSync(freshData);
  }
  writeFiles(freshRoot, ['data/existing.db']);
  const child = path.join(freshData, 'existing.db');
  const parentAcl = acl(freshRoot);
  const childContent = fs.readFileSync(child);
  const inheritedModify = /\(A;ID;0x1301bf;;;(?:BU|S-1-5-32-545)\)/i;
  assert.doesNotMatch(acl(child), inheritedModify);
  assert.equal(prepareData(freshRoot, 'all'), 0, 'machine install grants access to its data directory');
  assert.match(acl(freshData), /\(A;OICI;0x1301bf;;;(?:BU|S-1-5-32-545)\)/i, 'inheritable Users Modify ACE');
  assert.match(acl(child), inheritedModify, 'existing file inherits Users Modify');
  assert.deepEqual(fs.readFileSync(child), childContent);
  assert.equal(acl(freshRoot), parentAcl, 'permission grant is scoped to data');

  await t.test('machine ACL refuses a junction swapped in after the path checks', () => {
    const externalAcl = acl(externalRoot);
    fs.symlinkSync(externalRoot, path.join(freshRoot, 'data-junction'), 'junction');
    const result = prepareData(freshRoot, 'all', true);
    try {
      assert.ok(fs.lstatSync(freshData).isSymbolicLink(), 'probe installed its junction before the grant');
      assert.equal(acl(externalRoot), externalAcl, 'the junction target ACL did not change');
      assert.equal(result, 2, 'only the checked directory handle may receive the grant');
      checkBusinessFiles();
    } finally {
      if (fs.lstatSync(freshData, { throwIfNoEntry: false })?.isSymbolicLink()) fs.unlinkSync(freshData);
    }
  });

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

  await t.test('pre-rename uninstaller binding', async t => {
    const legacy = 'Uninstall 精诚电机声学检测系统.exe';
    const other = 'Uninstall other.exe';
    writeFiles(installRoot, [legacy, other]);
    writeFiles(root, [legacy]);
    t.after(() => {
      for (const name of [legacy, other]) fs.unlinkSync(path.join(installRoot, name));
    });

    const bindingFor = (directory, filename, mode = '/currentuser') => {
      const registered = `"${path.join(directory, filename)}" ${mode}`;
      return {
        JINGCHEN_TEST_REGISTERED: registered, JINGCHEN_TEST_RECORDED: registered,
        JINGCHEN_TEST_DIGEST: hashes(directory, [filename])[0].toUpperCase(),
      };
    };
    const legacyBinding = bindingFor(installRoot, legacy);
    const caseChangedCommand = legacyBinding.JINGCHEN_TEST_REGISTERED.replace('.exe"', '.EXE"');
    for (const [name, env, status] of [
      ['accepts the exact legacy command and SHA-256', legacyBinding, 0],
      ['rejects the wrong scope', bindingFor(installRoot, legacy, '/allusers'), 2],
      ['rejects the legacy filename in another directory', bindingFor(root, legacy), 2],
      ['rejects an unrecognized filename with its own valid binding', bindingFor(installRoot, other), 2],
      ['rejects a case-changed legacy filename', {
        ...legacyBinding, JINGCHEN_TEST_REGISTERED: caseChangedCommand, JINGCHEN_TEST_RECORDED: caseChangedCommand,
      }, 2],
      ['rejects a case-changed recorded command', { ...legacyBinding, JINGCHEN_TEST_RECORDED: caseChangedCommand }, 2],
      ['rejects a case-changed recorded digest', {
        ...legacyBinding, JINGCHEN_TEST_DIGEST: legacyBinding.JINGCHEN_TEST_DIGEST.toLowerCase(),
      }, 2],
    ]) {
      await t.test(name, () => assert.equal(verifyBinding(env), status));
    }
    await t.test('rejects tampered legacy bytes', () => {
      fs.writeFileSync(path.join(installRoot, legacy), 'replaced unsafe legacy uninstaller');
      assert.equal(verifyBinding(legacyBinding), 2);
    });
  });

  await t.test('install preflight refuses a data file or junction before payload work', () => {
    const data = path.join(installRoot, 'data');
    const heldData = path.join(root, 'original data');
    const before = hashes(installRoot, owned);
    fs.renameSync(data, heldData);
    try {
      for (const kind of ['file', 'junction']) {
        if (kind === 'file') fs.writeFileSync(data, 'not a directory');
        else fs.symlinkSync(externalRoot, data, 'junction');
        try {
          const result = install();
          assert.equal(fs.existsSync(path.join(installRoot, 'probe-payload-ran')), false, kind);
          assert.equal(result, 2, kind);
          assert.deepEqual(hashes(installRoot, owned), before);
        } finally {
          fs.unlinkSync(data);
        }
      }
    } finally {
      fs.renameSync(heldData, data);
    }
    checkBusinessFiles();
  });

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
    [`${product}.exe`, 2], ['精诚电机声学检测系统.exe', 2], ['JINGCHEN-BACKEND.EXE', 2], ['精成电机.exe', 2], ['精成电机-copy.exe', 0],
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
