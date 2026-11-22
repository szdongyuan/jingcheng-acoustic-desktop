//! Bind an existing local PLC profile to one legacy configuration.

use std::path::Path;

use jingchen_backend::{config_id_history::ConfigIdHistory, config_read, legacy_config};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::database;
use crate::plc_settings::{binding_catalog, PlcProfileSummary};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

const LOCAL_METADATA: &[&str] = &["plc_device_key", "plc_device_label"];

struct Snapshot {
    config: Value,
    plc_id: Option<i64>,
    revision: String,
    profiles: Vec<PlcProfileSummary>,
    requires_plc: bool,
}

pub(crate) fn call(method: &str, db_path: &Path, params: &Value) -> Result<Value> {
    let config_id = positive_id(&params["config_id"], "配置 ID 无效")?;
    match method {
        "config.plc_status" => {
            let conn = database::open_config_check(db_path).map_err(db_error)?;
            inspect(&conn, config_id)
        }
        "config.update_plc" => {
            let revision = params["revision"]
                .as_str()
                .filter(|value| {
                    value.len() == 64
                        && value
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                })
                .ok_or_else(|| invalid("PLC 绑定版本无效，请重新读取"))?;
            let plc_id = match params.get("plc_id") {
                Some(Value::Null) => None,
                Some(value) => Some(positive_id(value, "PLC ID 无效")?),
                None => return Err(invalid("缺少 PLC 绑定选项")),
            };
            let mut conn = database::open_writable(db_path).map_err(db_error)?;
            update(&mut conn, config_id, revision, plc_id)
        }
        _ => Err(("METHOD_NOT_FOUND", "未知的 PLC 绑定操作".into())),
    }
}

/// Read or update the actual develop configuration store, without opening a
/// run/archive database or issuing any PLC network operation.
pub(crate) fn call_develop(method: &str, db_path: &Path, params: &Value) -> Result<Value> {
    let read_only = match method {
        "config.plc_status" => true,
        "config.update_plc" => false,
        _ => return Err(("METHOD_NOT_FOUND", "未知的 PLC 绑定操作".into())),
    };
    let config_id = positive_id(&params["config_id"], "配置 ID 无效")?;
    let mut conn = database::open_configuration(db_path, read_only).map_err(db_error)?;
    if !database::uses_managed_audio_input(&conn).map_err(db_error)? {
        return Err(("INVALID_SCHEMA", "此操作需要 develop 配置库".into()));
    }
    if read_only {
        return inspect(&conn, config_id);
    }
    let revision = params["revision"]
        .as_str()
        .filter(|value| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| invalid("PLC 绑定版本无效，请重新读取"))?;
    let plc_id = match params.get("plc_id") {
        Some(Value::Null) => None,
        Some(value) => Some(positive_id(value, "PLC ID 无效")?),
        None => return Err(invalid("缺少 PLC 绑定选项")),
    };
    update(&mut conn, config_id, revision, plc_id)
}

pub(crate) fn check_revision(tx: &Transaction<'_>, config_id: i64, revision: &str) -> Result<()> {
    checked_snapshot(tx, config_id, revision).map(|_| ())
}

fn checked_snapshot(tx: &Transaction<'_>, config_id: i64, revision: &str) -> Result<Snapshot> {
    let snapshot = Snapshot::read(tx, config_id)?;
    if snapshot.revision != revision {
        return Err((
            "STALE_CONFIG",
            "配置或本地 PLC 列表已变化，请重新读取后保存".into(),
        ));
    }
    Ok(snapshot)
}

fn inspect(conn: &Connection, config_id: i64) -> Result<Value> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let snapshot = Snapshot::read(&tx, config_id)?;
    tx.commit().map_err(db_error)?;
    Ok(json!({
        "config_id": config_id.to_string(),
        "plc_id": snapshot.plc_id.filter(|&id| id > 0).map(|id| id.to_string()),
        "revision": snapshot.revision,
        "profiles": snapshot.profiles,
        "requires_plc": snapshot.requires_plc,
    }))
}

