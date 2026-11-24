//! Atomic JSON sidecar storing per-channel acquisition table preferences and notes.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::Path,
    sync::{Mutex, MutexGuard},
};

use jingchen_backend::dyblue_protocol::{canonical_range, DYBLUE_DEFAULT_RANGE_V};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::develop_managed_inputs::{read_inventory, CalibrationChannel, ManagedInputAsset};
use crate::develop_native_binding::{
    hardware_signature, NativeBindingStore, PreserveBindingOutcome,
};

const FILE_NAME: &str = "develop_channel_workbench.json";
const RANGE_FILE: &str = "develop_dyblue_channel_ranges.json";
static DYBLUE_SIDECAR_LOCK: Mutex<()> = Mutex::new(());
const MAX_BYTES: usize = 256 * 1024;
const MAX_IDS: usize = 256;
const MAX_ROWS: usize = 512;

type RpcError = (&'static str, String);

fn default_document() -> Value {
    json!({
        "version": 1,
        "known_hardware_ids": [],
        "rows": []
    })
}

fn load(data_dir: &Path) -> Result<Value, RpcError> {
    let path = data_dir.join(FILE_NAME);
    match fs::read(&path) {
        Ok(bytes) => {
            if bytes.len() > MAX_BYTES {
                return Err(("WORKBENCH_INVALID", "通道工作台配置文件过大".into()));
            }
            let parsed: Value = serde_json::from_slice(&bytes)
                .map_err(|e| ("WORKBENCH_INVALID", format!("读取通道工作台失败：{e}")))?;
            validate(&parsed)?;
            Ok(parsed)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(default_document()),
        Err(err) => Err(("STORAGE_ERROR", format!("无法读取通道工作台：{err}"))),
    }
}

fn save(data_dir: &Path, payload: &Value) -> Result<Value, RpcError> {
    validate(payload)?;
    let encoded = serde_json::to_vec(payload)
        .map_err(|e| ("WORKBENCH_INVALID", format!("序列化通道工作台失败：{e}")))?;
    if encoded.len() > MAX_BYTES {
        return Err(("WORKBENCH_INVALID", "通道工作台数据超出大小限制".into()));
    }
    replace_json(data_dir, FILE_NAME, payload)?;
    Ok(payload.clone())
}

fn replace_json(data: &Path, name: &str, doc: &impl Serialize) -> Result<(), RpcError> {
    let storage = |err: io::Error| ("STORAGE_ERROR", format!("无法保存 {name}：{err}"));
    fs::create_dir_all(data).map_err(storage)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(name)
        .suffix(".tmp")
        .tempfile_in(data)
        .map_err(storage)?;
    serde_json::to_writer(tmp.as_file_mut(), doc)
        .map_err(io::Error::from)
        .map_err(storage)?;
    tmp.as_file_mut().flush().map_err(storage)?;
    tmp.as_file().sync_all().map_err(storage)?;
    publish_json(tmp, &data.join(name)).map_err(storage)
}

#[cfg(windows)]
fn publish_json(tmp: tempfile::NamedTempFile, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, SetFileAttributesW, FILE_ATTRIBUTE_NORMAL, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH,
    };

    let (file, staging_path) = tmp.keep().map_err(|error| error.error)?;
    drop(file);
    let wide_path = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let source = wide_path(&staging_path);
    let destination = wide_path(target);
    // SAFETY: both paths are NUL-terminated and the source is a unique,
    // synced staging file in the destination directory. Write through the
    // replacement itself before allowing a dependent SQLite commit.
    if unsafe {
        SetFileAttributesW(source.as_ptr(), FILE_ATTRIBUTE_NORMAL) == 0
            || MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            ) == 0
    } {
        let error = io::Error::last_os_error();
        let _ = fs::remove_file(staging_path);
        return Err(error);
    }
    Ok(())
}

#[cfg(not(windows))]
fn publish_json(tmp: tempfile::NamedTempFile, target: &Path) -> io::Result<()> {
    tmp.persist(target).map(|_| ()).map_err(|error| error.error)
}

// Keep the guard across the fresh SQLite snapshot and both atomic file
// replacements. Its methods never acquire the mutex again (including replay).
pub(crate) struct Sidecars<'a> {
    pub(crate) data: &'a Path,
    _guard: MutexGuard<'static, ()>,
}

#[derive(Serialize, Deserialize)]
struct RangeDoc {
    version: u32,
    assets: BTreeMap<u64, AssetRanges>,
}

