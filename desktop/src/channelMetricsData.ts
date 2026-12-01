import { dictionary, finite } from './analysisData';

const splLimitFields = ['spl_lower_limit', 'spl_upper_limit', 'spl_average_lower_limit', 'spl_average_upper_limit'] as const;
const splNumericFields = ['spl_time_constant', ...splLimitFields] as const;
const splFlagFields = [
  'spl_lower_enabled', 'spl_upper_enabled', 'spl_average_lower_enabled', 'spl_average_upper_enabled',
] as const;
const loudnessNumericFields = [
  'loudness_lower_limit', 'loudness_upper_limit', 'loudness_average_lower_limit', 'loudness_average_upper_limit',
] as const;
const loudnessFlagFields = [
  'loudness_lower_enabled', 'loudness_upper_enabled', 'loudness_average_lower_enabled', 'loudness_average_upper_enabled',
] as const;
const loudnessFields = [...loudnessNumericFields, ...loudnessFlagFields] as const;
const stftNumbers = {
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
export const stftWinLengths = ['256', '512', '1024', '2048', '4096'] as const;
export const loudnessUnits = ['sone', 'phon'] as const;
const acousticChoices = {
  spl_weighting: weightingValues, fft_weighting: weightingValues, oct_weighting: weightingValues,
  fft_nfft: fftSizes, fft_x_axis_scale: ['linear', 'log'],
} as const;
const stftChoices = { stft_score_summary_mode: ['min', 'mean', 'percentile'] } as const;
const choiceFields = { ...acousticChoices, loudness_unit: loudnessUnits, ...stftChoices } as const;
const curveFields = ['fft_band_limits', 'oct_band_limits'] as const;

type NumericField = typeof numericFields[number];
export type FlagField = typeof flagFields[number];
type ChoiceField = keyof typeof choiceFields;
export type TextField = NumericField | ChoiceField | 'stft_win_length' | 'stft_hop';
type CurveField = typeof curveFields[number];
type GoldenMode = 'off' | 'absolute' | 'delta';
export type CurveKind = 'lower' | 'upper';
export type CurvePoint = { id: number; frequency: string; limit: string };
export type Curve = { id: number; kind: CurveKind | ''; points: CurvePoint[] };
type SavedCurve = { kind: CurveKind; points: { freq: number; limit: number }[] };
const limitFields = [...splLimitFields, ...loudnessNumericFields] as const;
const limitFlags = [...splFlagFields, ...loudnessFlagFields] as const;
export type LimitField = typeof limitFields[number];
export type LimitFlag = typeof limitFlags[number];
export type LimitDraft = { text: Record<LimitField, string>; flags: Record<LimitFlag, boolean> };
type LimitSet = Record<LimitField, number> & LimitDraft['flags'];
export type LimitErrors = Partial<Record<LimitField, string>>;

export const steadyNumberFields = {
  duration_sec: { label: '平稳段时长（秒）', min: 0.2, max: 10, error: '平稳段时长须在 0.2–10.0 秒之间。' },
  start_offset_min_sec: { label: '起始偏移下限（秒）', min: 0, max: 5, error: '起始偏移下限须在 0.0–5.0 秒之间。' },
  start_offset_max_sec: { label: '起始偏移上限（秒）', min: 0, max: 5, error: '起始偏移上限须在 0.0–5.0 秒之间。' },
} as const;
export type SteadyNumberField = keyof typeof steadyNumberFields;
export const steadyGeometryFields = Object.keys(steadyNumberFields) as SteadyNumberField[];
export const steadyModeOptions = [
  ['max_of_segments', '取第 3、4 段平稳段较大值'],
  ['combined_average', '第 3、4 段平稳段合并平均'],
  ['separate_segments', '第 3、4 段分别判定（独立上下限）'],
] as const;
type SteadyMode = typeof steadyModeOptions[number][0];
const segments = ['segment3_limits', 'segment4_limits'] as const;
type Segment = typeof segments[number];
type SteadyModeState = { enabled: boolean; aggregation_mode: SteadyMode };
type SteadyConfig = SteadyModeState & Record<SteadyNumberField, number> & Record<Segment, LimitSet>;
export type SteadyDraft = SteadyModeState & Record<SteadyNumberField, string> & Record<Segment, LimitDraft>;
type GeometryErrors = Partial<Record<SteadyNumberField, string>>;
export type SteadyErrors = { geometry: GeometryErrors } & Record<Segment, LimitErrors>;
type SteadyPatch = Partial<Omit<SteadyConfig, Segment> & Record<Segment, Partial<LimitSet>>>;
type SettingsPatch = Partial<Record<TextField | FlagField, string | number | boolean> & Record<CurveField, SavedCurve[]> & {
  steady_segment_config: SteadyPatch;
}>;
type MetricSettings = Record<string, unknown> & { steady_segment_config?: SteadyConfig | null };

const defaultLimits: LimitSet = {
  spl_lower_enabled: false, spl_lower_limit: 40, spl_upper_enabled: false, spl_upper_limit: 85,
  spl_average_lower_enabled: false, spl_average_lower_limit: 40, spl_average_upper_enabled: false, spl_average_upper_limit: 85,
  loudness_lower_enabled: false, loudness_lower_limit: 0, loudness_upper_enabled: false, loudness_upper_limit: 60,
  loudness_average_lower_enabled: false, loudness_average_lower_limit: 0, loudness_average_upper_enabled: false, loudness_average_upper_limit: 60,
};
const defaultSteadyConfig: SteadyConfig = {
  enabled: true, duration_sec: 1.2, start_offset_min_sec: 0.4, start_offset_max_sec: 0.6, aggregation_mode: 'max_of_segments',
  segment3_limits: defaultLimits, segment4_limits: defaultLimits,
};

function mapFields<K extends string, T>(keys: readonly K[], value: (key: K) => T): Record<K, T> {
  return Object.fromEntries(keys.map(key => [key, value(key)])) as Record<K, T>;
}

function steadyDraft(config: SteadyConfig): SteadyDraft {
  return {
    enabled: config.enabled, aggregation_mode: config.aggregation_mode,
    ...mapFields(steadyGeometryFields, field => String(config[field])),
    ...mapFields(segments, segment => ({
      text: mapFields(limitFields, field => String(config[segment][field])),
      flags: mapFields(limitFlags, field => config[segment][field]),
    })),
  };
}

export function defaultSteadyDraft(): SteadyDraft {
  return steadyDraft(defaultSteadyConfig);
}

export function copySegment3LimitsToSegment4(draft: SteadyDraft): SteadyDraft {
  const { text, flags } = draft.segment3_limits;
  return { ...draft, segment4_limits: { text: { ...text }, flags: { ...flags } } };
}

export function enabledRuleCount(draft: LimitDraft): number {
  return limitFlags.filter(field => draft.flags[field]).length;
}

export type MetricChannel = {
  channel_index: number;
  recording: boolean;
  revision: string;
  settings: MetricSettings;
  stft_params_materialized: boolean;
  fft_golden_mode: GoldenMode;
  oct_golden_mode: GoldenMode;
  has_golden_sample: boolean;
};

export type MetricsDraft = {
  text: Record<TextField, string>;
  flags: Record<FlagField, boolean>;
  curves: Record<CurveField, Curve[] | null>;
  editedCurves: ReadonlySet<CurveField>;
  steady: SteadyDraft | null | undefined;
};

export function hasLoudnessSettings(settings: MetricChannel['settings']): boolean {
  return ['loudness_unit', ...loudnessFields].every(name => Object.hasOwn(settings, name));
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
    || !goldenMode(data.oct_golden_mode) || typeof data.has_golden_sample !== 'boolean'
    || (Object.hasOwn(data, 'stft_params_materialized') && typeof data.stft_params_materialized !== 'boolean')) return null;
  const settings = dictionary(data.settings);
  if (!settings || ![...splNumericFields, ...splFlagFields, ...Object.keys(acousticChoices), ...curveFields]
    .every(key => Object.hasOwn(settings, key))) return null;
  let parsed: MetricSettings = settings;
  const raw = settings.steady_segment_config;
  if (Object.hasOwn(settings, 'steady_segment_config') && raw !== null) {
    // Stored JSON may omit fields covered by the backend's serde defaults.
    const steady = readWithDefaults(raw, defaultSteadyConfig);
    // An invalid legacy unit remains unset in the draft. Check the bounds here,
    // but defer unit-specific conversion until there is a valid selected unit.
    const unit = choiceText('loudness_unit', settings.loudness_unit);
    if (!steady || !steadyModeOptions.some(([mode]) => mode === steady.aggregation_mode)
      || validateSteadyDraft(steadyDraft(steady), unit).error) return null;
    parsed = { ...settings, steady_segment_config: steady };
  }
  const { channel_index, recording, revision, fft_golden_mode, oct_golden_mode, has_golden_sample } = data;
  return { channel_index, recording, revision, settings: parsed, fft_golden_mode, oct_golden_mode, has_golden_sample,
    stft_params_materialized: data.stft_params_materialized !== false };
}

