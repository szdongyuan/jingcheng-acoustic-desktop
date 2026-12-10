import { useEffect, useRef, useState, type RefObject } from 'react';
import { inputDraftFrom, readInputStatus, type InputStatus } from './ConfigInputDialog';
import { readConfigPlcBinding, type ConfigPlcBinding } from './ConfigPlcDialog';
import { errorMessage, invokeConfigInput, invokePlcSettings, retryReadOnBackendBusy } from './backend';

type Result<Snapshot, Draft> = { snapshot: Snapshot; draft: Draft } | { error: string };

function useConfigSection<Snapshot, Draft>(id: string | null, version: number, available: boolean,
  queue: RefObject<Promise<void>>, read: (id: string, active: () => boolean) => Promise<Snapshot | undefined>,
  draftFrom: (snapshot: Snapshot) => Draft, readbackRequired: boolean, retainWhileLocked = false) {
  const [attempt, setAttempt] = useState(0);
  const [loaded, setLoaded] = useState<{ id: string; key: string; result: Result<Snapshot, Draft> } | null>(null);
  const forceSyncRef = useRef<string | null>(null);
  const key = `${id}:${version}:${attempt}`;
  const needsFetch = available && id !== null && loaded?.key !== key;
  const visibleResult = (available || retainWhileLocked) && id !== null && loaded?.id === id ? loaded.result : null;
  const reading = needsFetch && (readbackRequired || visibleResult === null);
  const ready = visibleResult && 'snapshot' in visibleResult ? visibleResult : null;

  useEffect(() => {
    if (!needsFetch || id === null) return;
    let active = true;
    // Serialize reads across selection changes and skip drafts that have been left.
    queue.current = queue.current.then(async () => {
      if (!active) return;
      const snapshot = await read(id, () => active);
      if (active && snapshot !== undefined) {
        const forceSync = forceSyncRef.current === id;
        if (forceSync) forceSyncRef.current = null;
        setLoaded(previous => {
          if (!forceSync && previous?.id === id && 'snapshot' in previous.result) {
            const wasDirty = JSON.stringify(previous.result.draft) !== JSON.stringify(draftFrom(previous.result.snapshot));
            return { id, key, result: { snapshot, draft: wasDirty ? previous.result.draft : draftFrom(snapshot) } };
          }
          return { id, key, result: { snapshot, draft: draftFrom(snapshot) } };
        });
      }
    }).catch(error => {
      if (active) setLoaded({ id, key, result: { error: errorMessage(error) } });
    });
    return () => { active = false; };
  }, [draftFrom, id, key, needsFetch, queue, read]);

  function edit(draft: Draft) {
    setLoaded(previous => previous?.id === id && 'snapshot' in previous.result
      ? { ...previous, result: { snapshot: previous.result.snapshot, draft } }
      : previous);
  }

  return {
    ready,
    fresh: available && !!ready && !needsFetch,
    reading,
    error: visibleResult && 'error' in visibleResult ? visibleResult.error : '',
    dirty: !!ready && JSON.stringify(ready.draft) !== JSON.stringify(draftFrom(ready.snapshot)),
    edit,
    reset: () => { if (ready) edit(draftFrom(ready.snapshot)); },
    syncSaved: () => { forceSyncRef.current = id; },
    retry: () => setAttempt(value => value + 1),
  };
}

async function readSnapshot(request: () => ReturnType<typeof invokeConfigInput>, active: () => boolean) {
  return retryReadOnBackendBusy(request, { isActive: active, maxRetries: 2 });
}

async function readInput(configId: string, active: () => boolean) {
  const reply = await readSnapshot(() => invokeConfigInput('config.input_status', { config_id: configId }), active);
  if (!reply) return;
  if (!reply.ok) throw new Error(reply.error.message);
  const input = readInputStatus(reply.value, configId, true);
  if (!input) throw new Error('后端未返回此配置的录音输入。');
  return input;
}

async function readPlc(configId: string, active: () => boolean) {
  const reply = await readSnapshot(() => invokePlcSettings('config.plc_status', { config_id: configId }), active);
  if (!reply) return;
  if (!reply.ok) throw new Error(reply.error.message);
  const binding = readConfigPlcBinding(reply.value, configId);
  if (!binding) throw new Error('后端未返回当前配置的 PLC 绑定。');
  return binding;
}

const initialInput = (snapshot: InputStatus) => inputDraftFrom(snapshot.current, true);
const initialPlc = (snapshot: ConfigPlcBinding) => snapshot.plcId;

export function useDevelopConfigSections(configId: string | null, version: number, inputAvailable: boolean, plcAvailable: boolean,
  readbackRequired: boolean, retainInput: boolean) {
  const queue = useRef(Promise.resolve());
  const input = useConfigSection(configId, version, inputAvailable, queue, readInput, initialInput, readbackRequired, retainInput);
  const plc = useConfigSection(configId, version, plcAvailable, queue, readPlc, initialPlc, readbackRequired);
  return { input, plc };
}
