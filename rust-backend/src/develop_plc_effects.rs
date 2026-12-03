//! Durable intent and exact transport receipts for native develop PLC writes.
//!
//! The station owner must hold the live station/route gate through handoff and
//! distinguish proof of no send from an ambiguous failure. This ledger cannot
//! establish that an S7 acknowledgement changed the PLC, that a PLC value was
//! caused by this write, or that the host clock measured a physical edge.
//! Use a single trusted application data directory. Restoring or replacing the
//! sidecar requires offline reconciliation with the PLC before writes resume.

use std::fs::{self, OpenOptions};
use std::net::SocketAddrV4;
use std::num::NonZeroU64;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jingchen_backend::plc_trigger::DetectedTrigger;
use rusqlite::{
    limits::Limit, params, Connection, OpenFlags, OptionalExtension, TransactionBehavior,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::MoveFileW;

use crate::develop_run_judgment::develop_run_id;

const FILE_NAME: &str = "develop_plc_effects.db";
const BUSY_WINDOW: Duration = Duration::from_millis(60);
const MAX_ATTEMPTS: i64 = 100_000;
const MAX_PAGES: i64 = 32_768;
const PAGE_BYTES: i64 = 4096;
pub(crate) const MAX_REQUEST_PAYLOAD_BYTES: usize = 3072;
const MAX_INTENT_JSON_BYTES: usize = 4096;

pub(crate) fn feedback_request_sha256(payload: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"jingchen/develop-plc/feedback-request/v1\0");
    hasher.update(payload);
    hasher.finalize().into()
}

const ATTEMPTS: &str = "CREATE TABLE plc_attempt (
    id INTEGER PRIMARY KEY CHECK(id BETWEEN 1 AND 100000),
    token BLOB NOT NULL UNIQUE CHECK(length(token) = 16),
    route TEXT NOT NULL CHECK(length(route) BETWEEN 1 AND 64),
    generation BLOB NOT NULL CHECK(length(generation) = 8),
    sequence BLOB NOT NULL CHECK(length(sequence) = 8),
    kind INTEGER NOT NULL CHECK(kind IN (1, 2)),
    run_id TEXT NOT NULL CHECK(length(run_id) BETWEEN 23 AND 71),
    association TEXT NOT NULL CHECK(length(association) BETWEEN 1 AND 4096),
    intent TEXT NOT NULL CHECK(length(intent) BETWEEN 1 AND 4096),
    UNIQUE(route, generation, sequence, kind),
    UNIQUE(run_id, kind)
) STRICT";
const LEGACY_ATTEMPTS: &str = "CREATE TABLE plc_attempt (
    id INTEGER PRIMARY KEY CHECK(id BETWEEN 1 AND 100000),
    token BLOB NOT NULL UNIQUE CHECK(length(token) = 16),
    route TEXT NOT NULL CHECK(length(route) BETWEEN 1 AND 64),
    generation BLOB NOT NULL CHECK(length(generation) = 8),
    sequence BLOB NOT NULL CHECK(length(sequence) = 8),
    kind INTEGER NOT NULL CHECK(kind IN (1, 2)),
    run_id TEXT NOT NULL CHECK(length(run_id) = 36),
    association TEXT NOT NULL CHECK(length(association) BETWEEN 1 AND 4096),
    intent TEXT NOT NULL CHECK(length(intent) BETWEEN 1 AND 4096),
    UNIQUE(route, generation, sequence, kind),
    UNIQUE(run_id, kind)
) STRICT";
const RECEIPTS: &str = "CREATE TABLE plc_receipt (
    token BLOB PRIMARY KEY NOT NULL REFERENCES plc_attempt(token),
    kind INTEGER NOT NULL,
    evidence BLOB NOT NULL,
    CHECK((kind=1 AND length(evidence)=32) OR
          (kind=2 AND evidence IN (x'01', x'02')))
) STRICT";
const LATEST_ON_ROUTE: &str = "CREATE INDEX plc_latest_on_route ON plc_attempt(route,id DESC)";
const NO_ROUTE_BYPASS: &str =
    "CREATE TRIGGER plc_attempt_no_route_bypass BEFORE INSERT ON plc_attempt WHEN EXISTS(
    SELECT 1 FROM plc_attempt a LEFT JOIN plc_receipt r ON r.token=a.token
    WHERE a.id=(SELECT id FROM plc_attempt WHERE route=NEW.route ORDER BY id DESC LIMIT 1)
      AND (r.token IS NULL OR a.id>=NEW.id)
) BEGIN SELECT RAISE(ABORT, 'PLC route is unresolved or its order changed'); END";
const NO_ATTEMPT_UPDATE: &str = "CREATE TRIGGER plc_attempt_no_update BEFORE UPDATE ON plc_attempt BEGIN SELECT RAISE(ABORT, 'PLC attempt is immutable'); END";
const NO_ATTEMPT_DELETE: &str = "CREATE TRIGGER plc_attempt_no_delete BEFORE DELETE ON plc_attempt BEGIN SELECT RAISE(ABORT, 'PLC attempt is immutable'); END";
const NO_ATTEMPT_REPLACE: &str = "CREATE TRIGGER plc_attempt_no_replace BEFORE INSERT ON plc_attempt WHEN EXISTS(SELECT 1 FROM plc_attempt WHERE id=NEW.id OR token=NEW.token OR (route=NEW.route AND generation=NEW.generation AND sequence=NEW.sequence AND kind=NEW.kind) OR (run_id=NEW.run_id AND kind=NEW.kind)) BEGIN SELECT RAISE(ABORT, 'PLC attempt already exists'); END";
const NO_RECEIPT_UPDATE: &str = "CREATE TRIGGER plc_receipt_no_update BEFORE UPDATE ON plc_receipt BEGIN SELECT RAISE(ABORT, 'PLC receipt is immutable'); END";
const NO_RECEIPT_DELETE: &str = "CREATE TRIGGER plc_receipt_no_delete BEFORE DELETE ON plc_receipt BEGIN SELECT RAISE(ABORT, 'PLC receipt is immutable'); END";
const NO_RECEIPT_REPLACE: &str = "CREATE TRIGGER plc_receipt_no_replace BEFORE INSERT ON plc_receipt WHEN EXISTS(SELECT 1 FROM plc_receipt WHERE token=NEW.token) BEGIN SELECT RAISE(ABORT, 'PLC receipt already exists'); END";

const SCHEMA: [&str; 10] = [
    ATTEMPTS,
    RECEIPTS,
    LATEST_ON_ROUTE,
    NO_ROUTE_BYPASS,
    NO_ATTEMPT_UPDATE,
    NO_ATTEMPT_DELETE,
    NO_ATTEMPT_REPLACE,
    NO_RECEIPT_UPDATE,
    NO_RECEIPT_DELETE,
    NO_RECEIPT_REPLACE,
];

