//! Per-physical-channel acoustic settings in the legacy configuration.
//! The caller admits reads and commits with the sidecar resource arbiter.

use std::collections::{BTreeMap, BTreeSet};

use jingchen_backend::config_channel_write;
use jingchen_backend::config_id_history::ConfigIdHistory;
use jingchen_backend::config_read::{
    get_capture_config_in_transaction, get_import_dependencies_in_transaction,
};
use jingchen_backend::legacy_channel::{
    derive_stft_win_hop, float_value, normalize_channel, resolve_stft_win_hop,
    steady_segment_config_from_row, MIN_STFT_HOP, VALID_STFT_WIN_LENGTHS,
};
use jingchen_backend::legacy_config::{normalize_config, VIBRATION_CHANNEL_INDICES_COLUMN};
use jingchen_backend::limit_judgment::{self, LimitError};
use jingchen_backend::loudness_units::LoudnessUnit;
use jingchen_backend::steady_segment::{self, CONFIG_COLUMN, CONFIG_KEY};
use rusqlite::{types::Value as SqlValue, Connection, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::database;
use crate::develop_managed_inputs::{self, StoredEndpointDescriptor};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

// Stay below Electron's response line limit even when a legacy database has
// many physical inputs and can fit its smaller raw snapshot in SQLite.
const MAX_STATUS_BYTES: usize = 12 * 1024 * 1024;

const STFT_GEOMETRY_FIELDS: [&str; 4] =
    ["stft_win_length", "stft_hop", "stft_nfft", "stft_overlap"];

const LEGACY_SCORE_FIELDS: &[&str] = &[
    "stft_score_enabled",
    "stft_score_summary_mode",
    "stft_score_percentile",
    "stft_score_loudness_reference_sone",
    "stft_score_modulation_reference",
    "stft_score_harmonic_ratio_reference",
    "stft_score_frequency_instability_reference",
    "stft_score_harmonic_start_order",
    "stft_score_harmonic_end_order",
];

const FIELDS: &[&str] = &[
    "spl_weighting",
    "spl_time_constant",
    "spl_lower_enabled",
    "spl_lower_limit",
    "spl_upper_enabled",
    "spl_upper_limit",
    "spl_average_lower_enabled",
    "spl_average_lower_limit",
    "spl_average_upper_enabled",
    "spl_average_upper_limit",
    "loudness_unit",
    "loudness_lower_enabled",
    "loudness_lower_limit",
    "loudness_upper_enabled",
    "loudness_upper_limit",
    "loudness_average_lower_enabled",
    "loudness_average_lower_limit",
    "loudness_average_upper_enabled",
    "loudness_average_upper_limit",
    "stft_nfft",
    "stft_overlap",
    "stft_win_length",
    "stft_hop",
    "stft_color_scale_enabled",
    "stft_color_scale_min_db",
    "stft_color_scale_max_db",
    "fft_nfft",
    "fft_weighting",
    "fft_x_axis_scale",
    "fft_band_limits",
    "oct_weighting",
    "oct_band_limits",
    CONFIG_KEY,
];

#[derive(Debug, Serialize)]
pub(crate) struct MetricsStatus {
    config_id: String,
    selected_channels: Vec<u16>,
    managed_input: Option<ManagedInputDescription>,
    channels: Vec<ChannelMetrics>,
}

#[derive(Debug, Serialize)]
struct ManagedInputDescription {
    hardware_id: String,
    alias: String,
    hardware_revision: String,
    descriptor: StoredEndpointDescriptor,
}

#[derive(Debug, Serialize)]
struct ChannelMetrics {
    channel_index: u16,
    recording: bool,
    revision: String,
    settings: Map<String, Value>,
    stft_params_materialized: bool,
    fft_golden_mode: &'static str,
    oct_golden_mode: &'static str,
    has_golden_sample: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct MetricsUpdate {
    config_id: String,
    changed: bool,
    channel: ChannelMetrics,
}

#[derive(Debug)]
pub(crate) struct MetricsPatch(Map<String, Value>);

pub(crate) struct Snapshot {
    config: Value,
    config_generation: Option<String>,
    hardware: Value,
    rows: BTreeMap<u16, Value>,
    managed_input: Option<ManagedInputDescription>,
    hardware_channels: u16,
    recording_channels: Vec<u16>,
    explicit_selection: bool,
    revision: Sha256,
}

pub(crate) fn load_snapshot(conn: &Connection, config_id: i64) -> Result<Snapshot> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let snapshot = Snapshot::read(&tx, config_id)?;
    tx.commit().map_err(db_error)?;
    Ok(snapshot)
}

pub(crate) fn project_status(
    snapshot: Snapshot,
    config_id: i64,
    check_available: impl Fn() -> Result<()>,
) -> Result<MetricsStatus> {
    check_available()?;
    let indices: BTreeSet<_> = (0..snapshot.hardware_channels)
        .chain(snapshot.rows.keys().copied())
        .chain(snapshot.recording_channels.iter().copied())
        .collect();
    let mut remaining = MAX_STATUS_BYTES;
    let mut channels = Vec::new();
    for index in indices {
        check_available()?;
        let channel = snapshot.channel(index)?;
        let length = serde_json::to_vec(&channel).map_err(db_error)?.len();
        remaining = remaining
            .checked_sub(length + 1)
            .ok_or(("CATALOG_TOO_LARGE", "通道判定配置过大，无法一次读取".into()))?;
        channels.push(channel);
    }
    Ok(MetricsStatus {
        config_id: config_id.to_string(),
        selected_channels: snapshot.recording_channels,
        managed_input: snapshot.managed_input,
        channels,
    })
}

#[cfg(test)]
fn inspect(conn: &Connection, config_id: i64) -> Result<MetricsStatus> {
    project_status(load_snapshot(conn, config_id)?, config_id, || Ok(()))
}

/// Parse changed values and check curve topology before taking a storage lease.
pub(crate) fn prepare_patch(settings: Value) -> Result<MetricsPatch> {
    let Value::Object(mut settings) = settings else {
        return Err(invalid("声学判定参数格式无效"));
    };
    settings.retain(|name, _| !LEGACY_SCORE_FIELDS.contains(&name.as_str()));
    for (name, value) in &settings {
        if !FIELDS.contains(&name.as_str()) {
            return Err(invalid(format!("无法编辑通道字段 {name}")));
        }
        match name.as_str() {
            "spl_weighting" | "fft_weighting" | "oct_weighting"
                if !matches!(value.as_str(), Some("A" | "C" | "Z")) =>
            {
                return Err(invalid("计权方式须为 A、C 或 Z"));
            }
            "spl_time_constant" if !number(value).is_some_and(|number| number > 0.0) => {
                return Err(invalid("SPL 时间常数须为大于零的有限数值"));
            }
            "fft_nfft" | "stft_nfft"
                if !matches!(value.as_u64(), Some(256 | 512 | 1024 | 2048 | 4096 | 8192)) =>
            {
                return Err(invalid("FFT 点数须为 256、512、1024、2048、4096 或 8192"));
            }
            "stft_win_length"
                if !value.as_u64().is_some_and(|length| {
                    VALID_STFT_WIN_LENGTHS
                        .iter()
                        .any(|&valid| valid as u64 == length)
                }) =>
            {
                return Err(invalid("STFT 窗长须为 256、512、1024、2048 或 4096"));
            }
            "stft_hop"
                if !value
                    .as_u64()
                    .is_some_and(|hop| (MIN_STFT_HOP as u64..=4096).contains(&hop)) =>
            {
                return Err(invalid("STFT 步长须为 64 至 4096 的整数"));
            }
            "stft_overlap"
                if !number(value).is_some_and(|overlap| (0.0..1.0).contains(&overlap)) =>
            {
                return Err(invalid("STFT 重叠率须大于等于 0 且小于 1"));
            }
            "stft_color_scale_min_db" | "stft_color_scale_max_db" if number(value).is_none() => {
                return Err(invalid("STFT 色阶限值须为有限数值"));
            }
            "fft_x_axis_scale" if !matches!(value.as_str(), Some("linear" | "log")) => {
                return Err(invalid("FFT 横轴须为线性或对数"));
            }
            "loudness_unit" if value.as_str().and_then(LoudnessUnit::parse).is_none() => {
                return Err(invalid("响度单位须为 sone 或 phon"));
            }
            CONFIG_KEY => steady_segment::validate_config_shape(value).map_err(invalid)?,
            "fft_band_limits" | "oct_band_limits" => {
                validate_curves(
                    value,
                    if name == "fft_band_limits" {
                        "FFT"
                    } else {
                        "倍频程"
                    },
                )?;
            }
            "stft_color_scale_enabled" if !value.is_boolean() => {
                return Err(invalid("STFT 启用状态须为布尔值"));
            }
            name if name.ends_with("_enabled") && !value.is_boolean() => {
                return Err(invalid("限值的启用状态无效"));
            }
            name if name.starts_with("loudness_")
                && name.ends_with("_limit")
                && !number(value).is_some_and(|value| value >= 0.0) =>
            {
                return Err(invalid("响度限值须为非负有限数值"));
            }
            name if name.ends_with("_limit") && number(value).is_none() => {
                return Err(invalid("声压上下限须为有限数值"));
            }
            _ => {}
        }
    }
    Ok(MetricsPatch(settings))
}

pub(crate) fn update(
    conn: &mut Connection,
    config_id: i64,
    channel_index: u16,
    expected_revision: &str,
    patch: MetricsPatch,
) -> Result<MetricsUpdate> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let snapshot = Snapshot::read(&tx, config_id).map_err(|error| {
        if error.0 == "NOT_FOUND" {
            stale()
        } else {
            error
        }
    })?;
    if !snapshot.contains_channel(channel_index) {
        return Err(stale());
    }
    let before = snapshot.channel(channel_index)?;
    if before.revision != expected_revision {
        return Err(stale());
    }
    validate_scalar_limits(&before.settings, &patch.0)?;
    validate_stft_color_scale(&before.settings, &patch.0)?;
    let steady = merged_steady_config(&before.settings, &patch.0)?;
    let row = snapshot.rows.get(&channel_index);
    let mut columns = config_channel_write::columns(&tx)?;
    let stft = merged_stft_geometry(&before.settings, &patch.0, &columns)?;
    let mut changed = Vec::new();
    for (name, value) in &patch.0 {
        if name != CONFIG_KEY
            && !STFT_GEOMETRY_FIELDS.contains(&name.as_str())
            && !same_setting(&before.settings[name], value)
        {
            changed.push((name.as_str(), config_channel_write::sql_value(value)?));
        }
    }
    for (name, value) in &stft {
        let new_field = matches!(*name, "stft_win_length" | "stft_hop");
        if !same_setting(&before.settings[*name], value)
            || (new_field && row.and_then(|row| row.get(name)) != Some(value))
        {
            changed.push((*name, config_channel_write::sql_value(value)?));
        }
    }
    let write_steady = steady.as_ref().filter(|value| {
        **value != before.settings[CONFIG_KEY]
            || row
                .and_then(|row| row.get(CONFIG_COLUMN))
                .is_none_or(Value::is_null)
    });
    if let Some(value) = write_steady {
        changed.push((CONFIG_COLUMN, config_channel_write::sql_value(value)?));
    }
    if columns.contains("stft_score_enabled")
        && (row.is_some_and(|row| stored_integer(&row["stft_score_enabled"]) != Some(0))
            || (row.is_none() && !changed.is_empty()))
    {
        changed.push(("stft_score_enabled", SqlValue::Integer(0)));
    }
    if changed.is_empty() {
        tx.commit().map_err(db_error)?;
        return Ok(MetricsUpdate {
            config_id: config_id.to_string(),
            changed: false,
            channel: before,
        });
    }

    if row.is_none() && !snapshot.explicit_selection {
        // The legacy reader infers recording inputs from ALL existing channel
        // rows when selected_channels is empty. Inserting dormant metrics in
        // that format would also change the next recording plan.
        return Err((
            "INPUT_SELECTION_REQUIRED",
            "旧配置按保存过的通道推断录音输入。请先在录音输入中明确保存要录制的通道。".into(),
        ));
    }
    let row_id = row
        .map(|row| {
            stored_integer(&row["channel_config_id"])
                .filter(|id| *id > 0)
                .ok_or(("INVALID_SCHEMA", "通道配置 ID 无效".into()))
        })
        .transpose()?;
    let mut schema_added = Vec::new();
    for (name, sql_type) in [
        (CONFIG_COLUMN, "TEXT"),
        ("stft_win_length", "INTEGER"),
        ("stft_hop", "INTEGER"),
    ] {
        if changed.iter().any(|(field, _)| *field == name) && columns.insert(name.into()) {
            tx.execute_batch(&format!(
                "ALTER TABLE main.channel_config_table ADD COLUMN {name} {sql_type}"
            ))
            .map_err(db_error)?;
            schema_added.push(name);
        }
    }
    config_channel_write::write_fields(&tx, config_id, channel_index, row_id, &columns, &changed)?;

    let after = Snapshot::read(&tx, config_id)?;
    if snapshot.config != after.config
        || snapshot.config_generation != after.config_generation
        || snapshot.hardware != after.hardware
        || snapshot.recording_channels != after.recording_channels
        || after.rows.len() != snapshot.rows.len() + usize::from(row.is_none())
        || !after.rows.contains_key(&channel_index)
        || snapshot.rows.iter().any(|(index, row)| {
            let edits = if *index == channel_index {
                changed.as_slice()
            } else {
                &[]
            };
            !matches_unedited_fields(row, after.rows.get(index), edits, &schema_added)
        })
    {
        return Err(side_effect());
    }
    let channel = after.channel(channel_index)?;
    if changed
        .iter()
        .filter(|(name, _)| {
            *name != CONFIG_COLUMN
                && *name != "stft_score_enabled"
                && !STFT_GEOMETRY_FIELDS.contains(name)
        })
        .any(|(name, _)| !same_setting(&channel.settings[*name], &patch.0[*name]))
        || (changed
            .iter()
            .any(|(name, _)| *name == "stft_score_enabled")
            && stored_integer(&after.rows[&channel_index]["stft_score_enabled"]) != Some(0))
        || steady.is_some_and(|value| channel.settings[CONFIG_KEY] != value)
        || (!stft.is_empty() && !channel.stft_params_materialized)
        || stft
            .iter()
            .any(|(name, value)| !same_setting(&channel.settings[*name], value))
    {
        return Err(side_effect());
    }
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("通道判定配置提交结果待核对（{error}）"),
        )
    })?;
    Ok(MetricsUpdate {
        config_id: config_id.to_string(),
        changed: true,
        channel,
    })
}

