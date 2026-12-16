//! Save one develop configuration's managed input and ordered physical channels.
//!
//! The configuration points at managed_audio_input_table. CPAL bindings and
//! the opaque legacy endpoint UID are independent identities and remain
//! read-only here. The caller supplies its ordinary configuration write gate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use jingchen_backend::{
    config_id_history::ConfigIdHistory,
    config_read,
    legacy_channel::{float_value, normalize_channel},
    legacy_config::{
        capture_highpass_20hz_enabled, capture_highpass_cutoff_hz,
        valid_capture_highpass_cutoff_hz, CAPTURE_HIGHPASS_20HZ_COLUMN,
        CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN, MAX_SELECTED_CHANNELS, VIBRATION_CHANNEL_INDICES_COLUMN,
    },
    record_analysis::golden_frame_options,
};
use rusqlite::{
    params_from_iter, types::Value as SqlValue, Connection, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::config_input::{
    add_capture_highpass_column, add_capture_highpass_cutoff_column,
    add_vibration_channel_indices_column, default_highpass_cutoff_hz, default_true,
    filter_only_roles_allowed, order_vibration_channels, read_vibration_roles,
    repair_dashboard_layout, validate_input_selection,
};
use crate::develop_channel_workbench;
use crate::develop_managed_inputs::{read_inventory, ManagedInputAsset};
use crate::develop_native_binding::NativeBindingStore;

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
const GOLDEN_FIELDS: &[&str] = &[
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
    config_generation: Option<String>,
    revision: String,
    current: Selection,
    devices: Vec<Device>,
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct Selection {
    hardware_id: Option<String>,
    input_device_name: Option<String>,
    input_device_hostapi: Option<String>,
    input_device_samplerate: Option<f64>,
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
    hardware_revision: String,
    alias: String,
    name: String,
    hostapi: String,
    sample_rate: u32,
    channel_count: u16,
    bound: bool,
    channels: Vec<DeviceChannel>,
    incompatible_golden: usize,
    incompatible_golden_channels: Vec<u16>,
}

#[derive(Debug, Serialize)]
struct DeviceChannel {
    index: u16,
    calibration_valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    workbench_label: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputEdit {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    hardware_id: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    expected_hardware_revision: Option<String>,
    selected_channels: Vec<u16>,
    #[serde(default)]
    vibration_channel_indices: Option<Vec<u16>>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    vibration_view_channel_index: Option<u16>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    monitor_channel_index: Option<u16>,
    monitor_gain_db: f64,
    #[serde(default)]
    clear_incompatible_golden: bool,
    #[serde(default = "default_true")]
    pub capture_highpass_20hz_enabled: bool,
    #[serde(default = "default_highpass_cutoff_hz")]
    pub capture_highpass_cutoff_hz: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct InputUpdate {
    config_id: String,
    pub(crate) changed: bool,
    pub(crate) warnings: Vec<String>,
}

struct Snapshot {
    raw: Value,
    config_generation: Option<String>,
    assets: Vec<ManagedInputAsset>,
    revision: String,
}

impl Snapshot {
    fn read(tx: &Transaction<'_>, config_id: i64) -> Result<Self> {
        if config_id <= 0 {
            return Err(invalid("请选择有效配置"));
        }
        let raw =
            config_read::get_capture_config_in_transaction(tx, config_id).map_err(|error| {
                if error == "配置不存在或已被删除" {
                    ("NOT_FOUND", error)
                } else {
                    db_error(error)
                }
            })?;
        let config_generation = ConfigIdHistory::read(tx)
            .map_err(db_error)?
            .generation(config_id)
            .map_err(db_error)?;
        let assets = read_inventory(tx)?;
        let bytes =
            serde_json::to_vec(&("develop-config-input/v1", &config_generation, &raw, &assets))
                .map_err(db_error)?;
        let revision = format!("{:x}", Sha256::digest(bytes));
        Ok(Self {
            raw,
            config_generation,
            assets,
            revision,
        })
    }

    fn config(&self) -> &Map<String, Value> {
        self.raw["config"]
            .as_object()
            .expect("stored configuration row")
    }

    fn rows(&self) -> &[Value] {
        self.raw["channels"]
            .as_array()
            .expect("stored channel rows")
    }
}

pub(crate) fn inspect(conn: &Connection, config_id: i64, data_dir: &Path) -> Result<InputStatus> {
    // Labels are display-only. Read the atomically published file without
    // taking the sidecar lock or adding labels to the revision.
    let workbench = develop_channel_workbench::load(data_dir);
    let mut labels = BTreeMap::new();
    if let Ok(doc) = &workbench {
        let rows = doc["rows"].as_array().expect("validated workbench rows");
        for row in rows {
            let id = row["hardware_id"]
                .as_u64()
                .or_else(|| decimal(row["hardware_id"].as_str()?).ok());
            let physical = row["physical_channel"]
                .as_f64()
                .filter(|n| (1.0..=f64::from(u16::MAX)).contains(n) && n.fract() == 0.0);
            let label = row["name"]
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            if let (Some(id), Some(physical), Some(label)) = (id, physical, label) {
                labels.entry((id, physical as u16)).or_insert(label);
            }
        }
    }
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let snapshot = Snapshot::read(&tx, config_id)?;
    let native_binding_db = data_dir.join("develop_cpal_bindings.db");
    let binding = NativeBindingStore::new(&native_binding_db);
    let config = snapshot.config();
    let rows = snapshot.rows();
    let mut warnings = Vec::new();
    let current = read_current(&snapshot, &mut warnings);
    let mut devices = Vec::with_capacity(snapshot.assets.len());
    for asset in &snapshot.assets {
        let Some(rate) = sample_rate(asset) else {
            warnings.push(format!(
                "受管输入「{}」的采样率不能用于本机录音。",
                asset.alias
            ));
            continue;
        };
        let incompatible_golden_channels = incompatible_goldens(config, rows, rate)
            .into_iter()
            .filter_map(|row| row_index(row.get("channel_index")))
            .filter(|index| *index < asset.descriptor.input_channels)
            .collect::<Vec<_>>();
        let hardware_id = asset.hardware_id.to_string();
        let bound = binding
            .current(&tx, asset.hardware_id as i64)
            .is_ok_and(|current| current.is_some());
        if current.hardware_id.as_ref() == Some(&hardware_id)
            && (current.input_device_name.as_deref() != Some(asset.descriptor.device_name.as_str())
                || current.input_device_hostapi.as_deref()
                    != Some(asset.descriptor.hostapi_name.as_str())
                || current.input_device_samplerate != Some(f64::from(rate)))
        {
            warnings.push("原配置的设备描述与当前受管输入不同，请核对后保存。".into());
        }
        devices.push(Device {
            hardware_id,
            hardware_revision: asset.hardware_revision.to_string(),
            alias: asset.alias.clone(),
            name: asset.descriptor.device_name.clone(),
            hostapi: asset.descriptor.hostapi_name.clone(),
            sample_rate: rate,
            channel_count: asset.descriptor.input_channels,
            bound,
            channels: asset
                .calibration
                .channels
                .iter()
                .map(|channel| DeviceChannel {
                    index: channel.channel_index,
                    calibration_valid: channel.trusted && channel.correction_db.is_some(),
                    workbench_label: labels
                        .get(&(asset.hardware_id, channel.channel_index + 1))
                        .map(|label| (*label).to_owned()),
                })
                .collect(),
            incompatible_golden: incompatible_golden_channels.len(),
            incompatible_golden_channels,
        });
    }
    if current
        .hardware_id
        .as_ref()
        .is_some_and(|id| !devices.iter().any(|device| &device.hardware_id == id))
        || (current.hardware_id.is_none() && current.input_device_name.is_some())
    {
        warnings.push("原输入设置需要重新选择受管设备。".into());
    }
    tx.commit().map_err(db_error)?;
    Ok(InputStatus {
        config_id: config_id.to_string(),
        config_generation: snapshot.config_generation,
        revision: snapshot.revision,
        current,
        devices,
        warnings,
    })
}

pub(crate) fn update(
    conn: &mut Connection,
    config_id: i64,
    expected_revision: &str,
    edit: InputEdit,
) -> Result<InputUpdate> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let snapshot = checked_snapshot(&tx, config_id, expected_revision)?;
    let result = write(&tx, config_id, snapshot, edit)?;
    tx.commit()
        .map_err(|err| ("COMMIT_UNCERTAIN", format!("录音输入保存结果待核对：{err}")))?;
    Ok(result)
}

pub(crate) fn check_revision(tx: &Transaction<'_>, config_id: i64, revision: &str) -> Result<()> {
    checked_snapshot(tx, config_id, revision).map(|_| ())
}

/// Apply an edit whose revision was checked in this same transaction.
pub(crate) fn apply(tx: &Transaction<'_>, config_id: i64, edit: InputEdit) -> Result<InputUpdate> {
    write(tx, config_id, Snapshot::read(tx, config_id)?, edit)
}

fn checked_snapshot(
    tx: &Transaction<'_>, config_id: i64, expected_revision: &str,
) -> Result<Snapshot> {
    if expected_revision.len() != 64
        || !expected_revision
            .bytes()
            .all(|ch| matches!(ch, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid("配置输入版本无效，请重新读取"));
    }
    let snapshot = Snapshot::read(tx, config_id)?;
    if snapshot.revision != expected_revision {
        return Err(stale());
    }
    Ok(snapshot)
}

fn write(
    tx: &Transaction<'_>,
    config_id: i64,
    snapshot: Snapshot,
    mut edit: InputEdit,
) -> Result<InputUpdate> {
    let hardware_id = edit.hardware_id.as_deref().map(decimal).transpose()?;
    let expected_hardware = edit
        .expected_hardware_revision
        .as_deref()
        .map(decimal)
        .transpose()?;
    let asset = match (hardware_id, expected_hardware) {
        (Some(id), Some(revision)) => Some(
            snapshot
                .assets
                .iter()
                .find(|asset| asset.hardware_id == id && asset.hardware_revision == revision)
                .ok_or_else(stale)?,
        ),
        (None, None) => None,
        _ => return Err(invalid("受管输入与硬件版本必须同时提供")),
    };
    if !(-60.0..=35.0).contains(&edit.monitor_gain_db) {
        return Err(invalid("监听增益须为 -60 至 35 dB"));
    }
    if !valid_capture_highpass_cutoff_hz(edit.capture_highpass_cutoff_hz) {
        return Err(invalid("高通截止频率须为 5 至 2000 Hz"));
    }
    let config = snapshot.config();
    let rows = snapshot.rows();
    let current = read_current(&snapshot, &mut Vec::new());
    let mut vibration = edit
        .vibration_channel_indices
        .take()
        .unwrap_or_else(|| edit.vibration_view_channel_index.into_iter().collect());
    order_vibration_channels(&edit.selected_channels, &mut vibration);
    let mut highpass_fields: Vec<(&str, SqlValue)> = Vec::new();
    if current.capture_highpass_20hz_enabled != edit.capture_highpass_20hz_enabled {
        highpass_fields.push((
            CAPTURE_HIGHPASS_20HZ_COLUMN,
            i64::from(edit.capture_highpass_20hz_enabled).into(),
        ));
    }
    if (current.capture_highpass_cutoff_hz - edit.capture_highpass_cutoff_hz).abs() > 1e-9 {
        highpass_fields.push((
            CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN,
            edit.capture_highpass_cutoff_hz.into(),
        ));
    }
    // The saved channels can outlive a change to the catalog descriptor.
    // Only validate them against the catalog when editing more than the filter.
    if !highpass_fields.is_empty()
        && !edit.clear_incompatible_golden
        && asset.is_some()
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
        update_config(tx, config_id, config, &highpass_fields)?;
        return Ok(InputUpdate {
            config_id: config_id.to_string(),
            changed: true,
            warnings: Vec::new(),
        });
    }
    validate_input_selection(
        &edit.selected_channels,
        &vibration,
        edit.vibration_view_channel_index,
        edit.monitor_channel_index,
        asset.map(|asset| asset.descriptor.input_channels),
    )?;
    let rate = asset
        .map(|asset| sample_rate(asset).ok_or_else(|| invalid("受管输入采样率无法由本机录音使用")))
        .transpose()?;
    let stored = stored_channels(rows)?;
    let missing: Vec<_> = edit
        .selected_channels
        .iter()
        .copied()
        .filter(|index| !stored.contains_key(index))
        .collect();
    let incompatible: Vec<_> = rate
        .map(|rate| incompatible_goldens(config, rows, rate))
        .unwrap_or_default()
        .into_iter()
        .filter(|row| {
            row_index(row.get("channel_index"))
                .is_some_and(|index| edit.selected_channels.contains(&index))
        })
        .collect();
    if !incompatible.is_empty() && !edit.clear_incompatible_golden {
        let channels = incompatible
            .iter()
            .filter_map(|row| row_index(row.get("channel_index")))
            .map(|index| (u32::from(index) + 1).to_string())
            .collect::<Vec<_>>();
        return Err((
            "GOLDEN_REBIND_REQUIRED",
            format!(
                "物理通道 {} 的黄金样本与目标采样率或分析窗口不匹配，请确认解除绑定",
                channels.join("、")
            ),
        ));
    }
    let mut warnings = Vec::new();
    if let Some(asset) = asset {
        for &index in &edit.selected_channels {
            if !asset.calibration.channels[usize::from(index)].trusted {
                warnings.push(format!(
                    "物理输入 {} 尚无可信校准，录音前请完成校准。",
                    u32::from(index) + 1
                ));
            }
        }
    }
    let layout = repair_dashboard_layout(
        &snapshot.raw["config"]["result_dashboard_layout"],
        edit.selected_channels.len(),
        &mut warnings,
    );
    let mut fields = saved_fields(config, asset, rate, &edit, &vibration, layout)?;
    fields.extend(highpass_fields);
    let changed = !fields.is_empty() || !missing.is_empty() || !incompatible.is_empty();
    if changed {
        update_config(tx, config_id, config, &fields)?;
        if !missing.is_empty() {
            create_channel_rows(tx, config_id, &missing)?;
        }
        for row in &incompatible {
            clear_golden(tx, config_id, row)?;
        }
        if !incompatible.is_empty() {
            warnings.push(format!(
                "已解除 {} 个录音通道的黄金样本绑定。原限值和判定模式仍保留，请重新绑定匹配样本。",
                incompatible.len()
            ));
        }
    }
    Ok(InputUpdate {
        config_id: config_id.to_string(),
        changed,
        warnings,
    })
}

fn read_current(snapshot: &Snapshot, warnings: &mut Vec<String>) -> Selection {
    let config = snapshot.config();
    let rows = snapshot.rows();
    let hardware_id = config
        .get("input_hardware_device_id")
        .and_then(Value::as_i64)
        .or_else(|| {
            config
                .get("input_hardware_device_id")?
                .get("$sqlite_integer")?
                .as_str()?
                .parse()
                .ok()
        })
        .filter(|&id| id > 0)
        .map(|id| id.to_string());
    let input_device_name = text(config.get("input_device_name"));
    let selected_channels = match config.get("selected_channels").filter(|raw| !raw.is_null()) {
        Some(raw) => decoded_selection(raw).unwrap_or_else(|| {
            warnings.push("已有录音通道格式无效，请重新选择。".into());
            Vec::new()
        }),
        None if hardware_id.is_some() || input_device_name.is_some() => rows
            .iter()
            .filter_map(|row| row_index(row.get("channel_index")))
            .collect(),
        None => Vec::new(),
    };
    if selected_channels.len() > MAX_SELECTED_CHANNELS
        || selected_channels.iter().collect::<BTreeSet<_>>().len() != selected_channels.len()
    {
        warnings.push(format!(
            "已有录音通道超过 {MAX_SELECTED_CHANNELS} 路或存在重复，请重新选择。"
        ));
    }
    let (vibration_channel_indices, vibration_view_channel_index) =
        read_vibration_roles(&snapshot.raw["config"], &selected_channels, warnings);
    Selection {
        hardware_id,
        input_device_name,
        input_device_hostapi: text(config.get("input_device_hostapi")),
        input_device_samplerate: number(config.get("input_device_samplerate")),
        selected_channels,
        vibration_channel_indices,
        vibration_view_channel_index,
        monitor_channel_index: row_index(config.get("monitor_channel_index")),
        monitor_gain_db: number(config.get("monitor_gain_db")).unwrap_or(0.0),
        capture_highpass_20hz_enabled: capture_highpass_20hz_enabled(&snapshot.raw["config"]),
        capture_highpass_cutoff_hz: capture_highpass_cutoff_hz(&snapshot.raw["config"]),
    }
}

fn decoded_selection(raw: &Value) -> Option<Vec<u16>> {
    if let Some(text) = raw.as_str() {
        return serde_json::from_str(text).ok();
    }
    let data = STANDARD
        .decode(raw.get("$sqlite_blob_base64")?.as_str()?)
        .ok()?;
    serde_json::from_slice(&data).ok()
}

fn stored_channels(rows: &[Value]) -> Result<BTreeMap<u16, i64>> {
    let mut unique = BTreeMap::new();
    for row in rows {
        let index = row_index(row.get("channel_index"))
            .ok_or_else(|| invalid("已有通道编号无效，请先核对通道配置"))?;
        let id = row["channel_config_id"]
            .as_i64()
            .or_else(|| {
                row["channel_config_id"]["$sqlite_integer"]
                    .as_str()?
                    .parse()
                    .ok()
            })
            .filter(|&id| id > 0)
            .ok_or_else(|| invalid("已有通道行身份无效"))?;
        if unique.insert(index, id).is_some() {
            return Err(invalid("已有通道编号重复，请先核对通道配置"));
        }
    }
    Ok(unique)
}

fn incompatible_goldens<'a>(
    config: &Map<String, Value>,
    rows: &'a [Value],
    rate: u32,
) -> Vec<&'a Value> {
    let lengths = golden_frame_options(&Value::Object(config.clone()), rate).ok();
    rows.iter()
        .filter(|row| {
            GOLDEN_FIELDS.iter().any(|field| {
                let value = &row[*field];
                !value.is_null() && value.as_str().is_none_or(|value| !value.trim().is_empty())
            }) && (text(row.get("golden_sample_path")).is_none()
                || number(row.get("golden_sample_sample_rate")) != Some(f64::from(rate))
                || !row["golden_sample_num_samples"]
                    .as_u64()
                    .is_some_and(|frames| lengths.is_some_and(|lengths| lengths.accepts(frames))))
        })
        .collect()
}

