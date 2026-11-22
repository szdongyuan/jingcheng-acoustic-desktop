//! Durable PCM evidence retained by a stopped recording owner.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use crate::anchored_wav::{
    AnchoredDirectory, AnchoredFileIdentity, AnchoredReadRecovery, AnchoredRecovery,
    DirectoryIdentity,
};
use crate::capture_manifest::{CaptureManifest, ManifestError};
use crate::capture_registry_v2::{
    CaptureRegistryV2, RegistryV2Error, ReservationV2, DATABASE_READ_BUSY, DATABASE_READ_TIMEOUT,
};
use crate::capture_worker::LiveRecovery;
use crate::recovery_spool::{
    inspect_recovery_with_cancellation, persist_recovery_spans, sample_digest_fragments,
    PersistedRecovery, RecoveryDescriptor, RecoveryKind, SavedOwner,
};
use crate::stream_generation_registry::{GenerationReservation, StreamGenerationRegistry};

mod raw;
mod projected;
pub use raw::{lookup_raw_pcm, preserve_raw_pcm, RawPcmBackup, RawPcmEvidence, RawPcmHandoff, UnknownRawCustody};
pub use projected::{lookup_projected_pcm, preserve_projected_pcm, preserve_projected_pcm_with_custody,
    ProjectedPcmBackup, ProjectedPcmEvidence, UnknownProjectedCustody};

const RECEIPT_WINDOW: Duration = Duration::from_millis(250);
const RECEIPT_LIMIT: usize = 32 * 1024;

#[derive(Clone, Copy)]
struct ArchiveStore {
    directory: &'static str,
    leaf: &'static str,
    table: &'static str,
    schema: [(&'static str, &'static str, &'static str); 4],
}

macro_rules! receipt_schema_sql {
    ($table:literal) => {[
    (
        "table",
        $table,
        concat!("CREATE TABLE ", $table, " (
    request_id TEXT COLLATE BINARY PRIMARY KEY NOT NULL REFERENCES capture_reservations_v2(request_id),
    receipt BLOB NOT NULL CHECK(typeof(receipt)='blob' AND length(receipt) BETWEEN 1 AND 32768),
    receipt_sha256 BLOB NOT NULL CHECK(typeof(receipt_sha256)='blob' AND length(receipt_sha256)=32),
    archive_sha256 BLOB CHECK(archive_sha256 IS NULL OR (typeof(archive_sha256)='blob' AND length(archive_sha256)=32))
)"),
    ),
    (
        "trigger",
        concat!($table, "_no_update"),
        concat!("CREATE TRIGGER ", $table, "_no_update BEFORE UPDATE ON ", $table, " WHEN OLD.request_id IS NOT NEW.request_id OR OLD.receipt IS NOT NEW.receipt OR OLD.receipt_sha256 IS NOT NEW.receipt_sha256 OR OLD.archive_sha256 IS NOT NULL OR NEW.archive_sha256 IS NULL BEGIN SELECT RAISE(ABORT, 'live PCM receipt is immutable'); END"),
    ),
    (
        "trigger",
        concat!($table, "_no_delete"),
        concat!("CREATE TRIGGER ", $table, "_no_delete BEFORE DELETE ON ", $table, " BEGIN SELECT RAISE(ABORT, 'live PCM receipt is immutable'); END"),
    ),
    (
        "trigger",
        concat!($table, "_no_replace"),
        concat!("CREATE TRIGGER ", $table, "_no_replace BEFORE INSERT ON ", $table, " WHEN EXISTS(SELECT 1 FROM ", $table, " WHERE request_id=NEW.request_id) BEGIN SELECT RAISE(ABORT, 'live PCM receipt is immutable'); END"),
    ),
    ]};
}

const LIVE_STORE: ArchiveStore = ArchiveStore {
    directory: "live-pcm-recovery",
    leaf: "SAMPLES.JCR",
    table: "capture_live_pcm_receipts_v1",
    schema: receipt_schema_sql!("capture_live_pcm_receipts_v1"),
};

const RAW_STORE: ArchiveStore = ArchiveStore {
    directory: "raw-pcm-recovery",
    leaf: "RAWINPUT.JCR",
    table: "capture_raw_pcm_receipts_v1",
    schema: receipt_schema_sql!("capture_raw_pcm_receipts_v1"),
};

// Diagnostic projected samples have a separate path and receipt. They can
// never be interpreted as the trusted live handoff for the same request.
const PROJECTED_STORE: ArchiveStore = ArchiveStore {
    directory: "projected-pcm-diagnostic",
    leaf: "PROJECT.JCR",
    table: "capture_projected_pcm_receipts_v1",
    schema: receipt_schema_sql!("capture_projected_pcm_receipts_v1"),
};

#[derive(Debug)]
pub enum PcmArchiveError {
    Cancelled,
    Evidence(String),
    Storage(String),
    DatabaseReadBlocked(String),
}

pub use PcmArchiveError as LivePcmError;

impl std::fmt::Display for PcmArchiveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("已取消录音样本核验"),
            Self::Evidence(message) | Self::Storage(message) => formatter.write_str(message),
            Self::DatabaseReadBlocked(message) => write!(formatter, "录音凭据暂时无法读取。{message}"),
        }
    }
}

