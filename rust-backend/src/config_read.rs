//! Read-only inspection of configuration rows and related hardware.
//! `get_config` preserves raw SQLite values; the consistent snapshot API also
//! provides a separately normalized view after its read transaction ends.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::{types::ValueRef, Connection, Row, ToSql, Transaction};
use serde_json::{json, Map, Number, Value};

const MAX_JSON_BUDGET: usize = 4 * 1024 * 1024;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
// A full DNS host name can include a final dot. IP literals are shorter.
pub const MAX_CAPTURE_METER_HOST_BYTES: usize = 254;
const MAX_OPTIONAL_METER_CELL_BYTES: usize = 4096;
const CAPTURE_CONFIG_SQL: &str = "SELECT * FROM main.test_config_table WHERE config_id = ?1";

struct Budget {
    remaining: usize,
    bound_config_output: bool,
    bound_recording_monitor: bool,
    bound_dashboard_layout: bool,
    bound_optional_meter: bool,
}
impl Budget {
    fn new() -> Self {
        Self {
            remaining: MAX_JSON_BUDGET,
            bound_config_output: false,
            bound_recording_monitor: false,
            bound_dashboard_layout: false,
            bound_optional_meter: false,
        }
    }
    fn charge(&mut self, amount: usize) -> Result<(), String> {
        self.remaining = self
            .remaining
            .checked_sub(amount)
            .ok_or("配置详情过大，无法安全读取")?;
        Ok(())
    }
}

/// Return all stored columns from the configuration, ordered channel rows and
/// its optional AI binding in a single short SQLite read transaction.
/// Values that cannot be represented losslessly in ordinary JSON use tagged
/// objects: `$sqlite_blob_base64`, `$sqlite_text_base64`, `$sqlite_integer`,
/// and `$sqlite_real`. No normalization, migration or writes are performed.
pub fn get_config(conn: &Connection, config_id: i64) -> Result<Value, String> {
    get_config_impl(conn, config_id, || Ok(()))
}

/// Read the existing configuration without opening or committing the caller's transaction.
pub fn get_config_in_transaction(tx: &Transaction<'_>, config_id: i64) -> Result<Value, String> {
    if config_id <= 0 {
        return Err("配置 ID 无效".into());
    }
    read_config_rows(tx, config_id, &mut Budget::new(), || Ok(()))
}

/// Read the required capture configuration without loading an optional AI
/// binding. The capture caller can inspect that binding independently in the
/// same transaction so an unusable AI row cannot prevent audio acquisition.
pub fn get_capture_config_in_transaction(
    tx: &Transaction<'_>,
    config_id: i64,
) -> Result<Value, String> {
    if config_id <= 0 {
        return Err("配置 ID 无效".into());
    }
    let (config, channels) = read_capture_rows(tx, config_id, &mut Budget::new(), || Ok(()))?;
    Ok(json!({"config":config,"channels":channels}))
}

/// Isolate optional meter cells from the required develop audio snapshot.
/// Both reads use the caller's frozen database view, but only the required
/// config and channels can prevent capture.
pub fn get_develop_capture_config_in_transaction(
    tx: &Transaction<'_>,
    config_id: i64,
) -> Result<(Value, Result<Value, String>), String> {
    use crate::legacy_channel::{field, peewee_integer};

    if config_id <= 0 {
        return Err("配置 ID 无效".into());
    }
    let mut budget = Budget::new();
    budget.bound_optional_meter = true;
    let (mut config, channels) = read_capture_rows(tx, config_id, &mut budget, || Ok(()))?;
    let row = config.as_object_mut().expect("SQLite config row");
    if row.contains_key("plc_id")
        && !field(row, "plc_id", Value::Null)
            .and_then(peewee_integer)
            .is_ok_and(|value| value.as_i64().is_some())
    {
        row.insert("plc_id".into(), Value::Null);
    }
    Ok((json!({"config":config,"channels":channels}), read_optional_meter(tx, config_id)))
}

fn read_optional_meter(tx: &Transaction<'_>, config_id: i64) -> Result<Value, String> {
    let shape = tx.prepare(CAPTURE_CONFIG_SQL)
        .map_err(|error| format!("配置结构读取失败：{error}"))?;
    let names = shape.column_names();
    if !names.iter().any(|name| name.starts_with("current_meter_")) {
        return Ok(json!({}));
    }
    let fields = names.into_iter()
        .filter(|name| *name == "plc_id" || name.starts_with("current_meter_"))
        .map(|name| {
            let column = quoted_column(name);
            // Use a tagged (invalid) value rather than turning an oversized
            // cell into a NULL that would silently select a legacy default.
            format!("CASE WHEN octet_length({column}) > {MAX_OPTIONAL_METER_CELL_BYTES} THEN X'' ELSE {column} END AS {column}")
        })
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT {fields} FROM main.test_config_table WHERE config_id = ?1");
    let mut meter = query_one(tx, &sql, config_id, &mut Budget::new())?
        .ok_or("配置不存在或已被删除")?;
    let row = meter.as_object_mut().expect("SQLite meter row");
    for (key, value) in row.iter_mut().filter(|(key, _)| key.starts_with("current_meter_")) {
        validate_meter_cell(key, value)?;
    }
    // Unlike the audio snapshot's legacy coercion, only SQLite integers
    // provide an exact PLC meter identity. Missing bindings are allowed
    // unless the meter is actually configured to read from a PLC.
    let plc_id = row.get("plc_id").and_then(|value| {
        value.as_i64().or_else(|| value.get("$sqlite_integer")?.as_str()?.parse::<i64>().ok())
    }).filter(|id| *id > 0);
    let settings = crate::legacy_config::normalize_current_meter(row)?;
    if settings["enabled"] == true && settings["source"] == "plc" && plc_id.is_none() {
        return Err("PLC 电流已启用，但 plc_id 不是有效的 PLC 整数 ID".into());
    }
    Ok(json!({"current_meter":settings,"plc_id":plc_id}))
}