#[derive(Serialize, Deserialize)]
struct AssetRanges {
    channels: Vec<ChannelRange>,
}

#[derive(Serialize, Deserialize)]
struct ChannelRange {
    channel_index: u16,
    full_scale_v_peak: f64,
    trusted: bool,
    correction_db: Option<f64>,
    channel_calibration_revision: u64,
    pending_update: Option<PendingUpdate>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct BindingSync {
    pub(crate) expected_prior_hardware_revision: u64,
    pub(crate) target_hardware_revision: u64,
    pub(crate) hardware_signature: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingUpdate {
    full_scale_v_peak: f64,
    expected_source_range_v: f64,
    expected_source_revision: u64,
    expected_target_revision: u64,
    expected_trusted: bool,
    expected_correction_db: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding_sync: Option<BindingSync>,
}

pub(crate) struct RangeState {
    ranges: RangeDoc,
    workbench: Value,
}

pub(crate) fn lock(data: &Path) -> Result<Sidecars<'_>, RpcError> {
    Ok(Sidecars {
        data,
        _guard: DYBLUE_SIDECAR_LOCK
            .lock()
            .map_err(|_| ("STORAGE_ERROR", "无法锁定网口设备配置".into()))?,
    })
}

pub(crate) fn replay_on_startup(path: &Path, data: &Path) -> Result<(), RpcError> {
    let files = lock(data)?;
    // A native-only installation has no range journal to replay.
    if !data
        .join(RANGE_FILE)
        .try_exists()
        .map_err(|error| ("STORAGE_ERROR", error.to_string()))?
    {
        return Ok(());
    }
    let conn =
        crate::database::open_device_settings(path, true).map_err(|e| ("DATABASE_ERROR", e))?;
    files.reconcile(&read_inventory(&conn)?)?;
    Ok(())
}

impl Sidecars<'_> {
    pub(crate) fn load_workbench(&self) -> Result<Value, RpcError> {
        load(self.data)
    }

    pub(crate) fn reconcile(&self, assets: &[ManagedInputAsset]) -> Result<RangeState, RpcError> {
        let mut state = self.load()?;
        state.reconcile(self, assets, true)?;
        Ok(state)
    }

    /// Acquisition must reconcile before checking the native binding: a
    /// journaled managed commit may have advanced the asset's revision first.
    #[cfg(any(feature = "production-audio", test))]
    pub(crate) fn binding_and_ranges(
        &self,
        config: &Connection,
        hardware_id: i64,
    ) -> Result<
        (
            Option<crate::develop_native_binding::NativeBinding>,
            Option<Vec<f64>>,
        ),
        RpcError,
    > {
        let asset = crate::develop_managed_inputs::read_by_hardware_id(config, hardware_id)?;
        let ranges = match asset {
            Some(asset) if asset.is_dyblue() => Some(
                self.reconcile(&read_inventory(config)?)?
                    .resolve_dyblue_channel_ranges(&asset)?,
            ),
            _ => None,
        };
        let binding_path = self.data.join("develop_cpal_bindings.db");
        let binding = NativeBindingStore::new(&binding_path).current(config, hardware_id)?;
        Ok((binding, ranges))
    }

    pub(crate) fn save_workbench(
        &self,
        config: &Connection,
        payload: &Value,
    ) -> Result<Value, RpcError> {
        validate(payload)?;
        let assets = read_inventory(config)?;
        let mut state = self.load()?;
        // Do not repair the old workbook on behalf of a save. Replacing the
        // caller's complete candidate is the commit; a deterministic reject
        // must not first edit the old workbook behind the caller's back.
        state.reconcile(self, &assets, false)?;
        for (id, entry) in &state.ranges.assets {
            for channel in &entry.channels {
                if workbench_conflict(payload, *id, channel) {
                    return Err(workbench_conflict_error(*id, channel.channel_index));
                }
            }
        }
        let saved = save(self.data, payload)?;
        state.workbench = saved.clone();
        if state.clear_matching() {
            // The workbench rename committed. A failed cleanup is replayable
            // and must never be reported as a rejected workbench save.
            if let Err((_, detail)) = self.persist(&state.ranges, "range_clear") {
                eprintln!("{detail}");
            }
        }
        Ok(saved)
    }

    fn load(&self) -> Result<RangeState, RpcError> {
        Ok(RangeState {
            ranges: self.load_ranges()?,
            workbench: load(self.data)?,
        })
    }