impl std::error::Error for PcmArchiveError {}

impl From<RegistryV2Error> for PcmArchiveError {
    fn from(error: RegistryV2Error) -> Self {
        match error.code {
            "CANCELLED" => Self::Cancelled,
            DATABASE_READ_BUSY | DATABASE_READ_TIMEOUT => Self::DatabaseReadBlocked(error.message),
            _ => evidence(error),
        }
    }
}

fn evidence(error: impl std::fmt::Display) -> PcmArchiveError {
    PcmArchiveError::Evidence(error.to_string())
}

fn storage(error: impl std::fmt::Display) -> PcmArchiveError {
    PcmArchiveError::Storage(error.to_string())
}

fn receipt_read_error(error: rusqlite::Error) -> PcmArchiveError {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            PcmArchiveError::DatabaseReadBlocked(error.to_string())
        }
        _ => storage(error),
    }
}

type Result<T> = std::result::Result<T, PcmArchiveError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    request_id: String,
    stream_generation: u64,
    generation_reserved_at: String,
    reservation_sha256: [u8; 32],
    descriptor_sha256: [u8; 32],
    payload_sha256: [u8; 32],
    archive_path: PathBuf,
    directory: DirectoryIdentity,
    file: AnchoredFileIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReceiptEntry {
    receipt: Receipt,
    archive_sha256: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePcmEvidence {
    pub request_id: String,
    pub run_id: String,
    pub audio_data_id: String,
    pub stream_generation: u64,
    pub start_frame: u64,
    pub frames: u64,
    pub durable_frames: u64,
    pub sample_rate: u32,
    pub source_channels: Vec<usize>,
    pub payload_sha256: [u8; 32],
    pub archive_sha256: [u8; 32],
    pub sync_confirmed: bool,
    pub archive_path: PathBuf,
    pub file_id: [u8; 16],
}

pub struct LivePcmBackup {
    pub evidence: LivePcmEvidence,
    /// The complete JCR survived, but the authoritative receipt could not
    /// be confirmed. Retain its identity and the original ledger.
    pub receipt_error: Option<LivePcmError>,
    pub handoff: Option<LivePcmHandoff>,
}

/// Holds both exact Unknown snapshots and their sealed JCR/database handles.
/// It permits only later retirement *verification*, never independent ack,
/// replay, business completion, or release of the original capture owner.
#[must_use = "retain both diagnostic archives with the original capture owner"]
pub struct UnknownCaptureCustody {
    raw: UnknownRawCustody,
    projected: UnknownProjectedCustody,
}

/// A failed bind returns both original pins and snapshots to the caller.
#[must_use = "retain the diagnostic evidence when binding fails"]
pub struct UnknownCustodyBindError {
    pub message: String,
    pub raw: UnknownRawCustody,
    pub projected: UnknownProjectedCustody,
}

impl std::fmt::Debug for UnknownCustodyBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnknownCustodyBindError").field("message", &self.message).finish_non_exhaustive()
    }
}
impl std::fmt::Display for UnknownCustodyBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.message) }
}
impl std::error::Error for UnknownCustodyBindError {}

#[derive(Debug, PartialEq, Eq)]
struct PinnedDatabaseIdentity {
    guid_path: PathBuf,
    volume_serial: u64,
    file_id: [u8; 16],
}

fn pinned_database_identity(file: &File) -> io::Result<PinnedDatabaseIdentity> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW, FILE_ID_INFO,
        VOLUME_NAME_GUID,
    };
    let mut info = FILE_ID_INFO::default();
    // Both calls only inspect an already-held File handle.
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), FileIdInfo,
        (&mut info as *mut FILE_ID_INFO).cast(), std::mem::size_of::<FILE_ID_INFO>() as u32) };
    if ok == 0 || info.FileId.Identifier.iter().all(|&byte| byte == 0) {
        return Err(io::Error::other("cannot confirm database file identity"));
    }
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(32768).map_err(|_| io::Error::other("cannot allocate database path buffer"))?;
    buffer.resize(32768, 0_u16);
    let length = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(),
        buffer.len() as u32, VOLUME_NAME_GUID) } as usize;
    if length == 0 || length >= buffer.len() {
        return Err(io::Error::other("cannot confirm database volume GUID path"));
    }
    let guid_path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length]));
    if !crate::anchored_wav::is_canonical_volume_path(&guid_path) {
        return Err(io::Error::other("database path is not a canonical local volume GUID path"));
    }
    Ok(PinnedDatabaseIdentity { guid_path, volume_serial: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier })
}

