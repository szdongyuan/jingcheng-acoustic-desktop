import { useCallback, useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type FormEvent, type PointerEvent } from 'react';
import { dictionary } from './analysisData';
import { invokeDashboardLayout } from './backend';
import {
  dashboardChannelTitles, dashboardChannelsFor, dashboardMaxColumns, dashboardMaxRows, dashboardPanelTitles,
  defaultDashboardLayout, defaultDevelopDashboardLayout, parseDashboardLayout, parseDevelopDashboardLayout, selectedSlotIndex,
  type DashboardChannel, type DashboardLayout, type DashboardPanel, type DashboardPanelType,
} from './dashboardLayout';
import './DashboardLayoutDialog.css';

type LayoutSnapshot = {
  revision: string; layout: DashboardLayout; selectedChannels: number[]; vibrationChannel: number | null;
  vibrationChannels: number[]; usesDefault: boolean; changed?: boolean;
};
type Cell = { row: number; column: number };
type Position = Pick<DashboardPanel, 'row' | 'column' | 'row_span' | 'column_span'>;
type PositionText = Record<keyof Position, string>;
type Drag = { id: string; pointerId: number; x: number; y: number; offset: Cell };
type Operation = 'read' | 'save';
type Check = 'stale' | 'uncertain';

const panelTypes = Object.keys(dashboardPanelTitles) as DashboardPanelType[];
const positionFields = [
  { key: 'row', name: 'panel_row', label: '面板起始行' },
  { key: 'column', name: 'panel_column', label: '面板起始列' },
  { key: 'row_span', name: 'row_span', label: '行跨度' },
  { key: 'column_span', name: 'column_span', label: '列跨度' },
] as const;

function physicalChannel(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= 0 && value <= 65_535;
}

function readSnapshot(raw: unknown, configId: string, develop = false): LayoutSnapshot | null {
  const value = dictionary(raw);
  if (!value || value.config_id !== configId || typeof value.revision !== 'string' || !value.revision
    || !Array.isArray(value.selected_channels) || value.selected_channels.length > 1024
    || !value.selected_channels.every(physicalChannel) || new Set(value.selected_channels).size !== value.selected_channels.length
    || (value.vibration_channel !== null && (!physicalChannel(value.vibration_channel) || !value.selected_channels.includes(value.vibration_channel)))
    || typeof value.uses_default !== 'boolean' || (value.changed !== undefined && typeof value.changed !== 'boolean')) return null;
  const selected = value.selected_channels;
  const primary = value.vibration_channel;
  const roles = Object.hasOwn(value, 'vibration_channels') ? value.vibration_channels : primary === null ? [] : [primary];
  if (!Array.isArray(roles) || !roles.every(physicalChannel) || new Set(roles).size !== roles.length
    || roles.some(index => !selected.includes(index)) || (roles.length ? primary === null || !roles.includes(primary) : primary !== null)) return null;
  const parse = develop ? parseDevelopDashboardLayout : parseDashboardLayout;
  const layout = parse(value.layout, selected.length);
  return layout ? { revision: value.revision, layout, selectedChannels: selected,
    vibrationChannels: selected.filter(index => roles.includes(index)), vibrationChannel: primary, usesDefault: value.uses_default, changed: value.changed } : null;
}

function positionText(panel: DashboardPanel): PositionText {
  return { row: String(panel.row + 1), column: String(panel.column + 1), row_span: String(panel.row_span), column_span: String(panel.column_span) };
}

function readPosition(input: PositionText): Position | null {
  if (!Object.values(input).every(value => /^[1-9]\d{0,2}$/.test(value))) return null;
  return { row: Number(input.row) - 1, column: Number(input.column) - 1, row_span: Number(input.row_span), column_span: Number(input.column_span) };
}

