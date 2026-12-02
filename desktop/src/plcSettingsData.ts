import { dictionary } from './analysisData';

export const plcNumberFields = [
  { key: 'rack', label: '机架号', min: 0, max: 7 },
  { key: 'slot', label: '槽号', min: 0, max: 31 },
  { key: 'db_number', label: '数据块号', min: 0, max: 65535 },
  { key: 'poll_interval_ms', label: '轮询间隔（毫秒）', min: 1, max: Number.MAX_SAFE_INTEGER },
  { key: 'reconnect_interval_ms', label: '重连间隔（毫秒）', min: 1, max: Number.MAX_SAFE_INTEGER },
] as const;

const handshake = [
  ['start_signal_offset', '启动位地址', 'bit'], ['res_finish_signal_offset', '完成位地址', 'bit'],
  ['res_testing_signal_offset', '测试中位地址', 'bit'], ['rotation_speed_offset', '转速地址', 'real'],
  ['sn_code_offset', 'SN 地址', 'text'], ['product_model_offset', '型号地址', 'text'],
] as const;
const result = [
  ['res_result_offset', '结果位地址', 'bit'], ['res_error_code_offset', '异常代码地址', 'text'],
  ['res_sn_code_offset', '结果 SN 地址', 'text'], ['res_product_model_offset', '结果型号地址', 'text'],
] as const;
const measurements = [
  ['res_spl_offset', '声压级地址', 'real'], ['res_vibrate_data_offset', '振动值地址', 'real'],
  ['res_score_offset', '评分地址', 'real'], ['res_loudness_offset', '响度地址', 'real'], ['res_ai_score_offset', 'AI 评分地址', 'real'],
] as const;
const auxiliary = [
  ['current_value_offset', '电流地址', 'real'],
  ['res_spl_limit_up_offset', '声压级上限地址', 'real'], ['res_spl_limit_down_offset', '声压级下限地址', 'real'],
  ['res_loudness_limit_up_offset', '响度上限地址', 'real'], ['res_loudness_limit_down_offset', '响度下限地址', 'real'],
  ['res_vibrate_limit_up_offset', '振动值上限地址', 'real'], ['res_vibrate_limit_down_offset', '振动值下限地址', 'real'],
  ['res_ai_score_limit_down_offset', 'AI 评分下限地址', 'real'],
] as const;

export const plcOffsetGroups = [
  { label: '工单与握手', fields: handshake }, { label: '结果回写', fields: result },
  { label: '测量结果地址', fields: measurements, collapsed: true }, { label: '电流与限值地址', fields: auxiliary, collapsed: true },
] as const;

const addressFields = [...handshake, ...result, ...measurements, ...auxiliary];
type NumberKey = typeof plcNumberFields[number]['key'];
export type AddressKey = typeof addressFields[number][0];
type Offsets<T> = Partial<Record<AddressKey, T>>;
type Profile = { name: string; ip: string; offsets: Offsets<string | null>; connect_on_startup?: boolean | null } & Record<NumberKey, number>;
export type PlcDraft = { name: string; ip: string; offsets: Offsets<string>; connect_on_startup?: boolean | null } & Record<NumberKey, string>;
export type PlcProfileSummary = { plc_id: string; name: string; ip: string };
export type PlcProfileStatus = { plc_id: string; revision: string; binding_count: number; profile: Profile };

export const plcLinkLabels = {
  connecting: '正在连接或重连', connected: '已连接', disconnecting: '正在断开', disconnected: '未连接', factory: '由测试页监听',
} as const;
export type PlcLink = { phase: keyof typeof plcLinkLabels; detail: string | null };

export const newPlcDraft: PlcDraft = {
  name: '', ip: '', rack: '0', slot: '1', db_number: '1', poll_interval_ms: '200', reconnect_interval_ms: '3000', offsets: {},
};

export function isPlcId(value: unknown): value is string {
  return typeof value === 'string' && /^[1-9]\d{0,18}$/.test(value) && BigInt(value) <= 9_223_372_036_854_775_807n;
}

export function isPlcRevision(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0 && value.length <= 256;
}

export function readPlcProfiles(raw: unknown): PlcProfileSummary[] | null {
  const rows = dictionary(raw)?.profiles;
  if (!Array.isArray(rows)) return null;
  const profiles: PlcProfileSummary[] = [];
  const seen = new Set<string>();
  for (const row of rows) {
    const value = dictionary(row);
    if (!value || !isPlcId(value.plc_id) || typeof value.name !== 'string' || typeof value.ip !== 'string' || seen.has(value.plc_id)) return null;
    seen.add(value.plc_id);
    profiles.push({ plc_id: value.plc_id, name: value.name, ip: value.ip });
  }
  return profiles;
}

