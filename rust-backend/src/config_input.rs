//! Edit the input and channel selection of one saved configuration.
//!
//! Preview and saving share the same catalog and revision calculation. The
//! caller owns the recording/storage lease. No RPC in this module opens a
//! native input stream or changes a hardware profile.

use jingchen_backend::{
    config_read, dashboard_layout,
    legacy_config::{
        self, capture_highpass_20hz_enabled, capture_highpass_cutoff_hz,
        parse_config_channel_roles, parse_raw_selected_channels, valid_capture_highpass_cutoff_hz,
        validate_channel_roles, validate_frozen_channel_roles, ChannelRoles,
        CAPTURE_HIGHPASS_20HZ_COLUMN, CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN,
        DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ, MAX_SELECTED_CHANNELS,
        VIBRATION_CHANNEL_INDICES_COLUMN,
    },
};
use rusqlite::{params, types::ValueRef, Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::hardware_assets;
use crate::test_run_plan::channel_sensitivity;

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

const MAX_CALIBRATION_BYTES: i64 = 2 * 1024 * 1024;
const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
const GOLDEN_COLUMNS: &[&str] = &[
    "golden_sample_path",
    "golden_sample_label",
    "golden_sample_source_channel",
    "golden_sample_start_sample",
    "golden_sample_num_samples",
    "golden_sample_start_ms",
    "golden_sample_duration_ms",
    "golden_sample_sample_rate",
];
const GOLDEN_OVERLAYS: &[&str] = &["fft_show_golden_overlay", "oct_show_golden_overlay"];

#[derive(Debug, Serialize)]
pub(crate) struct InputStatus {
    config_id: String,
    revision: String,
    current: Selection,
    devices: Vec<Device>,
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct Selection {
    hardware_id: Option<String>,
    selected_channels: Vec<u16>,
    vibration_channel_indices: Vec<u16>,
    vibration_view_channel_index: Option<u16>,
    monitor_channel_index: Option<u16>,
    monitor_gain_db: f64,
    pub capture_highpass_20hz_enabled: bool,
    pub capture_highpass_cutoff_hz: f64,
}

#[derive(Debug, Serialize)]
struct Device {
    hardware_id: String,
    alias: String,
    name: String,
    hostapi: String,
    sample_rate: u32,
    channel_count: u16,
    bound: bool,
    channels: Vec<Channel>,
    incompatible_golden: usize,
}

#[derive(Debug, Serialize)]
struct Channel {
    index: u16,
    enabled: bool,
    calibration_valid: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputEdit {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    hardware_id: Option<String>,
    selected_channels: Vec<u16>,
    #[serde(default)]
    vibration_channel_indices: Option<Vec<u16>>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    vibration_view_channel_index: Option<u16>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    monitor_channel_index: Option<u16>,
    monitor_gain_db: f64,
    clear_incompatible_golden: bool,
    #[serde(default = "default_true")]
    pub capture_highpass_20hz_enabled: bool,
    #[serde(default = "default_highpass_cutoff_hz")]
    pub capture_highpass_cutoff_hz: f64,
}

pub(crate) fn default_true() -> bool {
    true
}

pub(crate) fn default_highpass_cutoff_hz() -> f64 {
    DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ
}

/// Add the optional toggle when an edit or import requires an explicit value.
/// The caller has checked the schema within its immediate write transaction.
pub(crate) fn add_capture_highpass_column(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(&format!(
        "ALTER TABLE main.test_config_table ADD COLUMN
        {CAPTURE_HIGHPASS_20HZ_COLUMN} INTEGER NOT NULL DEFAULT 1"
    ))
}

pub(crate) fn add_capture_highpass_cutoff_column(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(&format!(
        "ALTER TABLE main.test_config_table ADD COLUMN
        {CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN} REAL NOT NULL DEFAULT 20.0"
    ))
}

pub(crate) fn add_vibration_channel_indices_column(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(&format!(
        "ALTER TABLE main.test_config_table ADD COLUMN
        {VIBRATION_CHANNEL_INDICES_COLUMN} TEXT"
    ))
}

#[derive(Debug, Serialize)]
pub(crate) struct InputUpdate {
    config_id: String,
    changed: bool,
    warnings: Vec<String>,
}

struct Snapshot {
    raw: Value,
    status: InputStatus,
}

pub(crate) fn inspect(
    conn: &Connection,
    config_id: i64,
    machine_fingerprint: &str,
) -> Result<InputStatus> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let snapshot = snapshot(&tx, config_id, machine_fingerprint)?;
    tx.commit().map_err(db_error)?;
    Ok(snapshot.status)
}

pub(crate) fn update(
    conn: &mut Connection,
    config_id: i64,
    machine_fingerprint: &str,
    expected_revision: &str,
    mut edit: InputEdit,
) -> Result<InputUpdate> {
    let hardware_id = edit.hardware_id.as_deref().map(hardware_id).transpose()?;
    if !(-60.0..=35.0).contains(&edit.monitor_gain_db) {
        return Err(invalid("监听增益须为 -60 至 35 dB"));
    }
    if !valid_capture_highpass_cutoff_hz(edit.capture_highpass_cutoff_hz) {
        return Err(invalid("高通截止频率须为 5 至 2000 Hz"));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let snapshot = snapshot(&tx, config_id, machine_fingerprint)?;
    if snapshot.status.revision != expected_revision {
        return Err((
            "STALE_CONFIG",
            "配置或受管输入硬件已变化，请重新读取后保存".into(),
        ));
    }
    let config = &snapshot.raw["config"];
    let current = &snapshot.status.current;
    let mut vibration = edit
        .vibration_channel_indices
        .take()
        .unwrap_or_else(|| edit.vibration_view_channel_index.into_iter().collect());
    order_vibration_channels(&edit.selected_channels, &mut vibration);
    let enabled_changed =
        current.capture_highpass_20hz_enabled != edit.capture_highpass_20hz_enabled;
    let cutoff_changed =
        (current.capture_highpass_cutoff_hz - edit.capture_highpass_cutoff_hz).abs() > 1e-9;
    let highpass_changed = enabled_changed || cutoff_changed;
    // A filter-only edit must not resync stale descriptors or validate saved
    // channels and golden samples against a changed catalog.
    if highpass_changed
        && !edit.clear_incompatible_golden
        && hardware_id.is_some()
        && edit.hardware_id == current.hardware_id
        && edit.selected_channels == current.selected_channels
        && vibration == current.vibration_channel_indices
        && edit.vibration_view_channel_index == current.vibration_view_channel_index
        && filter_only_roles_allowed(
            &edit.selected_channels,
            &vibration,
            edit.vibration_view_channel_index,
        )
        && edit.monitor_channel_index == current.monitor_channel_index
        && edit.monitor_gain_db == current.monitor_gain_db
    {
        let mut updates = Vec::new();
        if enabled_changed {
            updates.push((
                CAPTURE_HIGHPASS_20HZ_COLUMN,
                i64::from(edit.capture_highpass_20hz_enabled).into(),
            ));
        }
        if cutoff_changed {
            updates.push((
                CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN,
                edit.capture_highpass_cutoff_hz.into(),
            ));
        }
        crate::develop_config_input::update_config(
            &tx,
            config_id,
            config.as_object().expect("stored configuration row"),
            &updates,
        )?;
        return complete(tx, config_id, true, Vec::new());
    }
    let device = edit
        .hardware_id
        .as_deref()
        .map(|id| {
            snapshot
                .status
                .devices
                .iter()
                .find(|device| device.hardware_id == id)
                .ok_or_else(|| invalid("请选择有效的本地受管输入硬件"))
        })
        .transpose()?;
    validate_input_selection(
        &edit.selected_channels,
        &vibration,
        edit.vibration_view_channel_index,
        edit.monitor_channel_index,
        device.map(|device| device.channel_count),
    )?;

    let mut warnings = Vec::new();
    let channels = snapshot.raw["channels"]
        .as_array()
        .expect("configuration snapshot has channels");
    let mut incompatible = Vec::new();
    if let Some(device) = device {
        incompatible.extend(
            channels
                .iter()
                .filter(|row| incompatible_golden(row, device.sample_rate)),
        );
        if !incompatible.is_empty() && !edit.clear_incompatible_golden {
            return Err((
                "GOLDEN_REBIND_REQUIRED",
                format!(
                    "有 {} 个通道的黄金样本与目标采样率不匹配，请确认解除这些绑定",
                    incompatible.len()
                ),
            ));
        }
        warn_about_device(device, &edit.selected_channels, &mut warnings);
        if channels.iter().any(|row| {
            has_golden(row)
                && !incompatible_golden(row, device.sample_rate)
                && channel_index(&row["channel_index"])
                    .is_some_and(|index| index >= device.channel_count)
        }) {
            warnings.push("超出当前设备范围的同采样率黄金样本仍保存在原通道配置中。".into());
        }
    }
    let layout = repair_dashboard_layout(
        &config["result_dashboard_layout"],
        edit.selected_channels.len(),
        &mut warnings,
    );
    let vibration = serde_json::to_string(&vibration).map_err(db_error)?;
    let changed = highpass_changed
        || introduces_selection_change(config, hardware_id, device, &edit, &vibration)
        || layout.is_some()
        || !incompatible.is_empty();
    if changed {
        let selected = serde_json::to_string(&edit.selected_channels).map_err(db_error)?;
        if config.get(VIBRATION_CHANNEL_INDICES_COLUMN).is_none() {
            add_vibration_channel_indices_column(&tx).map_err(db_error)?;
        }
        let mut highpass_assignment = String::new();
        if enabled_changed {
            if config.get(CAPTURE_HIGHPASS_20HZ_COLUMN).is_none() {
                add_capture_highpass_column(&tx).map_err(db_error)?;
            }
            highpass_assignment.push_str(&format!(
                "{CAPTURE_HIGHPASS_20HZ_COLUMN}={},",
                i64::from(edit.capture_highpass_20hz_enabled)
            ));
        }
        if cutoff_changed {
            if config.get(CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN).is_none() {
                add_capture_highpass_cutoff_column(&tx).map_err(db_error)?;
            }
            highpass_assignment.push_str(&format!(
                "{CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN}={:?},",
                edit.capture_highpass_cutoff_hz
            ));
        }
        let previous = tx.total_changes();
        let updated = tx
            .execute(
                &format!(
                    "UPDATE main.test_config_table SET input_hardware_device_id=?1,
             input_device_name=?2,input_device_hostapi=?3,input_device_samplerate=?4,
             selected_channels=?5,vibration_view_channel_index=?6,monitor_channel_index=?7,
             monitor_gain_db=?8,result_dashboard_layout=coalesce(?9,result_dashboard_layout),
             {VIBRATION_CHANNEL_INDICES_COLUMN}=?10,
             {highpass_assignment}updated_time=datetime('now','+8 hours') WHERE config_id=?11"
                ),
                params![
                    hardware_id,
                    device.map(|device| device.name.as_str()),
                    device.map(|device| device.hostapi.as_str()),
                    device.map(|device| device.sample_rate),
                    selected,
                    edit.vibration_view_channel_index.map(i64::from),
                    edit.monitor_channel_index,
                    edit.monitor_gain_db,
                    layout,
                    vibration,
                    config_id
                ],
            )
            .map_err(db_error)?;
        ensure_changed(&tx, previous, updated)?;

        for row in &incompatible {
            clear_golden(&tx, config_id, row)?;
        }
        if !incompatible.is_empty() {
            warnings.push(format!(
                "已解除 {} 个采样率不匹配的黄金样本绑定。原判定模式和限值继续保留，黄金对比需要重新绑定样本。",
                incompatible.len()
            ));
        }
    }
    complete(tx, config_id, changed, warnings)
}

fn complete(
    tx: Transaction<'_>,
    config_id: i64,
    changed: bool,
    warnings: Vec<String>,
) -> Result<InputUpdate> {
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("录音输入配置的提交结果待核对：{error}"),
        )
    })?;
    Ok(InputUpdate {
        config_id: config_id.to_string(),
        changed,
        warnings,
    })
}