function channelLabel(channel: DashboardChannel, snapshot: LayoutSnapshot, format: 'full' | 'compact' = 'full') {
  const { selectedChannels, vibrationChannel, vibrationChannels } = snapshot;
  const slot = selectedSlotIndex(channel);
  const title = format === 'full' ? dashboardChannelTitles[channel]
    : slot >= 0 ? `第 ${slot + 1} 路` : dashboardChannelTitles[channel].replace(/通道$/, '');
  if (slot >= 0) {
    const physical = selectedChannels[slot];
    return physical === undefined ? `${title}（未选中）` : `${title} · CH${physical + 1}（${vibrationChannels.includes(physical) ? '振动' : '声学'}）`;
  }
  if (channel === 'vibration') return vibrationChannel === null ? `${title}（未指定）` : `${title} · CH${vibrationChannel + 1}（PLC）`;
  if (channel === 'primary_acoustic') {
    const acoustic = selectedChannels.find(index => !vibrationChannels.includes(index));
    return acoustic === undefined ? `${title}（${format === 'compact' ? '无可用' : '无可用声学通道'}）` : `${title} · CH${acoustic + 1}`;
  }
  return title;
}

function covers(panel: DashboardPanel, cell: Cell) {
  return cell.row >= panel.row && cell.column >= panel.column
    && cell.row < panel.row + panel.row_span && cell.column < panel.column + panel.column_span;
}

function availableCell(layout: DashboardLayout, preferred: Cell | null): Cell | null {
  const vacant = (cell: Cell) => !layout.panels.some(panel => covers(panel, cell));
  if (preferred && preferred.row < layout.rows && preferred.column < layout.columns && vacant(preferred)) return preferred;
  for (let row = 0; row < layout.rows; row++) {
    for (let column = 0; column < layout.columns; column++) {
      const cell = { row, column };
      if (vacant(cell)) return cell;
    }
  }
  return null;
}

function newPanelId(layout: DashboardLayout, type: DashboardPanelType) {
  const ids = new Set(layout.panels.map(panel => panel.id));
  if (!ids.has(type)) return type;
  let index = 2;
  while (ids.has(type + '_' + index)) index++;
  return type + '_' + index;
}

function gridCell(box: DOMRect, layout: DashboardLayout, x: number, y: number): Cell | null {
  if (box.width <= 0 || box.height <= 0 || x < box.left || y < box.top || x >= box.right || y >= box.bottom) return null;
  return { row: Math.floor((y - box.top) * layout.rows / box.height), column: Math.floor((x - box.left) * layout.columns / box.width) };
}

function placement(cell: Cell, rowSpan = 1, columnSpan = 1): CSSProperties {
  return { gridRow: (cell.row + 1) + ' / span ' + rowSpan, gridColumn: (cell.column + 1) + ' / span ' + columnSpan };
}

function LayoutPreview({ layout, selected, target, snapshot, canMove, onCell, onPanel, onMove }: {
  layout: DashboardLayout; selected: string; target: Cell | null; snapshot: LayoutSnapshot; canMove: boolean;
  onCell: (cell: Cell) => void; onPanel: (id: string) => void; onMove: (id: string, cell: Cell) => void;
}) {
  const grid = useRef<HTMLDivElement>(null);
  const frame = useRef<HTMLDivElement>(null);
  const dragging = useRef<Drag | null>(null);
  const dragged = useRef<string | null>(null);
  const cells = Array.from({ length: layout.rows * layout.columns }, (_, i) => ({
    row: Math.floor(i / layout.columns), column: i % layout.columns,
  }));

  function grab(event: PointerEvent<HTMLButtonElement>, panel: DashboardPanel) {
    dragged.current = null;
    if (!canMove || event.button !== 0 || !grid.current || dragging.current) return;
    const cell = gridCell(grid.current.getBoundingClientRect(), layout, event.clientX, event.clientY);
    if (!cell || !covers(panel, cell)) return;
    dragging.current = { id: panel.id, pointerId: event.pointerId, x: event.clientX, y: event.clientY,
      offset: { row: cell.row - panel.row, column: cell.column - panel.column } };
    event.currentTarget.setPointerCapture?.(event.pointerId);
  }

  function drop(event: PointerEvent<HTMLButtonElement>) {
    const drag = dragging.current;
    if (!drag || drag.pointerId !== event.pointerId) return;
    dragging.current = null;
    const distance = Math.abs(event.clientX - drag.x) + Math.abs(event.clientY - drag.y);
    if (!canMove || distance < 4 || !grid.current || !frame.current) return;
    dragged.current = drag.id;
    const visible = frame.current.getBoundingClientRect();
    if (event.clientX < visible.left || event.clientX >= visible.right || event.clientY < visible.top || event.clientY >= visible.bottom) return;
    const cell = gridCell(grid.current.getBoundingClientRect(), layout, event.clientX, event.clientY);
    if (cell) onMove(drag.id, { row: cell.row - drag.offset.row, column: cell.column - drag.offset.column });
  }

  function cancel(event: PointerEvent<HTMLButtonElement>) {
    if (event.pointerId === dragging.current?.pointerId) dragging.current = null;
  }

  return <div className="dashboard-layout-preview-scroll" ref={frame}>
    <div ref={grid} className="dashboard-layout-preview" data-testid="dashboard-layout-preview"
      style={{ gridTemplateColumns: 'repeat(' + layout.columns + ',minmax(0,1fr))', gridTemplateRows: 'repeat(' + layout.rows + ',56px)' }}>
      {cells.map((cell, index) => <div key={index} className="dashboard-layout-cell" aria-hidden="true"
        style={{ ...placement(cell), background: target?.row === cell.row && target.column === cell.column ? '#dcefe9' : undefined }}
        onClick={() => { if (canMove) onCell(cell); }} />)}
      {layout.panels.map(panel => <button key={panel.id} type="button"
        className={'dashboard-layout-card' + (panel.type === 'result_summary' ? '' : panel.type.startsWith('vibration_') ? ' is-vibration' : ' is-acoustic')}
        data-testid="dashboard-layout-panel" data-panel-id={panel.id} aria-pressed={selected === panel.id}
        title={channelLabel(panel.channel, snapshot)}
        style={placement(panel, panel.row_span, panel.column_span)}
        onPointerDown={event => grab(event, panel)} onPointerUp={drop} onPointerCancel={cancel} onLostPointerCapture={cancel}
        onClick={event => {
          if (event.detail !== 0 && dragged.current === panel.id) { dragged.current = null; return; }
          onPanel(panel.id);
        }}>
        <strong>{dashboardPanelTitles[panel.type]}</strong><small>{channelLabel(panel.channel, snapshot, 'compact')}</small>
      </button>)}
    </div>
  </div>;
}

