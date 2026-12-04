import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type PointerEvent, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import type { ImportedFrameRange } from './importedAudioData';
import type { ColorScaleDb, QuantizedGrid } from './analysisData';
import type { SteadyChartBand, SteadyHighlight } from './analysisResult';
import { currentAxisLabel, type CurrentPoint, type CurrentTrace } from './currentTrace';
import { chartCsv, readSpectrumCsv, visibleFrequencyHz, writeChartImage, writeChartOutput, type NativeSpectrumCsv } from './chartOutput';
import { formatTickLabel, linearTicks, logTicks } from './chartTicks';
import {
  boxChartViewport, chartFraction, chartPointFraction, chartPointInside, chartValue, chartWheelScale, clampChartPoint,
  equalChartViewport, panChartViewport, reconcileChartViewport, zoomChartViewport,
  type ChartPoint, type ChartViewport, type PlotArea, type Span,
} from './chartViewport';

export type AnalysisSample = number | null;
type PlotInsets = { left: number; right: number; top: number; bottom: number };
type CanvasView = { plot: PlotArea; canvasWidth: number; canvasHeight: number; visible: ChartViewport; full: ChartViewport; hoveredX?: number | null };
type Drawing = (ctx: CanvasRenderingContext2D, view: CanvasView) => void;
type ChartSelection = { start: (at: number) => void; move: (at: number) => void; finish: (at: number) => void; cancel: () => void };
type Gesture = { kind: 'pan' | 'box' | 'selection'; id: number; start: ChartPoint; plot: PlotArea; visible: ChartViewport };
type HoverSample = { x: number; y: number; text: string; region: string };
type HoverReadout = (at: number, visible: ChartViewport, yAt: number) => HoverSample | null;

const labelColor = '#475569';
const gridColor = '#e2e8f0';
const palette = ['#1d5fd6', '#ea580c'];

type ChartAction = { label: string; run: () => void; disabled?: boolean };
type ChartCsvOutput = { read: (visible?: Span) => string | Promise<string>; scope?: { key: string; isCurrent?: () => boolean } };

function ChartContextMenu({ point, actions, close }: { point: ChartPoint; actions: ChartAction[]; close: (restoreFocus: boolean) => void }) {
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const menu = ref.current;
    if (!menu) return;
    const { width, height } = menu.getBoundingClientRect();
    menu.style.left = `${Math.max(0, Math.min(point.x, window.innerWidth - width))}px`;
    menu.style.top = `${Math.max(0, Math.min(point.y, window.innerHeight - height))}px`;
    menu.querySelector('button')?.focus({ preventScroll: true });
  }, [point]);
  useEffect(() => {
    const dismiss = () => close(false);
    const outside = (event: Event) => {
      if (event.target instanceof window.Node && !ref.current?.contains(event.target)) dismiss();
    };
    document.addEventListener('pointerdown', outside, true);
    document.addEventListener('wheel', outside, { capture: true, passive: true });
    window.addEventListener('resize', dismiss);
    return () => {
      document.removeEventListener('pointerdown', outside, true);
      document.removeEventListener('wheel', outside, true);
      window.removeEventListener('resize', dismiss);
    };
  }, [close]);
  return createPortal(<div className="analysis-context-menu" role="menu" aria-label="图表操作" ref={ref}
    onKeyDown={event => {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        close(true);
      } else if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        const items = Array.from(event.currentTarget.querySelectorAll<HTMLButtonElement>('button:not(:disabled)'));
        const current = items.indexOf(document.activeElement as HTMLButtonElement);
        const step = event.key === 'ArrowDown' ? 1 : -1;
        items[(current + step + items.length) % items.length]?.focus();
      }
    }}
    onBlur={event => { if (event.relatedTarget && !event.currentTarget.contains(event.relatedTarget)) close(false); }}>
    {actions.map(action => <button key={action.label} type="button" role="menuitem" disabled={action.disabled}
      onClick={() => { close(true); action.run(); }}>{action.label}</button>)}
  </div>, document.body);
}