fn snapshot(tx: &Transaction<'_>, config_id: i64, machine_fingerprint: &str) -> Result<Snapshot> {
    if config_id <= 0 {
        return Err(invalid("配置 ID 无效"));
    }
    let raw = config_read::get_config_in_transaction(tx, config_id).map_err(|error| match error
        .as_str()
    {
        "配置不存在或已被删除" => ("NOT_FOUND", error),
        _ => db_error(error),
    })?;
    let mut revision = Sha256::new();
    revision.update(b"jingchen-config-input-v1\0");
    revision_field(&mut revision, &serde_json::to_vec(&raw).map_err(db_error)?);
    let mut warnings = Vec::new();
    let devices = read_devices(
        tx,
        machine_fingerprint,
        &raw["channels"],
        &mut revision,
        &mut warnings,
    )?;
    let current = current_selection(&raw, &devices, &mut warnings);
    Ok(Snapshot {
        raw,
        status: InputStatus {
            config_id: config_id.to_string(),
            revision: format!("{:x}", revision.finalize()),
            current,
            devices,
            warnings,
        },
    })
}

#[derive(Serialize)]
struct DeviceRow {
    id: i64,
    alias: String,
    name: String,
    hostapi: String,
    rate: f64,
    count: i64,
    created_time: Option<String>,
    updated_time: Option<String>,
}

impl DeviceRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            alias: row.get(1)?,
            name: row.get(2)?,
            hostapi: row.get(3)?,
            rate: row.get(4)?,
            count: row.get(5)?,
            created_time: row.get(7)?,
            updated_time: row.get(8)?,
        })
    }
}