export function DashboardLayoutDialog({ configId, canEdit, develop = false, warnings = [], onClose, onSaved }: {
  configId: string; canEdit: boolean; develop?: boolean; warnings?: string[];
  onClose: (uncertain: boolean, checked: boolean) => void; onSaved: (changed: boolean) => void;
}) {
  const parseLayout = develop ? parseDevelopDashboardLayout : parseDashboardLayout;
  const standardDefaultLayout = develop ? defaultDevelopDashboardLayout : defaultDashboardLayout;
  const [snapshot, setSnapshot] = useState<LayoutSnapshot | null>(null);
  const [draft, setDraft] = useState<DashboardLayout | null>(null);
  const [selected, setSelected] = useState('');
  const [position, setPosition] = useState<PositionText | null>(null);
  const [target, setTarget] = useState<Cell | null>(null);
  const [removeRowText, setRemoveRowText] = useState('1');
  const [catalogType, setCatalogType] = useState<DashboardPanelType>('stft');
  const [operation, setOperation] = useState<Operation | null>(null);
  const [check, setCheck] = useState<Check | null>(null);
  const [checked, setChecked] = useState(false);
  const [error, setError] = useState('');
  const busy = useRef<Operation | null>(null);
  const lifetime = useRef(0);

  const run = useCallback(async (kind: Operation, work: (active: () => boolean) => Promise<void>) => {
    if (busy.current) return;
    const attempt = lifetime.current;
    const active = () => lifetime.current === attempt;
    busy.current = kind;
    setOperation(kind); setError('');
    try { await work(active); }
    finally { if (active()) { busy.current = null; setOperation(null); } }
  }, []);
  useLayoutEffect(() => () => { lifetime.current += 1; busy.current = null; }, []);

  const read = useCallback((reason: Check | null = null) => {
    if (!canEdit) return;
    return run('read', async active => {
      const reply = await invokeDashboardLayout('config.dashboard_layout_status', { config_id: configId });
      if (!active()) return;
      const current = reply.ok ? readSnapshot(reply.value, configId, develop) : null;
      if (!current) { setError(reply.ok ? '无法确认此配置的布局回执。' : reply.error.message); return; }
      const first = (develop ? current.layout.panels[0] : current.layout.panels.find(panel => panel.type === 'result_summary'))
        ?? current.layout.panels[0];
      setSnapshot(current); setDraft(current.layout);
      setSelected(first?.id ?? ''); setPosition(first ? positionText(first) : null);
      setTarget(null); setRemoveRowText('1'); setCheck(reason === 'uncertain' ? reason : null); setChecked(reason === 'uncertain');
    });
  }, [canEdit, configId, develop, run]);
  useEffect(() => { if (snapshot === null && check === null) void read(); }, [snapshot, check, read]);

  const panel = draft?.panels.find(item => item.id === selected);
  const editing = canEdit && operation === null && check === null;
  const positionDirty = Boolean(panel && position && JSON.stringify(position) !== JSON.stringify(positionText(panel)));
  const gridEditing = editing && !positionDirty;
  const dirty = Boolean(snapshot && draft && (snapshot.usesDefault || JSON.stringify(draft) !== JSON.stringify(snapshot.layout)));
  const freeCell = draft ? availableCell(draft, target) : null;

  function choosePanel(id: string) {
    if (id === selected || !draft) return;
    if (positionDirty) { setError('请先应用或撤销当前面板的位置修改。'); return; }
    const next = draft.panels.find(item => item.id === id);
    if (!next) return;
    setSelected(id); setPosition(positionText(next)); setTarget(null); setError('');
  }

  function acceptLayout(next: DashboardLayout, selectedId: string, failure: string) {
    if (!snapshot || !editing) return false;
    const normalized = parseLayout(next, snapshot.selectedChannels.length);
    if (!normalized) { setError(failure); return false; }
    const selection = normalized.panels.find(item => item.id === selectedId) ?? normalized.panels[0];
    setDraft(normalized);
    setSelected(selection?.id ?? '');
    setPosition(selection ? positionText(selection) : null);
    setTarget(null); setError('');
    setRemoveRowText(value => Number(value) > normalized.rows ? String(normalized.rows) : value);
    return true;
  }

  function editPanel(id: string, update: Partial<Position> & { channel?: DashboardChannel }) {
    if (!draft) return;
    acceptLayout({ ...draft, panels: draft.panels.map(item => item.id === id ? { ...item, ...update } : item) },
      id, '面板超出网格、与其他面板重叠，或所选通道不可用。');
  }

  function addPanel() {
    if (!draft || !freeCell || !gridEditing) return;
    const id = newPanelId(draft, catalogType);
    const added = { id, type: catalogType, channel: dashboardChannelsFor(catalogType)[0], ...freeCell, row_span: 1, column_span: 1 };
    acceptLayout({ ...draft, panels: [...draft.panels, added] }, id, '无法在当前网格中添加此面板。');
  }

  function removeRow() {
    if (!draft || !gridEditing) return;
    const row = Number(removeRowText) - 1;
    if (!/^[1-9]\d?$/.test(removeRowText) || row >= draft.rows) { setError('请输入要删除的行号。'); return; }
    if (draft.panels.some(item => row >= item.row && row < item.row + item.row_span)) {
      setError('请先移开占用该行的面板。'); return;
    }
    acceptLayout({ ...draft, rows: draft.rows - 1, panels: draft.panels.map(item => item.row > row ? { ...item, row: item.row - 1 } : item) },
      selected, '请至少保留一行。');
  }

  function reorder(delta: number) {
    if (!draft || !gridEditing) return;
    const index = draft.panels.findIndex(item => item.id === selected);
    const next = index + delta;
    if (index < 0 || next < 0 || next >= draft.panels.length) return;
    const panels = [...draft.panels];
    [panels[index], panels[next]] = [panels[next], panels[index]];
    acceptLayout({ ...draft, panels }, selected, '无法调整面板顺序。');
  }

  function close() {
    if (busy.current !== 'save') onClose(check === 'uncertain' && !checked, checked);
  }

  function save(event: FormEvent) {
    event.preventDefault();
    if (!gridEditing || !snapshot || !draft || !dirty) return;
    void run('save', async active => {
      const reply = await invokeDashboardLayout('config.update_dashboard_layout', { config_id: configId, revision: snapshot.revision, layout: draft });
      if (!active()) return;
      if (!reply.ok) {
        setError(reply.error.message);
        if (reply.error.code === 'STALE_CONFIG') setCheck('stale');
        else if (reply.error.code === 'COMMIT_UNCERTAIN' || reply.error.requestMayHaveBeenSent) setCheck('uncertain');
        return;
      }
      const saved = readSnapshot(reply.value, configId, develop);
      if (!saved || saved.usesDefault || typeof saved.changed !== 'boolean'
        || saved.vibrationChannel !== snapshot.vibrationChannel || JSON.stringify(saved.selectedChannels) !== JSON.stringify(snapshot.selectedChannels)
        || JSON.stringify(saved.vibrationChannels) !== JSON.stringify(snapshot.vibrationChannels)
        || JSON.stringify(saved.layout) !== JSON.stringify(draft)) {
        setCheck('uncertain'); setError('后端未确认此配置的布局保存结果。'); return;
      }
      onSaved(saved.changed);
    });
  }

  const selectedIndex = draft?.panels.findIndex(item => item.id === selected) ?? -1;
  const binding = panel && snapshot?.selectedChannels[selectedSlotIndex(panel.channel)];
  const acousticVibrationBinding = panel?.type.startsWith('vibration_') && binding !== undefined && !snapshot?.vibrationChannels.includes(binding);
  const applyPosition = () => {
    if (!panel || !position || !editing) return;
    const next = readPosition(position);
    if (next) editPanel(panel.id, next);
    else setError('请输入有效的行号、列号和跨度。');
  };
  return <div className="modal-backdrop"><section className="user-modal channel-metrics-modal"
    data-testid="dashboard-layout-dialog" role="dialog" aria-modal="true" aria-labelledby="dashboard-layout-title"
    onKeyDown={event => { if (event.key === 'Escape') close(); }}>
    <header className="modal-heading"><h2 id="dashboard-layout-title">结果展示布局</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'save'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={save} noValidate>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {operation === 'read' && <p role="status">正在读取结果展示布局…</p>}
      {!canEdit && <p className="hardware-warning" role="status">请在录音结束、PLC 停止监听后编辑布局。</p>}
      {check === 'stale' && <p className="hardware-warning" role="status">布局或通道设置已变化，请重新读取。</p>}
      {check === 'uncertain' && !checked && <p className="hardware-warning" role="status">保存结果待核对。</p>}
      {checked && <p role="status">以下为当前已保存的结果展示布局。</p>}
      {warnings.length > 0 && <p className="hardware-warning" role="status">{warnings.join('；')}</p>}
      {snapshot && <div className="dashboard-layout-channel-legend" aria-label="当前通道映射">
        {snapshot.selectedChannels.length ? <><strong>当前通道映射：</strong>{snapshot.selectedChannels.map((index, slot) => {
          const vibration = snapshot.vibrationChannels.includes(index);
          return <span key={index} className="dashboard-layout-channel-chip">第 {slot + 1} 路 CH{index + 1} ·{' '}
            <b className={vibration ? 'role-pill-vibration' : 'role-pill-acoustic'}>{vibration ? '振动' : '声学'}</b>
            {index === snapshot.vibrationChannel && ' (PLC)'}</span>;
        })}</> : '当前配置未选择录音通道'}
      </div>}
      {snapshot?.usesDefault && <p className="disabled-hint">当前使用默认布局。保存可将预览中的布局写入配置。</p>}
      {draft && snapshot && <fieldset className="dashboard-layout-draft" disabled={!editing}>
        <div className="dashboard-layout-grid-controls">
          <div className="dashboard-layout-actions">
            <label>布局列数<select name="layout_columns" value={draft.columns} disabled={!gridEditing}
              onChange={event => acceptLayout({ ...draft, columns: Number(event.target.value) }, selected, '请先将面板移入保留的列。')}>
              {Array.from({ length: dashboardMaxColumns }, (_, index) => <option key={index}>{index + 1}</option>)}
            </select></label>
            <button className="secondary compact" type="button" disabled={!gridEditing || draft.rows >= dashboardMaxRows}
              onClick={() => acceptLayout({ ...draft, rows: draft.rows + 1 }, selected, '无法添加更多行。')}>添加行</button>
            <label>删除第几行<input name="delete_row" type="number" min="1" max={draft.rows} value={removeRowText}
              disabled={!gridEditing || draft.rows === 1} onChange={event => setRemoveRowText(event.target.value)} /></label>
            <button className="secondary compact" type="button" disabled={!gridEditing || draft.rows === 1} onClick={removeRow}>删除行</button>
          </div>
          <p className="dashboard-layout-details">{draft.rows} 行 · {draft.columns} 列</p>
          <LayoutPreview layout={draft} selected={selected} target={target} snapshot={snapshot} canMove={gridEditing}
            onCell={setTarget} onPanel={choosePanel} onMove={(id, cell) => editPanel(id, cell)} />
        </div>
        <div className="dashboard-layout-properties">
          <label>面板类型<select name="panel_type" value={catalogType} disabled={!gridEditing}
            onChange={event => setCatalogType(event.target.value as DashboardPanelType)}>
            {panelTypes.filter(type => type !== 'result_summary').map(type => <option key={type} value={type}>{dashboardPanelTitles[type]}</option>)}
          </select></label>
          <div className="dashboard-layout-actions">
            <button className="secondary compact" type="button" disabled={!gridEditing || !freeCell} onClick={addPanel}>添加面板</button>
            <button className="secondary compact" type="button" disabled={!gridEditing || !panel || (!develop && panel.type === 'result_summary')}
              onClick={() => acceptLayout({ ...draft, panels: draft.panels.filter(item => item.id !== selected) }, selected, '请保留结果摘要面板。')}>移除面板</button>
          </div>
          {panel && position ? <>
            <label>面板顺序<select name="panel_id" value={selected} onChange={event => choosePanel(event.target.value)}>
              {draft.panels.map(item => <option key={item.id} value={item.id}>
                {dashboardPanelTitles[item.type]} · 第 {item.row + 1} 行第 {item.column + 1} 列
              </option>)}
            </select></label>
            <div className="dashboard-layout-actions">
              <button className="secondary compact" type="button" disabled={!gridEditing || selectedIndex <= 0} onClick={() => reorder(-1)}>上移顺序</button>
              <button className="secondary compact" type="button" disabled={!gridEditing || selectedIndex >= draft.panels.length - 1} onClick={() => reorder(1)}>下移顺序</button>
            </div>
            <label>面板通道<select name="panel_channel" value={panel.channel} disabled={!gridEditing || panel.type === 'result_summary'}
              onChange={event => editPanel(selected, { channel: event.target.value as DashboardChannel })}>
              {dashboardChannelsFor(panel.type).map(channel => <option key={channel} value={channel}
                disabled={selectedSlotIndex(channel) >= snapshot.selectedChannels.length}>
                {channelLabel(channel, snapshot)}
              </option>)}
            </select></label>
            {acousticVibrationBinding && <p className="hardware-warning" role="status">CH{binding + 1} 当前为声学通道，绑定到振动类面板时将显示无振动数据。</p>}
            <div className="dashboard-layout-coordinates">
              {positionFields.map(field => <label key={field.key}>{field.label}<input type="number" min="1"
                max={field.key === 'column' || field.key === 'column_span' ? draft.columns : draft.rows} name={field.name} value={position[field.key]}
                onChange={event => setPosition({ ...position, [field.key]: event.target.value })} /></label>)}
            </div>
            <div className="dashboard-layout-actions">
              <button type="button" className="secondary compact" disabled={!positionDirty} onClick={applyPosition}>应用位置</button>
              <button type="button" className="secondary compact" disabled={!positionDirty} onClick={() => { setPosition(positionText(panel)); setError(''); }}>撤销位置修改</button>
            </div>
          </> : <p className="disabled-hint">当前网格暂无面板，请选择面板类型后点击「添加面板」。</p>}
        </div>
      </fieldset>}
      {positionDirty && <p className="disabled-hint">请先应用面板位置，再保存布局。</p>}
      <div className="modal-actions">
        {draft && <button className="secondary" type="button" disabled={!gridEditing}
          onClick={() => acceptLayout(standardDefaultLayout, standardDefaultLayout.panels[0]?.id ?? '', '无法载入默认布局。')}>还原默认布局</button>}
        <button className="secondary" type="button" disabled={operation === 'save'} onClick={close}>{checked ? '完成' : '取消'}</button>
        {(!snapshot || check) && !checked && operation !== 'read' && <button className="secondary" type="button" disabled={!canEdit || operation !== null}
          onClick={() => void read(check)}>{check === 'uncertain' ? '核对已保存布局' : '重新读取布局'}</button>}
        <button className="primary" type="submit" data-testid="config-dashboard-layout-save" disabled={!gridEditing || !dirty}>
          {operation === 'save' ? '正在保存…' : '保存布局'}</button>
      </div>
    </form>
  </section></div>;
}
