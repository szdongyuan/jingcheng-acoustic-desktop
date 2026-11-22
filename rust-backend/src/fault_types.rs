//! Fault catalog and configuration-owned manual judgment choices.

use std::path::Path;

use jingchen_backend::config_id_history::ConfigIdHistory;
use jingchen_backend::fault_type_codec;
use rusqlite::{
    params, types::ValueRef, Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::database;

const BUILTIN_ID: i64 = 2;
const BUILTIN_NUMBER: &str = "NG";
const BUILTIN_NAME: &str = "不良";
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const CATALOG_SCHEMA: &str = "CREATE TABLE main.malfunction_type_table (
    id INTEGER PRIMARY KEY,
    malfunction_number TEXT NOT NULL,
    malfunction_name TEXT NOT NULL,
    malfunction_notes TEXT
)";

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

pub(crate) fn call(method: &str, db_path: &Path, params: &Value) -> Result<Value> {
    let writable = match method {
        "fault_types.list" | "config.fault_types" => false,
        "fault_types.add" | "fault_types.delete" | "config.update_fault_types" => true,
        _ => return Err(("METHOD_NOT_FOUND", "未知的故障类型操作".into())),
    };
    let mut conn = database::open_device_settings(db_path, !writable).map_err(db_error)?;
    match method {
        "fault_types.list" => list(&conn),
        "fault_types.add" => add(&mut conn, EntryFields::for_add(params)?),
        "fault_types.delete" => delete(
            &mut conn,
            positive_id(&params["id"], "故障类型 ID 无效")?,
            EntryFields::from_confirmation(&params["expected"])?,
        ),
        "config.fault_types" => {
            inspect_config(&conn, positive_id(&params["config_id"], "配置 ID 无效")?)
        }
        "config.update_fault_types" => update_config(
            &mut conn,
            positive_id(&params["config_id"], "配置 ID 无效")?,
            &params["expected"],
            FaultSettings::from_rpc(params)?,
        ),
        _ => unreachable!("method checked before opening the database"),
    }
}

pub(crate) fn normalize_fault_types(names: &[String]) -> Result<Vec<String>> {
    fault_type_codec::normalize_fault_types(names).map_err(invalid)
}

fn normalize_name(value: &str) -> Result<&str> {
    fault_type_codec::normalize_name(value).map_err(invalid)
}

fn encode_names(names: &[String]) -> Result<String> {
    fault_type_codec::encode_names(names).map_err(invalid)
}

pub(crate) fn decode_fault_types_json(raw: &str) -> Result<Vec<String>> {
    fault_type_codec::decode_fault_types_json(raw).map_err(invalid)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct EntryFields {
    number: String,
    name: String,
    notes: Option<String>,
}

impl EntryFields {
    fn for_add(value: &Value) -> Result<Self> {
        let number = text(&value["number"], "故障编号无效")?.trim();
        if number.is_empty() || number.contains('\0') {
            return Err(invalid("请填写有效的故障编号"));
        }
        let name = normalize_name(text(&value["name"], "故障名称无效")?)?;
        if number == BUILTIN_NUMBER || matches!(name, BUILTIN_NAME | "良品") {
            return Err((
                "PROTECTED_FAULT_TYPE",
                "内建故障编号和结论名称不能用于自定义类型".into(),
            ));
        }
        let notes = optional_notes(value.get("notes"))?
            .map(str::trim)
            .filter(|notes| !notes.is_empty());
        Ok(Self {
            number: number.to_owned(),
            name: name.to_owned(),
            notes: notes.map(str::to_owned),
        })
    }

    fn from_confirmation(value: &Value) -> Result<Self> {
        let notes = value
            .get("notes")
            .ok_or_else(|| invalid("删除确认缺少原备注"))?;
        Ok(Self {
            number: text(&value["number"], "删除确认缺少原故障编号")?.to_owned(),
            name: text(&value["name"], "删除确认缺少原故障名称")?.to_owned(),
            notes: optional_notes(Some(notes))?.map(str::to_owned),
        })
    }

    fn wire(&self, id: i64) -> Value {
        json!({
            "id":id.to_string(),"number":self.number,"name":self.name,
            "notes":self.notes,"builtin":id == BUILTIN_ID
        })
    }
}

fn optional_notes(value: Option<&Value>) -> Result<Option<&str>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|text| !text.contains('\0'))
            .map(Some)
            .ok_or_else(|| invalid("故障备注必须为文本或空值")),
    }
}

