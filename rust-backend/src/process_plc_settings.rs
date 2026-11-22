//! Read and edit the legacy singleton without taking ownership of its PLC link.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{
    params_from_iter,
    types::{Value as SqlValue, ValueRef},
    Connection, OptionalExtension, TransactionBehavior,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{database, plc_profile::ConnectionSettings};

pub(crate) type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

pub(crate) const FIELDS: [&str; 13] = [
    "load_cw_scan_offset",
    "load_cw_load_offset",
    "load_pause_offset",
    "load_ccw_scan_offset",
    "load_ccw_load_offset",
    "load_to_noload_waiting_time_offset",
    "switch_sound_cw_1_offset",
    "switch_sound_ccw_1_offset",
    "switch_sound_cw_2_offset",
    "switch_sound_ccw_2_offset",
    "noload_cw_offset",
    "noload_pause_offset",
    "noload_ccw_offset",
];
const CONNECTION_FIELDS: [&str; 3] = [
    "process_ip",
    "process_db_number",
    "process_reconnect_interval_ms",
];
const TABLE: &str = "plc_process_param_offset_table";
const MAX_FIELD_BYTES: usize = 4096;
// S7 uses a 24-bit bit address, and all four bytes of a REAL must fit.
const LAST_REAL_START: u32 = 0x1f_ffff - 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Profile {
    pub(crate) connection: ConnectionSettings,
    pub(crate) db: u16,
    pub(crate) offsets: Vec<(&'static str, u32)>,
}

#[derive(Debug)]
pub(crate) struct Snapshot {
    pub(crate) revision: String,
    pub(crate) profile: std::result::Result<Option<Profile>, String>,
    values: Settings,
    rowid_column: Option<&'static str>,
    rowid: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Cell {
    Null,
    Text(String),
    Invalid,
}

impl Cell {
    fn text(&self) -> &str {
        match self {
            Self::Text(value) => value,
            _ => "",
        }
    }

    fn sql_value(&self) -> SqlValue {
        match self {
            Self::Null => SqlValue::Null,
            Self::Text(text) => SqlValue::Text(text.clone()),
            Self::Invalid => unreachable!("only validated settings are written"),
        }
    }
}

type Settings = BTreeMap<&'static str, Cell>;

impl Snapshot {
    pub(crate) fn wire(&self) -> Value {
        let offsets = FIELDS
            .iter()
            .map(|&name| (name.to_owned(), json!(self.values[name].text())))
            .collect::<Map<_, _>>();
        let mut response = json!({
            "revision":self.revision,
            "settings":{
                "process_ip":self.values["process_ip"].text(),
                "process_db_number":self.values["process_db_number"].text(),
                "process_reconnect_interval_ms":self.values["process_reconnect_interval_ms"].text(),
                "offsets":offsets,
            },
        });
        if let Err(detail) = &self.profile {
            response["detail"] = json!(detail);
        }
        response
    }
}

pub(crate) fn inspect(db_path: &Path) -> Result<Snapshot> {
    let conn = database::open_device_settings(db_path, true).map_err(db_error)?;
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let snapshot = read_snapshot(&tx)?;
    tx.commit().map_err(db_error)?;
    Ok(snapshot)
}

pub(crate) fn save(db_path: &Path, revision: &str, settings: &Value) -> Result<(Snapshot, bool)> {
    let mut conn = database::open_device_settings(db_path, false).map_err(db_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let before = read_snapshot(&tx)?;
    if revision != before.revision {
        return Err((
            "STALE_PROCESS_PLC",
            "工艺 PLC 设置已变化，请重新读取后保存".into(),
        ));
    }
    let desired = apply_patch(&before.values, settings)?;
    profile(&desired).map_err(invalid)?;
    if desired == before.values {
        tx.commit().map_err(db_error)?;
        return Ok((before, false));
    }

    if before.rowid_column.is_none() {
        let definitions = field_names()
            .map(|field| format!("{field} TEXT"))
            .collect::<Vec<_>>();
        tx.execute_batch(&format!(
            "CREATE TABLE main.{TABLE} ({})",
            definitions.join(",")
        ))
        .map_err(db_error)?;
    }
    let changes_before = tx.total_changes();
    let changed = if let Some(rowid) = before.rowid {
        let column = before.rowid_column.expect("a read row has a rowid column");
        let updates = field_names()
            .filter(|field| desired[*field] != before.values[*field])
            .collect::<Vec<_>>();
        let assignments = updates
            .iter()
            .map(|name| format!("{name}=?"))
            .collect::<Vec<_>>()
            .join(",");
        let values = updates
            .iter()
            .map(|name| desired[*name].sql_value())
            .chain(std::iter::once(SqlValue::Integer(rowid)));
        tx.execute(
            &format!("UPDATE OR ABORT main.{TABLE} SET {assignments} WHERE {column}=?"),
            params_from_iter(values),
        )
    } else {
        let fields = field_names().collect::<Vec<_>>();
        let placeholders = vec!["?"; fields.len()].join(",");
        tx.execute(
            &format!(
                "INSERT OR ABORT INTO main.{TABLE} ({}) VALUES ({placeholders})",
                fields.join(",")
            ),
            params_from_iter(fields.iter().map(|name| desired[*name].sql_value())),
        )
    }
    .map_err(db_error)?;
    if changed != 1 || tx.total_changes().checked_sub(changes_before) != Some(1) {
        return Err(unexpected_change());
    }
    let after = read_snapshot(&tx)?;
    if after.values != desired
        || after.rowid.is_none()
        || before.rowid.is_some_and(|id| after.rowid != Some(id))
    {
        return Err(unexpected_change());
    }
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("工艺 PLC 设置提交结果待核对（{error}）"),
        )
    })?;
    Ok((after, true))
}