fn read_devices(
    tx: &Transaction<'_>,
    machine_fingerprint: &str,
    channel_rows: &Value,
    revision: &mut Sha256,
    warnings: &mut Vec<String>,
) -> Result<Vec<Device>> {
    let mut statement = tx
        .prepare(
            "SELECT hardware_id,alias,device_name,hostapi,samplerate,channel_count,
         CASE WHEN length(CAST(mic_cal AS BLOB))<=?1 THEN CAST(mic_cal AS BLOB) END,
         created_time,updated_time FROM main.input_hardware_table ORDER BY alias,hardware_id",
        )
        .map_err(db_error)?;
    let mut rows = statement.query([MAX_CALIBRATION_BYTES]).map_err(db_error)?;
    let mut devices = Vec::new();
    let mut bytes = 0usize;
    let mut invalid_devices = 0usize;
    while let Some(row) = rows.next().map_err(db_error)? {
        let device = match DeviceRow::read(row) {
            Ok(device) => device,
            Err(error) if hardware_assets::invalid_row_value(&error) => {
                invalid_devices += 1;
                continue;
            }
            Err(error) => return Err(db_error(error)),
        };
        if device.id <= 0
            || device.name.trim().is_empty()
            || !matches!(device.hostapi.as_str(), "Windows WASAPI" | "ASIO")
            || !(1.0..=f64::from(u32::MAX)).contains(&device.rate)
            || device.rate.fract() != 0.0
            || !(1..=i64::from(u16::MAX)).contains(&device.count)
        {
            invalid_devices += 1;
            continue;
        }
        let raw_calibration = match row.get_ref(6).map_err(db_error)? {
            ValueRef::Blob(bytes) => Some(bytes),
            ValueRef::Null => None,
            _ => unreachable!("CAST AS BLOB or NULL"),
        };
        let sample_rate = device.rate as u32;
        let channel_count = device.count as u16;
        let bound_id = match hardware_assets::bound_device_id(tx, device.id, machine_fingerprint) {
            Ok(id) => Some(id),
            Err(("HARDWARE_REBIND_REQUIRED", _)) => None,
            Err(error) => return Err(error),
        };
        let metadata = serde_json::to_vec(&(&device, &bound_id)).map_err(db_error)?;
        let raw_calibration = raw_calibration.unwrap_or_default();
        bytes = bytes
            .saturating_add(metadata.len())
            .saturating_add(raw_calibration.len())
            .saturating_add(usize::from(channel_count) * 64);
        if bytes > MAX_CATALOG_BYTES {
            return Err((
                "CATALOG_TOO_LARGE",
                "输入硬件目录超过读取容量，请检查硬件配置".into(),
            ));
        }
        revision_field(revision, &metadata);
        revision_field(revision, raw_calibration);
        let calibration = serde_json::from_slice::<Value>(raw_calibration).unwrap_or(Value::Null);
        let channels = (0..channel_count)
            .map(|index| {
                let entry = &calibration[format!("In{}", u32::from(index) + 1)];
                Channel {
                    index,
                    enabled: matches!(entry["is_selected"].as_i64(), Some(1))
                        || entry["is_selected"].as_bool() == Some(true),
                    calibration_valid: channel_sensitivity(&entry["deviation_value"]).is_some(),
                }
            })
            .collect();
        let incompatible_golden = channel_rows
            .as_array()
            .expect("configuration snapshot has channels")
            .iter()
            .filter(|row| incompatible_golden(row, sample_rate))
            .count();
        devices.push(Device {
            hardware_id: device.id.to_string(),
            alias: device.alias,
            name: device.name,
            hostapi: device.hostapi,
            sample_rate,
            channel_count,
            bound: bound_id.is_some(),
            channels,
            incompatible_golden,
        });
    }
    if invalid_devices != 0 {
        warnings.push(format!(
            "有 {invalid_devices} 个受管输入硬件的名称、驱动或采样格式无效。请在硬件页检查。"
        ));
    }
    Ok(devices)
}

fn current_selection(raw: &Value, devices: &[Device], warnings: &mut Vec<String>) -> Selection {
    let config = &raw["config"];
    let hardware_id = stored_integer(&config["input_hardware_device_id"])
        .filter(|&id| id > 0)
        .map(|id| id.to_string());
    let device = hardware_id
        .as_ref()
        .and_then(|id| devices.iter().find(|device| &device.hardware_id == id));
    // Feed just the editable columns to the legacy normalizer so an unrelated
    // old metric field or a broken dashboard doesn't block repairing input.
    let channels = if hardware_id.is_some() {
        raw["channels"]
            .as_array()
            .expect("configuration snapshot has channels")
            .iter()
            .map(|row| json!({"channel_index":row["channel_index"]}))
            .collect()
    } else {
        Vec::new()
    };
    let input_fields = json!({"config":{
        "selected_channels":config["selected_channels"],
        "monitor_gain_db":config["monitor_gain_db"],
    },"channels":channels});
    let normalized = legacy_config::normalize_config(&input_fields, Some(0)).unwrap_or_else(|_| {
        warnings.push("已有的输入通道设置无法读取，请重新选择后保存。".into());
        Value::Null
    });
    let mut selected_channels = Vec::new();
    if let Some(values) = normalized["selected_channels"].as_array() {
        for value in values {
            if let Some(index) =
                channel_index(value).filter(|index| !selected_channels.contains(index))
            {
                selected_channels.push(index);
            }
        }
        if selected_channels.len() != values.len()
            || selected_channels.len() > MAX_SELECTED_CHANNELS
        {
            warnings.push("已有的录音通道包含无效索引或超出数量，请重新选择。".into());
        }
    }
    let (vibration_channel_indices, vibration_view_channel_index, monitor_channel_index) =
        if hardware_id.is_some() {
            let (vibration, primary) = read_vibration_roles(config, &selected_channels, warnings);
            let monitor = stored_integer(&config["monitor_channel_index"])
                .and_then(|index| u16::try_from(index).ok());
            (vibration, primary, monitor)
        } else {
            selected_channels.clear();
            (Vec::new(), None, None)
        };
    if let Some(device) = device {
        warn_about_device(device, &selected_channels, warnings);
        if config["input_device_name"].as_str() != Some(device.name.as_str())
            || config["input_device_hostapi"].as_str() != Some(device.hostapi.as_str())
            || channel_sensitivity(&config["input_device_samplerate"])
                != Some(f64::from(device.sample_rate))
        {
            warnings
                .push("配置中的设备信息和受管硬件不同。保存时会使用当前受管硬件的参数。".into());
        }
    } else if hardware_id.is_some()
        || config["input_device_name"]
            .as_str()
            .is_some_and(|name| !name.is_empty())
    {
        warnings.push("配置中的输入设备需要重新选择本地受管硬件。".into());
    }
    Selection {
        hardware_id,
        selected_channels,
        vibration_channel_indices,
        vibration_view_channel_index,
        monitor_channel_index,
        monitor_gain_db: normalized["monitor_gain_db"].as_f64().unwrap_or(0.0),
        capture_highpass_20hz_enabled: capture_highpass_20hz_enabled(config),
        capture_highpass_cutoff_hz: capture_highpass_cutoff_hz(config),
    }
}

pub(crate) fn validate_input_selection(
    selected: &[u16],
    vibration: &[u16],
    primary: Option<u16>,
    monitor: Option<u16>,
    channel_count: Option<u16>,
) -> Result<()> {
    if let Some(count) = channel_count {
        if selected.is_empty() {
            return Err(invalid("请选择 1 至 6 个不重复的输入通道"));
        }
        if monitor.is_some_and(|index| index >= count) {
            return Err(invalid("监听通道超出输入硬件范围"));
        }
    } else if !selected.is_empty() || monitor.is_some() {
        return Err(invalid("未选择输入硬件时不能保存录音、监听或振动通道"));
    }
    validate_channel_roles(selected, vibration, primary, channel_count).map_err(invalid)
}

pub(crate) fn order_vibration_channels(selected: &[u16], vibration: &mut [u16]) {
    // Keep invalid indices and duplicates so write validation can reject them.
    vibration.sort_by_key(|index| {
        selected
            .iter()
            .position(|ch| ch == index)
            .unwrap_or(usize::MAX)
    });
}

pub(crate) fn validate_saved_channel_roles(
    selected: &[u16],
    roles: &ChannelRoles,
) -> std::result::Result<(), &'static str> {
    // Unlike a frozen run, a saved configuration may have no active inputs.
    if selected.is_empty() {
        validate_channel_roles(
            selected,
            &roles.vibration_channels,
            roles.primary_vibration,
            None,
        )
    } else {
        validate_frozen_channel_roles(selected, roles)
    }
}

pub(crate) fn read_vibration_roles(
    config: &Value,
    selected: &[u16],
    warnings: &mut Vec<String>,
) -> (Vec<u16>, Option<u16>) {
    match parse_config_channel_roles(config).and_then(|mut roles| {
        validate_saved_channel_roles(selected, &roles)?;
        order_vibration_channels(selected, &mut roles.vibration_channels);
        Ok(roles)
    }) {
        Ok(roles) => (roles.vibration_channels, roles.primary_vibration),
        Err(error) => {
            warnings.push(format!(
                "已有振动通道设置无法读取：{error}。请重新选择后保存。"
            ));
            (Vec::new(), None)
        }
    }
}

