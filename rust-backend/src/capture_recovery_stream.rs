//! Bounded, read-only, non-snapshot enumeration of capture journals.
//!
//! Do not run this scanner during time-critical capture. Each page limits
//! directory entries examined, results returned and bytes actually read. A
//! partially read journal is retained for the next page, so a large file cannot
//! starve the iterator. The iterator and cursor are process-local: after a
//! restart, scan again from the beginning.
//!
//! Directory iteration is not a filesystem snapshot: concurrent additions or
//! removals can be missed or repeated even when metadata appears unchanged.
//! Every page is explicitly non-snapshot and is for human inspection only;
//! it never authorizes deletion, metadata commit, or a new capture. Fully
//! reopen and validate selected journals separately under the required locks.

use std::fs::{self, File, ReadDir};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Deserialize;
use serde_json::value::RawValue;
use sha1::{Digest, Sha1};

use crate::candidate_manifest::StoredCandidateCoverage;
use crate::capture_manifest::{
    ManifestPhase, CANDIDATE_MANIFEST_VERSION, MANIFEST_VERSION, MAX_MANIFEST_BYTES,
};
use crate::wav_store::DurablePayloadDigest;

const MAX_PAGE_EXAMINED: usize = 512;
const MAX_PAGE_RESULTS: usize = 128;
const MAX_PAGE_READ_BYTES: usize = 1024 * 1024;
const READ_BUFFER_BYTES: usize = 16 * 1024;
const MAX_PATH_BYTES: usize = 32768;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryScanError {
    pub message: String,
}
impl std::fmt::Display for RecoveryScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for RecoveryScanError {}
fn scan_error(message: impl Into<String>) -> RecoveryScanError {
    RecoveryScanError {
        message: message.into(),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RecoveryPageLimits {
    pub max_examined: usize,
    pub max_results: usize,
    pub max_read_bytes: usize,
}
impl Default for RecoveryPageLimits {
    fn default() -> Self {
        Self {
            max_examined: 128,
            max_results: 32,
            max_read_bytes: 256 * 1024,
        }
    }
}
impl RecoveryPageLimits {
    fn validate(self) -> Result<Self, RecoveryScanError> {
        if self.max_examined == 0
            || self.max_examined > MAX_PAGE_EXAMINED
            || self.max_results == 0
            || self.max_results > MAX_PAGE_RESULTS
            || self.max_read_bytes == 0
            || self.max_read_bytes > MAX_PAGE_READ_BYTES
        {
            return Err(scan_error("invalid recovery page limits"));
        }
        Ok(self)
    }
}

/// A checksum-verified projection only. It does not establish the full manifest
/// schema, WAV integrity, timing approval or any business completion.
#[derive(Debug, Clone)]
pub struct RecoverySummary {
    /// v2 represents a candidate envelope, not a selected business window.
    pub version: u32,
    pub candidate_coverage: Option<StoredCandidateCoverage>,
    pub run_id: String,
    pub audio_data_id: String,
    pub wav_path: PathBuf,
    pub sample_rate: u32,
    pub phase: ManifestPhase,
    pub expected_frames: u64,
    pub received_frames: u64,
    pub written_frames: u64,
    pub durable_frames: u64,
    pub header_durable: bool,
    /// A writer-produced digest, if the journal contains one. The scanner has
    /// not opened the WAV or compared the digest; candidates need separate review.
    pub payload_digest: Option<DurablePayloadDigest>,
    pub audio_complete: bool,
}

#[derive(Debug)]
pub enum RecoveryScanItem {
    Candidate {
        path: PathBuf,
        staging: bool,
        summary: RecoverySummary,
    },
    Error {
        path: Option<PathBuf>,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryScanProgress {
    More,
    ExhaustedNonSnapshot,
}

#[derive(Debug)]
pub struct RecoveryPage {
    pub items: Vec<RecoveryScanItem>,
    pub examined: usize,
    pub bytes_read: usize,
    pub progress: RecoveryScanProgress,
    /// Always true, even if no modification was observed.
    pub non_snapshot: bool,
    /// Advisory only: false never proves that the directory was unchanged.
    pub directory_change_observed: bool,
    /// A candidate is being read across pages; its result has not been lost.
    pub pending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    id: platform::Identity,
    len: u64,
    modified: SystemTime,
}

fn stamp(file: &File) -> Result<FileStamp, RecoveryScanError> {
    let metadata = file
        .metadata()
        .map_err(|e| scan_error(format!("cannot inspect file: {e}")))?;
    Ok(FileStamp {
        id: platform::identity(file)?,
        len: metadata.len(),
        modified: metadata
            .modified()
            .map_err(|e| scan_error(format!("cannot inspect modification time: {e}")))?,
    })
}

struct Pending {
    path: PathBuf,
    staging: bool,
    file: File,
    initial: FileStamp,
    bytes: Vec<u8>,
}

pub struct RecoveryScanner {
    directory: PathBuf,
    directory_initial: FileStamp,
    directory_change_observed: bool,
    entries: ReadDir,
    pending: Option<Pending>,
    exhausted: bool,
    interrupted: bool,
    max_file_bytes: usize,
}

impl RecoveryScanner {
    pub fn open(directory: &Path) -> Result<Self, RecoveryScanError> {
        Self::open_with_file_limit(directory, MAX_MANIFEST_BYTES)
    }

    fn open_with_file_limit(
        directory: &Path,
        max_file_bytes: usize,
    ) -> Result<Self, RecoveryScanError> {
        if !directory.is_absolute() || max_file_bytes == 0 || max_file_bytes > MAX_MANIFEST_BYTES {
            return Err(scan_error("recovery directory or file limit is invalid"));
        }
        let directory_file = platform::open_directory(directory)?;
        let directory_initial = stamp(&directory_file)?;
        let entries = fs::read_dir(directory)
            .map_err(|e| scan_error(format!("cannot open recovery directory: {e}")))?;
        // Detect common replacement between opening the identity and iterator.
        let now = stamp(&platform::open_directory(directory)?)?;
        if now.id != directory_initial.id {
            return Err(scan_error("recovery directory changed while opening"));
        }
        Ok(Self {
            directory: directory.to_owned(),
            directory_initial,
            directory_change_observed: now != directory_initial,
            entries,
            pending: None,
            exhausted: false,
            interrupted: false,
            max_file_bytes,
        })
    }

    fn observe_directory(&mut self) -> Result<(), RecoveryScanError> {
        let current = match platform::open_directory(&self.directory).and_then(|file| stamp(&file))
        {
            Ok(current) => current,
            Err(error) => {
                self.interrupted = true;
                return Err(error);
            }
        };
        if current.id != self.directory_initial.id {
            self.interrupted = true;
            return Err(scan_error(
                "recovery directory identity changed; scan is incomplete",
            ));
        }
        if current != self.directory_initial {
            self.directory_change_observed = true;
        }
        Ok(())
    }

    pub fn next_page(
        &mut self,
        limits: RecoveryPageLimits,
    ) -> Result<RecoveryPage, RecoveryScanError> {
        let limits = limits.validate()?;
        if self.interrupted {
            return Err(scan_error(
                "recovery scan was interrupted; reopen and rescan",
            ));
        }
        self.observe_directory()?;
        let mut page = RecoveryPage {
            items: Vec::new(),
            examined: 0,
            bytes_read: 0,
            progress: RecoveryScanProgress::More,
            non_snapshot: true,
            directory_change_observed: self.directory_change_observed,
            pending: self.pending.is_some(),
        };
        while page.items.len() < limits.max_results {
            if self.pending.is_some() {
                if page.bytes_read >= limits.max_read_bytes {
                    break;
                }
                let mut pending = self.pending.take().expect("pending journal exists");
                let remaining = limits.max_read_bytes - page.bytes_read;
                let file_remaining = self
                    .max_file_bytes
                    .saturating_add(1)
                    .saturating_sub(pending.bytes.len());
                let requested = remaining.min(file_remaining).min(READ_BUFFER_BYTES);
                if requested == 0 {
                    page.items.push(RecoveryScanItem::Error {
                        path: Some(pending.path),
                        message: "journal exceeds size limit".into(),
                    });
                    continue;
                }
                let mut buffer = [0u8; READ_BUFFER_BYTES];
                match pending.file.read(&mut buffer[..requested]) {
                    Ok(0) => {
                        page.items.push(finish_pending(pending));
                    }
                    Ok(count) => {
                        page.bytes_read += count;
                        if pending.bytes.len().saturating_add(count) > self.max_file_bytes {
                            page.items.push(RecoveryScanItem::Error {
                                path: Some(pending.path),
                                message: "journal exceeds size limit".into(),
                            });
                            continue;
                        }
                        let required = pending.bytes.len() + count;
                        if required > pending.bytes.capacity() {
                            let growth = pending
                                .bytes
                                .capacity()
                                .saturating_mul(2)
                                .max(256)
                                .max(required)
                                .min(self.max_file_bytes);
                            if pending
                                .bytes
                                .try_reserve_exact(growth - pending.bytes.len())
                                .is_err()
                            {
                                page.items.push(RecoveryScanItem::Error {
                                    path: Some(pending.path),
                                    message: "cannot allocate bounded journal buffer".into(),
                                });
                                continue;
                            }
                        }
                        pending.bytes.extend_from_slice(&buffer[..count]);
                        self.pending = Some(pending);
                    }
                    Err(error) => page.items.push(RecoveryScanItem::Error {
                        path: Some(pending.path),
                        message: format!("cannot read journal: {error}"),
                    }),
                }
                continue;
            }
            if self.exhausted || page.examined >= limits.max_examined {
                break;
            }
            page.examined += 1;
            let entry = match self.entries.next() {
                Some(Ok(entry)) => entry,
                Some(Err(error)) => {
                    page.items.push(RecoveryScanItem::Error {
                        path: None,
                        message: format!("cannot enumerate directory entry: {error}"),
                    });
                    continue;
                }
                None => {
                    self.exhausted = true;
                    break;
                }
            };
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                page.items.push(RecoveryScanItem::Error {
                    path: Some(path),
                    message: "directory entry name is not Unicode; cannot classify it".into(),
                });
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let staging = lower.starts_with(".capture-staging-") && lower.ends_with(".json");
            if !lower.ends_with(".capture.json") && !staging {
                continue;
            }
            match open_pending(path.clone(), staging, self.max_file_bytes) {
                Ok(pending) => self.pending = Some(pending),
                Err(error) => page.items.push(RecoveryScanItem::Error {
                    path: Some(path),
                    message: error.message,
                }),
            }
        }
        self.observe_directory()?;
        page.directory_change_observed = self.directory_change_observed;
        page.pending = self.pending.is_some();
        if self.exhausted && !page.pending {
            page.progress = RecoveryScanProgress::ExhaustedNonSnapshot;
        }
        Ok(page)
    }
}

fn open_pending(
    path: PathBuf,
    staging: bool,
    max_file_bytes: usize,
) -> Result<Pending, RecoveryScanError> {
    let file = platform::open_regular_file(&path)?;
    let initial = stamp(&file)?;
    if initial.len > max_file_bytes as u64 {
        return Err(scan_error("journal exceeds size limit"));
    }
    Ok(Pending {
        path,
        staging,
        file,
        initial,
        bytes: Vec::new(),
    })
}

fn finish_pending(pending: Pending) -> RecoveryScanItem {
    let checked = (|| {
        if stamp(&pending.file)? != pending.initial {
            return Err(scan_error("journal changed while being read"));
        }
        let current = platform::open_regular_file(&pending.path)?;
        if stamp(&current)? != pending.initial {
            return Err(scan_error("journal path changed while being read"));
        }
        inspect_summary(&pending.bytes, &pending.path, pending.staging)
    })();
    match checked {
        Ok(summary) => RecoveryScanItem::Candidate {
            path: pending.path,
            staging: pending.staging,
            summary,
        },
        Err(error) => RecoveryScanItem::Error {
            path: Some(pending.path),
            message: error.message,
        },
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEnvelope<'a> {
    #[serde(borrow)]
    manifest: &'a RawValue,
    checksum_sha1: String,
}

#[derive(Deserialize)]
struct SummaryFields<'a> {
    version: u32,
    run_id: String,
    audio_data_id: String,
    wav_path: PathBuf,
    sample_rate: u32,
    phase: ManifestPhase,
    expected_frames: u64,
    received_frames: u64,
    written_frames: u64,
    durable_frames: u64,
    header_durable: bool,
    #[serde(default)]
    payload_digest: Option<DurablePayloadDigest>,
    audio_complete: bool,
    #[serde(default)]
    timing: Option<serde::de::IgnoredAny>,
    #[serde(default, borrow)]
    failure: Option<&'a RawValue>,
    #[serde(default)]
    candidate_coverage: Option<StoredCandidateCoverage>,
}

fn valid_candidate_failure(raw: &RawValue) -> bool {
    use serde::de::{Deserializer, Visitor};
    struct Nonempty;
    impl<'de> Visitor<'de> for Nonempty {
        type Value = bool;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a nonempty candidate failure string")
        }
        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<bool, E> {
            Ok(!value.trim().is_empty())
        }
    }
    let mut decoder = serde_json::Deserializer::from_str(raw.get());
    match decoder.deserialize_str(Nonempty) {
        Ok(valid) => valid && decoder.end().is_ok(),
        Err(_) => false,
    }
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn inspect_summary(
    bytes: &[u8],
    path: &Path,
    staging: bool,
) -> Result<RecoverySummary, RecoveryScanError> {
    let envelope: RawEnvelope<'_> = serde_json::from_slice(bytes)
        .map_err(|e| scan_error(format!("invalid journal envelope: {e}")))?;
    let actual = format!("{:x}", Sha1::digest(envelope.manifest.get().as_bytes()));
    if actual != envelope.checksum_sha1 {
        return Err(scan_error("journal checksum mismatch"));
    }
    let fields: SummaryFields<'_> = serde_json::from_str(envelope.manifest.get())
        .map_err(|e| scan_error(format!("invalid journal summary: {e}")))?;
    let version_valid = match (fields.version, &fields.candidate_coverage) {
        (MANIFEST_VERSION, None) => fields.phase != ManifestPhase::EnvelopeDurable,
        (CANDIDATE_MANIFEST_VERSION, Some(coverage)) => {
            !fields.audio_complete
                && fields.timing.is_none()
                && !matches!(
                    fields.phase,
                    ManifestPhase::AudioDurable | ManifestPhase::MetadataCommitted
                )
                && (if fields.phase == ManifestPhase::Partial {
                    fields.failure.is_some_and(valid_candidate_failure)
                } else {
                    fields.failure.is_none()
                })
                && coverage
                    .validate(fields.sample_rate, fields.expected_frames)
                    .is_ok()
                && (fields.phase != ManifestPhase::EnvelopeDurable
                    || (fields.header_durable
                        && fields.payload_digest.is_some()
                        && fields.received_frames == fields.expected_frames
                        && fields.written_frames == fields.expected_frames
                        && fields.durable_frames == fields.expected_frames))
        }
        _ => false,
    };
    if !version_valid
        || !valid_id(&fields.run_id)
        || !valid_id(&fields.audio_data_id)
        || !fields.wav_path.is_absolute()
        || fields
            .wav_path
            .to_str()
            .is_none_or(|v| v.len() > MAX_PATH_BYTES)
        || fields.sample_rate == 0
        || fields.expected_frames == 0
        || fields.durable_frames > fields.written_frames
        || fields.written_frames > fields.received_frames
        || fields.received_frames > fields.expected_frames
        || fields
            .payload_digest
            .is_some_and(|digest| !fields.header_durable || digest.frames != fields.durable_frames)
        || (fields.audio_complete
            && (!fields.header_durable
                || fields.received_frames != fields.expected_frames
                || fields.written_frames != fields.expected_frames
                || fields.durable_frames != fields.expected_frames))
        || (matches!(
            fields.phase,
            ManifestPhase::AudioDurable | ManifestPhase::MetadataCommitted
        ) && !fields.audio_complete)
        || (fields.phase == ManifestPhase::Prepared
            && (fields.received_frames != 0 || fields.audio_complete))
    {
        return Err(scan_error(
            "journal summary has invalid identifiers, path, or counts",
        ));
    }
    if !staging {
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(|| scan_error("invalid journal filename"))?;
        if name.strip_suffix(".capture.json") != Some(fields.audio_data_id.as_str()) {
            return Err(scan_error("journal filename does not match audio_data_id"));
        }
    }
    Ok(RecoverySummary {
        version: fields.version,
        candidate_coverage: fields.candidate_coverage,
        run_id: fields.run_id,
        audio_data_id: fields.audio_data_id,
        wav_path: fields.wav_path,
        sample_rate: fields.sample_rate,
        phase: fields.phase,
        expected_frames: fields.expected_frames,
        received_frames: fields.received_frames,
        written_frames: fields.written_frames,
        durable_frames: fields.durable_frames,
        header_durable: fields.header_durable,
        payload_digest: fields.payload_digest,
        audio_complete: fields.audio_complete,
    })
}

#[cfg(windows)]
mod platform {
    use super::{scan_error, RecoveryScanError};
    use std::fs::{File, OpenOptions};
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Identity {
        volume: u32,
        index: u64,
    }
    pub fn identity(file: &File) -> Result<Identity, RecoveryScanError> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(scan_error(format!(
                "cannot inspect file identity: {}",
                std::io::Error::last_os_error()
            )));
        }
        let index = ((info.nFileIndexHigh as u64) << 32) | u64::from(info.nFileIndexLow);
        if index == 0 {
            return Err(scan_error(
                "filesystem does not provide a stable file identity",
            ));
        }
        Ok(Identity {
            volume: info.dwVolumeSerialNumber,
            index,
        })
    }
    fn open(path: &Path, directory: bool) -> Result<File, RecoveryScanError> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(
                FILE_FLAG_OPEN_REPARSE_POINT
                    | if directory {
                        FILE_FLAG_BACKUP_SEMANTICS
                    } else {
                        0
                    },
            );
        if directory {
            options.access_mode(FILE_READ_ATTRIBUTES);
        }
        let file = options
            .open(path)
            .map_err(|e| scan_error(format!("cannot open recovery path: {e}")))?;
        let metadata = file
            .metadata()
            .map_err(|e| scan_error(format!("cannot inspect recovery path: {e}")))?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || if directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(scan_error(
                "recovery path is not an ordinary file/directory",
            ));
        }
        Ok(file)
    }
    pub fn open_directory(path: &Path) -> Result<File, RecoveryScanError> {
        open(path, true)
    }
    pub fn open_regular_file(path: &Path) -> Result<File, RecoveryScanError> {
        open(path, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn journal(directory: &Path, id: &str, payload_bytes: usize) -> Vec<u8> {
        let body = json!({
            "version": 1, "run_id": format!("run-{id}"), "audio_data_id": id,
            "wav_path": directory.join(format!("{id}.wav")), "sample_rate": 48_000,
            "phase": "prepared", "expected_frames": 48_000, "received_frames": 0,
            "written_frames": 0, "durable_frames": 0, "header_durable": false,
            "audio_complete": false, "config_snapshot": {"padding": "x".repeat(payload_bytes)},
            "workorder_snapshot": {}, "calibration_snapshot": {}
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let checksum = format!("{:x}", Sha1::digest(&raw));
        let mut envelope = b"{\"manifest\":".to_vec();
        envelope.extend_from_slice(&raw);
        envelope.extend_from_slice(format!(",\"checksum_sha1\":\"{checksum}\"}}\n").as_bytes());
        envelope
    }

    fn limits(examined: usize, results: usize, bytes: usize) -> RecoveryPageLimits {
        RecoveryPageLimits {
            max_examined: examined,
            max_results: results,
            max_read_bytes: bytes,
        }
    }

    fn collect(scanner: &mut RecoveryScanner, limits: RecoveryPageLimits) -> Vec<RecoveryScanItem> {
        let mut items = Vec::new();
        for _ in 0..10_000 {
            let page = scanner.next_page(limits).unwrap();
            assert!(page.non_snapshot);
            assert!(page.examined <= limits.max_examined);
            assert!(page.bytes_read <= limits.max_read_bytes);
            assert!(page.items.len() <= limits.max_results);
            items.extend(page.items);
            if page.progress == RecoveryScanProgress::ExhaustedNonSnapshot {
                return items;
            }
        }
        panic!("scanner did not reach the end");
    }

    #[test]
    fn scans_more_than_4096_directory_entries_without_a_global_cutoff() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        for index in 0..4105 {
            fs::write(directory.join(format!("unrelated-{index:05}.txt")), []).unwrap();
        }
        let path = directory.join("found.capture.json");
        fs::write(&path, journal(&directory, "found", 0)).unwrap();
        let mut scanner = RecoveryScanner::open(&directory).unwrap();
        let items = collect(&mut scanner, limits(73, 2, 1024));
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], RecoveryScanItem::Candidate { path: actual, summary, .. }
            if actual == &path && summary.audio_data_id == "found")
        );
        assert!(path.exists());
    }

    #[test]
    fn large_journal_progresses_across_pages_without_starvation() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let path = directory.join("large.capture.json");
        let bytes = journal(&directory, "large", 32 * 1024);
        fs::write(&path, &bytes).unwrap();
        let mut scanner = RecoveryScanner::open(&directory).unwrap();
        let mut pages = 0;
        let mut total_read = 0;
        let mut found = 0;
        loop {
            let page = scanner.next_page(limits(3, 2, 1024)).unwrap();
            pages += 1;
            assert!(page.non_snapshot && page.bytes_read <= 1024);
            total_read += page.bytes_read;
            for item in page.items {
                match item {
                    RecoveryScanItem::Candidate {
                        path: actual,
                        summary,
                        ..
                    } => {
                        assert_eq!(actual, path);
                        assert_eq!(summary.audio_data_id, "large");
                        found += 1;
                    }
                    RecoveryScanItem::Error { message, .. } => {
                        panic!("unexpected scan error: {message}")
                    }
                }
            }
            if page.progress == RecoveryScanProgress::ExhaustedNonSnapshot {
                break;
            }
            assert!(pages < 100);
        }
        assert!(pages > 2);
        assert_eq!(total_read, bytes.len());
        assert_eq!(found, 1);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn oversized_and_checksum_changed_journals_are_reported_and_retained() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let oversized = directory.join("oversized.capture.json");
        fs::write(&oversized, vec![b'x'; 80]).unwrap();
        let mut scanner = RecoveryScanner::open_with_file_limit(&directory, 32).unwrap();
        let items = collect(&mut scanner, limits(4, 4, 16));
        assert!(
            matches!(&items[0], RecoveryScanItem::Error { path: Some(path), message }
            if path == &oversized && message.contains("size limit"))
        );
        assert_eq!(fs::read(&oversized).unwrap(), vec![b'x'; 80]);

        let mut bytes = journal(&directory, "changed", 0);
        let position = bytes
            .windows(b"\"version\":1".len())
            .position(|window| window == b"\"version\":1")
            .unwrap();
        bytes.insert(position + b"\"version\":".len(), b' ');
        let changed = directory.join("changed.capture.json");
        fs::write(&changed, &bytes).unwrap();
        let mut scanner = RecoveryScanner::open(&directory).unwrap();
        let items = collect(&mut scanner, limits(4, 4, 1024));
        assert!(items.iter().any(
            |item| matches!(item, RecoveryScanItem::Error { path: Some(path), message }
            if path == &changed && message.contains("checksum"))
        ));
        assert_eq!(fs::read(changed).unwrap(), bytes);
    }

    #[test]
    fn concurrent_journal_change_is_reported_and_pages_are_never_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let path = directory.join("active.capture.json");
        fs::write(&path, journal(&directory, "active", 4096)).unwrap();
        let mut scanner = RecoveryScanner::open(&directory).unwrap();
        let first = scanner.next_page(limits(4, 4, 32)).unwrap();
        assert!(first.non_snapshot && first.pending);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"changed while scanning").unwrap();
        drop(file);
        let items = collect(&mut scanner, limits(4, 4, 1024));
        assert!(items.iter().any(
            |item| matches!(item, RecoveryScanItem::Error { path: Some(actual), message }
            if actual == &path && message.contains("changed"))
        ));
        assert!(path.exists());
    }

    #[test]
    fn directory_additions_are_explicitly_non_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        fs::write(
            directory.join("one.capture.json"),
            journal(&directory, "one", 200),
        )
        .unwrap();
        let mut scanner = RecoveryScanner::open(&directory).unwrap();
        let first = scanner.next_page(limits(1, 1, 16)).unwrap();
        assert!(first.non_snapshot);
        fs::write(
            directory.join("new.capture.json"),
            journal(&directory, "new", 0),
        )
        .unwrap();
        // Depending on the OS iterator, the new entry may be seen or omitted;
        // no page or terminal state claims a complete filesystem snapshot.
        let _ = collect(&mut scanner, limits(4, 4, 1024));
    }

    #[test]
    fn summary_exposes_digest_as_unverified_and_rejects_wrong_frame_count() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let original = journal(&directory, "digest", 0);
        let envelope: serde_json::Value = serde_json::from_slice(&original).unwrap();
        let mut body = envelope["manifest"].clone();
        body["phase"] = json!("capturing");
        body["received_frames"] = json!(1);
        body["written_frames"] = json!(1);
        body["durable_frames"] = json!(1);
        body["header_durable"] = json!(true);
        body["payload_digest"] = json!({"frames": 1, "sha256": vec![7_u8; 32]});
        let encode = |value: &serde_json::Value| {
            let raw = serde_json::to_vec(value).unwrap();
            let checksum = format!("{:x}", Sha1::digest(&raw));
            let mut output = b"{\"manifest\":".to_vec();
            output.extend_from_slice(&raw);
            output.extend_from_slice(format!(",\"checksum_sha1\":\"{checksum}\"}}").as_bytes());
            output
        };
        let path = directory.join("digest.capture.json");
        fs::write(&path, encode(&body)).unwrap();
        let mut scanner = RecoveryScanner::open(&directory).unwrap();
        let items = collect(&mut scanner, limits(8, 8, 4096));
        assert!(
            matches!(&items[0], RecoveryScanItem::Candidate { summary, .. }
            if summary.payload_digest == Some(DurablePayloadDigest { frames: 1, sha256: [7; 32] }))
        );
        body["payload_digest"]["frames"] = json!(2);
        fs::write(&path, encode(&body)).unwrap();
        let mut scanner = RecoveryScanner::open(&directory).unwrap();
        let items = collect(&mut scanner, limits(8, 8, 4096));
        assert!(matches!(&items[0], RecoveryScanItem::Error { .. }));
        assert!(path.exists());
    }

    #[test]
    fn candidate_summary_is_explicit_and_rejects_forged_business_completion() {
        use crate::candidate_coverage::CandidateCoverage;
        use crate::candidate_manifest::StoredCandidateCoverage;
        use crate::pretrigger_alignment::CandidateRange;
        use crate::pretrigger_ring::GenerationTrigger;
        use crate::qpc_alignment::TriggerQpc;

        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let path = directory.join("candidate.capture.json");
        let plan = CandidateCoverage::new(
            CandidateRange {
                earliest: 100,
                latest: 102,
                sample_rate: 48_000,
                assumed_errors: None,
                max_adjacent_error_ns: 500,
                trigger: GenerationTrigger {
                    generation: 7,
                    qpc: TriggerQpc::new(123, 10_000_000).unwrap(),
                },
            },
            4,
        )
        .unwrap();
        let coverage = StoredCandidateCoverage::from_plan(&plan, None);
        let original = journal(&directory, "candidate", 0);
        let envelope: serde_json::Value = serde_json::from_slice(&original).unwrap();
        let mut body = envelope["manifest"].clone();
        body["version"] = json!(CANDIDATE_MANIFEST_VERSION);
        body["candidate_coverage"] = serde_json::to_value(&coverage).unwrap();
        body["phase"] = json!("envelope_durable");
        body["expected_frames"] = json!(6);
        body["received_frames"] = json!(6);
        body["written_frames"] = json!(6);
        body["durable_frames"] = json!(6);
        body["header_durable"] = json!(true);
        body["payload_digest"] = json!({"frames": 6, "sha256": vec![7_u8; 32]});
        let encode = |value: &serde_json::Value| {
            let raw = serde_json::to_vec(value).unwrap();
            let checksum = format!("{:x}", Sha1::digest(&raw));
            let mut output = b"{\"manifest\":".to_vec();
            output.extend_from_slice(&raw);
            output.extend_from_slice(format!(",\"checksum_sha1\":\"{checksum}\"}}").as_bytes());
            output
        };
        let summary = inspect_summary(&encode(&body), &path, false).unwrap();
        assert_eq!(summary.version, CANDIDATE_MANIFEST_VERSION);
        assert_eq!(summary.phase, ManifestPhase::EnvelopeDurable);
        assert!(!summary.audio_complete);
        assert_eq!(summary.candidate_coverage, Some(coverage));
        for (key, value) in [
            ("audio_complete", json!(true)),
            ("phase", json!("metadata_committed")),
            ("timing", json!({"approved": true})),
            ("payload_digest", serde_json::Value::Null),
        ] {
            let mut forged = body.clone();
            forged[key] = value;
            assert!(
                inspect_summary(&encode(&forged), &path, false).is_err(),
                "{key}"
            );
        }
        let mut forged = body;
        forged["candidate_coverage"]["saved_end"] = json!("9999");
        assert!(inspect_summary(&encode(&forged), &path, false).is_err());
    }

    #[test]
    fn candidate_partial_summary_requires_a_real_nonempty_failure_string() {
        use crate::candidate_coverage::CandidateCoverage;
        use crate::candidate_manifest::StoredCandidateCoverage;
        use crate::pretrigger_alignment::CandidateRange;
        use crate::pretrigger_ring::GenerationTrigger;
        use crate::qpc_alignment::TriggerQpc;

        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let path = directory.join("partial.capture.json");
        let plan = CandidateCoverage::new(
            CandidateRange {
                earliest: 100,
                latest: 100,
                sample_rate: 48_000,
                assumed_errors: None,
                max_adjacent_error_ns: 0,
                trigger: GenerationTrigger {
                    generation: 7,
                    qpc: TriggerQpc::new(123, 10_000_000).unwrap(),
                },
            },
            4,
        )
        .unwrap();
        let original = journal(&directory, "partial", 0);
        let envelope: serde_json::Value = serde_json::from_slice(&original).unwrap();
        let mut body = envelope["manifest"].clone();
        body["version"] = json!(CANDIDATE_MANIFEST_VERSION);
        body["candidate_coverage"] =
            serde_json::to_value(StoredCandidateCoverage::from_plan(&plan, None)).unwrap();
        body["phase"] = json!("partial");
        body["expected_frames"] = json!(4);
        let encode = |value: &serde_json::Value| {
            let raw = serde_json::to_vec(value).unwrap();
            let checksum = format!("{:x}", Sha1::digest(&raw));
            let mut output = b"{\"manifest\":".to_vec();
            output.extend_from_slice(&raw);
            output.extend_from_slice(format!(",\"checksum_sha1\":\"{checksum}\"}}").as_bytes());
            output
        };
        for failure in [json!(null), json!(0), json!([]), json!(""), json!("  \n")] {
            body["failure"] = failure;
            assert!(inspect_summary(&encode(&body), &path, false).is_err());
        }
        body["failure"] = json!("设备故障\n请检查");
        assert!(inspect_summary(&encode(&body), &path, false).is_ok());
    }
}

#[cfg(unix)]
mod platform {
    use super::{scan_error, RecoveryScanError};
    use std::fs::{self, File};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Identity {
        device: u64,
        inode: u64,
    }
    pub fn identity(file: &File) -> Result<Identity, RecoveryScanError> {
        let metadata = file
            .metadata()
            .map_err(|e| scan_error(format!("cannot inspect file identity: {e}")))?;
        Ok(Identity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    fn open(path: &Path, directory: bool) -> Result<File, RecoveryScanError> {
        let metadata = fs::symlink_metadata(path)
            .map_err(|e| scan_error(format!("cannot inspect recovery path: {e}")))?;
        if metadata.file_type().is_symlink()
            || if directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(scan_error(
                "recovery path is not an ordinary file/directory",
            ));
        }
        let file =
            File::open(path).map_err(|e| scan_error(format!("cannot open recovery path: {e}")))?;
        if identity(&file)?
            != (Identity {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        {
            return Err(scan_error("recovery path changed while opening"));
        }
        Ok(file)
    }
    pub fn open_directory(path: &Path) -> Result<File, RecoveryScanError> {
        open(path, true)
    }
    pub fn open_regular_file(path: &Path) -> Result<File, RecoveryScanError> {
        open(path, false)
    }
}