fn saved_fields(
    config: &Map<String, Value>,
    asset: Option<&ManagedInputAsset>,
    rate: Option<u32>,
    edit: &InputEdit,
    vibration: &[u16],
    layout: Option<String>,
) -> Result<Vec<(&'static str, SqlValue)>> {
    let mut fields = Vec::new();
    let selected = serde_json::to_string(&edit.selected_channels).map_err(db_error)?;
    let descriptor = asset.map(|asset| &asset.descriptor);
    for (field, value) in [
        (
            "input_hardware_device_id",
            json!(asset.map(|asset| asset.hardware_id)),
        ),
        (
            "input_device_name",
            json!(descriptor.map(|descriptor| &descriptor.device_name)),
        ),
        (
            "input_device_hostapi",
            json!(descriptor.map(|descriptor| &descriptor.hostapi_name)),
        ),
        ("input_device_samplerate", json!(rate.map(f64::from))),
        ("selected_channels", json!(selected)),
        (
            "vibration_view_channel_index",
            json!(edit.vibration_view_channel_index),
        ),
        ("monitor_channel_index", json!(edit.monitor_channel_index)),
        ("monitor_gain_db", json!(edit.monitor_gain_db)),
    ] {
        let Some(before) = config.get(field) else {
            if matches!(
                field,
                "vibration_view_channel_index" | "monitor_channel_index" | "monitor_gain_db"
            ) && (value.is_null() || value.as_f64() == Some(0.0))
            {
                continue;
            }
            return Err(("INVALID_SCHEMA", format!("配置缺少录音输入字段 {field}")));
        };
        let equal = match field {
            "input_device_samplerate" | "monitor_gain_db" if !value.is_null() => {
                number(Some(before)) == value.as_f64()
            }
            "selected_channels" => {
                before
                    .as_str()
                    .and_then(|text| serde_json::from_str::<Vec<u16>>(text).ok())
                    .as_ref()
                    == Some(&edit.selected_channels)
            }
            _ => *before == value,
        };
        if !equal {
            fields.push((field, sql_value(&value)?));
        }
    }
    let vibration = serde_json::to_string(vibration).map_err(db_error)?;
    if config
        .get(VIBRATION_CHANNEL_INDICES_COLUMN)
        .and_then(Value::as_str)
        != Some(vibration.as_str())
    {
        fields.push((VIBRATION_CHANNEL_INDICES_COLUMN, vibration.into()));
    }
    if let Some(layout) = layout {
        fields.push(("result_dashboard_layout", layout.into()));
    }
    Ok(fields)
}

