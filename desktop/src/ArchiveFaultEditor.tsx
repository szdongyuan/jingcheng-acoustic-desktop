import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { dictionary } from './analysisData';
import { invokeArchiveFaultTypes } from './backend';

type Judgment = 'PASS' | 'FAIL' | null;
export type ArchiveFaultVersion = {
  run_id: string;
  state: string;
  causal_revision: string;
  manual_judgment_revision: string | null;
  judgment: Judgment;
  judgment_source: string;
  fault_type: string | null;
};

export type ArchiveFaultScope =
  | { kind: 'row'; selected: readonly ArchiveFaultVersion[] }
  | { kind: 'batch'; runIds: readonly string[]; selected: readonly ArchiveFaultVersion[] };
type Target = ArchiveFaultVersion & { revision: string; fault_types: string[] };
type Choices = { targets: Target[]; faultTypes: string[] };

const good = '良品';
const genericBad = '不良';
const maxRevision = 9_223_372_036_854_775_807n;
const terminal = new Set(['SUCCEEDED', 'FAILED', 'NO_RESULT', 'CANCELED', 'INTERRUPTED']);

function scopeRunIds(scope: ArchiveFaultScope): readonly string[] {
  return scope.kind === 'batch' ? scope.runIds : scope.selected.map(record => record.run_id);
}

function validRevision(value: unknown, positive = false): value is string {
  return typeof value === 'string' && /^(?:0|[1-9]\d{0,18})$/.test(value)
    && BigInt(value) <= maxRevision && (!positive || value !== '0');
}

function readNames(value: unknown): string[] | null {
  if (!Array.isArray(value) || value[0] !== good || value.length > 33
    || !value.every(name => typeof name === 'string' && name.trim() === name && name.length > 0 && name.length <= 128)
    || new Set(value).size !== value.length) return null;
  return value;
}

function readTargets(raw: unknown, expectedIds: readonly string[]): Target[] | null {
  if (!Array.isArray(raw) || raw.length !== expectedIds.length) return null;
  const targets: Target[] = [];
  for (const [index, value] of raw.entries()) {
    const target = dictionary(value);
    const names = readNames(target?.fault_types);
    if (!target || !names || target.run_id !== expectedIds[index]
      || typeof target.revision !== 'string' || !/^[0-9a-f]{64}$/.test(target.revision)
      || typeof target.state !== 'string' || !terminal.has(target.state)
      || !validRevision(target.causal_revision)
      || (target.manual_judgment_revision !== null && !validRevision(target.manual_judgment_revision, true))
      || (target.judgment !== null && target.judgment !== 'PASS' && target.judgment !== 'FAIL')
      || typeof target.judgment_source !== 'string' || !['NONE', 'AUTOMATIC', 'MANUAL'].includes(target.judgment_source)
      || (target.fault_type !== null && typeof target.fault_type !== 'string')) return null;
    targets.push({ run_id: target.run_id, state: target.state, revision: target.revision,
      causal_revision: target.causal_revision, manual_judgment_revision: target.manual_judgment_revision,
      judgment: target.judgment, judgment_source: target.judgment_source, fault_type: target.fault_type, fault_types: names });
  }
  return targets;
}

function sameVersion(target: ArchiveFaultVersion, selected: ArchiveFaultVersion) {
  return target.state === selected.state && target.causal_revision === selected.causal_revision
    && target.manual_judgment_revision === selected.manual_judgment_revision && target.judgment === selected.judgment
    && target.judgment_source === selected.judgment_source && target.fault_type === selected.fault_type;
}

function readReceipt(raw: unknown, prior: Target[], chosen: string): Target[] | null {
  const reply = dictionary(raw);
  if (!reply || reply.outcome !== 'committed' || reply.updated !== prior.length) return null;
  const applied = readTargets(reply.targets, prior.map(target => target.run_id));
  return applied?.every((target, index) => {
    const original = prior[index];
    const manual = BigInt(original.manual_judgment_revision ?? '0');
    const causal = BigInt(original.causal_revision);
    const next = ((manual > causal ? manual : causal) + 1n).toString();
    if (target.state !== original.state || target.causal_revision !== original.causal_revision
      || target.manual_judgment_revision !== next || target.revision === original.revision
      || target.judgment_source !== 'MANUAL') return false;
    if (chosen === good) return target.judgment === 'PASS' && target.fault_type === null;
    return target.judgment === 'FAIL' && (target.fault_type === chosen || (chosen === genericBad && target.fault_type === null));
  }) ? applied : null;
}

