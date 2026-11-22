import { useCallback, useEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { invokeFactory } from './backend';
import type { TestConfigChoice } from './TestConfigSelector';

export const factoryPhaseLabels = {
  idle: '未监听', connecting: '正在连接', waiting_low: '等待启动位复位', ready: '等待启动信号',
  starting: '正在启动测试', recording: '正在录音', reviewing: '正在分析', publishing: '正在回写结果',
  disarming: '正在停止监听', fault: '监听故障',
} as const;

export const idleStationLabels = {
  connected: '待机已连接', connecting: '正在连接', disconnecting: '正在断开', disconnected: '未连接',
  factory: '连接交接中', unbound: '配置未绑定 PLC', config_missing: '配置已缺失', station_missing: '绑定工位已缺失',
  invalid: '绑定或工位设置无效', unchecked: '待核对',
} as const;

type IdleStation = {
  config_id: string; plc_id: string | null; station: string | null; phase: keyof typeof idleStationLabels;
};
type IdleStationView = { check_revision: number; rows: IdleStation[] };

type FactoryPhase = keyof typeof factoryPhaseLabels;
export type FactoryResult = { outcome: 'ok' | 'ng' | 'error'; audio_data_id: string | null; error_code: string };
type FactoryStation = {
  plc_id: string; config_id: string; station: string; phase: Exclude<FactoryPhase, 'idle'>;
  detail: string | null; last_result: FactoryResult | null;
};
type FactoryStatus = {
  phase: FactoryPhase;
  arm_id: string | null;
  config_id: string | null;
  plc_id: string | null;
  station: string | null;
  job_id: string | null;
  workorder: { sn: string; model: string } | null;
  detail: string | null;
  can_disarm: boolean;
  can_start_manual?: boolean;
  plc_active?: boolean;
  last_result: FactoryResult | null;
  config_ids?: string[];
  stations?: FactoryStation[];
  idle_selection?: IdleStationView;
};

type Command = 'arm' | 'disarm';
export type ConfigGenerations = Record<string, string | null>;
type Request = { command: 'arm'; configs: string[]; configGenerations?: ConfigGenerations }
  | { command: 'disarm'; armId: string };
export type FactoryCaptureJob = { jobId: string; configId: string };
type View = {
  snapshot: FactoryStatus | null;
  freshness: 'checking' | 'confirmed' | 'unknown';
  command: Command | null;
  statusError: string;
  commandError: string;
  idleCheckRevision: number | null;
};

const empty: View = { snapshot: null, freshness: 'checking', command: null, statusError: '', commandError: '', idleCheckRevision: null };
const isIdentity = (value: unknown): value is string => typeof value === 'string' && /^[a-zA-Z0-9_-]{1,128}$/.test(value);
const isText = (value: unknown): value is string => typeof value === 'string' && value.length <= 4096 && !value.includes('\0');

export function isFactoryConfigId(value: unknown): value is string {
  return typeof value === 'string' && /^[1-9]\d{0,18}$/.test(value) && BigInt(value) <= 9_223_372_036_854_775_807n;
}

export function isFactoryRunActive(snapshot: FactoryStatus | null | undefined) {
  return snapshot ? snapshot.plc_active ?? ['starting', 'recording', 'reviewing', 'publishing'].includes(snapshot.phase) : false;
}

export function validFactorySelection(value: unknown): value is string[] {
  return Array.isArray(value) && value.length > 0 && value.length <= 100
    && value.every(isFactoryConfigId) && new Set(value).size === value.length;
}

function isFactoryPhase(value: unknown): value is FactoryPhase {
  return typeof value === 'string' && Object.hasOwn(factoryPhaseLabels, value);
}

function validResult(value: unknown): value is FactoryResult | null {
  if (value === null) return true;
  const result = dictionary(value);
  return !!result && (result.outcome === 'ok' || result.outcome === 'ng' || result.outcome === 'error')
    && (result.audio_data_id === null || isIdentity(result.audio_data_id)) && isText(result.error_code);
}

function orderedIdsMatch(left: readonly string[], right: readonly string[]) {
  return left.length === right.length && left.every((id, index) => id === right[index]);
}

function acceptsArm(snapshot: FactoryStatus, expected: string[]) {
  return snapshot.arm_id !== null && (snapshot.config_ids ? orderedIdsMatch(snapshot.config_ids, expected)
    : expected.length === 1 && snapshot.config_id === expected[0]);
}

function idleStationView(value: unknown): IdleStationView | undefined {
  const input = dictionary(value);
  if (!input || typeof input.check_revision !== 'number' || !Number.isSafeInteger(input.check_revision)
    || input.check_revision < 0 || !Array.isArray(input.rows) || input.rows.length > 100) return undefined;
  const rows: IdleStation[] = [];
  const ids = new Set<string>();
  for (const raw of input.rows) {
    const row = dictionary(raw);
    if (!row || !isFactoryConfigId(row.config_id) || ids.has(row.config_id)
      || (row.plc_id !== null && !isFactoryConfigId(row.plc_id))
      || (row.station !== null && !isText(row.station))
      || typeof row.phase !== 'string' || !Object.hasOwn(idleStationLabels, row.phase)) return undefined;
    ids.add(row.config_id);
    rows.push({ config_id: row.config_id, plc_id: row.plc_id, station: row.station, phase: row.phase as IdleStation['phase'] });
  }
  return { check_revision: input.check_revision, rows };
}

function parseStatus(raw: unknown): FactoryStatus | null {
  const value = dictionary(raw);
  if (!value) return null;
  const { phase, arm_id, config_id, plc_id, station, job_id, detail, can_disarm, can_start_manual, plc_active } = value;
  if (!isFactoryPhase(phase) || !(arm_id === null || isIdentity(arm_id))
    || !(config_id === null || isFactoryConfigId(config_id)) || !(plc_id === null || isFactoryConfigId(plc_id))
    || !(station === null || isText(station)) || !(job_id === null || isIdentity(job_id)) || !(detail === null || isText(detail))
    || typeof can_disarm !== 'boolean' || (can_disarm && arm_id === null) || (phase === 'idle' && arm_id !== null)
    || (job_id !== null && config_id === null)
    || (can_start_manual !== undefined && typeof can_start_manual !== 'boolean')
    || (plc_active !== undefined && typeof plc_active !== 'boolean')
    || (plc_active === true && (arm_id === null || can_start_manual === true))
    || (phase === 'disarming' && can_start_manual === true)) return null;
  const workorder = dictionary(value.workorder);
  if (value.workorder !== null && (!workorder || !isText(workorder.sn) || !isText(workorder.model))) return null;
  if (!validResult(value.last_result)) return null;
  const snapshot = { ...value as FactoryStatus, idle_selection: phase === 'idle' ? idleStationView(value.idle_selection) : undefined };
  if (!Object.hasOwn(value, 'config_ids') && !Object.hasOwn(value, 'stations')) return snapshot;
  const { config_ids, stations } = value;
  if (!Array.isArray(stations) || !Array.isArray(config_ids) || stations.length > config_ids.length) return null;
  if (phase === 'idle') return config_ids.length === 0 && config_id === null && plc_id === null && station === null
    && job_id === null && value.workorder === null ? snapshot : null;
  if (!arm_id || !validFactorySelection(config_ids) || stations.length === 0) return null;

  const configured = new Map(config_ids.map((id, index) => [id, index]));
  const activeStations: FactoryStation[] = [];
  const plcs = new Set<string>();
  let previousIndex = -1;
  for (const item of stations) {
    const current = dictionary(item);
    if (!current || !isFactoryConfigId(current.config_id)
      || !isFactoryConfigId(current.plc_id) || plcs.has(current.plc_id) || !isText(current.station)
      || !isFactoryPhase(current.phase) || current.phase === 'idle' || !(current.detail === null || isText(current.detail))
      || !validResult(current.last_result)) return null;
    const index = configured.get(current.config_id);
    if (index === undefined || index <= previousIndex) return null;
    previousIndex = index;
    activeStations.push({ config_id: current.config_id, plc_id: current.plc_id, station: current.station,
      phase: current.phase, detail: current.detail, last_result: current.last_result });
    plcs.add(current.plc_id);
  }
  const highlighted = activeStations.find(active => active.config_id === config_id);
  if (!highlighted || highlighted.plc_id !== plc_id || highlighted.station !== station) return null;
  return { ...snapshot, config_ids, stations: activeStations };
}

function scopedStatus(raw: unknown, previous: FactoryStatus | null) {
  const snapshot = parseStatus(raw);
  if (!snapshot || (previous?.config_ids && !snapshot.config_ids)) return null;
  if (previous?.arm_id && previous.arm_id === snapshot.arm_id && previous.config_ids && snapshot.config_ids
    && !orderedIdsMatch(previous.config_ids, snapshot.config_ids)) return null;
  return snapshot;
}

export function useFactory(session: object | null, enabled: boolean) {
  const [view, setView] = useState<View>(empty);
  const current = useRef(view);
  const epoch = useRef(0);
  const active = useRef(false);
  const operation = useRef(0);
  const queryBusy = useRef(false);
  const pendingArm = useRef<string[] | null>(null);
  const idleSelection = useRef<{ ids: string[]; generations: ConfigGenerations; revision: number; key: string } | null>(null);
  const nextIdleRevision = useRef(0);

  const update = useCallback((patch: Partial<View>) => {
    const next = { ...current.current, ...patch };
    current.current = next;
    setView(next);
  }, []);

  useEffect(() => {
    epoch.current += 1;
    active.current = session !== null;
    queryBusy.current = false;
    pendingArm.current = null;
    idleSelection.current = null;
    update(empty);
    return () => { epoch.current += 1; active.current = false; };
  }, [session, update]);

  const refresh = useCallback(async () => {
    if (!enabled || !active.current || queryBusy.current || current.current.command !== null) return;
    const startedEpoch = epoch.current;
    const startedOperation = operation.current;
    queryBusy.current = true;
    const selected = idleSelection.current;
    const reply = await invokeFactory('factory.status', selected ? {
      config_ids: selected.ids, config_generations: selected.generations, check_revision: selected.revision,
    } : undefined);
    if (!active.current || epoch.current !== startedEpoch) return;
    queryBusy.current = false;
    if (operation.current !== startedOperation) return;
    const snapshot = reply.ok ? scopedStatus(reply.value, current.current.snapshot) : null;
    const requested = pendingArm.current;
    if (!snapshot || (requested && requested.length > 1 && snapshot.phase !== 'idle' && !snapshot.config_ids)) {
      update({ freshness: 'unknown', statusError: reply.ok ? '后端返回的 PLC 状态无效。' : reply.error.message });
      return;
    }
    pendingArm.current = null;
    const differentArm = requested && snapshot.arm_id !== null && !acceptsArm(snapshot, requested);
    update({ snapshot, freshness: 'confirmed', statusError: '',
      ...(differentArm && { commandError: 'PLC 实际监听的配置与提交范围不一致。' }) });
  }, [enabled, update]);

  const setIdleSelection = useCallback((choices: readonly TestConfigChoice[]) => {
    const ids = choices.map(choice => choice.config_id);
    const generations = Object.fromEntries(choices.map(choice => [choice.config_id, choice.config_generation ?? null]));
    const key = JSON.stringify([ids, generations]);
    if (idleSelection.current?.key === key) return;
    if (!validFactorySelection(ids)) {
      if (idleSelection.current) {
        idleSelection.current = null;
        update({ idleCheckRevision: null });
      }
      return;
    }
    const revision = ++nextIdleRevision.current;
    idleSelection.current = { ids, generations, revision, key };
    update({ idleCheckRevision: revision });
    void refresh();
  }, [refresh, update]);

  const recheckIdleSelection = useCallback(() => {
    const selected = idleSelection.current;
    if (!selected) return;
    const revision = ++nextIdleRevision.current;
    idleSelection.current = { ...selected, revision };
    update({ idleCheckRevision: revision });
    void refresh();
  }, [refresh, update]);

  const confirmed = enabled && view.freshness === 'confirmed';
  const idle = confirmed && view.snapshot?.phase === 'idle';
  useEffect(() => {
    if (!session || !enabled) return;
    void refresh();
    const timer = window.setInterval(() => void refresh(), idle ? 1000 : 350);
    return () => window.clearInterval(timer);
  }, [session, enabled, idle, refresh]);

  async function change(request: Request) {
    const { command } = request;
    const previous = current.current;
    if (!enabled || !active.current || previous.freshness !== 'confirmed' || previous.command !== null) return;
    if (command === 'arm' && (previous.snapshot?.phase !== 'idle' || !validFactorySelection(request.configs)
      || (request.configs.length > 1 && !previous.snapshot.config_ids))) return;
    if (command === 'disarm' && (previous.snapshot?.arm_id !== request.armId || !previous.snapshot.can_disarm)) return;
    const startedEpoch = epoch.current;
    operation.current += 1;
    if (command === 'arm') pendingArm.current = request.configs;
    update({ command, commandError: '', statusError: '' });
    const reply = command === 'arm' ? await invokeFactory('factory.arm', {
      ...(request.configs.length === 1 ? { config_id: request.configs[0] } : { config_ids: request.configs }),
      ...(request.configGenerations === undefined ? {} : { config_generations: request.configGenerations }),
    })
      : await invokeFactory('factory.disarm', { arm_id: request.armId });
    if (!active.current || epoch.current !== startedEpoch) return;
    if (!reply.ok && !reply.error.requestMayHaveBeenSent) {
      pendingArm.current = null;
      update({ command: null, commandError: reply.error.message });
      void refresh();
      return;
    }
    const snapshot = reply.ok ? scopedStatus(reply.value, previous.snapshot) : null;
    if (snapshot && (command === 'arm' ? acceptsArm(snapshot, request.configs)
      : snapshot.phase === 'idle' || snapshot.arm_id === request.armId)) {
      pendingArm.current = null;
      update({ snapshot, freshness: 'confirmed', command: null });
    } else {
      update({ freshness: 'unknown', command: null, statusError: reply.ok ? 'PLC 监听回执无法核对。' : reply.error.message });
      void refresh();
    }
  }

  const { snapshot, command } = view;
  const locked = command !== null || Boolean(snapshot?.arm_id) || (enabled && !idle);
  const label = command === 'arm' ? '正在启动监听' : command === 'disarm' ? '正在停止监听'
    : confirmed && snapshot ? factoryPhaseLabels[snapshot.phase]
      : view.freshness === 'checking' ? '正在核对状态' : '状态待核对';
  const job: FactoryCaptureJob | null = snapshot?.job_id && snapshot.config_id
    ? { jobId: snapshot.job_id, configId: snapshot.config_id } : null;
  function permitsManualStart(configId: string | undefined) {
    const latest = current.current;
    if (latest.command !== null) return false;
    if (!enabled) return !latest.snapshot?.arm_id;
    const state = latest.snapshot;
    if (!active.current || latest.freshness !== 'confirmed' || !state) return false;
    if (!state.arm_id) return state.phase === 'idle';
    return state.can_start_manual === true && state.plc_active === false
      && isFactoryConfigId(configId) && state.config_ids?.[0] === configId;
  }
  function scanArmId(configIds: readonly string[]) {
    // The first selected ID verifies local admission. Rust may route this
    // scan to any enabled configuration in the confirmed selection order.
    if (!permitsManualStart(configIds[0])) return undefined;
    const state = current.current.snapshot;
    if (!state?.arm_id) return null;
    return state.config_ids && orderedIdsMatch(state.config_ids, configIds) ? state.arm_id : undefined;
  }
  return {
    available: enabled, snapshot, confirmed, label, job, locked,
    idleStations: idle && snapshot?.idle_selection?.check_revision === view.idleCheckRevision ? snapshot?.idle_selection?.rows : undefined,
    setIdleSelection, recheckIdleSelection,
    canArm: enabled && idle && command === null,
    canDisarm: enabled && confirmed && Boolean(snapshot?.can_disarm) && command === null,
    statusError: view.statusError, commandError: view.commandError,
    arm: (ids: string | readonly string[], configGenerations?: ConfigGenerations) =>
      change({ command: 'arm', configs: typeof ids === 'string' ? [ids] : [...ids], configGenerations }),
    disarm: () => { if (snapshot?.arm_id) void change({ command: 'disarm', armId: snapshot.arm_id }); },
    permitsManualStart,
    scanArmId,
    refresh,
  };
}

export type FactoryController = ReturnType<typeof useFactory>;