impl UnknownCaptureCustody {
    pub fn new(raw: UnknownRawCustody, projected: UnknownProjectedCustody) -> std::result::Result<Self, UnknownCustodyBindError> {
        let reason = if raw.database != projected.database
            || raw.receipt.request_id != projected.receipt.request_id
            || raw.receipt.stream_generation != projected.receipt.stream_generation
            || raw.receipt.generation_reserved_at != projected.receipt.generation_reserved_at
            || raw.receipt.reservation_sha256 != projected.receipt.reservation_sha256
            || raw.batch.generation() != projected.snapshot.generation()
            || raw.batch.reservation_fingerprint() != projected.snapshot.reservation_fingerprint()
            || !raw.batch.same_original_batch(projected.snapshot.raw_batch())
            || raw.receipt.file == projected.receipt.file {
            Some("diagnostic archives do not bind the same original input and reservation".to_string())
        } else {
            match (pinned_database_identity(&raw.database_pin), pinned_database_identity(&projected.database_pin)) {
                (Ok(left), Ok(right)) if left == right => None,
                _ => Some("diagnostic archives do not hold the same verifiable database file".to_string()),
            }
        };
        if let Some(message) = reason {
            return Err(UnknownCustodyBindError { message, raw, projected });
        }
        Ok(Self { raw, projected })
    }

    pub fn snapshot(&self) -> &crate::capture_worker::DiagnosticProjectedRecovery { &self.projected.snapshot }
    pub fn raw_batch(&self) -> &crate::capture_worker::RawRecoveryBatch { &self.raw.batch }

    /// Check both sealed receipts against the same reservation/generation in
    /// one short SQLite read transaction while both original JCRs stay pinned.
    pub fn verify_receipts_current(&self) -> std::result::Result<(), ManifestError> {
        let left = pinned_database_identity(&self.raw.database_pin)
            .map_err(|error| ManifestError::Conflict(error.to_string()))?;
        let right = pinned_database_identity(&self.projected.database_pin)
            .map_err(|error| ManifestError::Conflict(error.to_string()))?;
        if left != right {
            return Err(ManifestError::Conflict("诊断保全数据库身份已变化".into()));
        }
        let raw = ReceiptVerification { store: RAW_STORE, database: &self.raw.database,
            receipt: &self.raw.receipt, archive_sha256: self.raw.archive.digest(),
            generation: self.raw.batch.generation() };
        let projected = ReceiptVerification { store: PROJECTED_STORE, database: &self.projected.database,
            receipt: &self.projected.receipt, archive_sha256: self.projected.archive.digest(),
            generation: self.projected.snapshot.generation() };
        raw.verify_current(Some(projected))
    }
}

/// An exact source snapshot and its exclusively held, sealed archive. The
/// runtime must still prove native retirement and the original WAV prefix.
pub struct LivePcmHandoff {
    database: PathBuf,
    generation: GenerationReservation,
    receipt: Receipt,
    evidence: LivePcmEvidence,
    recovery: Arc<LiveRecovery>,
    _archive: PersistedRecovery,
    _database_pin: File,
}

impl LivePcmHandoff {
    pub(crate) fn generation(&self) -> &GenerationReservation {
        &self.generation
    }

    pub(crate) fn reservation_fingerprint(&self) -> [u8; 32] {
        self.receipt.reservation_sha256
    }

    pub(crate) fn snapshot(&self) -> &Arc<LiveRecovery> {
        &self.recovery
    }

    pub fn end_frame(&self) -> u64 {
        self.evidence.start_frame + self.evidence.frames
    }

    pub(crate) fn verify_overlap(
        &self,
        raw: Option<&RawPcmHandoff>,
        read_prefix: impl FnOnce(u64, u64, &mut dyn Write) -> std::result::Result<u64, ManifestError>,
    ) -> std::result::Result<u64, ManifestError> {
        let live = ReceiptVerification {
            store: LIVE_STORE,
            database: &self.database,
            receipt: &self.receipt,
            archive_sha256: self.evidence.archive_sha256,
            generation: &self.generation,
        };
        let raw = raw.map(RawPcmHandoff::receipt_verification);
        let verify_receipt = || live.verify_current(raw);
        verify_receipt()?;
        let start = self.evidence.start_frame;
        let end = self.end_frame();
        let expected = self
            .recovery
            .blocks
            .iter()
            .flat_map(|block| block.samples().iter())
            .flat_map(|sample| sample.to_bits().to_le_bytes());
        let mut overlap = VerifiedOverlap {
            expected,
            bytes_compared: 0,
        };
        let durable = read_prefix(start, end, &mut overlap)?;
        let align = (self.evidence.source_channels.len() as u64) * 4;
        if durable
            .checked_sub(start)
            .and_then(|frames| frames.checked_mul(align))
            != Some(overlap.bytes_compared)
            || durable > end
        {
            return Err(ManifestError::Conflict(
                "已同步 WAV 与 PCM 保全片段的交叠范围不匹配".into(),
            ));
        }
        verify_receipt()?;
        Ok(durable)
    }
}

