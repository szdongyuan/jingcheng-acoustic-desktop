import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from 'react';
import { createPortal } from 'react-dom';
import { dictionary } from './analysisData';
import { invokePlcSettings, retryReadOnBackendBusy } from './backend';
import {
  changedProcessSettings, processConnectionFields, processLinkLabels, processOffsetFields,
  readProcessLink, readProcessSnapshot, readProcessValues,
  type ProcessLink, type ProcessRead, type ProcessReadKey, type ProcessSettings, type ProcessSnapshot,
} from './processPlcData';

export type ProcessPlcView = { link: ProcessLink | null; refresh: () => void };

export function useProcessPlcStatus(session: object | null, available: boolean): ProcessPlcView {
  const [generation, setGeneration] = useState(0);
  const [view, setView] = useState<{ session: object; generation: number; link: ProcessLink | null } | null>(null);
  const refresh = useCallback(() => setGeneration(value => value + 1), []);
  useEffect(() => {
    if (!available || !session) return;
    let active = true;
    let timer: number | undefined;
    async function poll(currentSession: object) {
      const reply = await invokePlcSettings('plc.process_status');
      if (!active) return;
      const link = reply.ok ? readProcessLink(reply.value) : null;
      setView(previous => previous?.session === currentSession && previous.generation === generation
        && previous.link?.phase === link?.phase && previous.link?.revision === link?.revision
        && previous.link?.requested === link?.requested && previous.link?.detail === link?.detail
        ? previous : { session: currentSession, generation, link });
      timer = window.setTimeout(() => void poll(currentSession), 1000);
    }
    void poll(session);
    return () => { active = false; window.clearTimeout(timer); };
  }, [available, session, generation]);
  const link = available && view && view.session === session && view.generation === generation ? view.link : null;
  return { link, refresh };
}

export function ProcessPlcPanel({ blocked, status, onDialogChange }: {
  blocked: boolean; status?: ProcessPlcView; onDialogChange: (open: boolean) => void;
}) {
  const [open, setOpen] = useState(false);
  useLayoutEffect(() => {
    if (!open) return;
    onDialogChange(true);
    return () => onDialogChange(false);
  }, [open, onDialogChange]);
  return <>
    <button type="button" className="secondary compact" data-testid="process-plc-open" disabled={blocked || open}
      onClick={() => setOpen(true)}>工艺 PLC</button>
    {open && createPortal(<ProcessPlcDialog blocked={blocked} status={status} onClose={() => setOpen(false)} />, document.body)}
  </>;
}

type Check = 'stale' | 'uncertain';
type Command = 'settings' | 'save' | 'link' | 'read';
type CompletedRead = Extract<ProcessRead, { phase: 'complete' }>;

