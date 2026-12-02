import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { errorMessage, invoke, isBackendBusyError } from './backend';
import {
  parseDevelopHistoricalDashboard, type DevelopHistoricalDashboard, type HistoricalDashboardSelection,
} from './developHistoricalDashboard';

export type StaleSelectionHandler = (selection: HistoricalDashboardSelection, reason: 'missing' | 'revision') => void | Promise<void>;

type Loader = (selection: HistoricalDashboardSelection) => Promise<unknown>;
type Entry = { key: string; contentKey: string; snapshot: DevelopHistoricalDashboard; lastUsed: number };
type Pending = {
  key: string;
  token: symbol;
  result: Promise<DevelopHistoricalDashboard | null>;
  lastUsed: number;
  activeReaders: (() => boolean)[];
  foreground: boolean;
};
type PrefetchItem = { selection: HistoricalDashboardSelection; isActive: () => boolean };

const maxPrefetchQueue = 6;
const prefetchSpacingMs = 80;
const prefetchDeferMs = 120;
const maxPrefetchDeferRetries = 20;

export function selectionKey(selection: HistoricalDashboardSelection): string;
export function selectionKey(selection: HistoricalDashboardSelection | null): string | null;
export function selectionKey(selection: HistoricalDashboardSelection | null) {
  return selection && JSON.stringify([
    selection.runId, selection.configId, selection.causalRevision, selection.manualRevision, selection.successfulAttemptId,
  ]);
}

