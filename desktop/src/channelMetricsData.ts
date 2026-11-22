import { dictionary } from './analysisData';

const splNumericFields = [
  'spl_time_constant', 'spl_lower_limit', 'spl_upper_limit', 'spl_average_lower_limit', 'spl_average_upper_limit',
] as const;
const splFlagFields = [
  'spl_lower_enabled', 'spl_upper_enabled', 'spl_average_lower_enabled', 'spl_average_upper_enabled',
] as const;
const loudnessNumericFields = [
  'loudness_lower_limit', 'loudness_upper_limit', 'loudness_average_lower_limit', 'loudness_average_upper_limit',
] as const;
const loudnessFlagFields = [
  'loudness_lower_enabled', 'loudness_upper_enabled', 'loudness_average_lower_enabled', 'loudness_average_upper_enabled',
] as const;
const stftNumbers = {
  stft_overlap: { accepts: (value: number) => value >= 0 && value < 1, error: 'STFT 重叠率须大于等于 0 且小于 1。' },
  stft_color_scale_min_db: { accepts: Number.isFinite, error: 'STFT 色阶下限须为有限数值。' },
  stft_color_scale_max_db: { accepts: Number.isFinite, error: 'STFT 色阶上限须为有限数值。' },
  stft_score_percentile: { accepts: (value: number) => value > 0 && value <= 100, error: 'STFT 评分分位数须大于 0 且不超过 100。' },
  stft_score_loudness_reference_sone: { accepts: (value: number) => value > 0, error: 'STFT 响度参考值须为大于零的有限数值。' },
  stft_score_modulation_reference: { accepts: (value: number) => value > 0, error: 'STFT 响度变化参考值须为大于零的有限数值。' },
} as const;
const harmonicScoreNumbers = {
  stft_score_harmonic_ratio_reference: { accepts: (value: number) => value > 0, error: '谐波能量占比参考值须大于零。' },
  stft_score_frequency_instability_reference: { accepts: (value: number) => value > 0, error: '频率不稳定参考值须大于零。' },
  stft_score_harmonic_start_order: { accepts: (value: number) => Number.isSafeInteger(value) && value >= 2, error: '起始谐波阶次须为大于等于 2 的整数。' },
  stft_score_harmonic_end_order: { accepts: (value: number) => Number.isSafeInteger(value) && value >= 2, error: '结束谐波阶次须为大于等于 2 的整数。' },
} as const;
const stftNumberRules = { ...stftNumbers, ...harmonicScoreNumbers };
type StftNumberField = keyof typeof stftNumberRules;
const stftNumericFields = Object.keys(stftNumberRules) as StftNumberField[];
const stftFlagFields = ['stft_color_scale_enabled', 'stft_score_enabled'] as const;
const numericFields = [...splNumericFields, ...loudnessNumericFields, ...stftNumericFields] as const;
const flagFields = [...splFlagFields, ...loudnessFlagFields, ...stftFlagFields] as const;
export const weightingValues = ['A', 'C', 'Z'] as const;
export const fftSizes = ['256', '512', '1024', '2048', '4096', '8192'] as const;
export const loudnessUnits = ['sone', 'phon'] as const;
const acousticChoices = {
  spl_weighting: weightingValues, fft_weighting: weightingValues, oct_weighting: weightingValues,
  fft_nfft: fftSizes, fft_x_axis_scale: ['linear', 'log'],
} as const;
const stftChoices = { stft_nfft: fftSizes, stft_score_summary_mode: ['min', 'mean', 'percentile'] } as const;
const choiceFields = { ...acousticChoices, loudness_unit: loudnessUnits, ...stftChoices } as const;
const curveFields = ['fft_band_limits', 'oct_band_limits'] as const;

type NumericField = typeof numericFields[number];
export type FlagField = typeof flagFields[number];
type ChoiceField = keyof typeof choiceFields;
export type TextField = NumericField | ChoiceField;
type CurveField = typeof curveFields[number];
type GoldenMode = 'off' | 'absolute' | 'delta';
export type CurveKind = 'lower' | 'upper';
export type CurvePoint = { id: number; frequency: string; limit: string };
export type Curve = { id: number; kind: CurveKind | ''; points: CurvePoint[] };
type SavedCurve = { kind: CurveKind; points: { freq: number; limit: number }[] };
type SettingsPatch = Partial<Record<TextField | FlagField, string | number | boolean> & Record<CurveField, SavedCurve[]>>;

export type MetricChannel = {
  channel_index: number;
  recording: boolean;
  revision: string;
  settings: Record<string, unknown>;
  fft_golden_mode: GoldenMode;
  oct_golden_mode: GoldenMode;
  has_golden_sample: boolean;
};