fn row_fields(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<EntryFields> {
    Ok(EntryFields {
        number: row.get(start)?,
        name: row.get(start + 1)?,
        notes: row.get(start + 2)?,
    })
}

fn catalog_exists(conn: &Connection) -> Result<bool> {
    let kind: Option<String> = conn.query_row(
        "SELECT type FROM main.sqlite_schema WHERE name='malfunction_type_table' COLLATE NOCASE",
        [], |row| row.get(0),
    ).optional().map_err(db_error)?;
    match kind.as_deref() {
        None => Ok(false),
        Some("table") => Ok(true),
        _ => Err(schema_error("malfunction_type_table 不是普通数据表")),
    }
}

/// Check the reserved row without moving any custom rows or their IDs.
fn check_builtin(conn: &Connection) -> Result<bool> {
    let mut query = conn
        .prepare(
            "SELECT id,malfunction_number,malfunction_name
         FROM main.malfunction_type_table WHERE id=?1 OR malfunction_number=?2 COLLATE BINARY
            OR malfunction_name=?3 COLLATE BINARY LIMIT 2",
        )
        .map_err(db_error)?;
    let mut rows = query
        .query(params![BUILTIN_ID, BUILTIN_NUMBER, BUILTIN_NAME])
        .map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(false);
    };
    let expected = row.get::<_, i64>(0).map_err(db_error)? == BUILTIN_ID
        && row.get::<_, String>(1).map_err(db_error)? == BUILTIN_NUMBER
        && row.get::<_, String>(2).map_err(db_error)? == BUILTIN_NAME;
    if !expected || rows.next().map_err(db_error)?.is_some() {
        return Err(schema_error("内建“不良”故障与已有记录冲突，请核对原数据库"));
    }
    Ok(true)
}

fn list(conn: &Connection) -> Result<Value> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    if !catalog_exists(&tx)? {
        return Ok(json!({"entries":[]}));
    }
    check_builtin(&tx)?;
    let entries = {
        let mut query = tx
            .prepare(
                "SELECT id,malfunction_number,malfunction_name,malfunction_notes
             FROM main.malfunction_type_table ORDER BY id",
            )
            .map_err(db_error)?;
        let mut rows = query.query([]).map_err(db_error)?;
        let mut entries = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next().map_err(db_error)? {
            let id = row.get::<_, i64>(0).map_err(db_error)?;
            let entry = row_fields(row, 1).map_err(db_error)?;
            bytes += entry.number.len()
                + entry.name.len()
                + entry.notes.as_ref().map_or(0, String::len)
                + 128;
            if bytes > MAX_CATALOG_BYTES {
                return Err(("RESULT_TOO_LARGE", "故障类型列表超过显示容量".into()));
            }
            if id <= 0 {
                return Err(schema_error("故障类型 ID 无效"));
            }
            entries.push(entry.wire(id));
        }
        entries
    };
    tx.commit().map_err(db_error)?;
    Ok(json!({"entries":entries}))
}

