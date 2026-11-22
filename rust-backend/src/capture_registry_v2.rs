//! Windows-only capture reservations tied to an open directory chain.
//!
//! The capture session reserves before input starts; the sidecar also reads
//! recovery snapshots. Reservations and business commits belong outside the
//! input pump: SQLite commits and legacy-table checks can block. Participants
//! must use the same trusted database and cooperating storage lease.
//! The v1 freeze below only blocks new v1 table inserts: it cannot revoke an
//! already-issued permit, stop an old program from writing files or another
//! database, or protect a database whose schema has been externally changed.
//!
//! v1 rows remain v1, including after reopen; their current directories are
//! never used to manufacture a stronger historical identity. v2 records a
//! directory identity obtained from the same pinned handles retained by its
//! one-use permit. A committed row is recovery evidence, not a reusable
//! authorization. A commit or response failure is explicitly uncertain.
//!
//! The immutable reservation records the drive-letter request. The bound
//! journal records the created handle's volume-GUID location and file ID.
//! The bound journal authorizes business commits with verified audio and
//! approved timing; the registry retains their same-transaction witnesses.
//! v1 timestamps were not covered by the v1 checksum; their format can be
//! checked, but their historical value cannot be authenticated or reconstructed.

#![cfg(windows)]

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Globalization::{
    CompareStringOrdinal, CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN,
};

use crate::anchored_wav::{
    AnchorError, AnchorErrorKind, AnchoredDirectory, AnchoredWav, DirectoryIdentity,
};
use crate::capture_manifest::CaptureManifest;
use crate::stream_generation_registry::{GenerationRegistryError, StreamGenerationRegistry};

const MAX_MANIFEST_BYTES: usize = 128 * 1024;
const MAX_JSON_DEPTH: usize = 64;
const MAX_PATH_BYTES: usize = 32768;
const MAX_ID_BYTES: usize = 128;
const RECOVERY_SQL_WINDOW: Duration = Duration::from_secs(4);
const PARTIAL_RECOVERY_PAGE_SIZE: usize = 32;
const PARTIAL_RECOVERY_SQL_WINDOW: Duration = Duration::from_millis(75);

// These definitions intentionally match v1 exactly. Never repair a damaged or
// altered v1 schema in place; an incompatible schema requires inspection.
const V1_TABLE: &str = "CREATE TABLE capture_reservations_v1 (\n\
    request_id TEXT NOT NULL PRIMARY KEY,\n\
    run_id TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    audio_data_id TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    wav_path TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    directory_id BLOB NOT NULL,\n\
    leaf_name TEXT NOT NULL COLLATE NOCASE,\n\
    manifest_json BLOB NOT NULL,\n\
    integrity_sha256 BLOB NOT NULL,\n\
    reserved_at TEXT NOT NULL,\n\
    UNIQUE(directory_id, leaf_name)\n\
)";
const V1_UPDATE: &str = "CREATE TRIGGER capture_reservations_v1_no_update BEFORE UPDATE ON capture_reservations_v1 BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";
const V1_DELETE: &str = "CREATE TRIGGER capture_reservations_v1_no_delete BEFORE DELETE ON capture_reservations_v1 BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";
const V1_REPLACE: &str = "CREATE TRIGGER capture_reservations_v1_no_replace BEFORE INSERT ON capture_reservations_v1 WHEN EXISTS(SELECT 1 FROM capture_reservations_v1 WHERE request_id=NEW.request_id OR run_id IN (NEW.run_id,NEW.audio_data_id) OR audio_data_id IN (NEW.run_id,NEW.audio_data_id) OR wav_path=NEW.wav_path OR (directory_id=NEW.directory_id AND leaf_name=NEW.leaf_name)) BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";
const V1_INDEX: &str = "CREATE INDEX capture_reservations_v1_leaf ON capture_reservations_v1(leaf_name COLLATE NOCASE)";
const V1_FREEZE: &str = "CREATE TRIGGER capture_reservations_v1_freeze_for_v2 BEFORE INSERT ON capture_reservations_v1 BEGIN SELECT RAISE(ABORT, 'v1 capture reservations are frozen'); END";

const V2_TABLE: &str = "CREATE TABLE capture_reservations_v2 (\n\
    request_id TEXT NOT NULL PRIMARY KEY,\n\
    run_id TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    audio_data_id TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    logical_wav_path TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    leaf_name TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    resolved_guid_directory TEXT NOT NULL,\n\
    directory_identity BLOB NOT NULL,\n\
    manifest_json BLOB NOT NULL,\n\
    integrity_sha256 BLOB NOT NULL,\n\
    reserved_at TEXT NOT NULL\n\
)";
const V2_UPDATE: &str = "CREATE TRIGGER capture_reservations_v2_no_update BEFORE UPDATE ON capture_reservations_v2 BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";
const V2_DELETE: &str = "CREATE TRIGGER capture_reservations_v2_no_delete BEFORE DELETE ON capture_reservations_v2 BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";
const V2_REPLACE: &str = "CREATE TRIGGER capture_reservations_v2_no_replace BEFORE INSERT ON capture_reservations_v2 WHEN EXISTS(SELECT 1 FROM capture_reservations_v2 WHERE request_id=NEW.request_id OR run_id IN (NEW.run_id,NEW.audio_data_id) OR audio_data_id IN (NEW.run_id,NEW.audio_data_id) OR logical_wav_path=NEW.logical_wav_path OR leaf_name=NEW.leaf_name) BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";

const COMMIT_WITNESS_TABLE: &str = "CREATE TABLE capture_metadata_commits_v2 (\n\
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES capture_reservations_v2(request_id),\n\
    witness_sha256 BLOB NOT NULL CHECK(typeof(witness_sha256)='blob' AND length(witness_sha256)=32)\n\
)";
const COMMIT_WITNESS_UPDATE: &str = "CREATE TRIGGER capture_metadata_commits_v2_no_update BEFORE UPDATE ON capture_metadata_commits_v2 BEGIN SELECT RAISE(ABORT, 'capture metadata witness is immutable'); END";
const COMMIT_WITNESS_DELETE: &str = "CREATE TRIGGER capture_metadata_commits_v2_no_delete BEFORE DELETE ON capture_metadata_commits_v2 BEGIN SELECT RAISE(ABORT, 'capture metadata witness is immutable'); END";
const COMMIT_WITNESS_REPLACE: &str = "CREATE TRIGGER capture_metadata_commits_v2_no_replace BEFORE INSERT ON capture_metadata_commits_v2 WHEN EXISTS(SELECT 1 FROM capture_metadata_commits_v2 WHERE request_id=NEW.request_id) BEGIN SELECT RAISE(ABORT, 'capture metadata witness is immutable'); END";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryV2Error {
    pub code: &'static str,
    pub message: String,
}
impl std::fmt::Display for RegistryV2Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for RegistryV2Error {}
type Result<T> = std::result::Result<T, RegistryV2Error>;
fn err(code: &'static str, message: impl Into<String>) -> RegistryV2Error {
    RegistryV2Error {
        code,
        message: message.into(),
    }
}
fn db_error(error: impl std::fmt::Display) -> RegistryV2Error {
    err("DATABASE_ERROR", format!("reservation database: {error}"))
}

pub(crate) const DATABASE_READ_BUSY: &str = "DATABASE_READ_BUSY";
pub(crate) const DATABASE_READ_TIMEOUT: &str = "DATABASE_READ_TIMEOUT";

fn read_db_error(error: rusqlite::Error) -> RegistryV2Error {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            err(DATABASE_READ_BUSY, format!("reservation database: {error}"))
        }
        _ => db_error(error),
    }
}

/// Read-only occupancy of a request ID. Neither a free ID nor an existing
/// receipt grants permission to open a source or create a WAV.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStartStatus {
    Unused,
    StreamReserved,
    CaptureReserved,
}

/// Legacy recovery evidence. This weak 16-byte identity is never upgraded.
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyReservation {
    pub request_id: String,
    pub manifest: CaptureManifest,
    pub manifest_json: Vec<u8>,
    pub weak_directory_id: Vec<u8>,
    /// v1 did not include its timestamp in the checksum; it is informational.
    pub reserved_at: String,
}

/// Read-only data; possessing or cloning it does not authorize creation.
#[derive(Debug, Clone, PartialEq)]
pub struct ReservationV2 {
    pub request_id: String,
    pub manifest: CaptureManifest,
    pub manifest_json: Vec<u8>,
    pub directory_identity: DirectoryIdentity,
    pub resolved_guid_directory: PathBuf,
    pub reserved_at: String,
}

impl ReservationV2 {
    pub(crate) fn fingerprint(&self) -> Result<[u8; 32]> {
        let identity = serde_json::to_vec(&self.directory_identity).map_err(db_error)?;
        let directory = self.resolved_guid_directory.to_str()
            .ok_or_else(|| err("INVALID_PATH", "reservation directory is not Unicode"))?;
        Ok(v2_digest(
            &self.request_id, &identity, directory, &self.reserved_at, &self.manifest_json,
        ))
    }
}

/// Bounded V2 index slice for a subsequent terminal checkpoint inspection.
/// IDs from this list grant no permission to open recording data.
#[derive(Debug, PartialEq, Eq)]
pub struct PartialRecoveryCandidates {
    pub request_ids: Vec<String>,
    pub next_cursor: Option<String>,
}

/// State of the original reservation index, without installing schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingRecoveryIndexState {
    Ready,
    LegacyOnly,
    Absent,
}

/// These are index hints, not verified manifests, audio, or permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingRecoveryState {
    Unchecked,
    LegacyConflict,
    CommitConflict,
    CommitUnverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingRecoveryCandidate {
    pub request_id: String,
    /// Unverified UTC reservation time as stored by SQLite `datetime('now')`;
    /// it is neither the trigger time nor a recording-completion time.
    pub reserved_at: Option<String>,
    pub state: PendingRecoveryState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingRecoveryCandidates {
    pub index_state: PendingRecoveryIndexState,
    pub items: Vec<PendingRecoveryCandidate>,
    /// Opaque boundary of the last examined row, including filtered rows.
    pub next_cursor: Option<String>,
}

/// The only initial creation authority. It retains the exact anchor that was
/// measured and committed. Dropping it leaves the committed row for recovery.
///
/// ```compile_fail
/// use jingchen_backend::capture_registry_v2::NewCapturePermitV2;
/// fn duplicate(permit: &NewCapturePermitV2) -> NewCapturePermitV2 { permit.clone() }
/// ```
///
/// ```compile_fail
/// use jingchen_backend::capture_registry_v2::NewCapturePermitV2;
/// fn forge() -> NewCapturePermitV2 { NewCapturePermitV2 {} }
/// ```
#[must_use = "a committed reservation must be consumed once or retained for recovery"]
pub struct NewCapturePermitV2 {
    reservation: ReservationV2,
    anchor: AnchoredDirectory,
    origin: ReservationOrigin,
}

#[derive(Debug, Clone)]
pub(crate) struct ReservationOrigin(Arc<()>);

/// A verified pair returned after the one-use permit created the WAV. Keeping
/// it together prevents accidentally associating the fresh handle with a
/// different reservation before a trusted consumer explicitly takes both.
/// This is not a durable journal or permission to report a recording result.
#[derive(Debug)]
#[must_use = "a created WAV and its reservation require recovery if unused"]
pub(crate) struct ReservedAnchoredWav {
    reservation: ReservationV2,
    file: AnchoredWav,
    origin: ReservationOrigin,
}
impl ReservedAnchoredWav {
    pub(crate) fn into_parts(self) -> (ReservationV2, AnchoredWav) {
        (self.reservation, self.file)
    }

    pub(crate) fn into_bound_parts(self) -> (ReservationV2, AnchoredWav, ReservationOrigin) {
        (self.reservation, self.file, self.origin)
    }
}

impl std::fmt::Debug for NewCapturePermitV2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewCapturePermitV2")
            .field("reservation", &self.reservation)
            .finish_non_exhaustive()
    }
}
impl NewCapturePermitV2 {
    pub fn reservation(&self) -> &ReservationV2 {
        &self.reservation
    }

    /// Consume the permit exactly once. An error can still mean that an empty
    /// file exists; retain the returned reservation and inspect possible_file.
    /// This API does not create a journal or authorize a business result.
    pub fn create_empty(
        self,
    ) -> std::result::Result<(ReservationV2, AnchoredWav), (ReservationV2, AnchorError)> {
        self.create_empty_paired()
            .map(ReservedAnchoredWav::into_parts)
    }

    /// Crate-internal paired form for the trusted writer handoff.
    /// Until the caller consumes it, the reservation cannot be substituted.
    pub(crate) fn create_empty_paired(
        self,
    ) -> std::result::Result<ReservedAnchoredWav, (ReservationV2, AnchorError)> {
        let Self {
            reservation,
            anchor,
            origin,
        } = self;
        let leaf = reservation
            .manifest
            .wav_path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("validated immutable reservation has an ASCII leaf");
        match anchor.create_wav(leaf, &reservation.directory_identity) {
            Ok(file)
                if file.resolved_guid_path().parent()
                    == Some(reservation.resolved_guid_directory.as_path()) =>
            {
                Ok(ReservedAnchoredWav {
                    reservation,
                    file,
                    origin,
                })
            }
            Ok(file) => {
                let possible_file = Some(file.resolved_guid_path().to_owned());
                Err((
                    reservation,
                    AnchorError {
                        kind: AnchorErrorKind::CreatedUnverified,
                        message: "created file parent differs from the committed GUID directory"
                            .into(),
                        possible_file,
                    },
                ))
            }
            Err(error) => Err((reservation, error)),
        }
    }
}

#[derive(Debug)]
pub enum ReserveV2Outcome {
    New(NewCapturePermitV2),
    ExistingV1NeedsRecovery(LegacyReservation),
    ExistingV2NeedsRecovery(ReservationV2),
}