export type MetricsDraft = {
  text: Record<TextField, string>;
  flags: Record<FlagField, boolean>;
  curves: Record<CurveField, Curve[] | null>;
  editedCurves: ReadonlySet<CurveField>;
};

export function hasLoudnessSettings(settings: MetricChannel['settings']): boolean {
  return ['loudness_unit', ...loudnessNumericFields, ...loudnessFlagFields].every(name => Object.hasOwn(settings, name));
}

export function hasStftSettings(settings: MetricChannel['settings']): boolean {
  return [...Object.keys(stftChoices), ...Object.keys(stftNumbers), ...stftFlagFields].every(name => Object.hasOwn(settings, name));
}

export function hasHarmonicScoreSettings(settings: MetricChannel['settings']): boolean {
  return Object.keys(harmonicScoreNumbers).every(name => Object.hasOwn(settings, name));
}

function goldenMode(value: unknown): value is GoldenMode {
  return value === 'off' || value === 'absolute' || value === 'delta';
}

export function readMetricChannel(value: unknown): MetricChannel | null {
  const data = dictionary(value);
  if (!data || typeof data.channel_index !== 'number' || !Number.isInteger(data.channel_index)
    || data.channel_index < 0 || data.channel_index > 65_535 || typeof data.recording !== 'boolean'
    || typeof data.revision !== 'string' || !data.revision || !goldenMode(data.fft_golden_mode)
    || !goldenMode(data.oct_golden_mode) || typeof data.has_golden_sample !== 'boolean') return null;
  const settings = dictionary(data.settings);
  if (!settings || ![...splNumericFields, ...splFlagFields, ...Object.keys(acousticChoices), ...curveFields]
    .every(key => Object.hasOwn(settings, key))) return null;
  const { channel_index, recording, revision, fft_golden_mode, oct_golden_mode, has_golden_sample } = data;
  return { channel_index, recording, revision, settings, fft_golden_mode, oct_golden_mode, has_golden_sample };
}

export function readMetricChannels(value: unknown, configId: string): MetricChannel[] | null {
  const data = dictionary(value);
  if (data?.config_id !== configId || !Array.isArray(data.channels)) return null;
  const channels = [];
  const seen = new Set<number>();
  for (const value of data.channels) {
    const channel = readMetricChannel(value);
    if (!channel || seen.has(channel.channel_index)) return null;
    seen.add(channel.channel_index);
    channels.push(channel);
  }
  return channels;
}

function numericText(value: unknown): string {
  return typeof value === 'number' && Number.isFinite(value) ? String(value) : '';
}

function choiceText(field: ChoiceField, value: unknown): string {
  const text = field === 'fft_nfft' || field === 'stft_nfft' ? numericText(value) : value;
  return typeof text === 'string' && (choiceFields[field] as readonly string[]).includes(text) ? text : '';
}

function draftCurves(raw: unknown, nextId: () => number): Curve[] | null {
  if (!Array.isArray(raw)) return null;
  if (!raw.length) return [];
  const rows = raw.map(dictionary);
  const point = (freq: unknown, limit: unknown): CurvePoint => ({
    id: nextId(), frequency: numericText(freq), limit: numericText(limit),
  });
  // Both sides of a legacy table retain the original frequency order, including steps.
  if (rows.every(row => row && 'freq' in row && 'lower' in row && 'upper' in row && !('kind' in row) && !('points' in row))) {
    return (['lower', 'upper'] as const).map(kind => ({ id: nextId(), kind, points: rows.map(row => point(row!.freq, row![kind])) }));
  }
  const curves: Curve[] = [];
  for (const row of rows) {
    if (!row || !Array.isArray(row.points) || ['freq', 'lower', 'upper'].some(key => key in row)) return null;
    const kind = row.kind === 'lower' || row.kind === 'upper' ? row.kind : '';
    curves.push({ id: nextId(), kind, points: row.points.map(value => {
      const saved = dictionary(value);
      return point(saved?.freq, saved?.limit);
    }) });
  }
  return curves;
}

