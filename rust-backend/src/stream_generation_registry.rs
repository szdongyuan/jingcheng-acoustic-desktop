//! Experimental durable, one-use audio-stream generation reservations.
//!
//! This is not connected to device startup. All writers and the database file
//! must be controlled by one production arbiter before these reservations can
//! establish uniqueness. A restored, copied, replaced, or independently
//! modified database can reuse an old value. Installation and reservation can
//! block; do them before the time-critical capture stream starts.

use std::num::NonZeroU64;
use std::path::Path;
use std::time::Duration;

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};

const TABLE: &str = "CREATE TABLE audio_stream_generations_v1 (\n\
    generation INTEGER PRIMARY KEY AUTOINCREMENT,\n\
    request_id TEXT NOT NULL COLLATE BINARY UNIQUE,\n\
    reserved_at TEXT NOT NULL\n\
)";
const NO_UPDATE: &str = "CREATE TRIGGER audio_stream_generations_v1_no_update BEFORE UPDATE ON audio_stream_generations_v1 BEGIN SELECT RAISE(ABORT, 'stream generations are immutable'); END";
const NO_DELETE: &str = "CREATE TRIGGER audio_stream_generations_v1_no_delete BEFORE DELETE ON audio_stream_generations_v1 BEGIN SELECT RAISE(ABORT, 'stream generations are immutable'); END";
const NO_REPLACE: &str = "CREATE TRIGGER audio_stream_generations_v1_no_replace BEFORE INSERT ON audio_stream_generations_v1 WHEN EXISTS(SELECT 1 FROM audio_stream_generations_v1 WHERE request_id=NEW.request_id COLLATE BINARY OR (NEW.generation>0 AND generation=NEW.generation)) BEGIN SELECT RAISE(ABORT, 'stream generations are immutable'); END";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenerationRegistryError {
    Invalid(String),
    Database(String),
    /// The transaction may have committed. Inspect by the same request ID;
    /// do not create or publish a replacement generation for this attempt.
    CommitUncertain(String),
}
impl std::fmt::Display for GenerationRegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => write!(f, "invalid stream generation registry: {message}"),
            Self::Database(message) => write!(f, "stream generation database: {message}"),
            Self::CommitUncertain(message) => {
                write!(f, "stream generation commit outcome unknown: {message}")
            }
        }
    }
}
impl std::error::Error for GenerationRegistryError {}
type Result<T> = std::result::Result<T, GenerationRegistryError>;
fn database(error: impl std::fmt::Display) -> GenerationRegistryError {
    GenerationRegistryError::Database(error.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationReservation {
    pub request_id: String,
    pub generation: NonZeroU64,
    /// Informational only; this timestamp is not trigger timing.
    pub reserved_at: String,
}

/// This one-use value is returned only for a newly committed reservation. A
/// previously committed request can only be inspected, never started again.
#[must_use = "a committed generation must be used once or retained for recovery"]
#[derive(Debug)]
pub struct NewStreamGeneration {
    reservation: GenerationReservation,
}
impl NewStreamGeneration {
    pub fn reservation(&self) -> &GenerationReservation {
        &self.reservation
    }
    /// Consume the issuance permit. The returned number is only an identifier,
    /// not a reusable start permit; the owner must serialize startup, prevent
    /// reuse and revoke the active marker before stopping the stream.
    pub fn into_generation(self) -> NonZeroU64 {
        self.reservation.generation
    }
}

#[derive(Debug)]
pub enum GenerationReserveOutcome {
    New(NewStreamGeneration),
    ExistingNeedsInspection(GenerationReservation),
}

pub struct StreamGenerationRegistry {
    conn: Connection,
}
impl StreamGenerationRegistry {
    /// Open an existing local database; no capture stream may be active while
    /// this installation or any subsequent reservation performs blocking I/O.
    pub fn open(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(GenerationRegistryError::Invalid(
                "absolute database path is required".into(),
            ));
        }
        let metadata = std::fs::symlink_metadata(path).map_err(database)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(GenerationRegistryError::Invalid(
                "database must be an existing ordinary file".into(),
            ));
        }
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(database)?;
        conn.busy_timeout(Duration::from_secs(2))
            .map_err(database)?;
        conn.pragma_update(Some(rusqlite::DatabaseName::Main), "synchronous", "EXTRA")
            .map_err(database)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database)?;
        check_durability(&tx)?;
        let existing = schema_sql(&tx, "table", "audio_stream_generations_v1")?;
        match existing.as_deref() {
            None => {
                let occupied: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM main.sqlite_master WHERE name IN ('audio_stream_generations_v1_no_update','audio_stream_generations_v1_no_delete','audio_stream_generations_v1_no_replace') COLLATE NOCASE",
                    [], |row| row.get(0)).map_err(database)?;
                if occupied != 0 {
                    return Err(GenerationRegistryError::Invalid(
                        "generation schema name already occupied".into(),
                    ));
                }
                for sql in [TABLE, NO_UPDATE, NO_DELETE, NO_REPLACE] {
                    tx.execute_batch(sql).map_err(database)?;
                }
            }
            Some(TABLE) => {}
            Some(_) => {
                return Err(GenerationRegistryError::Invalid(
                    "generation table schema changed".into(),
                ))
            }
        }
        check_schema(&tx)?;
        tx.commit()
            .map_err(|e| GenerationRegistryError::CommitUncertain(e.to_string()))?;
        Ok(Self { conn })
    }

    /// Inspect one exact ID within a caller's read snapshot, without
    /// installing the registry on databases that predate generations.
    #[cfg(windows)]
    pub(crate) fn lookup_in_snapshot(
        tx: &Transaction<'_>,
        request_id: &str,
    ) -> Result<Option<GenerationReservation>> {
        if schema_sql(tx, "table", "audio_stream_generations_v1")?.is_none() {
            let occupied: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE name COLLATE NOCASE IN (
                    'audio_stream_generations_v1','audio_stream_generations_v1_no_update',
                    'audio_stream_generations_v1_no_delete','audio_stream_generations_v1_no_replace'))",
                [], |row| row.get(0),
            ).map_err(database)?;
            if occupied {
                return Err(GenerationRegistryError::Invalid(
                    "generation schema names are occupied without the registry table".into(),
                ));
            }
            return Ok(None);
        }
        check_schema(tx)?;
        find(tx, request_id)
    }

    /// Reusing an ID returns inspection-only evidence. A caller must retain
    /// the same request ID across a timeout or restart, never issue a new one.
    pub fn reserve(&mut self, request_id: &str) -> Result<GenerationReserveOutcome> {
        self.reserve_impl(request_id, false)
    }

    fn reserve_impl(
        &mut self,
        request_id: &str,
        fail_after_commit: bool,
    ) -> Result<GenerationReserveOutcome> {
        if request_id.is_empty()
            || request_id.len() > 128
            || !request_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(GenerationRegistryError::Invalid("unsafe request ID".into()));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database)?;
        check_durability(&tx)?;
        check_schema(&tx)?;
        if let Some(existing) = find(&tx, request_id)? {
            tx.commit()
                .map_err(|e| GenerationRegistryError::CommitUncertain(e.to_string()))?;
            return Ok(GenerationReserveOutcome::ExistingNeedsInspection(existing));
        }
        let previous: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(generation),0) FROM audio_stream_generations_v1",
                [],
                |row| row.get(0),
            )
            .map_err(database)?;
        if previous < 0 || previous == i64::MAX {
            return Err(GenerationRegistryError::Invalid(
                "generation space exhausted or invalid".into(),
            ));
        }
        let changes = tx.total_changes();
        tx.execute("INSERT INTO audio_stream_generations_v1(request_id,reserved_at) VALUES(?1,strftime('%Y-%m-%dT%H:%M:%fZ','now'))", params![request_id]).map_err(database)?;
        if tx.total_changes().checked_sub(changes) != Some(1) {
            return Err(GenerationRegistryError::Invalid(
                "unexpected reservation side effect".into(),
            ));
        }
        let reserved = find(&tx, request_id)?
            .ok_or_else(|| GenerationRegistryError::Invalid("reservation disappeared".into()))?;
        if reserved.generation.get() <= previous as u64 || reserved.reserved_at.is_empty() {
            return Err(GenerationRegistryError::Invalid(
                "generation did not advance".into(),
            ));
        }
        tx.commit()
            .map_err(|e| GenerationRegistryError::CommitUncertain(e.to_string()))?;
        if fail_after_commit {
            return Err(GenerationRegistryError::CommitUncertain(
                "injected lost response after commit".into(),
            ));
        }
        Ok(GenerationReserveOutcome::New(NewStreamGeneration {
            reservation: reserved,
        }))
    }
}