    fn load_ranges(&self) -> Result<RangeDoc, RpcError> {
        match fs::read(self.data.join(RANGE_FILE)) {
            Ok(bytes) => {
                if bytes.len() > MAX_BYTES {
                    return Err(range_mismatch("网口量程配置文件过大"));
                }
                let doc: RangeDoc =
                    serde_json::from_slice(&bytes).map_err(|e| range_mismatch(e.to_string()))?;
                if doc.version != 1 {
                    return Err(range_mismatch("不支持的网口量程配置版本"));
                }
                Ok(doc)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(RangeDoc {
                version: 1,
                assets: BTreeMap::new(),
            }),
            Err(e) => Err(("STORAGE_ERROR", format!("无法读取网口量程配置：{e}"))),
        }
    }

    fn persist(&self, doc: &RangeDoc, phase: &'static str) -> Result<(), RpcError> {
        self.checkpoint(phase)?;
        replace_json(self.data, RANGE_FILE, doc)
    }

    fn checkpoint(&self, _phase: &'static str) -> Result<(), RpcError> {
        #[cfg(test)]
        run_fault(self.data, _phase)
            .map_err(|e| ("STORAGE_ERROR", format!("网口量程配置写入失败：{e}")))?;
        Ok(())
    }

    pub(crate) fn prune(&self, hardware_id: u64) -> Result<(), RpcError> {
        let mut ranges = self.load_ranges()?;
        if ranges.assets.remove(&hardware_id).is_some() {
            self.persist(&ranges, "range_prune")?;
        }
        Ok(())
    }
}

impl RangeState {
    pub(crate) fn initialize(
        &mut self,
        files: &Sidecars<'_>,
        asset: &ManagedInputAsset,
    ) -> Result<(), RpcError> {
        if asset.is_dyblue() {
            self.ranges.assets.insert(
                asset.hardware_id,
                AssetRanges {
                    channels: asset
                        .calibration
                        .channels
                        .iter()
                        .map(|cal| ChannelRange {
                            channel_index: cal.channel_index,
                            full_scale_v_peak: DYBLUE_DEFAULT_RANGE_V,
                            trusted: false,
                            correction_db: None,
                            channel_calibration_revision: 0,
                            pending_update: None,
                        })
                        .collect(),
                },
            );
            files.persist(&self.ranges, "range_init")?;
        }
        Ok(())
    }

    pub(crate) fn stage(
        &mut self,
        files: &Sidecars<'_>,
        hardware_id: u64,
        target: &CalibrationChannel,
        range_v: Option<f64>,
        binding_sync: Option<BindingSync>,
    ) -> Result<(), RpcError> {
        let channel = &mut self
            .ranges
            .assets
            .get_mut(&hardware_id)
            .ok_or_else(|| missing_range(hardware_id))?
            .channels[usize::from(target.channel_index)];
        channel.pending_update = Some(PendingUpdate {
            full_scale_v_peak: range_v.unwrap_or(channel.full_scale_v_peak),
            expected_source_range_v: channel.full_scale_v_peak,
            expected_source_revision: channel.channel_calibration_revision,
            expected_target_revision: target.channel_calibration_revision,
            expected_trusted: target.trusted,
            expected_correction_db: target.correction_db,
            binding_sync,
        });
        files.persist(&self.ranges, "range_stage")
    }

    pub(crate) fn discard_stage(
        &mut self,
        files: &Sidecars<'_>,
        hardware_id: u64,
        index: u16,
    ) -> Result<(), RpcError> {
        self.ranges
            .assets
            .get_mut(&hardware_id)
            .ok_or_else(|| missing_range(hardware_id))?
            .channels[usize::from(index)]
        .pending_update = None;
        files.persist(&self.ranges, "range_abort")
    }

    pub(crate) fn promote(
        &mut self,
        files: &Sidecars<'_>,
        hardware_id: u64,
        index: u16,
    ) -> Result<(), RpcError> {
        let channel = &mut self
            .ranges
            .assets
            .get_mut(&hardware_id)
            .ok_or_else(|| missing_range(hardware_id))?
            .channels[usize::from(index)];
        let pending = channel
            .pending_update
            .clone()
            .ok_or_else(|| missing_range(hardware_id))?;
        channel.promote(&pending);
        if !workbench_conflict(&self.workbench, hardware_id, channel) {
            channel.pending_update = None;
        }
        files.persist(&self.ranges, "range_promote")
    }

