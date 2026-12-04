export type Span = { min: number; max: number };
export type ChartViewport = { x: Span; y: Span };
export type ChartPoint = { x: number; y: number };
export type PlotArea = { left: number; right: number; top: number; bottom: number; width: number; height: number };

const wheelBase = 0.85;
const minimumBoxPixels = 4;

function width(span: Span) { return span.max - span.min; }

function clamp(value: number, min: number, max: number) {
  return Math.max(min, Math.min(max, value));
}

export function equalChartViewport(a: ChartViewport, b: ChartViewport) {
  return a.x.min === b.x.min && a.x.max === b.x.max && a.y.min === b.y.min && a.y.max === b.y.max;
}

export function chartValue(span: Span, fraction: number) {
  return span.min + fraction * width(span);
}

export function chartFraction(span: Span, value: number) {
  return (value - span.min) / width(span);
}

export function chartPointInside(plot: PlotArea, point: ChartPoint) {
  return plot.width > 0 && plot.height > 0 && point.x >= plot.left && point.x <= plot.right
    && point.y >= plot.top && point.y <= plot.bottom;
}

export function chartPointFraction(plot: PlotArea, point: ChartPoint): ChartPoint {
  return {
    x: clamp((point.x - plot.left) / plot.width, 0, 1),
    y: clamp((plot.bottom - point.y) / plot.height, 0, 1),
  };
}

export function clampChartPoint(plot: PlotArea, point: ChartPoint): ChartPoint {
  return { x: clamp(point.x, plot.left, plot.right), y: clamp(point.y, plot.top, plot.bottom) };
}

function sameSpan(a: Span, b: Span) { return a.min === b.min && a.max === b.max; }

function fitSpan(candidate: Span, full: Span, anchor: number, minimum: number, clampToFull = false): Span {
  const fullWidth = width(full);
  const proposedWidth = width(candidate);
  if (!Number.isFinite(fullWidth) || fullWidth <= 0 || !Number.isFinite(proposedWidth) || proposedWidth <= 0) return full;
  const precision = Math.max(Math.abs(full.min), Math.abs(full.max)) * Number.EPSILON * 2;
  const smallest = Math.min(fullWidth, Math.max(precision, minimum || fullWidth * 1e-10));
  const maxSpan = clampToFull ? fullWidth : 4 * fullWidth;
  const span = clamp(proposedWidth, smallest, maxSpan);
  const at = chartValue(candidate, anchor);
  // A pan can expose space beside the data on unbounded line charts, keeping
  // some of the data in sight; bounded heatmaps stay strictly inside full data.
  const overlap = Math.min(fullWidth, span) * 0.05;
  const minBound = clampToFull ? full.min : full.min + overlap - span;
  const maxBound = clampToFull ? full.max - span : full.max - overlap;
  const min = clamp(at - anchor * span, minBound, maxBound);
  if (span === proposedWidth && Math.abs(min - candidate.min) <= precision) return candidate;
  const max = min + span;
  return Number.isFinite(min) && Number.isFinite(max) && max > min ? { min, max } : full;
}

function reconcileAxis(view: Span, oldFull: Span, full: Span, minimum: number, clampToFull = false): Span {
  if (sameSpan(oldFull, full)) return view;
  if (sameSpan(view, oldFull)) return full;
  // Rolling data can replace the entire visible interval. Restore the new
  // full axis in that case, preserving the independent axis when possible.
  if (view.max <= full.min || view.min >= full.max) return full;
  return fitSpan(view, full, 0.5, minimum, clampToFull);
}

export function reconcileChartViewport(
  view: ChartViewport, oldFull: ChartViewport, full: ChartViewport, minimumX: number, clampToFull = false,
): ChartViewport {
  const x = reconcileAxis(view.x, oldFull.x, full.x, minimumX, clampToFull);
  const y = reconcileAxis(view.y, oldFull.y, full.y, 0, clampToFull);
  return x === view.x && y === view.y ? view : { x, y };
}

export function chartWheelScale(delta: number, mode: number, plotHeight: number) {
  const pixels = delta * (mode === 1 ? 16 : mode === 2 ? plotHeight : 1);
  return Number.isFinite(pixels) ? wheelBase ** (clamp(-pixels, -360, 360) / 120) : 1;
}

export function zoomChartViewport(
  view: ChartViewport, full: ChartViewport, anchor: ChartPoint, scale: number, minimumX: number, clampToFull = false,
): ChartViewport {
  const zoom = (span: Span, fraction: number) => {
    const at = chartValue(span, fraction);
    return { min: at - (at - span.min) * scale, max: at + (span.max - at) * scale };
  };
  return {
    x: fitSpan(zoom(view.x, anchor.x), full.x, anchor.x, minimumX, clampToFull),
    y: fitSpan(zoom(view.y, anchor.y), full.y, anchor.y, 0, clampToFull),
  };
}

export function panChartViewport(
  view: ChartViewport, full: ChartViewport, plot: PlotArea, delta: ChartPoint, minimumX: number, clampToFull = false,
): ChartViewport {
  const shift = (span: Span, fraction: number) => {
    const move = width(span) * fraction;
    return { min: span.min + move, max: span.max + move };
  };
  return {
    x: fitSpan(shift(view.x, -delta.x / plot.width), full.x, 0.5, minimumX, clampToFull),
    y: fitSpan(shift(view.y, delta.y / plot.height), full.y, 0.5, 0, clampToFull),
  };
}

export function boxChartViewport(
  view: ChartViewport, full: ChartViewport, plot: PlotArea, start: ChartPoint, end: ChartPoint, minimumX: number, clampToFull = false,
): ChartViewport | null {
  if (Math.abs(start.x - end.x) < minimumBoxPixels || Math.abs(start.y - end.y) < minimumBoxPixels) return null;
  const a = chartPointFraction(plot, start);
  const b = chartPointFraction(plot, end);
  const range = (span: Span, from: number, to: number) => ({
    min: chartValue(span, Math.min(from, to)), max: chartValue(span, Math.max(from, to)),
  });
  return {
    x: fitSpan(range(view.x, a.x, b.x), full.x, 0.5, minimumX, clampToFull),
    y: fitSpan(range(view.y, a.y, b.y), full.y, 0.5, 0, clampToFull),
  };
}