pub struct CaptureRegistryV2 {
    conn: Connection,
    origin: ReservationOrigin,
    schema_version: i64,
}
impl CaptureRegistryV2 {
    /// Upgrade an existing legacy DB atomically. The caller must exclude all
    /// older processes first; the v1 freeze is not process arbitration.
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Self::open_existing_writer(path, Duration::from_secs(2))?;
        conn.prepare("SELECT audio_data_id, file_path FROM audio_data_table LIMIT 0")
            .map_err(db_error)?;
        let schema_version = install_schema(&mut conn)?;
        Ok(Self {
            conn,
            origin: ReservationOrigin(Arc::new(())),
            schema_version,
        })
    }

    /// A short-lived writer for a mutation on an already witnessed capture.
    /// This neither installs schema nor issues a new reservation.
    pub(crate) fn open_existing_writer(path: &Path, busy_timeout: Duration) -> Result<Connection> {
        if !path.is_absolute() {
            return Err(err("INVALID_PATH", "database path must be absolute"));
        }
        let meta = std::fs::symlink_metadata(path).map_err(db_error)?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(err(
                "INVALID_DATABASE",
                "database must be an existing ordinary file",
            ));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(db_error)?;
        conn.busy_timeout(busy_timeout).map_err(db_error)?;
        conn.pragma_update(Some(rusqlite::DatabaseName::Main), "foreign_keys", "ON")
            .map_err(db_error)?;
        prepare_durability(&conn)?;
        Ok(conn)
    }

    /// New is returned only after the exact identity and manifest are committed
    /// together. Existing rows always require recovery, including after restart.
    pub fn reserve(&mut self, request_id: &str, manifest_json: &[u8]) -> Result<ReserveV2Outcome> {
        reserve_impl(
            &mut self.conn,
            &self.origin,
            &mut self.schema_version,
            request_id,
            manifest_json,
            &NoFaults,
        )
    }

    /// Inspect all immutable receipts and legacy path ancestry explicitly.
    /// Normal admission only inspects the requested receipt and conflicts.
    pub fn audit_history(&mut self) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(db_error)?;
        validate_schema(&tx)?;
        audit_reservations(&tx)?;
        audit_legacy_paths(&tx)?;
        self.schema_version = schema_version(&tx)?;
        Ok(())
    }

    /// Inspect one original v2 receipt through a dedicated read-only SQLite
    /// connection. No schema is installed and no creation permit is issued.
    /// A v1 receipt with this ID is explicitly reported as legacy instead of
    /// being upgraded or mistaken for a missing v2 request. The caller must
    /// select the authoritative DB and coordinate any concurrent writers.
    /// The exact receipt and SQLite value sizes are bounded, but filesystem I/O
    /// and SQLite schema loading have no guaranteed wall-clock upper bound.
    pub fn lookup_read_only(path: &Path, request_id: &str) -> Result<Option<ReservationV2>> {
        Self::lookup_read_only_with(path, request_id, |_, reservation| Ok(reservation))
    }

    /// Read at most one slice of the immutable V2 request index. Bound the
    /// examined keys before eliminating committed or conflicting receipts so
    /// even a page with no recovery candidates advances without a full scan.
    pub fn partial_recovery_candidates(
        path: &Path,
        cursor: Option<&str>,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<PartialRecoveryCandidates> {
        if let Some(cursor) = cursor {
            valid_id(cursor)?;
        }
        Self::read_only_snapshot(path, PARTIAL_RECOVERY_SQL_WINDOW, cancelled, |tx| {
            read_partial_recovery_keys(tx, cursor)
        })
    }

    /// Page the newest V2 reservation rows without opening their manifests or
    /// WAVs. The default candidate view omits well-formed witness values.
    /// Including them allows exact-ID checks of witnessed or missing records.
    /// Pages are not a snapshot across calls. Insertions, VACUUM, or external
    /// schema manipulation may change what later pages observe; a cursor whose
    /// boundary row no longer matches is explicitly rejected.
    pub fn pending_recovery_candidates(
        path: &Path,
        cursor: Option<&str>,
        include_committed: bool,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<PendingRecoveryCandidates> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let boundary = cursor.map(decode_pending_cursor).transpose()?;
        let was_cancelled = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&was_cancelled);
        let result = Self::read_only_snapshot(
            path,
            PARTIAL_RECOVERY_SQL_WINDOW,
            move || {
                let stopped = cancelled();
                if stopped { observed.store(true, Ordering::Release); }
                stopped
            },
            |tx| read_pending_recovery_keys(tx, boundary.as_ref(), include_committed),
        );
        if was_cancelled.load(Ordering::Acquire) {
            return Err(err("CANCELLED", "reservation lookup cancelled"));
        }
        result
    }

    /// Check both immutable registries in one short read transaction on an
    /// already opened connection. The caller must serialize final admission
    /// with the recording storage lease and handle existing IDs as replays.
    pub fn start_status(conn: &Connection, request_id: &str) -> Result<CaptureStartStatus> {
        valid_id(request_id)?;
        let tx = conn.unchecked_transaction().map_err(db_error)?;
        let status = Self::start_status_in_snapshot(&tx, request_id)?;
        tx.commit().map_err(db_error)?;
        Ok(status)
    }

    /// Check receipt identity in the caller's existing selection snapshot.
    pub fn start_status_in_snapshot(
        tx: &Transaction<'_>,
        request_id: &str,
    ) -> Result<CaptureStartStatus> {
        valid_id(request_id)?;
        let status = match Self::lookup_in_snapshot(tx, request_id) {
            Ok(Some(_)) => CaptureStartStatus::CaptureReserved,
            Err(error) if error.code == "LEGACY_RESERVATION" => CaptureStartStatus::CaptureReserved,
            Err(error) => return Err(error),
            Ok(None) => match StreamGenerationRegistry::lookup_in_snapshot(tx, request_id)
                .map_err(|error| match error {
                    GenerationRegistryError::Invalid(_) => {
                        err("INVALID_REGISTRY", error.to_string())
                    }
                    _ => db_error(error),
                })? {
                Some(_) => CaptureStartStatus::StreamReserved,
                None => CaptureStartStatus::Unused,
            },
        };
        Ok(status)
    }

    pub(crate) fn lookup_read_only_with<T, E>(
        path: &Path,
        request_id: &str,
        inspect: impl FnOnce(&Transaction<'_>, ReservationV2) -> std::result::Result<T, E>,
    ) -> std::result::Result<Option<T>, E>
    where
        E: From<RegistryV2Error>,
    {
        Self::lookup_read_only_with_cancellation(path, request_id, || false, inspect)
    }

    pub(crate) fn lookup_read_only_with_cancellation<T, E>(
        path: &Path,
        request_id: &str,
        is_cancelled: impl Fn() -> bool + Send + 'static,
        inspect: impl FnOnce(&Transaction<'_>, ReservationV2) -> std::result::Result<T, E>,
    ) -> std::result::Result<Option<T>, E>
    where
        E: From<RegistryV2Error>,
    {
        Self::lookup_read_only_with_duration(
            path,
            request_id,
            RECOVERY_SQL_WINDOW,
            is_cancelled,
            inspect,
        )
    }

    pub(crate) fn lookup_read_only_with_duration<T, E>(
        path: &Path,
        request_id: &str,
        sql_window: Duration,
        is_cancelled: impl Fn() -> bool + Send + 'static,
        inspect: impl FnOnce(&Transaction<'_>, ReservationV2) -> std::result::Result<T, E>,
    ) -> std::result::Result<Option<T>, E>
    where
        E: From<RegistryV2Error>,
    {
        valid_id(request_id)?;
        Self::read_only_snapshot(path, sql_window, is_cancelled, |tx| {
            Self::lookup_in_snapshot(tx, request_id)?
                .map(|reservation| inspect(tx, reservation))
                .transpose()
        })
    }

    pub(crate) fn read_only_snapshot<T, E>(
        path: &Path,
        sql_window: Duration,
        is_cancelled: impl Fn() -> bool + Send + 'static,
        inspect: impl FnOnce(&Transaction<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<RegistryV2Error>,
    {
        if is_cancelled() {
            return Err(err("CANCELLED", "reservation lookup cancelled").into());
        }
        let mut conn = Self::open_read_only(path)?;
        conn.busy_timeout(sql_window.min(Duration::from_millis(250)))
            .map_err(db_error)?;
        let deadline = Instant::now() + sql_window;
        let timed_out = Arc::new(AtomicBool::new(false));
        let mark_timeout = Arc::clone(&timed_out);
        conn.progress_handler(
            1000,
            Some(move || {
                if is_cancelled() {
                    return true;
                }
                if Instant::now() >= deadline {
                    mark_timeout.store(true, Ordering::Relaxed);
                    return true;
                }
                false
            }),
        );
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(read_db_error)?;
        let result = inspect(&tx);
        if result.is_err() && timed_out.load(Ordering::Relaxed) {
            return Err(err(DATABASE_READ_TIMEOUT, "reservation lookup exceeded its read window").into());
        }
        result
    }

    fn open_read_only(path: &Path) -> Result<Connection> {
        if !path.is_absolute() {
            return Err(err("INVALID_PATH", "database path must be absolute"));
        }
        let metadata = std::fs::symlink_metadata(path).map_err(db_error)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(err(
                "INVALID_DATABASE",
                "database must be an existing ordinary file",
            ));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(read_db_error)?;
        conn.busy_timeout(Duration::from_millis(250))
            .map_err(db_error)?;
        conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, 1024 * 1024);
        conn.execute_batch("PRAGMA query_only=ON")
            .map_err(read_db_error)?;
        Ok(conn)
    }

    pub(crate) fn lookup_in_snapshot(tx: &Transaction<'_>, request_id: &str) -> Result<Option<ReservationV2>> {
        let unexpected_object: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type != 'table' AND (name = 'capture_reservations_v1' COLLATE NOCASE OR name = 'capture_reservations_v2' COLLATE NOCASE))",
            [], |row| row.get(0),
        ).map_err(read_db_error)?;
        if unexpected_object {
            return Err(err(
                "INVALID_SCHEMA",
                "capture reservation object is not a table",
            ));
        }
        let v1 = schema_sql(tx, "table", "capture_reservations_v1")?;
        let v2 = schema_sql(tx, "table", "capture_reservations_v2")?;
        if v1.as_deref().is_some_and(|sql| sql != V1_TABLE)
            || v2.as_deref().is_some_and(|sql| sql != V2_TABLE)
            || (v2.is_some() && v1.is_none())
        {
            return Err(err(
                "INVALID_SCHEMA",
                "capture reservation schema is incompatible",
            ));
        }
        let legacy = if v1.is_some() {
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.capture_reservations_v1 INDEXED BY sqlite_autoindex_capture_reservations_v1_1 WHERE request_id = ?1 COLLATE BINARY)",
                [request_id], |row| row.get::<_, bool>(0),
            ).map_err(db_error)?
        } else {
            false
        };
        let found = if v2.is_some() {
            validate_schema(tx)?;
            read_v2_rows(tx, Some(request_id))?
        } else {
            None
        };
        if legacy {
            return Err(err(
                if found.is_some() {
                    "INVALID_REGISTRY"
                } else {
                    "LEGACY_RESERVATION"
                },
                "legacy reservation requires separate manual inspection",
            ));
        }
        Ok(found)
    }

    pub(crate) fn connection_for(&mut self, origin: &ReservationOrigin) -> Result<&mut Connection> {
        if !Arc::ptr_eq(&self.origin.0, &origin.0) {
            return Err(err(
                "RESERVATION_DATABASE_MISMATCH",
                "commit requires the registry that issued the permit",
            ));
        }
        prepare_durability(&self.conn)?;
        Ok(&mut self.conn)
    }
}

fn read_partial_recovery_keys(
    tx: &Transaction<'_>,
    cursor: Option<&str>,
) -> Result<PartialRecoveryCandidates> {
    let has_v2: Option<(String, Option<String>)> = tx.query_row(
        "SELECT type,sql FROM main.sqlite_master WHERE name='capture_reservations_v2' COLLATE NOCASE",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(db_error)?;
    let mut candidates = PartialRecoveryCandidates {
        request_ids: Vec::with_capacity(PARTIAL_RECOVERY_PAGE_SIZE),
        next_cursor: None,
    };
    let Some((kind, definition)) = has_v2 else {
        return Ok(candidates);
    };
    if kind != "table" || definition.as_deref() != Some(V2_TABLE) {
        return Err(err(
            "INVALID_SCHEMA",
            "capture reservation schema is incompatible",
        ));
    }
    validate_schema(tx)?;
    let witness = if validate_metadata_witness_schema(tx)? {
        "EXISTS(SELECT 1 FROM main.capture_metadata_commits_v2 AS commit_index
           WHERE commit_index.request_id=receipt.request_id COLLATE BINARY)"
    } else {
        "0"
    };
    let after = if cursor.is_some() {
        "WHERE request_id > ?1 COLLATE BINARY"
    } else {
        ""
    };
    let sql = format!(
        "WITH receipt AS MATERIALIZED (
             SELECT request_id
             FROM main.capture_reservations_v2 INDEXED BY sqlite_autoindex_capture_reservations_v2_1
             {after} ORDER BY request_id COLLATE BINARY LIMIT {PARTIAL_RECOVERY_PAGE_SIZE}
         )
         SELECT CASE WHEN typeof(receipt.request_id)='text'
                       AND length(CAST(receipt.request_id AS BLOB)) BETWEEN 1 AND {MAX_ID_BYTES}
                     THEN receipt.request_id END,
                {witness} OR EXISTS(SELECT 1 FROM main.capture_reservations_v1 AS v1
                      WHERE v1.request_id=receipt.request_id COLLATE BINARY)
         FROM receipt ORDER BY receipt.request_id COLLATE BINARY"
    );
    let mut stmt = tx.prepare(&sql).map_err(db_error)?;
    let mut rows = match cursor {
        Some(cursor) => stmt.query([cursor]),
        None => stmt.query([]),
    }
    .map_err(db_error)?;
    let mut last = None;
    let mut examined = 0;
    while let Some(row) = rows.next().map_err(db_error)? {
        let key = row
            .get::<_, Option<String>>(0)
            .map_err(db_error)?
            .ok_or_else(|| {
                err(
                    "INVALID_REGISTRY",
                    "capture recovery index has an invalid request ID",
                )
            })?;
        valid_id(&key).map_err(|_| {
            err(
                "INVALID_REGISTRY",
                "capture recovery index has an invalid request ID",
            )
        })?;
        examined += 1;
        last = Some(key.clone());
        if !row.get::<_, bool>(1).map_err(db_error)? {
            candidates.request_ids.push(key);
        }
    }
    if examined == PARTIAL_RECOVERY_PAGE_SIZE {
        candidates.next_cursor = last;
    }
    Ok(candidates)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingBoundary {
    rowid: i64,
    request_id: String,
}

fn encode_pending_cursor(boundary: &PendingBoundary) -> String {
    format!("r1_{:016x}_{}", boundary.rowid as u64, boundary.request_id)
}

fn decode_pending_cursor(value: &str) -> Result<PendingBoundary> {
    // Fixed offsets make the request ID's own underscores unambiguous.
    let invalid = || err("INVALID_ARGUMENT", "invalid recovery cursor");
    if value.len() < 21 || value.len() > 20 + MAX_ID_BYTES
        || !value.starts_with("r1_") || value.as_bytes().get(19) != Some(&b'_')
    {
        return Err(invalid());
    }
    let hex = value.get(3..19).ok_or_else(invalid)?;
    if !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(invalid());
    }
    let rowid = u64::from_str_radix(hex, 16).map_err(|_| invalid())? as i64;
    let request_id = value.get(20..).ok_or_else(invalid)?;
    valid_id(request_id).map_err(|_| invalid())?;
    Ok(PendingBoundary { rowid, request_id: request_id.to_owned() })
}