fn update(
    conn: &mut Connection,
    config_id: i64,
    revision: &str,
    plc_id: Option<i64>,
) -> Result<Value> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let before = checked_snapshot(&tx, config_id, revision)?;
    let result = write(&tx, config_id, before, plc_id)?;
    tx.commit().map_err(|error| {
        if result["changed"] == true {
            (
                "COMMIT_UNCERTAIN",
                format!("PLC 绑定提交结果待核对（{error}）"),
            )
        } else {
            db_error(error)
        }
    })?;
    Ok(result)
}

/// Apply a binding whose revision was checked in this same transaction.
pub(crate) fn apply(tx: &Transaction<'_>, config_id: i64, plc_id: Option<i64>) -> Result<Value> {
    write(tx, config_id, Snapshot::read(tx, config_id)?, plc_id)
}

fn write(tx: &Transaction<'_>, config_id: i64, before: Snapshot, plc_id: Option<i64>) -> Result<Value> {
    let plc_text = plc_id.map(|id| id.to_string());
    if plc_id.is_none() && before.requires_plc {
        return Err((
            "PLC_REQUIRED",
            "当前配置使用 PLC 电流表，须保留 PLC 绑定".into(),
        ));
    }
    if plc_text
        .as_deref()
        .is_some_and(|id| !before.profiles.iter().any(|profile| profile.plc_id == id))
    {
        return Err(invalid("请选择仍存在的本地 PLC 配置"));
    }

    let changed = before.plc_id != plc_id;
    let revision = if changed {
        let mut fields = vec!["plc_id=?1"];
        // The legacy selector uses plc_id directly. These old optional hints
        // do not identify a profile and cannot describe a new local binding.
        if before.config.get("plc_device_key").is_some() {
            fields.push("plc_device_key=NULL");
        }
        if before.config.get("plc_device_label").is_some() {
            fields.push("plc_device_label=NULL");
        }
        if before.config.get("updated_time").is_some() {
            fields.push("updated_time=datetime('now','+8 hours')");
        }
        let previous = tx.total_changes();
        let updated = tx
            .execute(
                &format!(
                    "UPDATE OR ABORT main.test_config_table SET {} WHERE config_id=?2",
                    fields.join(", ")
                ),
                params![plc_id, config_id],
            )
            .map_err(db_error)?;
        if updated != 1 || tx.total_changes().checked_sub(previous) != Some(1) {
            return Err(side_effect());
        }
        let after = Snapshot::read(tx, config_id)?;
        if after.plc_id != plc_id
            || after.has_local_metadata()
            || before.config.as_object().is_some_and(|config| {
                config.iter().any(|(key, value)| {
                    !matches!(
                        key.as_str(),
                        "plc_id" | "updated_time" | "plc_device_key" | "plc_device_label"
                    ) && after.config.get(key) != Some(value)
                })
            })
        {
            return Err(side_effect());
        }
        after.revision
    } else {
        before.revision
    };
    Ok(
        json!({"config_id":config_id.to_string(),"plc_id":plc_text,"revision":revision,"changed":changed}),
    )
}

