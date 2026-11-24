//! Edit only the legacy current-meter fields and keep the saved PLC binding
//! part of the same optimistic snapshot. Validation performs no device I/O.

use std::path::Path;

use jingchen_backend::legacy_config::normalize_current_meter;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row, TransactionBehavior};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::current_meter_io::{MeterPlan, MeterSettings};
use crate::database;

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

const FIELDS: &[&str] = &[
    "enabled",
    "source",
    "host",
    "port",
    "unit_id",
    "register_type",
    "register_address",
    "register_count",
    "data_type",
    "byte_order",
    "word_order",
    "scale",
    "offset",
    "poll_interval_ms",
    "timeout_ms",
];

struct Snapshot {
    plc_id: Option<i64>,
    plc_layout: Option<Value>,
    settings: Value,
    invalid_fields: Vec<&'static str>,
    revision: String,
}

pub(crate) fn call(method: &str, db_path: &Path, params: &Value) -> Result<Value> {
    let config_id = params["config_id"]
        .as_str()
        .filter(|id| !id.starts_with('0') && id.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid("配置 ID 无效"))?;
    match method {
        "config.current_meter_status" => {
            let conn = database::open_configuration(db_path, true).map_err(database_error)?;
            status(&conn, config_id)
        }
        "config.update_current_meter" => {
            let revision = params["revision"]
                .as_str()
                .filter(|value| {
                    value.len() == 64
                        && value
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                })
                .ok_or_else(|| invalid("电流表设置版本无效，请重新读取"))?;
            let settings = MeterSettings::parse(&params["settings"]).map_err(invalid)?;
            let settings = serde_json::to_value(settings).map_err(database_error)?;
            let mut conn = database::open_configuration(db_path, false).map_err(database_error)?;
            update(&mut conn, config_id, revision, settings)
        }
        _ => Err(("METHOD_NOT_FOUND", "未知的电流表设置操作".into())),
    }
}

fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn database_error(message: impl ToString) -> Error {
    ("DATABASE_ERROR", message.to_string())
}

fn unexpected_write() -> Error {
    ("DATABASE_ERROR", "电流表保存影响了其他数据，已回滚".into())
}

fn sqlite_scalar(row: &Row<'_>, index: usize) -> rusqlite::Result<Value> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(Value::Null),
        ValueRef::Integer(value) => Ok(json!(value)),
        ValueRef::Real(value) if value.is_finite() => Ok(json!(value)),
        ValueRef::Real(value) => Ok(json!({"invalid_real_bits":value.to_bits()})),
        ValueRef::Text(bytes) => {
            if let Some(text) = std::str::from_utf8(bytes)
                .ok()
                .filter(|text| text.len() <= 4096)
            {
                Ok(Value::String(text.to_owned()))
            } else {
                Ok(json!({"invalid_text_sha256":format!("{:x}", Sha256::digest(bytes))}))
            }
        }
        ValueRef::Blob(bytes) => {
            Ok(json!({"invalid_blob_sha256":format!("{:x}", Sha256::digest(bytes))}))
        }
    }
}

