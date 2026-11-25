const tickTolerance = 1e-9;
const niceMultipliers = [1, 5, 2]; // In order of tie preference.

function decimalValue(coefficient: number, exponent: number) {
  return Number(`${coefficient}e${exponent}`);
}

function tickTarget(count: number) {
  return Number.isFinite(count) ? Math.max(2, Math.round(count)) : 2;
}

export function linearTicks(min: number, max: number, targetCount: number): { values: number[]; step: number } {
  if (!Number.isFinite(min) || !Number.isFinite(max) || max <= min) return { values: [], step: 1 };
  targetCount = tickTarget(targetCount);
  const intervals = targetCount - 1;
  const span = max - min;
  const rough = Number.isFinite(span) ? span / intervals
    : intervals === 1 ? Math.max(-min, max) : max / intervals - min / intervals;
  const decade = Math.floor(Math.log10(rough || Number.MIN_VALUE));
  type Candidate = { step: number; exponent: number; multiplier: number; first: number; count: number; error: number };
  let best: Candidate | undefined;
  for (const multiplier of niceMultipliers) {
    // Inspect the largest step first for ties within the same multiplier.
    for (let exponent = decade + 1; exponent >= decade - 1; exponent--) {
      const step = decimalValue(multiplier, exponent);
      if (!Number.isFinite(step) || step <= 0) continue;
      const first = Math.ceil(min / step - tickTolerance);
      const last = Math.floor(max / step + tickTolerance);
      const count = Math.max(0, last - first + 1);
      if (!Number.isSafeInteger(first) || !Number.isSafeInteger(last) || !Number.isSafeInteger(count)) continue;
      const error = Math.abs(count - targetCount);
      if (!best || (count >= 2 && best.count < 2) || ((count >= 2) === (best.count >= 2) && error < best.error)) {
        best = { step, exponent, multiplier, first, count, error };
      }
    }
  }
  if (!best) return { values: [min || 0, max || 0], step: 1 };
  const { step, exponent, multiplier, first, count } = best;
  const tolerance = step * tickTolerance;
  const values: number[] = [];
  for (let offset = 0; offset < count; offset++) {
    // Construct directly at the step's decimal precision, without accumulated rounding error.
    const tick = decimalValue((first + offset) * multiplier, exponent);
    if (!Number.isFinite(tick) || tick < min - tolerance || tick > max + tolerance) continue;
    const value = Math.max(min, Math.min(max, tick)) || 0;
    if (values.at(-1) !== value) values.push(value);
  }
  return { values: values.length ? values : [min || 0, max || 0], step };
}

export function logTicks(logMin: number, logMax: number, maxTicks: number): { values: number[]; logPositions: number[]; step?: number } {
  if (!Number.isFinite(logMin) || !Number.isFinite(logMax) || logMax <= logMin) return { values: [], logPositions: [] };
  const min = 10 ** logMin;
  const max = 10 ** logMax;
  if (min === 0 || !Number.isFinite(max)) return { values: [], logPositions: [] };
  if (logMax - logMin < 0.75) {
    const { values, step } = linearTicks(min, max, maxTicks);
    return { values, logPositions: values.map(Math.log10), step };
  }

  const ticks: { value: number; multiplier: number }[] = [];
  for (let exponent = Math.floor(logMin); exponent <= Math.ceil(logMax); exponent++) {
    for (const multiplier of [1, 2, 5]) {
      const value = decimalValue(multiplier, exponent);
      if (value >= min * (1 - tickTolerance) && value <= max * (1 + tickTolerance) && Number.isFinite(value)) {
        ticks.push({ value, multiplier });
      }
    }
  }
  // The linear target allows ~58 px per label. Compact log labels can use about
  // half that; the canvas still checks actual spacing at each tick position.
  const budget = tickTarget(maxTicks) * 2;
  const fifths = ticks.filter(tick => tick.multiplier !== 2);
  const decades = fifths.filter(tick => tick.multiplier === 1);
  const selected = ticks.length <= budget ? ticks : fifths.length <= budget ? fifths : decades;
  const values = selected.map(tick => tick.value);
  return { values, logPositions: values.map(Math.log10) };
}

function trimFraction(rounded: string) {
  return rounded.replace(/(\.\d*?[1-9])0+$|\.0+$/, '$1');
}

export function formatTickLabel(value: number, step?: number): string {
  if (!Number.isFinite(value)) return '—';
  const magnitude = Math.abs(value);
  const zeroThreshold = 1e-12 * Math.max(1, step ?? 1);
  const halfStep = step !== undefined && step > 0 ? step / 2 : Infinity;
  // Keep the usual zero tolerance without hiding genuine ticks on a very fine axis.
  if (value === 0 || magnitude < Math.min(zeroThreshold, halfStep)) return '0';
  const unit = magnitude >= 1_000_000 ? 1_000_000 : magnitude >= 1000 ? 1000 : 1;
  const scaledStep = step === undefined ? 0 : step / unit;
  const stepExponent = scaledStep > 0 ? Math.floor(Math.log10(scaledStep) + 1e-9) : undefined;
  const rawDecimals = stepExponent === undefined ? 3 : Math.max(0, -stepExponent);
  if (unit === 1 && (magnitude < 1e-6 || rawDecimals > (magnitude >= 1e-4 ? 9 : 6))) {
    const exponent = Math.floor(Math.log10(magnitude) + 1e-9);
    // An offset axis can need more mantissa digits than a span near zero.
    const digits = Math.min(16, Math.max(0, stepExponent === undefined ? 2 : exponent - stepExponent));
    const [mantissa, power] = value.toExponential(digits).split('e');
    return `${trimFraction(mantissa)}e${power}`;
  }
  const suffix = unit === 1_000_000 ? 'M' : unit === 1000 ? 'k' : '';
  if (unit > 1 && rawDecimals > 6 && magnitude < 1e21) {
    // Shift the decimal in the text: floating-point division can merge nearby ticks.
    const places = unit === 1_000_000 ? 6 : 3;
    const [whole, fraction = ''] = value.toFixed(Math.min(16, rawDecimals - places)).split('.');
    const point = whole.length - places;
    return trimFraction(`${whole.slice(0, point)}.${whole.slice(point)}${fraction}`) + suffix;
  }
  const rounded = (value / unit).toFixed(unit === 1 ? rawDecimals : Math.min(6, rawDecimals));
  return Number(rounded) === 0 ? '0' : trimFraction(rounded) + suffix;
}
