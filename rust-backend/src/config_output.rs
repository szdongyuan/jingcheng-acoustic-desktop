//! Local output endpoint identities paired with the legacy configuration fields.

use std::path::Path;

use jingchen_backend::audio_output::{
    legacy_output_fields_usable, FrozenOutput, OutputEndpoint, OutputHost,
};
use jingchen_backend::config_read::get_config_in_transaction;
use rusqlite::{
    params, types::ValueRef, Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::database;

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

const TABLE: &str = "jingchen_config_output_v1";
const TABLE_SQL: &str = "CREATE TABLE jingchen_config_output_v1 (config_id INTEGER PRIMARY KEY, generation TEXT NOT NULL, binding TEXT)";
const INSERT_SQL: &str = "CREATE TRIGGER jingchen_config_output_insert_v1 AFTER INSERT ON test_config_table BEGIN UPDATE jingchen_config_output_v1 SET binding=NULL,generation=lower(hex(randomblob(16))) WHERE binding IS NOT NULL AND (config_id=NEW.config_id OR NOT EXISTS(SELECT 1 FROM test_config_table c WHERE c.config_id=jingchen_config_output_v1.config_id)); END";
const UPDATE_SQL: &str = "CREATE TRIGGER jingchen_config_output_update_v1 AFTER UPDATE ON test_config_table BEGIN INSERT INTO jingchen_config_output_v1(config_id,generation,binding) SELECT NEW.config_id,lower(hex(randomblob(16))),NULL WHERE OLD.config_id IS NOT NEW.config_id AND EXISTS(SELECT 1 FROM jingchen_config_output_v1 WHERE config_id=OLD.config_id) ON CONFLICT(config_id) DO NOTHING; UPDATE jingchen_config_output_v1 SET binding=NULL,generation=lower(hex(randomblob(16))) WHERE binding IS NOT NULL AND ((config_id IN (OLD.config_id,NEW.config_id) AND (OLD.config_id IS NOT NEW.config_id OR OLD.output_device_name COLLATE BINARY IS NOT NEW.output_device_name OR OLD.output_device_hostapi COLLATE BINARY IS NOT NEW.output_device_hostapi OR OLD.output_device_samplerate IS NOT NEW.output_device_samplerate)) OR NOT EXISTS(SELECT 1 FROM test_config_table c WHERE c.config_id=jingchen_config_output_v1.config_id)); END";
const DELETE_SQL: &str = "CREATE TRIGGER jingchen_config_output_delete_v1 AFTER DELETE ON test_config_table BEGIN UPDATE jingchen_config_output_v1 SET binding=NULL,generation=lower(hex(randomblob(16))) WHERE config_id=OLD.config_id AND binding IS NOT NULL; END";
const GUARDS: [(&str, &str); 3] = [
    ("jingchen_config_output_insert_v1", INSERT_SQL),
    ("jingchen_config_output_update_v1", UPDATE_SQL),
    ("jingchen_config_output_delete_v1", DELETE_SQL),
];
const FIELDS: [&str; 3] = [
    "output_device_name",
    "output_device_hostapi",
    "output_device_samplerate",
];

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
enum Registry {
    Absent,
    Healthy,
    MissingGuards,
    Incompatible,
}

/// A present row with a NULL binding is a tombstone. Keep it through older
/// clients' updates so restoring names and rates cannot restore authority.
#[derive(Serialize)]
enum Slot {
    Absent,
    Stored {
        generation: String,
        binding: Option<String>,
    },
    Unreadable,
}

struct LegacyOutput {
    name: Option<String>,
    hostapi: Option<String>,
    sample_rate: Option<u32>,
    empty: bool,
}

impl LegacyOutput {
    fn matches(&self, endpoint: &OutputEndpoint) -> bool {
        self.name.as_deref() == Some(endpoint.device_name.as_str())
            && self.hostapi.as_deref() == Some(endpoint.host.legacy_name())
            && self.sample_rate == Some(endpoint.sample_rate)
    }
}

struct Snapshot {
    config: Value,
    registry: Registry,
    slot: Slot,
    legacy: LegacyOutput,
    revision: String,
}

impl Snapshot {
    fn read(tx: &Transaction<'_>, id: i64) -> Result<Self> {
        let mut raw = get_config_in_transaction(tx, id).map_err(|error| {
            if error == "配置不存在或已被删除" {
                ("NOT_FOUND", error)
            } else {
                db_error(error)
            }
        })?;
        let config = raw["config"].take();
        let registry = registry(tx)?;
        let slot = read_slot(tx, id, registry)?;
        let legacy = read_legacy(tx, id, FIELDS.map(|key| config.get(key).is_some()))?;
        let revision = digest(&(id, &config, registry, &slot))?;
        Ok(Self {
            config,
            registry,
            slot,
            legacy,
            revision,
        })
    }

    fn response(&self, id: i64, machine: &str, changed: bool) -> Value {
        let frozen_output = if self.legacy.empty
            || self
                .config
                .as_object()
                .is_some_and(legacy_output_fields_usable)
        {
            frozen(self.registry, &self.slot, &self.legacy)
        } else {
            Some(FrozenOutput::RebindRequired)
        };
        let output = match frozen_output {
            Some(FrozenOutput::Bound {
                endpoint,
                machine_fingerprint,
            }) if machine_fingerprint == machine => {
                json!({"device_name":endpoint.device_name,"hostapi":endpoint.host.legacy_name(),
                    "sample_rate":endpoint.sample_rate,"device_id":endpoint.device_id,"state":"bound"})
            }
            Some(_) => self.legacy_view("rebind_required"),
            None if self.legacy.empty => Value::Null,
            None => self.legacy_view(
                if self.legacy.name.is_some()
                    && self
                        .legacy
                        .hostapi
                        .as_deref()
                        .and_then(OutputHost::from_legacy)
                        .is_some()
                {
                    "legacy"
                } else {
                    "rebind_required"
                },
            ),
        };
        json!({"config_id":id.to_string(),"revision":self.revision,"output":output,"changed":changed})
    }

    fn legacy_view(&self, state: &str) -> Value {
        json!({"device_name":self.legacy.name.as_deref().unwrap_or_default(), "hostapi":self.legacy.hostapi,
            "sample_rate":self.legacy.sample_rate,"device_id":null,"state":state})
    }
}

pub(crate) fn status(db_path: &Path, params: &Value, machine_fingerprint: &str) -> Result<Value> {
    let id = config_id(params)?;
    let conn = database::open_device_settings(db_path, true).map_err(db_error)?;
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let snapshot = Snapshot::read(&tx, id)?;
    tx.commit().map_err(db_error)?;
    Ok(snapshot.response(id, machine_fingerprint, false))
}

pub(crate) fn apply(
    db_path: &Path,
    params: &Value,
    machine_fingerprint: &str,
    endpoint: Option<OutputEndpoint>,
) -> Result<Value> {
    let id = config_id(params)?;
    let revision = params["revision"]
        .as_str()
        .filter(|value| hex(value, 64))
        .ok_or_else(|| invalid("输出设备版本无效，请重新读取"))?;
    verify_selection(params, endpoint.as_ref(), machine_fingerprint)?;
    let mut conn = database::open_device_settings(db_path, false).map_err(db_error)?;
    update(&mut conn, id, revision, machine_fingerprint, endpoint)
}

fn verify_selection(
    params: &Value,
    endpoint: Option<&OutputEndpoint>,
    machine: &str,
) -> Result<()> {
    match (params.get("output"), endpoint) {
        (Some(Value::Null), None) => Ok(()),
        (Some(Value::Object(request)), Some(endpoint))
            if request.len() == 3
                && request.get("host").and_then(Value::as_str)
                    == Some(match endpoint.host {
                        OutputHost::Wasapi => "Wasapi",
                        OutputHost::Asio => "Asio",
                    })
                && request.get("device_id").and_then(Value::as_str)
                    == Some(endpoint.device_id.as_str())
                && request.get("sample_rate").and_then(Value::as_u64)
                    == Some(u64::from(endpoint.sample_rate))
                && endpoint.is_valid()
                && valid_machine(machine) =>
        {
            Ok(())
        }
        _ => Err(invalid("未能核对所选输出设备和采样率")),
    }
}

fn update(
    conn: &mut Connection,
    id: i64,
    revision: &str,
    machine: &str,
    endpoint: Option<OutputEndpoint>,
) -> Result<Value> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let before = Snapshot::read(&tx, id)?;
    if before.revision != revision {
        return Err(("STALE_CONFIG", "输出配置已变化，请重新读取后保存".into()));
    }
    let existing = frozen(before.registry, &before.slot, &before.legacy);
    let unchanged = match (&existing, &endpoint) {
        (None, None) => before.legacy.empty,
        (
            Some(FrozenOutput::Bound {
                endpoint: saved,
                machine_fingerprint,
            }),
            Some(requested),
        ) => {
            saved.host.legacy_name() == requested.host.legacy_name()
                && saved.device_id == requested.device_id
                && before.legacy.matches(requested)
                && machine_fingerprint == machine
        }
        _ => false,
    };
    if unchanged {
        tx.commit().map_err(db_error)?;
        return Ok(before.response(id, machine, false));
    }
    if !FIELDS.iter().all(|key| before.config.get(*key).is_some()) {
        return Err(("INVALID_SCHEMA", "旧数据库缺少完整输出设备字段".into()));
    }
    ensure_registry(&tx, before.registry)?;
    retire_binding(&tx, id)?;
    let name = endpoint
        .as_ref()
        .map(|endpoint| endpoint.device_name.as_str());
    let host = endpoint
        .as_ref()
        .map(|endpoint| endpoint.host.legacy_name());
    let rate = endpoint.as_ref().map(|endpoint| endpoint.sample_rate);
    let timestamp = if before.config.get("updated_time").is_some() {
        ",updated_time=datetime('now','+8 hours')"
    } else {
        ""
    };
    write_checked(&tx, &format!("UPDATE OR ABORT main.test_config_table SET output_device_name=?1,output_device_hostapi=?2,output_device_samplerate=?3{timestamp} WHERE config_id=?4"), params![name, host, rate, id])?;
    let binding = endpoint.map(|endpoint| FrozenOutput::Bound {
        endpoint,
        machine_fingerprint: machine.to_owned(),
    });
    let encoded = binding
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(db_error)?;
    write_checked(&tx, "INSERT INTO main.jingchen_config_output_v1(config_id,generation,binding) VALUES(?1,lower(hex(randomblob(16))),?2) ON CONFLICT(config_id) DO UPDATE SET generation=excluded.generation,binding=excluded.binding", params![id, encoded])?;
    let after = Snapshot::read(&tx, id)?;
    let slot_matches = matches!(&after.slot, Slot::Stored { binding, .. } if binding == &encoded);
    let fields_match = match binding {
        Some(FrozenOutput::Bound { endpoint, .. }) => after.legacy.matches(&endpoint),
        None => after.legacy.empty,
        _ => false,
    };
    if !slot_matches
        || !fields_match
        || before.config.as_object().is_some_and(|config| {
            config.iter().any(|(key, value)| {
                !FIELDS.contains(&key.as_str())
                    && key != "updated_time"
                    && after.config.get(key) != Some(value)
            })
        })
    {
        return Err(side_effect());
    }
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("输出设备提交结果待核对：{error}"),
        )
    })?;
    Ok(after.response(id, machine, true))
}

