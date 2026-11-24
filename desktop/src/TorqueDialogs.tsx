import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { dictionary } from './analysisData';
import { invokePlcSettings, retryReadOnBackendBusy } from './backend';

type TorqueRule = {
  id: number;
  rule_type: 'model' | 'sn';
  match_value: string;
  torque_value: number;
  updated_time: string;
};

export function TorqueConfigDialog({ plcId, plcName, disabled, onClose, onSaved }: {
  plcId: string;
  plcName: string;
  disabled: boolean;
  onClose: () => void;
  onSaved: (message: string) => void;
}) {
  const [enabled, setEnabled] = useState(false);
  const [offset, setOffset] = useState('');
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    let active = true;
    setLoading(true);
    setError('');
    void retryReadOnBackendBusy(() => invokePlcSettings('plc.torque_config_get', { plc_id: plcId }),
      { isActive: () => active }).then(reply => {
      if (!reply || !active) return;
      setLoading(false);
      if (!reply.ok) {
        setError(reply.error.message);
        return;
      }
      const value = dictionary(reply.value);
      setEnabled(value?.enabled === true);
      setOffset(typeof value?.torque_offset === 'string' ? value.torque_offset : '');
    });
    return () => { active = false; };
  }, [plcId]);

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (disabled || loading || saving) return;
    setSaving(true);
    setError('');
    const reply = await invokePlcSettings('plc.torque_config_save', {
      plc_id: plcId,
      enabled,
      torque_offset: offset.trim() || null,
    });
    setSaving(false);
    if (!reply.ok) {
      setError(reply.error.message);
      return;
    }
    onSaved(`PLC ${plcName || plcId} 扭矩设置已保存。`);
  }

  return <div className="modal-backdrop">
    <section className="user-modal plc-profile-modal" role="dialog" aria-modal="true" aria-labelledby="torque-config-title">
      <header className="modal-heading">
        <h2 id="torque-config-title">PLC 扭矩读取配置 · {plcName || `ID ${plcId}`}</h2>
        <button type="button" aria-label="关闭" disabled={saving} onClick={onClose}>×</button>
      </header>
      <form className="user-form" onSubmit={handleSubmit}>
        {loading && <p role="status">正在读取扭矩设置…</p>}
        {error && <p className="error-banner" role="alert">{error}</p>}
        <label className="checkbox-label">
          <input type="checkbox" checked={enabled} disabled={disabled || loading || saving}
            onChange={event => setEnabled(event.target.checked)} />
          启用该工位扭矩读取（S7 REAL）
        </label>
        <label>
          扭矩字节地址（REAL，4 字节）
          <input value={offset} inputMode="numeric" placeholder="例如 120"
            disabled={disabled || loading || saving}
            onChange={event => setOffset(event.target.value)} />
        </label>
        <p className="disabled-hint">若 PLC 读出扭矩为 0.0，将按“扭矩规则”依次匹配 SN 和产品型号并回写该地址。</p>
        <div className="modal-actions">
          <button type="button" className="secondary" disabled={saving} onClick={onClose}>取消</button>
          <button type="submit" className="primary" disabled={disabled || loading || saving}>
            {saving ? '保存中…' : '保存扭矩设置'}
          </button>
        </div>
      </form>
    </section>
  </div>;
}

