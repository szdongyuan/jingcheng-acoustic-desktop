const UUID4_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const READABLE_RUN_ID_PATTERN = /^([A-Za-z0-9][A-Za-z0-9_-]{0,47})_(\d{8})_(\d{6})_([A-Z0-9]{6})$/;

export function isUuid4(value: unknown): value is string {
  return typeof value === 'string' && UUID4_PATTERN.test(value);
}

export function isRunId(value: unknown): value is string {
  if (typeof value !== 'string' || value.length < 23 || value.length > 71) return false;
  if (UUID4_PATTERN.test(value)) return true;
  const match = READABLE_RUN_ID_PATTERN.exec(value);
  if (!match) return false;
  const [, , ymd, hms] = match;
  const year = Number(ymd.slice(0, 4));
  const month = Number(ymd.slice(4, 6));
  const day = Number(ymd.slice(6, 8));
  const hour = Number(hms.slice(0, 2));
  const minute = Number(hms.slice(2, 4));
  const second = Number(hms.slice(4, 6));
  if (year < 1970 || month < 1 || month > 12) return false;
  const leap = (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
  const daysInMonth = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month - 1];
  if (day < 1 || day > daysInMonth) return false;
  return hour >= 0 && hour <= 23 && minute >= 0 && minute <= 59 && second >= 0 && second <= 60;
}
