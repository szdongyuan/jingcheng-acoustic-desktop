import {
  assembleQuantizedStftTiles, dictionary, matchesHistoricalStftIdentity, parseQuantizedStftTile,
  type HistoricalStftIdentity, type TimeFrequency,
} from './analysisData';
import { errorMessage, invoke, retryReadOnBackendBusy } from './backend';
import type { HistoricalDashboardSelection } from './developHistoricalDashboard';

export type HistoricalStftState = { status: 'loading' } | { status: 'ready'; data: TimeFrequency }
  | { status: 'fallback' } | { status: 'error'; message: string };
export type HistoricalStftRead = {
  getSnapshot(): HistoricalStftState;
  subscribe(listener: () => void): () => void;
  retry(): void;
};

type Request = (method: string, params: Record<string, unknown>) => Promise<unknown>;
type Scope = {
  key: string;
  tail: Promise<void>;
  latest: Map<number, symbol>;
  pending: Map<number, { authority: string; handle: HistoricalStftRead }>;
};
const capacity = 12;
const method = 'runs.historical_stft';
const abandoned = Symbol('Abandoned STFT request');
const audioMissing = Symbol('STFT audio missing');
const loading: HistoricalStftState = { status: 'loading' };

/** One instance per authenticated database session. A new run/attempt supersedes the previous queue. */
export class HistoricalStftCache {
  private readonly entries = new Map<string, TimeFrequency>();
  private scope: Scope | undefined;

  constructor(private readonly request: Request = invoke) {}

  /** Obtain one selection-scoped observable read; a cached snapshot is available before I/O. */
  read(selection: HistoricalDashboardSelection, sourceChannel: number): HistoricalStftRead {
    const { runId, successfulAttemptId: attemptId, configId, causalRevision, manualRevision } = selection;
    if (typeof runId !== 'string' || !runId || typeof attemptId !== 'string' || !attemptId
      || typeof configId !== 'string' || !configId || typeof causalRevision !== 'string' || !causalRevision
      || (manualRevision !== null && (typeof manualRevision !== 'string' || !manualRevision))
      || !Number.isInteger(sourceChannel) || sourceChannel < 0 || sourceChannel > 65_535) {
      throw new Error('历史 STFT 选择无效。');
    }
    const scopeKey = JSON.stringify([runId, attemptId]);
    if (this.scope?.key !== scopeKey) {
      // Start the new queue independently so the next RPC cancels the old selection on the backend.
      this.scope = { key: scopeKey, tail: Promise.resolve(), latest: new Map(), pending: new Map() };
    }
    const scope = this.scope;
    const authority = JSON.stringify([configId, causalRevision, manualRevision]);
    const existing = scope.pending.get(sourceChannel);
    if (existing?.authority === authority) return existing.handle;
    const token = Symbol();
    scope.latest.set(sourceChannel, token);
    const active = () => this.scope === scope && scope.latest.get(sourceChannel) === token;
    const key = JSON.stringify([runId, attemptId, sourceChannel]);
    const cached = this.entries.get(key);
    if (cached) this.remember(key, cached);
    let state: HistoricalStftState = cached ? { status: 'ready', data: cached } : loading;
    const listeners = new Set<() => void>();
    const publish = (next: HistoricalStftState) => {
      if (state === next) return;
      state = next;
      for (const listener of listeners) listener();
    };
    const identity: HistoricalStftIdentity = { runId, attemptId, sourceChannel };
    const params = { run_id: runId, config_id: configId, source_channel: sourceChannel,
      expected: { causal_revision: causalRevision, manual_judgment_revision: manualRevision, latest_successful_attempt_id: attemptId } };
    const rpc = async (mode: { check_only: true } | { col_offset: number }) => {
      const reply = await retryReadOnBackendBusy(async () => {
        try { return await this.request(method, { ...params, ...mode }); }
        catch (error) {
          // The Electron context bridge can strip the custom code from Error objects.
          if (error instanceof Error && !('code' in error)
            && /录音正在使用音频资源|历史时频图队列已满|后端请求过多/.test(error.message)) {
            throw Object.assign(new Error(error.message, { cause: error }), { code: 'BACKEND_BUSY' });
          }
          throw error;
        }
      }, { isActive: active });
      if (!active()) throw abandoned;
      const result = dictionary(reply);
      if (!result || (result.status !== 'ready' && !matchesHistoricalStftIdentity(result, identity))) {
        throw new Error('历史 STFT 响应标识不匹配。');
      }
      if (result.status === 'audio_missing') throw audioMissing;
      return result;
    };
    async function* fetchTiles() {
      let offset: number | null = 0;
      while (offset !== null) {
        const reply = await rpc({ col_offset: offset });
        const tile = parseQuantizedStftTile(reply, identity, offset);
        yield tile;
        offset = tile.nextColOffset;
      }
    }
    const enqueue = (warm: boolean) => {
      scope.pending.set(sourceChannel, { authority, handle });
      scope.tail = scope.tail.then(async () => {
        if (!active()) return;
        let next: HistoricalStftState;
        try {
          if (warm) {
            const checked = await rpc({ check_only: true });
            if (checked.status === 'valid') return;
            if (checked.status !== 'stale') throw new Error('历史 STFT 校验响应无效。');
            this.entries.delete(key);
            publish(loading);
          }
          const data = await assembleQuantizedStftTiles(fetchTiles());
          if (!active()) return;
          this.remember(key, data);
          next = { status: 'ready', data };
        } catch (error) {
          if (!active()) return;
          this.entries.delete(key);
          next = error === audioMissing ? { status: 'fallback' } : { status: 'error', message: errorMessage(error) };
        } finally {
          if (active()) scope.pending.delete(sourceChannel);
        }
        publish(next);
      });
    };
    const handle: HistoricalStftRead = {
      getSnapshot: () => state,
      subscribe(listener) {
        listeners.add(listener);
        return () => { listeners.delete(listener); };
      },
      retry() {
        if (!active() || state.status !== 'error') return;
        enqueue(false);
        publish(loading);
      },
    };
    enqueue(Boolean(cached));
    return handle;
  }

  async cancelSelection(): Promise<void> {
    this.scope = undefined;
    try {
      const result = dictionary(await this.request(method, { cancel: true }));
      if (result?.status !== 'cancelled') throw new Error('后端未确认取消历史 STFT。');
    } catch (error) {
      // The view has already exited; no abandoned reply can be applied to it.
      console.warn('无法取消历史 STFT：', error);
    }
  }

  private remember(key: string, data: TimeFrequency) {
    this.entries.delete(key);
    this.entries.set(key, data);
    if (this.entries.size > capacity) {
      const oldest = this.entries.keys().next();
      if (!oldest.done) this.entries.delete(oldest.value);
    }
  }
}