/// Called inside the capture/import configuration read snapshot.
pub(crate) fn read_frozen_output(
    conn: &Connection,
    config_id: i64,
) -> Result<Option<FrozenOutput>> {
    let registry = registry(conn)?;
    let slot = read_slot(conn, config_id, registry)?;
    match slot {
        Slot::Absent => Ok(None),
        Slot::Unreadable => Ok(Some(FrozenOutput::RebindRequired)),
        Slot::Stored { .. } => {
            let legacy = read_legacy(conn, config_id, [true; 3])?;
            Ok(frozen(registry, &slot, &legacy))
        }
    }
}

/// Non-mutating output binding lookup inside an existing capture snapshot transaction.
/// Missing columns or uninitialized registry tables degrade gracefully to `None`.
pub(crate) fn frozen_in_transaction(tx: &Transaction<'_>, config_id: i64) -> Option<FrozenOutput> {
    read_frozen_output(tx, config_id).ok().flatten()
}

fn frozen(registry: Registry, slot: &Slot, legacy: &LegacyOutput) -> Option<FrozenOutput> {
    match slot {
        Slot::Absent => None,
        Slot::Stored { binding: None, .. } if legacy.empty => None,
        Slot::Stored {
            binding: Some(encoded),
            ..
        } if registry == Registry::Healthy => match serde_json::from_str(encoded) {
            Ok(bound @ FrozenOutput::Bound { .. }) if valid_binding(&bound, legacy) => Some(bound),
            _ => Some(FrozenOutput::RebindRequired),
        },
        _ => Some(FrozenOutput::RebindRequired),
    }
}

