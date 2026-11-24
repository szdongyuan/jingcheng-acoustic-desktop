import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { dictionary } from './analysisData';
import { invokePlcSettings, retryReadOnBackendBusy } from './backend';
import {
  draftFromPlc, isPlcId, isPlcRevision, newPlcDraft, parsePlcProfileStatus, plcLinkLabels, plcNumberFields, plcOffsetGroups,
  preparePlcDraft, readPlcLink, readPlcProfiles, type AddressKey, type PlcDraft, type PlcLink, type PlcProfileStatus, type PlcProfileSummary,
} from './plcSettingsData';
import { TorqueConfigDialog, TorqueRulesDialog } from './TorqueDialogs';

type ProfileDialog = { kind: 'create' } | { kind: 'edit' | 'delete'; profile: PlcProfileSummary };
type Dialog = ProfileDialog
  | { kind: 'torque_config'; profile: PlcProfileSummary }
  | { kind: 'torque_rules' };
type Check = 'stale' | 'uncertain';
type Catalog = { profiles: PlcProfileSummary[]; startupSupported: boolean | undefined };

export function PlcSettings({ supported, linksSupported = false, torqueSupported = false, permitted, blocked, readBlocked = blocked, onDialogChange, extraActions, productionControls, develop = false, dedicated = false }: {
  supported: boolean; linksSupported?: boolean; torqueSupported?: boolean; permitted: boolean; blocked: boolean; readBlocked?: boolean;
  onDialogChange?: (open: boolean) => void;
  extraActions?: ReactNode;
  productionControls?: ReactNode;
  develop?: boolean;
  dedicated?: boolean;
}) {
  const [catalog, setCatalog] = useState<Catalog | null>(null);
  const [selectedId, setSelectedId] = useState('');
  const [listError, setListError] = useState('');
  const [busy, setBusy] = useState(false);
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [notice, setNotice] = useState('');
  const listSequence = useRef(0);
  const canView = supported && permitted;
  const canRead = canView && !readBlocked;
  const canEdit = canView && !blocked;
  const profiles = catalog?.profiles;
  const selected = profiles?.find(row => row.plc_id === selectedId);
  const canRequest = useRef(false);
  const selectedScope = useRef('');
  useLayoutEffect(() => {
    selectedScope.current = selectedId;
    return () => { selectedScope.current = ''; };
  }, [selectedId]);
  const isSelected = useCallback((id: string) => canRequest.current && selectedScope.current === id, []);
  useLayoutEffect(() => {
    canRequest.current = canRead;
    return () => { canRequest.current = false; };
  }, [canRead]);

  const reload = useCallback(async (preferredId?: string) => {
    if (!canRequest.current) return null;
    const sequence = ++listSequence.current;
    setBusy(true);
    setListError('');
    const isActive = () => canRequest.current && listSequence.current === sequence;
    const reply = await retryReadOnBackendBusy(() => invokePlcSettings('plc.profiles'), { isActive });
    if (!reply || !isActive()) return null;
    setBusy(false);
    const value = reply.ok ? dictionary(reply.value) : null;
    const refreshed = readPlcProfiles(value);
    const startupSupported = value?.startup_supported;
    if (!refreshed || (startupSupported !== undefined && typeof startupSupported !== 'boolean')) {
      setListError(reply.ok ? '后端返回的 PLC 列表无效。' : reply.error.message || '无法读取 PLC 列表。');
      return null;
    }
    setCatalog({ profiles: refreshed, startupSupported });
    setSelectedId(previous => {
      const wanted = preferredId ?? previous;
      return refreshed.some(row => row.plc_id === wanted) ? wanted : refreshed[0]?.plc_id ?? '';
    });
    return refreshed;
  }, []);

  useEffect(() => {
    if (!canRead) { setBusy(false); return; }
    void reload();
    return () => { listSequence.current += 1; };
  }, [canRead, reload]);
  const dialogOpen = dialog !== null;
  useEffect(() => {
    if (!dialogOpen) return;
    onDialogChange?.(true);
    return () => onDialogChange?.(false);
  }, [dialogOpen, onDialogChange]);

  function open(next: Dialog) {
    if (!canEdit || !catalog || busy || dialog) return;
    setNotice('');
    setDialog(next);
  }

  const finish = useCallback((message: string, preferredId?: string) => {
    setDialog(null);
    setNotice(message);
    void reload(preferredId);
  }, [reload]);
  const close = useCallback((needsCheck: Check | null) => {
    setDialog(null);
    if (needsCheck === 'uncertain') {
      setNotice('PLC 操作结果待核对，请从最新工位列表核对。');
      void reload();
    }
  }, [reload]);

  const stationCount = !canRead ? '当前不可读取' : profiles ? `工位 ${profiles.length}` : listError ? '读取失败' : '读取中…';
  return <section className="panel legacy-card plc-settings">
    <div className="panel-heading">
      <h2>{dedicated ? 'PLC硬件' : 'PLC设置'}</h2>
      {dedicated && canView && <span className="audio-hardware-count">{stationCount}</span>}
    </div>
    {canView ? <>
      <label>PLC 工位<select value={selectedId} disabled={!canRead || busy || dialogOpen || !profiles?.length}
        onChange={event => { selectedScope.current = event.target.value; setSelectedId(event.target.value); setNotice(''); }}>
        {!profiles?.length && <option value="">{busy ? '正在读取工位…' : profiles ? '暂无已保存工位' : '尚未读取工位列表'}</option>}
        {profiles?.map(row => <option key={row.plc_id} value={row.plc_id}>{row.name || `PLC ${row.plc_id}`} · ID {row.plc_id}{row.ip && ` · ${row.ip}`}</option>)}
      </select></label>
      {dedicated && profiles && profiles.length > 0 && <div className="plc-station-table-wrap">
        <table className="plc-station-table" aria-label="已配置 PLC 工位">
          <thead><tr><th>ID</th><th>工位名称</th><th>PLC 地址</th></tr></thead>
          <tbody>{profiles.map(row => {
            const active = row.plc_id === selectedId;
            return <tr key={row.plc_id} className={active ? 'selected' : undefined} aria-selected={active}
              onClick={() => { if (!canRead || busy || dialogOpen) return; selectedScope.current = row.plc_id; setSelectedId(row.plc_id); setNotice(''); }}>
              <td>{row.plc_id}</td>
              <td>{row.name || `PLC ${row.plc_id}`}</td>
              <td>{row.ip || '—'}</td>
            </tr>;
          })}</tbody>
        </table>
      </div>}
      {linksSupported && selected && <PlcLinkControls key={selected.plc_id} plcId={selected.plc_id} isSelected={isSelected}
        enabled={canEdit && !busy && !dialogOpen && !listError} standbyOnly={develop} />}
      <div className="record-actions legacy-hardware-actions">
        <button type="button" className="secondary compact" disabled={!canEdit || !catalog || busy || dialogOpen || !!listError}
          onClick={() => open({ kind: 'create' })}>新增 PLC</button>
        <button type="button" className="secondary compact" disabled={!canEdit || busy || dialogOpen || !selected || !!listError}
          onClick={() => { if (selected) open({ kind: 'edit', profile: selected }); }}>编辑 PLC</button>
        <button type="button" className="secondary compact" disabled={!canEdit || busy || dialogOpen || !selected || !!listError}
          onClick={() => { if (selected) open({ kind: 'delete', profile: selected }); }}>删除 PLC</button>
        {torqueSupported && <>
          <button type="button" className="secondary compact" disabled={!canEdit || busy || dialogOpen || !selected || !!listError}
            onClick={() => { if (selected) open({ kind: 'torque_config', profile: selected }); }}>扭矩设置</button>
          <button type="button" className="secondary compact" disabled={!canEdit || busy || dialogOpen || !!listError}
            onClick={() => open({ kind: 'torque_rules' })}>扭矩规则</button>
        </>}
        <button type="button" className="secondary compact" disabled={!canRead || busy || dialogOpen} onClick={() => void reload()}>刷新 PLC 列表</button>
        {extraActions}
      </div>
      {canEdit && !busy && profiles && profiles.length === 0 && !listError && (
        <p className="disabled-hint">点击「新增 PLC」配置 IP/端口、机架/槽号、DB 号及读写地址偏移；工艺 PLC 参数请在「工艺 PLC」中配置。</p>
      )}
      {blocked && !dialogOpen && (canRead
        ? <p className="disabled-hint" role="status">当前生产检测已连接，PLC 工位列表为只读；断开检测连接且录音结束后可新增、编辑或删除 PLC 设置。</p>
        : <p className="disabled-hint">录音和已连接的生产检测结束后可编辑 PLC 设置。</p>)}
      {listError && <p className="statistics-error" role="alert">{listError}</p>}
      {notice && <p role="status">{notice}</p>}
    </> : <>
      <p className="disabled-hint">{supported ? '管理员和工程师可维护 PLC 设置。' : '检测 PLC 设置当前不可用。'}</p>
      {extraActions && <div className="record-actions legacy-hardware-actions">{extraActions}</div>}
    </>}
    {productionControls}
    {dialog && (dialog.kind === 'create' || dialog.kind === 'edit' || dialog.kind === 'delete') && createPortal(
      <PlcProfileDialog dialog={dialog} canEdit={canEdit} startupSupported={catalog?.startupSupported} reload={reload} develop={develop}
        onClose={close} onFinished={finish} />, document.body)}
    {dialog && dialog.kind === 'torque_config' && createPortal(
      <TorqueConfigDialog plcId={dialog.profile.plc_id} plcName={dialog.profile.name} disabled={!canEdit}
        onClose={() => close(null)} onSaved={message => finish(message, dialog.profile.plc_id)} />, document.body)}
    {dialog && dialog.kind === 'torque_rules' && createPortal(
      <TorqueRulesDialog disabled={!canEdit} onClose={() => close(null)} />, document.body)}
  </section>;
}

