//! Read-only access to the existing application's database.
//!
//! Opening a missing database in SQLite's default mode creates an empty file.
//! We deliberately open with READ_ONLY and check the legacy schema first.

use jingchen_backend::config_id_history::{is_generation, ConfigIdHistory};
use rusqlite::{params_from_iter, types::{Value as SqlValue, ValueRef}, Connection, OpenFlags, OptionalExtension};
use rusqlite::limits::Limit;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const REQUIRED_TABLES: &[&str] = &[
    "test_config_table", "channel_config_table", "ai_toolchain_table",
    "test_config_ai_binding_table", "ai_execution_table", "device_table",
    "input_hardware_table", "audio_data_table", "users_table", "system_info_table",
    "training_model_table", "plc_table", "plc_field_offset_table",
    "historical_metric_cache_table",
];
const TEST_CONFIG_SQLITE_LIMIT_BYTES: i32 = 8 * 1024 * 1024;

const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    ("channel_config_table", &[
        "fft_weighting", "fft_x_axis_scale", "stft_color_scale_enabled",
        "stft_color_scale_min_db", "stft_color_scale_max_db", "stft_score_enabled",
        "stft_score_summary_mode", "stft_score_percentile", "stft_score_loudness_reference_sone",
        "stft_score_modulation_reference", "stft_score_harmonic_ratio_reference",
        "stft_score_frequency_instability_reference", "stft_score_harmonic_start_order",
        "stft_score_harmonic_end_order",
    ]),
    ("test_config_table", &[
        "vibration_view_channel_index", "input_hardware_device_id", "result_dashboard_layout",
        "current_meter_enabled", "current_meter_source", "current_meter_host", "current_meter_port",
        "current_meter_unit_id", "current_meter_register_type", "current_meter_register_address",
        "current_meter_register_count", "current_meter_data_type", "current_meter_byte_order",
        "current_meter_word_order", "current_meter_scale", "current_meter_offset",
        "current_meter_poll_interval_ms", "current_meter_timeout_ms",
    ]),
    ("input_hardware_table", &[
        "hardware_id", "alias", "device_name", "hostapi", "samplerate", "channel_count",
        "mic_cal", "created_time", "updated_time",
    ]),
    ("plc_field_offset_table", &["current_value_offset"]),
];

// (name, SQLite type, NOT NULL, primary key), matching DbConnectionService.
const CACHE_COLUMNS: &[(&str, &str, bool, bool)] = &[
    ("cache_id", "INTEGER", true, true), ("audio_data_id", "TEXT", true, false),
    ("file_path", "TEXT", true, false), ("file_size", "INTEGER", true, false),
    ("file_mtime_ns", "INTEGER", true, false), ("record_date", "TEXT", true, false),
    ("product_model", "TEXT", true, false), ("barcode", "TEXT", false, false),
    ("label", "TEXT", false, false), ("label_source", "TEXT", false, false),
    ("analyse_config", "TEXT", false, false), ("config_hash", "TEXT", true, false),
    ("calibration_hash", "TEXT", true, false), ("algorithm_version", "TEXT", true, false),
    ("channel_index", "INTEGER", true, false), ("channel_label", "TEXT", true, false),
    ("metric_key", "TEXT", true, false), ("metric_label", "TEXT", true, false),
    ("metric_value", "REAL", false, false), ("metric_unit", "TEXT", true, false),
    ("status", "TEXT", true, false), ("error_message", "TEXT", false, false),
    ("computed_at", "TEXT", true, false),
];

pub fn configured_path() -> PathBuf {
    if let Some(path) = std::env::var_os("APP_DB_PATH").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    configured_base_directory().join("data").join("jingchen.db")
}

pub(crate) fn configured_base_directory() -> PathBuf {
    std::env::var_os("JINGCHEN_BASE_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub fn open(path: &Path) -> Result<Connection, String> {
    open_with_access(path, true, false, |_| Ok(()))
}

/// Never create an empty database as a side effect of a user operation.
pub fn open_writable(path: &Path) -> Result<Connection, String> {
    open_with_access(path, false, false, |_| Ok(()))
}

pub(crate) fn uses_managed_audio_input(conn: &Connection) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'managed_audio_input_table')",
        [],
        |row| row.get(0),
    ).map_err(|error| error.to_string())
}

/// Open the configuration store independently of the recording/archive store.
pub(crate) fn open_configuration(path: &Path, read_only: bool) -> Result<Connection, String> {
    let conn = open_with_access(path, read_only, true, |conn| {
        if read_only {
            conn.busy_timeout(std::time::Duration::from_millis(75)).map_err(|error| error.to_string())?;
        }
        Ok(())
    })?;
    if uses_managed_audio_input(&conn)? {
        for (table, fields) in [
            ("test_config_table", &["config_id", "config_name"][..]),
            ("channel_config_table", &["channel_config_id", "config_id", "channel_index"][..]),
            ("test_config_ai_binding_table", &["config_id"][..]),
            ("users_table", &["user_name", "access_level", "password"][..]),
        ] {
            let columns = table_columns(&conn, table)?;
            if fields.iter().any(|field| !columns.iter().any(|column| column.0 == *field)) {
                return Err(format!("配置库结构不完整：{table}"));
            }
        }
    } else {
        validate_schema(&conn)?;
    }
    Ok(conn)
}

/// Create a dedicated chooser connection and cap it before PRAGMAs or schema
/// validation can read an unusually large SQLite value.
pub fn open_test_config_choices(path: &Path) -> Result<Connection, String> {
    open_with_access(path, true, true, |_| Ok(()))
}

/// A configuration check reads full snapshot rows. Set the SQLite value
/// limit before stepping through any row, in addition to the snapshot budget.
#[cfg(windows)]
pub fn open_config_check(path: &Path) -> Result<Connection, String> {
    let conn = open_test_config_choices(path)?;
    validate_schema(&conn)?;
    Ok(conn)
}

#[cfg(windows)]
pub(crate) fn open_plc_control(path: &Path) -> Result<Connection, String> {
    // PLC link controls read only their own schema on the dispatcher. Keep
    // SQLite lock contention short enough for the next capture request.
    open_with_access(path, true, true, |conn| {
        conn.busy_timeout(std::time::Duration::from_millis(75)).map_err(|error| error.to_string())
    })
}

#[cfg(windows)]
pub(crate) fn open_device_settings(path: &Path, read_only: bool) -> Result<Connection, String> {
    // Limit time spent holding admission while an older client has a lock.
    // The caller validates only the hardware or configuration rows it needs.
    open_with_access(path, read_only, true, |conn| {
        conn.busy_timeout(std::time::Duration::from_millis(75)).map_err(|error| error.to_string())
    })
}

#[cfg(windows)]
pub(crate) fn open_report_source(path: &Path, cancelled: QueryCancellation) -> Result<Connection, String> {
    open_with_access(path, true, false, |conn| {
        conn.busy_timeout(std::time::Duration::from_millis(25)).map_err(|error| error.to_string())?;
        conn.progress_handler(1_000, Some(move || cancelled()));
        Ok(())
    })
}

/// Device scan matching reads no calibration or confirmation token. Keep this
/// read-only connection bounded and interrupt SQLite work when capture starts.
#[cfg(windows)]
pub(crate) fn open_binding_catalog(path: &Path, cancelled: QueryCancellation) -> Result<Connection, String> {
    open_with_access(path, true, true, |conn| {
        conn.busy_timeout(std::time::Duration::from_millis(25)).map_err(|error| error.to_string())?;
        conn.progress_handler(250, Some(move || cancelled()));
        Ok(())
    })
}