export function metricsDraft(settings: MetricChannel['settings'], nextId: () => number): MetricsDraft {
  return {
    text: {
      spl_time_constant: numericText(settings.spl_time_constant),
      spl_lower_limit: numericText(settings.spl_lower_limit), spl_upper_limit: numericText(settings.spl_upper_limit),
      spl_average_lower_limit: numericText(settings.spl_average_lower_limit), spl_average_upper_limit: numericText(settings.spl_average_upper_limit),
      loudness_lower_limit: numericText(settings.loudness_lower_limit), loudness_upper_limit: numericText(settings.loudness_upper_limit),
      loudness_average_lower_limit: numericText(settings.loudness_average_lower_limit), loudness_average_upper_limit: numericText(settings.loudness_average_upper_limit),
      loudness_unit: choiceText('loudness_unit', settings.loudness_unit),
      spl_weighting: choiceText('spl_weighting', settings.spl_weighting),
      fft_nfft: choiceText('fft_nfft', settings.fft_nfft), fft_weighting: choiceText('fft_weighting', settings.fft_weighting),
      fft_x_axis_scale: choiceText('fft_x_axis_scale', settings.fft_x_axis_scale), oct_weighting: choiceText('oct_weighting', settings.oct_weighting),
      stft_nfft: choiceText('stft_nfft', settings.stft_nfft),
      stft_overlap: numericText(settings.stft_overlap),
      stft_color_scale_min_db: numericText(settings.stft_color_scale_min_db),
      stft_color_scale_max_db: numericText(settings.stft_color_scale_max_db),
      stft_score_summary_mode: choiceText('stft_score_summary_mode', settings.stft_score_summary_mode),
      stft_score_percentile: numericText(settings.stft_score_percentile),
      stft_score_loudness_reference_sone: numericText(settings.stft_score_loudness_reference_sone),
      stft_score_modulation_reference: numericText(settings.stft_score_modulation_reference),
      stft_score_harmonic_ratio_reference: numericText(settings.stft_score_harmonic_ratio_reference),
      stft_score_frequency_instability_reference: numericText(settings.stft_score_frequency_instability_reference),
      stft_score_harmonic_start_order: numericText(settings.stft_score_harmonic_start_order),
      stft_score_harmonic_end_order: numericText(settings.stft_score_harmonic_end_order),
    },
    flags: {
      spl_lower_enabled: settings.spl_lower_enabled === true, spl_upper_enabled: settings.spl_upper_enabled === true,
      spl_average_lower_enabled: settings.spl_average_lower_enabled === true,
      spl_average_upper_enabled: settings.spl_average_upper_enabled === true,
      loudness_lower_enabled: settings.loudness_lower_enabled === true, loudness_upper_enabled: settings.loudness_upper_enabled === true,
      loudness_average_lower_enabled: settings.loudness_average_lower_enabled === true, loudness_average_upper_enabled: settings.loudness_average_upper_enabled === true,
      stft_color_scale_enabled: settings.stft_color_scale_enabled === true,
      stft_score_enabled: settings.stft_score_enabled === true,
    },
    curves: {
      fft_band_limits: draftCurves(settings.fft_band_limits, nextId),
      oct_band_limits: draftCurves(settings.oct_band_limits, nextId),
    },
    editedCurves: new Set(),
  };
}

function parseNumber(text: string): number | null {
  if (!text.trim()) return null;
  const number = Number(text);
  return Number.isFinite(number) ? number : null;
}

function loudnessLimitError(value: number | null, unit: string): string {
  if (value === null || value < 0) return '响度限值须为有限非负数。';
  return unit === 'phon' && value >= 40 && !Number.isFinite(2 ** ((value - 40) / 10))
    ? '该 phon 限值超出可换算范围。' : '';
}

function savedCurves(curves: Curve[]): SavedCurve[] | null {
  const result: SavedCurve[] = [];
  for (const curve of curves) {
    if (!curve.points.length) continue;
    if (!curve.kind) return null;
    const points = [];
    for (const point of curve.points) {
      const freq = parseNumber(point.frequency);
      const limit = parseNumber(point.limit);
      if (freq === null || freq <= 0 || limit === null) return null;
      points.push({ freq, limit });
    }
    if (new Set(points.map(point => point.freq)).size < 2) return null;
    result.push({ kind: curve.kind, points });
  }
  return result;
}

type PatchResult = { dirty: boolean; patch: SettingsPatch; error: string };