fn validate_meter_cell(key: &str, value: &mut Value) -> Result<(), String> {
    use crate::legacy_channel::{float_value, peewee_integer, python_strip};

    let bad = || format!("电流表字段 {key} 无效或超限");
    let raw_text = value.as_str();
    if key == "current_meter_host" && raw_text.is_some_and(|host| {
        host.len() > MAX_CAPTURE_METER_HOST_BYTES || host.chars().any(char::is_control)
    }) {
        return Err(bad());
    }
    let text = raw_text.map(python_strip);
    if value.is_null() || text == Some("") {
        *value = Value::Null;
        return Ok(());
    }
    if value.is_object() {
        return Err(bad());
    }
    let choices: &[&str] = match key {
        "current_meter_enabled" => {
            // A textual zero/false must not become truthy during legacy normalization.
            *value = match (value.as_f64(), text.map(str::to_ascii_lowercase).as_deref()) {
                (Some(0.0), _) | (_, Some("0" | "false")) => Value::Bool(false),
                (Some(1.0), _) | (_, Some("1" | "true")) => Value::Bool(true),
                _ => return Err(bad()),
            };
            return Ok(());
        }
        "current_meter_host" => return text.map(|_| ()).ok_or_else(bad),
        "current_meter_source" => &["modbus_tcp", "plc"],
        "current_meter_register_type" => &["holding", "input"],
        "current_meter_data_type" => &["uint16", "int16", "uint32", "int32", "float32"],
        "current_meter_byte_order" | "current_meter_word_order" => &["big", "little"],
        "current_meter_scale" | "current_meter_offset" => {
            return float_value(value).ok().flatten().filter(|value| value.is_finite())
                .map(|_| ()).ok_or_else(bad);
        }
        "current_meter_port" | "current_meter_unit_id" | "current_meter_register_address"
        | "current_meter_register_count" | "current_meter_poll_interval_ms" | "current_meter_timeout_ms" => {
            if value.as_f64().is_some_and(|number| number.fract() != 0.0)
                || !peewee_integer(value.clone()).is_ok_and(|number| number.as_i64().is_some())
            {
                return Err(bad());
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    text.filter(|text| choices.iter().any(|choice| text.eq_ignore_ascii_case(choice)))
        .map(|_| ()).ok_or_else(bad)
}

/// Capture just the local registry rows referenced by an import for version comparison.
pub fn get_import_dependencies_in_transaction(
    tx: &Transaction<'_>,
    hardware_id: Option<i64>,
    toolchain_id: Option<&str>,
) -> Result<(Option<Value>, Option<Value>), String> {
    let mut budget = Budget::new();
    let hardware = hardware_id
        .map(|id| {
            query_one(
                tx,
                "SELECT * FROM main.input_hardware_table WHERE hardware_id = ?1",
                id,
                &mut budget,
            )
        })
        .transpose()?
        .flatten();
    let toolchain = toolchain_id
        .map(|id| {
            query_one(
                tx,
                "SELECT * FROM main.ai_toolchain_table WHERE toolchain_id = ?1 COLLATE BINARY",
                id,
                &mut budget,
            )
        })
        .transpose()?
        .flatten();
    Ok((hardware, toolchain))
}

fn get_config_impl(
    conn: &Connection,
    config_id: i64,
    after_header: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    if config_id <= 0 {
        return Err("配置 ID 无效".into());
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("无法读取配置：{e}"))?;
    let mut budget = Budget::new();
    let raw = read_config_rows(&tx, config_id, &mut budget, after_header)?;
    tx.commit().map_err(|e| format!("无法完成配置读取：{e}"))?;
    Ok(raw)
}

fn read_config_rows(
    tx: &Transaction<'_>,
    config_id: i64,
    budget: &mut Budget,
    after_header: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    let (config, channels) = read_capture_rows(tx, config_id, budget, after_header)?;
    let binding = query_one(
        tx,
        "SELECT * FROM main.test_config_ai_binding_table WHERE config_id = ?1",
        config_id,
        budget,
    )?;
    Ok(json!({"config":config,"channels":channels,"ai_binding":binding}))
}

fn read_capture_rows(
    tx: &Transaction<'_>,
    config_id: i64,
    budget: &mut Budget,
    after_header: impl FnOnce() -> Result<(), String>,
) -> Result<(Value, Vec<Value>), String> {
    let config_sql = if budget.bound_dashboard_layout || budget.bound_optional_meter {
        runtime_config_query(tx, CAPTURE_CONFIG_SQL, budget.bound_dashboard_layout, budget.bound_optional_meter)?
    } else {
        std::borrow::Cow::Borrowed(CAPTURE_CONFIG_SQL)
    };
    let config = query_one(
        tx,
        &config_sql,
        config_id,
        budget,
    )?
    .ok_or_else(|| "配置不存在或已被删除".to_string())?;
    budget.bound_config_output = false;
    budget.bound_dashboard_layout = false;
    budget.bound_optional_meter = false;
    after_header()?;
    let channels = query_all(tx, "SELECT * FROM main.channel_config_table WHERE config_id = ?1 ORDER BY channel_index, channel_config_id", config_id, budget)?;
    Ok((config, channels))
}

fn runtime_config_query<'a>(
    tx: &Transaction<'_>,
    source_sql: &'a str,
    bound_dashboard_layout: bool,
    bound_optional_meter: bool,
) -> Result<std::borrow::Cow<'a, str>, String> {
    // Read the current column metadata before projecting the row. A cached
    // SELECT can keep its old shape until stepped after a legacy ALTER TABLE.
    let shape = tx.prepare(source_sql)
        .map_err(|error| format!("配置结构读取失败：{error}"))?;
    let names = shape.column_names();
    if !bound_optional_meter && !names.contains(&"result_dashboard_layout") {
        return Ok(std::borrow::Cow::Borrowed(source_sql));
    }
    let fields = names.into_iter().map(|name| {
        let column = quoted_column(name);
        if bound_dashboard_layout && name == "result_dashboard_layout" {
            let limit = crate::dashboard_layout::MAX_PRESENTATION_BYTES;
            format!("CASE WHEN octet_length({column}) > {limit} THEN 0 ELSE {column} END AS {column}")
        } else if bound_optional_meter && name.starts_with("current_meter_") {
            format!("NULL AS {column}")
        } else if bound_optional_meter && name == "plc_id" {
            format!("CASE WHEN typeof({column})='integer' OR (typeof({column}) IN ('real','text') AND octet_length({column})<=32) THEN {column} END AS {column}")
        } else {
            column
        }
    }).collect::<Vec<_>>().join(",");
    Ok(std::borrow::Cow::Owned(format!("SELECT {fields} FROM main.test_config_table WHERE config_id = ?1")))
}

fn quoted_column(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Read one configuration, its channels, AI binding and relevant input
/// hardware from the same SQLite snapshot, then normalize after committing the
/// read transaction. `raw` retains the `get_config` shape with bounds on
/// optional presentation fields; `hardware`
/// contains the complete raw row, its source, and an explicit count status
/// (`recorded`, `missing_row`, or `unconfigured`). A missing row or unconfigured
/// singleton reproduces the legacy monitor
/// fallback as zero channels, without presenting that fallback as a real device
/// count. Invalid binding IDs or counts are reported instead of fabricated.
///
/// This is an inspection/preparation snapshot, not production recording
/// validation: it does not establish a live device, ownership, calibration,
/// trigger timing, or permission to start an acquisition.
pub fn get_consistent_config(conn: &Connection, config_id: i64) -> Result<Value, String> {
    get_consistent_config_impl(conn, config_id, || Ok(()))
}

/// Read the same snapshot as `get_consistent_config`, and run one additional
/// read-only inspection inside its SQLite transaction. The inspector receives
/// the validated optional managed hardware ID; the connection is the *same*
/// transaction and must not be committed, rolled back, or mutated by it.
/// The normalizer still runs only after the transaction has committed.
///
/// This is a transaction-scoping helper, not permission to start a device.
pub fn get_consistent_config_with<T, E>(
    conn: &Connection,
    config_id: i64,
    inspect: impl FnOnce(&Connection, Option<i64>) -> Result<T, E>,
) -> Result<(Value, T), E>
where
    E: From<String>,
{
    get_consistent_config_with_hooks(
        conn,
        config_id,
        || Ok(()),
        |tx, id, _| inspect(tx, id),
        false,
    )
}

/// Inspect the exact row while freezing a recording's optional peripherals.
/// Invalid current-meter fields remain available to the inspector and raw
/// snapshot. They cannot prevent normalization of the recording itself.
pub fn get_consistent_recording_config_with<T, E>(
    conn: &Connection,
    config_id: i64,
    inspect: impl FnOnce(&Connection, Option<i64>, &Map<String, Value>) -> Result<T, E>,
) -> Result<(Value, T), E>
where
    E: From<String>,
{
    let (mut snapshot, inspected) =
        get_consistent_config_with_hooks(conn, config_id, || Ok(()), inspect, true)?;
    materialize_steady_segments(&mut snapshot["normalized"])?;
    Ok((snapshot, inspected))
}

/// Materialize active settings only. Historical snapshots never call this.
/// A selected physical channel can exist without its own stored settings row.
pub fn materialize_steady_segments(config: &mut Value) -> Result<(), String> {
    let roles = crate::legacy_config::parse_config_channel_roles(config)?;
    let selected: std::collections::BTreeSet<_> = config["selected_channels"]
        .as_array()
        .ok_or("配置的选定通道无效")?
        .iter()
        .filter_map(Value::as_u64)
        .filter(|index| {
            !roles.vibration_channels.iter().any(|&ch| u64::from(ch) == *index)
        })
        .collect();
    let channels = config["channels"]
        .as_array_mut()
        .ok_or("配置的通道行无效")?;
    let mut missing = selected.clone();
    for channel in channels.iter_mut() {
        if let Some(index) = channel["channel_index"]
            .as_u64()
            .filter(|index| selected.contains(index))
        {
            crate::steady_segment::materialize_channel_config(channel)?;
            missing.remove(&index);
        }
    }
    for index in missing {
        let row = Map::from_iter([("channel_index".to_owned(), json!(index))]);
        let mut channel = crate::legacy_channel::normalize_channel(&row)?;
        crate::steady_segment::materialize_channel_config(&mut channel)?;
        channels.push(channel);
    }
    Ok(())
}

/// Read the recording configuration and its dependencies in the caller's
/// snapshot so several plans can be frozen together. Normalize after committing.
/// Oversized optional monitor values are represented as unusable.
pub fn read_recording_config_in_transaction<T, E>(
    tx: &Transaction<'_>,
    config_id: i64,
    inspect: impl FnOnce(&Connection, Option<i64>, &Map<String, Value>) -> Result<T, E>,
) -> Result<(ConsistentConfigSnapshot, T), E>
where
    E: From<String>,
{
    read_consistent_config(tx, config_id, || Ok(()), inspect, true, DashboardLayoutMode::Runtime)
}

pub(crate) fn read_package_config_in_transaction(
    tx: &Transaction<'_>,
    config_id: i64,
) -> Result<ConsistentConfigSnapshot, String> {
    read_consistent_config(tx, config_id, || Ok(()), |_, _, _| Ok(()), false, DashboardLayoutMode::Strict)
        .map(|(snapshot, ())| snapshot)
}

/// Owned configuration rows from one database read snapshot.
pub struct ConsistentConfigSnapshot {
    raw: Value,
    hardware_id: Option<i64>,
    hardware_row: Option<Value>,
    develop: bool,
}

#[derive(Clone, Copy)]
enum DashboardLayoutMode {
    Runtime,
    Strict,
}

impl ConsistentConfigSnapshot {
    pub fn ai_binding(&self) -> &Value {
        &self.raw["ai_binding"]
    }

    pub fn normalize_recording(self) -> Result<Value, String> {
        let mut snapshot = self.normalize(true, true, DashboardLayoutMode::Runtime)?;
        materialize_steady_segments(&mut snapshot["normalized"])?;
        Ok(snapshot)
    }

    pub(crate) fn normalize_package(self) -> Result<Value, String> {
        self.normalize(false, false, DashboardLayoutMode::Strict)
            .map(|mut value| value["normalized"].take())
    }

    fn normalize(self, meter_optional: bool, monitor_optional: bool, layout_mode: DashboardLayoutMode) -> Result<Value, String> {
        let Self {
            raw,
            hardware_id,
            hardware_row,
            develop,
        } = self;
        let config = raw["config"].as_object().ok_or("配置记录无效")?;
        let managed = hardware_id.is_some();
        let (count_status, count) = hardware_channel_count(managed, develop, hardware_row.as_ref())?;
        let channel_count = Some(count.unwrap_or(0));
        let mut projection = std::borrow::Cow::Borrowed(&raw);
        if monitor_optional {
            use crate::legacy_channel::{field, float_value, peewee_integer};
            let bad_channel = field(config, "monitor_channel_index", Value::Null)
                .and_then(peewee_integer)
                .is_err();
            let bad_gain = field(config, "monitor_gain_db", Value::Null)
                .and_then(|value| float_value(&value))
                .is_err();
            for (key, invalid) in [
                ("monitor_channel_index", bad_channel),
                ("monitor_gain_db", bad_gain),
            ] {
                if invalid {
                    // The live monitor uses the raw values. Only the
                    // normalized recording projection needs safe defaults.
                    projection.to_mut()["config"]
                        .as_object_mut()
                        .expect("checked config row")
                        .remove(key);
                }
            }
        }
        if !crate::audio_output::legacy_output_fields_usable(config) {
            let output_safe = projection.to_mut()["config"].as_object_mut().expect("checked config row");
            for field in crate::audio_output::LEGACY_OUTPUT_FIELDS {
                output_safe.remove(field);
            }
        } else if config.get("output_device_samplerate").and_then(Value::as_str)
            .is_some_and(|text| text.trim().is_empty())
        {
            projection.to_mut()["config"].as_object_mut().expect("checked config row")
                .remove("output_device_samplerate");
        }
        let normalize = match layout_mode {
            DashboardLayoutMode::Runtime => crate::legacy_config::normalize_runtime_config,
            DashboardLayoutMode::Strict => crate::legacy_config::normalize_package_config,
        };
        let mut normalized = match normalize(projection.as_ref(), channel_count) {
            Err(_)
                if meter_optional
                    && crate::legacy_config::normalize_current_meter(config).is_err() =>
            {
                projection.to_mut()["config"]
                    .as_object_mut()
                    .expect("checked config row")
                    .retain(|key, _| !key.starts_with("current_meter_"));
                normalize(projection.as_ref(), channel_count)
            }
            result => result,
        }
        .map_err(|error| format!("配置规范化失败：{error}"))?;
        if meter_optional {
            let host = &mut normalized["current_meter"]["host"];
            if host
                .as_str()
                .is_some_and(|host| host.len() > MAX_CAPTURE_METER_HOST_BYTES)
            {
                // The optional meter was inspected against the original value.
                // A dormant or invalid host must not exhaust the WAV reservation.
                *host = Value::String(String::new());
            }
        }
        Ok(json!({
            "raw": raw,
            "normalized": normalized,
            "hardware": {
                "source": if managed { "managed" } else { "legacy_singleton" },
                "requested_id": hardware_id.map(exact_integer),
                "channel_count_status": count_status,
                "channel_count": count.map(|count| exact_integer(count as i64)),
                "row": hardware_row,
            }
        }))
    }
}

fn get_consistent_config_impl(
    conn: &Connection,
    config_id: i64,
    after_header: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    get_consistent_config_with_hooks(conn, config_id, after_header, |_, _, _| Ok(()), false)
        .map(|(snapshot, ())| snapshot)
}

fn get_consistent_config_with_hooks<T, E>(
    conn: &Connection,
    config_id: i64,
    after_header: impl FnOnce() -> Result<(), String>,
    inspect: impl FnOnce(&Connection, Option<i64>, &Map<String, Value>) -> Result<T, E>,
    meter_optional: bool,
) -> Result<(Value, T), E>
where
    E: From<String>,
{
    if config_id <= 0 {
        return Err(E::from("配置 ID 无效".to_owned()));
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("无法读取配置：{e}"))?;
    let (snapshot, inspected) = read_consistent_config(&tx, config_id, after_header, inspect, false, DashboardLayoutMode::Runtime)?;
    // Legacy normalization must not extend the database read snapshot.
    tx.commit().map_err(|e| format!("无法完成配置读取：{e}"))?;
    Ok((snapshot.normalize(meter_optional, false, DashboardLayoutMode::Runtime)?, inspected))
}

fn read_consistent_config<T, E>(
    tx: &Transaction<'_>,
    config_id: i64,
    after_header: impl FnOnce() -> Result<(), String>,
    inspect: impl FnOnce(&Connection, Option<i64>, &Map<String, Value>) -> Result<T, E>,
    bound_recording_monitor: bool,
    layout_mode: DashboardLayoutMode,
) -> Result<(ConsistentConfigSnapshot, T), E>
where
    E: From<String>,
{
    if config_id <= 0 {
        return Err(E::from("配置 ID 无效".to_owned()));
    }
    let mut budget = Budget::new();
    budget.bound_config_output = true;
    budget.bound_recording_monitor = bound_recording_monitor;
    budget.bound_dashboard_layout = matches!(layout_mode, DashboardLayoutMode::Runtime);
    let raw = read_config_rows(tx, config_id, &mut budget, after_header)?;
    let config = raw["config"]
        .as_object()
        .ok_or_else(|| "配置记录无效".to_owned())?;
    let hardware_id = crate::legacy_channel::peewee_integer(
        crate::legacy_channel::field(config, "input_hardware_device_id", Value::Null)
            .map_err(|e| format!("输入硬件绑定无效：{e}"))?,
    )
    .map_err(|e| format!("输入硬件绑定无效：{e}"))?;
    let id = if hardware_id.is_null() {
        None
    } else {
        Some(
            hardware_id
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| "输入硬件绑定无效".to_owned())?,
        )
    };
    let inspected = inspect(tx, id, config)?;
    let develop = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='managed_audio_input_table')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("配置结构读取失败：{error}"))?;
    let row = match (develop, id) {
        (true, Some(id)) => query_one(
            tx,
            "SELECT * FROM main.managed_audio_input_table WHERE hardware_id = ?1",
            id,
            &mut budget,
        )?,
        (true, None) => None,
        (false, Some(id)) => query_one(
            tx,
            "SELECT * FROM input_hardware_table WHERE hardware_id = ?1",
            id,
            &mut budget,
        )?,
        (false, None) => query_one(
            tx,
            "SELECT * FROM device_table WHERE id = ?1",
            1,
            &mut budget,
        )?,
    };
    Ok((
        ConsistentConfigSnapshot {
            raw,
            hardware_id: id,
            hardware_row: row,
            develop,
        },
        inspected,
    ))
}

