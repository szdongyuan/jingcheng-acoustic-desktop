import { useEffect, useState } from 'react';
import { errorMessage, invoke } from './backend';
import type { DevelopFactoryStation } from './developFactory';
import type { TestConfigChoice } from './TestConfigSelector';
import './DevelopPlcStandby.css';

type Phase = 'unchecked' | 'unbound' | 'invalid' | 'config_missing' | 'station_missing'
  | 'connecting' | 'connected' | 'disconnected' | 'disconnecting' | 'factory';
type Row = { config_id: string; plc_id: string | null; station: string | null; phase: Phase; connect_on_startup: boolean | null };
export type StandbyView = { key: string; rows: Row[]; observation: 'pending' | 'current' | 'unavailable'; bindingValidated: boolean; error: string };
const labels: Record<Phase, string> = {
  unchecked: '待核对', unbound: '未绑定 PLC', invalid: 'PLC 配置无效', config_missing: '配置不存在',
  station_missing: '绑定的 PLC 不存在', connecting: '正在连接', connected: '待机已连接',
  disconnected: '未连接', disconnecting: '正在断开', factory: '连接交接中',
};
const activeLabels: Record<string, string> = {
  ready: '检测已连接', waiting_low: '等待启动位复位', pending: '检测中',
  connecting: '正在连接', handoff: '连接交接中', faulted: '检测连接异常',
};

function parseRows(value: unknown, selected: readonly TestConfigChoice[]): Omit<StandbyView, 'key' | 'error'> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('PLC 待机响应无效');
  const object = value as Record<string, unknown>;
  if (!['pending', 'current', 'unavailable'].includes(String(object.observation))
    || !Array.isArray(object.rows) || object.rows.length !== selected.length) throw new Error('PLC 待机响应无效');
  const rows = object.rows.map((value, index): Row => {
    if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('PLC 待机行无效');
    const row = value as Record<string, unknown>;
    if (row.config_id !== selected[index].config_id
      || !(row.plc_id === null || (typeof row.plc_id === 'string' && /^[1-9]\d{0,18}$/.test(row.plc_id)))
      || !(row.station === null || (typeof row.station === 'string' && row.station.length <= 4096 && !row.station.includes('\0')))
      || (row.connect_on_startup != null && typeof row.connect_on_startup !== 'boolean')
      || typeof row.phase !== 'string' || !Object.hasOwn(labels, row.phase)) throw new Error('PLC 待机行无效');
    return { ...(row as Row), connect_on_startup: (row.connect_on_startup as boolean | null | undefined) ?? null };
  });
  const evidence = object.binding_evidence;
  const bindingValidated = !!evidence && typeof evidence === 'object' && 'state' in evidence && evidence.state === 'validated';
  return { rows, bindingValidated, observation: object.observation as StandbyView['observation'] };
}

export function useDevelopPlcStandby(selected: readonly TestConfigChoice[], supported: boolean, available: boolean) {
  const key = JSON.stringify(selected.map(({ config_id, config_generation }) => ({
    config_id, ...(config_generation ? { config_generation } : {}),
  })));
  const [view, setView] = useState<StandbyView | null>(null);
  useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    if (!supported || !available) return () => { active = false; };
    if (selected.length > 16) {
      // The previous bounded selection is no longer current; retire its
      // standby sockets even though the larger selection cannot be observed.
      void invoke('develop.plc_standby', { selections: [] }).catch(() => {});
      return () => { active = false; };
    }
    // One request at a time. Cleanup invalidates late replies on selection,
    // logout, navigation, or capture gating changes.
    const refresh = async () => {
      try {
        const response = await invoke<unknown>('develop.plc_standby', { selections: JSON.parse(key) });
        const parsed = parseRows(response, selected);
        if (active) setView({ key, ...parsed, error: '' });
      } catch (error) {
        if (active) setView({ key, rows: [], observation: 'unavailable', bindingValidated: false, error: errorMessage(error) });
      } finally {
        if (active) timer = setTimeout(refresh, 1000);
      }
    };
    void refresh();
    return () => { active = false; if (timer !== undefined) clearTimeout(timer); };
    // `key` contains the complete ordered identity and generation selection.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, supported, available]);

  return supported && available && selected.length <= 16 && view?.key === key ? view : null;
}