fn matches_unedited_fields(
    before: &Value,
    after: Option<&Value>,
    changed: &[(&str, SqlValue)],
    schema_added: &[&str],
) -> bool {
    let Some(after) = after.and_then(Value::as_object) else {
        return false;
    };
    let before = before.as_object().expect("stored channel row");
    let was_edited = |key: &str| changed.iter().any(|(field, _)| *field == key);
    after.len() == before.len() + schema_added.len()
        && schema_added.iter().all(|&name| {
            !before.contains_key(name)
                && after
                    .get(name)
                    .is_some_and(|value| was_edited(name) || value.is_null())
        })
        && before
            .iter()
            .all(|(key, value)| was_edited(key.as_str()) || after.get(key) == Some(value))
}

fn merged_stft_geometry(
    current: &Map<String, Value>,
    patch: &Map<String, Value>,
    columns: &BTreeSet<String>,
) -> Result<Vec<(&'static str, Value)>> {
    let [win_key, hop_key, nfft_key, overlap_key] = STFT_GEOMETRY_FIELDS;
    let effective = |key: &str| patch.get(key).unwrap_or(&current[key]);
    let (size, hop) = if patch.contains_key(win_key) || patch.contains_key(hop_key) {
        let size = effective(win_key).as_u64().expect("validated STFT window") as usize;
        let hop = effective(hop_key).as_u64().expect("validated STFT hop") as usize;
        if !(MIN_STFT_HOP..=size).contains(&hop) {
            return Err(invalid("STFT 步长不能超过窗长且须至少为 64"));
        }
        (size, hop)
    } else if patch.contains_key(nfft_key) || patch.contains_key(overlap_key) {
        derive_stft_win_hop(effective(nfft_key).as_u64(), number(effective(overlap_key)))
    } else {
        return Ok(Vec::new());
    };
    let mut fields = vec![(win_key, json!(size)), (hop_key, json!(hop))];
    fields.extend(
        [
            (nfft_key, json!(size)),
            (overlap_key, json!(1.0 - hop as f64 / size as f64)),
        ]
        .into_iter()
        .filter(|(name, _)| columns.contains(*name)),
    );
    Ok(fields)
}

