import { useEffect, useLayoutEffect, useRef, useState, type KeyboardEvent, type MouseEvent } from 'react';
import { createPortal } from 'react-dom';
import type { AudioColumn, AudioColumnId } from './audioHardwareLayout';

type HeaderAnchor = {
  element: HTMLElement;
  table: HTMLTableElement | null;
  x: number;
  y: number;
};

export function useAudioColumnMenu() {
  const [anchor, setAnchor] = useState<HeaderAnchor | null>(null);
  return {
    anchor,
    close: (restore: boolean) => {
      if (restore && anchor) {
        const target = anchor.element.isConnected
          ? anchor.element
          : anchor.table?.querySelector<HTMLElement>('th[tabindex]');
        target?.focus();
      }
      setAnchor(null);
    },
    context: (event: MouseEvent<HTMLElement>) => {
      event.preventDefault();
      setAnchor({
        element: event.currentTarget,
        table: event.currentTarget.closest('table'),
        x: event.clientX,
        y: event.clientY,
      });
    },
    keyboard: (event: KeyboardEvent<HTMLElement>) => {
      if (!(event.key === 'ContextMenu' || (event.key === 'F10' && event.shiftKey))) return;
      event.preventDefault();
      const box = event.currentTarget.getBoundingClientRect();
      setAnchor({
        element: event.currentTarget,
        table: event.currentTarget.closest('table'),
        x: box.left,
        y: box.bottom,
      });
    },
  };
}