function AnalysisCanvas({ label, draw, full, colorScale = false, extraRight = 0, minimumX = 0, clampToFull = false, drag, overlay, csv, resetKey, hoverReadout }: {
  label: string; draw: Drawing; full: ChartViewport; colorScale?: boolean; extraRight?: number; minimumX?: number; clampToFull?: boolean;
  drag?: ChartSelection; overlay?: (visible: ChartViewport, insets: PlotInsets) => ReactNode; csv?: ChartCsvOutput; resetKey?: string; hoverReadout?: HoverReadout;
}) {
  const ref = useRef<HTMLCanvasElement>(null);
  const [manual, setManual] = useState<{ key: string | undefined; visible: ChartViewport; full: ChartViewport } | null>(null);
  const [canvasSize, setCanvasSize] = useState({ width: 400, height: 240 });
  const hasOverlay = useRef(Boolean(overlay));
  hasOverlay.current = Boolean(overlay);
  const scopedManual = manual && manual.key === resetKey ? manual : null;
  const visible = scopedManual ? reconcileChartViewport(scopedManual.visible, scopedManual.full, full, minimumX, clampToFull) : full;
  const selection = useRef(drag);
  const gesture = useRef<Gesture | null>(null);
  const [hover, setHover] = useState<{ point: ChartPoint; plot: PlotArea } | null>(null);
  const hoverFraction = hover && chartPointFraction(hover.plot, hover.point);
  const hovered = hoverFraction && hoverReadout?.(chartValue(visible.x, hoverFraction.x), visible, chartValue(visible.y, hoverFraction.y));
  const hoveredX = hovered ? hovered.x : null;
  const drawing = useRef({ draw, full, visible, colorScale, extraRight, minimumX, clampToFull, hoveredX });
  const hoverX = hover && hovered ? hover.plot.left + chartFraction(visible.x, hovered.x) * hover.plot.width : 0;
  const hoverY = hover && hovered ? hover.plot.bottom - chartFraction(visible.y, hovered.y) * hover.plot.height : 0;
  const [rubberBand, setRubberBand] = useState<{ start: ChartPoint; end: ChartPoint } | null>(null);
  const [panning, setPanning] = useState(false);
  const [menu, setMenu] = useState<ChartPoint | null>(null);
  const [outputError, setOutputError] = useState('');
  const [readingSpectrum, setReadingSpectrum] = useState(false);
  const spectrumRequest = useRef<object | null>(null);
  const spectrumKey = csv?.scope?.key ?? null;
  const currentSpectrum = useRef(spectrumKey);
  const animation = useRef<number | null>(null);
  const closeMenu = useCallback((restoreFocus: boolean) => {
    setMenu(null);
    if (restoreFocus) ref.current?.focus({ preventScroll: true });
  }, []);

  const paint = useCallback(() => {
    const canvas = ref.current;
    if (!canvas) return;
    const { width, height } = canvas.getBoundingClientRect();
    if (width < 60 || height < 48) return;
    if (hasOverlay.current) {
      setCanvasSize(prev => (prev.width === width && prev.height === height ? prev : { width, height }));
    }
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    const scale = Math.min(window.devicePixelRatio || 1, 2);
    const pixelWidth = Math.round(width * scale);
    const pixelHeight = Math.round(height * scale);
    if (canvas.width !== pixelWidth) canvas.width = pixelWidth;
    if (canvas.height !== pixelHeight) canvas.height = pixelHeight;
    ctx.setTransform(scale, 0, 0, scale, 0, 0);
    ctx.clearRect(0, 0, width, height);
    const contents = drawing.current;
    const plot = plotArea(width, height, contents.colorScale, contents.extraRight);
    if (plot.width > 0 && plot.height > 0) {
      contents.draw(ctx, { plot, canvasWidth: width, canvasHeight: height, visible: contents.visible, full: contents.full, hoveredX: contents.hoveredX });
    }
  }, []);
  const schedulePaint = useCallback(() => {
    if (!window.requestAnimationFrame) { paint(); return; }
    if (animation.current !== null) return;
    animation.current = window.requestAnimationFrame(() => { animation.current = null; paint(); });
  }, [paint]);
  const resetKeyRef = useRef(resetKey);
  resetKeyRef.current = resetKey;
  const moveView = useCallback((next: ChartViewport | null) => {
    const current = drawing.current;
    const resolved = next && equalChartViewport(next, current.full) ? null : next;
    if (!resolved && equalChartViewport(current.visible, current.full)) return;
    if (resolved && equalChartViewport(resolved, current.visible)) return;
    setHover(null);
    drawing.current = { ...current, visible: resolved ?? current.full };
    setManual(resolved ? { key: resetKeyRef.current, visible: resolved, full: current.full } : null);
  }, []);

  useLayoutEffect(() => {
    setManual(prev => (prev && prev.key !== resetKey ? null : prev));
    const active = gesture.current;
    if (active) {
      gesture.current = null;
      if (active.kind === 'selection') selection.current?.cancel();
      const canvas = ref.current;
      if (canvas?.hasPointerCapture?.(active.id)) canvas.releasePointerCapture(active.id);
    }
    setRubberBand(null);
    setPanning(false);
    setMenu(null);
    setHover(null);
  }, [resetKey]);
  useLayoutEffect(() => {
    drawing.current = { draw, full, visible, colorScale, extraRight, minimumX, clampToFull, hoveredX };
    if (scopedManual && visible !== scopedManual.visible) {
      setManual(equalChartViewport(visible, full) ? null : { key: resetKey, visible, full });
    }
    if (animation.current !== null && window.cancelAnimationFrame) {
      window.cancelAnimationFrame(animation.current);
      animation.current = null;
    }
    paint();
  }, [draw, full, visible, colorScale, extraRight, minimumX, clampToFull, hoveredX, scopedManual, resetKey, paint]);
  useLayoutEffect(() => {
    if (!drag && gesture.current?.kind === 'selection') {
      const id = gesture.current.id;
      gesture.current = null;
      selection.current?.cancel();
      const canvas = ref.current;
      if (canvas?.hasPointerCapture?.(id)) canvas.releasePointerCapture(id);
    }
    selection.current = drag;
  }, [drag]);
  useLayoutEffect(() => {
    currentSpectrum.current = spectrumKey;
    setMenu(null);
    setOutputError('');
    setReadingSpectrum(false);
    return () => { currentSpectrum.current = null; spectrumRequest.current = null; };
  }, [spectrumKey]);

  useEffect(() => {
    const canvas = ref.current;
    if (!canvas) return;
    function wheel(event: WheelEvent) {
      if (!canvas) return;
      const current = drawing.current;
      const bounds = canvas.getBoundingClientRect();
      const plot = plotArea(bounds.width, bounds.height, current.colorScale, current.extraRight);
      const point = { x: event.clientX - bounds.left, y: event.clientY - bounds.top };
      if (!chartPointInside(plot, point) || event.deltaY === 0) return;
      event.preventDefault();
      if (gesture.current) return;
      const scale = chartWheelScale(event.deltaY, event.deltaMode, plot.height);
      if (scale !== 1) moveView(zoomChartViewport(current.visible, current.full, chartPointFraction(plot, point), scale, current.minimumX, current.clampToFull));
    }
    canvas.addEventListener('wheel', wheel, { passive: false });
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(schedulePaint);
    if (observer) observer.observe(canvas);
    else window.addEventListener('resize', schedulePaint);
    return () => {
      canvas.removeEventListener('wheel', wheel);
      if (observer) observer.disconnect();
      else window.removeEventListener('resize', schedulePaint);
      if (animation.current !== null) window.cancelAnimationFrame(animation.current);
      animation.current = null;
    };
  }, [moveView, schedulePaint]);

  function pointFor(event: PointerEvent<HTMLCanvasElement>) {
    const bounds = event.currentTarget.getBoundingClientRect();
    const { colorScale, extraRight } = drawing.current;
    return { point: { x: event.clientX - bounds.left, y: event.clientY - bounds.top }, plot: plotArea(bounds.width, bounds.height, colorScale, extraRight) };
  }

  function pan(active: Gesture, point: ChartPoint) {
    const current = drawing.current;
    moveView(panChartViewport(active.visible, current.full, active.plot,
      { x: point.x - active.start.x, y: point.y - active.start.y }, current.minimumX, current.clampToFull));
  }

  function clearGesture(event: PointerEvent<HTMLCanvasElement>, finished: boolean) {
    const active = gesture.current;
    if (!active || active.id !== event.pointerId) return;
    gesture.current = null;
    const { point, plot } = pointFor(event);
    const canCommit = finished && plot.width === active.plot.width && plot.height === active.plot.height;
    const end = clampChartPoint(active.plot, point);
    if (active.kind === 'box') {
      setRubberBand(null);
      if (canCommit) {
        const current = drawing.current;
        const boxed = boxChartViewport(active.visible, current.full, active.plot, active.start, end, current.minimumX, current.clampToFull);
        if (boxed) moveView(boxed);
      }
    } else if (active.kind === 'pan') {
      if (canCommit) pan(active, point);
      setPanning(false);
    } else if (canCommit) selection.current?.finish(chartValue(active.visible.x, chartPointFraction(active.plot, end).x));
    else selection.current?.cancel();
    if (event.currentTarget.hasPointerCapture?.(active.id)) event.currentTarget.releasePointerCapture(active.id);
  }

  function output(action: () => Promise<void>) {
    setOutputError('');
    void action().catch(error => setOutputError(error instanceof Error ? error.message : '图表导出失败。'));
  }

  function saveImage(action: 'save_png' | 'copy_png') {
    const canvas = ref.current;
    if (!canvas) return;
    paint();
    output(() => writeChartImage(canvas, action, label));
  }

  function saveCsv(visibleOnly: boolean) {
    if (!csv) return;
    const view = visibleOnly ? drawing.current.visible.x : undefined;
    const scope = csv.scope;
    if (!scope) {
      output(async () => writeChartOutput({ action: 'save_csv', label, content: await csv.read(view) }));
      return;
    }
    if (spectrumRequest.current || currentSpectrum.current !== scope.key || scope.isCurrent?.() === false) return;
    const ticket = {};
    spectrumRequest.current = ticket;
    setReadingSpectrum(true);
    setOutputError('');
    const isCurrent = () => spectrumRequest.current === ticket && scope.isCurrent?.() !== false;
    void (async () => {
      try {
        const content = await csv.read(view);
        if (isCurrent()) await writeChartOutput({ action: 'save_csv', label, content });
      } catch (error) {
        if (isCurrent()) setOutputError(error instanceof Error ? error.message : '频谱 CSV 导出失败。');
      } finally {
        if (spectrumRequest.current === ticket) {
          spectrumRequest.current = null;
          setReadingSpectrum(false);
        }
      }
    })();
  }

  const menuActions: ChartAction[] = [{ label: '重置视图', run: () => moveView(null) }];
  if (menu && window.backend?.writeChartOutput) {
    menuActions.push(
      { label: '保存图片为 PNG', run: () => saveImage('save_png') },
      { label: '复制图片', run: () => saveImage('copy_png') },
    );
    if (csv) menuActions.push(
      { label: '导出全部 CSV', disabled: readingSpectrum, run: () => saveCsv(false) },
      { label: '导出可见范围 CSV', disabled: readingSpectrum, run: () => saveCsv(true) },
    );
  }

  const help = drag ? '滚轮缩放，中键拖动平移，Shift 加左键拖动框选缩放，右键打开图表操作。'
    : '滚轮缩放，中键拖动平移，左键拖动框选缩放，右键打开图表操作。';
  return <div className="analysis-plot">
    <canvas className={`analysis-chart${drag ? ' analysis-chart-selectable' : ''}${panning ? ' analysis-chart-panning' : ''}`}
      ref={ref} role="img" aria-label={label} title={help} tabIndex={0} aria-haspopup="menu"
      onPointerDown={event => {
        if (gesture.current || (event.button !== 0 && event.button !== 1)) return;
        const { point, plot } = pointFor(event);
        if (!chartPointInside(plot, point)) return;
        const kind = event.button === 1 ? 'pan' : selection.current && !event.shiftKey ? 'selection' : 'box';
        const { visible } = drawing.current;
        gesture.current = { kind, id: event.pointerId, start: point, plot, visible };
        setHover(null);
        event.preventDefault();
        event.currentTarget.setPointerCapture?.(event.pointerId);
        if (kind === 'pan') setPanning(true);
        else if (kind === 'box') setRubberBand({ start: point, end: point });
        else selection.current?.start(chartValue(visible.x, chartPointFraction(plot, point).x));
      }}
      onPointerMove={event => {
        const active = gesture.current;
        if (!active) {
          if (hoverReadout && !menu) {
            const { point, plot } = pointFor(event);
            setHover(chartPointInside(plot, point) ? { point, plot } : null);
          }
          return;
        }
        if (active.id !== event.pointerId) return;
        const { point, plot } = pointFor(event);
        if (plot.width !== active.plot.width || plot.height !== active.plot.height) { clearGesture(event, false); return; }
        if (active.kind === 'pan') pan(active, point);
        else if (active.kind === 'box') setRubberBand({ start: active.start, end: clampChartPoint(active.plot, point) });
        else selection.current?.move(chartValue(active.visible.x, chartPointFraction(active.plot, point).x));
      }}
      onPointerLeave={hoverReadout ? () => setHover(null) : undefined}
      onPointerUp={event => clearGesture(event, true)}
      onPointerCancel={event => { setHover(null); clearGesture(event, false); }}
      onLostPointerCapture={event => clearGesture(event, false)}
      onAuxClick={event => { if (event.button === 1) event.preventDefault(); }}
      onDoubleClick={event => { if (event.button === 0 && (!selection.current || event.shiftKey)) moveView(null); }}
      onContextMenu={event => {
        event.preventDefault();
        if (!gesture.current) {
          setHover(null);
          setMenu({ x: event.clientX, y: event.clientY });
        }
      }}
      onKeyDown={event => {
        if (event.key !== 'ContextMenu' && !(event.key === 'F10' && event.shiftKey)) return;
        event.preventDefault();
        const bounds = event.currentTarget.getBoundingClientRect();
        const insets = plotInsets(bounds.width, bounds.height, colorScale, extraRight);
        setHover(null);
        setMenu({ x: bounds.left + insets.left, y: bounds.top + insets.top });
      }} />
    {overlay?.(visible, plotInsets(canvasSize.width, canvasSize.height, colorScale, extraRight))}
    {hover && hovered && <div className="analysis-hover">
      <div className="analysis-hover-crosshair" style={{ left: hoverX, top: hover.plot.top, height: hover.plot.height }} />
      {hoverY >= hover.plot.top && hoverY <= hover.plot.bottom && <div className="analysis-hover-dot" style={{ left: hoverX, top: hoverY }} />}
      <div className="analysis-hover-tooltip" role="tooltip" style={{
        ...(hoverX < hover.plot.left + hover.plot.width / 2 ? { left: hoverX + 9 } : { right: hover.plot.right + 21 - hoverX }),
        top: Math.max(hover.plot.top, Math.min(hover.point.y - 42, hover.plot.bottom - 46)),
      }}><strong>{hovered.text}</strong><br />{hovered.region}</div>
    </div>}
    {rubberBand && <div className="analysis-chart-rubber-band" style={{
      left: Math.min(rubberBand.start.x, rubberBand.end.x), top: Math.min(rubberBand.start.y, rubberBand.end.y),
      width: Math.abs(rubberBand.start.x - rubberBand.end.x), height: Math.abs(rubberBand.start.y - rubberBand.end.y),
    }} />}
    {menu && <ChartContextMenu point={menu} close={closeMenu} actions={menuActions} />}
    {outputError && <p className="analysis-output-error" role="alert">{outputError}</p>}
    {!outputError && readingSpectrum && <p className="analysis-output-error" role="status" style={{ color: labelColor }}>正在准备频谱 CSV…</p>}
  </div>;
}