pub(crate) fn update_config(
    tx: &Transaction<'_>,
    config_id: i64,
    config: &Map<String, Value>,
    fields: &[(&str, SqlValue)],
) -> Result<()> {
    if !config.contains_key(CAPTURE_HIGHPASS_20HZ_COLUMN)
        && fields
            .iter()
            .any(|(field, _)| *field == CAPTURE_HIGHPASS_20HZ_COLUMN)
    {
        add_capture_highpass_column(tx).map_err(db_error)?;
    }
    if !config.contains_key(CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN)
        && fields
            .iter()
            .any(|(field, _)| *field == CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN)
    {
        add_capture_highpass_cutoff_column(tx).map_err(db_error)?;
    }
    if !config.contains_key(VIBRATION_CHANNEL_INDICES_COLUMN)
        && fields
            .iter()
            .any(|(field, _)| *field == VIBRATION_CHANNEL_INDICES_COLUMN)
    {
        add_vibration_channel_indices_column(tx).map_err(db_error)?;
    }
    let mut assignments = fields
        .iter()
        .map(|(field, _)| format!("\"{field}\"=?"))
        .collect::<Vec<_>>();
    if config.contains_key("updated_time") {
        assignments.push("updated_time=datetime('now','+8 hours')".into());
    }
    if assignments.is_empty() {
        return Ok(());
    }
    let statement = format!(
        "UPDATE OR ABORT main.test_config_table SET {} WHERE config_id=?",
        assignments.join(",")
    );
    let id = SqlValue::Integer(config_id);
    execute_one(
        tx,
        &statement,
        fields.iter().map(|(_, value)| value).chain([&id]),
    )
}