export function readPlcLink(raw: unknown, plcId: string): PlcLink | null {
  const value = dictionary(raw);
  if (!value || !Array.isArray(value.links) || !(value.detail === null || typeof value.detail === 'string')) return null;
  let selected: PlcLink | undefined;
  const seen = new Set<string>();
  for (const rawLink of value.links) {
    const link = dictionary(rawLink);
    if (!link || !isPlcId(link.plc_id) || seen.has(link.plc_id) || typeof link.phase !== 'string'
      || !Object.hasOwn(plcLinkLabels, link.phase) || !(link.detail === null || typeof link.detail === 'string')) return null;
    seen.add(link.plc_id);
    if (link.plc_id === plcId) selected = { phase: link.phase as PlcLink['phase'], detail: link.detail ?? value.detail };
  }
  return selected ?? { phase: 'disconnected', detail: value.detail };
}

export function parsePlcProfileStatus(raw: unknown, plcId: string): PlcProfileStatus | null {
  const value = dictionary(raw);
  const profile = dictionary(value?.profile);
  const offsets = dictionary(profile?.offsets);
  if (value?.plc_id !== plcId || !isPlcRevision(value.revision) || typeof value.binding_count !== 'number'
    || !Number.isSafeInteger(value.binding_count) || value.binding_count < 0 || !profile || !offsets
    || typeof profile.name !== 'string' || typeof profile.ip !== 'string'
    || (profile.connect_on_startup != null && typeof profile.connect_on_startup !== 'boolean')
    || plcNumberFields.some(({ key }) => !Number.isSafeInteger(profile[key]))) return null;
  const knownOffsets: Offsets<string | null> = {};
  for (const [field] of addressFields) {
    const address = offsets[field];
    if (address === undefined) continue;
    if (address !== null && typeof address !== 'string') return null;
    knownOffsets[field] = address;
  }
  return { plc_id: plcId, revision: value.revision, binding_count: value.binding_count,
    profile: { ...(profile as Profile), offsets: knownOffsets } };
}

export function draftFromPlc(profile: Profile): PlcDraft {
  const { name, ip, offsets } = profile;
  return { name, ip, offsets: Object.fromEntries(Object.entries(offsets).map(([key, value]) => [key, value ?? ''])),
    connect_on_startup: profile.connect_on_startup,
    rack: String(profile.rack), slot: String(profile.slot), db_number: String(profile.db_number),
    poll_interval_ms: String(profile.poll_interval_ms), reconnect_interval_ms: String(profile.reconnect_interval_ms) };
}

export function preparePlcDraft(draft: PlcDraft): { profile: Profile; error?: undefined } | { profile?: undefined; error: string } {
  const name = draft.name.trim();
  const ip = draft.ip.trim();
  if (!name || !ip) return { error: '请填写工位名称和 PLC 地址。' };
  for (const { key, label, min, max } of plcNumberFields) {
    const value = Number(draft[key]);
    if (!/^\d+$/.test(draft[key]) || !Number.isSafeInteger(value) || value < min || value > max) return { error: `${label}超出允许范围。` };
  }
  const offsets: Offsets<string | null> = {};
  for (const [field, label, kind] of addressFields) {
    // An omitted field retains an existing value on the backend. A cleared field sends null.
    const input = draft.offsets[field];
    if (input === undefined) continue;
    const value = input.trim();
    if (value) {
      const parts = /^(\d+)(?:\.(\d+))?$/.exec(value);
      const maxByte = kind === 'real' ? 0x1f_ffff - 3 : 0x1f_ffff;
      if (!parts || Number(parts[1]) > maxByte || (kind === 'bit' ? parts[2] === undefined || Number(parts[2]) > 7
        : parts[2] !== undefined && !/^0+$/.test(parts[2]))) {
        return { error: `${label}无效。${kind === 'bit' ? '请输入字节和 0 至 7 的位号，例如 0.0。' : '请输入字节地址，例如 20 或 20.0。'}` };
      }
    }
    offsets[field] = value || null;
  }
  return { profile: { name, ip, offsets, rack: Number(draft.rack), slot: Number(draft.slot), db_number: Number(draft.db_number),
    ...(typeof draft.connect_on_startup === 'boolean' && { connect_on_startup: draft.connect_on_startup }),
    poll_interval_ms: Number(draft.poll_interval_ms), reconnect_interval_ms: Number(draft.reconnect_interval_ms) } };
}
