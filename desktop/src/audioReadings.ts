export const DEFAULT_CARD_V_PEAK = 1;
export const DEFAULT_SENSITIVITY_MV_PA = 1000;
const REF_PRESSURE_PA = 20e-6;
const LOG10_REF_PRESSURE = Math.log10(REF_PRESSURE_PA);

export function correctionDbFromPhysical(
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
  return 20 * (Math.log10(fullScaleVPeak) - Math.log10(sensitivityMvPa) + 3 - LOG10_REF_PRESSURE);
}

export function sensitivityMvPaFromCorrectionDb(
  correctionDb: number | null | undefined,
  fullScaleVPeak: number | null | undefined,
): number | null {
  if (
    correctionDb == null ||
    fullScaleVPeak == null ||
    !Number.isFinite(correctionDb) ||
    !Number.isFinite(fullScaleVPeak) ||
    fullScaleVPeak <= 0
  ) {
    return null;
  }
  const value = Math.pow(10, Math.log10(fullScaleVPeak) + 3 - LOG10_REF_PRESSURE - correctionDb / 20);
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

/** Live level (dB SPL) from digital AC RMS normalized re 1 FS. */
export function liveSplFromRmsFs(
  acRmsFs: number | null | undefined,
  fullScaleVPeak: number | null | undefined,
  sensitivityMvPa: number | null | undefined,
): number | null {
  if (
    acRmsFs == null ||
    !Number.isFinite(acRmsFs) ||
    acRmsFs < 0 ||
    fullScaleVPeak == null ||
    sensitivityMvPa == null ||
    !Number.isFinite(fullScaleVPeak) ||
    !Number.isFinite(sensitivityMvPa) ||
    fullScaleVPeak <= 0 ||
    sensitivityMvPa <= 0
  ) {
    return null;
  }
  if (acRmsFs === 0) return -Infinity;
  return (
    20 *
    (Math.log10(acRmsFs) +
      Math.log10(fullScaleVPeak) -
      Math.log10(sensitivityMvPa) +
      3 -
      LOG10_REF_PRESSURE)
  );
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
