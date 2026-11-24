import { useEffect, useRef, useState, type Dispatch, type FormEvent, type SetStateAction } from 'react';
import { errorMessage, invoke } from './backend';

export type TestConfigChoice = { config_id: string; config_name: string; config_generation?: string };
type ChoicePage = { choices: TestConfigChoice[]; next_cursor: string | null; scanned: number };

export function isTestConfigId(value: unknown): value is string {
  if (typeof value !== 'string' || value.length > 20 || !/^(0|-[1-9]\d*|[1-9]\d*)$/.test(value)) return false;
  try { const number = BigInt(value); return number >= -(1n << 63n) && number <= (1n << 63n) - 1n; }
  catch { return false; }
}

export function readTestConfigChoice(value: unknown): TestConfigChoice | null {
  if (!value || typeof value !== 'object') return null;
  const { config_id, config_name, config_generation } = value as Record<string, unknown>;
  if (!isTestConfigId(config_id) || typeof config_name !== 'string' || config_name.length > 4096 || config_name.includes('\0')) return null;
  if (config_generation === undefined) return { config_id, config_name };
  return isConfigGeneration(config_generation) ? { config_id, config_name, config_generation } : null;
}

export function isConfigGeneration(value: unknown): value is string {
  return typeof value === 'string' && /^[a-f0-9]{32}$/.test(value);
}

function sameConfig(left: TestConfigChoice, right: TestConfigChoice) {
  return left.config_id === right.config_id && left.config_generation === right.config_generation;
}

function readPage(value: unknown, cursor: string | null): ChoicePage {
  if (!value || typeof value !== 'object') throw new Error('配置列表响应无效');
  const page = value as Record<string, unknown>;
  if (!Array.isArray(page.choices) || page.choices.length > 20 || !Number.isInteger(page.scanned)
    || (page.scanned as number) < page.choices.length || (page.scanned as number) > 500
    || !(page.next_cursor === null || isTestConfigId(page.next_cursor))) throw new Error('配置列表响应无效');
  let previous = cursor === null ? null : BigInt(cursor);
  const choices: TestConfigChoice[] = [];
  for (const value of page.choices) {
    const choice = readTestConfigChoice(value);
    if (!choice) throw new Error('配置列表响应无效');
    const current = BigInt(choice.config_id);
    if (previous !== null && current <= previous) throw new Error('配置列表顺序无效');
    previous = current;
    choices.push(choice);
  }
  if (page.next_cursor !== null) {
    const next = BigInt(page.next_cursor as string);
    if ((cursor !== null && next <= BigInt(cursor)) || (previous !== null && next < previous)) throw new Error('配置翻页位置无效');
  }
  return { choices, next_cursor: page.next_cursor as string | null, scanned: page.scanned as number };
}

export type SelectionPersistence = { restoring: boolean; notice: string; available: boolean };

