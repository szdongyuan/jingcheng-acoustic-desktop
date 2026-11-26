import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { dictionary } from './analysisData';
import { errorMessage, invoke, invokePlcSettings, retryReadOnBackendBusy } from './backend';
import { isPlcId, parsePlcProfileStatus, plcOffsetGroups, type PlcProfileStatus } from './plcSettingsData';

const schema = 'develop-plc-protocols/v1';
const handshake = 'held_request_until_reset_and_finish';
const timingAuthority = 'host_observed_cursor';
const sha256Pattern = /^[0-9a-f]{64}$/;
const inputSnReadBytes = 15;
const capacityFields = [
  ['input_sn', 'sn_code_offset', 'SN', inputSnReadBytes],
  ['input_model', 'product_model_offset', '型号', 36],
  ['output_sn', 'res_sn_code_offset', '结果 SN', inputSnReadBytes],
  ['output_model', 'res_product_model_offset', '结果型号', 1],
] as const;
const maxDocumentBytes = 512 * 1024;
const maxDocumentEntries = 256;

type Declaration = {
  schema: typeof schema;
  stations: {
    config_id: string;
    config_generation: string | null;
    plc_id: string;
    revision: string;
    protocol_reference: string;
    handshake: typeof handshake;
    timing_authority: typeof timingAuthority;
    error_encoding: { kind: 'int16' } | { kind: 's7_string'; capacity: number };
    capacities: Record<(typeof capacityFields)[number][0], number | null>;
    layout_sha256?: string;
  }[];
};
type Registration = { installed: false } | { installed: true; sha256: string; path: string; document: Declaration; snWarning: boolean };
type Submission = { document: Declaration; sha256?: string };
type Work = 'status' | 'draft' | 'install';

function positiveRevision(value: unknown): value is string {
  return typeof value === 'string' && /^[1-9]\d{0,19}$/.test(value) && BigInt(value) <= 18_446_744_073_709_551_615n;
}

function isCapacity(value: unknown, minimum: number): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= minimum && value <= 254;
}

function readDeclaration(raw: unknown, sealed: boolean): Declaration {
  const document = dictionary(raw);
  if (!document || document.schema !== schema || Object.keys(document).length !== 2
    || !Array.isArray(document.stations) || document.stations.length < 1 || document.stations.length > maxDocumentEntries) {
    throw new Error(`声明须包含 schema（${schema}）和 1 至 ${maxDocumentEntries} 个 stations。`);
  }
  const seenConfigs = new Set<string>();
  const stations = document.stations.map((entry, index): Declaration['stations'][number] => {
    const fail = (field: string): never => { throw new Error(`第 ${index + 1} 个工位的 ${field} 无效。`); };
    const station = dictionary(entry) ?? fail('结构');
    const { config_id, config_generation, plc_id, revision, protocol_reference, layout_sha256 } = station;
    if (!isPlcId(config_id) || seenConfigs.has(config_id)) return fail('config_id');
    if (config_generation !== null && (typeof config_generation !== 'string' || !/^[0-9a-f]{32}$/.test(config_generation))) return fail('config_generation');
    if (!isPlcId(plc_id)) return fail('plc_id');
    if (!positiveRevision(revision)) return fail('revision');
    if (typeof protocol_reference !== 'string' || !protocol_reference || protocol_reference.trim() !== protocol_reference
      || /\p{Cc}/u.test(protocol_reference) || new TextEncoder().encode(protocol_reference).length > 512) return fail('protocol_reference');
    if (station.handshake !== handshake) return fail('handshake');
    if (station.timing_authority !== timingAuthority) return fail('timing_authority');
    if (sealed ? typeof layout_sha256 !== 'string' || !sha256Pattern.test(layout_sha256) : Object.hasOwn(station, 'layout_sha256')) return fail('layout_sha256');
    if (Object.keys(station).length !== (sealed ? 10 : 9)) return fail('字段');
    const encoding = dictionary(station.error_encoding);
    let error_encoding: Declaration['stations'][number]['error_encoding'];
    if (encoding?.kind === 'int16' && Object.keys(encoding).length === 1) {
      error_encoding = { kind: 'int16' };
    } else if (encoding?.kind === 's7_string' && Object.keys(encoding).length === 2 && isCapacity(encoding.capacity, 1)) {
      error_encoding = { kind: 's7_string', capacity: encoding.capacity };
    } else return fail('error_encoding');
    const capacities = dictionary(station.capacities);
    if (!capacities || Object.keys(capacities).length !== capacityFields.length) return fail('capacities');
    const values = Object.fromEntries(capacityFields.map(([key, , , minimum]) => {
      const value = capacities[key];
      const legacyResultSn = sealed && key === 'output_sn';
      if (value !== null && !isCapacity(value, legacyResultSn ? 1 : minimum)) {
        if (key === 'output_sn') throw new Error(`第 ${index + 1} 个工位的结果 SN 容量无效。`);
        return fail(`capacities.${key}`);
      }
      return [key, value];
    })) as Declaration['stations'][number]['capacities'];
    if (!sealed && values.output_sn !== null && values.input_sn === null) {
      throw new Error('配置结果 SN 容量时必须同时配置输入 SN 容量');
    }
    seenConfigs.add(config_id);
    return { config_id, config_generation, plc_id, revision, protocol_reference, handshake, timing_authority: timingAuthority,
      error_encoding, capacities: values, ...(sealed ? { layout_sha256: layout_sha256 as string } : {}) };
  });
  return { schema, stations };
}