fn open_with_access(path: &Path, read_only: bool, chooser: bool, configure: impl FnOnce(&Connection) -> Result<(), String>) -> Result<Connection, String> {
    if !path.is_file() {
        return Err(format!("数据库文件不存在：{}。请先复制准备好的 jingchen.db。", path.display()));
    }
    let access = if read_only { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE };
    let conn = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("无法打开数据库：{e}"))?;
    configure(&conn)?;
    if chooser { bound_test_config_choice_connection(&conn).map_err(|(_, message)| message)?; }
    conn.execute_batch(if read_only { "PRAGMA query_only=ON; PRAGMA foreign_keys=ON;" } else { "PRAGMA foreign_keys=ON;" })
        .map_err(|e| format!("无法初始化数据库：{e}"))?;
    // The chooser needs only two columns and validates them under its own
    // short transaction. Avoid enumerating all unrelated sqlite_master rows.
    if !chooser { validate_schema(&conn)?; }
    Ok(conn)
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<(String, String, bool, bool)>, String> {
    // Table names here are fixed constants, not user input.
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})")).map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?.to_uppercase(), r.get::<_, i64>(3)? != 0, r.get::<_, i64>(5)? != 0)))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn validate_schema(conn: &Connection) -> Result<(), String> {
    if uses_managed_audio_input(conn)? {
        return Err("develop 配置库使用独立的运行档案。请从配置接口访问该数据库。".into());
    }
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'")
        .map_err(|e| format!("无法读取数据库结构：{e}"))?;
    let tables = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
    let missing: Vec<_> = REQUIRED_TABLES.iter().filter(|name| !tables.iter().any(|t| t == **name)).copied().collect();
    if !missing.is_empty() {
        return Err(format!("数据库结构不完整，缺少表：{}", missing.join(", ")));
    }
    for (table, required) in REQUIRED_COLUMNS {
        let columns = table_columns(conn, table)?;
        let missing: Vec<_> = required.iter().filter(|name| !columns.iter().any(|c| c.0 == **name)).copied().collect();
        if !missing.is_empty() {
            return Err(format!("数据库结构不完整，{table} 缺少字段：{}", missing.join(", ")));
        }
    }
    let cache = table_columns(conn, "historical_metric_cache_table")?;
    for (name, ty, not_null, primary) in CACHE_COLUMNS {
        if !cache.iter().any(|c| c.0 == *name && c.1 == *ty && c.2 == *not_null && c.3 == *primary) {
            return Err(format!("数据库结构不完整，historical_metric_cache_table 字段 {name} 不存在或定义不匹配"));
        }
    }
    let mut stmt = conn.prepare("PRAGMA index_list(historical_metric_cache_table)").map_err(|e| e.to_string())?;
    let indexes = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0)))
        .map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
    let mut definitions = Vec::new();
    for (name, unique) in indexes {
        // Index names come from the database; quote them as SQL identifiers.
        let quoted = name.replace('"', "\"\"");
        let mut index_stmt = conn.prepare(&format!("PRAGMA index_info(\"{quoted}\")")).map_err(|e| e.to_string())?;
        // SQLite reports NULL for expression-based index columns. The legacy
        // validator tolerates unrelated indexes, including such expressions.
        let cols = index_stmt.query_map([], |r| r.get::<_, Option<String>>(2)).map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        definitions.push((cols, unique));
    }
    let required_indexes: &[(&[&str], bool)] = &[
        (&["audio_data_id", "config_hash", "algorithm_version", "channel_index", "metric_key"], true),
        (&["audio_data_id"], false), (&["product_model", "record_date"], false),
        (&["metric_key", "status"], false),
    ];
    for (cols, unique) in required_indexes {
        if !definitions.iter().any(|(actual, u)| *u == *unique && actual.iter().map(Option::as_deref).eq(cols.iter().copied().map(Some))) {
            return Err("数据库结构不完整，historical_metric_cache_table 缺少必要索引".into());
        }
    }
    Ok(())
}

fn rows_as_json(conn: &Connection, sql: &str, args: &[SqlValue]) -> Result<Vec<Value>, String> {
    // Limit data while reading, before building and serializing a potentially
    // enormous response in the same process as audio capture.
    const MAX_QUERY_BYTES: usize = 8 * 1024 * 1024;
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let names: Vec<String> = stmt.column_names().iter().map(|n| n.to_string()).collect();
    let mut rows = stmt.query(params_from_iter(args.iter())).map_err(|e| e.to_string())?;
    let mut output = Vec::new();
    let mut used = 0usize;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let mut object = Map::new();
        for (i, name) in names.iter().enumerate() {
            let raw = row.get_ref(i).map_err(|e| e.to_string())?;
            let data_len = match raw { ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.len(), _ => 24 };
            used = used.checked_add(name.len()).and_then(|v| v.checked_add(data_len)).and_then(|v| v.checked_add(16))
                .ok_or_else(|| "查询结果过大，请缩小查询范围".to_string())?;
            if used > MAX_QUERY_BYTES { return Err("查询结果过大，请缩小查询范围".into()); }
            let value = match raw {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(n) => json!(n),
                ValueRef::Text(bytes) => Value::String(std::str::from_utf8(bytes).map_err(|_| format!("数据库字段 {name} 不是有效的 UTF-8"))?.to_owned()),
                // These tables are textual; avoid silently returning corrupted binary values.
                ValueRef::Blob(_) => return Err(format!("数据库字段 {name} 包含无法显示的二进制数据")),
            };
            object.insert(name.clone(), value);
        }
        output.push(Value::Object(object));
    }
    Ok(output)
}

pub fn configs(conn: &Connection, params: &Value) -> Result<Value, String> {
    let page = params.get("page").and_then(Value::as_u64).unwrap_or(1).max(1).min(i64::MAX as u64 / 100);
    let page_size = params.get("page_size").and_then(Value::as_u64).unwrap_or(50).clamp(1, 100);
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let total: i64 = tx.query_row("SELECT count(*) FROM test_config_table", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    let values = [SqlValue::Integer(page_size as i64), SqlValue::Integer(((page - 1) * page_size) as i64)];
    let configs = rows_as_json(&tx, "SELECT *, CAST(config_id AS TEXT) AS config_id_exact FROM test_config_table ORDER BY config_id LIMIT ? OFFSET ?", &values)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(json!({"configs":configs,"total":total,"page":page,"page_size":page_size}))
}

/// Apply only to the short-lived read-only connection used by the test-page
/// chooser. SQLite's length cap also covers entire rows, so an unusually large
/// unrelated field may cause an explicit error instead of being silently read.
fn bound_test_config_choice_connection(conn: &Connection) -> Result<(), (&'static str, String)> {
    if !conn.is_autocommit() {
        return Err(("DATABASE_ERROR", "配置查询连接存在未结束的事务".into()));
    }
    let previous = conn.limit(Limit::SQLITE_LIMIT_LENGTH);
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, previous.min(TEST_CONFIG_SQLITE_LIMIT_BYTES));
    if conn.limit(Limit::SQLITE_LIMIT_LENGTH) > TEST_CONFIG_SQLITE_LIMIT_BYTES {
        return Err(("DATABASE_ERROR", "无法限制配置查询的数据库行大小".into()));
    }
    Ok(())
}