fn exact_integer(value: i64) -> Value {
    if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
        json!(value)
    } else {
        json!({"$sqlite_integer":value.to_string()})
    }
}

// The legacy singleton uses a Peewee TextField while a managed device uses an
// IntegerField. The result is used only for the old monitor fallback; absence
// remains explicit in the returned hardware status and raw row.
fn hardware_channel_count(
    managed: bool,
    develop: bool,
    row: Option<&Value>,
) -> Result<(&'static str, Option<usize>), String> {
    let Some(row) = row else {
        return Ok(("missing_row", None));
    };
    let row = row.as_object().ok_or("输入硬件记录无效")?;
    let key = match (managed, develop) {
        (true, true) => "descriptor_input_channels",
        (true, false) => "channel_count",
        (false, _) => "input_channel_count",
    };
    let value = if managed {
        crate::legacy_channel::field(row, key, Value::Null)
    } else {
        crate::legacy_channel::json_storage_field(row, key, Value::Null)
    }
    .map_err(|error| format!("输入硬件通道数无效：{error}"))?;
    if value.is_null() && !managed {
        return Ok(("unconfigured", None));
    }
    // Peewee converts a legacy singleton TextField to text before int().
    // SQLite's normal TEXT affinity already returns text; conversion here
    // preserves that behavior even for unusual legacy schema affinities.
    let value = if !managed && value.is_number() {
        Value::String(value.to_string())
    } else {
        value
    };
    let value = crate::legacy_channel::peewee_integer(value)
        .map_err(|error| format!("输入硬件通道数无效：{error}"))?;
    let count = value.as_i64().ok_or("输入硬件通道数无效")?;
    if count < 0 || (managed && count == 0) {
        return Err("输入硬件通道数无效".into());
    }
    let count = usize::try_from(count).map_err(|_| "输入硬件通道数超出支持范围")?;
    Ok(("recorded", Some(count)))
}