fn merged_steady_config(
    current: &Map<String, Value>,
    patch: &Map<String, Value>,
) -> Result<Option<Value>> {
    let edit = patch.get(CONFIG_KEY);
    if edit.is_none() && !patch.contains_key("loudness_unit") {
        return Ok(None);
    }
    let unit = steady_segment::channel_loudness_unit(
        patch
            .get("loudness_unit")
            .or_else(|| current.get("loudness_unit")),
    )
    .map_err(invalid)?;
    let before = &current[CONFIG_KEY];
    let Some(edit) = edit else {
        // Unit-only edits must not overwrite a corrupt cell or erase stored fields.
        steady_segment::parse_and_validate_config(before, unit).map_err(invalid)?;
        return Ok(Some(before.clone()));
    };
    // A repair explicitly replaces a corrupt object; a valid object is patched
    // field by field (including the two independent sets of bounds).
    let mut merged = before.as_object().cloned().unwrap_or_default();
    for (key, value) in edit.as_object().expect("validated steady patch") {
        if let Some((saved, edited)) = merged
            .get_mut(key)
            .and_then(Value::as_object_mut)
            .zip(value.as_object())
        {
            saved.extend(edited.clone());
        } else {
            merged.insert(key.clone(), value.clone());
        }
    }
    let validated =
        steady_segment::parse_and_validate_config(&Value::Object(merged), unit).map_err(invalid)?;
    serde_json::to_value(validated).map(Some).map_err(db_error)
}

impl Snapshot {
    fn read(tx: &Transaction<'_>, config_id: i64) -> Result<Self> {
        let mut raw = get_capture_config_in_transaction(tx, config_id).map_err(|error| {
            if error == "配置不存在或已被删除" {
                ("NOT_FOUND", error)
            } else {
                db_error(error)
            }
        })?;
        let config = raw["config"].take();
        let config_generation = ConfigIdHistory::read(tx)
            .and_then(|history| history.generation(config_id))
            .map_err(db_error)?;
        let Value::Array(channels) = raw["channels"].take() else {
            return Err(("INVALID_SCHEMA", "通道配置列表无效".into()));
        };
        let mut rows = BTreeMap::new();
        for row in channels {
            let index = stored_integer(&row["channel_index"])
                .and_then(|value| u16::try_from(value).ok())
                .ok_or(("INVALID_SCHEMA", "通道配置索引无效".into()))?;
            if rows.insert(index, row).is_some() {
                return Err(("INVALID_SCHEMA", "旧库存在重复的物理通道配置".into()));
            }
        }

        let hardware_id = stored_integer(&config["input_hardware_device_id"]).filter(|id| *id > 0);
        let (hardware, hardware_channels, managed_input) = read_input(tx, hardware_id)?;
        let (recording_channels, explicit_selection) = recording_channels(&config, &rows);
        // Other configuration editors may change workorder or display fields
        // independently. Only bind acoustic edits to their input and geometry.
        let config_context = [
            &config["config_id"],
            &config["created_time"],
            &config["input_hardware_device_id"],
            &config["input_device_name"],
            &config["input_device_hostapi"],
            &config["input_device_samplerate"],
            &config["vibration_view_channel_index"],
            &config["record_duration"],
            &config["analysis_duration"],
            &config["analysis_window_offset_ms"],
        ];
        let mut revision = Sha256::new();
        revision.update(b"jingchen-channel-metrics-v2\0");
        revision.update(
            serde_json::to_vec(&(
                &config_context,
                &config_generation,
                &hardware,
                &recording_channels,
                explicit_selection,
            ))
            .map_err(db_error)?,
        );
        if let Some(vibration) = config.get(VIBRATION_CHANNEL_INDICES_COLUMN) {
            revision.update(serde_json::to_vec(vibration).map_err(db_error)?);
        }
        Ok(Self {
            config,
            config_generation,
            hardware,
            rows,
            managed_input,
            hardware_channels,
            recording_channels,
            explicit_selection,
            revision,
        })
    }

    fn contains_channel(&self, index: u16) -> bool {
        index < self.hardware_channels
            || self.rows.contains_key(&index)
            || self.recording_channels.contains(&index)
    }

    fn channel(&self, channel_index: u16) -> Result<ChannelMetrics> {
        let row = self.rows.get(&channel_index);
        let mut revision = self.revision.clone();
        revision.update(channel_index.to_le_bytes());
        revision.update(serde_json::to_vec(&row).map_err(db_error)?);
        let settings = metric_projection(row);
        let row = row.unwrap_or(&Value::Null);
        Ok(ChannelMetrics {
            channel_index,
            recording: self.recording_channels.contains(&channel_index),
            revision: format!("{:x}", revision.finalize()),
            stft_params_materialized: ["stft_win_length", "stft_hop"]
                .iter()
                .all(|&name| row.get(name) == settings.get(name)),
            settings,
            fft_golden_mode: golden_mode(&row["fft_golden_mode"]),
            oct_golden_mode: golden_mode(&row["oct_golden_mode"]),
            has_golden_sample: row["golden_sample_path"]
                .as_str()
                .is_some_and(|path| !path.trim().is_empty()),
        })
    }
}

fn read_input(
    tx: &Transaction<'_>,
    hardware_id: Option<i64>,
) -> Result<(Value, u16, Option<ManagedInputDescription>)> {
    if database::uses_managed_audio_input(tx).map_err(db_error)? {
        let asset = hardware_id
            .map(|id| develop_managed_inputs::read_by_hardware_id(tx, id))
            .transpose()?
            .flatten();
        let witness = json!({"managed": asset.as_ref().map(|asset| (
            asset.hardware_revision,
            &asset.stable_backend_uid,
            &asset.descriptor,
        ))});
        let count = asset
            .as_ref()
            .map_or(0, |asset| asset.descriptor.input_channels);
        let description = asset.map(|asset| ManagedInputDescription {
            hardware_id: asset.hardware_id.to_string(),
            alias: asset.alias,
            hardware_revision: asset.hardware_revision.to_string(),
            descriptor: asset.descriptor,
        });
        return Ok((witness, count, description));
    }
    let (hardware, _) =
        get_import_dependencies_in_transaction(tx, hardware_id, None).map_err(db_error)?;
    let count = hardware
        .as_ref()
        .and_then(|row| stored_integer(&row["channel_count"]))
        .and_then(|count| u16::try_from(count).ok())
        .unwrap_or(0);
    Ok((json!({"legacy": hardware}), count, None))
}

fn recording_channels(config: &Value, rows: &BTreeMap<u16, Value>) -> (Vec<u16>, bool) {
    // Parse the saved list with the same legacy JSON defaults as capture,
    // isolating it from malformed unrelated configuration fields.
    let projection = json!({
        "config": {"selected_channels": config["selected_channels"]},
        "channels": [],
    });
    let Ok(normalized) = normalize_config(&projection, Some(0)) else {
        return (Vec::new(), false);
    };
    let selected = normalized["selected_channels"]
        .as_array()
        .expect("validated recording list");
    if selected.is_empty() {
        return (rows.keys().copied().collect(), false);
    }
    let mut seen = BTreeSet::new();
    let indices: Vec<_> = selected
        .iter()
        .filter_map(|value| value.as_u64().and_then(|number| u16::try_from(number).ok()))
        .filter(|index| seen.insert(*index))
        .collect();
    let explicit = indices.len() == selected.len();
    (indices, explicit)
}

