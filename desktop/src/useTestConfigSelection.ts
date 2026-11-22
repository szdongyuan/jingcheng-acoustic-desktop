import { useCallback, useEffect, useMemo, useRef, useState, type SetStateAction } from 'react';
import { dictionary } from './analysisData';
import { errorMessage, invoke } from './backend';
import { isConfigGeneration, isTestConfigId, readTestConfigChoice, type SelectionPersistence, type TestConfigChoice } from './TestConfigSelector';

const storagePrefix = 'jingchen.workorder.config-ids.v1:';
const maxSelected = 100;
const empty: TestConfigChoice[] = [];
type Scope = { path: string | null };
type Selection = { scope: Scope; choices: TestConfigChoice[]; notice: string; stage: 'waiting' | 'restoring' | 'settled';
  source: 'initial' | 'restored' | 'session' };
type Reference = Pick<TestConfigChoice, 'config_id' | 'config_generation'>;

function savedSelection(path: string): { references: Reference[]; notice: string } {
  let raw: string | null;
  try { raw = window.localStorage.getItem(storagePrefix + path); }
  catch { return { references: [], notice: '无法读取上次选择的配置。' }; }
  if (raw === null) return { references: [], notice: '' };
  let decoded: unknown;
  try { decoded = JSON.parse(raw); }
  catch { return { references: [], notice: '保存的配置选择格式无效。' }; }
  if (!Array.isArray(decoded)) return { references: [], notice: '保存的配置选择格式无效。' };
  const entries = new Map<string, Reference>();
  for (const wire of decoded.slice(0, maxSelected)) {
    const value = dictionary(wire);
    const id = isTestConfigId(wire) ? wire : value?.config_id;
    if (!isTestConfigId(id) || entries.has(id)) continue;
    if (typeof wire === 'string') entries.set(id, { config_id: id });
    else if (isConfigGeneration(value?.config_generation)) entries.set(id, { config_id: id, config_generation: value.config_generation });
  }
  const invalid = decoded.length - entries.size;
  return { references: [...entries.values()], notice: invalid ? `已忽略 ${invalid} 个无效、重复或超限的保存配置 ID。` : '' };
}

function persist(path: string, references: readonly Reference[]) {
  const saved = references.map(({ config_id, config_generation }) => config_generation ? { config_id, config_generation } : config_id);
  window.localStorage.setItem(storagePrefix + path, JSON.stringify(saved));
}

function restoreResponse(raw: unknown, references: Reference[]) {
  const value = dictionary(raw);
  if (!value || !Array.isArray(value.choices) || !Array.isArray(value.missing) || value.choices.length + value.missing.length !== references.length) return null;
  const choices: TestConfigChoice[] = [];
  const missing: string[] = [];
  for (const { config_id: id, config_generation } of references) {
    const choice = readTestConfigChoice(value.choices[choices.length]);
    if (choice?.config_id === id && choice.config_generation === config_generation) choices.push(choice);
    else if (value.missing[missing.length] === id) missing.push(id);
    else return null;
  }
  return { choices, missing };
}

export async function resolveTestConfigSelection(references: Reference[]) {
  const generations = Object.fromEntries(references.flatMap(({ config_id, config_generation }) =>
    config_generation ? [[config_id, config_generation]] : []));
  const reply = await invoke<unknown>('test.restore_config_selection', {
    config_ids: references.map(reference => reference.config_id),
    ...(Object.keys(generations).length ? { config_generations: generations } : {}),
  });
  const result = restoreResponse(reply, references);
  if (!result) throw new Error('返回的配置与所选配置不符。');
  return result;
}