fn valid_binding(value: &FrozenOutput, legacy: &LegacyOutput) -> bool {
    matches!(value, FrozenOutput::Bound { endpoint, machine_fingerprint }
        if endpoint.is_valid() && valid_machine(machine_fingerprint) && legacy.matches(endpoint))
}

fn valid_machine(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn read_legacy(conn: &Connection, id: i64, columns: [bool; 3]) -> Result<LegacyOutput> {
    let projection = FIELDS
        .into_iter()
        .zip(columns)
        .map(|(key, present)| if present { key } else { "NULL" })
        .collect::<Vec<_>>()
        .join(",");
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {projection} FROM main.test_config_table WHERE config_id=?1 LIMIT 2"
        ))
        .map_err(db_error)?;
    let mut rows = stmt.query([id]).map_err(db_error)?;
    let row = rows
        .next()
        .map_err(db_error)?
        .ok_or(("NOT_FOUND", "配置不存在或已被删除".into()))?;
    let name = row.get_ref(0).map_err(db_error)?;
    let hostapi = row.get_ref(1).map_err(db_error)?;
    let rate = row.get_ref(2).map_err(db_error)?;
    let text = |value: ValueRef<'_>| {
        value
            .as_str()
            .ok()
            .filter(|value| {
                !value.trim().is_empty() && value.len() <= 4096 && !value.contains('\0')
            })
            .map(str::to_owned)
    };
    let blank = |value: ValueRef<'_>| {
        value == ValueRef::Null || value.as_str().is_ok_and(|value| value.trim().is_empty())
    };
    let sample_rate = match rate {
        ValueRef::Integer(value) => u32::try_from(value).ok().filter(|&value| value > 0),
        ValueRef::Real(value)
            if value.fract() == 0.0 && (1.0..=u32::MAX as f64).contains(&value) =>
        {
            Some(value as u32)
        }
        _ => None,
    };
    let legacy = LegacyOutput {
        name: text(name),
        hostapi: text(hostapi),
        sample_rate,
        empty: [name, hostapi, rate].into_iter().all(blank),
    };
    if rows.next().map_err(db_error)?.is_some() {
        return Err(("INVALID_SCHEMA", "配置 ID 不唯一".into()));
    }
    Ok(legacy)
}