    pub(crate) fn enriched_ranges(&self, asset: &ManagedInputAsset) -> Result<Value, RpcError> {
        Ok(Value::Array(self.channels(asset.hardware_id)?.iter().map(|channel| {
            // Source rows covered by an outstanding write-ahead intent are
            // recoverable, not unexplained conflicts in a mutation reply.
            let conflict = channel_rows(&self.workbench, asset.hardware_id, channel.channel_index).any(|row| {
                let range = row["full_scale_v_peak"].as_f64();
                range != Some(channel.full_scale_v_peak) && !channel.pending_update.as_ref()
                    .is_some_and(|p| range == Some(p.expected_source_range_v))
            });
            let mut view = json!({"channel_index":channel.channel_index,"full_scale_v_peak":channel.full_scale_v_peak,
                "trusted":channel.trusted,"correction_db":channel.correction_db,
                "channel_calibration_revision":channel.channel_calibration_revision});
            if conflict { view["workbench_conflict"] = json!(true); }
            view
        }).collect()))
    }

    #[cfg(any(feature = "production-audio", test))]
    pub(crate) fn resolve_dyblue_channel_ranges(
        &self,
        asset: &ManagedInputAsset,
    ) -> Result<Vec<f64>, RpcError> {
        // Tolerate serialization noise, not a different supported hardware range.
        const RANGE_TOLERANCE_V: f64 = 1e-9;
        self.channels(asset.hardware_id)?
            .iter()
            .map(|channel| {
                let conflict =
                    || workbench_conflict_error(asset.hardware_id, channel.channel_index);
                let mut common = None;
                for row in channel_rows(&self.workbench, asset.hardware_id, channel.channel_index) {
                    let range = row["full_scale_v_peak"]
                        .as_f64()
                        .filter(|value| value.is_finite() && *value > 0.0)
                        .ok_or_else(conflict)?;
                    if common.is_some_and(|previous| previous != range) {
                        return Err(conflict());
                    }
                    common = Some(range);
                }
                if let Some(range) = common {
                    if (range - channel.full_scale_v_peak).abs() > RANGE_TOLERANCE_V {
                        return Err(range_mismatch(format!(
                            "设备 {} 的物理通道 {}：通道工作台为 ±{range} V，硬件量程为 ±{} V",
                            asset.hardware_id,
                            u32::from(channel.channel_index) + 1,
                            channel.full_scale_v_peak,
                        )));
                    }
                }
                Ok(channel.full_scale_v_peak)
            })
            .collect()
    }

    fn channels(&self, id: u64) -> Result<&[ChannelRange], RpcError> {
        self.ranges
            .assets
            .get(&id)
            .map(|e| e.channels.as_slice())
            .ok_or_else(|| missing_range(id))
    }

    fn clear_matching(&mut self) -> bool {
        let mut dirty = false;
        for (id, entry) in &mut self.ranges.assets {
            for channel in &mut entry.channels {
                if channel.pending_update.is_some()
                    && !workbench_conflict(&self.workbench, *id, channel)
                {
                    channel.pending_update = None;
                    dirty = true;
                }
            }
        }
        dirty
    }