function extent(series: Iterable<readonly AnalysisSample[]>): Span {
  let min = Infinity;
  let max = -Infinity;
  for (const values of series) {
    for (const value of values) {
      if (value === null) continue;
      min = Math.min(min, value);
      max = Math.max(max, value);
    }
  }
  if (!Number.isFinite(min) || !Number.isFinite(max)) return { min: 0, max: 1 };
  return paddedExtent(min, max);
}

function paddedExtent(min: number, max: number): Span {
  if (min === max) {
    const padding = Math.max(0.01, Math.abs(min) * 0.01);
    return { min: min - padding, max: max + padding };
  }
  return { min, max };
}

const plotInset = { left: 45, top: 9, bottom: 40 };
const colorScaleInset = 48;
const compactColorScaleInset = 42;
const currentScaleInset = 68;
const compactCurrentScaleInset = 46;

function colorScaleWidth(width: number) {
  return width < 280 ? compactColorScaleInset : colorScaleInset;
}

function plotInsets(width: number, height: number, colorScale: boolean, extraRight = 0): PlotInsets {
  const compactHeight = height < 180;
  const compactWidth = colorScale && width < 320;
  const left = colorScale && (compactHeight || compactWidth) ? 34 : plotInset.left;
  const top = compactHeight ? 6 : plotInset.top;
  const bottom = compactHeight ? 22 : plotInset.bottom;
  const colorInset = colorScale ? colorScaleWidth(width) : 12;
  const rightExtra = extraRight > 0 && compactWidth ? compactCurrentScaleInset : extraRight;
  return { left, right: colorInset + rightExtra, top, bottom };
}

function plotArea(width: number, height: number, colorScale: boolean, extraRight = 0): PlotArea {
  const { left, right: rightInset, top, bottom: bottomInset } = plotInsets(width, height, colorScale, extraRight);
  const right = width - rightInset;
  const bottom = height - bottomInset;
  return { left, right, top, bottom, width: right - left, height: bottom - top };
}

function clipPlot(ctx: CanvasRenderingContext2D, plot: PlotArea) {
  ctx.beginPath(); ctx.rect(plot.left, plot.top, plot.width, plot.height); ctx.clip();
}

type Axis = { span: Span; label: string; scale?: number; log?: boolean };

const axisColor = '#94a3b8';
const verticalLabelSpacing = 10 + 4;

function forEachVerticalTick(values: readonly number[], positionOf: (value: number) => number, draw: (value: number, position: number) => void) {
  let previous = Infinity;
  for (const value of values) {
    const position = positionOf(value);
    if (previous - position < verticalLabelSpacing) continue;
    draw(value, position);
    previous = position;
  }
}

function drawAxes(ctx: CanvasRenderingContext2D, plot: PlotArea, x: Axis, y: Axis, grid: boolean, canvasHeight?: number) {
  const xTarget = Math.max(2, Math.min(7, Math.floor(plot.width / 58)));
  const xScale = x.scale ?? 1;
  const xTicks = x.log ? logTicks(x.span.min, x.span.max, xTarget)
    : linearTicks(x.span.min / xScale, x.span.max / xScale, xTarget);
  const xCoords = 'logPositions' in xTicks ? xTicks.logPositions : xTicks.values.map(value => value * xScale);
  const xPositions = xCoords.map(coord => plot.left + chartFraction(x.span, coord) * plot.width);
  const yTarget = Math.max(3, Math.min(7, Math.floor(plot.height / 42)));
  const yTicks = linearTicks(y.span.min, y.span.max, yTarget);
  const yPosition = (value: number) => plot.bottom - chartFraction(y.span, value) * plot.height;

  ctx.font = '10px system-ui, sans-serif';
  ctx.fillStyle = labelColor;
  ctx.lineWidth = 1;
  if (grid) {
    ctx.strokeStyle = gridColor;
    ctx.beginPath();
    for (const position of xPositions) {
      const snapped = Math.round(position) + 0.5;
      ctx.moveTo(snapped, plot.top); ctx.lineTo(snapped, plot.bottom);
    }
    for (const value of yTicks.values) {
      const snapped = Math.round(yPosition(value)) + 0.5;
      ctx.moveTo(plot.left, snapped); ctx.lineTo(plot.right, snapped);
    }
    ctx.stroke();
  }

  ctx.strokeStyle = axisColor;
  const leftSpine = Math.round(plot.left) + 0.5;
  const bottomSpine = Math.round(plot.bottom) + 0.5;
  ctx.beginPath();
  ctx.moveTo(leftSpine, plot.top); ctx.lineTo(leftSpine, bottomSpine); ctx.lineTo(plot.right, bottomSpine);
  ctx.textBaseline = 'top';
  let previousRight = -Infinity;
  for (const [index, position] of xPositions.entries()) {
    const label = formatTickLabel(xTicks.values[index], xTicks.step);
    const width = ctx.measureText(label).width;
    if (width > plot.width) continue;
    const centeredLeft = position - width / 2;
    const left = Math.max(plot.left, Math.min(plot.right - width, centeredLeft));
    if (left < previousRight + 6) continue;
    ctx.textAlign = centeredLeft < plot.left ? 'left' : centeredLeft + width > plot.right ? 'right' : 'center';
    const anchor = ctx.textAlign === 'left' ? plot.left : ctx.textAlign === 'right' ? plot.right : position;
    ctx.fillText(label, anchor, plot.bottom + 6);
    ctx.moveTo(position, plot.bottom); ctx.lineTo(position, plot.bottom + 4);
    previousRight = left + width;
  }

  ctx.textAlign = 'right';
  ctx.textBaseline = 'middle';
  let maxTickWidth = 0;
  forEachVerticalTick(yTicks.values, yPosition, (value, position) => {
    const label = formatTickLabel(value, yTicks.step);
    maxTickWidth = Math.max(maxTickWidth, ctx.measureText(label).width);
    ctx.fillText(label, plot.left - 6, position, Math.max(1, plot.left - 8));
    ctx.moveTo(plot.left - 4, position); ctx.lineTo(plot.left, position);
  });
  ctx.stroke();

  if (canvasHeight === undefined || canvasHeight - plot.bottom >= 30) {
    ctx.textAlign = 'center';
    ctx.textBaseline = 'top';
    ctx.fillText(x.label, plot.left + plot.width / 2, plot.bottom + 20);
  }
  if (plot.height >= 160 && plot.left - 9 - maxTickWidth >= 10) {
    ctx.save();
    ctx.translate(8, plot.top + plot.height / 2);
    ctx.rotate(-Math.PI / 2);
    ctx.textBaseline = 'middle';
    ctx.fillText(y.label, 0, 0);
    ctx.restore();
  }
}