fn field_names() -> impl Iterator<Item = &'static str> {
    CONNECTION_FIELDS.into_iter().chain(FIELDS)
}

fn read_snapshot(conn: &Connection) -> Result<Snapshot> {
    let mut hash = Sha256::new();
    hash.update(b"jingchen-process-plc-v1\0");
    let rowid_column = table_rowid(conn, &mut hash)?;
    let mut values = field_names()
        .map(|name| (name, Cell::Null))
        .collect::<Settings>();
    let mut rowid = None;
    if let Some(column) = rowid_column {
        let fields = field_names().collect::<Vec<_>>();
        let mut statement = conn
            .prepare(&format!(
                "SELECT {column},{} FROM main.{TABLE} LIMIT 2",
                fields.join(",")
            ))
            .map_err(db_error)?;
        let mut rows = statement.query([]).map_err(db_error)?;
        if let Some(row) = rows.next().map_err(db_error)? {
            let id: i64 = row.get(0).map_err(db_error)?;
            rowid = Some(id);
            hash.update([1]);
            hash.update(id.to_le_bytes());
            for (index, &field) in fields.iter().enumerate() {
                let raw = row.get_ref(index + 1).map_err(db_error)?;
                hash_cell(&mut hash, raw);
                let cell = match raw {
                    ValueRef::Null => Cell::Null,
                    ValueRef::Text(bytes) if bytes.len() <= MAX_FIELD_BYTES => {
                        std::str::from_utf8(bytes)
                            .map(|text| Cell::Text(text.to_owned()))
                            .unwrap_or(Cell::Invalid)
                    }
                    _ => Cell::Invalid,
                };
                values.insert(field, cell);
            }
            if rows.next().map_err(db_error)?.is_some() {
                return Err(invalid_schema(
                    "工艺 PLC 设置表存在多行记录，无法确定唯一配置",
                ));
            }
        } else {
            hash.update([0]);
        }
    }
    Ok(Snapshot {
        revision: format!("{:x}", hash.finalize()),
        profile: profile(&values),
        values,
        rowid_column,
        rowid,
    })
}

