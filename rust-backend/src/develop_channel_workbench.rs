//! Atomic JSON sidecar storing per-channel acquisition table preferences and notes.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::Path,
    sync::{Mutex, MutexGuard},
};

use jingchen_backend::dyblue_protocol::{
    canonical_range, DyblueInputType, DYBLUE_DEFAULT_INPUT_TYPE, DYBLUE_DEFAULT_RANGE_V,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::develop_managed_inputs::{
    encode_calibration_json, read_inventory, CalibrationChannel, ManagedInputAsset,
    CALIBRATION_VERSION,
};
use crate::develop_native_binding::{
    hardware_signature, NativeBindingStore, PreserveBindingOutcome,
};

const FILE_NAME: &str = "develop_channel_workbench.json";
const RANGE_FILE: &str = "develop_dyblue_channel_ranges.json";
const LOCK_FILE: &str = ".develop_sidecars.lock";
static DYBLUE_SIDECAR_LOCK: Mutex<()> = Mutex::new(());
const MAX_BYTES: usize = 256 * 1024;
// Up to six 508-channel assets, including a pending intent on every channel.
const MAX_RANGE_BYTES: usize = 4 * 1024 * 1024;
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

/// Read the atomically published workbench without acquiring a sidecar lock.
pub(crate) fn load(data_dir: &Path) -> Result<Value, RpcError> {
    let storage = |err: io::Error| ("STORAGE_ERROR", format!("无法读取通道工作台：{err}"));
    let file = match fs::File::open(data_dir.join(FILE_NAME)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(default_document()),
        Err(err) => return Err(storage(err)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(storage)?;
    if bytes.len() > MAX_BYTES {
        return Err(("WORKBENCH_INVALID", "通道工作台配置文件过大".into()));
    }
    let parsed = serde_json::from_slice(&bytes)
        .map_err(|e| ("WORKBENCH_INVALID", format!("读取通道工作台失败：{e}")))?;
    validate(&parsed)?;
    Ok(parsed)
}

fn validate_workbench_write(payload: &Value) -> Result<(), RpcError> {
    validate(payload)?;
    let encoded = serde_json::to_vec(payload)
        .map_err(|e| ("WORKBENCH_INVALID", format!("序列化通道工作台失败：{e}")))?;
    if encoded.len() > MAX_BYTES {
        return Err(("WORKBENCH_INVALID", "通道工作台数据超出大小限制".into()));
    }
    Ok(())
}

fn save(data_dir: &Path, payload: &Value) -> Result<Value, RpcError> {
    validate_workbench_write(payload)?;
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

// Keep both locks across the fresh SQLite snapshot and atomic file replacements.
// Release the OS lock first by closing its handle, then the in-process mutex.
pub(crate) struct Sidecars<'a> {
    pub(crate) data: &'a Path,
    _lock_file: fs::File,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_type: Option<DyblueInputType>,
    trusted: bool,
    correction_db: Option<f64>,
    channel_calibration_revision: u64,
    #[serde(default = "legacy_version")]
    calibration_version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_import_correction_db: Option<f64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_type: Option<DyblueInputType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_source_input_type: Option<DyblueInputType>,
    expected_source_revision: u64,
    expected_target_revision: u64,
    #[serde(default = "legacy_version")]
    source_calibration_version: u8,
    #[serde(default = "legacy_version")]
    target_calibration_version: u8,
    expected_trusted: bool,
    expected_correction_db: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding_sync: Option<BindingSync>,
}

fn legacy_version() -> u8 {
    1
}

pub(crate) fn valid_range(dyblue: bool, range: f64) -> bool {
    if dyblue {
        canonical_range(range).is_some()
    } else {
        (1e-6..=1e6).contains(&range)
    }
}

pub(crate) struct RangeState {
    ranges: RangeDoc,
    workbench: Value,
}

pub(crate) fn lock(data: &Path) -> Result<Sidecars<'_>, RpcError> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::{
        Storage::FileSystem::{
            LockFileEx, FILE_SHARE_READ, FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK,
        },
        System::IO::OVERLAPPED,
    };

    let guard = DYBLUE_SIDECAR_LOCK
        .lock()
        .map_err(|_| ("STORAGE_ERROR", "无法锁定输入设备配置".into()))?;
    let storage = |error: io::Error| ("STORAGE_ERROR", format!("无法锁定输入设备配置：{error}"));
    // Even a first reader must serialize with a concurrent first writer.
    // A missing workbench still reads as the default document.
    fs::create_dir_all(data).map_err(storage)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        // Do not let another process replace the lockfile while a handle is open.
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(data.join(LOCK_FILE))
        .map_err(storage)?;
    let mut region = OVERLAPPED::default();
    // SAFETY: the file is synchronous and both arguments remain valid until
    // the blocking call returns. A byte beyond EOF is a valid lock region.
    if unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut region,
        )
    } == 0
    {
        return Err(storage(io::Error::last_os_error()));
    }
    Ok(Sidecars {
        data,
        _lock_file: file,
        _guard: guard,
    })
}