pub(crate) fn filter_only_roles_allowed(
    selected: &[u16],
    vibration: &[u16],
    primary: Option<u16>,
) -> bool {
    // A matching oversized row can be left alone, but a filter edit must not
    // otherwise bypass validation of the supplied roles.
    !selected.is_empty()
        && (selected.len() > MAX_SELECTED_CHANNELS
            || validate_channel_roles(selected, vibration, primary, None).is_ok())
}

fn warn_about_device(device: &Device, selected: &[u16], warnings: &mut Vec<String>) {
    if !device.bound {
        warnings.push("此输入硬件尚未绑定到本机。开始录音前，请在硬件页确认设备和校准。".into());
    }
    for &index in selected {
        match device.channels.get(usize::from(index)) {
            Some(channel) if !channel.calibration_valid => warnings.push(format!(
                "物理输入 {} 的校准不可用，请在硬件页检查。",
                u32::from(index) + 1
            )),
            None => warnings.push(format!(
                "物理输入 {} 超出当前硬件范围。",
                u32::from(index) + 1
            )),
            _ => {}
        }
    }
}

pub(crate) fn repair_dashboard_layout(
    raw: &Value,
    selected_count: usize,
    warnings: &mut Vec<String>,
) -> Option<String> {
    if dashboard_layout::normalize_layout(raw, Some(selected_count)).is_ok() {
        return None;
    }
    let Some(layout) = dashboard_layout::repair_layout_for_channel_count(raw, selected_count)
    else {
        warnings.push("已保存的结果面板布局无法读取。请先核对布局再运行检测。".into());
        return None;
    };
    warnings.push(
        "部分结果图表引用了已取消的录音通道，图表仍在原位置并使用对应的声学或振动通道。".into(),
    );
    Some(layout.to_string())
}

fn introduces_selection_change(
    config: &Value,
    id: Option<i64>,
    device: Option<&Device>,
    edit: &InputEdit,
    vibration_json: &str,
) -> bool {
    let selected = parse_raw_selected_channels(config.get("selected_channels"))
        .ok()
        .flatten();
    stored_integer(&config["input_hardware_device_id"]) != id
        || config["input_device_name"].as_str() != device.map(|device| device.name.as_str())
        || config["input_device_hostapi"].as_str() != device.map(|device| device.hostapi.as_str())
        || channel_sensitivity(&config["input_device_samplerate"])
            != device.map(|device| f64::from(device.sample_rate))
        || selected.as_ref() != Some(&edit.selected_channels)
        || config[VIBRATION_CHANNEL_INDICES_COLUMN].as_str() != Some(vibration_json)
        || stored_integer(&config["vibration_view_channel_index"])
            != edit.vibration_view_channel_index.map(i64::from)
        || stored_integer(&config["monitor_channel_index"])
            != edit.monitor_channel_index.map(i64::from)
        || channel_sensitivity(&config["monitor_gain_db"]).unwrap_or(0.0) != edit.monitor_gain_db
}

fn incompatible_golden(row: &Value, sample_rate: u32) -> bool {
    has_golden(row)
        && channel_sensitivity(&row["golden_sample_sample_rate"]) != Some(f64::from(sample_rate))
}

fn has_golden(row: &Value) -> bool {
    GOLDEN_COLUMNS.iter().any(|field| {
        let value = &row[*field];
        !value.is_null() && value.as_str().is_none_or(|s| !s.trim().is_empty())
    })
}

fn clear_golden(tx: &Transaction<'_>, config_id: i64, row: &Value) -> Result<()> {
    let row_id = stored_integer(&row["channel_config_id"])
        .ok_or_else(|| ("INVALID_SCHEMA", "黄金样本通道行缺少有效 ID".into()))?;
    // Older catalogs may lack some fields. Names and SQL expressions come
    // exclusively from the fixed allowlists, even when a legacy row is sparse.
    // These limits can be relative to the golden sample. Preserve their
    // interpretation so judgment waits for a matching reference after a
    // rate change, instead of applying relative values as absolute limits.
    let changes = GOLDEN_COLUMNS
        .iter()
        .copied()
        .map(|field| (field, "NULL"))
        .chain(GOLDEN_OVERLAYS.iter().copied().map(|field| (field, "0")))
        .filter(|(field, _)| row.get(*field).is_some())
        .map(|(field, value)| format!("{field}={value}"))
        .collect::<Vec<_>>()
        .join(",");
    let previous = tx.total_changes();
    let updated = tx.execute(&format!("UPDATE main.channel_config_table SET {changes} WHERE config_id=?1 AND channel_config_id=?2"), params![config_id, row_id]).map_err(db_error)?;
    ensure_changed(tx, previous, updated)
}

fn ensure_changed(tx: &Transaction<'_>, previous: u64, updated: usize) -> Result<()> {
    if updated != 1 || tx.total_changes().checked_sub(previous) != Some(1) {
        return Err((
            "UNEXPECTED_SIDE_EFFECT",
            "保存录音输入时发生额外修改，已回滚".into(),
        ));
    }
    Ok(())
}

fn revision_field(revision: &mut Sha256, bytes: &[u8]) {
    revision.update((bytes.len() as u64).to_le_bytes());
    revision.update(bytes);
}

fn channel_index(value: &Value) -> Option<u16> {
    value.as_u64().and_then(|index| u16::try_from(index).ok())
}

fn stored_integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_str()
            .or_else(|| value.get("$sqlite_integer")?.as_str())?
            .trim()
            .parse()
            .ok()
    })
}

fn hardware_id(value: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == value)
        .ok_or_else(|| invalid("受管输入硬件 ID 无效"))
}

fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> Error {
    (
        "DATABASE_ERROR",
        format!("读取或保存录音输入配置失败：{error}"),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_run_plan;

    const MACHINE: &str = "input-editor-test-machine";
    const FFT_RELATIVE_LIMITS: &str =
        r#"[{"kind":"upper","points":[{"freq":950.0,"limit":3.0},{"freq":1050.0,"limit":3.0}]}]"#;
    const OCT_RELATIVE_LIMITS: &str =
        r#"[{"kind":"upper","points":[{"freq":950.0,"limit":8.0},{"freq":1050.0,"limit":8.0}]}]"#;

    fn fixture() -> Connection {
        seed_fixture(Connection::open_in_memory().unwrap())
    }

    fn seed_fixture(mut db: Connection) -> Connection {
        db.execute_batch("CREATE TABLE test_config_table(
                config_id INTEGER PRIMARY KEY, config_name TEXT, record_duration REAL, analysis_duration REAL,
                analysis_window_offset_ms INTEGER, input_hardware_device_id INTEGER, input_device_name TEXT,
                input_device_hostapi TEXT, input_device_samplerate REAL, selected_channels TEXT,
                vibration_view_channel_index INTEGER, monitor_channel_index INTEGER, monitor_gain_db REAL,
                result_dashboard_layout TEXT, updated_time TEXT, output_device_name TEXT
            );
            CREATE TABLE channel_config_table(
                channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER, fft_nfft INTEGER,
                golden_sample_path TEXT, golden_sample_sample_rate REAL, golden_sample_num_samples INTEGER,
                fft_golden_mode TEXT, fft_show_golden_overlay INTEGER, oct_golden_mode TEXT, oct_show_golden_overlay INTEGER,
                fft_band_limits TEXT, oct_band_limits TEXT
            );
            CREATE TABLE test_config_ai_binding_table(config_id INTEGER PRIMARY KEY);
            CREATE TABLE device_table(id INTEGER PRIMARY KEY, input_channel_count TEXT);
            CREATE TABLE input_hardware_table(
                hardware_id INTEGER PRIMARY KEY,alias TEXT,device_name TEXT,hostapi TEXT,samplerate REAL,channel_count INTEGER,
                mic_cal TEXT,created_time TEXT,updated_time TEXT
            );
            INSERT INTO test_config_table VALUES(1,'齿轮箱',5.0,3.0,0,NULL,NULL,NULL,NULL,'[]',NULL,NULL,NULL,NULL,'old','saved output');
            INSERT INTO channel_config_table(channel_config_id, config_id, channel_index, fft_nfft)
                VALUES(11,1,0,4096),(12,1,1,8192),(13,1,3,2048);").unwrap();
        for (alias, name, hostapi, device_id, rate, count) in [
            (
                "A 工位",
                "测试输入",
                "Windows WASAPI",
                "fixture-a",
                48_000,
                4,
            ),
            ("B 工位", "测试备用输入", "ASIO", "fixture-b", 44_100, 2),
        ] {
            hardware_assets::add(
                &mut db,
                alias,
                &hardware_assets::InputIdentity {
                    name: name.into(),
                    hostapi: hostapi.into(),
                    sample_rate: rate,
                    channels: count,
                    device_id: device_id.into(),
                    machine_fingerprint: MACHINE.into(),
                },
            )
            .unwrap();
        }
        db
    }

    fn choose(id: &str, selected_channels: &[u16]) -> InputEdit {
        InputEdit {
            hardware_id: Some(id.into()),
            selected_channels: selected_channels.to_vec(),
            vibration_channel_indices: None,
            vibration_view_channel_index: None,
            monitor_channel_index: None,
            monitor_gain_db: 0.0,
            clear_incompatible_golden: false,
            capture_highpass_20hz_enabled: true,
            capture_highpass_cutoff_hz: DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ,
        }
    }

    fn save(db: &mut Connection, edit: InputEdit) -> Result<InputUpdate> {
        let status = inspect(db, 1, MACHINE)?;
        update(db, 1, MACHINE, &status.revision, edit)
    }

    pub(crate) const SIX_CHANNELS: [u16; 6] = [7, 3, 6, 2, 1, 0];

    pub(crate) fn six_slot_layout(version: u8) -> Value {
        let mut panels = Vec::new();
        if version == 1 {
            panels.push(
                json!({"id":"summary","type":"result_summary","channel":"none",
                "row":6,"column":0,"row_span":1,"column_span":2}),
            );
        }
        for row in 0..6 {
            panels.push(json!({"id":format!("slot{row}"),
                "type":if row % 2 == 0 { "stft" } else { "vibration_stft" },
                "channel":format!("selected_{}",row+1),"row":row,"column":0,
                "row_span":1,"column_span":2}));
        }
        json!({"version":version,"columns":2,"rows":panels.len(),"panels":panels})
    }

    pub(crate) fn assert_repaired(layout: &Value, version: u8, count: usize) {
        let mut expected = six_slot_layout(version);
        for panel in expected["panels"].as_array_mut().unwrap() {
            if panel["type"] != "result_summary" && panel["row"].as_u64().unwrap() >= count as u64 {
                panel["channel"] = if panel["type"] == "stft" {
                    json!("primary_acoustic")
                } else {
                    json!("vibration")
                };
            }
        }
        assert_eq!(*layout, expected);
    }

    pub(crate) fn assert_unbound_layout(path: &std::path::Path, version: u8) {
        let status = crate::config_dashboard_layout::call(
            "config.dashboard_layout_status",
            path,
            &json!({"config_id":"1"}),
        )
        .unwrap();
        assert_eq!(status["selected_channels"], json!([]));
        assert_eq!(status["vibration_channels"], json!([]));
        assert!(status["vibration_channel"].is_null());
        assert_eq!(status["uses_default"], false);
        assert_repaired(&status["layout"], version, 0);

        let presentation =
            crate::config_dashboard_layout::read_presentation(path, 1, None, || false).unwrap();
        assert_eq!(presentation["dashboard_layout"], status["layout"]);
        assert_eq!(presentation["dashboard_channels"], json!([]));
    }

    pub(crate) fn invalid_channel_edits() -> [(Value, Value, Value); 10] {
        [
            (json!([7, 3, 6, 2, 1, 0, 4]), json!([]), Value::Null),
            (json!([]), json!([]), Value::Null),
            (json!([2, 2]), json!([]), Value::Null),
            (json!([8]), json!([]), Value::Null),
            (json!(SIX_CHANNELS), json!(SIX_CHANNELS), json!(2)),
            (json!([3]), Value::Null, json!(3)),
            (json!(SIX_CHANNELS), json!([3, 2]), json!(7)),
            (json!(SIX_CHANNELS), json!([]), json!(3)),
            (json!(SIX_CHANNELS), json!([3, 3]), json!(3)),
            (json!(SIX_CHANNELS), json!([3, 2]), Value::Null),
        ]
    }

    fn multi_edit(channels: Value, vibration: Value, primary: Value) -> Value {
        json!({"hardware_id":"1","selected_channels":channels,
            "vibration_channel_indices":vibration,"vibration_view_channel_index":primary,
            "monitor_channel_index":null,"monitor_gain_db":0,"clear_incompatible_golden":false})
    }

    #[test]
    fn six_channel_roles_read_write_migrate_and_participate_in_revision() {
        let mut db = fixture();
        db.execute_batch(
            "UPDATE input_hardware_table SET channel_count=8 WHERE hardware_id=1;
            UPDATE test_config_table SET input_hardware_device_id=1,selected_channels='[1,0]',
            vibration_view_channel_index=0;",
        )
        .unwrap();
        let legacy = inspect(&db, 1, MACHINE).unwrap();
        assert_eq!(
            serde_json::to_value(&legacy).unwrap()["current"]["vibration_channel_indices"],
            json!([0])
        );
        assert!(config_read::get_config(&db, 1).unwrap()["config"]
            .get("vibration_channel_indices")
            .is_none());
        let payload = multi_edit(json!(SIX_CHANNELS), json!([2, 3]), json!(2));
        db.execute_batch(
            "CREATE TRIGGER reject_input AFTER UPDATE ON test_config_table
            BEGIN SELECT RAISE(FAIL, 'test late failure'); END;",
        )
        .unwrap();
        assert!(
            save(&mut db, serde_json::from_value(payload.clone()).unwrap())
                .unwrap_err()
                .1
                .contains("test late failure")
        );
        assert_eq!(inspect(&db, 1, MACHINE).unwrap().revision, legacy.revision);
        db.execute_batch("DROP TRIGGER reject_input").unwrap();
        let mut revision = legacy.revision;
        for (payload, canonical) in [
            (payload, json!([3, 2])),
            (
                multi_edit(json!(SIX_CHANNELS), json!([0, 1, 2, 6, 3]), json!(2)),
                json!([3, 6, 2, 1, 0]),
            ),
        ] {
            assert!(
                save(&mut db, serde_json::from_value(payload.clone()).unwrap())
                    .unwrap()
                    .changed
            );
            let readback = serde_json::to_value(inspect(&db, 1, MACHINE).unwrap()).unwrap();
            assert_eq!(
                readback["current"]["selected_channels"],
                json!(SIX_CHANNELS)
            );
            assert_eq!(readback["current"]["vibration_channel_indices"], canonical);
            assert_eq!(readback["current"]["vibration_view_channel_index"], 2);
            let raw = config_read::get_config(&db, 1).unwrap();
            assert_eq!(
                raw["config"]["vibration_channel_indices"],
                canonical.to_string()
            );
            assert_eq!(
                update(
                    &mut db,
                    1,
                    MACHINE,
                    &revision,
                    serde_json::from_value(payload).unwrap()
                )
                .unwrap_err()
                .0,
                "STALE_CONFIG"
            );
            revision = readback["revision"].as_str().unwrap().to_owned();
        }
    }

    #[test]
    fn oversized_rows_allow_filter_only_changes_but_not_role_changes() {
        let mut db = fixture();
        db.execute_batch("UPDATE input_hardware_table SET channel_count=8 WHERE hardware_id=1;
            ALTER TABLE test_config_table ADD vibration_channel_indices TEXT;
            UPDATE test_config_table SET input_hardware_device_id=1, selected_channels='[7,3,6,2,1,0,4]',
            vibration_channel_indices='[3,2]', vibration_view_channel_index=2;").unwrap();
        let status = inspect(&db, 1, MACHINE).unwrap();
        assert_eq!(status.current.selected_channels.len(), 7);
        assert!(status
            .warnings
            .iter()
            .any(|warning| warning.contains("超出数量")));
        let mut edit = multi_edit(json!([7, 3, 6, 2, 1, 0, 4]), json!([6, 2]), json!(2));
        edit["capture_highpass_20hz_enabled"] = json!(false);
        assert_eq!(
            save(&mut db, serde_json::from_value(edit.clone()).unwrap())
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        edit["vibration_channel_indices"] = json!([2, 3]);
        assert!(
            save(&mut db, serde_json::from_value(edit).unwrap())
                .unwrap()
                .changed
        );
        let saved = config_read::get_config(&db, 1).unwrap();
        assert_eq!(saved["config"]["vibration_channel_indices"], "[3,2]");
        assert_eq!(saved["config"][CAPTURE_HIGHPASS_20HZ_COLUMN], 0);
    }

    #[test]
    fn rejects_invalid_multi_channel_edits_without_writes() {
        let mut db = fixture();
        db.execute_batch("UPDATE input_hardware_table SET channel_count=8 WHERE hardware_id=1")
            .unwrap();
        let changes = db.total_changes();
        for (selected, vibration, primary) in invalid_channel_edits() {
            let payload = multi_edit(selected, vibration, primary);
            assert_eq!(
                save(&mut db, serde_json::from_value(payload.clone()).unwrap())
                    .unwrap_err()
                    .0,
                "INVALID_ARGUMENT",
                "{payload}"
            );
        }
        assert_eq!(db.total_changes(), changes);
    }

    #[test]
    fn shrink_and_unbind_repair_v1_layout_atomically() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.db");
        let mut db = seed_fixture(Connection::open(&path).unwrap());
        db.execute_batch("UPDATE input_hardware_table SET channel_count=8 WHERE hardware_id=1")
            .unwrap();
        let layout = six_slot_layout(1);
        db.execute(
            "UPDATE test_config_table SET input_hardware_device_id=1,selected_channels=?1,
            vibration_view_channel_index=2,result_dashboard_layout=?2",
            params![json!(SIX_CHANNELS).to_string(), layout.to_string()],
        )
        .unwrap();
        let mut unbind = multi_edit(json!([]), json!([]), Value::Null);
        unbind["hardware_id"] = Value::Null;
        for (payload, count) in [
            (multi_edit(json!([7, 3, 6, 2]), json!([2, 3]), json!(2)), 4),
            (unbind, 0),
        ] {
            let before = config_read::get_config(&db, 1).unwrap();
            db.execute_batch("CREATE TRIGGER reject_layout AFTER UPDATE OF result_dashboard_layout ON test_config_table
                WHEN NEW.result_dashboard_layout != OLD.result_dashboard_layout
                BEGIN SELECT RAISE(FAIL, 'test layout failure'); END;").unwrap();
            assert!(
                save(&mut db, serde_json::from_value(payload.clone()).unwrap())
                    .unwrap_err()
                    .1
                    .contains("test layout failure")
            );
            assert_eq!(config_read::get_config(&db, 1).unwrap(), before);
            db.execute_batch("DROP TRIGGER reject_layout").unwrap();
            let result = save(&mut db, serde_json::from_value(payload.clone()).unwrap()).unwrap();
            assert!(result
                .warnings
                .iter()
                .any(|warning| warning.contains("图表引用了已取消")));
            let raw = config_read::get_config(&db, 1).unwrap();
            assert_repaired(
                &serde_json::from_str(raw["config"]["result_dashboard_layout"].as_str().unwrap())
                    .unwrap(),
                1,
                count,
            );
            if count == 0 {
                assert_eq!(raw["config"]["vibration_channel_indices"], "[]");
                assert!(raw["config"]["vibration_view_channel_index"].is_null());
                assert!(raw["config"]["input_hardware_device_id"].is_null());
                assert_eq!(raw["config"]["selected_channels"], "[]");
                let status = inspect(&db, 1, MACHINE).unwrap();
                assert!(status.current.selected_channels.is_empty());
                assert!(status.current.vibration_channel_indices.is_empty());
                assert!(status.current.vibration_view_channel_index.is_none());
                assert!(status.warnings.is_empty(), "{:?}", status.warnings);
                assert_unbound_layout(&path, 1);
            }
        }
    }

    #[test]
    fn highpass_only_preserves_stale_descriptor_channels_layout_and_golden() {
        let mut db = fixture();
        save(&mut db, choose("1", &[0, 3])).unwrap();
        set_golden(&db, 11, "keep.wav", 48_000);
        let layout = dashboard_layout::default_layout().to_string();
        db.execute(
            "UPDATE test_config_table SET result_dashboard_layout=?1 WHERE config_id=1",
            [layout],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO test_config_table(config_id,config_name) VALUES(2,'sibling');
            UPDATE input_hardware_table SET samplerate=96000,channel_count=2 WHERE hardware_id=1;",
        )
        .unwrap();
        let key = legacy_config::CAPTURE_HIGHPASS_20HZ_COLUMN;
        let status = serde_json::to_value(inspect(&db, 1, MACHINE).unwrap()).unwrap();
        assert_eq!(status["current"][key], true);
        assert_eq!(status["devices"][0]["incompatible_golden"], 1);
        let mut expected = config_read::get_config(&db, 1).unwrap();
        assert!(expected["config"].get(key).is_none());

        for enabled in [false, true] {
            db.execute(
                "UPDATE test_config_table SET updated_time='before toggle' WHERE config_id=1",
                [],
            )
            .unwrap();
            let edit = InputEdit {
                capture_highpass_20hz_enabled: enabled,
                ..choose("1", &[0, 3])
            };
            assert!(save(&mut db, edit).unwrap().changed);
            let status = serde_json::to_value(inspect(&db, 1, MACHINE).unwrap()).unwrap();
            assert_eq!(status["current"][key], enabled);
            let saved = config_read::get_config(&db, 1).unwrap();
            assert_ne!(saved["config"]["updated_time"], "before toggle");
            expected["config"]["updated_time"] = saved["config"]["updated_time"].clone();
            expected["config"][key] = json!(i64::from(enabled));
            assert_eq!(saved, expected);
        }
        assert_eq!(config_read::get_config(&db, 2).unwrap()["config"][key], 1);
        let cutoff_key = legacy_config::CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN;
        let custom_cutoff = InputEdit {
            capture_highpass_cutoff_hz: 120.0,
            ..choose("1", &[0, 3])
        };
        assert!(save(&mut db, custom_cutoff).unwrap().changed);
        let status = serde_json::to_value(inspect(&db, 1, MACHINE).unwrap()).unwrap();
        assert_eq!(status["current"][cutoff_key], 120.0);
        assert_eq!(config_read::get_config(&db, 1).unwrap()["config"][cutoff_key], 120.0);
        for bad_cutoff in [3.0, 2500.0, f64::NAN] {
            let bad = InputEdit {
                capture_highpass_cutoff_hz: bad_cutoff,
                ..choose("1", &[0, 3])
            };
            assert_eq!(save(&mut db, bad).unwrap_err().0, "INVALID_ARGUMENT");
        }
        let invalid = InputEdit {
            monitor_gain_db: 2.0,
            capture_highpass_cutoff_hz: 120.0,
            ..choose("1", &[0, 3])
        };
        assert_eq!(save(&mut db, invalid).unwrap_err().0, "INVALID_ARGUMENT");
        assert_eq!(
            save(&mut db, choose("1", &[0])).unwrap_err().0,
            "GOLDEN_REBIND_REQUIRED"
        );
        let confirmed = InputEdit {
            clear_incompatible_golden: true,
            capture_highpass_20hz_enabled: false,
            ..choose("1", &[0])
        };
        assert!(save(&mut db, confirmed).unwrap().changed);
        let saved = config_read::get_config(&db, 1).unwrap();
        assert_eq!(saved["config"]["input_device_samplerate"], 96_000.0);
        assert_eq!(saved["config"][key], 0);
        assert!(saved["channels"][0]["golden_sample_path"].is_null());
    }

    #[test]
    fn highpass_toggle_rolls_back_lazy_ddl_and_trigger_changes() {
        let mut db = fixture();
        save(&mut db, choose("1", &[0])).unwrap();
        let before = config_read::get_config(&db, 1).unwrap();
        db.execute_batch(
            "CREATE TABLE audit(note TEXT);
            CREATE TRIGGER input_audit AFTER UPDATE ON test_config_table
            WHEN EXISTS(SELECT 1 FROM pragma_table_info('test_config_table', 'main')
                WHERE name='capture_highpass_20hz_enabled')
            BEGIN INSERT INTO audit VALUES('unexpected'); END;",
        )
        .unwrap();
        let off = InputEdit {
            capture_highpass_20hz_enabled: false,
            ..choose("1", &[0])
        };
        assert_eq!(save(&mut db, off).unwrap_err().0, "UNEXPECTED_SIDE_EFFECT");
        assert_eq!(config_read::get_config(&db, 1).unwrap(), before);
        assert_eq!(
            db.query_row("SELECT count(*) FROM audit", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn newly_bound_configuration_builds_the_real_run_plan_in_selected_order() {
        let mut db = fixture();
        hardware_assets::set_channel_enabled(&mut db, 1, 0, false).unwrap();
        db.execute("UPDATE input_hardware_table SET mic_cal=json_set(mic_cal,'$.In4.deviation_value','1_0') WHERE hardware_id=1", []).unwrap();
        let status = inspect(&db, 1, MACHINE).unwrap();
        assert_eq!(status.config_id, "1");
        assert!(status.current.hardware_id.is_none());
        assert!(status.current.selected_channels.is_empty());
        assert!(!status.devices[0].channels[0].enabled);
        assert!(status.devices[0].channels[0].calibration_valid);
        assert!(status.devices[0].channels[3].calibration_valid);
        assert!(status.devices[0].bound);

        let posted = json!({"hardware_id":"1","selected_channels":[3,0],
            "vibration_view_channel_index":3,"monitor_channel_index":1,"monitor_gain_db":-4.0,
            "clear_incompatible_golden":false});
        let edit = serde_json::from_value::<InputEdit>(posted.clone()).unwrap();
        let result = update(&mut db, 1, MACHINE, &status.revision, edit).unwrap();
        assert!(result.changed);
        let plan = test_run_plan::prepare(&db, 1, MACHINE).unwrap();
        assert_eq!(plan.device.device_id, "fixture-a");
        assert_eq!(plan.normalized_config["selected_channels"], json!([3, 0]));
        assert_eq!(plan.normalized_config["monitor_channel_index"], 1);
        assert_eq!(plan.normalized_config["vibration_view_channel_index"], 3);
        assert_eq!(plan.normalized_config["output_device_name"], "saved output");
        assert_eq!(plan.channels[0].physical_index, 3);
        assert_eq!(plan.channels[0].sensitivity_pa_per_v, 10.0);
        assert_eq!(plan.channels[1].physical_index, 0);
        assert_eq!(plan.channels[1].sensitivity_pa_per_v, 0.0);
        let fft: i64 = db
            .query_row(
                "SELECT fft_nfft FROM channel_config_table WHERE channel_config_id=12",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fft, 8192);
        assert!(
            !save(&mut db, serde_json::from_value(posted).unwrap())
                .unwrap()
                .changed
        );
    }

    #[test]
    fn invalid_channel_fields_and_stale_hardware_or_config_snapshots_do_not_write() {
        let mut db = fixture();
        let first = inspect(&db, 1, MACHINE).unwrap();
        hardware_assets::set_calibration(&mut db, 1, 0, "1").unwrap();
        assert_eq!(
            update(&mut db, 1, MACHINE, &first.revision, choose("1", &[0]))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let second = inspect(&db, 1, MACHINE).unwrap();
        db.execute(
            "UPDATE test_config_table SET analysis_window_offset_ms=1 WHERE config_id=1",
            [],
        )
        .unwrap();
        assert_eq!(
            update(&mut db, 1, MACHINE, &second.revision, choose("1", &[0]))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );

        for edit in [
            choose("1", &[0, 0]),
            choose("1", &[4]),
            choose("1", &[]),
            choose("99", &[0]),
        ] {
            assert_eq!(save(&mut db, edit).unwrap_err().0, "INVALID_ARGUMENT");
        }
        let edit = InputEdit {
            vibration_view_channel_index: Some(2),
            ..choose("1", &[0])
        };
        assert_eq!(save(&mut db, edit).unwrap_err().0, "INVALID_ARGUMENT");
        let edit = InputEdit {
            monitor_channel_index: Some(4),
            ..choose("1", &[0])
        };
        assert_eq!(save(&mut db, edit).unwrap_err().0, "INVALID_ARGUMENT");
        let edit = InputEdit {
            hardware_id: None,
            ..choose("1", &[0])
        };
        assert_eq!(save(&mut db, edit).unwrap_err().0, "INVALID_ARGUMENT");
        assert!(inspect(&db, 1, MACHINE)
            .unwrap()
            .current
            .hardware_id
            .is_none());
        assert!(serde_json::from_value::<InputEdit>(
            json!({"selected_channels":[],"monitor_gain_db":0,"clear_incompatible_golden":false})
        )
        .is_err());
    }

    #[test]
    fn stages_an_unbound_profile_with_a_readiness_message() {
        let mut db = fixture();
        db.execute(
            "UPDATE input_hardware_cpal_identity SET valid=0 WHERE hardware_id=1",
            [],
        )
        .unwrap();
        db.execute("UPDATE input_hardware_table SET mic_cal=json_remove(mic_cal,'$.In2.deviation_value') WHERE hardware_id=1", []).unwrap();
        let device = inspect(&db, 1, MACHINE).unwrap().devices.swap_remove(0);
        assert!(!device.bound);
        assert!(!device.channels[1].calibration_valid);
        let changed = save(&mut db, choose("1", &[1])).unwrap();
        assert!(changed.changed);
        assert!(changed
            .warnings
            .iter()
            .any(|text| text.contains("尚未绑定")));
        assert!(changed
            .warnings
            .iter()
            .any(|text| text.contains("输入 2 的校准")));
        let (code, _): Error = test_run_plan::prepare(&db, 1, MACHINE).unwrap_err().into();
        assert_eq!(code, "HARDWARE_REBIND_REQUIRED");
    }

    #[test]
    fn malformed_catalog_and_binding_values_do_not_hide_valid_legacy_profiles() {
        let mut db = fixture();
        db.execute_batch(
            "INSERT INTO input_hardware_table VALUES
                (3,'异常采样率','未迁移的设备','Windows WASAPI','unknown',2,'{}','legacy','legacy'),
                (4,CAST(x'FF' AS TEXT),'异常别名的设备','Windows WASAPI',48000,2,'{}','legacy','legacy');
             UPDATE input_hardware_cpal_identity SET device_id=CAST(x'FF' AS TEXT) WHERE hardware_id=1;
             UPDATE test_config_table SET input_hardware_device_id=3 WHERE config_id=1;",
        ).unwrap();
        let status = inspect(&db, 1, MACHINE).unwrap();
        assert_eq!(status.current.hardware_id.as_deref(), Some("3"));
        assert_eq!(status.devices.len(), 2);
        assert_eq!(status.devices[0].hardware_id, "1");
        assert!(!status.devices[0].bound);
        assert_eq!(status.devices[1].hardware_id, "2");
        assert!(status.devices[1].bound);
        assert!(status
            .warnings
            .iter()
            .any(|warning| warning.contains("2 个受管输入硬件")));
        assert!(status
            .warnings
            .iter()
            .any(|warning| warning.contains("重新选择本地受管硬件")));

        assert!(
            update(&mut db, 1, MACHINE, &status.revision, choose("2", &[1, 0]))
                .unwrap()
                .changed
        );
        let repaired = inspect(&db, 1, MACHINE).unwrap();
        assert!(repaired.current.monitor_channel_index.is_none());
        let plan = test_run_plan::prepare(&db, 1, MACHINE).unwrap();
        assert_eq!(plan.device.device_id, "fixture-b");
        assert_eq!(plan.normalized_config["monitor_channel_index"], 1);
    }

    #[test]
    fn reports_binding_schema_errors_instead_of_marking_profiles_unbound() {
        let db = fixture();
        db.execute_batch(
            "ALTER TABLE input_hardware_cpal_identity RENAME COLUMN device_id TO broken_device_id;",
        )
        .unwrap();
        let error = inspect(&db, 1, MACHINE).unwrap_err();
        assert_eq!(error.0, "DATABASE_ERROR");
        assert!(error.1.contains("device_id"));
    }

    fn set_golden(db: &Connection, row: i64, path: &str, rate: u32) {
        db.execute(
            "UPDATE channel_config_table SET golden_sample_path=?1,golden_sample_sample_rate=?2,
            golden_sample_num_samples=?2*3,fft_golden_mode='delta',fft_show_golden_overlay=1,
            oct_golden_mode='absolute',oct_show_golden_overlay=1,
            fft_band_limits=?4,oct_band_limits=?5 WHERE channel_config_id=?3",
            params![path, rate, row, FFT_RELATIVE_LIMITS, OCT_RELATIVE_LIMITS],
        )
        .unwrap();
    }

    #[test]
    fn clearing_incompatible_golden_is_explicit_and_preserves_assets_and_other_rows() {
        let mut db = fixture();
        let asset_dir = tempfile::tempdir().unwrap();
        let asset = asset_dir.path().join("archived.wav");
        std::fs::write(&asset, b"original owned by another configuration snapshot").unwrap();
        set_golden(&db, 11, asset.to_str().unwrap(), 48_000);
        set_golden(&db, 13, "compatible dormant.wav", 44_100);
        let status = inspect(&db, 1, MACHINE).unwrap();
        assert_eq!(status.devices[1].incompatible_golden, 1);
        assert_eq!(
            save(&mut db, choose("2", &[0])).unwrap_err().0,
            "GOLDEN_REBIND_REQUIRED"
        );
        let edit = InputEdit {
            clear_incompatible_golden: true,
            ..choose("2", &[0])
        };
        let result = save(&mut db, edit).unwrap();
        assert!(result.changed);
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.contains("超出当前设备范围")));
        let raw = config_read::get_config(&db, 1).unwrap();
        let first = &raw["channels"][0];
        assert!(first["golden_sample_path"].is_null());
        assert!(first["golden_sample_sample_rate"].is_null());
        assert_eq!(first["fft_golden_mode"], "delta");
        assert_eq!(first["oct_golden_mode"], "absolute");
        assert_eq!(first["fft_band_limits"], FFT_RELATIVE_LIMITS);
        assert_eq!(first["oct_band_limits"], OCT_RELATIVE_LIMITS);
        assert_eq!(first["fft_show_golden_overlay"], 0);
        assert_eq!(first["oct_show_golden_overlay"], 0);
        assert_eq!(first["fft_nfft"], 4096);
        assert_eq!(
            raw["channels"][2]["golden_sample_path"],
            "compatible dormant.wav"
        );
        assert_eq!(raw["channels"][2]["fft_golden_mode"], "delta");
        assert_eq!(
            std::fs::read(asset).unwrap(),
            b"original owned by another configuration snapshot"
        );
    }

    #[test]
    fn reduces_invalid_dashboard_slots_without_changing_placement_and_preserves_dormant_on_detach()
    {
        let mut db = fixture();
        let original = r#"{"version":1,"columns":3,"rows":1,"panels":[
            {"id":"summary","type":"result_summary","row":0,"column":0,"row_span":1,"column_span":1,"channel":"none"},
            {"id":"wave","type":"stft","row":0,"column":1,"row_span":1,"column_span":1,"channel":"selected_1"},
            {"id":"spectrum","type":"vibration_spectrum","row":0,"column":2,"row_span":1,"column_span":1,"channel":"selected_2"}] }"#;
        db.execute(
            "UPDATE test_config_table SET result_dashboard_layout=?1",
            [original],
        )
        .unwrap();
        save(&mut db, choose("1", &[0, 3])).unwrap();
        let unchanged: String = db
            .query_row(
                "SELECT result_dashboard_layout FROM test_config_table",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unchanged, original);

        set_golden(&db, 13, "retained.wav", 48_000);
        let changed = save(&mut db, choose("1", &[0])).unwrap();
        assert!(changed
            .warnings
            .iter()
            .any(|text| text.contains("结果图表")));
        let repaired: String = db
            .query_row(
                "SELECT result_dashboard_layout FROM test_config_table",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let layout = dashboard_layout::normalize_layout(&json!(repaired), Some(1)).unwrap();
        assert_eq!(layout["panels"][1]["channel"], "selected_1");
        assert_eq!(layout["panels"][2]["channel"], "vibration");
        assert_eq!(layout["panels"][2]["column"], 2);

        save(
            &mut db,
            InputEdit {
                hardware_id: None,
                ..choose("1", &[])
            },
        )
        .unwrap();
        let status = inspect(&db, 1, MACHINE).unwrap();
        assert!(status.current.hardware_id.is_none());
        assert!(status.current.selected_channels.is_empty());
        let raw = config_read::get_config(&db, 1).unwrap();
        assert!(raw["config"]["input_device_samplerate"].is_null());
        assert_eq!(raw["config"]["selected_channels"], "[]");
        let mut expected = layout;
        expected["panels"][1]["channel"] = json!("primary_acoustic");
        assert_eq!(
            dashboard_layout::normalize_layout(&raw["config"]["result_dashboard_layout"], Some(0))
                .unwrap(),
            expected
        );
        assert_eq!(raw["channels"][2]["golden_sample_path"], "retained.wav");
    }

    #[test]
    fn rolls_back_input_and_golden_policy_together_on_catalog_failure() {
        let mut db = fixture();
        set_golden(&db, 11, "retained.wav", 48_000);
        db.execute_batch(
            "CREATE TRIGGER fail_golden BEFORE UPDATE OF golden_sample_path ON channel_config_table
            BEGIN SELECT RAISE(ABORT,'fixture rollback'); END;",
        )
        .unwrap();
        let before = config_read::get_config(&db, 1).unwrap();
        let edit = InputEdit {
            clear_incompatible_golden: true,
            ..choose("2", &[0])
        };
        let error = save(&mut db, edit).unwrap_err();
        assert_eq!(error.0, "DATABASE_ERROR");
        assert!(error.1.contains("fixture rollback"));
        assert_eq!(config_read::get_config(&db, 1).unwrap(), before);
    }
}