fn registry(conn: &Connection) -> Result<Registry> {
    let table = definition(conn, TABLE)?;
    let mut absent_guards = 0;
    for (name, sql) in GUARDS {
        match definition(conn, name)?.as_deref() {
            None => absent_guards += 1,
            Some(saved) if saved == sql => {}
            Some(_) => return Ok(Registry::Incompatible),
        }
    }
    Ok(match table.as_deref() {
        None if absent_guards == GUARDS.len() => Registry::Absent,
        Some(TABLE_SQL) if absent_guards == 0 => Registry::Healthy,
        Some(TABLE_SQL) => Registry::MissingGuards,
        _ => Registry::Incompatible,
    })
}

fn definition(conn: &Connection, name: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT coalesce(sql,'') FROM main.sqlite_master WHERE name=?1 COLLATE NOCASE",
        [name],
        |row| row.get(0),
    )
    .optional()
    .map_err(db_error)
}

fn read_slot(conn: &Connection, id: i64, registry: Registry) -> Result<Slot> {
    if registry == Registry::Absent {
        return Ok(Slot::Absent);
    }
    if registry == Registry::Incompatible {
        return Ok(Slot::Unreadable);
    }
    let saved = conn.query_row(
        "SELECT CASE WHEN typeof(generation)='text' AND length(CAST(generation AS BLOB))=32 THEN generation END,
         CASE WHEN typeof(binding)='text' AND length(CAST(binding AS BLOB))<=65536 THEN binding END,
         binding IS NULL FROM main.jingchen_config_output_v1 WHERE config_id=?1",
        [id], |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, bool>(2)?)),
    ).optional();
    match saved {
        Ok(None) if registry == Registry::Healthy => Ok(Slot::Absent),
        Ok(Some((Some(generation), binding, is_null)))
            if hex(&generation, 32) && is_null == binding.is_none() =>
        {
            Ok(Slot::Stored {
                generation,
                binding,
            })
        }
        Ok(_) => Ok(Slot::Unreadable),
        Err(error) if crate::hardware_assets::invalid_row_value(&error) => Ok(Slot::Unreadable),
        Err(error) => Err(db_error(error)),
    }
}