const LEGACY_SCHEMA: [&str; 10] = [
    LEGACY_ATTEMPTS,
    RECEIPTS,
    LATEST_ON_ROUTE,
    NO_ROUTE_BYPASS,
    NO_ATTEMPT_UPDATE,
    NO_ATTEMPT_DELETE,
    NO_ATTEMPT_REPLACE,
    NO_RECEIPT_UPDATE,
    NO_RECEIPT_DELETE,
    NO_RECEIPT_REPLACE,
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum JournalError {
    InvalidIntent,
    IdentityConflict,
    UnresolvedOnRoute,
    ReadbackMismatch,
    ReceiptConflict,
    CapacityReached,
    InvalidJournal,
    Storage(String),
    /// Inspect the identical attempted effect. An uncertain commit never
    /// produces a claim and must not be retried using a new identity.
    CommitUncertain(String),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidIntent => f.write_str("PLC 写入意图无效"),
            Self::IdentityConflict => f.write_str("PLC 写入意图与已登记身份冲突"),
            Self::UnresolvedOnRoute => f.write_str("该 PLC 路由有结果待核对的写入"),
            Self::ReadbackMismatch => f.write_str("PLC 读回与冻结的预期结果不符"),
            Self::ReceiptConflict => f.write_str("PLC 回执与持久化写入记录冲突"),
            Self::CapacityReached => f.write_str("PLC 写入日志已达到容量上限"),
            Self::InvalidJournal => f.write_str("PLC 写入日志格式或持久化设置不安全"),
            Self::Storage(detail) => write!(f, "PLC 写入日志存储失败：{detail}"),
            Self::CommitUncertain(detail) => write!(f, "PLC 写入日志提交结果待核对：{detail}"),
        }
    }
}

impl std::error::Error for JournalError {}

type Result<T> = std::result::Result<T, JournalError>;