fn add(conn: &mut Connection, entry: EntryFields) -> Result<Value> {
    let tx = begin(conn)?;
    if !catalog_exists(&tx)? {
        tx.execute_batch(CATALOG_SCHEMA).map_err(db_error)?;
    }
    if !check_builtin(&tx)? {
        let before = tx.total_changes();
        let changed = tx.execute(
            "INSERT OR ABORT INTO main.malfunction_type_table
             (id,malfunction_number,malfunction_name,malfunction_notes) VALUES (?1,?2,?3,'系统默认类型，不可删除')",
            params![BUILTIN_ID, BUILTIN_NUMBER, BUILTIN_NAME],
        ).map_err(db_error)?;
        verify_one(&tx, before, changed)?;
        if !check_builtin(&tx)? {
            return Err(side_effect());
        }
    }
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.malfunction_type_table WHERE
            malfunction_number=?1 COLLATE BINARY OR malfunction_name=?2 COLLATE BINARY)",
            params![entry.number, entry.name],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if exists {
        return Err(("DUPLICATE_FAULT_TYPE", "故障编号或故障名称已存在".into()));
    }
    let before = tx.total_changes();
    let changed = tx
        .execute(
            "INSERT OR ABORT INTO main.malfunction_type_table
         (malfunction_number,malfunction_name,malfunction_notes) VALUES (?1,?2,?3)",
            params![entry.number, entry.name, entry.notes],
        )
        .map_err(db_error)?;
    verify_one(&tx, before, changed)?;
    let id = tx.last_insert_rowid();
    if id <= BUILTIN_ID || select_entry(&tx, id)? != Some(entry) {
        return Err(side_effect());
    }
    let saved = select_entry(&tx, id)?.ok_or_else(side_effect)?;
    commit(tx)?;
    Ok(json!({"entry":saved.wire(id)}))
}

fn delete(conn: &mut Connection, id: i64, expected: EntryFields) -> Result<Value> {
    if id == BUILTIN_ID {
        return Err(("PROTECTED_FAULT_TYPE", "系统默认“不良”类型不能删除".into()));
    }
    let tx = begin(conn)?;
    if !catalog_exists(&tx)? || select_entry(&tx, id)? != Some(expected) {
        return Err((
            "STALE_FAULT_TYPE",
            "故障类型已变化或被删除，请重新读取".into(),
        ));
    }
    check_builtin(&tx)?;
    let before = tx.total_changes();
    let changed = tx
        .execute("DELETE FROM main.malfunction_type_table WHERE id=?1", [id])
        .map_err(db_error)?;
    verify_one(&tx, before, changed)?;
    if select_entry(&tx, id)?.is_some() {
        return Err(side_effect());
    }
    // Saved configurations and historical runs own their names. Removing a
    // catalog suggestion must leave both kinds of references alone.
    commit(tx)?;
    Ok(json!({"id":id.to_string()}))
}