type Series = { label: string; values: readonly AnalysisSample[] };

type WindowSelection = { domain: Span; start: number; end: number; onMove?: (start: number) => void };

const noSteadyBands: readonly SteadyChartBand[] = [];
const steadyColor = (band: SteadyChartBand) => band.status === 'ng' ? '#dc2626' : band.segment_index === 3 ? palette[0] : '#15803d';
const steadyBadgeText = (band: SteadyChartBand) =>
  `第${band.segment_index}段${band.value_label ? ` ${band.value_label}` : ''}${band.status === 'ng' ? ' · NG' : ''}`;

function seriesStyle(label: string, index: number): { color: string; dash?: number[] } {
  if (label === '上限') return { color: '#dc2626', dash: [5, 3] };
  if (label === '下限') return { color: '#d97706', dash: [5, 3] };
  return { color: palette[index % palette.length] };
}

export function AnalysisLines({ label, x, series, xUnit, yUnit, yBounds, logFrequency = false, selection, figureLabel, caption, viewportKey,
  nativeSpectrum, steadyHighlight, hoverUnit, hoverEndInclusive = true, lowerLimit, upperLimit }: {
  label: string; x: readonly number[]; series: readonly Series[]; xUnit: string; yUnit: string; logFrequency?: boolean;
  yBounds?: Span; selection?: WindowSelection; figureLabel?: string; caption?: ReactNode; viewportKey?: string | number;
  nativeSpectrum?: NativeSpectrumCsv | null; steadyHighlight?: SteadyHighlight;
  hoverUnit?: string; hoverEndInclusive?: boolean; lowerLimit?: number; upperLimit?: number;
}) {
  const log = logFrequency && x.every(value => value > 0);
  const axis = useMemo(() => log ? x.map(Math.log10) : x, [x, log]);
  const domainMin = selection?.domain.min;
  const domainMax = selection?.domain.max;
  const bands = steadyHighlight?.status === 'ok' ? steadyHighlight.segments : noSteadyBands;
  const separate = steadyHighlight?.status === 'ok' && steadyHighlight.aggregation_mode === 'separate_segments';
  const chartLimits = useMemo(() => separate || steadyHighlight?.status === 'failed' ? []
    : [lowerLimit, upperLimit].filter((value): value is number => value !== undefined && Number.isFinite(value)),
  [lowerLimit, upperLimit, separate, steadyHighlight?.status]);
  const segmentLimits = useMemo(() => bands.map(band => separate
    ? [band.lower_limit, band.upper_limit].filter((value): value is number => value !== undefined && Number.isFinite(value)) : []), [bands, separate]);
  const full = useMemo(() => ({
    x: domainMin === undefined || domainMax === undefined ? extent([axis]) : { min: domainMin, max: domainMax },
    y: yBounds ?? extent([...series.map(trace => trace.values), chartLimits, ...segmentLimits]),
  }), [axis, domainMin, domainMax, yBounds, series, chartLimits, segmentLimits]);
  const hoverReadout: HoverReadout | undefined = hoverUnit === undefined ? undefined : (at, visible) => {
    const values = series[0]?.values;
    if (!values) return null;
    let closest: { index: number; value: number } | null = null;
    let distance = Infinity;
    for (let i = 0; i < axis.length; i++) {
      const coordinate = axis[i];
      const value = values[i];
      if (value === null || coordinate < visible.x.min || coordinate > visible.x.max) continue;
      const next = Math.abs(coordinate - at);
      if (next < distance) { closest = { index: i, value }; distance = next; }
    }
    if (!closest) return null;
    const { index, value } = closest;
    const time = x[index];
    const band = bands.find(band => time >= band.start_sec && (hoverEndInclusive ? time <= band.end_sec : time < band.end_sec));
    const region = band ? `第 ${band.segment_index} 段平稳段（计入统计）`
      : !steadyHighlight || steadyHighlight.status === 'disabled' ? '全窗口统计区' : '非统计区（启停/间隔/末尾冲击）';
    return { x: axis[index], y: value, text: `${time} s · ${value} ${hoverUnit}`, region };
  };
  const { start, end, onMove } = selection ?? {};
  const offset = useRef<number | null>(null);
  const drag: ChartSelection | undefined = onMove && start !== undefined && end !== undefined ? {
    start(at) {
      offset.current = at >= start && at <= end ? at - start : (end - start) / 2;
      onMove(at - offset.current);
    },
    move(at) { if (offset.current !== null) onMove(at - offset.current); },
    finish(at) {
      if (offset.current !== null) onMove(at - offset.current);
      offset.current = null;
    },
    cancel() { offset.current = null; },
  } : undefined;
  const draw: Drawing = useCallback((ctx, { plot, visible }) => {
    const toX = (value: number) => plot.left + chartFraction(visible.x, value) * plot.width;
    const toY = (value: number) => plot.bottom - chartFraction(visible.y, value) * plot.height;
    if (start !== undefined && end !== undefined && end > visible.x.min && start < visible.x.max) {
      const left = toX(start);
      const right = toX(end);
      ctx.save();
      clipPlot(ctx, plot);
      ctx.fillStyle = '#1d5fd624';
      ctx.fillRect(left, plot.top, right - left, plot.height);
      ctx.strokeStyle = palette[0];
      ctx.strokeRect(left, plot.top, right - left, plot.height);
      ctx.restore();
    }
    drawAxes(ctx, plot, { span: visible.x, label: xUnit, log }, { span: visible.y, label: yUnit }, true);
    ctx.save();
    clipPlot(ctx, plot);
    for (const [index, band] of bands.entries()) {
      if (band.end_sec <= visible.x.min || band.start_sec >= visible.x.max) continue;
      const left = toX(band.start_sec);
      const right = toX(band.end_sec);
      const color = steadyColor(band);
      ctx.save();
      ctx.fillStyle = `${color}22`;
      ctx.fillRect(left, plot.top, right - left, plot.height);
      ctx.strokeStyle = color;
      ctx.lineWidth = 1.25;
      ctx.setLineDash([4, 3]);
      ctx.beginPath();
      ctx.moveTo(left, plot.top); ctx.lineTo(left, plot.bottom);
      ctx.moveTo(right, plot.top); ctx.lineTo(right, plot.bottom);
      ctx.stroke();
      ctx.lineWidth = 1.75;
      for (const limit of segmentLimits[index]) {
        const y = toY(limit);
        ctx.beginPath(); ctx.moveTo(left, y); ctx.lineTo(right, y); ctx.stroke();
      }
      ctx.restore();
    }
    if (chartLimits.length) {
      ctx.save();
      ctx.strokeStyle = labelColor;
      ctx.setLineDash([4, 3]);
      for (const limit of chartLimits) {
        const y = toY(limit);
        ctx.beginPath(); ctx.moveTo(plot.left, y); ctx.lineTo(plot.right, y); ctx.stroke();
      }
      ctx.restore();
    }
    for (const [index, line] of series.entries()) {
      const { color, dash } = seriesStyle(line.label, index);
      ctx.save();
      ctx.strokeStyle = color;
      ctx.fillStyle = color;
      ctx.lineWidth = 1.7;
      if (dash) ctx.setLineDash(dash);
      ctx.beginPath();
      let connected = false;
      for (let i = 0; i < axis.length; i++) {
        const value = line.values[i];
        if (value === null) { connected = false; continue; }
        const xPosition = toX(axis[i]);
        const yPosition = toY(value);
        if (connected) ctx.lineTo(xPosition, yPosition);
        else ctx.moveTo(xPosition, yPosition);
        if (!connected && line.values[i + 1] == null) ctx.fillRect(xPosition - 1.5, yPosition - 1.5, 3, 3);
        connected = true;
      }
      ctx.stroke();
      ctx.restore();
    }
    for (const band of bands) {
      if (band.end_sec <= visible.x.min || band.start_sec >= visible.x.max) continue;
      const text = steadyBadgeText(band);
      ctx.font = '600 10px system-ui, sans-serif';
      const width = ctx.measureText(text).width + 10;
      const center = (Math.max(plot.left, toX(band.start_sec)) + Math.min(plot.right, toX(band.end_sec))) / 2;
      const left = Math.min(plot.right - width, Math.max(plot.left, center - width / 2));
      ctx.fillStyle = steadyColor(band);
      ctx.beginPath(); ctx.roundRect(left, plot.top + 5, width, 16, 4); ctx.fill();
      ctx.fillStyle = '#fff'; ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
      ctx.fillText(text, left + width / 2, plot.top + 13);
    }
    ctx.restore();
  }, [log, start, end, xUnit, yUnit, series, axis, bands, segmentLimits, chartLimits]);
  const identity = JSON.stringify([viewportKey, label, xUnit, yUnit, log, domainMin, domainMax]);
  const csv: ChartCsvOutput | undefined = nativeSpectrum === null ? undefined : nativeSpectrum ? {
    scope: {
      key: JSON.stringify([nativeSpectrum.source, nativeSpectrum.sourceChannel, nativeSpectrum.metric]),
      isCurrent: nativeSpectrum.isCurrent,
    },
    read: visible => readSpectrumCsv(nativeSpectrum, visible && visibleFrequencyHz(visible, x, axis, log)),
  } : { read: visible => chartCsv(x, xUnit, series.map(trace => ({ ...trace, label: `${trace.label} (${yUnit})` })), visible, axis) };
  const showLegend = series.length > 1 || bands.length > 0;
  return <figure className="analysis-figure" aria-label={figureLabel}>
    <AnalysisCanvas resetKey={identity} label={`${label}，横轴${xUnit}，纵轴${yUnit}`} draw={draw} full={full} drag={drag} csv={csv} hoverReadout={hoverReadout} />
    {(showLegend || caption) && <figcaption className={showLegend ? 'analysis-legend' : 'analysis-scale'}>
      {showLegend && series.map((trace, index) => <span key={trace.label}><i style={{ backgroundColor: seriesStyle(trace.label, index).color }} />
        {bands.length && series.length === 1 ? '完整分析窗口曲线' : trace.label}</span>)}
      {bands.map(band => <span key={band.segment_index}><i className="steady-legend-swatch" style={{ color: steadyColor(band), backgroundColor: `${steadyColor(band)}22` }} />
        第 {band.segment_index} 段平稳区间（{band.start_sec.toFixed(2)}–{band.end_sec.toFixed(2)} s）{band.status === 'ng' && ' · NG'}</span>)}
      {caption}
    </figcaption>}
  </figure>;
}