function readRegistration(raw: unknown): Registration {
  const value = dictionary(raw);
  if (value?.installed === false) return { installed: false };
  if (value?.installed === true && typeof value.path === 'string' && value.path.length > 0
    && typeof value.sha256 === 'string' && sha256Pattern.test(value.sha256)) {
    const document = readDeclaration(value.document, true);
    const snWarning = value.sn_warning === true || document.stations.some(({ capacities: { input_sn, output_sn } }) =>
      output_sn !== null && (input_sn === null || output_sn < inputSnReadBytes));
    return { installed: true, path: value.path, sha256: value.sha256, document, snWarning };
  }
  throw new Error('后端未返回可核对的登记状态。');
}

function submittedFields(document: Declaration) {
  return { schema, stations: document.stations.map(({ layout_sha256: _digest, ...station }) => station) };
}

export function DevelopPlcCommissioning({ blocked, onDialogChange }: {
  blocked: boolean;
  onDialogChange: (open: boolean) => void;
}) {
  const [open, setOpen] = useState(false);
  const [source, setSource] = useState('');
  const [registration, setRegistration] = useState<Registration | null>(null);
  const [updating, setUpdating] = useState(false);
  const [preview, setPreview] = useState<Declaration | null>(null);
  const [profiles, setProfiles] = useState<Record<string, PlcProfileStatus>>({});
  const [confirmed, setConfirmed] = useState(false);
  const [operation, setOperation] = useState<Work | null>(null);
  const [issue, setIssue] = useState('');
  const [profileIssue, setProfileIssue] = useState('');
  const [submission, setSubmission] = useState<Submission | null>(null);
  const pending = useRef(false);
  const mounted = useRef(false);
  const opener = useRef<HTMLButtonElement>(null);
  const dialog = useRef<HTMLElement>(null);
  const guard = useRef({ blocked, generation: 0 });
  if (guard.current.blocked !== blocked) guard.current = { blocked, generation: guard.current.generation + 1 };

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  useEffect(() => {
    if (!open) return;
    onDialogChange(true);
    dialog.current?.focus();
    return () => onDialogChange(false);
  }, [open, onDialogChange]);
  useEffect(() => {
    if (!blocked) return;
    setPreview(null);
    setProfiles({});
    setConfirmed(false);
  }, [blocked]);

  async function run(kind: Work, work: () => Promise<void>) {
    if (pending.current) return;
    pending.current = true;
    setOperation(kind);
    setIssue('');
    try { await work(); }
    catch (error) { if (mounted.current) setIssue(errorMessage(error)); }
    finally {
      pending.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  async function checkRegistration() {
    setRegistration(null);
    const result = await retryReadOnBackendBusy(async () => readRegistration(await invoke('develop.factory_protocol_status')),
      { isActive: () => mounted.current });
    if (mounted.current && result) setRegistration(result);
  }

  const editable = !blocked && !operation && !submission && (registration?.installed === false || updating);

  function beginUpdate() {
    if (blocked || operation || registration?.installed !== true) return;
    const fields = submittedFields(registration.document);
    const formatted = JSON.stringify(fields, null, 2);
    setSource(new TextEncoder().encode(formatted).length <= maxDocumentBytes ? formatted : JSON.stringify(fields));
    setUpdating(true);
    setPreview(null);
    setProfiles({});
    setConfirmed(false);
    setSubmission(null);
    setIssue('');
    setProfileIssue('');
  }

  function cancelUpdate() {
    if (operation) return;
    setUpdating(false);
    setPreview(null);
    setProfiles({});
    setConfirmed(false);
    setIssue('');
    setProfileIssue('');
  }

  function makePreview() {
    if (!editable) return;
    setPreview(null);
    setProfiles({});
    setProfileIssue('');
    setConfirmed(false);
    const generation = guard.current.generation;
    const valid = () => mounted.current && guard.current.generation === generation;
    void run('draft', async () => {
      if (new TextEncoder().encode(source).length > maxDocumentBytes) throw new Error('声明大小须在 512 KiB 以内。');
      let raw: unknown;
      try { raw = JSON.parse(source); }
      catch { throw new Error('请输入完整、有效的 JSON 声明。'); }
      const proposed = readDeclaration(raw, false);
      const result = readDeclaration(await invoke('develop.factory_protocol_draft', { document: proposed }), true);
      if (JSON.stringify(submittedFields(result)) !== JSON.stringify(proposed)) throw new Error('预览与提交的工位声明不一致，请核对本地配置。');
      if (!valid()) return;
      setPreview(result);
      const current: Record<string, PlcProfileStatus> = {};
      const failures: string[] = [];
      for (const station of result.stations) {
        if (!valid()) return;
        try {
          const binding = await retryReadOnBackendBusy(
            () => invokePlcSettings('config.plc_status', { config_id: station.config_id }), { isActive: valid });
          if (!binding || !valid()) return;
          if (!binding.ok) throw new Error(binding.error.message);
          const saved = dictionary(binding.value);
          if (saved?.config_id !== station.config_id || saved.plc_id !== station.plc_id) throw new Error('当前 PLC 绑定已变化');
          const reply = await retryReadOnBackendBusy(
            () => invokePlcSettings('plc.profile_status', { plc_id: station.plc_id }), { isActive: valid });
          if (!reply || !valid()) return;
          if (!reply.ok) throw new Error(reply.error.message);
          const profile = parsePlcProfileStatus(reply.value, station.plc_id);
          if (!profile) throw new Error('无法读取保存的 PLC 地址');
          current[station.config_id] = profile;
        } catch (error) { failures.push(`配置 ${station.config_id} · ${errorMessage(error)}`); }
      }
      if (!valid()) return;
      setProfiles(current);
      setProfileIssue(failures.join('；'));
    });
  }

  function submitProtocol(method: 'develop.factory_install_protocol' | 'develop.factory_update_protocol') {
    if (!editable || !preview || !confirmed || pending.current || profileIssue) return;
    const document = preview;
    setConfirmed(false);
    setSubmission({ document });
    void run('install', async () => {
      let detail = '';
      try {
        const reply = dictionary(await invoke(method, { document }));
        if (typeof reply?.sha256 === 'string' && sha256Pattern.test(reply.sha256) && reply.stations === document.stations.length) {
          if (mounted.current) {
            setSubmission({ document, sha256: reply.sha256 });
            setUpdating(false);
            setPreview(null);
          }
        } else detail = '未收到有效的登记回执。';
      } catch (error) { detail = errorMessage(error); }
      if (!mounted.current) return;
      try { await checkRegistration(); }
      catch (error) { detail = [detail, `读回登记失败：${errorMessage(error)}`].filter(Boolean).join(' '); }
      if (mounted.current) setIssue(detail);
    });
  }

  const stored = registration?.installed === true ? registration : null;
  const matches = stored && submission && JSON.stringify(stored.document) === JSON.stringify(submission.document)
    && (!submission.sha256 || stored.sha256 === submission.sha256);
  const visible = updating ? (preview ?? undefined) : (stored?.document ?? submission?.document ?? preview);
  const notice = stored ? matches ? '已读回与本次确认一致的登记。' : submission ? '读回的登记与本次确认不一致，请核对文件和摘要。' : '本机已有现场协议登记。'
    : submission && !operation ? '本次登记结果尚未确认，请使用只读核对。' : '';

  function close() {
    if (pending.current) return;
    setOpen(false);
    setUpdating(false);
    setPreview(null);
    setProfiles({});
    setProfileIssue('');
    setConfirmed(false);
    requestAnimationFrame(() => opener.current?.focus());
  }

  return <>
    <button ref={opener} type="button" className="secondary compact" disabled={blocked} onClick={() => { setOpen(true); void run('status', checkRegistration); }}>现场 PLC 协议</button>
    {open && createPortal(<div className="modal-backdrop"><section ref={dialog} tabIndex={-1} className="user-modal plc-profile-modal" role="dialog" aria-modal="true" aria-labelledby="plc-commissioning-title" aria-busy={operation !== null}
      onKeyDown={event => { if (event.key === 'Escape' && !operation) { event.stopPropagation(); close(); } }}>
      <header className="modal-heading"><h2 id="plc-commissioning-title">现场 PLC 协议登记</h2>
        <button type="button" aria-label="关闭" disabled={!!operation} onClick={close}>×</button></header>
      <div className="user-form">
      <p>依据现场 PLC 程序和本机已保存的工位地址，登记工厂运行所用的现场声明。</p>
      {blocked && <p role="status">录音或工厂资源占用，登记已暂停。</p>}
      {operation && <p role="status">{operation === 'status' ? '正在读取登记状态…' : operation === 'draft' ? '正在生成只读预览…' : '正在登记并读回核对…'}</p>}
      {notice && <p role="status">{notice}</p>}
      {stored?.snWarning && <p className="hardware-warning" role="status">已登记的结果 SN 容量不足或未配置输入 SN 容量，请点击「更新现场协议」修正。</p>}
      {issue && <p role="alert">{issue}</p>}
      {profileIssue && (!stored || updating) && <p role="alert">{profileIssue}。请重新生成预览并核对地址。</p>}
      {stored && <p style={{ overflowWrap: 'anywhere' }}>登记文件 {stored.path}<br />文件 SHA-256 <code>{stored.sha256}</code></p>}
      {(registration?.installed === false || updating) && !submission && <>
        <details><summary>现场声明字段</summary>
          <p><code>schema</code> 填 <code>{schema}</code>。<code>stations</code> 可登记 1 至 {maxDocumentEntries} 个工位，每组最多连接 6 个。</p>
          <p><code>config_id</code>、<code>plc_id</code>、<code>revision</code> 用正整数字符串。<code>config_generation</code> 填实际配置代数，旧记录无代数时填 <code>null</code>。<code>protocol_reference</code> 填现场程序或协议的可追溯编号。</p>
          <p><code>handshake</code> 填 <code>{handshake}</code>。PLC 保持 <code>start_signal_offset</code> 启动位，直至应用复位。PLC 确认完成并清除 <code>res_finish_signal_offset</code> 完成位后，工位才能开始下一笔请求。<code>timing_authority</code> 填 <code>{timingAuthority}</code>，录音定界以应用观测的采样位置为依据。</p>
          <p>异常代码地址 <code>res_error_code_offset</code> 的 <code>error_encoding</code> 填 <code>{'{"kind":"int16"}'}</code>，或者填 <code>kind</code> 为 <code>s7_string</code> 及现场 <code>capacity</code>（1–254）。</p>
          <p><code>capacities</code> 填现场 S7 STRING 数据字节容量，未配置该地址时填 <code>null</code>。布局摘要由预览生成。</p>
          <ul>{capacityFields.map(([key, address, label, minimum]) => <li key={key}><code>{key}</code> 对应{label}地址 <code>{address}</code>（{minimum}–254）</li>)}</ul>
        </details>
        <label htmlFor="plc-commissioning-json">现场声明 JSON</label>
        <textarea id="plc-commissioning-json" rows={8} maxLength={maxDocumentBytes} spellCheck={false} value={source} disabled={!editable}
          style={{ width: '100%', boxSizing: 'border-box', fontFamily: 'monospace' }}
          onChange={event => { setSource(event.target.value); setPreview(null); setProfiles({}); setConfirmed(false); setIssue(''); setProfileIssue(''); }} />
        <div className="record-actions">
          <button type="button" disabled={!editable || !source.trim()} onClick={makePreview}>生成只读预览</button>
          {updating && <button type="button" disabled={!!operation} onClick={cancelUpdate}>取消更新</button>}
        </div>
      </>}
      {visible && <div aria-label={stored && !updating ? '已登记的工位' : '工位预览'}>{visible.stations.map(station => {
        const profile = (stored && !updating) ? undefined : profiles[station.config_id]?.profile;
        return <section key={station.config_id} style={{ overflowWrap: 'anywhere' }}>
          <h3>配置 {station.config_id} · PLC {station.plc_id}</h3>
          <p>配置代数 {station.config_generation ?? '旧记录无代数'} · 协议修订 {station.revision}<br />现场依据 {station.protocol_reference}<br />布局 SHA-256 <code>{station.layout_sha256}</code></p>
          <p>异常代码 {station.error_encoding.kind === 'int16' ? 'INT16' : `S7 STRING[${station.error_encoding.capacity}]`} · {capacityFields.map(([key, , label]) => `${label} ${station.capacities[key] ?? '未配置'}`).join(' / ')}</p>
          {profile && <details><summary>当前保存的地址 · {profile.name} · {profile.ip} · DB{profile.db_number}</summary>
            <p>机架号 {profile.rack} · 槽号 {profile.slot}。位地址采用字节.位，其他地址显示字节偏移。</p>
            {plcOffsetGroups.map(group => <div key={group.label}><strong>{group.label}</strong><ul>{group.fields.map(([key, label]) => <li key={key}>{label} <code>{key}</code> {profile.offsets[key] ?? '未配置'}</li>)}</ul></div>)}
          </details>}
        </section>;
      })}</div>}
      {preview && !submission && (!stored || updating) && <label className="checkbox-label"><input type="checkbox" checked={confirmed} disabled={!editable || !!profileIssue} onChange={event => setConfirmed(event.target.checked)} /> 我已按现场程序和保存的工位地址核对上述声明</label>}
      <div className="record-actions">
        <button type="button" disabled={!!operation} onClick={() => void run('status', checkRegistration)}>核对登记状态</button>
        {stored && !updating && <button type="button" disabled={blocked || !!operation} onClick={beginUpdate}>更新现场协议</button>}
        {preview && !submission && !stored && <button type="button" disabled={!editable || !confirmed || !!profileIssue} onClick={() => submitProtocol('develop.factory_install_protocol')}>确认首次登记</button>}
        {preview && !submission && stored && updating && <button type="button" disabled={!editable || !confirmed || !!profileIssue} onClick={() => submitProtocol('develop.factory_update_protocol')}>确认更新现场协议</button>}
        <button type="button" disabled={!!operation} onClick={close}>关闭</button>
      </div>
      </div>
    </section></div>, document.body)}
  </>;
}