fn metric_projection(row: Option<&Value>) -> Map<String, Value> {
    let raw: Map<String, Value> = FIELDS
        .iter()
        .filter_map(|&key| {
            row.and_then(|row| row.get(key))
                .map(|value| (key.to_owned(), value.clone()))
        })
        .collect();
    let normalized = normalize_channel(&raw);
    let (win_length, hop) = resolve_stft_win_hop(&raw);
    let mut settings: Map<String, Value> = FIELDS
        .iter()
        .filter(|&&key| key != CONFIG_KEY)
        .map(|&key| {
            let value = match (key, &normalized) {
                (_, Ok(normalized)) => normalized[key].clone(),
                ("stft_win_length", Err(_)) => json!(win_length),
                ("stft_hop", Err(_)) => json!(hop),
                (_, Err(_)) => {
                    // A corrupt legacy value must remain repairable and must
                    // not hide the other settings or be overwritten by a default.
                    let single = raw
                        .get(key)
                        .map(|value| Map::from_iter([(key.to_owned(), value.clone())]))
                        .unwrap_or_default();
                    normalize_channel(&single)
                        .map(|value| value[key].clone())
                        .unwrap_or(Value::Null)
                }
            };
            (
                key.to_owned(),
                editable_stft_value(key, raw.get(key), value),
            )
        })
        .collect();
    let steady = match row {
        None => steady_segment::default_enabled_config(),
        Some(row) => match steady_segment_config_from_row(
            row.as_object().expect("stored channel row"),
            settings.get("loudness_unit"),
        ) {
            Ok(Some(raw)) => raw,
            Ok(None) => steady_segment::default_enabled_config(),
            // An explicit bad cell is editable, never an enabled default.
            Err(_) => Value::Null,
        },
    };
    settings.insert(CONFIG_KEY.into(), steady);
    settings
}

fn editable_stft_value(key: &str, raw: Option<&Value>, normalized: Value) -> Value {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return normalized;
    };
    // Expose corrupt stored values as empty inputs. The runtime substitutes
    // defaults for them, which would make saving the correct default a no-op.
    match key {
        "stft_color_scale_min_db" | "stft_color_scale_max_db"
            if !float_value(raw).ok().flatten().is_some_and(f64::is_finite)
                && stored_integer(raw).is_none() =>
        {
            Value::Null
        }
        _ => normalized,
    }
}

fn validate_stft_color_scale(
    current: &Map<String, Value>,
    patch: &Map<String, Value>,
) -> Result<()> {
    let keys = [
        "stft_color_scale_enabled",
        "stft_color_scale_min_db",
        "stft_color_scale_max_db",
    ];
    let effective = |key| patch.get(key).or_else(|| current.get(key));
    if !keys.iter().any(|key| patch.contains_key(*key))
        || effective(keys[0]).and_then(Value::as_bool) != Some(true)
    {
        return Ok(());
    }
    let minimum = effective(keys[1]).and_then(number);
    let maximum = effective(keys[2]).and_then(number);
    match minimum.zip(maximum) {
        Some((minimum, maximum)) if minimum < maximum && (maximum - minimum).is_finite() => Ok(()),
        Some((minimum, maximum)) if minimum >= maximum => Err(invalid("STFT 色阶下限须小于上限")),
        _ => Err(invalid("STFT 色阶限值及其差值须为有限数值")),
    }
}

fn validate_scalar_limits(current: &Map<String, Value>, patch: &Map<String, Value>) -> Result<()> {
    let effective = |key: &str| patch.get(key).or_else(|| current.get(key));
    for (name, is_loudness, keys) in [
        (
            "SPL",
            false,
            [
                "spl_lower_enabled",
                "spl_lower_limit",
                "spl_upper_enabled",
                "spl_upper_limit",
            ],
        ),
        (
            "Leq",
            false,
            [
                "spl_average_lower_enabled",
                "spl_average_lower_limit",
                "spl_average_upper_enabled",
                "spl_average_upper_limit",
            ],
        ),
        (
            "响度",
            true,
            [
                "loudness_lower_enabled",
                "loudness_lower_limit",
                "loudness_upper_enabled",
                "loudness_upper_limit",
            ],
        ),
        (
            "平均响度",
            true,
            [
                "loudness_average_lower_enabled",
                "loudness_average_lower_limit",
                "loudness_average_upper_enabled",
                "loudness_average_upper_limit",
            ],
        ),
    ] {
        if !(is_loudness && patch.contains_key("loudness_unit"))
            && !keys.iter().any(|key| patch.contains_key(*key))
        {
            continue;
        }
        let value_of = |key| {
            let value = effective(key)
                .and_then(number)
                .ok_or_else(|| invalid(format!("{name} 限值须为有限数值")))?;
            if is_loudness {
                let unit = effective("loudness_unit")
                    .and_then(Value::as_str)
                    .and_then(LoudnessUnit::parse)
                    .ok_or_else(|| invalid("响度单位须为 sone 或 phon"))?;
                if unit.to_sone(value).is_none() {
                    return Err(invalid(format!("{name} 限值超出当前单位的有限数值范围")));
                }
            }
            Ok(value)
        };
        let bound = |enabled, limit| match effective(enabled).and_then(Value::as_bool) {
            Some(true) => value_of(limit).map(Some),
            Some(false) => {
                if is_loudness && patch.contains_key(limit) {
                    value_of(limit)?;
                }
                Ok(None)
            }
            None => Err(invalid(format!("{name} 限值开关无效，请重新设置"))),
        };
        let lower = bound(keys[0], keys[1])?;
        let upper = bound(keys[2], keys[3])?;
        if lower
            .zip(upper)
            .is_some_and(|(lower, upper)| lower >= upper)
        {
            return Err(invalid(format!("{name} 下限须小于上限")));
        }
    }
    Ok(())
}

fn validate_curves(value: &Value, label: &str) -> Result<()> {
    let tables = limit_judgment::parse_json_tables(Some(value))
        .map_err(|error| invalid(format!("{label} 限值无效（{error}）")))?;
    limit_judgment::validate_tables(&tables).map_err(|error| {
        let reason = match error {
            LimitError::InvalidControlPoint => "频率须为大于零的有限数值，限值须为有限数值",
            LimitError::InsufficientControlPoints => "每条非空曲线至少需要两个不同频率",
            LimitError::CrossingLimits => "重叠频带的下限须低于上限",
            LimitError::ResourceLimit => "频带曲线超出处理容量",
            LimitError::AllocationFailed => "无法分配频带比较内存",
            _ => "无法验证频带曲线",
        };
        invalid(format!("{label} 限值无效（{reason}）"))
    })
}

fn golden_mode(value: &Value) -> &'static str {
    match value.as_str().map(str::trim) {
        Some(mode) if mode.eq_ignore_ascii_case("absolute") => "absolute",
        Some(mode) if mode.eq_ignore_ascii_case("delta") => "delta",
        _ => "off",
    }
}

fn stored_integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_str()
            .or_else(|| value["$sqlite_integer"].as_str())?
            .trim()
            .parse()
            .ok()
    })
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

fn same_setting(left: &Value, right: &Value) -> bool {
    if let Some((left, right)) = left.as_i64().zip(right.as_i64()) {
        return left == right;
    }
    left == right
        || number(left)
            .zip(number(right))
            .is_some_and(|(left, right)| left == right)
}

fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn stale() -> Error {
    (
        "STALE_CONFIG",
        "配置、输入设备或通道设置已变化，请重新读取后保存".into(),
    )
}

fn side_effect() -> Error {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "通道判定设置回读不一致，已回滚".into(),
    )
}

