import { invokeSpectrumCsv, type ImportedSpectrumSource, type RecordingSpectrumSource, type SpectrumCsvMetric } from './backend';
import type { Span } from './chartViewport';

type ChartImageAction = 'save_png' | 'copy_png';

export type ChartOutputRequest = { label: string } & (
  { action: ChartImageAction; content: Uint8Array } | { action: 'save_csv'; content: string }
);

export type SpectrumExportSource = {
  source: RecordingSpectrumSource | ImportedSpectrumSource;
  isCurrent?: () => boolean;
};

export type NativeSpectrumCsv = SpectrumExportSource & { sourceChannel: number; metric: SpectrumCsvMetric };

type ChartSeries = { label: string; values: readonly (number | null)[] };

function csvHeader(label: string) {
  const guarded = /^[\s\uFEFF\u200B-\u200F]*[=+\-@＝＋－＠]|^[\t\r\n]/u.test(label) ? `'${label}` : label;
  return /[,"\r\n]/u.test(guarded) ? `"${guarded.replaceAll('"', '""')}"` : guarded;
}

function seriesCell(value: number | null | undefined) {
  return typeof value === 'number' && Number.isFinite(value) ? String(value) : '';
}

export function chartCsv(x: readonly number[], xLabel: string, series: readonly ChartSeries[],
  visible?: { min: number; max: number }, plottedX: readonly number[] = x) {
  const rows = [[xLabel, ...series.map(trace => trace.label)].map(csvHeader).join(',')];
  for (let index = 0; index < x.length; index++) {
    const coordinate = x[index];
    const plotted = plottedX[index];
    if (!Number.isFinite(coordinate) || (visible && (!Number.isFinite(plotted) || plotted < visible.min || plotted > visible.max))) continue;
    rows.push([String(coordinate), ...series.map(trace => seriesCell(trace.values[index]))].join(','));
  }
  return rows.join('\r\n') + '\r\n';
}

export function visibleFrequencyHz(visible: Span, frequencies: readonly number[], plotted: readonly number[], logarithmic: boolean): readonly [number, number] {
  const toHz = (bound: number) => {
    if (!logarithmic) return bound;
    // An exact plotted edge should round-trip to the same source bin.
    const index = plotted.indexOf(bound);
    return index === -1 ? 10 ** bound : frequencies[index];
  };
  const min = toHz(visible.min);
  const max = toHz(visible.max);
  if (!Number.isFinite(min) || !Number.isFinite(max) || min >= max) throw new Error('可见频率范围无效。');
  return [min, max];
}

export async function readSpectrumCsv(target: NativeSpectrumCsv, visibleHz?: readonly [number, number]): Promise<string> {
  const { source, sourceChannel, metric } = target;
  const options = { source_channel: sourceChannel, metric, ...(visibleHz ? { visible_hz: visibleHz } : {}) };
  const reply = await invokeSpectrumCsv('source_token' in source
    ? { method: 'test.import_audio_spectrum_csv', params: { ...source, ...options } }
    : { method: 'test.analysis_spectrum_csv', params: { ...source, ...options } });
  if (!reply.ok) throw new Error(reply.error.message);
  const result = reply.value as { csv?: unknown } | null;
  if (typeof result?.csv !== 'string' || !result.csv) throw new Error('后端未返回可保存的频谱 CSV。');
  return result.csv;
}

export async function writeChartOutput(request: ChartOutputRequest): Promise<void> {
  const bridge = window.backend?.writeChartOutput;
  if (!bridge) throw new Error('图表导出桥接不可用。');
  const response = await bridge(request) as { ok?: boolean; error?: { message?: string } } | null;
  if (response?.ok !== true) throw new Error(response?.error?.message || '无法确认图表导出结果。');
}

export async function writeChartImage(canvas: HTMLCanvasElement, action: ChartImageAction, label: string) {
  const output = canvas.ownerDocument.createElement('canvas');
  output.width = canvas.width;
  output.height = canvas.height;
  const context = output.getContext('2d');
  if (!context) throw new Error('无法生成图表图片。');
  context.fillStyle = 'white';
  context.fillRect(0, 0, output.width, output.height);
  context.drawImage(canvas, 0, 0);
  const image = await new Promise<Blob | null>(resolve => output.toBlob(resolve, 'image/png'));
  if (!image) throw new Error('无法生成图表图片。');
  await writeChartOutput({ action, label, content: new Uint8Array(await image.arrayBuffer()) });
}