export function TorqueRulesDialog({ disabled, onClose }: {
  disabled: boolean;
  onClose: () => void;
}) {
  const [rules, setRules] = useState<TorqueRule[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [editingId, setEditingId] = useState<number | null>(null);
  const [ruleType, setRuleType] = useState<'model' | 'sn'>('model');
  const [matchValue, setMatchValue] = useState('');
  const [torqueValue, setTorqueValue] = useState('');

  const mounted = useRef(false);
  const readSequence = useRef(0);
  const reload = useCallback(async () => {
    if (!mounted.current) return;
    const sequence = ++readSequence.current;
    const isActive = () => mounted.current && readSequence.current === sequence;
    setLoading(true);
    setError('');
    const reply = await retryReadOnBackendBusy(() => invokePlcSettings('plc.torque_rules_list'), { isActive });
    if (!reply || !isActive()) return;
    setLoading(false);
    if (!reply.ok) {
      setError(reply.error.message);
      return;
    }
    const raw = dictionary(reply.value)?.rules;
    if (!Array.isArray(raw)) {
      setError('后端返回的扭矩规则列表无效。');
      return;
    }
    const parsed: TorqueRule[] = [];
    for (const item of raw) {
      const row = dictionary(item);
      if (row && typeof row.id === 'number' && (row.rule_type === 'model' || row.rule_type === 'sn')
        && typeof row.match_value === 'string' && typeof row.torque_value === 'number') {
        parsed.push({
          id: row.id,
          rule_type: row.rule_type,
          match_value: row.match_value,
          torque_value: row.torque_value,
          updated_time: typeof row.updated_time === 'string' ? row.updated_time : '',
        });
      }
    }
    setRules(parsed);
  }, []);

  useEffect(() => {
    mounted.current = true;
    void reload();
    return () => { mounted.current = false; };
  }, [reload]);

  function resetForm() {
    setEditingId(null);
    setRuleType('model');
    setMatchValue('');
    setTorqueValue('');
  }

  async function saveRule(event: FormEvent) {
    event.preventDefault();
    if (disabled || busy) return;
    const numeric = Number(torqueValue.trim());
    if (!matchValue.trim() || !Number.isFinite(numeric) || numeric <= 0) {
      setError('请输入有效的匹配值和大于 0 的扭矩数值。');
      return;
    }
    setBusy(true);
    setError('');
    setNotice('');
    const reply = await invokePlcSettings('plc.torque_rule_save', {
      ...(editingId !== null ? { id: editingId } : {}),
      rule_type: ruleType,
      match_value: matchValue.trim(),
      torque_value: numeric,
    });
    setBusy(false);
    if (!reply.ok) {
      setError(reply.error.message);
      return;
    }
    setNotice(editingId !== null ? '扭矩规则已更新。' : '扭矩规则已新增。');
    resetForm();
    await reload();
  }

  async function deleteRule(id: number) {
    if (disabled || busy) return;
    setBusy(true);
    setError('');
    setNotice('');
    const reply = await invokePlcSettings('plc.torque_rule_delete', { id });
    setBusy(false);
    if (!reply.ok) {
      setError(reply.error.message);
      return;
    }
    if (editingId === id) resetForm();
    setNotice('扭矩规则已删除。');
    await reload();
  }

  return <div className="modal-backdrop">
    <section className="user-modal plc-profile-modal" role="dialog" aria-modal="true" aria-labelledby="torque-rules-title">
      <header className="modal-heading">
        <h2 id="torque-rules-title">扭矩回写规则表（当 PLC 读数为 0 时匹配）</h2>
        <button type="button" aria-label="关闭" disabled={busy} onClick={onClose}>×</button>
      </header>
      <div className="user-form">
        {loading && <p role="status">正在加载扭矩规则…</p>}
        {error && <p className="error-banner" role="alert">{error}</p>}
        {notice && <p role="status">{notice}</p>}
        <form className="plc-profile-grid" onSubmit={saveRule}>
          <label>匹配类型
            <select value={ruleType} disabled={disabled || busy}
              onChange={event => setRuleType(event.target.value === 'sn' ? 'sn' : 'model')}>
              <option value="model">产品型号 (model)</option>
              <option value="sn">SN 码 (sn)</option>
            </select>
          </label>
          <label>匹配值
            <input value={matchValue} disabled={disabled || busy} placeholder="型号或 SN"
              onChange={event => setMatchValue(event.target.value)} />
          </label>
          <label>目标扭矩 (N·m)
            <input value={torqueValue} inputMode="decimal" disabled={disabled || busy} placeholder="例如 18.5"
              onChange={event => setTorqueValue(event.target.value)} />
          </label>
          <div className="record-actions">
            <button type="submit" className="primary compact" disabled={disabled || busy}>
              {editingId !== null ? '更新规则' : '新增规则'}
            </button>
            {editingId !== null && <button type="button" className="secondary compact" disabled={busy} onClick={resetForm}>取消编辑</button>}
          </div>
        </form>
        <div className="table-wrap">
          <table aria-label="扭矩规则列表">
            <thead><tr><th>类型</th><th>匹配值</th><th>目标扭矩 (N·m)</th><th>操作</th></tr></thead>
            <tbody>
              {rules.map(rule => <tr key={rule.id}>
                <td>{rule.rule_type === 'sn' ? 'SN' : '型号'}</td>
                <td>{rule.match_value}</td>
                <td>{rule.torque_value.toFixed(2)}</td>
                <td>
                  <button type="button" className="secondary compact" disabled={disabled || busy}
                    onClick={() => { setEditingId(rule.id); setRuleType(rule.rule_type); setMatchValue(rule.match_value); setTorqueValue(String(rule.torque_value)); }}>
                    编辑
                  </button>{' '}
                  <button type="button" className="secondary compact" disabled={disabled || busy}
                    onClick={() => void deleteRule(rule.id)}>
                    删除
                  </button>
                </td>
              </tr>)}
              {rules.length === 0 && !loading && <tr><td colSpan={4}>暂无扭矩规则。</td></tr>}
            </tbody>
          </table>
        </div>
        <div className="modal-actions">
          <button type="button" className="secondary" disabled={busy} onClick={onClose}>关闭</button>
        </div>
      </div>
    </section>
  </div>;
}