fn select_entry(conn: &Connection, id: i64) -> Result<Option<EntryFields>> {
    let mut query = conn
        .prepare(
            "SELECT malfunction_number,malfunction_name,malfunction_notes
         FROM main.malfunction_type_table WHERE id=?1 LIMIT 2",
        )
        .map_err(db_error)?;
    let mut rows = query.query([id]).map_err(db_error)?;
    let fields = rows
        .next()
        .map_err(db_error)?
        .map(|row| row_fields(row, 0))
        .transpose()
        .map_err(db_error)?;
    if rows.next().map_err(db_error)?.is_some() {
        return Err(schema_error("存在重复的故障类型 ID"));
    }
    Ok(fields)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct FaultSettings {
    fault_types: Vec<String>,
    manual_judgment_buttons_visible: bool,
}

impl FaultSettings {
    fn from_rpc(value: &Value) -> Result<Self> {
        let names: Vec<String> = serde_json::from_value(value["fault_types"].clone())
            .map_err(|_| invalid("故障类型必须是字符串数组"))?;
        let visible = value["manual_judgment_buttons_visible"]
            .as_bool()
            .ok_or_else(|| invalid("人工判定按钮显示状态无效"))?;
        Ok(Self {
            fault_types: normalize_fault_types(&names)?,
            manual_judgment_buttons_visible: visible,
        })
    }
}

#[derive(Default)]
struct ConfigColumns {
    names: bool,
    visible: bool,
    created: bool,
    updated: bool,
}

struct ConfigSnapshot {
    id: i64,
    name: String,
    settings: FaultSettings,
    columns: ConfigColumns,
    revision: String,
}

impl ConfigSnapshot {
    fn read(conn: &Connection, id: i64) -> Result<Self> {
        let columns = config_columns(conn)?;
        let copy_name = if columns.names {
            "fault_types_json"
        } else {
            "'[]'"
        };
        let copy_visible = if columns.visible {
            "manual_judgment_buttons_visible"
        } else {
            "0"
        };
        let copy_created = if columns.created {
            "created_time"
        } else {
            "NULL"
        };
        let mut query = conn.prepare(&format!(
            "SELECT config_name,{copy_name},{copy_visible},{copy_created}
             FROM main.test_config_table WHERE config_id=?1 AND typeof(config_id)='integer' LIMIT 2",
        )).map_err(db_error)?;
        let mut rows = query.query([id]).map_err(db_error)?;
        let row = rows
            .next()
            .map_err(db_error)?
            .ok_or_else(|| ("NOT_FOUND", "配置不存在或已被删除".into()))?;
        let name: String = row.get(0).map_err(db_error)?;
        let payload = row
            .get_ref(1)
            .map_err(db_error)?
            .as_str()
            .map_err(|_| schema_error("配置故障类型不是有效文本"))?;
        let fault_types = decode_fault_types_json(payload)
            .map_err(|(_, detail)| schema_error(format!("配置故障类型无法读取：{detail}")))?;
        let visible = match row.get_ref(2).map_err(db_error)? {
            ValueRef::Integer(value @ (0 | 1)) => value == 1,
            _ => return Err(schema_error("人工判定按钮字段不为 0/1")),
        };
        let created: Option<String> = row.get(3).map_err(db_error)?;
        if rows.next().map_err(db_error)?.is_some() {
            return Err(schema_error("存在重复的配置 ID"));
        }
        let generation = ConfigIdHistory::read(conn)
            .map_err(db_error)?
            .generation(id)
            .map_err(db_error)?;
        let settings = FaultSettings {
            fault_types,
            manual_judgment_buttons_visible: visible,
        };
        let scope =
            serde_json::to_vec(&(id, &name, created, generation, &settings)).map_err(db_error)?;
        let mut hash = Sha256::new();
        hash.update(b"jingchen-config-manual-fault-types-v1\0");
        hash.update(scope);
        Ok(Self {
            id,
            name,
            settings,
            columns,
            revision: format!("{:x}", hash.finalize()),
        })
    }

    fn wire(&self) -> Value {
        json!({
            "config_id":self.id.to_string(),"config_name":self.name,
            "fault_types":self.settings.fault_types,
            "manual_judgment_buttons_visible":self.settings.manual_judgment_buttons_visible,
            "revision":self.revision,
        })
    }
}

fn config_columns(conn: &Connection) -> Result<ConfigColumns> {
    let mut query = conn
        .prepare("PRAGMA main.table_info(test_config_table)")
        .map_err(db_error)?;
    let mut rows = query.query([]).map_err(db_error)?;
    let mut result = ConfigColumns::default();
    while let Some(row) = rows.next().map_err(db_error)? {
        let name: String = row.get(1).map_err(db_error)?;
        match name.as_str() {
            "fault_types_json" => result.names = true,
            "manual_judgment_buttons_visible" => result.visible = true,
            "created_time" => result.created = true,
            "updated_time" => result.updated = true,
            _ => {}
        }
    }
    Ok(result)
}

fn inspect_config(conn: &Connection, id: i64) -> Result<Value> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let snapshot = ConfigSnapshot::read(&tx, id)?;
    tx.commit().map_err(db_error)?;
    Ok(snapshot.wire())
}