function contentKey(selection: HistoricalDashboardSelection) {
  return JSON.stringify([
    selection.runId, selection.configId, selection.causalRevision, selection.successfulAttemptId,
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
  private foregroundInFlight = 0;
  private prefetchQueue: PrefetchItem[] = [];
  private prefetchTimer: ReturnType<typeof setTimeout> | null = null;
  private prefetchRunning = false;
  private prefetchDeferRetries = 0;

  constructor(private readonly load: Loader = loadDashboard, private readonly capacity = 10) {}

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  };

  version = () => this.invalidationVersion;

  private releaseForeground(pending: Pending | undefined) {
    if (pending?.foreground) {
      pending.foreground = false;
      this.foregroundInFlight = Math.max(0, this.foregroundInFlight - 1);
    }
  }

  private stopPrefetch() {
    this.prefetchQueue = [];
    this.prefetchDeferRetries = 0;
    if (this.prefetchTimer !== null) {
      clearTimeout(this.prefetchTimer);
      this.prefetchTimer = null;
    }
  }

  clear() {
    this.stopPrefetch();
    for (const pending of this.pending.values()) this.releaseForeground(pending);
    this.entries.clear();
    this.pending.clear();
    this.foregroundInFlight = 0;
    this.notifyInvalidation();
  }

  invalidate(runIds: string | readonly string[]) {
    const targetIds = new Set(typeof runIds === 'string' ? [runIds] : runIds);
    this.prefetchQueue = this.prefetchQueue.filter(item => !targetIds.has(item.selection.runId));
    if (this.prefetchQueue.length === 0 && this.prefetchTimer !== null) {
      clearTimeout(this.prefetchTimer);
      this.prefetchTimer = null;
    }
    for (const runId of targetIds) {
      this.entries.delete(runId);
      this.releaseForeground(this.pending.get(runId));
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

  promoteManualJudgment(
    next: HistoricalDashboardSelection,
    judgment: 'PASS' | 'FAIL' | null,
    faultType: string | null,
  ): boolean {
    const cached = this.entries.get(next.runId);
    if (!cached || cached.contentKey !== contentKey(next)
      || cached.snapshot.resultState !== 'saved' || cached.snapshot.chartsState !== 'saved') {
      return false;
    }
    cached.key = selectionKey(next);
    cached.lastUsed = ++this.lastUse;
    cached.snapshot = { ...cached.snapshot, manualRevision: next.manualRevision, currentJudgment: judgment, faultType };
    return true;
  }

  prefetch(selections: readonly HistoricalDashboardSelection[], isActive: () => boolean): void {
    const nextQueue: PrefetchItem[] = [];
    const seen = new Set<string>();
    for (const item of selections) {
      if (nextQueue.length >= maxPrefetchQueue) break;
      if (seen.has(item.runId) || this.peek(item) || this.pending.has(item.runId)) continue;
      seen.add(item.runId);
      nextQueue.push({ selection: { ...item }, isActive });
    }
    this.prefetchQueue = nextQueue;
    this.prefetchDeferRetries = 0;
    if (this.prefetchQueue.length > 0 && !this.prefetchRunning && this.prefetchTimer === null) {
      this.schedulePrefetch(prefetchSpacingMs);
    }
  }

  private schedulePrefetch(delayMs: number) {
    if (this.prefetchTimer !== null || this.prefetchQueue.length === 0) return;
    this.prefetchTimer = setTimeout(() => {
      this.prefetchTimer = null;
      void this.pumpPrefetch();
    }, delayMs);
  }

  private async pumpPrefetch(): Promise<void> {
    if (this.prefetchRunning) return;
    while (this.prefetchQueue.length > 0) {
      const next = this.prefetchQueue[0];
      if (!next.isActive() || this.peek(next.selection) || this.pending.has(next.selection.runId)) {
        this.prefetchQueue.shift();
        continue;
      }
      if (this.foregroundInFlight > 0) {
        if (this.prefetchDeferRetries >= maxPrefetchDeferRetries) {
          this.stopPrefetch();
          return;
        }
        this.prefetchDeferRetries += 1;
        this.schedulePrefetch(prefetchDeferMs);
        return;
      }
      this.prefetchQueue.shift();
      this.prefetchDeferRetries = 0;
      this.prefetchRunning = true;
      const startVersion = this.invalidationVersion;
      try {
        await this.readInternal(
          next.selection,
          () => next.isActive() && this.invalidationVersion === startVersion,
          false,
        );
      } catch {
        // Background warming never surfaces UI errors or cancels active foreground reads.
      } finally {
        this.prefetchRunning = false;
      }
      if (this.prefetchQueue.length > 0) {
        this.schedulePrefetch(prefetchSpacingMs);
      }
      return;
    }
  }

  read(selection: HistoricalDashboardSelection, activeReader: () => boolean = () => true): Promise<DevelopHistoricalDashboard | null> {
    return this.readInternal(selection, activeReader, true);
  }

  private readInternal(
    selection: HistoricalDashboardSelection,
    activeReader: () => boolean,
    foreground: boolean,
  ): Promise<DevelopHistoricalDashboard | null> {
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
      if (foreground && !current.foreground) {
        current.foreground = true;
        this.foregroundInFlight += 1;
      }
      return current.result;
    }
    // A different revision of this run must not receive a late older result.
    if (foreground) this.entries.delete(runId);
    this.releaseForeground(current);
    const expected = { ...selection };
    const token = Symbol();
    const pending: Pending = {
      key,
      token,
      result: Promise.resolve(null),
      lastUsed,
      activeReaders: [activeReader],
      foreground,
    };
    if (foreground) this.foregroundInFlight += 1;
    pending.result = Promise.resolve().then(() => this.resolve(runId, token, expected));
    this.pending.set(runId, pending);
    return pending.result;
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
            this.entries.set(runId, {
              key: pending.key,
              contentKey: contentKey(expected),
              snapshot,
              lastUsed: pending.lastUsed,
            });
            while (this.entries.size > Math.max(1, this.capacity)) {
              let leastRecent = runId;
              let oldestUse = Infinity;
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
          const pending = current();
          if (!canRequest()) return null;
          const message = errorMessage(failure);
          const busyOrCancelled = isBackendBusyError(failure) || message.includes('历史图表读取已取消');
          if (!pending?.foreground || retry >= 2 || !busyOrCancelled) {
            throw failure;
          }
          await new Promise(resolve => setTimeout(resolve, 150 * (retry + 1)));
        }
      }
      return null;
    } finally {
      const pending = current();
      if (pending) {
        this.releaseForeground(pending);
        this.pending.delete(runId);
      }
    }
  }
}

