import {
  DEFAULT_CARD_V_PEAK,
  DEFAULT_SENSITIVITY_MV_PA,
  chainFullScaleSpl,
  correctionDbFromPhysical,
  sanitizeDeviceText,
  sensitivityMvPaFromCorrectionDb,
} from './audioReadings';

export type InputHost = 'Wasapi' | 'Asio' | 'Dyblue';
export type DyblueInputType = 'IEPE' | 'SingleEnded' | 'Differential';
export type InputFormat = { channels: number; min_sample_rate: number; max_sample_rate: number; sample_format: string };
export type InputDevice = { host: InputHost; id: string; name: string; formats: InputFormat[] };
export type ManagedChannel = { channel_index: number; trusted: boolean; correction_db: number | null; standard_spl?: number | null };
export type ManagedChannelRange = ManagedChannel & {
  full_scale_v_peak: number;
  channel_calibration_revision: number;
  input_type?: DyblueInputType;
  workbench_conflict?: boolean;
};
export type ManagedInputAsset = {
  hardware_id: string;
  hardware_revision: string;
  calibration_revision: string;
  alias: string;
  descriptor: { device_name: string; hostapi_name: string; sample_rate_hz: number; input_channels: number };
  calibration: { channels: ManagedChannel[] };
  in_use?: boolean;
  channel_ranges?: ManagedChannelRange[];
  dyblue_channel_ranges?: ManagedChannelRange[];
};
export type ManagedInput = ManagedInputAsset;
export type NativeBinding = {
  hardware_id: string;
  hardware_revision: string;
  binding_revision: string;
  host: InputHost;
  device_id: string;
  device_name: string;
  sample_rate_hz: number;
  channel_count: number;
  sample_formats: string[];
};
export type BindingState = {
  state: 'unbound' | 'bound' | 'stale';
  binding: NativeBinding | null;
  binding_revision: string | null;
  detail?: string;
};
export type BindingStatus = { pending: true } | { pending: false; result: BindingState } | { pending: false; error: string };

export type CalibrationSource = 'default' | 'manual' | 'acoustic_capture' | null;

export type ChannelRow = {
  id: string;
  name: string;
  enabled: boolean;
  protocol: InputHost;
  hardware_id: string | null;
  device_id: string | null;
  device_name: string | null;
  physical_channel: number;
  sample_rate: number | null;
  full_scale_v_peak: number | null;
  input_type?: DyblueInputType | null;
  sensitivity_mv_pa: number | null;
  calibration_source: CalibrationSource;
  last_calibrated_at_ms: number | null;
  sensor_notes: string;
};

export type WorkbenchDocument = {
  version: 1;
  known_hardware_ids: string[];
  rows: ChannelRow[];
};

export const SUPPORTED_FORMATS = new Set(['F32', 'F64', 'I8', 'I16', 'I24', 'I32', 'U8', 'U16', 'U24', 'U32']);
export const STANDARD_SAMPLE_RATES = [
  8000, 11025, 16000, 22050, 32000, 44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000,
];
export const DYBLUE_RANGE_OPTIONS_V = [10, 5, 2.5, 1, 0.5, 0.1, 0.02] as const;
export const DYBLUE_DEFAULT_RANGE_V = 10;
export const DYBLUE_INPUT_TYPE_OPTIONS = ['IEPE', 'SingleEnded', 'Differential'] as const;
export const DYBLUE_DEFAULT_INPUT_TYPE: DyblueInputType = 'IEPE';
export const DYBLUE_DEFAULT_SAMPLE_RATE = 51200;
export const DYBLUE_SAMPLE_RATES = [8000, 12800, 16000, 20480, 25600, 32000, 44100, 48000, 51200, 96000, 102400] as const;
export const WORKBENCH_STORAGE_KEY = 'jc-develop-channel-workbench:v1';

export function emptyWorkbench(): WorkbenchDocument {
  return { version: 1, known_hardware_ids: [], rows: [] };
}