export function metricsPatch(settings: MetricChannel['settings'], draft: MetricsDraft): PatchResult {
  const patch: SettingsPatch = {};
  const invalid = (error: string): PatchResult => ({ dirty: true, patch: {}, error });
  for (const name of numericFields) {
    const text = draft.text[name];
    if (text === numericText(settings[name])) continue;
    const value = parseNumber(text);
    if (name === 'spl_time_constant' && (value === null || value <= 0)) return invalid('SPL 时间常数须为大于零的有限数值。');
    if (name.startsWith('loudness')) {
      const error = loudnessLimitError(value, draft.text.loudness_unit);
      if (error) return invalid(error);
    }
    if (Object.hasOwn(stftNumberRules, name)) {
      const rule = stftNumberRules[name as StftNumberField];
      if (value === null || !rule.accepts(value)) return invalid(rule.error);
    }
    if (value === null) return invalid('声压级限值须为有限数值。');
    if (value !== settings[name]) patch[name] = value;
  }
  for (const name of Object.keys(choiceFields) as ChoiceField[]) {
    const value = draft.text[name];
    if (value === choiceText(name, settings[name])) continue;
    if (!(choiceFields[name] as readonly string[]).includes(value)) return invalid(name === 'loudness_unit'
      ? '请选择响度单位。' : name.startsWith('stft_') ? '请选择有效的 STFT 点数和评分汇总方式。' : '请选择有效的计权、FFT 点数和横轴。');
    patch[name] = name === 'fft_nfft' || name === 'stft_nfft' ? Number(value) : value;
  }
  for (const name of flagFields) {
    if (draft.flags[name] !== (settings[name] === true)) patch[name] = draft.flags[name];
  }
  if (draft.flags.stft_color_scale_enabled
    && ['stft_color_scale_enabled', 'stft_color_scale_min_db', 'stft_color_scale_max_db'].some(name => Object.hasOwn(patch, name))) {
    const lower = parseNumber(draft.text.stft_color_scale_min_db);
    const upper = parseNumber(draft.text.stft_color_scale_max_db);
    if (lower === null || upper === null || !Number.isFinite(upper - lower) || lower >= upper) {
      return invalid('固定色阶须使用有限数值，且下限小于上限。');
    }
  }
  if (Object.hasOwn(patch, 'stft_score_harmonic_start_order') || Object.hasOwn(patch, 'stft_score_harmonic_end_order')) {
    const start = parseNumber(draft.text.stft_score_harmonic_start_order);
    const end = parseNumber(draft.text.stft_score_harmonic_end_order);
    if (start === null || end === null || start > end) return invalid('起始谐波阶次须小于或等于结束阶次。');
  }
  for (const [prefix, label] of [
    ['spl', 'SPL'], ['spl_average', 'Leq'], ['loudness', '响度'], ['loudness_average', '平均响度'],
  ] as const) {
    const lowerEnabled = `${prefix}_lower_enabled` as const;
    const upperEnabled = `${prefix}_upper_enabled` as const;
    const lowerLimit = `${prefix}_lower_limit` as const;
    const upperLimit = `${prefix}_upper_limit` as const;
    const loudness = prefix.startsWith('loudness');
    if (!(loudness && Object.hasOwn(patch, 'loudness_unit'))
      && ![lowerEnabled, upperEnabled, lowerLimit, upperLimit].some(name => Object.hasOwn(patch, name))) continue;
    const lower = parseNumber(draft.text[lowerLimit]);
    const upper = parseNumber(draft.text[upperLimit]);
    const unit = draft.text.loudness_unit;
    if (loudness && !unit) return invalid('请选择响度单位。');
    const errorFor = (value: number | null) => loudness ? loudnessLimitError(value, unit) : value === null ? '请输入已启用的声压级限值。' : '';
    const error = (draft.flags[lowerEnabled] && errorFor(lower)) || (draft.flags[upperEnabled] && errorFor(upper));
    if (error) return invalid(error);
    if (draft.flags[lowerEnabled] && draft.flags[upperEnabled] && lower !== null && upper !== null && lower >= upper) {
      return invalid(`${label} 下限须小于上限。`);
    }
  }
  for (const field of draft.editedCurves) {
    const curves = draft.curves[field];
    const saved = curves && savedCurves(curves);
    if (!saved) {
      const metric = field === 'fft_band_limits' ? 'FFT' : '倍频程';
      return invalid(`${metric} 每条曲线须包含至少两个不同的正频率及相应有限限值。`);
    }
    const original = draftCurves(settings[field], () => 0);
    if (!original || JSON.stringify(savedCurves(original)) !== JSON.stringify(saved)) patch[field] = saved;
  }
  return { dirty: Object.keys(patch).length > 0, patch, error: '' };
}

export function confirmsMetricsPatch(settings: MetricChannel['settings'], patch: SettingsPatch): boolean {
  return Object.entries(patch).every(([name, value]) => {
    if (!Array.isArray(value)) return settings[name] === value;
    const saved = settings[name];
    if (!Array.isArray(saved) || saved.length !== value.length) return false;
    return value.every((curve, index) => {
      const actual = dictionary(saved[index]);
      if (actual?.kind !== curve.kind || !Array.isArray(actual.points) || actual.points.length !== curve.points.length) return false;
      const points = actual.points;
      return curve.points.every((point, index) => {
        const savedPoint = dictionary(points[index]);
        return savedPoint?.freq === point.freq && savedPoint.limit === point.limit;
      });
    });
  });
}
