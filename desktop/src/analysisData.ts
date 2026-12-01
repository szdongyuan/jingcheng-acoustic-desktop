import type { AnalysisSample } from './AnalysisCharts';

export type Waveform = { time: number[]; low: number[]; high: number[] };
export type ColorScaleDb = readonly [min: number, max: number];
export type QuantizedGrid = { cols: number; rows: number; minDb: number; maxDb: number; data: Uint8Array };
export type TimeFrequency = {
  // Quantized STFTs leave the legacy levels matrix empty.
  times: number[]; frequencies: number[]; levels: AnalysisSample[][]; unit: string;
  colorScaleDb?: ColorScaleDb; quantized?: QuantizedGrid;
};

export function dictionary(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : null;
}

export function finite(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

export function axis(value: unknown, limit = Infinity): number[] | null {
  return Array.isArray(value) && value.length > 0 && value.length <= limit && value.every(finite) ? value : null;
}

export function samples(value: unknown, expectedCount: number): AnalysisSample[] | null {
  return Array.isArray(value) && value.length === expectedCount && value.every(point => point === null || finite(point)) ? value : null;
}

export function parseWaveform(raw: unknown, limit = Infinity): Waveform | null {
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > limit) return null;
  const time: number[] = [];
  const low: number[] = [];
  const high: number[] = [];
  for (const item of raw) {
    const point = dictionary(item);
    if (!point || !finite(point.time_sec) || !finite(point.min) || !finite(point.max) || point.min > point.max) return null;
    time.push(point.time_sec);
    low.push(point.min);
    high.push(point.max);
  }
  return { time, low, high };
}

export function parseStft(raw: unknown, unit = 'dB', limits?: { times: number; frequencies: number }): TimeFrequency | null {
  const data = dictionary(raw);
  if (!data) return null;
  const times = axis(data.times_sec, limits?.times);
  const frequencies = axis(data.frequencies_hz, limits?.frequencies);
  if (!times || !frequencies || !Array.isArray(data.levels_db) || data.levels_db.length !== frequencies.length) return null;
  const levels = data.levels_db.map(row => samples(row, times.length));
  const scale = data.color_scale_db;
  const colorScaleDb = Array.isArray(scale) && scale.length === 2 && finite(scale[0]) && finite(scale[1])
    && scale[0] >= -300 && scale[1] <= 300 && scale[0] < scale[1] ? [scale[0], scale[1]] as const : undefined;
  return levels.every(row => row !== null) && levels.some(row => row.some(point => point !== null))
    ? { times, frequencies, levels, unit, colorScaleDb }
    : null;
}

const maxStftCells = 16_777_216;
const maxStftBase64 = 12 * 1024 * 1024;
const base64Alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';

export async function decodeZlibBase64Bounded(b64: string, expectedBytes: number): Promise<Uint8Array> {
  if (!Number.isInteger(expectedBytes) || expectedBytes < 1 || expectedBytes > maxStftCells) {
    throw new Error('STFT 解压长度无效。');
  }
  if (typeof b64 !== 'string' || !b64.length || b64.length > maxStftBase64 || b64.length % 4 !== 0) {
    throw new Error('STFT Base64 数据无效。');
  }
  const padding = b64.endsWith('==') ? 2 : b64.endsWith('=') ? 1 : 0;
  const end = b64.length - padding;
  if (/[^A-Za-z0-9+/]/.test(b64.slice(0, end))
    || (padding && (base64Alphabet.indexOf(b64[end - 1]) & (padding === 2 ? 15 : 3)))) {
    throw new Error('STFT Base64 数据无效。');
  }
  const binary = atob(b64);
  const compressed = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) compressed[i] = binary.charCodeAt(i);

  if (typeof DecompressionStream === 'undefined') {
    // Node/jsdom only; the Electron renderer uses the web stream and has no Node access.
    const moduleName = 'node:zlib';
    const { inflateSync }: { inflateSync(data: Uint8Array, options: { maxOutputLength: number; info: true }): {
      buffer: Uint8Array; engine: { bytesWritten: number };
    } } = await import(/* @vite-ignore */ moduleName);
    const { buffer, engine } = inflateSync(compressed, { maxOutputLength: expectedBytes, info: true });
    if (buffer.byteLength !== expectedBytes || engine.bytesWritten !== compressed.byteLength) {
      throw new Error('STFT 压缩数据长度不匹配。');
    }
    return new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength);
  }

  // Even one input write can expand substantially. Use smaller slices for tiny output
  // budgets and let the decompressor's backpressure pace the source.
  const chunkBytes = Math.min(4096, Math.max(256, expectedBytes));
  let offset = 0;
  const input = new ReadableStream<BufferSource>({
    pull(controller) {
      const end = Math.min(offset + chunkBytes, compressed.length);
      controller.enqueue(compressed.subarray(offset, end));
      offset = end;
      if (offset === compressed.length) controller.close();
    },
  }, { highWaterMark: 0 });
  const reader = input.pipeThrough(new DecompressionStream('deflate')).getReader();
  const output = new Uint8Array(expectedBytes);
  let written = 0;
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      if (value.byteLength > expectedBytes - written) {
        void reader.cancel().catch(() => { /* The length error below is the actionable failure. */ });
        throw new Error('STFT 解压数据超过预期长度。');
      }
      output.set(value, written);
      written += value.byteLength;
    }
  } finally {
    reader.releaseLock();
  }
  if (written !== expectedBytes) throw new Error('STFT 解压数据长度不匹配。');
  return output;
}

