//! Manage explicitly installed local AI toolchain recipes in the legacy registry.

use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::{
    params_from_iter, types::Value as SqlValue, Connection, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::ai_settings::{
    hash_row, read_text, runtime_recipe, table_columns, usable_tool, valid_id, MAX_ID_BYTES,
    MAX_PARAMS_BYTES, MAX_REVISION_BYTES, MAX_TEXT_BYTES,
};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

const TOOL_TABLE: &str = "ai_toolchain_table";
const BINDING_TABLE: &str = "test_config_ai_binding_table";
const MAX_LINKS: usize = 16_384;
const RECIPE_FIELDS: [&str; 10] = [
    "display_name",
    "version",
    "entrypoint",
    "package_dir",
    "protocol_version",
    "execution_mode",
    "default_timeout_ms",
    "params_json",
    "enabled",
    "description",
];

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolchainRecipe {
    pub(crate) toolchain_id: String,
    pub(crate) display_name: String,
    pub(crate) version: String,
    pub(crate) entrypoint: String,
    pub(crate) package_dir: String,
    pub(crate) protocol_version: i64,
    pub(crate) execution_mode: String,
    pub(crate) default_timeout_ms: i64,
    pub(crate) params_json: String,
    pub(crate) enabled: bool,
    pub(crate) description: String,
}

struct Record {
    toolchain: ToolchainRecipe,
    digest: Sha256,
    budget: usize,
}

struct Snapshot {
    toolchain: ToolchainRecipe,
    revision: String,
    linked_count: usize,
}

impl Snapshot {
    fn wire(self) -> Value {
        json!({
            "toolchain_id": self.toolchain.toolchain_id,
            "revision": self.revision,
            "toolchain": self.toolchain,
            "linked_count": self.linked_count,
        })
    }
}

pub(crate) fn call(method: &str, db_path: &Path, params: &Value) -> Result<Value> {
    match method {
        "ai.toolchain_status" => {
            let id = toolchain_id(&params["toolchain_id"])?;
            let conn = crate::database::open_device_settings(db_path, true).map_err(db_error)?;
            let tx = conn.unchecked_transaction().map_err(db_error)?;
            let snapshot = snapshot(&tx, id)?.ok_or_else(not_found)?;
            tx.commit().map_err(db_error)?;
            Ok(snapshot.wire())
        }
        "ai.save_toolchain" => {
            let expected = match (params.get("toolchain_id"), params.get("revision")) {
                (Some(Value::Null), Some(Value::Null)) => None,
                (Some(id), Some(revision)) => Some((toolchain_id(id)?, revision_token(revision)?)),
                _ => return Err(invalid("需要明确 AI 工具链的身份和版本")),
            };
            let recipe = serde_json::from_value::<ToolchainRecipe>(params["toolchain"].clone())
                .map_err(|_| invalid("AI 工具链设置字段不完整或类型无效"))?;
            if expected.is_some_and(|(id, _)| id != recipe.toolchain_id.as_str()) {
                return Err(invalid("已保存的 AI 工具链编号不可更改"));
            }
            save(db_path, expected, &recipe)
        }
        "ai.delete_toolchain" => delete(
            db_path,
            toolchain_id(&params["toolchain_id"])?,
            revision_token(&params["revision"])?,
        ),
        _ => Err(("METHOD_NOT_FOUND", "未知的 AI 工具链操作".into())),
    }
}

/// Validate a candidate local recipe without opening its directory or program.
pub(crate) fn validate_recipe(recipe: &ToolchainRecipe) -> Result<()> {
    if !valid_id(&recipe.toolchain_id) {
        return Err(invalid("AI 工具链编号无效"));
    }
    if recipe.display_name.trim().is_empty() {
        return Err(invalid("需要填写 AI 工具链显示名称"));
    }
    if [
        &recipe.display_name,
        &recipe.version,
        &recipe.entrypoint,
        &recipe.package_dir,
        &recipe.execution_mode,
        &recipe.description,
    ]
    .into_iter()
    .any(|text| text.len() > MAX_TEXT_BYTES || text.contains('\0'))
        || recipe.params_json.len() > MAX_PARAMS_BYTES
        || recipe.params_json.contains('\0')
    {
        return Err(invalid("AI 工具链设置过长或含有无效字符"));
    }
    runtime_recipe(
        &recipe.entrypoint,
        &recipe.package_dir,
        recipe.protocol_version,
        &recipe.execution_mode,
        recipe.default_timeout_ms,
        Some(&recipe.params_json),
    )
    .map_err(invalid)?;
    Ok(())
}

pub(crate) fn read_recipe(conn: &Connection, id: &str) -> Result<Option<ToolchainRecipe>> {
    read_record(conn, id).map(|record| record.map(|record| record.toolchain))
}

pub(crate) fn usable_recipe(conn: &Connection, id: &str, timeout_override: Option<i64>) -> bool {
    usable_tool(conn, id, timeout_override)
}

/// Validate and upsert this exact ID inside a caller-owned transaction. The
/// caller must roll back the transaction if this operation returns an error.
pub(crate) fn write_recipe(tx: &Transaction<'_>, recipe: &ToolchainRecipe) -> Result<()> {
    validate_recipe(recipe)?;
    let previous = read_recipe(tx, &recipe.toolchain_id)?;
    if previous.as_ref() == Some(recipe) {
        return Ok(());
    }
    let columns = table_columns(tx, TOOL_TABLE)?;
    if !RECIPE_FIELDS
        .iter()
        .copied()
        .filter(|field| *field != "description")
        .all(|field| columns.contains(field))
        || (!columns.contains("description") && !recipe.description.is_empty())
    {
        return Err(invalid_schema("旧库缺少保存 AI 工具链所需的字段"));
    }
    let old_values = previous.as_ref().map(recipe_values);
    let (fields, mut values): (Vec<_>, Vec<_>) = RECIPE_FIELDS
        .into_iter()
        .zip(recipe_values(recipe))
        .enumerate()
        .filter_map(|(index, (field, value))| {
            (columns.contains(field) && old_values.as_ref().is_none_or(|old| old[index] != value))
                .then_some((field, value))
        })
        .unzip();
    let changes_before = tx.total_changes();
    let affected = if previous.is_some() {
        let mut assignments: Vec<_> = fields.iter().map(|field| format!("{field}=?")).collect();
        if columns.contains("updated_time") {
            assignments.push("updated_time=datetime('now','+8 hours')".into());
        }
        values.push(SqlValue::Text(recipe.toolchain_id.clone()));
        let sql = format!(
            "UPDATE OR ABORT main.{TOOL_TABLE} SET {} WHERE toolchain_id=? COLLATE BINARY",
            assignments.join(",")
        );
        tx.execute(&sql, params_from_iter(values))
    } else {
        let mut fields = fields;
        fields.push("toolchain_id");
        values.push(SqlValue::Text(recipe.toolchain_id.clone()));
        let mut bindings = vec!["?"; values.len()];
        for timestamp in ["created_time", "updated_time"] {
            if columns.contains(timestamp) {
                fields.push(timestamp);
                bindings.push("datetime('now','+8 hours')");
            }
        }
        let sql = format!(
            "INSERT OR ABORT INTO main.{TOOL_TABLE} ({}) VALUES ({})",
            fields.join(","),
            bindings.join(",")
        );
        tx.execute(&sql, params_from_iter(values))
    }
    .map_err(db_error)?;
    if affected != 1
        || tx.total_changes().checked_sub(changes_before) != Some(1)
        || read_recipe(tx, &recipe.toolchain_id)?.as_ref() != Some(recipe)
    {
        return Err(side_effect());
    }
    Ok(())
}

fn recipe_values(recipe: &ToolchainRecipe) -> [SqlValue; RECIPE_FIELDS.len()] {
    [
        SqlValue::Text(recipe.display_name.clone()),
        SqlValue::Text(recipe.version.clone()),
        SqlValue::Text(recipe.entrypoint.clone()),
        SqlValue::Text(recipe.package_dir.clone()),
        SqlValue::Integer(recipe.protocol_version),
        SqlValue::Text(recipe.execution_mode.clone()),
        SqlValue::Integer(recipe.default_timeout_ms),
        SqlValue::Text(recipe.params_json.clone()),
        SqlValue::Integer(i64::from(recipe.enabled)),
        SqlValue::Text(recipe.description.clone()),
    ]
}

fn save(db_path: &Path, expected: Option<(&str, &str)>, recipe: &ToolchainRecipe) -> Result<Value> {
    let mut conn = crate::database::open_device_settings(db_path, false).map_err(db_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let current = snapshot(&tx, &recipe.toolchain_id)?;
    match (expected, current) {
        (None, Some(_)) => return Err(("AI_TOOLCHAIN_EXISTS", "此 AI 工具链编号已存在".into())),
        (Some((_, revision)), Some(current)) if current.revision == revision => {}
        (Some(_), _) => return Err(stale()),
        (None, None) => {}
    }
    write_recipe(&tx, recipe)?;
    let saved = snapshot(&tx, &recipe.toolchain_id)?.ok_or_else(side_effect)?;
    commit(tx)?;
    Ok(saved.wire())
}

fn delete(db_path: &Path, id: &str, revision: &str) -> Result<Value> {
    let mut conn = crate::database::open_device_settings(db_path, false).map_err(db_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let current = snapshot(&tx, id)?.ok_or_else(stale)?;
    if current.revision != revision {
        return Err(stale());
    }
    let columns = table_columns(&tx, BINDING_TABLE)?;
    let timestamp = if columns.contains("updated_time") {
        ",updated_time=datetime('now','+8 hours')"
    } else {
        ""
    };
    let changes_before = tx.total_changes();
    let cleared = tx
        .execute(
            &format!(
                "UPDATE OR ABORT main.{BINDING_TABLE} SET enabled=0,toolchain_id=NULL{timestamp}
                  WHERE toolchain_id=?1 COLLATE BINARY"
            ),
            [id],
        )
        .map_err(db_error)?;
    let removed = tx
        .execute(
            &format!("DELETE FROM main.{TOOL_TABLE} WHERE toolchain_id=?1 COLLATE BINARY"),
            [id],
        )
        .map_err(db_error)?;
    if cleared != current.linked_count
        || removed != 1
        || tx.total_changes().checked_sub(changes_before) != Some(cleared as u64 + 1)
        || read_recipe(&tx, id)?.is_some()
    {
        return Err(side_effect());
    }
    commit(tx)?;
    Ok(json!({"deleted":true, "linked_count":cleared}))
}

fn snapshot(conn: &Connection, id: &str) -> Result<Option<Snapshot>> {
    let Some(mut record) = read_record(conn, id)? else {
        return Ok(None);
    };
    record.digest.update(b"\0bindings\0");
    let linked_count = hash_bindings(conn, id, &mut record.digest, &mut record.budget)?;
    Ok(Some(Snapshot {
        toolchain: record.toolchain,
        revision: format!("{:x}", record.digest.finalize()),
        linked_count,
    }))
}

fn read_record(conn: &Connection, id: &str) -> Result<Option<Record>> {
    if !valid_id(id) {
        return Err(invalid("AI 工具链编号无效"));
    }
    let columns = table_columns(conn, TOOL_TABLE)?;
    let mut digest = Sha256::new();
    digest.update(b"jingchen-ai-registry-v1\0");
    let fields = projection(
        &columns,
        RECIPE_FIELDS
            .into_iter()
            .chain(["created_time", "updated_time"]),
        &mut digest,
    );
    let sql = format!("SELECT toolchain_id,{fields} FROM main.{TOOL_TABLE} WHERE toolchain_id=?1 COLLATE BINARY LIMIT 2");
    let mut statement = conn.prepare(&sql).map_err(db_error)?;
    let mut rows = statement.query([id]).map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(None);
    };
    let text = |field, limit| read_text(row, field, limit).map_err(db_error);
    let saved_id = text("toolchain_id", MAX_ID_BYTES)?
        .ok_or_else(|| invalid_schema("旧库的 AI 工具链编号无效"))?;
    let toolchain = ToolchainRecipe {
        toolchain_id: saved_id,
        display_name: text("display_name", MAX_TEXT_BYTES)?.unwrap_or_default(),
        version: text("version", MAX_TEXT_BYTES)?.unwrap_or_default(),
        entrypoint: text("entrypoint", MAX_TEXT_BYTES)?.unwrap_or_default(),
        package_dir: text("package_dir", MAX_TEXT_BYTES)?.unwrap_or_default(),
        protocol_version: row
            .get::<_, Option<i64>>("protocol_version")
            .map_err(db_error)?
            .unwrap_or_default(),
        execution_mode: text("execution_mode", MAX_TEXT_BYTES)?.unwrap_or_default(),
        default_timeout_ms: row
            .get::<_, Option<i64>>("default_timeout_ms")
            .map_err(db_error)?
            .unwrap_or_default(),
        params_json: text("params_json", MAX_PARAMS_BYTES)?.unwrap_or_else(|| "{}".into()),
        enabled: row
            .get::<_, Option<bool>>("enabled")
            .map_err(db_error)?
            .unwrap_or(false),
        description: text("description", MAX_TEXT_BYTES)?.unwrap_or_default(),
    };
    let mut budget = MAX_REVISION_BYTES;
    hash_row(row, &mut digest, &mut budget)?;
    if toolchain.toolchain_id != id || rows.next().map_err(db_error)?.is_some() {
        return Err(invalid_schema("旧库中的 AI 工具链编号不唯一"));
    }
    Ok(Some(Record {
        toolchain,
        digest,
        budget,
    }))
}

fn hash_bindings(
    conn: &Connection,
    id: &str,
    digest: &mut Sha256,
    budget: &mut usize,
) -> Result<usize> {
    let columns = table_columns(conn, BINDING_TABLE)?;
    let fields = projection(
        &columns,
        ["enabled", "timeout_ms", "updated_time"].into_iter(),
        digest,
    );
    let sql = format!(
        "SELECT binding_id,config_id,{fields} FROM main.{BINDING_TABLE}
                       WHERE toolchain_id=?1 COLLATE BINARY ORDER BY binding_id LIMIT ?2"
    );
    let mut statement = conn.prepare(&sql).map_err(db_error)?;
    let mut rows = statement
        .query((id, (MAX_LINKS + 1) as i64))
        .map_err(db_error)?;
    let mut linked = BTreeSet::new();
    let mut previous = 0;
    while let Some(row) = rows.next().map_err(db_error)? {
        let binding: i64 = row.get(0).map_err(db_error)?;
        let config: i64 = row.get(1).map_err(db_error)?;
        if linked.len() >= MAX_LINKS {
            return Err(("AI_CATALOG_TOO_LARGE", "此 AI 工具链关联的配置过多".into()));
        }
        if binding <= previous || config <= 0 || !linked.insert(config) {
            return Err(invalid_schema("旧库中的 AI 配置关联不唯一或编号无效"));
        }
        previous = binding;
        hash_row(row, digest, budget)?;
    }
    Ok(linked.len())
}

pub(crate) fn binding_revision(conn: &Connection, id: &str) -> Result<(usize, String)> {
    let mut digest = Sha256::new();
    digest.update(b"jingchen-ai-toolchain-bindings-v1");
    let mut budget = MAX_REVISION_BYTES;
    let count = hash_bindings(conn, id, &mut digest, &mut budget)?;
    Ok((count, format!("{:x}", digest.finalize())))
}

fn projection<'a>(
    columns: &BTreeSet<String>,
    fields: impl Iterator<Item = &'a str>,
    digest: &mut Sha256,
) -> String {
    fields
        .map(|field| {
            let exists = columns.contains(field);
            digest.update([u8::from(exists)]);
            if exists {
                field.to_owned()
            } else {
                format!("NULL AS {field}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn commit(tx: Transaction<'_>) -> Result<()> {
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("AI 工具链提交结果待核对（{error}）"),
        )
    })
}

fn toolchain_id(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|id| valid_id(id))
        .ok_or_else(|| invalid("AI 工具链编号无效"))
}

fn revision_token(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|revision| {
            revision.len() == 64
                && revision
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| invalid("AI 工具链版本无效"))
}

fn not_found() -> Error {
    (
        "AI_TOOLCHAIN_NOT_FOUND",
        "此 AI 工具链不存在或已删除".into(),
    )
}

fn stale() -> Error {
    (
        "STALE_AI_TOOLCHAIN",
        "AI 工具链或关联配置已变化，请重新读取后操作".into(),
    )
}

fn invalid(detail: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", detail.into())
}

fn invalid_schema(detail: impl Into<String>) -> Error {
    ("INVALID_SCHEMA", detail.into())
}

fn db_error(error: impl std::fmt::Display) -> Error {
    (
        "DATABASE_ERROR",
        format!("无法读取或保存 AI 工具链（{error}）"),
    )
}

fn side_effect() -> Error {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "AI 工具链修改产生额外变更，事务已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn fixture() -> (tempfile::TempDir, Connection) {
        let directory = tempfile::tempdir().unwrap();
        let conn = Connection::open(directory.path().join("registry.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE ai_toolchain_table (
                toolchain_id TEXT PRIMARY KEY, display_name TEXT NOT NULL, version TEXT NOT NULL,
                entrypoint TEXT NOT NULL, package_dir TEXT NOT NULL, protocol_version INTEGER NOT NULL,
                execution_mode TEXT NOT NULL, default_timeout_ms INTEGER NOT NULL, params_json TEXT NOT NULL,
                enabled INTEGER NOT NULL, description TEXT NOT NULL, created_time TEXT NOT NULL,
                updated_time TEXT NOT NULL, retained TEXT NOT NULL DEFAULT 'original'
             );
             CREATE TABLE test_config_ai_binding_table (
                binding_id INTEGER PRIMARY KEY, config_id INTEGER UNIQUE NOT NULL,
                toolchain_id TEXT REFERENCES ai_toolchain_table ON DELETE SET NULL,
                enabled INTEGER NOT NULL, timeout_ms INTEGER, params_json TEXT, updated_time TEXT
             );
             CREATE TABLE ai_execution_table(request_id TEXT PRIMARY KEY, toolchain_id TEXT);",
        ).unwrap();
        (directory, conn)
    }

    fn recipe(directory: &Path, id: &str) -> ToolchainRecipe {
        ToolchainRecipe {
            toolchain_id: id.into(),
            display_name: "测试用具".into(),
            version: "1".into(),
            entrypoint: "test-program.exe --mode fixture".into(),
            package_dir: directory.join("future-tool").to_str().unwrap().into(),
            protocol_version: 1,
            execution_mode: "oneshot_process".into(),
            default_timeout_ms: i64::from(i32::MAX),
            params_json: "{\"decision_threshold\":0.8}".into(),
            enabled: true,
            description: "Fixture only".into(),
        }
    }

    fn io_save(path: &Path, prior: Option<&Value>, recipe: &ToolchainRecipe) -> Result<Value> {
        call(
            "ai.save_toolchain",
            path,
            &json!({
                "toolchain_id":prior.map(|value| &value["toolchain_id"]),
                "revision":prior.map(|value| &value["revision"]),
                "toolchain":recipe,
            }),
        )
    }

    #[test]
    fn develop_registry_and_binding_share_the_existing_configuration_store() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("develop-config.db");
        let mut conn = Connection::open(&path).unwrap();
        // The AI tables below have the develop model's required columns,
        // defaults and foreign keys. No legacy archive or device table exists.
        conn.execute_batch(
            "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,config_name TEXT NOT NULL,
                created_time TEXT NOT NULL,updated_time TEXT NOT NULL);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,
                config_id INTEGER NOT NULL,channel_index INTEGER NOT NULL);
             CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
             CREATE TABLE ai_toolchain_table(toolchain_id TEXT NOT NULL PRIMARY KEY,display_name TEXT NOT NULL,
                version TEXT NOT NULL,entrypoint TEXT NOT NULL,package_dir TEXT NOT NULL,protocol_version INTEGER NOT NULL,
                execution_mode TEXT NOT NULL DEFAULT 'resident_process',default_timeout_ms INTEGER NOT NULL,
                params_json TEXT NOT NULL DEFAULT '{}',enabled INTEGER NOT NULL,description TEXT NOT NULL,
                created_time TEXT NOT NULL,updated_time TEXT NOT NULL);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER NOT NULL PRIMARY KEY,
                config_id INTEGER NOT NULL UNIQUE REFERENCES test_config_table(config_id) ON DELETE CASCADE,
                enabled INTEGER NOT NULL,toolchain_id TEXT REFERENCES ai_toolchain_table(toolchain_id) ON DELETE SET NULL,
                timeout_ms INTEGER,params_json TEXT NOT NULL,updated_time TEXT NOT NULL);
             INSERT INTO test_config_table VALUES(9007199254740993,'Fixture','original','original');",
        ).unwrap();
        assert!(crate::database::uses_managed_audio_input(&conn).unwrap());
        assert!(crate::database::open_configuration(&path, true).is_ok());

        let mut draft = recipe(directory.path(), "develop-tool");
        draft.entrypoint = "python existing_model.py".into();
        draft.default_timeout_ms = 8_000;
        let initial = io_save(&path, None, &draft).unwrap();
        let binding_status = || {
            crate::ai_settings::call(
                "config.ai_status",
                &path,
                &json!({"config_id":"9007199254740993"}),
            )
            .unwrap()
        };
        let update_binding = |before: &Value, timeout_ms: Option<i64>| {
            crate::ai_settings::call(
                "config.update_ai",
                &path,
                &json!({"config_id":before["config_id"],"revision":before["revision"],
                    "enabled":true,"toolchain_id":"develop-tool","timeout_ms":timeout_ms}),
            )
        };
        let before = binding_status();
        assert_eq!(before["enabled"], false);
        assert_eq!(before["toolchains"][0]["toolchain_id"], "develop-tool");
        assert!(!before["toolchains"][0]
            .as_object()
            .unwrap()
            .contains_key("entrypoint"));
        update_binding(&before, None).unwrap();
        conn.execute(
            "UPDATE test_config_ai_binding_table SET params_json=?1",
            [r#"{"old_parameter":true}"#],
        )
        .unwrap();

        let before_recipe_change = binding_status();
        let bound = call(
            "ai.toolchain_status",
            &path,
            &json!({"toolchain_id":"develop-tool"}),
        )
        .unwrap();
        assert_eq!(bound["linked_count"], 1);
        assert_eq!(
            io_save(&path, Some(&initial), &draft).unwrap_err().0,
            "STALE_AI_TOOLCHAIN"
        );
        draft.version = "preserved-v2".into();
        draft.params_json = r#"{"decision_threshold":0.41}"#.into();
        assert_eq!(
            io_save(&path, Some(&bound), &draft).unwrap()["toolchain"],
            json!(draft)
        );
        assert_eq!(
            update_binding(&before_recipe_change, Some(4500))
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        update_binding(&binding_status(), Some(4500)).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT params_json FROM test_config_ai_binding_table",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            r#"{"old_parameter":true}"#
        );
        let tx = conn.transaction().unwrap();
        let frozen =
            crate::develop_capture_plan::freeze_toolchain(&tx, "develop-tool", Some(4500)).unwrap();
        assert_eq!(frozen["params"], json!({"decision_threshold":0.41}));
        assert_eq!(frozen["entrypoint"], "python existing_model.py");
        assert_eq!(frozen["timeout_seconds"], 4.5);
    }

    #[test]
    fn registry_save_keeps_exact_id_unknown_columns_and_legacy_timeout_range() {
        let (directory, conn) = fixture();
        let path = directory.path().join("registry.db");
        let mut draft = recipe(directory.path(), "Tool-1");
        assert!(read_recipe(&conn, "Tool-1").unwrap().is_none());
        let created = io_save(&path, None, &draft).unwrap();
        assert_eq!(created["toolchain"], json!(draft));
        assert_eq!(created["linked_count"], 0);
        assert!(usable_recipe(&conn, "Tool-1", Some(i64::from(i32::MAX))));
        assert!(!usable_recipe(
            &conn,
            "Tool-1",
            Some(i64::from(i32::MAX) + 1)
        ));
        assert_eq!(
            io_save(&path, None, &draft).unwrap_err().0,
            "AI_TOOLCHAIN_EXISTS"
        );
        assert_eq!(
            call(
                "ai.toolchain_status",
                &path,
                &json!({"toolchain_id":"tool-1"})
            )
            .unwrap_err()
            .0,
            "AI_TOOLCHAIN_NOT_FOUND"
        );
        conn.execute(
            "UPDATE ai_toolchain_table SET retained='keep',created_time='original time'",
            [],
        )
        .unwrap();
        let before = call(
            "ai.toolchain_status",
            &path,
            &json!({"toolchain_id":"Tool-1"}),
        )
        .unwrap();
        draft.description = "updated copy".into();
        draft.toolchain_id = "renamed".into();
        assert_eq!(
            io_save(&path, Some(&before), &draft).unwrap_err().0,
            "INVALID_ARGUMENT"
        );
        draft.toolchain_id = "Tool-1".into();
        let saved = io_save(&path, Some(&before), &draft).unwrap();
        assert_eq!(saved["toolchain"], json!(draft));
        assert_ne!(saved["revision"], before["revision"]);
        assert_eq!(
            io_save(&path, Some(&before), &draft).unwrap_err().0,
            "STALE_AI_TOOLCHAIN"
        );
        assert_eq!(
            conn.query_row(
                "SELECT retained,created_time FROM ai_toolchain_table",
                [],
                |row| { Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)) }
            )
            .unwrap(),
            ("keep".to_owned(), "original time".to_owned())
        );
    }

    #[test]
    fn registry_delete_checks_link_identity_and_preserves_history_and_optional_settings() {
        let (directory, conn) = fixture();
        let path = directory.path().join("registry.db");
        io_save(&path, None, &recipe(directory.path(), "one")).unwrap();
        io_save(&path, None, &recipe(directory.path(), "two")).unwrap();
        conn.execute_batch(
            "INSERT INTO test_config_ai_binding_table VALUES
                (1,10,'one',1,700000,'keep-first','old'),
                (2,20,'two',1,640000,'keep-second','old');
             INSERT INTO ai_execution_table VALUES ('first-run','one');",
        )
        .unwrap();
        let before = call("ai.toolchain_status", &path, &json!({"toolchain_id":"one"})).unwrap();
        conn.execute_batch(
            "UPDATE test_config_ai_binding_table SET toolchain_id='two' WHERE binding_id=1;
             UPDATE test_config_ai_binding_table SET toolchain_id='one' WHERE binding_id=2;",
        )
        .unwrap();
        let after = call("ai.toolchain_status", &path, &json!({"toolchain_id":"one"})).unwrap();
        assert_eq!(before["linked_count"], after["linked_count"]);
        let delete = |view: &Value| {
            call(
                "ai.delete_toolchain",
                &path,
                &json!({
                    "toolchain_id":"one", "revision":view["revision"],
                }),
            )
        };
        assert_eq!(delete(&before).unwrap_err().0, "STALE_AI_TOOLCHAIN");
        assert_eq!(
            delete(&after).unwrap(),
            json!({"deleted":true,"linked_count":1})
        );
        let binding = |id| {
            conn.query_row(
            "SELECT toolchain_id,enabled,timeout_ms,params_json FROM test_config_ai_binding_table
             WHERE binding_id=?1", [id], |row| Ok((
                 row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?,
                 row.get::<_, i64>(2)?, row.get::<_, String>(3)?,
             )),
        ).unwrap()
        };
        assert_eq!(
            binding(1),
            (Some("two".into()), 1, 700000, "keep-first".into())
        );
        assert_eq!(binding(2), (None, 0, 640000, "keep-second".into()));
        assert!(read_recipe(&conn, "one").unwrap().is_none());
        assert_eq!(
            conn.query_row("SELECT toolchain_id FROM ai_execution_table", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "one"
        );
    }

    #[test]
    fn import_upsert_joins_parent_transaction_and_detects_trigger_writes() {
        let (directory, mut conn) = fixture();
        let mut draft = recipe(directory.path(), "imported");
        let tx = conn.transaction().unwrap();
        write_recipe(&tx, &draft).unwrap();
        draft.version = "second".into();
        write_recipe(&tx, &draft).unwrap();
        assert!(read_recipe(&tx, "imported").unwrap().as_ref() == Some(&draft));
        tx.commit().unwrap();
        conn.execute_batch(
            "CREATE TABLE sentinel(value TEXT);
             CREATE TRIGGER unrelated AFTER UPDATE ON ai_toolchain_table
             BEGIN INSERT INTO sentinel VALUES (NEW.version); END;",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        draft.version = "triggered".into();
        assert_eq!(
            write_recipe(&tx, &draft).unwrap_err().0,
            "UNEXPECTED_SIDE_EFFECT"
        );
        tx.rollback().unwrap();
        assert_eq!(
            read_recipe(&conn, "imported").unwrap().unwrap().version,
            "second"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM sentinel", params![], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
