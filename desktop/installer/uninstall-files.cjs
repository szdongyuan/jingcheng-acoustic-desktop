const { readdir, writeFile } = require('node:fs/promises');
const path = require('node:path');

// Compile the packed file list into the uninstaller. An installed file cannot
// change which paths the uninstaller considers part of the application.
module.exports = async function writeUninstallFiles({ appOutDir, outDir, electronPlatformName, targets }) {
  if (electronPlatformName !== 'win32' || !targets.some(target => target.name === 'nsis')) return;

  const directories = [];
  const files = [];
  async function collect(directory, relative = '') {
    const children = await readdir(directory, { withFileTypes: true });
    for (const child of children.sort((a, b) => a.name.localeCompare(b.name, 'en'))) {
      if (/[\\/:*?"<>|$\x00-\x1f]/u.test(child.name)) {
        throw new Error(`Unsupported NSIS package file name: ${child.name}`);
      }
      const name = relative ? path.win32.join(relative, child.name) : child.name;
      if (child.isDirectory()) {
        directories.push(name);
        await collect(path.join(directory, child.name), name);
      } else if (child.isFile()) {
        files.push(name);
      } else {
        throw new Error(`Unsupported NSIS package entry: ${name}`);
      }
    }
  }
  await collect(appOutDir);

  // The production app stores recordings and its database in data/.
  if ([...directories, ...files].some(name => /^data(?:\\|$)/i.test(name))) {
    throw new Error('The installer payload must keep the data directory available for existing recordings');
  }
  const output = path.join(outDir, 'uninstall-files.nsh');
  const installedPath = name => `"$INSTDIR\\${name}"`;
  const script = [
    '!macro jcCheckOwnedDirectories',
    '  !insertmacro jcRequirePlainDirectory "$INSTDIR"',
    ...directories.map(name => `  !insertmacro jcRequirePlainDirectory ${installedPath(name)}`),
    '!macroend',
    '!macro jcDeleteOwnedPayload',
    ...files.map(name => `  !insertmacro jcDeleteOwnedFile ${installedPath(name)}`),
    ...directories.reverse().map(name => `  RMDir ${installedPath(name)}`),
    '!macroend',
  ];
  await writeFile(output, script.join('\n') + '\n', 'utf8');
  process.env.JINGCHEN_NSIS_UNINSTALL_FILES = output;
};