fn update_config(
    conn: &mut Connection,
    id: i64,
    expected: &Value,
    desired: FaultSettings,
) -> Result<Value> {
    let revision = text(&expected["revision"], "缺少故障类型设置核对版本")?;
    let expected = FaultSettings::from_rpc(expected)?;
    let tx = begin(conn)?;
    let current = ConfigSnapshot::read(&tx, id)?;
    if revision != current.revision || expected != current.settings {
        return Err(("STALE_CONFIG", "故障配置已变化，请重新读取后保存".into()));
    }
    if desired == current.settings {
        tx.commit().map_err(db_error)?;
        return Ok(current.wire());
    }
    verify_config_choices(&tx, &current.settings.fault_types, &desired.fault_types)?;
    if !current.columns.names {
        tx.execute_batch(
            "ALTER TABLE main.test_config_table
            ADD COLUMN fault_types_json TEXT NOT NULL DEFAULT '[]'",
        )
        .map_err(db_error)?;
    }
    if !current.columns.visible {
        tx.execute_batch(
            "ALTER TABLE main.test_config_table
            ADD COLUMN manual_judgment_buttons_visible INTEGER NOT NULL DEFAULT 0",
        )
        .map_err(db_error)?;
    }
    let sql = if current.columns.updated {
        "UPDATE OR ABORT main.test_config_table SET fault_types_json=?1,manual_judgment_buttons_visible=?2,
            updated_time=datetime('now','+8 hours') WHERE config_id=?3"
    } else {
        "UPDATE OR ABORT main.test_config_table SET fault_types_json=?1,manual_judgment_buttons_visible=?2 WHERE config_id=?3"
    };
    let before = tx.total_changes();
    let changed = tx
        .execute(
            sql,
            params![
                encode_names(&desired.fault_types)?,
                i64::from(desired.manual_judgment_buttons_visible),
                id
            ],
        )
        .map_err(db_error)?;
    verify_one(&tx, before, changed)?;
    let saved = ConfigSnapshot::read(&tx, id)?;
    if saved.settings != desired || saved.name != current.name {
        return Err(side_effect());
    }
    commit(tx)?;
    Ok(saved.wire())
}

fn verify_config_choices(conn: &Connection, previous: &[String], desired: &[String]) -> Result<()> {
    let added: Vec<_> = desired
        .iter()
        .filter(|name| !previous.contains(name))
        .collect();
    if added.is_empty() {
        return Ok(());
    }
    if !catalog_exists(conn)? {
        return Err(("STALE_FAULT_TYPE", "请先登记要添加的故障类型".into()));
    }
    check_builtin(conn)?;
    let mut query = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM main.malfunction_type_table WHERE malfunction_name=?1 COLLATE BINARY)",
    ).map_err(db_error)?;
    for name in added {
        if !query
            .query_row([name], |row| row.get::<_, bool>(0))
            .map_err(db_error)?
        {
            return Err((
                "STALE_FAULT_TYPE",
                format!("故障类型「{name}」已删除，请重新选择"),
            ));
        }
    }
    Ok(())
}

fn positive_id(value: &Value, message: &'static str) -> Result<i64> {
    value
        .as_str()
        .and_then(|text| {
            let id = text.parse::<i64>().ok()?;
            (id > 0 && id.to_string() == text).then_some(id)
        })
        .ok_or_else(|| invalid(message))
}

fn text<'a>(value: &'a Value, message: &'static str) -> Result<&'a str> {
    value.as_str().ok_or_else(|| invalid(message))
}

fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)
}

fn commit(tx: Transaction<'_>) -> Result<()> {
    tx.commit()
        .map_err(|error| ("COMMIT_UNCERTAIN", format!("故障类型提交待核对：{error}")))
}

fn verify_one(tx: &Transaction<'_>, before: u64, changed: usize) -> Result<()> {
    if changed == 1 && tx.total_changes().checked_sub(before) == Some(1) {
        Ok(())
    } else {
        Err(side_effect())
    }
}

fn side_effect() -> RpcError {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "故障类型操作产生意外数据库变化，已回滚".into(),
    )
}

fn invalid(message: impl Into<String>) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}

