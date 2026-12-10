import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { errorMessage, invokeManagedHardware, isAmbiguousWriteError } from './backend';
import { DyblueEndpointsModal } from './DyblueEndpointsModal';
import {
  DEFAULT_CARD_V_PEAK,
  cleanNumericText,
  correctionDbFromPhysical,
  sanitizeDeviceText,
} from './audioReadings';
import { AudioCalibrationModal } from './AudioCalibrationModal';
import {
  AudioColumnMenu,
  AudioRowContextMenu,
  ChannelNoteModal,
  useAudioColumnMenu,
  useAudioRowMenu,
  type RowMenuAction,
} from './AudioHardwareMenus';
import { useAudioColumnLayout, type AudioColumnId } from './audioHardwareLayout';
import {
  DYBLUE_DEFAULT_INPUT_TYPE,
  DYBLUE_DEFAULT_RANGE_V,
  DYBLUE_DEFAULT_SAMPLE_RATE,
  DYBLUE_INPUT_TYPE_OPTIONS,
  DYBLUE_RANGE_OPTIONS_V,
  WORKBENCH_STORAGE_KEY,
  authoritativeInputTypeForAssetChannel,
  authoritativeRangeVForAssetChannel,
  calibrationBadgeClass,
  calibrationForMapping,
  channelSensitivityForRow,
  dyblueInputTypeLabel,
  dyblueRangeLabel,
  exactNumber,
  hasTrustedCalibration,
  isDyblueInputType,
  maxChannelsFor,
  newChannelRow,
  parseWorkbenchDocument,
  pickDefaultRate,
  protocolLabel,
  readBinding,
  reconcileWorkbench,
  rowCalibrationStatus,
  rowChainRangeSpl,
  rowConnectionStatus,
  savedHost,
  suggestUniqueAlias,
  supportedFormatsOf,
  supportedRatesForDevice,
  type BindingState,
  type BindingStatus,
  type ChannelRow,
  type DyblueInputType,
  type InputDevice,
  type InputHost,
  type ManagedInput,
  type NativeBinding,
  type WorkbenchDocument,
} from './audioChannelModel';
import './AudioHardwareTable.css';

export type CommitPhysicalValuesResult =
  | { ok: true; kind: 'managed'; asset: ManagedInput; binding: NativeBinding | null }
  | { ok: true; kind: 'workbench_only' }
  | { ok: false; uncertain?: boolean; message: string };

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function validateWorkbench(raw: unknown): WorkbenchDocument {
  const nullablePositive = (v: unknown) => v === null || (typeof v === 'number' && Number.isFinite(v) && v > 0);
  const nullableText = (v: unknown) => v === null || (typeof v === 'string' && v.length > 0);
  if (!isObject(raw) || raw.version !== 1 || !Array.isArray(raw.known_hardware_ids) || !Array.isArray(raw.rows)
    || raw.known_hardware_ids.length > 256 || !raw.known_hardware_ids.every(exactNumber)
    || raw.rows.length > 512 || !raw.rows.every(row => isObject(row)
      && typeof row.id === 'string' && row.id !== '' && typeof row.name === 'string' && row.name.trim() !== ''
      && typeof row.enabled === 'boolean' && (row.protocol === 'Wasapi' || row.protocol === 'Asio' || row.protocol === 'Dyblue')
      && (row.hardware_id === null || exactNumber(row.hardware_id)) && nullableText(row.device_id) && nullableText(row.device_name)
      && typeof row.physical_channel === 'number' && Number.isInteger(row.physical_channel) && row.physical_channel >= 1
      && nullablePositive(row.sample_rate) && nullablePositive(row.full_scale_v_peak) && nullablePositive(row.sensitivity_mv_pa)
      && (row.input_type == null || isDyblueInputType(row.input_type))
      && (row.calibration_source === null || row.calibration_source === 'default'
        || row.calibration_source === 'manual' || row.calibration_source === 'acoustic_capture')
      && (row.last_calibrated_at_ms === null || Number.isFinite(row.last_calibrated_at_ms)) && typeof row.sensor_notes === 'string')
    || new Set(raw.rows.map(row => row.id)).size !== raw.rows.length) {
    throw Object.assign(new Error('后端返回了无效的通道工作台'), { code: 'INVALID_REPLY' });
  }
  // Do not normalize recovery snapshots: even an unfamiliar field can distinguish two writes.
  return raw as WorkbenchDocument;
}

export async function loadStoredWorkbenchStrict(): Promise<WorkbenchDocument> {
  return validateWorkbench(await invokeManagedHardware('devices.channel_workbench_get'));
}

export async function persistWorkbenchStrict(nextDoc: WorkbenchDocument, adoptVerifiedWorkbench: (doc: WorkbenchDocument) => void) {
  const savedDoc = validateWorkbench(await invokeManagedHardware<WorkbenchDocument>('devices.channel_workbench_save', nextDoc));
  adoptVerifiedWorkbench(savedDoc);
}

function sameWorkbench(left: WorkbenchDocument, right: WorkbenchDocument): boolean {
  // JSON-RPC/serde may reorder object fields; row order remains significant.
  const canonical = (doc: WorkbenchDocument) => JSON.stringify(doc, (_, value) => isObject(value)
    ? Object.fromEntries(Object.keys(value).sort().map(key => [key, value[key]])) : value);
  return canonical(left) === canonical(right);
}

function displayWorkbenchCache(): WorkbenchDocument | null {
  try {
    const saved = globalThis.localStorage?.getItem(WORKBENCH_STORAGE_KEY);
    return saved ? parseWorkbenchDocument(JSON.parse(saved)) : null;
  } catch { return null; }
}

function validAsset(asset: unknown): asset is ManagedInput {
  if (!isObject(asset) || !isObject(asset.descriptor) || !isObject(asset.calibration)) return false;
  const channelCount = asset.descriptor.input_channels;
  return exactNumber(asset.hardware_id) && exactNumber(asset.hardware_revision)
    && (asset.calibration_revision === '0' || exactNumber(asset.calibration_revision))
    && typeof asset.alias === 'string' && typeof asset.descriptor.device_name === 'string'
    && typeof asset.descriptor.hostapi_name === 'string'
    && typeof channelCount === 'number' && Number.isInteger(channelCount) && channelCount > 0
    && Array.isArray(asset.calibration.channels) && asset.calibration.channels.every(ch => isObject(ch)
      && typeof ch.channel_index === 'number' && Number.isInteger(ch.channel_index) && ch.channel_index >= 0 && ch.channel_index < channelCount
      && typeof ch.trusted === 'boolean' && (ch.correction_db === null || Number.isFinite(ch.correction_db))
      && (ch.standard_spl == null || (typeof ch.standard_spl === 'number' && Number.isFinite(ch.standard_spl) && ch.standard_spl > 0)))
    && [asset.channel_ranges, asset.dyblue_channel_ranges].every(ranges => ranges === undefined
      || (Array.isArray(ranges) && ranges.every(ch => isObject(ch)
        && typeof ch.channel_index === 'number' && Number.isInteger(ch.channel_index) && ch.channel_index >= 0 && ch.channel_index < channelCount
        && typeof ch.full_scale_v_peak === 'number' && Number.isFinite(ch.full_scale_v_peak) && ch.full_scale_v_peak > 0
        && (ch.input_type === undefined || isDyblueInputType(ch.input_type))
        && (ch.workbench_conflict === undefined || typeof ch.workbench_conflict === 'boolean'))
        && new Set(ranges.map(ch => ch.channel_index)).size === ranges.length));
}

async function loadInventory(): Promise<ManagedInput[]> {
  const reply = await invokeManagedHardware<unknown>('devices.managed_inputs');
  if (!isObject(reply) || reply.source !== 'managed_audio_input_table' || !Array.isArray(reply.inputs) || !reply.inputs.every(validAsset)
    || new Set(reply.inputs.map(input => input.hardware_id)).size !== reply.inputs.length) throw new Error('输入硬件列表无效');
  return reply.inputs;
}

const noDevices = { Wasapi: null, Asio: null, Dyblue: null };

type HardwareBridge = NonNullable<Window['backend']>['invokeManagedHardware'];
type HostScanResult = { host: InputHost; devices: InputDevice[]; error: string | null };
type ScanSubscriber = {
  onHost: (result: HostScanResult) => void;
  onComplete?: (results: Iterable<HostScanResult>) => void;
};
type ScanCycle = {
  settled: Promise<void>;
  subscribe: (subscriber: ScanSubscriber) => () => void;
};

const scanRetryDelays = [200, 400, 600];

async function enumerateHost(request: HardwareBridge, host: InputHost): Promise<HostScanResult> {
  const failed = (message: string) => ({ host, devices: [], error: sanitizeDeviceText(message) });
  if (!request) return failed('采集硬件桥接不可用，请重新启动应用。');

  for (let attempt = 0; ; attempt++) {
    let reply: unknown;
    // Keep later hosts and retries on the bridge that started the cycle.
    try { reply = await request('devices.enumerate', { host }); }
    catch (error) { return failed(errorMessage(error)); }

    if (isObject(reply) && reply.ok === true && 'value' in reply) {
      return Array.isArray(reply.value) ? { host, devices: reply.value, error: null } : failed('系统设备列表无效');
    }
    if (!isObject(reply) || reply.ok !== false || !isObject(reply.error)
      || typeof reply.error.code !== 'string' || typeof reply.error.message !== 'string') {
      return failed('采集硬件后端返回了无效结果。');
    }
    // As in backend.ts, error codes come from structured replies, not transport exceptions or message text.
    const { code, message } = reply.error;
    const delay = scanRetryDelays[attempt];
    if (delay === undefined || (code !== 'BACKEND_BUSY' && code !== 'RESOURCE_BUSY')) return failed(message);
    await new Promise(resolve => setTimeout(resolve, delay));
  }
}

class BridgeScanCoordinator {
  private active?: ScanCycle;
  private queued?: ScanCycle;

  constructor(private readonly request: HardwareBridge) {}

  subscribe(force: boolean, subscriber: ScanSubscriber): () => void {
    const active = this.active;
    if (!active) return (this.active = this.createCycle()).subscribe(subscriber);
    if (!force) return active.subscribe(subscriber);

    const queued = this.queued ??= this.createCycle(active);
    // Continue publishing the current cycle while the requested refresh waits its turn.
    const detachActive = active.subscribe({ onHost: subscriber.onHost });
    const detachQueued = queued.subscribe(subscriber);
    return () => { detachActive(); detachQueued(); };
  }