fn query_all(
    tx: &Transaction<'_>,
    sql: &str,
    id: i64,
    budget: &mut Budget,
) -> Result<Vec<Value>, String> {
    let mut stmt = tx
        .prepare(sql)
        .map_err(|e| format!("配置结构读取失败：{e}"))?;
    let names = stmt
        .column_names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let mut rows = stmt.query([id]).map_err(|e| format!("配置查询失败：{e}"))?;
    let mut values = Vec::new();
    while let Some(row) = rows.next().map_err(|e| format!("配置读取失败：{e}"))? {
        budget.charge(16)?;
        values.push(row_value(row, &names, budget)?);
    }
    Ok(values)
}

fn query_one(
    tx: &Transaction<'_>,
    sql: &str,
    id: impl ToSql,
    budget: &mut Budget,
) -> Result<Option<Value>, String> {
    let mut stmt = tx
        .prepare(sql)
        .map_err(|e| format!("配置结构读取失败：{e}"))?;
    let names = stmt
        .column_names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let mut rows = stmt.query([id]).map_err(|e| format!("配置查询失败：{e}"))?;
    let result = match rows.next().map_err(|e| format!("配置读取失败：{e}"))? {
        Some(row) => Some(row_value(row, &names, budget)?),
        None => None,
    };
    if rows
        .next()
        .map_err(|e| format!("配置读取失败：{e}"))?
        .is_some()
    {
        return Err("配置关联记录重复，无法安全读取".into());
    }
    Ok(result)
}

