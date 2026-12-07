//! Narrow creation/rename operations for legacy test configurations.
//!
//! The caller supplies a dedicated writable legacy connection, checks its
//! user's permissions, and excludes capture/storage operations. Creation does
//! not create channel rows, AI bindings, files, or hardware resources.
use crate::config_id_history::next_config_id;
use crate::dashboard_layout::{default_develop_layout, default_layout};
use crate::legacy_config::{
    CAPTURE_HIGHPASS_20HZ_COLUMN, CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN,
    DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ,
};
use rusqlite::{
    params, params_from_iter, types::Value, Connection, OptionalExtension, Transaction,
    TransactionBehavior,
};
use std::collections::HashSet;

pub type ConfigError = (&'static str, String);
type Result<T> = std::result::Result<T, ConfigError>;

fn fail(code: &'static str, message: impl Into<String>) -> ConfigError {
    (code, message.into())
}
fn db_error(error: impl std::fmt::Display) -> ConfigError {
    fail("DATABASE_ERROR", format!("配置数据库操作失败：{error}"))
}

/// Python str.strip also treats the four information separators as whitespace.
pub(crate) fn config_name(value: &str) -> Result<&str> {
    let name =
        value.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    if name.is_empty() {
        return Err(fail("INVALID_ARGUMENT", "配置名称不能为空"));
    }
    if name.len() > 4096 || name.contains('\0') {
        return Err(fail("INVALID_ARGUMENT", "配置名称过长或包含无效字符"));
    }
    Ok(name)
}

fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    if !conn.is_autocommit() {
        return Err(fail(
            "EXISTING_TRANSACTION",
            "不能在已有数据库事务内修改配置",
        ));
    }
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)
}

fn columns(tx: &Transaction<'_>) -> Result<HashSet<String>> {
    let mut stmt = tx
        .prepare("PRAGMA main.table_info(test_config_table)")
        .map_err(db_error)?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_error)?
        .collect::<std::result::Result<HashSet<_>, _>>()
        .map_err(db_error)?;
    if !columns.contains("config_id") || !columns.contains("config_name") {
        return Err(fail("INVALID_SCHEMA", "配置表缺少 ID 或名称字段"));
    }
    Ok(columns)
}

pub(crate) fn duplicate(tx: &Transaction<'_>, name: &str, except_id: Option<i64>) -> Result<bool> {
    tx.query_row("SELECT EXISTS(SELECT 1 FROM main.test_config_table WHERE config_name=?1 AND (?2 IS NULL OR config_id<>?2))", params![name, except_id], |row| row.get(0)).map_err(db_error)
}

fn count_configs(tx: &Transaction<'_>) -> Result<i64> {
    tx.query_row("SELECT count(*) FROM main.test_config_table", [], |row| row.get(0)).map_err(db_error)
}

fn complete(tx: Transaction<'_>) -> Result<()> {
    tx.commit().map_err(|error| {
        fail(
            "COMMIT_UNCERTAIN",
            format!("配置提交结果未确认，请重新查询：{error}"),
        )
    })
}