    fn reconcile(
        &mut self,
        files: &Sidecars<'_>,
        assets: &[ManagedInputAsset],
        repair: bool,
    ) -> Result<(), RpcError> {
        files.checkpoint("range_reconcile")?;
        let count = self.ranges.assets.len();
        self.ranges
            .assets
            .retain(|id, _| assets.iter().any(|a| a.hardware_id == *id));
        let mut dirty = self.ranges.assets.len() != count;
        let binding_path = files.data.join("develop_cpal_bindings.db");
        let bindings = NativeBindingStore::new(&binding_path);
        let mut repairs = Vec::new();
        for asset in assets.iter().filter(|a| a.is_dyblue()) {
            let id = asset.hardware_id;
            let entry = self
                .ranges
                .assets
                .get_mut(&id)
                .ok_or_else(|| missing_range(id))?;
            if entry.channels.len() != asset.calibration.channels.len() {
                return Err(missing_range(id));
            }
            for (active, sqlite) in entry.channels.iter_mut().zip(&asset.calibration.channels) {
                if active.channel_index != sqlite.channel_index
                    || canonical_range(active.full_scale_v_peak).is_none()
                {
                    return Err(missing_range(id));
                }
                let Some(mut pending) = active.pending_update.clone() else {
                    if !active.matches(sqlite) {
                        return Err(missing_range(id));
                    }
                    continue;
                };
                if !pending.valid(active) {
                    return Err(missing_range(id));
                }
                if pending.matches(sqlite) {
                    if let Some(sync) = &pending.binding_sync {
                        let proven = asset.hardware_revision == sync.target_hardware_revision
                            && hardware_signature(asset)? == sync.hardware_signature
                            && matches!(bindings.preserve_after_calibration(asset, sync.expected_prior_hardware_revision)?,
                                PreserveBindingOutcome::Synced(binding) if binding.hardware_signature == sync.hardware_signature);
                        if !proven {
                            // Do not mint a new binding for a changed or gone
                            // endpoint. The managed revision still advanced.
                            pending.binding_sync = None;
                            active.pending_update = Some(pending.clone());
                            dirty = true;
                        }
                    }
                    if active.full_scale_v_peak != pending.full_scale_v_peak
                        || !active.matches(sqlite)
                    {
                        active.promote(&pending);
                        dirty = true;
                    }
                    if repair {
                        repairs.push((id, active.channel_index, pending));
                    }
                } else if active.matches(sqlite)
                    && sqlite.channel_calibration_revision == pending.expected_source_revision
                {
                    active.pending_update = None;
                    dirty = true;
                } else {
                    return Err(missing_range(id));
                }
            }
        }
        if dirty {
            files.persist(&self.ranges, "range_promote")?;
        }
        if repairs.is_empty() {
            return Ok(());
        }
        let mut workbench_changed = false;
        for (id, index, pending) in &repairs {
            let id = id.to_string();
            for row in self.workbench["rows"]
                .as_array_mut()
                .expect("validated workbench")
                .iter_mut()
            {
                if matching_row(row, &id, *index)
                    && row["full_scale_v_peak"].as_f64() == Some(pending.expected_source_range_v)
                    && pending.expected_source_range_v != pending.full_scale_v_peak
                {
                    row["full_scale_v_peak"] = json!(pending.full_scale_v_peak);
                    workbench_changed = true;
                }
            }
        }
        if workbench_changed {
            files.checkpoint("workbench_repair")?;
            save(files.data, &self.workbench)?;
        }
        // Even if all rows were at target already, or there were unrelated
        // values we could not repair, the final conflict check uses this doc.
        for (id, index, _) in repairs {
            self.ranges.assets.get_mut(&id).unwrap().channels[usize::from(index)].pending_update =
                None;
        }
        files.persist(&self.ranges, "range_clear")
    }
}

impl ChannelRange {
    fn matches(&self, cal: &CalibrationChannel) -> bool {
        self.channel_calibration_revision == cal.channel_calibration_revision
            && self.trusted == cal.trusted
            && self.correction_db == cal.correction_db
    }

    fn promote(&mut self, pending: &PendingUpdate) {
        self.full_scale_v_peak = pending.full_scale_v_peak;
        self.channel_calibration_revision = pending.expected_target_revision;
        self.trusted = pending.expected_trusted;
        self.correction_db = pending.expected_correction_db;
    }
}

impl PendingUpdate {
    fn matches(&self, cal: &CalibrationChannel) -> bool {
        self.expected_target_revision == cal.channel_calibration_revision
            && self.expected_trusted == cal.trusted
            && self.expected_correction_db == cal.correction_db
    }