pub(crate) fn replay_on_startup(path: &Path, data: &Path) -> Result<(), RpcError> {
    lock(data)?.ensure_v2_migrated(path)
}

impl Sidecars<'_> {
    pub(crate) fn ensure_v2_migrated(&self, path: &Path) -> Result<(), RpcError> {
        let db_error = |error: rusqlite::Error| ("DATABASE_ERROR", error.to_string());
        let conn = crate::database::open_device_settings(path, true)
            .map_err(|error| ("DATABASE_ERROR", error))?;
        // Some legacy configuration databases do not have managed hardware.
        let present: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='managed_audio_input_table' COLLATE NOCASE)",
            [], |row| row.get(0),
        ).map_err(db_error)?;
        if !present {
            return Ok(());
        }
        let occupied: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.managed_audio_input_table)",
                [],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        // With neither managed rows nor a journal there is nothing to replay.
        if !occupied
            && !self
                .data
                .join(RANGE_FILE)
                .try_exists()
                .map_err(|error| ("STORAGE_ERROR", error.to_string()))?
        {
            return Ok(());
        }
        let assets = read_inventory(&conn)?;
        self.reconcile(&assets)?;
        if assets
            .iter()
            .all(|a| a.calibration.version == CALIBRATION_VERSION)
        {
            return Ok(());
        }
        drop(conn);
        crate::develop_managed_input_write::write(path, |tx| {
            let assets = read_inventory(tx)?;
            let mut state = self.reconcile(&assets)?;
            let mut updates = Vec::new();
            for asset in assets.iter().filter(|a| a.calibration.version == 1) {
                let ranges = state.resolve_channel_ranges(asset)?;
                let entry = state.materialize(asset, &ranges);
                let mut channels = asset.calibration.channels.clone();
                for ((active, target), v_peak) in
                    entry.channels.iter_mut().zip(&mut channels).zip(ranges)
                {
                    target.correction_db =
                        target.correction_db.map(|db| db - 20.0 * v_peak.log10());
                    active.stage(target, v_peak, None, asset.is_dyblue(), CALIBRATION_VERSION, None);
                }
                updates.push((asset.hardware_id, encode_calibration_json(&channels)));
            }
            self.persist(&state.ranges, "range_migrate_stage")?;
            self.checkpoint("range_migrate_commit")?;
            for (id, calibration) in updates {
                tx.execute("UPDATE main.managed_audio_input_table SET calibration_json=?1 WHERE hardware_id=?2",
                    rusqlite::params![calibration, id]).map_err(db_error)?;
            }
            // Validate canonical stored numbers and schema before committing.
            read_inventory(tx)?;
            Ok(())
        })?;
        let conn = crate::database::open_device_settings(path, true)
            .map_err(|error| ("DATABASE_ERROR", error))?;
        self.reconcile(&read_inventory(&conn)?)?;
        Ok(())
    }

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
            Option<Vec<DyblueInputType>>,
        ),
        RpcError,
    > {
        let asset = crate::develop_managed_inputs::read_by_hardware_id(config, hardware_id)?;
        let (ranges, input_types) = if let Some(asset) = asset {
            let state = self.reconcile(&read_inventory(config)?)?;
            (
                Some(state.resolve_channel_ranges(&asset)?),
                state.resolve_channel_input_types(&asset)?,
            )
        } else {
            (None, None)
        };
        let binding_path = self.data.join("develop_cpal_bindings.db");
        let binding = NativeBindingStore::new(&binding_path).current(config, hardware_id)?;
        Ok((binding, ranges, input_types))
    }

    pub(crate) fn save_workbench(
        &self,
        config: &Connection,
        payload: &Value,
    ) -> Result<Value, RpcError> {
        validate(payload)?;
        let assets = read_inventory(config)?;
        for asset in assets.iter().filter(|asset| !asset.is_dyblue()) {
            for channel in &asset.calibration.channels {
                workbench_range(payload, asset.hardware_id, channel.channel_index, false)?;
            }
        }
        let mut state = self.load()?;
        // Do not repair the old workbook on behalf of a save. Replacing the
        // caller's complete candidate is the commit; a deterministic reject
        // must not first edit the old workbook behind the caller's back.
        state.reconcile(self, &assets, false)?;
        for asset in &assets {
            if let Some(entry) = state.ranges.assets.get(&asset.hardware_id) {
                for channel in &entry.channels {
                    let dyblue = asset.is_dyblue();
                    if workbench_conflict(payload, asset.hardware_id, channel, dyblue, None) {
                        return Err(workbench_conflict_error(
                            asset.hardware_id,
                            channel.channel_index,
                            if dyblue { "量程或输入模式" } else { "量程" },
                        ));
                    }
                }
            }
        }
        let saved = save(self.data, payload)?;
        state.workbench = saved.clone();
        if state.clear_matching(&assets) {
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
                if bytes.len() > MAX_RANGE_BYTES {
                    return Err(range_mismatch("输入量程配置文件过大"));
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
            self.materialize(
                asset,
                &vec![DYBLUE_DEFAULT_RANGE_V; asset.calibration.channels.len()],
            );
            files.persist(&self.ranges, "range_init")?;
        }
        Ok(())
    }

    fn materialize(&mut self, asset: &ManagedInputAsset, ranges: &[f64]) -> &mut AssetRanges {
        self.ranges
            .assets
            .entry(asset.hardware_id)
            .or_insert_with(|| AssetRanges {
                channels: asset
                    .calibration
                    .channels
                    .iter()
                    .zip(ranges)
                    .map(|(cal, &range)| ChannelRange {
                        channel_index: cal.channel_index,
                        full_scale_v_peak: range,
                        input_type: asset.is_dyblue().then_some(DYBLUE_DEFAULT_INPUT_TYPE),
                        trusted: cal.trusted,
                        correction_db: cal.correction_db,
                        channel_calibration_revision: cal.channel_calibration_revision,
                        calibration_version: asset.calibration.version,
                        legacy_import_correction_db: None,
                        pending_update: None,
                    })
                    .collect(),
            })
    }

    pub(crate) fn stage(
        &mut self,
        files: &Sidecars<'_>,
        asset: &ManagedInputAsset,
        target: &CalibrationChannel,
        range_v: Option<f64>,
        input_type: Option<DyblueInputType>,
        binding_sync: Option<BindingSync>,
    ) -> Result<bool, RpcError> {
        let id = asset.hardware_id;
        let index = usize::from(target.channel_index);
        let dyblue = asset.is_dyblue();
        let stored = self.ranges.assets.get(&id);
        if !dyblue && range_v.is_none() && stored.is_none() {
            return Ok(false);
        }
        let range_only = asset.calibration.version == CALIBRATION_VERSION
            && asset.calibration.channels[index].channel_calibration_revision
                == target.channel_calibration_revision;
        let (previous, resolved) = match stored {
            Some(entry) if !range_only => (entry.channels[index].full_scale_v_peak, None),
            _ => {
                let ranges = self.resolve_channel_ranges(asset)?;
                (ranges[index], Some(ranges))
            }
        };
        if let Some(ranges) = resolved {
            self.materialize(asset, &ranges);
        }
        let channel = &mut self.ranges.assets.get_mut(&id).unwrap().channels[index];
        if let Some(previous_mode) = channel.effective_input_type(dyblue).filter(|_| input_type.is_some()) {
            check_workbench_mode(&self.workbench, id, channel.channel_index, previous_mode)?;
        }
        let range = range_v.unwrap_or(previous);
        let pending = channel.stage(
            target,
            range,
            input_type,
            dyblue,
            asset.calibration.version,
            binding_sync,
        );
        if range != previous || range_only || pending.input_type != pending.expected_source_input_type {
            // Validate the exact repair replay would make before recording the intent.
            let mut candidate = self.workbench.clone();
            if repair_workbench_channel(&mut candidate, id, target.channel_index, pending) {
                validate_workbench_write(&candidate)?;
            }
        }
        files.persist(&self.ranges, "range_stage")?;
        Ok(true)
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
        dyblue: bool,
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
        if !workbench_conflict(&self.workbench, hardware_id, channel, dyblue, None) {
            channel.pending_update = None;
        }
        files.persist(&self.ranges, "range_promote")
    }

    pub(crate) fn enriched_ranges(&self, asset: &ManagedInputAsset) -> Result<Value, RpcError> {
        let id = asset.hardware_id;
        let dyblue = asset.is_dyblue();
        let authoritative = self.ranges.assets.get(&id);
        if dyblue && authoritative.is_none() {
            return Err(missing_range(id));
        }
        let views = asset
            .calibration
            .channels
            .iter()
            .map(|cal| {
                let index = cal.channel_index;
                let (range, input_type, conflict) = if let Some(entry) = authoritative {
                    let channel = &entry.channels[usize::from(index)];
                    // Source rows covered by an outstanding write-ahead intent are
                    // recoverable, not unexplained conflicts in a mutation reply.
                    let conflict = workbench_conflict(
                        &self.workbench, id, channel, dyblue, channel.pending_update.as_ref(),
                    );
                    (channel.full_scale_v_peak, channel.effective_input_type(dyblue), conflict)
                } else {
                    (
                        workbench_range(&self.workbench, id, index, false)?.unwrap_or(1.0),
                        None,
                        false,
                    )
                };
                let mut view = json!({"channel_index":index,"full_scale_v_peak":range,
                "trusted":cal.trusted,"correction_db":cal.correction_db,
                "channel_calibration_revision":cal.channel_calibration_revision});
                if let Some(input_type) = input_type {
                    view["input_type"] = json!(input_type);
                }
                if conflict {
                    view["workbench_conflict"] = json!(true);
                }
                Ok(view)
            })
            .collect::<Result<Vec<_>, RpcError>>()?;
        Ok(Value::Array(views))
    }

    pub(crate) fn resolve_channel_ranges(
        &self,
        asset: &ManagedInputAsset,
    ) -> Result<Vec<f64>, RpcError> {
        let id = asset.hardware_id;
        let dyblue = asset.is_dyblue();
        let authoritative = self.ranges.assets.get(&id);
        if dyblue && authoritative.is_none() {
            return Err(missing_range(id));
        }
        asset
            .calibration
            .channels
            .iter()
            .map(|cal| {
                let index = cal.channel_index;
                let row = workbench_range(&self.workbench, id, index, dyblue).map_err(|error| {
                    if dyblue && asset.calibration.version == 1 {
                        range_mismatch(error.1)
                    } else {
                        error
                    }
                })?;
                if let Some(entry) = authoritative {
                    let range = entry.channels[usize::from(index)].full_scale_v_peak;
                    if row.is_some_and(|row| {
                        if dyblue {
                            (row - range).abs() > 1e-9
                        } else {
                            row != range
                        }
                    }) {
                        return Err(if dyblue {
                            missing_range(id)
                        } else {
                            workbench_conflict_error(id, index, "量程")
                        });
                    }
                    Ok(range)
                } else {
                    Ok(row.unwrap_or(1.0))
                }
            })
            .collect()
    }

    #[cfg(any(feature = "production-audio", test))]
    pub(crate) fn resolve_channel_input_types(
        &self,
        asset: &ManagedInputAsset,
    ) -> Result<Option<Vec<DyblueInputType>>, RpcError> {
        if !asset.is_dyblue() {
            return Ok(None);
        }
        let id = asset.hardware_id;
        let entry = self.ranges.assets.get(&id).ok_or_else(|| missing_range(id))?;
        let modes = entry.channels.iter().map(|channel| {
            let mode = channel.effective_input_type(true).expect("dyblue channel mode");
            check_workbench_mode(&self.workbench, id, channel.channel_index, mode)?;
            Ok(mode)
        }).collect::<Result<Vec<_>, RpcError>>()?;
        Ok(Some(modes))
    }

    /// Read the authoritative mode for a validated asset and channel after reconciliation.
    pub(crate) fn channel_input_type(
        &self,
        asset: &ManagedInputAsset,
        channel_index: u16,
    ) -> Option<DyblueInputType> {
        if !asset.is_dyblue() {
            return None;
        }
        self.ranges.assets[&asset.hardware_id].channels[usize::from(channel_index)]
            .effective_input_type(true)
    }

    pub(crate) fn legacy_import_correction(&self, hardware_id: u64, channel: u16) -> Option<f64> {
        self.ranges.assets.get(&hardware_id)?.channels[usize::from(channel)]
            .legacy_import_correction_db
    }

    fn clear_matching(&mut self, assets: &[ManagedInputAsset]) -> bool {
        let mut dirty = false;
        for asset in assets {
            let Some(entry) = self.ranges.assets.get_mut(&asset.hardware_id) else {
                continue;
            };
            for channel in &mut entry.channels {
                if channel.pending_update.is_some()
                    && !workbench_conflict(
                        &self.workbench,
                        asset.hardware_id,
                        channel,
                        asset.is_dyblue(),
                        None,
                    )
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
        let mut migrated = false;
        let binding_path = files.data.join("develop_cpal_bindings.db");
        let bindings = NativeBindingStore::new(&binding_path);
        let mut repairs = Vec::new();
        for asset in assets {
            let id = asset.hardware_id;
            let version = asset.calibration.version;
            let dyblue = asset.is_dyblue();
            let Some(entry) = self.ranges.assets.get_mut(&id) else {
                if dyblue {
                    return Err(missing_range(id));
                }
                continue;
            };
            if entry.channels.len() != asset.calibration.channels.len() {
                return Err(missing_range(id));
            }
            for (active, sqlite) in entry.channels.iter_mut().zip(&asset.calibration.channels) {
                if active.channel_index != sqlite.channel_index
                    || !valid_range(dyblue, active.full_scale_v_peak)
                    || !matches!(active.calibration_version, 1 | CALIBRATION_VERSION)
                    || active.legacy_import_correction_db.is_some_and(|db| {
                        !active.trusted
                            || !(-400.0..=400.0).contains(&db)
                            || (active.calibration_version == 1
                                && !active.pending_update.as_ref().is_some_and(|p| {
                                    p.is_migration() && active.correction_db == Some(db)
                                }))
                    })
                {
                    return Err(missing_range(id));
                }
                let Some(mut pending) = active.pending_update.clone() else {
                    if !active.matches(sqlite, version) {
                        return Err(missing_range(id));
                    }
                    continue;
                };
                if !pending.valid(active, dyblue) {
                    return Err(missing_range(id));
                }
                if pending.matches(sqlite, version) {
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
                    let active_mode = active.effective_input_type(dyblue);
                    let mode_changed = active_mode != pending.effective_target_input_type(active, dyblue);
                    if active.full_scale_v_peak != pending.full_scale_v_peak
                        || mode_changed
                        || !active.matches(sqlite, version)
                    {
                        if mode_changed && pending.expected_source_input_type.is_none() {
                            // Keep the inferred source for repair if a retry sees the promoted mode.
                            pending.expected_source_input_type = active_mode;
                            active.pending_update = Some(pending.clone());
                        }
                        active.promote(&pending);
                        migrated |= pending.is_migration();
                        dirty = true;
                    }
                    if repair {
                        repairs.push((id, active.channel_index, pending));
                    }
                } else if active.matches(sqlite, version)
                    && version == pending.source_calibration_version
                    && sqlite.channel_calibration_revision == pending.expected_source_revision
                {
                    if pending.is_migration() {
                        active.legacy_import_correction_db = None;
                    }
                    active.pending_update = None;
                    dirty = true;
                } else {
                    return Err(missing_range(id));
                }
            }
        }
        if dirty {
            files.persist(
                &self.ranges,
                if migrated {
                    "range_migrate_promote"
                } else {
                    "range_promote"
                },
            )?;
        }
        if repairs.is_empty() {
            return Ok(());
        }
        let mut workbench_changed = false;
        for (id, index, pending) in &repairs {
            workbench_changed |= repair_workbench_channel(&mut self.workbench, *id, *index, pending);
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
    fn effective_input_type(&self, dyblue: bool) -> Option<DyblueInputType> {
        dyblue.then(|| self.input_type.unwrap_or(DYBLUE_DEFAULT_INPUT_TYPE))
    }

    fn stage(
        &mut self,
        target: &CalibrationChannel,
        range: f64,
        input_type: Option<DyblueInputType>,
        dyblue: bool,
        version: u8,
        binding_sync: Option<BindingSync>,
    ) -> &PendingUpdate {
        if self.calibration_version != version {
            self.legacy_import_correction_db = self.correction_db;
        }
        let expected_source_input_type = self.effective_input_type(dyblue);
        self.pending_update.insert(PendingUpdate {
            full_scale_v_peak: range,
            expected_source_range_v: self.full_scale_v_peak,
            input_type: input_type.or(expected_source_input_type),
            expected_source_input_type,
            expected_source_revision: self.channel_calibration_revision,
            expected_target_revision: target.channel_calibration_revision,
            source_calibration_version: self.calibration_version,
            target_calibration_version: version,
            expected_trusted: target.trusted,
            expected_correction_db: target.correction_db,
            binding_sync,
        })
    }

    fn matches(&self, cal: &CalibrationChannel, version: u8) -> bool {
        self.calibration_version == version
            && self.channel_calibration_revision == cal.channel_calibration_revision
            && self.trusted == cal.trusted
            && self.correction_db == cal.correction_db
    }

    fn promote(&mut self, pending: &PendingUpdate) {
        if self.channel_calibration_revision != pending.expected_target_revision {
            self.legacy_import_correction_db = None;
        }
        self.calibration_version = pending.target_calibration_version;
        self.full_scale_v_peak = pending.full_scale_v_peak;
        if let Some(mode) = pending.input_type {
            self.input_type = Some(mode);
        }
        self.channel_calibration_revision = pending.expected_target_revision;
        self.trusted = pending.expected_trusted;
        self.correction_db = pending.expected_correction_db;
    }
}

impl PendingUpdate {
    fn is_migration(&self) -> bool {
        self.source_calibration_version == 1
            && self.target_calibration_version == CALIBRATION_VERSION
    }

    fn is_range_only(&self) -> bool {
        self.source_calibration_version == CALIBRATION_VERSION
            && self.target_calibration_version == CALIBRATION_VERSION
            && self.expected_source_revision == self.expected_target_revision
    }

    fn matches(&self, cal: &CalibrationChannel, version: u8) -> bool {
        self.target_calibration_version == version
            && self.expected_target_revision == cal.channel_calibration_revision
            && self.expected_trusted == cal.trusted
            && self.expected_correction_db == cal.correction_db
    }

    fn effective_target_input_type(&self, active: &ChannelRange, dyblue: bool) -> Option<DyblueInputType> {
        self.input_type.or(active.effective_input_type(dyblue))
    }

    fn valid(&self, active: &ChannelRange, dyblue: bool) -> bool {
        let same_revision = self.expected_source_revision == self.expected_target_revision;
        let step = match (
            self.source_calibration_version,
            self.target_calibration_version,
        ) {
            (1, 1) => {
                self.expected_source_revision.checked_add(1) == Some(self.expected_target_revision)
            }
            (2, 2) => {
                same_revision
                    || self.expected_source_revision.checked_add(1)
                        == Some(self.expected_target_revision)
            }
            (1, 2) => {
                same_revision
                    && self.full_scale_v_peak == self.expected_source_range_v
                    && active.legacy_import_correction_db.is_some() == self.expected_trusted
                    && active.trusted == self.expected_trusted
            }
            _ => false,
        };
        let active_mode = active.effective_input_type(dyblue);
        let snapshot = (
            active.calibration_version,
            active.channel_calibration_revision,
            active.full_scale_v_peak,
            active_mode,
        );
        step && valid_range(dyblue, self.full_scale_v_peak)
            && valid_range(dyblue, self.expected_source_range_v)
            && (snapshot
                == (
                    self.source_calibration_version,
                    self.expected_source_revision,
                    self.expected_source_range_v,
                    self.expected_source_input_type.or(active_mode),
                )
                || snapshot
                    == (
                        self.target_calibration_version,
                        self.expected_target_revision,
                        self.full_scale_v_peak,
                        self.effective_target_input_type(active, dyblue),
                    ))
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

fn workbench_input_type(row: &Value) -> DyblueInputType {
    Option::<DyblueInputType>::deserialize(&row["input_type"])
        .expect("validated workbench input type")
        .unwrap_or(DYBLUE_DEFAULT_INPUT_TYPE)
}

fn repair_workbench_channel(doc: &mut Value, id: u64, index: u16, pending: &PendingUpdate) -> bool {
    let id = id.to_string();
    let mut changed = false;
    let previous = pending.expected_source_range_v;
    let target = pending.full_scale_v_peak;
    let mode_change = pending.expected_source_input_type.zip(pending.input_type)
        .filter(|(source, target)| source != target);
    for row in doc["rows"].as_array_mut().expect("validated workbench") {
        if !matching_row(row, &id, index) {
            continue;
        }
        let range = &row["full_scale_v_peak"];
        if (previous != target && range.as_f64() == Some(previous))
            || (pending.is_range_only() && range.is_null())
        {
            row["full_scale_v_peak"] = json!(target);
            changed = true;
        }
        if let Some((source, target)) = mode_change {
            if workbench_input_type(row) == source {
                row["input_type"] = json!(target);
                changed = true;
            }
        }
    }
    changed
}

fn workbench_range(
    doc: &Value,
    id: u64,
    index: u16,
    dyblue: bool,
) -> Result<Option<f64>, RpcError> {
    let mut common = None;
    for row in channel_rows(doc, id, index) {
        if !dyblue && row["full_scale_v_peak"].is_null() {
            continue;
        }
        let range = row["full_scale_v_peak"]
            .as_f64()
            .filter(|&range| {
                if dyblue {
                    range > 0.0
                } else {
                    valid_range(false, range)
                }
            })
            .ok_or_else(|| workbench_conflict_error(id, index, "量程"))?;
        if common.is_some_and(|previous| previous != range) {
            return Err(workbench_conflict_error(id, index, "量程"));
        }
        common = Some(range);
    }
    Ok(common)
}

fn workbench_conflict(
    doc: &Value,
    id: u64,
    channel: &ChannelRange,
    dyblue: bool,
    pending: Option<&PendingUpdate>,
) -> bool {
    channel_rows(doc, id, channel.channel_index).any(|row| {
        let range = &row["full_scale_v_peak"];
        let range_conflict = (dyblue || !range.is_null())
            && range.as_f64() != Some(channel.full_scale_v_peak)
            && !pending.is_some_and(|p| range.as_f64() == Some(p.expected_source_range_v));
        range_conflict || channel.effective_input_type(dyblue).is_some_and(|mode| {
            let row_mode = workbench_input_type(row);
            row_mode != mode && !pending.is_some_and(|p| Some(row_mode) == p.expected_source_input_type)
        })
    })
}

fn check_workbench_mode(doc: &Value, id: u64, index: u16, mode: DyblueInputType) -> Result<(), RpcError> {
    if channel_rows(doc, id, index).any(|row| workbench_input_type(row) != mode) {
        return Err(workbench_conflict_error(id, index, "输入模式"));
    }
    Ok(())
}

fn workbench_conflict_error(id: u64, index: u16, setting: &str) -> RpcError {
    (
        "WORKBENCH_RANGE_CONFLICT",
        format!(
            "输入设备 {id} 的物理通道 {} 与通道工作台{setting}不一致",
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
    if rows.len() > MAX_ROWS
        || !rows.iter().all(|row| {
            row.is_object()
                && (row["calibration_source"].is_null()
                    || matches!(
                        row["calibration_source"].as_str(),
                        Some("default" | "manual" | "acoustic_capture")
                    ))
                && Option::<DyblueInputType>::deserialize(&row["input_type"]).is_ok()
        })
    {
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

    #[cfg(windows)]
    #[test]
    fn develop_channel_workbench_os_lock_covers_the_uncommitted_migration_intent() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::ERROR_LOCK_VIOLATION,
            Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY},
            System::IO::OVERLAPPED,
        };

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("not-yet-created");
        assert_eq!(
            lock(&data).unwrap().load_workbench().unwrap(),
            default_document()
        );
        let path = dir.path().join("config.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id, alias, hardware_revision,
            stable_backend_uid, descriptor_device_name, descriptor_hostapi_name, descriptor_sample_rate_hz,
            descriptor_input_channels, calibration_revision, calibration_json);").unwrap();
        let legacy = r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":3,"correction_db":140.0}]}"#;
        conn.execute("INSERT INTO managed_audio_input_table VALUES (1,'Input',4,NULL,'USB','Windows WASAPI',48000,1,3,?1)", [legacy]).unwrap();
        save(
            &data,
            &json!({"version":1,"known_hardware_ids":[],"rows":[{
                "hardware_id":"1","physical_channel":1,"full_scale_v_peak":10.0
            }]}),
        )
        .unwrap();

        let lock_path = data.join(".develop_sidecars.lock");
        let contender = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        let probe = |file: &fs::File| {
            let mut region = OVERLAPPED::default();
            // SAFETY: the independent file handle and stack region remain live for the call.
            let acquired = unsafe {
                LockFileEx(
                    file.as_raw_handle(),
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0,
                    1,
                    0,
                    &mut region,
                )
            };
            (acquired == 0).then(io::Error::last_os_error)
        };
        let probe_data = data.clone();
        let probe_db = path.clone();
        inject_fault(
            &data,
            "range_migrate_commit",
            Box::new(move || {
                let sqlite = Connection::open(probe_db).unwrap();
                assert_eq!(read_inventory(&sqlite).unwrap()[0].calibration.version, 1);
                let bytes = fs::read(probe_data.join(RANGE_FILE)).unwrap();
                let stage: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    stage["assets"]["1"]["channels"][0]["pending_update"]
                        ["target_calibration_version"],
                    2
                );
                match probe(&contender).and_then(|e| e.raw_os_error()) {
                    Some(code) if code == ERROR_LOCK_VIOLATION as i32 => Ok(()),
                    outcome => Err(io::Error::other(format!(
                        "independent handle was not excluded: {outcome:?}"
                    ))),
                }
            }),
        );
        replay_on_startup(&path, &data).unwrap();
        assert_eq!(
            read_inventory(&conn).unwrap()[0].calibration.channels[0].correction_db,
            Some(120.0)
        );
        let after = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();
        assert!(probe(&after).is_none());
    }

    #[test]
    fn develop_channel_workbench_migration_replays_before_and_after_sqlite_commit() {
        for (phase, committed) in [
            ("range_migrate_stage", false),
            ("range_migrate_commit", false),
            ("range_migrate_promote", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.db");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id, alias, hardware_revision,
                stable_backend_uid, descriptor_device_name, descriptor_hostapi_name, descriptor_sample_rate_hz,
                descriptor_input_channels, calibration_revision, calibration_json);").unwrap();
            let legacy = r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":3,"correction_db":400.0,"standard_spl":94.0}]}"#;
            conn.execute("INSERT INTO managed_audio_input_table VALUES (1,'Input',4,NULL,'USB','Windows WASAPI',48000,1,3,?1)", [legacy]).unwrap();
            conn.execute("INSERT INTO managed_audio_input_table VALUES (2,'Network',7,NULL,'Card','dyblue',48000,1,3,?1)",
                [legacy.replace("400.0", "140.0")]).unwrap();
            replace_json(
                dir.path(),
                RANGE_FILE,
                &json!({"version":1,"assets":{"2":{"channels":[{
                    "channel_index":0,"full_scale_v_peak":10.0,"trusted":true,"correction_db":140.0,
                    "channel_calibration_revision":3,"pending_update":null
                }]}}}),
            )
            .unwrap();
            let workbench = json!({"version":1,"known_hardware_ids":[],"rows":[
                {"hardware_id":"1","physical_channel":1,"full_scale_v_peak":1e-6,"calibration_source":"default"},
                {"hardware_id":"2","physical_channel":1,"full_scale_v_peak":10.0,"calibration_source":"manual","sensitivity_mv_pa":50.0}
            ]});
            save(dir.path(), &workbench).unwrap();
            inject_fault(
                dir.path(),
                phase,
                Box::new(|| Err(io::Error::other("interrupted"))),
            );
            assert_eq!(
                replay_on_startup(&path, dir.path()).unwrap_err().0,
                "STORAGE_ERROR"
            );
            assert_eq!(
                read_inventory(&conn).unwrap()[0].calibration.version,
                if committed { 2 } else { 1 }
            );
            if phase != "range_migrate_stage" {
                let staged: Value =
                    serde_json::from_slice(&fs::read(dir.path().join(RANGE_FILE)).unwrap())
                        .unwrap();
                let channel = &staged["assets"]["1"]["channels"][0];
                assert_eq!(channel["legacy_import_correction_db"], 400.0);
                assert_eq!(channel["pending_update"]["target_calibration_version"], 2);
            }
            replay_on_startup(&path, dir.path()).unwrap();
            replay_on_startup(&path, dir.path()).unwrap();
            let assets = read_inventory(&conn).unwrap();
            let asset = &assets[0];
            assert_eq!(
                (
                    asset.hardware_revision,
                    asset.calibration_revision,
                    asset.calibration.version
                ),
                (4, 3, 2)
            );
            assert_eq!(assets[1].calibration.version, 2);
            assert_eq!(assets[1].calibration.channels[0].correction_db, Some(120.0));
            assert_eq!(load(dir.path()).unwrap(), workbench);
            let entry = &asset.calibration.channels[0];
            assert!(entry.trusted);
            assert_eq!(entry.standard_spl, Some(94.0));
            assert_eq!(entry.correction_db, Some(520.0));
            let range: Value =
                serde_json::from_slice(&fs::read(dir.path().join(RANGE_FILE)).unwrap()).unwrap();
            let channel = &range["assets"]["1"]["channels"][0];
            assert_eq!(channel["legacy_import_correction_db"], 400.0);
            assert!(channel["pending_update"].is_null());
        }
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
