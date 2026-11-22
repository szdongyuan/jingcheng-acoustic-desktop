//! Edit the existing barcode-trigger flag without changing a legacy schema.

use std::path::Path;

use rusqlite::{params, types::ValueRef, Connection, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use jingchen_backend::config_id_history::ConfigIdHistory;

use crate::database;

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
pub(crate) const SCANNER_INGRESS_SCHEMA: &str = "develop-scanner-ingress/v1";

struct Snapshot {
    integer: Option<i64>,
    revision: Option<String>,
}

pub(crate) fn call(method: &str, db_path: &Path, params: &Value) -> Result<Value> {
    let config_id = config_id(&params["config_id"])?;
    match method {
        "config.scan_status" => {
            let conn = database::open_device_settings(db_path, true).map_err(db_error)?;
            inspect(&conn, config_id)
        }
        "config.update_scan" => {
            let enabled = params["enabled"]
                .as_bool()
                .ok_or_else(|| invalid("扫码启用状态无效"))?;
            let revision = params["revision"]
                .as_str()
                .filter(|value| {
                    value.len() == 64
                        && value
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                })
                .ok_or_else(|| invalid("扫码设置版本无效，请重新读取"))?;
            let mut conn = database::open_device_settings(db_path, false).map_err(db_error)?;
            update(&mut conn, config_id, revision, enabled)
        }
        _ => Err(("METHOD_NOT_FOUND", "未知扫码设置操作".into())),
    }
}

/// Develop stores configuration independently of its run database.  This
/// endpoint edits only the flag; it does not start a scanner or a PLC link.
pub(crate) fn call_develop(method: &str, db_path: &Path, params: &Value) -> Result<Value> {
    let id = config_id(&params["config_id"])?;
    let read_only = match method {
        "config.scan_status" => true,
        "config.update_scan" => false,
        _ => return Err(("METHOD_NOT_FOUND", "未知扫码设置操作".into())),
    };
    let mut conn = database::open_configuration(db_path, read_only).map_err(db_error)?;
    if !database::uses_managed_audio_input(&conn).map_err(db_error)? {
        return Err(("FEATURE_UNAVAILABLE", "当前配置库不是 develop 格式".into()));
    }
    if read_only {
        return inspect(&conn, id);
    }
    let enabled = params["enabled"]
        .as_bool()
        .ok_or_else(|| invalid("扫码启用状态无效"))?;
    let revision = params["revision"]
        .as_str()
        .filter(|value| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| invalid("扫码设置版本无效，请重新读取"))?;
    update(&mut conn, id, revision, enabled)
}

/// Called in the *same* read transaction as capture configuration and
/// hardware mapping. A stale selection or malformed flag never starts audio.
pub(crate) fn require_develop_scanner(
    tx: &Transaction<'_>,
    config_id: i64,
    expected_generation: Option<&str>,
) -> Result<()> {
    let history = ConfigIdHistory::read(tx).map_err(db_error)?;
    let current = history.generation(config_id).map_err(db_error)?;
    if current.as_deref() != expected_generation {
        return Err(("CONFIG_SELECTION_CHANGED", "扫码配置已变化，请重新选择".into()));
    }
    let snapshot = Snapshot::read(tx, config_id)?;
    if snapshot.revision.is_none() {
        return Err(("FEATURE_UNAVAILABLE", "当前数据库缺少扫码启动字段".into()));
    }
    match snapshot.integer {
        Some(1) => Ok(()),
        Some(0) => Err(("SCAN_DISABLED", "该配置尚未启用扫码触发".into())),
        _ => Err(("CONFIG_ERROR", "扫码启用状态无效，请检查配置".into())),
    }
}

/// Structural check of a stored scanner declaration, not proof of the
/// physical scanner time. The original journal must separately match the
/// entire frozen configuration and its bound source cursor.
pub(crate) fn valid_scanner_evidence(config_id: i64, snapshot: &Value) -> bool {
    let expected_id = config_id.to_string();
    let order = &snapshot["workorder"];
    let sn = order["sn"].as_str();
    let evidence = &order["scanner_ingress"];
    let generation = evidence.get("config_generation");
    let valid_generation = match generation {
        Some(Value::Null) => true,
        Some(Value::String(value)) => jingchen_backend::config_id_history::is_generation(value),
        _ => false,
    };
    evidence.as_object().is_some_and(|object| object.len() == 6)
        && evidence["schema"].as_str() == Some(SCANNER_INGRESS_SCHEMA)
        && evidence["config_id"].as_str() == Some(expected_id.as_str())
        && evidence["scan_id"].as_str().is_some_and(|id| {
            (1..=64).contains(&id.len())
                && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        && valid_generation
        && evidence["position"].as_str() == Some("resident_cursor_after_configuration_snapshot")
        && evidence["trigger_clock_verified"].as_bool() == Some(false)
        && sn.is_some_and(|sn| !sn.is_empty() && sn.len() <= 1024 && sn.trim() == sn
            && !sn.chars().any(char::is_control))
}

fn config_id(value: &Value) -> Result<i64> {
    value
        .as_str()
        .filter(|id| {
            (1..=19).contains(&id.len())
                && !id.starts_with('0')
                && id.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| invalid("配置 ID 无效"))
}

fn inspect(conn: &Connection, config_id: i64) -> Result<Value> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let saved = Snapshot::read(&tx, config_id)?;
    tx.commit().map_err(db_error)?;
    Ok(saved.response(config_id))
}

fn update(conn: &mut Connection, config_id: i64, revision: &str, enabled: bool) -> Result<Value> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let before = Snapshot::read(&tx, config_id)?;
    let current = before
        .revision
        .as_deref()
        .ok_or_else(|| ("FEATURE_UNAVAILABLE", "当前数据库缺少扫码启动字段".into()))?;
    if revision != current {
        return Err(("STALE_CONFIG", "扫码设置已变化，请重新读取后保存".into()));
    }

    let changed = before.enabled() != enabled;
    let saved = if changed {
        let flag = i64::from(enabled);
        let changes_before = tx.total_changes();
        let updated = tx
            .execute(
                "UPDATE OR ABORT main.test_config_table SET scan_triggers_test=?1
             WHERE config_id=?2 AND typeof(config_id)='integer'",
                params![flag, config_id],
            )
            .map_err(db_error)?;
        if updated != 1 || tx.total_changes().checked_sub(changes_before) != Some(1) {
            return Err(side_effect());
        }
        let after = Snapshot::read(&tx, config_id)?;
        if after.integer != Some(flag) {
            return Err(side_effect());
        }
        after
    } else {
        // Legacy noninteger values are disabled. A no-op should leave their
        // original SQLite representation intact.
        before
    };
    tx.commit().map_err(|error| {
        if changed {
            (
                "COMMIT_UNCERTAIN",
                format!("扫码设置提交结果待核对（{error}）"),
            )
        } else {
            db_error(error)
        }
    })?;
    let mut response = saved.response(config_id);
    response["changed"] = json!(changed);
    Ok(response)
}

impl Snapshot {
    fn read(tx: &Transaction<'_>, config_id: i64) -> Result<Self> {
        let generation = ConfigIdHistory::read(tx)
            .and_then(|history| history.generation(config_id))
            .map_err(db_error)?;
        let (available, has_created_time): (bool, bool) = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('test_config_table','main')
                 WHERE name='scan_triggers_test' COLLATE NOCASE),
                    EXISTS(SELECT 1 FROM pragma_table_info('test_config_table','main')
                 WHERE name='created_time' COLLATE NOCASE)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db_error)?;
        let flag_column = if available {
            "scan_triggers_test"
        } else {
            "NULL"
        };
        let creation_column = if has_created_time {
            "created_time"
        } else {
            "NULL"
        };
        let mut statement = tx
            .prepare(&format!(
                "SELECT {flag_column},{creation_column} FROM main.test_config_table
             WHERE config_id=?1 AND typeof(config_id)='integer' LIMIT 2"
            ))
            .map_err(db_error)?;
        let mut rows = statement.query([config_id]).map_err(db_error)?;
        let row = rows
            .next()
            .map_err(db_error)?
            .ok_or_else(|| ("NOT_FOUND", "配置不存在或已被删除".into()))?;
        let flag = row.get_ref(0).map_err(db_error)?;
        let integer = match flag {
            ValueRef::Integer(value) => Some(value),
            _ => None,
        };
        let revision = if available {
            let mut hash = Sha256::new();
            hash.update(b"jingchen-config-scan-v2\0");
            hash.update(config_id.to_le_bytes());
            match generation {
                Some(generation) => {
                    hash.update([1]);
                    hash.update(generation.as_bytes());
                }
                None => hash.update([0]),
            }
            hash.update([u8::from(has_created_time)]);
            hash_value(&mut hash, flag);
            hash_value(&mut hash, row.get_ref(1).map_err(db_error)?);
            Some(format!("{:x}", hash.finalize()))
        } else {
            None
        };
        if rows.next().map_err(db_error)?.is_some() {
            return Err(("INVALID_SCHEMA", "存在重复的配置 ID".into()));
        }
        Ok(Self { integer, revision })
    }

    fn enabled(&self) -> bool {
        self.integer == Some(1)
    }

    fn response(&self, config_id: i64) -> Value {
        json!({
            "config_id": config_id.to_string(),
            "available": self.revision.is_some(),
            "enabled": self.enabled(),
            "revision": self.revision,
        })
    }
}