fn read_pending_recovery_keys(
    tx: &Transaction<'_>,
    boundary: Option<&PendingBoundary>,
    include_committed: bool,
) -> Result<PendingRecoveryCandidates> {
    let object = |name: &str| -> Result<Option<(String, Option<String>)>> {
        tx.query_row(
            "SELECT type,sql FROM main.sqlite_master WHERE name=?1 COLLATE NOCASE",
            [name], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(db_error)
    };
    let v1 = object("capture_reservations_v1")?;
    let v2 = object("capture_reservations_v2")?;
    let empty = |index_state| PendingRecoveryCandidates {
        index_state, items: Vec::new(), next_cursor: None,
    };
    let Some((kind, definition)) = v2 else {
        // A partial/broken V2 installation must not be reported as an old DB.
        let stray: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE name COLLATE NOCASE IN (
             'capture_reservations_v1_freeze_for_v2','capture_metadata_commits_v2',
             'capture_metadata_commits_v2_no_update','capture_metadata_commits_v2_no_delete',
             'capture_metadata_commits_v2_no_replace','capture_reservations_v2_no_update',
             'capture_reservations_v2_no_delete','capture_reservations_v2_no_replace'))",
            [], |row| row.get(0),
        ).map_err(db_error)?;
        if stray { return Err(err("INVALID_SCHEMA", "incomplete V2 recovery schema")); }
        let state = match v1 {
            None => {
                let legacy_stray: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE name COLLATE NOCASE IN (
                     'capture_reservations_v1_no_update','capture_reservations_v1_no_delete',
                     'capture_reservations_v1_no_replace','capture_reservations_v1_leaf'))",
                    [], |row| row.get(0),
                ).map_err(db_error)?;
                if legacy_stray { return Err(err("INVALID_SCHEMA", "incomplete legacy recovery schema")); }
                PendingRecoveryIndexState::Absent
            }
            Some((kind, definition)) if kind == "table" && definition.as_deref() == Some(V1_TABLE) => {
                validate_v1_schema(tx)?;
                PendingRecoveryIndexState::LegacyOnly
            }
            Some(_) => return Err(err("INVALID_SCHEMA", "legacy reservation schema is incompatible")),
        };
        if boundary.is_some() {
            return Err(err("CURSOR_STALE", "recovery cursor no longer names a V2 row"));
        }
        return Ok(empty(state));
    };
    if kind != "table" || definition.as_deref() != Some(V2_TABLE) {
        return Err(err("INVALID_SCHEMA", "V2 reservation schema is incompatible"));
    }
    validate_schema(tx)?;
    let has_witness = validate_metadata_witness_schema(tx)?;
    if let Some(boundary) = boundary {
        let observed: Option<Option<Vec<u8>>> = tx.query_row(
            "SELECT CASE WHEN typeof(request_id)='text' AND length(CAST(request_id AS BLOB)) BETWEEN 1 AND 128 THEN CAST(request_id AS BLOB) END FROM main.capture_reservations_v2 WHERE rowid=?1",
            [boundary.rowid], |row| row.get(0),
        ).optional().map_err(db_error)?;
        if observed.flatten().as_deref() != Some(boundary.request_id.as_bytes()) {
            return Err(err("CURSOR_STALE", "recovery cursor boundary changed; refresh from the first page"));
        }
    }
    let after = if boundary.is_some() { "WHERE rowid < ?1" } else { "" };
    let witness = if has_witness {
        "COALESCE((SELECT CASE WHEN typeof(witness_sha256)='blob' AND length(witness_sha256)=32 THEN 1 ELSE 2 END
         FROM main.capture_metadata_commits_v2 WHERE request_id=receipt.request_id COLLATE BINARY LIMIT 1),0)"
    } else { "0" };
    // LIMIT applies before witness filtering so large runs of completed rows
    // still advance. Only small fields are returned to Rust; manifest_json is
    // neither selected nor decoded. SQLite may still need filesystem I/O.
    let sql = format!(
        "WITH receipt AS MATERIALIZED (
            SELECT rowid AS position,
              CASE WHEN typeof(request_id)='text' AND length(CAST(request_id AS BLOB)) BETWEEN 1 AND {MAX_ID_BYTES}
                   THEN request_id END AS request_id,
              CASE WHEN typeof(reserved_at)='text' AND length(CAST(reserved_at AS BLOB))=19
                   THEN CAST(reserved_at AS BLOB) END AS reserved_time
            FROM main.capture_reservations_v2 {after}
            ORDER BY rowid DESC LIMIT {PARTIAL_RECOVERY_PAGE_SIZE}
         )
         SELECT position,
           CASE WHEN typeof(receipt.request_id)='text' AND length(CAST(receipt.request_id AS BLOB)) BETWEEN 1 AND {MAX_ID_BYTES}
                THEN CAST(receipt.request_id AS BLOB) END,
           reserved_time,
           EXISTS(SELECT 1 FROM main.capture_reservations_v1 AS legacy
                  WHERE legacy.request_id=receipt.request_id COLLATE BINARY),
           {witness}
         FROM receipt ORDER BY position DESC"
    );
    let mut statement = tx.prepare(&sql).map_err(db_error)?;
    let mut rows = match boundary {
        Some(boundary) => statement.query([boundary.rowid]),
        None => statement.query([]),
    }.map_err(db_error)?;
    let mut result = empty(PendingRecoveryIndexState::Ready);
    let mut last = None;
    let mut examined = 0usize;
    while let Some(row) = rows.next().map_err(db_error)? {
        let rowid: i64 = row.get(0).map_err(db_error)?;
        let bytes: Vec<u8> = row.get::<_, Option<Vec<u8>>>(1).map_err(db_error)?
            .ok_or_else(|| err("INVALID_REGISTRY", "recovery index has an invalid request ID"))?;
        let request_id = String::from_utf8(bytes)
            .map_err(|_| err("INVALID_REGISTRY", "recovery index has a non-UTF-8 request ID"))?;
        valid_id(&request_id).map_err(|_| err("INVALID_REGISTRY", "recovery index has an invalid request ID"))?;
        let reserved_at = row.get::<_, Option<Vec<u8>>>(2).map_err(db_error)?
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|value| valid_reserved_at(value));
        let legacy: bool = row.get(3).map_err(db_error)?;
        let witness: i64 = row.get(4).map_err(db_error)?;
        examined += 1;
        last = Some(PendingBoundary { rowid, request_id: request_id.clone() });
        let state = match (legacy, witness) {
            (true, _) => Some(PendingRecoveryState::LegacyConflict),
            (false, 0) => Some(PendingRecoveryState::Unchecked),
            (false, 1) if include_committed => Some(PendingRecoveryState::CommitUnverified),
            (false, 1) => None,
            (false, 2) => Some(PendingRecoveryState::CommitConflict),
            _ => return Err(err("INVALID_REGISTRY", "invalid recovery witness index")),
        };
        if let Some(state) = state {
            result.items.push(PendingRecoveryCandidate { request_id, reserved_at, state });
        }
    }
    if examined == PARTIAL_RECOVERY_PAGE_SIZE {
        result.next_cursor = last.as_ref().map(encode_pending_cursor);
    }
    Ok(result)
}

pub(crate) fn reservation_for_commit(
    tx: &Transaction<'_>,
    request_id: &str,
) -> Result<ReservationV2> {
    validate_durability(tx)?;
    validate_schema(tx)?;
    read_v2_rows(tx, Some(request_id))?
        .ok_or_else(|| err("RESERVATION_MISSING", "capture reservation is missing"))
}

/// Find a native claim without treating a conflicting ID or registry object
/// as a legacy recording. The caller still verifies the bound commit witness.
pub(crate) fn reservation_for_record(
    tx: &Transaction<'_>,
    audio_data_id: &str,
    file_path: &str,
) -> Result<Option<ReservationV2>> {
    let object: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT type,sql FROM main.sqlite_master WHERE name='capture_reservations_v2' COLLATE NOCASE",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((kind, definition)) = object else {
        return Ok(None);
    };
    if kind != "table" || definition.as_deref() != Some(V2_TABLE) {
        return Err(err(
            "INVALID_SCHEMA",
            "capture reservation schema is incompatible",
        ));
    }
    let path = Path::new(file_path);
    let leaf = path.file_name().and_then(|leaf| leaf.to_str());
    let parent = path.parent().and_then(Path::to_str);
    let mut stmt = tx.prepare_cached(
        "SELECT CASE WHEN typeof(request_id)='text' AND length(CAST(request_id AS BLOB))<=128 THEN request_id END
         FROM main.capture_reservations_v2
         WHERE audio_data_id=?1 COLLATE NOCASE OR logical_wav_path=?2 COLLATE NOCASE
            OR (leaf_name=?3 COLLATE NOCASE AND resolved_guid_directory=?4 COLLATE NOCASE)
         LIMIT 2",
    ).map_err(db_error)?;
    let mut rows = stmt
        .query(rusqlite::params![audio_data_id, file_path, leaf, parent])
        .map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(None);
    };
    let request_id: String = row
        .get::<_, Option<String>>(0)
        .map_err(db_error)?
        .ok_or_else(|| err("INVALID_RESERVATION", "capture request ID is invalid"))?;
    if rows.next().map_err(db_error)?.is_some() {
        return Err(err(
            "INVALID_RESERVATION",
            "recording has conflicting capture reservations",
        ));
    }
    drop(rows);
    drop(stmt);
    let reservation = CaptureRegistryV2::lookup_in_snapshot(tx, &request_id)?
        .ok_or_else(|| err("RESERVATION_MISSING", "capture reservation is missing"))?;
    if reservation.manifest.audio_data_id != audio_data_id {
        return Err(err(
            "INVALID_RESERVATION",
            "capture reservation belongs to another recording",
        ));
    }
    Ok(Some(reservation))
}

pub(crate) fn metadata_commit_witness(
    tx: &Transaction<'_>,
    request_id: &str,
) -> Result<Option<[u8; 32]>> {
    if !validate_metadata_witness_schema(tx)? {
        return Ok(None);
    }
    let witness: Option<Vec<u8>> = tx.query_row(
        "SELECT witness_sha256 FROM main.capture_metadata_commits_v2 WHERE request_id = ?1 COLLATE BINARY",
        [request_id], |row| row.get(0),
    ).optional().map_err(db_error)?;
    witness
        .map(|bytes| {
            bytes.try_into().map_err(|_| {
                err(
                    "INVALID_REGISTRY",
                    "invalid capture metadata commit witness",
                )
            })
        })
        .transpose()
}

pub(crate) fn insert_metadata_commit_witness(
    tx: &Transaction<'_>,
    request_id: &str,
    digest: &[u8; 32],
) -> Result<()> {
    let changed = tx.execute(
        "INSERT INTO main.capture_metadata_commits_v2 (request_id,witness_sha256) VALUES (?1,?2)",
        params![request_id, &digest[..]],
    ).map_err(db_error)?;
    if changed != 1 || metadata_commit_witness(tx, request_id)?.as_ref() != Some(digest) {
        return Err(err(
            "INVALID_REGISTRY",
            "capture metadata commit witness was not persisted",
        ));
    }
    Ok(())
}

fn prepare_durability(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || conn.path().is_none_or(str::is_empty) {
        return Err(err(
            "UNSAFE_DATABASE",
            "a persistent connection without an active transaction is required",
        ));
    }
    conn.pragma_update(Some(rusqlite::DatabaseName::Main), "synchronous", "EXTRA")
        .map_err(db_error)?;
    validate_durability(conn)
}
fn validate_durability(conn: &Connection) -> Result<()> {
    let mode: String = conn
        .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .map_err(db_error)?;
    let sync: i64 = conn
        .query_row("PRAGMA main.synchronous", [], |row| row.get(0))
        .map_err(db_error)?;
    if sync != 3
        || !["delete", "truncate", "persist", "wal"]
            .iter()
            .any(|m| mode.eq_ignore_ascii_case(m))
    {
        return Err(err(
            "UNSAFE_DATABASE",
            "database journal mode or synchronization is unsafe",
        ));
    }
    Ok(())
}

fn schema_sql(tx: &Transaction<'_>, kind: &str, name: &str) -> Result<Option<String>> {
    tx.query_row(
        "SELECT sql FROM main.sqlite_master WHERE type=?1 AND name=?2 COLLATE NOCASE",
        params![kind, name],
        |row| row.get(0),
    )
    .optional()
    .map_err(db_error)
}
fn require_sql(tx: &Transaction<'_>, kind: &str, name: &str, expected: &str) -> Result<()> {
    if schema_sql(tx, kind, name)?.as_deref() != Some(expected) {
        return Err(err(
            "INVALID_SCHEMA",
            format!("required {kind} {name} is missing or changed"),
        ));
    }
    Ok(())
}
fn schema_version(tx: &Transaction<'_>) -> Result<i64> {
    tx.query_row("PRAGMA main.schema_version", [], |row| row.get(0))
        .map_err(db_error)
}

fn install_schema(conn: &mut Connection) -> Result<i64> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    validate_durability(&tx)?;
    let before_schema = schema_version(&tx)?;
    match schema_sql(&tx, "table", "capture_reservations_v1")? {
        None => {
            for sql in [V1_TABLE, V1_UPDATE, V1_DELETE, V1_REPLACE, V1_INDEX] {
                tx.execute_batch(sql).map_err(db_error)?;
            }
        }
        Some(sql) if sql == V1_TABLE => {}
        Some(_) => {
            return Err(err(
                "INVALID_SCHEMA",
                "v1 reservation table is incompatible; preserved",
            ))
        }
    }
    validate_v1_schema(&tx)?;
    // Installing the freeze and auditing old receipts occur in one write
    // transaction. No old row gains a new identity.
    match schema_sql(&tx, "trigger", "capture_reservations_v1_freeze_for_v2")? {
        None => tx.execute_batch(V1_FREEZE).map_err(db_error)?,
        Some(sql) if sql == V1_FREEZE => {}
        Some(_) => return Err(err("INVALID_SCHEMA", "v1 freeze trigger is incompatible")),
    }
    match schema_sql(&tx, "table", "capture_reservations_v2")? {
        None => {
            for sql in [V2_TABLE, V2_UPDATE, V2_DELETE, V2_REPLACE] {
                tx.execute_batch(sql).map_err(db_error)?;
            }
        }
        Some(sql) if sql == V2_TABLE => {}
        Some(_) => {
            return Err(err(
                "INVALID_SCHEMA",
                "v2 reservation table is incompatible",
            ))
        }
    }
    validate_schema(&tx)?;
    if !validate_metadata_witness_schema(&tx)? {
        for sql in [
            COMMIT_WITNESS_TABLE,
            COMMIT_WITNESS_UPDATE,
            COMMIT_WITNESS_DELETE,
            COMMIT_WITNESS_REPLACE,
        ] {
            tx.execute_batch(sql).map_err(db_error)?;
        }
        validate_metadata_witness_schema(&tx)?;
    }
    let installed_schema = schema_version(&tx)?;
    if before_schema != installed_schema {
        audit_reservations(&tx)?;
    }
    tx.commit().map_err(|e| {
        err(
            "COMMIT_UNCERTAIN",
            format!("schema installation outcome unknown: {e}"),
        )
    })?;
    Ok(installed_schema)
}
fn validate_v1_schema(tx: &Transaction<'_>) -> Result<()> {
    for (kind, name, sql) in [
        ("table", "capture_reservations_v1", V1_TABLE),
        ("trigger", "capture_reservations_v1_no_update", V1_UPDATE),
        ("trigger", "capture_reservations_v1_no_delete", V1_DELETE),
        ("trigger", "capture_reservations_v1_no_replace", V1_REPLACE),
        ("index", "capture_reservations_v1_leaf", V1_INDEX),
    ] {
        require_sql(tx, kind, name, sql)?;
    }
    Ok(())
}
fn validate_schema(tx: &Transaction<'_>) -> Result<()> {
    validate_v1_schema(tx)?;
    for (kind, name, sql) in [
        (
            "trigger",
            "capture_reservations_v1_freeze_for_v2",
            V1_FREEZE,
        ),
        ("table", "capture_reservations_v2", V2_TABLE),
        ("trigger", "capture_reservations_v2_no_update", V2_UPDATE),
        ("trigger", "capture_reservations_v2_no_delete", V2_DELETE),
        ("trigger", "capture_reservations_v2_no_replace", V2_REPLACE),
    ] {
        require_sql(tx, kind, name, sql)?;
    }
    // Extra v2 triggers could change other rows or silently ignore inserts.
    let count: i64 = tx.query_row("SELECT count(*) FROM main.sqlite_master WHERE type='trigger' AND tbl_name='capture_reservations_v2' COLLATE NOCASE", [], |row| row.get(0)).map_err(db_error)?;
    if count != 3 {
        return Err(err("INVALID_SCHEMA", "unexpected v2 reservation triggers"));
    }
    let temporary: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM temp.sqlite_master WHERE type='trigger' AND (tbl_name='capture_reservations_v1' COLLATE NOCASE OR tbl_name='capture_reservations_v2' COLLATE NOCASE))", [], |row| row.get(0)).map_err(db_error)?;
    if temporary {
        return Err(err(
            "INVALID_SCHEMA",
            "unexpected local temporary reservation trigger",
        ));
    }
    Ok(())
}

