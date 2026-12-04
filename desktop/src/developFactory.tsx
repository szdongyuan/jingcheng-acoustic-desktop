import { useCallback, useEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { errorMessage, invoke } from './backend';
import { isConfigGeneration, type TestConfigChoice } from './TestConfigSelector';
import { isFactoryConfigId } from './useFactory';
import { parseLiveMonitor, type LiveMonitorTelemetry } from './DevelopManualRecorder';

const labels = {
  idle: '未连接', preparing: '连接中', armed: '已连接',
  disarming: '正在断开', faulted: '连接异常',
} as const;
type Phase = keyof typeof labels;
type Workorder = {
  sn: string | null;
  model: string | null;
  torque: number | null;
  torqueSource: string | null;
  torqueStatus: string | null;
};
export type DevelopFactoryStation = {
  configId: string; configGeneration: string | null; plcId: string; phase: string;
  captureId: string | null; runId: string | null; runPhase: string | null; detail: string | null; workorder: Workorder | null;
};
type PendingReceipt = { plcId: string; route: string; kind: string; runId: string };
type Snapshot = {
  phase: Phase; armId: string | null; canDisarm: boolean; canLocalCapture: boolean; detail: string | null;
  stations: DevelopFactoryStation[]; liveMonitor: LiveMonitorTelemetry | null; pendingReceipts: PendingReceipt[];
};
type Request = { method: 'develop.factory_arm'; params: { selections: Selection[]; startup_only?: true } }
  | { method: 'develop.factory_disarm'; params: { arm_id: string } }
  | { method: 'develop.factory_reconcile_pending'; params: { expected_routes: readonly string[] } };
type Selection = Pick<TestConfigChoice, 'config_id' | 'config_generation'> & { plc_id?: string };
type FactoryConfig = TestConfigChoice & { plc_id?: string };
type View = { snapshot: Snapshot | null; command: boolean; confirmed: boolean; statusError: string; commandError: string };
type Session = { owner: object; view: View; revision: number; query: boolean; selections: Selection[] | null };
const empty: View = { snapshot: null, command: false, confirmed: false, statusError: '', commandError: '' };
const stationLimit = 6;

function isId(value: unknown): value is string {
  return typeof value === 'string' && /^[a-zA-Z0-9_-]{1,128}$/.test(value);
}

function optionalText(value: unknown): string | null {
  return typeof value === 'string' && !value.includes('\0') ? value : null;
}

function parsePendingReceipts(value: unknown): PendingReceipt[] | null {
  if (value === undefined) return [];
  if (!Array.isArray(value)) return null;
  const receipts: PendingReceipt[] = [];
  const seen = new Set<string>();
  for (const raw of value) {
    const row = dictionary(raw);
    const route = optionalText(row?.route);
    if (!row || !isFactoryConfigId(row.plc_id) || !route || seen.has(route)
      || (row.kind !== 'reset' && row.kind !== 'result_commit') || !isId(row.run_id)) return null;
    seen.add(route);
    receipts.push({ plcId: row.plc_id, route, kind: row.kind, runId: row.run_id });
  }
  return receipts;
}

function parseStatus(value: unknown): Snapshot | null {
  const status = dictionary(value);
  if (!status || typeof status.phase !== 'string' || !Object.hasOwn(labels, status.phase)
    || !(status.arm_id === null || isId(status.arm_id)) || typeof status.can_disarm !== 'boolean'
    || (status.can_local_capture !== undefined && typeof status.can_local_capture !== 'boolean')
    || (status.arm_id === null && status.can_disarm) || (status.detail != null && typeof status.detail !== 'string')
    || !Array.isArray(status.stations) || status.stations.length > stationLimit) return null;
  const phase = status.phase as Phase;
  if ((phase === 'idle' && (status.arm_id !== null || status.stations.length > 0))
    || (status.arm_id === null && phase !== 'idle' && phase !== 'faulted')) return null;
  const seen = new Set<string>();
  const stations: DevelopFactoryStation[] = [];
  for (const raw of status.stations) {
    const row = dictionary(raw);
    if (!row || !isFactoryConfigId(row.config_id) || seen.has(row.config_id) || typeof row.phase !== 'string' || !row.phase
      || !isFactoryConfigId(row.plc_id) || (row.config_generation != null && !isConfigGeneration(row.config_generation))
      || (row.capture_id != null && !isId(row.capture_id))
      || (row.run_id != null && !isId(row.run_id)) || (row.run_phase != null && typeof row.run_phase !== 'string')) return null;
    const order = dictionary(row.workorder);
    if (row.workorder != null && (!row.run_id || !order
      || (order.sn !== null && optionalText(order.sn) === null)
      || (order.model !== null && optionalText(order.model) === null)
      || (order.torque !== undefined && order.torque !== null && (typeof order.torque !== 'number' || !Number.isFinite(order.torque)))
      || (order.torque_source !== undefined && order.torque_source !== null && optionalText(order.torque_source) === null)
      || (order.torque_status !== undefined && order.torque_status !== null && optionalText(order.torque_status) === null))) return null;
    seen.add(row.config_id);
    stations.push({ configId: row.config_id, configGeneration: typeof row.config_generation === 'string' ? row.config_generation : null,
      plcId: row.plc_id, phase: row.phase,
      captureId: (row.capture_id as string | null | undefined) ?? null,
      runId: (row.run_id as string | null | undefined) ?? null,
      runPhase: optionalText(row.run_phase), detail: optionalText(row.detail),
      workorder: order ? {
        sn: optionalText(order.sn),
        model: optionalText(order.model),
        torque: typeof order.torque === 'number' && Number.isFinite(order.torque) ? order.torque : null,
        torqueSource: optionalText(order.torque_source),
        torqueStatus: optionalText(order.torque_status),
      } : null });
  }
  const pendingReceipts = parsePendingReceipts(status.pending_receipts);
  if (!pendingReceipts) return null;
  const canLocalCapture = status.can_local_capture === true && phase === 'armed'
    && stations.length > 0 && stations.every(station => station.phase === 'ready');
  return {
    phase, armId: status.arm_id, canDisarm: status.can_disarm, canLocalCapture,
    detail: optionalText(status.detail), stations, liveMonitor: parseLiveMonitor(status.live_monitor), pendingReceipts,
  };
}

function selectionPayload(configs: readonly FactoryConfig[]): Selection[] | null {
  if (configs.length < 1 || configs.length > stationLimit) return null;
  const seen = new Set<string>();
  const selections: Selection[] = [];
  for (const { config_id, config_generation, plc_id } of configs) {
    if (!isFactoryConfigId(config_id) || seen.has(config_id)
      || (config_generation !== undefined && !isConfigGeneration(config_generation))
      || (plc_id !== undefined && !isFactoryConfigId(plc_id))) return null;
    seen.add(config_id);
    selections.push({ config_id, ...(config_generation === undefined ? {} : { config_generation }), ...(plc_id === undefined ? {} : { plc_id }) });
  }
  return selections;
}

function matchesSelection(snapshot: Snapshot, expected: readonly Selection[] | null): boolean {
  if (!expected || !snapshot.armId) return true;
  if (snapshot.phase === 'armed' && snapshot.stations.length !== expected.length) return false;
  return snapshot.stations.every(station => expected.some(selection => selection.config_id === station.configId
    && (selection.config_generation === undefined || selection.config_generation === station.configGeneration)
    && (selection.plc_id === undefined || selection.plc_id === station.plcId)));
}

function free(snapshot: Snapshot | null): boolean {
  return !!snapshot && snapshot.armId === null && (snapshot.phase === 'idle' || snapshot.phase === 'faulted');
}

function factoryLabel({ phase, stations }: Snapshot) {
  if (phase !== 'armed') return labels[phase];
  if (stations.some(station => station.phase === 'faulted' || station.phase === 'stopped')) return labels.faulted;
  if (stations.some(station => station.phase === 'preparing' || station.phase === 'handoff' || station.phase === 'connecting')) {
    return labels.preparing;
  }
  return labels.armed;
}

export function useDevelopFactory(owner: object | null, enabled: boolean) {
  const session = useRef<Session | null>(null);
  const [rendered, setRendered] = useState<{ owner: object; view: View } | null>(null);
  const view = enabled && rendered?.owner === owner ? rendered?.view ?? empty : empty;
  const publish = useCallback((scope: Session, next: View) => {
    if (session.current !== scope) return;
    scope.view = next;
    setRendered({ owner: scope.owner, view: next });
  }, []);

  const refresh = useCallback(async () => {
    const scope = session.current;
    if (!scope || scope.query || scope.view.command) return;
    scope.query = true;
    const revision = scope.revision;
    try {
      const snapshot = parseStatus(await invoke('develop.factory_status'));
      if (session.current !== scope || revision !== scope.revision) return;
      if (!snapshot || !matchesSelection(snapshot, scope.selections)) throw new Error('工厂状态回执与选中的配置不一致。');
      if (free(snapshot)) scope.selections = null;
      publish(scope, { ...scope.view, snapshot, confirmed: true, statusError: '' });
    } catch (error) {
      if (revision === scope.revision) publish(scope, { ...scope.view, confirmed: false, statusError: errorMessage(error) });
    } finally {
      scope.query = false;
    }
  }, [publish]);

  useEffect(() => {
    if (!owner || !enabled) return;
    const scope: Session = { owner, view: empty, revision: 0, query: false, selections: null };
    session.current = scope;
    publish(scope, empty);
    void refresh();
    const timer = window.setInterval(() => void refresh(), 500);
    return () => { session.current = null; window.clearInterval(timer); };
  }, [owner, enabled, publish, refresh]);

  const issue = useCallback(async (scope: Session, request: Request) => {
    scope.revision += 1;
    publish(scope, { ...scope.view, command: true, commandError: '' });
    try {
      const snapshot = parseStatus(await invoke(request.method, request.params));
      if (session.current !== scope) return;
      const validArm = snapshot && snapshot.phase !== 'idle' && matchesSelection(snapshot, scope.selections);
      const validDisarm = request.method === 'develop.factory_disarm' && snapshot
        && (free(snapshot) || snapshot.armId === request.params.arm_id);
      const validReconciliation = request.method === 'develop.factory_reconcile_pending' && snapshot?.phase === 'idle'
        && snapshot.pendingReceipts.length === 0;
      if (!snapshot || !(request.method === 'develop.factory_arm' ? validArm : validDisarm || validReconciliation)) {
        throw new Error('工厂指令回执与提交的任务不一致。');
      }
      if (free(snapshot)) scope.selections = null;
      publish(scope, { snapshot, confirmed: true, command: false, commandError: '', statusError: '' });
    } catch (error) {
      publish(scope, { ...scope.view, confirmed: false, command: false, commandError: errorMessage(error) });
      if (session.current === scope) void refresh();
    }
  }, [publish, refresh]);

  const requestArm = useCallback((configs: readonly FactoryConfig[], startupOnly: boolean) => {
    const scope = session.current;
    const selections = selectionPayload(configs);
    if (!scope || !selections || !scope.view.confirmed || scope.view.command || !free(scope.view.snapshot)
      || (startupOnly && selections.some(selection => selection.plc_id === undefined))) return false;
    scope.selections = selections;
    void issue(scope, { method: 'develop.factory_arm', params: startupOnly ? { selections, startup_only: true } : { selections } });
    return true;
  }, [issue]);
  const arm = useCallback((configs: readonly FactoryConfig[]) => requestArm(configs, false), [requestArm]);
  const armStartup = useCallback((configs: readonly (TestConfigChoice & { plc_id: string })[]) => requestArm(configs, true), [requestArm]);

  const disarm = useCallback(() => {
    const scope = session.current;
    const snapshot = scope?.view.snapshot;
    if (!scope || !scope.view.confirmed || scope.view.command || !snapshot?.armId || !snapshot.canDisarm) return;
    void issue(scope, { method: 'develop.factory_disarm', params: { arm_id: snapshot.armId } });
  }, [issue]);

  const reconcilePending = useCallback((expectedRoutes: readonly string[]) => {
    const scope = session.current;
    const snapshot = scope?.view.snapshot;
    if (!scope || scope.view.command || !scope.view.confirmed || !snapshot || snapshot.armId
      || !snapshot.pendingReceipts.length || !expectedRoutes.length) return;
    // Use the routes the operator actually saw; the backend rejects a changed set.
    void issue(scope, { method: 'develop.factory_reconcile_pending', params: { expected_routes: expectedRoutes } });
  }, [issue]);

  const locked = enabled && (!view.confirmed || view.command || !free(view.snapshot));
  const permitsLocalCapture = enabled && view.confirmed && !view.command && view.snapshot?.canLocalCapture === true;
  const label = view.command ? '处理中' : view.confirmed && view.snapshot ? factoryLabel(view.snapshot) : '状态待核对';
  return { view, label, locked, permitsLocalCapture, refresh, arm, armStartup, disarm, reconcilePending };
}

export type DevelopFactory = ReturnType<typeof useDevelopFactory>;

const stationPhases: Record<string, string> = {
  preparing: '正在准备', handoff: '正在交接连接', connecting: '正在连接', waiting_low: '等待启动位复位',
  waiting_for_low: '等待启动位复位', ready: '等待启动信号', pending: '正在处理触发', faulted: '工位故障', stopped: '已停止',
};
const runPhases: Record<string, string> = {
  preparing: '准备录音', capturing: '录音中', saving: '正在保存录音', saved: '录音已保存',
  queued: '等待分析', running: '正在分析', succeeded: '分析已保存', no_result: '未形成判定',
  canceled: '已取消', failed: '未完成', commit_pending: '结果待核对',
  analyzing: '正在分析', sending_result: '正在回传结果', confirmed: '结果已确认', faulted: '结果待核对',
};

export function isWaitingForPlcFinish(stations: readonly DevelopFactoryStation[]) {
  return stations.some(station => station.phase !== 'faulted' && station.detail === '等待 PLC 复位完成位');
}

export function DevelopFactoryStatus({ factory, configs, canDisconnect = false }: {
  factory: DevelopFactory; configs: readonly TestConfigChoice[]; canDisconnect?: boolean;
}) {
  const { view, label } = factory;
  const { snapshot } = view;
  const stations = view.confirmed ? snapshot?.stations ?? [] : [];
  const connected = snapshot?.armId != null;
  const canRecheck = !view.confirmed && !view.command && !!view.statusError;
  if (!connected && !view.command && !snapshot?.detail && !view.commandError && !view.statusError) return null;
  return <div className="factory-controls">
    <p role="status" aria-label="PLC 工厂状态">{label}</p>
    {view.confirmed && view.snapshot?.detail && <p className="disabled-hint">{view.snapshot.detail}</p>}
    {view.commandError && <p className="statistics-error" role="alert">{view.commandError}</p>}
    {view.statusError && <p className="statistics-error" role="status">{view.statusError}</p>}
    {canDisconnect && (connected || canRecheck) && <div className="factory-status-actions">
      {connected && <button type="button" className="secondary compact" data-testid="test-factory-disarm"
        disabled={!view.confirmed || view.command || !snapshot.canDisarm} onClick={factory.disarm}>断开连接</button>}
      {canRecheck && <button type="button" className="secondary compact" data-testid="test-factory-recheck"
        onClick={() => void factory.refresh()}>核对 PLC 状态</button>}
    </div>}
    {canDisconnect && connected && view.confirmed && !snapshot.canDisarm && !view.command && <p className="disabled-hint">
      {isWaitingForPlcFinish(stations) ? '等待 PLC 复位完成位，完成后可断开连接。' : '录音、分析或结果回传结束后可断开连接。'}
    </p>}
    {stations.length > 0 && <ul className="factory-stations" aria-label="PLC 工位状态">{stations.map(station =>
      <li key={station.configId}>
        <p><strong>{configs.find(config => config.config_id === station.configId)?.config_name || `配置 ID ${station.configId}`}</strong></p>
        <p>{stationPhases[station.phase] ?? station.phase}{station.detail ? ` · ${station.detail}` : ''}</p>
        {station.runId && <p>运行 {station.runId}{station.runPhase ? ` · ${runPhases[station.runPhase] ?? station.runPhase}` : ''}</p>}
      </li>)}</ul>}
  </div>;
}