export function useTestConfigSelection(session: object | null, databasePath: string | undefined, canLookup: boolean) {
  const path = typeof databasePath === 'string' && databasePath.trim() ? databasePath : null;
  const scope = useMemo<Scope | null>(() => session ? { path } : null, [session, path]);
  const [stored, setStored] = useState<Selection | null>(null);
  const [restoreRevision, setRestoreRevision] = useState(0);
  const current = useRef<Selection | null>(null);
  const publish = useCallback((next: Selection | null) => { current.current = next; setStored(next); }, []);

  useEffect(() => {
    if ((current.current?.scope ?? null) !== scope) publish(scope ? { scope, choices: empty, notice: '', stage: 'waiting', source: 'initial' } : null);
  }, [scope, publish]);

  useEffect(() => {
    const selection = current.current;
    if (!scope?.path || !canLookup || !selection || selection.scope !== scope || selection.stage === 'settled') return;
    const saved = savedSelection(scope.path);
    if (!saved.references.length) {
      publish({ ...selection, notice: saved.notice, stage: 'settled', source: 'session' });
      return;
    }
    const pending: Selection = { ...selection, notice: saved.notice, stage: 'restoring' };
    publish(pending);
    let active = true;
    const isCurrent = () => active && current.current === pending;
    void resolveTestConfigSelection(saved.references).then(result => {
      if (!isCurrent()) return;
      const missing = result.missing.length ? `数据库中找不到配置 ID ${result.missing.join('、')}。` : '';
      publish({ ...pending, choices: result.choices, notice: saved.notice + missing, stage: 'settled',
        source: pending.source === 'initial' && !saved.notice && !result.missing.length ? 'restored' : 'session' });
    }).catch(error => {
      if (isCurrent()) publish({ ...pending, notice: `${saved.notice}无法恢复上次选择的配置。${errorMessage(error)}`, stage: 'settled', source: 'session' });
    });
    return () => { active = false; };
  }, [scope, canLookup, restoreRevision, publish]);

  const setSelected = useCallback((action: SetStateAction<TestConfigChoice[]>) => {
    const selection = current.current;
    if (!scope || !canLookup || !selection || selection.scope !== scope) return;
    const choices = typeof action === 'function' ? action(selection.choices) : action;
    if (choices === selection.choices) return;
    let notice = '';
    if (scope.path) {
      try { persist(scope.path, choices); }
      catch { notice = '本次配置选择未能保存。'; }
    }
    publish({ scope, choices, notice, stage: 'settled', source: 'session' });
  }, [scope, canLookup, publish]);

  const forgetDeletedConfig = useCallback((configId: string) => {
    const selection = current.current;
    if (!scope || !selection || selection.scope !== scope || !isTestConfigId(configId)) return;
    let notice = selection.notice;
    if (scope.path) {
      const saved = savedSelection(scope.path);
      const remaining = saved.references.filter(reference => reference.config_id !== configId);
      if (remaining.length !== saved.references.length) {
        try { persist(scope.path, remaining); }
        catch { notice = '当前配置选择已更新，无法保存到本机。'; }
      }
    }
    const choices = selection.choices.filter(choice => choice.config_id !== configId);
    if (selection.stage === 'settled') {
      publish({ ...selection, choices, notice, source: 'session' });
    } else {
      // A restore that started before deletion cannot republish that choice.
      publish({ ...selection, choices, notice, stage: 'waiting', source: 'session' });
      setRestoreRevision(revision => revision + 1);
    }
  }, [scope, publish]);

  const revalidateConfigSelection = useCallback(() => {
    const selection = current.current;
    if (!scope?.path || !selection || selection.scope !== scope) return;
    publish({ ...selection, stage: 'waiting', source: 'session' });
    setRestoreRevision(revision => revision + 1);
  }, [scope, publish]);

  const selection = stored?.scope === scope ? stored : null;
  const persistence: SelectionPersistence = { available: !!scope?.path, restoring: canLookup && selection?.stage === 'restoring', notice: selection?.notice ?? '' };
  return { selected: selection?.choices ?? empty, restoredForStartup: selection?.source === 'restored',
    setSelected, forgetDeletedConfig, revalidateConfigSelection, persistence };
}