fn validate_metadata_witness_schema(tx: &Transaction<'_>) -> Result<bool> {
    let object: Option<(String, String)> = tx.query_row(
        "SELECT type,sql FROM main.sqlite_master WHERE name='capture_metadata_commits_v2' COLLATE NOCASE",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(db_error)?;
    let Some((kind, sql)) = object else {
        return Ok(false);
    };
    if kind != "table" || sql != COMMIT_WITNESS_TABLE {
        return Err(err(
            "INVALID_SCHEMA",
            "capture metadata witness table is incompatible",
        ));
    }
    for (name, sql) in [
        (
            "capture_metadata_commits_v2_no_update",
            COMMIT_WITNESS_UPDATE,
        ),
        (
            "capture_metadata_commits_v2_no_delete",
            COMMIT_WITNESS_DELETE,
        ),
        (
            "capture_metadata_commits_v2_no_replace",
            COMMIT_WITNESS_REPLACE,
        ),
    ] {
        require_sql(tx, "trigger", name, sql)?;
    }
    let count: i64 = tx.query_row("SELECT count(*) FROM main.sqlite_master WHERE type='trigger' AND tbl_name='capture_metadata_commits_v2' COLLATE NOCASE", [], |row| row.get(0)).map_err(db_error)?;
    let temporary: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM temp.sqlite_master WHERE type='trigger' AND tbl_name='capture_metadata_commits_v2' COLLATE NOCASE)", [], |row| row.get(0)).map_err(db_error)?;
    if count != 3 || temporary {
        return Err(err(
            "INVALID_SCHEMA",
            "unexpected capture metadata witness trigger",
        ));
    }
    Ok(true)
}

trait Faults {
    fn before_commit(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn after_commit(&self) -> std::io::Result<()> {
        Ok(())
    }
}
struct NoFaults;
impl Faults for NoFaults {}

fn reserve_impl(
    conn: &mut Connection,
    origin: &ReservationOrigin,
    known_schema_version: &mut i64,
    request_id: &str,
    bytes: &[u8],
    faults: &dyn Faults,
) -> Result<ReserveV2Outcome> {
    valid_id(request_id)?;
    let manifest = parse_prepared(bytes)?;
    if !conn.is_autocommit() {
        return Err(err(
            "UNSAFE_DATABASE",
            "cannot reserve in an existing transaction",
        ));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    validate_durability(&tx)?;
    validate_schema(&tx)?;
    let current_schema = schema_version(&tx)?;
    if current_schema != *known_schema_version {
        audit_reservations(&tx)?;
        *known_schema_version = current_schema;
    }
    let v1 = read_v1_rows(&tx, Some(request_id))?;
    let v2 = read_v2_rows(&tx, Some(request_id))?;
    if v1.is_some() && v2.is_some() {
        return Err(err(
            "INVALID_REGISTRY",
            "request exists in both reservation versions",
        ));
    }
    if let Some(existing) = v1 {
        if existing.manifest_json != bytes {
            return Err(err(
                "RESERVATION_CONFLICT",
                "request ID has a different v1 manifest",
            ));
        }
        tx.commit().map_err(|e| {
            err(
                "COMMIT_UNCERTAIN",
                format!("read transaction outcome unknown: {e}"),
            )
        })?;
        return Ok(ReserveV2Outcome::ExistingV1NeedsRecovery(existing));
    }
    if let Some(existing) = v2 {
        if existing.manifest_json != bytes {
            return Err(err(
                "RESERVATION_CONFLICT",
                "request ID has a different v2 manifest",
            ));
        }
        tx.commit().map_err(|e| {
            err(
                "COMMIT_UNCERTAIN",
                format!("read transaction outcome unknown: {e}"),
            )
        })?;
        return Ok(ReserveV2Outcome::ExistingV2NeedsRecovery(existing));
    }
    let path = &manifest.wav_path;
    let parent = path
        .parent()
        .ok_or_else(|| err("INVALID_PATH", "WAV parent is missing"))?;
    let leaf = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| err("INVALID_PATH", "WAV leaf is missing"))?;
    let anchor =
        AnchoredDirectory::open(parent).map_err(|e| err("DIRECTORY_UNAVAILABLE", e.to_string()))?;
    let identity = anchor.identity().clone();
    let guid_directory = anchor.resolved_guid_directory().to_owned();
    let guid_text = guid_directory
        .to_str()
        .ok_or_else(|| err("INVALID_IDENTITY", "GUID directory is not Unicode"))?;
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Err(err("PATH_CONFLICT", "WAV path already exists")),
        Err(e) => return Err(err("PATH_UNAVAILABLE", e.to_string())),
    }
    reject_conflicts(&tx, &manifest, leaf)?;
    let identity_bytes =
        serde_json::to_vec(&identity).map_err(|e| err("INVALID_IDENTITY", e.to_string()))?;
    let reserved_at: String = tx
        .query_row("SELECT datetime('now')", [], |r| r.get(0))
        .map_err(db_error)?;
    if !valid_reserved_at(&reserved_at) {
        return Err(err(
            "UNSAFE_DATABASE",
            "database returned an invalid reservation time",
        ));
    }
    let digest = v2_digest(request_id, &identity_bytes, guid_text, &reserved_at, bytes);
    let before = tx.total_changes();
    tx.execute("INSERT INTO capture_reservations_v2(request_id,run_id,audio_data_id,logical_wav_path,leaf_name,resolved_guid_directory,directory_identity,manifest_json,integrity_sha256,reserved_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![request_id, manifest.run_id, manifest.audio_data_id, path.to_str(), leaf, guid_text, identity_bytes, bytes, &digest[..], reserved_at])
        .map_err(db_error)?;
    if tx.total_changes().checked_sub(before) != Some(1) {
        return Err(err(
            "INVALID_REGISTRY",
            "reservation insertion caused unexpected database changes",
        ));
    }
    let stored = read_v2_rows(&tx, Some(request_id))?
        .ok_or_else(|| err("INVALID_REGISTRY", "inserted reservation is missing"))?;
    if stored.manifest_json != bytes
        || stored.manifest != manifest
        || stored.directory_identity != identity
        || stored.resolved_guid_directory != guid_directory
        || stored.reserved_at != reserved_at
    {
        return Err(err(
            "INVALID_REGISTRY",
            "stored reservation differs from the committed request",
        ));
    }
    faults.before_commit().map_err(|e| {
        err(
            "DATABASE_ERROR",
            format!("reservation failed before commit: {e}"),
        )
    })?;
    tx.commit().map_err(|e| {
        err(
            "COMMIT_UNCERTAIN",
            format!("reservation commit outcome unknown; inspect request {request_id}: {e}"),
        )
    })?;
    faults.after_commit().map_err(|e| {
        err(
            "COMMIT_UNCERTAIN",
            format!("reservation committed but response failed; inspect request {request_id}: {e}"),
        )
    })?;
    Ok(ReserveV2Outcome::New(NewCapturePermitV2 {
        reservation: stored,
        anchor,
        origin: origin.clone(),
    }))
}

fn valid_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > MAX_ID_BYTES
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(err(
            "INVALID_ARGUMENT",
            "ID must contain at most 128 ASCII letters, digits, underscores or hyphens",
        ));
    }
    Ok(())
}

fn reserved_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}
fn valid_local_path(path: &Path) -> Result<()> {
    validate_local_path(path, false)
}

/// Existing audio rows can contain a handle-derived local volume GUID path.
/// This does not change the drive-letter-only contract for new reservations.
fn valid_existing_local_path(path: &Path) -> Result<()> {
    validate_local_path(path, true)
}

fn validate_local_path(path: &Path, allow_canonical_volume: bool) -> Result<()> {
    let text = path
        .to_str()
        .filter(|s| !s.is_empty() && s.len() <= MAX_PATH_BYTES)
        .ok_or_else(|| err("INVALID_PATH", "path is empty, too long or not Unicode"))?;
    if !path.is_absolute()
        || text.trim() != text
        || text.split(['/', '\\']).any(|p| p == "." || p == "..")
    {
        return Err(err(
            "INVALID_PATH",
            "path is not an absolute normalized local path",
        ));
    }
    let drive_letter = matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    );
    if !drive_letter
        && !(allow_canonical_volume && crate::anchored_wav::is_canonical_volume_path(path))
    {
        return Err(err(
            "INVALID_PATH",
            if allow_canonical_volume {
                "only local drive-letter paths or canonical volume GUID paths are supported"
            } else {
                "only local drive-letter paths are supported"
            },
        ));
    }
    for part in path.components() {
        match part {
            Component::Normal(name) => {
                let name = name
                    .to_str()
                    .ok_or_else(|| err("INVALID_PATH", "non-Unicode path component"))?;
                if name.ends_with([' ', '.'])
                    || name.chars().any(|c| {
                        c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
                    })
                    || reserved_name(name.split('.').next().unwrap_or(""))
                {
                    return Err(err("INVALID_PATH", "ambiguous Windows path component"));
                }
            }
            Component::CurDir | Component::ParentDir => {
                return Err(err("INVALID_PATH", "relative path component"))
            }
            _ => {}
        }
    }
    if path.file_name().is_none() {
        return Err(err("INVALID_PATH", "path has no leaf"));
    }
    Ok(())
}
fn valid_wav_path(path: &Path) -> Result<()> {
    valid_local_path(path)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| err("INVALID_PATH", "WAV leaf is invalid"))?;
    let stem = name
        .strip_suffix(".WAV")
        .filter(|s| {
            (1..=8).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        })
        .ok_or_else(|| {
            err(
                "INVALID_PATH",
                "WAV leaf must be 1-8 uppercase ASCII letters/digits plus .WAV",
            )
        })?;
    if reserved_name(stem) {
        return Err(err("INVALID_PATH", "reserved Windows WAV name"));
    }
    Ok(())
}

fn validate_json_depth(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_MANIFEST_BYTES {
        return Err(err("INVALID_MANIFEST", "manifest is empty or too large"));
    }
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for &b in bytes {
        if quoted {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                quoted = false;
            }
        } else {
            match b {
                b'"' => quoted = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > MAX_JSON_DEPTH {
                        return Err(err("INVALID_MANIFEST", "manifest nesting is too deep"));
                    }
                }
                b'}' | b']' => {
                    depth = depth
                        .checked_sub(1)
                        .ok_or_else(|| err("INVALID_MANIFEST", "invalid JSON nesting"))?
                }
                _ => {}
            }
        }
    }
    if quoted || depth != 0 {
        return Err(err("INVALID_MANIFEST", "incomplete JSON"));
    }
    Ok(())
}

// Value normally permits duplicate keys. Reject them at every depth, including
// inside snapshots, before deserializing the typed manifest.
struct UniqueJson;
impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = UniqueJson;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate object keys")
            }
            fn visit_bool<E: serde::de::Error>(
                self,
                _: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_str<E: serde::de::Error>(
                self,
                _: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<UniqueJson>()?.is_some() {}
                Ok(UniqueJson)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut keys = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !keys.insert(key) {
                        return Err(serde::de::Error::custom("duplicate key"));
                    }
                    map.next_value::<UniqueJson>()?;
                }
                Ok(UniqueJson)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}
struct CountWriter(usize);
impl std::io::Write for CountWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_MANIFEST_BYTES.saturating_sub(self.0) {
            return Err(std::io::Error::other("manifest too large"));
        }
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn parse_prepared(bytes: &[u8]) -> Result<CaptureManifest> {
    validate_json_depth(bytes)?;
    serde_json::from_slice::<UniqueJson>(bytes)
        .map_err(|e| err("INVALID_MANIFEST", e.to_string()))?;
    let manifest: CaptureManifest =
        serde_json::from_slice(bytes).map_err(|e| err("INVALID_MANIFEST", e.to_string()))?;
    serde_json::to_writer(CountWriter(0), &manifest)
        .map_err(|_| err("INVALID_MANIFEST", "serialized manifest exceeds limit"))?;
    valid_id(&manifest.run_id)?;
    valid_id(&manifest.audio_data_id)?;
    if manifest
        .run_id
        .eq_ignore_ascii_case(&manifest.audio_data_id)
        || manifest.source_channels.len() > 1024
    {
        return Err(err(
            "INVALID_MANIFEST",
            "manifest IDs or channel count are invalid",
        ));
    }
    valid_wav_path(&manifest.wav_path)?;
    let prepared = manifest
        .canonical_prepared()
        .map_err(|e| err("INVALID_MANIFEST", e.to_string()))?;
    if manifest != prepared {
        return Err(err(
            "INVALID_MANIFEST",
            "manifest must be in its original prepared state",
        ));
    }
    Ok(manifest)
}

fn hash_parts(domain: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(domain);
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}
fn v1_digest(request: &str, identity: &[u8], manifest: &[u8]) -> [u8; 32] {
    hash_parts(
        b"jingchen-capture-reservation-v1\0",
        &[request.as_bytes(), identity, manifest],
    )
}
fn v2_digest(
    request: &str,
    identity: &[u8],
    directory: &str,
    reserved_at: &str,
    manifest: &[u8],
) -> [u8; 32] {
    hash_parts(
        b"jingchen-capture-reservation-v2\0",
        &[
            request.as_bytes(),
            identity,
            directory.as_bytes(),
            reserved_at.as_bytes(),
            manifest,
        ],
    )
}