function readWithDefaults<T extends object>(value: unknown, defaults: T): T | null {
  const raw = dictionary(value);
  if (!raw) return null;
  const parsed = { ...defaults };
  for (const [name, field] of Object.entries(raw)) {
    if (!Object.hasOwn(defaults, name)) return null;
    const key = name as keyof T;
    const fallback = defaults[key];
    if (typeof fallback === 'object' && fallback !== null) {
      const nested = readWithDefaults(field, fallback);
      if (!nested) return null;
      parsed[key] = nested;
    } else {
      if (typeof field !== typeof fallback || (typeof field === 'number' && !Number.isFinite(field))) return null;
      parsed[key] = field as T[keyof T];
    }
  }
  return parsed;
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
  const text = field === 'fft_nfft' ? numericText(value) : value;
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

function validWinLength(text: string): boolean {
  return (stftWinLengths as readonly string[]).includes(text);
}

function validHop(hop: unknown, winLength: number): hop is number {
  return finite(hop) && Number.isInteger(hop) && hop >= 64 && hop <= winLength;
}

function savedStftPair(settings: MetricSettings) {
  const win = numericText(settings.stft_win_length);
  const legacy = numericText(settings.stft_nfft);
  const winLength = validWinLength(win) ? Number(win) : validWinLength(legacy) ? Number(legacy) : legacy === '8192' ? 4096 : 1024;
  const overlap = settings.stft_overlap;
  const hop = validHop(settings.stft_hop, winLength) ? settings.stft_hop
    : Math.max(64, Math.round(winLength * (1 - (finite(overlap) && overlap >= 0 && overlap < 1 ? overlap : 0.5))));
  return { winLength, hop };
}

export function metricsDraft(settings: MetricChannel['settings'], nextId: () => number): MetricsDraft {
  const { winLength, hop } = savedStftPair(settings);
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
      stft_win_length: String(winLength), stft_hop: String(hop),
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
    steady: settings.steady_segment_config ? steadyDraft(settings.steady_segment_config) : settings.steady_segment_config,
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

function validateBounds(draft: LimitDraft, unit: string, edited?: (field: LimitField | LimitFlag) => boolean): LimitErrors {
  const errors: LimitErrors = {};
  for (const [prefix, label] of [
    ['spl', 'SPL'], ['spl_average', 'Leq'], ['loudness', '响度'], ['loudness_average', '平均响度'],
  ] as const) {
    const lowerEnabled = `${prefix}_lower_enabled` as const;
    const upperEnabled = `${prefix}_upper_enabled` as const;
    const lowerLimit = `${prefix}_lower_limit` as const;
    const upperLimit = `${prefix}_upper_limit` as const;
    const loudness = prefix.startsWith('loudness');
    if (edited && ![lowerEnabled, upperEnabled, lowerLimit, upperLimit].some(edited)) continue;
    const lower = parseNumber(draft.text[lowerLimit]);
    const upper = parseNumber(draft.text[upperLimit]);
    const errorFor = (value: number | null) => loudness ? loudnessLimitError(value, unit) : value === null ? '请输入有限的声压级限值。' : '';
    for (const [flag, field, number] of [[lowerEnabled, lowerLimit, lower], [upperEnabled, upperLimit, upper]] as const) {
      if (edited && !draft.flags[flag]) continue; // Inactive legacy values need not be repaired unless edited.
      const error = errorFor(number);
      if (error) errors[field] = error;
    }
    if (draft.flags[lowerEnabled] && draft.flags[upperEnabled] && lower !== null && upper !== null && lower >= upper
      && !errors[lowerLimit] && !errors[upperLimit]) {
      errors[lowerLimit] = errors[upperLimit] = `${label} 下限须小于上限。`;
    }
  }
  return errors;
}

function validateSteadyDraft(draft: SteadyDraft, unit: string): { config: SteadyConfig; error: '' } | { errors: SteadyErrors; error: string } {
  const geometry: GeometryErrors = {};
  const numbers = mapFields(steadyGeometryFields, field => {
    const value = parseNumber(draft[field]);
    const rule = steadyNumberFields[field];
    if (value === null || value < rule.min || value > rule.max) geometry[field] = rule.error;
    return value;
  });
  const { start_offset_min_sec: min, start_offset_max_sec: max } = numbers;
  if (!geometry.start_offset_min_sec && !geometry.start_offset_max_sec && min !== null && max !== null && min > max) {
    geometry.start_offset_min_sec = geometry.start_offset_max_sec = '起始偏移上限不得小于下限。';
  }
  const errors = { geometry, ...mapFields(segments, segment => validateBounds(draft[segment], unit)) };
  const third = Object.values(errors.segment3_limits)[0];
  const fourth = Object.values(errors.segment4_limits)[0];
  const error = Object.values(geometry)[0] || (third ? `第 3 段：${third}` : fourth ? `第 4 段：${fourth}` : '');
  if (error) return { errors, error };
  // All fields have passed the finite-number and range checks above.
  return { error: '', config: {
    enabled: draft.enabled, aggregation_mode: draft.aggregation_mode, ...numbers as Record<SteadyNumberField, number>,
    ...mapFields(segments, segment => ({
      ...draft[segment].flags, ...mapFields(limitFields, field => Number(draft[segment].text[field])),
    })),
  } };
}

function changedFields<T extends object>(before: T, after: T): Partial<T> {
  const patch: Partial<T> = {};
  for (const key of Object.keys(after) as (keyof T)[]) {
    if (before[key] !== after[key]) patch[key] = after[key];
  }
  return patch;
}

function steadyDiff(before: SteadyConfig, after: SteadyConfig): SteadyPatch {
  const { segment3_limits, segment4_limits, ...main } = before;
  const { segment3_limits: third, segment4_limits: fourth, ...next } = after;
  const patch: SteadyPatch = changedFields(main, next);
  const thirdPatch = changedFields(segment3_limits, third);
  const fourthPatch = changedFields(segment4_limits, fourth);
  if (Object.keys(thirdPatch).length) patch.segment3_limits = thirdPatch;
  if (Object.keys(fourthPatch).length) patch.segment4_limits = fourthPatch;
  return patch;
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

type PatchResult = {
  dirty: boolean; patch: SettingsPatch; error: string;
  limitErrors?: LimitErrors; steadyErrors?: SteadyErrors; expectedSteady?: SteadyConfig; hopError?: string;
};

export function metricsPatch(settings: MetricChannel['settings'], draft: MetricsDraft, stftParamsMaterialized = true): PatchResult {
  const patch: SettingsPatch = {};
  const unit = choiceText('loudness_unit', draft.text.loudness_unit);
  const numericLimitErrors: LimitErrors = {};
  let error = '';
  for (const name of numericFields) {
    const text = draft.text[name];
    if (text === numericText(settings[name])) continue;
    const value = parseNumber(text);
    const rule = stftNumberRules[name as StftNumberField];
    let issue = '';
    if (rule) {
      if (value === null || !rule.accepts(value)) issue = rule.error;
    } else if (name === 'spl_time_constant') {
      if (value === null || value <= 0) issue = 'SPL 时间常数须为大于零的有限数值。';
    } else {
      issue = name.startsWith('loudness') ? loudnessLimitError(value, unit) : value === null ? '声压级限值须为有限数值。' : '';
      if (issue) numericLimitErrors[name as LimitField] = issue;
    }
    if (issue) error ||= issue;
    else if (value !== null && value !== settings[name]) patch[name] = value;
  }
  for (const name of Object.keys(choiceFields) as ChoiceField[]) {
    const value = draft.text[name];
    if (value === choiceText(name, settings[name])) continue;
    if (!(choiceFields[name] as readonly string[]).includes(value)) {
      error ||= name === 'loudness_unit' ? '请选择响度单位。' : name.startsWith('stft_')
        ? '请选择有效的 STFT 评分汇总方式。' : '请选择有效的计权、FFT 点数和横轴。';
      continue;
    }
    patch[name] = name === 'fft_nfft' ? Number(value) : value;
  }
  for (const name of flagFields) {
    if (draft.flags[name] !== (settings[name] === true)) patch[name] = draft.flags[name];
  }
  if (draft.flags.stft_color_scale_enabled
    && ['stft_color_scale_enabled', 'stft_color_scale_min_db', 'stft_color_scale_max_db'].some(name => Object.hasOwn(patch, name))) {
    const lower = parseNumber(draft.text.stft_color_scale_min_db);
    const upper = parseNumber(draft.text.stft_color_scale_max_db);
    if (lower === null || upper === null || !Number.isFinite(upper - lower) || lower >= upper) {
      error ||= '固定色阶须使用有限数值，且下限小于上限。';
    }
  }
  if (Object.hasOwn(patch, 'stft_score_harmonic_start_order') || Object.hasOwn(patch, 'stft_score_harmonic_end_order')) {
    const start = parseNumber(draft.text.stft_score_harmonic_start_order);
    const end = parseNumber(draft.text.stft_score_harmonic_end_order);
    if (start === null || end === null || start > end) error ||= '起始谐波阶次须小于或等于结束阶次。';
  }
  const boundErrors = validateBounds(draft, unit, name => Object.hasOwn(patch, name)
    || Object.hasOwn(numericLimitErrors, name) || (patch.loudness_unit !== undefined && name.startsWith('loudness')));
  const limitErrors = { ...boundErrors, ...numericLimitErrors };
  const savedSteady = settings.steady_segment_config;
  const steady = draft.steady;
  let steadyErrors: SteadyErrors | undefined;
  let expectedSteady: SteadyConfig | undefined;
  if (steady) {
    // Turning off never commits edits to the disabled fields. Re-check the stored
    // segment limits under the selected unit, even when those limits are hidden.
    const effective = !steady.enabled && savedSteady ? { ...steadyDraft(savedSteady), enabled: false } : steady;
    const checked = validateSteadyDraft(effective, unit);
    if ('errors' in checked) {
      steadyErrors = checked.errors;
      error ||= checked.error;
    } else {
      const edit = savedSteady ? steadyDiff(savedSteady, checked.config) : checked.config;
      if (Object.keys(edit).length) patch.steady_segment_config = edit;
      if (patch.steady_segment_config || patch.loudness_unit) expectedSteady = checked.config;
    }
  } else if (steady === null && patch.loudness_unit) {
    error ||= '平稳段设置已损坏，请修复后再更改响度单位。';
  }
  if (!unit && (patch.steady_segment_config || loudnessFields.some(name => Object.hasOwn(patch, name)))) {
    error ||= '请选择响度单位。';
  }
  error ||= Object.values(limitErrors)[0] ?? '';
  for (const field of draft.editedCurves) {
    const curves = draft.curves[field];
    const saved = curves && savedCurves(curves);
    if (!saved) {
      const metric = field === 'fft_band_limits' ? 'FFT' : '倍频程';
      error ||= `${metric} 每条曲线须包含至少两个不同的正频率及相应有限限值。`;
      continue;
    }
    const original = draftCurves(settings[field], () => 0);
    if (!original || JSON.stringify(savedCurves(original)) !== JSON.stringify(saved)) patch[field] = saved;
  }
  const { stft_win_length, stft_hop } = draft.text;
  const winLength = Number(stft_win_length);
  const hop = parseNumber(stft_hop);
  const before = savedStftPair(settings);
  const stftDirty = winLength !== before.winLength || hop !== before.hop;
  const dirty = stftDirty || Object.keys(patch).length > 0;
  let hopError: string | undefined;
  if (!validWinLength(stft_win_length)) error ||= '请选择有效的 STFT 窗长。';
  else if (!validHop(hop, winLength)) hopError = `STFT 步长须为 64–${winLength} 之间的整数。`;
  else if (stftDirty || !stftParamsMaterialized) {
    patch.stft_win_length = winLength;
    patch.stft_hop = hop;
  }
  if (error || hopError) return { dirty: true, patch: {}, error, hopError, limitErrors, steadyErrors };
  return { dirty, patch, error: '', expectedSteady };
}

export function confirmsMetricsPatch(settings: MetricChannel['settings'], { patch, expectedSteady }: PatchResult): boolean {
  const actualSteady = settings.steady_segment_config;
  if (expectedSteady && (!actualSteady || Object.keys(steadyDiff(actualSteady, expectedSteady)).length)) return false;
  return Object.entries(patch).every(([name, value]) => {
    if (name === 'steady_segment_config') return true; // Verified against the full merged config above.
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