/// Minimal test-page configuration chooser. The query walks a bounded number
/// of primary-key rows, never counts the whole table, and returns no details.
/// IDs are decimal strings so JavaScript cannot silently round a SQLite i64.
pub fn test_config_choices(conn: &Connection, params: &Value) -> Result<Value, (&'static str, String)> {
    const MAX_NAME_BYTES: usize = 4096;
    const MAX_SEARCH_BYTES: usize = 256;
    const MAX_SCAN_ROWS: usize = 500;
    const MAX_SCAN_NAME_BYTES: usize = 256 * 1024;
    if conn.limit(Limit::SQLITE_LIMIT_LENGTH) > TEST_CONFIG_SQLITE_LIMIT_BYTES {
        return Err(("DATABASE_ERROR", "配置查询连接未启用大小限制".into()));
    }
    let invalid = |message: &str| ("INVALID_ARGUMENT", message.to_string());
    let db_error = |error: rusqlite::Error| ("DATABASE_ERROR", format!("读取配置名称失败：{error}"));
    let search = match params.get("search") {
        None | Some(Value::Null) => "",
        Some(Value::String(value)) if value.len() <= MAX_SEARCH_BYTES && !value.contains('\0') => value.trim(),
        _ => return Err(invalid("搜索内容无效或超过 256 字节")),
    };
    let search_lower = search.to_lowercase();
    let page_size = match params.get("page_size") {
        None | Some(Value::Null) => 20usize,
        Some(value) => value.as_u64().filter(|size| (1..=50).contains(size)).ok_or_else(|| invalid("每批配置数量必须为 1 至 50"))? as usize,
    };
    let after = match params.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.len() <= 20 => {
            let parsed = value.parse::<i64>().map_err(|_| invalid("配置翻页位置无效"))?;
            if parsed.to_string() != *value { return Err(invalid("配置翻页位置无效")); }
            Some(parsed)
        }
        _ => return Err(invalid("配置翻页位置无效")),
    };

    let tx = conn.unchecked_transaction().map_err(db_error)?;

    validate_test_config_choice_schema(&tx)?;
    let history = ConfigIdHistory::read(&tx).map_err(config_choice_history_error)?;

    let sql = if after.is_some() {
        "SELECT config_id, CASE WHEN typeof(config_name)='text' AND length(CAST(config_name AS BLOB))<=4096 THEN config_name END FROM test_config_table WHERE config_id>?1 ORDER BY config_id LIMIT 501"
    } else {
        "SELECT config_id, CASE WHEN typeof(config_name)='text' AND length(CAST(config_name AS BLOB))<=4096 THEN config_name END FROM test_config_table ORDER BY config_id LIMIT 501"
    };
    let mut stmt = tx.prepare(sql).map_err(db_error)?;
    let args: Vec<SqlValue> = after.into_iter().map(SqlValue::Integer).collect();
    let mut rows = stmt.query(params_from_iter(args.iter())).map_err(db_error)?;
    let mut choices = Vec::new();
    let mut scanned = 0usize;
    let mut scanned_name_bytes = 0usize;
    let mut last_id = None;
    let mut reached_end = false;
    let mut has_unconsumed_row = false;
    while scanned < MAX_SCAN_ROWS && choices.len() < page_size {
        let Some(row) = rows.next().map_err(db_error)? else { reached_end = true; break; };
        let id: i64 = row.get(0).map_err(db_error)?;
        let name_bytes = match row.get_ref(1).map_err(db_error)? {
            ValueRef::Text(bytes) if bytes.len() <= MAX_NAME_BYTES => bytes,
            _ => return Err(("DATABASE_ERROR", "配置名称缺失、格式无效或超过 4096 字节".into())),
        };
        let name = std::str::from_utf8(name_bytes).map_err(|_| ("DATABASE_ERROR", "配置名称不是有效的 UTF-8".into()))?;
        if name.contains('\0') { return Err(("DATABASE_ERROR", "配置名称包含无效字符".into())); }
        if scanned_name_bytes + name_bytes.len() > MAX_SCAN_NAME_BYTES {
            // This row was not consumed logically; the next cursor remains at
            // the preceding ID and the next page will inspect it again.
            has_unconsumed_row = true;
            break;
        }
        scanned_name_bytes += name_bytes.len();
        scanned += 1;
        last_id = Some(id);
        if search_lower.is_empty() || name.to_lowercase().contains(&search_lower) {
            let generation = history.generation(id).map_err(config_choice_history_error)?;
            choices.push(config_choice_wire(id, name, generation));
        }
    }
    let has_more = if reached_end { false } else if has_unconsumed_row { true } else { rows.next().map_err(db_error)?.is_some() };
    let next_cursor = if has_more {
        Some(last_id.ok_or(("DATABASE_ERROR", "配置分页未能前进".into()))?.to_string())
    } else { None };
    drop(rows);
    drop(stmt);
    tx.commit().map_err(db_error)?;
    Ok(json!({"choices":choices,"next_cursor":next_cursor,"scanned":scanned}))
}

fn config_choice_database_error(error: rusqlite::Error) -> (&'static str, String) {
    ("DATABASE_ERROR", format!("读取配置名称失败：{error}"))
}

fn config_choice_history_error(error: String) -> (&'static str, String) {
    ("DATABASE_ERROR", error)
}

fn config_choice_wire(id: i64, name: &str, generation: Option<String>) -> Value {
    let mut choice = json!({"config_id":id.to_string(), "config_name":name});
    if let Some(generation) = generation {
        choice["config_generation"] = json!(generation);
    }
    choice
}

fn validate_test_config_choice_schema(conn: &Connection) -> Result<(), (&'static str, String)> {
    // A real INTEGER PRIMARY KEY is required so a keyset page cannot skip
    // duplicate IDs or degrade into unbounded offset scans on a legacy file.
    let mut schema = conn.prepare("PRAGMA main.table_info(test_config_table)").map_err(config_choice_database_error)?;
    let mut schema_rows = schema.query([]).map_err(config_choice_database_error)?;
    let (mut id_is_integer_pk, mut has_name, mut pk_count, mut columns, mut metadata_bytes) = (false, false, 0usize, 0usize, 0usize);
    while let Some(row) = schema_rows.next().map_err(config_choice_database_error)? {
        columns += 1;
        if columns > 256 { return Err(("DATABASE_ERROR", "配置表字段过多，无法安全读取".into())); }
        let read_text = |index| -> Result<&str, (&'static str, String)> {
            let bytes = match row.get_ref(index).map_err(config_choice_database_error)? {
                ValueRef::Text(bytes) if bytes.len() <= 4096 => bytes,
                _ => return Err(("DATABASE_ERROR", "配置表结构包含无效或过长字段".into())),
            };
            std::str::from_utf8(bytes).map_err(|_| ("DATABASE_ERROR", "配置表结构不是有效的 UTF-8".into()))
        };
        let name = read_text(1)?;
        let column_type = read_text(2)?;
        metadata_bytes += name.len() + column_type.len();
        if metadata_bytes > 64 * 1024 { return Err(("DATABASE_ERROR", "配置表结构过大，无法安全读取".into())); }
        let primary: i64 = row.get(5).map_err(config_choice_database_error)?;
        if primary > 0 { pk_count += 1; }
        if name.eq_ignore_ascii_case("config_id") && column_type.eq_ignore_ascii_case("INTEGER") && primary == 1 {
            id_is_integer_pk = true;
        }
        if name.eq_ignore_ascii_case("config_name") { has_name = true; }
    }
    if !has_name { return Err(("DATABASE_ERROR", "配置表缺少名称字段".into())); }
    if !id_is_integer_pk || pk_count != 1 {
        return Err(("DATABASE_ERROR", "配置表缺少唯一整数主键，无法安全读取配置".into()));
    }
    drop(schema_rows);
    drop(schema);
    Ok(())
}