fn valid_reserved_at(value: &str) -> bool {
    value.len() == 19
        && value.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            10 => b == b' ',
            13 | 16 => b == b':',
            _ => b.is_ascii_digit(),
        })
}

fn valid_guid_root(value: &str) -> bool {
    let Some(rest) = value.strip_prefix(r"\\?\Volume{") else {
        return false;
    };
    let Some(guid) = rest.strip_suffix("}\\") else {
        return false;
    };
    guid.len() == 36
        && guid.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'A'..=b'F').contains(&b)
            }
        })
}

fn read_v1_rows(tx: &Transaction<'_>, wanted: Option<&str>) -> Result<Option<LegacyReservation>> {
    let select = "SELECT CASE WHEN typeof(request_id)='text' AND length(CAST(request_id AS BLOB))<=128 THEN request_id END, CASE WHEN typeof(run_id)='text' AND length(CAST(run_id AS BLOB))<=128 THEN run_id END, CASE WHEN typeof(audio_data_id)='text' AND length(CAST(audio_data_id AS BLOB))<=128 THEN audio_data_id END, CASE WHEN typeof(wav_path)='text' AND length(CAST(wav_path AS BLOB))<=32768 THEN wav_path END, CASE WHEN typeof(leaf_name)='text' AND length(CAST(leaf_name AS BLOB))<=255 THEN leaf_name END, CASE WHEN typeof(directory_id)='blob' AND length(directory_id)=16 THEN directory_id END, CASE WHEN typeof(manifest_json)='blob' AND length(manifest_json)<=131072 THEN manifest_json END, CASE WHEN typeof(integrity_sha256)='blob' AND length(integrity_sha256)=32 THEN integrity_sha256 END, CASE WHEN typeof(reserved_at)='text' AND length(CAST(reserved_at AS BLOB))<=64 THEN reserved_at END FROM main.capture_reservations_v1";
    let sql = match wanted {
        Some(_) => format!("{select} INDEXED BY sqlite_autoindex_capture_reservations_v1_1 WHERE request_id = ?1 COLLATE BINARY"),
        None => select.to_owned(),
    };
    let mut stmt = tx.prepare(&sql).map_err(db_error)?;
    let mut rows = match wanted {
        Some(id) => stmt.query([id]),
        None => stmt.query([]),
    }
    .map_err(db_error)?;
    let mut found = None;
    while let Some(row) = rows.next().map_err(db_error)? {
        let request: Option<String> = row.get(0).map_err(db_error)?;
        let run: Option<String> = row.get(1).map_err(db_error)?;
        let audio: Option<String> = row.get(2).map_err(db_error)?;
        let path: Option<String> = row.get(3).map_err(db_error)?;
        let leaf: Option<String> = row.get(4).map_err(db_error)?;
        let identity: Option<Vec<u8>> = row.get(5).map_err(db_error)?;
        let bytes: Option<Vec<u8>> = row.get(6).map_err(db_error)?;
        let digest: Option<Vec<u8>> = row.get(7).map_err(db_error)?;
        let reserved_at: Option<String> = row.get(8).map_err(db_error)?;
        let (
            Some(request),
            Some(run),
            Some(audio),
            Some(path),
            Some(leaf),
            Some(identity),
            Some(bytes),
            Some(digest),
            Some(reserved_at),
        ) = (
            request,
            run,
            audio,
            path,
            leaf,
            identity,
            bytes,
            digest,
            reserved_at,
        )
        else {
            return Err(err(
                "INVALID_REGISTRY",
                "v1 row has invalid types or lengths",
            ));
        };
        if !valid_reserved_at(&reserved_at) {
            return Err(err("INVALID_REGISTRY", "invalid v1 reservation time"));
        }
        valid_id(&request).map_err(|_| err("INVALID_REGISTRY", "v1 request ID is invalid"))?;
        if v1_digest(&request, &identity, &bytes).as_slice() != digest {
            return Err(err("INVALID_REGISTRY", "v1 reservation checksum mismatch"));
        }
        let manifest = parse_prepared(&bytes)
            .map_err(|e| err("INVALID_REGISTRY", format!("invalid v1 manifest: {e}")))?;
        if manifest.run_id != run
            || manifest.audio_data_id != audio
            || manifest.wav_path.to_str() != Some(&path)
            || manifest.wav_path.file_name().and_then(|n| n.to_str()) != Some(&leaf)
        {
            return Err(err(
                "INVALID_REGISTRY",
                "v1 reservation indexes disagree with its immutable manifest",
            ));
        }
        if wanted == Some(request.as_str()) {
            found = Some(LegacyReservation {
                request_id: request,
                manifest,
                manifest_json: bytes,
                weak_directory_id: identity,
                reserved_at,
            });
        }
    }
    Ok(found)
}

fn audit_reservations(tx: &Transaction<'_>) -> Result<()> {
    read_v1_rows(tx, None)?;
    read_v2_rows(tx, None)?;
    reject_existing_collisions(tx)
}

fn read_v2_rows(tx: &Transaction<'_>, wanted: Option<&str>) -> Result<Option<ReservationV2>> {
    let select = "SELECT CASE WHEN typeof(request_id)='text' AND length(CAST(request_id AS BLOB))<=128 THEN request_id END, CASE WHEN typeof(run_id)='text' AND length(CAST(run_id AS BLOB))<=128 THEN run_id END, CASE WHEN typeof(audio_data_id)='text' AND length(CAST(audio_data_id AS BLOB))<=128 THEN audio_data_id END, CASE WHEN typeof(logical_wav_path)='text' AND length(CAST(logical_wav_path AS BLOB))<=32768 THEN logical_wav_path END, CASE WHEN typeof(leaf_name)='text' AND length(CAST(leaf_name AS BLOB))<=255 THEN leaf_name END, CASE WHEN typeof(resolved_guid_directory)='text' AND length(CAST(resolved_guid_directory AS BLOB))<=32768 THEN resolved_guid_directory END, CASE WHEN typeof(directory_identity)='blob' AND length(directory_identity)<=1024 THEN directory_identity END, CASE WHEN typeof(manifest_json)='blob' AND length(manifest_json)<=131072 THEN manifest_json END, CASE WHEN typeof(integrity_sha256)='blob' AND length(integrity_sha256)=32 THEN integrity_sha256 END, CASE WHEN typeof(reserved_at)='text' AND length(CAST(reserved_at AS BLOB))<=64 THEN reserved_at END FROM main.capture_reservations_v2";
    let stmt_sql = match wanted {
        Some(_) => format!("{select} INDEXED BY sqlite_autoindex_capture_reservations_v2_1 WHERE request_id = ?1 COLLATE BINARY LIMIT 2"),
        None => select.to_owned(),
    };
    let mut stmt = tx.prepare(&stmt_sql).map_err(db_error)?;
    let mut rows = match wanted {
        Some(id) => stmt.query([id]),
        None => stmt.query([]),
    }
    .map_err(db_error)?;
    let mut found = None;
    while let Some(row) = rows.next().map_err(db_error)? {
        let request: Option<String> = row.get(0).map_err(db_error)?;
        let run: Option<String> = row.get(1).map_err(db_error)?;
        let audio: Option<String> = row.get(2).map_err(db_error)?;
        let path: Option<String> = row.get(3).map_err(db_error)?;
        let leaf: Option<String> = row.get(4).map_err(db_error)?;
        let directory: Option<String> = row.get(5).map_err(db_error)?;
        let identity_bytes: Option<Vec<u8>> = row.get(6).map_err(db_error)?;
        let bytes: Option<Vec<u8>> = row.get(7).map_err(db_error)?;
        let digest: Option<Vec<u8>> = row.get(8).map_err(db_error)?;
        let reserved_at: Option<String> = row.get(9).map_err(db_error)?;
        let (
            Some(request),
            Some(run),
            Some(audio),
            Some(path),
            Some(leaf),
            Some(directory),
            Some(identity_bytes),
            Some(bytes),
            Some(digest),
            Some(reserved_at),
        ) = (
            request,
            run,
            audio,
            path,
            leaf,
            directory,
            identity_bytes,
            bytes,
            digest,
            reserved_at,
        )
        else {
            return Err(err(
                "INVALID_REGISTRY",
                "v2 row has invalid types or lengths",
            ));
        };
        if !valid_reserved_at(&reserved_at) {
            return Err(err("INVALID_REGISTRY", "invalid v2 reservation time"));
        }
        valid_id(&request).map_err(|_| err("INVALID_REGISTRY", "v2 request ID is invalid"))?;
        if v2_digest(&request, &identity_bytes, &directory, &reserved_at, &bytes).as_slice()
            != digest
        {
            return Err(err("INVALID_REGISTRY", "v2 reservation checksum mismatch"));
        }
        let identity: DirectoryIdentity = serde_json::from_slice(&identity_bytes).map_err(|e| {
            err(
                "INVALID_REGISTRY",
                format!("invalid v2 directory identity: {e}"),
            )
        })?;
        if !valid_guid_root(identity.volume_guid())
            || identity.file_id().iter().all(|&byte| byte == 0)
            || serde_json::to_vec(&identity).map_err(db_error)? != identity_bytes
            || !directory
                .get(..identity.volume_guid().len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(identity.volume_guid()))
        {
            return Err(err(
                "INVALID_REGISTRY",
                "invalid or mismatched v2 directory identity",
            ));
        }
        let manifest = parse_prepared(&bytes)
            .map_err(|e| err("INVALID_REGISTRY", format!("invalid v2 manifest: {e}")))?;
        if manifest.run_id != run
            || manifest.audio_data_id != audio
            || manifest.wav_path.to_str() != Some(&path)
            || manifest.wav_path.file_name().and_then(|n| n.to_str()) != Some(&leaf)
        {
            return Err(err(
                "INVALID_REGISTRY",
                "v2 reservation indexes disagree with its immutable manifest",
            ));
        }
        if wanted == Some(request.as_str()) {
            if found.is_some() {
                return Err(err("INVALID_REGISTRY", "duplicate reservation request ID"));
            }
            found = Some(ReservationV2 {
                request_id: request,
                manifest,
                manifest_json: bytes,
                directory_identity: identity,
                resolved_guid_directory: directory.into(),
                reserved_at,
            });
        }
    }
    Ok(found)
}

fn reject_existing_collisions(tx: &Transaction<'_>) -> Result<()> {
    let collision: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_reservations_v1 a JOIN capture_reservations_v1 b ON a.request_id COLLATE BINARY < b.request_id COLLATE BINARY AND (a.run_id=b.audio_data_id COLLATE NOCASE OR a.audio_data_id=b.run_id COLLATE NOCASE) UNION ALL SELECT 1 FROM capture_reservations_v2 a JOIN capture_reservations_v2 b ON a.request_id COLLATE BINARY < b.request_id COLLATE BINARY AND (a.run_id=b.audio_data_id COLLATE NOCASE OR a.audio_data_id=b.run_id COLLATE NOCASE) UNION ALL SELECT 1 FROM capture_reservations_v1 a JOIN capture_reservations_v2 b ON a.request_id=b.request_id COLLATE BINARY OR a.run_id IN (b.run_id,b.audio_data_id) COLLATE NOCASE OR a.audio_data_id IN (b.run_id,b.audio_data_id) COLLATE NOCASE OR a.leaf_name=b.leaf_name COLLATE NOCASE)",
        [], |row| row.get(0)).map_err(db_error)?;
    if collision {
        return Err(err(
            "INVALID_REGISTRY",
            "existing reservation versions or IDs conflict",
        ));
    }
    Ok(())
}

fn same_windows_name(left: &str, right: &str) -> Result<bool> {
    if left.is_ascii() && right.is_ascii() {
        return Ok(left.eq_ignore_ascii_case(right));
    }
    let left: Vec<u16> = left.encode_utf16().collect();
    let right: Vec<u16> = right.encode_utf16().collect();
    let left_len =
        i32::try_from(left.len()).map_err(|_| err("INVALID_PATH", "filename too long"))?;
    let right_len =
        i32::try_from(right.len()).map_err(|_| err("INVALID_PATH", "filename too long"))?;
    match unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) } {
        CSTR_EQUAL => Ok(true),
        CSTR_LESS_THAN | CSTR_GREATER_THAN => Ok(false),
        _ => Err(err(
            "PATH_UNAVAILABLE",
            "Windows filename comparison failed",
        )),
    }
}

const LEGACY_NAMES_SQL: &str = "SELECT CASE WHEN typeof(audio_data_id)='text' AND length(CAST(audio_data_id AS BLOB))<=4096 THEN audio_data_id END, CASE WHEN typeof(file_path)='text' AND length(CAST(file_path AS BLOB))<=32768 THEN file_path END FROM main.audio_data_table";

fn reject_conflicts(tx: &Transaction<'_>, manifest: &CaptureManifest, leaf: &str) -> Result<()> {
    // Leaf uniqueness is deliberately global across v1/v2. It avoids treating
    // a v1 numeric-only directory key as strong proof of a different volume.
    let used: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM capture_reservations_v1 WHERE run_id IN (?1,?2) OR audio_data_id IN (?1,?2) OR leaf_name=?3 COLLATE NOCASE UNION ALL SELECT 1 FROM capture_reservations_v2 WHERE run_id IN (?1,?2) OR audio_data_id IN (?1,?2) OR leaf_name=?3 COLLATE NOCASE)",
        params![manifest.run_id, manifest.audio_data_id, leaf], |r| r.get(0)).map_err(db_error)?;
    if used {
        return Err(err(
            "RESERVATION_CONFLICT",
            "run ID, audio ID or WAV leaf is already reserved",
        ));
    }
    // The legacy table has no basename index. Compare names, without resolving
    // unrelated paths or waiting on a historical archive directory.
    let mut stmt = tx.prepare(LEGACY_NAMES_SQL).map_err(db_error)?;
    let mut rows = stmt.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let id: Option<String> = row.get(0).map_err(db_error)?;
        let path: Option<String> = row.get(1).map_err(db_error)?;
        let matching_id = id.as_deref().is_some_and(|id| {
            id.eq_ignore_ascii_case(&manifest.run_id)
                || id.eq_ignore_ascii_case(&manifest.audio_data_id)
        });
        let old_leaf = path
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str());
        let matching_leaf = match old_leaf {
            Some(name) => {
                // Account for legacy DOS trailing-dot/space aliases and
                // alternate stream suffixes when comparing the base file.
                let base = name
                    .split(':')
                    .next()
                    .unwrap_or(name)
                    .trim_end_matches([' ', '.']);
                same_windows_name(base, leaf)?
            }
            None => false,
        };
        if matching_id || matching_leaf {
            return Err(err(
                "LEGACY_CONFLICT",
                "legacy audio ID or WAV leaf is already in use",
            ));
        }
    }
    Ok(())
}

