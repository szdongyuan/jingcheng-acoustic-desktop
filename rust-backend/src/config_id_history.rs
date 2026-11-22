//! Configuration IDs retired by a committed deletion. Legacy SQLite tables
//! may reuse their largest rowid without an AUTOINCREMENT sequence.

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::Value;
use std::collections::BTreeMap;

const TABLE: &str = "jingchen_config_id_history_v1";
const TABLE_SQL: &str = "CREATE TABLE jingchen_config_id_history_v1(config_id INTEGER PRIMARY KEY, generation TEXT NOT NULL)";
const CREATE_SQL: &str = "CREATE TABLE main.jingchen_config_id_history_v1(config_id INTEGER PRIMARY KEY, generation TEXT NOT NULL)";
const INVALID_SCHEMA: &str = "配置 ID 退役记录的数据库结构不兼容";
pub const CONFIG_SELECTION_CHANGED: &str = "CONFIG_SELECTION_CHANGED";

type SelectionError = (&'static str, String);

pub struct ConfigIdHistory<'db> {
    conn: &'db Connection,
    installed: bool,
}

impl<'db> ConfigIdHistory<'db> {
    /// Use the same read transaction as the corresponding configuration rows.
    pub fn read(conn: &'db Connection) -> Result<Self, String> {
        let compatible: Option<bool> = conn
            .query_row(
                "SELECT type='table' AND name=?1 AND sql=?2
                        AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema
                            WHERE tbl_name=?1 COLLATE NOCASE AND type IN ('trigger','index'))
                        AND NOT EXISTS(SELECT 1 FROM temp.sqlite_schema
                            WHERE tbl_name=?1 COLLATE NOCASE AND type='trigger')
                 FROM main.sqlite_schema
                 WHERE name=?1 COLLATE NOCASE AND type IN ('table','view')",
                params![TABLE, TABLE_SQL],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        if compatible == Some(false) {
            return Err(INVALID_SCHEMA.into());
        }
        Ok(Self {
            conn,
            installed: compatible == Some(true),
        })
    }

    pub fn generation(&self, config_id: i64) -> Result<Option<String>, String> {
        if !self.installed {
            return Ok(None);
        }
        let value: Option<Option<String>> = self
            .conn
            .prepare_cached(
                "SELECT CASE WHEN typeof(generation)='text'
                             AND length(CAST(generation AS BLOB))=32 THEN generation END
                 FROM main.jingchen_config_id_history_v1 WHERE config_id=?1",
            )
            .map_err(db_error)?
            .query_row([config_id], |row| row.get(0))
            .optional()
            .map_err(db_error)?;
        match value {
            None => Ok(None),
            Some(Some(value)) if is_generation(&value) => Ok(Some(value)),
            _ => Err(format!("配置 ID {config_id} 的退役标记无效")),
        }
    }

    fn highest_retired_id(&self) -> Result<Option<i64>, String> {
        if !self.installed {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT max(config_id) FROM main.jingchen_config_id_history_v1",
                [],
                |row| row.get(0),
            )
            .map_err(db_error)
    }
}

