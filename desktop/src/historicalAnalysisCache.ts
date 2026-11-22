import { useEffect, useMemo, useState, useSyncExternalStore } from 'react';
import { errorMessage, invoke } from './backend';
import {
  parseDevelopHistoricalDashboard, type DevelopHistoricalDashboard, type HistoricalDashboardSelection,
} from './developHistoricalDashboard';

type Loader = (selection: HistoricalDashboardSelection) => Promise<unknown>;
type Entry = { key: string; snapshot: DevelopHistoricalDashboard; lastUsed: number };
type Pending = {
  key: string;
  token: symbol;
  result: Promise<DevelopHistoricalDashboard | null>;
  lastUsed: number;
  activeReaders: (() => boolean)[];
};
const capacity = 10;

function selectionKey(selection: HistoricalDashboardSelection) {
  return JSON.stringify([
    selection.runId, selection.configId, selection.causalRevision, selection.manualRevision, selection.successfulAttemptId,
  ]);
}

function loadDashboard(selection: HistoricalDashboardSelection) {
  const { runId, configId, causalRevision, manualRevision, successfulAttemptId } = selection;
  return invoke<unknown>('runs.historical_dashboard', { run_id: runId, config_id: configId, expected: {
    causal_revision: causalRevision, manual_judgment_revision: manualRevision,
    latest_successful_attempt_id: successfulAttemptId,
  } });
}

/** Created by the application for one authenticated database scope. */
export class HistoricalAnalysisCache {
  private readonly entries = new Map<string, Entry>();
  private readonly pending = new Map<string, Pending>();
  private readonly listeners = new Set<() => void>();
  private invalidationVersion = 0;
  private lastUse = 0;

  constructor(private readonly load: Loader = loadDashboard) {}

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  };

  version = () => this.invalidationVersion;

  clear() {
    this.entries.clear();
    this.pending.clear();
    this.notifyInvalidation();
  }

  invalidate(runIds: string | readonly string[]) {
    for (const runId of typeof runIds === 'string' ? [runIds] : runIds) {
      this.entries.delete(runId);
      this.pending.delete(runId);
    }
    this.notifyInvalidation();
  }

  private notifyInvalidation() {
    this.invalidationVersion += 1;
    for (const listener of this.listeners) listener();
  }

  peek(selection: HistoricalDashboardSelection): DevelopHistoricalDashboard | null {
    const entry = this.entries.get(selection.runId);
    return entry?.key === selectionKey(selection) ? entry.snapshot : null;
  }

  read(selection: HistoricalDashboardSelection, activeReader: () => boolean = () => true): Promise<DevelopHistoricalDashboard | null> {
    const { runId } = selection;
    const key = selectionKey(selection);
    const lastUsed = ++this.lastUse;
    const cached = this.entries.get(runId);
    if (cached?.key === key) {
      cached.lastUsed = lastUsed;
      return Promise.resolve(cached.snapshot);
    }
    const current = this.pending.get(runId);
    if (current?.key === key) {
      current.lastUsed = lastUsed;
      current.activeReaders = [...current.activeReaders.filter(reader => reader()), activeReader];
      return current.result;
    }
    // A different revision of this run must not receive a late older result.
    this.entries.delete(runId);
    const expected = { ...selection };
    const token = Symbol();
    const result = Promise.resolve().then(() => this.resolve(runId, token, expected));
    this.pending.set(runId, { key, token, result, lastUsed, activeReaders: [activeReader] });
    return result;
  }

  private async resolve(runId: string, token: symbol, expected: HistoricalDashboardSelection): Promise<DevelopHistoricalDashboard | null> {
    const current = () => {
      const pending = this.pending.get(runId);
      return pending?.token === token ? pending : undefined;
    };
    const canRequest = () => current()?.activeReaders.some(reader => reader()) === true;
    try {
      for (let retry = 0; canRequest(); retry += 1) {
        try {
          const reply = await this.load(expected);
          const pending = current();
          if (!pending) return null;
          const snapshot = parseDevelopHistoricalDashboard(reply, expected);
          if (!snapshot) throw new Error('历史结果与所选运行不一致。');
          if (snapshot.resultState === 'saved' && snapshot.chartsState === 'saved') {
            this.entries.set(runId, { key: pending.key, snapshot, lastUsed: pending.lastUsed });
            if (this.entries.size > capacity) {
              let leastRecent = runId;
              let oldestUse = pending.lastUsed;
              for (const [id, entry] of this.entries) {
                if (entry.lastUsed < oldestUse) {
                  leastRecent = id;
                  oldestUse = entry.lastUsed;
                }
              }
              this.entries.delete(leastRecent);
            }
          }
          return snapshot;
        } catch (failure) {
          if (!canRequest()) return null;
          const message = errorMessage(failure);
          if (retry >= 2 || (!message.includes('已有后台查询或判定正在执行') && !message.includes('历史图表读取已取消'))) {
            throw failure;
          }
          await new Promise(resolve => setTimeout(resolve, 150 * (retry + 1)));
        }
      }
      return null;
    } finally {
      if (current()) this.pending.delete(runId);
    }
  }
}

export function useHistoricalAnalysis(selection: HistoricalDashboardSelection, available: boolean, shared?: HistoricalAnalysisCache) {
  const cache = useMemo(() => shared ?? new HistoricalAnalysisCache(), [shared]);
  const version = useSyncExternalStore(cache.subscribe, cache.version, cache.version);
  const key = selectionKey(selection);
  const [result, setResult] = useState<{
    cache: HistoricalAnalysisCache; version: number; key: string; snapshot: DevelopHistoricalDashboard | null; error: string;
  } | null>(null);
  const { runId, configId, causalRevision, manualRevision, successfulAttemptId } = selection;

  useEffect(() => {
    if (!available) return;
    let active = true;
    const expected = { runId, configId, causalRevision, manualRevision, successfulAttemptId };
    void cache.read(expected, () => active && cache.version() === version).then(snapshot => {
      if (active && snapshot && cache.version() === version) setResult({ cache, version, key, snapshot, error: '' });
    }).catch(error => {
      if (active && cache.version() === version) setResult({ cache, version, key, snapshot: null, error: errorMessage(error) });
    });
    return () => { active = false; };
  }, [available, cache, key, version, runId, configId, causalRevision, manualRevision, successfulAttemptId]);

  const current = available && result?.cache === cache && result.key === key && result.version === version ? result : null;
  return {
    snapshot: available ? cache.peek(selection) ?? current?.snapshot ?? null : null,
    error: current?.error ?? '',
    retry: () => cache.invalidate(runId),
  };
}