  private createCycle(previous?: ScanCycle): ScanCycle {
    const results = new Map<InputHost, HostScanResult>();
    const subscribers = new Set<ScanSubscriber>();
    const scanHost = async (host: InputHost) => {
      const result = await enumerateHost(this.request, host);
      results.set(host, result);
      for (const subscriber of subscribers) subscriber.onHost(result);
    };
    const settled = (previous?.settled ?? Promise.resolve()).then(async () => {
      const native = scanHost('Wasapi').then(() => scanHost('Asio'));
      await Promise.all([native, scanHost('Dyblue')]);
    }).finally(() => {
      // Reserve the next cycle before releasing this one; its RPCs still await settlement.
      this.active = this.queued;
      this.queued = undefined;
      for (const subscriber of subscribers) subscriber.onComplete?.(results.values());
      subscribers.clear();
    });
    return {
      settled,
      subscribe(subscriber) {
        subscribers.add(subscriber);
        for (const result of results.values()) subscriber.onHost(result);
        return () => subscribers.delete(subscriber);
      },
    };
  }
}

const noHardwareBridge = {};
const bridgeScans = new WeakMap<object, BridgeScanCoordinator>();

function getScanCoordinator(): BridgeScanCoordinator {
  const request = window.backend?.invokeManagedHardware;
  const key = request ?? noHardwareBridge;
  let coordinator = bridgeScans.get(key);
  if (!coordinator) {
    coordinator = new BridgeScanCoordinator(request);
    bridgeScans.set(key, coordinator);
  }
  return coordinator;
}

