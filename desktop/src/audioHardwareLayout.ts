import { useEffect, useRef, useState, type PointerEvent } from 'react';

export type AudioColumnId =
  | 'name'
  | 'device'
  | 'channel'
  | 'chain-range'
  | 'sensitivity'
  | 'card-range'
  | 'input-mode'
  | 'calibration'
  | 'enabled'
  | 'protocol'
  | 'rate'
  | 'status'
  | 'actions';

export interface AudioColumn {
  id: AudioColumnId;
  label: string;
  width: number;
  min: number;
  mandatory?: boolean;
  visible?: boolean;
}

export const maxAudioColumnWidth = 640;
export const audioLayoutStorageKey = 'jc-audio-channel-layout:v2';

export const audioInputColumns: AudioColumn[] = [
  { id: 'name', label: '名称', width: 118, min: 75, visible: true },
  { id: 'device', label: '设备', width: 210, min: 110, mandatory: true, visible: true },
  { id: 'channel', label: '通道', width: 76, min: 65, mandatory: true, visible: true },
  { id: 'chain-range', label: '链路量程', width: 132, min: 110, visible: true },
  { id: 'sensitivity', label: '灵敏度', width: 126, min: 108, visible: true },
  { id: 'card-range', label: '采集卡量程', width: 118, min: 100, visible: true },
  { id: 'input-mode', label: '输入模式', width: 112, min: 96, visible: true },
  { id: 'calibration', label: '校准', width: 128, min: 108, mandatory: true, visible: true },
  { id: 'enabled', label: '启用', width: 46, min: 40, visible: false },
  { id: 'protocol', label: '协议', width: 88, min: 72, visible: true },
  { id: 'rate', label: '采样率', width: 104, min: 90, visible: true },
  { id: 'status', label: '状态', width: 96, min: 80, visible: true },
  { id: 'actions', label: '操作', width: 64, min: 56, visible: true },
];

export interface AudioLayout {
  order: AudioColumnId[];
  visible: AudioColumnId[];
  widths: Record<AudioColumnId, number>;
}

function asObject(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

export function normalizeAudioLayout(saved?: unknown): AudioLayout {
  const value = asObject(saved);
  const ids = audioInputColumns.map(column => column.id);
  const known = (id: unknown): id is AudioColumnId => ids.includes(id as AudioColumnId);
  const savedOrder = Array.isArray(value.order) ? value.order.filter(known) : [];
  const order = [...new Set([...savedOrder, ...ids])];
  if (savedOrder.length > 0 && !savedOrder.includes('input-mode')) {
    const index = savedOrder.includes('card-range') ? order.indexOf('card-range') + 1 : ids.indexOf('input-mode');
    order.splice(order.indexOf('input-mode'), 1);
    order.splice(index, 0, 'input-mode');
  }
  const shown = Array.isArray(value.visible) ? value.visible.filter(known) : null;
  const widths = asObject(value.widths);
  return {
    order,
    visible: audioInputColumns
      .filter(column =>
        column.mandatory || (shown ? shown.includes(column.id) || (!savedOrder.includes(column.id) && column.visible) : column.visible),
      )
      .map(column => column.id),
    widths: Object.fromEntries(
      audioInputColumns.map(column => {
        const width = widths[column.id];
        return [
          column.id,
          typeof width === 'number' && Number.isFinite(width)
            ? Math.max(column.min, Math.min(maxAudioColumnWidth, Math.round(width)))
            : column.width,
        ];
      }),
    ) as AudioLayout['widths'],
  };
}

export function readAudioLayout(): AudioLayout {
  try {
    const saved = globalThis.localStorage?.getItem(audioLayoutStorageKey);
    if (saved) {
      const parsed: unknown = JSON.parse(saved);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        return normalizeAudioLayout(parsed);
      }
    }
  } catch {
    /* Fall back cleanly to default layout when storage is unavailable or corrupt. */
  }
  return normalizeAudioLayout();
}

export function visibleAudioColumns(layout: AudioLayout): AudioColumn[] {
  const registry = new Map(audioInputColumns.map(column => [column.id, column]));
  return layout.order
    .filter(id => layout.visible.includes(id))
    .map(id => registry.get(id)!);
}

