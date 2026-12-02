export const DEFAULT_CARD_V_PEAK = 1;
export const DEFAULT_SENSITIVITY_MV_PA = 50;
const REF_PRESSURE_PA = 20e-6;
const LOG10_REF_PRESSURE = Math.log10(REF_PRESSURE_PA);

function isPositiveFinite(value: number | null | undefined): value is number {
  return value != null && Number.isFinite(value) && value > 0;
}

/** dB SPL for a 1.0 Vrms signal; the hardware range is validated, not used as a reference. */
export function correctionDbFromPhysical(
  fullScaleVPeak: number | null | undefined,
  sensitivityMvPa: number | null | undefined,
): number | null {
  if ((fullScaleVPeak !== undefined && !isPositiveFinite(fullScaleVPeak)) || !isPositiveFinite(sensitivityMvPa)) return null;
  return 20 * (3 - Math.log10(sensitivityMvPa) - LOG10_REF_PRESSURE);
}

export function sensitivityMvPaFromCorrectionDb(
  correctionDb: number | null | undefined,
  fullScaleVPeak?: number | null,
): number | null {
  if (correctionDb == null || !Number.isFinite(correctionDb)
    || (fullScaleVPeak !== undefined && !isPositiveFinite(fullScaleVPeak))) return null;
  const value = Math.pow(10, 3 - LOG10_REF_PRESSURE - correctionDb / 20);
  return Number.isFinite(value) && value > 0 ? value : null;
}

/** Sinusoidal RMS-equivalent chain full scale (dB SPL), matching microphone-scan-studio. */
export function chainFullScaleSpl(
  fullScaleVPeak: number | null | undefined,
  sensitivityMvPa: number | null | undefined,
): number | null {
  if (
    fullScaleVPeak == null ||
    sensitivityMvPa == null ||
    !Number.isFinite(fullScaleVPeak) ||
    !Number.isFinite(sensitivityMvPa) ||
    fullScaleVPeak <= 0 ||
    sensitivityMvPa <= 0
  ) {
    return null;
  }
  return (
    20 *
    (Math.log10(fullScaleVPeak) -
      Math.log10(sensitivityMvPa) +
      3 -
      Math.log10(Math.SQRT2) -
      LOG10_REF_PRESSURE)
  );
}

/** Live level (dB SPL) from physical AC RMS voltage. */
export function liveSplFromRmsVolts(
  acRmsVolts: number | null | undefined,
  sensitivityMvPa: number | null | undefined,
): number | null {
  if (acRmsVolts == null || !Number.isFinite(acRmsVolts) || acRmsVolts < 0 || !isPositiveFinite(sensitivityMvPa)) return null;
  if (acRmsVolts === 0) return -Infinity;
  return 20 * (Math.log10(acRmsVolts) - Math.log10(sensitivityMvPa) + 3 - LOG10_REF_PRESSURE);
}

/** Legacy signature; AC RMS is now in volts and the range is only validated. */
export function liveSplFromRmsFs(
  acRmsVolts: number | null | undefined,
  fullScaleVPeak: number | null | undefined,
  sensitivityMvPa: number | null | undefined,
): number | null {
  if (fullScaleVPeak !== undefined && !isPositiveFinite(fullScaleVPeak)) return null;
  return liveSplFromRmsVolts(acRmsVolts, sensitivityMvPa);
}

export function numberText(value: number | null | undefined, digits = 3): string {
  return value == null || Number.isNaN(value)
    ? '—'
    : value === -Infinity
      ? '−∞'
      : Number.isFinite(value)
        ? value.toFixed(digits)
        : '—';
}

export function cleanNumericText(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value) || value <= 0) return '';
  return String(Number(value.toPrecision(10)));
}

export function sanitizeDeviceText(text: string): string {
  return text.replace(/\s*C\s*P\s*A\s*L\s*/gi, '').replace(/\s{2,}/g, ' ').trim();
}
