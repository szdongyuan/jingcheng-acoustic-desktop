//! Writes to the develop managed-input configuration table. The dispatcher
//! owns role, session and device admission. Registration checks a fresh
//! CPAL catalog supplied by that dispatcher and leaves the local binding to
//! an explicit, separate operation on the native binding sidecar.

use std::{fmt, path::Path};

use jingchen_backend::{cpal_input::{HostKind, InputDevice}, dyblue_protocol::DyblueInputType};
use rusqlite::{ffi, params, Transaction, TransactionBehavior};
use serde_json::Value;
use windows_sys::Win32::Globalization::{NormalizationC, NormalizeString};

#[cfg(feature = "production-audio")]
use crate::develop_native_binding::NativeBinding;
use crate::{
    database,
    develop_channel_workbench::{self, BindingSync},
    develop_managed_inputs::{
        encode_calibration_json, enrich_managed_asset, managed_input_in_use, python_whitespace,
        read_by_hardware_id, read_inventory, CalibrationChannel, ManagedInputAsset, MAX_CHANNELS,
        MAX_MANAGED_INPUTS,
    },
    develop_native_binding::{
        exact_device, matching_formats, NativeBindingStore, PreserveBindingOutcome,
    },
};

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

pub(crate) struct RegisterInput {
    pub(crate) alias: String,
    pub(crate) host: HostKind,
    pub(crate) device_id: String,
    pub(crate) sample_rate_hz: u32,
    pub(crate) input_channels: u16,
}

pub(crate) struct SaveCalibration {
    pub(crate) hardware_id: i64,
    pub(crate) expected_hardware_revision: u64,
    pub(crate) expected_calibration_revision: u64,
    pub(crate) channel_index: u16,
    pub(crate) trusted: bool,
    pub(crate) correction_db: Option<f64>,
    pub(crate) standard_spl: Option<f64>,
    pub(crate) dyblue_full_scale_v_peak: Option<f64>,
    pub(crate) dyblue_input_type: Option<DyblueInputType>,
    pub(crate) full_scale_v_peak: Option<f64>,
    pub(crate) range_only: bool,
}

pub(crate) fn register_enriched(
    path: &Path,
    data: &Path,
    request: &RegisterInput,
    catalog: &[InputDevice],
) -> Result<Value> {
    #[cfg(test)]
    develop_channel_workbench::run_fault(data, "range_register")
        .expect("registration scheduling hook");
    let files = develop_channel_workbench::lock(data)?;
    register_inner(path, request, catalog, |tx, inventory, asset| {
        let in_use = managed_input_in_use(tx, asset.hardware_id)?;
        let mut ranges = files.reconcile(inventory)?;
        ranges.initialize(&files, &asset)?;
        enrich_managed_asset(&ranges, &asset, in_use)
    })
}

#[cfg(test)]
fn register(
    path: &Path,
    request: &RegisterInput,
    catalog: &[InputDevice],
) -> Result<ManagedInputAsset> {
    register_inner(path, request, catalog, |_, _, asset| Ok(asset))
}

