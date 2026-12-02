//! Per-station PLC torque configuration, model/SN rule fallback, and S7 REAL read/writeback.

use std::{collections::HashSet, path::Path};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};

use crate::database;
use crate::develop_plc_layout::torque_range;
use crate::plc_profile;
use crate::plc_transport::PlcTransport;

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

const CONFIG_TABLE: &str = "plc_torque_config_table";
const RULES_TABLE: &str = "torque_rule_table";

#[derive(Clone, Debug, PartialEq, Eq)]
struct TorqueRuleEntry {
    rule_type: String,
    match_value: String,
    torque_bits: u32,
}

impl TorqueRuleEntry {
    fn torque_value(&self) -> f32 {
        f32::from_bits(self.torque_bits)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct FrozenTorqueConfig {
    pub(crate) enabled: bool,
    pub(crate) offset: Option<u32>,
    rules: Vec<TorqueRuleEntry>,
}

#[derive(Clone, Debug)]
pub(crate) struct ObservedTorque {
    pub(crate) value: Option<f32>,
    pub(crate) source: Option<String>,
    pub(crate) status: Option<String>,
}

impl FrozenTorqueConfig {
    pub(crate) fn disabled() -> Self {
        Self::default()
    }

    pub(crate) fn is_configured(&self) -> bool {
        self.enabled && self.offset.is_some()
    }

    pub(crate) fn load(conn: &Connection, plc_id: i64) -> std::result::Result<Self, String> {
        let Some(text) = enabled_raw_offset(conn, plc_id)? else {
            return Ok(Self::disabled());
        };
        let offset = parse_enabled_offset(&text)?;
        let mut rules = Vec::new();
        if let Some((rule_type, match_value, _)) = rule_read_columns(conn).map_err(read_error)? {
            let mut stmt = conn
                .prepare(&format!("SELECT {rule_type}, {match_value}, torque_value FROM main.torque_rule_table ORDER BY id ASC"))
                .map_err(read_error)?;
            let mut rows = stmt.query([]).map_err(read_error)?;
            while let Some(row) = rows.next().map_err(read_error)? {
                let rule_type: String = row.get(0).map_err(read_error)?;
                let match_value: String = row.get(1).map_err(read_error)?;
                let value: f64 = row.get(2).map_err(read_error)?;
                let value_f32 = value as f32;
                if matches!(rule_type.as_str(), "sn" | "model")
                    && !match_value.trim().is_empty()
                    && value_f32.is_finite()
                    && value_f32 > 0.0
                {
                    rules.push(TorqueRuleEntry {
                        rule_type,
                        match_value: match_value.trim().to_owned(),
                        torque_bits: value_f32.to_bits(),
                    });
                }
            }
        }
        Ok(Self {
            enabled: true,
            offset: Some(offset),
            rules,
        })
    }
}

fn enabled_raw_offset(
    conn: &Connection,
    plc_id: i64,
) -> std::result::Result<Option<String>, String> {
    if !table_exists(conn, CONFIG_TABLE).map_err(read_error)?
        || !has_column(&table_columns(conn, CONFIG_TABLE).map_err(read_error)?, "torque_offset")
    {
        return Ok(None);
    }
    conn.query_row(
        "SELECT coalesce(torque_offset, '') FROM main.plc_torque_config_table WHERE plc_id=?1 AND enabled=1",
        [plc_id], |row| row.get(0),
    ).optional().map_err(read_error)
}

fn parse_enabled_offset(text: &str) -> std::result::Result<u32, String> {
    if text.trim().is_empty() {
        return Err("PLC 扭矩已启用但未配置有效偏移地址".into());
    }
    parse_real_offset(text)
}

pub(crate) fn enabled_offset(
    conn: &Connection,
    plc_id: i64,
) -> std::result::Result<Option<u32>, String> {
    enabled_raw_offset(conn, plc_id)?
        .filter(|text| !text.trim().is_empty())
        .as_deref()
        .map(parse_real_offset)
        .transpose()
}

pub(crate) fn resolve_torque(
    io: &mut impl PlcTransport,
    db: u16,
    cfg: &FrozenTorqueConfig,
    sn: Option<&str>,
    model: Option<&str>,
) -> std::result::Result<ObservedTorque, String> {
    if !cfg.is_configured() {
        return Ok(ObservedTorque {
            value: None,
            source: None,
            status: None,
        });
    }
    let offset = cfg.offset.expect("configured torque offset");
    let raw_bytes = io
        .read_bytes(db, offset, 4)
        .map_err(|error| format!("读取 PLC 扭矩失败：{error}"))?;
    if raw_bytes.len() != 4 {
        return Err("PLC 扭矩读取长度无效".into());
    }
    let raw = f32::from_be_bytes([raw_bytes[0], raw_bytes[1], raw_bytes[2], raw_bytes[3]]);
    if !raw.is_finite() {
        return Err("PLC 扭矩数值无效".into());
    }
    if raw != 0.0 {
        return Ok(ObservedTorque {
            value: Some(raw),
            source: Some("plc".into()),
            status: Some("ok".into()),
        });
    }
    let matched =
        lookup_rule(&cfg.rules, "sn", sn).or_else(|| lookup_rule(&cfg.rules, "model", model));
    if let Some(target) = matched {
        let encoded = target.to_be_bytes();
        io.write_bytes(db, offset, &encoded)
            .map_err(|error| format!("回写 PLC 扭矩规则值失败：{error}"))?;
        let readback = io
            .read_bytes(db, offset, 4)
            .map_err(|error| format!("校验 PLC 扭矩回写失败：{error}"))?;
        if readback.as_slice() != encoded {
            return Err("PLC 扭矩规则回写读回不一致".into());
        }
        return Ok(ObservedTorque {
            value: Some(target),
            source: Some("rule_writeback".into()),
            status: Some("ok".into()),
        });
    }
    Ok(ObservedTorque {
        value: Some(0.0),
        source: Some("plc_zero".into()),
        status: Some("unmatched".into()),
    })
}

fn lookup_rule(rules: &[TorqueRuleEntry], rule_type: &str, key: Option<&str>) -> Option<f32> {
    let trimmed = key?.trim();
    if trimmed.is_empty() {
        return None;
    }
    rules
        .iter()
        .find(|entry| entry.rule_type == rule_type && entry.match_value == trimmed)
        .map(TorqueRuleEntry::torque_value)
}

pub(crate) fn delete_for_plc(tx: &Transaction<'_>, plc_id: i64) -> rusqlite::Result<()> {
    if table_exists(tx, CONFIG_TABLE)? {
        tx.execute(
            "DELETE FROM main.plc_torque_config_table WHERE plc_id = ?1",
            [plc_id],
        )?;
    }
    Ok(())
}

pub(crate) fn config_get(path: &Path, params: &Value) -> Result<Value> {
    let plc_id = parse_plc_id(&params["plc_id"])?;
    let mut conn = database::open_configuration(path, true).map_err(db_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(db_error)?;
    require_plc_exists(&tx, plc_id)?;
    let columns = if table_exists(&tx, CONFIG_TABLE).map_err(db_error)? {
        table_columns(&tx, CONFIG_TABLE).map_err(db_error)?
    } else {
        Vec::new()
    };
    let row = if has_column(&columns, "torque_offset") {
        let updated_time = updated_time_column(&columns);
        tx.query_row(
            &format!("SELECT torque_offset, enabled, {updated_time} FROM main.plc_torque_config_table WHERE plc_id = ?1"),
            [plc_id],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)),
        ).optional().map_err(db_error)?
    } else {
        None
    };
    tx.commit().map_err(db_error)?;
    let (torque_offset, enabled, updated_time) = match row {
        Some((offset, enabled, updated)) => (offset, enabled == 1, (!updated.is_empty()).then_some(updated)),
        None => (None, false, None),
    };
    Ok(json!({
        "plc_id": plc_id.to_string(),
        "enabled": enabled,
        "torque_offset": torque_offset,
        "updated_time": updated_time,
    }))
}

pub(crate) fn config_save_plc_id(params: &Value) -> Result<i64> {
    let obj = params
        .as_object()
        .ok_or(("INVALID_ARGUMENT", "扭矩配置参数无效".into()))?;
    parse_plc_id(obj.get("plc_id").unwrap_or(&Value::Null))
}

pub(crate) fn config_save(
    path: &Path,
    plc_id: i64,
    params: &Value,
    protocol_dir: Option<&Path>,
) -> Result<Value> {
    let enabled = params
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or(("INVALID_ARGUMENT", "enabled 必须为布尔值".into()))?;
    let raw_offset = match params.get("torque_offset") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => return Err(("INVALID_ARGUMENT", "扭矩偏移地址必须是字符串".into())),
    };
    if enabled && raw_offset.is_none() {
        return Err(("INVALID_ARGUMENT", "启用扭矩读取时必须配置偏移地址".into()));
    }
    let normalized_offset = if let Some(text) = &raw_offset {
        let byte = parse_real_offset(text).map_err(|detail| ("INVALID_ARGUMENT", detail))?;
        Some(byte)
    } else {
        None
    };
    let mut conn = database::open_configuration(path, false).map_err(db_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    ensure_schema(&tx)?;
    require_plc_exists(&tx, plc_id)?;
    if let Some(byte) = normalized_offset.filter(|_| enabled) {
        check_no_plc_field_overlap(&tx, plc_id, byte, protocol_dir)?;
    }
    let saved_offset = normalized_offset.map(|byte| byte.to_string());
    tx.execute(
        "INSERT INTO main.plc_torque_config_table (plc_id, torque_offset, enabled, updated_time)
         VALUES (?1, ?2, ?3, datetime('now','+8 hours'))
         ON CONFLICT(plc_id) DO UPDATE SET
            torque_offset = excluded.torque_offset,
            enabled = excluded.enabled,
            updated_time = excluded.updated_time",
        params![plc_id, saved_offset, i64::from(enabled)],
    )
    .map_err(db_error)?;
    let updated_time: String = tx
        .query_row(
            "SELECT updated_time FROM main.plc_torque_config_table WHERE plc_id = ?1",
            [plc_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    tx.commit()
        .map_err(|error| ("COMMIT_UNCERTAIN", error.to_string()))?;
    Ok(json!({
        "plc_id": plc_id.to_string(),
        "enabled": enabled,
        "torque_offset": saved_offset,
        "updated_time": updated_time,
        "saved": true,
    }))
}

pub(crate) fn rules_list(path: &Path) -> Result<Value> {
    let mut conn = database::open_configuration(path, true).map_err(db_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(db_error)?;
    let Some((rule_type, match_value, updated_time)) = rule_read_columns(&tx).map_err(db_error)? else {
        tx.commit().map_err(db_error)?;
        return Ok(json!({"rules": []}));
    };
    let mut stmt = tx
        .prepare(&format!(
            "SELECT id, {rule_type}, {match_value}, torque_value, {updated_time}
             FROM main.torque_rule_table ORDER BY {rule_type} ASC, {match_value} ASC, id ASC",
        ))
        .map_err(db_error)?;
    let mut rows = stmt.query([]).map_err(db_error)?;
    let mut rules = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        rules.push(json!({
            "id": row.get::<_, i64>(0).map_err(db_error)?,
            "rule_type": row.get::<_, String>(1).map_err(db_error)?,
            "match_value": row.get::<_, String>(2).map_err(db_error)?,
            "torque_value": row.get::<_, f64>(3).map_err(db_error)?,
            "updated_time": row.get::<_, String>(4).map_err(db_error)?,
        }));
    }
    drop(rows);
    drop(stmt);
    tx.commit().map_err(db_error)?;
    Ok(json!({ "rules": rules }))
}

pub(crate) fn rule_save(path: &Path, params: &Value) -> Result<Value> {
    let obj = params
        .as_object()
        .ok_or(("INVALID_ARGUMENT", "扭矩规则参数无效".into()))?;
    let id = match obj.get("id") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_positive_i64(value, "规则 ID 无效")?),
    };
    let rule_type = obj
        .get("rule_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| matches!(*value, "model" | "sn"))
        .ok_or(("INVALID_ARGUMENT", "规则类型仅支持 model 或 sn".into()))?;
    let match_value = obj
        .get("match_value")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 128 && !value.contains('\0'))
        .ok_or(("INVALID_ARGUMENT", "匹配值不能为空或超过 128 字节".into()))?;
    let torque_value = obj
        .get("torque_value")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0 && *value <= 1.0e7)
        .ok_or(("INVALID_ARGUMENT", "扭矩值必须大于 0 且为有限数字".into()))?;
    let mut conn = database::open_configuration(path, false).map_err(db_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    ensure_schema(&tx)?;
    {
        // Migrated keys retain their padding; compare them as the runtime does.
        let mut stmt = tx.prepare(
            "SELECT id, match_value FROM main.torque_rule_table WHERE rule_type = ?1 ORDER BY id ASC",
        ).map_err(db_error)?;
        let mut rows = stmt.query([rule_type]).map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let row_id: i64 = row.get(0).map_err(db_error)?;
            let stored: String = row.get(1).map_err(db_error)?;
            if Some(row_id) != id && stored.trim() == match_value {
                return Err((
                    "TORQUE_RULE_CONFLICT",
                    "相同类型和匹配值的扭矩规则已存在".into(),
                ));
            }
        }
    }
    let row_id = if let Some(existing_id) = id {
        let updated = tx
            .execute(
                "UPDATE main.torque_rule_table
                 SET rule_type = ?1, match_value = ?2, torque_value = ?3, updated_time = datetime('now','+8 hours')
                 WHERE id = ?4",
                params![rule_type, match_value, torque_value, existing_id],
            )
            .map_err(db_error)?;
        if updated != 1 {
            return Err(("TORQUE_RULE_NOT_FOUND", "要更新的扭矩规则不存在".into()));
        }
        existing_id
    } else {
        tx.execute(
            "INSERT INTO main.torque_rule_table (rule_type, match_value, torque_value, updated_time)
             VALUES (?1, ?2, ?3, datetime('now','+8 hours'))",
            params![rule_type, match_value, torque_value],
        )
        .map_err(db_error)?;
        tx.last_insert_rowid()
    };
    let updated_time: String = tx
        .query_row(
            "SELECT updated_time FROM main.torque_rule_table WHERE id = ?1",
            [row_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    Ok(json!({
        "rule": {
            "id": row_id,
            "rule_type": rule_type,
            "match_value": match_value,
            "torque_value": torque_value,
            "updated_time": updated_time,
        }
    }))
}

pub(crate) fn rule_delete(path: &Path, params: &Value) -> Result<Value> {
    let id = parse_positive_i64(params.get("id").unwrap_or(&Value::Null), "规则 ID 无效")?;
    let mut conn = database::open_configuration(path, false).map_err(db_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    ensure_schema(&tx)?;
    let deleted = tx
        .execute("DELETE FROM main.torque_rule_table WHERE id = ?1", [id])
        .map_err(db_error)?;
    if deleted != 1 {
        return Err(("TORQUE_RULE_NOT_FOUND", "扭矩规则不存在或已被删除".into()));
    }
    tx.commit().map_err(db_error)?;
    Ok(json!({ "deleted": true, "id": id }))
}

fn ensure_schema(tx: &Transaction<'_>) -> Result<()> {
    if !table_exists(tx, CONFIG_TABLE).map_err(db_error)? {
        tx.execute_batch(
            "CREATE TABLE main.plc_torque_config_table (
                plc_id INTEGER NOT NULL PRIMARY KEY,
                torque_offset TEXT,
                enabled INTEGER NOT NULL DEFAULT 0,
                updated_time TEXT NOT NULL DEFAULT ''
            );",
        ).map_err(db_error)?;
    } else {
        let columns = table_columns(tx, CONFIG_TABLE).map_err(db_error)?;
        if !has_column(&columns, "torque_offset") {
            // The legacy enabled bit did not configure a develop REAL offset.
            tx.execute_batch(
                "ALTER TABLE main.plc_torque_config_table ADD COLUMN torque_offset TEXT;
                 UPDATE main.plc_torque_config_table SET enabled = 0 WHERE enabled <> 0;",
            ).map_err(db_error)?;
        }
        if !has_column(&columns, "updated_time") {
            tx.execute_batch("ALTER TABLE main.plc_torque_config_table ADD COLUMN updated_time TEXT NOT NULL DEFAULT '';")
                .map_err(db_error)?;
        }
    }

    if !table_exists(tx, RULES_TABLE).map_err(db_error)? {
        create_rule_table(tx, RULES_TABLE).map_err(db_error)?;
    } else {
        let columns = table_columns(tx, RULES_TABLE).map_err(db_error)?;
        if !has_current_rule_columns(&columns) {
            if !has_legacy_rule_columns(&columns) {
                return Err(legacy_rule_conflict());
            }
            migrate_legacy_rules(tx)?;
        } else if !has_column(&columns, "updated_time") {
            tx.execute_batch("ALTER TABLE main.torque_rule_table ADD COLUMN updated_time TEXT NOT NULL DEFAULT '';")
                .map_err(db_error)?;
        }
    }
    Ok(())
}

fn migrate_legacy_rules(tx: &Transaction<'_>) -> Result<()> {
    // Both reads see the same rows in the caller's immediate transaction.
    // Check all rows before creating the replacement or dropping the source.
    {
        let mut keys = HashSet::new();
        let mut stmt = tx.prepare(
            "SELECT id, match_type, match_key, torque_value FROM main.torque_rule_table ORDER BY id",
        ).map_err(db_error)?;
        let mut rows = stmt.query([]).map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let id: i64 = row.get(0).map_err(|_| legacy_rule_conflict())?;
            let rule_type: String = row.get(1).map_err(|_| legacy_rule_conflict())?;
            let key: String = row.get(2).map_err(|_| legacy_rule_conflict())?;
            let torque: f64 = row.get(3).map_err(|_| legacy_rule_conflict())?;
            // Validate the same key and REAL value used by the runtime lookup,
            // but keep the stored key and value unchanged when copying rows.
            let lookup_key = key.trim();
            let value_f32 = torque as f32;
            if id <= 0 || !matches!(rule_type.as_str(), "model" | "sn") || lookup_key.is_empty()
                || !value_f32.is_finite() || value_f32 <= 0.0
                || !keys.insert((rule_type, lookup_key.to_owned()))
            {
                return Err(legacy_rule_conflict());
            }
        }
    }
    create_rule_table(tx, "torque_rule_table__migrating").map_err(db_error)?;
    tx.execute_batch(
        "INSERT INTO main.torque_rule_table__migrating
            (id, rule_type, match_value, torque_value, updated_time)
         SELECT id, match_type, match_key, torque_value, ''
         FROM main.torque_rule_table;
         DROP TABLE main.torque_rule_table;
         ALTER TABLE main.torque_rule_table__migrating RENAME TO torque_rule_table;",
    ).map_err(db_error)
}

fn legacy_rule_conflict() -> RpcError {
    ("TORQUE_RULE_CONFLICT", "旧版扭矩规则存在重复或不受支持的记录，请先清理后再保存".into())
}

fn create_rule_table(tx: &Transaction<'_>, table: &str) -> rusqlite::Result<()> {
    tx.execute_batch(&format!(
        "CREATE TABLE main.{table} (
            id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
            rule_type TEXT NOT NULL,
            match_value TEXT NOT NULL,
            torque_value REAL NOT NULL,
            updated_time TEXT NOT NULL DEFAULT '',
            UNIQUE(rule_type, match_value)
        );",
    ))
}