pub fn is_generation(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The selected row incarnations sent by the workorder UI or frozen at arm.
#[derive(Debug, PartialEq, Eq)]
pub struct SelectionGenerations(BTreeMap<i64, Option<String>>);

impl SelectionGenerations {
    /// Omitting the field is the older RPC. A supplied witness covers every
    /// selected ID, including explicit null for IDs never retired.
    pub fn parse(params: &Value, ids: &[i64]) -> Result<Option<Self>, SelectionError> {
        let Some(value) = params.get("config_generations") else {
            return Ok(None);
        };
        let invalid = || {
            (
                "INVALID_ARGUMENT",
                "配置代次必须与本次选择的配置 ID 一一对应".into(),
            )
        };
        let values = value
            .as_object()
            .filter(|values| values.len() == ids.len())
            .ok_or_else(invalid)?;
        let mut selections = BTreeMap::new();
        for &id in ids {
            let generation = match values.get(&id.to_string()) {
                Some(Value::Null) => None,
                Some(Value::String(value)) if is_generation(value) => Some(value.clone()),
                _ => return Err(invalid()),
            };
            if selections.insert(id, generation).is_some() {
                return Err(invalid());
            }
        }
        Ok(Some(Self(selections)))
    }

    /// Pin these markers to the transaction used to read the same config rows.
    pub fn read(conn: &Connection, ids: &[i64]) -> Result<Self, SelectionError> {
        Self::read_ids(conn, ids.iter().copied())
    }

    fn read_ids(
        conn: &Connection,
        ids: impl IntoIterator<Item = i64>,
    ) -> Result<Self, SelectionError> {
        let map_error = |error| ("CONFIG_SNAPSHOT_ERROR", error);
        let history = ConfigIdHistory::read(conn).map_err(map_error)?;
        let mut generations = BTreeMap::new();
        for id in ids {
            generations.insert(id, history.generation(id).map_err(map_error)?);
        }
        Ok(Self(generations))
    }

    pub fn verify(&self, conn: &Connection) -> Result<(), SelectionError> {
        let current = Self::read_ids(conn, self.0.keys().copied())?;
        self.verify_matches(&current)
    }

    /// A manual start may validate just the first selected slot of a larger arm.
    pub fn verify_matches(&self, confirmed: &Self) -> Result<(), SelectionError> {
        for (&id, expected) in &self.0 {
            if confirmed.0.get(&id) != Some(expected) {
                return Err((
                    CONFIG_SELECTION_CHANGED,
                    format!("配置 ID {id} 已变化，请刷新并重新选择配置后再试"),
                ));
            }
        }
        Ok(())
    }
}

/// Call in the same write transaction as an attested deletion. A later
/// deletion of a row re-created by an older client invalidates its last marker.
pub fn record_deletion(tx: &Transaction<'_>, config_id: i64) -> Result<(), String> {
    let history = ConfigIdHistory::read(tx)?;
    let previous = history.generation(config_id)?;
    if !history.installed {
        tx.execute(CREATE_SQL, []).map_err(db_error)?;
    }
    let before = tx.total_changes();
    let changed = tx
        .execute(
            "INSERT INTO main.jingchen_config_id_history_v1(config_id,generation)
             VALUES(?1,lower(hex(randomblob(16))))
             ON CONFLICT(config_id) DO UPDATE SET generation=excluded.generation",
            [config_id],
        )
        .map_err(db_error)?;
    let current = ConfigIdHistory::read(tx)?.generation(config_id)?;
    if changed != 1
        || tx.total_changes().checked_sub(before) != Some(1)
        || current.is_none()
        || current == previous
    {
        return Err("无法确认配置 ID 的退役标记".into());
    }
    Ok(())
}

/// Called under the creator's write transaction. Unretired databases keep
/// SQLite's ordinary allocation, including schemas with AUTOINCREMENT.
pub fn next_config_id(conn: &Connection) -> Result<Option<i64>, String> {
    let Some(retired) = ConfigIdHistory::read(conn)?.highest_retired_id()? else {
        return Ok(None);
    };
    let current: Option<i64> = conn
        .query_row(
            "SELECT max(config_id) FROM main.test_config_table",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    // Respect a pre-existing SQLite sequence even when all its high IDs have
    // since been deleted, including deletions made before this history table.
    let has_sequence: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='sqlite_sequence' AND type='table')",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let sequence: Option<i64> = if has_sequence {
        conn.query_row(
            "SELECT max(seq) FROM main.sqlite_sequence WHERE name='test_config_table'",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?
    } else {
        None
    };
    retired
        .max(current.unwrap_or(0))
        .max(sequence.unwrap_or(0))
        .max(0)
        .checked_add(1)
        .map(Some)
        .ok_or_else(|| "配置 ID 已达 SQLite 整数上限，无法安全分配新 ID".into())
}

fn db_error(error: rusqlite::Error) -> String {
    format!("读取或保存配置 ID 退役记录失败：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selection_witness_requires_exact_ids_and_distinguishes_null_from_retirement() {
        const ID: i64 = 9_007_199_254_740_993;
        let mut conn = Connection::open_in_memory().unwrap();
        assert!(SelectionGenerations::parse(&json!({}), &[ID])
            .unwrap()
            .is_none());
        let initial = SelectionGenerations::parse(
            &json!({"config_generations":{"9007199254740993":null}}),
            &[ID],
        )
        .unwrap()
        .unwrap();
        initial.verify(&conn).unwrap();
        for wrong in [
            json!(null),
            json!({}),
            json!({"09007199254740993":null}),
            json!({"9007199254740993":"A".repeat(32)}),
            json!({"9007199254740993":null,"2":null}),
        ] {
            assert_eq!(
                SelectionGenerations::parse(&json!({"config_generations":wrong}), &[ID])
                    .unwrap_err()
                    .0,
                "INVALID_ARGUMENT"
            );
        }

        let tx = conn.transaction().unwrap();
        record_deletion(&tx, ID).unwrap();
        assert_eq!(initial.verify(&tx).unwrap_err().0, CONFIG_SELECTION_CHANGED);
        let generation = ConfigIdHistory::read(&tx)
            .unwrap()
            .generation(ID)
            .unwrap()
            .unwrap();
        let revived = SelectionGenerations::parse(
            &json!({"config_generations":{"9007199254740993":generation}}),
            &[ID],
        )
        .unwrap()
        .unwrap();
        revived.verify(&tx).unwrap();
        assert_eq!(
            revived.verify_matches(&initial).unwrap_err().0,
            CONFIG_SELECTION_CHANGED
        );
        tx.commit().unwrap();
    }

    #[test]
    fn retirement_follows_its_transaction_and_old_id_reuse_rotates_the_marker() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY);
             INSERT INTO test_config_table VALUES(12);",
        )
        .unwrap();
        assert_eq!(next_config_id(&conn).unwrap(), None);

        for commit in [false, true] {
            let tx = conn.transaction().unwrap();
            tx.execute("DELETE FROM test_config_table WHERE config_id=12", [])
                .unwrap();
            record_deletion(&tx, 12).unwrap();
            assert_eq!(next_config_id(&tx).unwrap(), Some(13));
            if commit {
                tx.commit().unwrap();
            } else {
                tx.rollback().unwrap();
                assert_eq!(next_config_id(&conn).unwrap(), None);
            }
        }

        let old = ConfigIdHistory::read(&conn)
            .unwrap()
            .generation(12)
            .unwrap()
            .unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(
            "INSERT INTO test_config_table VALUES(12);
             DELETE FROM test_config_table WHERE config_id=12;",
        )
        .unwrap();
        record_deletion(&tx, 12).unwrap();
        let latest = ConfigIdHistory::read(&tx)
            .unwrap()
            .generation(12)
            .unwrap()
            .unwrap();
        assert_ne!(latest, old);
        tx.commit().unwrap();
    }

    #[test]
    fn retirement_rejects_unknown_schema_triggers_and_bad_tokens() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE VIEW jingchen_config_id_history_v1 AS SELECT 1", [])
            .unwrap();
        assert!(ConfigIdHistory::read(&conn).is_err());
        conn.execute("DROP VIEW jingchen_config_id_history_v1", [])
            .unwrap();
        conn.execute(CREATE_SQL, []).unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER redirect_retired AFTER INSERT ON main.jingchen_config_id_history_v1
             BEGIN DELETE FROM jingchen_config_id_history_v1; END;",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        assert!(record_deletion(&tx, 1).is_err());
        tx.rollback().unwrap();
        conn.execute_batch(
            "DROP TRIGGER redirect_retired;
             INSERT INTO jingchen_config_id_history_v1 VALUES(1,zeroblob(32)), (2,'bad');",
        )
        .unwrap();
        let history = ConfigIdHistory::read(&conn).unwrap();
        assert!(history.generation(1).is_err());
        assert!(history.generation(2).is_err());
    }
}
