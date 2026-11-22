//! Narrow writes to the legacy physical-channel row. The caller owns the
//! transaction, checks the revision and validates the edited domain fields.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params_from_iter, types::Value as SqlValue, Transaction};
use serde_json::{Map, Value};

use crate::legacy_channel::normalize_channel;

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

pub fn columns(tx: &Transaction<'_>) -> Result<BTreeSet<String>> {
    let mut statement = tx
        .prepare("PRAGMA main.table_info(channel_config_table)")
        .map_err(db_error)?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_error)?;
    rows.collect::<rusqlite::Result<_>>().map_err(db_error)
}

pub fn write_fields(
    tx: &Transaction<'_>,
    config_id: i64,
    channel_index: u16,
    row_id: Option<i64>,
    columns: &BTreeSet<String>,
    fields: &[(&str, SqlValue)],
) -> Result<()> {
    if fields.is_empty()
        || fields.iter().any(|(name, _)| {
            matches!(*name, "channel_config_id" | "config_id" | "channel_index")
                || !columns.contains(*name)
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        })
    {
        return Err(("INVALID_SCHEMA", "旧库缺少可写的通道配置字段".into()));
    }
    let before = tx.total_changes();
    let changed = if let Some(row_id) = row_id {
        let assignments = fields
            .iter()
            .map(|(name, _)| format!("\"{name}\"=?"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "UPDATE OR ABORT main.channel_config_table SET {assignments} WHERE channel_config_id=? AND config_id=? AND channel_index=?"
        );
        let identity = [
            row_id.into(),
            config_id.into(),
            i64::from(channel_index).into(),
        ];
        tx.execute(
            &sql,
            params_from_iter(fields.iter().map(|(_, value)| value).chain(&identity)),
        )
        .map_err(db_error)?
    } else {
        insert_channel(tx, config_id, channel_index, columns, fields)?
    };
    if changed != 1 || tx.total_changes().checked_sub(before) != Some(1) {
        return Err((
            "UNEXPECTED_SIDE_EFFECT",
            "通道保存包含额外数据库修改".into(),
        ));
    }
    Ok(())
}

fn insert_channel(
    tx: &Transaction<'_>,
    config_id: i64,
    channel_index: u16,
    columns: &BTreeSet<String>,
    edited: &[(&str, SqlValue)],
) -> Result<usize> {
    // The legacy model supplies defaults in Peewee rather than SQL.
    let defaults =
        normalize_channel(&Map::new()).map_err(|error| ("INVALID_SCHEMA", error.into()))?;
    let mut fields: BTreeMap<&str, SqlValue> = BTreeMap::from([
        ("config_id", config_id.into()),
        ("channel_index", i64::from(channel_index).into()),
    ]);
    for (field, value) in defaults.as_object().expect("normalized channel object") {
        if field != "channel_index" && columns.contains(field.as_str()) {
            fields.insert(field, sql_value(value)?);
        }
    }
    fields.extend(edited.iter().map(|(field, value)| (*field, value.clone())));
    let names = fields
        .keys()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; fields.len()].join(",");
    tx.execute(
        &format!(
            "INSERT OR ABORT INTO main.channel_config_table ({names}) VALUES ({placeholders})"
        ),
        params_from_iter(fields.values()),
    )
    .map_err(db_error)
}

pub fn sql_value(value: &Value) -> Result<SqlValue> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => i64::from(*value).into(),
        Value::Number(value) => match value.as_i64() {
            Some(value) => value.into(),
            None => value
                .as_f64()
                .ok_or_else(|| ("INVALID_ARGUMENT", "通道配置数值无效".into()))?
                .into(),
        },
        Value::String(value) => value.clone().into(),
        Value::Array(_) | Value::Object(_) => {
            serde_json::to_string(value).map_err(db_error)?.into()
        }
    })
}

fn db_error(error: impl std::fmt::Display) -> Error {
    ("DATABASE_ERROR", format!("写入通道配置失败（{error}）"))
}