export function TestConfigSelector({ canLookup, selected, setSelected, persistence, presentation = 'sidebar', selectionDisabled = false }: {
  canLookup: boolean; selected: TestConfigChoice[]; setSelected: Dispatch<SetStateAction<TestConfigChoice[]>>;
  persistence?: SelectionPersistence;
  presentation?: 'sidebar' | 'production';
  selectionDisabled?: boolean;
}) {
  const [draft, setDraft] = useState('');
  const [search, setSearch] = useState('');
  const [cursor, setCursor] = useState<string | null>(null);
  const [previous, setPrevious] = useState<(string | null)[]>([]);
  const [historyLimited, setHistoryLimited] = useState(false);
  const [revision, setRevision] = useState(0);
  const [page, setPage] = useState<ChoicePage | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [selectionError, setSelectionError] = useState('');
  const dragSource = useRef<string | null>(null);
  const production = presentation === 'production';
  const canEdit = canLookup && !selectionDisabled;
  useEffect(() => {
    let active = true;
    setPage(null); setError('');
    if (!canLookup) { setBusy(false); return () => { active = false; }; }
    setBusy(true);
    invoke<unknown>('test.config_choices', { search, cursor, page_size: 20 })
      .then(value => { if (active) setPage(readPage(value, cursor)); })
      .catch(err => { if (active) { setPage(null); setError(errorMessage(err)); } })
      .finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [canLookup, search, cursor, revision]);
  useEffect(() => {
    if (!canEdit || !page) return;
    const shown = new Map(page.choices.map(choice => [choice.config_id, choice]));
    const replaced = (selected: TestConfigChoice) => {
      const choice = shown.get(selected.config_id);
      return choice !== undefined && !sameConfig(selected, choice);
    };
    if (selected.some(replaced)) {
      setSelectionError('已移除被替换的配置，请重新选择。');
      setSelected(items => items.filter(item => !replaced(item)));
    }
  }, [canEdit, page, selected, setSelected]);
  function applySearch(event: FormEvent) {
    event.preventDefault();
    if (!canEdit) return;
    setPage(null); setBusy(true); setSearch(draft.trim()); setCursor(null); setPrevious([]); setHistoryLimited(false);
    setRevision(value => value + 1);
  }
  function toggle(choice: TestConfigChoice) {
    if (!canEdit) return;
    setSelectionError('');
    if (!selected.some(item => item.config_id === choice.config_id) && selected.length >= 100) {
      setSelectionError('最多选择 100 个配置。'); return;
    }
    setSelected(items => {
      if (items.some(item => sameConfig(item, choice))) return items.filter(item => !sameConfig(item, choice));
      if (items.some(item => item.config_id === choice.config_id)) return items.map(item => item.config_id === choice.config_id ? choice : item);
      return items.length >= 100 ? items : [...items, choice];
    });
  }
  function move(configId: string, step: number) {
    if (!canEdit || !step) return;
    setSelected(items => {
      const index = items.findIndex(item => item.config_id === configId);
      const target = index + step;
      if (index < 0 || target < 0 || target >= items.length) return items;
      const next = [...items];
      const [moved] = next.splice(index, 1);
      next.splice(target, 0, moved);
      return next;
    });
  }
  const next = () => {
    if (!page?.next_cursor) return;
    setPage(null); setBusy(true);
    if (previous.length >= 100) setHistoryLimited(true);
    setPrevious(items => [...items.slice(-99), cursor]); setCursor(page.next_cursor);
  };
  const back = () => {
    if (!previous.length) return;
    setPage(null); setBusy(true); setCursor(previous[previous.length - 1]); setPrevious(items => items.slice(0, -1));
  };
  const choices = page?.choices ?? [];
  const choiceLabel = (choice: TestConfigChoice, checked: boolean) => <label className="test-config-choice" data-config-id={choice.config_id}>
    <input type="checkbox" checked={checked} disabled={!canEdit} onChange={() => toggle(choice)} />
    <span>{choice.config_name || '（名称为空）'}{!production && <small> （ID {choice.config_id}）</small>}</span>
  </label>;
  return <div className="test-config-selector">
    <form className="test-config-search" onSubmit={applySearch}>
      <input type="search" aria-label="搜索配置名称" placeholder="搜索配置名称" value={draft} maxLength={256} disabled={!canEdit} onChange={event => setDraft(event.target.value)} />
      <button type="submit" className="secondary compact" disabled={!canEdit}>搜索</button>
    </form>
    <div className="test-config-list" aria-label="可选配置">
      {production && selected.map((choice, index) => <div className="production-config-choice selected" key={choice.config_id}
        draggable={canEdit} onDragStart={event => {
          dragSource.current = choice.config_id;
          event.dataTransfer.effectAllowed = 'move';
          event.dataTransfer.setData('text/plain', choice.config_id);
        }} onDragEnd={() => { dragSource.current = null; }} onDragOver={event => {
          if (canEdit && dragSource.current) event.preventDefault();
        }} onDrop={event => {
          if (!canEdit || !dragSource.current) return;
          event.preventDefault();
          const sourceIndex = selected.findIndex(item => item.config_id === dragSource.current);
          if (sourceIndex !== -1) move(selected[sourceIndex].config_id, index - sourceIndex);
          dragSource.current = null;
        }}>
        {choiceLabel(choice, true)}
        {index === 0 && <span className="primary-config-badge">首选</span>}
        <button type="button" aria-label={`上移 ${choice.config_name || choice.config_id}`} disabled={!canEdit || index === 0} onClick={() => move(choice.config_id, -1)}>↑</button>
        <button type="button" aria-label={`下移 ${choice.config_name || choice.config_id}`} disabled={!canEdit || index === selected.length - 1} onClick={() => move(choice.config_id, 1)}>↓</button>
      </div>)}
      {busy && <p>正在读取配置…</p>}
      {!busy && error && <p className="statistics-error" role="alert">读取配置失败：{error}</p>}
      {!busy && !error && page?.choices.length === 0 && <p>{page.next_cursor ? '本批没有匹配项，可继续查找下一批。' : '没有匹配的配置。'}</p>}
      {!busy && choices.map(choice => {
        const checked = selected.some(item => sameConfig(item, choice));
        return production && checked ? null : <div key={choice.config_id} className={production ? 'production-config-choice' : undefined}>{choiceLabel(choice, checked)}</div>;
      })}
      {!canLookup && <p>配置查询已暂停，等候录音空闲和数据库可用。</p>}
    </div>
    {(!production || previous.length > 0 || page?.next_cursor) && <div className="test-config-pagination"><button type="button" className="secondary compact" disabled={!canEdit || busy || !previous.length} onClick={back}>上一批</button><button type="button" className="secondary compact" disabled={!canEdit || busy || !page?.next_cursor} onClick={next}>下一批</button></div>}
    {historyLimited && <p className="disabled-hint">仅保留最近 100 批的返回位置。</p>}
    {selectionError && <p className="statistics-error" role="alert">{selectionError}</p>}
    {!production && <div className="test-config-selection"><span>已选 {selected.length} 项</span>
      <div className="test-config-selected-list">{selected.map((choice, index) => <div className="test-config-selected" key={choice.config_id}>
        <span>{choice.config_name || '（名称为空）'}（ID {choice.config_id}）{page?.choices.some(item => item.config_id === choice.config_id && item.config_name !== choice.config_name) && <strong className="test-config-stale"> 名称已变化，请移除后重新选择</strong>}</span>
        <button type="button" aria-label={`上移 ${choice.config_name || choice.config_id}`} disabled={!canLookup || index === 0} onClick={() => move(choice.config_id, -1)}>↑</button>
        <button type="button" aria-label={`下移 ${choice.config_name || choice.config_id}`} disabled={!canLookup || index === selected.length - 1} onClick={() => move(choice.config_id, 1)}>↓</button>
        <button type="button" aria-label={`移除 ${choice.config_name || choice.config_id}`} disabled={!canLookup} onClick={() => toggle(choice)}>×</button>
      </div>)}</div>
    </div>}
    {persistence?.restoring && <p className="disabled-hint" role="status">正在恢复上次选择的配置…</p>}
    {persistence?.notice && <p className="statistics-error test-config-persistence" role="status">{persistence.notice}</p>}
    {!persistence?.available && <p className="disabled-hint">选择仅用于当前会话。</p>}
  </div>;
}