function linkCanChange(link: PlcLink | null, connected: boolean) {
  return connected ? link?.phase === 'disconnected' : link?.phase === 'connected' || link?.phase === 'connecting';
}

type LinkView = { link: PlcLink | null; verified: boolean; command: boolean | null; error: string; notice: string };
const emptyLink: LinkView = { link: null, verified: false, command: null, error: '', notice: '' };

function PlcLinkControls({ plcId, isSelected, enabled, standbyOnly }: {
  plcId: string; isSelected: (id: string) => boolean; enabled: boolean; standbyOnly: boolean;
}) {
  const [view, setView] = useState<LinkView>(emptyLink);
  const current = useRef(view);
  const allowed = useRef(false);
  const sequence = useRef(0);
  const readTicket = useRef<number | null>(null);
  const changeTicket = useRef<number | null>(null);
  const publish = useCallback((patch: Partial<LinkView>) => {
    const next = { ...current.current, ...patch };
    current.current = next;
    setView(next);
  }, []);

  useLayoutEffect(() => {
    allowed.current = enabled;
    publish({ verified: false, command: null });
    return () => { allowed.current = false; readTicket.current = null; changeTicket.current = null; };
  }, [enabled, publish]);

  const receiveStatus = useCallback((reply: Awaited<ReturnType<typeof invokePlcSettings>>) => {
    const link = reply.ok ? readPlcLink(reply.value, plcId) : null;
    if (link) publish({ link, verified: true, error: '' });
    else publish({ verified: false, error: reply.ok ? '后端返回的 PLC 连接状态无效。' : reply.error.message });
    return link !== null;
  }, [plcId, publish]);

  const readStatus = useCallback(async () => {
    if (!allowed.current || !isSelected(plcId) || readTicket.current !== null || changeTicket.current !== null) return;
    const ticket = ++sequence.current;
    readTicket.current = ticket;
    const isActive = () => allowed.current && isSelected(plcId) && readTicket.current === ticket;
    const reply = await retryReadOnBackendBusy(() => invokePlcSettings('plc.link_status'), { isActive });
    if (readTicket.current !== ticket) return;
    readTicket.current = null;
    if (reply && allowed.current && isSelected(plcId)) receiveStatus(reply);
  }, [plcId, isSelected, receiveStatus]);

  useEffect(() => { if (enabled) void readStatus(); }, [enabled, readStatus]);
  const linkActive = view.link?.phase === 'connected' || view.link?.phase === 'connecting' || view.link?.phase === 'disconnecting';
  useEffect(() => {
    if (!enabled || !linkActive) return;
    const timer = window.setInterval(() => void readStatus(), 1000);
    return () => window.clearInterval(timer);
  }, [enabled, linkActive, readStatus]);

  async function change(connected: boolean) {
    if (!allowed.current || !isSelected(plcId) || changeTicket.current !== null || !current.current.verified
      || !linkCanChange(current.current.link, connected)) return;
    const ticket = ++sequence.current;
    readTicket.current = null;
    changeTicket.current = ticket;
    const active = () => allowed.current && isSelected(plcId) && changeTicket.current === ticket;
    publish({ command: connected, error: '', notice: '' });
    try {
      const profileReply = await retryReadOnBackendBusy(
        () => invokePlcSettings('plc.profile_status', { plc_id: plcId }), { isActive: active });
      if (!profileReply || !active()) return;
      const profile = profileReply.ok ? parsePlcProfileStatus(profileReply.value, plcId) : null;
      if (!profile) {
        publish({ error: profileReply.ok ? '后端返回的设置与所选 PLC 工位不符。' : profileReply.error.message });
        return;
      }
      const reply = await invokePlcSettings('plc.set_link', { plc_id: plcId, revision: profile.revision, connected });
      if (!active()) return;
      const link = reply.ok ? readPlcLink(reply.value, plcId) : null;
      if (link && (connected ? link.phase === 'connecting' || link.phase === 'connected' : link.phase === 'disconnecting' || link.phase === 'disconnected')) {
        publish({ link, verified: true });
      } else if (!reply.ok && !reply.error.requestMayHaveBeenSent && reply.error.code !== 'COMMIT_UNCERTAIN') {
        publish({ verified: false, error: reply.error.message });
      } else {
        publish({ verified: false, notice: 'PLC 连接请求结果待核对。' });
        const status = await retryReadOnBackendBusy(() => invokePlcSettings('plc.link_status'), { isActive: active });
        if (status && active() && receiveStatus(status)) publish({ notice: '已核对 PLC 连接状态。' });
      }
    } finally {
      if (changeTicket.current === ticket) {
        changeTicket.current = null;
        publish({ command: null });
      }
    }
  }

  const editable = enabled && view.verified && view.command === null;
  const status = view.command !== null ? (view.command ? '正在提交连接…' : '正在提交断开…')
    : view.link && (view.verified || !enabled) ? plcLinkLabels[view.link.phase] : '连接状态待核对';
  return <div className="plc-link-controls">
    <p role="status" aria-label={standbyOnly ? 'PLC 待机连接状态' : 'PLC 连接状态'}>
      {standbyOnly && '待机连接 · '}{status}{view.link?.detail && ` · ${view.link.detail}`}
    </p>
    <div className="record-actions legacy-hardware-actions">
      <button type="button" className="secondary compact" disabled={!editable || !linkCanChange(view.link, true)} onClick={() => void change(true)}>{standbyOnly ? '建立待机连接' : '连接 PLC'}</button>
      <button type="button" className="secondary compact" disabled={!editable || !linkCanChange(view.link, false)} onClick={() => void change(false)}>{standbyOnly ? '断开待机连接' : '断开 PLC'}</button>
      <button type="button" className="secondary compact" disabled={!enabled || view.command !== null} onClick={() => void readStatus()}>{standbyOnly ? '核对待机连接' : '核对 PLC 连接'}</button>
    </div>
    {view.notice && <p role="status">{view.notice}</p>}
    {view.error && <p className="statistics-error" role="alert">{view.error}</p>}
  </div>;
}

