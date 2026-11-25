//! Compare-and-save operations for one physical channel's golden sample.
//!
//! The sidecar owns authorization, the storage lease, and the lifetime of
//! any verified file handles. This module writes only the selected channel.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jingchen_backend::config_channel_write;
use jingchen_backend::config_id_history::ConfigIdHistory;
use jingchen_backend::golden_assets::GoldenBinding;
use jingchen_backend::legacy_config::normalize_config;
use jingchen_backend::record_analysis::{golden_frame_options, GoldenFrameOptions};
use rusqlite::{
    types::{Value as SqlValue, ValueRef},
    Connection, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{database, develop_managed_inputs};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
type RawRow = BTreeMap<&'static str, SqlValue>;

const CONFIG: &str = "test_config_table";
const CHANNEL: &str = "channel_config_table";
const HARDWARE: &str = "input_hardware_table";
const CONFIG_FIELDS: &[&str] = &[
    "config_id",
    "config_name",
    "created_time",
    "updated_time",
    "record_duration",
    "analysis_duration",
    "analysis_window_offset_ms",
    "input_device_samplerate",
    "input_hardware_device_id",
    "input_device_name",
    "input_device_hostapi",
    "selected_channels",
];
const HARDWARE_FIELDS: &[&str] = &[
    "hardware_id",
    "created_time",
    "device_name",
    "hostapi",
    "samplerate",
    "channel_count",
];
const BINDING_FIELDS: &[&str] = &[
    "golden_sample_path",
    "golden_sample_label",
    "golden_sample_source_channel",
    "golden_sample_start_sample",
    "golden_sample_num_samples",
    "golden_sample_start_ms",
    "golden_sample_duration_ms",
    "golden_sample_sample_rate",
];
const POLICY_FIELDS: &[&str] = &[
    "fft_golden_mode",
    "fft_show_golden_overlay",
    "oct_golden_mode",
    "oct_show_golden_overlay",
];
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum GoldenMode {
    #[default]
    Off,
    Absolute,
    Delta,
}

impl GoldenMode {
    fn from_storage(value: &SqlValue) -> Self {
        match text(value) {
            Some(mode) if mode.eq_ignore_ascii_case("absolute") => Self::Absolute,
            Some(mode) if mode.eq_ignore_ascii_case("delta") => Self::Delta,
            _ => Self::Off,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Absolute => "absolute",
            Self::Delta => "delta",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GoldenPolicy {
    pub(crate) fft_mode: GoldenMode,
    pub(crate) fft_overlay: bool,
    pub(crate) octave_mode: GoldenMode,
    pub(crate) octave_overlay: bool,
}

impl GoldenPolicy {
    pub(crate) fn requires_binding(&self) -> bool {
        self.fft_mode != GoldenMode::Off
            || self.octave_mode != GoldenMode::Off
            || self.fft_overlay
            || self.octave_overlay
    }

    fn from_row(row: &RawRow) -> Self {
        let fft_mode = GoldenMode::from_storage(&row["fft_golden_mode"]);
        let octave_mode = GoldenMode::from_storage(&row["oct_golden_mode"]);
        Self {
            fft_mode,
            fft_overlay: fft_mode != GoldenMode::Delta && truth(&row["fft_show_golden_overlay"]),
            octave_mode,
            octave_overlay: octave_mode != GoldenMode::Delta
                && truth(&row["oct_show_golden_overlay"]),
        }
    }

    fn values(self) -> [SqlValue; 4] {
        [
            self.fft_mode.as_str().to_owned().into(),
            i64::from(self.fft_overlay).into(),
            self.octave_mode.as_str().to_owned().into(),
            i64::from(self.octave_overlay).into(),
        ]
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct GoldenBindingView {
    #[serde(skip)]
    pub(crate) path: Option<PathBuf>,
    pub(crate) label: Option<String>,
    pub(crate) source_channel: Option<u16>,
    pub(crate) start_frame: Option<u64>,
    pub(crate) frames: Option<u64>,
    pub(crate) start_ms: Option<u64>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) sample_rate: Option<u32>,
}

impl GoldenBindingView {
    fn from_row(row: &RawRow) -> Option<Self> {
        BINDING_FIELDS
            .iter()
            .any(|field| row[field] != SqlValue::Null)
            .then(|| Self {
                path: text(&row["golden_sample_path"]).map(PathBuf::from),
                label: text(&row["golden_sample_label"]).map(str::to_owned),
                source_channel: nonnegative(&row["golden_sample_source_channel"])
                    .and_then(|n| u16::try_from(n).ok()),
                start_frame: nonnegative(&row["golden_sample_start_sample"]),
                frames: nonnegative(&row["golden_sample_num_samples"]).filter(|n| *n > 0),
                start_ms: nonnegative(&row["golden_sample_start_ms"]),
                duration_ms: nonnegative(&row["golden_sample_duration_ms"]),
                sample_rate: sample_rate(&row["golden_sample_sample_rate"]),
            })
    }

    fn matches_window(&self, rate: u32, lengths: GoldenFrameOptions) -> bool {
        let (Some(start), Some(frames)) = (self.start_frame, self.frames) else {
            return false;
        };
        self.path.as_deref().is_some_and(Path::is_absolute)
            && self.source_channel.is_some()
            && self.sample_rate == Some(rate)
            && lengths.accepts(frames)
            && start
                .checked_add(frames)
                .is_some_and(|end| end <= MAX_SAFE_INTEGER)
            && frame_milliseconds(start, rate) == self.start_ms
            && frame_milliseconds(frames, rate) == self.duration_ms
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct GoldenChannel {
    pub(crate) channel_index: u16,
    pub(crate) revision: String,
    pub(crate) binding: Option<GoldenBindingView>,
    pub(crate) policy: GoldenPolicy,
}

#[derive(Debug, Serialize)]
pub(crate) struct GoldenConfig {
    pub(crate) config_id: String,
    pub(crate) sample_rate: Option<u32>,
    pub(crate) analysis_frames: Option<u64>,
    pub(crate) channels: Vec<GoldenChannel>,
}

pub(crate) enum BindingChange<'a> {
    Keep,
    Clear,
    Replace(&'a GoldenBinding),
}

struct Snapshot {
    config_id: i64,
    config_generation: Option<String>,
    develop: bool,
    config: RawRow,
    hardware: Option<RawRow>,
    rows: BTreeMap<u16, RawRow>,
    selected: Vec<u16>,
    sample_rate: Option<u32>,
    lengths: Option<GoldenFrameOptions>,
}

impl Snapshot {
    fn view(&self, channel_index: u16) -> GoldenChannel {
        let row = self.rows.get(&channel_index);
        let mut hash = Sha256::new();
        hash.update(b"jingchen-golden-config-v2");
        hash.update(self.config_id.to_le_bytes());
        hash_bytes(
            &mut hash,
            self.config_generation
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        hash.update([u8::from(self.develop)]);
        hash.update(channel_index.to_le_bytes());
        for index in &self.selected {
            hash.update(index.to_le_bytes());
        }
        hash_row(&mut hash, Some(&self.config));
        hash_row(&mut hash, self.hardware.as_ref());
        hash_row(&mut hash, row);
        GoldenChannel {
            channel_index,
            revision: format!("{:x}", hash.finalize()),
            binding: row.and_then(GoldenBindingView::from_row),
            policy: row.map(GoldenPolicy::from_row).unwrap_or_default(),
        }
    }

    fn target(&self, channel_index: u16) -> Result<GoldenChannel> {
        if !self.selected.contains(&channel_index) {
            return Err((
                "STALE_CONFIG",
                "当前配置未选中此输入通道，请刷新后重试".into(),
            ));
        }
        Ok(self.view(channel_index))
    }

    fn into_view(self) -> GoldenConfig {
        GoldenConfig {
            config_id: self.config_id.to_string(),
            sample_rate: self.sample_rate,
            analysis_frames: self.lengths.map(GoldenFrameOptions::preferred),
            channels: self
                .selected
                .iter()
                .map(|&index| self.view(index))
                .collect(),
        }
    }
}

pub(crate) fn inspect(conn: &Connection, config_id: i64) -> Result<GoldenConfig> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let snapshot = load_snapshot(&tx, config_id)?;
    tx.commit().map_err(db_error)?;
    Ok(snapshot.into_view())
}

pub(crate) fn update(
    conn: &mut Connection,
    config_id: i64,
    channel_index: u16,
    expected_revision: &str,
    mut policy: GoldenPolicy,
    change: BindingChange<'_>,
) -> Result<GoldenChannel> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let current = load_snapshot(&tx, config_id)?;
    let before = current.target(channel_index)?;
    if before.revision != expected_revision {
        return Err(("STALE_CONFIG", "黄金样本配置已变化，请刷新后重试".into()));
    }

    let mut fields = Vec::with_capacity(POLICY_FIELDS.len() + BINDING_FIELDS.len());
    if matches!(change, BindingChange::Clear) {
        // Existing limits still use their saved reference scale. Without a
        // sample those checks stay pending until the channel is rebound.
        policy = GoldenPolicy {
            fft_overlay: false,
            octave_overlay: false,
            ..before.policy
        };
    }
    if (policy.fft_mode == GoldenMode::Delta && policy.fft_overlay)
        || (policy.octave_mode == GoldenMode::Delta && policy.octave_overlay)
    {
        return Err(invalid("差值模式不允许叠加黄金样本幅值曲线"));
    }
    match change {
        BindingChange::Clear => {
            fields.extend(BINDING_FIELDS.iter().map(|&field| (field, SqlValue::Null)))
        }
        BindingChange::Replace(binding) => fields.extend(
            BINDING_FIELDS
                .iter()
                .copied()
                .zip(new_binding_values(binding, &current)?),
        ),
        BindingChange::Keep if policy.requires_binding() => {
            let valid = current
                .sample_rate
                .zip(current.lengths)
                .is_some_and(|(rate, lengths)| {
                    before
                        .binding
                        .as_ref()
                        .is_some_and(|binding| binding.matches_window(rate, lengths))
                });
            if !valid {
                return Err(invalid("此模式需要与分析窗口匹配的黄金样本，请重新绑定"));
            }
        }
        BindingChange::Keep => {}
    }
    fields.extend(POLICY_FIELDS.iter().copied().zip(policy.values()));

    let channel_row = current.rows.get(&channel_index);
    // Keep disabled defaults implicit for channels without a legacy row.
    let unchanged = channel_row.map_or_else(
        || {
            fields.iter().all(|(field, value)| {
                BINDING_FIELDS.contains(field) && value == &SqlValue::Null
                    || POLICY_FIELDS
                        .iter()
                        .position(|name| name == field)
                        .is_some_and(|index| &GoldenPolicy::default().values()[index] == value)
            })
        },
        |row| {
            fields
                .iter()
                .all(|(field, value)| same_sql_value(&row[field], value))
        },
    );
    if unchanged {
        tx.commit().map_err(db_error)?;
        return Ok(before);
    }

    let columns = table_columns(&tx, CHANNEL)?;
    if BINDING_FIELDS
        .iter()
        .chain(POLICY_FIELDS)
        .any(|field| !columns.contains(*field))
    {
        return Err(("INVALID_SCHEMA", "旧库缺少黄金样本字段，无法保存".into()));
    }
    let row_id = channel_row
        .map(|row| {
            exact_integer(&row["channel_config_id"])
                .filter(|&id| id > 0)
                .ok_or_else(|| ("INVALID_SCHEMA", "通道配置 ID 无效".into()))
        })
        .transpose()?;
    config_channel_write::write_fields(&tx, config_id, channel_index, row_id, &columns, &fields)?;

    let after = load_snapshot(&tx, config_id)?;
    let Some(saved) = after.rows.get(&channel_index) else {
        return Err(side_effect());
    };
    if after.rows.len() != current.rows.len() + usize::from(channel_row.is_none())
        || after.config_generation != current.config_generation
        || after.develop != current.develop
        || after.config != current.config
        || after.hardware != current.hardware
        || after.selected != current.selected
        || current
            .rows
            .iter()
            .any(|(index, row)| *index != channel_index && after.rows.get(index) != Some(row))
        || channel_row.is_some_and(|row| {
            row.iter().any(|(field, value)| {
                !fields.iter().any(|(edited, _)| edited == field) && saved[field] != *value
            })
        })
        || fields
            .iter()
            .any(|(field, value)| !same_sql_value(&saved[field], value))
    {
        return Err(side_effect());
    }
    let response = after.target(channel_index)?;
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("黄金样本提交结果未确认，请重新查询：{error}"),
        )
    })?;
    Ok(response)
}

fn new_binding_values(binding: &GoldenBinding, snapshot: &Snapshot) -> Result<[SqlValue; 8]> {
    let start = binding.golden_sample_start_sample;
    let frames = binding.golden_sample_num_samples;
    let rate = binding.golden_sample_sample_rate;
    let label = binding.golden_sample_label.trim();
    let path = binding
        .golden_sample_path
        .to_str()
        .filter(|text| !text.contains('\0'))
        .filter(|_| binding.golden_sample_path.is_absolute())
        .ok_or_else(|| invalid("黄金样本路径无效"))?;
    if snapshot.sample_rate != Some(rate)
        || !snapshot
            .lengths
            .is_some_and(|lengths| lengths.accepts(frames))
        || start
            .checked_add(frames)
            .is_none_or(|end| end > MAX_SAFE_INTEGER)
        || binding.golden_sample_source_channel > usize::from(u16::MAX)
        || label.is_empty()
        || label.len() > 4096
        || label.contains('\0')
        || frame_milliseconds(start, rate) != Some(binding.golden_sample_start_ms)
        || frame_milliseconds(frames, rate) != Some(binding.golden_sample_duration_ms)
    {
        return Err(invalid("黄金样本元数据与当前输入或分析窗口不一致"));
    }
    Ok([
        path.to_owned().into(),
        label.to_owned().into(),
        (binding.golden_sample_source_channel as i64).into(),
        (start as i64).into(),
        (frames as i64).into(),
        (binding.golden_sample_start_ms as i64).into(),
        (binding.golden_sample_duration_ms as i64).into(),
        f64::from(rate).into(),
    ])
}

fn frame_milliseconds(frames: u64, rate: u32) -> Option<u64> {
    let ms = (frames as f64 * 1000.0 / f64::from(rate)).round_ties_even();
    (ms.is_finite() && ms <= MAX_SAFE_INTEGER as f64).then_some(ms as u64)
}

fn load_snapshot(conn: &Connection, config_id: i64) -> Result<Snapshot> {
    if config_id <= 0 {
        return Err(invalid("配置 ID 无效"));
    }
    let mut budget = MAX_READ_BYTES;
    let config = read_rows(
        conn,
        CONFIG,
        CONFIG_FIELDS,
        "config_id",
        config_id,
        1,
        &mut budget,
    )?
    .pop()
    .ok_or_else(|| ("NOT_FOUND", "配置不存在或已被删除".into()))?;
    let config_generation = ConfigIdHistory::read(conn)
        .and_then(|history| history.generation(config_id))
        .map_err(db_error)?;
    let develop = database::uses_managed_audio_input(conn).map_err(db_error)?;
    let channel_fields: Vec<_> = ["channel_config_id", "channel_index", "config_id"]
        .into_iter()
        .chain(BINDING_FIELDS.iter().copied())
        .chain(POLICY_FIELDS.iter().copied())
        .collect();
    let mut rows = BTreeMap::new();
    for row in read_rows(
        conn,
        CHANNEL,
        &channel_fields,
        "config_id",
        config_id,
        4096,
        &mut budget,
    )? {
        let index = exact_integer(&row["channel_index"])
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| ("INVALID_SCHEMA", "配置通道索引无效".into()))?;
        if rows.insert(index, row).is_some() {
            return Err(("INVALID_SCHEMA", "配置中存在重复通道".into()));
        }
    }
    let saved_selection = match &config["selected_channels"] {
        SqlValue::Blob(bytes) => std::str::from_utf8(bytes)
            .map(|text| json!(text))
            .map_err(|_| invalid("输入通道列表不是有效 UTF-8"))?,
        value => sql_json(value),
    };
    // Reuse the legacy channel inference for configurations saved before
    // explicit selected_channels, without loading unrelated channel settings.
    let selection = normalize_config(
        &json!({"config":{"selected_channels":saved_selection},
        "channels":rows.keys().map(|&index| json!({"channel_index":index})).collect::<Vec<_>>() }),
        Some(0),
    )
    .map_err(invalid)?;
    let mut selected = Vec::new();
    for value in selection["selected_channels"]
        .as_array()
        .ok_or_else(|| invalid("输入通道列表无效"))?
    {
        let index = value
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| invalid("输入通道索引无效"))?;
        if selected.contains(&index) {
            return Err(invalid("输入通道索引重复"));
        }
        selected.push(index);
    }
    let hardware_id = exact_integer(&config["input_hardware_device_id"]).filter(|&value| value > 0);
    let hardware = match hardware_id {
        Some(id) if develop => {
            develop_managed_inputs::read_by_hardware_id(conn, id)?.map(|asset| {
                BTreeMap::from([
                    (
                        "hardware_revision",
                        asset.hardware_revision.to_string().into(),
                    ),
                    (
                        "stable_backend_uid",
                        asset
                            .stable_backend_uid
                            .map_or(SqlValue::Null, SqlValue::from),
                    ),
                    ("device_name", asset.descriptor.device_name.into()),
                    ("hostapi", asset.descriptor.hostapi_name.into()),
                    ("samplerate", asset.descriptor.sample_rate_hz.into()),
                    (
                        "channel_count",
                        i64::from(asset.descriptor.input_channels).into(),
                    ),
                ])
            })
        }
        Some(id) => read_rows(
            conn,
            HARDWARE,
            HARDWARE_FIELDS,
            "hardware_id",
            id,
            1,
            &mut budget,
        )?
        .pop(),
        None => None,
    };
    let rate = sample_rate(&config["input_device_samplerate"]);
    let compatible_input = match (&config["input_hardware_device_id"], hardware.as_ref()) {
        (SqlValue::Null, _) => !develop,
        (_, Some(device)) => {
            sample_rate(&device["samplerate"]) == rate
                && exact_integer(&device["channel_count"])
                    .is_some_and(|count| selected.iter().all(|&index| i64::from(index) < count))
        }
        _ => false,
    };
    // Develop requires a persisted managed descriptor for the target geometry.
    // A retired input may still have a saved channel binding to inspect or clear.
    let rate = rate.filter(|_| !develop || compatible_input);
    let lengths = rate.filter(|_| compatible_input).and_then(|rate| {
        let duration = number(&config["record_duration"]).filter(|value| *value > 0.0)?;
        let analysis = number(&config["analysis_duration"])?;
        let offset = if config["analysis_window_offset_ms"] == SqlValue::Null {
            0
        } else {
            exact_integer(&config["analysis_window_offset_ms"])?
        };
        golden_frame_options(
            &json!({"record_duration":duration, "analysis_duration":analysis, "analysis_window_offset_ms":offset}),
            rate,
        )
        .ok()
        .filter(|lengths| lengths.preferred() <= MAX_SAFE_INTEGER)
    });
    Ok(Snapshot {
        config_id,
        config_generation,
        develop,
        config,
        hardware,
        rows,
        selected,
        sample_rate: rate,
        lengths,
    })
}

fn table_columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>> {
    let mut statement = conn
        .prepare(&format!("PRAGMA main.table_info({table})"))
        .map_err(db_error)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_error)?
        .collect::<std::result::Result<BTreeSet<_>, _>>()
        .map_err(db_error)?;
    if columns.is_empty() {
        return Err(("INVALID_SCHEMA", format!("旧库缺少配置表 {table}")));
    }
    Ok(columns)
}