fn db_error(error: impl std::fmt::Display) -> Error {
    ("DATABASE_ERROR", format!("读写通道判定配置失败（{error}）"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT,
                input_hardware_device_id INTEGER, selected_channels TEXT);
            CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY, channel_count INTEGER,
                mic_cal TEXT);
            CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
            CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,
                config_id INTEGER NOT NULL, channel_index INTEGER NOT NULL,
                stft_nfft INTEGER NOT NULL, loudness_unit TEXT NOT NULL, spl_weighting TEXT NOT NULL,
                spl_lower_enabled INTEGER NOT NULL, spl_lower_limit REAL NOT NULL,
                spl_upper_enabled INTEGER NOT NULL, spl_upper_limit REAL NOT NULL,
                loudness_lower_enabled INTEGER NOT NULL DEFAULT 0, loudness_lower_limit REAL NOT NULL DEFAULT 0,
                loudness_upper_enabled INTEGER NOT NULL DEFAULT 0, loudness_upper_limit REAL NOT NULL DEFAULT 60,
                loudness_average_lower_enabled INTEGER NOT NULL DEFAULT 0, loudness_average_lower_limit REAL NOT NULL DEFAULT 0,
                loudness_average_upper_enabled INTEGER NOT NULL DEFAULT 0, loudness_average_upper_limit REAL NOT NULL DEFAULT 60,
                spl_time_constant REAL NOT NULL, fft_band_limits TEXT NOT NULL,
                fft_nfft INTEGER NOT NULL, fft_x_axis_scale TEXT NOT NULL,
                fft_golden_mode TEXT NOT NULL, golden_sample_path TEXT,
                UNIQUE(config_id,channel_index));
            INSERT INTO input_hardware_table VALUES (11,6,'{}');
            INSERT INTO test_config_table VALUES (1,'Fixture',11,'[3,0]');
            INSERT INTO channel_config_table (channel_config_id, config_id, channel_index, stft_nfft,
                loudness_unit, spl_weighting, spl_lower_enabled, spl_lower_limit, spl_upper_enabled, spl_upper_limit,
                spl_time_constant, fft_band_limits, fft_nfft, fft_x_axis_scale, fft_golden_mode, golden_sample_path) VALUES
                (4,1,5,512,'phon','Z',1,30,0,85,0.25,'[]',4096,'linear','delta','sample.wav');",
        ).unwrap();
        db
    }

    fn read_channel(db: &Connection, index: u16) -> ChannelMetrics {
        inspect(db, 1)
            .unwrap()
            .channels
            .into_iter()
            .find(|channel| channel.channel_index == index)
            .unwrap()
    }

    fn stft_db() -> Connection {
        let db = legacy_db();
        db.execute_batch(
            "ALTER TABLE channel_config_table ADD stft_overlap REAL NOT NULL DEFAULT 0.5;
             ALTER TABLE channel_config_table ADD stft_color_scale_enabled INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE channel_config_table ADD stft_color_scale_min_db REAL NOT NULL DEFAULT -120;
             ALTER TABLE channel_config_table ADD stft_color_scale_max_db REAL NOT NULL DEFAULT 0;
             ALTER TABLE channel_config_table ADD stft_score_enabled INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE channel_config_table ADD stft_score_summary_mode TEXT NOT NULL DEFAULT 'percentile';
             ALTER TABLE channel_config_table ADD stft_score_percentile REAL NOT NULL DEFAULT 10;
             ALTER TABLE channel_config_table ADD stft_score_loudness_reference_sone REAL NOT NULL DEFAULT 10;
             ALTER TABLE channel_config_table ADD stft_score_modulation_reference REAL NOT NULL DEFAULT 0.2;
             ALTER TABLE channel_config_table ADD stft_score_harmonic_ratio_reference REAL NOT NULL DEFAULT 0.25;
             ALTER TABLE channel_config_table ADD stft_score_frequency_instability_reference REAL NOT NULL DEFAULT 0.05;
             ALTER TABLE channel_config_table ADD stft_score_harmonic_start_order INTEGER NOT NULL DEFAULT 2;
             ALTER TABLE channel_config_table ADD stft_score_harmonic_end_order INTEGER NOT NULL DEFAULT 100;
             UPDATE channel_config_table SET stft_score_harmonic_start_order=7 WHERE channel_index=5;",
        )
        .unwrap();
        db
    }

    #[test]
    fn secondary_vibration_role_changes_invalidate_the_metrics_revision() {
        let mut db = legacy_db();
        db.execute_batch(
            "ALTER TABLE test_config_table ADD vibration_view_channel_index INTEGER;
            ALTER TABLE test_config_table ADD vibration_channel_indices TEXT;
            UPDATE test_config_table SET selected_channels='[3,0,5]',
                vibration_view_channel_index=3,vibration_channel_indices='[3]'",
        )
        .unwrap();
        let before = read_channel(&db, 3);
        db.execute_batch("UPDATE test_config_table SET vibration_channel_indices='[3,0]'")
            .unwrap();
        assert_ne!(read_channel(&db, 3).revision, before.revision);
        assert_eq!(
            update(
                &mut db,
                1,
                3,
                &before.revision,
                prepare_patch(json!({"stft_nfft":2048})).unwrap()
            )
            .unwrap_err()
            .0,
            "STALE_CONFIG"
        );
    }

    #[test]
    fn config_channel_metrics_migrates_multi_row_configs_and_merges_nested_edits() {
        let mut db = legacy_db();
        let before = read_channel(&db, 3);
        assert_eq!(before.settings["steady_segment_config"]["enabled"], true);
        update(
            &mut db,
            1,
            3,
            &before.revision,
            prepare_patch(json!({"stft_nfft":2048})).unwrap(),
        )
        .unwrap();
        let before = read_channel(&db, 3);
        let sibling = load_snapshot(&db, 1).unwrap().rows.remove(&5).unwrap();
        assert!(sibling.get("steady_segment_config_json").is_none());
        let edit = prepare_patch(json!({"steady_segment_config":{
            "duration_sec":1.5, "start_offset_min_sec":0.25, "start_offset_max_sec":0.7,
            "aggregation_mode":"separate_segments",
            "segment3_limits":{"spl_upper_enabled":true,"spl_upper_limit":77.0},
            "segment4_limits":{"loudness_average_lower_enabled":true,"loudness_average_lower_limit":2.0}
        }})).unwrap();
        let saved = update(&mut db, 1, 3, &before.revision, edit).unwrap();
        assert!(saved.changed);
        let mut expected = saved.channel.settings["steady_segment_config"].clone();
        assert_eq!(expected["duration_sec"], 1.5);
        assert_eq!(expected["segment3_limits"]["spl_upper_limit"], 77.0);
        let mut sibling_after = load_snapshot(&db, 1).unwrap().rows.remove(&5).unwrap();
        assert_eq!(
            sibling_after
                .as_object_mut()
                .unwrap()
                .remove("steady_segment_config_json"),
            Some(Value::Null)
        );
        assert_eq!(sibling_after, sibling);

        let toggle = || prepare_patch(json!({"steady_segment_config":{"enabled":false}})).unwrap();
        assert_eq!(
            update(&mut db, 1, 3, &before.revision, toggle())
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let saved = update(&mut db, 1, 3, &saved.channel.revision, toggle()).unwrap();
        expected["enabled"] = json!(false);
        assert_eq!(saved.channel.settings["steady_segment_config"], expected);
        assert!(
            !update(&mut db, 1, 3, &saved.channel.revision, toggle())
                .unwrap()
                .changed
        );
        let patch = prepare_patch(
            json!({"steady_segment_config":{"segment3_limits":{"spl_upper_limit":79.0}}}),
        )
        .unwrap();
        expected["segment3_limits"]["spl_upper_limit"] = json!(79.0);
        assert_eq!(
            update(&mut db, 1, 3, &saved.channel.revision, patch)
                .unwrap()
                .channel
                .settings["steady_segment_config"],
            expected
        );
    }

    #[test]
    fn config_channel_metrics_validates_steady_limits_on_unit_only_edits_and_repairs_invalid_cells()
    {
        let mut db = legacy_db();
        db.execute_batch(
            "ALTER TABLE channel_config_table ADD COLUMN steady_segment_config_json TEXT",
        )
        .unwrap();
        let before = read_channel(&db, 5);
        assert_eq!(before.settings["steady_segment_config"]["enabled"], true);
        let sone = || prepare_patch(json!({"loudness_unit":"sone"})).unwrap();
        assert!(
            update(&mut db, 1, 5, &before.revision, sone())
                .unwrap()
                .changed
        );
        let raw: Option<String> = db
            .query_row(
                "SELECT steady_segment_config_json FROM channel_config_table",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(raw.is_some());
        db.execute("UPDATE channel_config_table SET steady_segment_config_json=?1", [r#"{"segment4_limits":{"loudness_upper_enabled":true,"loudness_upper_limit":999999}}"#]).unwrap();
        let before = read_channel(&db, 5);
        assert_eq!(
            before.settings["steady_segment_config"]["segment4_limits"]["loudness_upper_limit"],
            999999
        );
        let phon = prepare_patch(json!({"loudness_unit":"phon"})).unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &before.revision, phon).unwrap_err().0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(read_channel(&db, 5).revision, before.revision);

        for corrupt in ["null", "{", r#"{"segment4_limits":{"typo":true}}"#] {
            db.execute(
                "UPDATE channel_config_table SET steady_segment_config_json=?1",
                [corrupt],
            )
            .unwrap();
            let before = read_channel(&db, 5);
            assert_eq!(
                before.settings.get("steady_segment_config"),
                Some(&Value::Null)
            );
            assert_eq!(before.settings["spl_lower_limit"], 30.0);
            let phon = prepare_patch(json!({"loudness_unit":"phon"})).unwrap();
            assert_eq!(
                update(&mut db, 1, 5, &before.revision, phon).unwrap_err().0,
                "INVALID_ARGUMENT"
            );
            assert_eq!(read_channel(&db, 5).revision, before.revision);
        }
        let before = read_channel(&db, 5);
        let repair = prepare_patch(json!({"steady_segment_config":{"enabled":false}})).unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &before.revision, repair)
                .unwrap()
                .channel
                .settings["steady_segment_config"]["enabled"],
            false
        );
    }

    #[test]
    fn config_channel_metrics_rejects_invalid_steady_patches_and_rolls_back_the_schema() {
        let mut db = legacy_db();
        let before = read_channel(&db, 5);
        for raw in [
            Value::Null,
            json!({"typo":true}),
            json!({"segment3_limits":{"typo":2}}),
            json!({"segment4_limits":null}),
            json!({"duration_sec":0.19}),
        ] {
            let error = prepare_patch(json!({"steady_segment_config":raw}))
                .and_then(|patch| update(&mut db, 1, 5, &before.revision, patch))
                .unwrap_err();
            assert_eq!(error.0, "INVALID_ARGUMENT", "{raw}");
            assert!(load_snapshot(&db, 1).unwrap().rows[&5]
                .get("steady_segment_config_json")
                .is_none());
        }
        let patch =
            || prepare_patch(json!({"steady_segment_config":{"duration_sec":2.0}})).unwrap();
        db.execute_batch("CREATE TRIGGER reject_update BEFORE UPDATE ON channel_config_table BEGIN SELECT raise(ABORT, 'fixture abort'); END;").unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &before.revision, patch())
                .unwrap_err()
                .0,
            "DATABASE_ERROR"
        );
        assert_eq!(read_channel(&db, 5).revision, before.revision);
        db.execute_batch("DROP TRIGGER reject_update; CREATE TRIGGER corrupt_update AFTER UPDATE ON channel_config_table BEGIN UPDATE channel_config_table SET steady_segment_config_json='null' WHERE channel_config_id=NEW.channel_config_id; END;").unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &before.revision, patch())
                .unwrap_err()
                .0,
            "UNEXPECTED_SIDE_EFFECT"
        );
        assert_eq!(read_channel(&db, 5).revision, before.revision);
        assert!(load_snapshot(&db, 1).unwrap().rows[&5]
            .get("steady_segment_config_json")
            .is_none());
    }

    #[test]
    fn legacy_score_settings_are_ignored_and_disabled_on_channel_save() {
        let mut db = stft_db();
        db.execute(
            "INSERT INTO channel_config_table (channel_config_id, config_id, channel_index, stft_nfft,
                loudness_unit, spl_weighting, spl_lower_enabled, spl_lower_limit, spl_upper_enabled, spl_upper_limit,
                spl_time_constant, fft_band_limits, fft_nfft, fft_x_axis_scale, fft_golden_mode)
             VALUES (7, 1, 3, 512, 'sone', 'A', 0, 40, 0, 85, 0.125, '[]', 4096, 'linear', 'off')",
            [],
        )
        .unwrap();
        let before = read_channel(&db, 5);
        let patch = prepare_patch(json!({
            "stft_score_enabled": true, "stft_score_percentile": "obsolete", "stft_score_summary_mode": "mean"
        })).unwrap();
        let saved = update(&mut db, 1, 5, &before.revision, patch).unwrap();
        assert!(saved.changed);
        assert!(!saved.channel.settings.keys().any(|key| key.starts_with("stft_score_")));
        assert_eq!(db.query_row("SELECT stft_score_enabled, stft_score_summary_mode FROM channel_config_table WHERE channel_index=5", [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))).unwrap(), (0, "percentile".into()));
        assert_eq!(db.query_row("SELECT stft_score_enabled FROM channel_config_table WHERE channel_index=3", [],
            |row| row.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn saves_stft_fields_for_exact_physical_channel_with_revision() {
        let mut db = stft_db();
        let before = read_channel(&db, 5);
        let untouched = read_channel(&db, 3);
        let settings = json!({
            "stft_nfft": 4096, "stft_overlap": 0.875,
            "stft_color_scale_enabled": true, "stft_color_scale_min_db": -301.5, "stft_color_scale_max_db": 12.5
        });
        let saved = update(
            &mut db,
            1,
            5,
            &before.revision,
            prepare_patch(settings.clone()).unwrap(),
        )
        .unwrap();
        assert!(saved.changed);
        for (name, value) in settings.as_object().unwrap() {
            assert!(same_setting(&saved.channel.settings[name], value), "{name}");
        }
        assert_eq!(read_channel(&db, 3).revision, untouched.revision);
        assert_eq!(saved.channel.settings["fft_nfft"], 4096);
        let retained: i64 = db
            .query_row(
                "SELECT stft_score_harmonic_start_order FROM channel_config_table WHERE channel_index=5",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, 7);

        db.execute(
            "UPDATE channel_config_table SET stft_score_summary_mode='min' WHERE channel_index=5",
            [],
        )
        .unwrap();
        let patch = prepare_patch(json!({"stft_overlap": 0.5})).unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &saved.channel.revision, patch)
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        assert_eq!(read_channel(&db, 5).settings["stft_overlap"], 0.875);
        assert!(!read_channel(&db, 5)
            .settings
            .keys()
            .any(|key| key.starts_with("stft_score_")));
    }

    #[test]
    fn rejects_invalid_stft_values_and_supports_explicit_legacy_repair() {
        for input in [
            json!({"stft_nfft":4097}),
            json!({"stft_overlap":1}),
            json!({"stft_overlap":-0.01}),
            json!({"stft_color_scale_enabled":1}),
            json!({"stft_color_scale_min_db":"-301"}),
        ] {
            assert_eq!(prepare_patch(input).unwrap_err().0, "INVALID_ARGUMENT");
        }
        let mut db = stft_db();
        db.execute(
            "UPDATE channel_config_table SET stft_color_scale_min_db='invalid',
                 stft_score_summary_mode='obsolete', stft_score_percentile='invalid',
                 stft_score_loudness_reference_sone='2_000' WHERE channel_index=5",
            [],
        )
        .unwrap();
        let before = read_channel(&db, 5);
        assert!(!before
            .settings
            .keys()
            .any(|key| key.starts_with("stft_score_")));
        assert!(before.settings["stft_color_scale_min_db"].is_null());

        let unrelated = prepare_patch(json!({"fft_nfft":2048})).unwrap();
        let saved = update(&mut db, 1, 5, &before.revision, unrelated).unwrap();
        assert!(saved.channel.settings["stft_color_scale_min_db"].is_null());

        let revision = &saved.channel.revision;
        for input in [
            json!({"stft_color_scale_enabled":true}),
            json!({"stft_color_scale_enabled":true,"stft_color_scale_min_db":0}),
            json!({"stft_color_scale_enabled":true,"stft_color_scale_min_db":-1e308,"stft_color_scale_max_db":1e308}),
        ] {
            let patch = prepare_patch(input).unwrap();
            assert_eq!(
                update(&mut db, 1, 5, revision, patch).unwrap_err().0,
                "INVALID_ARGUMENT"
            );
        }
        let repair = prepare_patch(json!({
            "stft_color_scale_enabled":true, "stft_color_scale_min_db":-120,
            "stft_score_summary_mode":"percentile", "stft_score_percentile":10
        }))
        .unwrap();
        let repaired = update(&mut db, 1, 5, revision, repair).unwrap();
        assert!(repaired.changed);
        assert_eq!(repaired.channel.settings["stft_color_scale_min_db"], -120.0);
        assert!(!repaired
            .channel
            .settings
            .keys()
            .any(|key| key.starts_with("stft_score_")));
    }

    #[test]
    fn explicit_save_materializes_stft_and_legacy_only_edits_override_the_pair() {
        let mut db = stft_db();
        db.execute("UPDATE channel_config_table SET stft_nfft=1024", [])
            .unwrap();
        let before = read_channel(&db, 5);
        let edit = |db: &mut Connection, before: &ChannelMetrics, fields: Value| {
            update(db, 1, 5, &before.revision, prepare_patch(fields).unwrap()).unwrap()
        };
        assert!(!before.stft_params_materialized);
        assert_eq!(before.settings["stft_win_length"], 1024);
        assert_eq!(before.settings["stft_hop"], 512);
        let saved = edit(
            &mut db,
            &before,
            json!({"stft_win_length":1024,"stft_hop":512}),
        );
        assert!(saved.changed);
        assert!(saved.channel.stft_params_materialized);
        let raw = load_snapshot(&db, 1).unwrap().rows.remove(&5).unwrap();
        assert_eq!(raw["stft_win_length"], 1024);
        assert_eq!(raw["stft_hop"], 512);
        db.execute(
            "UPDATE channel_config_table SET stft_hop=NULL WHERE channel_index=5",
            [],
        )
        .unwrap();
        let with_null_hop = read_channel(&db, 5);
        assert!(!with_null_hop.stft_params_materialized);
        assert_eq!(with_null_hop.settings["stft_hop"], 512);
        let repaired = edit(&mut db, &with_null_hop, json!({"stft_hop":512}));
        assert!(repaired.changed && repaired.channel.stft_params_materialized);
        let legacy = edit(&mut db, &repaired.channel, json!({"stft_overlap":0.75}));
        assert_eq!(legacy.channel.settings["stft_hop"], 256);
        assert_eq!(legacy.channel.settings["stft_overlap"], 0.75);
        let modern = edit(
            &mut db,
            &legacy.channel,
            json!({"stft_win_length":4096,"stft_hop":64,"stft_nfft":8192,"stft_overlap":0.0}),
        );
        assert_eq!(modern.channel.settings["stft_nfft"], 4096);
        assert_eq!(modern.channel.settings["stft_overlap"], 0.984375);
        assert!(!edit(&mut db, &modern.channel, json!({"stft_hop":64})).changed);
    }

    #[test]
    fn legacy_stft_edits_persist_the_canonical_window_and_overlap() {
        for (patch, size, hop) in [
            (json!({"stft_overlap":0.99}), 1024, 64),
            (json!({"stft_overlap":0.333}), 1024, 683),
            (json!({"stft_nfft":8192}), 4096, 2048),
        ] {
            let mut db = stft_db();
            db.execute("UPDATE channel_config_table SET stft_nfft=1024", [])
                .unwrap();
            let before = read_channel(&db, 5);
            let edit = prepare_patch(patch.clone()).unwrap();
            update(&mut db, 1, 5, &before.revision, edit).unwrap();
            let raw = &load_snapshot(&db, 1).unwrap().rows[&5];
            assert_eq!(raw["stft_win_length"], size, "{patch}");
            assert_eq!(raw["stft_hop"], hop, "{patch}");
            assert_eq!(raw["stft_nfft"], size, "{patch}");
            assert_eq!(
                raw["stft_overlap"],
                1.0 - f64::from(hop) / f64::from(size),
                "{patch}"
            );
        }
    }

    #[test]
    fn invalid_stft_patch_does_not_change_storage_or_schema() {
        let mut db = stft_db();
        for patch in [
            json!({"stft_hop":32}),
            json!({"stft_hop":128.5}),
            json!({"stft_win_length":300}),
        ] {
            assert_eq!(prepare_patch(patch).unwrap_err().0, "INVALID_ARGUMENT");
        }
        let before = read_channel(&db, 5);
        let patch = prepare_patch(json!({"stft_win_length":1024,"stft_hop":2048})).unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &before.revision, patch)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(read_channel(&db, 5).revision, before.revision);
        assert!(load_snapshot(&db, 1).unwrap().rows[&5]
            .get("stft_hop")
            .is_none());
    }

    #[test]
    fn missing_stft_columns_keep_legacy_defaults_and_save_present_fields() {
        let mut db = legacy_db();
        let before = read_channel(&db, 5);
        assert_eq!(before.settings["stft_overlap"], 0.5);
        assert!(!before
            .settings
            .keys()
            .any(|key| key.starts_with("stft_score_")));
        let patch = prepare_patch(json!({"stft_nfft":2048,"stft_overlap":0.875})).unwrap();
        let after = update(&mut db, 1, 5, &before.revision, patch)
            .unwrap()
            .channel;
        assert_ne!(after.revision, before.revision);
        assert_eq!(after.settings["stft_nfft"], 2048);
        assert_eq!(after.settings["stft_win_length"], 2048);
        assert_eq!(after.settings["stft_hop"], 256);
        assert_eq!(after.settings["stft_overlap"], 0.5);
        assert!(after.stft_params_materialized);
        assert!(load_snapshot(&db, 1).unwrap().rows[&5]
            .get("stft_overlap")
            .is_none());
        let saved = update(
            &mut db,
            1,
            5,
            &after.revision,
            prepare_patch(json!({"stft_hop":1024})).unwrap(),
        )
        .unwrap()
        .channel;
        assert_eq!(saved.settings["stft_nfft"], 2048);
        assert_eq!(saved.settings["stft_hop"], 1024);
        assert_eq!(saved.settings["stft_overlap"], 0.5);
    }

    #[test]
    fn loudness_thresholds_keep_their_legacy_unit_and_reject_overflow() {
        let mut db = legacy_db();
        let before = read_channel(&db, 5);
        let overflow =
            prepare_patch(json!({"loudness_upper_enabled":true,"loudness_upper_limit":999999.0}))
                .unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &before.revision, overflow)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(read_channel(&db, 5).revision, before.revision);
        assert!(prepare_patch(json!({"loudness_average_lower_limit":-1})).is_err());
        assert!(prepare_patch(json!({"loudness_unit":"dB"})).is_err());

        let limits = prepare_patch(json!({
            "loudness_unit":"phon", "loudness_lower_enabled":true, "loudness_lower_limit":40,
            "loudness_upper_enabled":true, "loudness_upper_limit":60,
            "loudness_average_upper_enabled":true, "loudness_average_upper_limit":55
        }))
        .unwrap();
        let saved = update(&mut db, 1, 5, &before.revision, limits).unwrap();
        assert!(saved.changed);
        assert_eq!(saved.channel.settings["loudness_unit"], "phon");
        assert_eq!(
            saved.channel.settings["loudness_upper_limit"].as_f64(),
            Some(60.0)
        );
        assert_eq!(
            saved.channel.settings["loudness_average_upper_limit"].as_f64(),
            Some(55.0)
        );
        assert_eq!(
            saved.channel.settings["spl_lower_limit"].as_f64(),
            Some(30.0)
        );

        // Changing a different metric must leave a dormant old value intact.
        db.execute("UPDATE channel_config_table SET loudness_upper_enabled=0,loudness_upper_limit=999999 WHERE channel_index=5", []).unwrap();
        let before = read_channel(&db, 5);
        let patch = prepare_patch(json!({"spl_time_constant":0.2})).unwrap();
        let saved = update(&mut db, 1, 5, &before.revision, patch).unwrap();
        assert_eq!(
            saved.channel.settings["loudness_upper_limit"].as_f64(),
            Some(999999.0)
        );
    }

    #[test]
    fn status_projection_can_yield_after_releasing_the_read_transaction() {
        let db = legacy_db();
        let snapshot = load_snapshot(&db, 1).unwrap();
        assert!(db.is_autocommit());
        let checks = std::cell::Cell::new(0);
        let status = project_status(snapshot, 1, || {
            checks.set(checks.get() + 1);
            if checks.get() == 3 {
                Err(("CAPTURE_BUSY", "fixture started recording".into()))
            } else {
                Ok(())
            }
        });
        assert!(matches!(status, Err(("CAPTURE_BUSY", _))));
        assert_eq!(checks.get(), 3);
    }

    #[test]
    fn saves_legacy_curves_and_peewee_defaults_on_the_physical_channel() {
        let mut db = legacy_db();
        let status = inspect(&db, 1).unwrap();
        assert_eq!(
            status
                .channels
                .iter()
                .map(|channel| channel.channel_index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4, 5]
        );
        assert_eq!(
            status
                .channels
                .iter()
                .filter(|channel| channel.recording)
                .map(|channel| channel.channel_index)
                .collect::<Vec<_>>(),
            vec![0, 3]
        );
        let dormant = &status.channels[5];
        assert_eq!(dormant.fft_golden_mode, "delta");
        assert!(dormant.has_golden_sample);
        let before = &status.channels[3];
        let defaults = prepare_patch(json!({"spl_time_constant": 0.035})).unwrap();
        let unchanged = update(&mut db, 1, 3, &before.revision, defaults).unwrap();
        assert!(!unchanged.changed);
        assert_eq!(unchanged.channel.revision, before.revision);

        let step = json!([
            {"freq":100,"lower":25,"upper":60},
            {"freq":200,"lower":26,"upper":60},
            {"freq":200,"lower":24,"upper":65},
            {"freq":500,"lower":26,"upper":65}
        ]);
        let edit = prepare_patch(json!({
            "spl_upper_enabled": true, "spl_upper_limit": 112.5,
            "fft_band_limits":step, "fft_x_axis_scale":"log"
        }))
        .unwrap();
        let saved = update(&mut db, 1, 3, &before.revision, edit).unwrap();
        assert!(saved.changed);
        assert_ne!(saved.channel.revision, before.revision);
        assert_eq!(saved.channel.settings["fft_band_limits"], step);
        assert_eq!(saved.channel.settings["fft_x_axis_scale"], "log");
        assert_eq!(saved.channel.settings["spl_upper_limit"], json!(112.5));
        assert!(saved.channel.recording);
        assert_eq!(saved.channel.settings["spl_time_constant"], 0.035);
        assert_eq!(read_channel(&db, 5).settings["spl_time_constant"], 0.25);
        let unaffected: (i64, String) = db
            .query_row(
                "SELECT stft_nfft,loudness_unit FROM channel_config_table WHERE channel_index=3",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(unaffected, (1024, "sone".into()));
        assert_eq!(read_channel(&db, 5).revision, dormant.revision);
        let stored: String = db
            .query_row(
                "SELECT selected_channels FROM test_config_table",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "[3,0]");
    }

    #[test]
    fn cannot_insert_a_new_recorded_channel_via_the_legacy_inference_fallback() {
        let mut db = legacy_db();
        db.execute("UPDATE test_config_table SET selected_channels='[]'", [])
            .unwrap();
        let absent = read_channel(&db, 0);
        assert!(!absent.recording);
        assert_eq!(
            update(
                &mut db,
                1,
                0,
                &absent.revision,
                prepare_patch(json!({"fft_nfft": 2048})).unwrap(),
            )
            .unwrap_err()
            .0,
            "INPUT_SELECTION_REQUIRED"
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM channel_config_table", [], |row| row
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            1
        );

        let inferred = read_channel(&db, 5);
        assert!(inferred.recording);
        assert!(
            update(
                &mut db,
                1,
                5,
                &inferred.revision,
                prepare_patch(json!({"fft_nfft": 2048})).unwrap(),
            )
            .unwrap()
            .changed
        );
    }

    #[test]
    fn stale_revision_checks_golden_policy_and_hardware_changes() {
        let mut db = legacy_db();
        let before = read_channel(&db, 5);
        db.execute(
            "UPDATE channel_config_table SET fft_golden_mode='absolute'",
            [],
        )
        .unwrap();
        let patch = || prepare_patch(json!({"fft_nfft": 2048})).unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &before.revision, patch())
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );

        let before = read_channel(&db, 5);
        db.execute("UPDATE input_hardware_table SET mic_cal='updated'", [])
            .unwrap();
        assert_eq!(
            update(&mut db, 1, 5, &before.revision, patch())
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        assert_eq!(read_channel(&db, 5).settings["fft_nfft"], 4096);
    }

    #[test]
    fn validates_curve_topology_and_effective_spl_bounds() {
        let mut db = legacy_db();
        let before = read_channel(&db, 5);
        assert!(prepare_patch(json!({"golden_sample_path": "changed.wav"})).is_err());
        assert!(prepare_patch(json!({"spl_time_constant": 0})).is_err());
        assert!(prepare_patch(json!({"fft_nfft": 8193})).is_err());
        let grouped = json!({"oct_band_limits":[
            {"kind":"lower","points":[{"freq":100,"limit":0},{"freq":500,"limit":1}]},
            {"kind":"upper","points":[{"freq":300,"limit":4},{"freq":500,"limit":0}]}
        ]});
        assert!(prepare_patch(grouped).unwrap_err().1.contains("低于上限"));
        let edited = prepare_patch(json!({"spl_upper_enabled":true,"spl_upper_limit":30})).unwrap();
        assert!(update(&mut db, 1, 5, &before.revision, edited)
            .unwrap_err()
            .1
            .contains("小于上限"));
        let negative = prepare_patch(json!({
            "spl_lower_limit": -50, "spl_upper_enabled": true, "spl_upper_limit": -20
        }))
        .unwrap();
        assert!(
            update(&mut db, 1, 5, &before.revision, negative)
                .unwrap()
                .changed
        );
    }

    #[test]
    fn accepts_repairs_without_rewriting_unrelated_values_and_rolls_back_triggers() {
        let mut db = legacy_db();
        db.execute(
            "UPDATE channel_config_table SET spl_lower_limit='invalid'",
            [],
        )
        .unwrap();
        let before = read_channel(&db, 5);
        let saved = update(
            &mut db,
            1,
            5,
            &before.revision,
            prepare_patch(json!({"fft_nfft":2048})).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.channel.settings["spl_lower_limit"], "invalid");
        db.execute_batch(
            "CREATE TRIGGER unexpected_update AFTER UPDATE ON channel_config_table
             BEGIN UPDATE test_config_table SET selected_channels='[5]' WHERE config_id=1; END;",
        )
        .unwrap();
        assert_eq!(
            update(
                &mut db,
                1,
                5,
                &saved.channel.revision,
                prepare_patch(json!({"fft_nfft":1024})).unwrap(),
            )
            .unwrap_err()
            .0,
            "UNEXPECTED_SIDE_EFFECT"
        );
        assert_eq!(read_channel(&db, 5).revision, saved.channel.revision);
        assert_eq!(read_channel(&db, 5).settings["fft_nfft"], 2048);
    }
}