fn snapshot(conn: &Connection, config_id: i64) -> Result<Snapshot> {
    let columns = FIELDS
        .iter()
        .map(|field| format!("current_meter_{field}"))
        .collect::<Vec<_>>();
    let sql = format!(
        "SELECT plc_id, {} FROM main.test_config_table WHERE config_id=?1",
        columns.join(", ")
    );
    let (plc_id, raw) = conn
        .query_row(&sql, [config_id], |row| {
            let raw = columns
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    sqlite_scalar(row, index + 1).map(|value| (name.clone(), value))
                })
                .collect::<rusqlite::Result<Map<_, _>>>()?;
            Ok((row.get::<_, Option<i64>>(0)?, raw))
        })
        .optional()
        .map_err(database_error)?
        .ok_or_else(|| ("NOT_FOUND", "配置已不存在".into()))?;

    let plc_layout = if let Some(id) = plc_id {
        conn.query_row(
            "SELECT p.plc_name, p.plc_ip, p.plc_rack, p.plc_slot, p.plc_db_number, p.plc_poll_interval_ms, o.current_value_offset
             FROM main.plc_table p LEFT JOIN main.plc_field_offset_table o ON p.id=o.plc_id
             WHERE p.id=?1",
            [id],
            |row| (0..7).map(|index| sqlite_scalar(row, index)).collect::<rusqlite::Result<Vec<_>>>().map(Value::Array),
        )
        .optional().map_err(database_error)?
    } else {
        None
    };
    // Keep malformed values in the revision token, but give the editor a
    // repairable draft of scalar settings instead of unusable raw bytes.
    let mut draft = raw.clone();
    let mut invalid_fields = Vec::new();
    for (&field, column) in FIELDS.iter().zip(&columns) {
        let value = draft.get_mut(column).expect("queried setting column");
        if value.is_object() {
            invalid_fields.push(field);
            *value = Value::Null;
        }
    }
    let settings = normalize_current_meter(&draft).map_err(database_error)?;
    let bytes =
        serde_json::to_vec(&(config_id, plc_id, &raw, &plc_layout)).map_err(database_error)?;
    let mut digest = Sha256::new();
    digest.update(b"current-meter-settings-v1\0");
    digest.update(bytes);
    Ok(Snapshot {
        plc_id,
        plc_layout,
        settings,
        invalid_fields,
        revision: format!("{:x}", digest.finalize()),
    })
}

fn status(conn: &Connection, config_id: i64) -> Result<Value> {
    let tx = conn.unchecked_transaction().map_err(database_error)?;
    let saved = snapshot(&tx, config_id)?;
    let plc = saved.plc_id.filter(|id| *id > 0).map(|id| {
        let mut settings = saved.settings.clone();
        settings["source"] = json!("plc");
        settings["enabled"] = json!(true);
        let issue = MeterPlan::load(&tx, &json!({"plc_id": id, "current_meter": settings}))
            .err();
        let name = saved.plc_layout.as_ref().and_then(|v| v[0].as_str()).unwrap_or("");
        json!({"plc_id": id.to_string(), "name": name, "configured": issue.is_none(), "issue": issue})
    });
    tx.commit().map_err(database_error)?;
    Ok(json!({
        "config_id": config_id.to_string(),
        "revision": saved.revision,
        "settings": saved.settings,
        "plc": plc,
        "warning": (!saved.invalid_fields.is_empty())
            .then_some("旧库含有无效电流表字段。界面已使用可编辑的默认值，保存后会修复原字段。"),
    }))
}