fn create_channel_rows(tx: &Transaction<'_>, config_id: i64, missing: &[u16]) -> Result<()> {
    let mut schema = tx
        .prepare("PRAGMA main.table_info(channel_config_table)")
        .map_err(db_error)?;
    let columns = schema
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_error)?
        .collect::<rusqlite::Result<BTreeSet<_>>>()
        .map_err(db_error)?;
    let defaults = normalize_channel(&Map::new()).map_err(invalid)?;
    let fields: Vec<_> = defaults
        .as_object()
        .expect("normalized channel defaults")
        .iter()
        .filter(|(key, _)| *key != "channel_index" && columns.contains(*key))
        .map(|(key, value)| Ok((format!("\"{key}\""), sql_value(value)?)))
        .collect::<Result<_>>()?;
    let names = fields
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    let all_names = ["config_id", "channel_index"]
        .into_iter()
        .chain(names)
        .collect::<Vec<_>>();
    let placeholders = vec!["?"; all_names.len()].join(",");
    let statement = format!(
        "INSERT OR ABORT INTO main.channel_config_table({}) VALUES({placeholders})",
        all_names.join(",")
    );
    let id = SqlValue::Integer(config_id);
    for &index in missing {
        let source = SqlValue::Integer(i64::from(index));
        execute_one(
            tx,
            &statement,
            [&id, &source]
                .into_iter()
                .chain(fields.iter().map(|(_, value)| value)),
        )?;
    }
    Ok(())
}

fn clear_golden(tx: &Transaction<'_>, config_id: i64, row: &Value) -> Result<()> {
    let fields = GOLDEN_FIELDS
        .iter()
        .map(|name| (*name, "NULL"))
        .chain(GOLDEN_OVERLAYS.iter().map(|name| (*name, "0")))
        .filter(|(name, _)| row.get(*name).is_some())
        .map(|(name, expr)| format!("\"{name}\"={expr}"))
        .collect::<Vec<_>>();
    let statement = format!(
        "UPDATE OR ABORT main.channel_config_table SET {} WHERE config_id=? AND channel_index=?",
        fields.join(",")
    );
    let id = SqlValue::Integer(config_id);
    let index = SqlValue::Integer(i64::from(
        row_index(row.get("channel_index")).expect("validated channel"),
    ));
    execute_one(tx, &statement, [&id, &index])
}

fn execute_one<'a>(
    tx: &Transaction<'_>,
    statement: &str,
    values: impl IntoIterator<Item = &'a SqlValue>,
) -> Result<()> {
    let before = tx.total_changes();
    let affected = tx
        .execute(statement, params_from_iter(values))
        .map_err(db_error)?;
    if affected != 1 || tx.total_changes().checked_sub(before) != Some(1) {
        return Err((
            "UNEXPECTED_SIDE_EFFECT",
            "配置触发了额外数据库修改，已回滚".into(),
        ));
    }
    Ok(())
}

fn sql_value(value: &Value) -> Result<SqlValue> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => i64::from(*value).into(),
        Value::Number(number) if number.is_i64() || number.is_u64() => number
            .as_i64()
            .ok_or_else(|| invalid("数据库整数超出范围"))?
            .into(),
        Value::Number(number) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| invalid("数据库数值无效"))?
            .into(),
        Value::String(text) => text.clone().into(),
        _ => serde_json::to_string(value).map_err(db_error)?.into(),
    })
}

fn text(value: Option<&Value>) -> Option<String> {
    value?
        .as_str()
        .filter(|value| !value.trim().is_empty() && !value.contains('\0'))
        .map(str::to_owned)
}

fn number(value: Option<&Value>) -> Option<f64> {
    float_value(value?)
        .ok()
        .flatten()
        .filter(|value| value.is_finite())
}

fn row_index(value: Option<&Value>) -> Option<u16> {
    u16::try_from(value?.as_u64()?).ok()
}