export function exactNumber(value: unknown): value is string {
  return typeof value === 'string' && /^[1-9]\d{0,18}$/.test(value);
}

export function savedHost(name: string): InputHost | null {
  if (name === 'Windows WASAPI') return 'Wasapi';
  if (name === 'ASIO') return 'Asio';
  if (name === 'dyblue') return 'Dyblue';
  return null;
}

export function protocolLabel(host: InputHost): string {
  return host === 'Dyblue' ? 'dyblue' : host === 'Wasapi' ? 'WASAPI' : 'ASIO';
}

export function dyblueRangeLabel(volts: number): string {
  return volts >= 1 ? `±${volts} V` : `±${volts * 1000} mV`;
}

export function isDyblueInputType(value: unknown): value is DyblueInputType {
  return DYBLUE_INPUT_TYPE_OPTIONS.some(mode => mode === value);
}

export function dyblueInputTypeLabel(mode: DyblueInputType): string {
  return { IEPE: 'IEPE', SingleEnded: '单端电压', Differential: '差分电压' }[mode];
}

export function authoritativeInputTypeForAssetChannel(
  asset: ManagedInput, channelIndex: number, fallback?: DyblueInputType | null,
): DyblueInputType | null {
  if (savedHost(asset.descriptor.hostapi_name) !== 'Dyblue') return null;
  const ranges = asset.channel_ranges ?? asset.dyblue_channel_ranges;
  return ranges?.find(ch => ch.channel_index === channelIndex)?.input_type ?? fallback ?? DYBLUE_DEFAULT_INPUT_TYPE;
}

export function authoritativeRangeVForAssetChannel(asset: ManagedInput, channelIndex: number, fallback?: number): number {
  const ranges = asset.channel_ranges ?? asset.dyblue_channel_ranges;
  return ranges?.find(ch => ch.channel_index === channelIndex)?.full_scale_v_peak
    ?? (savedHost(asset.descriptor.hostapi_name) === 'Dyblue' ? DYBLUE_DEFAULT_RANGE_V : fallback ?? DEFAULT_CARD_V_PEAK);
}

export function supportedFormatsOf(device: InputDevice | undefined): InputFormat[] {
  return device?.formats.filter(format => format && SUPPORTED_FORMATS.has(format.sample_format)) ?? [];
}

export function maxChannelsFor(device: InputDevice | undefined, rate: number | null): number {
  const formats = supportedFormatsOf(device).filter(format =>
    rate === null || (format.min_sample_rate <= rate && rate <= format.max_sample_rate),
  );
  return formats.reduce((max, format) => Math.max(max, format.channels), 0);
}

export function supportedRatesForDevice(device: InputDevice | undefined, physicalChannel: number): number[] {
  const formats = supportedFormatsOf(device).filter(format => format.channels >= physicalChannel);
  if (!formats.length) return [];
  const candidates = device?.host === 'Dyblue' ? DYBLUE_SAMPLE_RATES : new Set([
    ...STANDARD_SAMPLE_RATES, ...formats.flatMap(format => [format.min_sample_rate, format.max_sample_rate]),
  ]);
  return [...candidates]
    .filter(rate => formats.some(format => format.min_sample_rate <= rate && rate <= format.max_sample_rate))
    .sort((a, b) => a - b);
}

export function pickDefaultRate(rates: number[]): number | null {
  if (!rates.length) return null;
  return rates.includes(48000) ? 48000 : rates[0];
}