fn ensure_registry(tx: &Transaction<'_>, registry: Registry) -> Result<()> {
    match registry {
        Registry::Healthy => return Ok(()),
        Registry::Absent => tx.execute_batch(TABLE_SQL).map_err(db_error)?,
        Registry::MissingGuards => {
            let before = tx.total_changes();
            let count = tx.execute("UPDATE main.jingchen_config_output_v1 SET binding=NULL,generation=lower(hex(randomblob(16))) WHERE binding IS NOT NULL", []).map_err(db_error)?;
            if tx.total_changes().checked_sub(before) != Some(count as u64) {
                return Err(side_effect());
            }
        }
        Registry::Incompatible => return Err(("INVALID_SCHEMA", "输出身份保护结构不兼容".into())),
    }
    for (name, sql) in GUARDS {
        if definition(tx, name)?.is_none() {
            tx.execute_batch(sql).map_err(db_error)?;
        }
    }
    if self::registry(tx)? != Registry::Healthy {
        return Err(side_effect());
    }
    Ok(())
}

pub(crate) fn import_revision(tx: &Transaction<'_>, id: i64) -> Result<String> {
    let registry = registry(tx)?;
    digest(&(registry, read_slot(tx, id, registry)?))
}

/// The import transaction retires the local binding before its strict legacy
/// row update. A tombstone keeps the imported name from acquiring authority.
pub(crate) fn retire_on_overwrite(tx: &Transaction<'_>, id: i64) -> Result<bool> {
    let registry = registry(tx)?;
    if registry == Registry::Absent {
        return Ok(false);
    }
    if registry != Registry::Healthy {
        return Err((
            "INVALID_SCHEMA",
            "输出身份保护需要修复后才能覆盖配置".into(),
        ));
    }
    retire_binding(tx, id)
}

fn retire_binding(tx: &Transaction<'_>, id: i64) -> Result<bool> {
    let before = tx.total_changes();
    let count = tx.execute("UPDATE main.jingchen_config_output_v1 SET binding=NULL,generation=lower(hex(randomblob(16))) WHERE config_id=?1 AND binding IS NOT NULL", [id]).map_err(db_error)?;
    if count > 1 || tx.total_changes().checked_sub(before) != Some(count as u64) {
        return Err(side_effect());
    }
    Ok(count == 1)
}

fn write_checked(tx: &Transaction<'_>, sql: &str, params: impl rusqlite::Params) -> Result<()> {
    let before = tx.total_changes();
    if tx.execute(sql, params).map_err(db_error)? != 1
        || tx.total_changes().checked_sub(before) != Some(1)
    {
        return Err(side_effect());
    }
    Ok(())
}

fn config_id(params: &Value) -> Result<i64> {
    params["config_id"]
        .as_str()
        .filter(|id| {
            (1..=19).contains(&id.len())
                && !id.starts_with('0')
                && id.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| invalid("配置 ID 无效"))
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn digest(value: &impl Serialize) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"jingchen-config-output-v1\0");
    hash.update(serde_json::to_vec(value).map_err(db_error)?);
    Ok(format!("{:x}", hash.finalize()))
}