fn hash_value(hash: &mut Sha256, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => hash.update([0]),
        ValueRef::Integer(value) => {
            hash.update([1]);
            hash.update(value.to_le_bytes());
        }
        ValueRef::Real(value) => {
            hash.update([2]);
            hash.update(value.to_bits().to_le_bytes());
        }
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            hash.update([if matches!(value, ValueRef::Text(_)) {
                3
            } else {
                4
            }]);
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
    }
}

fn invalid(message: &str) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> Error {
    (
        "DATABASE_ERROR",
        format!("无法读取或保存扫码设置（{error}）"),
    )
}

fn side_effect() -> Error {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "扫码设置的写入结果不符，已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::types::Value as SqlValue;

    const CONFIG: i64 = 9_007_199_254_740_993;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, scan_triggers_test,
                                           created_time TEXT, updated_time TEXT, description TEXT);",
        ).unwrap();
        conn.execute(
            "INSERT INTO test_config_table VALUES(?1,0,'created','old time','keep')",
            [CONFIG],
        )
        .unwrap();
        conn
    }

    fn revision(value: &Value) -> &str {
        value["revision"].as_str().unwrap()
    }

    #[test]
    fn exact_id_and_atomic_scan_flag_compare_and_swap() {
        assert_eq!(config_id(&json!(CONFIG.to_string())).unwrap(), CONFIG);
        for invalid_id in [
            json!(CONFIG),
            json!("01"),
            json!(" 1"),
            json!("0"),
            json!("9223372036854775808"),
        ] {
            assert_eq!(config_id(&invalid_id).unwrap_err().0, "INVALID_ARGUMENT");
        }

        let mut conn = fixture();
        let before = inspect(&conn, CONFIG).unwrap();
        assert_eq!(before["config_id"], CONFIG.to_string());
        assert_eq!(before["available"], true);
        assert_eq!(before["enabled"], false);
        let after = update(&mut conn, CONFIG, revision(&before), true).unwrap();
        assert_eq!(after["changed"], true);
        assert_eq!(after["enabled"], true);
        assert_ne!(revision(&before), revision(&after));
        assert_eq!(
            update(&mut conn, CONFIG, revision(&before), false)
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let same = update(&mut conn, CONFIG, revision(&after), true).unwrap();
        assert_eq!(same["changed"], false);
        assert_eq!(same["revision"], after["revision"]);
        let row: (i64, String, String) = conn
            .query_row(
                "SELECT scan_triggers_test,updated_time,description FROM test_config_table",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (1, "old time".into(), "keep".into()));
    }

    #[test]
    fn only_sqlite_integer_one_enables_and_disabled_noop_preserves_storage() {
        let mut conn = fixture();
        for value in [
            SqlValue::Null,
            SqlValue::Text("1".into()),
            SqlValue::Real(1.0),
            SqlValue::Blob(vec![1]),
            SqlValue::Integer(2),
            SqlValue::Integer(-1),
        ] {
            conn.execute(
                "UPDATE test_config_table SET scan_triggers_test=?1",
                [&value],
            )
            .unwrap();
            let status = inspect(&conn, CONFIG).unwrap();
            assert_eq!(status["enabled"], false);
            assert_eq!(
                update(&mut conn, CONFIG, revision(&status), false).unwrap()["changed"],
                false
            );
            let stored: SqlValue = conn
                .query_row(
                    "SELECT scan_triggers_test FROM test_config_table",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, value);
        }
        let old = inspect(&conn, CONFIG).unwrap();
        conn.execute("UPDATE test_config_table SET scan_triggers_test=0", [])
            .unwrap();
        assert_eq!(inspect(&conn, CONFIG).unwrap()["enabled"], false);
        assert_eq!(
            update(&mut conn, CONFIG, revision(&old), true)
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
    }

    #[test]
    fn legacy_schema_without_flag_is_unavailable_and_unchanged() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY); INSERT INTO test_config_table VALUES(1)").unwrap();
        let before = inspect(&conn, 1).unwrap();
        assert_eq!(
            before,
            json!({"config_id":"1","available":false,"enabled":false,"revision":null})
        );
        assert_eq!(
            update(&mut conn, 1, &"0".repeat(64), true).unwrap_err().0,
            "FEATURE_UNAVAILABLE"
        );
        assert_eq!(inspect(&conn, 1).unwrap(), before);
        assert_eq!(inspect(&conn, 2).unwrap_err().0, "NOT_FOUND");
    }

    #[test]
    fn trigger_side_effects_are_rolled_back() {
        let mut conn = fixture();
        conn.execute_batch(
            "CREATE TRIGGER unrelated AFTER UPDATE OF scan_triggers_test ON test_config_table
             BEGIN UPDATE test_config_table SET description='unexpected'; END;",
        )
        .unwrap();
        let before = inspect(&conn, CONFIG).unwrap();
        assert_eq!(
            update(&mut conn, CONFIG, revision(&before), true)
                .unwrap_err()
                .0,
            "UNEXPECTED_SIDE_EFFECT"
        );
        assert_eq!(inspect(&conn, CONFIG).unwrap(), before);
        let description: String = conn
            .query_row("SELECT description FROM test_config_table", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(description, "keep");
    }

    #[test]
    fn scanner_checks_flag_and_config_generation_in_the_same_snapshot() {
        let mut conn = fixture();
        let tx = conn.transaction().unwrap();
        assert_eq!(require_develop_scanner(&tx, CONFIG, None).unwrap_err().0, "SCAN_DISABLED");
        tx.commit().unwrap();
        conn.execute("UPDATE test_config_table SET scan_triggers_test=1", []).unwrap();
        let tx = conn.transaction().unwrap();
        require_develop_scanner(&tx, CONFIG, None).unwrap();
        tx.commit().unwrap();
        let before = inspect(&conn, CONFIG).unwrap();
        conn.execute_batch("CREATE TABLE jingchen_config_id_history_v1(config_id INTEGER PRIMARY KEY, generation TEXT NOT NULL)").unwrap();
        conn.execute("INSERT INTO jingchen_config_id_history_v1 VALUES(?1,?2)",
            params![CONFIG, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]).unwrap();
        let after = inspect(&conn, CONFIG).unwrap();
        assert_ne!(revision(&before), revision(&after));
        assert_eq!(update(&mut conn, CONFIG, revision(&before), false).unwrap_err().0, "STALE_CONFIG");
        let tx = conn.transaction().unwrap();
        assert_eq!(require_develop_scanner(&tx, CONFIG, None).unwrap_err().0, "CONFIG_SELECTION_CHANGED");
        require_develop_scanner(&tx, CONFIG, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).unwrap();
        tx.commit().unwrap();
        conn.execute("UPDATE test_config_table SET scan_triggers_test='invalid'", []).unwrap();
        let tx = conn.transaction().unwrap();
        assert_eq!(require_develop_scanner(&tx, CONFIG, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).unwrap_err().0, "CONFIG_ERROR");
    }

    #[test]
    fn stored_scanner_evidence_requires_exact_identity_and_unverified_timing() {
        let mut snapshot = json!({"workorder":{"sn":"SN-01", "scanner_ingress":{
            "schema":"develop-scanner-ingress/v1", "scan_id":"scan-1", "config_id":"32",
            "config_generation":null, "position":"resident_cursor_after_configuration_snapshot",
            "trigger_clock_verified":false,
        }}});
        assert!(valid_scanner_evidence(32, &snapshot));
        assert!(!valid_scanner_evidence(33, &snapshot));
        snapshot["workorder"]["scanner_ingress"]["trigger_clock_verified"] = json!(true);
        assert!(!valid_scanner_evidence(32, &snapshot));
        snapshot["workorder"]["scanner_ingress"]["trigger_clock_verified"] = json!(false);
        snapshot["workorder"]["sn"] = json!("wrong\nvalue");
        assert!(!valid_scanner_evidence(32, &snapshot));
    }

    #[test]
    fn concurrent_flag_change_does_not_mix_a_capture_configuration_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("configuration.db");
        let mut reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,scan_triggers_test INTEGER,created_time TEXT,description TEXT); INSERT INTO test_config_table VALUES(1,1,'created','old');").unwrap();
        let writer = Connection::open(&path).unwrap();
        let tx = reader.transaction().unwrap();
        require_develop_scanner(&tx, 1, None).unwrap();
        writer.execute("UPDATE test_config_table SET scan_triggers_test=0,description='new' WHERE config_id=1", []).unwrap();
        let description: String = tx.query_row("SELECT description FROM test_config_table WHERE config_id=1", [], |row| row.get(0)).unwrap();
        assert_eq!(description, "old");
        require_develop_scanner(&tx, 1, None).unwrap();
        tx.commit().unwrap();
        let tx = reader.transaction().unwrap();
        assert_eq!(require_develop_scanner(&tx, 1, None).unwrap_err().0, "SCAN_DISABLED");
    }
}