fn audit_legacy_paths(tx: &Transaction<'_>) -> Result<()> {
    let mut stmt = tx.prepare(LEGACY_NAMES_SQL).map_err(db_error)?;
    let mut rows = stmt.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let id: Option<String> = row.get(0).map_err(db_error)?;
        let path: Option<String> = row.get(1).map_err(db_error)?;
        let (Some(_), Some(path)) = (id, path) else {
            return Err(err(
                "LEGACY_PATH_AMBIGUOUS",
                "legacy audio record has an invalid ID or path",
            ));
        };
        let path = Path::new(&path);
        valid_existing_local_path(path).map_err(|e| err("LEGACY_PATH_AMBIGUOUS", e.to_string()))?;
        let parent = path
            .parent()
            .ok_or_else(|| err("LEGACY_PATH_AMBIGUOUS", "legacy parent is missing"))?;
        AnchoredDirectory::open_persisted(parent)
            .map_err(|e| err("LEGACY_PATH_AMBIGUOUS", e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate_coverage::CandidateCoverage;
    use crate::capture_manifest::LegacyMetadata;
    use crate::capture_registry::{CaptureRegistry, ReserveOutcome};
    use crate::pretrigger_alignment::CandidateRange;
    use crate::pretrigger_ring::GenerationTrigger;
    use crate::qpc_alignment::{AssumedErrorBounds, TriggerQpc};
    use serde_json::json;
    use std::{
        fs,
        sync::{Arc, Barrier},
        thread,
    };

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let audio = root.join("audio");
        fs::create_dir(&audio).unwrap();
        let db = root.join("legacy.db");
        Connection::open(&db).unwrap().execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT);").unwrap();
        (temp, db, audio)
    }
    fn manifest(directory: &Path, run: &str, audio: &str, leaf: &str) -> Vec<u8> {
        let value = CaptureManifest::new(
            run.into(),
            audio.into(),
            directory.join(leaf),
            48_000,
            vec![0, 1],
            48_000,
            LegacyMetadata {
                product_model: "model".into(),
                record_date: "2026-01-01T00:00:00+08:00".into(),
                barcode: None,
                analyse_config: None,
            },
            json!({"gain":0.052151499999999996_f64}),
            json!({}),
            json!({}),
        )
        .unwrap();
        serde_json::to_vec(&value).unwrap()
    }
    fn v1_row(db: &Path, bytes: &[u8]) {
        let mut registry = CaptureRegistry::open(db).unwrap();
        assert!(matches!(
            registry.reserve("old-request", bytes).unwrap(),
            ReserveOutcome::New(_)
        ));
    }
    fn new_permit(result: ReserveV2Outcome) -> NewCapturePermitV2 {
        match result {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected new one-use permit"),
        }
    }

    #[test]
    fn start_status_distinguishes_unused_generation_and_capture_without_writes() {
        use crate::stream_generation_registry::GenerationReserveOutcome;

        let (_temp, db, audio) = setup();
        let status = |id| {
            let conn = CaptureRegistryV2::open_read_only(&db).unwrap();
            CaptureRegistryV2::start_status(&conn, id)
        };
        let before = fs::read(&db).unwrap();
        assert_eq!(status("scan-unused").unwrap(), CaptureStartStatus::Unused);
        assert_eq!(status("invalid/id").unwrap_err().code, "INVALID_ARGUMENT");
        assert_eq!(fs::read(&db).unwrap(), before);

        let mut generation = StreamGenerationRegistry::open(&db).unwrap();
        for id in ["scan-stream", "scan-wav"] {
            assert!(matches!(
                generation.reserve(id).unwrap(),
                GenerationReserveOutcome::New(_)
            ));
        }
        drop(generation);
        assert_eq!(
            status("scan-stream").unwrap(),
            CaptureStartStatus::StreamReserved
        );

        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        let manifest = manifest(&audio, "start-run", "start-audio", "START001.WAV");
        drop(new_permit(registry.reserve("scan-wav", &manifest).unwrap()));
        drop(registry);
        let before = fs::read(&db).unwrap();
        assert_eq!(
            status("scan-wav").unwrap(),
            CaptureStartStatus::CaptureReserved
        );
        assert_eq!(
            status("scan-stream").unwrap(),
            CaptureStartStatus::StreamReserved
        );
        assert_eq!(status("SCAN-STREAM").unwrap(), CaptureStartStatus::Unused);
        assert_eq!(fs::read(&db).unwrap(), before);
        assert!(!audio.join("START001.WAV").exists());

        let malformed = Connection::open_in_memory().unwrap();
        malformed
            .execute_batch("CREATE VIEW audio_stream_generations_v1 AS SELECT 'o' AS request_id")
            .unwrap();
        assert_eq!(
            CaptureRegistryV2::start_status(&malformed, "o")
                .unwrap_err()
                .code,
            "INVALID_REGISTRY"
        );
    }

    #[test]
    fn read_only_lookup_does_not_install_schema_and_distinguishes_v1() {
        let (_temp, db, audio) = setup();
        let before = fs::read(&db).unwrap();
        assert!(CaptureRegistryV2::lookup_read_only(&db, "missing")
            .unwrap()
            .is_none());
        assert_eq!(fs::read(&db).unwrap(), before);
        assert_eq!(
            CaptureRegistryV2::lookup_read_only(&db, "bad/id")
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert!(CaptureRegistryV2::lookup_read_only(&audio.join("missing.db"), "request").is_err());

        let old = manifest(&audio, "old-run", "old-audio", "OLDWAV1.WAV");
        v1_row(&db, &old);
        let before = fs::read(&db).unwrap();
        assert_eq!(
            CaptureRegistryV2::lookup_read_only(&db, "old-request")
                .unwrap_err()
                .code,
            "LEGACY_RESERVATION"
        );
        assert!(CaptureRegistryV2::lookup_read_only(&db, "absent")
            .unwrap()
            .is_none());
        let conn = CaptureRegistryV2::open_read_only(&db).unwrap();
        assert_eq!(
            CaptureRegistryV2::start_status(&conn, "old-request").unwrap(),
            CaptureStartStatus::CaptureReserved,
        );
        assert_eq!(fs::read(&db).unwrap(), before);

        let malformed = audio.join("view.db");
        Connection::open(&malformed)
            .unwrap()
            .execute_batch("CREATE VIEW capture_reservations_v2 AS SELECT 'x' AS request_id")
            .unwrap();
        assert_eq!(
            CaptureRegistryV2::lookup_read_only(&malformed, "absent")
                .unwrap_err()
                .code,
            "INVALID_SCHEMA"
        );
    }

    #[test]
    fn recovery_page_advances_over_a_full_slice_of_commits_and_skips_legacy() {
        let (_temp, db, audio) = setup();
        let before = fs::read(&db).unwrap();
        let empty = CaptureRegistryV2::partial_recovery_candidates(&db, None, || false).unwrap();
        assert!(empty.request_ids.is_empty());
        assert!(empty.next_cursor.is_none());
        assert_eq!(fs::read(&db).unwrap(), before);

        let legacy = manifest(&audio, "legacy-run", "legacy-audio", "LEGACY01.WAV");
        v1_row(&db, &legacy);
        drop(CaptureRegistryV2::open(&db).unwrap());
        // The index page deliberately doesn't decode the receipt bodies. A
        // separate bounded terminal inspection makes the recovery decision.
        let conn = Connection::open(&db).unwrap();
        let insert = |request: &str| {
            conn.execute(
                "INSERT INTO capture_reservations_v2 VALUES(
                    ?1, 'run-' || ?1, 'audio-' || ?1, 'wav-' || ?1, 'leaf-' || ?1,
                    'directory', x'00', x'00', zeroblob(32), '2026-01-04 00:00:00')",
                [request],
            )
            .unwrap();
        };
        for index in 0..32 {
            let request = format!("TEST-{index:02}");
            insert(&request);
            conn.execute(
                "INSERT INTO capture_metadata_commits_v2 VALUES (?1,zeroblob(32))",
                [&request],
            )
            .unwrap();
        }
        insert("TEST-32");
        insert("old-request");
        insert("zz-last");
        drop(conn);

        let before = fs::read(&db).unwrap();
        let first = CaptureRegistryV2::partial_recovery_candidates(&db, None, || false).unwrap();
        assert!(first.request_ids.is_empty());
        assert_eq!(first.next_cursor.as_deref(), Some("TEST-31"));
        let second = CaptureRegistryV2::partial_recovery_candidates(
            &db,
            first.next_cursor.as_deref(),
            || false,
        )
        .unwrap();
        assert_eq!(second.request_ids, ["TEST-32", "zz-last"]);
        assert_eq!(second.next_cursor, None);
        let binary =
            CaptureRegistryV2::partial_recovery_candidates(&db, Some("test-31"), || false).unwrap();
        assert_eq!(binary.request_ids, ["zz-last"]);
        assert_eq!(
            CaptureRegistryV2::partial_recovery_candidates(&db, Some("wrong/id"), || false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            CaptureRegistryV2::partial_recovery_candidates(&db, None, || true)
                .unwrap_err()
                .code,
            "CANCELLED"
        );
        assert_eq!(fs::read(&db).unwrap(), before);
    }

    #[test]
    fn pending_recovery_pages_are_recent_first_bounded_and_read_only() {
        let (_temp, db, audio) = setup();
        let before = fs::read(&db).unwrap();
        let empty = CaptureRegistryV2::pending_recovery_candidates(&db, None, false, || false).unwrap();
        assert_eq!(empty.index_state, PendingRecoveryIndexState::Absent);
        assert!(empty.items.is_empty());
        assert!(empty.next_cursor.is_none());
        assert_eq!(serde_json::to_value(&empty).unwrap(), json!({"index_state":"absent","items":[],"next_cursor":null}));
        assert_eq!(fs::read(&db).unwrap(), before);

        let legacy = manifest(&audio, "legacy-run", "legacy-audio", "LEGACY01.WAV");
        v1_row(&db, &legacy);
        let legacy_only = CaptureRegistryV2::pending_recovery_candidates(&db, None, false, || false).unwrap();
        assert_eq!(legacy_only.index_state, PendingRecoveryIndexState::LegacyOnly);
        assert!(legacy_only.items.is_empty());
        assert_eq!(
            CaptureRegistryV2::pending_recovery_candidates(&db, Some("r1_0000000000000001_old-request"), false, || false).unwrap_err().code,
            "CURSOR_STALE"
        );
        drop(CaptureRegistryV2::open(&db).unwrap());
        let conn = Connection::open(&db).unwrap();
        let insert = |id: &str, timestamp: &str| {
            // Invalid body deliberately proves this index page never parses it.
            conn.execute(
                "INSERT INTO capture_reservations_v2 VALUES (?1,'run-'||?1,'audio-'||?1,'wav-'||?1,'leaf-'||?1,'directory',x'00',x'00',zeroblob(32),?2)",
                params![id, timestamp],
            ).unwrap();
        };
        insert("zz-older", "2026-01-04 00:00:00");
        insert("old-request", "2026-01-05 02:03:04");
        insert("aa-later", "not-a-timestamp");
        conn.execute("INSERT INTO capture_metadata_commits_v2 VALUES ('old-request',zeroblob(32))", []).unwrap();
        conn.execute_batch("PRAGMA ignore_check_constraints=ON").unwrap();
        conn.execute("INSERT INTO capture_metadata_commits_v2 VALUES ('aa-later',x'01')", []).unwrap();
        conn.execute_batch("PRAGMA ignore_check_constraints=OFF").unwrap();
        for index in 0..PARTIAL_RECOVERY_PAGE_SIZE {
            let id = format!("committed-{index:02}");
            insert(&id, "2026-01-06 00:00:00");
            conn.execute("INSERT INTO capture_metadata_commits_v2 VALUES (?1,zeroblob(32))", [&id]).unwrap();
        }
        drop(conn);
        let before = fs::read(&db).unwrap();
        let first = CaptureRegistryV2::pending_recovery_candidates(&db, None, false, || false).unwrap();
        assert_eq!(first.index_state, PendingRecoveryIndexState::Ready);
        assert!(first.items.is_empty()); // all 32 witnessed, but cursor advances
        let all = CaptureRegistryV2::pending_recovery_candidates(&db, None, true, || false).unwrap();
        assert_eq!(all.items.len(), PARTIAL_RECOVERY_PAGE_SIZE);
        assert_eq!(all.next_cursor, first.next_cursor);
        assert_eq!(
            serde_json::to_value(&all.items[0]).unwrap(),
            json!({"request_id":"committed-31","reserved_at":"2026-01-06 00:00:00","state":"commit_unverified"})
        );
        assert!(all.items.iter().all(|row| row.state == PendingRecoveryState::CommitUnverified));
        let cursor = first.next_cursor.as_ref().unwrap();
        assert!(cursor.starts_with("r1_"));
        let boundary = decode_pending_cursor(cursor).unwrap();
        assert_eq!(boundary.request_id, "committed-00");
        let second = CaptureRegistryV2::pending_recovery_candidates(&db, Some(cursor), false, || false).unwrap();
        assert_eq!(second.items.iter().map(|item| item.request_id.as_str()).collect::<Vec<_>>(), ["aa-later", "old-request", "zz-older"]);
        assert_eq!(second.items[0].state, PendingRecoveryState::CommitConflict);
        assert_eq!(second.items[0].reserved_at, None);
        assert_eq!(serde_json::to_value(&second.items[0]).unwrap(), json!({"request_id":"aa-later","reserved_at":null,"state":"commit_conflict"}));
        assert_eq!(second.items[1].state, PendingRecoveryState::LegacyConflict); // priority over valid witness
        assert_eq!(second.items[1].reserved_at.as_deref(), Some("2026-01-05 02:03:04"));
        assert_eq!(second.items[2].state, PendingRecoveryState::Unchecked);
        assert!(second.next_cursor.is_none());
        assert_eq!(fs::read(&db).unwrap(), before);

        let mut wrong_boundary = boundary.clone();
        wrong_boundary.request_id = "different".into();
        assert_eq!(CaptureRegistryV2::pending_recovery_candidates(&db, Some(&encode_pending_cursor(&wrong_boundary)), false, || false).unwrap_err().code, "CURSOR_STALE");
        for malformed in ["", "r1_0001_x", "r1_000000000000000A_x", "r1_0000000000000001_bad/id"] {
            assert_eq!(CaptureRegistryV2::pending_recovery_candidates(&db, Some(malformed), false, || false).unwrap_err().code, "INVALID_ARGUMENT");
        }
        let negative = PendingBoundary { rowid: i64::MIN, request_id: "with_under_score".into() };
        assert_eq!(decode_pending_cursor(&encode_pending_cursor(&negative)).unwrap(), negative);
        assert_eq!(CaptureRegistryV2::pending_recovery_candidates(&db, None, false, || true).unwrap_err().code, "CANCELLED");

        let conn = Connection::open(&db).unwrap();
        let plan: String = conn.query_row(
            "EXPLAIN QUERY PLAN SELECT rowid FROM capture_reservations_v2 WHERE rowid<?1 ORDER BY rowid DESC LIMIT 32",
            [boundary.rowid], |row| row.get(3),
        ).unwrap();
        assert!(plan.contains("rowid<?"), "{plan}");
        // Simulate an external repack that moves the boundary row, restoring
        // the original schema before the next page. VACUUM is permitted but
        // not guaranteed to renumber any particular table on every SQLite.
        conn.execute_batch("DROP TRIGGER capture_reservations_v2_no_update; UPDATE capture_reservations_v2 SET rowid=-1000 WHERE request_id='committed-00';").unwrap();
        conn.execute_batch(V2_UPDATE).unwrap();
        drop(conn);
        assert_eq!(CaptureRegistryV2::pending_recovery_candidates(&db, Some(cursor), false, || false).unwrap_err().code, "CURSOR_STALE");
    }

    #[test]
    fn pending_recovery_rejects_broken_legacy_or_stray_v2_schema() {
        let (_temp, db, _audio) = setup();
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE VIEW capture_reservations_v1 AS SELECT 'x' AS request_id").unwrap();
        drop(conn);
        assert_eq!(CaptureRegistryV2::pending_recovery_candidates(&db, None, false, || false).unwrap_err().code, "INVALID_SCHEMA");

        let (_temp, db, _audio) = setup();
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE capture_metadata_commits_v2 (x TEXT)").unwrap();
        drop(conn);
        assert_eq!(CaptureRegistryV2::pending_recovery_candidates(&db, None, false, || false).unwrap_err().code, "INVALID_SCHEMA");
    }

    #[test]
    fn read_only_lookup_uses_request_index_and_validates_only_selected_receipt() {
        let (_temp, db, audio) = setup();
        let first = manifest(&audio, "first-run", "first-audio", "FIRST001.WAV");
        let second = manifest(&audio, "second-run", "second-audio", "SECOND01.WAV");
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        drop(new_permit(
            registry.reserve("first-request", &first).unwrap(),
        ));
        drop(new_permit(
            registry.reserve("second-request", &second).unwrap(),
        ));
        drop(registry);
        let conn = Connection::open(&db).unwrap();
        let plan: String = conn.query_row(
            "EXPLAIN QUERY PLAN SELECT request_id FROM capture_reservations_v2 INDEXED BY sqlite_autoindex_capture_reservations_v2_1 WHERE request_id=?1 COLLATE BINARY LIMIT 2",
            ["first-request"], |row| row.get(3),
        ).unwrap();
        assert!(
            plan.contains("SEARCH") && plan.contains("sqlite_autoindex_capture_reservations_v2_1"),
            "{plan}"
        );
        conn.execute_batch("DROP TRIGGER capture_reservations_v2_no_update; UPDATE capture_reservations_v2 SET integrity_sha256=zeroblob(32) WHERE request_id='second-request';").unwrap();
        conn.execute_batch(V2_UPDATE).unwrap();
        drop(conn);
        let before = fs::read(&db).unwrap();
        let found = CaptureRegistryV2::lookup_read_only(&db, "first-request")
            .unwrap()
            .unwrap();
        assert_eq!(found.manifest_json, first);
        assert!(CaptureRegistryV2::lookup_read_only(&db, "FIRST-request")
            .unwrap()
            .is_none());
        assert_eq!(
            CaptureRegistryV2::lookup_read_only(&db, "second-request")
                .unwrap_err()
                .code,
            "INVALID_REGISTRY"
        );
        assert_eq!(fs::read(&db).unwrap(), before);
    }

    #[test]
    fn read_only_preview_can_interrupt_an_in_progress_query() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_temp, db, audio) = setup();
        let bytes = manifest(&audio, "preview-run", "preview-audio", "PREVIEW1.WAV");
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        drop(new_permit(
            registry.reserve("preview-request", &bytes).unwrap(),
        ));
        drop(registry);

        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let result: Result<Option<i64>> = CaptureRegistryV2::lookup_read_only_with_cancellation(
            &db,
            "preview-request",
            move || worker_cancelled.load(Ordering::Acquire),
            |tx, _receipt| {
                cancelled.store(true, Ordering::Release);
                let error = tx.query_row::<i64, _, _>(
                    "WITH RECURSIVE scan(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM scan WHERE x<500000) SELECT sum(x) FROM scan",
                    [], |row| row.get(0),
                ).unwrap_err();
                assert_eq!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::OperationInterrupted)
                );
                Err(db_error(error))
            },
        );
        assert!(result.is_err());
        assert!(CaptureRegistryV2::lookup_read_only(&db, "preview-request")
            .unwrap()
            .is_some());
    }

    #[test]
    fn valid_candidate_envelope_is_rejected_without_changing_database_or_wavs() {
        fn rows(conn: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
            let mut query = conn
                .prepare(&format!("SELECT * FROM {table} ORDER BY 1"))
                .unwrap();
            let columns = query.column_count();
            let result = query
                .query_map([], |row| (0..columns).map(|index| row.get(index)).collect())
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            result
        }

        let (_temp, db, audio) = setup();
        let legacy_path = audio.join("LEGACY01.WAV");
        fs::write(&legacy_path, b"legacy recording: retain exactly").unwrap();
        Connection::open(&db)
            .unwrap()
            .execute(
                "INSERT INTO audio_data_table VALUES('legacy-id', ?1, 'preserve')",
                [legacy_path.to_str().unwrap()],
            )
            .unwrap();
        let v1 = manifest(&audio, "old-run", "old-audio", "OLDWAV1.WAV");
        v1_row(&db, &v1);
        let old_path = audio.join("OLDWAV1.WAV");
        fs::write(&old_path, b"old reserved recording: retain exactly").unwrap();
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        let keep = manifest(&audio, "retained-run", "retained-audio", "KEEP0001.WAV");
        drop(new_permit(
            registry.reserve("retained-request", &keep).unwrap(),
        ));
        let retained_path = audio.join("KEEP0001.WAV");
        fs::write(&retained_path, b"new reserved recording: retain exactly").unwrap();

        let candidate = |leaf| {
            let original: CaptureManifest =
                serde_json::from_slice(&manifest(&audio, "candidate-run", "candidate-audio", leaf))
                    .unwrap();
            let plan = CandidateCoverage::new(
                CandidateRange {
                    earliest: 100,
                    latest: 102,
                    sample_rate: original.sample_rate,
                    assumed_errors: Some(AssumedErrorBounds {
                        trigger_ns: 50,
                        capture_ns: 100,
                    }),
                    max_adjacent_error_ns: 1_000,
                    trigger: GenerationTrigger {
                        generation: 7,
                        qpc: TriggerQpc::new(123_456, 10_000_000).unwrap(),
                    },
                },
                original.expected_frames - 2,
            )
            .unwrap();
            // A real validated candidate envelope, not just a changed version.
            original.with_candidate_coverage(&plan, None).unwrap()
        };
        let missing = candidate("NEWENV01.WAV");
        let occupied = candidate("KEEP0001.WAV");
        assert_eq!(
            missing.version,
            crate::capture_manifest::CANDIDATE_MANIFEST_VERSION
        );
        assert!(!missing.wav_path.exists());

        let old_audio = rows(&registry.conn, "audio_data_table");
        let old_reservations = rows(&registry.conn, "capture_reservations_v1");
        let new_reservations = rows(&registry.conn, "capture_reservations_v2");
        let schema_version: i64 = registry
            .conn
            .pragma_query_value(None, "schema_version", |row| row.get(0))
            .unwrap();
        let changes = registry.conn.total_changes();
        for envelope in [&missing, &occupied] {
            let bytes = serde_json::to_vec(envelope).unwrap();
            assert_eq!(
                registry
                    .reserve("candidate-request", &bytes)
                    .unwrap_err()
                    .code,
                "INVALID_MANIFEST"
            );
        }
        assert_eq!(rows(&registry.conn, "audio_data_table"), old_audio);
        assert_eq!(
            rows(&registry.conn, "capture_reservations_v1"),
            old_reservations
        );
        assert_eq!(
            rows(&registry.conn, "capture_reservations_v2"),
            new_reservations
        );
        assert_eq!(
            registry
                .conn
                .pragma_query_value::<i64, _>(None, "schema_version", |row| row.get(0))
                .unwrap(),
            schema_version
        );
        assert_eq!(registry.conn.total_changes(), changes);
        assert!(!missing.wav_path.exists());
        assert_eq!(
            fs::read(&legacy_path).unwrap(),
            b"legacy recording: retain exactly"
        );
        assert_eq!(
            fs::read(&old_path).unwrap(),
            b"old reserved recording: retain exactly"
        );
        assert_eq!(
            fs::read(&retained_path).unwrap(),
            b"new reserved recording: retain exactly"
        );
    }

    #[test]
    fn committed_permit_holds_anchor_and_can_create_only_once() {
        let (_temp, db, audio) = setup();
        let bytes = manifest(&audio, "run-1", "audio-1", "CAPTURE1.WAV");
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        let permit = new_permit(registry.reserve("request-1", &bytes).unwrap());
        assert!(permit
            .reservation()
            .resolved_guid_directory
            .to_string_lossy()
            .starts_with(r"\\?\Volume{"));
        assert_eq!(permit.reservation().manifest_json, bytes);
        assert!(fs::rename(&audio, audio.with_file_name("moved")).is_err());
        assert!(matches!(
            registry.reserve("request-1", &bytes).unwrap(),
            ReserveV2Outcome::ExistingV2NeedsRecovery(_)
        ));
        let (reservation, file) = permit.create_empty().unwrap();
        assert_eq!(
            file.resolved_guid_path().parent(),
            Some(reservation.resolved_guid_directory.as_path())
        );
        assert_eq!(fs::metadata(audio.join("CAPTURE1.WAV")).unwrap().len(), 0);
        drop(file);
        drop(registry);
        let mut reopened = CaptureRegistryV2::open(&db).unwrap();
        match reopened.reserve("request-1", &bytes).unwrap() {
            ReserveV2Outcome::ExistingV2NeedsRecovery(saved) => {
                assert_eq!(saved.manifest_json, bytes)
            }
            _ => panic!("committed row cannot reissue a permit"),
        }
    }

    #[test]
    fn v1_is_frozen_and_never_upgraded_even_when_directory_changes() {
        let (_temp, db, audio) = setup();
        let old = manifest(&audio, "old-run", "old-audio", "OLDWAV1.WAV");
        v1_row(&db, &old);
        let before: Vec<u8> = Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT directory_id FROM capture_reservations_v1 WHERE request_id='old-request'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        assert!(matches!(
            registry.reserve("old-request", &old).unwrap(),
            ReserveV2Outcome::ExistingV1NeedsRecovery(_)
        ));
        let moved = audio.with_file_name("old-audio-directory");
        fs::rename(&audio, &moved).unwrap();
        fs::create_dir(&audio).unwrap();
        match registry.reserve("old-request", &old).unwrap() {
            ReserveV2Outcome::ExistingV1NeedsRecovery(saved) => {
                assert_eq!(saved.weak_directory_id, before)
            }
            _ => panic!("v1 cannot become v2"),
        }
        let other = manifest(&audio, "other-run", "other-audio", "OTHER001.WAV");
        let mut old_registry = CaptureRegistry::open(&db).unwrap();
        assert!(old_registry.reserve("old-new", &other).is_err());
        let conn = Connection::open(&db).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM capture_reservations_v2", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row(
                "SELECT directory_id FROM capture_reservations_v1 WHERE request_id='old-request'",
                [],
                |r| r.get::<_, Vec<u8>>(0)
            )
            .unwrap(),
            before
        );
    }

    #[test]
    fn invalid_old_derived_index_aborts_migration_without_upgrading_or_freezing() {
        let (_temp, db, audio) = setup();
        let old = manifest(&audio, "old-run", "old-audio", "OLDWAV1.WAV");
        v1_row(&db, &old);
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DROP TRIGGER capture_reservations_v1_no_update; UPDATE capture_reservations_v1 SET leaf_name='FAKE.WAV' WHERE request_id='old-request';").unwrap();
        conn.execute_batch(V1_UPDATE).unwrap();
        drop(conn);
        let error = match CaptureRegistryV2::open(&db) {
            Ok(_) => panic!("damaged v1 row must fail"),
            Err(e) => e,
        };
        assert_eq!(error.code, "INVALID_REGISTRY");
        let conn = Connection::open(&db).unwrap();
        let count: i64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('capture_reservations_v1_freeze_for_v2','capture_reservations_v2')", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
        assert_eq!(
            conn.query_row("SELECT leaf_name FROM capture_reservations_v1", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap(),
            "FAKE.WAV"
        );
    }

    #[test]
    fn conflicting_v1_leaf_or_cross_version_id_is_rejected() {
        let (_temp, db, audio) = setup();
        let old = manifest(&audio, "old-run", "old-audio", "OLDWAV1.WAV");
        v1_row(&db, &old);
        let other_dir = audio.with_file_name("second");
        fs::create_dir(&other_dir).unwrap();
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        let same_leaf = manifest(&other_dir, "new-run", "new-audio", "OLDWAV1.WAV");
        assert_eq!(
            registry
                .reserve("new-request", &same_leaf)
                .unwrap_err()
                .code,
            "RESERVATION_CONFLICT"
        );
        let same_id = manifest(&other_dir, "OLD-AUDIO", "new-audio", "NEWWAV1.WAV");
        assert_eq!(
            registry.reserve("new-request", &same_id).unwrap_err().code,
            "RESERVATION_CONFLICT"
        );
        assert!(!other_dir.join("OLDWAV1.WAV").exists());
    }

    #[test]
    fn canonical_legacy_row_allows_new_drive_reservation_but_still_conflicts() {
        let (_temp, db, audio) = setup();
        let other = audio.with_file_name("other");
        fs::create_dir(&other).unwrap();
        let anchor = AnchoredDirectory::open(&audio).unwrap();
        let guid_directory = anchor.resolved_guid_directory().to_owned();
        let guid_recording = guid_directory.join("OLDWAV1.WAV");
        let logical_recording = audio.join("OLDWAV1.WAV");
        fs::write(&logical_recording, b"keep existing recording").unwrap();
        assert!(crate::anchored_wav::is_canonical_volume_path(
            &guid_recording
        ));
        assert_eq!(
            fs::read(&guid_recording).unwrap(),
            b"keep existing recording"
        );
        let guid_text = guid_recording.to_str().unwrap();
        Connection::open(&db)
            .unwrap()
            .execute(
                "INSERT INTO audio_data_table VALUES ('legacy-audio', ?1, 'keep')",
                [guid_text],
            )
            .unwrap();

        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        // The same file's drive-letter alias is occupied; it cannot be claimed.
        let alias = manifest(&audio, "alias-run", "alias-audio", "OLDWAV1.WAV");
        assert_eq!(
            registry.reserve("alias-request", &alias).unwrap_err().code,
            "PATH_CONFLICT"
        );
        // A different leaf can also name that same file through a hard link.
        let hardlink = other.join("LINK0001.WAV");
        fs::hard_link(&logical_recording, &hardlink).unwrap();
        let hardlink_request = manifest(&other, "link-run", "link-audio", "LINK0001.WAV");
        assert_eq!(
            registry
                .reserve("link-request", &hardlink_request)
                .unwrap_err()
                .code,
            "PATH_CONFLICT"
        );
        assert_eq!(fs::read(&hardlink).unwrap(), b"keep existing recording");
        // Leaf and ID collisions remain global even in a different directory.
        let leaf = manifest(&other, "leaf-run", "leaf-audio", "OLDWAV1.WAV");
        assert_eq!(
            registry.reserve("leaf-request", &leaf).unwrap_err().code,
            "LEGACY_CONFLICT"
        );
        let id = manifest(&other, "LEGACY-AUDIO", "new-audio", "NEWID001.WAV");
        assert_eq!(
            registry.reserve("id-request", &id).unwrap_err().code,
            "LEGACY_CONFLICT"
        );

        // Existing GUID paths do not widen the new-reservation input contract.
        let guid_new = manifest(&guid_directory, "guid-run", "guid-audio", "GUID0001.WAV");
        assert_eq!(
            registry
                .reserve("guid-request", &guid_new)
                .unwrap_err()
                .code,
            "INVALID_PATH"
        );
        let new = manifest(&other, "new-run", "new-audio", "NEW00001.WAV");
        let permit = new_permit(registry.reserve("new-request", &new).unwrap());
        assert_eq!(permit.reservation().manifest_json, new);
        assert!(!other.join("NEW00001.WAV").exists());
        assert_eq!(
            registry
                .conn
                .query_row(
                    "SELECT file_path FROM audio_data_table WHERE audio_data_id='legacy-audio'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            guid_text,
        );
        assert_eq!(
            fs::read(logical_recording).unwrap(),
            b"keep existing recording"
        );
    }

    #[test]
    fn historical_audit_rejects_other_namespaces_and_unsafe_guid_components() {
        let (_temp, db, audio) = setup();
        let anchor = AnchoredDirectory::open(&audio).unwrap();
        let guid_directory = anchor.resolved_guid_directory().to_owned();
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        registry
            .conn
            .execute(
                "INSERT INTO audio_data_table VALUES ('legacy-audio', ?1, 'keep')",
                [audio.join("LEGACY.WAV").to_str().unwrap()],
            )
            .unwrap();
        let invalid = [
            PathBuf::from(r"\\server\share\LEGACY.WAV"),
            PathBuf::from(r"\\?\UNC\server\share\LEGACY.WAV"),
            PathBuf::from(r"\\?\GLOBALROOT\Device\HarddiskVolume1\LEGACY.WAV"),
            PathBuf::from(r"\\?\Volume{11111111-1111-1111-1111-11111111111G}\LEGACY.WAV"),
            guid_directory.join("missing").join("LEGACY.WAV"),
            guid_directory.join("CON.WAV"),
            guid_directory.join("unsafe. ").join("LEGACY.WAV"),
            guid_directory.join("LEGACY.WAV:stream"),
        ];
        let request = manifest(&audio, "new-run", "new-audio", "NEW00001.WAV");
        for path in invalid {
            registry
                .conn
                .execute(
                    "UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='legacy-audio'",
                    [path.to_str().unwrap()],
                )
                .unwrap();
            assert_eq!(
                registry.audit_history().unwrap_err().code,
                "LEGACY_PATH_AMBIGUOUS",
                "unexpectedly accepted {}",
                path.display(),
            );
            assert!(!audio.join("NEW00001.WAV").exists());
        }
        let count: i64 = registry
            .conn
            .query_row("SELECT count(*) FROM capture_reservations_v2", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);

        // A historical audit still accepts pre-existing drive paths.
        registry
            .conn
            .execute(
                "UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='legacy-audio'",
                [audio.join("LEGACY.WAV").to_str().unwrap()],
            )
            .unwrap();
        registry.audit_history().unwrap();
        let _permit = new_permit(registry.reserve("new-request", &request).unwrap());
    }

    #[test]
    fn unrelated_offline_legacy_path_does_not_block_new_recording() {
        let (_temp, db, audio) = setup();
        let old = audio.with_file_name("offline-archive").join("ARCHIVE1.WAV");
        assert!(!old.parent().unwrap().exists());
        Connection::open(&db)
            .unwrap()
            .execute(
                "INSERT INTO audio_data_table VALUES ('legacy-audio', ?1, 'keep')",
                [old.to_str().unwrap()],
            )
            .unwrap();
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        assert_eq!(
            registry.audit_history().unwrap_err().code,
            "LEGACY_PATH_AMBIGUOUS"
        );
        let same_leaf = manifest(&audio, "next-run", "next-audio", "ARCHIVE1.WAV");
        assert_eq!(
            registry
                .reserve("next-request", &same_leaf)
                .unwrap_err()
                .code,
            "LEGACY_CONFLICT"
        );
        let same_id = manifest(&audio, "LEGACY-AUDIO", "next-audio", "NEW00001.WAV");
        assert_eq!(
            registry.reserve("next-request", &same_id).unwrap_err().code,
            "LEGACY_CONFLICT"
        );
        let distinct = manifest(&audio, "next-run", "next-audio", "NEW00001.WAV");
        let permit = new_permit(registry.reserve("next-request", &distinct).unwrap());
        let (_, file) = permit.create_empty().unwrap();
        assert_eq!(file.path(), audio.join("NEW00001.WAV"));
        assert!(!old.exists());
    }

    struct Before;
    impl Faults for Before {
        fn before_commit(&self) -> std::io::Result<()> {
            Err(std::io::Error::other("before"))
        }
    }
    struct After;
    impl Faults for After {
        fn after_commit(&self) -> std::io::Result<()> {
            Err(std::io::Error::other("after"))
        }
    }
    #[test]
    fn ambiguous_response_never_reissues_a_permit() {
        let (_temp, db, audio) = setup();
        let bytes = manifest(&audio, "run-1", "audio-1", "CAPTURE1.WAV");
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        assert_eq!(
            reserve_impl(
                &mut registry.conn,
                &registry.origin,
                &mut registry.schema_version,
                "request",
                &bytes,
                &Before
            )
            .unwrap_err()
            .code,
            "DATABASE_ERROR"
        );
        assert_eq!(
            reserve_impl(
                &mut registry.conn,
                &registry.origin,
                &mut registry.schema_version,
                "request",
                &bytes,
                &After
            )
            .unwrap_err()
            .code,
            "COMMIT_UNCERTAIN"
        );
        assert!(!audio.join("CAPTURE1.WAV").exists());
        drop(registry);
        let mut reopened = CaptureRegistryV2::open(&db).unwrap();
        assert!(matches!(
            reopened.reserve("request", &bytes).unwrap(),
            ReserveV2Outcome::ExistingV2NeedsRecovery(_)
        ));
    }

    #[test]
    fn damaged_v2_identity_is_not_accepted_as_a_new_request() {
        let (_temp, db, audio) = setup();
        let bytes = manifest(&audio, "run-1", "audio-1", "CAPTURE1.WAV");
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        drop(new_permit(registry.reserve("request", &bytes).unwrap()));
        drop(registry);
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DROP TRIGGER capture_reservations_v2_no_update; UPDATE capture_reservations_v2 SET resolved_guid_directory='tampered' WHERE request_id='request';").unwrap();
        conn.execute_batch(V2_UPDATE).unwrap();
        drop(conn);
        let mut reopened = CaptureRegistryV2::open(&db).unwrap();
        assert_eq!(
            reopened.audit_history().unwrap_err().code,
            "INVALID_REGISTRY"
        );
        assert_eq!(
            reopened.reserve("request", &bytes).unwrap_err().code,
            "INVALID_REGISTRY"
        );
        assert!(!audio.join("CAPTURE1.WAV").exists());
    }

    #[test]
    fn file_created_after_commit_is_never_overwritten_or_retried() {
        let (_temp, db, audio) = setup();
        let bytes = manifest(&audio, "run-1", "audio-1", "CAPTURE1.WAV");
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        let permit = new_permit(registry.reserve("request", &bytes).unwrap());
        fs::write(audio.join("CAPTURE1.WAV"), b"existing recording").unwrap();
        let (saved, error) = match permit.create_empty() {
            Ok(_) => panic!("cannot overwrite"),
            Err(value) => value,
        };
        assert_eq!(error.kind, AnchorErrorKind::AlreadyExists);
        assert_eq!(saved.manifest_json, bytes);
        assert_eq!(
            fs::read(audio.join("CAPTURE1.WAV")).unwrap(),
            b"existing recording"
        );
        assert!(matches!(
            registry.reserve("request", &bytes).unwrap(),
            ReserveV2Outcome::ExistingV2NeedsRecovery(_)
        ));
    }

    #[test]
    fn invalid_identity_cannot_be_made_valid_by_recomputing_the_checksum() {
        let (_temp, db, audio) = setup();
        let bytes = manifest(&audio, "run-1", "audio-1", "CAPTURE1.WAV");
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        drop(new_permit(registry.reserve("request", &bytes).unwrap()));
        drop(registry);
        let conn = Connection::open(&db).unwrap();
        let (identity, directory, time): (Vec<u8>, String, String) = conn.query_row(
            "SELECT directory_identity,resolved_guid_directory,reserved_at FROM capture_reservations_v2 WHERE request_id='request'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        let mut identity: serde_json::Value = serde_json::from_slice(&identity).unwrap();
        identity["file_id"] = json!([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let identity = serde_json::to_vec(&identity).unwrap();
        let digest = v2_digest("request", &identity, &directory, &time, &bytes);
        conn.execute_batch("DROP TRIGGER capture_reservations_v2_no_update")
            .unwrap();
        conn.execute("UPDATE capture_reservations_v2 SET directory_identity=?1,integrity_sha256=?2 WHERE request_id='request'", params![identity, &digest[..]]).unwrap();
        conn.execute_batch(V2_UPDATE).unwrap();
        drop(conn);
        let mut reopened = CaptureRegistryV2::open(&db).unwrap();
        assert_eq!(
            reopened.audit_history().unwrap_err().code,
            "INVALID_REGISTRY"
        );
        assert_eq!(
            reopened.reserve("request", &bytes).unwrap_err().code,
            "INVALID_REGISTRY"
        );
    }

    #[test]
    fn old_row_is_reaudited_after_migration_before_any_new_permit() {
        let (_temp, db, audio) = setup();
        let old = manifest(&audio, "old-run", "old-audio", "OLDWAV1.WAV");
        v1_row(&db, &old);
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DROP TRIGGER capture_reservations_v1_no_update; UPDATE capture_reservations_v1 SET leaf_name='FAKE.WAV';").unwrap();
        conn.execute_batch(V1_UPDATE).unwrap();
        drop(conn);
        let next = manifest(&audio, "new-run", "new-audio", "NEWWAV1.WAV");
        assert_eq!(
            registry.reserve("new-request", &next).unwrap_err().code,
            "INVALID_REGISTRY"
        );
        assert!(!audio.join("NEWWAV1.WAV").exists());
    }

    #[test]
    fn unknown_temporary_trigger_blocks_reservation() {
        let (_temp, db, audio) = setup();
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        registry.conn.execute_batch("CREATE TEMP TRIGGER disguise AFTER INSERT ON main.capture_reservations_v2 BEGIN SELECT RAISE(IGNORE); END").unwrap();
        let bytes = manifest(&audio, "run-1", "audio-1", "CAPTURE1.WAV");
        assert_eq!(
            registry.reserve("request", &bytes).unwrap_err().code,
            "INVALID_SCHEMA"
        );
        assert!(!audio.join("CAPTURE1.WAV").exists());
    }

    #[test]
    fn simultaneous_requests_have_only_one_permit() {
        let (_temp, db, audio) = setup();
        CaptureRegistryV2::open(&db).unwrap();
        let bytes = manifest(&audio, "run-1", "audio-1", "CAPTURE1.WAV");
        let barrier = Arc::new(Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let db = db.clone();
                let bytes = bytes.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    let mut registry = CaptureRegistryV2::open(&db).unwrap();
                    barrier.wait();
                    match registry.reserve("request", &bytes).unwrap() {
                        ReserveV2Outcome::New(_) => true,
                        ReserveV2Outcome::ExistingV2NeedsRecovery(_) => false,
                        _ => panic!("unexpected v1 row"),
                    }
                })
            })
            .collect();
        let results: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|&&value| value).count(), 1);
        assert!(!audio.join("CAPTURE1.WAV").exists());
    }

    // This helper is invoked by the following test in two separate processes.
    // The environment is absent during an ordinary direct test run.
    #[test]
    fn process_contender() {
        let Some(root) = std::env::var_os("JINGCHEN_V2_TEST_ROOT") else {
            return;
        };
        let slot = std::env::var("JINGCHEN_V2_TEST_SLOT").unwrap();
        let root = PathBuf::from(root);
        let mut registry = CaptureRegistryV2::open(&root.join("legacy.db")).unwrap();
        let bytes = fs::read(root.join("request.json")).unwrap();
        fs::write(root.join(format!("ready-{slot}")), b"ready").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !root.join("start").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "parent did not start concurrent reservation"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let result = registry.reserve("request", &bytes).unwrap();
        let text = match result {
            ReserveV2Outcome::New(_) => b"new".as_slice(),
            ReserveV2Outcome::ExistingV2NeedsRecovery(_) => b"existing".as_slice(),
            _ => panic!("unexpected legacy reservation"),
        };
        fs::write(root.join(format!("result-{slot}")), text).unwrap();
    }

    #[test]
    fn separate_processes_serialize_the_same_request() {
        let (temp, db, audio) = setup();
        CaptureRegistryV2::open(&db).unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::write(
            root.join("request.json"),
            manifest(&audio, "run-1", "audio-1", "CAPTURE1.WAV"),
        )
        .unwrap();
        let binary = std::env::current_exe().unwrap();
        let mut children: Vec<_> = (0..2)
            .map(|slot| {
                std::process::Command::new(&binary)
                    .arg("--exact")
                    .arg("capture_registry_v2::tests::process_contender")
                    .env("JINGCHEN_V2_TEST_ROOT", &root)
                    .env("JINGCHEN_V2_TEST_SLOT", slot.to_string())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !(root.join("ready-0").exists() && root.join("ready-1").exists()) {
            assert!(
                std::time::Instant::now() < deadline,
                "child reservation processes did not become ready"
            );
            thread::sleep(Duration::from_millis(5));
        }
        fs::write(root.join("start"), b"start").unwrap();
        for child in &mut children {
            assert!(child.wait().unwrap().success());
        }
        let mut results = vec![
            fs::read(root.join("result-0")).unwrap(),
            fs::read(root.join("result-1")).unwrap(),
        ];
        results.sort();
        assert_eq!(results, vec![b"existing".to_vec(), b"new".to_vec()]);
        assert!(!audio.join("CAPTURE1.WAV").exists());
    }
}