const isoMajorFrequencies = [16, 25, 31.5, 63, 125, 250, 500, 1000, 2000, 4000, 8000, 16000, 20000];
const isoAllThirdOctaveFrequencies = [
  16, 20, 25, 31.5, 40, 50, 63, 80, 100, 125, 160, 200, 250, 315, 400, 500,
  630, 800, 1000, 1250, 1600, 2000, 2500, 3150, 4000, 5000, 6300, 8000, 10000, 12500, 16000, 20000,
];
const defaultThirdOctaveLogStep = Math.log10(2) / 3;

function formatIsoTickLabel(hz: number): string {
  return hz >= 1000 ? `${Number((hz / 1000).toPrecision(4))}k` : String(hz);
}

function formatIsoCenterReadout(hz: number): string {
  if (hz >= 1000) {
    const khz = Number((hz / 1000).toPrecision(4));
    return `${khz} kHz (${Math.round(hz)} Hz)`;
  }
  return `${Number(hz.toPrecision(4))} Hz`;
}

function barExtent(series: readonly Series[]): Span {
  let min = Infinity;
  let max = -Infinity;
  for (const trace of series) {
    for (const value of trace.values) {
      if (value === null || !Number.isFinite(value)) continue;
      min = Math.min(min, value);
      max = Math.max(max, value);
    }
  }
  if (!Number.isFinite(min) || !Number.isFinite(max)) return { min: 0, max: 100 };
  const span = Math.max(4, max - min);
  return {
    min: Math.floor((min - span * 0.12) * 2) / 2,
    max: Math.ceil((max + span * 0.08) * 2) / 2,
  };
}

function drawIsoBarAxes(ctx: CanvasRenderingContext2D, plot: PlotArea, xSpan: Span, xLabel: string, ySpan: Span, yLabel: string) {
  const minHz = (10 ** xSpan.min) * (1 - 1e-6);
  const maxHz = (10 ** xSpan.max) * (1 + 1e-6);
  const pool = xSpan.max - xSpan.min < 0.95 ? isoAllThirdOctaveFrequencies : isoMajorFrequencies;
  const isoSelected = pool.filter(freq => freq >= minHz && freq <= maxHz);
  const fallback = isoSelected.length >= 2 ? null : logTicks(xSpan.min, xSpan.max, Math.max(2, Math.min(7, Math.floor(plot.width / 58))));
  const tickFreqs = fallback ? fallback.values : isoSelected;
  const xCoords = fallback ? fallback.logPositions : tickFreqs.map(Math.log10);
  const xPositions = xCoords.map(coord => plot.left + chartFraction(xSpan, coord) * plot.width);
  const yTarget = Math.max(3, Math.min(7, Math.floor(plot.height / 42)));
  const yTicks = linearTicks(ySpan.min, ySpan.max, yTarget);
  const yPosition = (value: number) => plot.bottom - chartFraction(ySpan, value) * plot.height;

  ctx.font = '10px system-ui, sans-serif';
  ctx.fillStyle = labelColor;
  ctx.lineWidth = 1;
  ctx.strokeStyle = gridColor;
  ctx.beginPath();
  for (const position of xPositions) {
    const snapped = Math.round(position) + 0.5;
    ctx.moveTo(snapped, plot.top); ctx.lineTo(snapped, plot.bottom);
  }
  for (const value of yTicks.values) {
    const snapped = Math.round(yPosition(value)) + 0.5;
    ctx.moveTo(plot.left, snapped); ctx.lineTo(plot.right, snapped);
  }
  ctx.stroke();

  ctx.strokeStyle = axisColor;
  const leftSpine = Math.round(plot.left) + 0.5;
  const bottomSpine = Math.round(plot.bottom) + 0.5;
  ctx.beginPath();
  ctx.moveTo(leftSpine, plot.top); ctx.lineTo(leftSpine, bottomSpine); ctx.lineTo(plot.right, bottomSpine);
  ctx.textBaseline = 'top';
  let previousRight = -Infinity;
  for (const [index, position] of xPositions.entries()) {
    const label = fallback ? formatTickLabel(tickFreqs[index], fallback.step) : formatIsoTickLabel(tickFreqs[index]);
    const width = ctx.measureText(label).width;
    if (width > plot.width) continue;
    const centeredLeft = position - width / 2;
    const clampedLeft = Math.max(plot.left, Math.min(plot.right - width, centeredLeft));
    const nudgedLeft = Math.max(clampedLeft, previousRight + 2);
    if (nudgedLeft + width > plot.right || position < nudgedLeft - 6 || position > nudgedLeft + width + 6) continue;
    ctx.textAlign = 'left';
    ctx.fillText(label, nudgedLeft, plot.bottom + 6);
    ctx.moveTo(position, plot.bottom); ctx.lineTo(position, plot.bottom + 4);
    previousRight = nudgedLeft + width;
  }

  ctx.textAlign = 'right';
  ctx.textBaseline = 'middle';
  let maxTickWidth = 0;
  forEachVerticalTick(yTicks.values, yPosition, (value, position) => {
    const label = formatTickLabel(value, yTicks.step);
    maxTickWidth = Math.max(maxTickWidth, ctx.measureText(label).width);
    ctx.fillText(label, plot.left - 6, position, Math.max(1, plot.left - 8));
    ctx.moveTo(plot.left - 4, position); ctx.lineTo(plot.left, position);
  });
  ctx.stroke();

  ctx.textAlign = 'center';
  ctx.textBaseline = 'top';
  ctx.fillText(xLabel, plot.left + plot.width / 2, plot.bottom + 20);
  if (plot.height >= 160 && plot.left - 9 - maxTickWidth >= 10) {
    ctx.save();
    ctx.translate(8, plot.top + plot.height / 2);
    ctx.rotate(-Math.PI / 2);
    ctx.textBaseline = 'middle';
    ctx.fillText(yLabel, 0, 0);
    ctx.restore();
  }
}

export type AnalysisBarsProps = {
  label: string;
  x: readonly number[];
  series: readonly Series[];
  xUnit?: string;
  yUnit: string;
  yBounds?: Span;
  figureLabel?: string;
  caption?: ReactNode;
  viewportKey?: string | number;
  nativeSpectrum?: NativeSpectrumCsv | null;
};