fn table_columns(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    // Only called with the module's fixed table names. A missing table has no rows.
    let mut stmt = conn.prepare(&format!("PRAGMA main.table_info({table})"))?;
    let columns = stmt.query_map([], |row| row.get(1))?;
    columns.collect()
}

fn has_column(columns: &[String], name: &str) -> bool {
    columns.iter().any(|column| column == name)
}

fn updated_time_column(columns: &[String]) -> &'static str {
    if has_column(columns, "updated_time") { "updated_time" } else { "''" }
}

fn has_current_rule_columns(columns: &[String]) -> bool {
    has_column(columns, "rule_type") && has_column(columns, "match_value")
}

fn has_legacy_rule_columns(columns: &[String]) -> bool {
    has_column(columns, "match_type") && has_column(columns, "match_key")
}

fn rule_read_columns(conn: &Connection) -> rusqlite::Result<Option<(&'static str, &'static str, &'static str)>> {
    if !table_exists(conn, RULES_TABLE)? {
        return Ok(None);
    }
    let columns = table_columns(conn, RULES_TABLE)?;
    Ok(if has_current_rule_columns(&columns) {
        Some(("rule_type", "match_value", updated_time_column(&columns)))
    } else if has_legacy_rule_columns(&columns) {
        Some(("match_type", "match_key", "''"))
    } else {
        None
    })
}