function label(fault: string) {
  if (fault === good) return '合格（OK）';
  if (fault === genericBad) return '不良（NG）';
  return fault;
}

export function ArchiveFaultEditor({ scope, available, anchorEl, onClose, onSaved, onReadback }: {
  scope: ArchiveFaultScope;
  available: boolean;
  anchorEl?: HTMLElement | null;
  onClose: () => void;
  onSaved: (scope: ArchiveFaultScope, updated: ArchiveFaultVersion[]) => void;
  onReadback: (scope: ArchiveFaultScope, message: string) => void;
}) {
  const [choices, setChoices] = useState<Choices | null>(null);
  const [selected, setSelected] = useState('');
  const [confirming, setConfirming] = useState(false);
  const [saving, setSaving] = useState(false);
  const [problem, setProblem] = useState('');
  const popoverRef = useRef<HTMLDivElement>(null);
  const [popoverStyle, setPopoverStyle] = useState<{ top: number; left: number; minWidth: number }>({
    top: 8, left: 8, minWidth: 168,
  });
  const request = useRef<ReturnType<typeof invokeArchiveFaultTypes> | null>(null);
  const alive = useRef(false);
  const writing = useRef(false);

  const dismiss = useCallback(() => { if (!writing.current) onClose(); }, [onClose]);

  const updatePosition = useCallback(() => {
    if (scope.kind !== 'row' || !anchorEl) return;
    const rect = anchorEl.getBoundingClientRect();
    const pop = popoverRef.current;
    const popHeight = pop?.offsetHeight || 220;
    const popWidth = Math.max(pop?.offsetWidth || 180, Math.round(rect.width), 164);
    const spaceBelow = window.innerHeight - rect.bottom - 8;
    const spaceAbove = rect.top - 8;
    const openUpward = spaceBelow < popHeight && spaceAbove > spaceBelow;
    const rawTop = openUpward ? rect.top - popHeight - 4 : rect.bottom + 4;
    const top = Math.max(8, Math.min(rawTop, Math.max(8, window.innerHeight - popHeight - 8)));
    const left = Math.max(8, Math.min(rect.left, Math.max(8, window.innerWidth - popWidth - 8)));
    setPopoverStyle({ top: Math.round(top), left: Math.round(left), minWidth: Math.max(164, Math.round(rect.width)) });
  }, [anchorEl, scope.kind]);

  useLayoutEffect(() => {
    if (scope.kind !== 'row') return;
    updatePosition();
  }, [scope.kind, anchorEl, choices, problem, saving, updatePosition]);

  useEffect(() => {
    if (scope.kind !== 'row') return;
    const onPointerDown = (event: Event) => {
      if (writing.current) return;
      const target = event.target;
      if (target instanceof window.Node && (popoverRef.current?.contains(target) || anchorEl?.contains(target))) return;
      dismiss();
    };
    const reposition = () => updatePosition();
    document.addEventListener('pointerdown', onPointerDown, true);
    window.addEventListener('resize', reposition);
    window.addEventListener('scroll', reposition, true);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true);
      window.removeEventListener('resize', reposition);
      window.removeEventListener('scroll', reposition, true);
    };
  }, [scope.kind, anchorEl, dismiss, updatePosition]);

  useEffect(() => {
    alive.current = true;
    let active = true;
    const ids = scopeRunIds(scope);
    const knownById = new Map(scope.selected.map(record => [record.run_id, record]));
    request.current ??= invokeArchiveFaultTypes('runs.archive_fault_type_options', { run_ids: ids });
    void request.current.then(reply => {
      if (!active) return;
      if (!reply.ok) { setProblem(reply.error.message); return; }
      const value = dictionary(reply.value);
      const targets = readTargets(value?.targets, ids);
      const faultTypes = readNames(value?.fault_types);
      if (!targets || !faultTypes || !faultTypes.every(name => targets.every(target => target.fault_types.includes(name)))) {
        setProblem('无法核对所选运行的故障类型。');
        return;
      }
      if (targets.some(target => {
        const known = knownById.get(target.run_id);
        return known ? !sameVersion(target, known) : false;
      })) {
        onReadback(scope, '所选运行已变化，请核对刷新的记录后重新选择。');
        return;
      }
      setChoices({ targets, faultTypes });
    });
    return () => { active = false; alive.current = false; };
  }, [onReadback, scope]);

  async function submit(fault: string) {
    if (!available || !choices?.faultTypes.includes(fault) || writing.current) return;
    writing.current = true;
    setSaving(true);
    setProblem('');
    try {
      const reply = await invokeArchiveFaultTypes('runs.archive_update_fault_type', {
        targets: choices.targets.map(({ run_id, revision }) => ({ run_id, revision })), fault_type: fault,
      });
      if (!alive.current) return;
      if (!reply.ok) {
        if (reply.error.requestMayHaveBeenSent || reply.error.code === 'ARCHIVE_FAULT_TYPE_COMMIT_UNCERTAIN'
          || reply.error.code === 'COMMIT_UNCERTAIN') {
          onReadback(scope, '故障类型保存结果待核对，请检查刷新的运行记录。');
        } else if (reply.error.code === 'ARCHIVE_FAULT_TYPE_STALE' || reply.error.code === 'NOT_FOUND') {
          onReadback(scope, reply.error.message);
        } else {
          setProblem(reply.error.message);
        }
        return;
      }
      const applied = readReceipt(reply.value, choices.targets, fault);
      if (applied) onSaved(scope, applied);
      else onReadback(scope, '故障类型保存回执待核对，请检查刷新的运行记录。');
    } finally {
      writing.current = false;
      if (alive.current) setSaving(false);
    }
  }

  const content = <>
    {!choices && !problem && <p role="status">正在核对可用的故障类型…</p>}
    {problem && <p role="alert" className="error-banner">{problem}</p>}
    {saving && <p role="status">正在保存故障类型…</p>}
  </>;
  if (scope.kind === 'row') {
    const target = choices?.targets[0];
    const current = target?.judgment === 'PASS' ? good : target?.judgment === 'FAIL' ? target.fault_type || genericBad : null;
    return createPortal(<div ref={popoverRef}
      className="develop-archive-row-fault develop-archive-row-fault-popover"
      style={{ top: `${popoverStyle.top}px`, left: `${popoverStyle.left}px`, minWidth: `${popoverStyle.minWidth}px` }}
      role="group" aria-label="选择本条故障类型"
      onKeyDown={event => { if (event.key === 'Escape') { event.stopPropagation(); dismiss(); } }}>
      {content}
      {choices && <div className="develop-archive-fault-options">
        {choices.faultTypes.map(fault => <button key={fault} className="secondary compact" type="button"
          disabled={!available || saving || fault === current} onClick={() => void submit(fault)}>{label(fault)}</button>)}
      </div>}
      <button className="secondary compact" type="button" autoFocus disabled={saving} onClick={dismiss}>取消</button>
    </div>, document.body);
  }

  return createPortal(<div className="modal-backdrop"><section className="user-modal develop-archive-player" role="dialog"
    aria-modal="true" aria-labelledby="archive-fault-dialog-title"
    onKeyDown={event => { if (event.key === 'Escape') { event.stopPropagation(); dismiss(); } }}>
    <header className="modal-heading"><h2 id="archive-fault-dialog-title">批量修改故障类型</h2></header>
    <div className="develop-archive-dialog-content develop-archive-batch-fault">
      {content}
      {choices && (confirming ? <p>将所选 {scopeRunIds(scope).length} 条记录修改为「{label(selected)}」。</p> :
        <label>故障类型<select aria-label="批量故障类型" value={selected} disabled={!available || saving}
          onChange={event => setSelected(event.target.value)}>
          <option value="">请选择</option>
          {choices.faultTypes.map(fault => <option key={fault} value={fault}>{label(fault)}</option>)}
        </select></label>)}
      <div className="modal-actions">
        <button className="secondary" type="button" autoFocus disabled={saving} onClick={dismiss}>取消</button>
        {choices && <button className="primary" type="button" disabled={!available || saving || !selected}
          onClick={() => { if (confirming) void submit(selected); else setConfirming(true); }}>{confirming ? '确认修改' : '修改'}</button>}
      </div>
    </div>
  </section></div>, document.body);
}