fn register_inner<T>(
    path: &Path,
    request: &RegisterInput,
    catalog: &[InputDevice],
    finish: impl FnOnce(&Transaction<'_>, &[ManagedInputAsset], ManagedInputAsset) -> Result<T>,
) -> Result<T> {
    let alias = normalize_alias(&request.alias)?;
    if request.sample_rate_hz == 0 || !(1..=MAX_CHANNELS).contains(&request.input_channels) {
        return Err(invalid("请选择有效的输入采样率与完整物理通道数"));
    }
    let device = exact_device(catalog, request.host, &request.device_id)?;
    matching_formats(device, request.sample_rate_hz, request.input_channels)?;
    let device_name =
        normalized(&device.name, 256).ok_or_else(|| invalid("输入设备名称不符合规范"))?;
    let host_name = match request.host {
        HostKind::Wasapi => "Windows WASAPI",
        HostKind::Asio => "ASIO",
        HostKind::Dyblue => "dyblue",
    };
    let channels: Vec<_> = (0..request.input_channels)
        .map(|channel_index| CalibrationChannel {
            channel_index,
            trusted: false,
            channel_calibration_revision: 0,
            correction_db: None,
            standard_spl: None,
        })
        .collect();
    let calibration_json = encode_calibration_json(&channels);
    write(path, |tx| {
        let inventory = read_inventory(tx)?;
        if inventory.len() >= MAX_MANAGED_INPUTS {
            return Err((
                "MANAGED_INPUT_CAPACITY",
                format!("最多支持 {MAX_MANAGED_INPUTS} 台受管输入"),
            ));
        }
        if inventory.iter().any(|asset| asset.alias == alias) {
            return Err(alias_conflict());
        }
        tx.execute(
            "INSERT INTO main.managed_audio_input_table
                (alias, hardware_revision, stable_backend_uid, descriptor_device_name,
                 descriptor_hostapi_name, descriptor_sample_rate_hz, descriptor_input_channels,
                 calibration_revision, calibration_json, created_time, updated_time)
             VALUES (?1,1,NULL,?2,?3,?4,?5,0,?6,
                     strftime('%Y-%m-%d %H:%M:%S','now','+8 hours'),
                     strftime('%Y-%m-%d %H:%M:%S','now','+8 hours'))",
            params![
                alias,
                device_name,
                host_name,
                f64::from(request.sample_rate_hz),
                request.input_channels,
                calibration_json
            ],
        )
        .map_err(db_error)?;
        let asset = load(tx, tx.last_insert_rowid())?;
        finish(tx, &inventory, asset)
    })
}

pub(crate) fn rename_enriched(
    path: &Path,
    data: &Path,
    hardware_id: i64,
    expected_hardware_revision: u64,
    expected_alias: &str,
    alias: &str,
) -> Result<Value> {
    let files = develop_channel_workbench::lock(data)?;
    rename_inner(
        path,
        hardware_id,
        expected_hardware_revision,
        expected_alias,
        alias,
        |tx, asset| {
            let ranges = files.reconcile(&read_inventory(tx)?)?;
            enrich_managed_asset(
                &ranges,
                &asset,
                managed_input_in_use(tx, asset.hardware_id)?,
            )
        },
    )
}

#[cfg(test)]
fn rename(
    path: &Path,
    hardware_id: i64,
    expected_hardware_revision: u64,
    expected_alias: &str,
    alias: &str,
) -> Result<ManagedInputAsset> {
    rename_inner(
        path,
        hardware_id,
        expected_hardware_revision,
        expected_alias,
        alias,
        |_, asset| Ok(asset),
    )
}

fn rename_inner<T>(
    path: &Path,
    hardware_id: i64,
    expected_hardware_revision: u64,
    expected_alias: &str,
    alias: &str,
    finish: impl FnOnce(&Transaction<'_>, ManagedInputAsset) -> Result<T>,
) -> Result<T> {
    let alias = normalize_alias(alias)?;
    let revision = checked_revision(expected_hardware_revision, false)?;
    write(path, |tx| {
        let previous = load(tx, hardware_id)?;
        if previous.hardware_revision != expected_hardware_revision
            || previous.alias != expected_alias
        {
            return Err(stale());
        }
        if previous.alias == alias {
            return finish(tx, previous);
        }
        let occupied: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.managed_audio_input_table
               WHERE alias=?1 COLLATE BINARY AND hardware_id<>?2)",
                params![alias, hardware_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if occupied {
            return Err(alias_conflict());
        }
        // An alias is a display name. Changing it does not advance the
        // physical identity revision or invalidate its native CPAL binding.
        let changed = tx
            .execute(
                "UPDATE main.managed_audio_input_table
             SET alias=?1, updated_time=strftime('%Y-%m-%d %H:%M:%S','now','+8 hours')
             WHERE hardware_id=?2 AND hardware_revision=?3 AND alias=?4 COLLATE BINARY",
                params![alias, hardware_id, revision, expected_alias],
            )
            .map_err(db_error)?;
        if changed != 1 {
            return Err(stale());
        }
        finish(tx, load(tx, hardware_id)?)
    })
}

/// Returns whether the committed removal still needs sidecar cleanup.
pub(crate) fn remove_and_prune(
    path: &Path,
    data: &Path,
    hardware_id: i64,
    expected_hardware_revision: u64,
) -> Result<bool> {
    let files = develop_channel_workbench::lock(data)?;
    let asset = remove(path, hardware_id, expected_hardware_revision)?;
    Ok(files.prune(asset.hardware_id).is_err())
}

fn remove(
    path: &Path,
    hardware_id: i64,
    expected_hardware_revision: u64,
) -> Result<ManagedInputAsset> {
    if hardware_id <= 0 {
        return Err(invalid("请选择有效的受管输入设备"));
    }
    let revision = checked_revision(expected_hardware_revision, false)?;
    write(path, |tx| {
        let asset = load(tx, hardware_id)?;
        if asset.hardware_revision != expected_hardware_revision {
            return Err(stale());
        }
        let config_table: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                  WHERE type='table' AND name='test_config_table' COLLATE NOCASE)",
                [],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if !config_table {
            return Err(("MANAGED_INPUT_SCHEMA", "无法核对受管输入的配置引用".into()));
        }
        let referenced: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.test_config_table WHERE input_hardware_device_id=?1)",
                [hardware_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if referenced {
            return Err((
                "MANAGED_INPUT_IN_USE",
                "仍有检测配置引用此设备，请先解除绑定".into(),
            ));
        }
        require_retained_identity(tx, hardware_id)?;
        let changes_before = tx.total_changes();
        let deleted = tx
            .execute(
                "DELETE FROM main.managed_audio_input_table WHERE hardware_id=?1 AND hardware_revision=?2",
                params![hardware_id, revision],
            )
            .map_err(db_error)?;
        if deleted != 1 {
            return Err(stale());
        }
        if tx.total_changes().checked_sub(changes_before) != Some(1) {
            return Err((
                "MANAGED_INPUT_SCHEMA",
                "检测到连带删除，已取消此次删除".into(),
            ));
        }
        Ok(asset)
    })
}

fn require_retained_identity(tx: &Transaction<'_>, hardware_id: i64) -> Result<()> {
    let unsafe_schema = || {
        (
            "MANAGED_INPUT_SCHEMA",
            "无法确认已删除设备的编号不会被重新使用".into(),
        )
    };
    let mut primary_key = 0;
    let mut autoincrement = 0;
    // Read the actual SQLite column flags. A substring in CREATE TABLE can
    // also come from a comment or a different column, so it is not evidence.
    // SAFETY: the transaction owns this connection for this synchronous call;
    // the C strings are static and the supplied output pointers are live.
    let code = unsafe {
        ffi::sqlite3_table_column_metadata(
            tx.handle(),
            c"main".as_ptr(),
            c"managed_audio_input_table".as_ptr(),
            c"hardware_id".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut primary_key,
            &mut autoincrement,
        )
    };
    if code != ffi::SQLITE_OK || primary_key != 1 || autoincrement != 1 {
        return Err(unsafe_schema());
    }
    let retained: bool = tx
        .query_row(
            "SELECT count(*)=1 AND coalesce(min(typeof(seq)='integer' AND seq>=?1),0)
             FROM main.sqlite_sequence
             WHERE name COLLATE BINARY=(SELECT name FROM main.sqlite_schema
               WHERE type='table' AND name='managed_audio_input_table' COLLATE NOCASE)",
            [hardware_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !retained {
        return Err(unsafe_schema());
    }
    // Both Rust registration and the Qt model let SQLite allocate the ID.
    // DELETE keeps this committed high-water mark, so an old machine-local
    // CPAL binding cannot match a new managed row after deletion.
    Ok(())
}

const NEW_CALIBRATION_LIMIT_DB: f64 = 400.0;
const V2_SNAPSHOT_LIMIT_DB: f64 = 520.0;

pub(crate) fn save_manual_calibration(
    path: &Path,
    data: &Path,
    request: &SaveCalibration,
) -> Result<Value> {
    if request.standard_spl.is_some() {
        return Err(invalid("手动校准不能设置标准声压级"));
    }
    save_requested_calibration(path, data, request, NEW_CALIBRATION_LIMIT_DB)
}

pub(crate) fn copy_calibration_snapshot(
    path: &Path,
    data: &Path,
    request: &SaveCalibration,
) -> Result<Value> {
    if request.range_only {
        return Err(invalid("不能同时复制校准快照和仅更新量程"));
    }
    save_requested_calibration(path, data, request, V2_SNAPSHOT_LIMIT_DB)
}

fn save_requested_calibration(
    path: &Path,
    data: &Path,
    request: &SaveCalibration,
    correction_limit_db: f64,
) -> Result<Value> {
    let files = develop_channel_workbench::lock(data)?;
    let conn = database::open_device_settings(path, true).map_err(db_error)?;
    let previous = read_by_hardware_id(&conn, request.hardware_id)?.ok_or_else(stale)?;
    validate_calibration_target(&previous, request)?;
    drop(conn);
    files.ensure_v2_migrated(path)?;
    if request.range_only {
        // SQLite has no range-only mutation. The durable intent itself is
        // the commit; reconciliation can complete workbench repair on replay.
        return write(path, |tx| {
            let asset = load(tx, request.hardware_id)?;
            let (channel, range) = validate_calibration_target(&asset, request)?;
            let assets = read_inventory(tx)?;
            let mut state = files.reconcile(&assets)?;
            let in_use = managed_input_in_use(tx, asset.hardware_id)?;
            state.stage(&files, &asset, channel, range, request.dyblue_input_type, None)?;
            let repaired = files.reconcile(&assets).map_err(|(code, detail)| {
                (code, format!("硬件设置变更已记录，通道工作台同步将自动重试：{detail}"))
            })?;
            enrich_managed_asset(&repaired, &asset, in_use)
        });
    }
    let binding_path = data.join("develop_cpal_bindings.db");
    let store = NativeBindingStore::new(&binding_path);
    save_calibration_with_binding(
        path,
        &files,
        request,
        correction_limit_db,
        &store,
        None,
        |_| Ok(()),
        |(), asset| store.preserve_after_calibration(asset, request.expected_hardware_revision),
    )
}

#[cfg(feature = "production-audio")]
pub(crate) fn save_measured_calibration(
    path: &Path,
    data: &Path,
    request: &SaveCalibration,
    expected: &NativeBinding,
    expected_input_type: Option<DyblueInputType>,
) -> Result<Value> {
    let binding_path = data.join("develop_cpal_bindings.db");
    let store = NativeBindingStore::new(&binding_path);
    let files = develop_channel_workbench::lock(data)?;
    files.ensure_v2_migrated(path)?;
    save_calibration_with_binding(
        path,
        &files,
        request,
        NEW_CALIBRATION_LIMIT_DB,
        &store,
        Some(expected_input_type),
        |tx| store.hold_current(tx, request.hardware_id, expected),
        |held, asset| {
            store
                .commit_held_for_calibration(held, asset, expected)
                .map(PreserveBindingOutcome::Synced)
        },
    )
}

fn save_calibration_with_binding<Hold>(
    path: &Path,
    files: &develop_channel_workbench::Sidecars<'_>,
    request: &SaveCalibration,
    correction_limit_db: f64,
    store: &NativeBindingStore<'_>,
    // None skips the measurement check; Some(None) is a measured non-Dyblue channel.
    measured_input_type: Option<Option<DyblueInputType>>,
    hold: impl FnOnce(&Transaction<'_>) -> Result<Hold>,
    sync: impl FnOnce(Hold, &ManagedInputAsset) -> Result<PreserveBindingOutcome>,
) -> Result<Value> {
    let mut ranges = None;
    let mut expected_binding = None;
    let mut staged = false;
    let result = save_calibration_inner(path, request, correction_limit_db, |tx, previous, target, range| {
        let in_use = managed_input_in_use(tx, previous.hardware_id)?;
        let mut state = files.reconcile(&read_inventory(tx)?)?;
        if measured_input_type.is_some_and(|expected| {
            state.channel_input_type(previous, request.channel_index) != expected
        }) {
            return Err((
                "STALE_CALIBRATION_TARGET",
                "受管输入通道输入模式已变化，请重新测量".into(),
            ));
        }
        let prior = match store.current(tx, request.hardware_id) {
            Ok(binding) => binding,
            Err(("NATIVE_BINDING_STALE", _)) => None, // stays stale; never adopt implicitly
            Err(error) => return Err(error),
        };
        expected_binding = prior.map(|binding| BindingSync {
            expected_prior_hardware_revision: previous.hardware_revision,
            target_hardware_revision: previous.hardware_revision + 1,
            hardware_signature: binding.hardware_signature,
        });
        staged = state.stage(files, previous, target, range, request.dyblue_input_type, expected_binding.clone())?;
        ranges = Some(state);
        Ok((in_use, hold(tx)?))
    });
    let (asset, (in_use, held)) = match result {
        Ok(value) => value,
        Err(error) => {
            // Any uncertainty from COMMIT is classified by replay against the
            // durable intent. Before COMMIT the old pair is still authoritative.
            if staged && error.0 != "MANAGED_INPUT_COMMIT_UNCERTAIN" {
                if let Err((_, detail)) = ranges.as_mut().unwrap().discard_stage(
                    files,
                    request.hardware_id as u64,
                    request.channel_index,
                ) {
                    eprintln!("{detail}");
                }
            }
            return Err(error);
        }
    };
    let uncertain = |detail: String| {
        (
            "MANAGED_INPUT_COMMIT_UNCERTAIN",
            format!("校准已写入，配套配置待核对，请刷新设备列表：{detail}"),
        )
    };
    // The held path consumes and closes its transaction here. It never opens
    // a second writer to the binding DB while holding that transaction.
    let outcome = sync(held, &asset).map_err(|(_, detail)| uncertain(detail))?;
    if let Some(expected) = expected_binding {
        match outcome {
            PreserveBindingOutcome::Synced(binding)
                if binding.hardware_revision == expected.target_hardware_revision
                    && binding.hardware_signature == expected.hardware_signature => {}
            PreserveBindingOutcome::Diverged(detail) => return Err(uncertain(detail)),
            _ => return Err(uncertain("未能核对原设备绑定".into())),
        }
    }
    let mut ranges = ranges.expect("staging initialized the range state before COMMIT");
    if staged && request.dyblue_input_type.is_some() {
        // Complete both sidecar replacements before reporting a mode change.
        let repair = || {
            let conn = database::open_device_settings(path, true).map_err(db_error)?;
            files.reconcile(&read_inventory(&conn)?)
        };
        ranges = repair().map_err(|(_, detail)| uncertain(detail))?;
    } else if staged {
        ranges
            .promote(
                files,
                asset.hardware_id,
                request.channel_index,
                asset.is_dyblue(),
            )
            .map_err(|(_, detail)| uncertain(detail))?;
    }
    enrich_managed_asset(&ranges, &asset, in_use).map_err(|(_, detail)| uncertain(detail))
}

#[cfg(test)]
fn save_calibration(path: &Path, request: &SaveCalibration) -> Result<ManagedInputAsset> {
    save_calibration_inner(path, request, NEW_CALIBRATION_LIMIT_DB, |_, _, _, _| Ok(()))
        .map(|(asset, ())| asset)
}

fn validate_calibration_target<'a>(
    asset: &'a ManagedInputAsset,
    request: &SaveCalibration,
) -> Result<(&'a CalibrationChannel, Option<f64>)> {
    if asset.hardware_revision != request.expected_hardware_revision
        || asset.calibration_revision != request.expected_calibration_revision
    {
        return Err(stale());
    }
    if request.dyblue_input_type.is_some() && !asset.is_dyblue() {
        return Err(invalid("只有网口输入设备支持设置输入模式"));
    }
    let range = request
        .full_scale_v_peak
        .or(request.dyblue_full_scale_v_peak);
    if request
        .dyblue_full_scale_v_peak
        .is_some_and(|legacy| !asset.is_dyblue() || Some(legacy) != range)
        || range
            .is_some_and(|range| !develop_channel_workbench::valid_range(asset.is_dyblue(), range))
        || (request.range_only && range.is_none() && request.dyblue_input_type.is_none())
    {
        return Err(invalid("请选择有效的输入设备硬件量程"));
    }
    let channel = asset
        .calibration
        .channels
        .get(usize::from(request.channel_index))
        .ok_or_else(|| invalid("校准物理通道超出输入设备范围"))?;
    Ok((channel, range))
}

fn save_calibration_inner<Guard>(
    path: &Path,
    request: &SaveCalibration,
    correction_limit_db: f64,
    lock_binding: impl FnOnce(
        &Transaction<'_>,
        &ManagedInputAsset,
        &CalibrationChannel,
        Option<f64>,
    ) -> Result<Guard>,
) -> Result<(ManagedInputAsset, Guard)> {
    match (request.trusted, request.correction_db) {
        (true, Some(db)) if (-correction_limit_db..=correction_limit_db).contains(&db) => {}
        (false, None) => {}
        _ => {
            return Err(invalid(&format!(
                "可信校准须提供 -{correction_limit_db} 至 {correction_limit_db} dB 内的修正值，未校准状态须使用 null",
            )))
        }
    }
    if request
        .standard_spl
        .is_some_and(|spl| !request.trusted || !spl.is_finite() || spl <= 0.0)
    {
        return Err(invalid("标准声压须为可信通道的有限正数"));
    }
    let hardware_revision = checked_revision(request.expected_hardware_revision, false)?;
    let calibration_revision = checked_revision(request.expected_calibration_revision, true)?;
    write(path, |tx| {
        let previous = load(tx, request.hardware_id)?;
        let (_, range) = validate_calibration_target(&previous, request)?;
        let mut channels = previous.calibration.channels.clone();
        let channel = &mut channels[usize::from(request.channel_index)];
        channel.channel_calibration_revision =
            next_revision(channel.channel_calibration_revision)? as u64;
        channel.trusted = request.trusted;
        channel.correction_db = request.correction_db;
        channel.standard_spl = request.standard_spl;
        let next_hardware = next_revision(previous.hardware_revision)?;
        let next_calibration = next_revision(previous.calibration_revision)?;
        let binding_lock = lock_binding(tx, &previous, channel, range)?;
        let calibration_json = encode_calibration_json(&channels);
        let changed = tx
            .execute(
                "UPDATE main.managed_audio_input_table
             SET hardware_revision=?1, calibration_revision=?2, calibration_json=?3,
                 updated_time=strftime('%Y-%m-%d %H:%M:%S','now','+8 hours')
             WHERE hardware_id=?4 AND hardware_revision=?5 AND calibration_revision=?6",
                params![
                    next_hardware,
                    next_calibration,
                    calibration_json,
                    request.hardware_id,
                    hardware_revision,
                    calibration_revision
                ],
            )
            .map_err(db_error)?;
        if changed != 1 {
            return Err(stale());
        }
        Ok((load(tx, request.hardware_id)?, binding_lock))
    })
}

pub(crate) fn write<T>(
    path: &Path,
    change: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let mut connection = database::open_device_settings(path, false).map_err(db_error)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let triggers: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger'
          AND tbl_name='managed_audio_input_table' COLLATE NOCASE)",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if triggers {
        return Err((
            "MANAGED_INPUT_SCHEMA",
            "受管输入表含额外触发器，无法确认此次写入的范围".into(),
        ));
    }
    let asset = change(&tx)?;
    tx.commit().map_err(|error| {
        (
            "MANAGED_INPUT_COMMIT_UNCERTAIN",
            format!("受管输入保存结果待核对，请重新读取：{error}"),
        )
    })?;
    Ok(asset)
}

fn load(tx: &Transaction<'_>, hardware_id: i64) -> Result<ManagedInputAsset> {
    read_by_hardware_id(tx, hardware_id)?.ok_or_else(stale)
}

fn normalize_alias(value: &str) -> Result<String> {
    normalized(value.trim_matches(python_whitespace), 384)
        .filter(|alias| alias.chars().count() <= 96)
        .ok_or_else(|| invalid("请输入 1 至 96 个字符的设备别名"))
}

fn normalized(value: &str, max_bytes: usize) -> Option<String> {
    if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
        return None;
    }
    let input: Vec<u16> = value.encode_utf16().collect();
    let mut output = vec![0_u16; max_bytes];
    // A UTF-8 value within the stored byte limit also fits this many UTF-16
    // units. Positive explicit lengths do not require null terminators.
    let count = unsafe {
        NormalizeString(
            NormalizationC,
            input.as_ptr(),
            input.len() as i32,
            output.as_mut_ptr(),
            output.len() as i32,
        )
    };
    if count <= 0 {
        return None;
    }
    output.truncate(count as usize);
    String::from_utf16(&output)
        .ok()
        .filter(|text| !text.is_empty() && text.len() <= max_bytes)
}