export function readBinding(reply: BindingState, asset: ManagedInput): BindingState {
  if (!reply || (reply.binding_revision !== null && !exactNumber(reply.binding_revision))) {
    throw new Error('本机设备绑定版本无效');
  }
  if (reply.state === 'unbound' && reply.binding === null && reply.binding_revision === null) return reply;
  if (reply.state === 'stale' && reply.binding === null) {
    return {
      ...reply,
      detail: reply.detail ? sanitizeDeviceText(reply.detail) : undefined,
    };
  }
  const binding = reply.binding;
  if (
    reply.state !== 'bound' || !binding || reply.binding_revision === null
    || binding.binding_revision !== reply.binding_revision || binding.hardware_id !== asset.hardware_id
    || typeof binding.device_id !== 'string' || !binding.device_id
    || typeof binding.device_name !== 'string' || !binding.device_name
    || !Array.isArray(binding.sample_formats) || !binding.sample_formats.length
    || !binding.sample_formats.every(format => SUPPORTED_FORMATS.has(format))
  ) {
    throw new Error('本机设备绑定信息不完整，请重新确认');
  }
  if (
    binding.hardware_revision !== asset.hardware_revision
    || binding.host !== savedHost(asset.descriptor.hostapi_name)
    || binding.sample_rate_hz !== asset.descriptor.sample_rate_hz
    || binding.channel_count !== asset.descriptor.input_channels
  ) {
    return {
      state: 'stale',
      binding: null,
      binding_revision: reply.binding_revision,
      detail: '设备配置与系统设备绑定不一致，请重新确认绑定。',
    };
  }
  return reply;
}

export function parseWorkbenchDocument(raw: unknown): WorkbenchDocument {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return emptyWorkbench();
  const obj = raw as Record<string, unknown>;
  const known = Array.isArray(obj.known_hardware_ids)
    ? obj.known_hardware_ids.filter((id): id is string => typeof id === 'string' && id.length > 0)
    : [];
  const rawRows = Array.isArray(obj.rows) ? obj.rows : [];
  const rows: ChannelRow[] = [];
  for (const item of rawRows) {
    if (!item || typeof item !== 'object' || Array.isArray(item)) continue;
    const row = item as Record<string, unknown>;
    if (typeof row.id !== 'string' || !row.id) continue;
    const protocol: InputHost = row.protocol === 'Dyblue' || row.protocol === 'Asio' ? row.protocol : 'Wasapi';
    const fullScale = typeof row.full_scale_v_peak === 'number' && Number.isFinite(row.full_scale_v_peak) && row.full_scale_v_peak > 0
      ? row.full_scale_v_peak : protocol === 'Dyblue' ? DYBLUE_DEFAULT_RANGE_V : DEFAULT_CARD_V_PEAK;
    const sensitivity = typeof row.sensitivity_mv_pa === 'number' && Number.isFinite(row.sensitivity_mv_pa) && row.sensitivity_mv_pa > 0
      ? row.sensitivity_mv_pa
      : row.sensitivity_mv_pa === null ? null : DEFAULT_SENSITIVITY_MV_PA;
    const source: CalibrationSource = row.calibration_source === 'default' || row.calibration_source === 'manual'
      || row.calibration_source === 'acoustic_capture' ? row.calibration_source : null;
    rows.push({
      id: row.id,
      name: typeof row.name === 'string' && row.name.trim() ? row.name : '输入',
      enabled: row.enabled !== false,
      protocol,
      hardware_id: typeof row.hardware_id === 'string' && exactNumber(row.hardware_id) ? row.hardware_id : null,
      device_id: typeof row.device_id === 'string' && row.device_id ? row.device_id : null,
      device_name: typeof row.device_name === 'string' && row.device_name ? row.device_name : null,
      physical_channel: typeof row.physical_channel === 'number' && Number.isInteger(row.physical_channel) && row.physical_channel >= 1
        ? row.physical_channel : 1,
      sample_rate: typeof row.sample_rate === 'number' && Number.isFinite(row.sample_rate) && row.sample_rate > 0
        ? row.sample_rate : null,
      full_scale_v_peak: fullScale,
      ...(row.input_type !== undefined && {
        input_type: protocol === 'Dyblue' && isDyblueInputType(row.input_type) ? row.input_type : null,
      }),
      sensitivity_mv_pa: sensitivity,
      calibration_source: source,
      last_calibrated_at_ms: typeof row.last_calibrated_at_ms === 'number' && Number.isFinite(row.last_calibrated_at_ms)
        ? row.last_calibrated_at_ms : null,
      sensor_notes: typeof row.sensor_notes === 'string' ? row.sensor_notes : '',
    });
  }
  return { version: 1, known_hardware_ids: [...new Set(known)], rows };
}