/// Rehydrate a workstation's ordered selection using exact IDs from a single
/// read snapshot. An ID retired since it was selected must be chosen again.
pub(crate) fn restore_test_config_selection(conn: &Connection, params: &Value) -> Result<Value, (&'static str, String)> {
    const LIMIT: usize = 100;
    if conn.limit(Limit::SQLITE_LIMIT_LENGTH) > TEST_CONFIG_SQLITE_LIMIT_BYTES {
        return Err(("DATABASE_ERROR", "配置查询连接未启用大小限制".into()));
    }
    let invalid = || ("INVALID_ARGUMENT", "已保存的配置选择必须包含至多 100 个不同的整数 ID".into());
    let values = params.get("config_ids").and_then(Value::as_array)
        .filter(|values| values.len() <= LIMIT)
        .ok_or_else(invalid)?;
    let mut ids = Vec::with_capacity(values.len());
    let mut seen = std::collections::HashSet::new();
    for value in values {
        let wire = value.as_str().filter(|wire| wire.len() <= 20).ok_or_else(invalid)?;
        let id = wire.parse::<i64>().map_err(|_| invalid())?;
        if id.to_string() != wire || !seen.insert(id) { return Err(invalid()); }
        ids.push(id);
    }
    let mut generations = std::collections::HashMap::new();
    if let Some(value) = params.get("config_generations").filter(|value| !value.is_null()) {
        let invalid = || ("INVALID_ARGUMENT", "已保存的配置退役标记无效".into());
        let values = value.as_object().filter(|values| values.len() <= ids.len()).ok_or_else(invalid)?;
        for (wire, value) in values {
            if wire.len() > 20 { return Err(invalid()); }
            let id = wire.parse::<i64>().map_err(|_| invalid())?;
            let generation = value.as_str().filter(|value| is_generation(value)).ok_or_else(invalid)?;
            if id.to_string() != *wire || !seen.contains(&id) { return Err(invalid()); }
            generations.insert(id, generation);
        }
    }

    let tx = conn.unchecked_transaction().map_err(config_choice_database_error)?;
    validate_test_config_choice_schema(&tx)?;
    let history = ConfigIdHistory::read(&tx).map_err(config_choice_history_error)?;
    let mut select = tx.prepare(
        "SELECT CASE WHEN typeof(config_name)='text' AND length(CAST(config_name AS BLOB))<=4096
                THEN config_name END FROM main.test_config_table WHERE config_id=?1"
    ).map_err(config_choice_database_error)?;
    let mut choices = Vec::new();
    let mut missing = Vec::new();
    for id in ids {
        let generation = history.generation(id).map_err(config_choice_history_error)?;
        if generation.as_deref() != generations.get(&id).copied() {
            missing.push(id.to_string());
            continue;
        }
        let name = select.query_row([id], |row| row.get::<_, Option<String>>(0))
            .optional().map_err(config_choice_database_error)?;
        match name {
            Some(Some(name)) if !name.contains('\0') =>
                choices.push(config_choice_wire(id, &name, generation)),
            None => missing.push(id.to_string()),
            _ => return Err(("DATABASE_ERROR", format!("配置 {id} 的名称无效或过长"))),
        }
    }
    drop(select);
    tx.commit().map_err(config_choice_database_error)?;
    Ok(json!({"choices":choices,"missing":missing}))
}

pub fn devices(conn: &Connection) -> Result<Value, String> {
    // Check before copying calibration text into Rust. The snapshot prevents a
    // concurrent legacy writer from changing it between the check and read.
    let tx = conn.unchecked_transaction().map_err(|error| error.to_string())?;
    let oversized: Option<i64> = tx.query_row(
        "SELECT hardware_id FROM input_hardware_table WHERE length(CAST(mic_cal AS BLOB)) > ?1 LIMIT 1",
        [2_i64 * 1024 * 1024], |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?;
    if let Some(id) = oversized { return Err(format!("输入硬件 {id} 的校准数据超过 2 MiB，请检查原始数据")); }
    let rows = rows_as_json(&tx, "SELECT hardware_id, alias, device_name AS name, hostapi, samplerate, channel_count, mic_cal FROM input_hardware_table ORDER BY alias, hardware_id", &[])?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(Value::Array(rows))
}

pub fn models(conn: &Connection) -> Result<Value, String> {
    let mut stmt = conn.prepare("SELECT DISTINCT product_model FROM audio_data_table WHERE product_model <> '' ORDER BY product_model").map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut models = Vec::new();
    let mut bytes = 0usize;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let raw = row.get_ref(0).map_err(|e| e.to_string())?;
        let ValueRef::Text(raw) = raw else { return Err("数据库中的型号不是文本".into()); };
        bytes = bytes.checked_add(raw.len()).and_then(|v| v.checked_add(16)).ok_or("型号列表过大")?;
        if bytes > 8 * 1024 * 1024 { return Err("型号列表过大，请缩小查询范围".into()); }
        models.push(std::str::from_utf8(raw).map_err(|_| "数据库型号不是有效的 UTF-8")?.to_owned());
    }
    Ok(json!(models))
}

pub fn today_statistics(conn: &Connection) -> Result<Value, String> {
    // The legacy application defines "today" in UTC+8 regardless of the
    // machine's local time zone, and compares the first ten date characters.
    conn.query_row(
        "SELECT count(*), coalesce(sum(labels = 'OK'),0), coalesce(sum(labels = 'NG'),0) FROM audio_data_table WHERE substr(record_date,1,10) = date('now','+8 hours')",
        [],
        |row| Ok(json!({"total":row.get::<_, i64>(0)?,"ok":row.get::<_, i64>(1)?,"ng":row.get::<_, i64>(2)?})),
    ).map_err(|e| e.to_string())
}

pub fn records(conn: &Connection, params: &Value) -> Result<Value, String> {
    with_record_filter(conn, params, None, |filter| list_records(conn, params, filter))
}

pub(crate) struct RecordFilter {
    pub(crate) clause: String,
    pub(crate) args: Vec<SqlValue>,
}

pub(crate) type QueryCancellation = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// Use the same SQL predicates for list pages and full archive snapshots.
/// The caller owns a dedicated connection while installing the query hooks.
pub(crate) fn with_record_filter<T>(
    conn: &Connection,
    params: &Value,
    cancelled: Option<QueryCancellation>,
    query: impl FnOnce(RecordFilter) -> Result<T, String>,
) -> Result<T, String> {
    let Some(pattern) = barcode_regex_pattern(params) else {
        let filter = record_filter(params, false)?;
        let Some(cancelled) = cancelled else { return query(filter) };
        let check = cancelled.clone();
        conn.progress_handler(1_000, Some(move || check()));
        let result = query(filter);
        conn.progress_handler(0, None::<fn() -> bool>);
        return if cancelled() { Err("录音查询已取消".into()) } else { result };
    };
    use rusqlite::functions::FunctionFlags;
    use std::time::{Duration, Instant};

    if pattern.len() > 4096 {
        return Err("SN 正则表达式超过 4096 字节".into());
    }
    let normalized = legacy_end_anchors(pattern);
    let regex = fancy_regex::RegexBuilder::new(&normalized)
        .backtrack_limit(100_000)
        .delegate_size_limit(1024 * 1024)
        .build()
        .map_err(|error| format!("SN 正则表达式无效：{error}"))?;
    let filter = record_filter(params, true)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let regex_cancelled = cancelled.clone();
    conn.create_scalar_function(
        "jingchen_barcode_matches", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
        move |context| {
            let fail = |message: &str| rusqlite::Error::UserFunctionError(Box::new(std::io::Error::other(message)));
            if regex_cancelled.as_ref().is_some_and(|check| check()) {
                return Err(fail("录音查询已取消"));
            }
            if Instant::now() >= deadline {
                return Err(fail("SN 正则筛选超时，请缩小日期或型号范围"));
            }
            let barcode = context.get_raw(0).as_str().map_err(|_| fail("存在无效的 SN 文本"))?;
            if barcode.len() > 32768 {
                return Err(fail("有 SN 码超过 32 KiB，无法匹配"));
            }
            regex.is_match(barcode).map_err(|_| fail("SN 正则匹配超出复杂度限制"))
        },
    ).map_err(|error| error.to_string())?;
    let result = bounded_regex_query(conn, deadline, cancelled, || query(filter));
    let remove = conn.remove_function("jingchen_barcode_matches", 1);
    match result {
        Err(error) => Err(error),
        Ok(data) => remove.map(|()| data).map_err(|error| error.to_string()),
    }
}