export function AnalysisBars({
  label, x, series, xUnit = '频率 (Hz，1/3 倍频程)', yUnit, yBounds, figureLabel, caption, viewportKey, nativeSpectrum,
}: AnalysisBarsProps) {
  const positiveIndices = useMemo(() => x.flatMap((freq, index) => freq > 0 && Number.isFinite(freq) ? [index] : []), [x]);
  const frequencies = useMemo(() => positiveIndices.map(index => x[index]), [x, positiveIndices]);
  const axis = useMemo(() => frequencies.map(Math.log10), [frequencies]);
  const projectedSeries = useMemo(() => series.map(trace => ({
    label: trace.label,
    values: positiveIndices.map(index => trace.values[index] ?? null),
  })), [series, positiveIndices]);
  const slotSteps = useMemo(() => axis.map((coord, index) => {
    const left = index > 0 ? coord - axis[index - 1] : null;
    const right = index + 1 < axis.length ? axis[index + 1] - coord : null;
    const step = left !== null && right !== null ? Math.min(left, right) : (left ?? right ?? defaultThirdOctaveLogStep);
    return step > 0 && Number.isFinite(step) ? step : defaultThirdOctaveLogStep;
  }), [axis]);
  const full = useMemo(() => {
    if (!axis.length) return { x: { min: 1, max: 4.3 }, y: yBounds ?? { min: 0, max: 100 } };
    const leftPad = (slotSteps[0] ?? defaultThirdOctaveLogStep) * 0.5;
    const rightPad = (slotSteps[slotSteps.length - 1] ?? defaultThirdOctaveLogStep) * 0.5;
    return {
      x: { min: axis[0] - leftPad, max: axis[axis.length - 1] + rightPad },
      y: yBounds ?? barExtent(projectedSeries),
    };
  }, [axis, slotSteps, yBounds, projectedSeries]);

  const hoverReadout: HoverReadout = useCallback((at, visible) => {
    const primary = projectedSeries[0]?.values;
    if (!primary || !axis.length) return null;
    let closest: { index: number; value: number; distance: number } | null = null;
    for (let i = 0; i < axis.length; i++) {
      const coord = axis[i];
      const value = primary[i];
      if (value === null || !Number.isFinite(value) || coord < visible.x.min || coord > visible.x.max) continue;
      const distance = Math.abs(coord - at);
      if (distance <= (slotSteps[i] ?? defaultThirdOctaveLogStep) * 1.5 && (!closest || distance < closest.distance)) {
        closest = { index: i, value, distance };
      }
    }
    if (!closest) return null;
    const { index, value } = closest;
    const extras = projectedSeries.slice(1).flatMap(trace => {
      const point = trace.values[index];
      return point !== null && Number.isFinite(point) ? [`${trace.label} ${point.toFixed(2)}`] : [];
    });
    return {
      x: axis[index],
      y: value,
      text: `${formatIsoCenterReadout(frequencies[index])} · ${value.toFixed(2)} ${yUnit}`,
      region: extras.length ? `1/3 倍频程 · ${extras.join(' · ')}` : '1/3 倍频程频带',
    };
  }, [projectedSeries, axis, slotSteps, frequencies, yUnit]);

  const draw: Drawing = useCallback((ctx, { plot, visible, hoveredX }) => {
    const toX = (value: number) => plot.left + chartFraction(visible.x, value) * plot.width;
    const toY = (value: number) => plot.bottom - chartFraction(visible.y, value) * plot.height;
    drawIsoBarAxes(ctx, plot, visible.x, xUnit, visible.y, yUnit);
    ctx.save();
    clipPlot(ctx, plot);
    const primary = projectedSeries[0];
    const xSpanWidth = Math.max(1e-9, visible.x.max - visible.x.min);
    if (primary) {
      for (let i = 0; i < axis.length; i++) {
        const value = primary.values[i];
        if (value === null || !Number.isFinite(value)) continue;
        const slotPx = ((slotSteps[i] ?? defaultThirdOctaveLogStep) / xSpanWidth) * plot.width;
        const barWidth = Math.max(3, Math.min(slotPx * 0.68, Math.max(3, slotPx - 1)));
        const cx = toX(axis[i]);
        const left = cx - barWidth / 2;
        if (left > plot.right || left + barWidth < plot.left) continue;
        const topY = toY(value);
        const baseY = plot.bottom;
        const y = Math.min(topY, baseY);
        const height = Math.max(1.5, Math.abs(baseY - topY));
        const active = hoveredX !== null && hoveredX !== undefined && Math.abs(hoveredX - axis[i]) < 1e-9;
        ctx.fillStyle = active ? '#2563eb' : '#1d5fd6';
        ctx.strokeStyle = active ? '#1e3a8a' : '#174da7';
        ctx.lineWidth = active ? 1.5 : 1;
        ctx.fillRect(left, y, barWidth, height);
        ctx.strokeRect(left, y, barWidth, height);
      }
    }
    for (const [offset, overlay] of projectedSeries.slice(1).entries()) {
      const { color, dash } = seriesStyle(overlay.label, offset + 1);
      ctx.save();
      ctx.strokeStyle = color;
      ctx.fillStyle = color;
      ctx.lineWidth = 1.75;
      if (dash) ctx.setLineDash(dash);
      ctx.beginPath();
      let connected = false;
      for (let i = 0; i < axis.length; i++) {
        const value = overlay.values[i];
        if (value === null || !Number.isFinite(value)) { connected = false; continue; }
        const px = toX(axis[i]);
        const py = toY(value);
        if (connected) ctx.lineTo(px, py);
        else ctx.moveTo(px, py);
        if (!connected && overlay.values[i + 1] == null) ctx.fillRect(px - 1.5, py - 1.5, 3, 3);
        connected = true;
      }
      ctx.stroke();
      ctx.restore();
    }
    ctx.restore();
  }, [xUnit, yUnit, projectedSeries, axis, slotSteps]);

  const identity = JSON.stringify([viewportKey, label, xUnit, yUnit, 'bars']);
  const csv: ChartCsvOutput | undefined = nativeSpectrum === null ? undefined : nativeSpectrum ? {
    scope: {
      key: JSON.stringify([nativeSpectrum.source, nativeSpectrum.sourceChannel, nativeSpectrum.metric]),
      isCurrent: nativeSpectrum.isCurrent,
    },
    read: visible => readSpectrumCsv(nativeSpectrum, visible && visibleFrequencyHz(visible, frequencies, axis, true)),
  } : {
    read: visible => chartCsv(frequencies, xUnit, projectedSeries.map(trace => ({ ...trace, label: `${trace.label} (${yUnit})` })), visible, axis),
  };
  const showLegend = projectedSeries.length > 1;
  return <figure className="analysis-figure" aria-label={figureLabel}>
    <AnalysisCanvas resetKey={identity} label={`${label}，横轴${xUnit}，纵轴${yUnit}`} draw={draw} full={full} csv={csv} hoverReadout={hoverReadout} />
    {(showLegend || caption) && <figcaption className={showLegend ? 'analysis-legend' : 'analysis-scale'}>
      {showLegend && projectedSeries.map((trace, index) => <span key={trace.label}><i style={{ backgroundColor: seriesStyle(trace.label, index).color }} />
        {trace.label}</span>)}
      {caption}
    </figcaption>}
  </figure>;
}

const heatColors = [[20, 39, 67], [26, 91, 146], [34, 169, 174], [244, 220, 100]];

function heatColor(ratio: number) {
  const position = Math.max(0, Math.min(1, ratio)) * (heatColors.length - 1);
  const index = Math.min(Math.floor(position), heatColors.length - 2);
  const mix = position - index;
  return `rgb(${heatColors[index].map((channel, j) => Math.round(channel + (heatColors[index + 1][j] - channel) * mix)).join(' ')})`;
}

const heatRamp = Array.from({ length: 256 }, (_, index) => heatColor(index / 255));
const heatRampRgba = new Uint8ClampedArray(256 * 4);
for (let index = 0; index < 256; index += 1) {
  const position = (index / 255) * (heatColors.length - 1);
  const segment = Math.min(Math.floor(position), heatColors.length - 2);
  const mix = position - segment;
  const offset = index * 4;
  heatRampRgba[offset] = Math.round(heatColors[segment][0] + (heatColors[segment + 1][0] - heatColors[segment][0]) * mix);
  heatRampRgba[offset + 1] = Math.round(heatColors[segment][1] + (heatColors[segment + 1][1] - heatColors[segment][1]) * mix);
  heatRampRgba[offset + 2] = Math.round(heatColors[segment][2] + (heatColors[segment + 1][2] - heatColors[segment][2]) * mix);
  heatRampRgba[offset + 3] = 255;
}

function isUniformAxis(edges: readonly number[]): boolean {
  const count = edges.length - 1;
  if (count < 1) return false;
  const total = edges[count] - edges[0];
  if (!Number.isFinite(total) || total <= 0) return false;
  const expected = total / count;
  const tolerance = expected * 1e-3;
  for (let i = 0; i < count; i += 1) {
    const width = edges[i + 1] - edges[i];
    if (!Number.isFinite(width) || Math.abs(width - expected) > tolerance) return false;
  }
  return true;
}

function bins(values: readonly number[], span: Span, centered = false) {
  if (centered && values.length > 1) {
    const step = (values[values.length - 1] - values[0]) / (values.length - 1);
    const start = values[0] - step / 2;
    return Array.from({ length: values.length + 1 }, (_, i) => start + step * i);
  }
  const edges = [span.min];
  for (let i = 1; i < values.length; i++) edges.push(values[i - 1] / 2 + values[i] / 2);
  edges.push(span.max);
  return edges;
}

type HeatmapSelection = {
  frameCount: number;
  sampleRate: number;
  selected: ImportedFrameRange;
  analyzed: ImportedFrameRange;
  onSelect?: (range: ImportedFrameRange) => void;
};

type CurrentOverlay = { unit: CurrentTrace['unit']; points: readonly CurrentPoint[] };
const currentTraceColor = '#ffaf45';

