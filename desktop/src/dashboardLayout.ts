import { dictionary } from './analysisData';

export const dashboardPanelTitles = {
  result_summary: '结果摘要',
  stft: '时频图（频率Hz，幅值dB）',
  spectrum: '频谱（dB）',
  octave: '倍频程（dB）',
  spl: '声压级（dB）',
  loudness: '响度',
  vibration_stft: '时频图（振动）',
  vibration_spectrum: '频谱（振动）',
  vibration_octave: '倍频程（振动）',
  vibration_frequency_stability: '频率稳定性（振动）',
  vibration_pulse: '脉冲强度（振动）',
} as const;

export const dashboardChannelTitles = {
  none: '无',
  primary_acoustic: '主声学通道',
  selected_1: '第 1 选中通道',
  selected_2: '第 2 选中通道',
  selected_3: '第 3 选中通道',
  selected_4: '第 4 选中通道',
  selected_5: '第 5 选中通道',
  selected_6: '第 6 选中通道',
  vibration: '主振动通道',
} as const;

export type DashboardPanelType = keyof typeof dashboardPanelTitles;
export type DashboardChannel = keyof typeof dashboardChannelTitles;
export type DashboardPanel = {
  id: string; type: DashboardPanelType; channel: DashboardChannel;
  row: number; column: number; row_span: number; column_span: number;
};
export type DashboardLayout = { version: 1 | 2; columns: number; rows: number; panels: DashboardPanel[] };
export type DashboardPhysicalChannel = {
  source_channel: number; kind: 'acoustic' | 'vibration'; primary_vibration?: boolean; chart_channel?: number | null;
};
export type DashboardPresentation = { layout: DashboardLayout; channels?: readonly DashboardPhysicalChannel[] };

export const dashboardMaxRows = 64;
export const dashboardMaxColumns = 3;
const dashboardMaxBytes = 32 * 1024;

export const defaultDashboardLayout: DashboardLayout = {
  version: 1, columns: 3, rows: 2,
  panels: [
    { id: 'summary', type: 'result_summary', channel: 'none', row: 0, column: 0, row_span: 1, column_span: 1 },
    { id: 'stft_acoustic', type: 'stft', channel: 'primary_acoustic', row: 0, column: 1, row_span: 1, column_span: 1 },
    { id: 'spectrum_acoustic', type: 'spectrum', channel: 'primary_acoustic', row: 0, column: 2, row_span: 1, column_span: 1 },
    { id: 'octave_acoustic', type: 'octave', channel: 'primary_acoustic', row: 1, column: 0, row_span: 1, column_span: 1 },
    { id: 'vibration_frequency', type: 'vibration_frequency_stability', channel: 'vibration', row: 1, column: 1, row_span: 1, column_span: 1 },
    { id: 'vibration_pulse', type: 'vibration_pulse', channel: 'vibration', row: 1, column: 2, row_span: 1, column_span: 1 },
  ],
};

// The develop format deliberately has no result-summary panel: that summary is
// shown with the selected run in the separate history column.
export const defaultDevelopDashboardLayout: DashboardLayout = {
  version: 2, columns: 3, rows: 2,
  panels: [
    { id: 'stft_acoustic', type: 'stft', channel: 'primary_acoustic', row: 0, column: 0, row_span: 1, column_span: 1 },
    { id: 'spectrum_acoustic', type: 'spectrum', channel: 'primary_acoustic', row: 0, column: 1, row_span: 1, column_span: 1 },
    { id: 'octave_acoustic', type: 'octave', channel: 'primary_acoustic', row: 0, column: 2, row_span: 1, column_span: 1 },
    { id: 'vibration_frequency', type: 'vibration_frequency_stability', channel: 'vibration', row: 1, column: 0, row_span: 1, column_span: 1 },
    { id: 'vibration_pulse', type: 'vibration_pulse', channel: 'vibration', row: 1, column: 1, row_span: 1, column_span: 1 },
  ],
};

const selectedSlots = ['selected_1', 'selected_2', 'selected_3', 'selected_4', 'selected_5', 'selected_6'] as const;
export const maxSelectedChannels = selectedSlots.length;

export function selectedSlotIndex(channel: DashboardChannel): number {
  return selectedSlots.findIndex(slot => slot === channel);
}

export function dashboardChannelsFor(type: DashboardPanelType): readonly DashboardChannel[] {
  if (type === 'result_summary') return ['none'];
  return [type.startsWith('vibration_') ? 'vibration' : 'primary_acoustic', ...selectedSlots];
}

function integer(value: unknown, min: number, max: number): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= min && value <= max;
}

function panelType(value: unknown): value is DashboardPanelType {
  return typeof value === 'string' && Object.hasOwn(dashboardPanelTitles, value);
}