fn bounded_regex_query<T>(conn: &Connection, deadline: std::time::Instant,
                          cancelled: Option<QueryCancellation>,
                          query: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    use std::time::Instant;
    // Also interrupt SQL scans that never reach the regex function, such as a
    // filter on a missing product model. The UDF checks the same deadline.
    let check = cancelled.clone();
    conn.progress_handler(1000, Some(move || Instant::now() >= deadline || check.as_ref().is_some_and(|check| check())));
    let result = query();
    conn.progress_handler(0, None::<fn() -> bool>);
    if cancelled.is_some_and(|check| check()) {
        return Err("录音查询已取消".into());
    }
    if result.is_err() && Instant::now() >= deadline {
        return Err("SN 正则筛选超时，请缩小日期或型号范围".into());
    }
    result
}

/// Python's `$` accepts the position before one final newline and `\Z`
/// means absolute end. Preserve escaped literals, classes and comments.
fn legacy_end_anchors(pattern: &str) -> String {
    let chars: Vec<_> = pattern.chars().collect();
    let mut result = String::with_capacity(pattern.len());
    let mut stack = Vec::new();
    let mut verbose = false;
    let mut class = false;
    let mut first = false;
    let mut leading_negation = false;
    let mut index = 0;
    while let Some(&ch) = chars.get(index) {
        index += 1;
        if ch == '\\' {
            result.push(ch);
            if let Some(&escaped) = chars.get(index) {
                result.push(if !class && escaped == 'Z' { 'z' } else { escaped });
                index += 1;
            }
            first = false;
            continue;
        }
        if class {
            if ch == ']' && !first { class = false; }
            if ch == '^' && first && leading_negation { leading_negation = false; }
            else { first = false; }
            result.push(ch);
            continue;
        }
        if ch == '#' && verbose {
            result.push(ch);
            while let Some(&next) = chars.get(index) {
                if next == '\n' { break; }
                result.push(next);
                index += 1;
            }
            continue;
        }
        if ch == '(' && chars.get(index..index + 2) == Some(&['?', '#']) {
            result.push('(');
            let mut escaped = false;
            while let Some(&next) = chars.get(index) {
                result.push(next);
                index += 1;
                if next == ')' && !escaped { break; }
                escaped = next == '\\' && !escaped;
            }
            continue;
        }
        if ch == '(' && chars.get(index) == Some(&'?') {
            let mut end = index + 1;
            let mut mode = verbose;
            let mut negate = false;
            while let Some(&flag) = chars.get(end) {
                match flag {
                    'x' => mode = !negate,
                    '-' => negate = true,
                    'a' | 'i' | 'L' | 'm' | 's' | 'u' => {},
                    _ => break,
                }
                end += 1;
            }
            if end > index + 1 && matches!(chars.get(end), Some(':' | ')')) {
                if chars[end] == ':' { stack.push(verbose); }
                verbose = mode;
                result.push('(');
                result.extend(&chars[index..=end]);
                index = end + 1;
                continue;
            }
        }
        match ch {
            '[' => { class = true; first = true; leading_negation = true; }
            '(' => stack.push(verbose),
            ')' => if let Some(mode) = stack.pop() { verbose = mode; },
            '$' => { result.push_str(r"(?:$|(?=\n\z))"); continue; }
            _ => {}
        }
        result.push(ch);
    }
    result
}

pub fn barcode_regex_pattern(params: &Value) -> Option<&str> {
    let filters = params.get("filters")?;
    if filters.get("barcode_regex").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    filters.get("barcode").and_then(Value::as_str).map(str::trim).filter(|pattern| !pattern.is_empty())
}

// Legacy rows store local time with a space. Reserved recordings use the
// same UTC+08 wall clock with a "T" separator and an explicit offset.
const RECORD_LOCAL_SECOND: &str = "replace(substr(record_date,1,19),'T',' ')";
pub(crate) const RECORD_ORDER: &str = "replace(substr(record_date,1,19),'T',' ') DESC,
    CASE WHEN substr(record_date,20,1)='.' THEN CAST(substr(record_date,20) AS REAL) ELSE 0 END DESC,
    audio_data_id DESC";

fn record_filter(params: &Value, regex_filter: bool) -> Result<RecordFilter, String> {
    let filters = params.get("filters").and_then(Value::as_object);
    let mut conditions = Vec::<String>::new();
    let mut args = Vec::<SqlValue>::new();
    if let Some(filters) = filters {
        let models: Vec<&str> = filters.get("product_models").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).collect()).unwrap_or_default();
        if !models.is_empty() {
            conditions.push(format!("product_model IN ({})", vec!["?"; models.len()].join(",")));
            args.extend(models.iter().map(|v| SqlValue::Text((*v).to_string())));
        } else if let Some(model) = filters.get("product_model").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty() && *s != "ALL") {
            conditions.push("product_model = ?".into()); args.push(SqlValue::Text(model.into()));
        }
        if let Some(barcode) = filters.get("barcode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if regex_filter {
                conditions.push("jingchen_barcode_matches(coalesce(CAST(barcode AS TEXT), ''))".into());
            } else {
                // Match Peewee's contains(), including literal percent/underscore.
                let escaped = barcode.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
                conditions.push("barcode LIKE ? ESCAPE '\\'".into()); args.push(SqlValue::Text(format!("%{escaped}%")));
            }
        }
        for (key, operator) in [("start_time", ">="), ("end_time", "<=")] {
            if let Some(date) = filters.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                conditions.push(format!("datetime({RECORD_LOCAL_SECOND}) {operator} datetime(?)"));
                args.push(SqlValue::Text(date.into()));
            }
        }
        if let Some(labels) = filters.get("labels").filter(|v| !v.is_null()) {
            let labels = labels.as_array().ok_or("labels 必须是数组")?;
            let contains = |label: &str| labels.iter().any(|v| v.as_str().map(str::trim) == Some(label));
            if !(contains("OK") && contains("NG") && contains("not_labeled")) {
                let mut label_conditions = Vec::new();
                if contains("OK") { label_conditions.push("labels = 'OK'"); }
                if contains("NG") { label_conditions.push("labels = 'NG'"); }
                if contains("not_labeled") { label_conditions.push("(labels IS NULL OR labels = '' OR labels = 'not_labeled')"); }
                conditions.push(if label_conditions.is_empty() { "0".into() } else { format!("({})", label_conditions.join(" OR ")) });
            }
        }
    }
    let clause = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
    Ok(RecordFilter { clause, args })
}