fn table_rowid(conn: &Connection, hash: &mut Sha256) -> Result<Option<&'static str>> {
    let schema: Option<(String, bool)> = conn
        .query_row(
            "SELECT type, wr FROM pragma_table_list(?1) WHERE schema='main' AND name=?1 COLLATE NOCASE",
            [TABLE],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((kind, without_rowid)) = schema else {
        hash.update([0]);
        return Ok(None);
    };
    if kind != "table" || without_rowid {
        return Err(invalid_schema("工艺 PLC 设置需要普通 SQLite 行号表"));
    }
    let mut statement = conn
        .prepare("SELECT name,type,\"notnull\",pk,hidden FROM pragma_table_xinfo(?1,'main')")
        .map_err(db_error)?;
    let columns = statement
        .query_map([TABLE], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .map_err(db_error)?
        .map(|row| {
            row.map(|(name, kind, nonnull, pk, hidden)| {
                (name.to_ascii_lowercase(), (kind, nonnull, pk, hidden))
            })
        })
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()
        .map_err(db_error)?;
    for field in field_names() {
        if !columns
            .get(field)
            .is_some_and(|(kind, nonnull, pk, hidden)| {
                kind.eq_ignore_ascii_case("TEXT") && !*nonnull && *pk == 0 && *hidden == 0
            })
        {
            return Err(invalid_schema(format!(
                "工艺 PLC 设置字段 {field} 缺失或结构无效"
            )));
        }
    }
    let rowid = ["rowid", "_rowid_", "oid"]
        .into_iter()
        .find(|name| !columns.contains_key(*name))
        .ok_or_else(|| invalid_schema("工艺 PLC 设置表的 SQLite 行号被列名遮盖"))?;
    let (root, sql): (i64, String) = conn.query_row(
        "SELECT rootpage,sql FROM main.sqlite_schema WHERE name=?1 COLLATE NOCASE AND type='table'",
        [TABLE],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).map_err(db_error)?;
    hash.update([1]);
    hash.update(root.to_le_bytes());
    hash.update((sql.len() as u64).to_le_bytes());
    hash.update(sql.as_bytes());
    Ok(Some(rowid))
}

fn hash_cell(hash: &mut Sha256, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => hash.update([0]),
        ValueRef::Integer(n) => {
            hash.update([1]);
            hash.update(n.to_le_bytes());
        }
        ValueRef::Real(n) => {
            hash.update([2]);
            hash.update(n.to_bits().to_le_bytes());
        }
        ValueRef::Text(data) | ValueRef::Blob(data) => {
            hash.update([if matches!(value, ValueRef::Text(_)) {
                3
            } else {
                4
            }]);
            hash.update((data.len() as u64).to_le_bytes());
            hash.update(data);
        }
    }
}

fn apply_patch(current: &Settings, value: &Value) -> Result<Settings> {
    let incoming = value
        .as_object()
        .ok_or_else(|| invalid("工艺 PLC 设置必须是对象"))?;
    let mut result = current.clone();
    for (field, value) in incoming {
        if field == "offsets" {
            for (name, offset) in value
                .as_object()
                .ok_or_else(|| invalid("工艺参数偏移必须是对象"))?
            {
                let key = FIELDS
                    .into_iter()
                    .find(|&key| key == name.as_str())
                    .ok_or_else(|| invalid(format!("未知工艺参数偏移字段 {name}")))?;
                store_field(&mut result, key, offset)?;
            }
        } else {
            let key = CONNECTION_FIELDS
                .into_iter()
                .find(|&key| key == field.as_str())
                .ok_or_else(|| invalid(format!("未知工艺 PLC 设置字段 {field}")))?;
            store_field(&mut result, key, value)?;
        }
    }
    Ok(result)
}

fn store_field(settings: &mut Settings, field: &'static str, value: &Value) -> Result<()> {
    let text = value
        .as_str()
        .filter(|text| text.len() <= MAX_FIELD_BYTES && !text.contains('\0'))
        .ok_or_else(|| invalid(format!("工艺 PLC 字段 {field} 必须是有效文本")))?;
    let current = &settings[field];
    if current != &Cell::Invalid && current.text() == text {
        return Ok(());
    }
    let trimmed = text.trim();
    let cell = if trimmed.is_empty() {
        Cell::Null
    } else {
        Cell::Text(trimmed.to_owned())
    };
    settings.insert(field, cell);
    Ok(())
}

fn profile(values: &Settings) -> std::result::Result<Option<Profile>, String> {
    if let Some(field) = field_names().find(|field| values[*field] == Cell::Invalid) {
        return Err(format!("工艺 PLC 字段 {field} 无法读取，请重新填写"));
    }
    if values.values().all(|value| value.text().trim().is_empty()) {
        return Ok(None);
    }
    let db = values["process_db_number"]
        .text()
        .trim()
        .parse::<u16>()
        .map_err(|_| "工艺 PLC 数据块号必须为 0 至 65535 的整数")?;
    let reconnect = values["process_reconnect_interval_ms"]
        .text()
        .trim()
        .parse::<i64>()
        .map_err(|_| "工艺 PLC 重连间隔必须为正整数毫秒")?;
    let connection = ConnectionSettings::parse(
        values["process_ip"].text(),
        0,
        1,
        i64::from(db),
        1000,
        reconnect,
    )?;
    let mut offsets = Vec::new();
    for name in FIELDS {
        let text = values[name].text().trim();
        if text.is_empty() {
            continue;
        }
        let byte = real_address(text).ok_or_else(|| {
            format!("工艺参数 {name} 的 REAL 偏移无效，须为整字节地址或以 .0 结尾")
        })?;
        offsets.push((name, byte));
    }
    Ok(Some(Profile {
        connection,
        db,
        offsets,
    }))
}