export function DevelopManagedInputs({
  supported,
  permitted,
  blocked,
  refresh,
  onBusyChange,
  canWrite,
  canRemove = false,
  workbenchSupported = false,
  calibrationCaptureEnabled = false,
  onRetry,
}: {
  supported: boolean;
  permitted: boolean;
  blocked: boolean;
  refresh: number;
  onBusyChange: (busy: boolean) => void;
  canWrite: boolean;
  canRemove?: boolean;
  workbenchSupported?: boolean;
  calibrationCaptureEnabled?: boolean;
  onRetry: () => void;
}) {
  const [inventory, setInventory] = useState<ManagedInput[] | null>(null);
  const [workbench, setWorkbench] = useState<WorkbenchDocument | null>(null);
  const [cachedWorkbench] = useState(displayWorkbenchCache);
  const [loading, setLoading] = useState(true);
  const [hasConflict, setHasConflict] = useState(false);
  const [repairDeferred, setRepairDeferred] = useState(false);
  const [showEndpoints, setShowEndpoints] = useState(false);
  const [loadError, setLoadError] = useState('');
  const [bindings, setBindings] = useState<Record<string, BindingStatus>>({});
  const [scannedByHost, setScannedByHost] = useState<Record<InputHost, InputDevice[] | null>>(noDevices);
  const [scanErrors, setScanErrors] = useState<Partial<Record<InputHost, string>>>({});
  const [scanBusy, setScanBusy] = useState(false);
  const [cellDrafts, setCellDrafts] = useState<Record<string, string>>({});
  const [rowBusy, setRowBusy] = useState<Record<string, boolean>>({});
  const [mutating, setMutating] = useState(false);
  const [feedback, setFeedback] = useState<{ text: string; error: boolean } | null>(null);
  const [noteRowId, setNoteRowId] = useState<string | null>(null);
  const [calibrationRowId, setCalibrationRowId] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const scanSubscriptionRef = useRef<{ coordinator: BridgeScanCoordinator; detach: () => void } | null>(null);
  const verifiedWorkbenchRef = useRef<WorkbenchDocument | null>(null);
  const refreshGenerationRef = useRef(0);
  const blockedRef = useRef(blocked);
  blockedRef.current = blocked;
  const returnFocusRowRef = useRef<string | null>(null);
  const tableWrapRef = useRef<HTMLDivElement | null>(null);

  const columns = useAudioColumnLayout();
  const columnMenu = useAudioColumnMenu();
  const anyRowBusy = Object.values(rowBusy).some(Boolean);
  const editsBlocked = blocked || loading || repairDeferred || !!loadError || !workbenchSupported || mutating || anyRowBusy || showEndpoints;
  const rowMenu = useAudioRowMenu(editsBlocked || !!noteRowId || !!calibrationRowId);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      refreshGenerationRef.current++;
      scanSubscriptionRef.current?.detach();
      scanSubscriptionRef.current = null;
    };
  }, []);

  useEffect(() => {
    onBusyChange(mutating || anyRowBusy || !!calibrationRowId || showEndpoints);
  }, [mutating, anyRowBusy, calibrationRowId, showEndpoints, onBusyChange]);

  useEffect(() => () => onBusyChange(false), [onBusyChange]);

  const adoptVerifiedWorkbench = useCallback((diskDoc: WorkbenchDocument) => {
    if (!mountedRef.current) return;
    verifiedWorkbenchRef.current = diskDoc;
    setWorkbench(diskDoc);
    try { globalThis.localStorage?.setItem(WORKBENCH_STORAGE_KEY, JSON.stringify(diskDoc)); }
    catch { /* Display cache must not block the verified document. */ }
  }, []);

  const saveWorkbench = useCallback((nextDoc: WorkbenchDocument) =>
    persistWorkbenchStrict(nextDoc, adoptVerifiedWorkbench), [adoptVerifiedWorkbench]);

  const adoptAsset = useCallback((asset: ManagedInput) => {
    if (!mountedRef.current) return;
    setInventory(previous => previous?.some(item => item.hardware_id === asset.hardware_id)
      ? previous.map(item => item.hardware_id === asset.hardware_id ? asset : item) : [...(previous ?? []), asset]);
  }, []);

  const forgetAsset = useCallback((asset: ManagedInput) => {
    setInventory(previous => previous?.filter(item => item.hardware_id !== asset.hardware_id) ?? null);
    setBindings(previous => {
      const next = { ...previous };
      delete next[asset.hardware_id];
      return next;
    });
  }, []);

  const checkBinding = useCallback(async (asset: ManagedInput): Promise<BindingStatus> => {
    setBindings(previous => ({ ...previous, [asset.hardware_id]: { pending: true } }));
    try {
      const reply = await invokeManagedHardware<BindingState>('devices.native_binding', { hardware_id: asset.hardware_id });
      const resolved: BindingStatus = { pending: false, result: readBinding(reply, asset) };
      if (mountedRef.current) {
        setBindings(previous => ({ ...previous, [asset.hardware_id]: resolved }));
      }
      return resolved;
    } catch (error) {
      const resolved: BindingStatus = { pending: false, error: sanitizeDeviceText(errorMessage(error)) };
      if (mountedRef.current) {
        setBindings(previous => ({ ...previous, [asset.hardware_id]: resolved }));
      }
      return resolved;
    }
  }, []);

  const refreshInventoryAndBindings = useCallback(async () => {
    const generation = ++refreshGenerationRef.current;
    if (!supported || !permitted) return;
    const current = () => mountedRef.current && generation === refreshGenerationRef.current;
    setLoading(true);
    setLoadError('');
    try {
      // Inventory replays range writes before the strict read of the workbench.
      const inputs = await loadInventory();
      if (!current()) return;
      const initialDoc = workbenchSupported ? await loadStoredWorkbenchStrict() : null;
      const nextBindings: Record<string, BindingStatus> = {};
      await Promise.all(inputs.map(async asset => {
        try {
          const reply = await invokeManagedHardware<BindingState>('devices.native_binding', { hardware_id: asset.hardware_id });
          nextBindings[asset.hardware_id] = { pending: false, result: readBinding(reply, asset) };
        } catch (error) {
          nextBindings[asset.hardware_id] = { pending: false, error: sanitizeDeviceText(errorMessage(error)) };
        }
      }));
      if (!current()) return;
      if (initialDoc) {
        const reconciled = reconcileWorkbench(initialDoc, inputs, nextBindings);
        setHasConflict(reconciled.hasConflict);
        const needsRepair = !reconciled.hasConflict && reconciled.changed && canWrite;
        setRepairDeferred(needsRepair && blockedRef.current);
        if (needsRepair && !blockedRef.current) {
          await persistWorkbenchStrict(reconciled.doc, savedDoc => { if (current()) adoptVerifiedWorkbench(savedDoc); });
        } else {
          adoptVerifiedWorkbench(initialDoc);
          // A projection while read-only is display only, never a write base.
          if (!reconciled.hasConflict && reconciled.changed) setWorkbench(reconciled.doc);
        }
      }
      if (!current()) return;
      setInventory(inputs);
      setBindings(nextBindings);
    } catch (error) {
      if (current()) setLoadError(sanitizeDeviceText(errorMessage(error)));
    } finally {
      if (current()) setLoading(false);
    }
  }, [supported, permitted, canWrite, workbenchSupported, adoptVerifiedWorkbench]);

  useEffect(() => {
    void refreshInventoryAndBindings();
  }, [refreshInventoryAndBindings, refresh]);

  useEffect(() => {
    if (repairDeferred && !loading && !blocked && !loadError) void refreshInventoryAndBindings();
  }, [repairDeferred, loading, blocked, loadError, refreshInventoryAndBindings]);

  const scanAllHosts = useCallback((force = false) => {
    if (!mountedRef.current || !supported || !permitted || blocked) return;
    const coordinator = getScanCoordinator();
    if (!force && scanSubscriptionRef.current?.coordinator === coordinator) return;
    scanSubscriptionRef.current?.detach();
    setScanBusy(true);
    if (force) setFeedback(null);
    const detach = coordinator.subscribe(force, {
      onHost({ host, devices, error }) {
        setScannedByHost(previous => ({ ...previous, [host]: devices }));
        setScanErrors(previous => ({ ...previous, [host]: error ?? '' }));
      },
      onComplete(results) {
        scanSubscriptionRef.current = null;
        setScanBusy(false);
        if (!force) return;
        let count = 0;
        for (const { devices, error } of results) {
          if (error !== null) return;
          count += devices.length;
        }
        setFeedback({
          text: count > 0 ? `已刷新系统设备（共 ${count} 个输入端点）。` : '已刷新，未发现系统输入设备。', error: false,
        });
      },
    });
    scanSubscriptionRef.current = { coordinator, detach };
  }, [supported, permitted, blocked]);

  useEffect(() => {
    scanAllHosts();
  }, [scanAllHosts]);

  const updateWorkbench = useCallback(async (updater: (doc: WorkbenchDocument) => WorkbenchDocument) => {
    const previous = verifiedWorkbenchRef.current;
    if (!previous || !canWrite || !workbenchSupported) return;
    setMutating(true);
    try {
      await saveWorkbench(updater(previous));
    } catch (error) {
      setFeedback({ text: `通道配置保存失败：${sanitizeDeviceText(errorMessage(error))}`, error: true });
    } finally {
      if (mountedRef.current) setMutating(false);
    }
  }, [canWrite, workbenchSupported, saveWorkbench]);

  const writeCalibration = useCallback(async (
    asset: ManagedInput, channelIndex: number, vPeak: number,
    calibration: { trusted: boolean; correction_db: number | null } & (
      { snapshot_copy: true; standard_spl: number | null } | { snapshot_copy?: never; standard_spl?: never }
    ) | null,
    dyblueInputType?: DyblueInputType,
  ): Promise<ManagedInput> => {
    const { managed_input: updated } = await invokeManagedHardware<{ managed_input: ManagedInput }>('devices.save_managed_calibration', {
      hardware_id: asset.hardware_id,
      expected_hardware_revision: asset.hardware_revision,
      expected_calibration_revision: asset.calibration_revision,
      channel_index: channelIndex,
      range_only: calibration === null,
      ...calibration,
      full_scale_v_peak: vPeak,
      ...(savedHost(asset.descriptor.hostapi_name) === 'Dyblue' && { dyblue_full_scale_v_peak: vPeak }),
      ...(dyblueInputType && { dyblue_input_type: dyblueInputType }),
    });
    if (!validAsset(updated) || updated.hardware_id !== asset.hardware_id) throw new Error('校准更新回执与当前设备不一致');
    adoptAsset(updated);
    return updated;
  }, [adoptAsset]);

  const saveChannelCalibration = useCallback(async (
    asset: ManagedInput, channelIndex: number, vPeak: number, sensitivityMvPa: number,
  ) => {
    const correctionDb = correctionDbFromPhysical(vPeak, sensitivityMvPa);
    if (correctionDb == null || correctionDb < -400 || correctionDb > 400) {
      throw Object.assign(new Error('灵敏度对应的修正值超出有效范围'), { code: 'INVALID_ARGUMENT' });
    }
    const updated = await writeCalibration(asset, channelIndex, vPeak, { trusted: true, correction_db: correctionDb });
    const status = await checkBinding(updated);
    const binding = 'result' in status && status.result.state === 'bound' ? status.result.binding : null;
    return { asset: updated, binding };
  }, [checkBinding, writeCalibration]);

  const renameAsset = useCallback(async (asset: ManagedInput, alias: string) => {
    const { managed_input: updated } = await invokeManagedHardware<{ managed_input: ManagedInput }>('devices.rename_managed_input', {
      hardware_id: asset.hardware_id, expected_hardware_revision: asset.hardware_revision, expected_alias: asset.alias, alias,
    });
    if (!validAsset(updated) || updated.hardware_id !== asset.hardware_id || updated.alias !== alias) throw new Error('更新设备名称回执无效');
    adoptAsset(updated);
    return updated;
  }, [adoptAsset]);

  const removeAsset = useCallback(async (asset: ManagedInput) => {
    const reply = await invokeManagedHardware<{ hardware_id: string; removed: boolean }>('devices.remove_managed_input', {
      hardware_id: asset.hardware_id, expected_hardware_revision: asset.hardware_revision,
    });
    if (reply?.removed !== true || reply.hardware_id !== asset.hardware_id) throw new Error('移除设备回执与当前选择不一致');
    forgetAsset(asset);
  }, [forgetAsset]);

  const findBoundHardwareForEndpoint = useCallback((host: InputHost, endpointId: string): ManagedInput | undefined => {
    if (!inventory) return undefined;
    return inventory.find(asset => {
      if (savedHost(asset.descriptor.hostapi_name) !== host) return false;
      const status = bindings[asset.hardware_id];
      return status && !status.pending && 'result' in status && status.result.binding?.device_id === endpointId;
    });
  }, [inventory, bindings]);

  const bindHardwareToEndpoint = useCallback(async (
    asset: ManagedInput,
    host: InputHost,
    endpoint: InputDevice,
    knownRevision: string | null,
  ): Promise<BindingState> => {
    const reply = await invokeManagedHardware<BindingState>('devices.bind_native_input', {
      hardware_id: asset.hardware_id,
      expected_hardware_revision: asset.hardware_revision,
      expected_binding_revision: knownRevision,
      host,
      device_id: endpoint.id,
    });
    const confirmed = readBinding(reply, asset);
    if (confirmed.state !== 'bound' || confirmed.binding?.device_id !== endpoint.id) {
      throw new Error('设备绑定回执不完整');
    }
    if (mountedRef.current) {
      setBindings(previous => ({ ...previous, [asset.hardware_id]: { pending: false, result: confirmed } }));
    }
    return confirmed;
  }, []);

  const quickRebindHardware = useCallback(async (hardwareId: string) => {
    const asset = inventory?.find(item => item.hardware_id === hardwareId);
    if (!asset) throw new Error('设备不存在');
    const host = savedHost(asset.descriptor.hostapi_name);
    if (!host) throw new Error('不支持的驱动协议');
    const devices = scannedByHost[host] ?? [];
    const compatible = devices.filter(device =>
      supportedFormatsOf(device).some(format =>
        format.channels === asset.descriptor.input_channels
        && format.min_sample_rate <= asset.descriptor.sample_rate_hz
        && asset.descriptor.sample_rate_hz <= format.max_sample_rate,
      ),
    );
    const exactName = compatible.filter(device => device.name === asset.descriptor.device_name);
    const endpoint = exactName.length === 1 ? exactName[0] : compatible.length === 1 ? compatible[0] : null;
    if (!endpoint) throw new Error('未找到匹配的在线输入设备，请点击「刷新设备」或在表格重选设备');
    const currentStatus = bindings[asset.hardware_id];
    const priorRev = currentStatus && !currentStatus.pending && 'result' in currentStatus
      ? currentStatus.result.binding_revision : null;
    await bindHardwareToEndpoint(asset, host, endpoint, priorRev);
    if (mountedRef.current) {
      setFeedback({ text: `「${asset.alias}」已确认设备绑定。`, error: false });
    }
  }, [inventory, scannedByHost, bindings, bindHardwareToEndpoint]);

  const handleAddRow = useCallback(() => {
    if (!canWrite || editsBlocked || !workbench) return;
    setFeedback(null);
    const row = newChannelRow(workbench.rows);
    updateWorkbench(doc => ({ ...doc, rows: [...doc.rows, row] }));
  }, [canWrite, editsBlocked, workbench, updateWorkbench]);

  const selectDeviceForRow = useCallback(async (row: ChannelRow, endpointId: string) => {
    if (!canWrite || editsBlocked || !workbench || !inventory) return;
    setFeedback(null);
    if (!endpointId) {
      updateWorkbench(doc => ({
        ...doc,
        rows: doc.rows.map(item => item.id === row.id ? {
          ...item,
          hardware_id: null,
          device_id: null,
          device_name: null,
          sample_rate: null,
          physical_channel: 1,
        } : item),
      }));
      return;
    }
    const host = row.protocol;
    const endpoints = scannedByHost[host] ?? [];
    const endpoint = endpoints.find(item => item.id === endpointId);
    if (!endpoint) return;
    const formats = supportedFormatsOf(endpoint);
    if (!formats.length) {
      setFeedback({ text: '所选系统设备没有可用的输入采样格式。', error: true });
      return;
    }

    setRowBusy(previous => ({ ...previous, [row.id]: true }));
    try {
      let asset = findBoundHardwareForEndpoint(host, endpoint.id);
      if (!asset) {
        // Only match an existing unbound/stale ManagedInput that belongs to this row or isn't already linked to another row
        const candidateUnbound = inventory.find(item => {
          if (savedHost(item.descriptor.hostapi_name) !== host || item.descriptor.device_name !== endpoint.name) return false;
          const usedElsewhere = workbench.rows.some(other => other.id !== row.id && other.hardware_id === item.hardware_id);
          if (usedElsewhere && item.hardware_id !== row.hardware_id) return false;
          const status = bindings[item.hardware_id];
          const state = status && !status.pending && 'result' in status ? status.result.state : null;
          return (state === 'unbound' || state === 'stale') && formats.some(f =>
            f.channels === item.descriptor.input_channels
            && f.min_sample_rate <= item.descriptor.sample_rate_hz
            && item.descriptor.sample_rate_hz <= f.max_sample_rate,
          );
        });
        if (candidateUnbound) {
          const status = bindings[candidateUnbound.hardware_id];
          const priorRev = status && !status.pending && 'result' in status ? status.result.binding_revision : null;
          await bindHardwareToEndpoint(candidateUnbound, host, endpoint, priorRev);
          asset = candidateUnbound;
        }
      }

      let createdNew = false;
      if (!asset) {
        const rates = supportedRatesForDevice(endpoint, 1);
        const rate = host === 'Dyblue' && rates.includes(DYBLUE_DEFAULT_SAMPLE_RATE)
          ? DYBLUE_DEFAULT_SAMPLE_RATE : pickDefaultRate(rates) ?? formats[0].min_sample_rate;
        const maxCh = maxChannelsFor(endpoint, rate) || formats[0].channels;
        const alias = suggestUniqueAlias(row.name || endpoint.name, inventory);
        const registered = await invokeManagedHardware<{ managed_input: ManagedInput }>('devices.register_managed_input', {
          host,
          device_id: endpoint.id,
          alias,
          sample_rate: rate,
          channels: maxCh,
        });
        const created = registered?.managed_input;
        if (!validAsset(created)) throw new Error('登记输入设备回执不完整');
        adoptAsset(created);
        await bindHardwareToEndpoint(created, host, endpoint, null);
        asset = created;
        createdNew = true;
      }

      // Pick an unused physical channel on that asset when the user adds another channel row on the same device
      const usedChannels = new Set(
        workbench.rows.filter(item => item.id !== row.id && item.hardware_id === asset?.hardware_id).map(item => item.physical_channel),
      );
      let nextPhysicalChannel = Math.max(1, Math.min(asset.descriptor.input_channels, row.physical_channel));
      if (usedChannels.has(nextPhysicalChannel)) {
        const free = Array.from({ length: asset.descriptor.input_channels }, (_, i) => i + 1).find(ch => !usedChannels.has(ch));
        if (free) nextPhysicalChannel = free;
      }

      const channelInfo = asset.calibration?.channels?.find(ch => ch.channel_index === nextPhysicalChannel - 1);
      const vPeak = createdNew && host !== 'Dyblue' && row.full_scale_v_peak !== null
        ? row.full_scale_v_peak : authoritativeRangeVForAssetChannel(asset, nextPhysicalChannel - 1, row.full_scale_v_peak ?? undefined);
      const sensitivity = calibrationForMapping(row, workbench.rows, asset.hardware_id, nextPhysicalChannel, channelInfo);
      if (!hasTrustedCalibration(channelInfo) && sensitivity.sensitivity_mv_pa !== null) {
        asset = (await saveChannelCalibration(asset, nextPhysicalChannel - 1, vPeak, sensitivity.sensitivity_mv_pa)).asset;
      }

      const finalAsset = asset;
      await updateWorkbench(doc => ({
        ...doc,
        known_hardware_ids: createdNew && !doc.known_hardware_ids.includes(finalAsset.hardware_id)
          ? [...doc.known_hardware_ids, finalAsset.hardware_id]
          : doc.known_hardware_ids,
        rows: doc.rows.map(item => item.id === row.id ? {
          ...item,
          hardware_id: finalAsset.hardware_id,
          device_id: endpoint.id,
          device_name: endpoint.name,
          physical_channel: nextPhysicalChannel,
          sample_rate: finalAsset.descriptor.sample_rate_hz,
          full_scale_v_peak: vPeak,
          input_type: authoritativeInputTypeForAssetChannel(finalAsset, nextPhysicalChannel - 1),
          ...sensitivity,
        } : item),
      }));
    } catch (error) {
      if (mountedRef.current) {
        setFeedback({ text: `设置系统设备失败：${sanitizeDeviceText(errorMessage(error))}`, error: true });
      }
    } finally {
      if (mountedRef.current) setRowBusy(previous => ({ ...previous, [row.id]: false }));
    }
  }, [
    canWrite, editsBlocked, workbench, inventory, scannedByHost, bindings,
    findBoundHardwareForEndpoint, bindHardwareToEndpoint, saveChannelCalibration, updateWorkbench, adoptAsset,
  ]);

  const commitName = useCallback(async (row: ChannelRow, raw: string) => {
    const key = `${row.id}:name`;
    setCellDrafts(prev => {
      const next = { ...prev };
      delete next[key];
      return next;
    });
    const trimmed = raw.trim();
    if (!canWrite || editsBlocked || !trimmed || trimmed === row.name || !workbench || !inventory) return;
    const sameHardwareRows = row.hardware_id ? workbench.rows.filter(item => item.hardware_id === row.hardware_id) : [];
    const asset = row.hardware_id ? inventory.find(item => item.hardware_id === row.hardware_id) : undefined;
    if (asset && sameHardwareRows.length === 1) {
      setRowBusy(prev => ({ ...prev, [row.id]: true }));
      try {
        const nextAlias = suggestUniqueAlias(trimmed, inventory, asset.hardware_id);
        await renameAsset(asset, nextAlias);
      } catch (error) {
        if (mountedRef.current) {
          setFeedback({ text: `更新名称失败：${sanitizeDeviceText(errorMessage(error))}`, error: true });
          return;
        }
      } finally {
        if (mountedRef.current) setRowBusy(prev => ({ ...prev, [row.id]: false }));
      }
    }
    updateWorkbench(doc => ({
      ...doc,
      rows: doc.rows.map(item => item.id === row.id ? { ...item, name: trimmed } : item),
    }));
  }, [canWrite, editsBlocked, workbench, inventory, updateWorkbench, renameAsset]);

  const commitPhysicalValues = useCallback(async (
    rowId: string, nextVPeak: number, editedSensitivityMvPa?: number, origin: 'table' | 'settings' = 'table',
  ): Promise<CommitPhysicalValuesResult> => {
    const prevDoc = verifiedWorkbenchRef.current;
    const row = prevDoc?.rows.find(item => item.id === rowId);
    const fail = (message: string, uncertain = false): CommitPhysicalValuesResult => {
      if (mountedRef.current) setFeedback({ text: message, error: true });
      return { ok: false, ...(uncertain && { uncertain }), message };
    };
    if (!canWrite || editsBlocked || !prevDoc || !inventory || !row) return fail('当前无法保存通道参数');
    const asset = inventory.find(item => item.hardware_id === row.hardware_id);
    const channelIndex = row.physical_channel - 1;
    if (row.protocol === 'Dyblue' && !DYBLUE_RANGE_OPTIONS_V.some(range => range === nextVPeak)) return fail('请选择有效的网口设备量程');
    const prevChannel = asset?.calibration.channels.find(ch => ch.channel_index === channelIndex);
    const previousRange = asset ? authoritativeRangeVForAssetChannel(asset, channelIndex, row.full_scale_v_peak ?? undefined)
      : row.full_scale_v_peak ?? (row.protocol === 'Dyblue' ? DYBLUE_DEFAULT_RANGE_V : DEFAULT_CARD_V_PEAK);
    const matches = (item: ChannelRow) => item.id === row.id || (!!asset && item.hardware_id === asset.hardware_id
      && item.physical_channel === row.physical_channel);
    const calibration = editedSensitivityMvPa !== undefined ? {
      sensitivity_mv_pa: editedSensitivityMvPa,
      calibration_source: 'manual' as const,
      last_calibrated_at_ms: Date.now(),
    } : origin === 'settings' && asset && !hasTrustedCalibration(prevChannel)
      ? channelSensitivityForRow(row, prevChannel) : null;
    if (calibration && calibration.sensitivity_mv_pa === null) return fail('缺少有效灵敏度');
    if (!calibration && row.full_scale_v_peak === nextVPeak && previousRange === nextVPeak) {
      if (!asset) return { ok: true, kind: 'workbench_only' };
      const status = bindings[asset.hardware_id];
      const binding = status && 'result' in status && status.result.state === 'bound' ? status.result.binding : null;
      return { ok: true, kind: 'managed', asset, binding };
    }
    const nextDoc: WorkbenchDocument = {
      ...prevDoc,
      rows: prevDoc.rows.map(item => matches(item) ? { ...item, full_scale_v_peak: nextVPeak, ...calibration } : item),
    };
    const repairDoc = asset && previousRange !== nextVPeak ? {
      ...prevDoc,
      rows: prevDoc.rows.map(item => matches(item) ? { ...item, full_scale_v_peak: nextVPeak } : item),
    } : null;
    setRowBusy(prev => ({ ...prev, [rowId]: true }));
    setFeedback(null);
    try {
      let result: Extract<CommitPhysicalValuesResult, { ok: true }> = { ok: true, kind: 'workbench_only' };
      if (asset) {
        try {
          if (calibration?.sensitivity_mv_pa != null) {
            const committed = await saveChannelCalibration(asset, channelIndex, nextVPeak, calibration.sensitivity_mv_pa);
            result = { ok: true, kind: 'managed', ...committed };
          } else {
            const updated = await writeCalibration(asset, channelIndex, nextVPeak, null);
            // A range-only save repairs the workbench on the backend. Read it back instead of rewriting it.
            try {
              const diskDoc = await loadStoredWorkbenchStrict();
              adoptVerifiedWorkbench(diskDoc);
              if (!diskDoc.rows.some(item => item.id === rowId && item.hardware_id === asset.hardware_id
                && item.physical_channel === row.physical_channel)
                || diskDoc.rows.some(item => matches(item) && item.full_scale_v_peak !== nextVPeak)) {
                throw new Error('磁盘量程与保存结果不一致');
              }
            } catch (error) {
              setLoadError('量程变更结果待核对，请重新读取。');
              return fail(`量程变更结果待核对：${sanitizeDeviceText(errorMessage(error))}`, true);
            }
            const status = await checkBinding(updated);
            const binding = 'result' in status && status.result.state === 'bound' ? status.result.binding : null;
            return { ok: true, kind: 'managed', asset: updated, binding };
          }
        } catch (error) {
          const message = sanitizeDeviceText(errorMessage(error));
          if (!calibration) {
            const code = isObject(error) ? error.code : undefined;
            // The range intent can be durable even when its sidecar replay returns a storage error.
            if (code === 'STORAGE_ERROR' || message.startsWith('量程变更已')
              || (code !== 'STALE_REVISION' && isAmbiguousWriteError(error))) {
              setLoadError('量程变更结果待核对，请重新读取。');
              return fail(`量程变更结果待核对：${message}`, true);
            }
            return fail(`保存校准失败：${message}`);
          }
          if (!isAmbiguousWriteError(error)) return fail(`保存校准失败：${message}`);
          setLoadError('校准写入结果待核对，请重新读取。');
          return fail(`校准写入结果待核对：${message}`, true);
        }
      }
      try {
        await saveWorkbench(nextDoc);
        return result;
      } catch (error) {
        if (isAmbiguousWriteError(error)) {
          let diskDoc: WorkbenchDocument;
          try { diskDoc = await loadStoredWorkbenchStrict(); }
          catch {
            setLoadError('参数保存结果未确认，请重新读取。');
            return fail('参数保存结果未确认，无法读取磁盘状态。', true);
          }
          adoptVerifiedWorkbench(diskDoc);
          if (sameWorkbench(diskDoc, nextDoc)) return result;
          if (!sameWorkbench(diskDoc, prevDoc)) return fail(repairDoc && sameWorkbench(diskDoc, repairDoc)
            ? '量程变更已同步至磁盘，其余修改未确认，已加载最新状态'
            : '参数保存结果未确认，已加载最新状态。', true);
        }
        if (result.kind === 'managed') {
          try {
            const restored = await writeCalibration(result.asset, channelIndex, previousRange,
              { trusted: prevChannel?.trusted === true, correction_db: prevChannel?.correction_db ?? null,
                snapshot_copy: true, standard_spl: prevChannel?.standard_spl ?? null });
            await checkBinding(restored);
          } catch (rollbackError) {
            setLoadError('校准恢复结果待核对，请重新读取。');
            return fail(`校准恢复结果待核对：${sanitizeDeviceText(errorMessage(rollbackError))}`, true);
          }
        }
        return fail(`保存参数失败：${sanitizeDeviceText(errorMessage(error))}`);
      }
    } finally {
      if (mountedRef.current) setRowBusy(prev => ({ ...prev, [rowId]: false }));
    }
  }, [canWrite, editsBlocked, inventory, bindings, saveChannelCalibration, saveWorkbench, adoptVerifiedWorkbench, writeCalibration, checkBinding]);

  const commitInputType = useCallback(async (rowId: string, nextInputType: DyblueInputType) => {
    const prevDoc = verifiedWorkbenchRef.current;
    const row = prevDoc?.rows.find(item => item.id === rowId);
    if (!canWrite || editsBlocked || !prevDoc || !inventory || row?.protocol !== 'Dyblue') return;
    const asset = inventory.find(item => item.hardware_id === row.hardware_id);
    const channelIndex = row.physical_channel - 1;
    if (row.input_type === nextInputType && (!asset || authoritativeInputTypeForAssetChannel(asset, channelIndex) === nextInputType)) return;

    setRowBusy(prev => ({ ...prev, [rowId]: true }));
    setFeedback(null);
    let verifying = false;
    try {
      if (!asset) {
        await saveWorkbench({ ...prevDoc, rows: prevDoc.rows.map(item =>
          item.id === rowId ? { ...item, input_type: nextInputType } : item) });
        return;
      }
      const currentRange = authoritativeRangeVForAssetChannel(asset, channelIndex);
      const updated = await writeCalibration(asset, channelIndex, currentRange, null, nextInputType);
      // The backend repairs all rows mapped to the channel; do not overwrite that repair.
      verifying = true;
      const diskDoc = await loadStoredWorkbenchStrict();
      const matches = (item: ChannelRow) => item.hardware_id === asset.hardware_id && item.physical_channel === row.physical_channel;
      if (!diskDoc.rows.some(item => matches(item) && item.id === rowId)
        || diskDoc.rows.some(item => matches(item) && item.input_type !== nextInputType)) {
        throw new Error('磁盘输入模式与保存结果不一致');
      }
      adoptVerifiedWorkbench(diskDoc);
      await checkBinding(updated);
    } catch (error) {
      if (verifying || (isObject(error) && error.code === 'STORAGE_ERROR') || isAmbiguousWriteError(error)) {
        setLoadError('输入模式变更结果待核对，请重新读取。');
      } else {
        setFeedback({ text: `输入模式保存失败：${sanitizeDeviceText(errorMessage(error))}`, error: true });
      }
    } finally {
      if (mountedRef.current) setRowBusy(prev => ({ ...prev, [rowId]: false }));
    }
  }, [canWrite, editsBlocked, inventory, saveWorkbench, writeCalibration, adoptVerifiedWorkbench, checkBinding]);

  const commitCellNumber = useCallback((row: ChannelRow, kind: 'range' | 'sens', raw: string) => {
    const key = `${row.id}:${kind}`;
    setCellDrafts(prev => {
      const next = { ...prev };
      delete next[key];
      return next;
    });
    if (!canWrite || editsBlocked) return;
    const parsed = Number(raw.trim());
    if (!raw.trim() || !Number.isFinite(parsed) || parsed <= 0) {
      setFeedback({ text: kind === 'range' ? '采集卡量程必须大于 0 V。' : '灵敏度必须大于 0 mV/Pa。', error: true });
      return;
    }
    const latest = verifiedWorkbenchRef.current?.rows.find(item => item.id === row.id);
    if (!latest) return;
    const prevRange = latest.full_scale_v_peak ?? (latest.protocol === 'Dyblue' ? DYBLUE_DEFAULT_RANGE_V : DEFAULT_CARD_V_PEAK);
    if (kind === 'range') {
      const displayedRange = latest.protocol === 'Dyblue' ? latest.full_scale_v_peak : Number(cleanNumericText(prevRange));
      if (parsed === displayedRange) return;
      void commitPhysicalValues(row.id, parsed);
    } else {
      if (parsed === latest.sensitivity_mv_pa || parsed === Number(cleanNumericText(latest.sensitivity_mv_pa))) return;
      void commitPhysicalValues(row.id, prevRange, parsed);
    }
  }, [canWrite, editsBlocked, commitPhysicalValues]);

  const changePhysicalChannel = useCallback(async (row: ChannelRow, nextCh: number) => {
    if (!canWrite || editsBlocked || !workbench || !inventory || nextCh === row.physical_channel) return;
    const asset = row.hardware_id ? inventory.find(item => item.hardware_id === row.hardware_id) : undefined;
    if (!asset) {
      updateWorkbench(doc => ({
        ...doc,
        rows: doc.rows.map(item => item.id === row.id ? { ...item, physical_channel: nextCh } : item),
      }));
      return;
    }
    const channelData = asset.calibration?.channels?.find(ch => ch.channel_index === nextCh - 1);
    const vPeak = authoritativeRangeVForAssetChannel(asset, nextCh - 1, row.full_scale_v_peak ?? undefined);
    const sensitivity = calibrationForMapping(row, workbench.rows, asset.hardware_id, nextCh, channelData);
    if (!hasTrustedCalibration(channelData) && sensitivity.sensitivity_mv_pa !== null) {
      setRowBusy(prev => ({ ...prev, [row.id]: true }));
      try {
        await saveChannelCalibration(asset, nextCh - 1, vPeak, sensitivity.sensitivity_mv_pa);
      } catch (error) {
        if (mountedRef.current) {
          setFeedback({ text: `切换通道校准同步失败：${sanitizeDeviceText(errorMessage(error))}`, error: true });
        }
        return;
      } finally {
        if (mountedRef.current) setRowBusy(prev => ({ ...prev, [row.id]: false }));
      }
    }
    updateWorkbench(doc => ({
      ...doc,
      rows: doc.rows.map(item => item.id === row.id ? {
        ...item,
        physical_channel: nextCh,
        full_scale_v_peak: vPeak,
        input_type: authoritativeInputTypeForAssetChannel(asset, nextCh - 1),
        ...sensitivity,
      } : item),
    }));
  }, [canWrite, editsBlocked, workbench, inventory, saveChannelCalibration, updateWorkbench]);

  const changeRowRate = useCallback(async (row: ChannelRow, nextRate: number) => {
    const prevDoc = verifiedWorkbenchRef.current;
    if (!canWrite || editsBlocked || !prevDoc || !inventory || nextRate === row.sample_rate) return;
    if (!row.hardware_id) {
      updateWorkbench(doc => ({
        ...doc,
        rows: doc.rows.map(item => item.id === row.id ? { ...item, sample_rate: nextRate } : item),
      }));
      return;
    }
    const oldAsset = inventory.find(item => item.hardware_id === row.hardware_id);
    if (!oldAsset) return;
    if (oldAsset.in_use) {
      setFeedback({ text: '仍有检测配置引用此设备，请先解除绑定再切换采样率。', error: true });
      return;
    }
    const status = bindings[oldAsset.hardware_id];
    const binding = status && !status.pending && 'result' in status ? status.result.binding : null;
    if (!binding) {
      setFeedback({ text: '请先确认设备绑定后再修改采样率。', error: true });
      return;
    }
    const endpoint = (scannedByHost[binding.host] ?? []).find(item => item.id === binding.device_id);
    if (!endpoint) {
      setFeedback({ text: '设备离线，请先点击「刷新设备」确认可用采样率。', error: true });
      return;
    }
    const maxCh = maxChannelsFor(endpoint, nextRate);
    const affectedRows = prevDoc.rows.filter(item => item.hardware_id === oldAsset.hardware_id);
    if (affectedRows.some(item => item.physical_channel > maxCh)) {
      setFeedback({ text: `当前设备在 ${nextRate} Hz 下仅支持 ${maxCh} 通道。`, error: true });
      return;
    }
    setMutating(true);
    setFeedback(null);
    let replacement: ManagedInput | undefined;
    let backup: ManagedInput | undefined;
    let switched = false;
    let uncertain = false;
    const readBindingRevision = async (asset: ManagedInput) => {
      const state = readBinding(await invokeManagedHardware<BindingState>('devices.native_binding', { hardware_id: asset.hardware_id }), asset);
      return state.binding_revision;
    };
    const restoreOriginal = async () => {
      uncertain = true; // The outer catch must not retry a partial rollback.
      // Never delete the replacement while a verified workbench still points to it.
      if (switched) {
        try {
          await saveWorkbench(prevDoc);
        } catch (error) {
          if (!isAmbiguousWriteError(error)) throw error;
          const diskDoc = await loadStoredWorkbenchStrict();
          adoptVerifiedWorkbench(diskDoc);
          if (!sameWorkbench(diskDoc, prevDoc)) throw new Error('磁盘通道配置未恢复为切换前的状态');
        }
      }
      if (replacement) await removeAsset(replacement);
      if (backup) {
        const original = await renameAsset(backup, oldAsset.alias);
        const revision = await readBindingRevision(original);
        await bindHardwareToEndpoint(original, binding.host, endpoint, revision);
      }
      await refreshInventoryAndBindings();
      uncertain = false;
    };
    try {
      // Prefixes keep the staging aliases distinct even for 80-character aliases.
      const tempAlias = suggestUniqueAlias(`暂存-${nextRate}-${oldAsset.alias}`, inventory);
      const backupAlias = suggestUniqueAlias(`备份-${oldAsset.hardware_id}-${oldAsset.alias}`, inventory);
      const registered = await invokeManagedHardware<{ managed_input: ManagedInput }>('devices.register_managed_input', {
        host: binding.host, device_id: endpoint.id, alias: tempAlias, sample_rate: nextRate, channels: maxCh,
      });
      if (!validAsset(registered?.managed_input)) throw new Error('登记输入设备回执不完整');
      replacement = registered.managed_input;
      adoptAsset(replacement);
      await bindHardwareToEndpoint(replacement, binding.host, endpoint, null);
      for (const ch of oldAsset.calibration.channels) {
        if (ch.channel_index >= maxCh) continue;
        const vPeak = authoritativeRangeVForAssetChannel(oldAsset, ch.channel_index);
        const mode = authoritativeInputTypeForAssetChannel(oldAsset, ch.channel_index);
        const defaultRange = binding.host === 'Dyblue' ? DYBLUE_DEFAULT_RANGE_V : DEFAULT_CARD_V_PEAK;
        if (!ch.trusted && vPeak === defaultRange && (mode === null || mode === DYBLUE_DEFAULT_INPUT_TYPE)) continue;
        replacement = await writeCalibration(replacement, ch.channel_index, vPeak,
          mode !== null && !ch.trusted ? null : { trusted: ch.trusted, correction_db: ch.trusted ? ch.correction_db : null,
            snapshot_copy: true, standard_spl: ch.standard_spl ?? null }, mode ?? undefined);
      }
      const replacementRevision = await readBindingRevision(replacement);
      backup = await renameAsset(oldAsset, backupAlias);
      replacement = await renameAsset(replacement, oldAsset.alias);
      await bindHardwareToEndpoint(replacement, binding.host, endpoint, replacementRevision);

      const replacementId = replacement.hardware_id;
      const nextDoc = {
        ...prevDoc,
        known_hardware_ids: [...prevDoc.known_hardware_ids.filter(id => id !== oldAsset.hardware_id), replacementId],
        rows: prevDoc.rows.map(item => item.hardware_id === oldAsset.hardware_id
          ? { ...item, hardware_id: replacementId, sample_rate: nextRate }
          : item),
      };
      try {
        await saveWorkbench(nextDoc);
        switched = true;
      } catch (error) {
        if (!isAmbiguousWriteError(error)) throw error;
        uncertain = true;
        const diskDoc = await loadStoredWorkbenchStrict();
        adoptVerifiedWorkbench(diskDoc);
        const movedTo = (id: string, other: string) => affectedRows.every(row =>
          diskDoc.rows.some(item => item.id === row.id && item.hardware_id === id))
          && !diskDoc.rows.some(item => item.hardware_id === other);
        if (movedTo(replacementId, oldAsset.hardware_id)) switched = true;
        else if (movedTo(oldAsset.hardware_id, replacementId)) {
          await restoreOriginal();
          setFeedback({ text: '切换采样率失败：已保留原设备。', error: true });
          return;
        } else throw new Error('磁盘通道映射与切换前后的配置均不一致');
        uncertain = false;
      }

      try {
        await removeAsset(backup);
      } catch (error) {
        let retainedOriginal = true;
        if (isAmbiguousWriteError(error)) {
          uncertain = true;
          const inputs = await loadInventory();
          retainedOriginal = inputs.some(item => item.hardware_id === oldAsset.hardware_id);
          if (!inputs.some(item => item.hardware_id === replacementId)) throw new Error('未找到替换设备');
          setInventory(inputs);
          uncertain = false;
        }
        if (retainedOriginal) {
          await restoreOriginal();
          setFeedback({ text: `切换采样率失败，已恢复原设备：${sanitizeDeviceText(errorMessage(error))}`, error: true });
          return;
        }
        forgetAsset(oldAsset);
      }
      setFeedback({ text: `采样率已切换至 ${nextRate} Hz。`, error: false });
    } catch (error) {
      // An ambiguous staging mutation, workbench save or deletion must not trigger destructive cleanup.
      if (!switched && !uncertain && !isAmbiguousWriteError(error)) {
        try { await restoreOriginal(); }
        catch { uncertain = true; }
      } else uncertain = true;
      const message = sanitizeDeviceText(errorMessage(error));
      if (uncertain) setLoadError('切换采样率结果未确认，请重新读取后核对设备和通道配置。');
      setFeedback({ text: uncertain ? `切换采样率结果未确认：${message}` : `切换采样率失败：${message}`, error: true });
    } finally {
      if (mountedRef.current) setMutating(false);
    }
  }, [canWrite, editsBlocked, inventory, bindings, scannedByHost, bindHardwareToEndpoint, updateWorkbench,
    adoptAsset, saveWorkbench, adoptVerifiedWorkbench, writeCalibration, renameAsset, removeAsset, forgetAsset, refreshInventoryAndBindings]);

  const handleDeleteRow = useCallback(async (row: ChannelRow) => {
    if (!canWrite || !workbench || !inventory || editsBlocked) return;
    setFeedback(null);
    const siblingCount = row.hardware_id
      ? workbench.rows.filter(item => item.id !== row.id && item.hardware_id === row.hardware_id).length
      : 0;
    const asset = row.hardware_id ? inventory.find(item => item.hardware_id === row.hardware_id) : undefined;
    if (asset && !asset.in_use && siblingCount === 0) {
      if (!canRemove) {
        setFeedback({ text: '当前无移除底层输入设备权限。', error: true });
        return;
      }
      setRowBusy(prev => ({ ...prev, [row.id]: true }));
      try {
        await removeAsset(asset);
        await updateWorkbench(doc => ({
          ...doc,
          known_hardware_ids: doc.known_hardware_ids.filter(id => id !== asset.hardware_id),
          rows: doc.rows.filter(item => item.id !== row.id),
        }));
      } catch (error) {
        if (mountedRef.current) {
          setFeedback({ text: sanitizeDeviceText(errorMessage(error)), error: true });
        }
      } finally {
        if (mountedRef.current) setRowBusy(prev => ({ ...prev, [row.id]: false }));
      }
      return;
    }
    await updateWorkbench(doc => ({
      ...doc,
      rows: doc.rows.filter(item => item.id !== row.id),
    }));
  }, [canWrite, workbench, inventory, editsBlocked, canRemove, updateWorkbench, removeAsset]);

  const openCalibration = useCallback((row: ChannelRow) => {
    if (editsBlocked) return;
    returnFocusRowRef.current = row.id;
    setCalibrationRowId(row.id);
  }, [editsBlocked]);

  const closeCalibration = useCallback(() => {
    const focusId = returnFocusRowRef.current;
    setCalibrationRowId(null);
    const focusButton = () => {
      if (!mountedRef.current || !focusId) return;
      const buttons = tableWrapRef.current?.querySelectorAll<HTMLButtonElement>('button[data-calibration-row]');
      Array.from(buttons ?? []).find(button => button.dataset.calibrationRow === focusId)?.focus();
      returnFocusRowRef.current = null;
    };
    if (typeof window !== 'undefined' && typeof window.requestAnimationFrame === 'function') {
      window.requestAnimationFrame(focusButton);
    } else {
      focusButton();
    }
  }, []);

  const handleAppliedCapture = useCallback(async (rowId: string, candidateMvPa: number, committedAsset: unknown) => {
    const doc = verifiedWorkbenchRef.current;
    const row = doc?.rows.find(item => item.id === rowId);
    try {
      if (!doc || !row) throw new Error('通道行已不存在');
      if (!validAsset(committedAsset) || committedAsset.hardware_id !== row.hardware_id) throw new Error('校准更新回执与当前设备不一致');
      adoptAsset(committedAsset);
      const calibratedAt = Date.now();
      await saveWorkbench({
        ...doc,
        rows: doc.rows.map(item => item.hardware_id === row.hardware_id && item.physical_channel === row.physical_channel ? {
          ...item,
          sensitivity_mv_pa: candidateMvPa,
          calibration_source: 'acoustic_capture',
          last_calibrated_at_ms: calibratedAt,
        } : item),
      });
    } catch (error) {
      const pendingSync = '校准已写入硬件配置，通道列表保存失败，请重新读取。';
      if (mountedRef.current) setLoadError(pendingSync);
      throw new Error(`${pendingSync}${errorMessage(error)}`);
    }
    await refreshInventoryAndBindings();
  }, [adoptAsset, saveWorkbench, refreshInventoryAndBindings]);

  const noteRow = workbench?.rows.find(item => item.id === noteRowId) ?? null;

  const rowMenuActions: RowMenuAction[] = useMemo(() => {
    if (!rowMenu.anchor) return [];
    if (rowMenu.anchor.rowId === null) {
      return canWrite ? [{ id: 'add', label: '新增输入', disabled: editsBlocked, onSelect: handleAddRow }] : [];
    }
    const target = workbench?.rows.find(item => item.id === rowMenu.anchor?.rowId);
    if (!target) return [];
    const actions: RowMenuAction[] = [
      {
        id: 'note',
        label: target.sensor_notes ? '编辑备注' : '添加备注',
        disabled: editsBlocked,
        onSelect: () => setNoteRowId(target.id),
      },
      {
        id: 'calibrate',
        label: '校准…',
        disabled: editsBlocked,
        onSelect: () => openCalibration(target),
      },
    ];
    const asset = inventory?.find(item => item.hardware_id === target.hardware_id);
    if (canWrite && (canRemove || !asset || asset.in_use || workbench?.rows.some(row => row.id !== target.id && row.hardware_id === asset.hardware_id))) {
      actions.push({
        id: 'delete',
        label: '删除',
        danger: true,
        disabled: editsBlocked,
        onSelect: () => void handleDeleteRow(target),
      });
    }
    return actions;
  }, [rowMenu.anchor, canWrite, canRemove, editsBlocked, workbench?.rows, inventory, handleAddRow, openCalibration, handleDeleteRow]);

  const ready = supported && permitted && inventory !== null && workbench !== null;
  const scanErrorSummary = [
    scanErrors.Wasapi ? `WASAPI: ${scanErrors.Wasapi}` : '',
    scanErrors.Asio ? `ASIO: ${scanErrors.Asio}` : '',
    scanErrors.Dyblue ? `dyblue: ${scanErrors.Dyblue}` : '',
  ].filter(Boolean).join('；');

  return (
    <section className="panel develop-audio-hardware-page" aria-labelledby="develop-audio-hardware-heading">
      <div className="audio-hardware-toolbar">
        <div className="audio-hardware-toolbar-left">
          <h2 id="develop-audio-hardware-heading">采集硬件</h2>
          {permitted && supported && (
            <>
              <span className="audio-hardware-count">
                {ready ? `输入 ${workbench.rows.length}` : cachedWorkbench ? `上次读取：输入 ${cachedWorkbench.rows.length}` : '正在读取…'}
              </span>
              <button
                type="button"
                className="secondary compact"
                disabled={blocked || scanBusy || mutating || anyRowBusy || showEndpoints}
                onClick={() => scanAllHosts(true)}
              >
                {scanBusy ? '刷新中…' : '刷新设备'}
              </button>
              <button type="button" className="secondary compact"
                disabled={blocked || scanBusy || mutating || anyRowBusy || showEndpoints}
                onClick={() => setShowEndpoints(true)}>网口设备</button>
              {canWrite && (
                <button
                  type="button"
                  className="primary compact"
                  disabled={editsBlocked || !ready}
                  onClick={handleAddRow}
                >
                  新增输入
                </button>
              )}
            </>
          )}
        </div>
        <div className="audio-hardware-toolbar-right">
          {blocked && <span className="inline-pill-hint">当前录音或 PLC 监听中，暂不可修改采集硬件</span>}
          {scanErrorSummary && !feedback && (
            <span className="inline-pill-hint error" role="alert" title={scanErrorSummary}>
              {scanErrorSummary}
            </span>
          )}
          {feedback && (
            <span
              className={`inline-pill-hint${feedback.error ? ' error' : ' ok'}`}
              role={feedback.error ? 'alert' : 'status'}
              title={feedback.text}
            >
              {feedback.text}
            </span>
          )}
        </div>
      </div>

      {!permitted ? (
        <p className="disabled-hint">管理员或工程师可管理采集硬件。</p>
      ) : !supported ? (
        <p className="disabled-hint">当前后端未提供输入硬件配置。</p>
      ) : (
        <>
          {loadError && (
            <div className="error-banner" role="alert">
              读取采集硬件失败：{loadError}{' '}
              <button className="secondary compact" type="button" onClick={onRetry}>重新读取</button>
            </div>
          )}

          {hasConflict && (
            <div className="error-banner" role="alert">
              输入设备量程冲突：磁盘记录与硬件量程不一致，未自动覆盖。请核对量程后再录制。{' '}
              <button type="button" className="secondary compact" disabled={loading || mutating || anyRowBusy || !!calibrationRowId} onClick={onRetry}>重新读取</button>
            </div>
          )}

          {ready && (
            <div className="audio-table-scroll" ref={tableWrapRef}>
              <table
                className="audio-table"
                aria-label="采集输入硬件"
                style={{ width: `${columns.total}px`, minWidth: '100%' }}
              >
                <colgroup>
                  {columns.columns.map(column => (
                    <col key={column.id} data-column={column.id} style={{ width: `${columns.widths[column.id]}px` }} />
                  ))}
                </colgroup>
                <thead>
                  <tr>
                    {columns.columns.map(column => (
                      <th
                        key={column.id}
                        aria-label={column.label}
                        data-column={column.id}
                        tabIndex={0}
                        title="拖动排序；Alt+方向键调整顺序；右键选择列"
                        onPointerDown={event => columns.startReorder(column.id, event)}
                        onContextMenu={columnMenu.context}
                        onKeyDown={event => {
                          if (event.target !== event.currentTarget) return;
                          if (event.altKey && (event.key === 'ArrowLeft' || event.key === 'ArrowRight')) {
                            event.preventDefault();
                            columns.shift(column.id, event.key === 'ArrowLeft' ? -1 : 1);
                            return;
                          }
                          columnMenu.keyboard(event);
                        }}
                      >
                        {column.label}
                        <span
                          role="separator"
                          tabIndex={0}
                          aria-label={`调整${column.label}列宽`}
                          aria-orientation="vertical"
                          aria-valuemin={column.min}
                          aria-valuemax={columns.maxWidth}
                          aria-valuenow={columns.widths[column.id]}
                          className="audio-column-resize"
                          onPointerDown={event => columns.startResize(column.id, event)}
                          onKeyDown={event => {
                            if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
                            event.preventDefault();
                            event.stopPropagation();
                            const step = event.shiftKey ? 24 : 8;
                            columns.resize(column.id, columns.widths[column.id] + (event.key === 'ArrowRight' ? step : -step));
                          }}
                        />
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {workbench.rows.map(row => {
                    const busy = rowBusy[row.id] === true;
                    const rowDisabled = editsBlocked || busy || !canWrite;
                    const endpoints = scannedByHost[row.protocol] ?? [];
                    const dupCounts = new Map<string, number>();
                    for (const item of endpoints) dupCounts.set(item.id, (dupCounts.get(item.id) ?? 0) + 1);
                    const currentBinding = row.hardware_id ? bindings[row.hardware_id] : undefined;
                    const activeBinding = currentBinding && !currentBinding.pending && 'result' in currentBinding
                      && currentBinding.result.state === 'bound' ? currentBinding.result.binding : null;
                    const activeEndpoint = endpoints.find(item => item.id === (activeBinding?.device_id ?? row.device_id));
                    const asset = inventory.find(i => i.hardware_id === row.hardware_id);
                    const maxChannel = Math.max(
                      activeEndpoint ? maxChannelsFor(activeEndpoint, row.sample_rate) : 0,
                      asset?.descriptor.input_channels ?? 0,
                    );
                    const rates = activeEndpoint ? supportedRatesForDevice(activeEndpoint, row.physical_channel)
                      : (row.sample_rate ? [row.sample_rate] : []);
                    const statusInfo = rowConnectionStatus(row, inventory, bindings, scannedByHost);
                    const calStatus = rowCalibrationStatus(row, inventory);
                    const chainRange = rowChainRangeSpl(row);
                    const selectedEndpointValue = activeBinding?.device_id ?? (row.hardware_id && !activeEndpoint ? '__offline__' : '');

                    const nameDraftKey = `${row.id}:name`;
                    const nameValue = Object.hasOwn(cellDrafts, nameDraftKey) ? cellDrafts[nameDraftKey] : row.name;
                    const sensDraftKey = `${row.id}:sens`;
                    const sensValue = Object.hasOwn(cellDrafts, sensDraftKey)
                      ? cellDrafts[sensDraftKey]
                      : cleanNumericText(row.sensitivity_mv_pa);
                    const rangeDraftKey = `${row.id}:range`;
                    const rangeValue = Object.hasOwn(cellDrafts, rangeDraftKey)
                      ? cellDrafts[rangeDraftKey]
                      : cleanNumericText(row.full_scale_v_peak ?? (row.protocol === 'Dyblue' ? DYBLUE_DEFAULT_RANGE_V : DEFAULT_CARD_V_PEAK));

                    const cells: Record<AudioColumnId, ReactNode> = {
                      enabled: (
                        <td key="enabled" data-column="enabled">
                          <input
                            type="checkbox"
                            aria-label={`${row.name}启用`}
                            checked={row.enabled}
                            disabled={rowDisabled}
                            onChange={event => updateWorkbench(doc => ({
                              ...doc,
                              rows: doc.rows.map(item => item.id === row.id ? { ...item, enabled: event.target.checked } : item),
                            }))}
                          />
                        </td>
                      ),
                      name: (
                        <td key="name" data-column="name" title={row.name}>
                          <input
                            type="text"
                            aria-label={`${row.name}名称`}
                            value={nameValue}
                            disabled={rowDisabled}
                            onChange={event => setCellDrafts(prev => ({ ...prev, [nameDraftKey]: event.target.value }))}
                            onBlur={event => void commitName(row, event.target.value)}
                            onKeyDown={event => {
                              if (event.key === 'Enter') {
                                event.preventDefault();
                                void commitName(row, event.currentTarget.value);
                              } else if (event.key === 'Escape') {
                                event.preventDefault();
                                setCellDrafts(prev => {
                                  const next = { ...prev };
                                  delete next[nameDraftKey];
                                  return next;
                                });
                              }
                            }}
                          />
                        </td>
                      ),
                      device: (
                        <td
                          key="device"
                          data-column="device"
                          className="audio-device"
                          title={[row.device_name, statusInfo.detail].filter(Boolean).join('；') || undefined}
                        >
                          <select
                            aria-label={`${row.name}设备`}
                            className={statusInfo.tone === 'warn' || statusInfo.tone === 'error' ? 'audio-warning' : undefined}
                            value={selectedEndpointValue}
                            disabled={rowDisabled}
                            onChange={event => void selectDeviceForRow(row, event.target.value)}
                          >
                            <option value="">选择设备</option>
                            {selectedEndpointValue === '__offline__' && row.device_name && (
                              <option value="__offline__">{row.device_name}（离线）</option>
                            )}
                            {activeBinding && !endpoints.some(item => item.id === activeBinding.device_id) && (
                              <option value={activeBinding.device_id}>{activeBinding.device_name}（离线）</option>
                            )}
                            {endpoints.map((endpoint, idx) => {
                              const duplicate = (dupCounts.get(endpoint.id) ?? 0) > 1;
                              const usable = !!endpoint.id && supportedFormatsOf(endpoint).length > 0 && !duplicate;
                              return (
                                <option key={`${endpoint.id}-${idx}`} value={endpoint.id} disabled={!usable}>
                                  {endpoint.name}{duplicate ? '（ID重复）' : supportedFormatsOf(endpoint).length ? '' : '（能力不可用）'}
                                </option>
                              );
                            })}
                          </select>
                        </td>
                      ),
                      channel: (
                        <td key="channel" data-column="channel" title={`CH${row.physical_channel}`}>
                          <select
                            aria-label={`${row.name}通道`}
                            value={row.physical_channel}
                            disabled={rowDisabled || maxChannel <= 0}
                            onChange={event => void changePhysicalChannel(row, Number(event.target.value))}
                          >
                            {row.physical_channel > maxChannel && (
                              <option value={row.physical_channel}>CH{row.physical_channel}</option>
                            )}
                            {Array.from({ length: maxChannel }, (_, i) => (
                              <option key={i} value={i + 1}>CH{i + 1}</option>
                            ))}
                          </select>
                        </td>
                      ),
                      'chain-range': (
                        <td
                          key="chain-range"
                          data-column="chain-range"
                        >
                          {chainRange === null ? '未校准' : `${chainRange.toFixed(2)} dB SPL`}
                        </td>
                      ),
                      sensitivity: (
                        <td
                          key="sensitivity"
                          data-column="sensitivity"
                          title={`${sensValue || '未标定'} mV/Pa`}
                        >
                          <div className="audio-number-unit">
                            <input
                              type="number"
                              step="any"
                              aria-label={`${row.name}灵敏度`}
                              value={sensValue}
                              disabled={rowDisabled}
                              onChange={event => setCellDrafts(prev => ({ ...prev, [sensDraftKey]: event.target.value }))}
                              onBlur={event => commitCellNumber(row, 'sens', event.target.value)}
                              onKeyDown={event => {
                                if (event.key === 'Enter') {
                                  event.preventDefault();
                                  commitCellNumber(row, 'sens', event.currentTarget.value);
                                } else if (event.key === 'Escape') {
                                  event.preventDefault();
                                  setCellDrafts(prev => {
                                    const next = { ...prev };
                                    delete next[sensDraftKey];
                                    return next;
                                  });
                                }
                              }}
                            />
                            <span>mV/Pa</span>
                          </div>
                        </td>
                      ),
                      'card-range': (
                        <td
                          key="card-range"
                          data-column="card-range"
                        >
                          {row.protocol === 'Dyblue' ? (
                            <select aria-label={`${row.name}量程`} value={row.full_scale_v_peak ?? ''} disabled={rowDisabled}
                              onChange={event => commitCellNumber(row, 'range', event.target.value)}>
                              {!DYBLUE_RANGE_OPTIONS_V.some(range => range === row.full_scale_v_peak) && (
                                <option value={row.full_scale_v_peak ?? ''} disabled>{row.full_scale_v_peak == null ? '未配置' : dyblueRangeLabel(row.full_scale_v_peak)}</option>
                              )}
                              {DYBLUE_RANGE_OPTIONS_V.map(range => <option key={range} value={range}>{dyblueRangeLabel(range)}</option>)}
                            </select>
                          ) : <div className="audio-number-unit">
                            <span>±</span>
                            <input
                              type="number"
                              step="any"
                              aria-label={`${row.name}量程`}
                              value={rangeValue}
                              disabled={rowDisabled}
                              onChange={event => setCellDrafts(prev => ({ ...prev, [rangeDraftKey]: event.target.value }))}
                              onBlur={event => commitCellNumber(row, 'range', event.target.value)}
                              onKeyDown={event => {
                                if (event.key === 'Enter') {
                                  event.preventDefault();
                                  commitCellNumber(row, 'range', event.currentTarget.value);
                                } else if (event.key === 'Escape') {
                                  event.preventDefault();
                                  setCellDrafts(prev => {
                                    const next = { ...prev };
                                    delete next[rangeDraftKey];
                                    return next;
                                  });
                                }
                              }}
                            />
                            <span>V</span>
                          </div>}
                        </td>
                      ),
                      'input-mode': (
                        <td key="input-mode" data-column="input-mode">
                          {row.protocol === 'Dyblue' ? (
                            <select aria-label={`${row.name}输入模式`} value={row.input_type ?? DYBLUE_DEFAULT_INPUT_TYPE} disabled={rowDisabled}
                              onChange={event => void commitInputType(row.id, event.target.value as DyblueInputType)}>
                              {DYBLUE_INPUT_TYPE_OPTIONS.map(mode => <option key={mode} value={mode}>{dyblueInputTypeLabel(mode)}</option>)}
                            </select>
                          ) : <span className="audio-muted">—</span>}
                        </td>
                      ),
                      calibration: (
                        <td key="calibration" data-column="calibration" className="audio-calibration" title={calStatus}>
                          <span className={calibrationBadgeClass(calStatus)}>{calStatus}</span>
                          <button
                            type="button"
                            data-calibration-row={row.id}
                            className={`calibration-button${calStatus === '未标定' ? ' calibration-unset' : calStatus === '需复核' ? ' calibration-review' : ''}`}
                            disabled={rowDisabled}
                            onClick={() => openCalibration(row)}
                            aria-label={`${row.name}校准`}
                          >
                            校准…
                          </button>
                        </td>
                      ),
                      protocol: (
                        <td key="protocol" data-column="protocol" title={protocolLabel(row.protocol)}>
                          <select
                            aria-label={`${row.name}协议`}
                            value={row.protocol}
                            disabled={rowDisabled}
                            onChange={event => {
                              const nextProtocol = event.target.value as InputHost;
                              updateWorkbench(doc => ({
                                ...doc,
                                rows: doc.rows.map(item => item.id === row.id ? {
                                  ...item,
                                  protocol: nextProtocol,
                                  hardware_id: null,
                                  device_id: null,
                                  device_name: null,
                                  sample_rate: null,
                                  physical_channel: 1,
                                  full_scale_v_peak: nextProtocol === 'Dyblue' ? DYBLUE_DEFAULT_RANGE_V : DEFAULT_CARD_V_PEAK,
                                  input_type: nextProtocol === 'Dyblue' ? DYBLUE_DEFAULT_INPUT_TYPE : null,
                                } : item),
                              }));
                            }}
                          >
                            <option value="Wasapi">WASAPI</option>
                            <option value="Asio">ASIO</option>
                            <option value="Dyblue">dyblue</option>
                          </select>
                        </td>
                      ),
                      rate: (
                        <td key="rate" data-column="rate" title={row.sample_rate ? `${row.sample_rate} Hz` : '未配置'}>
                          <select
                            aria-label={`${row.name}采样率`}
                            value={row.sample_rate ?? ''}
                            disabled={rowDisabled || !rates.length}
                            onChange={event => void changeRowRate(row, Number(event.target.value))}
                          >
                            <option value="" disabled>未配置</option>
                            {row.sample_rate && !rates.includes(row.sample_rate) && (
                              <option value={row.sample_rate}>{row.sample_rate} Hz</option>
                            )}
                            {rates.map(rate => (
                              <option key={rate} value={rate}>{rate} Hz</option>
                            ))}
                          </select>
                        </td>
                      ),
                      status: (
                        <td key="status" data-column="status" title={statusInfo.detail || statusInfo.label}>
                          <div className="audio-status-cell">
                            <span
                              className={
                                statusInfo.tone === 'ok' ? 'audio-status-ok'
                                  : statusInfo.tone === 'warn' ? 'audio-warning'
                                    : statusInfo.tone === 'error' ? 'audio-error-text' : 'audio-muted'
                              }
                            >
                              {statusInfo.label}
                            </span>
                            {statusInfo.label === '待确认' && row.hardware_id && (
                              <button
                                type="button"
                                className="secondary"
                                disabled={rowDisabled}
                                onClick={() => void quickRebindHardware(row.hardware_id!).catch(error => {
                                  setFeedback({ text: sanitizeDeviceText(errorMessage(error)), error: true });
                                })}
                              >
                                确认
                              </button>
                            )}
                          </div>
                        </td>
                      ),
                      actions: (
                        <td key="actions" data-column="actions">
                          <button
                            type="button"
                            className="secondary develop-remove-input"
                            aria-label={`删除${row.name}`}
                            disabled={rowDisabled || (!canRemove && !!asset && !asset.in_use
                              && workbench.rows.filter(i => i.hardware_id === row.hardware_id).length <= 1)}
                            onClick={() => void handleDeleteRow(row)}
                          >
                            删除
                          </button>
                        </td>
                      ),
                    };

                    return (
                      <tr
                        key={row.id}
                        tabIndex={0}
                        aria-label={`${row.name}通道行`}
                        className={!row.enabled ? 'audio-disabled' : ''}
                        onContextMenu={event => rowMenu.openContext(row.id, event)}
                        onKeyDown={event => rowMenu.openKeyboard(row.id, event)}
                      >
                        {columns.columns.map(column => cells[column.id])}
                      </tr>
                    );
                  })}

                  <tr
                    className="audio-blank-row"
                    tabIndex={0}
                    aria-label="输入空白行"
                    onContextMenu={event => rowMenu.openContext(null, event)}
                    onKeyDown={event => rowMenu.openKeyboard(null, event)}
                  >
                    {columns.columns.map(column => (
                      <td key={column.id} data-column={column.id} />
                    ))}
                  </tr>
                </tbody>
              </table>

              {columnMenu.anchor && (
                <AudioColumnMenu
                  anchor={columnMenu.anchor}
                  label="输入列"
                  columns={columns.registry}
                  visible={columns.visible}
                  toggle={columns.toggle}
                  close={columnMenu.close}
                />
              )}

              {rowMenu.anchor && (
                <AudioRowContextMenu
                  anchor={rowMenu.anchor}
                  actions={rowMenuActions}
                  close={rowMenu.close}
                />
              )}
            </div>
          )}
        </>
      )}

      {showEndpoints && permitted && supported && (
        <DyblueEndpointsModal canWrite={canWrite && !blocked} onClose={() => setShowEndpoints(false)} onSaved={() => {
          setShowEndpoints(false);
          scanAllHosts(true);
        }} />
      )}

      {noteRow && (
        <ChannelNoteModal
          rowId={noteRow.id}
          rowName={noteRow.name}
          deviceName={noteRow.device_name}
          physicalChannel={noteRow.physical_channel}
          initialText={noteRow.sensor_notes}
          busy={editsBlocked}
          onSave={text => {
            updateWorkbench(doc => ({
              ...doc,
              rows: doc.rows.map(item => item.id === noteRow.id ? { ...item, sensor_notes: text } : item),
            }));
          }}
          onClose={() => setNoteRowId(null)}
        />
      )}

      {calibrationRowId && workbench && inventory && workbench.rows.length > 0 && (
        <AudioCalibrationModal
          rows={workbench.rows}
          inventory={inventory}
          bindings={bindings}
          initialRowId={calibrationRowId}
          blocked={blocked}
          canWrite={canWrite && !loading && !repairDeferred && !loadError}
          captureEnabled={calibrationCaptureEnabled && !hasConflict && !loading && !repairDeferred && !loadError}
          onSavePhysicalParams={commitPhysicalValues}
          onAppliedCapture={handleAppliedCapture}
          onQuickRebind={quickRebindHardware}
          onClose={closeCalibration}
        />
      )}
    </section>
  );
}