fn list_records(conn: &Connection, params: &Value, filter: RecordFilter) -> Result<Value, String> {
    let RecordFilter { clause, args } = filter;
    let page = params.get("page").and_then(Value::as_u64).unwrap_or(1).max(1).min(i64::MAX as u64 / 500);
    let page_size = params.get("page_size").and_then(Value::as_u64).unwrap_or(50).clamp(1, 500);
    // Count and page must describe the same snapshot even while another
    // process commits a newly completed recording.
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let total: i64 = tx.query_row(&format!("SELECT count(*) FROM audio_data_table{clause}"), params_from_iter(args.iter()), |r| r.get(0)).map_err(|e| e.to_string())?;
    let offset = (page - 1) * page_size;
    let mut query_args = args;
    query_args.push(SqlValue::Integer(page_size as i64));
    query_args.push(SqlValue::Integer(offset as i64));
    // Configuration snapshots can be very large and are not needed in a
    // list. Detailed review will fetch the chosen snapshot separately.
    let data = rows_as_json(&tx, &format!(
        "SELECT audio_data_id, file_path, product_model, sample_rate, record_date, labels, label_source, barcode, analyse_config
         FROM audio_data_table{clause}
         ORDER BY {RECORD_ORDER} LIMIT ? OFFSET ?"
    ), &query_args)?;
    tx.commit().map_err(|e| e.to_string())?;
    // No second SQL scan: this bounded summary uses only the rows already
    // returned above. A future full report must run off the capture thread and
    // be arbitrated with recording before that feature can be enabled.
    let (page_label_counts, page_label_counts_error) = match crate::report_label_statistics::count_page(&data) {
        Ok(counts) => (Some(counts), None),
        Err(error) => (None, Some(error)),
    };
    Ok(json!({"records":data,"total":total,"page":page,"page_size":page_size,
        "page_label_counts":page_label_counts,"page_label_counts_error":page_label_counts_error}))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn fixtures() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE audio_data_table (audio_data_id TEXT, file_path TEXT, product_model TEXT, sample_rate INTEGER, record_date TEXT, labels TEXT, label_source TEXT, barcode TEXT, analyse_config TEXT, config_content TEXT); INSERT INTO audio_data_table VALUES ('1','a.wav','A',48000,'2026-01-01T10:00:00','OK',NULL,'abc%123',NULL,NULL), ('2','b.wav','B',48000,'2026-01-02T10:00:00','NG',NULL,'abc_123',NULL,NULL), ('3','c.wav','A',48000,'2026-01-03T10:00:00',NULL,NULL,'xyz',NULL,NULL);").unwrap();
        c
    }

    #[test]
    fn oversized_hardware_calibration_is_rejected_without_changing_data() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY, alias TEXT, device_name TEXT, hostapi TEXT, samplerate REAL, channel_count INTEGER, mic_cal TEXT); INSERT INTO input_hardware_table VALUES (1,'A','device','ASIO',48000,2,'{}');").unwrap();
        assert_eq!(devices(&db).unwrap()[0]["mic_cal"],"{}");
        let large = "响".repeat(700_000); // UTF-8 bytes exceed 2 MiB even though character count does not.
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=1",[&large]).unwrap();
        assert!(devices(&db).unwrap_err().contains("2 MiB"));
        let persisted: String = db.query_row("SELECT mic_cal FROM input_hardware_table WHERE hardware_id=1",[],|row|row.get(0)).unwrap();
        assert_eq!(persisted,large);
    }

    #[test]
    fn explicit_empty_labels_return_no_records_while_omitted_labels_show_all() {
        let c = fixtures();
        assert_eq!(records(&c, &json!({"filters":{"labels":[]}})).unwrap()["total"], 0);
        assert_eq!(records(&c, &json!({})).unwrap()["total"], 3);
        assert_eq!(records(&c, &json!({"filters":{"labels":["not_labeled"]}})).unwrap()["total"], 1);
    }

    #[test]
    fn selected_product_models_keep_whitespace_and_literal_all() {
        let conn = fixtures();
        conn.execute("UPDATE audio_data_table SET product_model=' A ' WHERE audio_data_id='1'", []).unwrap();
        conn.execute("UPDATE audio_data_table SET product_model='ALL' WHERE audio_data_id='2'", []).unwrap();
        let selected = |model| records(&conn, &json!({"filters":{"product_models":[model]}})).unwrap();
        assert_eq!(selected(" A ")["records"][0]["audio_data_id"], "1");
        assert_eq!(selected("ALL")["records"][0]["audio_data_id"], "2");
        assert_eq!(selected("A")["records"][0]["audio_data_id"], "3");
        assert_eq!(selected(" A ")["total"], 1);
    }

    #[test]
    fn barcode_regex_matches_legacy_search_and_paginates_the_same_matches() {
        let conn = fixtures();
        conn.execute("UPDATE audio_data_table SET barcode = NULL WHERE audio_data_id = '3'", []).unwrap();
        let params = |pattern: &str, page| json!({"page":page,"page_size":1,
            "filters":{"barcode":pattern,"barcode_regex":true}});
        let first = records(&conn, &params("  (?<=abc)[%_]123$  ", 1)).unwrap();
        let second = records(&conn, &params("(?<=abc)[%_]123$", 2)).unwrap();
        assert_eq!(first["total"], 2);
        assert_eq!(second["total"], 2);
        assert_eq!(first["records"][0]["audio_data_id"], "2");
        assert_eq!(second["records"][0]["audio_data_id"], "1");
        assert_eq!(records(&conn, &params("^$", 1)).unwrap()["records"][0]["audio_data_id"], "3");
        assert!(records(&conn, &params("[", 1)).unwrap_err().contains("正则表达式无效"));
        assert_eq!(records(&conn, &json!({"filters":{"barcode":"%"}})).unwrap()["total"], 1);
    }

    #[test]
    fn barcode_regex_respects_legacy_terminal_newline_anchors() {
        let conn = fixtures();
        conn.execute("UPDATE audio_data_table SET barcode = ?1 WHERE audio_data_id = '1'", ["abc\n"]).unwrap();
        conn.execute("UPDATE audio_data_table SET barcode = ?1 WHERE audio_data_id = '2'", ["abc\n\n"]).unwrap();
        let params = |pattern| json!({"filters":{"barcode":pattern,"barcode_regex":true}});
        let result = records(&conn, &params("(?x)^abc$ # [ ignore $ in this comment")).unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["records"][0]["audio_data_id"], "1");
        assert_eq!(records(&conn, &params(r"^abc\Z")).unwrap()["total"], 0);
        assert_eq!(legacy_end_anchors(r"[$]\$\Z"), r"[$]\$\z");
    }

    #[test]
    fn regex_deadline_interrupts_sql_even_when_no_match_function_is_called() {
        let conn = fixtures();
        let result = bounded_regex_query(&conn, std::time::Instant::now(), None, || {
            conn.query_row("WITH RECURSIVE scan(n) AS (VALUES(0) UNION ALL SELECT n + 1 FROM scan WHERE n < 100000) SELECT count(*) FROM scan", [], |r| r.get::<_, i64>(0))
                .map_err(|error| error.to_string())
        });
        assert!(result.unwrap_err().contains("正则筛选超时"));
        assert_eq!(conn.query_row("SELECT count(*) FROM audio_data_table", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
    }

    #[test]
    fn today_statistics_matches_legacy_utc_plus_eight_and_counts_only_labels() {
        let c = fixtures();
        c.execute_batch("UPDATE audio_data_table SET record_date = '1900-01-01T12:00:00'; UPDATE audio_data_table SET record_date = date('now','+8 hours') || 'T12:00:00' WHERE audio_data_id IN ('1','3')").unwrap();
        assert_eq!(today_statistics(&c).unwrap(), json!({"total":2,"ok":1,"ng":0}));
    }

    #[test]
    fn filters_and_pagination_are_applied_to_count_and_rows() {
        let c = fixtures();
        let result = records(&c, &json!({"page":2,"page_size":1,"filters":{"product_model":"A"}})).unwrap();
        assert_eq!(result["total"], 2);
        assert_eq!(result["records"][0]["audio_data_id"], "1");
        assert_eq!(records(&c, &json!({"filters":{"barcode":"%"}})).unwrap()["total"], 1);
    }

    #[test]
    fn recording_order_mixes_legacy_and_reserved_dates_without_losing_microseconds() {
        let conn = fixtures();
        for (id, date) in [
            ("legacy-late", "2026-01-04 23:00:00"),
            ("rust-early", "2026-01-04T08:00:00.000000+08:00"),
            ("legacy-fraction", "2026-01-04 08:00:00.123457"),
            ("rust-fraction", "2026-01-04T08:00:00.123456+08:00"),
        ] {
            conn.execute(
                "INSERT INTO audio_data_table(audio_data_id,record_date) VALUES(?1,?2)",
                [id, date],
            ).unwrap();
        }
        let ids = |page| {
            let data = records(&conn, &json!({"page":page,"page_size":2})).unwrap();
            data["records"].as_array().unwrap().iter()
                .map(|row| row["audio_data_id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
        };
        assert_eq!(ids(1), ["legacy-late", "legacy-fraction"]);
        assert_eq!(ids(2), ["rust-fraction", "rust-early"]);
    }

    #[test]
    fn label_statistics_cover_only_the_exact_returned_page() {
        let c = fixtures();
        let first = records(&c, &json!({"page":1,"page_size":2})).unwrap();
        assert_eq!(first["total"], 3);
        assert_eq!(first["page_label_counts"], json!({"count":2,"ok":0,"ng":1,"not_labeled":1}));
        let second = records(&c, &json!({"page":2,"page_size":2})).unwrap();
        assert_eq!(second["page_label_counts"], json!({"count":1,"ok":1,"ng":0,"not_labeled":0}));
        let empty = records(&c, &json!({"filters":{"labels":[]}})).unwrap();
        assert_eq!(empty["page_label_counts"], json!({"count":0,"ok":0,"ng":0,"not_labeled":0}));
    }

    #[test]
    fn an_oversized_label_disables_only_the_page_summary() {
        let c = fixtures();
        c.execute("UPDATE audio_data_table SET labels=?1 WHERE audio_data_id='1'", [" ".repeat(4097)]).unwrap();
        let result = records(&c, &json!({})).unwrap();
        assert_eq!(result["records"].as_array().unwrap().len(), 3);
        assert!(result["page_label_counts"].is_null());
        assert!(result["page_label_counts_error"].as_str().unwrap().contains("过长"));
    }

    #[test]
    fn configurations_are_paged_in_stable_order() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT); INSERT INTO test_config_table VALUES (1,'C'),(2,'B'),(9007199254740993,'A');").unwrap();
        let result = configs(&c, &json!({"page":2,"page_size":1})).unwrap();
        assert_eq!(result["total"], 3);
        assert_eq!(result["configs"][0]["config_name"], "B");
        let last = configs(&c, &json!({"page":3,"page_size":1})).unwrap();
        assert_eq!(last["configs"][0]["config_id"], json!(9_007_199_254_740_993_i64));
        assert_eq!(last["configs"][0]["config_id_exact"], "9007199254740993");
    }

    #[test]
    fn test_config_choices_are_bounded_searchable_and_expose_only_id_and_name() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT, secret TEXT)").unwrap();
        let tx = c.transaction().unwrap();
        for id in 1..=1201 {
            let name = if id == 1201 { "目标配置".to_string() } else { format!("配置 {id}") };
            tx.execute("INSERT INTO test_config_table VALUES (?1,?2,'private')", rusqlite::params![id,name]).unwrap();
        }
        tx.commit().unwrap();
        bound_test_config_choice_connection(&c).unwrap();
        let first = test_config_choices(&c, &json!({"search":"目标","page_size":20})).unwrap();
        assert_eq!(first["choices"], json!([]));
        assert_eq!(first["scanned"], 500);
        assert_eq!(first["next_cursor"], "500");
        let second = test_config_choices(&c, &json!({"search":"目标","cursor":first["next_cursor"],"page_size":20})).unwrap();
        assert_eq!(second["choices"], json!([]));
        assert_eq!(second["scanned"], 500);
        let third = test_config_choices(&c, &json!({"search":"目标","cursor":second["next_cursor"],"page_size":20})).unwrap();
        assert_eq!(third["choices"], json!([{"config_id":"1201","config_name":"目标配置"}]));
        assert!(third["next_cursor"].is_null());
        assert!(third.to_string().find("private").is_none());
        let page = test_config_choices(&c, &json!({"page_size":3})).unwrap();
        assert_eq!(page["choices"].as_array().unwrap().len(), 3);
        assert_eq!(page["next_cursor"], "3");
    }

    #[test]
    fn test_config_choice_ids_and_cursors_never_round_in_javascript() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT); INSERT INTO test_config_table VALUES (-9223372036854775808,'minimum'), (9007199254740992,'boundary'), (9007199254740993,'above'), (9223372036854775807,'maximum');").unwrap();
        bound_test_config_choice_connection(&c).unwrap();
        let mut cursor = Value::Null;
        let mut seen = Vec::new();
        loop {
            let result = test_config_choices(&c, &json!({"page_size":1,"cursor":cursor})).unwrap();
            seen.extend(result["choices"].as_array().unwrap().iter().map(|row| row["config_id"].as_str().unwrap().to_string()));
            cursor = result["next_cursor"].clone();
            if cursor.is_null() { break; }
        }
        assert_eq!(seen, vec!["-9223372036854775808","9007199254740992","9007199254740993","9223372036854775807"]);
        for invalid in [json!(9007199254740993_i64),json!("+1"),json!("01"),json!("9223372036854775808")] {
            assert_eq!(test_config_choices(&c,&json!({"cursor":invalid})).unwrap_err().0,"INVALID_ARGUMENT");
        }
    }

    #[test]
    fn restored_test_selection_keeps_requested_order_and_exact_missing_ids() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT);
             INSERT INTO test_config_table VALUES (-4,'旧配置'), (2,'第二项'), (9007199254740993,'首选');"
        ).unwrap();
        bound_test_config_choice_connection(&db).unwrap();
        assert_eq!(
            restore_test_config_selection(&db, &json!({"config_ids":["9007199254740993","99","-4","2","98"]})).unwrap(),
            json!({"choices":[
                {"config_id":"9007199254740993","config_name":"首选"},
                {"config_id":"-4","config_name":"旧配置"},
                {"config_id":"2","config_name":"第二项"}
            ], "missing":["99","98"]})
        );
        for invalid in [json!(["002"]), json!([2]), json!(["2","2"]), json!(["9223372036854775808"])] {
            assert_eq!(restore_test_config_selection(&db, &json!({"config_ids":invalid})).unwrap_err().0, "INVALID_ARGUMENT");
        }
    }

    #[test]
    fn restoring_retired_config_requires_the_generation_for_an_old_client_replacement() {
        use jingchen_backend::config_id_history::record_deletion;

        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT);
             INSERT INTO test_config_table VALUES(1,'first'), (2,'old');",
        ).unwrap();
        bound_test_config_choice_connection(&conn).unwrap();
        let replace_using_old_client = |conn: &mut Connection| {
            let tx = conn.transaction().unwrap();
            assert_eq!(tx.execute("DELETE FROM test_config_table WHERE config_id=2", []).unwrap(), 1);
            record_deletion(&tx, 2).unwrap();
            tx.commit().unwrap();
            conn.execute("INSERT INTO test_config_table(config_name) VALUES('replacement')", []).unwrap();
            assert_eq!(conn.last_insert_rowid(), 2);
        };
        replace_using_old_client(&mut conn);

        let initial = restore_test_config_selection(&conn, &json!({"config_ids":["2","1"]})).unwrap();
        assert_eq!(initial, json!({"choices":[{"config_id":"1","config_name":"first"}],"missing":["2"]}));

        let choices = test_config_choices(&conn, &json!({})).unwrap();
        let revived = &choices["choices"][1];
        let generation = revived["config_generation"].as_str().unwrap();
        assert!(is_generation(generation));
        let explicit = json!({"config_ids":["2","1"],"config_generations":{"2":generation}});
        let accepted = restore_test_config_selection(&conn, &explicit).unwrap();
        assert_eq!(&accepted["choices"][0], revived);
        assert_eq!(accepted["missing"], json!([]));

        let wrong_scope = json!({"config_ids":["1"],"config_generations":{"2":generation}});
        assert_eq!(restore_test_config_selection(&conn, &wrong_scope).unwrap_err().0, "INVALID_ARGUMENT");
        replace_using_old_client(&mut conn);
        assert_eq!(restore_test_config_selection(&conn, &explicit).unwrap(), initial);
    }

    #[test]
    fn test_config_choices_reject_invalid_schema_and_names_without_silent_truncation() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE test_config_table (config_id INTEGER, config_name TEXT); INSERT INTO test_config_table VALUES (1,'one'),(1,'two');").unwrap();
        bound_test_config_choice_connection(&c).unwrap();
        assert_eq!(test_config_choices(&c,&json!({})).unwrap_err().0,"DATABASE_ERROR");
        c.execute_batch("DROP TABLE test_config_table; CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, other TEXT)").unwrap();
        assert!(test_config_choices(&c,&json!({})).unwrap_err().1.contains("名称字段"));
        c.execute_batch("DROP TABLE test_config_table; CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT)").unwrap();
        c.execute("INSERT INTO test_config_table VALUES (1,?1)",["界".repeat(1366)]).unwrap();
        assert!(test_config_choices(&c,&json!({})).unwrap_err().1.contains("4096"));
        c.execute_batch("DELETE FROM test_config_table; INSERT INTO test_config_table VALUES (1,CAST(x'80' AS TEXT))").unwrap();
        assert!(test_config_choices(&c,&json!({})).unwrap_err().1.contains("UTF-8"));
        for invalid in [json!({"page_size":0}),json!({"page_size":51}),json!({"search":"a".repeat(257)})] {
            assert_eq!(test_config_choices(&c,&invalid).unwrap_err().0,"INVALID_ARGUMENT");
        }
    }

    #[test]
    fn test_config_choice_search_respects_name_byte_budget() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT)").unwrap();
        let tx = c.transaction().unwrap();
        for id in 1..=70 { tx.execute("INSERT INTO test_config_table VALUES (?1,?2)",rusqlite::params![id,"x".repeat(4096)]).unwrap(); }
        tx.commit().unwrap();
        bound_test_config_choice_connection(&c).unwrap();
        let page = test_config_choices(&c,&json!({"search":"absent"})).unwrap();
        assert_eq!(page["scanned"],64);
        assert_eq!(page["next_cursor"],"64");
        let next = test_config_choices(&c,&json!({"search":"absent","cursor":"64"})).unwrap();
        assert_eq!(next["scanned"],6);
        assert!(next["next_cursor"].is_null());
    }

    #[test]
    fn test_config_choice_sqlite_length_cap_is_connection_local_and_never_relaxed() {
        let c = Connection::open_in_memory().unwrap();
        let other = Connection::open_in_memory().unwrap();
        let other_limit = other.limit(Limit::SQLITE_LIMIT_LENGTH);
        assert!(test_config_choices(&other,&json!({})).unwrap_err().1.contains("未启用大小限制"));
        c.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT)").unwrap();
        c.execute("INSERT INTO test_config_table VALUES (1,?1)",["x".repeat(2048)]).unwrap();
        c.set_limit(Limit::SQLITE_LIMIT_LENGTH,1024);
        bound_test_config_choice_connection(&c).unwrap();
        assert_eq!(c.limit(Limit::SQLITE_LIMIT_LENGTH),1024);
        assert_eq!(other.limit(Limit::SQLITE_LIMIT_LENGTH),other_limit);
        assert_eq!(test_config_choices(&c,&json!({})).unwrap_err().0,"DATABASE_ERROR");
        let tx = c.unchecked_transaction().unwrap();
        assert_eq!(bound_test_config_choice_connection(&c).unwrap_err().0,"DATABASE_ERROR");
        tx.rollback().unwrap();
    }

    #[test]
    fn chooser_open_uses_narrow_schema_validation_and_caps_connection() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("partial.db");
        let c = Connection::open(&path).unwrap();
        c.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT); INSERT INTO test_config_table VALUES (1,'名称')").unwrap();
        drop(c);
        assert!(open(&path).is_err());
        let chooser = open_test_config_choices(&path).unwrap();
        assert!(chooser.limit(Limit::SQLITE_LIMIT_LENGTH) <= 8 * 1024 * 1024);
        assert_eq!(test_config_choices(&chooser,&json!({})).unwrap()["choices"],json!([{"config_id":"1","config_name":"名称"}]));
        assert!(chooser.is_autocommit());
    }

    #[test]
    fn chooser_rejects_unusually_wide_table_metadata() {
        let c = Connection::open_in_memory().unwrap();
        let extras = (0..256).map(|i| format!("extra_{i} TEXT")).collect::<Vec<_>>().join(",");
        c.execute_batch(&format!("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT,{extras})")).unwrap();
        bound_test_config_choice_connection(&c).unwrap();
        assert!(test_config_choices(&c,&json!({})).unwrap_err().1.contains("字段过多"));
        assert!(c.is_autocommit());
    }

    #[test]
    fn oversized_row_returns_an_error_before_building_response() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT)").unwrap();
        c.execute("INSERT INTO test_config_table VALUES (1, ?1)", ["x".repeat(8 * 1024 * 1024)]).unwrap();
        assert!(configs(&c, &json!({})).unwrap_err().contains("查询结果过大"));
    }

    #[test]
    fn record_pagination_has_a_deterministic_tie_breaker() {
        let c = fixtures();
        c.execute_batch("UPDATE audio_data_table SET record_date='2026-01-01T00:00:00'").unwrap();
        let first = records(&c, &json!({"page":1,"page_size":1})).unwrap();
        let second = records(&c, &json!({"page":2,"page_size":1})).unwrap();
        assert_eq!(first["records"][0]["audio_data_id"], "3");
        assert_eq!(second["records"][0]["audio_data_id"], "2");
        assert!(first["records"][0].get("config_content").is_none());
    }

    #[test]
    fn missing_database_is_never_created() {
        let path = std::env::temp_dir().join(format!("jingchen-missing-{}.db", std::process::id()));
        assert!(!path.exists());
        assert!(open(&path).is_err());
        assert!(open_writable(&path).is_err());
        assert!(!path.exists());
    }

    pub(crate) fn complete_legacy_schema(c: &Connection) {
        for table in REQUIRED_TABLES.iter().filter(|&&table| table != "historical_metric_cache_table") {
            c.execute_batch(&format!("CREATE TABLE IF NOT EXISTS {table} (id INTEGER PRIMARY KEY)")).unwrap();
        }
        for (table, required) in REQUIRED_COLUMNS {
            let fields = table_columns(c, table).unwrap();
            for name in required.iter().filter(|&&name| !fields.iter().any(|column| column.0 == name)) {
                c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN \"{name}\" TEXT")).unwrap();
            }
        }
        let columns = CACHE_COLUMNS.iter().map(|(name, ty, required, primary)| format!("\"{name}\" {ty}{}{}", if *required { " NOT NULL" } else { "" }, if *primary { " PRIMARY KEY" } else { "" })).collect::<Vec<_>>().join(",");
        c.execute_batch(&format!("CREATE TABLE historical_metric_cache_table ({columns});
            CREATE UNIQUE INDEX required_unique ON historical_metric_cache_table(audio_data_id, config_hash, algorithm_version, channel_index, metric_key);
            CREATE INDEX required_audio ON historical_metric_cache_table(audio_data_id);
            CREATE INDEX required_product_date ON historical_metric_cache_table(product_model, record_date);
            CREATE INDEX required_metric_status ON historical_metric_cache_table(metric_key, status);")).unwrap();
    }

    #[test]
    fn schema_check_accepts_unrelated_expression_indexes_but_requires_legacy_indexes() {
        let c = Connection::open_in_memory().unwrap();
        complete_legacy_schema(&c);
        c.execute_batch("CREATE INDEX extra_expression ON historical_metric_cache_table(lower(product_model));").unwrap();
        assert!(validate_schema(&c).is_ok());
        c.execute_batch("DROP INDEX required_audio").unwrap();
        assert!(validate_schema(&c).is_err());
    }
}