export function useAudioColumnLayout() {
  const [layout, setLayout] = useState<AudioLayout>(() => readAudioLayout());
  const registry = audioInputColumns;
  const columns = visibleAudioColumns(layout);
  const widths = layout.widths;

  useEffect(() => {
    try {
      globalThis.localStorage?.setItem(audioLayoutStorageKey, JSON.stringify(layout));
    } catch {
      /* Preference persistence must never block hardware editing. */
    }
  }, [layout]);

  const cleanup = useRef<(() => void) | null>(null);
  useEffect(() => () => cleanup.current?.(), []);

  const resize = (id: AudioColumnId, width: number) => {
    const column = registry.find(item => item.id === id);
    if (!column || !Number.isFinite(width)) return;
    setLayout(current => ({
      ...current,
      widths: {
        ...current.widths,
        [id]: Math.max(column.min, Math.min(maxAudioColumnWidth, Math.round(width))),
      },
    }));
  };

  const startResize = (id: AudioColumnId, event: PointerEvent<HTMLElement>) => {
    if (event.button !== 0) return;
    event.preventDefault();
    event.stopPropagation();
    cleanup.current?.();
    const handle = event.currentTarget;
    handle.focus();
    const startX = event.clientX;
    const initial = widths[id];
    const pointerId = event.pointerId;
    handle.setPointerCapture?.(pointerId);
    const move = (e: globalThis.PointerEvent) => {
      if (e.pointerId === pointerId) resize(id, initial + e.clientX - startX);
    };
    const stop = (e: globalThis.PointerEvent) => {
      if (e.pointerId === pointerId) cleanup.current?.();
    };
    cleanup.current = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', stop);
      window.removeEventListener('pointercancel', stop);
      handle.removeEventListener('lostpointercapture', stop);
      cleanup.current = null;
      if (handle.hasPointerCapture?.(pointerId)) handle.releasePointerCapture(pointerId);
    };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', stop);
    window.addEventListener('pointercancel', stop);
    handle.addEventListener('lostpointercapture', stop);
  };

  const reorder = (id: AudioColumnId, target: AudioColumnId) => {
    if (id === target) return;
    setLayout(current => {
      if (!current.visible.includes(id) || !current.visible.includes(target)) return current;
      const order = [...current.order];
      const from = order.indexOf(id);
      const to = order.indexOf(target);
      if (from < 0 || to < 0) return current;
      order.splice(from, 1);
      order.splice(to, 0, id);
      return { ...current, order };
    });
  };

  const startReorder = (id: AudioColumnId, event: PointerEvent<HTMLElement>) => {
    if (event.button !== 0 || event.isPrimary === false) return;
    const header = event.currentTarget;
    const table = header.closest('table');
    if (!table || (event.target as Element).closest('[role="separator"]')) return;
    cleanup.current?.();
    event.preventDefault();
    header.focus();
    const pointerId = event.pointerId;
    const startX = event.clientX;
    const startY = event.clientY;
    let dragged = false;
    header.setPointerCapture?.(pointerId);
    const move = (e: globalThis.PointerEvent) => {
      if (e.pointerId !== pointerId) return;
      if (Math.hypot(e.clientX - startX, e.clientY - startY) >= 5) dragged = true;
    };
    const cancel = (e: globalThis.PointerEvent) => {
      if (e.pointerId === pointerId) cleanup.current?.();
    };
    const drop = (e: globalThis.PointerEvent) => {
      if (e.pointerId !== pointerId) return;
      const target = dragged
        ? document.elementFromPoint(e.clientX, e.clientY)?.closest<HTMLElement>('th[data-column]')
        : null;
      cleanup.current?.();
      if (target?.closest('table') !== table) return;
      const targetId = columns.find(column => column.id === target?.dataset.column)?.id;
      if (targetId) reorder(id, targetId);
    };
    cleanup.current = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', drop);
      window.removeEventListener('pointercancel', cancel);
      header.removeEventListener('lostpointercapture', cancel);
      cleanup.current = null;
      if (header.hasPointerCapture?.(pointerId)) header.releasePointerCapture(pointerId);
    };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', drop);
    window.addEventListener('pointercancel', cancel);
    header.addEventListener('lostpointercapture', cancel);
  };

  return {
    columns,
    registry,
    widths,
    visible: layout.visible,
    maxWidth: maxAudioColumnWidth,
    resize,
    startResize,
    startReorder,
    toggle: (id: AudioColumnId) => {
      if (registry.find(column => column.id === id)?.mandatory) return;
      setLayout(current => ({
        ...current,
        visible: current.visible.includes(id)
          ? current.visible.filter(item => item !== id)
          : [...current.visible, id],
      }));
    },
    shift: (id: AudioColumnId, offset: number) => {
      const target = columns[columns.findIndex(column => column.id === id) + offset];
      if (target) reorder(id, target.id);
    },
    total: columns.reduce((sum, column) => sum + widths[column.id], 0),
  };
}
