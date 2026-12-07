import { useEffect, useRef } from 'react';

export type EnvelopePoint = { min: number | null; max: number | null };

export function CalibrationWaveform({
  envelope,
  scale = 1,
  unit = 'FS',
  duration = 1,
}: {
  envelope: EnvelopePoint[];
  scale?: number;
  unit?: string;
  duration?: number;
}) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const scaleLabel = `${scale.toPrecision(3)} ${unit}`;

  useEffect(() => {
    const node = canvas.current;
    if (!node) return;
    const draw = () => {
      const width = node.clientWidth || 640;
      const height = 140;
      const dpr = window.devicePixelRatio || 1;
      node.width = width * dpr;
      node.height = height * dpr;
      const ctx = node.getContext('2d');
      if (!ctx) return;
      ctx.scale(dpr, dpr);
      const positiveTick = `+${scaleLabel}`;
      const negativeTick = `−${scaleLabel}`;
      ctx.font = '11px sans-serif';
      const measuredLabelWidth = typeof ctx.measureText === 'function'
        ? Math.max(ctx.measureText(positiveTick).width, ctx.measureText(negativeTick).width) : 0;
      const plotLeft = Math.max(58, Math.ceil(measuredLabelWidth) + 12);
      const plotWidth = Math.max(40, width - plotLeft - 12);
      ctx.fillStyle = '#f7fafb';
      ctx.fillRect(0, 0, width, height);
      ctx.strokeStyle = '#dce5ea';
      ctx.lineWidth = 1;
      for (let i = 0; i <= 4; i++) {
        const y = 20 + i * 25;
        ctx.beginPath();
        ctx.moveTo(plotLeft, y);
        ctx.lineTo(width - 12, y);
        ctx.stroke();
      }
      ctx.fillStyle = '#637583';
      ctx.fillText(positiveTick, 4, 12);
      ctx.fillText('0', 8, 74);
      ctx.fillText(negativeTick, 4, 121);
      ctx.fillText('0 s', plotLeft, 138);
      ctx.fillText(`${duration.toFixed(2)} s`, width - 54, 138);
      const points = envelope.slice(0, 512);
      ctx.strokeStyle = '#32838c';
      ctx.beginPath();
      let hasFinite = false;
      points.forEach((point, i) => {
        if (point.min == null || point.max == null || !Number.isFinite(point.min) || !Number.isFinite(point.max)) return;
        hasFinite = true;
        const x = plotLeft + (i / Math.max(1, points.length - 1)) * plotWidth;
        ctx.moveTo(x, 70 - Math.max(-1, Math.min(1, point.min)) * 50);
        ctx.lineTo(x, 70 - Math.max(-1, Math.min(1, point.max)) * 50);
      });
      ctx.stroke();
      if (!hasFinite) ctx.fillText('尚无采样', width / 2 - 25, 65);
    };
    draw();
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(draw);
    observer?.observe(node);
    return () => observer?.disconnect();
  }, [envelope, scaleLabel, duration]);

  return (
    <canvas
      className="calibration-waveform"
      ref={canvas}
      aria-label={`波形 ±${scaleLabel} · ${duration} 秒`}
      role="img"
    />
  );
}