fn read_rows(
    conn: &Connection,
    table: &str,
    fields: &[&'static str],
    key: &str,
    id: i64,
    max_rows: usize,
    remaining: &mut usize,
) -> Result<Vec<RawRow>> {
    let columns = table_columns(conn, table)?;
    if !columns.contains(key) {
        return Err(("INVALID_SCHEMA", format!("配置表 {table} 缺少字段 {key}")));
    }
    let projection = fields
        .iter()
        .map(|&name| {
            if columns.contains(name) {
                format!("\"{name}\"")
            } else {
                "NULL".to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT {projection} FROM main.{table} WHERE {key}=?1 LIMIT {}",
        max_rows + 1
    );
    let mut statement = conn.prepare(&sql).map_err(db_error)?;
    let mut reader = statement.query([id]).map_err(db_error)?;
    let mut rows = Vec::new();
    while let Some(row) = reader.next().map_err(db_error)? {
        if rows.len() == max_rows {
            return Err(("INVALID_SCHEMA", format!("配置表 {table} 的记录重复或过多")));
        }
        let mut values = BTreeMap::new();
        for (index, &name) in fields.iter().enumerate() {
            let value = row.get_ref(index).map_err(db_error)?;
            let bytes = match value {
                ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.len(),
                _ => 8,
            };
            *remaining = remaining
                .checked_sub(bytes + 32)
                .ok_or_else(|| invalid("黄金样本配置过大"))?;
            let value = match value {
                ValueRef::Text(bytes) => std::str::from_utf8(bytes)
                    .map(|text| SqlValue::Text(text.to_owned()))
                    .map_err(|_| invalid("黄金样本配置包含无效 UTF-8 文本"))?,
                other => SqlValue::from(other),
            };
            values.insert(name, value);
        }
        rows.push(values);
    }
    Ok(rows)
}

fn hash_row(hash: &mut Sha256, row: Option<&RawRow>) {
    let Some(row) = row else {
        hash.update([0]);
        return;
    };
    hash.update([1]);
    hash.update((row.len() as u64).to_le_bytes());
    for (key, value) in row {
        hash_bytes(hash, key.as_bytes());
        match value {
            SqlValue::Null => hash.update([0]),
            SqlValue::Integer(value) => {
                hash.update([1]);
                hash.update(value.to_le_bytes());
            }
            SqlValue::Real(value) => {
                hash.update([2]);
                hash.update(value.to_bits().to_le_bytes());
            }
            SqlValue::Text(value) => {
                hash.update([3]);
                hash_bytes(hash, value.as_bytes());
            }
            SqlValue::Blob(value) => {
                hash.update([4]);
                hash_bytes(hash, value);
            }
        }
    }
}

fn hash_bytes(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn same_sql_value(before: &SqlValue, after: &SqlValue) -> bool {
    match (before, after) {
        (SqlValue::Integer(int), SqlValue::Real(real))
        | (SqlValue::Real(real), SqlValue::Integer(int)) => {
            int.unsigned_abs() <= MAX_SAFE_INTEGER && *real == *int as f64
        }
        _ => before == after,
    }
}

fn text(value: &SqlValue) -> Option<&str> {
    match value {
        SqlValue::Text(text) => Some(text.as_str()),
        SqlValue::Blob(bytes) => std::str::from_utf8(bytes).ok(),
        _ => None,
    }
    .map(str::trim)
    .filter(|text| !text.is_empty() && !text.contains('\0'))
}

fn number(value: &SqlValue) -> Option<f64> {
    match value {
        SqlValue::Integer(value) => Some(*value as f64),
        SqlValue::Real(value) => Some(*value),
        _ => text(value)?.parse().ok(),
    }
    .filter(|value| value.is_finite())
}

fn exact_integer(value: &SqlValue) -> Option<i64> {
    match value {
        SqlValue::Integer(value) => Some(*value),
        SqlValue::Real(value)
            if value.is_finite() && *value >= i64::MIN as f64 && *value < -(i64::MIN as f64) =>
        {
            Some(*value as i64)
        }
        _ => text(value)?.parse().ok(),
    }
}

fn nonnegative(value: &SqlValue) -> Option<u64> {
    exact_integer(value)
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value <= MAX_SAFE_INTEGER)
}

fn sample_rate(value: &SqlValue) -> Option<u32> {
    number(value)
        .filter(|value| *value > 0.0 && value.fract() == 0.0 && *value <= f64::from(u32::MAX))
        .map(|value| value as u32)
}

fn truth(value: &SqlValue) -> bool {
    match value {
        SqlValue::Null => false,
        SqlValue::Integer(value) => *value != 0,
        SqlValue::Real(value) => *value != 0.0,
        SqlValue::Text(value) => !value.is_empty(),
        SqlValue::Blob(value) => !value.is_empty(),
    }
}

fn sql_json(value: &SqlValue) -> Value {
    match value {
        SqlValue::Null | SqlValue::Blob(_) => Value::Null,
        SqlValue::Integer(value) => json!(value),
        SqlValue::Real(value) => json!(value),
        SqlValue::Text(value) => json!(value),
    }
}

fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> Error {
    ("DATABASE_ERROR", format!("黄金样本配置操作失败：{error}"))
}

fn side_effect() -> Error {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "保存黄金样本时发生额外配置修改，已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_managed_inputs::{encode_calibration_json, CalibrationChannel};
    use jingchen_backend::{
        config_id_history::record_deletion,
        config_read,
        develop_goldens::DevelopGoldens,
        golden_assets::GoldenSource,
        record_analysis::analysis_window_frames,
        wav_store::{FinishMode, WavOutcome, WavSpec, WavStore},
    };

    fn fixture(label_type: &str) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        create_fixture(&conn, label_type);
        conn
    }

    fn create_fixture(conn: &Connection, label_type: &str) {
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE allowed_label(name TEXT PRIMARY KEY);
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT,
                created_time TEXT, updated_time TEXT, record_duration REAL,
                analysis_duration REAL, analysis_window_offset_ms INTEGER, input_device_samplerate REAL,
                input_hardware_device_id INTEGER, selected_channels TEXT);
             CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY, created_time TEXT,
                device_name TEXT, hostapi TEXT, samplerate REAL, channel_count INTEGER);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,
                config_id INTEGER NOT NULL, channel_index INTEGER NOT NULL,
                fft_nfft INTEGER NOT NULL, spl_weighting TEXT NOT NULL,
                fft_band_limits TEXT NOT NULL, oct_band_limits TEXT NOT NULL, stft_score_enabled INTEGER NOT NULL,
                golden_sample_path TEXT, golden_sample_label {label_type},
                golden_sample_source_channel INTEGER, golden_sample_start_sample INTEGER,
                golden_sample_num_samples INTEGER, golden_sample_start_ms INTEGER,
                golden_sample_duration_ms INTEGER, golden_sample_sample_rate REAL,
                fft_golden_mode TEXT NOT NULL, fft_show_golden_overlay INTEGER NOT NULL,
                oct_golden_mode TEXT NOT NULL, oct_show_golden_overlay INTEGER NOT NULL,
                UNIQUE(config_id, channel_index));
             INSERT INTO test_config_table VALUES(1,'设备','created','updated',5,0.10011,1,44100,7,'[3,0]');
             INSERT INTO input_hardware_table VALUES(7,'created','input','Windows WASAPI',44100,4);"
        )).unwrap();
    }

    fn develop_fixture(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        create_fixture(&conn, "TEXT");
        conn.execute_batch(
            "CREATE TABLE test_config_ai_binding_table(config_id INTEGER PRIMARY KEY);
             CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
             CREATE TABLE managed_audio_input_table(
                hardware_id INTEGER PRIMARY KEY AUTOINCREMENT, alias TEXT NOT NULL UNIQUE,
                hardware_revision INTEGER NOT NULL, stable_backend_uid TEXT UNIQUE,
                descriptor_device_name TEXT NOT NULL, descriptor_hostapi_name TEXT NOT NULL,
                descriptor_sample_rate_hz REAL NOT NULL, descriptor_input_channels INTEGER NOT NULL,
                calibration_revision INTEGER NOT NULL, calibration_json TEXT NOT NULL);
             UPDATE test_config_table SET input_device_samplerate=48000 WHERE config_id=1;",
        )
        .unwrap();
        let channels = (0..4)
            .map(|channel_index| CalibrationChannel {
                channel_index,
                trusted: false,
                channel_calibration_revision: 0,
                correction_db: None,
                standard_spl: None,
            })
            .collect::<Vec<_>>();
        conn.execute(
            "INSERT INTO managed_audio_input_table VALUES
             (7,'managed',11,'persisted-backend-uid','managed A','Windows WASAPI',48000,4,0,?1)",
            [encode_calibration_json(&channels)],
        )
        .unwrap();
        conn
    }

    #[test]
    fn develop_golden_rechecks_managed_geometry_and_config_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.db");
        let mut conn = develop_fixture(&path);
        let read = database::open_configuration(&path, true).unwrap();
        let before = inspect(&read, 1).unwrap();
        assert_eq!(before.sample_rate, Some(48_000));
        assert_eq!(before.analysis_frames, Some(4805));

        conn.execute(
            "UPDATE managed_audio_input_table SET hardware_revision=12 WHERE hardware_id=7",
            [],
        )
        .unwrap();
        let result = update(
            &mut conn,
            1,
            3,
            &before.channels[0].revision,
            delta(),
            BindingChange::Keep,
        );
        assert_eq!(result.unwrap_err().0, "STALE_CONFIG");
        let refreshed = inspect(&read, 1).unwrap();
        let tx = conn.transaction().unwrap();
        record_deletion(&tx, 1).unwrap();
        tx.commit().unwrap();
        let result = update(
            &mut conn,
            1,
            3,
            &refreshed.channels[0].revision,
            delta(),
            BindingChange::Keep,
        );
        assert_eq!(result.unwrap_err().0, "STALE_CONFIG");

        conn.execute(
            "UPDATE test_config_table SET input_device_samplerate=44100",
            [],
        )
        .unwrap();
        let mismatched = inspect(&read, 1).unwrap();
        assert_eq!(mismatched.sample_rate, None);
        assert_eq!(mismatched.analysis_frames, None);
        conn.execute(
            "DELETE FROM managed_audio_input_table WHERE hardware_id=7",
            [],
        )
        .unwrap();
        let missing = inspect(&read, 1).unwrap();
        assert_eq!(missing.sample_rate, None);
        assert_eq!(missing.analysis_frames, None);
        assert!(missing.channels[0].binding.is_none());
    }

    #[test]
    fn develop_golden_rebinding_and_clear_preserve_frozen_wav() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("settings.db");
        drop(develop_fixture(&db_path));
        let mut conn = database::open_configuration(&db_path, false).unwrap();
        conn.execute("UPDATE test_config_table SET selected_channels='[3]'", [])
            .unwrap();
        let root = dir.path().join("golden_samples");
        let source_path = dir.path().join("source.wav");
        let mut source_writer = WavStore::create_new(
            &source_path,
            WavSpec {
                sample_rate: 48_000,
                channels: 2,
                expected_frames: 5000,
            },
        )
        .unwrap();
        source_writer.append(&[0.25; 10_000]).unwrap();
        assert_eq!(
            source_writer.finish(FinishMode::Complete).outcome,
            WavOutcome::Complete
        );
        drop(source_writer);
        let mut source = GoldenSource::open(&source_path).unwrap();
        let replace = |conn: &mut Connection, source: &mut GoldenSource, start, label| {
            let config = inspect(conn, 1).unwrap();
            let asset = source
                .extract(
                    1,
                    start,
                    config.analysis_frames.unwrap(),
                    config.sample_rate.unwrap(),
                    Some(label),
                )
                .unwrap()
                .publish(&root, 1, 3)
                .unwrap();
            let binding = asset.binding();
            assert_eq!(binding.golden_sample_source_channel, 1);
            update(
                conn,
                1,
                3,
                &config.channels[0].revision,
                delta(),
                BindingChange::Replace(&binding),
            )
            .unwrap()
        };
        let saved = replace(&mut conn, &mut source, 0, "original");
        let raw = config_read::get_config(&conn, 1).unwrap();
        let frozen = normalize_config(&raw, Some(4)).unwrap();
        let window = analysis_window_frames(&frozen, 48_000, 240_000).unwrap();
        let frames = window.end - window.start;
        let old_path = saved.binding.unwrap().path.unwrap();
        let hashes = DevelopGoldens::freeze(&root, &frozen, &[3], 48_000, frames, &|| false)
            .unwrap()
            .evidence()
            .clone();
        assert_eq!(hashes.references.len(), 1);
        assert_eq!(hashes.references[0].channel_index, 3);
        let newer = replace(&mut conn, &mut source, 50, "new");
        let new_path = newer.binding.unwrap().path.unwrap();
        assert_ne!(new_path, old_path);
        let cleared = update(
            &mut conn,
            1,
            3,
            &newer.revision,
            GoldenPolicy::default(),
            BindingChange::Clear,
        )
        .unwrap();
        assert!(cleared.binding.is_none());
        assert!(new_path.is_file());
        let reopened =
            DevelopGoldens::reopen(&root, &frozen, &[3], 48_000, frames, &hashes, &|| false)
                .unwrap();
        assert_eq!(reopened.evidence(), &hashes);
    }

    fn binding() -> GoldenBinding {
        GoldenBinding {
            golden_sample_path: std::env::temp_dir().join("known-synced-golden.wav"),
            golden_sample_label: "测试黄金样本".into(),
            golden_sample_source_channel: 0,
            golden_sample_start_sample: 882,
            golden_sample_num_samples: 4414,
            golden_sample_start_ms: 20,
            golden_sample_duration_ms: 100,
            golden_sample_sample_rate: 44_100,
        }
    }

    fn delta() -> GoldenPolicy {
        GoldenPolicy {
            fft_mode: GoldenMode::Delta,
            ..GoldenPolicy::default()
        }
    }

    #[test]
    fn missing_channel_row_uses_legacy_defaults_and_accepts_both_reference_lengths() {
        let mut conn = fixture("TEXT");
        let initial = inspect(&conn, 1).unwrap();
        assert_eq!(initial.sample_rate, Some(44_100));
        assert_eq!(initial.analysis_frames, Some(4415));
        // A reference cropped using the previous Rust endpoint rule still works.
        assert_eq!(
            initial
                .channels
                .iter()
                .map(|channel| channel.channel_index)
                .collect::<Vec<_>>(),
            [3, 0]
        );
        assert!(initial.channels[0].binding.is_none());
        let binding = binding();
        let saved = update(
            &mut conn,
            1,
            3,
            &initial.channels[0].revision,
            delta(),
            BindingChange::Replace(&binding),
        )
        .unwrap();
        assert_eq!(saved.policy, delta());
        assert_ne!(saved.revision, initial.channels[0].revision);
        assert_eq!(
            saved.binding.as_ref().unwrap().path.as_ref(),
            Some(&binding.golden_sample_path)
        );
        assert!(serde_json::to_value(&saved).unwrap()["binding"]
            .get("path")
            .is_none());
        let defaults: (i64, String, String, bool) = conn.query_row(
            "SELECT fft_nfft,spl_weighting,fft_band_limits,stft_score_enabled FROM channel_config_table",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(defaults, (4096, "A".into(), "[]".into(), true));
        assert!(inspect(&conn, 1).unwrap().channels[1].binding.is_none());
    }

    #[test]
    fn stale_timing_hardware_and_binding_revisions_do_not_write() {
        let mut conn = fixture("TEXT");
        let initial = inspect(&conn, 1).unwrap();
        let binding = binding();
        conn.execute(
            "UPDATE test_config_table SET analysis_window_offset_ms=2 WHERE config_id=1",
            [],
        )
        .unwrap();
        assert_eq!(
            update(
                &mut conn,
                1,
                3,
                &initial.channels[0].revision,
                delta(),
                BindingChange::Replace(&binding)
            )
            .unwrap_err()
            .0,
            "STALE_CONFIG"
        );
        let new_timing = inspect(&conn, 1).unwrap();
        conn.execute(
            "UPDATE input_hardware_table SET samplerate=48000 WHERE hardware_id=7",
            [],
        )
        .unwrap();
        assert_eq!(
            update(
                &mut conn,
                1,
                3,
                &new_timing.channels[0].revision,
                delta(),
                BindingChange::Replace(&binding)
            )
            .unwrap_err()
            .0,
            "STALE_CONFIG"
        );
        let mismatched = inspect(&conn, 1).unwrap();
        assert!(mismatched.analysis_frames.is_none());
        assert_eq!(
            update(
                &mut conn,
                1,
                3,
                &mismatched.channels[0].revision,
                delta(),
                BindingChange::Replace(&binding)
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
        assert!(inspect(&conn, 1).unwrap().channels[0].binding.is_none());
    }

    #[test]
    fn clear_preserves_curve_scales_and_disables_overlays_until_rebind() {
        let mut conn = fixture("TEXT");
        let initial = inspect(&conn, 1).unwrap();
        let assets = tempfile::tempdir().unwrap();
        let mut binding = binding();
        binding.golden_sample_path = assets.path().join("saved.wav");
        std::fs::write(&binding.golden_sample_path, b"existing sample bytes").unwrap();
        let first = update(
            &mut conn,
            1,
            3,
            &initial.channels[0].revision,
            delta(),
            BindingChange::Replace(&binding),
        )
        .unwrap();
        let second = update(
            &mut conn,
            1,
            0,
            &initial.channels[1].revision,
            delta(),
            BindingChange::Replace(&binding),
        )
        .unwrap();
        let fft_limits = r#"[{"freq":100,"upper":6}]"#;
        let oct_limits = r#"[{"freq":125,"upper":2}]"#;
        conn.execute(
            "UPDATE channel_config_table SET fft_nfft=8192,fft_band_limits=?1,oct_band_limits=?2 WHERE channel_index=3",
            [fft_limits, oct_limits],
        )
        .unwrap();
        let policy = GoldenPolicy {
            fft_mode: GoldenMode::Delta,
            octave_mode: GoldenMode::Absolute,
            octave_overlay: true,
            ..GoldenPolicy::default()
        };
        let kept = update(
            &mut conn,
            1,
            3,
            &first.revision,
            policy,
            BindingChange::Keep,
        )
        .unwrap();
        assert_eq!(kept.binding.unwrap().frames, Some(4414));
        assert_eq!(kept.policy, policy);
        let cleared = update(
            &mut conn,
            1,
            3,
            &kept.revision,
            GoldenPolicy::default(),
            BindingChange::Clear,
        )
        .unwrap();
        assert!(cleared.binding.is_none());
        assert_eq!(
            cleared.policy,
            GoldenPolicy {
                octave_overlay: false,
                ..policy
            }
        );
        let saved_curves: (i64, String, String) = conn
            .query_row(
                "SELECT fft_nfft,fft_band_limits,oct_band_limits FROM channel_config_table WHERE channel_index=3",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(saved_curves, (8192, fft_limits.into(), oct_limits.into()));
        assert_eq!(
            std::fs::read(&binding.golden_sample_path).unwrap(),
            b"existing sample bytes"
        );
        assert_eq!(
            inspect(&conn, 1).unwrap().channels[1].revision,
            second.revision
        );
    }

    #[test]
    fn side_effects_and_commit_errors_preserve_the_prior_binding() {
        let mut conn = fixture("TEXT REFERENCES allowed_label(name) DEFERRABLE INITIALLY DEFERRED");
        let original = binding();
        conn.execute(
            "INSERT INTO allowed_label VALUES(?1)",
            [&original.golden_sample_label],
        )
        .unwrap();
        let initial = inspect(&conn, 1).unwrap();
        let saved = update(
            &mut conn,
            1,
            3,
            &initial.channels[0].revision,
            delta(),
            BindingChange::Replace(&original),
        )
        .unwrap();
        conn.execute_batch("CREATE TRIGGER touches_config AFTER UPDATE ON channel_config_table BEGIN UPDATE test_config_table SET config_name='unexpected'; END").unwrap();
        let error = update(
            &mut conn,
            1,
            3,
            &saved.revision,
            delta(),
            BindingChange::Clear,
        )
        .unwrap_err();
        assert_eq!(error.0, "UNEXPECTED_SIDE_EFFECT");
        assert_eq!(
            inspect(&conn, 1).unwrap().channels[0].revision,
            saved.revision
        );
        conn.execute_batch("DROP TRIGGER touches_config").unwrap();
        let mut replacement = original;
        replacement.golden_sample_label = "不满足延迟外键约束".into();
        let error = update(
            &mut conn,
            1,
            3,
            &saved.revision,
            delta(),
            BindingChange::Replace(&replacement),
        )
        .unwrap_err();
        assert_eq!(error.0, "COMMIT_UNCERTAIN");
        assert_eq!(
            inspect(&conn, 1).unwrap().channels[0].revision,
            saved.revision
        );
    }
}
