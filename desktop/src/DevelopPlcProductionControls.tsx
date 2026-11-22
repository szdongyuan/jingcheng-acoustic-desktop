import { DevelopFactoryStatus, type DevelopFactory } from './developFactory';
import { orderedPlcBindings, useDevelopPlcStandby, type StandbyView } from './DevelopPlcStandby';
import type { TestConfigChoice } from './TestConfigSelector';

const maxProductionStations = 6;

export function DevelopPlcProductionControls({ factory, configs, canConnect, canDisconnect, observation }: {
  factory: DevelopFactory; configs: readonly TestConfigChoice[]; canConnect: boolean; canDisconnect: boolean; observation?: StandbyView | null;
}) {
  const { view, arm, disarm, refresh } = factory;
  const connected = view.snapshot?.armId != null;
  const mayCheck = canConnect && view.confirmed && !view.command && !connected;
  const local = useDevelopPlcStandby(configs, true, mayCheck && observation === undefined);
  const standby = observation === undefined ? local : observation;
  const verified = standby?.observation === 'current' && standby.bindingValidated;
  const { stations, sharedPlc } = orderedPlcBindings(configs, standby);
  const canStart = mayCheck && verified && stations.length > 0 && stations.length <= maxProductionStations;

  return <div className="develop-plc-production" aria-label="PLC 检测连接">
    <div className="control-buttons">
      {connected
        ? <button type="button" className="secondary compact" disabled={!canDisconnect || !view.confirmed || view.command || !view.snapshot?.canDisarm}
          onClick={disarm}>断开检测连接</button>
        : <button type="button" className="primary compact" disabled={!canStart}
          onClick={() => arm(stations.map(station => station.config))}>连接所选工位</button>}
      {!view.confirmed && !view.command && view.statusError && <button type="button" className="secondary compact"
        disabled={!canConnect && !canDisconnect} onClick={() => void refresh()}>核对 PLC 状态</button>}
    </div>
    <DevelopFactoryStatus factory={factory} configs={configs} />
    {connected && view.confirmed && !view.snapshot?.canDisarm && !view.command &&
      <p className="disabled-hint">录音、分析或结果回传结束后可断开本组工位。</p>}
    {!connected && configs.length === 0 && <p className="disabled-hint">请在配置管理中启用检测配置。</p>}
    {!connected && standby?.error && <p role="alert" className="statistics-error">{standby.error}</p>}
    {!connected && standby?.observation === 'unavailable' && !standby.error &&
      <p role="status">工位绑定暂未核实。</p>}
    {!connected && verified && configs.length > 0 && stations.length === 0 &&
      <p className="disabled-hint">当前检测配置没有可连接的 PLC 工位。</p>}
    {!connected && configs.length > 16 && <p className="disabled-hint">请减少启用的检测配置，再核对 PLC 工位。</p>}
    {!connected && stations.length > maxProductionStations && <p className="disabled-hint">每组最多连接 6 个检测工位。</p>}
    {!connected && stations.length > 0 && <>
      <p className="disabled-hint">本组工位同时连接和断开。检测连接收到 PLC 启动信号后，会录音、分析并回传结果。</p>
      <ul aria-label="本组 PLC 工位">{stations.map(({ config, name, startup, linked }) =>
        <li key={config.plc_id}>{name} · {config.config_name} · {linked ? '待机已连接' : '待机未连接'}
          {startup === true && ' · 开机待机'}</li>)}</ul>
      {sharedPlc && <p className="disabled-hint">同一个 PLC 使用启用顺序中的第一项配置。</p>}
    </>}
  </div>;
}
