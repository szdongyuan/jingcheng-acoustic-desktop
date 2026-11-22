import { app, clipboard, dialog, nativeImage, type BrowserWindow } from 'electron';
import { constants } from 'node:fs';
import { copyFile, link, mkdtemp, open, rmdir, unlink } from 'node:fs/promises';
import path from 'node:path';

const maxBytes = 16 * 1024 * 1024;
const pngSignature = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]);

function pngBytes(raw: unknown): Buffer {
  if (!(raw instanceof Uint8Array) || raw.byteLength < 33 || raw.byteLength > maxBytes) {
    throw new Error('图表图片为空或超出大小限制。');
  }
  const bytes = Buffer.from(raw);
  if (!bytes.subarray(0, 8).equals(pngSignature) || bytes.readUInt32BE(8) !== 13
    || bytes.toString('ascii', 12, 16) !== 'IHDR') {
    throw new Error('图表图片格式无效。');
  }
  const width = bytes.readUInt32BE(16);
  const height = bytes.readUInt32BE(20);
  if (!width || !height || width > 8192 || height > 8192 || width * height > 16_000_000) {
    throw new Error('图表图片尺寸超出限制。');
  }
  return bytes;
}

function csvBytes(raw: unknown): Buffer {
  if (typeof raw !== 'string' || !raw || Buffer.byteLength(raw) > maxBytes - 3) {
    throw new Error('图表数据为空或超出大小限制。');
  }
  return Buffer.from(`\uFEFF${raw}`);
}

async function saveNewFile(destination: string, bytes: Buffer) {
  const directory = await mkdtemp(path.join(path.dirname(destination), '.jingchen-chart-'));
  const staged = path.join(directory, 'output');
  try {
    const file = await open(staged, 'wx');
    try {
      await file.writeFile(bytes);
      await file.sync();
    } finally {
      await file.close();
    }
    try {
      await link(staged, destination);
    } catch (error) {
      // Removable file systems may support exclusive copy but lack hard links.
      const code = (error as NodeJS.ErrnoException)?.code;
      if (code !== 'ENOTSUP' && code !== 'EOPNOTSUPP' && code !== 'EPERM' && code !== 'EXDEV') throw error;
      await copyFile(staged, destination, constants.COPYFILE_EXCL);
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException)?.code === 'EEXIST') {
      throw new Error('同名文件已存在，请选择其他文件名。');
    }
    throw error;
  } finally {
    await unlink(staged).catch(() => {});
    await rmdir(directory).catch(() => {});
  }
}

export async function writeChartOutput(owner: BrowserWindow, raw: unknown): Promise<{ canceled: boolean }> {
  if (!raw || typeof raw !== 'object') throw new Error('图表操作无效。');
  const { action, label, content } = raw as Record<string, unknown>;
  if (action === 'copy_png') {
    const image = nativeImage.createFromBuffer(pngBytes(content));
    if (image.isEmpty()) throw new Error('无法读取图表图片。');
    clipboard.writeImage(image);
    return { canceled: false };
  }
  if (action !== 'save_png' && action !== 'save_csv') throw new Error('图表操作无效。');
  const extension = action === 'save_png' ? 'png' : 'csv';
  const bytes = action === 'save_png' ? pngBytes(content) : csvBytes(content);
  const name = typeof label === 'string' ? label.slice(0, 70).replace(/[<>:"/\\|?*\u0000-\u001f]/g, '_').trim() : '';
  const selected = await dialog.showSaveDialog(owner, {
    title: action === 'save_png' ? '保存图表图片' : '导出图表数据',
    defaultPath: path.join(app.getPath('downloads'), `分析图${name ? `-${name}` : ''}.${extension}`),
    filters: [{ name: extension.toUpperCase(), extensions: [extension] }],
  });
  if (selected.canceled || owner.isDestroyed()) return { canceled: true };
  if (!selected.filePath || !path.isAbsolute(selected.filePath)
    || path.extname(selected.filePath).toLowerCase() !== `.${extension}`) {
    throw new Error(`请选择扩展名为 .${extension} 的文件。`);
  }
  await saveNewFile(selected.filePath, bytes);
  return { canceled: false };
}