export type HistoricalStftIdentity = { runId: string; attemptId: string; sourceChannel: number };

type QuantizedStftTile = {
  colOffset: number; cols: number; nextColOffset: number | null; levels: string;
  metadata: {
    rows: number; totalCols: number; timeStart: number; timeStep: number; freqStart: number; freqStep: number;
    minDb: number; maxDb: number; unit: string; winLength: number; hop: number; colorScaleDb?: ColorScaleDb;
  };
};

export function matchesHistoricalStftIdentity(reply: Record<string, unknown>, expected: HistoricalStftIdentity): boolean {
  return reply.run_id === expected.runId && reply.attempt_id === expected.attemptId && reply.source_channel === expected.sourceChannel;
}

function stftInteger(value: unknown, min: number, max: number): value is number {
  return finite(value) && Number.isInteger(value) && value >= min && value <= max;
}

function validStftAxis(start: number, step: number, count: number): boolean {
  if (start < 0 || step <= 0) return false;
  const last = start + (count - 1) * step;
  return Number.isFinite(last) && (count === 1 || (start + step > start && last > start + (count - 2) * step));
}

function parseTile(raw: unknown, expectedOffset: number, unit: unknown, scale: unknown): QuantizedStftTile {
  const tile = dictionary(raw);
  if (!tile) throw new Error('STFT 分块无效。');
  const { col_offset: colOffset, cols, total_cols: totalCols, rows,
    time_start_sec: timeStart, time_step_sec: timeStep, freq_start_hz: freqStart, freq_step_hz: freqStep,
    data_min_db: minDb, data_max_db: maxDb, win_length: winLength, hop, levels_u8_zlib_b64: levels } = tile;
  if (!stftInteger(rows, 1, 2049) || !stftInteger(totalCols, 1, 8192) || rows * totalCols > maxStftCells
    || !stftInteger(colOffset, 0, totalCols - 1) || colOffset !== expectedOffset
    || !stftInteger(cols, 1, totalCols - colOffset)) throw new Error('STFT 分块尺寸或偏移无效。');
  const endOffset = colOffset + cols;
  const nextColOffset = endOffset === totalCols ? null : endOffset;
  if (tile.next_col_offset !== nextColOffset) throw new Error('STFT 后续分块偏移无效。');
  if (!finite(timeStart) || !finite(timeStep) || !validStftAxis(timeStart, timeStep, totalCols)
    || !finite(freqStart) || !finite(freqStep) || !validStftAxis(freqStart, freqStep, rows)
    || !finite(minDb) || !finite(maxDb) || minDb > maxDb || !Number.isFinite(maxDb - minDb)
    || !finite(winLength) || ![256, 512, 1024, 2048, 4096].includes(winLength) || !stftInteger(hop, 64, winLength)
    || typeof unit !== 'string' || !unit.trim() || unit.length > 64 || typeof levels !== 'string') {
    throw new Error('STFT 分块元数据无效。');
  }
  let colorScaleDb: ColorScaleDb | undefined;
  if (scale !== null) {
    if (!Array.isArray(scale) || scale.length !== 2 || !finite(scale[0]) || !finite(scale[1])
      || scale[0] >= scale[1] || !Number.isFinite(scale[1] - scale[0])) throw new Error('STFT 色阶无效。');
    colorScaleDb = [scale[0], scale[1]];
  }
  return { colOffset, cols, nextColOffset, levels,
    metadata: { rows, totalCols, timeStart, timeStep, freqStart, freqStep, minDb, maxDb, unit, winLength, hop, colorScaleDb } };
}