fn schema_error(message: impl Into<String>) -> RpcError {
    ("INVALID_SCHEMA", message.into())
}

fn db_error(error: impl std::fmt::Display) -> RpcError {
    ("DATABASE_ERROR", format!("故障类型数据库读写失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table (
                config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL, created_time TEXT NOT NULL,
                updated_time TEXT NOT NULL, record_duration REAL
             );
             CREATE TABLE run (run_id TEXT PRIMARY KEY,fault_type TEXT);
             INSERT INTO test_config_table VALUES(7,'定子','2026-11-22','old',3.25);
             INSERT INTO run VALUES('recorded','转子碰擦');",
        ).unwrap();
        conn
    }

    fn described(number: &str, name: &str) -> EntryFields {
        EntryFields::for_add(&json!({"number":number,"name":name,"notes":"备注"})).unwrap()
    }

    fn settings(names: &[&str], visible: bool) -> FaultSettings {
        FaultSettings::from_rpc(
            &json!({"fault_types":names,"manual_judgment_buttons_visible":visible}),
        )
        .unwrap()
    }

    #[test]
    fn ten_faults_keep_exact_order_and_catalog_deletion_preserves_selected_and_run_names() {
        let mut conn = fixture();
        assert_eq!(list(&conn).unwrap(), json!({"entries":[]}));
        assert!(!catalog_exists(&conn).unwrap());
        let initial = inspect_config(&conn, 7).unwrap();
        assert_eq!(initial["fault_types"], json!([]));
        assert_eq!(initial["manual_judgment_buttons_visible"], false);
        assert!(!config_columns(&conn).unwrap().names);
        assert_eq!(
            update_config(&mut conn, 7, &initial, settings(&[], false)).unwrap(),
            initial
        );
        assert!(!config_columns(&conn).unwrap().names);

        let names = [
            "振动频率异常",
            "转子碰擦",
            "轴承异响",
            "低频噪声",
            "高频尖鸣",
            "间歇性冲击",
            "风扇松动",
            "转速波动",
            "电流偏高",
            "装配失衡",
        ];
        for (index, name) in names.iter().enumerate() {
            add(&mut conn, described(&format!("F{:02}", index + 1), name)).unwrap();
        }
        let catalog = list(&conn).unwrap();
        let entries = catalog["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 11);
        assert_eq!(
            entries[0],
            json!({"id":"2","number":"NG","name":"不良","notes":"系统默认类型，不可删除","builtin":true})
        );
        assert_eq!(
            entries[1..]
                .iter()
                .map(|entry| entry["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            names
        );
        assert_eq!(
            add(&mut conn, described("F02", "另一个名称"))
                .unwrap_err()
                .0,
            "DUPLICATE_FAULT_TYPE"
        );
        assert_eq!(
            add(&mut conn, described("OTHER", names[0])).unwrap_err().0,
            "DUPLICATE_FAULT_TYPE"
        );

        let saved = update_config(&mut conn, 7, &initial, settings(&names, true)).unwrap();
        assert_eq!(saved["fault_types"], json!(names));
        assert_eq!(saved["manual_judgment_buttons_visible"], true);
        assert_ne!(saved["revision"], initial["revision"]);
        assert_eq!(
            update_config(&mut conn, 7, &initial, settings(&[], false))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        assert_eq!(
            conn.query_row(
                "SELECT record_duration,fault_types_json FROM test_config_table WHERE config_id=7",
                [],
                |row| Ok((row.get::<_, f64>(0)?, row.get::<_, String>(1)?))
            )
            .unwrap(),
            (3.25, serde_json::to_string(&names).unwrap())
        );
        assert_eq!(
            delete(
                &mut conn,
                BUILTIN_ID,
                EntryFields::from_confirmation(&entries[0]).unwrap()
            )
            .unwrap_err()
            .0,
            "PROTECTED_FAULT_TYPE"
        );
        let retired = entries[2]["id"].as_str().unwrap().parse::<i64>().unwrap();
        assert_eq!(
            delete(&mut conn, retired, described("F02", "过期数据"))
                .unwrap_err()
                .0,
            "STALE_FAULT_TYPE"
        );
        assert_eq!(
            delete(
                &mut conn,
                retired,
                EntryFields::from_confirmation(&entries[2]).unwrap()
            )
            .unwrap(),
            json!({"id":retired.to_string()})
        );
        assert_eq!(inspect_config(&conn, 7).unwrap(), saved);
        assert_eq!(
            conn.query_row("SELECT fault_type FROM run", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "转子碰擦"
        );
        let edited = update_config(&mut conn, 7, &saved, settings(&names, false)).unwrap();
        assert_eq!(edited["fault_types"], json!(names));

        conn.execute("INSERT INTO test_config_table(config_id,config_name,created_time,updated_time) VALUES (8,'转子','created','saved')", []).unwrap();
        let second = inspect_config(&conn, 8).unwrap();
        assert_eq!(
            update_config(&mut conn, 8, &second, settings(&["转子碰擦"], true))
                .unwrap_err()
                .0,
            "STALE_FAULT_TYPE"
        );
    }

    #[test]
    fn catalog_initialization_never_renumbers_and_conflicts_leave_rows_intact() {
        let mut conn = fixture();
        conn.execute_batch(CATALOG_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO malfunction_type_table VALUES(17,'X','自定义',NULL)",
            [],
        )
        .unwrap();
        add(&mut conn, described("Y", "第二项")).unwrap();
        let rows = list(&conn).unwrap()["entries"].as_array().unwrap().clone();
        assert_eq!(
            rows.iter()
                .map(|entry| entry["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["2", "17", "18"]
        );
        conn.execute(
            "UPDATE malfunction_type_table SET malfunction_name='冲突值' WHERE id=2",
            [],
        )
        .unwrap();
        assert_eq!(
            add(&mut conn, described("Z", "第三项")).unwrap_err().0,
            "INVALID_SCHEMA"
        );
        assert_eq!(select_entry(&conn, 17).unwrap().unwrap().name, "自定义");
        assert_eq!(select_entry(&conn, 2).unwrap().unwrap().name, "冲突值");
    }

    #[test]
    fn stale_config_revision_detects_a_reused_id_even_with_identical_fault_values() {
        let mut conn = fixture();
        let original = inspect_config(&conn, 7).unwrap();
        let tx = begin(&mut conn).unwrap();
        jingchen_backend::config_id_history::record_deletion(&tx, 7).unwrap();
        tx.execute("DELETE FROM test_config_table WHERE config_id=7", [])
            .unwrap();
        tx.execute(
            "INSERT INTO test_config_table VALUES(7,'定子','2026-11-22','old',3.25)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            update_config(&mut conn, 7, &original, settings(&[], true))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        assert!(!config_columns(&conn).unwrap().visible);
    }

    #[test]
    fn faults_follow_the_develop_canonical_encoding_and_limits() {
        assert_eq!(
            decode_fault_types_json(r#"["甲，乙","A","a"]"#).unwrap(),
            ["甲，乙", "A", "a"]
        );
        for value in [
            r#"[ "异响" ]"#,
            r#"[" 异响"]"#,
            r#"["故,障"]"#,
            r#"["一","一"]"#,
            "[\"故\u{2028}障\"]",
            r#"["\u5f02\u54cd"]"#,
        ] {
            assert!(decode_fault_types_json(value).is_err(), "{value}");
        }
        assert!(normalize_fault_types(&["响".repeat(43)]).is_err());
        assert!(
            normalize_fault_types(&(0..33).map(|index| index.to_string()).collect::<Vec<_>>())
                .is_err()
        );
        assert!(normalize_fault_types(
            &(0..32)
                .map(|index| format!("{index:02}{}", "x".repeat(126)))
                .collect::<Vec<_>>()
        )
        .is_err());
    }
}