impl Snapshot {
    fn read(tx: &Transaction<'_>, config_id: i64) -> Result<Self> {
        let mut raw = config_read::get_config_in_transaction(tx, config_id).map_err(|error| {
            if error == "配置不存在或已被删除" {
                ("NOT_FOUND", error)
            } else {
                db_error(error)
            }
        })?;
        let config = raw["config"].take();
        if config.get("plc_id").is_none() {
            return Err(("INVALID_SCHEMA", "旧库缺少 PLC 绑定字段".into()));
        }
        let plc_id = tx
            .query_row(
                "SELECT plc_id FROM main.test_config_table WHERE config_id=?1",
                [config_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        // Reuse the legacy rules for optional columns, boolean values and
        // the case and whitespace of the source name.
        let meter_fields = json!({"config":{
            "current_meter_enabled": config["current_meter_enabled"],
            "current_meter_source": config["current_meter_source"],
        }, "channels":[]});
        let normalized =
            legacy_config::normalize_config(&meter_fields, Some(0)).map_err(db_error)?;
        let meter = &normalized["current_meter"];
        let requires_plc = meter["enabled"] == true && meter["source"] == "plc";
        let (profiles, layout_revisions) = binding_catalog(tx)?;
        let generation = ConfigIdHistory::read(tx)
            .and_then(|history| history.generation(config_id))
            .map_err(db_error)?;
        let mut digest = Sha256::new();
        digest.update(b"jingchen-config-plc-v3\0");
        digest.update(
            serde_json::to_vec(&(config_id, generation, &config, &profiles, layout_revisions))
                .map_err(db_error)?,
        );
        let revision = format!("{:x}", digest.finalize());
        Ok(Self {
            config,
            plc_id,
            revision,
            profiles,
            requires_plc,
        })
    }

    fn has_local_metadata(&self) -> bool {
        LOCAL_METADATA
            .iter()
            .any(|key| !self.config[*key].is_null())
    }
}

fn positive_id(value: &Value, message: &str) -> Result<i64> {
    value
        .as_str()
        .filter(|id| {
            id.len() <= 19 && !id.starts_with('0') && id.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid(message))
}

fn invalid(message: &str) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> Error {
    (
        "DATABASE_ERROR",
        format!("无法读取或保存 PLC 绑定（{error}）"),
    )
}

fn side_effect() -> Error {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "保存 PLC 绑定时发生额外修改，已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: i64 = 9_007_199_254_740_993;
    const PLC: i64 = 9_007_199_254_740_997;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        seed(&conn);
        conn
    }

    fn seed(conn: &Connection) {
        conn.execute_batch("CREATE TABLE plc_table(id INTEGER PRIMARY KEY,plc_name TEXT,plc_ip TEXT,
                plc_rack INTEGER,plc_slot INTEGER,plc_db_number INTEGER,plc_poll_interval_ms INTEGER,
                plc_reconnect_interval_ms INTEGER,plc_open_state INTEGER);
            CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY,start_signal_offset TEXT,res_finish_signal_offset TEXT);
            CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT, plc_id INTEGER,
                plc_device_key TEXT, plc_device_label TEXT, current_meter_enabled INTEGER, current_meter_source TEXT,
                updated_time TEXT, description TEXT);
            CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER);
            CREATE TABLE test_config_ai_binding_table(binding_id INTEGER PRIMARY KEY, config_id INTEGER);
            CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, config_content TEXT);
            INSERT INTO audio_data_table VALUES('saved','archived config');
            INSERT INTO plc_table VALUES(1,'第一工位','127.0.0.1',0,1,1,200,3000,0);
            INSERT INTO plc_table VALUES(9007199254740997,NULL,'192.0.2.10',0,1,1,200,3000,0);
            INSERT INTO plc_field_offset_table VALUES(9007199254740997,'0.0','0.1');
            INSERT INTO test_config_table VALUES(9007199254740992,'邻近配置',NULL,NULL,NULL,0,'modbus_tcp','old','neighbor');
            INSERT INTO test_config_table VALUES(9007199254740993,'目标配置',1,'old-key','old-label',0,'modbus_tcp','old','keep');
            INSERT INTO channel_config_table VALUES(7,9007199254740993,1);").unwrap();
    }

    #[test]
    fn develop_binding_uses_actual_configuration_store_and_rejects_stale_extra_offsets() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("develop-settings.db");
        let conn = Connection::open(&path).unwrap();
        seed(&conn);
        conn.execute_batch("CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
            CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
            ALTER TABLE plc_field_offset_table ADD COLUMN rotation_speed_offset TEXT;
            ALTER TABLE plc_field_offset_table ADD COLUMN res_testing_signal_offset TEXT;
            INSERT INTO plc_field_offset_table(plc_id,start_signal_offset,res_finish_signal_offset,rotation_speed_offset,res_testing_signal_offset)
                VALUES(1,'0.0','0.2','20.0','0.1');").unwrap();
        drop(conn);
        let params = json!({"config_id":CONFIG.to_string()});
        let before = call_develop("config.plc_status", &path, &params).unwrap();
        assert_eq!(before["plc_id"], "1");
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE plc_field_offset_table SET rotation_speed_offset='22.0' WHERE plc_id=1",
            [],
        )
        .unwrap();
        drop(conn);
        let stale = json!({"config_id":CONFIG.to_string(),"revision":before["revision"],"plc_id":PLC.to_string()});
        assert_eq!(
            call_develop("config.update_plc", &path, &stale)
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let current = call_develop("config.plc_status", &path, &params).unwrap();
        let update = json!({"config_id":CONFIG.to_string(),"revision":current["revision"],"plc_id":PLC.to_string()});
        let saved = call_develop("config.update_plc", &path, &update).unwrap();
        assert_eq!(saved["plc_id"], PLC.to_string());
        let conn = Connection::open(&path).unwrap();
        let state: (Option<i64>, Option<String>, Option<String>, String) = conn.query_row(
            "SELECT plc_id,plc_device_key,plc_device_label,description FROM test_config_table WHERE config_id=?1",
            [CONFIG], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).unwrap();
        assert_eq!(state, (Some(PLC), None, None, "keep".into()));
    }

    #[test]
    fn config_binding_revision_covers_known_recreation_generation() {
        let mut conn = fixture();
        conn.execute_batch("CREATE TABLE jingchen_config_id_history_v1(config_id INTEGER PRIMARY KEY, generation TEXT NOT NULL);").unwrap();
        conn.execute("INSERT INTO jingchen_config_id_history_v1 VALUES(?1,'11111111111111111111111111111111')", [CONFIG]).unwrap();
        let before = inspect(&conn, CONFIG).unwrap();
        conn.execute("UPDATE jingchen_config_id_history_v1 SET generation='22222222222222222222222222222222' WHERE config_id=?1", [CONFIG]).unwrap();
        assert_eq!(
            update(&mut conn, CONFIG, revision(&before), Some(PLC))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
    }

    fn revision(status: &Value) -> &str {
        status["revision"].as_str().unwrap()
    }

    #[test]
    fn binding_changes_only_the_exact_legacy_row_and_unbinds_cleanly() {
        let mut conn = fixture();
        let before = inspect(&conn, CONFIG).unwrap();
        assert_eq!(before["config_id"], CONFIG.to_string());
        assert_eq!(before["plc_id"], "1");
        assert_eq!(
            before["profiles"][1],
            json!({"plc_id":PLC.to_string(),"name":"","ip":"192.0.2.10"})
        );
        let same = update(&mut conn, CONFIG, revision(&before), Some(1)).unwrap();
        assert_eq!(same["changed"], false);
        assert_eq!(revision(&same), revision(&before));
        assert_eq!(
            conn.query_row(
                "SELECT plc_device_key,plc_device_label FROM test_config_table WHERE config_id=?",
                [CONFIG],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            )
            .unwrap(),
            ("old-key".into(), "old-label".into())
        );

        let bound = update(&mut conn, CONFIG, revision(&before), Some(PLC)).unwrap();
        assert_eq!(bound["plc_id"], PLC.to_string());
        assert_eq!(bound["changed"], true);
        assert_ne!(revision(&bound), revision(&before));
        let row = conn.query_row("SELECT plc_id,plc_device_key,plc_device_label,description FROM test_config_table WHERE config_id=?", [CONFIG],
            |row| Ok((row.get::<_,i64>(0)?, row.get::<_,Option<String>>(1)?, row.get::<_,Option<String>>(2)?,row.get::<_,String>(3)?))).unwrap();
        assert_eq!(row, (PLC, None, None, "keep".into()));
        assert_eq!(
            conn.query_row(
                "SELECT plc_id FROM test_config_table WHERE config_id=?",
                [CONFIG - 1],
                |row| row.get::<_, Option<i64>>(0)
            )
            .unwrap(),
            None
        );
        assert_eq!(
            conn.query_row("SELECT config_content FROM audio_data_table", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "archived config"
        );
        assert_eq!(
            conn.query_row(
                "SELECT channel_index FROM channel_config_table",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        let unbound = update(&mut conn, CONFIG, revision(&bound), None).unwrap();
        assert!(unbound["plc_id"].is_null());
        assert_eq!(unbound["changed"], true);
    }

    #[test]
    fn stale_catalog_and_a_live_plc_meter_are_checked_inside_the_write_transaction() {
        let mut conn = fixture();
        let before = inspect(&conn, CONFIG).unwrap();
        conn.execute("DELETE FROM plc_table WHERE id=?", [PLC])
            .unwrap();
        assert!(matches!(
            update(&mut conn, CONFIG, revision(&before), Some(PLC)),
            Err(("STALE_CONFIG", _))
        ));
        let after = inspect(&conn, CONFIG).unwrap();
        assert!(matches!(
            update(&mut conn, CONFIG, revision(&after), Some(PLC)),
            Err(("INVALID_ARGUMENT", _))
        ));
        conn.execute("UPDATE test_config_table SET current_meter_enabled=1,current_meter_source=' PLC ' WHERE config_id=?", [CONFIG]).unwrap();
        assert!(matches!(
            update(&mut conn, CONFIG, revision(&after), None),
            Err(("STALE_CONFIG", _))
        ));
        let meter = inspect(&conn, CONFIG).unwrap();
        assert_eq!(meter["requires_plc"], true);
        assert!(matches!(
            update(&mut conn, CONFIG, revision(&meter), None),
            Err(("PLC_REQUIRED", _))
        ));
        assert_eq!(inspect(&conn, CONFIG).unwrap()["plc_id"], "1");
    }

    #[test]
    fn a_second_writer_changing_hidden_plc_layout_invalidates_binding() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("binding.db");
        let mut conn = Connection::open(&path).unwrap();
        seed(&conn);
        let writer = Connection::open(path).unwrap();
        let mut before = inspect(&conn, CONFIG).unwrap();

        for change in [
            "UPDATE plc_table SET plc_db_number=2 WHERE id=?1",
            "UPDATE plc_field_offset_table SET start_signal_offset='1.0' WHERE plc_id=?1",
        ] {
            writer.execute(change, [PLC]).unwrap();
            let current = inspect(&conn, CONFIG).unwrap();
            assert_eq!(current["profiles"], before["profiles"]);
            assert_ne!(revision(&current), revision(&before));
            assert!(matches!(
                update(&mut conn, CONFIG, revision(&before), Some(PLC)),
                Err(("STALE_CONFIG", _))
            ));
            assert_eq!(inspect(&conn, CONFIG).unwrap()["plc_id"], "1");
            before = current;
        }
        assert_eq!(
            update(&mut conn, CONFIG, revision(&before), Some(PLC)).unwrap()["plc_id"],
            PLC.to_string()
        );
    }

    #[test]
    fn optional_columns_are_compatible_and_trigger_side_effects_roll_back() {
        let mut conn = fixture();
        conn.execute_batch(
            "ALTER TABLE test_config_table DROP COLUMN plc_device_key;
            ALTER TABLE test_config_table DROP COLUMN plc_device_label;
            ALTER TABLE test_config_table DROP COLUMN current_meter_source;
            ALTER TABLE test_config_table DROP COLUMN current_meter_enabled;
            ALTER TABLE test_config_table DROP COLUMN updated_time;
            CREATE TRIGGER unexpected AFTER UPDATE ON test_config_table BEGIN
                UPDATE audio_data_table SET config_content='modified'; END;",
        )
        .unwrap();
        let before = inspect(&conn, CONFIG).unwrap();
        assert_eq!(before["requires_plc"], false);
        assert!(matches!(
            update(&mut conn, CONFIG, revision(&before), Some(PLC)),
            Err(("UNEXPECTED_SIDE_EFFECT", _))
        ));
        assert_eq!(
            conn.query_row("SELECT config_content FROM audio_data_table", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "archived config"
        );
        assert_eq!(inspect(&conn, CONFIG).unwrap(), before);
        conn.execute_batch("DROP TRIGGER unexpected").unwrap();
        assert_eq!(
            update(&mut conn, CONFIG, revision(&before), Some(PLC)).unwrap()["plc_id"],
            PLC.to_string()
        );
    }

    #[test]
    fn rpc_ids_require_exact_positive_i64_strings() {
        assert_eq!(
            positive_id(&json!(CONFIG.to_string()), "invalid").unwrap(),
            CONFIG
        );
        assert_eq!(
            positive_id(&json!(i64::MAX.to_string()), "invalid").unwrap(),
            i64::MAX
        );
        for value in [
            json!(CONFIG),
            json!("090"),
            json!("0"),
            json!("1e2"),
            json!("9223372036854775808"),
        ] {
            assert!(matches!(
                positive_id(&value, "invalid"),
                Err(("INVALID_ARGUMENT", _))
            ));
        }
    }
}
