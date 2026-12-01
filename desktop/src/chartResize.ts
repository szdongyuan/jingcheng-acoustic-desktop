export type ResizeEdge = 'n' | 's' | 'e' | 'w' | 'nw' | 'ne' | 'sw' | 'se';
export type FloatingRect = { left: number; top: number; width: number; height: number };
type Bounds = Pick<DOMRectReadOnly, 'left' | 'top' | 'right' | 'bottom'>;

const minWidth = 240;
const minHeight = 190;
const clamp = (value: number, min: number, max: number) => Math.min(Math.max(value, min), max);

export function clampFloatingRect(rect: FloatingRect, bounds: Bounds): FloatingRect {
  const availableWidth = bounds.right - bounds.left;
  const availableHeight = bounds.bottom - bounds.top;
  const width = clamp(rect.width, Math.min(minWidth, availableWidth), availableWidth);
  const height = clamp(rect.height, Math.min(minHeight, availableHeight), availableHeight);
  return {
    left: clamp(rect.left, bounds.left, bounds.right - width),
    top: clamp(rect.top, bounds.top, bounds.bottom - height),
    width, height,
  };
}

export function resizeFloatingRect(rect: FloatingRect, edge: ResizeEdge, dx: number, dy: number, bounds: Bounds): FloatingRect {
  const start = clampFloatingRect(rect, bounds);
  const minimumWidth = Math.min(minWidth, bounds.right - bounds.left);
  const minimumHeight = Math.min(minHeight, bounds.bottom - bounds.top);
  let { left, top } = start;
  let right = left + start.width;
  let bottom = top + start.height;
  if (edge.includes('w')) left = clamp(left + dx, bounds.left, right - minimumWidth);
  if (edge.includes('e')) right = clamp(right + dx, left + minimumWidth, bounds.right);
  if (edge.includes('n')) top = clamp(top + dy, bounds.top, bottom - minimumHeight);
  if (edge.includes('s')) bottom = clamp(bottom + dy, top + minimumHeight, bounds.bottom);
  return { left, top, width: right - left, height: bottom - top };
}