fn sample_rate(asset: &ManagedInputAsset) -> Option<u32> {
    let rate = asset.descriptor.sample_rate_hz;
    ((1.0..=f64::from(u32::MAX)).contains(&rate) && rate.fract() == 0.0).then_some(rate as u32)
}

fn decimal(value: &str) -> Result<u64> {
    value
        .parse::<i64>()
        .ok()
        .filter(|number| *number > 0 && number.to_string() == value)
        .map(|number| number as u64)
        .ok_or_else(|| invalid("受管输入 ID 或硬件版本无效"))
}

fn stale() -> Error {
    (
        "STALE_CONFIG",
        "配置或受管输入版本已变化，请重新读取后保存".into(),
    )
}

fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> Error {
    (
        "DATABASE_ERROR",
        format!("录音输入配置读取或保存失败：{error}"),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config_input::tests::{
        assert_repaired, assert_unbound_layout, invalid_channel_edits, six_slot_layout, SIX_CHANNELS,
    };
    use crate::develop_managed_inputs::{encode_calibration_json, CalibrationChannel};
    use jingchen_backend::config_id_history::record_deletion;
    use jingchen_backend::dashboard_layout;
    use jingchen_backend::legacy_config::DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ;
    use rusqlite::params;

    pub(crate) fn fixture() -> (tempfile::TempDir, Connection) {
        let root = tempfile::tempdir().unwrap();
        let conn = Connection::open(root.path().join("settings.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(
                config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL, created_time TEXT, updated_time TEXT,
                record_duration REAL, analysis_duration REAL, analysis_window_offset_ms INTEGER,
                input_hardware_device_id INTEGER, input_device_name TEXT, input_device_hostapi TEXT,
                input_device_samplerate REAL, selected_channels TEXT NOT NULL, vibration_view_channel_index INTEGER,
                monitor_channel_index INTEGER, monitor_gain_db REAL, result_dashboard_layout TEXT);
             CREATE TABLE channel_config_table(
                channel_config_id INTEGER PRIMARY KEY, config_id INTEGER NOT NULL, channel_index INTEGER NOT NULL,
                stft_nfft INTEGER NOT NULL, fft_nfft INTEGER NOT NULL, fft_band_limits TEXT NOT NULL,
                golden_sample_path TEXT, golden_sample_sample_rate REAL, golden_sample_num_samples INTEGER,
                fft_show_golden_overlay INTEGER NOT NULL, fft_golden_mode TEXT NOT NULL,
                UNIQUE(config_id,channel_index));
             CREATE TABLE managed_audio_input_table(
                hardware_id INTEGER PRIMARY KEY, hardware_revision INTEGER, alias TEXT, stable_backend_uid TEXT,
                descriptor_device_name TEXT, descriptor_hostapi_name TEXT, descriptor_sample_rate_hz REAL,
                descriptor_input_channels INTEGER, calibration_revision INTEGER, calibration_json TEXT);
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER PRIMARY KEY);
             CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY, device_name TEXT);
             INSERT INTO input_hardware_table VALUES (7,'old PortAudio row');
             INSERT INTO test_config_table VALUES(1,'fixture','creation','original',5.0,3.0,0,
                  NULL,'old cached name','old cached host',32000.0,'[0]',NULL,NULL,NULL,NULL);
             INSERT INTO test_config_table VALUES(2,'new blank','creation','original',5.0,3.0,0,
                  NULL,NULL,NULL,NULL,'[]',NULL,NULL,NULL,NULL);
             INSERT INTO channel_config_table VALUES
                (91,1,0,2048,8192,'[]','test-only-golden.wav',48000.0,144000,1,'delta');",
        ).unwrap();
        let calibration = untrusted_calibration(3);
        conn.execute(
            "INSERT INTO managed_audio_input_table VALUES
                (7,11,'one','old-backend-uid','managed A','Windows WASAPI',48000.0,3,0,?1),
                (8,13,'two',NULL,'managed B','ASIO',44100.0,3,0,?1)",
            [calibration],
        )
        .unwrap();
        (root, conn)
    }

    fn untrusted_calibration(count: u16) -> String {
        let channels: Vec<_> = (0..count)
            .map(|index| CalibrationChannel {
                channel_index: index,
                trusted: false,
                channel_calibration_revision: 0,
                correction_db: None,
                standard_spl: None,
            })
            .collect();
        encode_calibration_json(&channels)
    }

    fn edit(hardware: (&str, &str), channels: &[u16]) -> InputEdit {
        InputEdit {
            hardware_id: Some(hardware.0.into()),
            expected_hardware_revision: Some(hardware.1.into()),
            selected_channels: channels.to_vec(),
            vibration_channel_indices: None,
            vibration_view_channel_index: channels.last().copied().filter(|_| channels.len() > 1),
            monitor_channel_index: Some(2),
            monitor_gain_db: -12.0,
            clear_incompatible_golden: false,
            capture_highpass_20hz_enabled: true,
            capture_highpass_cutoff_hz: DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ,
        }
    }

    pub(crate) fn seed_eight_inputs(conn: &Connection) {
        conn.execute("UPDATE managed_audio_input_table SET descriptor_input_channels=8,calibration_json=?1 WHERE hardware_id=7", [untrusted_calibration(8)]).unwrap();
    }

    pub(crate) fn multi_edit(channels: Value, vibration: Value, primary: Value) -> Value {
        json!({"hardware_id":"7","expected_hardware_revision":"11","selected_channels":channels,
            "vibration_channel_indices":vibration,"vibration_view_channel_index":primary,
            "monitor_channel_index":null,"monitor_gain_db":0})
    }

    #[test]
    fn six_channel_roles_read_write_migrate_and_participate_in_revision() {
        let (root, mut conn) = fixture();
        seed_eight_inputs(&conn);
        conn.execute_batch(
            "UPDATE test_config_table SET input_hardware_device_id=7,selected_channels='[1,0]',
            vibration_view_channel_index=0 WHERE config_id=1;",
        )
        .unwrap();
        let legacy = inspect(&conn, 1, root.path()).unwrap();
        assert_eq!(
            serde_json::to_value(&legacy).unwrap()["current"]["vibration_channel_indices"],
            json!([0])
        );
        assert!(config_read::get_config(&conn, 1).unwrap()["config"]
            .get("vibration_channel_indices")
            .is_none());
        let payload = multi_edit(json!(SIX_CHANNELS), json!([2, 3]), json!(2));
        conn.execute_batch(
            "CREATE TRIGGER reject_channel BEFORE INSERT ON channel_config_table
            BEGIN SELECT RAISE(ABORT, 'test late failure'); END;",
        )
        .unwrap();
        assert!(update(
            &mut conn,
            1,
            &legacy.revision,
            serde_json::from_value(payload.clone()).unwrap()
        )
        .unwrap_err()
        .1
        .contains("test late failure"));
        assert_eq!(
            inspect(&conn, 1, root.path()).unwrap().revision,
            legacy.revision
        );
        conn.execute_batch("DROP TRIGGER reject_channel").unwrap();
        let mut before = legacy;
        for (payload, canonical) in [
            (payload, json!([3, 2])),
            (
                multi_edit(json!(SIX_CHANNELS), json!([0, 1, 2, 6, 3]), json!(2)),
                json!([3, 6, 2, 1, 0]),
            ),
        ] {
            assert!(
                update(
                    &mut conn,
                    1,
                    &before.revision,
                    serde_json::from_value(payload.clone()).unwrap()
                )
                .unwrap()
                .changed
            );
            let after = inspect(&conn, 1, root.path()).unwrap();
            let readback = serde_json::to_value(&after).unwrap();
            assert_eq!(
                readback["current"]["selected_channels"],
                json!(SIX_CHANNELS)
            );
            assert_eq!(readback["current"]["vibration_channel_indices"], canonical);
            assert_eq!(readback["current"]["vibration_view_channel_index"], 2);
            assert_eq!(
                config_read::get_config(&conn, 1).unwrap()["config"]["vibration_channel_indices"],
                canonical.to_string()
            );
            assert_eq!(
                update(
                    &mut conn,
                    1,
                    &before.revision,
                    serde_json::from_value(payload).unwrap()
                )
                .unwrap_err()
                .0,
                "STALE_CONFIG"
            );
            before = after;
        }
    }

    #[test]
    fn oversized_rows_allow_filter_only_changes_but_not_role_changes() {
        let (root, mut conn) = fixture();
        seed_eight_inputs(&conn);
        conn.execute_batch("ALTER TABLE test_config_table ADD vibration_channel_indices TEXT;
            UPDATE test_config_table SET input_hardware_device_id=7, selected_channels='[7,3,6,2,1,0,4]',
            vibration_channel_indices='[3,2]', vibration_view_channel_index=2 WHERE config_id=1;").unwrap();
        let status = inspect(&conn, 1, root.path()).unwrap();
        assert_eq!(status.current.selected_channels.len(), 7);
        assert!(status
            .warnings
            .iter()
            .any(|warning| warning.contains("超过 6")));
        let mut edit = multi_edit(json!([7, 3, 6, 2, 1, 0, 4]), json!([6, 2]), json!(2));
        edit["capture_highpass_20hz_enabled"] = json!(false);
        assert_eq!(
            update(
                &mut conn,
                1,
                &status.revision,
                serde_json::from_value(edit.clone()).unwrap()
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
        edit["vibration_channel_indices"] = json!([2, 3]);
        assert!(
            update(
                &mut conn,
                1,
                &status.revision,
                serde_json::from_value(edit).unwrap()
            )
            .unwrap()
            .changed
        );
        let saved = config_read::get_config(&conn, 1).unwrap();
        assert_eq!(saved["config"]["vibration_channel_indices"], "[3,2]");
        assert_eq!(saved["config"][CAPTURE_HIGHPASS_20HZ_COLUMN], 0);
    }

    #[test]
    fn rejects_invalid_multi_channel_edits_without_writes() {
        let (root, mut conn) = fixture();
        seed_eight_inputs(&conn);
        let before = inspect(&conn, 1, root.path()).unwrap();
        let changes = conn.total_changes();
        for (selected, vibration, primary) in invalid_channel_edits() {
            let payload = multi_edit(selected, vibration, primary);
            assert_eq!(
                update(
                    &mut conn,
                    1,
                    &before.revision,
                    serde_json::from_value(payload.clone()).unwrap()
                )
                .unwrap_err()
                .0,
                "INVALID_ARGUMENT",
                "{payload}"
            );
        }
        assert_eq!(conn.total_changes(), changes);
    }

    #[test]
    fn shrink_and_unbind_repair_v2_layout_atomically() {
        let (root, mut conn) = fixture();
        seed_eight_inputs(&conn);
        let layout = six_slot_layout(2);
        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=7,selected_channels=?1,
            vibration_view_channel_index=2,result_dashboard_layout=?2 WHERE config_id=1",
            params![json!(SIX_CHANNELS).to_string(), layout.to_string()],
        )
        .unwrap();
        let mut unbind = multi_edit(json!([]), json!([]), Value::Null);
        unbind["hardware_id"] = Value::Null;
        unbind["expected_hardware_revision"] = Value::Null;
        for (payload, count) in [
            (multi_edit(json!([7, 3, 6, 2]), json!([2, 3]), json!(2)), 4),
            (unbind, 0),
        ] {
            let before = config_read::get_config(&conn, 1).unwrap();
            let revision = inspect(&conn, 1, root.path()).unwrap().revision;
            conn.execute_batch("CREATE TRIGGER reject_layout AFTER UPDATE OF result_dashboard_layout ON test_config_table
                WHEN NEW.result_dashboard_layout != OLD.result_dashboard_layout
                BEGIN SELECT RAISE(FAIL, 'test layout failure'); END;").unwrap();
            assert!(update(
                &mut conn,
                1,
                &revision,
                serde_json::from_value(payload.clone()).unwrap()
            )
            .unwrap_err()
            .1
            .contains("test layout failure"));
            assert_eq!(config_read::get_config(&conn, 1).unwrap(), before);
            conn.execute_batch("DROP TRIGGER reject_layout").unwrap();
            let result = update(
                &mut conn,
                1,
                &revision,
                serde_json::from_value(payload).unwrap(),
            )
            .unwrap();
            assert!(result
                .warnings
                .iter()
                .any(|warning| warning.contains("图表引用了已取消")));
            let raw = config_read::get_config(&conn, 1).unwrap();
            assert_repaired(
                &serde_json::from_str(raw["config"]["result_dashboard_layout"].as_str().unwrap())
                    .unwrap(),
                2,
                count,
            );
            if count == 0 {
                assert_eq!(raw["config"]["vibration_channel_indices"], "[]");
                assert!(raw["config"]["vibration_view_channel_index"].is_null());
                assert!(raw["config"]["input_hardware_device_id"].is_null());
                assert_eq!(raw["config"]["selected_channels"], "[]");
                let status = inspect(&conn, 1, root.path()).unwrap();
                assert!(status.current.selected_channels.is_empty());
                assert!(status.current.vibration_channel_indices.is_empty());
                assert!(status.current.vibration_view_channel_index.is_none());
                assert!(status.warnings.is_empty(), "{:?}", status.warnings);
                assert_unbound_layout(&root.path().join("settings.db"), 2);
            }
        }
    }

    #[test]
    fn unbound_import_keeps_explicitly_empty_selection_with_dormant_rows() {
        let (root, conn) = fixture();
        // An unbound portable import retains the original device name and channel rows.
        conn.execute_batch("UPDATE test_config_table SET selected_channels='[]' WHERE config_id=1")
            .unwrap();
        let read = || inspect(&conn, 1, root.path()).unwrap();
        let empty = read();
        assert!(empty.current.hardware_id.is_none());
        assert_eq!(
            empty.current.input_device_name.as_deref(),
            Some("old cached name")
        );
        assert!(empty.current.selected_channels.is_empty());
        conn.execute_batch(
            "UPDATE test_config_table SET selected_channels=CAST('[]' AS BLOB) WHERE config_id=1",
        )
        .unwrap();
        assert!(read().current.selected_channels.is_empty());

        conn.execute_batch("UPDATE test_config_table SET selected_channels='bad json' WHERE config_id=1")
            .unwrap();
        let corrupt = read();
        assert!(corrupt.current.selected_channels.is_empty());
        assert!(corrupt.warnings.iter().any(|warning| warning.contains("录音通道格式无效")));

        conn.execute_batch("ALTER TABLE test_config_table DROP COLUMN selected_channels")
            .unwrap();
        assert_eq!(read().current.selected_channels, [0]);
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN selected_channels TEXT")
            .unwrap();
        assert_eq!(read().current.selected_channels, [0]);
    }

    #[test]
    fn inspect_ignores_unsupported_and_oversized_workbench_files_without_creating_lock() {
        let (root, conn) = fixture();
        let path = root.path().join("develop_channel_workbench.json");
        for (version, name) in [(2, "alias".to_owned()), (1, "x".repeat(256 * 1024))] {
            let doc = json!({"version":version,"known_hardware_ids":["7"],"rows":[
                {"hardware_id":"7","physical_channel":1,"name":name}
            ]});
            std::fs::write(&path, doc.to_string()).unwrap();
            let status = inspect(&conn, 1, root.path()).unwrap();
            assert!(status.devices[0].channels[0].workbench_label.is_none(), "version {version}");
            assert!(!root.path().join(".develop_sidecars.lock").exists());
        }
    }

    #[test]
    fn inspect_reads_workbench_labels_without_a_sidecar_lock() {
        let (root, conn) = fixture();
        seed_eight_inputs(&conn);
        let workbench = root.path().join("develop_channel_workbench.json");
        let lock = root.path().join(".develop_sidecars.lock");
        let read = || serde_json::to_value(inspect(&conn, 1, root.path()).unwrap()).unwrap();
        let missing = read();
        std::fs::create_dir(&workbench).unwrap();
        assert_eq!(read(), missing);
        std::fs::remove_dir(&workbench).unwrap();
        std::fs::write(&workbench, "broken json").unwrap();
        assert_eq!(read(), missing);
        assert!(!lock.exists());
        std::fs::write(
            &workbench,
            json!({"version":1,"known_hardware_ids":["7"],"rows":[
                {"hardware_id":"8","physical_channel":7,"name":"other device"},
                {"hardware_id":"7","physical_channel":7,"name":"   "},
                {"hardware_id":"7","physical_channel":7,"name":" 输入 5 "},
                {"hardware_id":"7","physical_channel":7,"name":"later duplicate"},
                {"hardware_id":7,"physical_channel":8,"name":"输入 6"}
            ]})
            .to_string(),
        )
        .unwrap();
        // A directory at the lock path prevents opening it as a lock file.
        std::fs::create_dir(&lock).unwrap();
        let labeled = read();
        let channels = &labeled["devices"][0]["channels"];
        assert!(channels[4].get("workbench_label").is_none());
        assert!(channels[5].get("workbench_label").is_none());
        assert_eq!(channels[6]["workbench_label"], "输入 5");
        assert_eq!(channels[7]["workbench_label"], "输入 6");
        assert_eq!(labeled["revision"], missing["revision"]);
    }

    #[test]
    fn highpass_only_preserves_stale_input_and_goldens_without_a_timestamp_column() {
        let (root, mut conn) = fixture();
        conn.execute_batch("ALTER TABLE test_config_table DROP COLUMN updated_time")
            .unwrap();
        conn.execute("UPDATE managed_audio_input_table SET descriptor_input_channels=4,calibration_json=?1 WHERE hardware_id=7", [untrusted_calibration(4)]).unwrap();
        let before = inspect(&conn, 1, root.path()).unwrap();
        update(&mut conn, 1, &before.revision, edit(("7", "11"), &[0, 3])).unwrap();
        let layout = dashboard_layout::default_develop_layout().to_string();
        conn.execute(
            "UPDATE test_config_table SET result_dashboard_layout=?1 WHERE config_id=1",
            [layout],
        )
        .unwrap();
        conn.execute(
            "UPDATE managed_audio_input_table SET hardware_revision=12,descriptor_input_channels=2,
            descriptor_sample_rate_hz=96000,calibration_json=?1 WHERE hardware_id=7",
            [untrusted_calibration(2)],
        )
        .unwrap();
        let key = jingchen_backend::legacy_config::CAPTURE_HIGHPASS_20HZ_COLUMN;
        let before = inspect(&conn, 1, root.path()).unwrap();
        assert_eq!(serde_json::to_value(&before).unwrap()["current"][key], true);
        assert_eq!(before.devices[0].incompatible_golden_channels, [0]);
        let mut expected = config_read::get_config(&conn, 1).unwrap();
        assert!(!expected["config"].as_object().unwrap().contains_key(key));
        assert!(expected["config"].get("updated_time").is_none());

        for enabled in [false, true] {
            let status = inspect(&conn, 1, root.path()).unwrap();
            let toggle = InputEdit {
                capture_highpass_20hz_enabled: enabled,
                ..edit(("7", "12"), &[0, 3])
            };
            assert!(
                update(&mut conn, 1, &status.revision, toggle)
                    .unwrap()
                    .changed
            );
            let after = serde_json::to_value(inspect(&conn, 1, root.path()).unwrap()).unwrap();
            assert_eq!(after["current"][key], enabled);
            expected["config"][key] = json!(i64::from(enabled));
            assert_eq!(config_read::get_config(&conn, 1).unwrap(), expected);
        }
        assert_eq!(config_read::get_config(&conn, 2).unwrap()["config"][key], 1);
        let rev = inspect(&conn, 1, root.path()).unwrap().revision;
        let invalid = InputEdit {
            monitor_gain_db: 0.0,
            ..edit(("7", "12"), &[0, 3])
        };
        assert_eq!(
            update(&mut conn, 1, &rev, invalid).unwrap_err().0,
            "INVALID_ARGUMENT"
        );
        let real = |clear_incompatible_golden| InputEdit {
            monitor_channel_index: Some(1),
            capture_highpass_20hz_enabled: false,
            clear_incompatible_golden,
            ..edit(("7", "12"), &[0])
        };
        assert_eq!(
            update(&mut conn, 1, &rev, real(false)).unwrap_err().0,
            "GOLDEN_REBIND_REQUIRED"
        );
        assert!(update(&mut conn, 1, &rev, real(true)).unwrap().changed);
        let saved = config_read::get_config(&conn, 1).unwrap();
        assert_eq!(saved["config"]["input_device_samplerate"], 96_000.0);
        assert_eq!(saved["config"][key], 0);
        assert!(saved["channels"][0]["golden_sample_path"].is_null());
    }

    #[test]
    fn writes_managed_descriptor_in_order_and_preserves_existing_and_dormant_channel_rows() {
        let (root, mut conn) = fixture();
        let before = inspect(&conn, 1, root.path()).unwrap();
        assert_eq!(
            before.current.input_device_name.as_deref(),
            Some("old cached name")
        );
        assert_eq!(before.devices[0].hardware_id, "7");
        assert_eq!(before.devices[0].hardware_revision, "11");
        assert!(!before.devices[0].bound);
        assert!(before.devices[0]
            .channels
            .iter()
            .all(|channel| !channel.calibration_valid));
        let result = update(&mut conn, 1, &before.revision, edit(("7", "11"), &[1, 0])).unwrap();
        assert!(result.changed);
        assert_eq!(result.warnings.len(), 2);
        let after = inspect(&conn, 1, root.path()).unwrap();
        assert_eq!(after.current.selected_channels, [1, 0]);
        assert_eq!(after.current.hardware_id.as_deref(), Some("7"));
        assert_eq!(
            after.current.input_device_name.as_deref(),
            Some("managed A")
        );
        assert_eq!(
            after.current.input_device_hostapi.as_deref(),
            Some("Windows WASAPI")
        );
        assert_eq!(after.current.input_device_samplerate, Some(48_000.0));
        assert_eq!(after.current.monitor_channel_index, Some(2));
        assert_eq!(after.current.vibration_view_channel_index, Some(0));
        let row: (i64, i64, String) = conn.query_row(
            "SELECT channel_config_id,fft_nfft,golden_sample_path FROM channel_config_table WHERE config_id=1 AND channel_index=0",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(row, (91, 8192, "test-only-golden.wav".into()));
        let defaults: (i64, i64, String, String) = conn.query_row(
            "SELECT stft_nfft,fft_nfft,fft_band_limits,fft_golden_mode FROM channel_config_table WHERE config_id=1 AND channel_index=1",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(defaults, (1024, 4096, "[]".into(), "off".into()));
        assert!(
            !update(&mut conn, 1, &after.revision, edit(("7", "11"), &[1, 0]))
                .unwrap()
                .changed
        );

        let second = inspect(&conn, 2, root.path()).unwrap();
        assert!(
            update(&mut conn, 2, &second.revision, edit(("7", "11"), &[2]))
                .unwrap()
                .changed
        );
        assert_eq!(
            inspect(&conn, 2, root.path())
                .unwrap()
                .current
                .selected_channels,
            [2]
        );
        let after = inspect(&conn, 1, root.path()).unwrap();
        let unbound: InputEdit = serde_json::from_value(json!({
            "hardware_id":null,"expected_hardware_revision":null,"selected_channels":[],
            "vibration_view_channel_index":null,"monitor_channel_index":null,"monitor_gain_db":0
        }))
        .unwrap();
        assert!(
            update(&mut conn, 1, &after.revision, unbound)
                .unwrap()
                .changed
        );
        assert!(inspect(&conn, 1, root.path())
            .unwrap()
            .current
            .selected_channels
            .is_empty());
        let persisted: (String, i64, String) = conn.query_row(
            "SELECT c.selected_channels,r.fft_nfft,r.golden_sample_path FROM test_config_table c
             JOIN channel_config_table r ON r.config_id=c.config_id WHERE c.config_id=1 AND r.channel_index=0",
            [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).unwrap();
        assert_eq!(
            persisted,
            ("[]".into(), 8192, "test-only-golden.wav".into())
        );
    }

    #[test]
    fn stale_generation_or_hardware_revision_cannot_apply_an_edit() {
        let (root, mut conn) = fixture();
        let before = inspect(&conn, 1, root.path()).unwrap();
        let tx = conn.transaction().unwrap();
        record_deletion(&tx, 1).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            update(&mut conn, 1, &before.revision, edit(("7", "11"), &[0]))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let current = inspect(&conn, 1, root.path()).unwrap();
        assert!(current.config_generation.is_some());
        conn.execute(
            "UPDATE managed_audio_input_table SET hardware_revision=12 WHERE hardware_id=7",
            [],
        )
        .unwrap();
        assert_eq!(
            update(&mut conn, 1, &current.revision, edit(("7", "11"), &[0]))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let refreshed = inspect(&conn, 1, root.path()).unwrap();
        assert_eq!(
            update(&mut conn, 1, &refreshed.revision, edit(("7", "11"), &[0]))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        assert!(inspect(&conn, 1, root.path())
            .unwrap()
            .current
            .hardware_id
            .is_none());
    }

    #[test]
    fn incompatible_goldens_require_confirmation_and_rollback_with_the_channel_edit() {
        let (root, mut conn) = fixture();
        let before = inspect(&conn, 1, root.path()).unwrap();
        assert_eq!(before.devices[1].incompatible_golden_channels, [0]);
        assert_eq!(
            update(&mut conn, 1, &before.revision, edit(("8", "13"), &[0, 1]))
                .unwrap_err()
                .0,
            "GOLDEN_REBIND_REQUIRED"
        );
        let mut confirmed = edit(("8", "13"), &[0, 1]);
        confirmed.clear_incompatible_golden = true;
        conn.execute_batch("CREATE TRIGGER reject_golden BEFORE UPDATE OF golden_sample_path ON channel_config_table
            BEGIN SELECT RAISE(ABORT, 'test fault'); END;").unwrap();
        assert!(update(&mut conn, 1, &before.revision, confirmed).is_err());
        assert_eq!(
            inspect(&conn, 1, root.path()).unwrap().revision,
            before.revision
        );
        conn.execute_batch("DROP TRIGGER reject_golden").unwrap();
        let mut confirmed = edit(("8", "13"), &[0, 1]);
        confirmed.clear_incompatible_golden = true;
        update(&mut conn, 1, &before.revision, confirmed).unwrap();
        let row: (Option<String>, i64, String, i64) = conn
            .query_row(
                "SELECT golden_sample_path,fft_show_golden_overlay,fft_golden_mode,fft_nfft
             FROM channel_config_table WHERE config_id=?1 AND channel_index=?2",
                params![1, 0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(row, (None, 0, "delta".into(), 8192));
    }
}
