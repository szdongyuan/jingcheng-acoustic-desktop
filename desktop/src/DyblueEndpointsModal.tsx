import { useEffect, useState } from 'react';
import { createPortal } from 'react-dom';
import { errorMessage, invokeManagedHardware } from './backend';
import { sanitizeDeviceText } from './audioReadings';

type Endpoint = { ip: string; port: number };
type Draft = { ip: string; port: string };
const DEFAULT_PORT = 30431;
const MAX_ENDPOINTS = 16;

function normalizeHost(raw: string): string {
  if (!raw || raw.length > 253 || /[^a-z0-9.:[\]-]/i.test(raw)) throw new Error('地址无效');
  if (raw.includes(':')) {
    const ip = raw.startsWith('[') && raw.endsWith(']') ? raw.slice(1, -1) : raw;
    if (/^[a-f0-9:.]+$/i.test(ip)) {
      try { return new URL(`http://[${ip}]/`).hostname.slice(1, -1); }
      catch { /* Invalid IPv6 literal. */ }
    }
    throw new Error('地址无效');
  }
  if (/^[\d.]+$/.test(raw)) {
    const octets = raw.split('.');
    if (octets.length === 4 && octets.every(part => /^(0|[1-9]\d{0,2})$/.test(part) && Number(part) <= 255)) return raw;
    throw new Error('地址无效');
  }
  const labels = raw.replace(/\.$/, '').split('.');
  if (!labels.every(label => /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i.test(label))) throw new Error('地址无效');
  return raw.toLowerCase();
}

function parseEndpoints(drafts: Draft[]): Endpoint[] {
  if (drafts.length > MAX_ENDPOINTS) throw new Error('网口设备地址最多 16 个');
  const seen = new Set<string>();
  return drafts.map(({ ip: rawHost, port: rawPort }, index) => {
    let ip: string;
    try { ip = normalizeHost(rawHost); }
    catch { throw new Error(`第 ${index + 1} 个网口设备地址无效`); }
    const port = rawPort === '' ? DEFAULT_PORT : Number(rawPort);
    if ((rawPort !== '' && !/^\d+$/.test(rawPort)) || !Number.isInteger(port) || port < 1 || port > 65535) {
      throw new Error(`第 ${index + 1} 个网口设备端口必须在 1..=65535 内`);
    }
    const key = `${ip.replace(/\.$/, '')}:${port}`;
    if (seen.has(key)) throw new Error('网口设备地址重复');
    seen.add(key);
    return { ip, port };
  });
}

function readEndpoints(reply: { version: number; endpoints: Endpoint[] }): Draft[] {
  if (reply?.version !== 1 || !Array.isArray(reply.endpoints) || !reply.endpoints.every(endpoint =>
    typeof endpoint?.ip === 'string' && Number.isInteger(endpoint.port))) throw new Error('网口设备配置回执无效');
  const drafts = reply.endpoints.map(({ ip, port }) => ({ ip, port: String(port) }));
  parseEndpoints(drafts);
  return drafts;
}

type EndpointReply = Parameters<typeof readEndpoints>[0];

export function DyblueEndpointsModal({ canWrite, onClose, onSaved }: {
  canWrite: boolean;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [drafts, setDrafts] = useState<Draft[] | null>(null);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  useEffect(() => {
    let active = true;
    void invokeManagedHardware<EndpointReply>('devices.dyblue_endpoints_get').then(reply => {
      if (active) setDrafts(readEndpoints(reply));
    }).catch(err => {
      if (active) setError(sanitizeDeviceText(errorMessage(err)));
    }).finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, []);

  const save = async () => {
    if (!drafts || saving || !canWrite) return;
    setError('');
    setSaving(true);
    try {
      const endpoints = parseEndpoints(drafts);
      const reply = await invokeManagedHardware<EndpointReply>('devices.dyblue_endpoints_save', { endpoints });
      readEndpoints(reply);
      onSaved();
    } catch (err) {
      setError(sanitizeDeviceText(errorMessage(err)));
    } finally {
      setSaving(false);
    }
  };

  return createPortal(
    <div className="modal-backdrop">
      <section className="user-modal dyblue-endpoints-modal" role="dialog" aria-modal="true" aria-labelledby="dyblue-endpoints-title"
        onKeyDown={event => { if (event.key === 'Escape' && !saving) { event.stopPropagation(); onClose(); } }}>
        <header className="modal-heading">
          <h2 id="dyblue-endpoints-title">网口设备</h2>
          <button type="button" autoFocus aria-label="关闭对话框" disabled={saving} onClick={onClose}>×</button>
        </header>
        <form className="user-form" noValidate onSubmit={event => { event.preventDefault(); void save(); }}>
          {loading && <p role="status">正在读取网口设备…</p>}
          {error && <p role="alert" className="audio-error-text">{error}</p>}
          {drafts && (
            <fieldset disabled={!canWrite || saving} className="editor-fieldset">
              <div className="dyblue-endpoints-list">
                {drafts.map((draft, index) => (
                  <div className="dyblue-endpoint-row" key={index}>
                    <label>地址 <input aria-label={`地址 ${index + 1}`} value={draft.ip} placeholder="IP 或主机名"
                      onChange={event => setDrafts(drafts.map((item, i) => i === index ? { ...item, ip: event.target.value } : item))} /></label>
                    <label>端口 <input aria-label={`端口 ${index + 1}`} value={draft.port} inputMode="numeric" placeholder={String(DEFAULT_PORT)}
                      onChange={event => setDrafts(drafts.map((item, i) => i === index ? { ...item, port: event.target.value } : item))} /></label>
                    <button type="button" className="secondary compact" aria-label={`移除地址 ${index + 1}`}
                      onClick={() => setDrafts(drafts.filter((_, i) => i !== index))}>移除</button>
                  </div>
                ))}
              </div>
              <button type="button" className="secondary compact" disabled={drafts.length >= MAX_ENDPOINTS}
                onClick={() => setDrafts([...drafts, { ip: '', port: String(DEFAULT_PORT) }])}>添加地址</button>
            </fieldset>
          )}
          <div className="modal-actions">
            <button type="button" className="secondary" disabled={saving} onClick={onClose}>取消</button>
            <button type="submit" className="primary" disabled={!drafts || !canWrite || saving}>{saving ? '保存中…' : '保存'}</button>
          </div>
        </form>
      </section>
    </div>, document.body,
  );
}
