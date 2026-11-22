//! List-time identity evidence for future safe deletion of legacy recordings.
//!
//! Installation is an explicit, background-only additive migration. Ordinary
//! legacy INSERT/UPDATE/DELETE and REPLACE operations advance one bounded,
//! persistent generation. Any such change invalidates all older evidence.
//! The caller must verify the exact guards in the same SQLite
//! transaction used for listing and deletion. Missing or altered guards fail
//! closed; automatic repair would make old evidence unsafe.
//! No uncontrolled connection may suppress these triggers. In particular,
//! another connection can install TEMP triggers that this connection cannot
//! inspect; production must arbitrate all writers or keep deletion disabled.
//!
//! Basic file evidence is lightweight metadata. The deletion confirmation
//! path also retains a content digest or a native commit witness.
//! Evidence must be held in a bounded session-scoped server-side token store;
//! never accept arbitrary renderer-supplied generations as authority. All
//! filesystem work must be off the capture callback and coordinated with
//! capture before enabling any production deletion endpoint.

use crate::record_delete::RecordSnapshot;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::fs::File;
use std::path::{Path, PathBuf};

pub type IdentityError = (&'static str, String);
type Result<T> = std::result::Result<T, IdentityError>;
fn err(code: &'static str, message: impl Into<String>) -> IdentityError {
    (code, message.into())
}
fn db_err(e: impl std::fmt::Display) -> IdentityError {
    err("IDENTITY_DATABASE_ERROR", format!("记录身份检查失败：{e}"))
}

const META_SQL: &str = "CREATE TABLE jingchen_record_identity_meta (id INTEGER PRIMARY KEY CHECK(id=1), epoch BLOB NOT NULL CHECK(length(epoch)=16), generation INTEGER NOT NULL CHECK(typeof(generation)='integer' AND generation>=0))";
const INSERT_SQL: &str = "CREATE TRIGGER jingchen_record_identity_insert AFTER INSERT ON audio_data_table BEGIN SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM jingchen_record_identity_meta WHERE id=1 AND typeof(generation)='integer' AND generation>=0 AND generation<9223372036854775807) THEN RAISE(ABORT,'record identity generation unavailable') END; UPDATE jingchen_record_identity_meta SET generation=generation+1 WHERE id=1; END";
const UPDATE_SQL: &str = "CREATE TRIGGER jingchen_record_identity_update AFTER UPDATE ON audio_data_table BEGIN SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM jingchen_record_identity_meta WHERE id=1 AND typeof(generation)='integer' AND generation>=0 AND generation<9223372036854775807) THEN RAISE(ABORT,'record identity generation unavailable') END; UPDATE jingchen_record_identity_meta SET generation=generation+1 WHERE id=1; END";
const DELETE_SQL: &str = "CREATE TRIGGER jingchen_record_identity_delete AFTER DELETE ON audio_data_table BEGIN SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM jingchen_record_identity_meta WHERE id=1 AND typeof(generation)='integer' AND generation>=0 AND generation<9223372036854775807) THEN RAISE(ABORT,'record identity generation unavailable') END; UPDATE jingchen_record_identity_meta SET generation=generation+1 WHERE id=1; END";
const OBJECTS: [(&str, &str, &str); 4] = [
    ("table", "jingchen_record_identity_meta", META_SQL),
    ("trigger", "jingchen_record_identity_insert", INSERT_SQL),
    ("trigger", "jingchen_record_identity_update", UPDATE_SQL),
    ("trigger", "jingchen_record_identity_delete", DELETE_SQL),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileLocation {
    pub(crate) final_path: PathBuf,
    pub(crate) volume_serial: u64,
    pub(crate) file_id: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) location: FileLocation,
    length: u64,
    modified: u64,
    created: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AudioDigest {
    Legacy([u8; 32]),
    Witnessed([u8; 32]),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PreparedAudio {
    Present {
        stamp: FileStamp,
        digest: AudioDigest,
    },
    Missing {
        parent: FileLocation,
        witness: Option<[u8; 32]>,
    },
    NoPath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileEvidence {
    Basic(FileStamp),
    Prepared(PreparedAudio),
}

/// Keep this on the backend. A renderer receives only a random, expiring token
/// bound to its login session and the exact displayed fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordIdentity {
    snapshot: RecordSnapshot,
    rowid: i64,
    generation: i64,
    epoch: [u8; 16],
    schema_version: i64,
    file: FileEvidence,
}

impl RecordIdentity {
    pub fn snapshot(&self) -> &RecordSnapshot {
        &self.snapshot
    }

    pub fn has_audio_file(&self) -> bool {
        !matches!(&self.file, FileEvidence::Prepared(PreparedAudio::Missing { .. } | PreparedAudio::NoPath))
    }

    pub(crate) fn prepared_audio(&self) -> Result<&PreparedAudio> {
        match &self.file {
            FileEvidence::Prepared(audio) => Ok(audio),
            FileEvidence::Basic(_) => Err(err("UNPROVEN_RECORD", "录音缺少删除确认凭证")),
        }
    }
}

/// All row identities prepared in one short database read transaction share
/// this epoch, generation and schema.
#[derive(Clone, Copy)]
pub(crate) struct IdentitySnapshot {
    epoch: [u8; 16],
    generation: i64,
    schema_version: i64,
}

pub(crate) struct PreparedRow {
    snapshot: RecordSnapshot,
    rowid: i64,
    base: IdentitySnapshot,
}

impl PreparedRow {
    pub(crate) fn with_audio(self, audio: PreparedAudio) -> RecordIdentity {
        self.finish(FileEvidence::Prepared(audio))
    }

    fn finish(self, file: FileEvidence) -> RecordIdentity {
        RecordIdentity {
            snapshot: self.snapshot,
            rowid: self.rowid,
            generation: self.base.generation,
            epoch: self.base.epoch,
            schema_version: self.base.schema_version,
            file,
        }
    }
}

pub(crate) fn identity_snapshot(tx: &Transaction<'_>) -> Result<IdentitySnapshot> {
    let (epoch, generation) = verify_guards(tx)?;
    let schema_version = tx
        .query_row("PRAGMA main.schema_version", [], |row| row.get(0))
        .map_err(db_err)?;
    Ok(IdentitySnapshot { epoch, generation, schema_version })
}

pub(crate) fn prepare_row(
    tx: &Transaction<'_>,
    base: IdentitySnapshot,
    snapshot: RecordSnapshot,
) -> Result<PreparedRow> {
    let rowid = lookup(tx, &snapshot)?;
    Ok(PreparedRow { snapshot, rowid, base })
}

#[cfg(windows)]
pub(crate) fn stamp_locked_audio(file: &File) -> Result<FileStamp> {
    platform::stamp(file)
}

#[cfg(windows)]
pub(crate) fn stamp_locked_parent(parent: &File) -> Result<FileLocation> {
    platform::location(parent)
}

/// Install once under the application's storage/capture gate. If any part of
/// a previous installation is missing or altered, fail rather than recreating
/// it: recreating guards could otherwise validate evidence from before a gap.
pub fn install(conn: &mut Connection) -> Result<()> {
    if !conn.is_autocommit() || conn.path().is_none_or(str::is_empty) {
        return Err(err(
            "IDENTITY_DATABASE_ERROR",
            "记录身份安装需要独立的持久连接",
        ));
    }
    let mode: String = conn
        .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .map_err(db_err)?;
    if !["delete", "truncate", "persist", "wal"]
        .iter()
        .any(|m| mode.eq_ignore_ascii_case(m))
    {
        return Err(err(
            "IDENTITY_DATABASE_ERROR",
            "记录身份安装需要持久数据库日志",
        ));
    }
    conn.pragma_update(Some(rusqlite::DatabaseName::Main), "synchronous", "EXTRA")
        .map_err(db_err)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    let mode: String = tx
        .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .map_err(db_err)?;
    let sync: i64 = tx
        .query_row("PRAGMA main.synchronous", [], |row| row.get(0))
        .map_err(db_err)?;
    if sync != 3
        || !["delete", "truncate", "persist", "wal"]
            .iter()
            .any(|m| mode.eq_ignore_ascii_case(m))
    {
        return Err(err(
            "IDENTITY_DATABASE_ERROR",
            "无法确认记录身份数据库的持久性设置",
        ));
    }
    ensure_rowid_schema(&tx)?;
    let mut existing = 0;
    for (kind, name, expected) in OBJECTS {
        let sql: Option<String> = tx
            .query_row(
                "SELECT sql FROM main.sqlite_master WHERE type=?1 AND name=?2 COLLATE NOCASE",
                [kind, name],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if let Some(sql) = sql {
            existing += 1;
            if sql != expected {
                return Err(err("IDENTITY_GUARD_INVALID", "记录身份表或守卫结构不匹配"));
            }
        }
    }
    if existing == 0 {
        for (_, _, sql) in OBJECTS {
            tx.execute_batch(sql).map_err(db_err)?;
        }
        let mut epoch = [0u8; 16];
        getrandom::fill(&mut epoch).map_err(|e| {
            err(
                "IDENTITY_RANDOM_ERROR",
                format!("无法生成记录身份代次：{e}"),
            )
        })?;
        tx.execute(
            "INSERT INTO jingchen_record_identity_meta(id,epoch,generation) VALUES(1,?1,0)",
            [&epoch[..]],
        )
        .map_err(db_err)?;
    } else if existing != OBJECTS.len() {
        return Err(err(
            "IDENTITY_GUARD_INVALID",
            "记录身份守卫不完整，不能自动修复",
        ));
    }
    verify_guards(&tx)?;
    tx.commit().map_err(|e| {
        err(
            "IDENTITY_COMMIT_UNCERTAIN",
            format!("记录身份初始化提交未确认：{e}"),
        )
    })
}

fn ensure_rowid_schema(tx: &Transaction<'_>) -> Result<()> {
    let mut stmt = tx
        .prepare("PRAGMA main.table_info(audio_data_table)")
        .map_err(db_err)?;
    let mut names = stmt.query([]).map_err(db_err)?;
    let mut found = false;
    while let Some(row) = names.next().map_err(db_err)? {
        let name: String = row.get(1).map_err(db_err)?;
        if name == "audio_data_id" {
            found = true;
        }
        if ["rowid", "_rowid_", "oid"]
            .iter()
            .any(|alias| name.eq_ignore_ascii_case(alias))
        {
            return Err(err("IDENTITY_GUARD_INVALID", "旧录音表遮蔽了 SQLite rowid"));
        }
    }
    if !found {
        return Err(err("IDENTITY_GUARD_INVALID", "旧录音表缺少 ID 字段"));
    }
    tx.prepare("SELECT rowid FROM main.audio_data_table LIMIT 0")
        .map_err(db_err)?;
    Ok(())
}

fn reject_temp_identity_marker(tx: &Transaction<'_>) -> Result<()> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM temp.sqlite_master WHERE substr(name,1,25)=?1 COLLATE NOCASE)",
        ["jingchen_record_identity_"], |row| row.get(0),
    ).map_err(db_err)?;
    if exists {
        return Err(err(
            "IDENTITY_GUARD_INVALID",
            "临时数据库包含记录身份对象，无法确认守卫",
        ));
    }
    Ok(())
}

fn verify_guards(tx: &Transaction<'_>) -> Result<([u8; 16], i64)> {
    verify_guards_inner(tx, false)
}

// A successful final mutation may advance MAX-1 to MAX. It is safe to
// verify that outcome even though public identity acquisition, and any later
// mutation, must continue rejecting the exhausted generation.
fn verify_guards_inner(tx: &Transaction<'_>, allow_exhausted: bool) -> Result<([u8; 16], i64)> {
    reject_temp_identity_marker(tx)?;
    ensure_rowid_schema(tx)?;
    for (kind, name, expected) in OBJECTS {
        let sql: Option<String> = tx
            .query_row(
                "SELECT sql FROM main.sqlite_master WHERE type=?1 AND name=?2 COLLATE NOCASE",
                [kind, name],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if sql.as_deref() != Some(expected) {
            return Err(err(
                "IDENTITY_GUARD_INVALID",
                "记录身份守卫缺失或已改变，旧凭证失效",
            ));
        }
    }
    // Any extra trigger on either table can mask the real guard with
    // RAISE(IGNORE). Reject persistent and connection-local TEMP triggers,
    // including apparently harmless ones, before trusting the generation.
    let mut stmt = tx.prepare("SELECT name FROM main.sqlite_master WHERE type='trigger' AND (tbl_name=?1 COLLATE NOCASE OR tbl_name=?2 COLLATE NOCASE)").map_err(db_err)?;
    let names: Vec<String> = stmt
        .query_map(
            ["audio_data_table", "jingchen_record_identity_meta"],
            |row| row.get(0),
        )
        .map_err(db_err)?
        .collect::<std::result::Result<_, _>>()
        .map_err(db_err)?;
    let expected = [
        "jingchen_record_identity_insert",
        "jingchen_record_identity_update",
        "jingchen_record_identity_delete",
    ];
    if names.len() != expected.len() || names.iter().any(|name| !expected.contains(&name.as_str()))
    {
        return Err(err(
            "IDENTITY_GUARD_INVALID",
            "录音表存在未知触发器，无法确认记录身份",
        ));
    }
    let temporary_trigger_exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM temp.sqlite_master WHERE type='trigger' AND (tbl_name=?1 COLLATE NOCASE OR tbl_name=?2 COLLATE NOCASE))", ["audio_data_table", "jingchen_record_identity_meta"], |row| row.get(0)).map_err(db_err)?;
    if temporary_trigger_exists {
        return Err(err(
            "IDENTITY_GUARD_INVALID",
            "录音表存在未知临时触发器，无法确认记录身份",
        ));
    }
    let meta_count: i64 = tx
        .query_row(
            "SELECT count(*) FROM main.jingchen_record_identity_meta",
            [],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if meta_count != 1 {
        return Err(err("IDENTITY_GUARD_INVALID", "记录身份计数器包含异常记录"));
    }
    let (epoch, generation): (Vec<u8>, i64) = tx.query_row("SELECT epoch,generation FROM main.jingchen_record_identity_meta WHERE id=1 AND typeof(epoch)='blob' AND length(epoch)=16 AND typeof(generation)='integer' AND generation>=0", [], |row| Ok((row.get(0)?,row.get(1)?))).optional().map_err(db_err)?.ok_or_else(|| err("IDENTITY_GUARD_INVALID", "记录身份计数器缺失、损坏或已耗尽"))?;
    if generation == i64::MAX && !allow_exhausted {
        return Err(err(
            "IDENTITY_GUARD_INVALID",
            "记录身份计数器缺失、损坏或已耗尽",
        ));
    }
    let epoch = epoch
        .try_into()
        .map_err(|_| err("IDENTITY_GUARD_INVALID", "记录身份代次无效"))?;
    Ok((epoch, generation))
}

/// A non-cloneable, same-transaction baseline for exactly one audio row
/// INSERT or DELETE. It never installs guards and conveys no file authority.
/// The caller must start an IMMEDIATE transaction, verify its target and row
/// counts separately, and roll back on any error before committing.
#[must_use = "the audio row mutation must be verified before committing"]
pub(crate) struct RecordMutationBaseline<'tx, 'conn> {
    tx: &'tx Transaction<'conn>,
    guard: Option<([u8; 16], i64)>,
    total_changes: u64,
    main_schema_version: i64,
    temp_schema_version: i64,
}

fn optional_mutation_guard(
    tx: &Transaction<'_>,
    allow_exhausted: bool,
) -> Result<Option<([u8; 16], i64)>> {
    reject_temp_identity_marker(tx)?;
    // Unqualified statements elsewhere must not silently mutate a TEMP table.
    let shadow: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM temp.sqlite_master WHERE name=?1 COLLATE NOCASE)",
            ["audio_data_table"],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if shadow {
        return Err(err("IDENTITY_GUARD_INVALID", "临时数据库遮蔽录音表"));
    }
    let (any, extra): (bool, bool) = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE substr(name,1,25)=?1 COLLATE NOCASE), EXISTS(SELECT 1 FROM main.sqlite_master WHERE substr(name,1,25)=?1 COLLATE NOCASE AND NOT ((name=?2 COLLATE NOCASE AND type='table') OR (name=?3 COLLATE NOCASE AND type='trigger') OR (name=?4 COLLATE NOCASE AND type='trigger') OR (name=?5 COLLATE NOCASE AND type='trigger')))",
        ["jingchen_record_identity_", OBJECTS[0].1, OBJECTS[1].1, OBJECTS[2].1, OBJECTS[3].1],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).map_err(db_err)?;
    if extra {
        return Err(err(
            "IDENTITY_GUARD_INVALID",
            "记录身份对象不完整或包含未知对象",
        ));
    }
    if any {
        verify_guards_inner(tx, allow_exhausted).map(Some)
    } else {
        Ok(None)
    }
}

pub(crate) fn record_mutation_baseline<'tx, 'conn>(
    tx: &'tx Transaction<'conn>,
) -> Result<RecordMutationBaseline<'tx, 'conn>> {
    let guard = optional_mutation_guard(tx, false)?;
    let main_schema_version = tx
        .query_row("PRAGMA main.schema_version", [], |row| row.get(0))
        .map_err(db_err)?;
    let temp_schema_version = tx
        .query_row("PRAGMA temp.schema_version", [], |row| row.get(0))
        .map_err(db_err)?;
    Ok(RecordMutationBaseline {
        tx,
        guard,
        total_changes: tx.total_changes(),
        main_schema_version,
        temp_schema_version,
    })
}

impl RecordMutationBaseline<'_, '_> {
    /// `changed` must be the direct affected-row count returned by the one
    /// INSERT/DELETE statement. This checks guard and side-effect deltas, not
    /// which row was changed or whether a WAV is durable.
    pub(crate) fn verify(self, changed: usize) -> Result<()> {
        let expected_changes = if self.guard.is_some() { 2 } else { 1 };
        if changed != 1
            || self.tx.total_changes().checked_sub(self.total_changes) != Some(expected_changes)
        {
            return Err(err(
                "IDENTITY_GUARD_INVALID",
                "录音记录变更数量或附带操作异常",
            ));
        }
        let main_schema_version: i64 = self
            .tx
            .query_row("PRAGMA main.schema_version", [], |row| row.get(0))
            .map_err(db_err)?;
        let temp_schema_version: i64 = self
            .tx
            .query_row("PRAGMA temp.schema_version", [], |row| row.get(0))
            .map_err(db_err)?;
        if main_schema_version != self.main_schema_version
            || temp_schema_version != self.temp_schema_version
        {
            return Err(err(
                "IDENTITY_GUARD_INVALID",
                "录音变更期间数据库结构已改变",
            ));
        }
        let observed = optional_mutation_guard(self.tx, true)?;
        match (self.guard, observed) {
            (None, None) => Ok(()),
            (Some((old_epoch, old_generation)), Some((epoch, generation)))
                if epoch == old_epoch && old_generation.checked_add(1) == Some(generation) =>
            {
                Ok(())
            }
            _ => Err(err("IDENTITY_GUARD_INVALID", "记录身份代次不符合本次变更")),
        }
    }
}

fn lookup(tx: &Transaction<'_>, expected: &RecordSnapshot) -> Result<i64> {
    let ambiguous: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM main.audio_data_table WHERE audio_data_id=?1 LIMIT 1 OFFSET 1)", [&expected.audio_data_id], |row| row.get(0)).map_err(db_err)?;
    if ambiguous {
        return Err(err("AMBIGUOUS_RECORD", "记录 ID 不唯一"));
    }
    let mut stmt = tx.prepare("SELECT a.rowid,a.audio_data_id,a.file_path,a.sample_rate,a.record_date,a.product_model,a.barcode,a.labels,a.label_source,a.analyse_config FROM main.audio_data_table AS a WHERE a.audio_data_id=?1 AND typeof(a.audio_data_id)='text' AND length(CAST(a.audio_data_id AS BLOB))<=4096 AND typeof(a.file_path)='text' AND length(CAST(a.file_path AS BLOB))<=32768 AND typeof(a.sample_rate)='integer' AND a.sample_rate BETWEEN 1 AND 4294967295 AND (a.record_date IS NULL OR (typeof(a.record_date)='text' AND length(CAST(a.record_date AS BLOB))<=4096)) AND (a.product_model IS NULL OR (typeof(a.product_model)='text' AND length(CAST(a.product_model AS BLOB))<=4096)) AND (a.barcode IS NULL OR (typeof(a.barcode)='text' AND length(CAST(a.barcode AS BLOB))<=4096)) AND (a.labels IS NULL OR (typeof(a.labels)='text' AND length(CAST(a.labels AS BLOB))<=4096)) AND (a.label_source IS NULL OR (typeof(a.label_source)='text' AND length(CAST(a.label_source AS BLOB))<=4096)) AND (a.analyse_config IS NULL OR (typeof(a.analyse_config)='text' AND length(CAST(a.analyse_config AS BLOB))<=4096)) LIMIT 2").map_err(db_err)?;
    let mut rows = stmt.query([&expected.audio_data_id]).map_err(db_err)?;
    let row = rows
        .next()
        .map_err(db_err)?
        .ok_or_else(|| err("STALE_RECORD", "录音记录不存在或字段无效"))?;
    let rowid: i64 = row.get(0).map_err(db_err)?;
    let actual = RecordSnapshot {
        audio_data_id: row.get(1).map_err(db_err)?,
        file_path: row.get(2).map_err(db_err)?,
        sample_rate: row.get(3).map_err(db_err)?,
        record_date: row.get(4).map_err(db_err)?,
        product_model: row.get(5).map_err(db_err)?,
        barcode: row.get(6).map_err(db_err)?,
        labels: row.get(7).map_err(db_err)?,
        label_source: row.get(8).map_err(db_err)?,
        analyse_config: row.get(9).map_err(db_err)?,
    };
    if rows.next().map_err(db_err)?.is_some() {
        return Err(err("AMBIGUOUS_RECORD", "记录 ID 不唯一"));
    }
    if &actual != expected {
        return Err(err("STALE_RECORD", "记录字段已变化"));
    }
    Ok(rowid)
}