    fn valid(&self, active: &ChannelRange) -> bool {
        self.expected_source_revision.checked_add(1) == Some(self.expected_target_revision)
            && canonical_range(self.full_scale_v_peak).is_some()
            && canonical_range(self.expected_source_range_v).is_some()
            && if active.channel_calibration_revision == self.expected_source_revision {
                active.full_scale_v_peak == self.expected_source_range_v
            } else {
                active.channel_calibration_revision == self.expected_target_revision
                    && active.full_scale_v_peak == self.full_scale_v_peak
            }
    }
}

fn channel_rows(doc: &Value, id: u64, index: u16) -> impl Iterator<Item = &Value> {
    let id = id.to_string();
    doc["rows"]
        .as_array()
        .expect("validated workbench")
        .iter()
        .filter(move |row| matching_row(row, &id, index))
}

fn matching_row(row: &Value, id: &str, index: u16) -> bool {
    let hardware_id = &row["hardware_id"];
    let matches_id = hardware_id.as_str() == Some(id)
        || hardware_id
            .as_u64()
            .is_some_and(|value| id.parse::<u64>() == Ok(value));
    matches_id && row["physical_channel"].as_f64() == Some(f64::from(index) + 1.0)
}

fn workbench_conflict(doc: &Value, id: u64, channel: &ChannelRange) -> bool {
    channel_rows(doc, id, channel.channel_index)
        .any(|row| row["full_scale_v_peak"].as_f64() != Some(channel.full_scale_v_peak))
}

fn workbench_conflict_error(id: u64, index: u16) -> RpcError {
    (
        "WORKBENCH_RANGE_CONFLICT",
        format!(
            "网口设备 {id} 的物理通道 {} 与通道工作台量程不一致",
            u32::from(index) + 1
        ),
    )
}

fn range_mismatch(detail: impl std::fmt::Display) -> RpcError {
    (
        "DYBLUE_RANGE_MISMATCH",
        format!("无法核对网口设备量程与校准：{detail}"),
    )
}

fn missing_range(id: u64) -> RpcError {
    range_mismatch(format!("设备 {id} 缺少与当前校准版本对应的量程"))
}

fn validate(doc: &Value) -> Result<(), RpcError> {
    let obj = doc
        .as_object()
        .ok_or(("INVALID_ARGUMENT", "通道工作台格式无效".into()))?;
    if obj.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(("INVALID_ARGUMENT", "不支持的通道工作台版本".into()));
    }
    let known = obj
        .get("known_hardware_ids")
        .and_then(Value::as_array)
        .ok_or(("INVALID_ARGUMENT", "known_hardware_ids 必须为数组".into()))?;
    if known.len() > MAX_IDS
        || !known
            .iter()
            .all(|v| v.as_str().is_some_and(|s| s.len() <= 64))
    {
        return Err(("INVALID_ARGUMENT", "known_hardware_ids 无效".into()));
    }
    let rows = obj
        .get("rows")
        .and_then(Value::as_array)
        .ok_or(("INVALID_ARGUMENT", "rows 必须为数组".into()))?;
    if rows.len() > MAX_ROWS || !rows.iter().all(Value::is_object) {
        return Err(("INVALID_ARGUMENT", "通道列表数据无效".into()));
    }
    Ok(())
}

#[cfg(test)]
type Fault = Box<dyn FnOnce() -> std::io::Result<()> + Send>;
#[cfg(test)]
static FAULTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(std::path::PathBuf, &'static str), Fault>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(test)]
pub(crate) fn inject_fault(path: &Path, phase: &'static str, fault: Fault) {
    assert!(FAULTS
        .lock()
        .unwrap()
        .insert((path.to_owned(), phase), fault)
        .is_none());
}

#[cfg(test)]
pub(crate) fn run_fault(path: &Path, phase: &'static str) -> std::io::Result<()> {
    let fault = FAULTS.lock().unwrap().remove(&(path.to_owned(), phase));
    fault.map_or(Ok(()), |fault| fault())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_default_when_missing_and_roundtrips_saved_document() {
        let dir = tempfile::tempdir().unwrap();
        let initial = load(dir.path()).unwrap();
        assert_eq!(initial, default_document());

        let doc = json!({
            "version": 1,
            "known_hardware_ids": ["1"],
            "rows": [{ "id": "row-1", "name": "通道 1", "full_scale_v_peak": 2.0, "sensitivity_mv_pa": 1000.0 }]
        });
        let saved = save(dir.path(), &doc).unwrap();
        assert_eq!(saved, doc);
        assert_eq!(load(dir.path()).unwrap(), doc);
        assert!(!dir.path().join(format!("{FILE_NAME}.tmp")).exists());

        let mut replacement = doc;
        replacement["rows"][0]["full_scale_v_peak"] = json!(2.5);
        assert_eq!(save(dir.path(), &replacement).unwrap(), replacement);
        assert_eq!(load(dir.path()).unwrap(), replacement);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_publication_preserves_destination_and_removes_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join(RANGE_FILE);
        fs::create_dir(&destination).unwrap();
        let sentinel = destination.join("existing");
        fs::write(&sentinel, "keep").unwrap();

        let error =
            replace_json(dir.path(), RANGE_FILE, &json!({"version":1,"assets":{}})).unwrap_err();
        assert_eq!(error.0, "STORAGE_ERROR");
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
