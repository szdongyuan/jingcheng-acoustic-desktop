import { useEffect, useRef, useState } from 'react';
import { errorMessage } from './backend';
import { TestConfigSelector, type SelectionPersistence, type TestConfigChoice } from './TestConfigSelector';
import { resolveTestConfigSelection } from './useTestConfigSelection';

export type ProductionConfigSelection = {
  selected: TestConfigChoice[];
  apply: (choices: TestConfigChoice[]) => void;
  available: boolean;
  persistence: SelectionPersistence;
};

export function ProductionConfigDialog({ selection, onClose }: {
  selection: ProductionConfigSelection;
  onClose: () => void;
}) {
  const [draft, setDraft] = useState(() => [...selection.selected]);
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState('');
  const dialog = useRef<HTMLElement>(null);
  const alive = useRef(false);
  const pending = useRef(false);
  const available = useRef(selection.available);
  available.current = selection.available;

  useEffect(() => {
    alive.current = true;
    const search = dialog.current?.querySelector<HTMLInputElement>('input[type="search"]:enabled');
    (search ?? dialog.current)?.focus();
    return () => { alive.current = false; };
  }, []);

  async function confirm() {
    if (!available.current || pending.current || !draft.length) return;
    pending.current = true;
    setChecking(true);
    setError('');
    try {
      const { choices, missing } = await resolveTestConfigSelection(draft);
      if (!alive.current) return;
      if (!available.current) throw new Error('测试状态已变化，请在空闲时确认配置。');
      if (missing.length) {
        setDraft(choices);
        throw new Error('有配置已删除或替换，请核对剩余选择后再确认。');
      }
      selection.apply(choices);
      onClose();
    } catch (failure) {
      if (alive.current) setError(errorMessage(failure));
    } finally {
      pending.current = false;
      if (alive.current) setChecking(false);
    }
  }

  return <div className="modal-backdrop"><section className="user-modal production-config-modal" role="dialog"
    aria-modal="true" aria-labelledby="production-config-title" tabIndex={-1} ref={dialog}
    onKeyDown={event => { if (event.key === 'Escape' && !checking) onClose(); }}>
    <header className="modal-heading"><h2 id="production-config-title">配置选择</h2>
      <button type="button" aria-label="关闭" disabled={checking} onClick={onClose}>×</button></header>
    <div className="production-config-content">
      <p>勾选生产使用的配置。拖拽或用方向按钮调整顺序，第一项为首选。</p>
      <TestConfigSelector presentation="production" canLookup={selection.available} selectionDisabled={checking} selected={draft}
        setSelected={setDraft} persistence={selection.persistence} />
      {error && <p className="statistics-error" role="alert">{error}</p>}
      <div className="modal-actions">
        <button type="button" className="secondary" disabled={checking} onClick={onClose}>取消</button>
        <button type="button" className="primary" disabled={!selection.available || checking || !draft.length}
          onClick={() => void confirm()}>{checking ? '正在核对…' : '确定'}</button>
      </div>
    </div>
  </section></div>;
}