fn table_exists(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
}

fn require_plc_exists(tx: &Transaction<'_>, plc_id: i64) -> Result<()> {
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.plc_table WHERE id = ?1)",
            [plc_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !exists {
        return Err(("PLC_PROFILE_NOT_FOUND", "PLC 工位不存在或已删除".into()));
    }
    Ok(())
}

fn parse_plc_id(value: &Value) -> Result<i64> {
    if let Some(id) = value.as_i64().filter(|id| *id > 0) {
        return Ok(id);
    }
    if let Some(text) = value.as_str() {
        if let Some(id) = text
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0 && id.to_string() == text.trim())
        {
            return Ok(id);
        }
    }
    Err(("INVALID_ARGUMENT", "PLC 编号无效".into()))
}

fn parse_positive_i64(value: &Value, message: &'static str) -> Result<i64> {
    value
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(("INVALID_ARGUMENT", message.into()))
}

fn parse_real_offset(raw: &str) -> std::result::Result<u32, String> {
    let trimmed = raw.trim();
    let (byte_part, bit_part) = trimmed.split_once('.').unwrap_or((trimmed, ""));
    if !bit_part.bytes().all(|b| b == b'0') {
        return Err("扭矩 REAL 偏移小数部分必须为 0 或省略".into());
    }
    let byte = byte_part
        .parse::<u32>()
        .map_err(|_| "扭矩偏移地址必须是有效非负整数".to_string())?;
    if torque_range(byte).is_none() {
        return Err("扭矩 REAL 地址超出 S7 DB 范围".into());
    }
    Ok(byte)
}