fn invalid(message: impl Into<String>) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}
fn db_error(error: impl std::fmt::Display) -> RpcError {
    ("DATABASE_ERROR", format!("输出设备数据库操作失败：{error}"))
}
fn side_effect() -> RpcError {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "输出配置发生额外数据修改，操作已回滚".into(),
    )
}

#[cfg(test)]
pub(crate) fn bind_test_output(
    conn: &mut Connection,
    id: i64,
    endpoint: OutputEndpoint,
) -> Result<Value> {
    let revision = {
        let tx = conn.unchecked_transaction().map_err(db_error)?;
        Snapshot::read(&tx, id)?.revision
    };
    update(conn, id, &revision, "test-machine", Some(endpoint))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: i64 = 9_007_199_254_740_993;

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;
             CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT UNIQUE,
                 output_device_name TEXT COLLATE NOCASE, output_device_hostapi TEXT, output_device_samplerate REAL,
                 updated_time TEXT, extra TEXT);
             CREATE TABLE channel_config_table (channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table (config_id INTEGER PRIMARY KEY);
             INSERT INTO test_config_table VALUES(9007199254740993,'目标','Speaker','Windows WASAPI',48000,'original','keep');
             INSERT INTO test_config_table VALUES(9007199254740994,'邻居',NULL,NULL,NULL,'original','neighbor');").unwrap();
        db
    }

    fn endpoint() -> OutputEndpoint {
        OutputEndpoint {
            host: OutputHost::Wasapi,
            device_id: "local-id".into(),
            device_name: "Speaker".into(),
            sample_rate: 48000,
        }
    }

    fn inspect(db: &Connection, id: i64, machine: &str) -> Value {
        let tx = db.unchecked_transaction().unwrap();
        Snapshot::read(&tx, id)
            .unwrap()
            .response(id, machine, false)
    }

    #[test]
    fn exact_selection_freezes_a_local_output_and_rejects_mismatched_native_metadata() {
        let mut db = fixture();
        assert_eq!(
            inspect(&db, ID, "test-machine")["output"]["state"],
            "legacy"
        );
        let endpoint = endpoint();
        let params = json!({"config_id": ID.to_string(),"output":{"host":"Wasapi","device_id":"local-id","sample_rate":48000}});
        assert_eq!(config_id(&params).unwrap(), ID);
        assert!(config_id(&json!({"config_id":ID})).is_err());
        assert!(verify_selection(&params, Some(&endpoint), "test-machine").is_ok());
        let mut other = endpoint.clone();
        other.sample_rate = 44100;
        assert!(verify_selection(&params, Some(&other), "test-machine").is_err());
        other.sample_rate = endpoint.sample_rate;
        other.device_id = "unrelated".into();
        assert!(verify_selection(&params, Some(&other), "test-machine").is_err());
        let first = bind_test_output(&mut db, ID, endpoint.clone()).unwrap();
        assert_eq!(first["config_id"], ID.to_string());
        assert_eq!(first["output"]["device_id"], "local-id");
        assert_eq!(
            inspect(&db, ID, "other-machine")["output"]["state"],
            "rebind_required"
        );
        assert_eq!(
            read_frozen_output(&db, ID).unwrap(),
            Some(FrozenOutput::Bound {
                endpoint: endpoint.clone(),
                machine_fingerprint: "test-machine".into()
            })
        );
        let revision = first["revision"].as_str().unwrap();
        let unchanged = update(&mut db, ID, revision, "test-machine", Some(endpoint)).unwrap();
        assert_eq!(unchanged["changed"], false);
        assert_eq!(unchanged["revision"], first["revision"]);
        assert!(inspect(&db, ID + 1, "test-machine")["output"].is_null());
    }

    #[test]
    fn legacy_edit_then_restore_cannot_revive_binding_but_blank_means_default() {
        let mut db = fixture();
        let before = bind_test_output(&mut db, ID, endpoint()).unwrap();
        let changes = db.total_changes();
        db.execute(
            "UPDATE test_config_table SET config_name='改名' WHERE config_id=?1",
            [ID],
        )
        .unwrap();
        assert_eq!(db.total_changes() - changes, 1);
        assert_eq!(inspect(&db, ID, "test-machine")["output"]["state"], "bound");
        // A case-only write must still retire the binding on a NOCASE column.
        db.execute(
            "UPDATE test_config_table SET output_device_name='SPEAKER' WHERE config_id=?1",
            [ID],
        )
        .unwrap();
        db.execute(
            "UPDATE test_config_table SET output_device_name='Speaker' WHERE config_id=?1",
            [ID],
        )
        .unwrap();
        assert_eq!(
            read_frozen_output(&db, ID).unwrap(),
            Some(FrozenOutput::RebindRequired)
        );
        assert_eq!(
            update(
                &mut db,
                ID,
                before["revision"].as_str().unwrap(),
                "test-machine",
                None
            )
            .unwrap_err()
            .0,
            "STALE_CONFIG"
        );
        let current = inspect(&db, ID, "test-machine");
        let cleared = update(
            &mut db,
            ID,
            current["revision"].as_str().unwrap(),
            "test-machine",
            None,
        )
        .unwrap();
        assert!(cleared["output"].is_null());
        assert_eq!(read_frozen_output(&db, ID).unwrap(), None);
        db.execute("UPDATE test_config_table SET output_device_name='Speaker',output_device_hostapi='Windows WASAPI',output_device_samplerate=48000 WHERE config_id=?1", [ID]).unwrap();
        assert_eq!(
            read_frozen_output(&db, ID).unwrap(),
            Some(FrozenOutput::RebindRequired)
        );
    }

    #[test]
    fn legacy_replacement_and_rowid_move_keep_the_output_untrusted() {
        let mut db = fixture();
        bind_test_output(&mut db, ID, endpoint()).unwrap();
        db.execute("INSERT OR REPLACE INTO test_config_table SELECT * FROM test_config_table WHERE config_id=?1", [ID]).unwrap();
        assert_eq!(
            read_frozen_output(&db, ID).unwrap(),
            Some(FrozenOutput::RebindRequired)
        );
        bind_test_output(&mut db, ID, endpoint()).unwrap();
        db.execute(
            "UPDATE test_config_table SET rowid=?1 WHERE config_id=?2",
            params![ID + 2, ID],
        )
        .unwrap();
        assert_eq!(
            read_frozen_output(&db, ID + 2).unwrap(),
            Some(FrozenOutput::RebindRequired)
        );
        bind_test_output(&mut db, ID + 2, endpoint()).unwrap();
        db.execute("DELETE FROM test_config_table WHERE config_id=?1", [ID + 2])
            .unwrap();
        let before = db.total_changes();
        db.execute("INSERT INTO test_config_table VALUES(?1,'新配置','Speaker','Windows WASAPI',48000,'original','keep')", [ID + 2]).unwrap();
        assert_eq!(db.total_changes() - before, 1);
        assert_eq!(
            read_frozen_output(&db, ID + 2).unwrap(),
            Some(FrozenOutput::RebindRequired)
        );
    }

    #[test]
    fn malformed_binding_and_missing_guard_fail_closed_until_explicit_rebind() {
        let mut db = fixture();
        bind_test_output(&mut db, ID, endpoint()).unwrap();
        db.execute(
            "UPDATE jingchen_config_output_v1 SET binding=X'FF' WHERE config_id=?1",
            [ID],
        )
        .unwrap();
        assert_eq!(
            read_frozen_output(&db, ID).unwrap(),
            Some(FrozenOutput::RebindRequired)
        );
        bind_test_output(&mut db, ID, endpoint()).unwrap();
        db.execute_batch("DROP TRIGGER jingchen_config_output_update_v1")
            .unwrap();
        assert_eq!(
            read_frozen_output(&db, ID).unwrap(),
            Some(FrozenOutput::RebindRequired)
        );
        assert_eq!(
            bind_test_output(&mut db, ID, endpoint()).unwrap()["output"]["state"],
            "bound"
        );
    }
}