function PlcProfileDialog({ dialog, canEdit, startupSupported, reload, onClose, onFinished, develop }: {
  dialog: ProfileDialog; canEdit: boolean; startupSupported: boolean | undefined; reload: () => Promise<PlcProfileSummary[] | null>;
  onClose: (needsCheck: Check | null) => void; onFinished: (message: string, preferredId?: string) => void;
  develop: boolean;
}) {
  const plcId = dialog.kind === 'create' ? null : dialog.profile.plc_id;
  const deleting = dialog.kind === 'delete';
  const title = deleting ? '删除 PLC' : plcId === null ? '新增 PLC' : '编辑 PLC';
  const [snapshot, setSnapshot] = useState<PlcProfileStatus | null>(null);
  const [draft, setDraft] = useState<PlcDraft | null>(plcId === null
    ? { ...newPlcDraft, connect_on_startup: startupSupported === undefined ? undefined : startupSupported ? false : null }
    : null);
  const [operation, setOperation] = useState<'read' | 'write' | null>(null);
  const [check, setCheck] = useState<Check | null>(null);
  const [error, setError] = useState('');
  const [verification, setVerification] = useState('');
  const inFlight = useRef<'read' | 'write' | null>(null);
  const lifetime = useRef(0);

  const run = useCallback(async (kind: 'read' | 'write', action: (active: () => boolean) => Promise<void>) => {
    if (inFlight.current) return;
    const started = lifetime.current;
    const active = () => started === lifetime.current;
    inFlight.current = kind;
    setOperation(kind);
    setError('');
    try { await action(active); }
    finally { if (active()) { inFlight.current = null; setOperation(null); } }
  }, []);
  useEffect(() => () => { lifetime.current += 1; inFlight.current = null; }, []);

  const read = useCallback((kind?: Check) => run('read', async active => {
    if (!canEdit) return;
    if (plcId === null) {
      const catalog = await reload();
      if (!active()) return;
      if (catalog) setVerification('已刷新 PLC 列表。请关闭窗口后按工位名称和地址核对。');
      else setError('PLC 列表未能刷新，请重试读取。');
      return;
    }
    const reply = await retryReadOnBackendBusy(
      () => invokePlcSettings('plc.profile_status', { plc_id: plcId }), { isActive: active });
    if (!reply || !active()) return;
    if (!reply.ok) {
      if (reply.error.code === 'PLC_PROFILE_NOT_FOUND' && kind) {
        onFinished('已核对，该 PLC 工位已不存在。');
      } else setError(reply.error.message);
      return;
    }
    const current = parsePlcProfileStatus(reply.value, plcId);
    if (!current) { setError('后端返回的设置与所选 PLC 工位不符。'); return; }
    setSnapshot(current);
    setDraft(draftFromPlc(current.profile));
    if (kind === 'uncertain') setVerification(deleting ? '已核对：该 PLC 工位仍存在。' : '已重新读取此工位已保存的设置，请核对。');
    else setCheck(null);
  }), [canEdit, plcId, run, reload, deleting, onFinished]);

  useEffect(() => {
    if (canEdit && plcId !== null && snapshot === null && check === null) void read();
  }, [canEdit, plcId, snapshot, check, read]);

  const savedStartup = plcId === null ? false : snapshot?.profile.connect_on_startup;
  const prepared = draft && preparePlcDraft(draft.connect_on_startup === savedStartup ? { ...draft, connect_on_startup: undefined } : draft);
  const fieldsEnabled = canEdit && operation === null && check === null;
  const bound = (snapshot?.binding_count ?? 0) > 0;
  const canSubmit = fieldsEnabled && (deleting ? !!snapshot && !bound : !!prepared?.profile && (plcId === null || !!snapshot));

  function close() {
    if (inFlight.current !== 'write') onClose(check);
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!canSubmit) return;
    void run('write', async active => {
      const profile = prepared?.profile;
      const reply = deleting
        ? await invokePlcSettings('plc.delete_profile', { plc_id: plcId, revision: snapshot?.revision })
        : await invokePlcSettings('plc.save_profile', { plc_id: plcId, revision: snapshot?.revision ?? null, profile });
      if (!active()) return;
      const ack = reply.ok ? dictionary(reply.value) : null;
      if (deleting && ack?.deleted === true) { onFinished('PLC 工位已删除。'); return; }
      if (!deleting && isPlcId(ack?.plc_id) && (plcId === null || plcId === ack.plc_id)
        && isPlcRevision(ack.revision) && typeof ack.changed === 'boolean') {
        onFinished(ack.changed ? 'PLC 设置已保存。' : 'PLC 设置已核对。', ack.plc_id);
        return;
      }
      if (reply.ok || reply.error.requestMayHaveBeenSent || reply.error.code === 'COMMIT_UNCERTAIN') {
        setCheck('uncertain');
        setError(`PLC ${deleting ? '删除' : '保存'}结果待核对。${reply.ok ? '' : reply.error.message}`);
      } else {
        if (['STALE_PLC_PROFILE', 'PLC_PROFILE_NOT_FOUND', 'PLC_PROFILE_IN_USE'].includes(reply.error.code)) setCheck('stale');
        setError(reply.error.message);
      }
    });
  }

  const address = (key: AddressKey, label: string, type: 'bit' | 'text' | 'real' | 'int') => {
    if (!develop && (key === 'res_testing_signal_offset' || key === 'rotation_speed_offset')) return null;
    return <label key={key}>{label}
      <input value={draft?.offsets[key] ?? ''} disabled={!fieldsEnabled} inputMode="decimal" placeholder={type === 'bit' ? '字节.位' : '字节地址'}
        onChange={event => { const value = event.target.value; setDraft(previous => previous && { ...previous, offsets: { ...previous.offsets, [key]: value } }); }} />
    </label>;
  };

  return <div className="modal-backdrop"><section className="user-modal plc-profile-modal" role="dialog" aria-modal="true" aria-labelledby="plc-profile-title">
    <header className="modal-heading"><h2 id="plc-profile-title">{title}</h2>
      <button type="button" aria-label="关闭" disabled={operation === 'write'} onClick={close}>×</button></header>
    <form className="user-form" onSubmit={submit}>
      {operation === 'read' && <p role="status">正在读取 PLC 设置…</p>}
      {error && <p className="error-banner" role="alert">{error}</p>}
      {verification && <p role="status">{verification}</p>}
      {!canEdit && <p className="disabled-hint">录音和已连接的生产检测结束后可修改。</p>}
      {deleting && snapshot && <div className="confirm-copy">
        <p>{snapshot.profile.name || `PLC ${snapshot.plc_id}`} · ID {snapshot.plc_id}</p>
        <p>{bound ? `已绑定 ${snapshot.binding_count} 个检测配置，请先解除绑定。` : '删除此 PLC 工位及其地址映射。'}</p>
      </div>}
      {!deleting && draft && <>
        <div className="plc-profile-grid">
          <label>工位名称<input value={draft.name} disabled={!fieldsEnabled} onChange={event => setDraft({ ...draft, name: event.target.value })} /></label>
          <label>PLC 地址<input value={draft.ip} disabled={!fieldsEnabled} placeholder="IPv4 或 IPv4:端口" onChange={event => setDraft({ ...draft, ip: event.target.value })} /></label>
          {plcNumberFields.map(({ key, label }) => <label key={key}>{label}<input inputMode="numeric" disabled={!fieldsEnabled} value={draft[key]}
            onChange={event => setDraft({ ...draft, [key]: event.target.value })} /></label>)}
        </div>
        {typeof draft.connect_on_startup === 'boolean' && <div className="plc-startup-choice">
          <label className="checkbox-label"><input type="checkbox" checked={draft.connect_on_startup} disabled={!fieldsEnabled}
            onChange={event => { const checked = event.target.checked; setDraft(previous => previous && { ...previous, connect_on_startup: checked }); }} />开机连接</label>
          <span>下次登录时采用此设置。</span>
        </div>}
        {draft.connect_on_startup === null && <p className="disabled-hint">当前数据库不支持保存开机连接设置。</p>}
        <p className="disabled-hint">启动位用于接收 PLC 检测触发。其他地址按工位协议填写。</p>
        {plcOffsetGroups.map(group => 'collapsed' in group ? <details key={group.label} className="plc-offset-group">
          <summary>{group.label}</summary><div className="plc-profile-grid">{group.fields.map(([key, label, type]) => address(key, label, type))}</div>
        </details> : <fieldset key={group.label} className="plc-offset-group"><legend>{group.label}</legend>
          <div className="plc-profile-grid">{group.fields.map(([key, label, type]) => address(key, label, type))}</div></fieldset>)}
        {fieldsEnabled && prepared?.error && <p className="disabled-hint">{prepared.error}</p>}
      </>}
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={operation === 'write'} onClick={close}>取消</button>
        {(check || (plcId !== null && !snapshot)) && <button type="button" className="secondary" disabled={!canEdit || operation !== null}
          onClick={() => void read(check ?? undefined)}>{check === 'uncertain' ? '核对 PLC 设置' : '重新读取 PLC 设置'}</button>}
        <button type="submit" className={deleting ? 'danger' : 'primary'} disabled={!canSubmit}>
          {deleting ? '确认删除 PLC' : '保存 PLC'}</button>
      </div>
    </form>
  </section></div>;
}