/// Must run within the *same* SQLite read transaction that produced the list
/// row, not in a later prepare/confirmation request.
pub fn capture_in_transaction(
    tx: &Transaction<'_>,
    snapshot: RecordSnapshot,
) -> Result<RecordIdentity> {
    let row = prepare_row(tx, identity_snapshot(tx)?, snapshot)?;
    let file = platform::capture(Path::new(&row.snapshot.file_path))?;
    Ok(row.finish(FileEvidence::Basic(file)))
}

/// The caller must pass the very same regular-file handle that is held with
/// write/delete sharing denied through deletion, within its IMMEDIATE DB tx.
pub fn verify_in_transaction(
    tx: &Transaction<'_>,
    identity: &RecordIdentity,
    locked_file: &File,
) -> Result<()> {
    verify_delete_row(tx, identity, 0)?;
    let stamp = match &identity.file {
        FileEvidence::Basic(stamp) | FileEvidence::Prepared(PreparedAudio::Present { stamp, .. }) => stamp,
        FileEvidence::Prepared(PreparedAudio::Missing { .. } | PreparedAudio::NoPath) => {
            return Err(err("STALE_AUDIO", "录音文件已重新出现"));
        }
    };
    if &platform::stamp(locked_file)? != stamp {
        return Err(err("STALE_AUDIO", "录音文件身份或修改状态已变化"));
    }
    Ok(())
}