export function parseQuantizedStftTile(raw: unknown, expected: HistoricalStftIdentity, expectedOffset: number): QuantizedStftTile {
  const reply = dictionary(raw);
  const tile = dictionary(reply?.stft);
  if (!reply || reply.status !== 'ready' || !matchesHistoricalStftIdentity(reply, expected) || tile?.encoding !== 'u8_zlib_b64') {
    throw new Error('STFT 响应标识或编码无效。');
  }
  return parseTile(tile, expectedOffset, tile.unit, tile.color_scale_db);
}

/** Only returns a grid after every contiguous, frequency-major tile has been decoded. */
export async function assembleQuantizedStftTiles(tiles: Iterable<QuantizedStftTile> | AsyncIterable<QuantizedStftTile>): Promise<TimeFrequency> {
  let metadata: QuantizedStftTile['metadata'] | undefined;
  let grid: Uint8Array | undefined;
  let offset = 0;
  for await (const tile of tiles) {
    if (tile.colOffset !== offset) throw new Error('STFT 分块不连续。');
    const m = tile.metadata;
    const previous = metadata;
    if (previous) {
      const keys = ['rows', 'totalCols', 'timeStart', 'timeStep', 'freqStart', 'freqStep', 'minDb', 'maxDb', 'unit', 'winLength', 'hop'] as const;
      if (keys.some(key => previous[key] !== m[key]) || previous.colorScaleDb?.[0] !== m.colorScaleDb?.[0]
        || previous.colorScaleDb?.[1] !== m.colorScaleDb?.[1]) throw new Error('STFT 分块元数据不一致。');
    } else metadata = m;
    const decoded = await decodeZlibBase64Bounded(tile.levels, m.rows * tile.cols);
    if (tile.cols === m.totalCols) grid = decoded;
    else {
      grid ??= new Uint8Array(m.rows * m.totalCols);
      for (let y = 0; y < m.rows; y++) grid.set(decoded.subarray(y * tile.cols, (y + 1) * tile.cols), y * m.totalCols + offset);
    }
    offset += tile.cols;
  }
  if (!metadata || !grid || offset !== metadata.totalCols) throw new Error('STFT 分块不完整。');
  const { rows, totalCols: cols, timeStart, timeStep, freqStart, freqStep, minDb, maxDb, unit, colorScaleDb } = metadata;
  return { times: Array.from({ length: cols }, (_, i) => timeStart + i * timeStep),
    frequencies: Array.from({ length: rows }, (_, i) => freqStart + i * freqStep),
    levels: [], unit, colorScaleDb, quantized: { rows, cols, minDb, maxDb, data: grid } };
}

/** Decode one channel of the legacy test.analysis_status response after stft_state becomes ready. */
export async function decodeLegacyAnalysisStft(raw: unknown, sourceChannel: number): Promise<TimeFrequency | null> {
  const status = dictionary(raw);
  if (status?.stft_state !== 'ready') return null;
  const channels = dictionary(status.stft);
  if (!channels) throw new Error('STFT 通道数据无效。');
  if (!Object.hasOwn(channels, sourceChannel)) return null;
  const channel = dictionary(channels[sourceChannel]);
  const tile = parseTile(channel?.tile, 0, channel?.unit, channel?.color_scale_db);
  return assembleQuantizedStftTiles([tile]);
}
