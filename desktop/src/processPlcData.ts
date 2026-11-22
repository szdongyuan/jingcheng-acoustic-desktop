import { dictionary } from './analysisData';
import { isPlcRevision } from './plcSettingsData';

export const processConnectionFields = [
  ['process_ip', '工艺 PLC 地址'],
  ['process_db_number', '数据块号'],
  ['process_reconnect_interval_ms', '重连间隔（毫秒）'],
] as const;

export const processOffsetFields = [
  ['load_cw_scan_offset', '加载 CW 扫描'],
  ['load_cw_load_offset', '加载 CW Load'],
  ['load_pause_offset', '加载停顿'],
  ['load_ccw_scan_offset', '加载 CCW 扫描'],
  ['load_ccw_load_offset', '加载 CCW Load'],
  ['load_to_noload_waiting_time_offset', '负载到空载等待时间'],
  ['switch_sound_cw_1_offset', '切换音 CW 1'],
  ['switch_sound_ccw_1_offset', '切换音 CCW 1'],
  ['switch_sound_cw_2_offset', '切换音 CW 2'],
  ['switch_sound_ccw_2_offset', '切换音 CCW 2'],
  ['noload_cw_offset', '空载 CW'],
  ['noload_pause_offset', '空载停顿'],
  ['noload_ccw_offset', '空载 CCW'],
] as const;

type ConnectionKey = typeof processConnectionFields[number][0];
type OffsetKey = typeof processOffsetFields[number][0];
export type ProcessSettings = Record<ConnectionKey, string> & { offsets: Record<OffsetKey, string> };
export type ProcessSnapshot = { revision: string; settings: ProcessSettings; detail: string | null };
type ProcessValues = Partial<Record<OffsetKey, number>>;
export type ProcessReadKey = { revision: string; request_id: string };
export type ProcessRead = ProcessReadKey & (
  { phase: 'reading' } | { phase: 'complete'; values: ProcessValues } | { phase: 'failed'; detail: string | null }
);

export const processLinkLabels = {
  disconnected: '未连接', connecting: '连接中', connected: '已连接', reconnecting: '重连中', unavailable: '不可用', closing: '正在关闭',
} as const;

export type ProcessLink = { phase: keyof typeof processLinkLabels; detail: string | null; requested: boolean; revision: string | null };

export function readProcessLink(raw: unknown): ProcessLink | null {
  const value = dictionary(raw);
  if (!value || typeof value.phase !== 'string' || !Object.hasOwn(processLinkLabels, value.phase)
    || typeof value.requested !== 'boolean' || (value.detail !== null && typeof value.detail !== 'string')
    || (value.revision !== null && !isPlcRevision(value.revision))) return null;
  return { phase: value.phase as ProcessLink['phase'], requested: value.requested, revision: value.revision, detail: value.detail };
}

export function readProcessSnapshot(raw: unknown): ProcessSnapshot | null {
  const value = dictionary(raw);
  const settings = dictionary(value?.settings);
  const offsets = dictionary(settings?.offsets);
  if (!value || !isPlcRevision(value.revision) || !settings || !offsets
    || (value.detail != null && typeof value.detail !== 'string')) return null;
  const connection = {} as Record<ConnectionKey, string>;
  for (const [key] of processConnectionFields) {
    if (typeof settings[key] !== 'string') return null;
    connection[key] = settings[key];
  }
  const addresses = {} as Record<OffsetKey, string>;
  for (const [key] of processOffsetFields) {
    if (typeof offsets[key] !== 'string') return null;
    addresses[key] = offsets[key];
  }
  return { revision: value.revision, detail: value.detail ?? null, settings: { ...connection, offsets: addresses } };
}

export function changedProcessSettings(saved: ProcessSettings, draft: ProcessSettings) {
  const patch: Partial<Record<ConnectionKey, string>> & { offsets?: Partial<Record<OffsetKey, string>> } = {};
  for (const [key] of processConnectionFields) {
    if (draft[key] !== saved[key]) patch[key] = draft[key];
  }
  const offsets: Partial<Record<OffsetKey, string>> = {};
  for (const [key] of processOffsetFields) {
    if (draft.offsets[key] !== saved.offsets[key]) offsets[key] = draft.offsets[key];
  }
  if (Object.keys(offsets).length) patch.offsets = offsets;
  return patch;
}

export function readProcessValues(raw: unknown, key: ProcessReadKey): ProcessRead | null {
  const value = dictionary(raw);
  if (!value || value.revision !== key.revision || value.request_id !== key.request_id) return null;
  if (value.phase === 'reading' && value.values == null) return { ...key, phase: 'reading' };
  if (value.phase === 'failed' && value.values == null && (value.detail === null || typeof value.detail === 'string')) {
    return { ...key, phase: 'failed', detail: value.detail };
  }
  const values = dictionary(value.values);
  if (value.phase !== 'complete' || !values) return null;
  const result: ProcessValues = {};
  for (const [field] of processOffsetFields) {
    if (!Object.hasOwn(values, field)) continue;
    const measurement = values[field];
    if (typeof measurement !== 'number' || !Number.isFinite(measurement)) return null;
    result[field] = measurement;
  }
  return Object.keys(result).length === Object.keys(values).length ? { ...key, phase: 'complete', values: result } : null;
}