/// Create one default configuration and return its SQLite config_id.
pub fn create_config(conn: &mut Connection, name: &str) -> Result<i64> {
    let name = config_name(name)?;
    let tx = begin(conn)?;
    let columns = columns(&tx)?;
    if duplicate(&tx, name, None)? {
        return Err(fail("DUPLICATE_NAME", format!("配置名称「{name}」已存在")));
    }
    let timestamp: String = tx
        .query_row("SELECT datetime('now','+8 hours')", [], |row| row.get(0))
        .map_err(db_error)?;
    let develop: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='managed_audio_input_table')",
        [],
        |row| row.get(0),
    ).map_err(db_error)?;
    let dashboard = if develop { default_develop_layout() } else { default_layout() };
    // Only the fields explicitly supplied by Python's create_config are
    // inserted. Unknown columns retain their own defaults; absent optional
    // columns in older schemas are omitted exactly as in ConfigService.
    let allocated_id = next_config_id(&tx).map_err(db_error)?;
    let mut values: Vec<(&str, Value)> = vec![
        ("config_name", Value::Text(name.into())),
        ("record_duration", 5.0.into()),
        ("analysis_duration", 3.0.into()),
        ("allow_incomplete_recording_analysis", 0.into()),
        ("scan_triggers_test", 0.into()),
        (CAPTURE_HIGHPASS_20HZ_COLUMN, 1.into()),
        (CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN, DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ.into()),
        ("selected_channels", Value::Text("[]".into())),
        (
            "result_dashboard_layout",
            Value::Text(dashboard.to_string()),
        ),
        ("analysis_window_offset_ms", 0.into()),
        ("created_time", timestamp.clone().into()),
        ("updated_time", timestamp.into()),
        ("current_meter_enabled", 0.into()),
        ("current_meter_source", Value::Text("modbus_tcp".into())),
        ("current_meter_host", Value::Text("".into())),
        ("current_meter_port", 502.into()),
        ("current_meter_unit_id", 1.into()),
        ("current_meter_register_type", Value::Text("input".into())),
        ("current_meter_register_address", 0.into()),
        ("current_meter_register_count", 1.into()),
        ("current_meter_data_type", Value::Text("uint16".into())),
        ("current_meter_byte_order", Value::Text("big".into())),
        ("current_meter_word_order", Value::Text("big".into())),
        ("current_meter_scale", 0.001.into()),
        ("current_meter_offset", 0.0.into()),
        ("current_meter_poll_interval_ms", 200.into()),
        ("current_meter_timeout_ms", 1000.into()),
    ];
    if let Some(id) = allocated_id {
        values.push(("config_id", id.into()));
    }
    let present: Vec<_> = values
        .into_iter()
        .filter(|(column, _)| columns.contains(*column))
        .collect();
    let names = present
        .iter()
        .map(|(name, _)| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; present.len()].join(",");
    let sql = format!("INSERT INTO main.test_config_table ({names}) VALUES ({placeholders})");
    let before_rows = count_configs(&tx)?;
    let before = tx.total_changes();
    let changed = tx
        .execute(
            &sql,
            params_from_iter(present.iter().map(|(_, value)| value)),
        )
        .map_err(db_error)?;
    if changed != 1 || tx.total_changes().checked_sub(before) != Some(1) || before_rows.checked_add(1) != Some(count_configs(&tx)?) {
        return Err(fail(
            "UNEXPECTED_SIDE_EFFECT",
            "配置创建触发了额外数据库修改，已回滚",
        ));
    }
    let id = tx.last_insert_rowid();
    if id <= 0 || allocated_id.is_some_and(|expected| expected != id) {
        return Err(fail("INVALID_SCHEMA", "无法确认新配置 ID，已回滚"));
    }
    let id_count: i64 = tx.query_row("SELECT count(*) FROM main.test_config_table WHERE config_id=?1", [id], |row| row.get(0)).map_err(db_error)?;
    if id_count != 1 { return Err(fail("INVALID_SCHEMA", "新配置 ID 不唯一，已回滚")); }
    let actual: Option<String> = tx
        .query_row(
            "SELECT config_name FROM main.test_config_table WHERE config_id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if actual.as_deref() != Some(name) {
        return Err(fail("UNEXPECTED_SIDE_EFFECT", "新配置内容异常，已回滚"));
    }
    complete(tx)?;
    Ok(id)
}

