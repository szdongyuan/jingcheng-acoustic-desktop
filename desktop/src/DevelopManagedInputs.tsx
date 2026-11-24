import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { errorMessage, invoke } from './backend';
import {
  DEFAULT_CARD_V_PEAK,
  DEFAULT_SENSITIVITY_MV_PA,
  cleanNumericText,
  correctionDbFromPhysical,
  sanitizeDeviceText,
  sensitivityMvPaFromCorrectionDb,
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
  WORKBENCH_STORAGE_KEY,
  emptyWorkbench,
  exactNumber,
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
  type InputDevice,
  type InputHost,
  type ManagedInput,
  type WorkbenchDocument,
} from './audioChannelModel';
import './AudioHardwareTable.css';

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
  const [loadError, setLoadError] = useState('');
  const [bindings, setBindings] = useState<Record<string, BindingStatus>>({});
  const [scannedByHost, setScannedByHost] = useState<Record<InputHost, InputDevice[] | null>>({ Wasapi: null, Asio: null });
  const [scanErrors, setScanErrors] = useState<Partial<Record<InputHost, string>>>({});
  const [scanBusy, setScanBusy] = useState(false);
  const [cellDrafts, setCellDrafts] = useState<Record<string, string>>({});
  const [rowBusy, setRowBusy] = useState<Record<string, boolean>>({});
  const [mutating, setMutating] = useState(false);
  const [feedback, setFeedback] = useState<{ text: string; error: boolean } | null>(null);
  const [noteRowId, setNoteRowId] = useState<string | null>(null);
  const [calibrationRowId, setCalibrationRowId] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const scanInFlightRef = useRef(false);
  const scanGenerationRef = useRef(0);
  const returnFocusRowRef = useRef<string | null>(null);
  const tableWrapRef = useRef<HTMLDivElement | null>(null);

  const columns = useAudioColumnLayout();
  const columnMenu = useAudioColumnMenu();
  const anyRowBusy = Object.values(rowBusy).some(Boolean);
  const editsBlocked = blocked || mutating || anyRowBusy;
  const rowMenu = useAudioRowMenu(editsBlocked || !!noteRowId || !!calibrationRowId);

  useEffect(() => {
    mountedRef.current = true;
    return () => { mountedRef.current = false; };
  }, []);

  useEffect(() => {
    onBusyChange(mutating || anyRowBusy || !!calibrationRowId);
  }, [mutating, anyRowBusy, calibrationRowId, onBusyChange]);

  useEffect(() => () => onBusyChange(false), [onBusyChange]);

  const loadStoredWorkbench = useCallback(async (): Promise<WorkbenchDocument> => {
    if (workbenchSupported) {
      try {
        const reply = await invoke<unknown>('devices.channel_workbench_get');
        return parseWorkbenchDocument(reply);
      } catch {
        /* Fall back gracefully if workbench file hasn't been created or localStorage exists */
      }
    }
    try {
      const saved = globalThis.localStorage?.getItem(WORKBENCH_STORAGE_KEY);
      if (saved) return parseWorkbenchDocument(JSON.parse(saved));
    } catch {
      /* Ignore corrupt local preference */
    }
    return emptyWorkbench();
  }, [workbenchSupported]);

  const persistWorkbench = useCallback(async (nextDoc: WorkbenchDocument) => {
    try {
      globalThis.localStorage?.setItem(WORKBENCH_STORAGE_KEY, JSON.stringify(nextDoc));
    } catch {
      /* Preference caching must never block operation */
    }
    if (!workbenchSupported) return;
    try {
      await invoke('devices.channel_workbench_save', nextDoc);
    } catch (error) {
      if (mountedRef.current) {
        setFeedback({ text: `通道配置保存失败：${sanitizeDeviceText(errorMessage(error))}`, error: true });
      }
    }
  }, [workbenchSupported]);

  const checkBinding = useCallback(async (asset: ManagedInput): Promise<BindingStatus> => {
    setBindings(previous => ({ ...previous, [asset.hardware_id]: { pending: true } }));
    try {
      const reply = await invoke<BindingState>('devices.native_binding', { hardware_id: asset.hardware_id });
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
    if (!supported || !permitted) return;
    setLoadError('');
    try {
      const [inputsReply, initialDoc] = await Promise.all([
        invoke<{ inputs: ManagedInput[] }>('devices.managed_inputs'),
        workbench ? Promise.resolve(workbench) : loadStoredWorkbench(),
      ]);
      if (!mountedRef.current) return;
      if (
        !Array.isArray(inputsReply?.inputs)
        || !inputsReply.inputs.every(input => exactNumber(input?.hardware_id) && exactNumber(input.hardware_revision)
          && typeof input.alias === 'string' && typeof input.descriptor?.device_name === 'string'
          && typeof input.descriptor.hostapi_name === 'string')
        || new Set(inputsReply.inputs.map(input => input.hardware_id)).size !== inputsReply.inputs.length
      ) {
        throw new Error('输入硬件列表无效');
      }
      const nextBindings: Record<string, BindingStatus> = {};
      await Promise.all(inputsReply.inputs.map(async asset => {
        try {
          const reply = await invoke<BindingState>('devices.native_binding', { hardware_id: asset.hardware_id });
          nextBindings[asset.hardware_id] = { pending: false, result: readBinding(reply, asset) };
        } catch (error) {
          nextBindings[asset.hardware_id] = { pending: false, error: sanitizeDeviceText(errorMessage(error)) };
        }
      }));
      if (!mountedRef.current) return;
      const reconciled = reconcileWorkbench(initialDoc, inputsReply.inputs, nextBindings);
      setInventory(inputsReply.inputs);
      setBindings(nextBindings);
      setWorkbench(reconciled.doc);
      if (reconciled.changed) {
        void persistWorkbench(reconciled.doc);
      }
    } catch (error) {
      if (mountedRef.current) setLoadError(sanitizeDeviceText(errorMessage(error)));
    }
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [supported, permitted, loadStoredWorkbench, persistWorkbench]);

  useEffect(() => {
    void refreshInventoryAndBindings();
  }, [refreshInventoryAndBindings, refresh]);

  const scanAllHosts = useCallback(async (manual = false) => {
    if (!supported || !permitted || blocked || scanInFlightRef.current) return;
    scanInFlightRef.current = true;
    const generation = ++scanGenerationRef.current;
    setScanBusy(true);
    if (manual) setFeedback(null);
    const nextDevices: Record<InputHost, InputDevice[] | null> = { Wasapi: null, Asio: null };
    const nextErrors: Partial<Record<InputHost, string>> = {};
    try {
      for (const host of ['Wasapi', 'Asio'] as const) {
        try {
          const list = await invoke<InputDevice[]>('devices.enumerate', { host });
          if (!mountedRef.current || scanGenerationRef.current !== generation) return;
          if (!Array.isArray(list)) throw new Error('系统设备列表无效');
          nextDevices[host] = list;
        } catch (error) {
          if (!mountedRef.current || scanGenerationRef.current !== generation) return;
          nextDevices[host] = [];
          nextErrors[host] = sanitizeDeviceText(errorMessage(error));
        }
      }
      if (!mountedRef.current || scanGenerationRef.current !== generation) return;
      setScannedByHost(nextDevices);
      setScanErrors(nextErrors);
      if (manual) {
        const count = (nextDevices.Wasapi?.length ?? 0) + (nextDevices.Asio?.length ?? 0);
        setFeedback({
          text: count > 0 ? `已刷新系统设备（共 ${count} 个输入端点）。` : '已刷新，未发现系统输入设备。',
          error: false,
        });
      }
    } finally {
      scanInFlightRef.current = false;
      if (mountedRef.current) setScanBusy(false);
    }
  }, [supported, permitted, blocked]);

  useEffect(() => {
    if (supported && permitted && !blocked) {
      void scanAllHosts(false);
    }
  }, [supported, permitted, blocked, scanAllHosts]);

  const updateWorkbench = useCallback((updater: (doc: WorkbenchDocument) => WorkbenchDocument, save = true) => {
    setWorkbench(previous => {
      if (!previous) return previous;
      const next = updater(previous);
      if (save) void persistWorkbench(next);
      return next;
    });
  }, [persistWorkbench]);

  const saveChannelCalibration = useCallback(async (
    asset: ManagedInput,
    channelIndex: number,
    vPeak: number,
    sensitivityMvPa: number,
  ): Promise<ManagedInput> => {
    const correctionDb = correctionDbFromPhysical(vPeak, sensitivityMvPa);
    if (correctionDb == null || correctionDb < -400 || correctionDb > 400) {
      throw new Error('灵敏度与采集卡量程对应的修正值超出有效范围');
    }
    const response = await invoke<{ managed_input: ManagedInput }>('devices.save_managed_calibration', {
      hardware_id: asset.hardware_id,
      expected_hardware_revision: asset.hardware_revision,
      expected_calibration_revision: asset.calibration_revision,
      channel_index: channelIndex,
      correction_db: correctionDb,
    });
    const updated = response?.managed_input;
    if (!updated || updated.hardware_id !== asset.hardware_id) {
      throw new Error('校准更新回执与当前设备不一致');
    }
    setInventory(previous => previous?.map(item => item.hardware_id === updated.hardware_id ? updated : item) ?? null);
    await checkBinding(updated);
    return updated;
  }, [checkBinding]);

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
    const reply = await invoke<BindingState>('devices.bind_native_input', {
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
        const rate = pickDefaultRate(rates) ?? formats[0].min_sample_rate;
        const maxCh = maxChannelsFor(endpoint, rate) || formats[0].channels;
        const alias = suggestUniqueAlias(row.name || endpoint.name, inventory);
        const registered = await invoke<{ managed_input: ManagedInput }>('devices.register_managed_input', {
          host,
          device_id: endpoint.id,
          alias,
          sample_rate: rate,
          channels: maxCh,
        });
        const created = registered?.managed_input;
        if (!created || !exactNumber(created.hardware_id) || !exactNumber(created.hardware_revision)) {
          throw new Error('登记输入设备回执不完整');
        }
        await bindHardwareToEndpoint(created, host, endpoint, null);
        asset = created;
        createdNew = true;
        if (mountedRef.current) {
          setInventory(previous => previous ? [...previous, created] : [created]);
        }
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
      const vPeak = row.full_scale_v_peak ?? DEFAULT_CARD_V_PEAK;
      let sensitivityMvPa = row.sensitivity_mv_pa ?? DEFAULT_SENSITIVITY_MV_PA;
      let calibrationSource = row.calibration_source ?? 'manual';

      if (channelInfo?.trusted && channelInfo.correction_db != null) {
        const derived = sensitivityMvPaFromCorrectionDb(channelInfo.correction_db, vPeak);
        if (derived != null) {
          sensitivityMvPa = derived;
          calibrationSource = 'manual';
        }
      } else {
        // Persist default 1000 mV/Pa (+ card range) to backend so this channel is calibrated right away
        asset = await saveChannelCalibration(asset, nextPhysicalChannel - 1, vPeak, sensitivityMvPa);
        calibrationSource = 'manual';
      }

      const finalAsset = asset;
      updateWorkbench(doc => ({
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
          sensitivity_mv_pa: sensitivityMvPa,
          calibration_source: calibrationSource,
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
    findBoundHardwareForEndpoint, bindHardwareToEndpoint, saveChannelCalibration, updateWorkbench,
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
        const { managed_input: updated } = await invoke<{ managed_input: ManagedInput }>('devices.rename_managed_input', {
          hardware_id: asset.hardware_id,
          expected_hardware_revision: asset.hardware_revision,
          expected_alias: asset.alias,
          alias: nextAlias,
        });
        if (mountedRef.current && updated?.hardware_id === asset.hardware_id) {
          setInventory(prev => prev?.map(item => item.hardware_id === updated.hardware_id ? updated : item) ?? null);
        }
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
  }, [canWrite, editsBlocked, workbench, inventory, updateWorkbench]);

  const commitPhysicalValues = useCallback(async (row: ChannelRow, nextVPeak: number, nextSensitivityMvPa: number) => {
    if (!canWrite || !workbench || !inventory) return;
    const asset = row.hardware_id ? inventory.find(item => item.hardware_id === row.hardware_id) : undefined;
    setRowBusy(prev => ({ ...prev, [row.id]: true }));
    setFeedback(null);
    try {
      if (asset) {
        await saveChannelCalibration(asset, row.physical_channel - 1, nextVPeak, nextSensitivityMvPa);
      }
      updateWorkbench(doc => ({
        ...doc,
        rows: doc.rows.map(item => item.id === row.id ? {
          ...item,
          full_scale_v_peak: nextVPeak,
          sensitivity_mv_pa: nextSensitivityMvPa,
          calibration_source: 'manual',
          last_calibrated_at_ms: Date.now(),
        } : item),
      }));
    } catch (error) {
      if (mountedRef.current) {
        setFeedback({ text: `保存参数失败：${sanitizeDeviceText(errorMessage(error))}`, error: true });
      }
      throw error;
    } finally {
      if (mountedRef.current) setRowBusy(prev => ({ ...prev, [row.id]: false }));
    }
  }, [canWrite, workbench, inventory, saveChannelCalibration, updateWorkbench]);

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
    const prevRange = row.full_scale_v_peak ?? DEFAULT_CARD_V_PEAK;
    const prevSens = row.sensitivity_mv_pa ?? DEFAULT_SENSITIVITY_MV_PA;
    if (kind === 'range') {
      if (Math.abs(parsed - prevRange) < 1e-12) return;
      void commitPhysicalValues(row, parsed, prevSens).catch(() => {});
    } else {
      if (Math.abs(parsed - prevSens) < 1e-12) return;
      void commitPhysicalValues(row, prevRange, parsed).catch(() => {});
    }
  }, [canWrite, editsBlocked, commitPhysicalValues]);

  const changePhysicalChannel = useCallback(async (row: ChannelRow, nextCh: number) => {
    if (!canWrite || editsBlocked || !inventory || nextCh === row.physical_channel) return;
    const asset = row.hardware_id ? inventory.find(item => item.hardware_id === row.hardware_id) : undefined;
    if (!asset) {
      updateWorkbench(doc => ({
        ...doc,
        rows: doc.rows.map(item => item.id === row.id ? { ...item, physical_channel: nextCh } : item),
      }));
      return;
    }
    const channelData = asset.calibration?.channels?.find(ch => ch.channel_index === nextCh - 1);
    const vPeak = row.full_scale_v_peak ?? DEFAULT_CARD_V_PEAK;
    let nextSens = row.sensitivity_mv_pa ?? DEFAULT_SENSITIVITY_MV_PA;
    let nextSource = row.calibration_source;
    if (channelData?.trusted && channelData.correction_db != null) {
      const derived = sensitivityMvPaFromCorrectionDb(channelData.correction_db, vPeak);
      if (derived != null) {
        nextSens = derived;
        nextSource = 'manual';
      }
    } else if (nextSens > 0) {
      setRowBusy(prev => ({ ...prev, [row.id]: true }));
      try {
        await saveChannelCalibration(asset, nextCh - 1, vPeak, nextSens);
        nextSource = 'manual';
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
        sensitivity_mv_pa: nextSens,
        calibration_source: nextSource,
      } : item),
    }));
  }, [canWrite, editsBlocked, inventory, saveChannelCalibration, updateWorkbench]);

  const changeRowRate = useCallback(async (row: ChannelRow, nextRate: number) => {
    if (!canWrite || editsBlocked || !workbench || !inventory || nextRate === row.sample_rate) return;
    if (!row.hardware_id) {
      updateWorkbench(doc => ({
        ...doc,
        rows: doc.rows.map(item => item.id === row.id ? { ...item, sample_rate: nextRate } : item),
      }));
      return;
    }
    const oldAsset = inventory.find(item => item.hardware_id === row.hardware_id);
    if (!oldAsset) return;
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
    const affectedRows = workbench.rows.filter(item => item.hardware_id === oldAsset.hardware_id);
    if (affectedRows.some(item => item.physical_channel > maxCh)) {
      setFeedback({ text: `当前设备在 ${nextRate} Hz 下仅支持 ${maxCh} 通道。`, error: true });
      return;
    }
    setMutating(true);
    setFeedback(null);
    let tempId: string | null = null;
    let tempRev = '1';
    try {
      const tempAlias = suggestUniqueAlias(`${oldAsset.alias}-${nextRate}`, inventory);
      const regReply = await invoke<{ managed_input: ManagedInput }>('devices.register_managed_input', {
        host: binding.host,
        device_id: endpoint.id,
        alias: tempAlias,
        sample_rate: nextRate,
        channels: maxCh,
      });
      let replacement = regReply.managed_input;
      tempId = replacement.hardware_id;
      tempRev = replacement.hardware_revision;
      await bindHardwareToEndpoint(replacement, binding.host, endpoint, null);
      for (const ch of oldAsset.calibration?.channels ?? []) {
        if (ch.trusted && ch.correction_db != null && ch.channel_index < maxCh) {
          const calReply = await invoke<{ managed_input: ManagedInput }>('devices.save_managed_calibration', {
            hardware_id: replacement.hardware_id,
            expected_hardware_revision: replacement.hardware_revision,
            expected_calibration_revision: replacement.calibration_revision,
            channel_index: ch.channel_index,
            correction_db: ch.correction_db,
          });
          replacement = calReply.managed_input;
          tempRev = replacement.hardware_revision;
        }
      }
      await invoke('devices.remove_managed_input', {
        hardware_id: oldAsset.hardware_id,
        expected_hardware_revision: oldAsset.hardware_revision,
      });
      const renamedReply = await invoke<{ managed_input: ManagedInput }>('devices.rename_managed_input', {
        hardware_id: replacement.hardware_id,
        expected_hardware_revision: replacement.hardware_revision,
        expected_alias: replacement.alias,
        alias: oldAsset.alias,
      });
      replacement = renamedReply.managed_input;
      tempId = null;
      const newBinding = await invoke<BindingState>('devices.bind_native_input', {
        hardware_id: replacement.hardware_id,
        expected_hardware_revision: replacement.hardware_revision,
        expected_binding_revision: '1',
        host: binding.host,
        device_id: endpoint.id,
      });
      setInventory(prev => prev?.map(item => item.hardware_id === oldAsset.hardware_id ? replacement : item) ?? null);
      setBindings(prev => {
        const next = { ...prev };
        delete next[oldAsset.hardware_id];
        next[replacement.hardware_id] = { pending: false, result: readBinding(newBinding, replacement) };
        return next;
      });
      updateWorkbench(doc => ({
        version: 1,
        known_hardware_ids: [...doc.known_hardware_ids.filter(id => id !== oldAsset.hardware_id), replacement.hardware_id],
        rows: doc.rows.map(item => item.hardware_id === oldAsset.hardware_id
          ? { ...item, hardware_id: replacement.hardware_id, sample_rate: nextRate }
          : item),
      }));
    } catch (error) {
      if (tempId) {
        try {
          await invoke('devices.remove_managed_input', { hardware_id: tempId, expected_hardware_revision: tempRev });
        } catch {
          /* Best-effort rollback cleanup */
        }
      }
      if (mountedRef.current) {
        setFeedback({ text: `切换采样率失败：${sanitizeDeviceText(errorMessage(error))}`, error: true });
      }
    } finally {
      if (mountedRef.current) setMutating(false);
    }
  }, [canWrite, editsBlocked, workbench, inventory, bindings, scannedByHost, bindHardwareToEndpoint, updateWorkbench]);

  const handleDeleteRow = useCallback(async (row: ChannelRow) => {
    if (!workbench || !inventory || editsBlocked) return;
    setFeedback(null);
    const siblingCount = row.hardware_id
      ? workbench.rows.filter(item => item.id !== row.id && item.hardware_id === row.hardware_id).length
      : 0;
    const asset = row.hardware_id ? inventory.find(item => item.hardware_id === row.hardware_id) : undefined;
    if (asset && siblingCount === 0) {
      if (!canRemove) {
        setFeedback({ text: '当前无移除底层输入设备权限。', error: true });
        return;
      }
      setRowBusy(prev => ({ ...prev, [row.id]: true }));
      try {
        const reply = await invoke<{ hardware_id: string; hardware_revision: string; removed: boolean }>('devices.remove_managed_input', {
          hardware_id: asset.hardware_id,
          expected_hardware_revision: asset.hardware_revision,
        });
        if (reply?.removed !== true || reply.hardware_id !== asset.hardware_id) {
          throw new Error('移除设备回执与当前选择不一致');
        }
        setInventory(prev => prev?.filter(item => item.hardware_id !== asset.hardware_id) ?? null);
        updateWorkbench(doc => ({
          version: 1,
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
    updateWorkbench(doc => ({
      ...doc,
      rows: doc.rows.filter(item => item.id !== row.id),
    }));
  }, [workbench, inventory, editsBlocked, canRemove, updateWorkbench]);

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

  const handleAppliedCapture = useCallback(async (rowId: string, candidateMvPa: number) => {
    updateWorkbench(doc => ({
      ...doc,
      rows: doc.rows.map(item => item.id === rowId ? {
        ...item,
        sensitivity_mv_pa: candidateMvPa,
        calibration_source: 'acoustic_capture',
        last_calibrated_at_ms: Date.now(),
      } : item),
    }));
    await refreshInventoryAndBindings();
  }, [updateWorkbench, refreshInventoryAndBindings]);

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
    if (canRemove) {
      actions.push({
        id: 'delete',
        label: '删除',
        danger: true,
        disabled: editsBlocked,
        onSelect: () => void handleDeleteRow(target),
      });
    }
    return actions;
  }, [rowMenu.anchor, canWrite, canRemove, editsBlocked, workbench?.rows, handleAddRow, openCalibration, handleDeleteRow]);

  const ready = supported && permitted && inventory !== null && workbench !== null;
  const scanErrorSummary = [
    scanErrors.Wasapi ? `WASAPI: ${scanErrors.Wasapi}` : '',
    scanErrors.Asio ? `ASIO: ${scanErrors.Asio}` : '',
  ].filter(Boolean).join('；');

  return (
    <section className="panel develop-audio-hardware-page" aria-labelledby="develop-audio-hardware-heading">
      <div className="audio-hardware-toolbar">
        <div className="audio-hardware-toolbar-left">
          <h2 id="develop-audio-hardware-heading">采集硬件</h2>
          {permitted && supported && (
            <>
              <span className="audio-hardware-count">
                {ready ? `输入 ${workbench.rows.length}` : '正在读取…'}
              </span>
              <button
                type="button"
                className="secondary compact"
                disabled={editsBlocked || scanBusy}
                onClick={() => void scanAllHosts(true)}
              >
                {scanBusy ? '刷新中…' : '刷新设备'}
              </button>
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
                    const maxChannel = Math.max(
                      activeEndpoint ? maxChannelsFor(activeEndpoint, row.sample_rate) : 0,
                      row.hardware_id ? (inventory.find(i => i.hardware_id === row.hardware_id)?.descriptor.input_channels ?? 0) : 0,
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
                      : cleanNumericText(row.full_scale_v_peak ?? DEFAULT_CARD_V_PEAK);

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
                          title="链路正弦满量程的 RMS 等效声压级，并非麦克风最大声压级"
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
                          title="采集卡峰值电压（Vpeak）；正数幅值"
                        >
                          <div className="audio-number-unit">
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
                          </div>
                        </td>
                      ),
                      calibration: (
                        <td key="calibration" data-column="calibration" className="audio-calibration" title={calStatus}>
                          <span className={calStatus === '需复核' ? 'audio-warning' : 'audio-muted'}>{calStatus}</span>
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
                                } : item),
                              }));
                            }}
                          >
                            <option value="Wasapi">WASAPI</option>
                            <option value="Asio">ASIO</option>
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
                            disabled={rowDisabled || (!canRemove && !!row.hardware_id && workbench.rows.filter(i => i.hardware_id === row.hardware_id).length <= 1)}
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
          canWrite={canWrite}
          captureEnabled={calibrationCaptureEnabled}
          onSavePhysicalParams={async (rowId, vPeak, sensitivityMvPa) => {
            const target = workbench.rows.find(item => item.id === rowId);
            if (!target) throw new Error('通道行已不存在');
            await commitPhysicalValues(target, vPeak, sensitivityMvPa);
          }}
          onAppliedCapture={handleAppliedCapture}
          onQuickRebind={quickRebindHardware}
          onClose={closeCalibration}
        />
      )}
    </section>
  );
}