pub(crate) fn verify_delete_row(
    tx: &Transaction<'_>,
    identity: &RecordIdentity,
    prior_deletions: usize,
) -> Result<()> {
    let observed = identity_snapshot(tx)?;
    let expected = i64::try_from(prior_deletions)
        .ok()
        .and_then(|count| identity.generation.checked_add(count));
    if observed.epoch != identity.epoch || Some(observed.generation) != expected {
        return Err(err("STALE_RECORD", "记录身份代次已变化"));
    }
    if observed.schema_version != identity.schema_version {
        return Err(err(
            "IDENTITY_GUARD_INVALID",
            "数据库结构已改变，旧凭证失效",
        ));
    }
    if lookup(tx, &identity.snapshot)? != identity.rowid {
        return Err(err("STALE_RECORD", "记录已被修改或重建"));
    }
    Ok(())
}

#[cfg(test)]
mod mutation_tests {
    use super::*;

    fn database(guarded: bool) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT);",
        )
        .unwrap();
        if guarded {
            for (_, _, sql) in OBJECTS {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute(
                "INSERT INTO main.jingchen_record_identity_meta VALUES(1,?1,0)",
                [&[7_u8; 16][..]],
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn legacy_and_guarded_single_insert_delete_have_exact_effects() {
        for guarded in [false, true] {
            let mut conn = database(guarded);
            for insert in [true, false] {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .unwrap();
                let baseline = record_mutation_baseline(&tx).unwrap();
                let changed = if insert {
                    tx.execute("INSERT INTO main.audio_data_table VALUES('a','a.wav')", [])
                        .unwrap()
                } else {
                    tx.execute(
                        "DELETE FROM main.audio_data_table WHERE audio_data_id='a'",
                        [],
                    )
                    .unwrap()
                };
                baseline.verify(changed).unwrap();
                tx.commit().unwrap();
            }
            let marker: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE name='jingchen_record_identity_meta')", [], |r| r.get(0)).unwrap();
            assert_eq!(marker, guarded);
            if guarded {
                let generation: i64 = conn
                    .query_row(
                        "SELECT generation FROM main.jingchen_record_identity_meta",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(generation, 2);
            }
        }
    }

    #[test]
    fn partial_wrong_type_and_temp_shadows_fail_without_installing() {
        for sql in [
            "CREATE TABLE jingchen_record_identity_meta(id INTEGER)",
            "CREATE TABLE jingchen_record_identity_insert(id INTEGER)",
            "CREATE INDEX jingchen_record_identity_delete ON audio_data_table(audio_data_id)",
            "CREATE TRIGGER jingchen_record_identity_delete AFTER DELETE ON audio_data_table BEGIN SELECT 1; END",
            "CREATE TABLE jingchen_record_identity_extra(id INTEGER)",
            "CREATE TEMP TABLE jingchen_record_identity_meta(id INTEGER)",
            "CREATE TEMP TABLE audio_data_table(audio_data_id TEXT)",
        ] {
            let mut conn = database(false);
            conn.execute_batch(sql).unwrap();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            assert!(matches!(record_mutation_baseline(&tx), Err(("IDENTITY_GUARD_INVALID", _))), "{sql}");
            tx.rollback().unwrap();
            let installed: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='jingchen_record_identity_meta' AND sql=?1)", [META_SQL], |r| r.get(0)).unwrap();
            assert!(!installed);
        }
    }

    #[test]
    fn guarded_baseline_rejects_unrecognized_and_temp_guards() {
        for sql in [
            "CREATE TRIGGER another AFTER INSERT ON audio_data_table BEGIN SELECT 1; END",
            "CREATE TRIGGER another AFTER UPDATE ON jingchen_record_identity_meta BEGIN SELECT 1; END",
            "CREATE TEMP TRIGGER another AFTER INSERT ON main.audio_data_table BEGIN SELECT 1; END",
            "CREATE TEMP TRIGGER another AFTER UPDATE ON main.jingchen_record_identity_meta BEGIN SELECT 1; END",
            "CREATE TABLE jingchen_record_identity_extra(id INTEGER)",
        ] {
            let mut conn = database(true);
            conn.execute_batch(sql).unwrap();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            assert!(matches!(record_mutation_baseline(&tx), Err(("IDENTITY_GUARD_INVALID", _))), "{sql}");
            tx.rollback().unwrap();
        }
        let mut conn = database(true);
        conn.execute_batch("CREATE TEMP TABLE jingchen_record_identity_meta(id INTEGER,epoch BLOB,generation INTEGER); INSERT INTO temp.jingchen_record_identity_meta SELECT * FROM main.jingchen_record_identity_meta;").unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert!(matches!(
            verify_guards(&tx),
            Err(("IDENTITY_GUARD_INVALID", _))
        ));
        assert!(matches!(
            record_mutation_baseline(&tx),
            Err(("IDENTITY_GUARD_INVALID", _))
        ));
    }

    #[test]
    fn zero_rows_extra_side_effects_and_schema_aba_are_rejected() {
        let mut conn = database(false);
        conn.execute_batch("CREATE TABLE audit(value TEXT); CREATE TRIGGER extra AFTER INSERT ON audio_data_table BEGIN INSERT INTO audit VALUES('x'); END;").unwrap();
        {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let baseline = record_mutation_baseline(&tx).unwrap();
            let changed = tx
                .execute("INSERT INTO main.audio_data_table VALUES('a','a.wav')", [])
                .unwrap();
            assert!(baseline.verify(changed).is_err());
            tx.rollback().unwrap();
        }
        assert_eq!(
            conn.query_row("SELECT count(*) FROM main.audio_data_table", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM main.audit", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let baseline = record_mutation_baseline(&tx).unwrap();
            let changed = tx
                .execute(
                    "DELETE FROM main.audio_data_table WHERE audio_data_id='missing'",
                    [],
                )
                .unwrap();
            assert!(baseline.verify(changed).is_err());
            tx.rollback().unwrap();
        }
        conn.execute_batch("DROP TRIGGER extra").unwrap();
        {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let baseline = record_mutation_baseline(&tx).unwrap();
            let changed = tx
                .execute("INSERT INTO main.audio_data_table VALUES('a','a.wav')", [])
                .unwrap();
            tx.execute_batch("CREATE TEMP TABLE transient(x); DROP TABLE transient;")
                .unwrap();
            assert!(baseline.verify(changed).is_err());
            tx.rollback().unwrap();
        }
    }

    #[test]
    fn final_generation_increment_is_verified_but_future_mutations_fail_closed() {
        let mut conn = database(true);
        conn.execute(
            "UPDATE main.jingchen_record_identity_meta SET generation=?1",
            [i64::MAX - 1],
        )
        .unwrap();
        {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let baseline = record_mutation_baseline(&tx).unwrap();
            let changed = tx
                .execute("INSERT INTO main.audio_data_table VALUES('a','a.wav')", [])
                .unwrap();
            baseline.verify(changed).unwrap();
            tx.commit().unwrap();
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert!(matches!(
            verify_guards(&tx),
            Err(("IDENTITY_GUARD_INVALID", _))
        ));
        assert!(matches!(
            record_mutation_baseline(&tx),
            Err(("IDENTITY_GUARD_INVALID", _))
        ));
        assert!(tx
            .execute(
                "DELETE FROM main.audio_data_table WHERE audio_data_id='a'",
                []
            )
            .is_err());
    }

    #[test]
    fn malformed_extra_metadata_rows_are_not_trusted() {
        let mut conn = database(true);
        conn.execute_batch("PRAGMA ignore_check_constraints=ON; INSERT INTO main.jingchen_record_identity_meta VALUES(2,zeroblob(16),0); PRAGMA ignore_check_constraints=OFF;").unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert!(matches!(
            verify_guards(&tx),
            Err(("IDENTITY_GUARD_INVALID", _))
        ));
        assert!(matches!(
            record_mutation_baseline(&tx),
            Err(("IDENTITY_GUARD_INVALID", _))
        ));
    }
}

#[cfg(windows)]
mod platform {
    use super::{err, FileLocation, FileStamp, Result};
    use std::fs::{self, File, OpenOptions};
    use std::os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        VOLUME_NAME_GUID,
    };

    fn open_for_identity(path: &Path) -> Result<File> {
        OpenOptions::new()
            .read(true)
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|e| {
                err(
                    "IDENTITY_FILE_UNAVAILABLE",
                    format!("无法检查录音身份：{e}"),
                )
            })
    }

    pub fn capture(path: &Path) -> Result<FileStamp> {
        let text = path
            .to_str()
            .ok_or_else(|| err("INVALID_AUDIO_PATH", "录音路径不是 Unicode"))?;
        let path = crate::record_delete::normalize_path(text)?;
        // A reparse point in any component is not eligible for deletion.
        for ancestor in path.ancestors().skip(1) {
            let metadata = fs::symlink_metadata(ancestor).map_err(|e| {
                err(
                    "IDENTITY_FILE_UNAVAILABLE",
                    format!("无法检查录音目录：{e}"),
                )
            })?;
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                return Err(err(
                    "INVALID_AUDIO_PATH",
                    "录音目录包含重解析点或不是普通目录",
                ));
            }
        }
        let first = open_for_identity(&path)?;
        let before = stamp(&first)?;
        let second = open_for_identity(&path)?;
        let after = stamp(&second)?;
        if before != after {
            return Err(err("STALE_AUDIO", "读取列表时录音文件发生变化"));
        }
        Ok(after)
    }

    pub fn stamp(file: &File) -> Result<FileStamp> {
        let before = file.metadata().map_err(|e| {
            err(
                "IDENTITY_FILE_UNAVAILABLE",
                format!("无法检查录音元数据：{e}"),
            )
        })?;
        if !before.is_file() || before.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(err("INVALID_AUDIO_PATH", "录音不是普通文件或为重解析点"));
        }
        let location = location(file)?;
        let after = file.metadata().map_err(|e| {
            err(
                "IDENTITY_FILE_UNAVAILABLE",
                format!("无法复核录音元数据：{e}"),
            )
        })?;
        if before.file_size() != after.file_size()
            || before.last_write_time() != after.last_write_time()
            || before.creation_time() != after.creation_time()
            || before.file_attributes() != after.file_attributes()
        {
            return Err(err("STALE_AUDIO", "读取录音身份时文件发生变化"));
        }
        Ok(FileStamp {
            location,
            length: after.file_size(),
            modified: after.last_write_time(),
            created: after.creation_time(),
        })
    }

    pub fn location(file: &File) -> Result<FileLocation> {
        let mut info = FILE_ID_INFO::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&mut info as *mut FILE_ID_INFO).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok == 0 || info.FileId.Identifier.iter().all(|byte| *byte == 0) {
            return Err(err(
                "IDENTITY_FILE_UNAVAILABLE",
                format!("无法确认录音文件 ID：{}", std::io::Error::last_os_error()),
            ));
        }
        let mut buffer = vec![0u16; 32768];
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                VOLUME_NAME_GUID,
            )
        } as usize;
        if length == 0 || length >= buffer.len() {
            return Err(err("IDENTITY_FILE_UNAVAILABLE", "无法确认录音卷 GUID 路径"));
        }
        let final_path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length]));
        Ok(FileLocation {
            final_path,
            volume_serial: info.VolumeSerialNumber,
            file_id: info.FileId.Identifier,
        })
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;

    fn fixture(dir: &Path) -> (Connection, RecordSnapshot) {
        let db = Connection::open(dir.join("legacy.db")).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT NOT NULL, sample_rate INTEGER NOT NULL, record_date TEXT, product_model TEXT, barcode TEXT, labels TEXT, label_source TEXT, analyse_config TEXT); CREATE TABLE untouched(value TEXT); INSERT INTO untouched VALUES('keep');").unwrap();
        let path = dir.join("audio.wav");
        fs::write(&path, b"original recording").unwrap();
        let snapshot = RecordSnapshot {
            audio_data_id: "id-1".into(),
            file_path: path.to_str().unwrap().into(),
            sample_rate: 48000,
            record_date: Some("date".into()),
            product_model: Some("model".into()),
            barcode: Some("sn".into()),
            labels: Some("OK".into()),
            label_source: Some("auto".into()),
            analyse_config: Some("config".into()),
        };
        db.execute(
            "INSERT INTO audio_data_table VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                snapshot.audio_data_id,
                snapshot.file_path,
                snapshot.sample_rate,
                snapshot.record_date,
                snapshot.product_model,
                snapshot.barcode,
                snapshot.labels,
                snapshot.label_source,
                snapshot.analyse_config
            ],
        )
        .unwrap();
        (db, snapshot)
    }
    fn capture(db: &Connection, snapshot: &RecordSnapshot) -> RecordIdentity {
        let tx = db.unchecked_transaction().unwrap();
        let identity = capture_in_transaction(&tx, snapshot.clone()).unwrap();
        tx.commit().unwrap();
        identity
    }
    fn verify(db: &Connection, identity: &RecordIdentity) -> Result<()> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&identity.snapshot.file_path)
            .unwrap();
        let tx = db.unchecked_transaction().unwrap();
        let result = verify_in_transaction(&tx, identity, &file);
        tx.rollback().unwrap();
        result
    }

    #[test]
    fn install_is_additive_and_existing_rows_get_stable_generations() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot) = fixture(dir.path());
        install(&mut db).unwrap();
        let first = capture(&db, &snapshot);
        install(&mut db).unwrap();
        assert_eq!(capture(&db, &snapshot), first);
        assert!(verify(&db, &first).is_ok());
        assert_eq!(
            db.query_row("SELECT value FROM untouched", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "keep"
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(db);
        let mut reopened = Connection::open(dir.path().join("legacy.db")).unwrap();
        install(&mut reopened).unwrap();
        assert_eq!(capture(&reopened, &snapshot), first);
    }

    #[test]
    fn same_fields_after_delete_reinsert_or_replace_never_reuse_generation() {
        for statement in [
            "DELETE FROM audio_data_table WHERE audio_data_id='id-1'; INSERT INTO audio_data_table VALUES('id-1',?1,48000,'date','model','sn','OK','auto','config');",
            "INSERT OR REPLACE INTO audio_data_table VALUES('id-1',?1,48000,'date','model','sn','OK','auto','config');",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut db, snapshot) = fixture(dir.path());
            install(&mut db).unwrap();
            let old = capture(&db, &snapshot);
            let mut parts = statement.split(';').filter(|s| !s.trim().is_empty());
            let first = parts.next().unwrap();
            if first.contains("?1") { db.execute(first, [&snapshot.file_path]).unwrap(); }
            else { db.execute(first, []).unwrap(); db.execute(parts.next().unwrap(), [&snapshot.file_path]).unwrap(); }
            assert_eq!(verify(&db, &old).unwrap_err().0, "STALE_RECORD");
            assert_ne!(capture(&db, &snapshot).generation, old.generation);
        }
    }

    #[test]
    fn update_then_restore_and_rowid_changes_invalidate_old_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot) = fixture(dir.path());
        install(&mut db).unwrap();
        let old = capture(&db, &snapshot);
        db.execute(
            "UPDATE audio_data_table SET labels='NG' WHERE audio_data_id='id-1'",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE audio_data_table SET labels='OK' WHERE audio_data_id='id-1'",
            [],
        )
        .unwrap();
        assert_eq!(verify(&db, &old).unwrap_err().0, "STALE_RECORD");
        let second = capture(&db, &snapshot);
        db.execute(
            "UPDATE audio_data_table SET rowid=rowid+100 WHERE audio_data_id='id-1'",
            [],
        )
        .unwrap();
        assert_eq!(verify(&db, &second).unwrap_err().0, "STALE_RECORD");
    }

    #[test]
    fn rolled_back_legacy_change_does_not_invalidate_unchanged_record() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot) = fixture(dir.path());
        install(&mut db).unwrap();
        let old = capture(&db, &snapshot);
        db.execute_batch(
            "BEGIN IMMEDIATE; UPDATE audio_data_table SET barcode='changed'; ROLLBACK;",
        )
        .unwrap();
        assert!(verify(&db, &old).is_ok());
    }

    #[test]
    fn counter_is_bounded_after_many_legacy_events_and_invalidates_old_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot) = fixture(dir.path());
        install(&mut db).unwrap();
        let old = capture(&db, &snapshot);
        let before_pages: i64 = db
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        {
            let tx = db.transaction().unwrap();
            for _ in 0..10_000 {
                tx.execute(
                    "UPDATE audio_data_table SET labels=labels WHERE audio_data_id='id-1'",
                    [],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let after_pages: i64 = db
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            db.query_row(
                "SELECT generation FROM jingchen_record_identity_meta",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            10_000
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM jingchen_record_identity_meta",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert!(
            after_pages <= before_pages + 1,
            "counter pages grew from {before_pages} to {after_pages}"
        );
        assert_eq!(verify(&db, &old).unwrap_err().0, "STALE_RECORD");
    }

    #[test]
    fn generation_exhaustion_or_missing_counter_aborts_all_legacy_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot) = fixture(dir.path());
        install(&mut db).unwrap();
        db.execute(
            "UPDATE jingchen_record_identity_meta SET generation=9223372036854775806",
            [],
        )
        .unwrap();
        let old = capture(&db, &snapshot);
        db.execute(
            "UPDATE audio_data_table SET labels=labels WHERE audio_data_id='id-1'",
            [],
        )
        .unwrap();
        assert_eq!(
            db.query_row(
                "SELECT generation FROM jingchen_record_identity_meta",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            i64::MAX
        );
        assert_eq!(verify(&db, &old).unwrap_err().0, "IDENTITY_GUARD_INVALID");
        for sql in ["UPDATE audio_data_table SET labels='NG'", "DELETE FROM audio_data_table", "INSERT OR REPLACE INTO audio_data_table VALUES('id-1',?1,48000,'date','model','sn','OK','auto','config')"] {
            let result = if sql.contains("?1") { db.execute(sql, [&snapshot.file_path]) } else { db.execute(sql, []) };
            assert!(result.is_err(), "{sql}");
            assert_eq!(db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row.get::<_,i64>(0)).unwrap(), 1);
        }
        db.execute("DELETE FROM jingchen_record_identity_meta", [])
            .unwrap();
        assert!(db.execute("DELETE FROM audio_data_table", []).is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    #[ignore = "requires the legacy Python environment with PyQt6 and Peewee"]
    fn rust_installed_guards_are_safe_for_real_legacy_python_delete() {
        // This uses the real Peewee model and service against the same
        // temporary on-disk database that Rust migrates. Nothing under the
        // user's data directory is opened or modified.
        let project = std::env::var_os("JINGCHEN_TEST_PROJECT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .to_path_buf()
            });
        let script = r#"
import sys
from pathlib import Path
from PyQt6 import QtCore, QtGui, QtWidgets
from peewee import SqliteDatabase
from model.audio_data_table import AudioDataTable
from app.service.audio_data_service import AudioDataService

path, audio, action = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
db = SqliteDatabase(str(path), pragmas={'foreign_keys': 1})
db.bind([AudioDataTable], bind_refs=False, bind_backrefs=False)
db.connect()
if action == 'setup':
    db.create_tables([AudioDataTable])
    audio.write_bytes(b'legacy audio')
    AudioDataTable.create(audio_data_id='original', file_path=str(audio),
                          product_model='M1', sample_rate=44100, record_date='2026-05-08')
else:
    if action == 'unknown':
        db.execute_sql('CREATE TRIGGER disguise AFTER DELETE ON audio_data_table BEGIN '
                       'UPDATE jingchen_record_identity_meta SET generation=generation+1; '
                       'SELECT RAISE(IGNORE); END')
    elif action == 'temp':
        db.execute_sql('CREATE TEMP TRIGGER disguise AFTER DELETE ON audio_data_table BEGIN '
                       'UPDATE jingchen_record_identity_meta SET generation=generation+1; '
                       'SELECT RAISE(IGNORE); END')
    elif action == 'meta':
        db.execute_sql('CREATE TRIGGER extra_guard AFTER UPDATE ON jingchen_record_identity_meta '
                       'BEGIN SELECT RAISE(IGNORE); END')
    elif action == 'foreign':
        db.execute_sql('CREATE TABLE dependent(id INTEGER PRIMARY KEY, audio_id TEXT REFERENCES '
                       'audio_data_table(audio_data_id) ON DELETE CASCADE)')
        db.execute_sql("INSERT INTO dependent VALUES(1,'original')")
    elif action == 'missing':
        db.execute_sql('DROP TRIGGER jingchen_record_identity_delete')
    selected = AudioDataService().list_records()[0]
    try:
        AudioDataService().delete_record('original', expected_record=selected)
    except RuntimeError:
        if action == 'success':
            raise
        assert audio.read_bytes() == b'legacy audio'
        assert AudioDataTable.select().count() == 1
        assert db.execute_sql('SELECT generation FROM jingchen_record_identity_meta').fetchone() == (0,)
        assert not list(audio.parent.glob('.audio-delete-*.wav'))
        if action == 'foreign':
            assert db.execute_sql('SELECT count(*) FROM dependent').fetchone() == (1,)
    else:
        assert action == 'success'
        assert not audio.exists()
        assert AudioDataTable.select().count() == 0
        assert db.execute_sql('SELECT generation FROM jingchen_record_identity_meta').fetchone() == (1,)
db.close()
"#;
        for action in ["success", "unknown", "temp", "meta", "foreign", "missing"] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("legacy.db");
            let audio = dir.path().join("recording.wav");
            let run = |phase: &str| {
                let result = std::process::Command::new("python")
                    .current_dir(&project)
                    .env("QT_QPA_PLATFORM", "offscreen")
                    .arg("-c")
                    .arg(script)
                    .arg(&db)
                    .arg(&audio)
                    .arg(phase)
                    .output()
                    .expect("Python is required for the legacy compatibility test");
                assert!(
                    result.status.success(),
                    "legacy {phase} fixture failed: {}",
                    String::from_utf8_lossy(&result.stderr)
                );
            };
            run("setup");
            let mut conn = Connection::open(&db).unwrap();
            install(&mut conn).unwrap();
            drop(conn);
            run(action);
            let conn = Connection::open(&db).unwrap();
            let generation: i64 = conn
                .query_row(
                    "SELECT generation FROM jingchen_record_identity_meta",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(generation, if action == "success" { 1 } else { 0 });
        }
    }

    #[test]
    fn removed_or_modified_guard_invalidates_all_old_evidence_without_repair() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot) = fixture(dir.path());
        install(&mut db).unwrap();
        let old = capture(&db, &snapshot);
        db.execute_batch("DROP TRIGGER jingchen_record_identity_insert")
            .unwrap();
        assert_eq!(verify(&db, &old).unwrap_err().0, "IDENTITY_GUARD_INVALID");
        assert_eq!(install(&mut db).unwrap_err().0, "IDENTITY_GUARD_INVALID");
        let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND name='jingchen_record_identity_insert')", [], |row| row.get(0)).unwrap();
        assert!(!exists);
        // A guard gap remains detectable even if another client restores the
        // exact SQL before deletion: SQLite's schema generation has changed.
        db.execute_batch(INSERT_SQL).unwrap();
        assert_eq!(verify(&db, &old).unwrap_err().0, "IDENTITY_GUARD_INVALID");
    }

    #[test]
    fn unknown_main_or_local_temp_trigger_cannot_mask_generation_guard() {
        for trigger in [
            "CREATE TRIGGER disguise AFTER UPDATE ON audio_data_table BEGIN SELECT RAISE(IGNORE); END",
            "CREATE TEMP TRIGGER disguise AFTER UPDATE ON main.audio_data_table BEGIN SELECT RAISE(IGNORE); END",
            "CREATE TRIGGER disguise AFTER UPDATE ON jingchen_record_identity_meta BEGIN SELECT RAISE(IGNORE); END",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut db, snapshot) = fixture(dir.path());
            install(&mut db).unwrap();
            let old = capture(&db, &snapshot);
            db.execute_batch(trigger).unwrap();
            // The first two triggers actually suppress our own guard when
            // created later: restoring fields cannot make that safe.
            if trigger.contains(" ON audio_data_table ") || trigger.contains(" ON main.audio_data_table ") {
                db.execute_batch("UPDATE audio_data_table SET labels='NG'; UPDATE audio_data_table SET labels='OK';").unwrap();
                let current: i64 = db.query_row("SELECT generation FROM jingchen_record_identity_meta", [], |row| row.get(0)).unwrap();
                assert_eq!(current, old.generation);
            }
            let tx = db.unchecked_transaction().unwrap();
            assert_eq!(capture_in_transaction(&tx, snapshot).unwrap_err().0, "IDENTITY_GUARD_INVALID");
            tx.rollback().unwrap();
            assert_eq!(verify(&db, &old).unwrap_err().0, "IDENTITY_GUARD_INVALID");
            assert_eq!(install(&mut db).unwrap_err().0, "IDENTITY_GUARD_INVALID");
        }
    }

    #[test]
    fn installation_with_unknown_legacy_trigger_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, _) = fixture(dir.path());
        db.execute_batch("CREATE TRIGGER unknown AFTER UPDATE ON audio_data_table BEGIN SELECT RAISE(IGNORE); END").unwrap();
        assert_eq!(install(&mut db).unwrap_err().0, "IDENTITY_GUARD_INVALID");
        let installed: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='jingchen_record_identity_meta')", [], |row| row.get(0)).unwrap();
        assert!(!installed);
    }

    #[test]
    fn replaced_or_modified_file_is_rejected_even_if_database_row_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot) = fixture(dir.path());
        install(&mut db).unwrap();
        let old = capture(&db, &snapshot);
        fs::rename(&snapshot.file_path, dir.path().join("old.wav")).unwrap();
        fs::write(&snapshot.file_path, b"original recording").unwrap();
        assert_eq!(verify(&db, &old).unwrap_err().0, "STALE_AUDIO");
        let second = capture(&db, &snapshot);
        fs::write(&snapshot.file_path, b"different length recording").unwrap();
        assert_eq!(verify(&db, &second).unwrap_err().0, "STALE_AUDIO");
    }

    #[test]
    fn missing_or_symlink_file_never_receives_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot) = fixture(dir.path());
        install(&mut db).unwrap();
        fs::remove_file(&snapshot.file_path).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        assert!(capture_in_transaction(&tx, snapshot.clone()).is_err());
        tx.rollback().unwrap();
        let other = dir.path().join("other.wav");
        fs::write(&other, b"another recording").unwrap();
        if std::os::windows::fs::symlink_file(&other, &snapshot.file_path).is_ok() {
            let tx = db.unchecked_transaction().unwrap();
            assert!(capture_in_transaction(&tx, snapshot).is_err());
            tx.rollback().unwrap();
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{err, FileStamp, Result};
    use std::{fs::File, path::Path};
    pub fn capture(_: &Path) -> Result<FileStamp> {
        Err(err(
            "UNSUPPORTED_PLATFORM",
            "当前系统不提供安全录音身份凭证",
        ))
    }
    pub fn stamp(_: &File) -> Result<FileStamp> {
        Err(err(
            "UNSUPPORTED_PLATFORM",
            "当前系统不提供安全录音身份凭证",
        ))
    }
}