fn check_no_plc_field_overlap(
    tx: &Transaction<'_>,
    plc_id: i64,
    torque_byte: u32,
    protocol_dir: Option<&Path>,
) -> Result<()> {
    if !table_exists(tx, "plc_field_offset_table").map_err(db_error)? {
        return Ok(());
    }
    let invalid = |detail| ("INVALID_ARGUMENT", detail);
    let develop = database::uses_managed_audio_input(tx).map_err(db_error)?;
    let layout = plc_profile::EditorLayout::load(tx, develop, Some(plc_id), protocol_dir)
        .map_err(invalid)?;
    let offsets = plc_profile::saved_offsets(tx, plc_id, true).map_err(db_error)?;
    layout
        .check_torque(|name| offsets.get(name).map(String::as_str), torque_byte)
        .map_err(invalid)
}

fn db_error(error: impl std::fmt::Display) -> RpcError {
    ("DATABASE_ERROR", error.to_string())
}

fn read_error(error: impl std::fmt::Display) -> String {
    format!("读取 PLC 扭矩配置失败：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct MemoryTorqueIo {
        bytes: BTreeMap<u32, u8>,
        writes: Vec<(u16, u32, Vec<u8>)>,
    }

    impl MemoryTorqueIo {
        fn new() -> Self {
            Self {
                bytes: BTreeMap::new(),
                writes: Vec::new(),
            }
        }
        fn set_real(&mut self, offset: u32, val: f32) {
            for (i, b) in val.to_be_bytes().iter().enumerate() {
                self.bytes.insert(offset + i as u32, *b);
            }
        }
    }

    impl PlcTransport for MemoryTorqueIo {
        fn read_bytes(
            &mut self,
            _db: u16,
            start: u32,
            len: usize,
        ) -> std::result::Result<Vec<u8>, String> {
            Ok((start..start + len as u32)
                .map(|b| *self.bytes.get(&b).unwrap_or(&0))
                .collect())
        }
        fn write_bytes(
            &mut self,
            db: u16,
            start: u32,
            data: &[u8],
        ) -> std::result::Result<(), String> {
            self.writes.push((db, start, data.to_vec()));
            for (i, b) in data.iter().enumerate() {
                self.bytes.insert(start + i as u32, *b);
            }
            Ok(())
        }
        fn write_bit(
            &mut self,
            _db: u16,
            _start: u32,
            _bit: u8,
            _value: bool,
        ) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    fn legacy_torque_fixture() -> (tempfile::TempDir, std::path::PathBuf, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
             CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
             CREATE TABLE plc_table(id INTEGER PRIMARY KEY);
             INSERT INTO plc_table VALUES(5);
             CREATE TABLE plc_torque_config_table (
                plc_id INTEGER NOT NULL PRIMARY KEY, enabled INTEGER NOT NULL DEFAULT 0,
                match_type TEXT NOT NULL DEFAULT 'model', read_db_number INTEGER, read_byte_offset INTEGER,
                write_db_number INTEGER, write_byte_offset INTEGER
             );
             INSERT INTO plc_torque_config_table VALUES (5,1,'model',2,120,3,124);
             CREATE TABLE torque_rule_table (
                id INTEGER NOT NULL PRIMARY KEY, match_type TEXT NOT NULL,
                match_key TEXT NOT NULL, torque_value REAL NOT NULL
             );
             INSERT INTO torque_rule_table VALUES
                (17,'model',' M-100 ',18.5), (21,'sn','SN-999',24.25);",
        ).unwrap();
        (dir, path, db)
    }

    #[test]
    fn legacy_torque_reads_do_not_modify_the_database() {
        let (_dir, path, db) = legacy_torque_fixture();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(enabled_offset(&db, 5).unwrap(), None);
        assert_eq!(FrozenTorqueConfig::load(&db, 5).unwrap(), FrozenTorqueConfig::disabled());
        assert_eq!(config_get(&path, &json!({"plc_id":"5"})).unwrap(), json!({
            "plc_id":"5", "enabled":false, "torque_offset":null, "updated_time":null
        }));
        assert_eq!(rules_list(&path).unwrap(), json!({"rules":[
            {"id":17,"rule_type":"model","match_value":" M-100 ","torque_value":18.5,"updated_time":""},
            {"id":21,"rule_type":"sn","match_value":"SN-999","torque_value":24.25,"updated_time":""}
        ]}));
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn torque_reads_support_new_offsets_with_legacy_rules_and_no_timestamp() {
        let (_dir, path, db) = legacy_torque_fixture();
        db.execute_batch("ALTER TABLE plc_torque_config_table ADD COLUMN torque_offset TEXT;
            UPDATE plc_torque_config_table SET torque_offset='120';
            INSERT INTO torque_rule_table VALUES (9,'sn','SN-999',-1), (10,'other','M-100',2);")
            .unwrap();
        assert_eq!(config_get(&path, &json!({"plc_id":5})).unwrap(), json!({
            "plc_id":"5", "enabled":true, "torque_offset":"120", "updated_time":null
        }));
        let frozen = FrozenTorqueConfig::load(&db, 5).unwrap();
        assert_eq!(frozen.offset, Some(120));
        assert_eq!(lookup_rule(&frozen.rules, "model", Some("M-100")), Some(18.5));
        assert_eq!(lookup_rule(&frozen.rules, "sn", Some("SN-999")), Some(24.25));
        assert_eq!(frozen.rules.len(), 2);
    }

    #[test]
    fn rule_only_migration_disables_legacy_offsets_but_preserves_configured_offsets() {
        for has_offset in [false, true] {
            let (_dir, path, db) = legacy_torque_fixture();
            if has_offset {
                db.execute_batch("ALTER TABLE plc_torque_config_table ADD COLUMN torque_offset TEXT;
                    UPDATE plc_torque_config_table SET torque_offset='120';").unwrap();
            }
            assert_eq!(rule_delete(&path, &json!({"id":21})).unwrap()["deleted"], true);
            let offset = has_offset.then_some(120);
            assert_eq!(enabled_offset(&db, 5).unwrap(), offset);
            let frozen = FrozenTorqueConfig::load(&db, 5).unwrap();
            if has_offset {
                assert!(frozen.enabled);
                assert_eq!(frozen.offset, offset);
            } else {
                assert_eq!(frozen, FrozenTorqueConfig::disabled());
            }
            let config = config_get(&path, &json!({"plc_id":"5"})).unwrap();
            assert_eq!(config["enabled"], has_offset);
            assert_eq!(config["torque_offset"], json!(offset.map(|value| value.to_string())));
        }
    }

    #[test]
    fn invalid_legacy_rules_abort_migration_and_leave_both_tables_unchanged() {
        let mut failures = Vec::new();
        for (id, rule_type, key, torque) in [
            (30, "model", " M-100 ", 30.0), // exact duplicate of id 17
            (25, "model", "M-100", 99.0), // same effective lookup key as id 17
            (30, "other", "Model", 1.0),
            (30, "sn", " \t", 2.0),
            (30, "sn", "Negative", -1.0),
            (30, "sn", "Zero", 0.0),
            (30, "sn", "Infinite", f64::INFINITY),
            (30, "sn", "Overflow", 1e40),
            (30, "sn", "Underflow", 1e-50),
            (0, "sn", "Invalid ID", 1.0),
        ] {
            let (_dir, path, db) = legacy_torque_fixture();
            db.execute("INSERT INTO torque_rule_table VALUES (?1,?2,?3,?4)",
                params![id, rule_type, key, torque]).unwrap();
            let before = std::fs::read(&path).unwrap();

            let attempted = rule_save(&path, &json!({"rule_type":"sn","match_value":"new","torque_value":4}));
            let unchanged = std::fs::read(&path).unwrap() == before;
            if !matches!(&attempted, Err(("TORQUE_RULE_CONFLICT", _))) || !unchanged {
                failures.push((id, rule_type, key, torque, attempted, unchanged));
            }
        }
        assert!(failures.is_empty(), "expected conflict and byte-identical rollback: {failures:?}");
    }

    #[test]
    fn first_rule_save_rejects_padded_lookup_key_and_rolls_back_migration() {
        let (_dir, path, _db) = legacy_torque_fixture();
        let before = std::fs::read(&path).unwrap();
        let error = rule_save(&path, &json!({"rule_type":"model","match_value":"M-100","torque_value":99}))
            .unwrap_err();
        assert_eq!(error.0, "TORQUE_RULE_CONFLICT");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn first_rule_edit_rejects_another_rules_unicode_padded_lookup_key() {
        let (_dir, path, db) = legacy_torque_fixture();
        db.execute(
            "UPDATE torque_rule_table SET match_key=?1 WHERE id=17",
            ["\u{2003}M-100\u{00a0}"],
        ).unwrap();
        let before = std::fs::read(&path).unwrap();
        let error = rule_save(&path, &json!({"id":21,"rule_type":"model","match_value":"M-100","torque_value":99}))
            .unwrap_err();
        assert_eq!(error.0, "TORQUE_RULE_CONFLICT");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn first_rule_edit_can_unpad_its_own_key() {
        let (_dir, path, _db) = legacy_torque_fixture();
        let saved = rule_save(&path, &json!({"id":17,"rule_type":"model","match_value":"M-100","torque_value":99}))
            .unwrap();
        assert_eq!(saved["rule"]["id"], 17);
        assert_eq!(saved["rule"]["match_value"], "M-100");
        assert_eq!(rules_list(&path).unwrap()["rules"][0], saved["rule"]);
    }

    #[test]
    fn each_torque_write_can_upgrade_legacy_tables_without_losing_valid_rules() {
        for first_write in ["config_save", "rule_save", "rule_delete"] {
            let (_dir, path, db) = legacy_torque_fixture();
            db.execute_batch("INSERT INTO torque_rule_table VALUES (25,'model','M-200',99);").unwrap();
            let config = json!({"enabled":true,"torque_offset":"120"});
            let new_rule = json!({"rule_type":"sn","match_value":"SN-new","torque_value":11.25});
            match first_write {
                "config_save" => assert_eq!(config_save(&path, 5, &config, None).unwrap()["saved"], true),
                "rule_save" => assert!(rule_save(&path, &new_rule).unwrap()["rule"]["id"].as_i64().unwrap() > 25),
                _ => assert_eq!(rule_delete(&path, &json!({"id":21})).unwrap()["deleted"], true),
            }
            let rules = rules_list(&path).unwrap();
            assert_eq!(rules["rules"][0], json!({
                "id":17,"rule_type":"model","match_value":" M-100 ","torque_value":18.5,"updated_time":""
            }));
            assert_eq!(rules["rules"][1], json!({
                "id":25,"rule_type":"model","match_value":"M-200","torque_value":99.0,"updated_time":""
            }));
            assert_eq!(rules["rules"].as_array().unwrap().len(), match first_write {
                "config_save" => 3, "rule_save" => 4, _ => 2,
            });
            assert_eq!(db.query_row(
                "SELECT read_byte_offset FROM plc_torque_config_table WHERE plc_id=5", [], |row| row.get::<_, i64>(0)
            ).unwrap(), 120);
            let saved = config_save(&path, 5, &config, None).unwrap();
            assert!(saved["updated_time"].as_str().is_some_and(|time| !time.is_empty()));
            assert_eq!(enabled_offset(&db, 5).unwrap(), Some(120));
            let frozen = FrozenTorqueConfig::load(&db, 5).unwrap();
            assert_eq!(lookup_rule(&frozen.rules, "model", Some("M-100")), Some(18.5));
            assert_eq!(lookup_rule(&frozen.rules, "model", Some("M-200")), Some(99.0));
            assert_eq!(rule_save(&path, &json!({"rule_type":"model","match_value":"M-200","torque_value":12})).unwrap_err().0,
                "TORQUE_RULE_CONFLICT");
        }
    }

    #[test]
    fn torque_reads_leave_uninitialized_schema_untouched_even_during_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.db");
        let mut writer = Connection::open(&path).unwrap();
        writer.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
             CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
             CREATE TABLE plc_table(id INTEGER PRIMARY KEY);
             INSERT INTO plc_table VALUES(5);",
        ).unwrap();
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert_eq!(config_get(&path, &json!({"plc_id":"5"})).unwrap(), json!({
            "plc_id":"5", "enabled":false, "torque_offset":null, "updated_time":null
        }));
        assert_eq!(config_get(&path, &json!({"plc_id":"6"})).unwrap_err().0, "PLC_PROFILE_NOT_FOUND");
        assert_eq!(rules_list(&path).unwrap(), json!({"rules":[]}));
        tx.commit().unwrap();
        assert!(!table_exists(&writer, CONFIG_TABLE).unwrap());
        assert!(!table_exists(&writer, RULES_TABLE).unwrap());
        let read = database::open_configuration(&path, true).unwrap();
        assert_eq!(read.pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0)).unwrap(), 75);
        config_save(&path, 5, &json!({"enabled":true,"torque_offset":"120"}), None).unwrap();
        rule_save(&path, &json!({"rule_type":"sn","match_value":"SN-999","torque_value":24.25})).unwrap();
        assert_eq!(config_get(&path, &json!({"plc_id":"5"})).unwrap()["torque_offset"], "120");
        assert_eq!(rules_list(&path).unwrap()["rules"][0]["match_value"], "SN-999");
    }

    #[test]
    fn torque_read_zero_prefers_sn_rule_writes_back_and_handles_nonzero_and_unmatched() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cfg.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
                 CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT);
                 CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER);
                 CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
                 CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
                 CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT);
                 CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY, start_signal_offset TEXT);
                 INSERT INTO plc_table VALUES(5,'Station A','127.0.0.1');
                 INSERT INTO plc_field_offset_table VALUES(5,'0.0');",
            )
            .unwrap();
        }
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "ALTER TABLE plc_field_offset_table ADD COLUMN sn_code_offset TEXT;
            ALTER TABLE plc_field_offset_table ADD COLUMN product_model_offset TEXT;
            ALTER TABLE plc_field_offset_table ADD COLUMN rotation_speed_offset TEXT;
            ALTER TABLE plc_field_offset_table ADD COLUMN res_score_offset TEXT;
            UPDATE plc_field_offset_table SET sn_code_offset='62.0', product_model_offset='80.0',
                rotation_speed_offset='20.0', res_score_offset='28.0';",
        )
        .unwrap();
        for (offset, field) in [
            ("0", "start_signal_offset"),
            ("21", "rotation_speed_offset"),
            ("22", "rotation_speed_offset"),
            ("23", "rotation_speed_offset"),
            ("29", "res_score_offset"),
            ("70", "sn_code_offset"),
            ("90", "product_model_offset"),
        ] {
            let error = config_save(
                &db_path,
                5,
                &json!({"plc_id":"5","enabled":true,"torque_offset":offset}),
                None,
            )
            .unwrap_err();
            assert_eq!(error.0, "INVALID_ARGUMENT");
            assert!(
                error.1.contains(field) && error.1.contains("重叠"),
                "{error:?}"
            );
            config_save(
                &db_path,
                5,
                &json!({"plc_id":"5","enabled":false,"torque_offset":offset}),
                None,
            )
            .unwrap();
        }
        for id in [json!("5"), json!(" 5 \t"), json!(5)] {
            let params = json!({"plc_id":id,"enabled":true,"torque_offset":"120"});
            let plc_id = config_save_plc_id(&params).unwrap();
            let saved = config_save(&db_path, plc_id, &params, None).unwrap();
            assert_eq!(saved["plc_id"], "5");
        }
        rule_save(
            &db_path,
            &json!({"rule_type":"model","match_value":"M-100","torque_value":18.5}),
        )
        .unwrap();
        rule_save(
            &db_path,
            &json!({"rule_type":"sn","match_value":"SN-999","torque_value":24.25}),
        )
        .unwrap();

        let conn = Connection::open(&db_path).unwrap();
        let frozen = FrozenTorqueConfig::load(&conn, 5).unwrap();
        assert!(frozen.is_configured());
        assert_eq!(frozen.offset, Some(120));

        // 1. Non-zero PLC torque returns direct read without writeback.
        let mut io = MemoryTorqueIo::new();
        io.set_real(120, 31.75);
        let direct = resolve_torque(&mut io, 1, &frozen, Some("SN-999"), Some("M-100")).unwrap();
        assert_eq!(direct.value, Some(31.75));
        assert_eq!(direct.source.as_deref(), Some("plc"));
        assert_eq!(direct.status.as_deref(), Some("ok"));
        assert!(io.writes.is_empty());

        // 2. Zero PLC torque prefers SN rule over model rule and writes REAL back to S7 DB.
        io.set_real(120, 0.0);
        let sn_matched =
            resolve_torque(&mut io, 1, &frozen, Some("SN-999"), Some("M-100")).unwrap();
        assert_eq!(sn_matched.value, Some(24.25));
        assert_eq!(sn_matched.source.as_deref(), Some("rule_writeback"));
        assert_eq!(sn_matched.status.as_deref(), Some("ok"));
        assert_eq!(io.writes, vec![(1, 120, 24.25_f32.to_be_bytes().to_vec())]);

        // 3. Zero PLC torque falls back to model rule when SN has no rule.
        io.writes.clear();
        io.set_real(120, 0.0);
        let model_matched =
            resolve_torque(&mut io, 1, &frozen, Some("SN-OTHER"), Some("M-100")).unwrap();
        assert_eq!(model_matched.value, Some(18.5));
        assert_eq!(model_matched.source.as_deref(), Some("rule_writeback"));

        // 4. Zero PLC torque with no matching rule stays unmatched without writes.
        io.writes.clear();
        io.set_real(120, 0.0);
        let unmatched = resolve_torque(&mut io, 1, &frozen, Some("NO"), Some("NO")).unwrap();
        assert_eq!(unmatched.value, Some(0.0));
        assert_eq!(unmatched.source.as_deref(), Some("plc_zero"));
        assert_eq!(unmatched.status.as_deref(), Some("unmatched"));
        assert!(io.writes.is_empty());

        // 5. Cleanup when PLC deleted removes torque config row.
        let mut conn = Connection::open(&db_path).unwrap();
        let tx = conn.transaction().unwrap();
        delete_for_plc(&tx, 5).unwrap();
        tx.commit().unwrap();
        let cleared = FrozenTorqueConfig::load(&conn, 5).unwrap();
        assert!(!cleared.is_configured());
    }
}