export function orderedPlcBindings(selected: readonly TestConfigChoice[], view: StandbyView | null, startupOnly = false) {
  const byPlc = new Map<string, { config: TestConfigChoice & { plc_id: string }; name: string; startup: boolean | null; linked: boolean }>();
  let sharedPlc = false;
  if (view?.observation === 'current' && view.bindingValidated) {
    for (const [index, row] of view.rows.entries()) {
      if (!row.plc_id || !row.station || selected[index]?.config_id !== row.config_id
        || (startupOnly && row.connect_on_startup !== true)) continue;
      if (byPlc.has(row.plc_id)) { sharedPlc = true; continue; }
      byPlc.set(row.plc_id, { config: { ...selected[index], plc_id: row.plc_id }, name: row.station,
        startup: row.connect_on_startup, linked: row.phase === 'connected' });
    }
  }
  return { stations: [...byPlc.values()], sharedPlc };
}

/** Present passive link observations and workorders supplied by admitted runs. */
export function DevelopPlcStandby({ selected, supported, available, observation, activeStations = [] }: {
  selected: readonly TestConfigChoice[]; supported: boolean; available: boolean; observation?: StandbyView | null;
  activeStations?: readonly DevelopFactoryStation[];
}) {
  const local = useDevelopPlcStandby(selected, supported, available && observation === undefined);
  const current = observation === undefined ? local : observation;
  const standbyHint = !supported ? { text: '尚未提供待机状态', error: false }
    : selected.length > 16 ? { text: '最多同时核对 16 个配置', error: true }
    : current?.error ? { text: `PLC 待机核对失败：${current.error}`, error: true }
    : current?.observation === 'unavailable' ? { text: 'PLC 待机重试中', error: false }
    : supported && !available && activeStations.length === 0 && selected.length > 0 ? { text: 'PLC 状态待核对', error: false }
    : null;
  return <div className="develop-plc-standby" aria-label="工位待机状态">
    {standbyHint && <span className={`develop-plc-standby-badge${standbyHint.error ? ' error' : ''}`}
      role={standbyHint.error ? 'alert' : 'status'} title={standbyHint.text}>{standbyHint.text}</span>}
    <div className="develop-plc-stations">{selected.slice(0, 16).map((config, index) => {
      const row = current?.rows[index];
      const active = activeStations.find(item => item.configId === config.config_id
        && (config.config_generation === undefined || item.configGeneration === config.config_generation));
      const phase = row && current?.observation === 'current' ? row.phase : 'unchecked';
      const activeState = active && activeLabels[active.phase];
      const station = row?.station ?? (active ? `PLC ${active.plcId}` : row?.plc_id ? `PLC ${row.plc_id}`
        : phase === 'unbound' ? '未绑定 PLC' : 'PLC 待核对');
      return <article className="develop-plc-station" key={config.config_id} aria-label={`${config.config_name || config.config_id} 工位`}>
        <div className="develop-plc-station-header"><strong>{config.config_name || `配置 ${config.config_id}`}</strong>
          <span role="status">{active ? activeState ?? '检测连接待核对' : labels[phase]}</span></div>
        <p>{station}</p>
        <div className="develop-plc-workorder"><span>条码 SN <strong>{workorderValue(active?.workorder?.sn)}</strong></span>
          <span>产品型号 <strong>{workorderValue(active?.workorder?.model)}</strong></span>
          <span>扭矩 <strong>{formatTorque(active?.workorder)}</strong></span></div>
      </article>;
    })}</div>
  </div>;
}

function workorderValue(value: string | null | undefined): string {
  return value === '' ? '—' : value ?? '未读取';
}

function formatTorque(workorder: DevelopFactoryStation['workorder'] | undefined): string {
  if (!workorder || workorder.torque === null || workorder.torque === undefined) return '未读取';
  const suffix = workorder.torqueSource === 'rule_writeback'
    ? '（规则回写）'
    : workorder.torqueStatus === 'unmatched'
      ? '（未匹配）'
      : '';
  return `${workorder.torque.toFixed(2)} N·m${suffix}`;
}