#[derive(Clone, Copy)]
struct ReceiptVerification<'a> {
    store: ArchiveStore,
    database: &'a Path,
    receipt: &'a Receipt,
    archive_sha256: [u8; 32],
    generation: &'a GenerationReservation,
}

impl ReceiptVerification<'_> {
    fn verify_current(self, companion: Option<Self>) -> std::result::Result<(), ManifestError> {
        if companion.is_some_and(|other| {
            other.database != self.database || other.generation != self.generation
        }) {
            return Err(ManifestError::Conflict("PCM 保全凭据所用的数据库或流代数不一致".into()));
        }
        // Read the two receipts and their original reservation in one short
        // SQLite snapshot, independently of the WAV read between checks.
        let found = CaptureRegistryV2::lookup_read_only_with_cancellation(
            self.database, &self.receipt.request_id, || false,
            |tx, reservation| {
                let generation = read_generation(tx, &reservation.request_id)?;
                self.verify_entry(tx, &reservation, &generation)?;
                if let Some(other) = companion {
                    other.verify_entry(tx, &reservation, &generation)?;
                }
                Ok(())
            },
        ).map_err(|error: PcmArchiveError| match error {
            PcmArchiveError::DatabaseReadBlocked(detail) => ManifestError::DatabaseReadBlocked(detail),
            error => ManifestError::Conflict(error.to_string()),
        })?;
        found.ok_or_else(|| ManifestError::Conflict("原 PCM 保全预留无法确认".into()))
    }

    fn verify_entry(
        self,
        tx: &Transaction<'_>,
        reservation: &ReservationV2,
        generation: &GenerationReservation,
    ) -> Result<()> {
        validate_binding(self.receipt, reservation, generation)?;
        let entry = lookup_entry(self.store, tx, &self.receipt.request_id)?;
        if self.generation != generation || !entry.is_some_and(|entry| {
            &entry.receipt == self.receipt && entry.archive_sha256 == Some(self.archive_sha256)
        }) {
            return Err(evidence("原 PCM 保全凭据无法确认"));
        }
        Ok(())
    }
}

struct VerifiedOverlap<I> {
    expected: I,
    bytes_compared: u64,
}

impl<I: Iterator<Item = u8>> Write for VerifiedOverlap<I> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &byte in bytes {
            if self.expected.next() != Some(byte) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "已同步 WAV 与 PCM 保全片段的交叠样本不匹配",
                ));
            }
        }
        self.bytes_compared += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn archive_key(request_id: &str, reservation_sha256: &[u8; 32]) -> String {
    let mut hash = Sha256::new();
    hash.update(reservation_sha256);
    hash.update(request_id.as_bytes());
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn create_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(storage(error)),
    }
}

fn database_directory(path: &Path) -> Result<&Path> {
    path.parent().ok_or_else(|| evidence("缺少录音数据库目录"))
}

fn pin_database(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(storage)?;
    let metadata = file.metadata().map_err(storage)?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(evidence("录音数据库不是普通文件"));
    }
    Ok(file)
}

fn prepare_archive_directory(
    store: ArchiveStore,
    database: &Path,
    request_id: &str,
    digest: &[u8; 32],
) -> Result<AnchoredDirectory> {
    let parent = database_directory(database)?;
    let database_directory = AnchoredDirectory::open(parent).map_err(storage)?;
    let root = parent.join(store.directory);
    create_directory(&root)?;
    let root_anchor = AnchoredDirectory::open(&root).map_err(storage)?;
    if root_anchor.resolved_guid_directory()
        != database_directory
            .resolved_guid_directory()
            .join(store.directory)
    {
        return Err(evidence("PCM 保全根目录与原路径不匹配"));
    }
    let key = archive_key(request_id, digest);
    let directory = root.join(&key);
    create_directory(&directory)?;
    let anchor = AnchoredDirectory::open(&directory).map_err(storage)?;
    if anchor.resolved_guid_directory() != root_anchor.resolved_guid_directory().join(key) {
        return Err(evidence("PCM 保全目录与原路径不匹配"));
    }
    Ok(anchor)
}

fn receipt_schema(store: ArchiveStore, tx: &Transaction<'_>, install: bool) -> Result<bool> {
    let mut present = 0;
    for (kind, name, sql) in store.schema {
        let object: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT type, sql FROM main.sqlite_master WHERE name = ?1 COLLATE NOCASE",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(receipt_read_error)?;
        match object {
            Some((actual_kind, Some(actual_sql))) if actual_kind == kind && actual_sql == sql => {
                present += 1;
            }
            None => {}
            Some(_) => return Err(evidence("PCM 保全凭据结构已变化")),
        }
    }
    let foreign_trigger: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE
         AND name NOT IN (?2,?3,?4))",
        params![store.table, store.schema[1].1, store.schema[2].1, store.schema[3].1],
        |row| row.get(0),
    ).map_err(receipt_read_error)?;
    if foreign_trigger {
        return Err(evidence("PCM 保全凭据存在未识别的触发器"));
    }
    match present {
        0 if install => {
            for (_, _, sql) in store.schema {
                tx.execute_batch(sql).map_err(storage)?;
            }
            Ok(true)
        }
        0 => Ok(false),
        count if count == store.schema.len() => Ok(true),
        _ => Err(evidence("PCM 保全凭据结构不完整")),
    }
}