export function hasTrustedCalibration(channel: ManagedChannel | undefined): channel is ManagedChannel & { correction_db: number } {
  return channel?.trusted === true && channel.correction_db != null;
}

type ChannelSensitivity = Pick<ChannelRow, 'calibration_source' | 'sensitivity_mv_pa'>;

function agreesWithCorrection(sensitivity: number | null | undefined, correctionDb: number): boolean {
  const localDb = correctionDbFromPhysical(undefined, sensitivity);
  return localDb !== null && Math.abs(localDb - correctionDb) <= 0.02;
}

export function channelSensitivityForRow(
  row: ChannelSensitivity | undefined,
  channel: ManagedChannel | undefined,
): ChannelSensitivity {
  if (hasTrustedCalibration(channel)) {
    const source = channel.standard_spl != null ? 'acoustic_capture' : 'manual';
    if (row && agreesWithCorrection(row.sensitivity_mv_pa, channel.correction_db)) {
      return {
        calibration_source: source === 'manual' && row.calibration_source === 'default' ? 'default' : source,
        sensitivity_mv_pa: row.sensitivity_mv_pa,
      };
    }
    return { calibration_source: source, sensitivity_mv_pa: sensitivityMvPaFromCorrectionDb(channel.correction_db) };
  }
  if (row?.calibration_source === 'manual' || row?.calibration_source === 'acoustic_capture') {
    return { calibration_source: row.calibration_source, sensitivity_mv_pa: row.sensitivity_mv_pa };
  }
  return { calibration_source: row?.calibration_source ?? 'default', sensitivity_mv_pa: DEFAULT_SENSITIVITY_MV_PA };
}

export function calibrationForMapping(
  row: ChannelRow, rows: ChannelRow[], hardwareId: string, physicalChannel: number, channel: ManagedChannel | undefined,
): ChannelSensitivity & Pick<ChannelRow, 'last_calibrated_at_ms'> {
  const previous = !hasTrustedCalibration(channel) || (row.hardware_id === hardwareId && row.physical_channel === physicalChannel)
    ? row
    : rows.find(candidate => candidate.hardware_id === hardwareId && candidate.physical_channel === physicalChannel
      && agreesWithCorrection(candidate.sensitivity_mv_pa, channel.correction_db));
  return { ...channelSensitivityForRow(previous, channel), last_calibrated_at_ms: previous?.last_calibrated_at_ms ?? null };
}