fn checked_revision(value: u64, allow_zero: bool) -> Result<i64> {
    i64::try_from(value)
        .ok()
        .filter(|value| allow_zero || *value > 0)
        .ok_or_else(|| invalid("受管输入版本无效"))
}

fn next_revision(value: u64) -> Result<i64> {
    i64::try_from(value)
        .ok()
        .and_then(|value| value.checked_add(1))
        .ok_or((
            "MANAGED_INPUT_REVISION_LIMIT",
            "受管输入版本已达上限".into(),
        ))
}

fn invalid(message: &str) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}
fn stale() -> RpcError {
    (
        "MANAGED_INPUT_STALE",
        "受管输入已变化，请刷新后重新操作".into(),
    )
}
fn alias_conflict() -> RpcError {
    ("MANAGED_INPUT_ALIAS_EXISTS", "设备别名已存在".into())
}
fn db_error(error: impl fmt::Display) -> RpcError {
    (
        "DATABASE_ERROR",
        format!("无法写入 develop 受管输入：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::cpal_input::InputFormat;
    use rusqlite::Connection;
    use std::path::PathBuf;

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("disposable-managed-input.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE managed_audio_input_table(
               hardware_id INTEGER PRIMARY KEY AUTOINCREMENT, alias TEXT NOT NULL UNIQUE,
               hardware_revision INTEGER NOT NULL CHECK(hardware_revision>=1),
               stable_backend_uid TEXT UNIQUE, descriptor_device_name TEXT NOT NULL,
               descriptor_hostapi_name TEXT NOT NULL, descriptor_sample_rate_hz REAL NOT NULL,
               descriptor_input_channels INTEGER NOT NULL, calibration_revision INTEGER NOT NULL,
               calibration_json TEXT NOT NULL, created_time TEXT NOT NULL, updated_time TEXT NOT NULL
             );
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, input_hardware_device_id INTEGER);
             INSERT INTO test_config_table VALUES(12,1);
             CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY, alias TEXT);
             INSERT INTO input_hardware_table VALUES(1,'existing legacy alias');",
        ).unwrap();
        (temporary, path)
    }

    fn request(alias: &str) -> RegisterInput {
        RegisterInput {
            alias: alias.into(),
            host: HostKind::Wasapi,
            device_id: "cpal-endpoint".into(),
            sample_rate_hz: 48_000,
            input_channels: 2,
        }
    }

    fn synthetic() -> InputDevice {
        InputDevice {
            host: HostKind::Wasapi,
            id: "cpal-endpoint".into(),
            name: "Pe\u{301}riphérique".into(),
            formats: vec![InputFormat {
                channels: 2,
                min_sample_rate: 48_000,
                max_sample_rate: 48_000,
                sample_format: "F32".into(),
            }],
        }
    }

    #[test]
    fn binds_registration_to_the_exact_catalog_geometry_and_starts_uncalibrated() {
        let (_temporary, path) = fixture();
        let mut row = request("  E\u{301} 声卡\n");
        let device = synthetic();
        row.sample_rate_hz = 44_100;
        assert!(register(&path, &row, &[device.clone()]).is_err());
        row.sample_rate_hz = 48_000;
        assert!(register(&path, &row, &[device.clone(), device.clone()]).is_err());
        row.host = HostKind::Asio;
        assert!(register(&path, &row, &[device.clone()]).is_err());
        row.host = HostKind::Wasapi;
        assert!(crate::develop_managed_inputs::inventory(&path)
            .unwrap()
            .is_empty());

        let asset = register(&path, &row, &[device.clone()]).unwrap();
        assert_eq!(
            (
                asset.hardware_id,
                asset.hardware_revision,
                asset.calibration_revision
            ),
            (1, 1, 0)
        );
        assert_eq!(asset.alias, "É 声卡");
        assert_eq!(asset.descriptor.device_name, "Périphérique");
        assert_eq!(asset.descriptor.hostapi_name, "Windows WASAPI");
        assert_eq!(
            (
                asset.descriptor.sample_rate_hz,
                asset.descriptor.input_channels
            ),
            (48_000.0, 2)
        );
        assert_eq!(asset.stable_backend_uid, None);
        assert!(asset
            .calibration
            .channels
            .iter()
            .all(|channel| !channel.trusted
                && channel.channel_calibration_revision == 0
                && channel.correction_db.is_none()));
        assert_eq!(
            register(&path, &request("É 声卡"), &[device.clone()])
                .unwrap_err()
                .0,
            "MANAGED_INPUT_ALIAS_EXISTS"
        );
        for index in 2..=MAX_MANAGED_INPUTS {
            register(&path, &request(&format!("输入 {index}")), &[device.clone()]).unwrap();
        }
        assert_eq!(
            register(&path, &request("输入溢出"), &[device])
                .unwrap_err()
                .0,
            "MANAGED_INPUT_CAPACITY"
        );
    }

    #[test]
    fn rename_cas_preserves_hardware_calibration_and_configuration_references() {
        let (_temporary, path) = fixture();
        let asset = register(&path, &request("原别名"), &[synthetic()]).unwrap();
        register(&path, &request("现存别名"), &[synthetic()]).unwrap();
        let changed = rename(&path, 1, 1, "原别名", " 新别名 ").unwrap();
        assert_eq!(changed.alias, "新别名");
        assert_eq!(changed.hardware_revision, 1);
        assert_eq!(changed.descriptor, asset.descriptor);
        assert_eq!(changed.calibration_sha256, asset.calibration_sha256);
        assert_eq!(
            rename(&path, 1, 1, "原别名", "迟到的别名").unwrap_err().0,
            "MANAGED_INPUT_STALE"
        );
        assert_eq!(
            rename(&path, 1, 1, "新别名", "现存别名").unwrap_err().0,
            "MANAGED_INPUT_ALIAS_EXISTS"
        );
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT input_hardware_device_id FROM test_config_table WHERE config_id=12",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT alias FROM input_hardware_table WHERE hardware_id=1",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "existing legacy alias"
        );
    }

    #[test]
    fn calibration_advances_all_applicable_revisions_in_legacy_canonical_storage() {
        let (_temporary, path) = fixture();
        let asset = register(&path, &request("准入设备"), &[synthetic()]).unwrap();
        let calibration = SaveCalibration {
            hardware_id: 1,
            expected_hardware_revision: 1,
            expected_calibration_revision: 0,
            channel_index: 1,
            trusted: true,
            correction_db: Some(0.00001),
            standard_spl: None,
            full_scale_v_peak: None,
            range_only: false,
            dyblue_full_scale_v_peak: None,
            dyblue_input_type: None,
        };
        let changed = save_calibration(&path, &calibration).unwrap();
        assert_eq!(
            (changed.hardware_revision, changed.calibration_revision),
            (2, 1)
        );
        assert_ne!(changed.calibration_sha256, asset.calibration_sha256);
        assert_eq!(
            changed.calibration.channels[0],
            asset.calibration.channels[0]
        );
        assert_eq!(
            changed.calibration.channels[1].channel_calibration_revision,
            1
        );
        assert!(changed.calibration.channels[1].trusted);
        assert_eq!(
            changed.freeze_referenced_channels(2, 1, &[1]).unwrap()[0].correction_db,
            0.00001
        );
        assert_eq!(
            save_calibration(&path, &calibration).unwrap_err().0,
            "MANAGED_INPUT_STALE"
        );
        let wrong_channel = SaveCalibration {
            expected_hardware_revision: 2,
            expected_calibration_revision: 1,
            channel_index: 2,
            ..calibration
        };
        assert_eq!(
            save_calibration(&path, &wrong_channel).unwrap_err().0,
            "INVALID_ARGUMENT"
        );
        let conn = Connection::open(&path).unwrap();
        let raw: String = conn
            .query_row(
                "SELECT calibration_json FROM managed_audio_input_table WHERE hardware_id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            raw.contains(r#""channel_calibration_revision":1,"correction_db":1e-05}"#),
            "{raw}"
        );
        assert_eq!(
            crate::develop_managed_inputs::get(&path, 1)
                .unwrap()
                .unwrap(),
            changed
        );
        assert_eq!(
            rename(&path, 1, 1, "准入设备", "旧版本改名").unwrap_err().0,
            "MANAGED_INPUT_STALE"
        );
    }

    #[test]
    fn persists_reference_spl_and_clears_on_manual_save_or_uncalibration() {
        let (temp, path) = fixture();
        register(&path, &request("校准设备"), &[synthetic()]).unwrap();
        let mut calibration = SaveCalibration {
            hardware_id: 1,
            expected_hardware_revision: 1,
            expected_calibration_revision: 0,
            channel_index: 1,
            trusted: true,
            correction_db: Some(94.0),
            standard_spl: Some(114.0),
            full_scale_v_peak: None,
            range_only: false,
            dyblue_full_scale_v_peak: None,
            dyblue_input_type: None,
        };
        for invalid in [0.0, -94.0, f64::INFINITY, f64::NAN] {
            calibration.standard_spl = Some(invalid);
            assert_eq!(
                copy_calibration_snapshot(&path, temp.path(), &calibration)
                    .unwrap_err()
                    .0,
                "INVALID_ARGUMENT",
            );
        }
        calibration.standard_spl = Some(114.0);
        calibration.trusted = false;
        calibration.correction_db = None;
        assert_eq!(
            copy_calibration_snapshot(&path, temp.path(), &calibration)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT",
        );
        for trusted in [false, true] {
            calibration.trusted = true;
            calibration.correction_db = Some(94.0);
            calibration.standard_spl = Some(114.0);
            let changed = copy_calibration_snapshot(&path, temp.path(), &calibration).unwrap();
            assert_eq!(changed["calibration"]["channels"][1]["standard_spl"], 114.0);
            let persisted = crate::develop_managed_inputs::get(&path, 1)
                .unwrap()
                .unwrap();
            assert_eq!(persisted.calibration.channels[1].standard_spl, Some(114.0));
            assert_eq!(persisted.calibration.channels[0].standard_spl, None);
            calibration.expected_hardware_revision += 1;
            calibration.expected_calibration_revision += 1;

            calibration.trusted = trusted;
            calibration.correction_db = trusted.then_some(1.0);
            calibration.standard_spl = None;
            save_manual_calibration(&path, temp.path(), &calibration).unwrap();
            let persisted = crate::develop_managed_inputs::get(&path, 1)
                .unwrap()
                .unwrap();
            assert_eq!(persisted.calibration.channels[1].standard_spl, None);
            assert_eq!(persisted.calibration.channels[1].trusted, trusted);
            calibration.expected_hardware_revision += 1;
            calibration.expected_calibration_revision += 1;
        }
    }

    #[test]
    fn refuses_a_mutating_trigger_and_leaves_the_target_unchanged() {
        let (_temporary, path) = fixture();
        let asset = register(&path, &request("存在"), &[synthetic()]).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER other_write AFTER UPDATE ON managed_audio_input_table
            BEGIN UPDATE test_config_table SET input_hardware_device_id=7; END;",
        )
        .unwrap();
        assert_eq!(
            rename(&path, 1, 1, "存在", "危险更新").unwrap_err().0,
            "MANAGED_INPUT_SCHEMA"
        );
        assert_eq!(
            crate::develop_managed_inputs::get(&path, 1)
                .unwrap()
                .unwrap(),
            asset
        );
        assert_eq!(
            conn.query_row(
                "SELECT input_hardware_device_id FROM test_config_table WHERE config_id=12",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn removal_checks_the_exact_revision_and_saved_configuration_reference() {
        let (_temporary, path) = fixture();
        let asset = register(&path, &request("配置引用"), &[synthetic()]).unwrap();
        assert_eq!(remove(&path, 1, 2).unwrap_err().0, "MANAGED_INPUT_STALE");
        assert_eq!(remove(&path, 1, 1).unwrap_err().0, "MANAGED_INPUT_IN_USE");
        assert_eq!(
            crate::develop_managed_inputs::get(&path, 1).unwrap(),
            Some(asset)
        );
    }

    #[test]
    fn removing_the_highest_id_retires_the_old_binding_and_keeps_other_stores() {
        let (temporary, path) = fixture();
        register(&path, &request("同库其余设备"), &[synthetic()]).unwrap();
        let removed = register(&path, &request("最高编号设备"), &[synthetic()]).unwrap();
        let hardware_id = removed.hardware_id as i64;
        let calibrated = save_calibration(
            &path,
            &SaveCalibration {
                hardware_id,
                expected_hardware_revision: 1,
                expected_calibration_revision: 0,
                channel_index: 0,
                trusted: true,
                correction_db: Some(0.5),
                standard_spl: None,
                full_scale_v_peak: None,
                range_only: false,
                dyblue_full_scale_v_peak: None,
                dyblue_input_type: None,
            },
        )
        .unwrap();
        let bindings = temporary.path().join("develop_cpal_bindings.db");
        let recordings = temporary.path().join("run_v2.db");
        let wav = temporary.path().join("historical-recording.WAV");
        for file in [&bindings, &recordings, &wav] {
            std::fs::write(file, b"other store is untouched").unwrap();
        }

        remove(&path, hardware_id, calibrated.hardware_revision).unwrap();
        assert!(crate::develop_managed_inputs::get(&path, hardware_id)
            .unwrap()
            .is_none());
        assert_eq!(
            remove(&path, hardware_id, calibrated.hardware_revision)
                .unwrap_err()
                .0,
            "MANAGED_INPUT_STALE"
        );
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            crate::develop_native_binding::NativeBindingStore::new(&bindings)
                .current(&conn, hardware_id)
                .unwrap_err()
                .0,
            "NATIVE_BINDING_STALE"
        );
        let new = register(&path, &request("最高编号设备"), &[synthetic()]).unwrap();
        assert!(new.hardware_id > removed.hardware_id);
        assert_eq!(new.calibration_revision, 0);
        for file in [&bindings, &recordings, &wav] {
            assert_eq!(std::fs::read(file).unwrap(), b"other store is untouched");
        }
        assert_eq!(
            crate::develop_managed_inputs::get(&path, 1)
                .unwrap()
                .unwrap()
                .alias,
            "同库其余设备"
        );
    }

    #[test]
    fn removal_refuses_an_unproven_id_sequence_or_non_autoincrement_table() {
        let (_temporary, path) = fixture();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("UPDATE test_config_table SET input_hardware_device_id=NULL")
            .unwrap();
        register(&path, &request("受保护输入"), &[synthetic()]).unwrap();
        conn.execute_batch(
            "UPDATE sqlite_sequence SET seq=0 WHERE name='managed_audio_input_table'",
        )
        .unwrap();
        assert_eq!(remove(&path, 1, 1).unwrap_err().0, "MANAGED_INPUT_SCHEMA");
        assert!(crate::develop_managed_inputs::get(&path, 1)
            .unwrap()
            .is_some());

        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type='table'
            AND name='managed_audio_input_table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let non_auto = ddl.replace(
            "PRIMARY KEY AUTOINCREMENT",
            "PRIMARY KEY /* AUTOINCREMENT */",
        );
        conn.execute_batch("DROP TABLE managed_audio_input_table")
            .unwrap();
        conn.execute_batch(&non_auto).unwrap();
        register(&path, &request("没有自动递增"), &[synthetic()]).unwrap();
        conn.execute_batch(
            "INSERT INTO sqlite_sequence(name,seq) VALUES('managed_audio_input_table',100)",
        )
        .unwrap();
        assert_eq!(remove(&path, 1, 1).unwrap_err().0, "MANAGED_INPUT_SCHEMA");
        assert!(crate::develop_managed_inputs::get(&path, 1)
            .unwrap()
            .is_some());
    }

    #[test]
    fn removal_rolls_back_a_schema_with_unexpected_cascade() {
        let (_temporary, path) = fixture();
        register(&path, &request("不能连带删除"), &[synthetic()]).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("UPDATE test_config_table SET input_hardware_device_id=NULL;
            CREATE TABLE unrelated(hardware_id INTEGER REFERENCES managed_audio_input_table(hardware_id) ON DELETE CASCADE);
            INSERT INTO unrelated VALUES(1)").unwrap();
        assert_eq!(remove(&path, 1, 1).unwrap_err().0, "MANAGED_INPUT_SCHEMA");
        assert!(crate::develop_managed_inputs::get(&path, 1)
            .unwrap()
            .is_some());
        assert_eq!(
            conn.query_row("SELECT hardware_id FROM unrelated", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