function dashboardErrorCode(error: unknown) {
  return typeof error === 'object' && error !== null && 'code' in error ? error.code : undefined;
}

function isMissingDashboardError(error: unknown) {
  return dashboardErrorCode(error) === 'RUN_HISTORY_DASHBOARD_NOT_FOUND' || errorMessage(error).includes('所选运行记录不存在或已删除');
}

function isStaleDashboardError(error: unknown) {
  return dashboardErrorCode(error) === 'RUN_HISTORY_DASHBOARD_STALE' || errorMessage(error).includes('已选中的运行或分析结果已变化');
}

export function useHistoricalAnalysis(selection: HistoricalDashboardSelection, available: boolean, shared?: HistoricalAnalysisCache, onStaleSelection?: StaleSelectionHandler) {
  const cache = useMemo(() => shared ?? new HistoricalAnalysisCache(), [shared]);
  const version = useSyncExternalStore(cache.subscribe, cache.version, cache.version);
  const key = selectionKey(selection);
  const [result, setResult] = useState<{
    cache: HistoricalAnalysisCache; version: number; key: string; snapshot: DevelopHistoricalDashboard | null; error: string;
  } | null>(null);
  const onStaleSelectionRef = useRef(onStaleSelection);
  onStaleSelectionRef.current = onStaleSelection;
  const staleRequest = useRef<symbol | null>(null);
  const [recoveryError, setRecoveryError] = useState<{ key: string; cache: HistoricalAnalysisCache; token: symbol; message: string } | null>(null);
  const { runId, configId, causalRevision, manualRevision, successfulAttemptId } = selection;

  // Recovery survives cache invalidation, but not a change of selection or read scope.
  useEffect(() => () => { staleRequest.current = null; }, [available, cache, key]);
  useEffect(() => {
    if (!available || staleRequest.current) return;
    let active = true;
    const expected = { runId, configId, causalRevision, manualRevision, successfulAttemptId };
    void cache.read(expected, () => active && cache.version() === version).then(snapshot => {
      if (active && snapshot && cache.version() === version) {
        setResult({ cache, version, key, snapshot, error: '' });
      }
    }).catch(error => {
      if (!active || cache.version() !== version) return;
      const reason = isMissingDashboardError(error) ? 'missing' : isStaleDashboardError(error) ? 'revision' : null;
      const recover = onStaleSelectionRef.current;
      if (reason && recover && !staleRequest.current) {
        const token = Symbol('historical selection recovery');
        staleRequest.current = token;
        void Promise.resolve().then(() => recover(expected, reason)).catch(failure => {
          if (staleRequest.current === token) setRecoveryError({ key, cache, token, message: errorMessage(failure) });
        });
        return;
      }
      setResult(previous => ({
        cache, version, key,
        snapshot: previous?.cache === cache && previous.snapshot?.configId === configId ? previous.snapshot : null,
        error: errorMessage(error),
      }));
    });
    return () => { active = false; };
  }, [available, cache, key, version, runId, configId, causalRevision, manualRevision, successfulAttemptId]);

  const peeked = available ? cache.peek(selection) : null;
  const exact = available && result?.cache === cache && result.key === key && result.version === version ? result : null;
  const fallback = result?.cache === cache && result.snapshot?.configId === configId ? result.snapshot : null;
  const recoveryFailure = recoveryError?.key === key && recoveryError.cache === cache && recoveryError.token === staleRequest.current
    ? recoveryError.message : undefined;
  return {
    snapshot: peeked ?? exact?.snapshot ?? fallback ?? null,
    error: recoveryFailure ?? (peeked ? '' : exact?.error ?? ''),
    retry: () => {
      staleRequest.current = null;
      setRecoveryError(null);
      cache.invalidate(runId);
    },
  };
}