/// Rename only the selected row and its optional updated_time field. Returns
/// false for a no-op, preserving the existing timestamp and every other value.
pub fn rename_config(conn: &mut Connection, config_id: i64, name: &str) -> Result<bool> {
    if config_id <= 0 {
        return Err(fail("INVALID_ARGUMENT", "配置 ID 无效"));
    }
    let name = config_name(name)?;
    let tx = begin(conn)?;
    let columns = columns(&tx)?;
    let before_rows = count_configs(&tx)?;
    let id_count: i64 = tx.query_row("SELECT count(*) FROM main.test_config_table WHERE config_id=?1", [config_id], |row| row.get(0)).map_err(db_error)?;
    if id_count == 0 { return Err(fail("NOT_FOUND", "配置不存在或已被删除")); }
    if id_count != 1 { return Err(fail("INVALID_SCHEMA", "配置 ID 不唯一，无法安全重命名")); }
    let old: Option<String> = tx
        .query_row(
            "SELECT config_name FROM main.test_config_table WHERE config_id=?1",
            [config_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let old = old.ok_or_else(|| fail("NOT_FOUND", "配置不存在或已被删除"))?;
    if old == name {
        complete(tx)?;
        return Ok(false);
    }
    if duplicate(&tx, name, Some(config_id))? {
        return Err(fail("DUPLICATE_NAME", format!("配置名称「{name}」已存在")));
    }
    let sql = if columns.contains("updated_time") {
        "UPDATE main.test_config_table SET config_name=?1,updated_time=datetime('now','+8 hours') WHERE config_id=?2"
    } else {
        "UPDATE main.test_config_table SET config_name=?1 WHERE config_id=?2"
    };
    let before = tx.total_changes();
    let changed = tx
        .execute(sql, params![name, config_id])
        .map_err(db_error)?;
    if changed != 1 || tx.total_changes().checked_sub(before) != Some(1) || count_configs(&tx)? != before_rows {
        return Err(fail(
            "UNEXPECTED_SIDE_EFFECT",
            "重命名触发了额外数据库修改，已回滚",
        ));
    }
    let actual: String = tx
        .query_row(
            "SELECT config_name FROM main.test_config_table WHERE config_id=?1",
            [config_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if actual != name {
        return Err(fail("UNEXPECTED_SIDE_EFFECT", "重命名结果异常，已回滚"));
    }
    complete(tx)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    fn legacy_schema(conn: &Connection) {
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL UNIQUE, record_duration REAL NOT NULL, analysis_duration REAL NOT NULL, allow_incomplete_recording_analysis INTEGER NOT NULL, scan_triggers_test INTEGER NOT NULL, selected_channels TEXT NOT NULL, analysis_window_offset_ms INTEGER NOT NULL, created_time TEXT NOT NULL, updated_time TEXT NOT NULL, extra TEXT NOT NULL DEFAULT 'preserved'); CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, payload TEXT); CREATE TABLE test_config_ai_binding_table(binding_id INTEGER PRIMARY KEY, config_id INTEGER, payload TEXT);").unwrap();
    }

    fn row_values(conn: &Connection, id: i64) -> BTreeMap<String, Value> {
        let mut stmt = conn
            .prepare("SELECT * FROM test_config_table WHERE config_id=?1")
            .unwrap();
        let names: Vec<_> = stmt
            .column_names()
            .iter()
            .map(|name| name.to_string())
            .collect();
        stmt.query_row([id], |row| {
            names
                .iter()
                .enumerate()
                .map(|(index, name)| Ok((name.clone(), row.get(index)?)))
                .collect()
        })
        .unwrap()
    }

    #[test]
    fn create_config_does_not_reuse_the_highest_retired_config_id() {
        let mut conn = Connection::open_in_memory().unwrap();
        legacy_schema(&conn);
        assert_eq!(create_config(&mut conn, "first").unwrap(), 1);
        let retired = create_config(&mut conn, "retired").unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute("DELETE FROM test_config_table WHERE config_id=?1", [retired])
            .unwrap();
        crate::config_id_history::record_deletion(&tx, retired).unwrap();
        tx.commit().unwrap();

        assert_eq!(create_config(&mut conn, "replacement").unwrap(), 3);
    }

    #[test]
    fn rust_creation_initializes_all_develop_defaults() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE plc_table(id INTEGER PRIMARY KEY);
             CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             CREATE TABLE ai_toolchain_table(toolchain_id TEXT PRIMARY KEY);
             CREATE TABLE test_config_table(
                config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL UNIQUE,
                record_duration REAL NOT NULL, analysis_duration REAL NOT NULL,
                allow_incomplete_recording_analysis INTEGER NOT NULL, scan_triggers_test INTEGER NOT NULL,
                plc_id INTEGER REFERENCES plc_table(id), plc_device_key TEXT, plc_device_label TEXT,
                created_time TEXT NOT NULL, updated_time TEXT NOT NULL,
                input_hardware_device_id INTEGER, input_device_name TEXT, input_device_hostapi TEXT,
                input_device_samplerate REAL, output_device_name TEXT, output_device_hostapi TEXT,
                output_device_samplerate REAL, selected_channels TEXT NOT NULL,
                fault_types_json TEXT NOT NULL DEFAULT '[]',
                manual_judgment_buttons_visible INTEGER NOT NULL DEFAULT 0,
                vibration_view_channel_index INTEGER, result_dashboard_layout TEXT,
                analysis_window_offset_ms INTEGER NOT NULL, monitor_channel_index INTEGER,
                monitor_gain_db REAL, current_meter_enabled INTEGER NOT NULL,
                current_meter_source TEXT NOT NULL, current_meter_host TEXT,
                current_meter_port INTEGER NOT NULL, current_meter_unit_id INTEGER NOT NULL,
                current_meter_register_type TEXT NOT NULL, current_meter_register_address INTEGER NOT NULL,
                current_meter_register_count INTEGER NOT NULL, current_meter_data_type TEXT NOT NULL,
                current_meter_byte_order TEXT NOT NULL, current_meter_word_order TEXT NOT NULL,
                current_meter_scale REAL NOT NULL, current_meter_offset REAL NOT NULL,
                current_meter_poll_interval_ms INTEGER NOT NULL, current_meter_timeout_ms INTEGER NOT NULL
             );
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER PRIMARY KEY, config_id INTEGER);",
        )
        .unwrap();
        let rust_id = create_config(&mut conn, "  Rust 版本  ").unwrap();
        let rust = row_values(&conn, rust_id);
        assert_eq!(rust.get("config_name"), Some(&Value::Text("Rust 版本".into())));
        assert_eq!(rust.get("record_duration"), Some(&Value::Real(5.0)));
        assert_eq!(rust.get("analysis_duration"), Some(&Value::Real(3.0)));
        assert_eq!(rust.get("allow_incomplete_recording_analysis"), Some(&Value::Integer(0)));
        assert_eq!(rust.get("scan_triggers_test"), Some(&Value::Integer(0)));
        assert_eq!(rust.get("selected_channels"), Some(&Value::Text("[]".into())));
        assert_eq!(rust.get("fault_types_json"), Some(&Value::Text("[]".into())));
        assert_eq!(rust.get("manual_judgment_buttons_visible"), Some(&Value::Integer(0)));
        assert_eq!(
            rust.get("current_meter_host"),
            Some(&Value::Text("".into()))
        );
        assert_eq!(rust.get("current_meter_port"), Some(&Value::Integer(502)));
        assert_eq!(rust.get("current_meter_source"), Some(&Value::Text("modbus_tcp".into())));
        assert_eq!(
            rust.get("result_dashboard_layout"),
            Some(&Value::Text(default_develop_layout().to_string()))
        );
        assert_eq!(rust.get("monitor_gain_db"), Some(&Value::Null));
        assert_eq!(
            conn.query_row("SELECT count(*) FROM channel_config_table", [], |row| row
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM test_config_ai_binding_table",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        let time_valid: i64 = conn.query_row("SELECT abs((julianday(created_time)-julianday('now','+8 hours'))*86400)<120 FROM test_config_table WHERE config_id=?1", [rust_id], |row| row.get(0)).unwrap();
        assert_eq!(time_valid, 1);
    }

    #[test]
    fn capture_highpass_is_written_on_only_if_the_column_exists() {
        let mut conn = Connection::open_in_memory().unwrap();
        legacy_schema(&conn);
        let first = create_config(&mut conn, "unmigrated").unwrap();
        let key = crate::legacy_config::CAPTURE_HIGHPASS_20HZ_COLUMN;
        assert!(!row_values(&conn, first).contains_key(key));
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN capture_highpass_20hz_enabled INTEGER DEFAULT 0").unwrap();
        let second = create_config(&mut conn, "migrated").unwrap();
        assert_eq!(row_values(&conn, second)[key], Value::Integer(1));
    }

    #[test]
    fn legacy_optional_columns_and_unknown_defaults_are_preserved() {
        let mut conn = Connection::open_in_memory().unwrap();
        legacy_schema(&conn);
        let id = create_config(&mut conn, "测试").unwrap();
        let row = row_values(&conn, id);
        assert_eq!(row["record_duration"], Value::Real(5.0));
        assert_eq!(row["analysis_duration"], Value::Real(3.0));
        assert_eq!(row["selected_channels"], Value::Text("[]".into()));
        assert_eq!(row["extra"], Value::Text("preserved".into()));
        assert!(!row.contains_key("result_dashboard_layout"));
        assert!(!row.contains_key("current_meter_host"));
    }

    #[test]
    fn develop_without_optional_fields_preserves_unknown_defaults() {
        let mut conn = Connection::open_in_memory().unwrap();
        legacy_schema(&conn);
        conn.execute_batch(
            "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             ALTER TABLE test_config_table ADD COLUMN fault_types_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE test_config_table ADD COLUMN manual_judgment_buttons_visible INTEGER NOT NULL DEFAULT 0;",
        ).unwrap();
        let rust_id = create_config(&mut conn, "Rust 旧库").unwrap();
        let rust = row_values(&conn, rust_id);
        assert_eq!(rust["record_duration"], Value::Real(5.0));
        assert_eq!(rust["analysis_duration"], Value::Real(3.0));
        assert_eq!(rust["fault_types_json"], Value::Text("[]".into()));
        assert_eq!(rust["manual_judgment_buttons_visible"], Value::Integer(0));
        assert_eq!(rust["extra"], Value::Text("preserved".into()));
    }

    #[test]
    fn unknown_required_field_without_a_default_is_never_guessed() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL, unknown_required TEXT NOT NULL)").unwrap();
        assert_eq!(
            create_config(&mut conn, "测试").unwrap_err().0,
            "DATABASE_ERROR"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM test_config_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn rename_changes_only_name_and_timestamp_and_keeps_related_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        legacy_schema(&conn);
        let id = create_config(&mut conn, "原名").unwrap();
        conn.execute("UPDATE test_config_table SET updated_time='2000-01-01 00:00:00', extra='raw' WHERE config_id=?1", [id]).unwrap();
        conn.execute(
            "INSERT INTO channel_config_table VALUES(1,?1,'channel')",
            [id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO test_config_ai_binding_table VALUES(1,?1,'ai')",
            [id],
        )
        .unwrap();
        let before = row_values(&conn, id);
        assert!(rename_config(&mut conn, id, "  新名  ").unwrap());
        let after = row_values(&conn, id);
        assert_eq!(after["config_name"], Value::Text("新名".into()));
        assert_ne!(after["updated_time"], before["updated_time"]);
        for (key, value) in &before {
            if key != "config_name" && key != "updated_time" {
                assert_eq!(after.get(key), Some(value));
            }
        }
        assert_eq!(
            conn.query_row(
                "SELECT payload FROM channel_config_table WHERE config_id=?1",
                [id],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "channel"
        );
        assert_eq!(
            conn.query_row(
                "SELECT payload FROM test_config_ai_binding_table WHERE config_id=?1",
                [id],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "ai"
        );
        let timestamp = after["updated_time"].clone();
        assert!(!rename_config(&mut conn, id, "新名").unwrap());
        assert_eq!(row_values(&conn, id)["updated_time"], timestamp);
    }

    #[test]
    fn duplicate_names_invalid_input_and_nested_transactions_cannot_modify_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        legacy_schema(&conn);
        let first = create_config(&mut conn, "Alpha").unwrap();
        let second = create_config(&mut conn, "Beta").unwrap();
        assert_eq!(
            create_config(&mut conn, " \u{1c}Alpha\u{1f} ")
                .unwrap_err()
                .0,
            "DUPLICATE_NAME"
        );
        assert_eq!(
            rename_config(&mut conn, second, "Alpha").unwrap_err().0,
            "DUPLICATE_NAME"
        );
        assert_eq!(
            rename_config(&mut conn, 999, "Other").unwrap_err().0,
            "NOT_FOUND"
        );
        assert_eq!(
            create_config(&mut conn, " \t").unwrap_err().0,
            "INVALID_ARGUMENT"
        );
        conn.execute_batch("BEGIN").unwrap();
        assert_eq!(
            rename_config(&mut conn, first, "Other").unwrap_err().0,
            "EXISTING_TRANSACTION"
        );
        assert_eq!(
            create_config(&mut conn, "Other").unwrap_err().0,
            "EXISTING_TRANSACTION"
        );
        conn.execute_batch("ROLLBACK").unwrap();
        assert_eq!(
            row_values(&conn, first)["config_name"],
            Value::Text("Alpha".into())
        );
        assert_eq!(
            row_values(&conn, second)["config_name"],
            Value::Text("Beta".into())
        );
    }

    #[test]
    fn unexpected_trigger_side_effects_and_constraints_roll_back() {
        let mut conn = Connection::open_in_memory().unwrap();
        legacy_schema(&conn);
        conn.execute_batch("CREATE TABLE audit(note TEXT); CREATE TRIGGER add_audit AFTER INSERT ON test_config_table BEGIN INSERT INTO audit VALUES('unexpected'); END;").unwrap();
        assert_eq!(
            create_config(&mut conn, "C").unwrap_err().0,
            "UNEXPECTED_SIDE_EFFECT"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM test_config_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM audit", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        conn.execute_batch("DROP TRIGGER add_audit").unwrap();
        let id = create_config(&mut conn, "C").unwrap();
        conn.execute_batch("CREATE TRIGGER rename_audit AFTER UPDATE ON test_config_table BEGIN INSERT INTO audit VALUES('unexpected'); END;").unwrap();
        assert_eq!(
            rename_config(&mut conn, id, "New").unwrap_err().0,
            "UNEXPECTED_SIDE_EFFECT"
        );
        assert_eq!(
            row_values(&conn, id)["config_name"],
            Value::Text("C".into())
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM audit", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        conn.execute_batch("DROP TRIGGER rename_audit; CREATE TRIGGER fail_rename BEFORE UPDATE ON test_config_table BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
        assert_eq!(
            rename_config(&mut conn, id, "New").unwrap_err().0,
            "DATABASE_ERROR"
        );
        assert_eq!(
            row_values(&conn, id)["config_name"],
            Value::Text("C".into())
        );
    }

    #[test]
    fn replace_constraints_cannot_silently_delete_an_existing_config() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL UNIQUE, slot TEXT NOT NULL UNIQUE ON CONFLICT REPLACE DEFAULT 'shared'); INSERT INTO test_config_table(config_name) VALUES('original');").unwrap();
        assert_eq!(create_config(&mut conn, "new").unwrap_err().0, "UNEXPECTED_SIDE_EFFECT");
        assert_eq!(conn.query_row("SELECT count(*) FROM test_config_table", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(conn.query_row("SELECT config_name FROM test_config_table", [], |row| row.get::<_, String>(0)).unwrap(), "original");
    }

    #[test]
    fn duplicate_ids_cannot_be_hidden_by_an_ignore_trigger() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER, config_name TEXT NOT NULL); INSERT INTO test_config_table VALUES(7,'one'); INSERT INTO test_config_table VALUES(7,'two'); CREATE TRIGGER skip_first BEFORE UPDATE ON test_config_table WHEN OLD.config_name='one' BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        assert_eq!(rename_config(&mut conn, 7, "new").unwrap_err().0, "INVALID_SCHEMA");
        let names: String = conn.query_row("SELECT group_concat(config_name, ',') FROM test_config_table ORDER BY rowid", [], |row| row.get(0)).unwrap();
        assert_eq!(names, "one,two");
        let mut other = Connection::open_in_memory().unwrap();
        other.execute_batch("CREATE TABLE test_config_table(config_id INTEGER DEFAULT 7, config_name TEXT NOT NULL); INSERT INTO test_config_table(config_name) VALUES('existing');").unwrap();
        assert_eq!(create_config(&mut other, "new").unwrap_err().0, "INVALID_SCHEMA");
        assert_eq!(other.query_row("SELECT count(*) FROM test_config_table", [], |row| row.get::<_,i64>(0)).unwrap(), 1);
    }

    #[test]
    fn deferred_commit_failure_preserves_existing_rows_and_rolls_back_new_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE approved(name TEXT PRIMARY KEY); INSERT INTO approved VALUES('valid'); CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL UNIQUE REFERENCES approved(name) DEFERRABLE INITIALLY DEFERRED);").unwrap();
        let id = create_config(&mut conn, "valid").unwrap();
        assert_eq!(
            create_config(&mut conn, "invalid").unwrap_err().0,
            "COMMIT_UNCERTAIN"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM test_config_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            rename_config(&mut conn, id, "invalid").unwrap_err().0,
            "COMMIT_UNCERTAIN"
        );
        assert_eq!(
            row_values(&conn, id)["config_name"],
            Value::Text("valid".into())
        );
    }

    #[test]
    fn concurrent_creation_cannot_duplicate_names_even_without_a_unique_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL)").unwrap();
        drop(conn);
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let db = db.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut conn = Connection::open(db).unwrap();
                    conn.busy_timeout(Duration::from_secs(3)).unwrap();
                    barrier.wait();
                    create_config(&mut conn, "concurrent")
                })
            })
            .collect();
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(("DUPLICATE_NAME", _))))
                .count(),
            1
        );
        let conn = Connection::open(db).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM test_config_table WHERE config_name='concurrent'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn concurrent_renames_cannot_claim_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL); INSERT INTO test_config_table VALUES(1,'one'); INSERT INTO test_config_table VALUES(2,'two');").unwrap();
        drop(conn);
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = (1..=2)
            .map(|id| {
                let db = db.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut conn = Connection::open(db).unwrap();
                    conn.busy_timeout(Duration::from_secs(3)).unwrap();
                    barrier.wait();
                    rename_config(&mut conn, id, "same")
                })
            })
            .collect();
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Ok(true)))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(("DUPLICATE_NAME", _))))
                .count(),
            1
        );
        let conn = Connection::open(db).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM test_config_table WHERE config_name='same'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
}