fn real_address(value: &str) -> Option<u32> {
    let bytes = match value.split_once('.') {
        Some((bytes, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|byte| byte == b'0') =>
        {
            bytes
        }
        Some(_) => return None,
        None => value,
    };
    if bytes.is_empty() || !bytes.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    bytes.parse().ok().filter(|&byte| byte <= LAST_REAL_START)
}

fn invalid(message: impl Into<String>) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}

fn invalid_schema(message: impl Into<String>) -> RpcError {
    ("INVALID_SCHEMA", message.into())
}

fn db_error(error: impl std::fmt::Display) -> RpcError {
    (
        "DATABASE_ERROR",
        format!("无法读取或保存工艺 PLC 设置（{error}）"),
    )
}

fn unexpected_change() -> RpcError {
    (
        "INVALID_SCHEMA",
        "工艺 PLC 设置保存产生意外变更，事务已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn legacy_table(conn: &Connection, extra_columns: &str) {
        let fields = field_names()
            .map(|field| format!("{field} TEXT"))
            .collect::<Vec<_>>()
            .join(",");
        conn.execute_batch(&format!("CREATE TABLE {TABLE} ({fields}{extra_columns})"))
            .unwrap();
    }

    fn table_exists(conn: &Connection) -> bool {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name=?1)",
            [TABLE],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn blank_storage_is_read_only_until_first_configured_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("test.db");
        let conn = Connection::open(&path).unwrap();

        let missing = inspect(&path).unwrap();
        assert_eq!(missing.profile, Ok(None));
        let wire = missing.wire();
        assert_eq!(wire["settings"]["process_ip"], "");
        let offsets = wire["settings"]["offsets"].as_object().unwrap();
        assert_eq!(offsets.len(), FIELDS.len());
        assert!(offsets.values().all(|value| value.as_str() == Some("")));
        let (unchanged, changed) = save(&path, &missing.revision, &json!({})).unwrap();
        assert!(!changed);
        assert_eq!(unchanged.revision, missing.revision);
        assert!(!table_exists(&conn));

        let (saved, changed) = save(
            &path,
            &missing.revision,
            &json!({
                "process_ip":"127.0.0.1:1102",
                "process_db_number":"65535",
                "process_reconnect_interval_ms":"2500",
                "offsets":{"load_cw_scan_offset":"0.00","load_cw_load_offset":"12",
                    "load_pause_offset":""},
            }),
        )
        .unwrap();
        assert!(changed);
        assert!(table_exists(&conn));
        assert!(!saved.wire().as_object().unwrap().contains_key("detail"));
        let profile = saved.profile.unwrap().unwrap();
        assert_eq!(profile.connection.endpoint.port(), 1102);
        assert_eq!((profile.connection.rack, profile.connection.slot), (0, 1));
        assert_eq!(profile.connection.reconnect, Duration::from_millis(2500));
        assert_eq!(profile.db, u16::MAX);
        assert_eq!(profile.offsets, vec![(FIELDS[0], 0), (FIELDS[1], 12)]);
        let column_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info(?1)
                 WHERE type='TEXT' AND \"notnull\"=0 AND pk=0",
                [TABLE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(column_count, 16);
        assert_eq!(inspect(&path).unwrap().revision, saved.revision);
        assert_eq!(
            save(&path, &missing.revision, &json!({})).unwrap_err().0,
            "STALE_PROCESS_PLC"
        );
    }

    #[test]
    fn partial_legacy_update_preserves_the_exact_row_and_unknown_columns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("test.db");
        let conn = Connection::open(&path).unwrap();
        legacy_table(&conn, ",rowid TEXT,note BLOB");
        conn.execute_batch(&format!(
            "INSERT INTO {TABLE}
            (_rowid_,rowid,note,process_ip,process_db_number,process_reconnect_interval_ms,
             load_cw_scan_offset,load_cw_load_offset)
             VALUES (42,'old-row',X'00FF',' 192.0.2.9 ','001','3000','004.0','12.00');"
        ))
        .unwrap();
        let before = inspect(&path).unwrap();
        assert_eq!(
            before.wire()["settings"]["process_ip"].as_str(),
            Some(" 192.0.2.9 ")
        );
        let patch = json!({
            "offsets":{"load_cw_scan_offset":"","noload_pause_offset":"20.0"},
        });
        let (saved, changed) = save(&path, &before.revision, &patch).unwrap();
        assert!(changed);
        let identity: (i64, String, Vec<u8>) = conn
            .query_row(
                &format!("SELECT _rowid_,rowid,note FROM {TABLE}"),
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(identity, (42, "old-row".into(), vec![0, 255]));
        let wire = saved.wire();
        assert_eq!(wire["settings"]["process_db_number"], "001");
        assert_eq!(wire["settings"]["offsets"]["load_cw_load_offset"], "12.00");
        assert_eq!(wire["settings"]["offsets"]["load_cw_scan_offset"], "");
        assert_eq!(
            saved.profile.unwrap().unwrap().offsets,
            vec![(FIELDS[1], 12), (FIELDS[11], 20)]
        );
        let (unchanged, changed) = save(&path, &saved.revision, &patch).unwrap();
        assert!(!changed);
        assert_eq!(unchanged.revision, saved.revision);
    }

    #[test]
    fn fractional_legacy_offsets_are_readable_and_need_explicit_repair() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("test.db");
        let conn = Connection::open(&path).unwrap();
        legacy_table(&conn, "");
        let empty_table = inspect(&path).unwrap();
        conn.execute_batch(&format!("INSERT INTO {TABLE} DEFAULT VALUES"))
            .unwrap();
        let empty_row = inspect(&path).unwrap();
        assert_eq!(empty_row.profile, Ok(None));
        assert_ne!(empty_table.revision, empty_row.revision);

        conn.execute_batch(&format!(
            "UPDATE {TABLE} SET process_ip='10.20.30.40',process_db_number='0',
             process_reconnect_interval_ms='3000',load_pause_offset='9.7';"
        ))
        .unwrap();
        let before = inspect(&path).unwrap();
        assert!(before.profile.is_err());
        assert!(before.wire()["detail"].is_string());
        assert_eq!(
            before.wire()["settings"]["offsets"]["load_pause_offset"],
            "9.7"
        );
        for bad in ["9.7", "9.01", "-1", "1.", ".0", "2097149"] {
            assert_eq!(
                save(
                    &path,
                    &before.revision,
                    &json!({"offsets":{"load_pause_offset":bad}}),
                )
                .unwrap_err()
                .0,
                "INVALID_ARGUMENT"
            );
        }
        assert_eq!(inspect(&path).unwrap().revision, before.revision);
        let (repaired, changed) = save(
            &path,
            &before.revision,
            &json!({"offsets":{"load_pause_offset":"9.00"}}),
        )
        .unwrap();
        assert!(changed);
        assert_eq!(
            repaired.profile.unwrap().unwrap().offsets,
            vec![(FIELDS[2], 9)]
        );
        assert_eq!(
            real_address(&LAST_REAL_START.to_string()),
            Some(LAST_REAL_START)
        );
    }

    #[test]
    fn rejects_ambiguous_rows_and_rolls_back_side_effects() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("test.db");
        let conn = Connection::open(&path).unwrap();
        legacy_table(&conn, "");
        conn.execute_batch(&format!(
            "INSERT INTO {TABLE} DEFAULT VALUES;
             CREATE TABLE sentinel (value TEXT);
             CREATE TRIGGER unexpected AFTER UPDATE ON {TABLE}
             BEGIN INSERT INTO sentinel VALUES ('changed'); END;"
        ))
        .unwrap();
        let before = inspect(&path).unwrap();
        let patch = json!({
            "process_ip":"127.0.0.1","process_db_number":"1","process_reconnect_interval_ms":"3000",
        });
        assert_eq!(
            save(&path, &before.revision, &patch).unwrap_err().0,
            "INVALID_SCHEMA"
        );
        let count: i64 = conn
            .query_row("SELECT count(*) FROM sentinel", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        assert_eq!(inspect(&path).unwrap().revision, before.revision);

        conn.execute_batch(&format!("INSERT INTO {TABLE} DEFAULT VALUES"))
            .unwrap();
        assert_eq!(inspect(&path).unwrap_err().0, "INVALID_SCHEMA");
        assert_eq!(
            save(&path, &before.revision, &patch).unwrap_err().0,
            "INVALID_SCHEMA"
        );
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {TABLE}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
    }
}