fn row_value(row: &Row<'_>, names: &[String], budget: &mut Budget) -> Result<Value, String> {
    let mut object = Map::new();
    for (index, name) in names.iter().enumerate() {
        let bounded_layout = budget.bound_dashboard_layout && name == "result_dashboard_layout";
        if !bounded_layout {
            budget.charge(name.len().saturating_mul(6).saturating_add(48))?;
        }
        let value = match row
            .get_ref(index)
            .map_err(|e| format!("配置字段读取失败：{e}"))?
        {
            ValueRef::Text(bytes) | ValueRef::Blob(bytes)
                if ((budget.bound_config_output
                    && crate::audio_output::LEGACY_OUTPUT_FIELDS.contains(&name.as_str()))
                    || (budget.bound_recording_monitor
                        && matches!(name.as_str(), "monitor_channel_index" | "monitor_gain_db")))
                    && bytes.len() > crate::audio_output::MAX_OUTPUT_TEXT_BYTES =>
            {
                // Optional audio output/monitor text cannot exhaust the
                // recording snapshot. The editor still reads the raw value.
                Value::Bool(false)
            }
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n) => json!(n),
            ValueRef::Integer(n) => json!({"$sqlite_integer":n.to_string()}),
            ValueRef::Real(n) => match Number::from_f64(n) {
                Some(value) => Value::Number(value),
                None => {
                    json!({"$sqlite_real":if n.is_nan() {"NaN"} else if n.is_sign_negative() {"-Infinity"} else {"Infinity"}})
                }
            },
            ValueRef::Text(bytes) => {
                if !bounded_layout {
                    budget.charge(bytes.len().saturating_mul(6))?;
                }
                match std::str::from_utf8(bytes) {
                    Ok(text) => Value::String(text.to_owned()),
                    Err(_) => json!({"$sqlite_text_base64":STANDARD.encode(bytes)}),
                }
            }
            ValueRef::Blob(bytes) => {
                if !bounded_layout {
                    budget.charge(bytes.len().saturating_mul(2))?;
                }
                json!({"$sqlite_blob_base64":STANDARD.encode(bytes)})
            }
        };
        object.insert(name.clone(), value);
    }
    Ok(Value::Object(object))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_segments_materialize_only_for_selected_acoustic_channels() {
        let mut config = json!({
            "selected_channels":[7,3,6,2,1,0],
            "vibration_channel_indices":[3,6,2,1],
            "vibration_view_channel_index":2,
            "channels":[
                {"channel_index":3,"steady_segment_config":"not an acoustic config"},
                {"channel_index":2},
                {"channel_index":7,"loudness_unit":"phon"},
                {"channel_index":4}
            ]
        });
        let stored = config["channels"].clone();
        materialize_steady_segments(&mut config).unwrap();
        let channels = config["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 5);
        for i in [0, 1, 3] {
            assert_eq!(channels[i], stored[i]);
        }
        assert_eq!(channels[2]["channel_index"], 7);
        assert_eq!(channels[2]["steady_segment_config"]["enabled"], true);
        assert_eq!(channels[4]["channel_index"], 0);
        assert_eq!(channels[4]["steady_segment_config"]["enabled"], true);
    }

    #[test]
    fn steady_segments_reject_malformed_roles_before_changing_channels() {
        for list in [json!("[3,"), json!([3, 3]), json!([]), json!([2])] {
            let mut config = json!({
                "selected_channels":[7,3,2], "channels":[],
                "vibration_view_channel_index":3, "vibration_channel_indices":list,
            });
            let before = config.clone();
            assert!(materialize_steady_segments(&mut config).is_err(), "{config}");
            assert_eq!(config, before);
        }
    }

    #[test]
    fn capture_geometry_reads_without_the_optional_ai_table() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY);
            CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER);
            INSERT INTO test_config_table VALUES(1);
            INSERT INTO channel_config_table VALUES(1,1,0);").unwrap();
        let tx = conn.transaction().unwrap();
        let loaded = get_capture_config_in_transaction(&tx, 1).unwrap();
        assert_eq!(loaded["config"]["config_id"], 1);
        assert_eq!(loaded["channels"][0]["channel_index"], 0);
        assert!(loaded.get("ai_binding").is_none());
        assert!(get_config_in_transaction(&tx, 1).is_err());
    }

    #[test]
    fn develop_meter_read_is_independent_of_the_audio_budget_and_layout_bound() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,
                current_meter_enabled, current_meter_host, current_meter_scale, plc_id);
            CREATE TABLE channel_config_table(channel_config_id,config_id,channel_index);
            INSERT INTO test_config_table VALUES(1,0,zeroblob(3145728),NULL,zeroblob(3145728));").unwrap();
        let tx = db.unchecked_transaction().unwrap();
        let (raw, meter) = get_develop_capture_config_in_transaction(&tx, 1).unwrap();
        assert!(raw["config"]["plc_id"].is_null());
        assert!(meter.unwrap_err().contains("current_meter_host"));
        assert!(get_capture_config_in_transaction(&tx, 1).is_err());
        tx.rollback().unwrap();
        db.execute_batch("ALTER TABLE test_config_table ADD COLUMN result_dashboard_layout;
            UPDATE test_config_table SET current_meter_host=NULL, plc_id=NULL,
            result_dashboard_layout='{}' || printf('%32768s','');").unwrap();
        let tx = db.unchecked_transaction().unwrap();
        let (raw, meter) = get_develop_capture_config_in_transaction(&tx, 1).unwrap();
        assert_eq!(raw["config"]["result_dashboard_layout"].as_str().unwrap().len(), 32770);
        assert_eq!(meter.unwrap()["current_meter"]["enabled"], false);
    }

    #[test]
    fn develop_rejects_invalid_meter_scalars_even_when_disabled() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE test_config_table(config_id, current_meter_enabled,
             current_meter_scale, current_meter_port, current_meter_register_type);
             CREATE TABLE channel_config_table(channel_config_id,config_id,channel_index);").unwrap();
        for (fields, invalid) in [
            ("0,'bad',NULL,NULL", "scale"), ("1,'bad',NULL,NULL", "scale"),
            ("0,NULL,1.5,NULL", "port"), ("0,NULL,'1.5',NULL", "port"),
            ("0,1e999,NULL,NULL", "scale"), ("0,NULL,9007199254740993,NULL", "port"),
            ("0,NULL,NULL,'invalid'", "register_type"), ("'bad',NULL,NULL,NULL", "enabled"),
        ] {
            let tx = db.unchecked_transaction().unwrap();
            tx.execute_batch(&format!("INSERT INTO test_config_table VALUES(1,{fields})")).unwrap();
            let (_, meter) = get_develop_capture_config_in_transaction(&tx, 1).unwrap();
            assert!(meter.unwrap_err().contains(invalid), "{fields}");
        }
    }

    #[test]
    fn develop_optional_plc_uses_exact_sqlite_integer_and_audio_keeps_legacy_decode() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE test_config_table(config_id,current_meter_enabled,current_meter_source,plc_id);
            CREATE TABLE channel_config_table(channel_config_id,config_id,channel_index);
            INSERT INTO test_config_table VALUES(1,1,'plc',9007199254740993);").unwrap();
        let tx = db.unchecked_transaction().unwrap();
        let (raw, meter) = get_develop_capture_config_in_transaction(&tx, 1).unwrap();
        assert_eq!(raw["config"]["plc_id"], json!({"$sqlite_integer":"9007199254740993"}));
        assert_eq!(meter.unwrap()["plc_id"].as_i64(), Some(9007199254740993));
        for (sql, audio_null) in [("NULL", true), ("1.5", false), ("1.0", false), ("'1'", false),
            ("zeroblob(3145728)", true), ("'not-an-id'", true), ("CAST(X'FF' AS TEXT)", true),
            ("1e100", true), ("0", false)] {
            tx.execute_batch(&format!("UPDATE test_config_table SET plc_id={sql}")).unwrap();
            let (raw, meter) = get_develop_capture_config_in_transaction(&tx, 1).unwrap();
            assert_eq!(raw["config"]["plc_id"].is_null(), audio_null, "{sql}");
            assert!(meter.unwrap_err().contains("plc_id"), "{sql}");
        }
    }

    fn seed(conn: &Connection) {
        conn.execute_batch("CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT, selected_channels TEXT, result_dashboard_layout TEXT, future_blob BLOB, huge INTEGER); CREATE TABLE channel_config_table (channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER, fft_band_limits TEXT, future_value TEXT); CREATE TABLE test_config_ai_binding_table (binding_id INTEGER PRIMARY KEY, config_id INTEGER, toolchain_id TEXT, params_json TEXT); INSERT INTO test_config_table VALUES (1,'old','[1,0]','{bad json',X'00FF',9223372036854775807); INSERT INTO channel_config_table VALUES (2,1,1,'[{\"freq\":50,\"lower\":1,\"upper\":3}]','opaque'); INSERT INTO channel_config_table VALUES (1,1,0,'[]','first'); INSERT INTO test_config_ai_binding_table VALUES (1,1,'tool','{bad');").unwrap();
    }

    #[test]
    fn preserves_legacy_raw_json_unknown_columns_and_sorted_channels() {
        let conn = Connection::open_in_memory().unwrap();
        seed(&conn);
        let actual = get_config(&conn, 1).unwrap();
        assert_eq!(actual["config"]["selected_channels"], "[1,0]");
        assert_eq!(actual["config"]["result_dashboard_layout"], "{bad json");
        assert_eq!(
            actual["config"]["future_blob"]["$sqlite_blob_base64"],
            "AP8="
        );
        assert_eq!(
            actual["config"]["huge"]["$sqlite_integer"],
            "9223372036854775807"
        );
        assert_eq!(actual["channels"][0]["channel_index"], 0);
        assert_eq!(actual["channels"][1]["future_value"], "opaque");
        assert_eq!(actual["ai_binding"]["params_json"], "{bad");
        assert_eq!(
            conn.query_row(
                "SELECT result_dashboard_layout FROM test_config_table",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "{bad json"
        );
    }

    #[test]
    fn entire_response_uses_one_snapshot_during_concurrent_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        seed(&reader);
        let writer = Connection::open(&path).unwrap();
        let value = get_config_impl(&reader, 1, || {
            writer.execute_batch("BEGIN IMMEDIATE; UPDATE test_config_table SET config_name='new' WHERE config_id=1; UPDATE channel_config_table SET future_value='new' WHERE channel_index=0; UPDATE test_config_ai_binding_table SET toolchain_id='new' WHERE config_id=1; COMMIT;").map_err(|e| e.to_string())
        }).unwrap();
        assert_eq!(value["config"]["config_name"], "old");
        assert_eq!(value["channels"][0]["future_value"], "first");
        assert_eq!(value["ai_binding"]["toolchain_id"], "tool");
        assert_eq!(
            get_config(&reader, 1).unwrap()["config"]["config_name"],
            "new"
        );
    }

    #[test]
    fn rejects_oversized_detail_and_missing_config() {
        let conn = Connection::open_in_memory().unwrap();
        seed(&conn);
        conn.execute(
            "UPDATE channel_config_table SET future_value=?1",
            ["x".repeat(1024 * 1024)],
        )
        .unwrap();
        assert!(get_config(&conn, 1).unwrap_err().contains("过大"));
        assert!(get_config(&conn, 99).unwrap_err().contains("不存在"));
    }

    fn seed_consistent(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT, input_hardware_device_id INTEGER, selected_channels TEXT, result_dashboard_layout TEXT); \
             CREATE TABLE channel_config_table (channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER); \
             CREATE TABLE test_config_ai_binding_table (binding_id INTEGER PRIMARY KEY, config_id INTEGER, toolchain_id TEXT); \
             CREATE TABLE input_hardware_table (hardware_id INTEGER PRIMARY KEY, channel_count INTEGER, alias TEXT, mic_cal TEXT); \
             CREATE TABLE device_table (id INTEGER PRIMARY KEY, input_channel_count TEXT, input_selected_device_name TEXT, mic_cal TEXT); \
             INSERT INTO test_config_table VALUES (1,'old',NULL,'[]',NULL); \
             INSERT INTO test_config_ai_binding_table VALUES (1,1,'old-ai'); \
             INSERT INTO input_hardware_table VALUES (1,4,'old-managed','managed-cal'); \
             INSERT INTO input_hardware_table VALUES (2,8,'new-managed','other-cal'); \
             INSERT INTO device_table VALUES (1,'6','old-singleton','legacy-cal');",
        )
        .unwrap();
    }

    #[test]
    fn consistent_snapshot_reads_managed_or_legacy_singleton_and_normalizes() {
        let conn = Connection::open_in_memory().unwrap();
        seed_consistent(&conn);
        let legacy = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(legacy["hardware"]["source"], "legacy_singleton");
        assert_eq!(legacy["hardware"]["channel_count_status"], "recorded");
        assert_eq!(legacy["hardware"]["channel_count"], 6);
        assert_eq!(legacy["hardware"]["row"]["mic_cal"], "legacy-cal");
        assert_eq!(legacy["normalized"]["monitor_channel_index"], 0);
        assert_eq!(legacy["raw"], get_config(&conn, 1).unwrap());

        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=1",
            [],
        )
        .unwrap();
        let managed = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(managed["hardware"]["source"], "managed");
        assert_eq!(managed["hardware"]["requested_id"], 1);
        assert_eq!(managed["hardware"]["channel_count"], 4);
        assert_eq!(managed["hardware"]["row"]["mic_cal"], "managed-cal");
        assert_eq!(managed["normalized"]["monitor_channel_index"], 0);
    }

    #[test]
    fn develop_snapshot_reads_the_bound_managed_input_and_allows_no_binding() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("jingchen.db")).unwrap();
        conn.execute_batch(include_str!("../tests/fixtures/develop_package_config.sql"))
            .unwrap();

        let bound = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(bound["hardware"]["source"], "managed");
        assert_eq!(bound["hardware"]["requested_id"], 8);
        assert_eq!(bound["hardware"]["channel_count_status"], "recorded");
        assert_eq!(bound["hardware"]["channel_count"], 4);
        assert_eq!(bound["hardware"]["row"]["alias"], "Managed fixture");
        assert_eq!(bound["normalized"]["monitor_channel_index"], 2);

        conn.execute("UPDATE test_config_table SET input_hardware_device_id=NULL", [])
            .unwrap();
        let unbound = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(unbound["hardware"]["channel_count_status"], "missing_row");
        assert!(unbound["hardware"]["channel_count"].is_null());
        assert!(unbound["hardware"]["requested_id"].is_null());
        assert!(unbound["hardware"]["row"].is_null());
        assert_eq!(unbound["normalized"]["monitor_channel_index"], 2);
    }

    #[test]
    fn missing_hardware_is_explicit_and_does_not_use_the_other_source() {
        let conn = Connection::open_in_memory().unwrap();
        seed_consistent(&conn);
        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=42",
            [],
        )
        .unwrap();
        let missing = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(missing["hardware"]["source"], "managed");
        assert_eq!(missing["hardware"]["channel_count_status"], "missing_row");
        assert!(missing["hardware"]["row"].is_null());
        assert!(missing["hardware"]["channel_count"].is_null());
        assert!(missing["normalized"]["monitor_channel_index"].is_null());

        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=NULL",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM device_table", []).unwrap();
        let missing = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(missing["hardware"]["source"], "legacy_singleton");
        assert_eq!(missing["hardware"]["channel_count_status"], "missing_row");
        assert!(missing["hardware"]["row"].is_null());
        assert!(missing["normalized"]["monitor_channel_index"].is_null());

        conn.execute(
            "INSERT INTO device_table (id,input_channel_count) VALUES (1,NULL)",
            [],
        )
        .unwrap();
        let unconfigured = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(
            unconfigured["hardware"]["channel_count_status"],
            "unconfigured"
        );
        assert!(unconfigured["hardware"]["channel_count"].is_null());
        assert!(unconfigured["normalized"]["monitor_channel_index"].is_null());
    }

    #[test]
    fn invalid_hardware_data_is_reported_instead_of_fabricated() {
        let conn = Connection::open_in_memory().unwrap();
        seed_consistent(&conn);
        for count in ["bad", "3.7", "-1", "١"] {
            conn.execute("UPDATE device_table SET input_channel_count=?1", [count])
                .unwrap();
            assert!(get_consistent_config(&conn, 1).is_err(), "{count}");
        }
        // A zero legacy count is a valid no-channel state in the old loader.
        conn.execute("UPDATE device_table SET input_channel_count='0'", [])
            .unwrap();
        let zero = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(zero["hardware"]["channel_count"], 0);
        assert!(zero["normalized"]["monitor_channel_index"].is_null());
        // Peewee's TextField decodes a UTF-8 BLOB before Python int() sees it.
        conn.execute(
            "UPDATE device_table SET input_channel_count=X'20325F3020'",
            [],
        )
        .unwrap();
        let blob = get_consistent_config(&conn, 1).unwrap();
        assert_eq!(blob["hardware"]["channel_count"], 20);
        assert_eq!(
            blob["hardware"]["row"]["input_channel_count"]["$sqlite_blob_base64"],
            "IDJfMCA="
        );
        assert!(
            hardware_channel_count(false, false, Some(&json!({"input_channel_count": 3.7})))
                .is_err()
        );
        for id in ["bad", "0", "-1"] {
            conn.execute(
                "UPDATE test_config_table SET input_hardware_device_id=?1",
                [id],
            )
            .unwrap();
            assert!(get_consistent_config(&conn, 1).is_err(), "{id}");
        }
        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=1",
            [],
        )
        .unwrap();
        for count in ["0", "-1", "bad"] {
            conn.execute(
                "UPDATE input_hardware_table SET channel_count=?1 WHERE hardware_id=1",
                [count],
            )
            .unwrap();
            assert!(get_consistent_config(&conn, 1).is_err(), "{count}");
        }
        assert!(get_consistent_config(&conn, 99)
            .unwrap_err()
            .contains("不存在"));
    }

    #[test]
    fn hardware_and_config_remain_in_one_snapshot_during_concurrent_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        seed_consistent(&reader);
        reader
            .execute(
                "UPDATE test_config_table SET input_hardware_device_id=1",
                [],
            )
            .unwrap();
        reader
            .execute("INSERT INTO channel_config_table VALUES (1,1,1)", [])
            .unwrap();
        let writer = Connection::open(&path).unwrap();
        let old = get_consistent_config_impl(&reader, 1, || {
            writer.execute_batch("BEGIN IMMEDIATE; UPDATE test_config_table SET config_name='new',input_hardware_device_id=2 WHERE config_id=1; UPDATE channel_config_table SET channel_index=2 WHERE config_id=1; UPDATE test_config_ai_binding_table SET toolchain_id='new-ai' WHERE config_id=1; UPDATE input_hardware_table SET channel_count=7,alias='changed-old' WHERE hardware_id=1; UPDATE input_hardware_table SET channel_count=9,alias='changed-new' WHERE hardware_id=2; COMMIT;").map_err(|e| e.to_string())
        }).unwrap();
        assert_eq!(old["raw"]["config"]["config_name"], "old");
        assert_eq!(old["raw"]["channels"][0]["channel_index"], 1);
        assert_eq!(old["raw"]["ai_binding"]["toolchain_id"], "old-ai");
        assert_eq!(old["hardware"]["requested_id"], 1);
        assert_eq!(old["hardware"]["row"]["alias"], "old-managed");
        assert_eq!(old["hardware"]["channel_count"], 4);
        assert_eq!(old["normalized"]["monitor_channel_index"], 1);
        let new = get_consistent_config(&reader, 1).unwrap();
        assert_eq!(new["raw"]["config"]["config_name"], "new");
        assert_eq!(new["raw"]["channels"][0]["channel_index"], 2);
        assert_eq!(new["raw"]["ai_binding"]["toolchain_id"], "new-ai");
        assert_eq!(new["hardware"]["requested_id"], 2);
        assert_eq!(new["hardware"]["row"]["alias"], "changed-new");
        assert_eq!(new["hardware"]["channel_count"], 9);
        assert_eq!(new["normalized"]["monitor_channel_index"], 2);
    }

    #[test]
    fn extra_inspection_uses_the_same_transaction_as_config_and_hardware() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        seed_consistent(&reader);
        reader
            .execute(
                "UPDATE test_config_table SET input_hardware_device_id=1",
                [],
            )
            .unwrap();
        reader
            .execute_batch("CREATE TABLE identity_table (hardware_id INTEGER PRIMARY KEY, device_id TEXT); INSERT INTO identity_table VALUES (1,'old-id');")
            .unwrap();
        let writer = Connection::open(&path).unwrap();
        let (old, identity) = get_consistent_config_with_hooks(
            &reader,
            1,
            || {
                writer.execute_batch("BEGIN IMMEDIATE; UPDATE test_config_table SET config_name='new'; UPDATE input_hardware_table SET alias='new'; UPDATE identity_table SET device_id='new-id'; COMMIT;").map_err(|e| e.to_string())
            },
            |tx, hardware_id, _| -> Result<String, String> {
                assert!(!tx.is_autocommit());
                tx.query_row("SELECT device_id FROM identity_table WHERE hardware_id=?1", [hardware_id.unwrap()], |row| row.get(0)).map_err(|e| e.to_string())
            },
            false,
        )
        .unwrap();
        assert_eq!(old["raw"]["config"]["config_name"], "old");
        assert_eq!(old["hardware"]["row"]["alias"], "old-managed");
        assert_eq!(identity, "old-id");
        assert!(reader.is_autocommit());
        assert_eq!(
            reader
                .query_row("SELECT device_id FROM identity_table", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "new-id"
        );
    }
}