fn storage(error: impl std::fmt::Display) -> JournalError {
    JournalError::Storage(error.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlcEndpoint {
    pub(crate) plc_id: i64,
    pub(crate) endpoint: SocketAddrV4,
    pub(crate) rack: u8,
    pub(crate) slot: u8,
    pub(crate) db: u16,
}

impl PlcEndpoint {
    fn route(self) -> String {
        format!("{}/{}/{}/{}", self.endpoint, self.rack, self.slot, self.db)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffectKind {
    Reset = 1,
    ResultCommit = 2,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PlcEffectIntent {
    pub(crate) endpoint: PlcEndpoint,
    pub(crate) trigger: DetectedTrigger,
    pub(crate) run_id: String,
    pub(crate) kind: EffectKind,
    pub(crate) protocol_revision: NonZeroU64,
    /// Digest of the verified durable source facts authorizing this effect.
    pub(crate) source_evidence_sha256: [u8; 32],
    /// Digest of the frozen, ordered protocol operation and exact payload.
    pub(crate) request_sha256: [u8; 32],
    /// Exact compact UTF-8 request bytes, including destination and layout.
    pub(crate) request_payload: Vec<u8>,
    /// Digest of the canonical confirmation the protocol requires (readback,
    /// except for an acknowledged Finish notification).
    pub(crate) expected_readback_sha256: [u8; 32],
}

impl PlcEffectIntent {
    fn witness(&self) -> Result<IntentWitness> {
        let audio_generation = self
            .trigger
            .audio_generation
            .ok_or(JournalError::InvalidIntent)?;
        let payload = std::str::from_utf8(&self.request_payload)
            .ok()
            .filter(|payload| !payload.is_empty() && payload.len() <= MAX_REQUEST_PAYLOAD_BYTES)
            .ok_or(JournalError::InvalidIntent)?;
        if !develop_run_id(&self.run_id)
            || self.endpoint.plc_id <= 0
            || self.endpoint.endpoint.port() == 0
            || self.endpoint.rack > 7
            || self.endpoint.slot > 31
            || self.trigger.id.generation == 0
            || self.trigger.id.sequence == 0
            || feedback_request_sha256(payload.as_bytes()) != self.request_sha256
        {
            return Err(JournalError::InvalidIntent);
        }
        let association = json!({
            "plc_id":self.endpoint.plc_id.to_string(),"route":self.endpoint.route(),
            "tracker_generation":self.trigger.id.generation.to_string(),
            "trigger_sequence":self.trigger.id.sequence.to_string(),
            "observed_qpc_ticks":self.trigger.observed.ticks().to_string(),
            "observed_qpc_frequency_hz":self.trigger.observed.frequency_hz().to_string(),
            "trigger_clock_verified":false,"audio_generation":audio_generation.to_string(),
            "run_id":self.run_id,
            "protocol_revision":self.protocol_revision.to_string(),
        });
        let action = json!({
            "kind":self.kind as i64,
            "source_evidence_sha256":self.source_evidence_sha256,
            "request_sha256":self.request_sha256,
            "request_payload":payload,
            "expected_readback_sha256":self.expected_readback_sha256,
        })
        .to_string();
        if action.len() > MAX_INTENT_JSON_BYTES {
            return Err(JournalError::InvalidIntent);
        }
        Ok(IntentWitness {
            association: association.to_string(),
            action,
        })
    }
}

struct IntentWitness {
    association: String,
    action: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefusalReason {
    /// The owner refused on a fresh precondition check before sending anything.
    PreconditionsChanged = 1,
    /// The transport proved that it sent no part of the write plan.
    TransportProvenUnsent = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteObservation {
    /// Every required readback matched, and the transport acknowledged all writes.
    ConfirmedReadback([u8; 32]),
    ProvenUnsent(RefusalReason),
    /// Includes a timeout, a partial write, or ambiguous attribution.
    OutcomeUnknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AttemptStatus {
    pub(crate) token: [u8; 16],
    pub(crate) observation: WriteObservation,
}

/// Frozen diagnostic evidence. It carries no transport or settlement permit.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UnresolvedAttempt {
    pub(crate) token: [u8; 16],
    pub(crate) association_json: String,
    pub(crate) intent_json: String,
}

#[derive(Debug)]
pub(crate) enum ClaimResult {
    New(WriteClaim),
    Existing(AttemptStatus),
}

/// Only a successful fresh SQLite commit issues this linear permit. If dropped,
/// the durable attempt stays unknown. Nothing loads a permit from disk.
#[must_use = "dropping the permit leaves the durable PLC attempt unresolved"]
#[derive(Debug)]
pub(crate) struct WriteClaim {
    token: [u8; 16],
    intent: PlcEffectIntent,
}

impl WriteClaim {
    pub(crate) fn handoff(
        self,
        send: impl FnOnce(&PlcEffectIntent) -> WriteObservation,
    ) -> CompletedWrite {
        let observation = send(&self.intent);
        CompletedWrite {
            claim: self,
            observation,
        }
    }
}

/// A returned observation can be persisted more than once for readback after an
/// uncertain SQLite commit. It cannot produce a new network permit.
#[must_use = "the PLC observation must be recorded or inspected"]
#[derive(Debug)]
pub(crate) struct CompletedWrite {
    claim: WriteClaim,
    observation: WriteObservation,
}

#[derive(serde::Serialize)]
pub(crate) struct PendingReceiptSummary {
    plc_id: String,
    pub(crate) route: String,
    kind: &'static str,
    run_id: String,
}

pub(crate) struct PlcEffectJournal {
    conn: Connection,
}

impl PlcEffectJournal {
    /// Explicit first installation. Never recreate a missing journal during
    /// normal startup. Recovery of a blank or lost file needs separate policy.
    pub(crate) fn initialize(data_dir: &Path) -> Result<Self> {
        let path = journal_path(data_dir)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(storage)?;
        Self::initialize_at(&path)
    }

    // The caller must reserve a new empty file before initializing it.
    fn initialize_at(path: &Path) -> Result<Self> {
        let mut conn = connect(path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        for sql in SCHEMA {
            tx.execute_batch(sql).map_err(storage)?;
        }
        check_schema(&tx)?;
        tx.commit()
            .map_err(|error| JournalError::CommitUncertain(error.to_string()))?;
        Ok(Self { conn })
    }

    pub(crate) fn open(data_dir: &Path) -> Result<Self> {
        let mut conn = connect(&journal_path(data_dir)?)?;
        if check_schema(&conn).is_ok() {
            return Ok(Self { conn });
        }
        upgrade_legacy_journal(&mut conn)?;
        Ok(Self { conn })
    }

    pub(crate) fn open_if_present(data_dir: &Path) -> Result<Option<Self>> {
        match fs::symlink_metadata(data_dir.join(FILE_NAME)) {
            Ok(_) => Self::open(data_dir).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage(error)),
        }
    }

    pub(crate) fn list_unresolved(data_dir: &Path) -> Result<Vec<PendingReceiptSummary>> {
        let Some(journal) = Self::open_if_present(data_dir)? else {
            return Ok(Vec::new());
        };
        let tx = journal.conn.unchecked_transaction().map_err(storage)?;
        check_schema(&tx)?;
        let summaries = {
            let mut query = tx.prepare(
                "SELECT a.association, a.route, a.kind, a.run_id
                 FROM main.plc_attempt a LEFT JOIN main.plc_receipt r ON r.token=a.token
                 WHERE a.id IN (SELECT MAX(id) FROM main.plc_attempt GROUP BY route)
                   AND r.token IS NULL ORDER BY a.route",
            ).map_err(storage)?;
            let mut rows = query.query([]).map_err(storage)?;
            let mut summaries = Vec::new();
            while let Some(row) = rows.next().map_err(storage)? {
                let association: String = row.get(0).map_err(storage)?;
                let association: serde_json::Value = serde_json::from_str(&association)
                    .map_err(|_| JournalError::InvalidJournal)?;
                let plc_id = association["plc_id"].as_str()
                    .filter(|id| crate::develop_plc_layout::positive_i64(id).is_some())
                    .ok_or(JournalError::InvalidJournal)?;
                let kind = match row.get::<_, i64>(2).map_err(storage)? {
                    1 => "reset",
                    2 => "result_commit",
                    _ => return Err(JournalError::InvalidJournal),
                };
                summaries.push(PendingReceiptSummary {
                    plc_id: plc_id.into(),
                    route: row.get(1).map_err(storage)?,
                    kind,
                    run_id: row.get(3).map_err(storage)?,
                });
            }
            summaries
        };
        tx.commit().map_err(storage)?;
        Ok(summaries)
    }

    /// The caller must stop all station work and confirm the PLC is safe
    /// before retiring this ledger. This does not settle or resend any write.
    pub(crate) fn reconcile_unresolved(data_dir: &Path) -> Result<Option<PathBuf>> {
        Self::reconcile_with(data_dir, rename_noclobber)
    }

    fn reconcile_with(
        data_dir: &Path,
        mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<Option<PathBuf>> {
        let journal = Self::open(data_dir)?;
        if !journal.has_any_unresolved()? {
            return Ok(None);
        }
        journal.conn.close().map_err(|(_, error)| storage(error))?;
        let directory = data_dir.canonicalize().map_err(storage)?;
        let live = directory.join(FILE_NAME);
        let stage = tempfile::Builder::new()
            .prefix(".develop_plc_effects.staging-")
            .suffix(".db")
            .tempfile_in(&directory)
            .map_err(storage)?
            .into_temp_path();
        Self::initialize_at(&stage)?.conn.close().map_err(|(_, error)| storage(error))?;

        let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_err(storage)?.as_millis();
        for n in 0..=u32::MAX {
            let suffix = if n == 0 { String::new() } else { format!("-{n}") };
            let name = format!("develop_plc_effects.reconciled-{unix_ms}{suffix}.db");
            let archive = directory.join(&name);
            match fs::symlink_metadata(&archive) {
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage(error)),
            }
            match rename(&live, &archive) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(storage(error)),
            }
            if let Err(error) = rename(&stage, &live) {
                // The temporary path is removed on drop. Never clobber another
                // ledger if restoring the original at its old path is unsafe.
                return Err(match rename(&archive, &live) {
                    Ok(()) => storage(error),
                    Err(rollback) => storage(format!(
                        "无法发布新日志：{error}；无法恢复原日志：{rollback}；原日志位于 {}",
                        archive.display()
                    )),
                });
            }
            return Ok(Some(data_dir.join(name)));
        }
        Err(storage("无法为 PLC 日志分配唯一归档文件名"))
    }

    pub(crate) fn inspect(&self, intent: &PlcEffectIntent) -> Result<Option<AttemptStatus>> {
        let witness = intent.witness()?;
        let tx = self.conn.unchecked_transaction().map_err(storage)?;
        check_schema(&tx)?;
        let status = read_exact(&tx, intent, &witness)?;
        tx.commit().map_err(storage)?;
        Ok(status)
    }

    /// Route-based inspection works after a restart even when the original
    /// in-memory request is gone. The existing application PLC ID may differ.
    pub(crate) fn inspect_unresolved(
        &self,
        endpoint: PlcEndpoint,
    ) -> Result<Option<UnresolvedAttempt>> {
        let tx = self.conn.unchecked_transaction().map_err(storage)?;
        check_schema(&tx)?;
        let pending = read_unresolved(&tx, &endpoint.route())?;
        tx.commit().map_err(storage)?;
        Ok(pending)
    }

    pub(crate) fn has_any_unresolved(&self) -> Result<bool> {
        let tx = self.conn.unchecked_transaction().map_err(storage)?;
        check_schema(&tx)?;
        let pending: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM main.plc_attempt a
                    LEFT JOIN main.plc_receipt r ON r.token=a.token
                    WHERE r.token IS NULL
                )",
                [],
                |row| row.get(0),
            )
            .map_err(storage)?;
        tx.commit().map_err(storage)?;
        Ok(pending)
    }

    pub(crate) fn claim(&mut self, intent: PlcEffectIntent) -> Result<ClaimResult> {
        let witness = intent.witness()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        check_schema(&tx)?;
        if let Some(status) = read_exact(&tx, &intent, &witness)? {
            return Ok(ClaimResult::Existing(status));
        }
        let route = intent.endpoint.route();
        if read_unresolved(&tx, &route)?.is_some() {
            return Err(JournalError::UnresolvedOnRoute);
        }
        let latest: i64 = tx
            .query_row(
                "SELECT coalesce(max(id),0) FROM main.plc_attempt",
                [],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if latest >= MAX_ATTEMPTS {
            return Err(JournalError::CapacityReached);
        }
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(storage)?;
        tx.execute(
            "INSERT INTO main.plc_attempt(id,token,route,generation,sequence,kind,run_id,association,intent)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                latest + 1,
                token,
                route,
                intent.trigger.id.generation.to_be_bytes(),
                intent.trigger.id.sequence.to_be_bytes(),
                intent.kind as i64,
                intent.run_id,
                witness.association,
                witness.action
            ],
        )
        .map_err(storage)?;
        tx.commit()
            .map_err(|error| JournalError::CommitUncertain(error.to_string()))?;
        Ok(ClaimResult::New(WriteClaim { token, intent }))
    }

    pub(crate) fn record(&mut self, completed: &CompletedWrite) -> Result<AttemptStatus> {
        let intent = &completed.claim.intent;
        let witness = intent.witness()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        check_schema(&tx)?;
        let status = read_exact(&tx, intent, &witness)?
            .filter(|status| status.token == completed.claim.token)
            .ok_or(JournalError::ReceiptConflict)?;
        let observation = completed.observation;
        if status.observation == observation {
            return Ok(status);
        }
        if status.observation != WriteObservation::OutcomeUnknown {
            return Err(JournalError::ReceiptConflict);
        }
        let refusal_byte;
        let (kind, evidence): (i64, &[u8]) = match &observation {
            WriteObservation::ConfirmedReadback(digest) => {
                if *digest != intent.expected_readback_sha256 {
                    return Err(JournalError::ReadbackMismatch);
                }
                (1, digest)
            }
            WriteObservation::ProvenUnsent(reason) => {
                refusal_byte = [*reason as u8];
                (2, &refusal_byte)
            }
            WriteObservation::OutcomeUnknown => return Ok(status),
        };
        let affected = tx
            .execute(
                "INSERT INTO main.plc_receipt(token,kind,evidence)
             SELECT token,?1,?2 FROM main.plc_attempt
             WHERE token=?3 AND association=?4 AND intent=?5
               AND NOT EXISTS(SELECT 1 FROM main.plc_receipt WHERE token=?3)",
                params![
                    kind,
                    evidence,
                    status.token,
                    witness.association,
                    witness.action
                ],
            )
            .map_err(storage)?;
        if affected != 1 {
            return Err(JournalError::ReceiptConflict);
        }
        tx.commit()
            .map_err(|error| JournalError::CommitUncertain(error.to_string()))?;
        Ok(AttemptStatus {
            token: status.token,
            observation,
        })
    }
}

fn rename_noclobber(from: &Path, to: &Path) -> std::io::Result<()> {
    let from: Vec<u16> = from.as_os_str().encode_wide().chain([0]).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain([0]).collect();
    // MoveFileW does not replace an existing destination on Windows.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn journal_path(dir: &Path) -> Result<PathBuf> {
    if !dir.is_absolute()
        || !fs::symlink_metadata(dir)
            .map_err(storage)?
            .file_type()
            .is_dir()
    {
        return Err(JournalError::InvalidJournal);
    }
    Ok(dir.join(FILE_NAME))
}

fn connect(path: &Path) -> Result<Connection> {
    if !fs::symlink_metadata(path)
        .map_err(storage)?
        .file_type()
        .is_file()
    {
        return Err(JournalError::InvalidJournal);
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(storage)?;
    conn.busy_timeout(BUSY_WINDOW).map_err(storage)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 16 * 1024);
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(storage)?;
    conn.pragma_update(None, "foreign_keys", true)
        .map_err(storage)?;
    conn.pragma_update(None, "synchronous", "EXTRA")
        .map_err(storage)?;
    let pages: i64 = conn
        .query_row("PRAGMA main.max_page_count=32768", [], |r| r.get(0))
        .map_err(storage)?;
    let page_bytes: i64 = conn
        .query_row("PRAGMA main.page_size", [], |r| r.get(0))
        .map_err(storage)?;
    let sync: i64 = conn
        .query_row("PRAGMA main.synchronous", [], |r| r.get(0))
        .map_err(storage)?;
    let mode: String = conn
        .query_row("PRAGMA main.journal_mode", [], |r| r.get(0))
        .map_err(storage)?;
    if pages != MAX_PAGES || page_bytes != PAGE_BYTES || sync != 3 || mode != "delete" {
        return Err(JournalError::InvalidJournal);
    }
    Ok(conn)
}

fn check_schema(conn: &Connection) -> Result<()> {
    check_schema_against(conn, &SCHEMA)
}

fn check_schema_against(conn: &Connection, expected: &[&str; 10]) -> Result<()> {
    let mut query = conn
        .prepare("SELECT sql FROM main.sqlite_schema WHERE sql IS NOT NULL")
        .map_err(storage)?;
    let mut rows = query.query([]).map_err(storage)?;
    let mut seen = [false; 10];
    while let Some(row) = rows.next().map_err(storage)? {
        let sql: String = row.get(0).map_err(storage)?;
        let index = expected
            .iter()
            .position(|known| *known == sql)
            .filter(|index| !seen[*index])
            .ok_or(JournalError::InvalidJournal)?;
        seen[index] = true;
    }
    if seen.iter().all(|present| *present) {
        Ok(())
    } else {
        Err(JournalError::InvalidJournal)
    }
}

struct StoredAttemptRow {
    id: i64,
    token: Vec<u8>,
    route: String,
    generation: Vec<u8>,
    sequence: Vec<u8>,
    kind: i64,
    run_id: String,
    association: String,
    intent: String,
}

struct StoredReceiptRow {
    token: Vec<u8>,
    kind: i64,
    evidence: Vec<u8>,
}

fn upgrade_legacy_journal(conn: &mut Connection) -> Result<()> {
    conn.pragma_update(Some(rusqlite::DatabaseName::Main), "foreign_keys", false)
        .map_err(storage)?;
    let fk_off: i64 = conn
        .query_row("PRAGMA main.foreign_keys", [], |r| r.get(0))
        .map_err(storage)?;
    if fk_off != 0 {
        let _ = conn.pragma_update(Some(rusqlite::DatabaseName::Main), "foreign_keys", true);
        return Err(JournalError::InvalidJournal);
    }

    let migration_result = (|| -> Result<()> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Exclusive)
            .map_err(storage)?;
        if check_schema(&tx).is_ok() {
            tx.commit().map_err(storage)?;
            return Ok(());
        }
        check_schema_against(&tx, &LEGACY_SCHEMA)?;

        let attempts = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, token, route, generation, sequence, kind, run_id, association, intent
                     FROM main.plc_attempt ORDER BY id ASC",
                )
                .map_err(storage)?;
            let mut rows = stmt.query([]).map_err(storage)?;
            let mut list = Vec::new();
            while let Some(row) = rows.next().map_err(storage)? {
                list.push(StoredAttemptRow {
                    id: row.get(0).map_err(storage)?,
                    token: row.get(1).map_err(storage)?,
                    route: row.get(2).map_err(storage)?,
                    generation: row.get(3).map_err(storage)?,
                    sequence: row.get(4).map_err(storage)?,
                    kind: row.get(5).map_err(storage)?,
                    run_id: row.get(6).map_err(storage)?,
                    association: row.get(7).map_err(storage)?,
                    intent: row.get(8).map_err(storage)?,
                });
            }
            list
        };

        let receipts = {
            let mut stmt = tx
                .prepare("SELECT token, kind, evidence FROM main.plc_receipt")
                .map_err(storage)?;
            let mut rows = stmt.query([]).map_err(storage)?;
            let mut list = Vec::new();
            while let Some(row) = rows.next().map_err(storage)? {
                list.push(StoredReceiptRow {
                    token: row.get(0).map_err(storage)?,
                    kind: row.get(1).map_err(storage)?,
                    evidence: row.get(2).map_err(storage)?,
                });
            }
            list
        };

        tx.execute_batch(
            "DROP TRIGGER plc_attempt_no_route_bypass;
             DROP TRIGGER plc_attempt_no_update;
             DROP TRIGGER plc_attempt_no_delete;
             DROP TRIGGER plc_attempt_no_replace;
             DROP TRIGGER plc_receipt_no_update;
             DROP TRIGGER plc_receipt_no_delete;
             DROP TRIGGER plc_receipt_no_replace;
             DROP INDEX plc_latest_on_route;
             DROP TABLE plc_receipt;
             DROP TABLE plc_attempt;",
        )
        .map_err(storage)?;

        // Step 5: Create ONLY the 2 tables first and restore ALL rows BEFORE installing triggers
        // so same-route resolved-then-unresolved histories never trip plc_attempt_no_route_bypass.
        tx.execute_batch(ATTEMPTS).map_err(storage)?;
        tx.execute_batch(RECEIPTS).map_err(storage)?;

        {
            let mut insert_attempt = tx
                .prepare(
                    "INSERT INTO main.plc_attempt(id,token,route,generation,sequence,kind,run_id,association,intent)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                )
                .map_err(storage)?;
            for row in &attempts {
                insert_attempt
                    .execute(params![
                        row.id,
                        row.token,
                        row.route,
                        row.generation,
                        row.sequence,
                        row.kind,
                        row.run_id,
                        row.association,
                        row.intent,
                    ])
                    .map_err(storage)?;
            }
        }
        {
            let mut insert_receipt = tx
                .prepare("INSERT INTO main.plc_receipt(token,kind,evidence) VALUES(?1,?2,?3)")
                .map_err(storage)?;
            for row in &receipts {
                insert_receipt
                    .execute(params![row.token, row.kind, row.evidence])
                    .map_err(storage)?;
            }
        }

        // Step 6: Install LATEST_ON_ROUTE and all 7 CREATE TRIGGER statements verbatim.
        for sql in &SCHEMA[2..] {
            tx.execute_batch(sql).map_err(storage)?;
        }

        // Step 7: Verify PRAGMA main.foreign_key_check returns zero rows AND byte-for-byte check_schema.
        let has_fk_violation = tx
            .prepare("PRAGMA main.foreign_key_check")
            .map_err(storage)?
            .exists([])
            .map_err(storage)?;
        if has_fk_violation {
            return Err(JournalError::InvalidJournal);
        }
        check_schema(&tx)?;
        tx.commit()
            .map_err(|error| JournalError::CommitUncertain(error.to_string()))
    })();

    // Step 8: Always restore PRAGMA main.foreign_keys = ON on both success and error rollback.
    let restore = conn
        .pragma_update(Some(rusqlite::DatabaseName::Main), "foreign_keys", true)
        .map_err(storage)
        .and_then(|()| {
            let fk_on: i64 = conn
                .query_row("PRAGMA main.foreign_keys", [], |r| r.get(0))
                .map_err(storage)?;
            if fk_on == 1 {
                Ok(())
            } else {
                Err(JournalError::InvalidJournal)
            }
        });

    migration_result.and(restore)
}

fn read_unresolved(conn: &Connection, route: &str) -> Result<Option<UnresolvedAttempt>> {
    // A route gets a new attempt after its previous receipt. The indexed
    // latest attempt is the only one that could still be unresolved.
    conn.query_row(
        "SELECT a.token,a.association,a.intent FROM main.plc_attempt a
         LEFT JOIN main.plc_receipt r ON r.token=a.token
         WHERE a.id=(SELECT id FROM main.plc_attempt WHERE route=?1 ORDER BY id DESC LIMIT 1)
           AND r.token IS NULL",
        [route],
        |row| {
            Ok(UnresolvedAttempt {
                token: row.get(0)?,
                association_json: row.get(1)?,
                intent_json: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(storage)
}

fn read_exact(
    conn: &Connection,
    intent: &PlcEffectIntent,
    witness: &IntentWitness,
) -> Result<Option<AttemptStatus>> {
    let mut query = conn
        .prepare(
            "SELECT a.token,a.kind,a.association,a.intent,r.kind,r.evidence
         FROM main.plc_attempt a LEFT JOIN main.plc_receipt r ON r.token=a.token
         WHERE (a.route=?1 AND a.generation=?2 AND a.sequence=?3) OR a.run_id=?4
         LIMIT 4",
        )
        .map_err(storage)?;
    let mut rows = query
        .query(params![
            intent.endpoint.route(),
            intent.trigger.id.generation.to_be_bytes(),
            intent.trigger.id.sequence.to_be_bytes(),
            intent.run_id
        ])
        .map_err(storage)?;
    let mut status = None;
    while let Some(row) = rows.next().map_err(storage)? {
        // Reset and result may have different payloads and proofs, but
        // attaching the same detection or run to another station is unsafe.
        if row.get::<_, String>(2).map_err(storage)? != witness.association {
            return Err(JournalError::IdentityConflict);
        }
        if row.get::<_, i64>(1).map_err(storage)? != intent.kind as i64 {
            continue;
        }
        if status.is_some() || row.get::<_, String>(3).map_err(storage)? != witness.action {
            return Err(JournalError::IdentityConflict);
        }
        let token = row.get::<_, [u8; 16]>(0).map_err(storage)?;
        let kind = row.get::<_, Option<i64>>(4).map_err(storage)?;
        let evidence = row.get::<_, Option<Vec<u8>>>(5).map_err(storage)?;
        let observation = match (kind, evidence.as_deref()) {
            (None, None) => WriteObservation::OutcomeUnknown,
            (Some(1), Some(value)) if value == intent.expected_readback_sha256 => {
                WriteObservation::ConfirmedReadback(intent.expected_readback_sha256)
            }
            (Some(2), Some([1])) => {
                WriteObservation::ProvenUnsent(RefusalReason::PreconditionsChanged)
            }
            (Some(2), Some([2])) => {
                WriteObservation::ProvenUnsent(RefusalReason::TransportProvenUnsent)
            }
            _ => return Err(JournalError::InvalidJournal),
        };
        status = Some(AttemptStatus { token, observation });
    }
    Ok(status)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jingchen_backend::plc_trigger::TriggerId;
    use jingchen_backend::qpc_alignment::TriggerQpc;

    pub(crate) fn intent(kind: EffectKind) -> PlcEffectIntent {
        let request_payload = format!(r#"["fixture",{}]"#, kind as u8).into_bytes();
        PlcEffectIntent {
            endpoint: PlcEndpoint {
                plc_id: 3,
                endpoint: "127.0.0.1:102".parse().unwrap(),
                rack: 0,
                slot: 1,
                db: 5,
            },
            trigger: DetectedTrigger {
                id: TriggerId {
                    generation: u64::MAX,
                    sequence: u64::MAX - 2,
                },
                observed: TriggerQpc::new(i64::MAX - 1, 10_000_000).unwrap(),
                audio_generation: NonZeroU64::new(u64::MAX - 9),
            },
            run_id: "b319cbd8-29a0-485b-a184-8d1831eab308".to_string(),
            kind,
            protocol_revision: NonZeroU64::new(u64::MAX).unwrap(),
            source_evidence_sha256: [31; 32],
            request_sha256: feedback_request_sha256(&request_payload),
            request_payload,
            expected_readback_sha256: [57; 32],
        }
    }

    fn new_claim(outcome: ClaimResult) -> WriteClaim {
        match outcome {
            ClaimResult::New(claim) => claim,
            ClaimResult::Existing(status) => panic!("expected a new claim, found {status:?}"),
        }
    }

    #[test]
    fn crash_and_restart_cannot_reclaim_unknown_or_create_another_same_route_write() {
        let dir = tempfile::tempdir().unwrap();
        assert!(PlcEffectJournal::open(dir.path()).is_err());
        assert!(!dir.path().join(FILE_NAME).exists());
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let claim = new_claim(journal.claim(intent(EffectKind::Reset)).unwrap());
        let token = claim.token;
        drop(claim);
        drop(journal);
        assert!(PlcEffectJournal::initialize(dir.path()).is_err());
        let mut journal = PlcEffectJournal::open(dir.path()).unwrap();
        let expected = AttemptStatus {
            token,
            observation: WriteObservation::OutcomeUnknown,
        };
        assert_eq!(
            journal.inspect(&intent(EffectKind::Reset)).unwrap(),
            Some(expected)
        );
        let pending = journal
            .inspect_unresolved(intent(EffectKind::Reset).endpoint)
            .unwrap()
            .unwrap();
        assert_eq!(pending.token, token);
        let association: serde_json::Value =
            serde_json::from_str(&pending.association_json).unwrap();
        assert_eq!(association["tracker_generation"], u64::MAX.to_string());
        assert_eq!(association["trigger_clock_verified"], false);
        let action: serde_json::Value = serde_json::from_str(&pending.intent_json).unwrap();
        let expected_intent = intent(EffectKind::Reset);
        assert_eq!(
            action["request_payload"].as_str().unwrap().as_bytes(),
            expected_intent.request_payload
        );
        assert_eq!(
            action["request_sha256"],
            json!(expected_intent.request_sha256)
        );
        assert!(matches!(journal.claim(intent(EffectKind::Reset)).unwrap(),
            ClaimResult::Existing(status) if status == expected));
        assert_eq!(
            journal.claim(intent(EffectKind::ResultCommit)).unwrap_err(),
            JournalError::UnresolvedOnRoute
        );
        let mut independent = intent(EffectKind::ResultCommit);
        independent.endpoint.db += 1;
        independent.run_id = "e50b6ea4-a8bb-430a-a53b-6f34f09b44b6".to_string();
        assert!(matches!(
            journal.claim(independent).unwrap(),
            ClaimResult::New(_)
        ));
    }

    #[test]
    fn ledger_checks_the_raw_and_serialized_size_and_hash_before_issuing_a_permit() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let mut changed = intent(EffectKind::Reset);
        changed.request_payload.push(b' ');
        assert_eq!(
            journal.claim(changed).unwrap_err(),
            JournalError::InvalidIntent
        );
        for payload in [
            vec![],
            vec![0xff],
            vec![b'x'; MAX_REQUEST_PAYLOAD_BYTES + 1],
            vec![b'"'; MAX_REQUEST_PAYLOAD_BYTES],
        ] {
            let mut invalid = intent(EffectKind::Reset);
            invalid.request_sha256 = feedback_request_sha256(&payload);
            invalid.request_payload = payload;
            assert_eq!(
                journal.claim(invalid).unwrap_err(),
                JournalError::InvalidIntent
            );
        }
        assert_eq!(journal.inspect(&intent(EffectKind::Reset)).unwrap(), None);
    }

    #[test]
    fn confirmation_requires_exact_readback_and_duplicate_receipt_is_inspection() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let claim = new_claim(journal.claim(intent(EffectKind::Reset)).unwrap());
        let other_connection = PlcEffectJournal::open(dir.path()).unwrap();
        let complete = claim.handoff(|intent| {
            let before = other_connection.inspect(intent).unwrap().unwrap();
            assert_eq!(before.observation, WriteObservation::OutcomeUnknown);
            WriteObservation::ConfirmedReadback(intent.expected_readback_sha256)
        });
        let expected = journal.record(&complete).unwrap();
        assert_eq!(journal.record(&complete).unwrap(), expected);
        drop(journal);
        let mut journal = PlcEffectJournal::open(dir.path()).unwrap();
        assert_eq!(
            journal.inspect(&intent(EffectKind::Reset)).unwrap(),
            Some(expected)
        );
        let result = new_claim(journal.claim(intent(EffectKind::ResultCommit)).unwrap())
            .handoff(|_| WriteObservation::ConfirmedReadback([255; 32]));
        assert_eq!(
            journal.record(&result).unwrap_err(),
            JournalError::ReadbackMismatch
        );
        assert_eq!(
            journal
                .inspect(&intent(EffectKind::ResultCommit))
                .unwrap()
                .unwrap()
                .observation,
            WriteObservation::OutcomeUnknown
        );
    }

    #[test]
    fn exact_identity_and_token_mismatches_cannot_reclassify_an_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let claim = new_claim(journal.claim(intent(EffectKind::Reset)).unwrap());
        let mut changed = intent(EffectKind::Reset);
        changed.source_evidence_sha256[0] ^= 1;
        assert_eq!(
            journal.claim(changed).unwrap_err(),
            JournalError::IdentityConflict
        );
        let mut changed = intent(EffectKind::Reset);
        changed.endpoint.plc_id += 1;
        assert_eq!(
            journal.claim(changed).unwrap_err(),
            JournalError::IdentityConflict
        );
        let mut changed = intent(EffectKind::Reset);
        changed.trigger.id.generation -= 1;
        assert_eq!(
            journal.claim(changed).unwrap_err(),
            JournalError::IdentityConflict
        );
        let mut changed = intent(EffectKind::ResultCommit);
        changed.run_id = "e50b6ea4-a8bb-430a-a53b-6f34f09b44b6".to_string();
        assert_eq!(
            journal.claim(changed).unwrap_err(),
            JournalError::IdentityConflict
        );
        let mut changed = intent(EffectKind::ResultCommit);
        changed.protocol_revision = NonZeroU64::new(2).unwrap();
        assert_eq!(
            journal.claim(changed).unwrap_err(),
            JournalError::IdentityConflict
        );
        let mut complete =
            claim.handoff(|_| WriteObservation::ProvenUnsent(RefusalReason::PreconditionsChanged));
        assert_eq!(
            journal.record(&complete).unwrap().observation,
            complete.observation
        );
        complete.observation = WriteObservation::ProvenUnsent(RefusalReason::TransportProvenUnsent);
        assert_eq!(
            journal.record(&complete).unwrap_err(),
            JournalError::ReceiptConflict
        );
        complete.claim.token[0] ^= 1;
        assert_eq!(
            journal.record(&complete).unwrap_err(),
            JournalError::ReceiptConflict
        );
    }

    #[test]
    fn ambiguous_transport_and_schema_mutation_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let claim = new_claim(journal.claim(intent(EffectKind::Reset)).unwrap());
        let complete = claim.handoff(|_| WriteObservation::OutcomeUnknown);
        assert_eq!(
            journal.record(&complete).unwrap().observation,
            WriteObservation::OutcomeUnknown
        );
        assert!(journal.conn.execute("DELETE FROM plc_attempt", []).is_err());
        assert!(journal
            .conn
            .execute(
                "INSERT OR REPLACE INTO plc_attempt SELECT * FROM plc_attempt",
                []
            )
            .is_err());
        journal
            .conn
            .execute_batch("DROP TRIGGER plc_attempt_no_replace")
            .unwrap();
        assert_eq!(
            journal.inspect(&intent(EffectKind::Reset)).unwrap_err(),
            JournalError::InvalidJournal
        );
    }

    #[test]
    fn has_any_unresolved_reflects_pending_and_recorded_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        assert!(!journal.has_any_unresolved().unwrap());
        let claim = new_claim(journal.claim(intent(EffectKind::Reset)).unwrap());
        assert!(journal.has_any_unresolved().unwrap());
        let unknown = claim.handoff(|_| WriteObservation::OutcomeUnknown);
        journal.record(&unknown).unwrap();
        assert!(journal.has_any_unresolved().unwrap());

        let dir2 = tempfile::tempdir().unwrap();
        let mut journal2 = PlcEffectJournal::initialize(dir2.path()).unwrap();
        let claim2 = new_claim(journal2.claim(intent(EffectKind::Reset)).unwrap());
        let confirmed =
            claim2.handoff(|intent| WriteObservation::ConfirmedReadback(intent.expected_readback_sha256));
        journal2.record(&confirmed).unwrap();
        assert!(!journal2.has_any_unresolved().unwrap());
    }

    #[test]
    fn list_unresolved_returns_only_pending_routes_in_route_order() {
        let dir = tempfile::tempdir().unwrap();
        assert!(PlcEffectJournal::list_unresolved(dir.path()).unwrap().is_empty());
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let mut second = intent(EffectKind::ResultCommit);
        second.endpoint.plc_id = 18;
        second.endpoint.db = 8;
        second.run_id = "b319cbd8-29a0-485b-a184-8d1831eab309".into();
        let mut already_confirmed = intent(EffectKind::Reset);
        already_confirmed.endpoint.db = 1;
        already_confirmed.run_id = "e50b6ea4-a8bb-430a-a53b-6f34f09b44b6".into();
        let confirmed = new_claim(journal.claim(already_confirmed).unwrap())
            .handoff(|intent| WriteObservation::ConfirmedReadback(intent.expected_readback_sha256));
        journal.record(&confirmed).unwrap();

        let second_run = second.run_id.clone();
        drop(new_claim(journal.claim(second).unwrap()));
        drop(new_claim(journal.claim(intent(EffectKind::Reset)).unwrap()));
        drop(journal);

        let summaries = PlcEffectJournal::list_unresolved(dir.path()).unwrap();
        assert_eq!(json!(summaries), json!([
            {"plc_id":"3", "route":"127.0.0.1:102/0/1/5", "kind":"reset", "run_id":intent(EffectKind::Reset).run_id},
            {"plc_id":"18", "route":"127.0.0.1:102/0/1/8", "kind":"result_commit", "run_id":second_run},
        ]));
    }

    #[test]
    fn failed_reconciliation_publish_restores_live_journal_and_cleans_staging() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let attempt = intent(EffectKind::Reset);
        drop(new_claim(journal.claim(intent(EffectKind::Reset)).unwrap()));
        let pending = journal.inspect_unresolved(attempt.endpoint).unwrap();
        drop(journal);
        let live = dir.path().join(FILE_NAME);
        let original = fs::read(&live).unwrap();
        let mut moves = 0;
        let result = PlcEffectJournal::reconcile_with(dir.path(), |from, to| {
            moves += 1;
            if moves == 2 {
                assert!(!to.exists());
                assert_eq!(to.file_name(), Some(FILE_NAME.as_ref()));
                let staged = PlcEffectJournal { conn: connect(from).unwrap() };
                assert!(!staged.has_any_unresolved().unwrap());
                return Err(std::io::Error::other("publish failed"));
            }
            rename_noclobber(from, to)
        });
        assert!(matches!(result, Err(JournalError::Storage(detail)) if detail.contains("publish failed")));
        assert_eq!(moves, 3);
        assert_eq!(fs::read(&live).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let journal = PlcEffectJournal::open(dir.path()).unwrap();
        assert_eq!(journal.inspect_unresolved(attempt.endpoint).unwrap(), pending);
    }

    #[test]
    fn reconcile_clean_journal_does_not_archive_or_erase_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let claim = new_claim(journal.claim(intent(EffectKind::Reset)).unwrap());
        let confirmed = claim.handoff(|intent| WriteObservation::ConfirmedReadback(intent.expected_readback_sha256));
        let receipt = journal.record(&confirmed).unwrap();
        drop(journal);

        assert_eq!(PlcEffectJournal::reconcile_unresolved(dir.path()).unwrap(), None);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let journal = PlcEffectJournal::open(dir.path()).unwrap();
        assert_eq!(journal.inspect(&intent(EffectKind::Reset)).unwrap(), Some(receipt));
    }

    #[test]
    fn reconcile_unresolved_archives_original_evidence_and_unblocks_route() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let attempt = intent(EffectKind::Reset);
        drop(new_claim(journal.claim(intent(EffectKind::Reset)).unwrap()));
        let old_pending = journal.inspect_unresolved(attempt.endpoint).unwrap().unwrap();
        drop(journal);

        let archive = PlcEffectJournal::reconcile_unresolved(dir.path()).unwrap().unwrap();
        assert_eq!(archive.parent(), Some(dir.path()));
        let file_name = archive.file_name().unwrap().to_str().unwrap();
        let timestamp = file_name.strip_prefix("develop_plc_effects.reconciled-")
            .and_then(|name| name.strip_suffix(".db")).unwrap();
        assert!(timestamp.parse::<u128>().unwrap() > 0);
        let archived = PlcEffectJournal { conn: connect(&archive).unwrap() };
        assert_eq!(archived.inspect_unresolved(attempt.endpoint).unwrap(), Some(old_pending));
        let mut current = PlcEffectJournal::open(dir.path()).unwrap();
        assert!(!current.has_any_unresolved().unwrap());
        assert_eq!(current.inspect_unresolved(attempt.endpoint).unwrap(), None);
        let next = new_claim(current.claim(attempt).unwrap());
        let confirmed = next.handoff(|intent| WriteObservation::ConfirmedReadback(intent.expected_readback_sha256));
        current.record(&confirmed).unwrap();
        drop(current);
        assert_eq!(PlcEffectJournal::reconcile_unresolved(dir.path()).unwrap(), None);
    }

    #[test]
    fn concurrent_owners_receive_at_most_one_transport_permit() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let mut contender = PlcEffectJournal::open(dir.path()).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                barrier.wait();
                contender.claim(intent(EffectKind::Reset))
            });
            barrier.wait();
            let own = journal.claim(intent(EffectKind::Reset));
            let outcomes = [own, other.join().unwrap()];
            let mut issued = 0;
            for outcome in outcomes {
                match outcome {
                    Ok(ClaimResult::New(_)) => issued += 1,
                    Ok(ClaimResult::Existing(status)) => {
                        assert_eq!(status.observation, WriteObservation::OutcomeUnknown);
                    }
                    // A busy owner may retry the exact identity on a later
                    // lookup. It never receives an optimistic claim.
                    Err(JournalError::Storage(_)) => {}
                    other => panic!("unexpected journal outcome: {other:?}"),
                }
            }
            assert_eq!(issued, 1);
        });
    }

    #[test]
    fn upgrades_legacy_journal_with_resolved_then_unresolved_same_route_and_accepts_readable_run_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        {
            let mut conn = connect(&path).unwrap();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            for sql in LEGACY_SCHEMA {
                tx.execute_batch(sql).unwrap();
            }
            check_schema_against(&tx, &LEGACY_SCHEMA).unwrap();

            // Route A: confirmed Reset (id=1) followed by unresolved ResultCommit (id=2) on the SAME route!
            let reset_a = intent(EffectKind::Reset);
            let witness_reset_a = reset_a.witness().unwrap();
            let token_reset_a = [1u8; 16];
            tx.execute(
                "INSERT INTO main.plc_attempt(id,token,route,generation,sequence,kind,run_id,association,intent)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    1i64,
                    token_reset_a,
                    reset_a.endpoint.route(),
                    reset_a.trigger.id.generation.to_be_bytes(),
                    reset_a.trigger.id.sequence.to_be_bytes(),
                    reset_a.kind as i64,
                    reset_a.run_id,
                    witness_reset_a.association,
                    witness_reset_a.action,
                ],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO main.plc_receipt(token,kind,evidence) VALUES(?1,1,?2)",
                params![token_reset_a, reset_a.expected_readback_sha256],
            )
            .unwrap();

            let result_a = intent(EffectKind::ResultCommit);
            let witness_result_a = result_a.witness().unwrap();
            let token_result_a = [2u8; 16];
            tx.execute(
                "INSERT INTO main.plc_attempt(id,token,route,generation,sequence,kind,run_id,association,intent)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    2i64,
                    token_result_a,
                    result_a.endpoint.route(),
                    result_a.trigger.id.generation.to_be_bytes(),
                    result_a.trigger.id.sequence.to_be_bytes(),
                    result_a.kind as i64,
                    result_a.run_id,
                    witness_result_a.association,
                    witness_result_a.action,
                ],
            )
            .unwrap();

            tx.commit().unwrap();
        }

        // Open upgrades legacy journal cleanly without tripping plc_attempt_no_route_bypass or FK checks
        let mut journal = PlcEffectJournal::open(dir.path()).unwrap();
        let fk_enabled: i64 = journal
            .conn
            .query_row("PRAGMA main.foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk_enabled, 1);
        assert!(!journal
            .conn
            .prepare("PRAGMA main.foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap());
        check_schema(&journal.conn).unwrap();

        // Confirmed reset + unresolved result on Route A are both preserved; Route A remains blocked!
        assert_eq!(
            journal.inspect(&intent(EffectKind::Reset)).unwrap(),
            Some(AttemptStatus {
                token: [1u8; 16],
                observation: WriteObservation::ConfirmedReadback(
                    intent(EffectKind::Reset).expected_readback_sha256
                ),
            })
        );
        let unresolved_a = journal
            .inspect_unresolved(intent(EffectKind::ResultCommit).endpoint)
            .unwrap()
            .unwrap();
        assert_eq!(unresolved_a.token, [2u8; 16]);

        let mut blocked_same_route = intent(EffectKind::Reset);
        blocked_same_route.trigger.id.sequence -= 1;
        blocked_same_route.run_id = "PLC-SN-8899_20261203_083015_A3F9K2".to_string();
        assert_eq!(
            journal.claim(blocked_same_route).unwrap_err(),
            JournalError::UnresolvedOnRoute
        );

        // Another route accepts readable run_ids (`24..=71` bytes) and persists receipts cleanly!
        let mut readable = intent(EffectKind::Reset);
        readable.endpoint.db = 9;
        readable.run_id = "PLC-SN-8899_20261203_083015_A3F9K2".to_string();
        let claim = new_claim(journal.claim(readable).unwrap());
        let completed = claim.handoff(|i| WriteObservation::ConfirmedReadback(i.expected_readback_sha256));
        assert_eq!(
            journal.record(&completed).unwrap().observation,
            WriteObservation::ConfirmedReadback([57; 32])
        );
        drop(journal);

        // Reopen passes byte-for-byte check_schema directly on the already-upgraded journal
        let reopened = PlcEffectJournal::open(dir.path()).unwrap();
        check_schema(&reopened.conn).unwrap();
    }

    #[test]
    fn corrupt_non_legacy_schema_fails_closed_and_restores_foreign_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        {
            let conn = connect(&path).unwrap();
            conn.execute_batch("CREATE TABLE bogus (id INTEGER PRIMARY KEY)")
                .unwrap();
        }
        assert_eq!(
            PlcEffectJournal::open(dir.path()).err(),
            Some(JournalError::InvalidJournal)
        );
    }
}