function drawCurrentOverlay(
  ctx: CanvasRenderingContext2D, plot: PlotArea, time: Span, trace: CurrentOverlay, timeScale: number, gutterWidth = currentScaleInset,
) {
  const values = trace.points.map(point => point.value);
  const magnitude = values.reduce<number>((largest, value) => Math.max(largest, Math.abs(value ?? 0)), 0) || 1;
  const scaled = values.map(value => value === null ? null : value / magnitude);
  const current = extent([scaled]);
  const xAt = (point: CurrentPoint) => plot.left + plot.width * chartFraction(time, point.time * timeScale);
  const yAt = (value: number) => plot.bottom - plot.height * (value - current.min) / (current.max - current.min);

  ctx.save();
  clipPlot(ctx, plot);
  ctx.beginPath();
  let connected = false;
  for (const [index, value] of scaled.entries()) {
    if (value === null) { connected = false; continue; }
    const x = xAt(trace.points[index]);
    const y = yAt(value);
    if (connected) ctx.lineTo(x, y);
    else ctx.moveTo(x, y);
    if (!connected && scaled[index + 1] == null) {
      ctx.fillStyle = '#263143'; ctx.fillRect(x - 1.5, y - 1.5, 3, 3);
      ctx.fillStyle = currentTraceColor; ctx.fillRect(x - 1, y - 1, 2, 2);
    }
    connected = true;
  }
  ctx.lineJoin = 'round';
  ctx.strokeStyle = '#263143'; ctx.lineWidth = 1.9; ctx.stroke();
  ctx.strokeStyle = currentTraceColor; ctx.lineWidth = 0.9; ctx.stroke();
  ctx.restore();

  const showTitle = gutterWidth >= 60 && plot.height >= 96;
  const tickMaxWidth = showTitle ? 28 : Math.max(18, gutterWidth - 22);
  ctx.save();
  ctx.strokeStyle = '#8a4a0e'; ctx.fillStyle = '#8a4a0e'; ctx.lineWidth = 1;
  ctx.font = '10px system-ui, sans-serif'; ctx.textAlign = 'left'; ctx.textBaseline = 'middle';
  ctx.beginPath(); ctx.moveTo(plot.right, plot.top); ctx.lineTo(plot.right, plot.bottom);
  const target = Math.max(3, Math.min(5, Math.floor(plot.height / 48)));
  const { values: ticks, step } = linearTicks(current.min * magnitude, current.max * magnitude, target);
  forEachVerticalTick(ticks, value => yAt(value / magnitude), (value, y) => {
    ctx.moveTo(plot.right, y); ctx.lineTo(plot.right + 3, y);
    ctx.fillText(formatTickLabel(value, step), plot.right + 5, y, tickMaxWidth);
  });
  ctx.stroke();
  if (showTitle) {
    ctx.translate(plot.right + 41, plot.top + plot.height / 2);
    ctx.rotate(-Math.PI / 2); ctx.textAlign = 'center';
    ctx.fillText(currentAxisLabel(trace.unit), 0, 0);
  }
  ctx.restore();
}

function HeatmapRange({ range, visible, analyzed = false }: {
  range: ImportedFrameRange; visible: Span; analyzed?: boolean;
}) {
  const start = Math.max(range.startFrame, visible.min);
  const end = Math.min(range.endFrame, visible.max);
  if (end <= start) return null;
  const left = 100 * chartFraction(visible, start);
  const right = 100 * chartFraction(visible, end);
  return <div className={analyzed ? 'analysis-heatmap-analyzed' : 'analysis-heatmap-selected'} style={{ left: `${left}%`, width: `${right - left}%` }} />;
}

const emptyLevels: readonly (readonly AnalysisSample[])[] = [];
const rgbaWords = new Uint32Array(heatRampRgba.buffer);

function quantizedDb(grid: QuantizedGrid, level: number): number {
  return grid.minDb + (grid.maxDb - grid.minDb) * ((level - 1) / 254);
}

function heatIndex(level: number, span: Span) {
  return Math.round(255 * Math.max(0, Math.min(1, (level - span.min) / (span.max - span.min))));
}

function uniformBinAt(edges: readonly number[], value: number): number {
  const count = edges.length - 1;
  if (value < edges[0] || value > edges[count]) return -1;
  return Math.min(count - 1, Math.floor(count * chartFraction({ min: edges[0], max: edges[count] }, value)));
}

