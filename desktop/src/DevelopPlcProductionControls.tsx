import { useEffect, useRef, useState } from 'react';
import { dictionary } from './analysisData';
import { errorMessage, invoke, invokePlcSettings, retryReadOnBackendBusy } from './backend';
import { DevelopFactoryStatus, type DevelopFactory } from './developFactory';
import { orderedPlcBindings, useDevelopPlcStandby, type StandbyView } from './DevelopPlcStandby';
import type { TestConfigChoice } from './TestConfigSelector';

const maxProductionStations = 6;

export function DevelopPlcProductionControls({ factory, configs, canConnect, canDisconnect, canReconcile = false, canSyncLimits = false, observation }: {
  factory: DevelopFactory; configs: readonly TestConfigChoice[]; canConnect: boolean; canDisconnect: boolean;
  canReconcile?: boolean; canSyncLimits?: boolean; observation?: StandbyView | null;
}) {
  const { view, arm, disarm, refresh } = factory;
  const connected = view.snapshot?.armId != null;
  const pendingReceipts = view.snapshot?.pendingReceipts ?? [];
  const showRecovery = !connected && !view.command && view.confirmed && pendingReceipts.length > 0;
  const mayCheck = canConnect && view.confirmed && !view.command && !connected;
  const local = useDevelopPlcStandby(configs, true, mayCheck && observation === undefined);
  const standby = observation === undefined ? local : observation;
  const verified = standby?.observation === 'current' && standby.bindingValidated;
  const { stations, sharedPlc } = orderedPlcBindings(configs, standby);
  const canStart = mayCheck && verified && stations.length > 0 && stations.length <= maxProductionStations;
  const [syncing, setSyncing] = useState(false);
  const [syncNotice, setSyncNotice] = useState('');
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);

  async function syncAllLimits() {
    if (syncing || connected || !canSyncLimits || stations.length === 0) return;
    setSyncing(true);
    setSyncNotice('正在下发 PLC 限值…');
    try {
      let okCount = 0;
      const issues: string[] = [];
      for (const station of stations) {
        const configId = String(station.config.config_id);
        const binding = await retryReadOnBackendBusy(
          () => invokePlcSettings('config.plc_status', { config_id: configId }), { isActive: () => mounted.current });
        if (!binding || !mounted.current) return;
        if (!binding.ok) {
          issues.push(`${station.config.config_name}：${binding.error.message}`);
          continue;
        }
        const revision = dictionary(binding.value)?.revision;
        if (typeof revision !== 'string' || !revision) {
          issues.push(`${station.config.config_name}：缺少配置版本`);
          continue;
        }
        const requestId = globalThis.crypto.randomUUID().replaceAll('-', '');
        const started = await invokePlcSettings('plc.sync_limits', { config_id: configId, revision, request_id: requestId });
        if (!started.ok) {
          issues.push(`${station.config.config_name}：${started.error.message}`);
          continue;
        }
        let settled: string | null = null;
        for (let attempt = 0; attempt < 25 && mounted.current; attempt += 1) {
          const poll = attempt === 0 ? started.value : await invoke('plc.limit_status', { config_id: configId, request_id: requestId });
          const job = dictionary(dictionary(poll)?.job);
          const phase = typeof job?.phase === 'string' ? job.phase : '';
          if (phase === 'published' || phase === 'no_offsets') {
            okCount += 1;
            settled = phase;
            break;
          }
          if (phase && phase !== 'queued' && phase !== 'writing') {
            issues.push(`${station.config.config_name}：${typeof job?.detail === 'string' ? job.detail : phase}`);
            settled = phase;
            break;
          }
          await new Promise(resolve => setTimeout(resolve, 250));
        }
        if (!settled && mounted.current) issues.push(`${station.config.config_name}：下发超时`);
      }
      if (!mounted.current) return;
      if (issues.length === 0) setSyncNotice(`限值已下发（${okCount} 个工位）。`);
      else if (okCount > 0) setSyncNotice(`部分工位限值下发完成（${okCount}/${stations.length}）：${issues.join('；')}`);
      else setSyncNotice(`限值下发未完成：${issues.join('；')}`);
    } catch (error) {
      if (mounted.current) setSyncNotice(`限值下发失败：${errorMessage(error)}`);
    } finally {
      if (mounted.current) setSyncing(false);
    }
  }

  return <div className="develop-plc-production" aria-label="PLC 检测连接">
    <div className="control-buttons">
      {connected
        ? <button type="button" className="secondary compact" disabled={!canDisconnect || !view.confirmed || view.command || !view.snapshot?.canDisarm}
          onClick={disarm}>断开检测连接</button>
        : <button type="button" className="primary compact" disabled={!canStart}
          title="本组工位同时连接和断开。检测连接收到 PLC 启动信号后，会录音、分析并回传结果。"
          onClick={() => arm(stations.map(station => station.config))}>连接所选工位</button>}
      {!connected && canSyncLimits && stations.length > 0 && <button type="button" className="secondary compact"
        disabled={!mayCheck || syncing} onClick={() => void syncAllLimits()}>{syncing ? '正在下发限值…' : '下发限值'}</button>}
      {!view.confirmed && !view.command && view.statusError && <button type="button" className="secondary compact"
        disabled={!canConnect && !canDisconnect} onClick={() => void refresh()}>核对 PLC 状态</button>}
    </div>
    {showRecovery && <section aria-label="待核对的 PLC 写入">
      <ul>{pendingReceipts.map(receipt => <li key={receipt.route}>PLC {receipt.plcId} ({receipt.route})</li>)}</ul>
      {canConnect && (canReconcile ? <>
        <p className="disabled-hint">请确认以上所有现场 PLC 已处于待机状态后重置；原待核对日志会自动归档备份。</p>
        <button type="button" className="secondary compact"
          onClick={() => factory.reconcilePending(pendingReceipts.map(receipt => receipt.route))}>
          确认现场正常并重置待核对状态</button>
      </> : <p className="disabled-hint">请联系工程师或管理员核对现场 PLC 并重置待核对状态。</p>)}
    </section>}
    {syncNotice && <p role="status" className="inline-pill-hint" title={syncNotice}>{syncNotice}</p>}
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
      <ul aria-label="本组 PLC 工位">{stations.map(({ config, name, startup, linked }) =>
        <li key={config.plc_id}>{name} · {config.config_name} · {linked ? '待机已连接' : '待机未连接'}
          {startup === true && ' · 开机待机'}</li>)}</ul>
      {sharedPlc && <p className="disabled-hint">同一个 PLC 使用启用顺序中的第一项配置。</p>}
    </>}
  </div>;
}