function panelChannel(value: unknown): value is DashboardChannel {
  return typeof value === 'string' && Object.hasOwn(dashboardChannelTitles, value);
}

export function parseDashboardLayout(value: unknown, selectedCount?: number): DashboardLayout | null {
  const raw = dictionary(value);
  if (raw?.version !== 1 || !integer(raw.columns, 1, dashboardMaxColumns) || !integer(raw.rows, 1, dashboardMaxRows)
    || !Array.isArray(raw.panels) || raw.panels.length > raw.rows * raw.columns) return null;
  const { rows, columns } = raw;
  const panels: DashboardPanel[] = [];
  const ids = new Set<string>();
  const occupied = new Uint8Array(rows * columns);
  let summaryCount = 0;
  for (const item of raw.panels) {
    const panel = dictionary(item);
    if (!panel) return null;
    const { id, type, channel, row, column, row_span, column_span } = panel;
    if (typeof id !== 'string' || !id.trim() || ids.has(id) || !panelType(type) || !panelChannel(channel)
      || !dashboardChannelsFor(type).includes(channel)
      || (selectedCount !== undefined && selectedSlotIndex(channel) >= selectedCount)
      || !integer(row, 0, rows - 1) || !integer(column, 0, columns - 1)
      || !integer(row_span, 1, rows - row) || !integer(column_span, 1, columns - column)) return null;
    for (let r = row; r < row + row_span; r++) {
      for (let c = column; c < column + column_span; c++) {
        const cell = r * columns + c;
        if (occupied[cell]) return null;
        occupied[cell] = 1;
      }
    }
    if (type === 'result_summary') summaryCount++;
    ids.add(id);
    panels.push({ id, type, channel, row, column, row_span, column_span });
  }
  return summaryCount === 1 ? { version: 1, rows, columns, panels } : null;
}