export function AnalysisHeatmap({ times, frequencies, levels = emptyLevels, quantized, levelUnit, colorScaleDb, label = '时频图', selection, current, caption, viewportKey, timeRangeSec }: {
  times: readonly number[]; frequencies: readonly number[]; levels?: readonly (readonly AnalysisSample[])[]; quantized?: QuantizedGrid;
  levelUnit: string; colorScaleDb?: ColorScaleDb; label?: string; selection?: HeatmapSelection; current?: CurrentOverlay; caption?: ReactNode;
  viewportKey?: string | number; timeRangeSec?: readonly [number, number];
}) {
  // Use actual source frames for selectable time axes. Tick labels, STFT
  // centers, and current points convert at the same sample rate.
  const frameCount = selection?.frameCount ?? null;
  const timeScale = selection?.sampleRate ?? 1;
  const stftDomain = useMemo(() => frameCount === null ? extent([times]) : { min: 0, max: frameCount }, [frameCount, times]);
  const [startSec, endSec] = timeRangeSec ?? [];
  const xDomain = useMemo(() => frameCount === null && startSec !== undefined && endSec !== undefined
    && Number.isFinite(startSec) && Number.isFinite(endSec) && endSec > startSec
    ? { min: Math.min(stftDomain.min, startSec), max: Math.max(stftDomain.max, endSec) } : stftDomain,
  [frameCount, startSec, endSec, stftDomain]);
  const frequencyDomain = useMemo(() => extent([frequencies]), [frequencies]);
  const full = useMemo(() => ({ x: xDomain, y: frequencyDomain }), [xDomain, frequencyDomain]);
  const overlay = useMemo(() => {
    if (!current) return null;
    const points = current.points.filter(point => point.time * timeScale >= full.x.min && point.time * timeScale <= full.x.max);
    return points.some(point => point.value !== null) ? { ...current, points } : null;
  }, [current, full.x, timeScale]);
  const latestReading = overlay ? null : current?.points.reduce<CurrentPoint | null>(
    (latest, point) => point.value === null ? latest : point, null);
  const extraRight = overlay ? currentScaleInset : 0;
  const anchor = useRef<number | null>(null);
  const [preview, setPreview] = useState<ImportedFrameRange | null>(null);
  const selected = preview ?? selection?.selected;
  const canSelect = Boolean(selection?.onSelect);

  useLayoutEffect(() => {
    anchor.current = null;
    setPreview(null);
  }, [canSelect, viewportKey, frameCount, label, timeScale]);

  function asFrame(at: number) {
    return Number.isFinite(at) ? Math.round(Math.max(0, Math.min(frameCount ?? 0, at))) : null;
  }
  function rangeAt(at: number) {
    const start = anchor.current;
    const end = asFrame(at);
    return start === null || end === null || start === end ? null
      : { startFrame: Math.min(start, end), endFrame: Math.max(start, end) };
  }
  function clearSelection() {
    anchor.current = null;
    setPreview(null);
  }

  const drag: ChartSelection | undefined = selection?.onSelect ? {
    start(at) { anchor.current = asFrame(at); },
    move(at) { setPreview(rangeAt(at)); },
    finish(at) {
      const range = rangeAt(at);
      clearSelection();
      if (range) selection.onSelect?.(range);
    },
    cancel: clearSelection,
  } : undefined;

  // The selection overlays the canvas, allowing pointer movement to update it without repainting all bins.
  const centeredBins = quantized !== undefined;
  const xBins = useMemo(() => bins(timeScale === 1 ? times : times.map(value => value * timeScale), stftDomain, centeredBins),
    [times, timeScale, stftDomain, centeredBins]);
  const yBins = useMemo(() => bins(frequencies, full.y, centeredBins), [frequencies, full.y, centeredBins]);
  const levelSpan = useMemo(() => colorScaleDb ? { min: colorScaleDb[0], max: colorScaleDb[1] }
    : quantized ? paddedExtent(quantized.minDb, quantized.maxDb) : extent(levels), [colorScaleDb, levels, quantized]);
  const paletteIndices = useMemo(() => quantized
    && Uint8Array.from({ length: 256 }, (_, i) => i === 0 ? 0 : heatIndex(quantizedDb(quantized, i), levelSpan)), [quantized, levelSpan]);
  const rows = quantized?.rows ?? levels.length;
  const cols = quantized?.cols ?? levels[0]?.length ?? 0;
  const raster = useMemo(() => {
    if (!quantized && (rows === 0 || cols === 0 || yBins.length !== rows + 1 || xBins.length !== cols + 1
      || !levels.every(row => row.length === cols) || !isUniformAxis(xBins) || !isUniformAxis(yBins)
      || (typeof navigator !== 'undefined' && /jsdom/i.test(navigator.userAgent)))) return null;
    if (typeof document === 'undefined') return null;
    const offscreen = document.createElement('canvas');
    offscreen.width = cols;
    offscreen.height = rows;
    const offCtx = typeof offscreen.getContext === 'function' ? offscreen.getContext('2d') : null;
    if (!offCtx || typeof offCtx.createImageData !== 'function') return null;
    const image = offCtx.createImageData(cols, rows);
    const pixels = new Uint32Array(image.data.buffer, image.data.byteOffset, cols * rows);
    if (quantized && paletteIndices) {
      const rgba = Uint32Array.from(paletteIndices, (index, byte) => byte === 0 ? 0 : rgbaWords[index]);
      // Wire rows ascend by frequency; canvas rows run top to bottom.
      for (let y = 0; y < rows; y++) {
        const src = y * cols;
        const dst = (rows - 1 - y) * cols;
        for (let x = 0; x < cols; x++) pixels[dst + x] = rgba[quantized.data[src + x]];
      }
    } else {
      for (let y = 0; y < rows; y++) {
        const dst = (rows - 1 - y) * cols;
        for (let x = 0; x < cols; x++) {
          const level = levels[y][x];
          if (level !== null) pixels[dst + x] = rgbaWords[heatIndex(level, levelSpan)];
        }
      }
    }
    offCtx.putImageData(image, 0, 0);
    return { canvas: offscreen, xMin: xBins[0], xMax: xBins[cols], yMin: yBins[0], yMax: yBins[rows] };
  }, [cols, rows, quantized, paletteIndices, levels, levelSpan, xBins, yBins]);
  const hoverReadout: HoverReadout | undefined = quantized ? (at, _, hz) => {
    const col = uniformBinAt(xBins, at);
    const row = uniformBinAt(yBins, hz);
    if (col < 0 || row < 0) return null;
    const level = quantized.data[row * quantized.cols + col];
    if (!level) return null;
    const time = times[col];
    const frequency = frequencies[row];
    return { x: time * timeScale, y: frequency,
      text: `${Number(time.toPrecision(6))} s · ${Number(frequency.toPrecision(6))} Hz · ${Number(quantizedDb(quantized, level).toFixed(1))} ${levelUnit}`,
      region: '时频幅值' };
  } : undefined;
  const draw: Drawing = useCallback((ctx, { plot, canvasWidth, canvasHeight, visible }) => {
    ctx.fillStyle = '#f0f6f7';
    ctx.fillRect(plot.left, plot.top, plot.width, plot.height);
    if (raster) {
      const dstLeft = plot.left + chartFraction(visible.x, raster.xMin) * plot.width;
      const dstRight = plot.left + chartFraction(visible.x, raster.xMax) * plot.width;
      const dstBottom = plot.bottom - chartFraction(visible.y, raster.yMin) * plot.height;
      const dstTop = plot.bottom - chartFraction(visible.y, raster.yMax) * plot.height;
      if (dstRight > dstLeft && dstBottom > dstTop) {
        ctx.save();
        clipPlot(ctx, plot);
        const prevSmooth = ctx.imageSmoothingEnabled;
        ctx.imageSmoothingEnabled = false;
        ctx.drawImage(raster.canvas, dstLeft, dstTop, dstRight - dstLeft, dstBottom - dstTop);
        ctx.imageSmoothingEnabled = prevSmooth;
        ctx.restore();
      }
    } else {
      const xPixels = xBins.map(value => plot.left + chartFraction(visible.x, value) * plot.width);
      const yPixels = yBins.map(value => plot.bottom - chartFraction(visible.y, value) * plot.height);
      ctx.save();
      clipPlot(ctx, plot);
      for (let y = 0; y < rows; y++) {
        const top = Math.max(plot.top, Math.floor(yPixels[y + 1]));
        const bottom = Math.min(plot.bottom, Math.ceil(yPixels[y]));
        if (bottom <= top) continue;
        const row = levels[y];
        for (let x = 0, count = quantized ? cols : row.length; x < count; x++) {
          let colorIndex: number;
          if (quantized && paletteIndices) {
            const byte = quantized.data[y * cols + x];
            if (!byte) continue;
            colorIndex = paletteIndices[byte];
          } else {
            const level = row[x];
            if (level === null) continue;
            colorIndex = heatIndex(level, levelSpan);
          }
          const left = Math.max(plot.left, Math.floor(xPixels[x]));
          const right = Math.min(plot.right, Math.ceil(xPixels[x + 1]));
          if (right <= left) continue;
          ctx.fillStyle = heatRamp[colorIndex];
          ctx.fillRect(left, top, right - left, bottom - top);
        }
      }
      ctx.restore();
    }
    drawAxes(ctx, plot, { span: visible.x, label: '时间 (s)', scale: timeScale }, { span: visible.y, label: '频率 (Hz)' }, false, canvasHeight);
    const colorInset = colorScaleWidth(canvasWidth);
    const colorX = canvasWidth - colorInset;
    if (overlay) drawCurrentOverlay(ctx, plot, visible.x, overlay, timeScale, colorX - plot.right);
    const compactScale = colorInset < colorScaleInset;
    const barLeft = colorX + (compactScale ? 5 : 7);
    const barWidth = compactScale ? 6 : 7;
    const tickStart = barLeft + barWidth;
    const tickEnd = tickStart + 3;
    const labelStart = tickEnd + 2;
    const labelMaxWidth = Math.max(16, colorInset - (labelStart - colorX) - 1);
    const bar = ctx.createLinearGradient(0, plot.bottom, 0, plot.top);
    heatColors.forEach((color, index) => bar.addColorStop(index / (heatColors.length - 1), `rgb(${color.join(' ')})`));
    ctx.fillStyle = bar;
    ctx.fillRect(barLeft, plot.top, barWidth, plot.height);
    ctx.fillStyle = labelColor;
    ctx.textAlign = 'left';
    ctx.textBaseline = 'middle';
    const target = Math.max(3, Math.min(6, Math.floor(plot.height / 52)));
    const { values: niceLevels, step } = linearTicks(levelSpan.min, levelSpan.max, target);
    const yAt = (level: number) => plot.bottom - chartFraction(levelSpan, level) * plot.height;
    // Reserve space for fixed endpoints, even if a nice tick lies very close to one.
    const ticks = colorScaleDb ? [levelSpan.min, ...niceLevels.filter(level => {
      const y = yAt(level);
      return y - plot.top >= verticalLabelSpacing && plot.bottom - y >= verticalLabelSpacing;
    }), levelSpan.max] : niceLevels;
    ctx.strokeStyle = axisColor;
    ctx.beginPath();
    forEachVerticalTick(ticks, yAt, (level, y) => {
      const fixedEndpoint = colorScaleDb && (level === levelSpan.min || level === levelSpan.max);
      ctx.moveTo(tickStart, y); ctx.lineTo(tickEnd, y);
      ctx.fillText(fixedEndpoint ? String(level) : formatTickLabel(level, step), labelStart, y, labelMaxWidth);
    });
    ctx.stroke();
  }, [raster, rows, cols, quantized, paletteIndices, levels, colorScaleDb, xBins, yBins, levelSpan, timeScale, overlay]);
  const chartLabel = `${label}，横轴时间 (s)，纵轴频率 (Hz)，颜色表示${levelUnit}${overlay ? `，右轴${currentAxisLabel(overlay.unit)}` : ''}`;
  const identity = JSON.stringify([viewportKey, label, levelUnit, frameCount, timeScale]);
  const showLatestReading = Boolean(latestReading && latestReading.value !== null);
  return <figure className="analysis-figure" aria-label={overlay ? '电流趋势' : undefined}>
    <AnalysisCanvas resetKey={identity} label={chartLabel} draw={draw} full={full} colorScale extraRight={extraRight} clampToFull hoverReadout={hoverReadout}
      minimumX={frameCount === null ? 0 : 1} drag={drag} overlay={selection && selected ? (visible, insets) =>
        <div className="analysis-heatmap-overlay" style={insets} aria-hidden="true">
          {(selection.analyzed.startFrame !== selected.startFrame || selection.analyzed.endFrame !== selected.endFrame) &&
            <HeatmapRange range={selection.analyzed} visible={visible.x} analyzed />}
          <HeatmapRange range={selected} visible={visible.x} />
        </div> : undefined} />
    {(caption || showLatestReading) && <figcaption className="analysis-scale">
      {caption}
      {caption && showLatestReading && ' · '}
      {showLatestReading && <span aria-label="最近电流读数">
        最近电流 {Number(latestReading!.value!.toPrecision(8))}{current?.unit && ` ${current.unit}`}
        {` · ${Number(latestReading!.time.toPrecision(8))} s（时频窗口外）`}
      </span>}
    </figcaption>}
  </figure>;
}