export function reconcileWorkbench(
  doc: WorkbenchDocument,
  inventory: ManagedInput[],
  bindings: Record<string, BindingStatus>,
): { doc: WorkbenchDocument; changed: boolean; hasConflict: boolean } {
  const hasConflict = inventory.some(asset => (asset.channel_ranges ?? asset.dyblue_channel_ranges)?.some(ch => ch.workbench_conflict));
  const byHardwareId = new Map(inventory.map(item => [item.hardware_id, item]));
  let changed = false;
  const knownSet = new Set(doc.known_hardware_ids);
  const nextRows: ChannelRow[] = doc.rows.map(row => {
    const asset = row.hardware_id ? byHardwareId.get(row.hardware_id) : undefined;
    if (!asset) {
      const clearMode = row.protocol !== 'Dyblue' && row.input_type != null;
      if (!row.hardware_id && !clearMode) return row;
      changed = true;
      return {
        ...row,
        ...(row.hardware_id && { hardware_id: null, device_id: null, device_name: null }),
        ...(clearMode && { input_type: null }),
      };
    }
    const status = bindings[asset.hardware_id];
    const binding = status && !status.pending && 'result' in status && status.result.state === 'bound'
      ? status.result.binding : null;
    const nextProtocol = savedHost(asset.descriptor.hostapi_name) ?? row.protocol;
    const nextChannel = Math.max(1, Math.min(asset.descriptor.input_channels, row.physical_channel));
    const channelData = asset.calibration?.channels?.find(ch => ch.channel_index === nextChannel - 1);
    if ((asset.channel_ranges ?? asset.dyblue_channel_ranges)?.some(ch => ch.workbench_conflict
      && (ch.channel_index === row.physical_channel - 1 || ch.channel_index === nextChannel - 1))) return row;
    const vPeak = authoritativeRangeVForAssetChannel(asset, nextChannel - 1, row.full_scale_v_peak ?? undefined);
    const inputType = authoritativeInputTypeForAssetChannel(asset, nextChannel - 1)
      ?? (row.input_type === undefined ? undefined : null);
    const sensitivity = channelSensitivityForRow(row, channelData);
    const nextDeviceId = binding?.device_id ?? row.device_id;
    const nextDeviceName = binding?.device_name ?? asset.descriptor.device_name;
    if (
      vPeak !== row.full_scale_v_peak
      || inputType !== row.input_type
      || sensitivity.sensitivity_mv_pa !== row.sensitivity_mv_pa
      || sensitivity.calibration_source !== row.calibration_source
      || nextProtocol !== row.protocol
      || nextChannel !== row.physical_channel
      || asset.descriptor.sample_rate_hz !== row.sample_rate
      || nextDeviceId !== row.device_id
      || nextDeviceName !== row.device_name
    ) {
      changed = true;
    }
    return {
      ...row,
      protocol: nextProtocol,
      device_id: nextDeviceId,
      device_name: nextDeviceName,
      physical_channel: nextChannel,
      sample_rate: asset.descriptor.sample_rate_hz,
      full_scale_v_peak: vPeak,
      ...(inputType !== undefined && { input_type: inputType }),
      ...sensitivity,
    };
  });

  for (const asset of inventory) {
    if (knownSet.has(asset.hardware_id)) continue;
    knownSet.add(asset.hardware_id);
    changed = true;
    const host = savedHost(asset.descriptor.hostapi_name) ?? 'Wasapi';
    const status = bindings[asset.hardware_id];
    const binding = status && !status.pending && 'result' in status && status.result.state === 'bound'
      ? status.result.binding : null;
    const channels = asset.calibration?.channels?.length
      ? asset.calibration.channels
      : Array.from({ length: asset.descriptor.input_channels }, (_, index) => ({
          channel_index: index,
          trusted: false,
          correction_db: null,
        }));
    const singleChannel = channels.length === 1;
    for (const ch of channels) {
      const vPeak = authoritativeRangeVForAssetChannel(asset, ch.channel_index);
      const sensitivity = channelSensitivityForRow(undefined, ch);
      nextRows.push({
        id: globalThis.crypto?.randomUUID?.() ?? `row-${asset.hardware_id}-${ch.channel_index}-${Date.now()}`,
        name: singleChannel ? asset.alias : `${asset.alias} CH${ch.channel_index + 1}`,
        enabled: true,
        protocol: host,
        hardware_id: asset.hardware_id,
        device_id: binding?.device_id ?? null,
        device_name: binding?.device_name ?? asset.descriptor.device_name,
        physical_channel: ch.channel_index + 1,
        sample_rate: asset.descriptor.sample_rate_hz,
        full_scale_v_peak: vPeak,
        input_type: authoritativeInputTypeForAssetChannel(asset, ch.channel_index),
        ...sensitivity,
        last_calibrated_at_ms: null,
        sensor_notes: '',
      });
    }
  }

  return {
    doc: {
      version: 1,
      known_hardware_ids: [...knownSet],
      rows: nextRows,
    },
    changed,
    hasConflict,
  };
}