fn update(conn: &mut Connection, config_id: i64, revision: &str, settings: Value) -> Result<Value> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    let before = snapshot(&tx, config_id)?;
    if before.revision != revision {
        return Err((
            "STALE_CONFIG",
            "电流表设置或 PLC 地址已变化，请重新读取".into(),
        ));
    }
    // Compile the same optional plan used by capture. Disabled configurations
    // retain their fields, and enabled PLC requires a readable REAL mapping.
    MeterPlan::load(
        &tx,
        &json!({"plc_id": before.plc_id, "current_meter": settings}),
    )
    .map_err(invalid)?;
    let mut fields = Vec::new();
    let mut values = Vec::new();
    for &field in FIELDS {
        if !before.invalid_fields.contains(&field) && before.settings[field] == settings[field] {
            continue;
        }
        fields.push(format!("current_meter_{field}=?"));
        let value = match &settings[field] {
            Value::Bool(value) => SqlValue::Integer(i64::from(*value)),
            Value::String(value) => SqlValue::Text(value.clone()),
            Value::Number(value) if value.is_i64() => {
                SqlValue::Integer(value.as_i64().expect("integer"))
            }
            Value::Number(value) => SqlValue::Real(value.as_f64().expect("finite setting")),
            _ => return Err(invalid("电流表设置字段无效")),
        };
        values.push(value);
    }
    let changed = !fields.is_empty();
    if changed {
        fields.push("updated_time=datetime('now','+8 hours')".into());
        values.push(SqlValue::Integer(config_id));
        let previous_changes = tx.total_changes();
        let updated = tx
            .execute(
                &format!(
                    "UPDATE OR ABORT main.test_config_table SET {} WHERE config_id=?",
                    fields.join(", ")
                ),
                params_from_iter(values),
            )
            .map_err(database_error)?;
        if updated != 1 || tx.total_changes() != previous_changes + 1 {
            return Err(unexpected_write());
        }
    }
    let after = snapshot(&tx, config_id)?;
    if !after.invalid_fields.is_empty()
        || after.settings != settings
        || after.plc_id != before.plc_id
        || after.plc_layout != before.plc_layout
    {
        return Err(unexpected_write());
    }
    tx.commit().map_err(|error| {
        if changed {
            (
                "COMMIT_UNCERTAIN",
                format!("电流表保存结果待核对（{error}）"),
            )
        } else {
            database_error(error)
        }
    })?;
    Ok(json!({"config_id": config_id.to_string(), "revision": after.revision, "changed": changed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG_ID: i64 = 9_007_199_254_740_993;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(
                config_id INTEGER PRIMARY KEY, plc_id INTEGER, updated_time TEXT, description TEXT,
                current_meter_enabled INTEGER, current_meter_source TEXT, current_meter_host TEXT,
                current_meter_port INTEGER, current_meter_unit_id INTEGER, current_meter_register_type TEXT,
                current_meter_register_address INTEGER, current_meter_register_count INTEGER,
                current_meter_data_type TEXT, current_meter_byte_order TEXT, current_meter_word_order TEXT,
                current_meter_scale REAL, current_meter_offset REAL, current_meter_poll_interval_ms INTEGER,
                current_meter_timeout_ms INTEGER);
             CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY,current_value_offset TEXT);
             CREATE TABLE audio_data_table(config_content TEXT);
             INSERT INTO audio_data_table VALUES('archive');
             INSERT INTO plc_table VALUES(3,'工位','127.0.0.1',0,1,1,200);
             INSERT INTO plc_field_offset_table VALUES(3,NULL);
             INSERT INTO test_config_table(config_id,plc_id,updated_time,description) VALUES
                (9007199254740993,3,'old','keep'), (9007199254740992,NULL,'older','neighbor');",
        )
        .unwrap();
        conn
    }

    fn revision(status: &Value) -> &str {
        status["revision"].as_str().unwrap()
    }

    #[test]
    fn legacy_defaults_are_read_only_and_write_is_exact_and_versioned() {
        let mut conn = fixture();
        let before = status(&conn, CONFIG_ID).unwrap();
        assert_eq!(before["config_id"], CONFIG_ID.to_string());
        assert_eq!(before["settings"]["enabled"], false);
        assert_eq!(before["settings"]["scale"], 0.001);
        assert_eq!(before["plc"]["configured"], false);
        let same = update(
            &mut conn,
            CONFIG_ID,
            revision(&before),
            before["settings"].clone(),
        )
        .unwrap();
        assert_eq!(same["changed"], false);
        assert_eq!(
            conn.query_row(
                "SELECT current_meter_enabled FROM test_config_table WHERE config_id=?1",
                [CONFIG_ID],
                |row| row.get::<_, Option<i64>>(0)
            )
            .unwrap(),
            None
        );

        let mut settings = before["settings"].clone();
        settings["enabled"] = json!(true);
        settings["host"] = json!("127.0.0.1");
        settings["data_type"] = json!("int16");
        settings["byte_order"] = json!("little");
        let saved = update(&mut conn, CONFIG_ID, revision(&before), settings.clone()).unwrap();
        assert_eq!(saved["changed"], true);
        let after = status(&conn, CONFIG_ID).unwrap();
        assert_eq!(after["settings"], settings);
        assert_eq!(revision(&after), revision(&saved));
        assert_eq!(
            update(
                &mut conn,
                CONFIG_ID,
                revision(&before),
                before["settings"].clone()
            )
            .unwrap_err()
            .0,
            "STALE_CONFIG"
        );
        assert_eq!(
            status(&conn, CONFIG_ID - 1).unwrap()["settings"]["enabled"],
            false
        );
        assert_eq!(
            conn.query_row(
                "SELECT description FROM test_config_table WHERE config_id=?1",
                [CONFIG_ID],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "keep"
        );
    }

    #[test]
    fn plc_meter_requires_current_mapping_and_rejects_changed_layout() {
        let mut conn = fixture();
        let before = status(&conn, CONFIG_ID).unwrap();
        let mut settings = before["settings"].clone();
        settings["source"] = json!("plc");
        settings["enabled"] = json!(true);
        assert_eq!(
            update(&mut conn, CONFIG_ID, revision(&before), settings.clone())
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        conn.execute(
            "UPDATE plc_field_offset_table SET current_value_offset='12.0' WHERE plc_id=3",
            [],
        )
        .unwrap();
        assert_eq!(
            update(&mut conn, CONFIG_ID, revision(&before), settings.clone())
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let after = status(&conn, CONFIG_ID).unwrap();
        assert_eq!(after["plc"]["configured"], true);
        update(&mut conn, CONFIG_ID, revision(&after), settings.clone()).unwrap();
        assert_eq!(status(&conn, CONFIG_ID).unwrap()["settings"], settings);
        assert_eq!(
            conn.query_row(
                "SELECT plc_id FROM test_config_table WHERE config_id=?",
                [CONFIG_ID],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            3
        );
    }

    #[test]
    fn update_with_legacy_trigger_side_effect_rolls_back_archived_values() {
        let mut conn = fixture();
        conn.execute_batch(
            "CREATE TRIGGER overwrite_archive AFTER UPDATE ON test_config_table BEGIN
                UPDATE audio_data_table SET config_content='unexpected';
             END;",
        )
        .unwrap();
        let before = status(&conn, CONFIG_ID).unwrap();
        let mut settings = before["settings"].clone();
        settings["host"] = json!("127.0.0.1");
        assert_eq!(
            update(&mut conn, CONFIG_ID, revision(&before), settings)
                .unwrap_err()
                .0,
            "DATABASE_ERROR"
        );
        assert_eq!(status(&conn, CONFIG_ID).unwrap(), before);
        assert_eq!(
            conn.query_row("SELECT config_content FROM audio_data_table", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "archive"
        );
    }

    #[test]
    fn malformed_legacy_host_can_be_repaired_without_read_time_mutation() {
        let mut conn = fixture();
        conn.execute(
            "UPDATE test_config_table SET current_meter_host=X'FF' WHERE config_id=?1",
            [CONFIG_ID],
        )
        .unwrap();
        let first = status(&conn, CONFIG_ID).unwrap();
        assert_eq!(first["settings"]["host"], "");
        assert!(first["warning"].is_string());
        assert_eq!(
            conn.query_row(
                "SELECT hex(current_meter_host) FROM test_config_table WHERE config_id=?1",
                [CONFIG_ID],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "FF"
        );

        conn.execute(
            "UPDATE test_config_table SET current_meter_host=X'FE' WHERE config_id=?1",
            [CONFIG_ID],
        )
        .unwrap();
        assert_eq!(
            update(
                &mut conn,
                CONFIG_ID,
                revision(&first),
                first["settings"].clone()
            )
            .unwrap_err()
            .0,
            "STALE_CONFIG"
        );
        let current = status(&conn, CONFIG_ID).unwrap();
        let repaired = update(
            &mut conn,
            CONFIG_ID,
            revision(&current),
            current["settings"].clone(),
        )
        .unwrap();
        assert_eq!(repaired["changed"], true);
        assert!(status(&conn, CONFIG_ID).unwrap()["warning"].is_null());
        assert_eq!(
            conn.query_row(
                "SELECT typeof(current_meter_host) FROM test_config_table WHERE config_id=?1",
                [CONFIG_ID],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "text"
        );
    }
}