export function AudioColumnMenu({ anchor, label, columns, visible, toggle, close }: {
  anchor: HeaderAnchor;
  label: string;
  columns: AudioColumn[];
  visible: AudioColumnId[];
  toggle: (id: AudioColumnId) => void;
  close: (restore: boolean) => void;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const closeRef = useRef(close);
  closeRef.current = close;

  useLayoutEffect(() => {
    const place = () => {
      const menu = ref.current;
      if (!menu) return;
      const box = menu.getBoundingClientRect();
      menu.style.left = `${Math.max(8, Math.min(anchor.x, window.innerWidth - box.width - 8))}px`;
      menu.style.top = `${Math.max(8, Math.min(anchor.y, window.innerHeight - box.height - 8))}px`;
    };
    const outside = (event: PointerEvent) => {
      if (event.target instanceof Node && !ref.current?.contains(event.target)) closeRef.current(false);
    };
    place();
    ref.current?.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus();
    window.addEventListener('resize', place);
    document.addEventListener('pointerdown', outside, true);
    return () => {
      window.removeEventListener('resize', place);
      document.removeEventListener('pointerdown', outside, true);
    };
  }, [anchor]);

  return createPortal(
    <div
      role="menu"
      aria-label={label}
      ref={ref}
      className="audio-context-menu audio-column-menu"
      onKeyDown={event => {
        if (event.key === 'Escape') {
          event.preventDefault();
          event.stopPropagation();
          close(true);
        }
        if (event.key === 'Tab') close(false);
        if (['ArrowUp', 'ArrowDown', 'Home', 'End'].includes(event.key)) {
          event.preventDefault();
          const items = Array.from(ref.current?.querySelectorAll<HTMLButtonElement>('button:not(:disabled)') ?? []);
          if (!items.length) return;
          const index = items.indexOf(document.activeElement as HTMLButtonElement);
          const next = event.key === 'Home' ? 0
            : event.key === 'End' ? items.length - 1
              : (index + (event.key === 'ArrowUp' ? -1 : 1) + items.length) % items.length;
          items[next]?.focus();
        }
      }}
    >
      {columns.map(column => (
        <button
          key={column.id}
          type="button"
          role="menuitemcheckbox"
          aria-label={column.label}
          aria-checked={visible.includes(column.id)}
          disabled={column.mandatory}
          onClick={() => toggle(column.id)}
        >
          <span aria-hidden="true">{visible.includes(column.id) ? '✓' : '　'}</span>{' '}
          {column.label}
        </button>
      ))}
    </div>,
    document.body,
  );
}

export type RowMenuAction = {
  id: string;
  label: string;
  danger?: boolean;
  disabled?: boolean;
  onSelect: () => void;
};

type RowAnchor = {
  rowId: string | null;
  x: number;
  y: number;
  anchor: HTMLElement;
};

function isEditableTarget(target: EventTarget) {
  return target instanceof HTMLElement && !!target.closest('input:not([type="checkbox"]), textarea, [contenteditable="true"]');
}

export function useAudioRowMenu(busy: boolean) {
  const [anchor, setAnchor] = useState<RowAnchor | null>(null);

  const openContext = (rowId: string | null, event: MouseEvent<HTMLElement>) => {
    if (isEditableTarget(event.target)) return;
    event.preventDefault();
    if (busy) return;
    setAnchor({ rowId, x: event.clientX, y: event.clientY, anchor: event.currentTarget });
  };

  const openKeyboard = (rowId: string | null, event: KeyboardEvent<HTMLElement>) => {
    if (isEditableTarget(event.target) || !(event.key === 'ContextMenu' || (event.key === 'F10' && event.shiftKey))) return;
    event.preventDefault();
    if (busy) return;
    const box = event.currentTarget.getBoundingClientRect();
    setAnchor({ rowId, x: box.left + 12, y: box.bottom, anchor: event.currentTarget });
  };

  const close = (restore: boolean) => {
    if (restore && anchor?.anchor.isConnected) anchor.anchor.focus();
    setAnchor(null);
  };

  return { anchor, openContext, openKeyboard, close };
}

export function AudioRowContextMenu({ anchor, actions, close }: {
  anchor: RowAnchor;
  actions: RowMenuAction[];
  close: (restore: boolean) => void;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const closeRef = useRef(close);
  closeRef.current = close;

  useLayoutEffect(() => {
    const place = () => {
      const element = ref.current;
      if (!element) return;
      const box = element.getBoundingClientRect();
      element.style.left = `${Math.max(8, Math.min(anchor.x, window.innerWidth - box.width - 8))}px`;
      element.style.top = `${Math.max(8, Math.min(anchor.y, window.innerHeight - box.height - 8))}px`;
    };
    const outside = (event: PointerEvent) => {
      if (event.target instanceof Node && !ref.current?.contains(event.target)) closeRef.current(false);
    };
    place();
    ref.current?.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus();
    window.addEventListener('resize', place);
    document.addEventListener('pointerdown', outside, true);
    return () => {
      window.removeEventListener('resize', place);
      document.removeEventListener('pointerdown', outside, true);
    };
  }, [anchor]);

  if (!actions.length) return null;

  return createPortal(
    <div
      role="menu"
      aria-label="采集硬件行操作"
      ref={ref}
      className="audio-context-menu"
      onKeyDown={event => {
        if (event.key === 'Escape') {
          event.preventDefault();
          event.stopPropagation();
          close(true);
        }
        if (event.key === 'Tab') close(false);
        if (['ArrowUp', 'ArrowDown', 'Home', 'End'].includes(event.key)) {
          event.preventDefault();
          const items = Array.from(ref.current?.querySelectorAll<HTMLButtonElement>('button:not(:disabled)') ?? []);
          if (!items.length) return;
          const index = items.indexOf(document.activeElement as HTMLButtonElement);
          const next = event.key === 'Home' ? 0
            : event.key === 'End' ? items.length - 1
              : (index + (event.key === 'ArrowUp' ? -1 : 1) + items.length) % items.length;
          items[next]?.focus();
        }
      }}
    >
      {actions.map(item => (
        <button
          key={item.id}
          role="menuitem"
          type="button"
          className={item.danger ? 'audio-menu-danger' : undefined}
          disabled={item.disabled}
          onClick={() => {
            close(true);
            item.onSelect();
          }}
        >
          {item.label}
        </button>
      ))}
    </div>,
    document.body,
  );
}

export function ChannelNoteModal({
  rowName,
  deviceName,
  physicalChannel,
  rowId,
  initialText,
  busy,
  onSave,
  onClose,
}: {
  rowName: string;
  deviceName: string | null;
  physicalChannel: number;
  rowId: string;
  initialText: string;
  busy: boolean;
  onSave: (text: string) => void;
  onClose: () => void;
}) {
  const [text, setText] = useState(initialText);

  useEffect(() => {
    setText(initialText);
  }, [rowId, initialText]);

  return createPortal(
    <div
      className="modal-backdrop"
      onMouseDown={event => {
        if (event.target === event.currentTarget && !busy) onClose();
      }}
    >
      <section
        className="user-modal audio-note-dialog"
        role="dialog"
        aria-modal="true"
        aria-label="通道备注"
        onKeyDown={event => {
          if (event.key === 'Escape' && !busy) {
            event.preventDefault();
            event.stopPropagation();
            onClose();
          }
        }}
      >
        <header className="modal-heading">
          <h2>通道备注</h2>
          <button type="button" aria-label="关闭对话框" disabled={busy} onClick={onClose}>×</button>
        </header>
        <div className="user-form">
          <p className="audio-note-context" title={`通道 ID：${rowId}`}>
            {rowName} · {deviceName ?? '未选择设备'} · CH{physicalChannel}
          </p>
          <label className="audio-note-label">
            备注
            <textarea
              aria-label="通道备注"
              autoFocus
              value={text}
              disabled={busy}
              onChange={event => setText(event.target.value)}
            />
          </label>
          <div className="modal-actions">
            <button type="button" className="secondary" disabled={busy} onClick={onClose}>取消</button>
            <button
              type="button"
              className="primary"
              disabled={busy}
              onClick={() => {
                onSave(text);
                onClose();
              }}
            >
              应用
            </button>
          </div>
        </div>
      </section>
    </div>,
    document.body,
  );
}
