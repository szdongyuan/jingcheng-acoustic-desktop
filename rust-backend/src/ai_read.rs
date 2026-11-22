//! Bounded read-only views of AI toolchain metadata.
//!
//! Commands, paths, arbitrary JSON, descriptions, logs and unknown columns can
//! contain credentials. They are intentionally never selected or returned.

use rusqlite::{types::ValueRef, Connection};
use serde_json::{json, Map, Number, Value};

const MAX_BUDGET: usize = 4 * 1024 * 1024;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// The caller enforces administrator/engineer authorization. The returned
/// whitelist preserves stored values without revealing arbitrary AI payloads.
pub fn list_toolchains(conn: &Connection, params: &Value) -> Result<Value, String> {
    list_impl(conn, params, || Ok(()))
}

fn list_impl(
    conn: &Connection,
    params: &Value,
    after_count: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    let page = params
        .get("page")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .clamp(1, i64::MAX as u64 / 100);
    let page_size = params
        .get("page_size")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100);
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("无法读取 AI 工具链：{e}"))?;
    let total: i64 = tx
        .query_row("SELECT count(*) FROM ai_toolchain_table", [], |row| {
            row.get(0)
        })
        .map_err(|e| format!("无法读取 AI 工具链：{e}"))?;
    after_count()?;
    let toolchains = {
        // Explicit columns are a security boundary: do not use SELECT * here.
        let mut stmt = tx.prepare("SELECT toolchain_id,display_name,version,protocol_version,execution_mode,default_timeout_ms,enabled,created_time,updated_time FROM ai_toolchain_table ORDER BY toolchain_id LIMIT ?1 OFFSET ?2").map_err(|e| format!("AI 工具链结构不完整：{e}"))?;
        let names = stmt
            .column_names()
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        let mut rows = stmt
            .query([page_size as i64, ((page - 1) * page_size) as i64])
            .map_err(|e| format!("无法读取 AI 工具链：{e}"))?;
        let mut budget = MAX_BUDGET;
        let mut values = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("无法读取 AI 工具链：{e}"))?
        {
            let mut object = Map::new();
            for (index, name) in names.iter().enumerate() {
                charge(&mut budget, name.len().saturating_mul(6).saturating_add(48))?;
                let value = match row
                    .get_ref(index)
                    .map_err(|e| format!("无法读取 AI 工具链字段：{e}"))?
                {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n) => {
                        json!(n)
                    }
                    ValueRef::Integer(n) => json!({"$sqlite_integer":n.to_string()}),
                    ValueRef::Real(n) => Number::from_f64(n)
                        .map(Value::Number)
                        .ok_or("AI 工具链字段含非有限数值")?,
                    ValueRef::Text(bytes) => {
                        charge(&mut budget, bytes.len().saturating_mul(6))?;
                        Value::String(
                            std::str::from_utf8(bytes)
                                .map_err(|_| "AI 工具链字段不是有效 UTF-8")?
                                .to_owned(),
                        )
                    }
                    ValueRef::Blob(_) => return Err("AI 工具链元数据包含不支持的二进制字段".into()),
                };
                object.insert(name.clone(), value);
            }
            values.push(Value::Object(object));
        }
        values
    };
    tx.commit()
        .map_err(|e| format!("无法完成 AI 工具链读取：{e}"))?;
    Ok(json!({"toolchains":toolchains,"total":total,"page":page,"page_size":page_size}))
}

fn charge(remaining: &mut usize, amount: usize) -> Result<(), String> {
    *remaining = remaining
        .checked_sub(amount)
        .ok_or("AI 工具链查询结果过大，请缩小范围")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(db: &Connection) {
        db.execute_batch("CREATE TABLE ai_toolchain_table (toolchain_id TEXT PRIMARY KEY, display_name TEXT, version TEXT, protocol_version INTEGER, execution_mode TEXT, default_timeout_ms INTEGER, enabled INTEGER, created_time TEXT, updated_time TEXT, entrypoint TEXT, package_dir TEXT, params_json TEXT, description TEXT, extra_unknown TEXT); INSERT INTO ai_toolchain_table VALUES ('b','第二项','2',1,'resident_process',30000,1,'created','updated','hidden-command','hidden-path','hidden-params','hidden-description','hidden-unknown'), ('a','第一项','1',1,'oneshot_process',12345,0,'created','updated','hidden-command','hidden-path','hidden-params','hidden-description','hidden-unknown');").unwrap();
    }

    #[test]
    fn paginated_whitelist_excludes_all_sensitive_and_unknown_fields() {
        let db = Connection::open_in_memory().unwrap();
        seed(&db);
        let result = list_toolchains(&db, &json!({"page":1,"page_size":1})).unwrap();
        assert_eq!(result["total"], 2);
        assert_eq!(result["toolchains"][0]["toolchain_id"], "a");
        assert_eq!(result["toolchains"][0]["default_timeout_ms"], 12345);
        assert_eq!(result["toolchains"][0]["enabled"], 0);
        assert!(!result.to_string().contains("hidden-"));
        assert!(result["toolchains"][0].get("entrypoint").is_none());
        assert!(result["toolchains"][0].get("params_json").is_none());
        assert_eq!(
            list_toolchains(&db, &json!({"page":2,"page_size":1})).unwrap()["toolchains"][0]
                ["toolchain_id"],
            "b"
        );
    }

    #[test]
    fn count_and_page_share_snapshot_during_another_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ai.db");
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        seed(&reader);
        let writer = Connection::open(&path).unwrap();
        let result = list_impl(&reader, &json!({}), || {
            writer
                .execute_batch("DELETE FROM ai_toolchain_table WHERE toolchain_id='a'")
                .map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(result["total"], 2);
        assert_eq!(result["toolchains"].as_array().unwrap().len(), 2);
        assert_eq!(list_toolchains(&reader, &json!({})).unwrap()["total"], 1);
    }

    #[test]
    fn oversized_metadata_fails_without_mutating_the_database() {
        let db = Connection::open_in_memory().unwrap();
        seed(&db);
        db.execute(
            "UPDATE ai_toolchain_table SET display_name=?1 WHERE toolchain_id='a'",
            ["x".repeat(1024 * 1024)],
        )
        .unwrap();
        assert!(list_toolchains(&db, &json!({}))
            .unwrap_err()
            .contains("过大"));
        let len: i64 = db
            .query_row(
                "SELECT length(display_name) FROM ai_toolchain_table WHERE toolchain_id='a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(len, 1024 * 1024);
    }
}