function ProcessPlcDialog({ blocked, status, onClose }: { blocked: boolean; status?: ProcessPlcView; onClose: () => void }) {
  const [snapshot, setSnapshot] = useState<ProcessSnapshot | null>(null);
  const [draft, setDraft] = useState<ProcessSettings | null>(null);
  const [command, setCommand] = useState<Command | null>(null);
  const [check, setCheck] = useState<Check | null>(null);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [reading, setReading] = useState<ProcessReadKey | null>(null);
  const [values, setValues] = useState<CompletedRead | null>(null);
  const inFlight = useRef<{ command: Command } | null>(null);
  useLayoutEffect(() => () => { inFlight.current = null; }, []);

  const run = useCallback(async (command: Command, action: (active: () => boolean) => Promise<void>) => {
    if (inFlight.current) return;
    const ticket = { command };
    const active = () => inFlight.current === ticket;
    inFlight.current = ticket;
    setCommand(command);
    setError('');
    setNotice('');
    try { await action(active); }
    finally { if (active()) { inFlight.current = null; setCommand(null); } }
  }, []);

  const updateSettings = useCallback((value: ProcessSnapshot) => {
    setSnapshot(value);
    setDraft(value.settings);
    setCheck(null);
  }, []);

  const loadSettings = useCallback((verify?: Check) => {
    if (blocked) return;
    void run('settings', async active => {
      const reply = await retryReadOnBackendBusy(() => invokePlcSettings('plc.process_settings'), { isActive: active });
      if (!reply || !active()) return;
      const value = reply.ok ? readProcessSnapshot(reply.value) : null;
      if (!value) { setError(reply.ok ? '后端返回的工艺 PLC 设置无效。' : reply.error.message); return; }
      updateSettings(value);
      if (verify) setNotice('已重新读取工艺 PLC 设置，请核对已保存的内容。');
    });
  }, [blocked, run, updateSettings]);

  useEffect(() => { if (!snapshot) loadSettings(); }, [snapshot, loadSettings]);

  const settleRead = useCallback((result: ProcessRead) => {
    if (result.phase === 'reading') return;
    setReading(null);
    setNotice('');
    if (result.phase === 'failed') setError(result.detail ?? '工艺参数读取失败。');
    else setValues(result);
  }, []);

  useEffect(() => {
    if (!reading) return;
    let active = true;
    let timer: number | undefined;
    async function poll(key: ProcessReadKey) {
      const reply = await invokePlcSettings('plc.process_read_status', key);
      if (!active) return;
      const read = reply.ok ? readProcessValues(reply.value, key) : null;
      if (!read) {
        setReading(null);
        setNotice('');
        if (!reply.ok && reply.error.code === 'STALE_PROCESS_PLC') setCheck('stale');
        setError(reply.ok ? '收到无法确认的工艺参数读取结果。' : reply.error.message);
      } else if (read.phase === 'reading') {
        timer = window.setTimeout(() => void poll(key), 350);
      } else {
        settleRead(read);
      }
    }
    void poll(reading);
    return () => { active = false; window.clearTimeout(timer); };
  }, [reading, settleRead]);

  const link = status?.link;
  const patch = draft && snapshot ? changedProcessSettings(snapshot.settings, draft) : null;
  const dirty = patch !== null && Object.keys(patch).length > 0;
  const fieldsEnabled = !blocked && command === null && !check && !reading;
  const ready = fieldsEnabled && snapshot !== null;
  const usableProfile = !!snapshot && !snapshot.detail && !!snapshot.settings.process_ip.trim();
  const sameRevision = !!snapshot && link?.revision === snapshot.revision;
  const canConnect = ready && usableProfile && !dirty && !!link && link.phase !== 'closing' && (!link.requested || !sameRevision);
  const canDisconnect = ready && !!link?.requested && link.phase !== 'closing';
  const canRead = ready && usableProfile && !dirty && sameRevision && link?.phase === 'connected';
  const visibleValues = !dirty && !check && values?.revision === snapshot?.revision ? values?.values : undefined;
  const canClose = command !== 'save' && command !== 'link';

  function close() {
    const pending = inFlight.current?.command;
    if (pending !== 'save' && pending !== 'link') onClose();
  }

  function save(event: FormEvent) {
    event.preventDefault();
    if (!ready || !dirty || !snapshot || !patch) return;
    void run('save', async active => {
      const reply = await invokePlcSettings('plc.process_save', { revision: snapshot.revision, settings: patch });
      if (!active()) return;
      const value = reply.ok ? readProcessSnapshot(reply.value) : null;
      const changed = reply.ok ? dictionary(reply.value)?.changed : null;
      if (value && typeof changed === 'boolean') {
        updateSettings(value);
        status?.refresh();
        setNotice(changed ? '工艺 PLC 设置已保存。' : '工艺 PLC 设置已核对。');
      } else if (reply.ok || reply.error.requestMayHaveBeenSent || reply.error.code === 'COMMIT_UNCERTAIN') {
        setCheck('uncertain');
        status?.refresh();
        setError(`工艺 PLC 设置保存结果待核对。${reply.ok ? '' : reply.error.message}`);
      } else {
        if (reply.error.code === 'STALE_PROCESS_PLC') setCheck('stale');
        setError(reply.error.message);
      }
    });
  }

  function setConnected(connected: boolean) {
    if (!snapshot || !(connected ? canConnect : canDisconnect)) return;
    void run('link', async active => {
      const reply = await invokePlcSettings('plc.process_set_link', { revision: snapshot.revision, connected });
      if (!active()) return;
      status?.refresh();
      const current = reply.ok ? readProcessLink(reply.value) : null;
      if (current?.revision === snapshot.revision && current.requested === connected) return;
      if (reply.ok || reply.error.requestMayHaveBeenSent) {
        setNotice('工艺 PLC 连接请求结果待核对，请查看最新连接状态。');
      } else {
        if (reply.error.code === 'STALE_PROCESS_PLC') setCheck('stale');
        setError(reply.error.message);
      }
    });
  }

  function startRead() {
    if (!canRead || !snapshot || inFlight.current) return;
    const requestId = Array.from(window.crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join('');
    const key = { revision: snapshot.revision, request_id: requestId };
    setValues(null);
    void run('read', async active => {
      const reply = await invokePlcSettings('plc.process_read_start', key);
      if (!active()) return;
      const result = reply.ok ? readProcessValues(reply.value, key) : null;
      if (result?.phase === 'reading') setReading(key);
      else if (result) settleRead(result);
      else if (reply.ok || reply.error.requestMayHaveBeenSent) {
        setNotice('读取请求待核对。');
        setReading(key);
      } else {
        if (reply.error.code === 'STALE_PROCESS_PLC') setCheck('stale');
        setError(reply.error.message);
      }
    });
  }

  return <div className="modal-backdrop"><section className="user-modal plc-profile-modal" role="dialog" aria-modal="true" aria-labelledby="process-plc-title">
    <header className="modal-heading"><h2 id="process-plc-title">工艺 PLC</h2>
      <button type="button" aria-label="关闭工艺 PLC" disabled={!canClose} onClick={close}>×</button>
    </header>
    <form className="user-form" onSubmit={save}>
      <p role="status" aria-label="工艺 PLC 连接状态">{link ? processLinkLabels[link.phase] : '连接状态待核对'}{link?.detail && ` · ${link.detail}`}</p>
      {snapshot?.detail && <p className="disabled-hint">{snapshot.detail}</p>}
      {error && <p role="alert" className="error-banner">{error}</p>}
      {notice && <p role="status">{notice}</p>}
      {blocked && <p className="disabled-hint">请停止 PLC 监听并确认硬件空闲后再修改设置或发起读取。</p>}
      {command === 'settings' && <p role="status">正在读取工艺 PLC 设置…</p>}
      {draft && <>
        <div className="plc-profile-grid">
          {processConnectionFields.map(([key, label]) => <label key={key}>{label}<input name={key} maxLength={4096}
            inputMode={key === 'process_ip' ? 'text' : 'numeric'}
            placeholder={key === 'process_ip' ? 'IPv4 或 IPv4:端口' : undefined}
            value={draft[key]} disabled={!fieldsEnabled}
            onChange={event => { const text = event.target.value; setDraft(value => value && { ...value, [key]: text }); }} /></label>)}
        </div>
        <fieldset className="plc-offset-group"><legend>工艺参数偏移</legend>
          <div className="plc-profile-grid">{processOffsetFields.map(([key, label]) => <label key={key}>{label}
            <input name={key} inputMode="decimal" maxLength={4096} placeholder="字节地址" value={draft.offsets[key]} disabled={!fieldsEnabled}
              onChange={event => { const text = event.target.value; setDraft(value => value && { ...value, offsets: { ...value.offsets, [key]: text } }); }} />
          </label>)}</div>
        </fieldset>
      </>}
      {dirty && !check && <p className="disabled-hint">保存改动后即可按新的设置连接或读取。</p>}
      {!dirty && snapshot && link?.requested && !sameRevision && <p className="disabled-hint">当前连接使用先前的设置。请按已保存的设置重新连接后再读取。</p>}
      <div className="record-actions">
        <button type="button" className="secondary compact" disabled={!canConnect} onClick={() => setConnected(true)}>连接工艺 PLC</button>
        <button type="button" className="secondary compact" disabled={!canDisconnect} onClick={() => setConnected(false)}>断开工艺 PLC</button>
        <button type="button" className="secondary compact" disabled={!canRead} onClick={startRead}>读取当前数据</button>
      </div>
      {(command === 'read' || reading) && <p role="status">正在读取工艺参数…</p>}
      {visibleValues && <table data-testid="process-plc-values" aria-label="工艺参数读数"><thead><tr><th>工艺参数</th><th>当前读数</th></tr></thead>
        <tbody>{processOffsetFields.map(([key, label]) => visibleValues[key] !== undefined && <tr key={key} data-field={key}><th scope="row">{label}</th><td>{visibleValues[key]}</td></tr>)}</tbody>
      </table>}
      {visibleValues && Object.keys(visibleValues).length === 0 && <p className="disabled-hint">未配置可读取的工艺参数偏移。</p>}
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={!canClose} onClick={close}>关闭</button>
        {(!snapshot || check) && <button type="button" className="secondary" disabled={blocked || command !== null}
          onClick={() => loadSettings(check ?? undefined)}>{check === 'uncertain' ? '核对已保存设置' : '重新读取工艺 PLC 设置'}</button>}
        <button type="submit" className="primary" disabled={!ready || !dirty}>{command === 'save' ? '正在保存…' : '保存工艺 PLC'}</button>
      </div>
    </form>
  </section></div>;
}