fn schema_sql(tx: &Transaction<'_>, kind: &str, name: &str) -> Result<Option<String>> {
    tx.query_row(
        "SELECT sql FROM main.sqlite_master WHERE type=?1 AND name=?2 COLLATE NOCASE",
        params![kind, name],
        |row| row.get(0),
    )
    .optional()
    .map_err(database)
}

fn check_schema(tx: &Transaction<'_>) -> Result<()> {
    for (kind, name, sql) in [
        ("table", "audio_stream_generations_v1", TABLE),
        (
            "trigger",
            "audio_stream_generations_v1_no_update",
            NO_UPDATE,
        ),
        (
            "trigger",
            "audio_stream_generations_v1_no_delete",
            NO_DELETE,
        ),
        (
            "trigger",
            "audio_stream_generations_v1_no_replace",
            NO_REPLACE,
        ),
    ] {
        if schema_sql(tx, kind, name)?.as_deref() != Some(sql) {
            return Err(GenerationRegistryError::Invalid(format!(
                "missing or changed {kind} {name}"
            )));
        }
    }
    let unknown: i64 = tx.query_row(
        "SELECT (SELECT COUNT(*) FROM main.sqlite_master WHERE type='trigger' AND tbl_name='audio_stream_generations_v1' COLLATE NOCASE AND name NOT IN ('audio_stream_generations_v1_no_update','audio_stream_generations_v1_no_delete','audio_stream_generations_v1_no_replace')) + (SELECT COUNT(*) FROM sqlite_temp_master WHERE type='trigger' AND tbl_name='audio_stream_generations_v1' COLLATE NOCASE)",
        [], |row| row.get(0)).map_err(database)?;
    if unknown != 0 {
        return Err(GenerationRegistryError::Invalid(
            "unrecognized generation trigger".into(),
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn verify_capture_generation(tx: &Transaction<'_>, request_id: &str, generation: u64) -> Result<()> {
    check_schema(tx)?;
    if !find(tx, request_id)?.is_some_and(|reservation| reservation.generation.get() == generation) {
        return Err(GenerationRegistryError::Invalid("bound recording stream generation does not match the original request".into()));
    }
    Ok(())
}

fn check_durability(tx: &Transaction<'_>) -> Result<()> {
    let sync: i64 = tx
        .query_row("PRAGMA main.synchronous", [], |row| row.get(0))
        .map_err(database)?;
    let mode: String = tx
        .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .map_err(database)?;
    if sync != 3
        || !["delete", "truncate", "persist", "wal"]
            .iter()
            .any(|candidate| mode.eq_ignore_ascii_case(candidate))
    {
        return Err(GenerationRegistryError::Invalid(
            "unsafe SQLite journal or synchronous mode".into(),
        ));
    }
    Ok(())
}

fn valid_utc_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 24 {
        return false;
    }
    for (index, &byte) in bytes.iter().enumerate() {
        let expected = match index {
            4 | 7 => Some(b'-'),
            10 => Some(b'T'),
            13 | 16 => Some(b':'),
            19 => Some(b'.'),
            23 => Some(b'Z'),
            _ => None,
        };
        if expected.map_or(!byte.is_ascii_digit(), |expected| byte != expected) {
            return false;
        }
    }
    let pair = |index: usize| (bytes[index] - b'0') * 10 + bytes[index + 1] - b'0';
    (1..=12).contains(&pair(5))
        && (1..=31).contains(&pair(8))
        && pair(11) <= 23
        && pair(14) <= 59
        && pair(17) <= 59
}

fn find(tx: &Transaction<'_>, request_id: &str) -> Result<Option<GenerationReservation>> {
    let row: Option<(Option<String>, Option<i64>, Option<String>)> = tx.query_row(
        "SELECT CASE WHEN typeof(request_id)='text' AND length(CAST(request_id AS BLOB))<=128 THEN request_id END, CASE WHEN typeof(generation)='integer' THEN generation END, CASE WHEN typeof(reserved_at)='text' AND length(CAST(reserved_at AS BLOB))<=64 THEN reserved_at END FROM main.audio_stream_generations_v1 WHERE request_id=?1 COLLATE BINARY",
        params![request_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional().map_err(database)?;
    row.map(|(id, generation, reserved_at)| {
        let (Some(id), Some(generation), Some(reserved_at)) = (id, generation, reserved_at) else {
            return Err(GenerationRegistryError::Invalid(
                "stored reservation has an invalid type or size".into(),
            ));
        };
        let generation = u64::try_from(generation)
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| GenerationRegistryError::Invalid("invalid stored generation".into()))?;
        if id != request_id || !valid_utc_timestamp(&reserved_at) {
            return Err(GenerationRegistryError::Invalid(
                "invalid stored reservation".into(),
            ));
        }
        Ok(GenerationReservation {
            request_id: id,
            generation,
            reserved_at,
        })
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database_path(directory: &Path) -> std::path::PathBuf {
        let path = directory.join("generations.db");
        Connection::open(&path).unwrap();
        path.canonicalize().unwrap()
    }

    fn new_value(outcome: GenerationReserveOutcome) -> u64 {
        match outcome {
            GenerationReserveOutcome::New(permit) => permit.into_generation().get(),
            GenerationReserveOutcome::ExistingNeedsInspection(_) => {
                panic!("expected new generation")
            }
        }
    }

    #[test]
    fn committed_values_advance_after_reopen_and_existing_requests_are_inspection_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = database_path(dir.path());
        let mut first = StreamGenerationRegistry::open(&path).unwrap();
        let one = new_value(first.reserve("request-one").unwrap());
        drop(first);
        let mut second = StreamGenerationRegistry::open(&path).unwrap();
        match second.reserve("request-one").unwrap() {
            GenerationReserveOutcome::ExistingNeedsInspection(existing) => {
                assert_eq!(existing.generation.get(), one)
            }
            GenerationReserveOutcome::New(_) => panic!("committed generation was issued twice"),
        }
        assert!(new_value(second.reserve("request-two").unwrap()) > one);
    }

    #[test]
    fn lost_commit_response_never_reissues_the_permit() {
        let dir = tempfile::tempdir().unwrap();
        let path = database_path(dir.path());
        let mut registry = StreamGenerationRegistry::open(&path).unwrap();
        assert!(matches!(
            registry.reserve_impl("lost", true),
            Err(GenerationRegistryError::CommitUncertain(_))
        ));
        drop(registry);
        let mut reopened = StreamGenerationRegistry::open(&path).unwrap();
        assert!(matches!(
            reopened.reserve("lost").unwrap(),
            GenerationReserveOutcome::ExistingNeedsInspection(_)
        ));
        assert!(new_value(reopened.reserve("fresh").unwrap()) > 1);
    }

    #[test]
    fn duplicate_racing_request_has_only_one_new_permit() {
        let dir = tempfile::tempdir().unwrap();
        let path = database_path(dir.path());
        let left = StreamGenerationRegistry::open(&path).unwrap();
        let right = StreamGenerationRegistry::open(&path).unwrap();
        let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
        let run = |mut registry: StreamGenerationRegistry,
                   gate: std::sync::Arc<std::sync::Barrier>| {
            std::thread::spawn(move || {
                gate.wait();
                registry.reserve("shared").unwrap()
            })
        };
        let a = run(left, gate.clone());
        let b = run(right, gate);
        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(
            results
                .iter()
                .filter(|outcome| matches!(outcome, GenerationReserveOutcome::New(_)))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|outcome| matches!(
                    outcome,
                    GenerationReserveOutcome::ExistingNeedsInspection(_)
                ))
                .count(),
            1
        );
    }

    #[test]
    fn independent_processes_serialize_same_and_distinct_requests() {
        const CHILD_ROOT: &str = "JINGCHEN_TEST_STREAM_GENERATION_CHILD_ROOT";
        const CHILD_SLOT: &str = "JINGCHEN_TEST_STREAM_GENERATION_CHILD_SLOT";
        const CHILD_REQUEST: &str = "JINGCHEN_TEST_STREAM_GENERATION_CHILD_REQUEST";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = std::path::PathBuf::from(root);
            let slot = std::env::var(CHILD_SLOT).unwrap();
            let request = std::env::var(CHILD_REQUEST).unwrap();
            let mut registry =
                StreamGenerationRegistry::open(&root.join("generations.db")).unwrap();
            std::fs::write(root.join(format!("ready-{slot}")), b"ready").unwrap();
            let start = std::time::Instant::now();
            while !root.join("go").exists() {
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
            let outcome = registry.reserve(&request).unwrap();
            let (kind, generation) = match outcome {
                GenerationReserveOutcome::New(permit) => ("new", permit.into_generation().get()),
                GenerationReserveOutcome::ExistingNeedsInspection(reservation) => {
                    ("existing", reservation.generation.get())
                }
            };
            std::fs::write(
                root.join(format!("answer-{slot}")),
                format!("{kind} {generation}"),
            )
            .unwrap();
            return;
        }

        for same_request in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let path = database_path(&root);
            drop(StreamGenerationRegistry::open(&path).unwrap());
            let mut children = Vec::new();
            for (slot, request) in [
                ("a", "request-a"),
                (
                    "b",
                    if same_request {
                        "request-a"
                    } else {
                        "request-b"
                    },
                ),
            ] {
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .arg("--exact").arg("stream_generation_registry::tests::independent_processes_serialize_same_and_distinct_requests")
                    .arg("--test-threads=1")
                    .env(CHILD_ROOT, &root).env(CHILD_SLOT, slot).env(CHILD_REQUEST, request)
                    .spawn().unwrap();
                children.push(child);
            }
            let start = std::time::Instant::now();
            while !root.join("ready-a").exists() || !root.join("ready-b").exists() {
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
            std::fs::write(root.join("go"), b"go").unwrap();
            for mut child in children {
                assert!(child.wait().unwrap().success());
            }
            let a = std::fs::read_to_string(root.join("answer-a")).unwrap();
            let b = std::fs::read_to_string(root.join("answer-b")).unwrap();
            let (kind_a, generation_a) = a.split_once(' ').unwrap();
            let (kind_b, generation_b) = b.split_once(' ').unwrap();
            if same_request {
                assert_ne!(kind_a, kind_b);
                assert_eq!(generation_a, generation_b);
            } else {
                assert_eq!((kind_a, kind_b), ("new", "new"));
                assert_ne!(generation_a, generation_b);
            }
        }
    }

    #[test]
    fn guard_tampering_extra_triggers_and_sqlite_replace_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = database_path(dir.path());
        let mut registry = StreamGenerationRegistry::open(&path).unwrap();
        let value = new_value(registry.reserve("original").unwrap());
        assert!(registry
            .conn
            .execute("DELETE FROM audio_stream_generations_v1", [])
            .is_err());
        assert!(registry
            .conn
            .execute(
                "UPDATE audio_stream_generations_v1 SET request_id='changed'",
                []
            )
            .is_err());
        assert!(registry.conn.execute("INSERT OR REPLACE INTO audio_stream_generations_v1(generation,request_id,reserved_at) VALUES(?1,'replacement','now')", params![value]).is_err());
        assert!(registry.conn.execute("INSERT OR REPLACE INTO audio_stream_generations_v1(request_id,reserved_at) VALUES('original','now')", []).is_err());
        registry.conn.execute_batch("CREATE TEMP TRIGGER disguise AFTER INSERT ON main.audio_stream_generations_v1 BEGIN SELECT RAISE(IGNORE); END").unwrap();
        assert!(matches!(
            registry.reserve("next"),
            Err(GenerationRegistryError::Invalid(_))
        ));
        registry
            .conn
            .execute_batch(
                "DROP TRIGGER disguise; DROP TRIGGER audio_stream_generations_v1_no_delete",
            )
            .unwrap();
        assert!(matches!(
            registry.reserve("next"),
            Err(GenerationRegistryError::Invalid(_))
        ));
    }

    #[test]
    fn exhausted_integer_space_cannot_wrap_or_reuse_a_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = database_path(dir.path());
        let mut registry = StreamGenerationRegistry::open(&path).unwrap();
        registry.conn.execute("INSERT INTO audio_stream_generations_v1(generation,request_id,reserved_at) VALUES(?1,'last','2026-11-16T12:00:00.000Z')", params![i64::MAX]).unwrap();
        assert!(matches!(
            registry.reserve("overflow"),
            Err(GenerationRegistryError::Invalid(_))
        ));
        assert!(matches!(
            registry.reserve("last").unwrap(),
            GenerationReserveOutcome::ExistingNeedsInspection(_)
        ));
    }

    #[test]
    fn oversized_or_malformed_stored_timestamps_are_not_copied_or_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = database_path(dir.path());
        let mut registry = StreamGenerationRegistry::open(&path).unwrap();
        let huge = "x".repeat(5 * 1024 * 1024);
        registry
            .conn
            .execute(
                "INSERT INTO audio_stream_generations_v1(request_id,reserved_at) VALUES('huge',?1)",
                params![huge],
            )
            .unwrap();
        registry.conn.execute("INSERT INTO audio_stream_generations_v1(request_id,reserved_at) VALUES('bad','2026-99-99T99:99:99.999Z')", []).unwrap();
        assert!(matches!(
            registry.reserve("huge"),
            Err(GenerationRegistryError::Invalid(_))
        ));
        assert!(matches!(
            registry.reserve("bad"),
            Err(GenerationRegistryError::Invalid(_))
        ));
    }
}