export function newChannelRow(existing: ChannelRow[]): ChannelRow {
  return {
    id: globalThis.crypto?.randomUUID?.() ?? `row-new-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
    name: `输入 ${existing.length + 1}`,
    enabled: true,
    protocol: 'Wasapi',
    hardware_id: null,
    device_id: null,
    device_name: null,
    physical_channel: 1,
    sample_rate: null,
    full_scale_v_peak: DEFAULT_CARD_V_PEAK,
    input_type: null,
    sensitivity_mv_pa: DEFAULT_SENSITIVITY_MV_PA,
    calibration_source: 'default',
    last_calibrated_at_ms: null,
    sensor_notes: '',
  };
}

const calibrationBadgeTones = {
  '未标定': 'warn', '需复核': 'warn', '录音校准': 'acoustic', '手动参数': 'manual', '默认参数': 'default',
} as const;

type CalibrationStatus = keyof typeof calibrationBadgeTones;

export function calibrationBadgeClass(status: CalibrationStatus): string {
  return `source-badge source-${calibrationBadgeTones[status]}`;
}

export function rowCalibrationStatus(row: ChannelRow, inventory: ManagedInput[]): CalibrationStatus {
  if (row.full_scale_v_peak == null || row.full_scale_v_peak <= 0 || row.sensitivity_mv_pa == null || row.sensitivity_mv_pa <= 0) {
    return '未标定';
  }
  if (row.hardware_id) {
    const asset = inventory.find(item => item.hardware_id === row.hardware_id);
    const channel = asset?.calibration?.channels?.find(ch => ch.channel_index === row.physical_channel - 1);
    if (!hasTrustedCalibration(channel)) return '需复核';
  }
  if (row.calibration_source === 'default') return '默认参数';
  return row.calibration_source === 'acoustic_capture' ? '录音校准' : '手动参数';
}

export function rowConnectionStatus(
  row: ChannelRow,
  inventory: ManagedInput[],
  bindings: Record<string, BindingStatus>,
  scannedByHost: Record<InputHost, InputDevice[] | null>,
): { label: string; tone: 'ok' | 'warn' | 'muted' | 'error'; detail?: string } {
  if (!row.enabled) return { label: '已禁用', tone: 'muted' };
  if (!row.hardware_id) return { label: '未映射', tone: 'muted' };
  const asset = inventory.find(item => item.hardware_id === row.hardware_id);
  if (!asset) return { label: '未映射', tone: 'muted' };
  const status = bindings[asset.hardware_id];
  if (!status || status.pending) return { label: '核对中', tone: 'muted' };
  if ('error' in status) return { label: '核对失败', tone: 'error', detail: sanitizeDeviceText(status.error) };
  const bindingState = status.result;
  if (bindingState.state === 'stale') {
    return {
      label: '待确认',
      tone: 'warn',
      detail: bindingState.detail || '设备配置已变更，点击「确认」重新绑定。',
    };
  }
  if (bindingState.state === 'unbound' || !bindingState.binding) {
    return { label: '需重选', tone: 'warn', detail: '尚未绑定到系统设备' };
  }
  const devices = scannedByHost[bindingState.binding.host];
  if (devices !== null) {
    const endpoint = devices.find(item => item.id === bindingState.binding?.device_id);
    if (!endpoint) return { label: '离线', tone: 'warn', detail: '最近一次扫描未检测到该系统设备' };
    if (row.physical_channel > maxChannelsFor(endpoint, asset.descriptor.sample_rate_hz)) {
      return { label: '格式不匹配', tone: 'warn' };
    }
  }
  return { label: '已映射', tone: 'ok', detail: bindingState.binding.device_name };
}

export function rowChainRangeSpl(row: ChannelRow): number | null {
  return chainFullScaleSpl(row.full_scale_v_peak, row.sensitivity_mv_pa);
}

export function suggestUniqueAlias(baseName: string, inventory: ManagedInput[], excludeHardwareId?: string): string {
  const existing = new Set(
    inventory.filter(item => item.hardware_id !== excludeHardwareId).map(item => item.alias),
  );
  const clean = baseName.trim().slice(0, 80) || '输入设备';
  if (!existing.has(clean)) return clean;
  for (let i = 2; i < 1000; i++) {
    const candidate = `${clean} (${i})`;
    if (!existing.has(candidate)) return candidate;
  }
  return `${clean}-${Date.now()}`;
}