// Python's str.strip() includes U+001C..U+001F and does not strip BOM.
const pythonSpace = '\\u0009-\\u000d\\u001c-\\u0020\\u0085\\u00a0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000';
const pythonTrim = new RegExp(`^[${pythonSpace}]+|[${pythonSpace}]+$`, 'gu');
const numericSpace = /^[\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+|[\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/gu;

function smallInteger(value: unknown, min: number, max: number): number | null {
  if (typeof value === 'number') return integer(value, min, max) ? value : null;
  if (typeof value !== 'string' || value.length > dashboardMaxBytes) return null;
  const wire = value.replace(numericSpace, '');
  if (!/^[+-]?\d(?:_?\d)*$/.test(wire)) return null;
  const parsed = Number(wire.replaceAll('_', ''));
  return Number.isSafeInteger(parsed) && parsed >= min && parsed <= max ? parsed : null;
}

function boundedJson(value: unknown): boolean {
  try {
    const encoded = JSON.stringify(value);
    return typeof encoded === 'string' && encoded.length <= dashboardMaxBytes
      && new TextEncoder().encode(encoded).length <= dashboardMaxBytes;
  } catch { return false; }
}

/** Normalize develop v2 for display; malformed saved layouts are rejected. */
export function parseDevelopDashboardLayout(value: unknown, selectedCount?: number): DashboardLayout | null {
  if (value === null) {
    return { ...defaultDevelopDashboardLayout, panels: defaultDevelopDashboardLayout.panels.map(panel => ({ ...panel })) };
  }
  let decoded = value;
  if (typeof value === 'string') {
    if (value.length > dashboardMaxBytes || new TextEncoder().encode(value).length > dashboardMaxBytes) return null;
    if (value.replace(pythonTrim, '') === '') {
      return { ...defaultDevelopDashboardLayout, panels: defaultDevelopDashboardLayout.panels.map(panel => ({ ...panel })) };
    }
    try { decoded = JSON.parse(value); } catch { return null; }
  }
  const raw = dictionary(decoded);
  if (!raw || smallInteger(raw.version, 2, 2) !== 2) return null;
  const rows = smallInteger(raw.rows, 1, dashboardMaxRows);
  const columns = smallInteger(raw.columns, 1, dashboardMaxColumns);
  if (rows === null || columns === null || !Array.isArray(raw.panels) || raw.panels.length > rows * columns) return null;
  const occupied = new Uint8Array(rows * columns);
  const panels: DashboardPanel[] = [];
  const ids = new Set<string>();
  for (const item of raw.panels) {
    const panel = dictionary(item);
    if (!panel) return null;
    const { id, type, channel } = panel;
    const row = smallInteger(panel.row, 0, rows - 1);
    const column = smallInteger(panel.column, 0, columns - 1);
    const row_span = smallInteger(panel.row_span, 1, rows);
    const column_span = smallInteger(panel.column_span, 1, columns);
    if (typeof id !== 'string' || id.length > dashboardMaxBytes || !id.replace(pythonTrim, '') || ids.has(id)
      || !panelType(type) || type === 'result_summary' || !panelChannel(channel) || !dashboardChannelsFor(type).includes(channel)
      || (selectedCount !== undefined && selectedSlotIndex(channel) >= selectedCount)
      || row === null || column === null || row_span === null || column_span === null
      || row + row_span > rows || column + column_span > columns) return null;
    for (let r = row; r < row + row_span; r++) {
      for (let c = column; c < column + column_span; c++) {
        const cell = r * columns + c;
        if (occupied[cell]) return null;
        occupied[cell] = 1;
      }
    }
    ids.add(id);
    panels.push({ id, type, channel, row, column, row_span, column_span });
  }
  const result: DashboardLayout = { version: 2, rows, columns, panels };
  return boundedJson(result) ? result : null;
}

function physicalChannels(value: unknown): DashboardPhysicalChannel[] {
  if (!Array.isArray(value) || value.length > 1024) return [];
  const channels: DashboardPhysicalChannel[] = [];
  const ids = new Set<number>();
  const mapped = new Set<number>();
  let hasPrimary = false;
  for (const item of value) {
    const channel = dictionary(item);
    if (!channel) return [];
    const { source_channel, kind, primary_vibration, chart_channel } = channel;
    if (!integer(source_channel, 0, 65_535) || ids.has(source_channel) || (kind !== 'acoustic' && kind !== 'vibration')
      || (primary_vibration !== undefined && (typeof primary_vibration !== 'boolean' || (primary_vibration && (kind !== 'vibration' || hasPrimary))))
      || (chart_channel != null && (!integer(chart_channel, 0, 65_535) || mapped.has(chart_channel)))) return [];
    ids.add(source_channel);
    if (chart_channel != null) mapped.add(chart_channel);
    if (primary_vibration) hasPrimary = true;
    channels.push({ source_channel, kind,
      ...(primary_vibration !== undefined && { primary_vibration }), ...(chart_channel !== undefined && { chart_channel }) });
  }
  return channels;
}

export function parseDashboardPresentation(value: unknown): DashboardPresentation | null {
  const raw = dictionary(value);
  if (!raw || !dictionary(raw.dashboard_layout)) return null;
  const layout = parseDashboardLayout(raw.dashboard_layout) ?? parseDevelopDashboardLayout(raw.dashboard_layout);
  if (!raw || !layout) return null;
  // Omitted metadata permits the actual recording result's channel order.
  // Invalid supplied metadata must not move a chart to an unrelated channel.
  return { layout, channels: Object.hasOwn(raw, 'dashboard_channels') ? physicalChannels(raw.dashboard_channels) : undefined };
}

export function isDefaultDashboardLayout(layout: DashboardLayout) {
  return sameLayout(layout, defaultDashboardLayout);
}

export function isDefaultDevelopDashboardLayout(layout: DashboardLayout) {
  return sameLayout(layout, defaultDevelopDashboardLayout);
}

function sameLayout(layout: DashboardLayout, standard: DashboardLayout) {
  return layout.version === standard.version && layout.columns === standard.columns && layout.rows === standard.rows && layout.panels.length === standard.panels.length
    && standard.panels.every((expected, index) => {
      const actual = layout.panels[index];
      return actual.id === expected.id && actual.type === expected.type && actual.channel === expected.channel
        && actual.row === expected.row && actual.column === expected.column
        && actual.row_span === expected.row_span && actual.column_span === expected.column_span;
    });
}

export function resolveDashboardLane(panel: DashboardPanel, channels: readonly DashboardPhysicalChannel[]): DashboardPhysicalChannel | undefined {
  const slot = selectedSlotIndex(panel.channel);
  const lane = slot >= 0 ? channels[slot]
    : panel.channel === 'primary_acoustic' ? channels.find(channel => channel.kind === 'acoustic' && channel.chart_channel !== null)
    : panel.channel === 'vibration' ? channels.find(channel => channel.primary_vibration)
      ?? channels.find(channel => channel.kind === 'vibration' && channel.primary_vibration === undefined) : undefined;
  if (!lane || lane.chart_channel === null || (panel.type.startsWith('vibration_') && lane.kind !== 'vibration')) return undefined;
  return lane;
}

export function resolveDashboardChannel(panel: DashboardPanel, channels: readonly DashboardPhysicalChannel[]): number | undefined {
  const lane = resolveDashboardLane(panel, channels);
  return lane?.chart_channel ?? lane?.source_channel;
}