fn read_receipt(
    store: ArchiveStore,
    tx: &Transaction<'_>,
    request_id: &str,
) -> Result<Option<ReceiptEntry>> {
    type ReceiptColumns = (Option<Vec<u8>>, Option<Vec<u8>>, bool, Option<Vec<u8>>);
    let row: Option<ReceiptColumns> = tx
        .query_row(
            &format!("SELECT CASE WHEN typeof(receipt)='blob' AND length(receipt) BETWEEN 1 AND ?2 THEN receipt END,
                    CASE WHEN typeof(receipt_sha256)='blob' AND length(receipt_sha256)=32 THEN receipt_sha256 END,
                    archive_sha256 IS NOT NULL,
                    CASE WHEN typeof(archive_sha256)='blob' AND length(archive_sha256)=32 THEN archive_sha256 END
             FROM main.{} WHERE request_id=?1 COLLATE BINARY", store.table),
            params![request_id, RECEIPT_LIMIT as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(receipt_read_error)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let (Some(bytes), Some(checksum), sealed, archive_sha256) = row else {
        return Err(evidence("PCM 保全凭据格式无效"));
    };
    if hash(&bytes).as_slice() != checksum.as_slice() || sealed != archive_sha256.is_some() {
        return Err(evidence("PCM 保全凭据摘要不匹配"));
    }
    let receipt: Receipt = serde_json::from_slice(&bytes).map_err(evidence)?;
    if receipt.request_id != request_id {
        return Err(evidence("PCM 保全凭据的录音请求不匹配"));
    }
    let archive_sha256 = archive_sha256
        .map(|digest| {
            <[u8; 32]>::try_from(digest).map_err(|_| evidence("PCM 保全文件摘要格式无效"))
        })
        .transpose()?;
    Ok(Some(ReceiptEntry {
        receipt,
        archive_sha256,
    }))
}

fn read_generation(tx: &Transaction<'_>, request_id: &str) -> Result<GenerationReservation> {
    StreamGenerationRegistry::lookup_in_snapshot(tx, request_id)
        .map_err(evidence)?
        .ok_or_else(|| evidence("找不到保全样本所属的流代数"))
}

fn validate_binding(
    receipt: &Receipt,
    reservation: &ReservationV2,
    generation: &GenerationReservation,
) -> Result<()> {
    if receipt.request_id != reservation.request_id
        || receipt.request_id != generation.request_id
        || receipt.stream_generation != generation.generation.get()
        || receipt.generation_reserved_at != generation.reserved_at
        || receipt.reservation_sha256 != reservation.fingerprint()?
    {
        return Err(evidence("PCM 保全凭据与原录音预留或流代数不匹配"));
    }
    Ok(())
}

fn commit_receipt(
    store: ArchiveStore,
    database: &Path,
    receipt: &Receipt,
    archive_sha256: Option<[u8; 32]>,
) -> Result<()> {
    let _pin = pin_database(database)?;
    let mut connection = CaptureRegistryV2::open_existing_writer(database, RECEIPT_WINDOW)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    let reservation = CaptureRegistryV2::lookup_in_snapshot(&tx, &receipt.request_id)?
        .ok_or_else(|| evidence("找不到保全样本所属的录音预留"))?;
    let generation = read_generation(&tx, &receipt.request_id)?;
    validate_binding(receipt, &reservation, &generation)?;
    receipt_schema(store, &tx, true)?;
    let before = tx.total_changes();
    let changes = match read_receipt(store, &tx, &receipt.request_id)? {
        Some(existing) if &existing.receipt != receipt => {
            return Err(evidence("原录音已有不同的 PCM 保全凭据"));
        }
        Some(existing) if existing.archive_sha256.is_some() || archive_sha256.is_none() => {
            if archive_sha256.is_some() && existing.archive_sha256 != archive_sha256 {
                return Err(evidence("原录音已有不同的 PCM 同步摘要"));
            }
            return tx.commit().map_err(storage);
        }
        Some(_) => tx.execute(
            &format!("UPDATE main.{} SET archive_sha256=?2 WHERE request_id=?1 AND archive_sha256 IS NULL", store.table),
            params![receipt.request_id, archive_sha256.as_ref().map(|digest| &digest[..])],
        ).map_err(storage)?,
        None => {
            let bytes = serde_json::to_vec(receipt).map_err(evidence)?;
            tx.execute(
                &format!("INSERT INTO main.{}(request_id,receipt,receipt_sha256,archive_sha256) VALUES (?1,?2,?3,?4)", store.table),
                params![receipt.request_id, &bytes, &hash(&bytes)[..], archive_sha256.as_ref().map(|digest| &digest[..])],
            ).map_err(storage)?
        }
    };
    if changes != 1
        || tx.total_changes().checked_sub(before) != Some(1)
        || read_receipt(store, &tx, &receipt.request_id)?
            != Some(ReceiptEntry {
                receipt: receipt.clone(),
                archive_sha256,
            })
    {
        return Err(evidence("PCM 保全凭据写入结果未确认"));
    }
    tx.commit().map_err(storage)
}

struct PreparedPcmArchive {
    file: AnchoredRecovery,
    receipt: Receipt,
    database_pin: Option<File>,
}

fn create_planned_archive(
    store: ArchiveStore,
    database: &Path,
    generation: &GenerationReservation,
    reservation_sha256: [u8; 32],
    descriptor_sha256: [u8; 32],
    payload_sha256: [u8; 32],
) -> Result<PreparedPcmArchive> {
    let directory =
        prepare_archive_directory(store, database, &generation.request_id, &reservation_sha256)?;
    let database_pin = pin_database(database).ok();
    let directory_identity = directory.identity().clone();
    let file = directory
        .create_recovery(store.leaf, &directory_identity)
        .map_err(storage)?;
    let receipt = Receipt {
        request_id: generation.request_id.clone(),
        stream_generation: generation.generation.get(),
        generation_reserved_at: generation.reserved_at.clone(),
        reservation_sha256,
        descriptor_sha256,
        payload_sha256,
        archive_path: file.resolved_guid_path().to_owned(),
        directory: directory_identity,
        file: file.file_identity().clone(),
    };
    // A temporarily unavailable database does not prevent independent PCM
    // preservation. A successful plan permits recovery before the seal.
    let _prepared = commit_receipt(store, database, &receipt, None);
    Ok(PreparedPcmArchive {
        file,
        receipt,
        database_pin,
    })
}

fn seal_archive(
    store: ArchiveStore,
    database: &Path,
    receipt: &Receipt,
    digest: [u8; 32],
) -> Result<()> {
    let mut sealed = commit_receipt(store, database, receipt, Some(digest));
    for delay in [100, 250, 500] {
        if !matches!(sealed, Err(PcmArchiveError::Storage(_) | PcmArchiveError::DatabaseReadBlocked(_))) {
            break;
        }
        // Reconcile a possible lost COMMIT reply without rewriting samples.
        std::thread::sleep(Duration::from_millis(delay));
        sealed = commit_receipt(store, database, receipt, Some(digest));
    }
    sealed
}

fn verify_archive_digests(
    receipt: &Receipt,
    descriptor: &impl Serialize,
    payload_sha256: [u8; 32],
    archive_sha256: [u8; 32],
    synchronized: Option<[u8; 32]>,
) -> Result<()> {
    if payload_sha256 != receipt.payload_sha256
        || hash(&serde_json::to_vec(descriptor).map_err(evidence)?) != receipt.descriptor_sha256
        || synchronized.is_some_and(|expected| expected != archive_sha256)
    {
        return Err(evidence("PCM 保全文件的内容与原始凭据不匹配"));
    }
    Ok(())
}

fn descriptor(
    manifest: &CaptureManifest,
    generation: &GenerationReservation,
    recovery: &LiveRecovery,
) -> Result<RecoveryDescriptor> {
    let metadata = &recovery.metadata;
    let first = recovery
        .blocks
        .first()
        .ok_or_else(|| evidence("保全样本为空"))?;
    let end = recovery
        .blocks
        .last()
        .ok_or_else(|| evidence("保全样本为空"))?
        .end;
    let frames = end
        .checked_sub(first.start)
        .filter(|&frames| frames != 0)
        .ok_or_else(|| evidence("保全样本帧区间无效"))?;
    if metadata.stream_generation != Some(generation.generation.get())
        || metadata.run_id.as_deref() != Some(manifest.run_id.as_str())
        || metadata.audio_data_id.as_deref() != Some(manifest.audio_data_id.as_str())
        || metadata.planned_wav_path.as_ref() != Some(&manifest.wav_path)
        || metadata.sample_rate != manifest.sample_rate
        || metadata.channels.iter().copied().ne(manifest
            .source_channels
            .iter()
            .copied()
            .map(usize::from))
        || metadata.target_frames != Some(manifest.expected_frames)
        || end > manifest.expected_frames
        || first.start > metadata.durable_frames
        || end <= metadata.durable_frames
    {
        return Err(evidence("待保全 PCM 与原录音预留或帧区间不匹配"));
    }
    Ok(RecoveryDescriptor {
        version: 1,
        kind: RecoveryKind::Live,
        stream_generation: metadata.stream_generation,
        sample_rate: metadata.sample_rate,
        source_channels: metadata.channels.clone(),
        start_frame: first.start,
        frames,
        raw_observation: None,
        owners: vec![SavedOwner {
            capture_id: recovery.capture_id,
            run_id: metadata.run_id.clone(),
            audio_data_id: metadata.audio_data_id.clone(),
            planned_wav_path: metadata.planned_wav_path.clone(),
            actual_wav_path: metadata.actual_wav_path.clone(),
            channels: metadata.channels.clone(),
            bounds: metadata.bounds,
            requested_seconds_bits: metadata.requested_monotonic_seconds.map(f64::to_bits),
            warmup_frames: metadata.warmup_frames,
            target_frames: metadata.target_frames,
            durable_frames: metadata.durable_frames,
            original_manifest: metadata.manifest_snapshot.clone(),
        }],
    })
}

fn verified_evidence(
    receipt: &Receipt,
    manifest: &CaptureManifest,
    descriptor: &RecoveryDescriptor,
    payload_sha256: [u8; 32],
    archive_sha256: [u8; 32],
    synchronized: Option<[u8; 32]>,
) -> Result<LivePcmEvidence> {
    let owner = match descriptor.owners.as_slice() {
        [owner] => owner,
        _ => return Err(evidence("PCM 保全样本的录音归属无效")),
    };
    if descriptor.kind != RecoveryKind::Live
        || descriptor.stream_generation != Some(receipt.stream_generation)
        || descriptor.sample_rate != manifest.sample_rate
        || descriptor.source_channels.iter().copied().ne(manifest
            .source_channels
            .iter()
            .copied()
            .map(usize::from))
        || descriptor
            .start_frame
            .checked_add(descriptor.frames)
            .is_none_or(|end| end > manifest.expected_frames || end <= owner.durable_frames)
        || descriptor.start_frame > owner.durable_frames
        || owner
            .original_manifest
            .as_ref()
            .map(serde_json::to_vec)
            .transpose()
            .map_err(evidence)?
            != Some(serde_json::to_vec(manifest).map_err(evidence)?)
    {
        return Err(evidence("PCM 保全文件的原始帧区间、内容或身份与凭据不匹配"));
    }
    verify_archive_digests(
        receipt,
        descriptor,
        payload_sha256,
        archive_sha256,
        synchronized,
    )?;
    Ok(LivePcmEvidence {
        request_id: receipt.request_id.clone(),
        run_id: manifest.run_id.clone(),
        audio_data_id: manifest.audio_data_id.clone(),
        stream_generation: receipt.stream_generation,
        start_frame: descriptor.start_frame,
        frames: descriptor.frames,
        durable_frames: owner.durable_frames,
        sample_rate: descriptor.sample_rate,
        source_channels: descriptor.source_channels.clone(),
        payload_sha256,
        archive_sha256,
        sync_confirmed: synchronized.is_some(),
        archive_path: receipt.archive_path.clone(),
        file_id: *receipt.file.file_id(),
    })
}

/// Preserve the original writer's stable snapshot on a background thread.
/// Index the retained file handle and original PCM digest before writing the
/// container, so a completed file survives a crash before the result is
/// published. A SQLite error does not prevent writing the independent backup.
pub fn preserve_live_pcm(
    database: &Path,
    generation: &GenerationReservation,
    reservation_sha256: [u8; 32],
    recovery: LiveRecovery,
) -> Result<LivePcmBackup> {
    // The capture owner froze the reservation fingerprint and directory
    // before starting the stream. Temporary database unavailability must
    // not block creation of an independent copy of those samples.
    let manifest = recovery
        .metadata
        .manifest_snapshot
        .as_ref()
        .ok_or_else(|| evidence("PCM 缺少原录音清单"))?;
    let descriptor = descriptor(manifest, generation, &recovery)?;
    let PreparedPcmArchive {
        file,
        receipt,
        database_pin,
    } = create_planned_archive(
        LIVE_STORE,
        database,
        generation,
        reservation_sha256,
        hash(&serde_json::to_vec(&descriptor).map_err(evidence)?),
        sample_digest_fragments(recovery.blocks.iter().map(|block| block.samples())),
    )?;
    let archive = persist_recovery_spans(
        file,
        descriptor,
        recovery
            .blocks
            .iter()
            .map(|block| (block.start, block.samples())),
    )
    .map_err(storage)?;
    let mut verified = verified_evidence(
        &receipt,
        manifest,
        archive.descriptor(),
        archive.payload_digest(),
        archive.digest(),
        None,
    )?;
    let receipt_error = seal_archive(LIVE_STORE, database, &receipt, archive.digest()).err();
    verified.sync_confirmed = receipt_error.is_none();
    let handoff = if receipt_error.is_none() {
        database_pin.map(|database_pin| LivePcmHandoff {
            database: database.to_owned(),
            generation: generation.clone(),
            receipt,
            evidence: verified.clone(),
            recovery: Arc::new(recovery),
            _archive: archive,
            _database_pin: database_pin,
        })
    } else {
        None
    };
    Ok(LivePcmBackup {
        evidence: verified,
        receipt_error,
        handoff,
    })
}

/// Verify an existing backup with the authoritative request and generation.
/// SQLite snapshots end before opening or reading the archive.
pub fn lookup_live_pcm(
    database: &Path,
    request_id: &str,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Option<LivePcmEvidence>> {
    let Some(mut archive) = open_pcm_archive(LIVE_STORE, database, request_id, cancelled.clone())?
    else {
        return Ok(None);
    };
    let inspected = inspect_recovery_with_cancellation(&mut archive.file, cancelled.clone())
        .map_err(|error| archive_read_error(error, &cancelled))?;
    let (entry, _) = archive.entry();
    let verified = verified_evidence(
        &entry.receipt,
        &archive.snapshot.reservation.manifest,
        &inspected.descriptor,
        inspected.payload_digest,
        inspected.digest,
        entry.archive_sha256,
    )?;
    archive.revalidate(LIVE_STORE, database, request_id, cancelled)?;
    Ok(Some(verified))
}

struct OpenedPcmArchive {
    snapshot: LookupSnapshot,
    file: AnchoredReadRecovery,
    _database_pin: File,
}

impl OpenedPcmArchive {
    fn entry(&self) -> &(ReceiptEntry, GenerationReservation) {
        self.snapshot
            .entry
            .as_ref()
            .expect("opened PCM archive has an indexed receipt")
    }

    fn revalidate(
        &self,
        store: ArchiveStore,
        database: &Path,
        request_id: &str,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<()> {
        // Recheck the database while the file is still pinned. The initial
        // SQLite snapshot ended before file traversal or payload hashing.
        if lookup_snapshot(store, database, request_id, cancelled.clone())?.as_ref()
            != Some(&self.snapshot)
        {
            return Err(evidence("录音预留或 PCM 保全凭据在核验期间变化"));
        }
        if cancelled() {
            return Err(PcmArchiveError::Cancelled);
        }
        Ok(())
    }
}

fn archive_read_error(error: io::Error, cancelled: &impl Fn() -> bool) -> PcmArchiveError {
    if error.kind() == io::ErrorKind::Interrupted || cancelled() {
        PcmArchiveError::Cancelled
    } else {
        storage(error)
    }
}

fn open_pcm_archive(
    store: ArchiveStore,
    database: &Path,
    request_id: &str,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Option<OpenedPcmArchive>> {
    if cancelled() {
        return Err(LivePcmError::Cancelled);
    }
    let parent = AnchoredDirectory::open(database_directory(database)?).map_err(storage)?;
    let database_pin = pin_database(database)?;
    let found = lookup_snapshot(store, database, request_id, cancelled.clone())?;
    if cancelled() {
        return Err(LivePcmError::Cancelled);
    }
    let Some(snapshot) = found else {
        return Ok(None);
    };
    let expected = parent
        .resolved_guid_directory()
        .join(store.directory)
        .join(archive_key(
            request_id,
            &snapshot.reservation.fingerprint()?,
        ))
        .join(store.leaf);
    let Some((entry, _generation)) = &snapshot.entry else {
        return match fs::symlink_metadata(&expected) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage(error)),
            Ok(_) => Err(evidence(format!(
                "发现 PCM 保全文件，原始凭据待核对。{}",
                expected.display()
            ))),
        };
    };
    let receipt = &entry.receipt;
    if receipt.archive_path != expected {
        return Err(evidence("PCM 保全路径与当前数据库目录不匹配"));
    }
    let file = AnchoredDirectory::open_existing_recovery(
        &receipt.archive_path,
        &receipt.directory,
        &receipt.file,
    )
    .map_err(storage)?;
    Ok(Some(OpenedPcmArchive {
        snapshot,
        file,
        _database_pin: database_pin,
    }))
}

#[derive(PartialEq)]
struct LookupSnapshot {
    reservation: ReservationV2,
    entry: Option<(ReceiptEntry, GenerationReservation)>,
}

fn lookup_entry(store: ArchiveStore, tx: &Transaction<'_>, request_id: &str) -> Result<Option<ReceiptEntry>> {
    if receipt_schema(store, tx, false)? {
        read_receipt(store, tx, request_id)
    } else {
        Ok(None)
    }
}

fn lookup_snapshot(
    store: ArchiveStore,
    database: &Path,
    request_id: &str,
    cancelled: impl Fn() -> bool + Send + 'static,
) -> Result<Option<LookupSnapshot>> {
    CaptureRegistryV2::lookup_read_only_with_cancellation(
        database,
        request_id,
        cancelled,
        |tx, reservation| {
            let entry = match lookup_entry(store, tx, request_id)? {
                Some(entry) => {
                    let generation = read_generation(tx, request_id)?;
                    validate_binding(&entry.receipt, &reservation, &generation)?;
                    Some((entry, generation))
                }
                None => None,
            };
            Ok(LookupSnapshot { reservation, entry })
        },
    )
}

#[cfg(test)]
mod tests;
