//! Durable, idempotent metadata journal for one recording.
//!
//! The actor must create this journal on a writer thread, after exclusively
//! creating the WAV but before appending its first sample. JournaledWav uses
//! this module on a writer thread; it is not wired into production RPC.
//! On Windows publication uses MoveFileExW with WRITE_THROUGH after syncing
//! the file. Filesystem and hardware behavior can still limit namespace
//! durability after power loss; recovery must inspect old and staging files.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
#[cfg(windows)]
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::audio::{frames_for_duration, CaptureBounds, TimingQuality, SESSION_WARMUP_SECONDS};
use crate::audio_output::FrozenOutput;
use crate::candidate_coverage::CandidateCoverage;
use crate::candidate_manifest::{StoredCandidateCoverage, TriggerOrigin};
#[cfg(windows)]
use crate::capture_registry_v2::{CaptureRegistryV2, ReservationOrigin, ReservationV2};
use crate::wav_store::{DurablePayloadDigest, WavContainer, WavOutcome, WavReport, WavSpec};

#[cfg(windows)]
mod confirmed_prefix;
#[cfg(windows)]
pub use confirmed_prefix::{ConfirmedPrefixExport, StagedConfirmedPrefix};

pub const MANIFEST_VERSION: u32 = 1;
/// Conditional multi-candidate WAV envelope, never a legacy business result.
pub const CANDIDATE_MANIFEST_VERSION: u32 = 2;
const MANIFEST_SUFFIX: &str = ".capture.json";
const STAGING_PREFIX: &str = ".capture-staging-";
#[cfg(windows)]
const CLEAN_PARTIAL_REASON: &str = "recording stopped before completion";
#[cfg(windows)]
const PARTIAL_OPEN_SQL_WINDOW: Duration = Duration::from_secs(1);
/// The complete envelope is bounded on both read and write. Allow substantially
/// more than the actor's 128 KiB request cap for older stored configurations.
pub const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;
const MAX_MANIFEST_BODY_BYTES: usize = MAX_MANIFEST_BYTES - 128;
const MAX_SNAPSHOT_DEPTH: usize = 120;
pub const MAX_RECOVERY_ENTRIES: usize = 256;
pub const MAX_RECOVERY_SCAN_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RECOVERY_DIRECTORY_ENTRIES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    Cancelled,
    Invalid(String),
    Io(String),
    /// The OS refused a read because of a sharing or byte-range lock.
    /// No claim about the content was established by this read attempt.
    ReadBlocked { os_code: i32, detail: String },
    /// A SQLite lock or the read time window prevented an evidence check.
    DatabaseReadBlocked(String),
    Busy(PathBuf),
    Conflict(String),
    Database(String),
    /// A SQLite COMMIT error can be indeterminate; inspect by stable ID before
    /// any retry and do not start a replacement recording.
    DatabaseCommitUncertain(String),
    /// SQLite committed successfully; journal update failed. Retrying is safe.
    JournalAfterDatabaseCommit(String),
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("录音核验已取消"),
            Self::Invalid(message) => write!(f, "invalid capture manifest: {message}"),
            Self::Io(message) => write!(f, "capture manifest I/O: {message}"),
            Self::ReadBlocked { detail, .. } => write!(f, "录音核验读取暂时被锁定：{detail}"),
            Self::DatabaseReadBlocked(detail) => write!(f, "录音凭据暂时无法读取。{detail}"),
            Self::Busy(path) => write!(f, "capture manifest is locked: {}", path.display()),
            Self::Conflict(message) => write!(f, "recording metadata conflict: {message}"),
            Self::Database(message) => write!(f, "recording database: {message}"),
            Self::DatabaseCommitUncertain(message) => {
                write!(
                    f,
                    "database commit outcome unknown; inspect stable ID before retry: {message}"
                )
            }
            Self::JournalAfterDatabaseCommit(message) => {
                write!(f, "database committed; journal update failed: {message}")
            }
        }
    }
}
impl std::error::Error for ManifestError {}

#[cfg(windows)]
#[derive(Debug)]
pub enum FreshSourceCommitError {
    /// The held WAV or its terminal checkpoint did not pass verification.
    AudioVerification(ManifestError),
    /// Metadata qualification or submission failed independently of that read.
    Metadata(ManifestError),
}

#[cfg(windows)]
impl From<ManifestError> for FreshSourceCommitError {
    fn from(error: ManifestError) -> Self {
        Self::Metadata(error)
    }
}

#[cfg(windows)]
impl std::fmt::Display for FreshSourceCommitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AudioVerification(error) | Self::Metadata(error) => {
                std::fmt::Display::fmt(error, formatter)
            }
        }
    }
}

#[cfg(windows)]
impl std::error::Error for FreshSourceCommitError {}

#[cfg(windows)]
impl From<crate::capture_registry_v2::RegistryV2Error> for ManifestError {
    fn from(error: crate::capture_registry_v2::RegistryV2Error) -> Self {
        if error.code == "CANCELLED" {
            Self::Cancelled
        } else {
            Self::Database(error.to_string())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestPhase {
    Prepared,
    Capturing,
    Partial,
    AudioDurable,
    /// The wider candidate envelope is synced; no trigger or business result
    /// has been chosen or approved.
    EnvelopeDurable,
    MetadataCommitted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyMetadata {
    pub product_model: String,
    /// Original metadata time in the reservation, including its timezone.
    /// A new bound commit takes its actual creation time after recording.
    pub record_date: String,
    pub barcode: Option<String>,
    pub analyse_config: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestContainer {
    Riff,
    Rf64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestSampleFormat {
    IeeeFloat32LittleEndian,
}

/// Origin of independently validated evidence for the capture/trigger clock
/// mapping. No production backend currently supplies calibrated evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockEvidenceSource {
    /// A WASAPI QPC mapping and the device timestamp accuracy were qualified
    /// against the named calibration revision.
    CalibratedWasapiQpc,
    /// Recorded for diagnostics only; never qualifies for approval.
    Unverified,
}

/// Versioned evidence is supplied only by a trusted caller that has validated
/// the whole clock path, including trigger observation, device timestamps,
/// clock conversion, drift, and quantization. It is not an authentication
/// mechanism and must not be synthesized from a bare callback timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockEvidence {
    pub version: u32,
    pub source: ClockEvidenceSource,
    /// Nonzero revision of the calibration/qualification used for this device.
    pub calibration_revision: u64,
    /// Conservative bound on the total trigger-to-capture mapping error.
    pub max_error_seconds: f64,
}

/// Durable record of the trigger alignment and an explicit validation decision.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureTiming {
    pub bounds: CaptureBounds,
    pub approved: bool,
    /// Older journals have no evidence; preserve their encoding and make them
    /// readable, but never treat their previous approval as sufficient.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_evidence: Option<ClockEvidence>,
    /// A completed frame-zero window, issued by the reserved capture engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fresh_source_generation: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureManifest {
    pub version: u32,
    pub run_id: String,
    pub audio_data_id: String,
    pub wav_path: PathBuf,
    pub sample_rate: u32,
    pub container: ManifestContainer,
    pub sample_format: ManifestSampleFormat,
    pub header_bytes: u64,
    /// Physical source channel numbers in WAV column order.
    pub source_channels: Vec<u16>,
    pub expected_frames: u64,
    pub received_frames: u64,
    pub written_frames: u64,
    pub durable_frames: u64,
    pub header_durable: bool,
    /// Optional for journals created before payload digests existed. When
    /// present, this covers exactly the durable interleaved sample prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_digest: Option<DurablePayloadDigest>,
    pub phase: ManifestPhase,
    /// v1 business-window WAV is synced; always false for v2 envelopes.
    pub audio_complete: bool,
    pub failure: Option<String>,
    pub legacy: LegacyMetadata,
    /// Local record-creation time frozen immediately before the first bound
    /// metadata insert. The reservation and physical trigger remain distinct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_record_date: Option<String>,
    pub config_snapshot: Value,
    /// Whether the frozen plan requires AI before assigning an automatic
    /// judgment. Older journals have no evidence about this setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judgment_ai_required: Option<bool>,
    /// Identity of the enabled local registry entry, without command or params.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_ai_tool: Option<FrozenAiTool>,
    /// Local CPAL output identity for later review. Keep it outside legacy
    /// config_content and configuration-pack exports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_output: Option<FrozenOutput>,
    pub workorder_snapshot: Value,
    pub calibration_snapshot: Value,
    /// Absent in journals written before trigger validation was introduced.
    /// Such journals remain readable, but cannot be committed automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<CaptureTiming>,
    /// Present only in v2. The retained WAV may exceed the original business
    /// target and contains every declared candidate window. The journal does
    /// not prove that the declared candidates exhaust the real trigger range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_coverage: Option<StoredCandidateCoverage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenAiTool {
    pub toolchain_id: String,
    pub revision: String,
    pub timeout_ms: u64,
}

impl FrozenAiTool {
    fn is_valid(&self) -> bool {
        !self.toolchain_id.trim().is_empty()
            && self.toolchain_id.len() <= 4096
            && !self.toolchain_id.contains('\0')
            && self.revision.len() == 64
            && self
                .revision
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && (1..=i32::MAX as u64).contains(&self.timeout_ms)
    }
}

/// Detects accidental journal corruption; it is not an authentication MAC.
#[cfg(test)]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestEnvelope {
    manifest: CaptureManifest,
    checksum_sha1: String,
}

/// Borrow the exact JSON bytes of the nested manifest. Earlier v1 writers
/// hashed these bytes before putting that same serialized object in the outer
/// envelope. Re-serializing parsed floats is not a reliable checksum input.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifestEnvelope<'a> {
    #[serde(borrow)]
    manifest: &'a RawValue,
    checksum_sha1: String,
}

#[cfg(test)]
fn envelope(manifest: &CaptureManifest) -> Result<ManifestEnvelope, ManifestError> {
    let bytes = bounded_manifest_bytes(manifest)?;
    Ok(ManifestEnvelope {
        manifest: manifest.clone(),
        checksum_sha1: format!("{:x}", Sha1::digest(bytes)),
    })
}

#[derive(Serialize)]
struct WriteManifestEnvelope<'a> {
    manifest: &'a RawValue,
    checksum_sha1: &'a str,
}

#[cfg(windows)]
const BOUND_MANIFEST_VERSION: u32 = 1;

/// Immutable creation facts from the one-use permit and its still-open WAV.
/// This is recovery evidence. Reopening by this identity alone cannot grant
/// ownership, because file IDs can be reused after deletion.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CaptureBinding {
    request_id: String,
    reservation_sha256: [u8; 32],
    logical_wav_path: PathBuf,
    volume_serial: u64,
    directory_file_id: [u8; 16],
    wav_file_id: [u8; 16],
}

/// Evidence of a clean terminal prefix from the original capture owner or
/// its verified durable operator-stop checkpoint.
/// This process-local proof cannot authorize a business recording or repair.
#[cfg(windows)]
#[must_use]
pub struct VerifiedPartialRecording {
    body: BoundManifestBody<CaptureBinding, CaptureManifest>,
    checkpoint_id: (u64, [u8; 16]),
}

#[cfg(windows)]
impl VerifiedPartialRecording {
    pub fn manifest(&self) -> &CaptureManifest {
        &self.body.manifest
    }
}

#[cfg(windows)]
pub(crate) struct DeletionBinding {
    pub(crate) manifest: CaptureManifest,
    pub(crate) witness: [u8; 32],
    pub(crate) volume_serial: u64,
    pub(crate) directory_file_id: [u8; 16],
    pub(crate) wav_file_id: [u8; 16],
}

#[cfg(windows)]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BoundManifestBody<B, M> {
    version: u32,
    binding: B,
    manifest: M,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operator_stop: Option<OperatorStopCheckpoint>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OperatorStopCheckpoint {
    /// Identity of the same-volume temporary file that became this journal.
    file_id: [u8; 16],
}

#[cfg(windows)]
impl BoundManifestBody<CaptureBinding, CaptureManifest> {
    fn has_original_operator_checkpoint(&self, observed: Option<(u64, [u8; 16])>) -> bool {
        self.operator_stop
            .is_some_and(|stop| observed == Some((self.binding.volume_serial, stop.file_id)))
    }
}

#[cfg(windows)]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BoundManifestEnvelope<'a> {
    #[serde(borrow)]
    bound_capture: &'a RawValue,
    checksum_sha256: String,
}

struct BoundedManifestWriter {
    bytes: Vec<u8>,
}
impl Write for BoundedManifestWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_MANIFEST_BODY_BYTES.saturating_sub(self.bytes.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "manifest exceeds size limit",
            ));
        }
        let required = self.bytes.len() + bytes.len();
        if required > self.bytes.capacity() {
            let growth = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(256)
                .max(required)
                .min(MAX_MANIFEST_BODY_BYTES);
            self.bytes
                .try_reserve_exact(growth - self.bytes.len())
                .map_err(|_| io::Error::other("cannot allocate bounded manifest"))?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn validate_snapshot_depth(value: &Value, depth: usize) -> Result<(), ManifestError> {
    if depth > MAX_SNAPSHOT_DEPTH {
        return Err(ManifestError::Invalid(
            "manifest snapshot nesting exceeds limit".into(),
        ));
    }
    match value {
        Value::Array(values) => {
            for child in values {
                validate_snapshot_depth(child, depth + 1)?;
            }
        }
        Value::Object(values) => {
            for child in values.values() {
                validate_snapshot_depth(child, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn bounded_manifest_bytes(manifest: &CaptureManifest) -> Result<Vec<u8>, ManifestError> {
    for value in [
        &manifest.config_snapshot,
        &manifest.workorder_snapshot,
        &manifest.calibration_snapshot,
    ] {
        validate_snapshot_depth(value, 0)?;
    }
    let mut output = BoundedManifestWriter { bytes: Vec::new() };
    serde_json::to_writer(&mut output, manifest).map_err(|error| {
        ManifestError::Invalid(format!("cannot serialize bounded manifest: {error}"))
    })?;
    Ok(output.bytes)
}

impl CaptureManifest {
    pub fn new(
        run_id: String,
        audio_data_id: String,
        wav_path: PathBuf,
        sample_rate: u32,
        source_channels: Vec<u16>,
        expected_frames: u64,
        legacy: LegacyMetadata,
        config_snapshot: Value,
        workorder_snapshot: Value,
        calibration_snapshot: Value,
    ) -> Result<Self, ManifestError> {
        let channels = u16::try_from(source_channels.len())
            .map_err(|_| ManifestError::Invalid("too many channels".into()))?;
        let spec = WavSpec {
            sample_rate,
            channels,
            expected_frames,
        };
        let container = manifest_container(spec.container().map_err(ManifestError::Invalid)?);
        let header_bytes = spec.header_len().map_err(ManifestError::Invalid)?;
        let manifest = Self {
            version: MANIFEST_VERSION,
            run_id,
            audio_data_id,
            wav_path,
            sample_rate,
            container,
            sample_format: ManifestSampleFormat::IeeeFloat32LittleEndian,
            header_bytes,
            source_channels,
            expected_frames,
            received_frames: 0,
            written_frames: 0,
            durable_frames: 0,
            header_durable: false,
            payload_digest: None,
            phase: ManifestPhase::Prepared,
            audio_complete: false,
            failure: None,
            legacy,
            bound_record_date: None,
            config_snapshot,
            judgment_ai_required: None,
            frozen_ai_tool: None,
            frozen_output: None,
            workorder_snapshot,
            calibration_snapshot,
            timing: None,
            candidate_coverage: None,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Reconstruct a newly prepared single-window manifest from its frozen
    /// inputs. Recompute derived format fields and discard writer state before
    /// comparing an untrusted submitted manifest with this canonical form.
    pub(crate) fn canonical_prepared(&self) -> Result<Self, ManifestError> {
        let mut prepared = Self::new(
            self.run_id.clone(),
            self.audio_data_id.clone(),
            self.wav_path.clone(),
            self.sample_rate,
            self.source_channels.clone(),
            self.expected_frames,
            self.legacy.clone(),
            self.config_snapshot.clone(),
            self.workorder_snapshot.clone(),
            self.calibration_snapshot.clone(),
        )?;
        prepared.judgment_ai_required = self.judgment_ai_required;
        prepared.frozen_ai_tool = self.frozen_ai_tool.clone();
        prepared.frozen_output = self.frozen_output.clone();
        prepared.validate()?;
        Ok(prepared)
    }

    /// Derive an experimental v2 envelope before creating the WAV/journal.
    /// The caller must separately reserve a pre-trigger capture intent and
    /// establish source ownership; existing v1 registries do not issue v2
    /// permits. This metadata never approves a trigger or a legacy DB commit.
    pub fn with_candidate_coverage(
        mut self,
        plan: &CandidateCoverage,
        origin: Option<TriggerOrigin>,
    ) -> Result<Self, ManifestError> {
        if self.version != MANIFEST_VERSION
            || self.phase != ManifestPhase::Prepared
            || self.timing.is_some()
            || self.received_frames != 0
            || self.written_frames != 0
            || self.durable_frames != 0
            || self.header_durable
            || self.payload_digest.is_some()
            || self.audio_complete
            || self.failure.is_some()
            || self.candidate_coverage.is_some()
            || plan.candidates().sample_rate != self.sample_rate
        {
            return Err(ManifestError::Invalid(
                "candidate coverage requires an untouched matching manifest".into(),
            ));
        }
        self.version = CANDIDATE_MANIFEST_VERSION;
        self.candidate_coverage = Some(StoredCandidateCoverage::from_plan(plan, origin));
        self.validate()?;
        Ok(self)
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if self
            .frozen_ai_tool
            .as_ref()
            .is_some_and(|tool| self.judgment_ai_required != Some(true) || !tool.is_valid())
        {
            return Err(ManifestError::Invalid("invalid frozen AI toolchain".into()));
        }
        if self
            .frozen_output
            .as_ref()
            .is_some_and(|output| !output.is_valid())
        {
            return Err(ManifestError::Invalid("invalid frozen audio output".into()));
        }
        match (self.version, &self.candidate_coverage) {
            (MANIFEST_VERSION, None) => {}
            (CANDIDATE_MANIFEST_VERSION, Some(coverage)) => coverage
                .validate(self.sample_rate, self.expected_frames)
                .map_err(ManifestError::Invalid)?,
            _ => {
                return Err(ManifestError::Invalid(
                    "unsupported version or candidate coverage".into(),
                ))
            }
        }
        if self.version == CANDIDATE_MANIFEST_VERSION {
            if self.timing.is_some()
                || self.audio_complete
                || matches!(
                    self.phase,
                    ManifestPhase::AudioDurable | ManifestPhase::MetadataCommitted
                )
            {
                return Err(ManifestError::Invalid(
                    "candidate envelope cannot contain legacy timing or business completion".into(),
                ));
            }
            if self.phase == ManifestPhase::Partial
                && self
                    .failure
                    .as_deref()
                    .is_none_or(|reason| reason.trim().is_empty())
            {
                return Err(ManifestError::Invalid(
                    "partial candidate envelope needs a nonempty failure reason".into(),
                ));
            }
        } else if self.phase == ManifestPhase::EnvelopeDurable {
            return Err(ManifestError::Invalid(
                "legacy journal cannot use envelope completion".into(),
            ));
        }
        if !valid_id(&self.run_id) || !valid_id(&self.audio_data_id) {
            return Err(ManifestError::Invalid(
                "run_id and audio_data_id must use safe stable identifiers".into(),
            ));
        }
        if !self.wav_path.is_absolute()
            || self.sample_rate == 0
            || self.expected_frames == 0
            || self.source_channels.is_empty()
            || self.legacy.record_date.trim().is_empty()
        {
            return Err(ManifestError::Invalid(
                "absolute WAV path, sample rate, channels, time and target are required".into(),
            ));
        }
        let mut channels = self.source_channels.clone();
        channels.sort_unstable();
        channels.dedup();
        if channels.len() != self.source_channels.len() {
            return Err(ManifestError::Invalid("duplicate physical channel".into()));
        }
        let channel_count = u16::try_from(self.source_channels.len())
            .map_err(|_| ManifestError::Invalid("too many channels".into()))?;
        let spec = WavSpec {
            sample_rate: self.sample_rate,
            channels: channel_count,
            expected_frames: self.expected_frames,
        };
        if self.container != manifest_container(spec.container().map_err(ManifestError::Invalid)?)
            || self.header_bytes != spec.header_len().map_err(ManifestError::Invalid)?
        {
            return Err(ManifestError::Invalid(
                "WAV container/header does not match recording specification".into(),
            ));
        }
        if self.durable_frames > self.written_frames
            || self.written_frames > self.received_frames
            || self.received_frames > self.expected_frames
        {
            return Err(ManifestError::Invalid(
                "frame counts are inconsistent".into(),
            ));
        }
        if self
            .payload_digest
            .is_some_and(|digest| !self.header_durable || digest.frames != self.durable_frames)
        {
            return Err(ManifestError::Invalid(
                "WAV digest does not describe the durable prefix".into(),
            ));
        }
        if self.audio_complete
            && (!self.header_durable
                || self.failure.is_some()
                || self.received_frames != self.expected_frames
                || self.written_frames != self.expected_frames
                || self.durable_frames != self.expected_frames)
        {
            return Err(ManifestError::Invalid(
                "complete audio must have every frame and a durable header".into(),
            ));
        }
        if let Some(timing) = self.timing {
            self.validate_timing_bounds(timing.bounds)?;
            if timing.clock_evidence.is_some_and(|evidence| {
                evidence.version == 0
                    || !evidence.max_error_seconds.is_finite()
                    || evidence.max_error_seconds <= 0.0
            }) {
                return Err(ManifestError::Invalid(
                    "clock evidence has an invalid version or error bound".into(),
                ));
            }
            if timing.approved
                && timing.clock_evidence.is_some()
                && !self.timing_is_approvable(timing)
            {
                return Err(ManifestError::Invalid(
                    "approved trigger timing is not eligible".into(),
                ));
            }
            if timing.fresh_source_generation.is_some() && !self.is_approved_fresh_source(timing) {
                return Err(ManifestError::Invalid(
                    "invalid fresh source timing evidence".into(),
                ));
            }
        }
        if let Some(date) = &self.bound_record_date {
            if !valid_bound_record_date(date) {
                return Err(ManifestError::Invalid("invalid bound record date".into()));
            }
            validate_metadata_ready(self)?;
        }
        match self.phase {
            ManifestPhase::Prepared
                if self.received_frames != 0 || self.audio_complete || self.failure.is_some() =>
            {
                Err(ManifestError::Invalid(
                    "prepared journal cannot contain recorded frames".into(),
                ))
            }
            ManifestPhase::Capturing if self.audio_complete || self.failure.is_some() => Err(
                ManifestError::Invalid("capturing journal cannot be complete or failed".into()),
            ),
            ManifestPhase::Partial
                if self.audio_complete || self.failure.as_deref().is_none_or(str::is_empty) =>
            {
                Err(ManifestError::Invalid(
                    "partial journal must record a reason".into(),
                ))
            }
            ManifestPhase::AudioDurable if !self.audio_complete => Err(ManifestError::Invalid(
                "audio durable journal requires complete audio".into(),
            )),
            ManifestPhase::EnvelopeDurable
                if !self.header_durable
                    || self.failure.is_some()
                    || self.payload_digest.is_none()
                    || self.received_frames != self.expected_frames
                    || self.written_frames != self.expected_frames
                    || self.durable_frames != self.expected_frames =>
            {
                Err(ManifestError::Invalid(
                    "candidate envelope requires a fully synced file and digest".into(),
                ))
            }
            ManifestPhase::MetadataCommitted if !self.audio_complete => {
                Err(ManifestError::Invalid(
                    "legacy metadata cannot mark partial audio as committed".into(),
                ))
            }
            _ => Ok(()),
        }
    }

    fn validate_timing_bounds(&self, bounds: CaptureBounds) -> Result<(), ManifestError> {
        if !bounds.requested_monotonic_seconds.is_finite()
            || !bounds.attach_monotonic_seconds.is_finite()
            || bounds.requested_monotonic_seconds < 0.0
            || bounds.attach_monotonic_seconds < 0.0
        {
            return Err(ManifestError::Invalid(
                "trigger timing must be finite and non-negative".into(),
            ));
        }
        let warmup = frames_for_duration(self.sample_rate, SESSION_WARMUP_SECONDS)
            .map_err(|error| ManifestError::Invalid(error.to_string()))?;
        if bounds.target_frames != self.expected_frames
            || bounds.warmup_frames != warmup
            || bounds.attach_sample.checked_add(warmup) != Some(bounds.retained_start)
            || bounds.retained_start.checked_add(self.expected_frames) != Some(bounds.retained_end)
        {
            return Err(ManifestError::Invalid(
                "trigger bounds do not match the recording".into(),
            ));
        }
        if let Some(coverage) = &self.candidate_coverage {
            if bounds.attach_sample != coverage.earliest_attach
                || bounds.retained_start != coverage.saved_start
                || bounds.retained_end != coverage.saved_end
                || bounds.timing_quality != TimingQuality::UnverifiedCaptureClock
            {
                return Err(ManifestError::Invalid(
                    "sample bounds do not match the unverified candidate envelope".into(),
                ));
            }
        }
        Ok(())
    }

    fn timing_is_approvable(&self, timing: CaptureTiming) -> bool {
        if self.version != MANIFEST_VERSION || self.candidate_coverage.is_some() {
            return false;
        }
        let bounds = timing.bounds;
        if bounds.timing_quality != TimingQuality::EstimatedCaptureClock {
            return false;
        }
        let Some(evidence) = timing.clock_evidence else {
            return false;
        };
        if evidence.version != 1
            || evidence.source != ClockEvidenceSource::CalibratedWasapiQpc
            || evidence.calibration_revision == 0
            || !evidence.max_error_seconds.is_finite()
            || evidence.max_error_seconds <= 0.0
        {
            return false;
        }
        let error = bounds.attach_monotonic_seconds - bounds.requested_monotonic_seconds;
        let floating_tolerance = f64::EPSILON
            * 8.0
            * bounds
                .requested_monotonic_seconds
                .abs()
                .max(bounds.attach_monotonic_seconds.abs())
                .max(1.0);
        let frame = 1.0 / f64::from(self.sample_rate);
        floating_tolerance.is_finite()
            && floating_tolerance <= frame / 4.0
            && error - evidence.max_error_seconds >= -floating_tolerance
            && error + evidence.max_error_seconds <= frame + floating_tolerance
    }

    fn is_approved_fresh_source(&self, timing: CaptureTiming) -> bool {
        self.version == MANIFEST_VERSION
            && self.audio_complete
            && matches!(
                self.phase,
                ManifestPhase::AudioDurable | ManifestPhase::MetadataCommitted
            )
            && timing.approved
            && timing.clock_evidence.is_none()
            && timing
                .fresh_source_generation
                .is_some_and(|generation| generation > 0)
            && timing.bounds.timing_quality == TimingQuality::FreshSourceStart
            && timing.bounds.attach_sample == 0
    }
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn valid_bound_record_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    if bytes.len() != 32
        || !bytes.ends_with(b"+08:00")
        || !bytes[..26]
            .iter()
            .enumerate()
            .all(|(index, byte)| match index {
                4 | 7 => *byte == b'-',
                10 => *byte == b'T',
                13 | 16 => *byte == b':',
                19 => *byte == b'.',
                _ => byte.is_ascii_digit(),
            })
    {
        return false;
    }
    let number = |range: std::ops::Range<usize>| {
        bytes[range]
            .iter()
            .fold(0_u32, |value, byte| value * 10 + u32::from(*byte - b'0'))
    };
    let year = number(0..4);
    let days = match number(5..7) {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return false,
    };
    year != 0
        && (1..=days).contains(&number(8..10))
        && number(11..13) < 24
        && number(14..16) < 60
        && number(17..19) < 60
}

fn manifest_container(value: WavContainer) -> ManifestContainer {
    match value {
        WavContainer::Riff => ManifestContainer::Riff,
        WavContainer::Rf64 => ManifestContainer::Rf64,
    }
}

/// Holds an exclusive OS file lock while editing a manifest. The empty lock
/// file is retained; OS locks are released on crash or handle close.
pub struct ManifestStore {
    path: PathBuf,
    _lock: File,
    manifest: CaptureManifest,
    #[cfg(windows)]
    binding: Option<CaptureBinding>,
    #[cfg(windows)]
    registry_origin: Option<ReservationOrigin>,
    #[cfg(windows)]
    operator_stop: Option<OperatorStopCheckpoint>,
}

/// A read-only view of one validated reservation and its matching checkpoint.
/// These fields describe what the journal claims; they do not authorize a
/// business result, prove physical trigger timing, or grant file ownership.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservedRecoverySummary {
    pub request_id: String,
    pub audio_data_id: String,
    pub phase: ManifestPhase,
    pub expected_frames: u64,
    pub received_frames: u64,
    pub written_frames: u64,
    pub durable_frames: u64,
    pub header_durable: bool,
    pub audio_complete: bool,
    pub manifest_path: PathBuf,
    pub wav_path: PathBuf,
    pub failure: Option<String>,
    /// State of the current legacy row and the durable SQLite commit witness.
    /// This is independent of whether the WAV was reverified by this call.
    pub metadata_state: ReservedMetadataState,
    /// True only if this call reopened the original file identity and checked
    /// its header, length, and full recorded-prefix digest. This is evidence
    /// at that moment, not a retained file lock or future stability promise.
    pub wav_verified: bool,
    /// Only the journaled sample prefix matched. The current WAV header
    /// or length differs from that checkpoint.
    pub prefix_wav_verified: bool,
    /// A snapshot of the durable payload claim for an incomplete, uncommitted
    /// recording. Export independently verifies the exact original bytes.
    pub prefix_checkpoint: Option<DurablePayloadDigest>,
    /// The durable clean-stop receipt allows opening a temporary review.
    /// Opening still verifies the original WAV and its complete prefix digest.
    pub review_available: bool,
}

#[cfg(windows)]
#[derive(Debug)]
pub struct RecoverablePartialSummary {
    pub request_id: String,
    pub config_id: i64,
    pub config_name: String,
    pub record_date: String,
    pub durable_frames: u64,
    pub sample_rate: u32,
    pub eligible: bool,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservedMetadataState {
    NoRow,
    /// Equal current fields alone cannot attribute a row to this V2 request.
    UnattributedMatch,
    UnattributedConflict,
    /// SQLite records this request's commit, and a unique matching row is
    /// present now. The legacy table does not preserve row identity across
    /// external deletion and same-value reinsertion.
    CommittedPresent,
    CommittedMissing,
    CommittedConflict,
    WitnessMismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum JudgmentLabel {
    Ok,
    Ng,
}

impl JudgmentLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Ng => "NG",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentSource {
    Auto,
    Manual,
}

impl JudgmentSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommittedJudgment {
    pub audio_data_id: String,
    pub label: Option<String>,
    pub label_source: Option<String>,
}

#[cfg(windows)]
const JUDGMENT_SQL_WINDOW: Duration = Duration::from_millis(750);

impl ManifestStore {
    /// The directory must already be an absolute path. Initial installation is
    /// no-clobber, after serializing and syncing a same-directory temp file.
    pub fn create_new(directory: &Path, manifest: CaptureManifest) -> Result<Self, ManifestError> {
        manifest.validate()?;
        // Enforce the size/depth cap before cloning the manifest for WAV
        // validation, and before a caller may append the first audio sample.
        bounded_manifest_bytes(&manifest)?;
        if manifest.phase != ManifestPhase::Prepared {
            return Err(ManifestError::Invalid(
                "new manifest must be prepared".into(),
            ));
        }
        if manifest.timing.is_some_and(|timing| timing.approved) {
            return Err(ManifestError::Invalid(
                "new journal cannot start with pre-approved trigger timing".into(),
            ));
        }
        if !directory.is_absolute() {
            return Err(ManifestError::Invalid(
                "manifest directory must be absolute".into(),
            ));
        }
        fs::create_dir_all(directory).map_err(io_error)?;
        let path = directory.join(format!("{}{}", manifest.audio_data_id, MANIFEST_SUFFIX));
        if path == manifest.wav_path {
            return Err(ManifestError::Invalid(
                "journal and WAV paths must differ".into(),
            ));
        }
        let lock = lock_manifest(directory, &manifest.audio_data_id)?;
        if fs::symlink_metadata(&path).is_ok() {
            return Err(ManifestError::Conflict("manifest already exists".into()));
        }
        // The actor must exclusively create and sync the empty WAV first, then
        // hold off sample writes until this manifest has been installed.
        let mut empty_wav = manifest.clone();
        empty_wav.header_durable = true;
        validate_recorded_wav_header(&empty_wav)?;
        write_manifest(&path, &manifest, false)?;
        Ok(Self {
            path,
            _lock: lock,
            manifest,
            #[cfg(windows)]
            binding: None,
            #[cfg(windows)]
            registry_origin: None,
            #[cfg(windows)]
            operator_stop: None,
        })
    }

    /// Install the first bound checkpoint before the writer can accept samples.
    /// The same owner must retain the WAV and its pinned ancestors while
    /// updating this journal. The caller must exclude uncooperative writers
    /// in the recording directory.
    #[cfg(windows)]
    pub(crate) fn create_bound(
        reservation: &ReservationV2,
        registry_origin: ReservationOrigin,
        wav: &mut crate::anchored_wav::AnchoredWav,
    ) -> Result<Self, ManifestError> {
        let mut manifest = reservation.manifest.clone();
        let canonical_wav = wav.resolved_guid_path().to_owned();
        let directory = &reservation.resolved_guid_directory;
        if manifest.version != MANIFEST_VERSION
            || manifest.phase != ManifestPhase::Prepared
            || manifest.timing.is_some()
            || manifest.wav_path != wav.path()
            || canonical_wav.parent() != Some(directory.as_path())
            || &reservation.directory_identity != wav.directory_identity()
        {
            return Err(ManifestError::Conflict(
                "created WAV does not match the prepared reservation".into(),
            ));
        }
        let identity = wav.file_identity();
        let binding = CaptureBinding {
            request_id: reservation.request_id.clone(),
            reservation_sha256: sha2::Sha256::digest(&reservation.manifest_json).into(),
            logical_wav_path: std::mem::replace(&mut manifest.wav_path, canonical_wav),
            volume_serial: identity.volume_serial(),
            directory_file_id: *reservation.directory_identity.file_id(),
            wav_file_id: *identity.file_id(),
        };
        let mut empty = manifest.clone();
        empty.header_durable = true;
        validate_recorded_wav_header_reader(&empty, wav)?;
        let path = directory.join(format!("{}{}", manifest.audio_data_id, MANIFEST_SUFFIX));
        let lock = lock_manifest(directory, &manifest.audio_data_id)?;
        write_bound_manifest(&path, &manifest, &binding, false)?;
        Ok(Self {
            path,
            _lock: lock,
            manifest,
            binding: Some(binding),
            registry_origin: Some(registry_origin),
            operator_stop: None,
        })
    }

    pub fn open(path: &Path) -> Result<Self, ManifestError> {
        let (directory, id) = manifest_identity(path)?;
        let lock = lock_manifest(directory, id)?;
        let manifest = read_manifest(path)?;
        if manifest.audio_data_id != id {
            return Err(ManifestError::Invalid(
                "journal filename does not match audio_data_id".into(),
            ));
        }
        Ok(Self {
            path: path.to_owned(),
            _lock: lock,
            manifest,
            #[cfg(windows)]
            binding: None,
            #[cfg(windows)]
            registry_origin: None,
            #[cfg(windows)]
            operator_stop: None,
        })
    }

    /// Read a bound checkpoint by its registry reservation after a restart.
    /// This checks the journal and the observed directory against the stored
    /// reservation. It only reports evidence, without claiming or opening the
    /// WAV or authorizing a metadata commit.
    #[cfg(windows)]
    pub fn inspect_reserved(
        reservation: &crate::capture_registry_v2::ReservationV2,
    ) -> Result<CaptureManifest, ManifestError> {
        let (_, body) = Self::load_reserved_checkpoint(reservation)?;
        Ok(body.manifest)
    }

    /// Look up one reservation by exact request ID without issuing any permit,
    /// installing schema, or modifying a recording. The optional full-prefix
    /// check is blocking I/O and must be explicitly requested off the capture
    /// and RPC threads. The caller coordinates other processes and chooses the
    /// authoritative database; this result is evidence, not an ownership claim.
    /// `None` means no matching v2 receipt; a matching older v1 receipt is an
    /// explicit registry error rather than a silently upgraded reservation.
    #[cfg(windows)]
    pub fn lookup_reserved_read_only(
        database_path: &Path,
        request_id: &str,
        verify_wav: bool,
    ) -> Result<Option<ReservedRecoverySummary>, ManifestError> {
        Self::lookup_reserved_read_only_with_cancellation(
            database_path,
            request_id,
            verify_wav,
            || false,
        )
    }

    /// Look up the exact bound recording and yield between WAV reads when the
    /// caller revokes this work. The snapshot still ends before the PCM hash.
    #[cfg(windows)]
    pub fn lookup_reserved_read_only_with_cancellation(
        database_path: &Path,
        request_id: &str,
        verify_wav: bool,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<Option<ReservedRecoverySummary>, ManifestError> {
        let reservation = CaptureRegistryV2::lookup_read_only_with_cancellation(
            database_path,
            request_id,
            cancelled.clone(),
            |_, reservation| Ok::<_, ManifestError>(reservation),
        );
        check_verification_cancelled(&cancelled)?;
        let Some(reservation) = reservation? else {
            return Ok(None);
        };
        // A slow directory or journal must not keep a SQLite read lock
        // during capture reservation or publication on an older database.
        let (anchor, path) = Self::reserved_checkpoint_location(&reservation)?;
        let (body, checkpoint_id) = read_bound_review_checkpoint(&path, false)?;
        Self::validate_bound_reservation(&body.manifest, &body.binding, &reservation)?;
        check_verification_cancelled(&cancelled)?;
        let state = CaptureRegistryV2::lookup_read_only_with_cancellation(
            database_path,
            request_id,
            cancelled.clone(),
            |tx, current| -> Result<_, ManifestError> {
                check_verification_cancelled(&cancelled)?;
                if current != reservation {
                    return Err(ManifestError::Conflict("录音预留在核验期间变化".into()));
                }
                let witness = crate::capture_registry_v2::metadata_commit_witness(
                    tx,
                    &reservation.request_id,
                )?;
                reserved_metadata_state(tx, &body, witness)
            },
        );
        check_verification_cancelled(&cancelled)?;
        let metadata_state = state?
            .ok_or_else(|| ManifestError::Conflict("录音预留在核验期间消失".into()))?;
        let review_available = metadata_state == ReservedMetadataState::NoRow
            && body.has_original_operator_checkpoint(checkpoint_id)
            && partial_review_enabled(&body.manifest);
        let prefix_checkpoint = if metadata_state == ReservedMetadataState::NoRow {
            confirmed_prefix::recoverable_digest(&body.manifest)
        } else {
            None
        };
        // Use the same pinned WAV for either scope. A mismatching layout can
        // still contain the journaled sample prefix of an interrupted writer.
        let mut wav_verified = false;
        let mut prefix_wav_verified = false;
        if verify_wav {
            let mut wav = Self::open_reserved_checkpoint_audio(anchor, &body)?;
            check_verification_cancelled(&cancelled)?;
            if let Some(digest) = prefix_checkpoint.filter(|_| {
                validate_recorded_wav_header_reader(&body.manifest, &mut wav).is_err()
            }) {
                confirmed_prefix::copy_verified_payload(
                    &body.manifest,
                    digest,
                    &mut wav,
                    &mut io::sink(),
                    &cancelled,
                )?;
                prefix_wav_verified = true;
            } else {
                verify_wav_digest_reader_cancellable(
                    &body.manifest,
                    &mut wav,
                    &cancelled,
                    true,
                )?;
                wav_verified = true;
            }
        }
        let manifest = body.manifest;
        let manifest_path = manifest
            .wav_path
            .with_file_name(format!("{}{}", manifest.audio_data_id, MANIFEST_SUFFIX,));
        Ok(Some(ReservedRecoverySummary {
            request_id: body.binding.request_id,
            audio_data_id: manifest.audio_data_id,
            phase: manifest.phase,
            expected_frames: manifest.expected_frames,
            received_frames: manifest.received_frames,
            written_frames: manifest.written_frames,
            durable_frames: manifest.durable_frames,
            header_durable: manifest.header_durable,
            audio_complete: manifest.audio_complete,
            manifest_path,
            wav_path: manifest.wav_path,
            failure: manifest.failure,
            metadata_state,
            wav_verified,
            prefix_wav_verified,
            prefix_checkpoint,
            review_available,
        }))
    }

    /// Inspect a durable operator-stopped prefix without opening its WAV.
    /// Noneligible windows are preserved in the catalog for identification.
    #[cfg(windows)]
    pub fn inspect_recoverable_partial(
        database_path: &Path,
        request_id: &str,
        is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<Option<RecoverablePartialSummary>, ManifestError> {
        let Some(proof) =
            Self::load_recoverable_partial(database_path, request_id, false, is_cancelled)?
        else {
            return Ok(None);
        };
        let manifest = proof.manifest();
        let config_id = partial_config_id(manifest)
            .ok_or_else(|| ManifestError::Invalid("早停录音没有有效的冻结配置编号".into()))?;
        let config_name = manifest.config_snapshot["config_name"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(128)
            .collect();
        Ok(Some(RecoverablePartialSummary {
            request_id: proof.body.binding.request_id.clone(),
            config_id,
            config_name,
            record_date: manifest.legacy.record_date.chars().take(64).collect(),
            durable_frames: manifest.durable_frames,
            sample_rate: manifest.sample_rate,
            eligible: partial_review_enabled(manifest),
        }))
    }

    /// Rebuild read-only authority from the original operator terminal
    /// receipt. The caller verifies the WAV digest when opening the proof.
    #[cfg(windows)]
    pub fn recover_partial_for_review(
        database_path: &Path,
        request_id: &str,
        is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<Option<VerifiedPartialRecording>, ManifestError> {
        Ok(
            Self::load_recoverable_partial(database_path, request_id, true, is_cancelled)?
                .filter(|proof| partial_review_enabled(proof.manifest())),
        )
    }

    #[cfg(windows)]
    fn load_recoverable_partial(
        database_path: &Path,
        request_id: &str,
        check_aliases: bool,
        is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<Option<VerifiedPartialRecording>, ManifestError> {
        use crate::capture_registry_v2::RegistryV2Error;

        let lookup = CaptureRegistryV2::lookup_read_only_with_duration(
            database_path,
            request_id,
            if check_aliases {
                PARTIAL_OPEN_SQL_WINDOW
            } else {
                Duration::from_millis(50)
            },
            is_cancelled.clone(),
            |tx, reservation| -> Result<_, RegistryV2Error> {
                Ok(
                    recovered_partial_is_unlinked(tx, &reservation, check_aliases)
                        .map(|unlinked| unlinked.then_some(reservation)),
                )
            },
        );
        let reservation = match lookup {
            Ok(reservation) => reservation.transpose()?.flatten(),
            Err(error) if error.code == "LEGACY_RESERVATION" => return Ok(None),
            Err(error) if error.code == "INVALID_REGISTRY" => {
                return Err(ManifestError::Conflict(error.to_string()));
            }
            Err(error) => return Err(error.into()),
        };
        let Some(reservation) = reservation else {
            return Ok(None);
        };
        if is_cancelled() {
            return Err(ManifestError::Invalid("录音查询已取消".into()));
        }
        // The DB snapshot is gone before any directory or checkpoint I/O.
        let (_anchor, path) = Self::reserved_checkpoint_location(&reservation)?;
        let (body, observed) = read_bound_review_checkpoint(&path, true)?;
        if is_cancelled() {
            return Err(ManifestError::Invalid("录音查询已取消".into()));
        }
        Self::validate_bound_reservation(&body.manifest, &body.binding, &reservation)?;
        if body.operator_stop.is_none() {
            return Ok(None);
        }
        let checkpoint_id = observed
            .filter(|id| body.has_original_operator_checkpoint(Some(*id)))
            .ok_or_else(|| ManifestError::Conflict("早停录音的原始终态清单已变化".into()))?;
        Ok(Some(VerifiedPartialRecording {
            body,
            checkpoint_id,
        }))
    }

    /// Verify the last declared durable prefix against the original file ID,
    /// generated header and sample digest. This reads the entire prefix off the
    /// capture path. It leaves both files unchanged and cannot claim the WAV or
    /// authorize a business result. The read handle is released before return.
    #[cfg(windows)]
    pub fn verify_reserved_audio(
        reservation: &crate::capture_registry_v2::ReservationV2,
    ) -> Result<CaptureManifest, ManifestError> {
        let (anchor, body) = Self::load_reserved_checkpoint(reservation)?;
        Self::verify_reserved_checkpoint_audio(anchor, &body, &|| false)?;
        Ok(body.manifest)
    }

    #[cfg(windows)]
    fn verify_reserved_checkpoint_audio(
        anchor: crate::anchored_wav::AnchoredDirectory,
        body: &BoundManifestBody<CaptureBinding, CaptureManifest>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), ManifestError> {
        check_verification_cancelled(cancelled)?;
        let mut wav = Self::open_reserved_checkpoint_audio(anchor, body)?;
        verify_recorded_wav_digest_reader_cancellable(&body.manifest, &mut wav, cancelled)
    }

    /// Read the labels of a single witnessed recording on a short, read-only
    /// snapshot. Unknown legacy label values are returned verbatim.
    #[cfg(windows)]
    pub fn read_committed_judgment(
        database_path: &Path,
        request_id: &str,
    ) -> Result<CommittedJudgment, ManifestError> {
        let observed = CaptureRegistryV2::lookup_read_only_with_duration(
            database_path,
            request_id,
            JUDGMENT_SQL_WINDOW,
            || false,
            |tx, reservation| -> Result<_, ManifestError> {
                let (_anchor, body) = Self::committed_reserved_checkpoint(tx, &reservation)?;
                read_judgment_row(tx, &body.manifest)
            },
        )?;
        observed.ok_or_else(|| ManifestError::Conflict("recording reservation not found".into()))
    }

    /// Update only the two legacy label fields, with the same request, data
    /// ID, journal, and original WAV held through a single SQLite transaction.
    /// The caller authorizes the decision and coordinates storage and capture.
    /// Automatic judgments only initialize previously unlabeled rows.
    #[cfg(windows)]
    pub fn write_committed_judgment(
        database_path: &Path,
        request_id: &str,
        expected_audio_data_id: &str,
        label: JudgmentLabel,
        source: JudgmentSource,
    ) -> Result<CommittedJudgment, ManifestError> {
        type NoAnalysis =
            fn(&rusqlite::Transaction<'_>, &CaptureManifest) -> Result<(), ManifestError>;
        Self::write_post_analysis(
            database_path,
            request_id,
            expected_audio_data_id,
            Some((label, source)),
            None::<NoAnalysis>,
            None::<fn() -> bool>,
        )
    }

    /// Record the legacy AI receipt and any definitive automatic label in one
    /// transaction. The caller keeps the digest-verified source open and owns
    /// a short publication lease. Existing manual decisions keep precedence.
    #[cfg(windows)]
    pub fn write_committed_ai_analysis(
        database_path: &Path,
        request_id: &str,
        expected_audio_data_id: &str,
        label: Option<JudgmentLabel>,
        write_receipt: impl FnOnce(
            &rusqlite::Transaction<'_>,
            &CaptureManifest,
        ) -> Result<(), ManifestError>,
    ) -> Result<CommittedJudgment, ManifestError> {
        let write = |tx: &rusqlite::Transaction<'_>, manifest: &CaptureManifest| {
            if manifest.judgment_ai_required != Some(true) {
                return Err(ManifestError::Conflict(
                    "the saved recording did not require AI".into(),
                ));
            }
            write_receipt(tx, manifest)
        };
        Self::write_post_analysis(
            database_path,
            request_id,
            expected_audio_data_id,
            label.map(|label| (label, JudgmentSource::Auto)),
            Some(write),
            None::<fn() -> bool>,
        )
    }

    /// Save an execution receipt while the original verified recording is pinned.
    /// This short, cancellable transaction has no authority to change its label.
    #[cfg(windows)]
    pub fn write_committed_ai_receipt(
        database_path: &Path,
        request_id: &str,
        expected_audio_data_id: &str,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
        write_receipt: impl FnOnce(
            &rusqlite::Transaction<'_>,
            &CaptureManifest,
        ) -> Result<(), ManifestError>,
    ) -> Result<CommittedJudgment, ManifestError> {
        let write = |tx: &rusqlite::Transaction<'_>, manifest: &CaptureManifest| {
            if manifest.judgment_ai_required != Some(true) {
                return Err(ManifestError::Conflict(
                    "the saved recording did not require AI".into(),
                ));
            }
            write_receipt(tx, manifest)
        };
        Self::write_post_analysis(
            database_path,
            request_id,
            expected_audio_data_id,
            None,
            Some(write),
            Some(cancelled),
        )
    }

    #[cfg(windows)]
    fn write_post_analysis(
        database_path: &Path,
        request_id: &str,
        expected_audio_data_id: &str,
        judgment: Option<(JudgmentLabel, JudgmentSource)>,
        write_receipt: Option<
            impl FnOnce(&rusqlite::Transaction<'_>, &CaptureManifest) -> Result<(), ManifestError>,
        >,
        receipt_cancelled: Option<impl Fn() -> bool + Clone + Send + 'static>,
    ) -> Result<CommittedJudgment, ManifestError> {
        if !valid_id(request_id) || !valid_id(expected_audio_data_id) {
            return Err(ManifestError::Invalid(
                "invalid judgment recording ID".into(),
            ));
        }
        let receipt_only = receipt_cancelled.is_some();
        let cancelled = move || receipt_cancelled.as_ref().is_some_and(|cancel| cancel());
        check_verification_cancelled(&cancelled)?;
        let busy_timeout = Duration::from_millis(if receipt_only { 25 } else { 250 });
        let receipt_deadline = receipt_only.then(|| Instant::now() + Duration::from_millis(75));
        let mut connection = CaptureRegistryV2::open_existing_writer(database_path, busy_timeout)?;
        connection.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, 1024 * 1024);
        let deadline = receipt_deadline.unwrap_or_else(|| Instant::now() + JUDGMENT_SQL_WINDOW);
        let interrupt = cancelled.clone();
        connection.progress_handler(
            1000,
            Some(move || interrupt() || Instant::now() >= deadline),
        );
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(metadata_database_error)?;
        let reservation = crate::capture_registry_v2::reservation_for_commit(&tx, request_id)?;
        if reservation.manifest.audio_data_id != expected_audio_data_id {
            return Err(ManifestError::Conflict(
                "judgment request belongs to another audio data ID".into(),
            ));
        }
        let (anchor, body) = Self::committed_reserved_checkpoint(&tx, &reservation)?;
        let previous = read_judgment_row(&tx, &body.manifest)?;
        let change = judgment.filter(|(label, source)| {
            let unchanged = previous.label.as_deref() == Some(label.as_str())
                && previous.label_source.as_deref() == Some(source.as_str());
            !unchanged
                && (*source != JudgmentSource::Auto
                    || (previous.label.is_none() && previous.label_source.is_none()))
        });
        if change.is_none() && write_receipt.is_none() {
            return Ok(previous);
        }

        let mut wav = Self::open_reserved_checkpoint_audio(anchor, &body)?;
        // A replaced file is not interchangeable. Prior full verification
        // remains bound to the commit witness; only check its header here.
        validate_recorded_wav_header_reader(&body.manifest, &mut wav)?;

        if let Some(write_receipt) = write_receipt {
            check_verification_cancelled(&cancelled)?;
            write_receipt(&tx, &body.manifest)?;
        }
        let saved = if let Some((label, source)) = change {
            let mutation = crate::record_identity::record_mutation_baseline(&tx)
                .map_err(|(code, message)| ManifestError::Conflict(format!("{code}: {message}")))?;
            let changed = tx
                .execute(
                    "UPDATE OR ABORT main.audio_data_table SET labels=?3, label_source=?4
                 WHERE audio_data_id=?1 COLLATE BINARY AND file_path=?2 COLLATE BINARY
                 AND labels COLLATE BINARY IS ?5 AND label_source COLLATE BINARY IS ?6",
                    params![
                        expected_audio_data_id,
                        judgment_wav_path(&body.manifest)?,
                        label.as_str(),
                        source.as_str(),
                        previous.label,
                        previous.label_source
                    ],
                )
                .map_err(metadata_database_error)?;
            mutation
                .verify(changed)
                .map_err(|(code, message)| ManifestError::Conflict(format!("{code}: {message}")))?;
            let saved = read_judgment_row(&tx, &body.manifest)?;
            if saved.label.as_deref() != Some(label.as_str())
                || saved.label_source.as_deref() != Some(source.as_str())
            {
                return Err(ManifestError::Conflict(
                    "updated judgment differs from the requested label".into(),
                ));
            }
            saved
        } else {
            let saved = read_judgment_row(&tx, &body.manifest)?;
            if saved.label != previous.label || saved.label_source != previous.label_source {
                return Err(ManifestError::Conflict(
                    "AI receipt changed the existing judgment".into(),
                ));
            }
            saved
        };
        check_verification_cancelled(&cancelled)?;
        if receipt_only && Instant::now() >= deadline {
            return Err(ManifestError::Database(
                "AI 执行凭证写入超出时间预算".into(),
            ));
        }
        tx.commit()
            .map_err(|error| ManifestError::DatabaseCommitUncertain(error.to_string()))?;
        drop(wav);
        Ok(saved)
    }

    /// Verify the witnessed row and journal without opening the WAV. Deletion
    /// must compare the bound identities with its own locked handles.
    #[cfg(windows)]
    pub(crate) fn deletion_binding(
        tx: &rusqlite::Transaction<'_>,
        audio_data_id: &str,
        file_path: &str,
    ) -> Result<Option<DeletionBinding>, ManifestError> {
        let Some(reservation) =
            crate::capture_registry_v2::reservation_for_record(tx, audio_data_id, file_path)?
        else {
            return Ok(None);
        };
        let (_anchor, body) = Self::committed_reserved_checkpoint(tx, &reservation)?;
        let witness =
            crate::capture_registry_v2::metadata_commit_witness(tx, &reservation.request_id)?
                .ok_or_else(|| {
                    ManifestError::Conflict("recording commit witness is missing".into())
                })?;
        Ok(Some(DeletionBinding {
            manifest: body.manifest,
            witness,
            volume_serial: body.binding.volume_serial,
            directory_file_id: body.binding.directory_file_id,
            wav_file_id: body.binding.wav_file_id,
        }))
    }

    /// Keep the same identity-checked WAV handle open while rendering samples
    /// from a committed record. The commit witness already covers the original
    /// digest. Inspecting a bounded window does not rehash or update the record.
    #[cfg(windows)]
    pub(crate) fn open_committed_recording_audio(
        database_path: &Path,
        request_id: &str,
        is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<(CaptureManifest, crate::anchored_wav::AnchoredReadWav), ManifestError> {
        let observed = CaptureRegistryV2::lookup_read_only_with_cancellation(
            database_path,
            request_id,
            is_cancelled.clone(),
            |tx, reservation| -> Result<_, ManifestError> {
                if is_cancelled() {
                    return Err(ManifestError::Invalid(
                        "recording analysis cancelled".into(),
                    ));
                }
                Self::committed_reserved_checkpoint(tx, &reservation)
            },
        )?;
        let (anchor, body) = observed
            .ok_or_else(|| ManifestError::Invalid("recording reservation not found".into()))?;
        if is_cancelled() {
            return Err(ManifestError::Invalid(
                "recording analysis cancelled".into(),
            ));
        }
        let wav = Self::open_reserved_checkpoint_audio(anchor, &body)?;
        Ok((body.manifest, wav))
    }

    #[cfg(windows)]
    pub(crate) fn open_verified_partial_recording_audio(
        database_path: &Path,
        proof: &VerifiedPartialRecording,
        is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<crate::anchored_wav::AnchoredReadWav, ManifestError> {
        let request_id = &proof.body.binding.request_id;
        let reservation = CaptureRegistryV2::lookup_read_only_with_duration(
            database_path,
            request_id,
            PARTIAL_OPEN_SQL_WINDOW,
            is_cancelled.clone(),
            |tx, reservation| -> Result<_, ManifestError> {
                if !recovered_partial_is_unlinked(tx, &reservation, true)? {
                    return Err(ManifestError::Conflict("部分录音已有业务入库证据".into()));
                }
                Ok(reservation)
            },
        )?
        .ok_or_else(|| ManifestError::Conflict("部分录音缺少原预留请求".into()))?;
        if is_cancelled() {
            return Err(ManifestError::Invalid("录音分析已取消".into()));
        }

        // After leaving SQLite, reopen the same directory and the exact
        // terminal journal witnessed by the writer. No linked business row
        // grants authority for this read-only branch.
        let (anchor, path) = Self::reserved_checkpoint_location(&reservation)?;
        let (body, checkpoint_id) = read_bound_review_checkpoint(&path, true)?;
        if checkpoint_id != Some(proof.checkpoint_id)
            || body.manifest != proof.body.manifest
            || body.binding != proof.body.binding
            || body.operator_stop != proof.body.operator_stop
        {
            return Err(ManifestError::Conflict("部分录音的终态清单已变化".into()));
        }
        Self::validate_bound_reservation(&body.manifest, &body.binding, &reservation)?;
        if is_cancelled() {
            return Err(ManifestError::Invalid("录音分析已取消".into()));
        }
        Self::open_reserved_checkpoint_audio(anchor, &body)
    }

    /// Resolve a historical archive row by its business identity. The caller
    /// verifies the PCM digest after the short database snapshot ends.
    #[cfg(windows)]
    pub(crate) fn open_archived_recording_audio(
        database_path: &Path,
        audio_data_id: &str,
        file_path: &str,
        is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<Option<(CaptureManifest, crate::anchored_wav::AnchoredReadWav)>, ManifestError>
    {
        let reservation = CaptureRegistryV2::read_only_snapshot(
            database_path,
            Duration::from_millis(50),
            is_cancelled.clone(),
            |tx| -> Result<_, ManifestError> {
                Ok(crate::capture_registry_v2::reservation_for_record(
                    tx,
                    audio_data_id,
                    file_path,
                )?)
            },
        )?;
        let Some(reservation) = reservation else {
            return Ok(None);
        };
        if is_cancelled() {
            return Err(ManifestError::Invalid(
                "recording analysis cancelled".into(),
            ));
        }
        // Read the journal outside SQLite's read transaction, so a slow path
        // cannot keep SQLite locked while a new recording is being admitted.
        let (anchor, body) = Self::load_reserved_checkpoint(&reservation)?;
        if body.manifest.wav_path.to_str() != Some(file_path) {
            return Err(ManifestError::Conflict(
                "recording path changed after selecting the report".into(),
            ));
        }
        CaptureRegistryV2::read_only_snapshot(
            database_path,
            Duration::from_millis(50),
            is_cancelled.clone(),
            |tx| -> Result<_, ManifestError> {
                let witness = crate::capture_registry_v2::metadata_commit_witness(
                    tx,
                    &reservation.request_id,
                )?;
                if body.manifest.phase != ManifestPhase::MetadataCommitted
                    || reserved_metadata_state(tx, &body, witness)?
                        != ReservedMetadataState::CommittedPresent
                {
                    return Err(ManifestError::Conflict(
                        "recording metadata has not been confirmed".into(),
                    ));
                }
                Ok(())
            },
        )?;
        if is_cancelled() {
            return Err(ManifestError::Invalid(
                "recording analysis cancelled".into(),
            ));
        }
        let wav = Self::open_reserved_checkpoint_audio(anchor, &body)?;
        Ok(Some((body.manifest, wav)))
    }

    #[cfg(windows)]
    fn committed_reserved_checkpoint(
        tx: &rusqlite::Transaction<'_>,
        reservation: &ReservationV2,
    ) -> Result<
        (
            crate::anchored_wav::AnchoredDirectory,
            BoundManifestBody<CaptureBinding, CaptureManifest>,
        ),
        ManifestError,
    > {
        let (anchor, body) = Self::load_reserved_checkpoint(reservation)?;
        let witness =
            crate::capture_registry_v2::metadata_commit_witness(tx, &reservation.request_id)?;
        if body.manifest.phase != ManifestPhase::MetadataCommitted
            || reserved_metadata_state(tx, &body, witness)?
                != ReservedMetadataState::CommittedPresent
        {
            return Err(ManifestError::Conflict(
                "recording metadata has not been confirmed".into(),
            ));
        }
        Ok((anchor, body))
    }

    #[cfg(windows)]
    fn open_reserved_checkpoint_audio(
        anchor: crate::anchored_wav::AnchoredDirectory,
        body: &BoundManifestBody<CaptureBinding, CaptureManifest>,
    ) -> Result<crate::anchored_wav::AnchoredReadWav, ManifestError> {
        let leaf = body
            .manifest
            .wav_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| ManifestError::Invalid("bound WAV has no valid leaf name".into()))?;
        let wav = anchor
            .open_existing_wav(leaf, &body.binding.wav_file_id)
            .map_err(|error| ManifestError::Conflict(error.to_string()))?;
        if wav.resolved_guid_path() != body.manifest.wav_path {
            return Err(ManifestError::Conflict(
                "WAV resolved to a different bound path".into(),
            ));
        }
        Ok(wav)
    }

    #[cfg(windows)]
    fn load_reserved_checkpoint(
        reservation: &crate::capture_registry_v2::ReservationV2,
    ) -> Result<
        (
            crate::anchored_wav::AnchoredDirectory,
            BoundManifestBody<CaptureBinding, CaptureManifest>,
        ),
        ManifestError,
    > {
        let (anchor, path) = Self::reserved_checkpoint_location(reservation)?;
        let body = read_bound_manifest(&path)?;
        Self::validate_bound_reservation(&body.manifest, &body.binding, reservation)?;
        Ok((anchor, body))
    }

    #[cfg(windows)]
    fn reserved_checkpoint_location(
        reservation: &ReservationV2,
    ) -> Result<(crate::anchored_wav::AnchoredDirectory, PathBuf), ManifestError> {
        let directory = &reservation.resolved_guid_directory;
        let anchor = crate::anchored_wav::AnchoredDirectory::open_persisted(directory)
            .map_err(|error| ManifestError::Conflict(error.to_string()))?;
        if anchor.identity() != &reservation.directory_identity
            || anchor.resolved_guid_directory() != directory
            || !valid_id(&reservation.manifest.audio_data_id)
        {
            return Err(ManifestError::Conflict(
                "journal directory differs from the reservation".into(),
            ));
        }
        let path = directory.join(format!(
            "{}{}",
            reservation.manifest.audio_data_id, MANIFEST_SUFFIX
        ));
        Ok((anchor, path))
    }

    #[cfg(windows)]
    fn validate_bound_reservation(
        manifest: &CaptureManifest,
        binding: &CaptureBinding,
        reservation: &ReservationV2,
    ) -> Result<(), ManifestError> {
        let digest: [u8; 32] = sha2::Sha256::digest(&reservation.manifest_json).into();
        if binding.request_id != reservation.request_id
            || binding.reservation_sha256 != digest
            || binding.logical_wav_path != reservation.manifest.wav_path
            || binding.volume_serial != reservation.directory_identity.volume_serial()
            || &binding.directory_file_id != reservation.directory_identity.file_id()
            || manifest.wav_path.parent() != Some(reservation.resolved_guid_directory.as_path())
        {
            return Err(ManifestError::Conflict(
                "bound journal differs from the reservation".into(),
            ));
        }
        // Restore only fields advanced by the writer. Equality also checks the
        // snapshots, sample format, frame target and physical channel order.
        let mut prepared = manifest.clone();
        prepared.wav_path.clone_from(&binding.logical_wav_path);
        prepared.phase = ManifestPhase::Prepared;
        prepared.received_frames = 0;
        prepared.written_frames = 0;
        prepared.durable_frames = 0;
        prepared.header_durable = false;
        prepared.payload_digest = None;
        prepared.audio_complete = false;
        prepared.failure = None;
        prepared.timing = None;
        prepared.bound_record_date = None;
        if prepared != reservation.manifest {
            return Err(ManifestError::Conflict(
                "immutable recording facts differ from the reservation".into(),
            ));
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn snapshot(&self) -> &CaptureManifest {
        &self.manifest
    }

    /// Persist the immutable source timing as soon as the capture window is
    /// resolved. Repeating exactly the same bounds is safe after a restart.
    pub fn record_timing(&mut self, bounds: CaptureBounds) -> Result<(), ManifestError> {
        if self.manifest.version != MANIFEST_VERSION {
            return Err(ManifestError::Invalid(
                "candidate envelopes require their own generation-aware sample barrier".into(),
            ));
        }
        self.record_timing_inner(bounds, None)
    }

    /// Verify the declared envelope's source generation and sample coordinates
    /// before samples are appended. This stores no floating-point time and
    /// does not prove the supplied data came from that stream: production must
    /// use a trusted coordinator/owner handoff, not a caller-provided number.
    pub fn record_candidate_timing(
        &mut self,
        bounds: CaptureBounds,
        generation: u64,
    ) -> Result<(), ManifestError> {
        let coverage = self
            .manifest
            .candidate_coverage
            .as_ref()
            .filter(|_| self.manifest.version == CANDIDATE_MANIFEST_VERSION)
            .ok_or_else(|| ManifestError::Invalid("candidate coverage is unavailable".into()))?;
        if generation == 0 || coverage.stream_generation != generation {
            return Err(ManifestError::Invalid(
                "candidate stream generation differs".into(),
            ));
        }
        self.manifest.validate_timing_bounds(bounds)?;
        if self.manifest.phase != ManifestPhase::Prepared || self.manifest.received_frames != 0 {
            return Err(ManifestError::Invalid(
                "candidate barrier must precede audio data".into(),
            ));
        }
        let mut empty_wav = self.manifest.clone();
        empty_wav.header_durable = true;
        validate_recorded_wav_header(&empty_wav)?;
        self.ensure_current()
    }

    /// Install independently qualified evidence at the same durable boundary
    /// as the bounds, before samples. No current CPAL path supplies it. Only a
    /// trusted producer with a validated error budget may call this method.
    pub fn record_timing_with_evidence(
        &mut self,
        bounds: CaptureBounds,
        evidence: ClockEvidence,
    ) -> Result<(), ManifestError> {
        if self.manifest.version != MANIFEST_VERSION {
            return Err(ManifestError::Invalid(
                "candidate envelopes do not accept legacy clock approval evidence".into(),
            ));
        }
        self.record_timing_inner(bounds, Some(evidence))
    }

    fn record_timing_inner(
        &mut self,
        bounds: CaptureBounds,
        clock_evidence: Option<ClockEvidence>,
    ) -> Result<(), ManifestError> {
        self.manifest.validate_timing_bounds(bounds)?;
        if let Some(existing) = self.manifest.timing {
            return if existing.bounds == bounds && existing.clock_evidence == clock_evidence {
                self.ensure_current()
            } else {
                Err(ManifestError::Conflict(
                    "trigger timing is already recorded".into(),
                ))
            };
        }
        if self.manifest.phase != ManifestPhase::Prepared || self.manifest.received_frames != 0 {
            return Err(ManifestError::Invalid(
                "trigger timing must be recorded before audio data".into(),
            ));
        }
        #[cfg(windows)]
        let validate_by_path = self.binding.is_none();
        #[cfg(not(windows))]
        let validate_by_path = true;
        if validate_by_path {
            let mut empty_wav = self.manifest.clone();
            empty_wav.header_durable = true;
            validate_recorded_wav_header(&empty_wav)?;
        }
        // The bound writer validated its empty header on the same exclusively
        // owned handle during preparation and has not accepted samples yet.
        let mut next = self.manifest.clone();
        next.timing = Some(CaptureTiming {
            bounds,
            approved: false,
            clock_evidence,
            fresh_source_generation: None,
        });
        self.replace(next)
    }

    /// Explicitly approve only a reliable estimated capture clock within one
    /// frame of the requested trigger. This decision is journaled durably.
    pub fn approve_timing(&mut self) -> Result<(), ManifestError> {
        if self.manifest.version != MANIFEST_VERSION {
            return Err(ManifestError::Invalid(
                "candidate envelopes cannot be approved as a business window".into(),
            ));
        }
        let timing = self
            .manifest
            .timing
            .ok_or_else(|| ManifestError::Invalid("trigger timing has not been recorded".into()))?;
        if !self.manifest.timing_is_approvable(timing) {
            return Err(ManifestError::Invalid(
                "trigger timing is not eligible for automatic approval".into(),
            ));
        }
        if timing.approved {
            return self.ensure_current();
        }
        if matches!(
            self.manifest.phase,
            ManifestPhase::Partial | ManifestPhase::MetadataCommitted
        ) {
            return Err(ManifestError::Invalid(
                "cannot approve timing after a partial or committed recording".into(),
            ));
        }
        let mut next = self.manifest.clone();
        next.timing.as_mut().expect("timing exists").approved = true;
        self.replace(next)
    }

    /// Persist observed counts after WAV progress. Counts cannot move backward.
    pub fn checkpoint(&mut self, report: &WavReport) -> Result<(), ManifestError> {
        self.checkpoint_impl(report, None)
    }

    pub fn checkpoint_with_digest(
        &mut self,
        report: &WavReport,
        digest: DurablePayloadDigest,
    ) -> Result<(), ManifestError> {
        self.checkpoint_impl(report, Some(digest))
    }

    fn checkpoint_impl(
        &mut self,
        report: &WavReport,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<(), ManifestError> {
        if !matches!(
            self.manifest.phase,
            ManifestPhase::Prepared | ManifestPhase::Capturing | ManifestPhase::Partial
        ) {
            return Err(ManifestError::Invalid(
                "cannot checkpoint a finalized recording".into(),
            ));
        }
        if self.manifest.phase == ManifestPhase::Partial
            && report
                .error
                .as_deref()
                .is_some_and(|error| self.manifest.failure.as_deref() != Some(error))
        {
            return Err(ManifestError::Conflict(
                "partial recording already has a different failure reason".into(),
            ));
        }
        let mut next = self.updated_counts(report, digest)?;
        if report.error.is_some() {
            next.phase = ManifestPhase::Partial;
            next.failure = report.error.clone();
        } else if next.phase != ManifestPhase::Partial {
            next.phase = ManifestPhase::Capturing;
        }
        self.replace(next)
    }

    pub fn mark_partial(
        &mut self,
        report: &WavReport,
        reason: String,
    ) -> Result<(), ManifestError> {
        self.mark_partial_impl(report, reason, None)
    }

    pub fn mark_partial_with_digest(
        &mut self,
        report: &WavReport,
        reason: String,
        digest: DurablePayloadDigest,
    ) -> Result<(), ManifestError> {
        self.mark_partial_impl(report, reason, Some(digest))
    }

    /// Record a writer failure without replacing the last successfully
    /// published single-window checkpoint with counts from the failed write
    /// or its best-effort finalization. The saved header flag, counters and
    /// digest describe that historical checkpoint; the current WAV header and
    /// length must be checked independently before any use. In particular,
    /// a fault never promotes newer bytes to this checkpoint.
    pub(crate) fn mark_failure_preserving_checkpoint(
        &mut self,
        report: &WavReport,
        reason: String,
    ) -> Result<(), ManifestError> {
        let checkpoint = self.manifest.payload_digest.filter(|digest| {
            self.manifest.version == MANIFEST_VERSION
                && self.manifest.candidate_coverage.is_none()
                && matches!(self.manifest.phase, ManifestPhase::Capturing | ManifestPhase::Partial)
                && self.manifest.header_durable
                && digest.frames != 0
                && digest.frames == self.manifest.durable_frames
        });
        if checkpoint.is_none() {
            // Preserve the existing behavior for zero frames, unavailable
            // digests, uncheckpointed writes, and candidate envelopes.
            return self.mark_partial(report, reason);
        }
        if reason.trim().is_empty() || report.outcome != WavOutcome::Partial
            || report.error.is_none()
        {
            return Err(ManifestError::Invalid("writer failure requires a partial report and reason".into()));
        }
        if report.path != self.manifest.wav_path
            || report.expected_frames != self.manifest.expected_frames
            || report.received_frames < self.manifest.durable_frames
            || report.written_frames < self.manifest.durable_frames
            || report.durable_frames < self.manifest.durable_frames
        {
            return Err(ManifestError::Conflict("failed WAV no longer matches its prior checkpoint".into()));
        }
        if self.manifest.phase == ManifestPhase::Partial
            && self.manifest.failure.as_deref() != Some(reason.as_str())
        {
            return Err(ManifestError::Conflict("partial recording already has a different failure reason".into()));
        }
        let mut next = self.manifest.clone();
        next.phase = ManifestPhase::Partial;
        next.failure = Some(reason);
        next.audio_complete = false;
        self.replace(next)
    }

    fn mark_partial_impl(
        &mut self,
        report: &WavReport,
        reason: String,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<(), ManifestError> {
        let next = self.partial_checkpoint(report, reason, digest)?;
        self.replace(next)
    }

    #[cfg(windows)]
    pub(crate) fn mark_operator_partial(
        &mut self,
        report: &WavReport,
        reason: String,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<(), ManifestError> {
        if self.manifest.phase == ManifestPhase::Partial {
            return Err(ManifestError::Conflict(
                "a prior partial checkpoint cannot be enrolled".into(),
            ));
        }
        let next = self.partial_checkpoint(report, reason, digest)?;
        let Some(binding) = self
            .binding
            .as_ref()
            .filter(|_| settled_partial_prefix(&next))
        else {
            return self.replace(next);
        };
        next.validate()?;
        self.ensure_current()?;
        let stop = write_bound_manifest_inner(&self.path, &next, binding, true, true)?;
        self.manifest = next;
        self.operator_stop = stop;
        Ok(())
    }

    fn partial_checkpoint(
        &self,
        report: &WavReport,
        reason: String,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<CaptureManifest, ManifestError> {
        if reason.trim().is_empty()
            || matches!(
                self.manifest.phase,
                ManifestPhase::AudioDurable
                    | ManifestPhase::EnvelopeDurable
                    | ManifestPhase::MetadataCommitted
            )
        {
            return Err(ManifestError::Invalid(
                "partial recording needs a reason and cannot replace a finalized record".into(),
            ));
        }
        if report.outcome != WavOutcome::Partial {
            return Err(ManifestError::Invalid(
                "WAV has not been finalized as partial".into(),
            ));
        }
        if self.manifest.phase == ManifestPhase::Partial
            && self.manifest.failure.as_deref() != Some(reason.as_str())
        {
            return Err(ManifestError::Conflict(
                "partial recording already has a different failure reason".into(),
            ));
        }
        let mut next = self.updated_counts(report, digest)?;
        next.phase = ManifestPhase::Partial;
        next.failure = Some(reason);
        next.audio_complete = false;
        Ok(next)
    }

    pub fn mark_audio_durable(&mut self, report: &WavReport) -> Result<(), ManifestError> {
        self.mark_audio_durable_impl(report, None)
    }

    pub fn mark_audio_durable_with_digest(
        &mut self,
        report: &WavReport,
        digest: DurablePayloadDigest,
    ) -> Result<(), ManifestError> {
        self.mark_audio_durable_impl(report, Some(digest))
    }

    fn mark_audio_durable_impl(
        &mut self,
        report: &WavReport,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<(), ManifestError> {
        if matches!(
            self.manifest.phase,
            ManifestPhase::Partial | ManifestPhase::MetadataCommitted
        ) {
            return Err(ManifestError::Invalid(
                "partial or committed recording cannot become complete".into(),
            ));
        }
        if report.outcome != WavOutcome::Complete
            || report.error.is_some()
            || !report.header_durable
        {
            return Err(ManifestError::Invalid(
                "WAV has not been completely synced".into(),
            ));
        }
        if matches!(
            self.manifest.phase,
            ManifestPhase::AudioDurable | ManifestPhase::EnvelopeDurable
        ) {
            let same = report.path == self.manifest.wav_path
                && report.expected_frames == self.manifest.expected_frames
                && report.received_frames == self.manifest.received_frames
                && report.written_frames == self.manifest.written_frames
                && report.durable_frames == self.manifest.durable_frames
                && report.header_durable == self.manifest.header_durable
                && digest == self.manifest.payload_digest;
            if !same {
                return Err(ManifestError::Conflict(
                    "finalized WAV report or digest changed".into(),
                ));
            }
            return self.ensure_current();
        }
        let mut next = self.updated_counts(report, digest)?;
        if self.manifest.version == CANDIDATE_MANIFEST_VERSION {
            next.phase = ManifestPhase::EnvelopeDurable;
            next.audio_complete = false;
        } else {
            next.phase = ManifestPhase::AudioDurable;
            next.audio_complete = true;
        }
        next.failure = None;
        self.replace(next)
    }

    fn updated_counts(
        &self,
        report: &WavReport,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<CaptureManifest, ManifestError> {
        if report.path != self.manifest.wav_path
            || report.expected_frames != self.manifest.expected_frames
        {
            return Err(ManifestError::Conflict(
                "WAV path or target does not match journal".into(),
            ));
        }
        if report.received_frames < self.manifest.received_frames
            || report.written_frames < self.manifest.written_frames
            || report.durable_frames < self.manifest.durable_frames
        {
            return Err(ManifestError::Invalid(
                "frame counts cannot move backward".into(),
            ));
        }
        let mut next = self.manifest.clone();
        next.received_frames = report.received_frames;
        next.written_frames = report.written_frames;
        next.durable_frames = report.durable_frames;
        next.header_durable = report.header_durable;
        if let Some(digest) = digest {
            if !report.header_durable
                || report.error.is_some()
                || digest.frames != report.durable_frames
            {
                return Err(ManifestError::Invalid(
                    "WAV digest does not match a confirmed durable prefix".into(),
                ));
            }
            if next
                .payload_digest
                .is_some_and(|old| old.frames == digest.frames && old.sha256 != digest.sha256)
            {
                return Err(ManifestError::Conflict(
                    "durable WAV prefix digest changed at the same frame count".into(),
                ));
            }
            next.payload_digest = Some(digest);
        } else if !report.header_durable
            || report.error.is_some()
            || next
                .payload_digest
                .is_some_and(|old| old.frames != report.durable_frames)
        {
            next.payload_digest = None;
        }
        Ok(next)
    }

    fn replace(&mut self, next: CaptureManifest) -> Result<(), ManifestError> {
        next.validate()?;
        self.ensure_current()?;
        #[cfg(windows)]
        if self.operator_stop.is_some() {
            return if next == self.manifest {
                Ok(())
            } else {
                Err(ManifestError::Conflict(
                    "operator-stop checkpoint is already terminal".into(),
                ))
            };
        }
        #[cfg(windows)]
        if let Some(binding) = &self.binding {
            write_bound_manifest(&self.path, &next, binding, true)?;
            self.manifest = next;
            return Ok(());
        }
        write_manifest(&self.path, &next, true)?;
        self.manifest = next;
        Ok(())
    }

    fn ensure_current(&self) -> Result<(), ManifestError> {
        #[cfg(windows)]
        if let Some(binding) = &self.binding {
            let current = read_bound_manifest(&self.path).map_err(|error| match error {
                ManifestError::ReadBlocked { .. } => error,
                error => ManifestError::Conflict(format!("bound journal changed while locked: {error}")),
            })?;
            if current.manifest != self.manifest
                || &current.binding != binding
                || current.operator_stop != self.operator_stop
            {
                return Err(ManifestError::Conflict(
                    "bound journal changed while locked".into(),
                ));
            }
            return Ok(());
        }
        let current = read_manifest(&self.path).map_err(|error| {
            ManifestError::Conflict(format!(
                "journal changed or disappeared while locked: {error}"
            ))
        })?;
        if current != self.manifest {
            return Err(ManifestError::Conflict(
                "journal changed while locked".into(),
            ));
        }
        Ok(())
    }

    /// Commit the existing legacy audio table idempotently. Existing rows are
    /// compared; neither ID nor path conflicts ever cause an update/overwrite.
    /// The writer must have exited. This blocking operation reads the entire
    /// payload and compares the persisted writer digest, so it must run away
    /// from time-critical capture. This proves neither waveform correctness
    /// nor ownership, and this prototype still
    /// requires production directory and database arbitration before RPC use.
    pub fn commit_metadata(
        &mut self,
        connection: &mut Connection,
    ) -> Result<MetadataCommit, ManifestError> {
        #[cfg(windows)]
        if self.binding.is_some() {
            return Err(ManifestError::Invalid(
                "bound WAV requires its original live writer and reservation registry".into(),
            ));
        }
        self.require_metadata_ready()?;
        // Hold the validated file open until after the database transaction.
        let _validated_wav = open_complete_wav_for_commit(&self.manifest)?;
        self.commit_verified_metadata(connection, SystemTime::now, None)
    }

    /// Preserve uninterrupted ownership of the journal, input file and its
    /// ancestors through the commit. The registry keeps the same SQLite
    /// connection that originally reserved this WAV. Never run on capture.
    #[cfg(windows)]
    pub(crate) fn commit_bound_metadata(
        &mut self,
        wav: &mut crate::anchored_wav::AnchoredWav,
        registry: &mut CaptureRegistryV2,
    ) -> Result<MetadataCommit, ManifestError> {
        self.commit_bound_metadata_with_clock(wav, registry, SystemTime::now)
    }

    #[cfg(windows)]
    fn commit_bound_metadata_with_clock(
        &mut self,
        wav: &mut crate::anchored_wav::AnchoredWav,
        registry: &mut CaptureRegistryV2,
        read_clock: impl FnOnce() -> SystemTime,
    ) -> Result<MetadataCommit, ManifestError> {
        self.require_metadata_ready()?;
        let origin = self
            .registry_origin
            .as_ref()
            .ok_or_else(|| ManifestError::Invalid("missing live reservation owner".into()))?;
        let connection = registry
            .connection_for(origin)
            .map_err(|error| ManifestError::Database(error.to_string()))?;
        self.verify_bound_audio(wav)?;
        self.commit_verified_metadata(connection, read_clock, None)
    }

    #[cfg(windows)]
    pub(crate) fn commit_fresh_source_metadata(
        &mut self,
        wav: &mut crate::anchored_wav::AnchoredWav,
        registry: &mut CaptureRegistryV2,
        completion: &crate::capture_worker::FreshSourceCompletion,
    ) -> Result<MetadataCommit, FreshSourceCommitError> {
        let Some(timing) = self.manifest.timing else {
            return Err(ManifestError::Invalid(
                "fresh source timing is unavailable".into(),
            ).into());
        };
        let generation = completion.generation();
        let approved = CaptureTiming {
            fresh_source_generation: Some(generation),
            approved: true,
            ..timing
        };
        if timing.bounds != completion.bounds()
            || !self.manifest.is_approved_fresh_source(approved)
            || timing
                .fresh_source_generation
                .is_some_and(|recorded| recorded != generation)
        {
            return Err(ManifestError::Conflict(
                "fresh source completion differs from the bound journal".into(),
            ).into());
        }
        let origin = self
            .registry_origin
            .as_ref()
            .ok_or_else(|| ManifestError::Invalid("missing live reservation owner".into()))?;
        let connection = registry
            .connection_for(origin)
            .map_err(|error| ManifestError::Database(error.to_string()))?;
        self.verify_bound_audio(wav)
            .map_err(FreshSourceCommitError::AudioVerification)?;
        self.commit_verified_metadata(connection, SystemTime::now, Some(approved))
            .map_err(FreshSourceCommitError::Metadata)
    }

    /// Verify the synchronized terminal audio through the held file. Partial
    /// recordings can be verified for recovery, independently of timing.
    #[cfg(windows)]
    pub(crate) fn verify_bound_audio(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
    ) -> Result<(), ManifestError> {
        self.verify_bound_audio_with(wav, verify_recorded_wav_digest_reader)
    }

    /// Verify the last published payload checkpoint through the original held
    /// WAV, independently of its current header and any later bytes. Only the
    /// overlap with the separately retained live tail is sent to `overlap`.
    /// Neither the result nor a matching overlap authorizes completion/commit.
    #[cfg(windows)]
    pub(crate) fn verify_bound_failed_prefix(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
        tail_start: u64,
        tail_end: u64,
        overlap: &mut dyn Write,
    ) -> Result<u64, ManifestError> {
        let digest = confirmed_prefix::recoverable_digest(&self.manifest)
            .ok_or_else(|| ManifestError::Invalid("没有可独立核验的已同步 WAV 前缀".into()))?;
        if tail_start > digest.frames || digest.frames > tail_end
            || tail_end > self.manifest.expected_frames
        {
            return Err(ManifestError::Invalid("保全片段未覆盖 WAV 前缀边界".into()));
        }
        self.verify_bound_failed_checkpoint_stream(wav, digest, tail_start, overlap)
    }

    /// Verify only the last published positive checkpoint, without asserting
    /// an overlap with any separately saved sample range. The current WAV
    /// header and any bytes after this checkpoint remain unverified.
    #[cfg(windows)]
    pub(crate) fn verify_bound_failed_checkpoint(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
    ) -> Result<u64, ManifestError> {
        let digest = confirmed_prefix::recoverable_digest(&self.manifest)
            .ok_or_else(|| ManifestError::Invalid("没有可独立核验的已同步 WAV 前缀".into()))?;
        // The existing streaming primitive hashes the whole prefix and can
        // forward its bytes. Discarding them from frame zero asserts no
        // relation to any diagnostic fragment or uncertain input coordinate.
        self.verify_bound_failed_checkpoint_stream(wav, digest, 0, &mut io::sink())
    }

    #[cfg(windows)]
    fn verify_bound_failed_checkpoint_stream(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
        digest: DurablePayloadDigest,
        overlap_start: u64,
        overlap: &mut dyn Write,
    ) -> Result<u64, ManifestError> {
        let binding = self.binding.as_ref()
            .ok_or_else(|| ManifestError::Invalid("缺少原始 WAV 绑定".into()))?;
        if self.operator_stop.is_some()
            || wav.resolved_guid_path() != self.manifest.wav_path
            || wav.path() != binding.logical_wav_path
            || wav.file_identity().volume_serial() != binding.volume_serial
            || wav.directory_identity().file_id() != &binding.directory_file_id
            || wav.file_identity().file_id() != &binding.wav_file_id
        {
            return Err(ManifestError::Conflict("原始 WAV 或清单绑定不匹配".into()));
        }

        self.with_pinned_bound_checkpoint(|| {
            with_restored_wav_position(wav, |source| {
                confirmed_prefix::verify_prefix_with_overlap(
                    &self.manifest, digest, source, overlap_start, overlap, &|| false,
                )
            })?;
            Ok(digest.frames)
        })
    }

    /// Keep one checkpoint handle alive throughout the WAV read. An identical
    /// body on this held object is required before and after; the file identity
    /// is checked on that same handle. The caller must keep the bound WAV alive.
    #[cfg(windows)]
    fn with_pinned_bound_checkpoint<T>(
        &self, verify_wav: impl FnOnce() -> Result<T, ManifestError>,
    ) -> Result<T, ManifestError> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

        let binding = self.binding.as_ref()
            .ok_or_else(|| ManifestError::Invalid("缺少原始 WAV 绑定".into()))?;
        let mut checkpoint = OpenOptions::new().read(true)
            .share_mode(FILE_SHARE_READ).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.path).map_err(read_io_error)?;
        let identity = manifest_file_id(&checkpoint, binding.volume_serial)
            .ok_or_else(|| ManifestError::Conflict("无法确认原始清单文件身份".into()))?;
        let expected_manifest = bounded_manifest_bytes(&self.manifest)?;
        let verify_checkpoint = |file: &mut File| -> Result<(), ManifestError> {
            file.seek(SeekFrom::Start(0)).map_err(read_io_error)?;
            let body = parse_bound_manifest_file(&self.path, file)?;
            if body.binding != *binding || body.operator_stop != self.operator_stop
                || bounded_manifest_bytes(&body.manifest)? != expected_manifest
                || manifest_file_id(file, binding.volume_serial) != Some(identity)
            {
                return Err(ManifestError::Conflict("原始清单或文件身份已变化".into()));
            }
            Ok(())
        };
        verify_checkpoint(&mut checkpoint)?;
        self.ensure_current()?;
        let result = verify_wav()?;
        verify_checkpoint(&mut checkpoint)?;
        self.ensure_current()?;
        Ok(result)
    }

    /// Verify a positive, fully synchronized normal Partial WAV against its
    /// bound manifest while both original file objects are held. This proves
    /// preservation of the file only; it does not grant a raw-batch handoff or
    /// assert a complete business recording.
    #[cfg(windows)]
    pub(crate) fn verify_bound_normal_partial(
        &self, wav: &mut crate::anchored_wav::AnchoredWav,
    ) -> Result<u64, ManifestError> {
        let manifest = &self.manifest;
        if manifest.phase != ManifestPhase::Partial || manifest.audio_complete
            || manifest.durable_frames == 0
            || manifest.received_frames != manifest.durable_frames
            || manifest.written_frames != manifest.durable_frames
            || self.operator_stop.is_some()
        {
            return Err(ManifestError::Invalid("原 WAV 不是可核验的非空终态部分录音".into()));
        }
        self.with_pinned_bound_checkpoint(|| {
            self.verify_bound_audio_payload(wav, verify_recorded_wav_digest_reader)?;
            Ok(manifest.durable_frames)
        })
    }

    /// Verify an ordinary terminal Partial and compare its overlap with a
    /// separately retained live tail. Unlike the failed-writer path, the
    /// terminal WAV must have an exact generated header and length. Read and
    /// hash its payload once while forwarding only [tail_start, durable).
    /// A caller must discard sink output unless this entire call succeeds.
    #[cfg(windows)]
    pub(crate) fn verify_bound_normal_partial_with_overlap(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
        tail_start: u64,
        tail_end: u64,
        overlap: &mut dyn Write,
    ) -> Result<u64, ManifestError> {
        let manifest = &self.manifest;
        if manifest.phase != ManifestPhase::Partial || manifest.audio_complete
            || manifest.durable_frames == 0
            || manifest.received_frames != manifest.durable_frames
            || manifest.written_frames != manifest.durable_frames
            || self.operator_stop.is_some()
        {
            return Err(ManifestError::Invalid("原 WAV 不是可核验的非空终态部分录音".into()));
        }
        let digest = confirmed_prefix::recoverable_digest(manifest)
            .ok_or_else(|| ManifestError::Invalid("没有可独立核验的已同步 WAV 前缀".into()))?;
        if tail_start > digest.frames || digest.frames > tail_end || tail_end > manifest.expected_frames {
            return Err(ManifestError::Invalid("保全片段未覆盖 WAV 前缀边界".into()));
        }
        self.with_pinned_bound_checkpoint(|| {
            self.verify_bound_audio_payload(wav, |manifest, source| {
                with_restored_wav_position(source, |source| {
                    // This generated-WAV check validates every RIFF/RF64,
                    // float32, fact, rate, geometry and length field before
                    // the single streaming payload hash and overlap read.
                    let expected_len = validate_recorded_wav_header_inner(manifest, source)?;
                    confirmed_prefix::verify_prefix_with_overlap(
                        manifest, digest, source, tail_start, overlap, &|| false,
                    )?;
                    if source.seek(SeekFrom::End(0)).map_err(io_error)? != expected_len {
                        return Err(ManifestError::Invalid("WAV length changed while reading the payload".into()));
                    }
                    Ok(())
                })
            })?;
            Ok(digest.frames)
        })
    }

    /// Called only after the original writer confirmed a deliberate zero-frame
    /// finish. This verifies preservation without making the WAV analyzable.
    #[cfg(windows)]
    pub(crate) fn verify_bound_empty_failure(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
    ) -> Result<(), ManifestError> {
        self.verify_bound_audio_with(wav, verify_empty_failure_wav_reader)
    }

    /// Empty normal Partial evidence for a stopped raw-input handoff. The
    /// checkpoint and its file identity remain pinned before, during, and
    /// after reading the original WAV. This neither supplies trigger timing nor
    /// turns the raw samples into an attributable recording window.
    #[cfg(windows)]
    pub(crate) fn verify_bound_empty_partial_for_raw_handoff(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
    ) -> Result<(), ManifestError> {
        if self.operator_stop.is_some() {
            return Err(ManifestError::Invalid("主动停止凭据不能作为原始输入故障交接".into()));
        }
        self.with_pinned_bound_checkpoint(|| {
            self.verify_bound_audio_payload(wav, verify_empty_failure_wav_reader)
        })
    }

    #[cfg(windows)]
    fn verify_bound_audio_with(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
        verify: impl FnOnce(
            &CaptureManifest,
            &mut crate::anchored_wav::AnchoredWav,
        ) -> Result<(), ManifestError>,
    ) -> Result<(), ManifestError> {
        self.verify_bound_audio_payload(wav, verify)?;
        self.ensure_current()
    }

    #[cfg(windows)]
    pub(crate) fn verify_bound_partial_for_review(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
    ) -> Result<Option<VerifiedPartialRecording>, ManifestError> {
        let manifest = &self.manifest;
        // The caller separately proves the authorized user-stop origin.
        // Other native or writer failures remain recovery evidence only.
        if !settled_partial_prefix(manifest)
            || (self.operator_stop.is_none()
                && manifest.failure.as_deref() != Some(CLEAN_PARTIAL_REASON))
        {
            self.verify_bound_audio(wav)?;
            return Ok(None);
        }

        self.verify_bound_audio_payload(wav, verify_recorded_wav_digest_reader)?;
        // This substitutes for ensure_current's read, adding the actual
        // checkpoint file identity from the same handle that supplied the body.
        let (body, checkpoint_id) = read_bound_review_checkpoint(&self.path, false)?;
        if body.manifest != self.manifest
            || Some(&body.binding) != self.binding.as_ref()
            || body.operator_stop != self.operator_stop
        {
            return Err(ManifestError::Conflict("部分录音的终态清单已变化".into()));
        }
        if body.operator_stop.is_some() && !body.has_original_operator_checkpoint(checkpoint_id) {
            return Ok(None);
        }
        Ok(checkpoint_id.map(|checkpoint_id| VerifiedPartialRecording {
            body,
            checkpoint_id,
        }))
    }

    #[cfg(windows)]
    fn verify_bound_audio_payload(
        &self,
        wav: &mut crate::anchored_wav::AnchoredWav,
        verify: impl FnOnce(
            &CaptureManifest,
            &mut crate::anchored_wav::AnchoredWav,
        ) -> Result<(), ManifestError>,
    ) -> Result<(), ManifestError> {
        if !matches!(
            self.manifest.phase,
            ManifestPhase::AudioDurable | ManifestPhase::MetadataCommitted | ManifestPhase::Partial
        ) {
            return Err(ManifestError::Invalid(
                "bound audio has no terminal checkpoint".into(),
            ));
        }
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| ManifestError::Invalid("missing durable WAV binding".into()))?;
        if wav.resolved_guid_path() != self.manifest.wav_path
            || wav.path() != binding.logical_wav_path
            || wav.file_identity().volume_serial() != binding.volume_serial
            || wav.directory_identity().file_id() != &binding.directory_file_id
            || wav.file_identity().file_id() != &binding.wav_file_id
        {
            return Err(ManifestError::Conflict(
                "held WAV does not match its durable binding".into(),
            ));
        }
        verify(&self.manifest, wav)
    }

    fn require_metadata_ready(&self) -> Result<(), ManifestError> {
        self.ensure_current()?;
        validate_metadata_ready(&self.manifest)
    }

    fn commit_verified_metadata(
        &mut self,
        connection: &mut Connection,
        read_clock: impl FnOnce() -> SystemTime,
        fresh_approval: Option<CaptureTiming>,
    ) -> Result<MetadataCommit, ManifestError> {
        #[cfg(not(windows))]
        let _ = (read_clock, fresh_approval);
        let expected = expected_metadata_row(&self.manifest)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ManifestError::Database(e.to_string()))?;
        let before_count: i64 = transaction
            .query_row("SELECT count(*) FROM main.audio_data_table", [], |row| {
                row.get(0)
            })
            .map_err(|e| ManifestError::Database(e.to_string()))?;
        let id_count: i64 = transaction
            .query_row(
                "SELECT count(*) FROM main.audio_data_table WHERE audio_data_id = ?1 COLLATE NOCASE",
                [&self.manifest.audio_data_id],
                |row| row.get(0),
            )
            .map_err(|e| ManifestError::Database(e.to_string()))?;
        if id_count > 1 {
            return Err(ManifestError::Conflict(
                "audio_data_id matches multiple legacy rows".into(),
            ));
        }
        let existing = metadata_row(&transaction, &self.manifest.audio_data_id)
            .map_err(metadata_database_error)?;
        if existing.is_none() {
            if self.manifest.phase == ManifestPhase::MetadataCommitted {
                return Err(ManifestError::Conflict(
                    "previously committed recording is missing from the legacy database".into(),
                ));
            }
            let path_owner: Option<String> = transaction.query_row(
                "SELECT audio_data_id FROM main.audio_data_table WHERE file_path = ?1 COLLATE NOCASE LIMIT 1",
                [&expected.file_path], |row| row.get(0),
            ).optional().map_err(|e| ManifestError::Database(e.to_string()))?;
            if path_owner.is_some() {
                return Err(ManifestError::Conflict(
                    "WAV path is already indexed by another recording".into(),
                ));
            }
        }
        #[cfg(windows)]
        let (expected, witness) = if let Some(binding) = self.binding.clone() {
            let reservation = crate::capture_registry_v2::reservation_for_commit(
                &transaction,
                &binding.request_id,
            )
            .map_err(|error| ManifestError::Database(error.to_string()))?;
            Self::validate_bound_reservation(&self.manifest, &binding, &reservation)?;
            let prior_witness = crate::capture_registry_v2::metadata_commit_witness(
                &transaction,
                &binding.request_id,
            )?;
            match (prior_witness.is_some(), existing.is_some()) {
                (true, false) => {
                    return Err(ManifestError::Conflict(
                        "previously witnessed recording is missing from the legacy database".into(),
                    ))
                }
                (false, true) => {
                    return Err(ManifestError::Conflict(
                        "legacy recording exists without this request's commit witness".into(),
                    ))
                }
                _ => {}
            }
            let timing = fresh_approval.or(self.manifest.timing);
            if prior_witness.is_some() && timing != self.manifest.timing {
                return Err(ManifestError::Conflict(
                    "cannot change witnessed fresh source approval".into(),
                ));
            }
            if let Some(generation) = timing.and_then(|timing| timing.fresh_source_generation) {
                verify_fresh_source_generation(&transaction, &binding.request_id, generation)?;
            }
            let mut expected = expected;
            let mut creation_date = self.manifest.bound_record_date.clone();
            if prior_witness.is_none() && creation_date.is_none() {
                // Hold the write transaction across date publication so an
                // unattributed row cannot appear between inspection and INSERT.
                let (date, micros) =
                    crate::wall_clock::timestamp_parts(&transaction, read_clock(), 8 * 60 * 60)
                        .map_err(ManifestError::Invalid)?;
                let record_date = format!("{date}.{micros:06}+08:00");
                creation_date = Some(record_date.clone());
                expected.record_date = record_date;
            }
            if timing != self.manifest.timing || creation_date != self.manifest.bound_record_date {
                let mut next = self.manifest.clone();
                next.timing = timing;
                next.bound_record_date = creation_date;
                self.replace(next)?;
            }
            let digest = metadata_witness_digest(&self.manifest, &binding, &expected)?;
            if prior_witness.is_some_and(|prior| prior != digest) {
                return Err(ManifestError::Conflict(
                    "capture metadata witness differs from the verified recording".into(),
                ));
            }
            (
                expected,
                Some((binding.request_id, digest, prior_witness.is_some())),
            )
        } else {
            (expected, None)
        };
        let wav_path = &expected.file_path;
        let outcome = if let Some(row) = existing {
            if row != expected {
                return Err(ManifestError::Conflict(
                    "audio_data_id already exists with different metadata".into(),
                ));
            }
            let references: i64 = transaction
                .query_row(
                    "SELECT count(*) FROM main.audio_data_table WHERE file_path = ?1 COLLATE NOCASE",
                    [wav_path],
                    |row| row.get(0),
                )
                .map_err(|e| ManifestError::Database(e.to_string()))?;
            if references != 1 {
                return Err(ManifestError::Conflict(
                    "WAV path is referenced by multiple legacy rows".into(),
                ));
            }
            MetadataCommit::AlreadyPresent
        } else {
            let mutation = crate::record_identity::record_mutation_baseline(&transaction)
                .map_err(|(code, message)| ManifestError::Conflict(format!("{code}: {message}")))?;
            let changed = transaction.execute(
                "INSERT INTO main.audio_data_table (audio_data_id, file_path, product_model, sample_rate, record_date, labels, label_source, barcode, analyse_config, config_content) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7, ?8)",
                params![self.manifest.audio_data_id, expected.file_path, expected.product_model, expected.sample_rate,
                    expected.record_date, expected.barcode, expected.analyse_config, expected.config_content],
            ).map_err(|e| ManifestError::Database(e.to_string()))?;
            mutation
                .verify(changed)
                .map_err(|(code, message)| ManifestError::Conflict(format!("{code}: {message}")))?;
            let after_count: i64 = transaction
                .query_row("SELECT count(*) FROM main.audio_data_table", [], |row| {
                    row.get(0)
                })
                .map_err(|e| ManifestError::Database(e.to_string()))?;
            if before_count.checked_add(1) != Some(after_count) {
                return Err(ManifestError::Conflict(
                    "metadata insertion would replace a record".into(),
                ));
            }
            // SQLite affinity can silently change an inserted value, e.g. the
            // string ID "00123" in a nonstandard INTEGER PRIMARY KEY column.
            // Verify the stored fields and uniqueness before committing.
            let stored_ids: i64 = transaction
                .query_row(
                    "SELECT count(*) FROM main.audio_data_table WHERE audio_data_id = ?1 COLLATE NOCASE",
                    [&self.manifest.audio_data_id],
                    |row| row.get(0),
                )
                .map_err(|e| ManifestError::Database(e.to_string()))?;
            let stored_paths: i64 = transaction
                .query_row(
                    "SELECT count(*) FROM main.audio_data_table WHERE file_path = ?1 COLLATE NOCASE",
                    [wav_path],
                    |row| row.get(0),
                )
                .map_err(|e| ManifestError::Database(e.to_string()))?;
            if stored_ids != 1
                || stored_paths != 1
                || metadata_row(&transaction, &self.manifest.audio_data_id)
                    .map_err(metadata_database_error)?
                    != Some(expected)
            {
                return Err(ManifestError::Conflict(
                    "stored metadata differs from the intended recording".into(),
                ));
            }
            MetadataCommit::Inserted
        };
        #[cfg(windows)]
        if let Some((request_id, digest, false)) = witness {
            crate::capture_registry_v2::insert_metadata_commit_witness(
                &transaction,
                &request_id,
                &digest,
            )?;
        }
        transaction
            .commit()
            .map_err(|e| ManifestError::DatabaseCommitUncertain(e.to_string()))?;
        if self.manifest.phase != ManifestPhase::MetadataCommitted {
            let mut next = self.manifest.clone();
            next.phase = ManifestPhase::MetadataCommitted;
            if let Err(error) = self.replace(next) {
                return Err(ManifestError::JournalAfterDatabaseCommit(error.to_string()));
            }
        }
        Ok(outcome)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataCommit {
    Inserted,
    AlreadyPresent,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct DbRow {
    audio_data_id: String,
    file_path: String,
    product_model: String,
    sample_rate: i64,
    record_date: String,
    barcode: Option<String>,
    analyse_config: Option<String>,
    config_content: Option<String>,
}

fn expected_metadata_row(manifest: &CaptureManifest) -> Result<DbRow, ManifestError> {
    let wav_path = manifest
        .wav_path
        .to_str()
        .ok_or_else(|| ManifestError::Invalid("WAV path is not Unicode".into()))?;
    let config_content = serde_json::to_string(&manifest.config_snapshot)
        .map_err(|error| ManifestError::Invalid(error.to_string()))?;
    Ok(DbRow {
        audio_data_id: manifest.audio_data_id.clone(),
        file_path: wav_path.to_owned(),
        product_model: manifest.legacy.product_model.clone(),
        sample_rate: i64::from(manifest.sample_rate),
        record_date: manifest
            .bound_record_date
            .as_ref()
            .unwrap_or(&manifest.legacy.record_date)
            .clone(),
        barcode: manifest.legacy.barcode.clone(),
        analyse_config: manifest.legacy.analyse_config.clone(),
        config_content: Some(config_content),
    })
}

fn validate_metadata_ready(manifest: &CaptureManifest) -> Result<(), ManifestError> {
    if manifest.version != MANIFEST_VERSION {
        return Err(ManifestError::Invalid(
            "candidate envelope cannot enter the legacy audio table".into(),
        ));
    }
    if !matches!(
        manifest.phase,
        ManifestPhase::AudioDurable | ManifestPhase::MetadataCommitted
    ) || !manifest.audio_complete
    {
        return Err(ManifestError::Invalid(
            "partial WAVs require a status-aware consumer and cannot enter the legacy table".into(),
        ));
    }
    if !manifest.timing.is_some_and(|timing| {
        timing.approved
            && (manifest.timing_is_approvable(timing) || manifest.is_approved_fresh_source(timing))
    }) {
        return Err(ManifestError::Invalid(
            "recording trigger timing was not explicitly approved".into(),
        ));
    }
    if !manifest.header_durable
        || manifest.durable_frames == 0
        || manifest.durable_frames != manifest.written_frames
    {
        return Err(ManifestError::Invalid(
            "cannot index a WAV without a synced, readable prefix".into(),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn metadata_witness_digest(
    manifest: &CaptureManifest,
    binding: &CaptureBinding,
    expected: &DbRow,
) -> Result<[u8; 32], ManifestError> {
    validate_metadata_ready(manifest)?;
    let payload = manifest
        .payload_digest
        .ok_or_else(|| ManifestError::Invalid("missing durable WAV payload digest".into()))?;
    // The checkpoint phase changes after the transaction. Bind original
    // receipt/directory/WAV identities, the exact indexed fields, audio and
    // approval evidence, without hashing the mutable checkpoint phase.
    let bytes = serde_json::to_vec(&(
        "jingchen-capture-metadata-commit-v2",
        binding,
        expected,
        payload,
        manifest.timing,
    ))
    .map_err(|error| ManifestError::Invalid(error.to_string()))?;
    Ok(sha2::Sha256::digest(bytes).into())
}

#[cfg(windows)]
fn settled_partial_prefix(manifest: &CaptureManifest) -> bool {
    manifest.version == MANIFEST_VERSION
        && manifest.phase == ManifestPhase::Partial
        && !manifest.audio_complete
        && manifest.header_durable
        && manifest.durable_frames > 0
        && manifest.durable_frames == manifest.written_frames
        && manifest.durable_frames == manifest.received_frames
        && manifest.durable_frames <= manifest.expected_frames
        && manifest.payload_digest.is_some()
}

#[cfg(windows)]
fn partial_config_id(manifest: &CaptureManifest) -> Option<i64> {
    manifest.config_snapshot["config_id"]
        .as_i64()
        .filter(|id| *id > 0)
}

#[cfg(windows)]
fn partial_review_enabled(manifest: &CaptureManifest) -> bool {
    use crate::legacy_config::{
        parse_config_channel_roles, validate_frozen_channel_roles, MAX_SELECTED_CHANNELS,
    };

    let config = &manifest.config_snapshot;
    partial_config_id(manifest).is_some()
        && config["allow_incomplete_recording_analysis"].as_bool() == Some(true)
        && (1..=MAX_SELECTED_CHANNELS).contains(&manifest.source_channels.len())
        && config["selected_channels"]
            .as_array()
            .is_some_and(|selected| {
                selected.iter().map(Value::as_u64).eq(manifest
                    .source_channels
                    .iter()
                    .map(|&channel| Some(u64::from(channel))))
            })
        && parse_config_channel_roles(config)
            .and_then(|roles| validate_frozen_channel_roles(&manifest.source_channels, &roles))
            .is_ok()
        && crate::record_analysis::analysis_window_frames(
            config,
            manifest.sample_rate,
            manifest.durable_frames,
        )
        .is_ok_and(|window| !window.is_empty())
}

#[cfg(windows)]
fn recovered_partial_is_unlinked(
    transaction: &rusqlite::Transaction<'_>,
    reservation: &ReservationV2,
    check_aliases: bool,
) -> Result<bool, ManifestError> {
    if crate::capture_registry_v2::metadata_commit_witness(transaction, &reservation.request_id)?
        .is_some()
    {
        return Ok(false);
    }
    require_legacy_audio_table(transaction)?;
    let leaf = reservation
        .manifest
        .wav_path
        .file_name()
        .ok_or_else(|| ManifestError::Invalid("预留录音没有文件名".into()))?;
    let path = reservation.resolved_guid_directory.join(leaf);
    let path = path
        .to_str()
        .ok_or_else(|| ManifestError::Invalid("预留录音路径不是有效的 Unicode".into()))?;
    // The catalog uses the legacy BINARY indexes; an exact open still
    // rejects case aliases before it yields any verified review proof.
    let query = if check_aliases {
        "SELECT EXISTS(SELECT 1 FROM main.audio_data_table
                       WHERE audio_data_id = ?1 COLLATE NOCASE OR file_path = ?2 COLLATE NOCASE)"
    } else {
        "SELECT EXISTS(SELECT 1 FROM main.audio_data_table WHERE audio_data_id = ?1 COLLATE BINARY
                       UNION ALL SELECT 1 FROM main.audio_data_table WHERE file_path = ?2 COLLATE BINARY)"
    };
    let exists: bool = transaction
        .query_row(
            query,
            params![reservation.manifest.audio_data_id, path],
            |row| row.get(0),
        )
        .map_err(metadata_database_error)?;
    Ok(!exists)
}

#[cfg(windows)]
fn require_legacy_audio_table(
    transaction: &rusqlite::Transaction<'_>,
) -> Result<(), ManifestError> {
    let legacy_table: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='audio_data_table' COLLATE NOCASE)",
        [], |row| row.get(0),
    ).map_err(metadata_database_error)?;
    if !legacy_table {
        return Err(ManifestError::Database(
            "legacy audio_data_table is missing or not a table".into(),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn reserved_metadata_state(
    transaction: &rusqlite::Transaction<'_>,
    body: &BoundManifestBody<CaptureBinding, CaptureManifest>,
    witness: Option<[u8; 32]>,
) -> Result<ReservedMetadataState, ManifestError> {
    use ReservedMetadataState::*;
    require_legacy_audio_table(transaction)?;
    let expected = expected_metadata_row(&body.manifest)?;
    if let Some(witness) = witness {
        if metadata_witness_digest(&body.manifest, &body.binding, &expected).ok() != Some(witness) {
            return Ok(WitnessMismatch);
        }
        if let Some(generation) = body
            .manifest
            .timing
            .and_then(|timing| timing.fresh_source_generation)
        {
            match verify_fresh_source_generation(transaction, &body.binding.request_id, generation)
            {
                Ok(()) => {}
                Err(ManifestError::Conflict(_)) => return Ok(WitnessMismatch),
                Err(error) => return Err(error),
            }
        }
    }
    let id_count: i64 = transaction.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM main.audio_data_table WHERE audio_data_id = ?1 COLLATE NOCASE LIMIT 2)",
        [&expected.audio_data_id], |row| row.get(0),
    ).map_err(metadata_database_error)?;
    let path_count: i64 = transaction.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM main.audio_data_table WHERE file_path = ?1 COLLATE NOCASE LIMIT 2)",
        [&expected.file_path], |row| row.get(0),
    ).map_err(metadata_database_error)?;
    let exact_match = if id_count == 1 && path_count == 1 {
        match metadata_row(transaction, &expected.audio_data_id) {
            Ok(row) => row == Some(expected),
            Err(
                rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..),
            ) => false,
            Err(error) => return Err(metadata_database_error(error)),
        }
    } else {
        false
    };
    Ok(
        match (witness.is_some(), id_count, path_count, exact_match) {
            (true, 0, 0, _) => CommittedMissing,
            (false, 0, 0, _) => NoRow,
            (true, _, _, true) => CommittedPresent,
            (false, _, _, true) => UnattributedMatch,
            (true, _, _, false) => CommittedConflict,
            (false, _, _, false) => UnattributedConflict,
        },
    )
}

#[cfg(windows)]
fn verify_fresh_source_generation(
    transaction: &rusqlite::Transaction<'_>,
    request_id: &str,
    generation: u64,
) -> Result<(), ManifestError> {
    use crate::stream_generation_registry::GenerationRegistryError;
    crate::stream_generation_registry::verify_capture_generation(
        transaction,
        request_id,
        generation,
    )
    .map_err(|error| match error {
        GenerationRegistryError::Invalid(message) => ManifestError::Conflict(message),
        other => ManifestError::Database(other.to_string()),
    })
}

fn metadata_database_error(error: rusqlite::Error) -> ManifestError {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) {
        return ManifestError::Database("capture metadata lookup timed out".into());
    }
    ManifestError::Database(error.to_string())
}

fn metadata_row(connection: &Connection, id: &str) -> rusqlite::Result<Option<DbRow>> {
    connection.query_row(
        "SELECT audio_data_id, file_path, product_model, sample_rate, record_date, barcode, analyse_config, config_content FROM main.audio_data_table WHERE audio_data_id = ?1 COLLATE NOCASE",
        [id], |row| Ok(DbRow { audio_data_id: row.get(0)?, file_path: row.get(1)?, product_model: row.get(2)?, sample_rate: row.get(3)?,
            record_date: row.get(4)?, barcode: row.get(5)?, analyse_config: row.get(6)?, config_content: row.get(7)? }),
    ).optional()
}

#[cfg(windows)]
fn judgment_wav_path(manifest: &CaptureManifest) -> Result<&str, ManifestError> {
    manifest
        .wav_path
        .to_str()
        .ok_or_else(|| ManifestError::Invalid("WAV path is not Unicode".into()))
}

#[cfg(windows)]
fn read_judgment_row(
    connection: &Connection,
    manifest: &CaptureManifest,
) -> Result<CommittedJudgment, ManifestError> {
    connection
        .query_row(
            "SELECT labels, label_source FROM main.audio_data_table
         WHERE audio_data_id=?1 COLLATE BINARY AND file_path=?2 COLLATE BINARY",
            params![manifest.audio_data_id, judgment_wav_path(manifest)?],
            |row| {
                Ok(CommittedJudgment {
                    audio_data_id: manifest.audio_data_id.clone(),
                    label: row.get(0)?,
                    label_source: row.get(1)?,
                })
            },
        )
        .optional()
        .map_err(metadata_database_error)?
        .ok_or_else(|| {
            ManifestError::Conflict("verified recording has no matching database row".into())
        })
}

fn io_error(error: io::Error) -> ManifestError {
    ManifestError::Io(error.to_string())
}

fn file_read_is_blocked(code: i32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
        code == ERROR_LOCK_VIOLATION as i32 || code == ERROR_SHARING_VIOLATION as i32
    }
    #[cfg(not(windows))]
    {
        let _ = code;
        false
    }
}

fn read_io_error(error: io::Error) -> ManifestError {
    match error.raw_os_error().filter(|&code| file_read_is_blocked(code)) {
        Some(os_code) => ManifestError::ReadBlocked { os_code, detail: error.to_string() },
        None => io_error(error),
    }
}

fn lock_manifest(directory: &Path, id: &str) -> Result<File, ManifestError> {
    let path = directory.join(format!("{id}.capture.lock"));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        // Locking bytes protects one file object. Denying delete sharing keeps
        // a second process from replacing the leaf with a different object.
        options
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(&path).map_err(io_error)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        let metadata = file.metadata().map_err(io_error)?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ManifestError::Invalid(
                "journal lock is not an ordinary file".into(),
            ));
        }
    }
    file.try_lock().map_err(|_| ManifestError::Busy(path))?;
    Ok(file)
}

fn write_manifest(
    path: &Path,
    manifest: &CaptureManifest,
    replace: bool,
) -> Result<(), ManifestError> {
    // Hash and publish exactly the same serialized bytes. RawValue avoids a
    // second serialization changing the bytes after computing the checksum.
    let bytes = bounded_manifest_bytes(manifest)?;
    let checksum = format!("{:x}", Sha1::digest(&bytes));
    let raw = RawValue::from_string(
        String::from_utf8(bytes).map_err(|error| ManifestError::Invalid(error.to_string()))?,
    )
    .map_err(|error| ManifestError::Invalid(error.to_string()))?;
    publish_synced_manifest(
        path,
        &WriteManifestEnvelope {
            manifest: &raw,
            checksum_sha1: &checksum,
        },
        replace,
    )
}

#[cfg(windows)]
fn write_bound_manifest(
    path: &Path,
    manifest: &CaptureManifest,
    binding: &CaptureBinding,
    replace: bool,
) -> Result<(), ManifestError> {
    write_bound_manifest_inner(path, manifest, binding, replace, false).map(drop)
}

#[cfg(windows)]
fn write_bound_manifest_inner(
    path: &Path,
    manifest: &CaptureManifest,
    binding: &CaptureBinding,
    replace: bool,
    operator_stopped: bool,
) -> Result<Option<OperatorStopCheckpoint>, ManifestError> {
    validate_bound_location(path, manifest, binding)?;
    let temporary = manifest_staging_file(path)?;
    let operator_stop = if operator_stopped {
        manifest_file_id(temporary.as_file(), binding.volume_serial)
            .map(|(_, file_id)| OperatorStopCheckpoint { file_id })
    } else {
        None
    };
    let mut output = BoundedManifestWriter { bytes: Vec::new() };
    serde_json::to_writer(
        &mut output,
        &BoundManifestBody {
            version: BOUND_MANIFEST_VERSION,
            binding,
            manifest,
            operator_stop,
        },
    )
    .map_err(|error| ManifestError::Invalid(format!("cannot serialize bound journal: {error}")))?;
    let checksum = format!("{:x}", sha2::Sha256::digest(&output.bytes));
    let raw = RawValue::from_string(
        String::from_utf8(output.bytes)
            .map_err(|error| ManifestError::Invalid(error.to_string()))?,
    )
    .map_err(|error| ManifestError::Invalid(error.to_string()))?;
    sync_and_publish_manifest(
        temporary,
        path,
        &BoundManifestEnvelope {
            bound_capture: &raw,
            checksum_sha256: checksum,
        },
        replace,
    )?;
    Ok(operator_stop)
}

fn publish_synced_manifest(
    path: &Path,
    envelope: &impl Serialize,
    replace: bool,
) -> Result<(), ManifestError> {
    sync_and_publish_manifest(manifest_staging_file(path)?, path, envelope, replace)
}

fn manifest_staging_file(path: &Path) -> Result<tempfile::NamedTempFile, ManifestError> {
    let parent = path
        .parent()
        .ok_or_else(|| ManifestError::Invalid("manifest has no parent directory".into()))?;
    tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .suffix(".json")
        .tempfile_in(parent)
        .map_err(io_error)
}

fn sync_and_publish_manifest(
    mut temporary: tempfile::NamedTempFile,
    path: &Path,
    envelope: &impl Serialize,
    replace: bool,
) -> Result<(), ManifestError> {
    serde_json::to_writer(&mut temporary, envelope)
        .map_err(|error| ManifestError::Io(error.to_string()))?;
    temporary
        .write_all(b"\n")
        .and_then(|_| temporary.flush())
        .and_then(|_| temporary.as_file().sync_all())
        .map_err(io_error)?;
    publish_manifest(temporary, path, replace)?;
    Ok(())
}

#[cfg(windows)]
fn publish_manifest(
    temporary: tempfile::NamedTempFile,
    path: &Path,
    replace: bool,
) -> Result<(), ManifestError> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
        fn MoveFileExW(existing: *const u16, new_path: *const u16, flags: u32) -> i32;
    }
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let (file, staging_path) = temporary
        .keep()
        .map_err(|e| ManifestError::Io(e.error.to_string()))?;
    drop(file);
    let source: Vec<u16> = staging_path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let destination: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: both paths are terminated UTF-16 strings; source is a unique,
    // already-synced temporary file in the destination directory.
    if unsafe { SetFileAttributesW(source.as_ptr(), FILE_ATTRIBUTE_NORMAL) } == 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        let error = io::Error::last_os_error();
        if !replace && error.kind() == io::ErrorKind::AlreadyExists {
            return Err(ManifestError::Conflict("manifest already exists".into()));
        }
        return Err(io_error(error));
    }
    Ok(())
}

#[cfg(not(windows))]
fn publish_manifest(
    temporary: tempfile::NamedTempFile,
    path: &Path,
    replace: bool,
) -> Result<(), ManifestError> {
    if replace {
        temporary
            .persist(path)
            .map_err(|e| ManifestError::Io(e.error.to_string()))?;
    } else {
        temporary.persist_noclobber(path).map_err(|e| {
            if e.error.kind() == io::ErrorKind::AlreadyExists {
                ManifestError::Conflict("manifest already exists".into())
            } else {
                ManifestError::Io(e.error.to_string())
            }
        })?;
    }
    // POSIX supports syncing the directory entry after publication. Hardware
    // and filesystems may still provide weaker guarantees than advertised.
    #[cfg(unix)]
    File::open(path.parent().expect("manifest has a parent"))
        .map_err(io_error)?
        .sync_all()
        .map_err(io_error)?;
    Ok(())
}

fn manifest_identity(path: &Path) -> Result<(&Path, &str), ManifestError> {
    if !path.is_absolute() {
        return Err(ManifestError::Invalid(
            "manifest path must be absolute".into(),
        ));
    }
    let directory = path
        .parent()
        .ok_or_else(|| ManifestError::Invalid("manifest directory missing".into()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| ManifestError::Invalid("invalid manifest filename".into()))?;
    let id = name
        .strip_suffix(MANIFEST_SUFFIX)
        .ok_or_else(|| ManifestError::Invalid("invalid manifest suffix".into()))?;
    if !valid_id(id) {
        return Err(ManifestError::Invalid("invalid manifest identifier".into()));
    }
    Ok((directory, id))
}

fn read_bounded_manifest_bytes(path: &Path, limit: usize) -> (Vec<u8>, Option<ManifestError>) {
    let mut bytes = Vec::new();
    let result =
        File::open(path).and_then(|file| file.take((limit as u64) + 1).read_to_end(&mut bytes));
    (bytes, result.err().map(io_error))
}

fn parse_manifest(bytes: &[u8]) -> Result<CaptureManifest, ManifestError> {
    let envelope: RawManifestEnvelope<'_> =
        serde_json::from_slice(bytes).map_err(|e| ManifestError::Invalid(e.to_string()))?;
    let checksum = format!("{:x}", Sha1::digest(envelope.manifest.get().as_bytes()));
    if checksum != envelope.checksum_sha1 {
        return Err(ManifestError::Invalid("journal checksum mismatch".into()));
    }
    let manifest: CaptureManifest = serde_json::from_str(envelope.manifest.get())
        .map_err(|e| ManifestError::Invalid(e.to_string()))?;
    if manifest.bound_record_date.is_some() {
        return Err(ManifestError::Invalid(
            "record creation date requires a bound journal".into(),
        ));
    }
    if manifest
        .timing
        .is_some_and(|timing| timing.fresh_source_generation.is_some())
    {
        return Err(ManifestError::Invalid(
            "fresh source approval requires a bound journal".into(),
        ));
    }
    manifest.validate()?;
    Ok(manifest)
}

fn read_manifest(path: &Path) -> Result<CaptureManifest, ManifestError> {
    let (bytes, error) = read_bounded_manifest_bytes(path, MAX_MANIFEST_BYTES);
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::Invalid("journal exceeds size limit".into()));
    }
    if let Some(error) = error {
        return Err(error);
    }
    parse_manifest(&bytes)
}

#[cfg(windows)]
fn validate_bound_location(
    path: &Path,
    manifest: &CaptureManifest,
    binding: &CaptureBinding,
) -> Result<(), ManifestError> {
    let (parent, id) = manifest_identity(path)?;
    if manifest.version != MANIFEST_VERSION
        || manifest.audio_data_id != id
        || !crate::anchored_wav::is_canonical_volume_path(&manifest.wav_path)
        || manifest.wav_path.parent() != Some(parent)
        || !binding.logical_wav_path.is_absolute()
        || binding.logical_wav_path.file_name() != manifest.wav_path.file_name()
        || !valid_id(&binding.request_id)
        || binding.directory_file_id == [0; 16]
        || binding.wav_file_id == [0; 16]
    {
        return Err(ManifestError::Invalid(
            "bound journal location or version is invalid".into(),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn read_bound_manifest(
    path: &Path,
) -> Result<BoundManifestBody<CaptureBinding, CaptureManifest>, ManifestError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(read_io_error)?;
    parse_bound_manifest_file(path, &file)
}

#[cfg(windows)]
fn read_bound_review_checkpoint(
    path: &Path,
    pin: bool,
) -> Result<
    (
        BoundManifestBody<CaptureBinding, CaptureManifest>,
        Option<(u64, [u8; 16])>,
    ),
    ManifestError,
> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    // Hold the stricter share mode only for the optional background read.
    // Finalization still uses its existing terminal-journal access policy.
    if pin {
        options.share_mode(FILE_SHARE_READ);
    }
    let file = options.open(path).map_err(read_io_error)?;
    let body = parse_bound_manifest_file(path, &file)?;
    let checkpoint_id = manifest_file_id(&file, body.binding.volume_serial);
    Ok((body, checkpoint_id))
}

#[cfg(windows)]
fn manifest_file_id(file: &File, expected_volume: u64) -> Option<(u64, [u8; 16])> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };

    let mut identity = FILE_ID_INFO::default();
    // SAFETY: the open file remains held and the output is a FILE_ID_INFO.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut identity as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    (ok != 0
        && identity.VolumeSerialNumber == expected_volume
        && identity.FileId.Identifier != [0; 16])
        .then_some((identity.VolumeSerialNumber, identity.FileId.Identifier))
}

#[cfg(windows)]
fn parse_bound_manifest_file(
    path: &Path,
    file: &File,
) -> Result<BoundManifestBody<CaptureBinding, CaptureManifest>, ManifestError> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(ManifestError::Invalid(
            "bound journal is not an ordinary file".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(read_io_error)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::Invalid(
            "bound journal exceeds size limit".into(),
        ));
    }
    let envelope: BoundManifestEnvelope<'_> = serde_json::from_slice(&bytes)
        .map_err(|error| ManifestError::Invalid(error.to_string()))?;
    let raw = envelope.bound_capture.get();
    let checksum = format!("{:x}", sha2::Sha256::digest(raw.as_bytes()));
    if checksum != envelope.checksum_sha256 {
        return Err(ManifestError::Invalid(
            "bound journal checksum mismatch".into(),
        ));
    }
    let body: BoundManifestBody<CaptureBinding, CaptureManifest> =
        serde_json::from_str(raw).map_err(|error| ManifestError::Invalid(error.to_string()))?;
    body.manifest.validate()?;
    if body.version != BOUND_MANIFEST_VERSION {
        return Err(ManifestError::Invalid(
            "unsupported bound journal version".into(),
        ));
    }
    validate_bound_location(path, &body.manifest, &body.binding)?;
    if body
        .operator_stop
        .is_some_and(|stop| stop.file_id == [0; 16] || !settled_partial_prefix(&body.manifest))
    {
        return Err(ManifestError::Invalid(
            "invalid durable operator-stop checkpoint".into(),
        ));
    }
    Ok(body)
}

/// Check only the WAV header and file length against the journal. It does not
/// read the audio payload or compare its digest; `Ok` is not audio integrity.
/// A mismatch requires recovery; this function never modifies the WAV.
pub fn validate_recorded_wav_header(manifest: &CaptureManifest) -> Result<(), ManifestError> {
    manifest.validate()?;
    let mut file = File::open(&manifest.wav_path).map_err(io_error)?;
    validate_recorded_wav_file(manifest, &mut file)
}

/// Offline full-payload digest check for one selected journal. This can read a
/// very large WAV and must not run during time-critical capture. A match does
/// not prove physical source fidelity, ownership, or future file stability and
/// does not authorize recovery, deletion, or a database commit. The manifest
/// must come from a verified, trusted source: neither its SHA-1 envelope nor
/// the payload SHA-256 is an authentication MAC, so jointly altered files and
/// digests are not detected by this consistency check.
pub fn verify_recorded_wav_digest(manifest: &CaptureManifest) -> Result<(), ManifestError> {
    let _guard = open_complete_wav_for_commit(manifest)?;
    Ok(())
}

fn validate_recorded_wav_file(
    manifest: &CaptureManifest,
    file: &mut File,
) -> Result<(), ManifestError> {
    let (expected_len, _) = recorded_wav_lengths(manifest)?;
    if file.metadata().map_err(io_error)?.len() != expected_len {
        return Err(ManifestError::Invalid(
            "WAV length does not match the durable prefix".into(),
        ));
    }
    validate_recorded_wav_header_reader(manifest, file)
}

fn recorded_wav_lengths(manifest: &CaptureManifest) -> Result<(u64, u64), ManifestError> {
    manifest.validate()?;
    if !manifest.header_durable {
        return Err(ManifestError::Invalid(
            "WAV header durability is unconfirmed".into(),
        ));
    }
    let channels = manifest.source_channels.len() as u64;
    let data_bytes = manifest
        .durable_frames
        .checked_mul(channels)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| ManifestError::Invalid("WAV size overflow".into()))?;
    let expected_len = manifest
        .header_bytes
        .checked_add(data_bytes)
        .ok_or_else(|| ManifestError::Invalid("WAV size overflow".into()))?;
    Ok((expected_len, data_bytes))
}

// These reader checks verify bytes and lengths only: they neither prove file
// identity nor establish locking, synchronization, or durable publication.
// Callers must hold the appropriate owner/lock independently. In particular,
// an arbitrary reader or successful result is not an authorization to commit.
fn with_restored_wav_position<R: Read + Seek, T>(
    reader: &mut R,
    verify: impl FnOnce(&mut R) -> Result<T, ManifestError>,
) -> Result<T, ManifestError> {
    let initial = reader.stream_position().map_err(io_error)?;
    let result = verify(reader);
    match reader.seek(SeekFrom::Start(initial)) {
        Ok(position) if position == initial => result,
        restored => {
            let detail = match restored {
                Ok(position) => format!("seek returned position {position}"),
                Err(error) => error.to_string(),
            };
            let prior = result
                .err()
                .map(|error| format!("; validation also failed: {error}"))
                .unwrap_or_default();
            Err(ManifestError::Io(format!(
                "cannot restore WAV position {initial}: {detail}{prior}"
            )))
        }
    }
}

/// Strict generated-WAV header and durable-prefix check on the supplied
/// reader. The original cursor is restored on success or a validation error;
/// a failed restoration is itself an error and leaves the position unknown.
pub(crate) fn validate_recorded_wav_header_reader<R: Read + Seek>(
    manifest: &CaptureManifest,
    reader: &mut R,
) -> Result<(), ManifestError> {
    with_restored_wav_position(reader, |reader| {
        validate_recorded_wav_header_inner(manifest, reader).map(|_| ())
    })
}

fn validate_recorded_wav_header_inner<R: Read + Seek>(
    manifest: &CaptureManifest,
    file: &mut R,
) -> Result<u64, ManifestError> {
    let (expected_len, data_bytes) = recorded_wav_lengths(manifest)?;
    let channels = manifest.source_channels.len() as u64;
    if file.seek(SeekFrom::End(0)).map_err(io_error)? != expected_len {
        return Err(ManifestError::Invalid(
            "WAV length does not match the durable prefix".into(),
        ));
    }
    let mut header = vec![0_u8; manifest.header_bytes as usize];
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    file.read_exact(&mut header).map_err(read_io_error)?;
    let u16_at = |at: usize| {
        u16::from_le_bytes(
            header[at..at + 2]
                .try_into()
                .expect("validated header size"),
        )
    };
    let u32_at = |at: usize| {
        u32::from_le_bytes(
            header[at..at + 4]
                .try_into()
                .expect("validated header size"),
        )
    };
    let u64_at = |at: usize| {
        u64::from_le_bytes(
            header[at..at + 8]
                .try_into()
                .expect("validated header size"),
        )
    };
    let offset = match manifest.container {
        ManifestContainer::Riff => {
            if &header[0..4] != b"RIFF" || u32_at(4) as u64 != expected_len - 8 {
                return Err(ManifestError::Invalid(
                    "RIFF size or signature is invalid".into(),
                ));
            }
            0
        }
        ManifestContainer::Rf64 => {
            if &header[0..4] != b"RF64"
                || u32_at(4) != u32::MAX
                || &header[12..16] != b"ds64"
                || u32_at(16) != 28
                || u64_at(20) != expected_len - 8
                || u64_at(28) != data_bytes
                || u64_at(36) != manifest.durable_frames
                || u32_at(44) != 0
            {
                return Err(ManifestError::Invalid("RF64 ds64 header is invalid".into()));
            }
            36
        }
    };
    let expected_data_size = if manifest.container == ManifestContainer::Rf64 {
        u32::MAX
    } else {
        data_bytes as u32
    };
    let expected_fact = u32::try_from(manifest.durable_frames).unwrap_or(u32::MAX);
    let expected_rate = manifest.sample_rate * channels as u32 * 4;
    if &header[8..12] != b"WAVE"
        || &header[12 + offset..16 + offset] != b"fmt "
        || u32_at(16 + offset) != 18
        || u16_at(20 + offset) != 3
        || u16_at(22 + offset) != channels as u16
        || u32_at(24 + offset) != manifest.sample_rate
        || u32_at(28 + offset) != expected_rate
        || u16_at(32 + offset) != (channels as u16 * 4)
        || u16_at(34 + offset) != 32
        || u16_at(36 + offset) != 0
        || &header[38 + offset..42 + offset] != b"fact"
        || u32_at(42 + offset) != 4
        || u32_at(46 + offset) != expected_fact
        || &header[50 + offset..54 + offset] != b"data"
        || u32_at(54 + offset) != expected_data_size
    {
        return Err(ManifestError::Invalid(
            "WAV format or frame header is inconsistent".into(),
        ));
    }
    if file.seek(SeekFrom::End(0)).map_err(io_error)? != expected_len {
        return Err(ManifestError::Invalid(
            "WAV length changed during header validation".into(),
        ));
    }
    Ok(expected_len)
}

#[cfg(any(windows, test))]
fn verify_empty_failure_wav_reader<R: Read + Seek>(
    manifest: &CaptureManifest,
    reader: &mut R,
) -> Result<(), ManifestError> {
    let digest = DurablePayloadDigest {
        frames: 0,
        sha256: sha2::Sha256::digest([]).into(),
    };
    if manifest.phase != ManifestPhase::Partial
        || manifest.received_frames != 0
        || manifest.written_frames != 0
        || manifest.durable_frames != 0
        || manifest.payload_digest != Some(digest)
        || manifest
            .failure
            .as_deref()
            .is_none_or(|reason| reason.trim().is_empty())
    {
        return Err(ManifestError::Invalid(
            "WAV has no confirmed zero-frame failure checkpoint".into(),
        ));
    }
    validate_recorded_wav_header_reader(manifest, reader)
}

/// Validate the generated header, complete readable durable payload, and its
/// persisted digest through the same reader. This is not a file identity,
/// ownership, locking, or durability certificate; the caller must provide
/// those independently. Do not run the full payload scan on a capture thread.
pub(crate) fn verify_recorded_wav_digest_reader<R: Read + Seek>(
    manifest: &CaptureManifest,
    reader: &mut R,
) -> Result<(), ManifestError> {
    with_restored_wav_position(reader, |reader| {
        manifest.validate()?;
        let digest = manifest.payload_digest.ok_or_else(|| {
            ManifestError::Invalid(
                "WAV has no persisted payload digest; manual recovery is required".into(),
            )
        })?;
        let expected_len = validate_recorded_wav_header_inner(manifest, reader)?;
        let (info, actual_hash) = crate::wav_validation::validate_wav_and_hash(reader, manifest.sample_rate)
            .map_err(|error| match error.read_os_error().filter(|&code| file_read_is_blocked(code)) {
                Some(os_code) => ManifestError::ReadBlocked { os_code, detail: error.to_string() },
                None => ManifestError::Invalid(format!("complete WAV is unreadable: {error}")),
            })?;
        let expected_container = match manifest.container {
            ManifestContainer::Riff => crate::wav_validation::WavContainer::Riff,
            ManifestContainer::Rf64 => crate::wav_validation::WavContainer::Rf64,
        };
        if info.container != expected_container
            || info.encoding != crate::wav_validation::WavEncoding::IeeeFloat
            || info.channels as usize != manifest.source_channels.len()
            || info.bits_per_sample != 32
            || info.frames != manifest.durable_frames
            || digest.frames != info.frames
            || digest.sha256 != actual_hash
        {
            return Err(ManifestError::Invalid(
                "complete WAV payload does not match the manifest".into(),
            ));
        }
        if reader.seek(SeekFrom::End(0)).map_err(io_error)? != expected_len {
            return Err(ManifestError::Invalid(
                "WAV length changed while reading the payload".into(),
            ));
        }
        Ok(())
    })
}

#[cfg(windows)]
fn check_verification_cancelled(cancelled: &impl Fn() -> bool) -> Result<(), ManifestError> {
    if cancelled() {
        Err(ManifestError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn verify_recorded_wav_digest_reader_cancellable(
    manifest: &CaptureManifest,
    source: &mut (impl Read + Seek),
    cancelled: &impl Fn() -> bool,
) -> Result<(), ManifestError> {
    verify_wav_digest_reader_cancellable(manifest, source, cancelled, false)
}

/// Recovery lookup may additionally verify an exactly empty, durable Partial
/// failure. This is evidence of its intact header, not recorded PCM or an
/// authorization to review, export, or commit it. Other callers retain the
/// ordinary positive-frame verifier.
#[cfg(windows)]
fn verify_wav_digest_reader_cancellable(
    manifest: &CaptureManifest,
    source: &mut (impl Read + Seek),
    cancelled: &impl Fn() -> bool,
    allow_empty_failure: bool,
) -> Result<(), ManifestError> {
    struct Reader<'a, R, F> {
        source: &'a mut R,
        cancelled: &'a F,
        stopped: bool,
    }
    impl<R, F: Fn() -> bool> Reader<'_, R, F> {
        fn check(&mut self) -> io::Result<()> {
            self.stopped |= (self.cancelled)();
            if self.stopped {
                // read_exact retries ErrorKind::Interrupted indefinitely.
                return Err(io::Error::other("录音核验已取消"));
            }
            Ok(())
        }
    }
    impl<R: Read, F: Fn() -> bool> Read for Reader<'_, R, F> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.check()?;
            self.source.read(buffer)
        }
    }
    impl<R: Seek, F: Fn() -> bool> Seek for Reader<'_, R, F> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.check()?;
            self.source.seek(position)
        }
    }

    check_verification_cancelled(cancelled)?;
    let mut reader = Reader {
        source,
        cancelled,
        stopped: false,
    };
    let result = if allow_empty_failure && manifest.durable_frames == 0 {
        verify_empty_failure_wav_reader(manifest, &mut reader)
    } else {
        verify_recorded_wav_digest_reader(manifest, &mut reader)
    };
    if reader.stopped {
        return Err(ManifestError::Cancelled);
    }
    check_verification_cancelled(cancelled)?;
    result
}

/// Opens the exact file once and holds it through metadata insertion. Full
/// reads detect unreadable sectors that matching WAV headers/length alone do
/// not reveal. A successful read does not establish sample fidelity.
fn open_complete_wav_for_commit(manifest: &CaptureManifest) -> Result<File, ManifestError> {
    manifest.validate()?;
    manifest.payload_digest.ok_or_else(|| {
        ManifestError::Invalid(
            "WAV has no persisted payload digest; manual recovery is required".into(),
        )
    })?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(&manifest.wav_path).map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Err(ManifestError::Invalid("WAV is not an ordinary file".into()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ManifestError::Invalid("WAV is a reparse point".into()));
        }
    }
    let (expected_len, _) = recorded_wav_lengths(manifest)?;
    if metadata.len() != expected_len {
        return Err(ManifestError::Invalid(
            "WAV length does not match the durable prefix".into(),
        ));
    }
    verify_recorded_wav_digest_reader(manifest, &mut file)?;
    Ok(file)
}

#[derive(Debug)]
pub struct RecoveryEntry {
    pub path: PathBuf,
    /// Staging files can be left by an interrupted atomic update. They are
    /// candidates for inspection, never automatically promoted or deleted.
    pub staging: bool,
    pub manifest: Result<CaptureManifest, ManifestError>,
    /// Header and file-length check only: no payload is read or verified.
    /// None means no durable header is claimed; no repair is attempted.
    pub wav_header_validation: Option<Result<(), ManifestError>>,
}

/// Read-only, bounded scan. Invalid files are returned for manual recovery;
/// exceeding the entry/actual-read budget returns an error and deletes nothing.
/// Parsing and WAV validation can still consume I/O and CPU; do not scan while
/// a time-critical recording is active.
pub fn scan_recovery(directory: &Path) -> Result<Vec<RecoveryEntry>, ManifestError> {
    scan_recovery_with_limits(
        directory,
        MAX_RECOVERY_ENTRIES,
        MAX_RECOVERY_SCAN_BYTES,
        MAX_RECOVERY_DIRECTORY_ENTRIES,
    )
}

fn scan_recovery_with_limits(
    directory: &Path,
    max_entries: usize,
    max_bytes: usize,
    max_directory_entries: usize,
) -> Result<Vec<RecoveryEntry>, ManifestError> {
    if !directory.is_absolute() {
        return Err(ManifestError::Invalid(
            "manifest directory must be absolute".into(),
        ));
    }
    let mut entries = Vec::new();
    let mut remaining = max_bytes;
    let mut examined = 0usize;
    for entry in fs::read_dir(directory).map_err(io_error)? {
        examined += 1;
        if examined > max_directory_entries {
            return Err(ManifestError::Invalid(
                "recovery scan exceeds directory entry limit; files were retained".into(),
            ));
        }
        let path = entry.map_err(io_error)?.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let staging = name.starts_with(STAGING_PREFIX) && name.ends_with(".json");
        if !name.ends_with(MANIFEST_SUFFIX) && !staging {
            continue;
        }
        if entries.len() >= max_entries {
            return Err(ManifestError::Invalid(
                "recovery scan exceeds entry limit; files were retained".into(),
            ));
        }
        let id = if staging {
            Ok(None)
        } else {
            manifest_identity(&path).map(|(_, id)| Some(id))
        };
        let manifest = match id {
            Err(error) => Err(error),
            Ok(id) => {
                // Count bytes actually consumed, not metadata() values: files
                // may grow or change between directory enumeration and read.
                let limit = remaining.min(MAX_MANIFEST_BYTES);
                let (bytes, error) = read_bounded_manifest_bytes(&path, limit);
                if bytes.len() > remaining {
                    return Err(ManifestError::Invalid(
                        "recovery scan exceeds total byte limit; files were retained".into(),
                    ));
                }
                remaining -= bytes.len();
                if bytes.len() > MAX_MANIFEST_BYTES {
                    Err(ManifestError::Invalid("journal exceeds size limit".into()))
                } else if let Some(error) = error {
                    Err(error)
                } else {
                    parse_manifest(&bytes).and_then(|manifest| {
                        if id.is_some_and(|id| manifest.audio_data_id != id) {
                            Err(ManifestError::Invalid(
                                "journal filename does not match audio_data_id".into(),
                            ))
                        } else {
                            Ok(manifest)
                        }
                    })
                }
            }
        };
        let wav_header_validation = manifest.as_ref().ok().and_then(|manifest| {
            manifest
                .header_durable
                .then(|| validate_recorded_wav_header(manifest))
        });
        entries.push(RecoveryEntry {
            path,
            staging,
            manifest,
            wav_header_validation,
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate_manifest::TriggerOrigin;
    use crate::journaled_wav::JournaledWav;
    use crate::pretrigger_alignment::CandidateRange;
    use crate::pretrigger_ring::GenerationTrigger;
    use crate::qpc_alignment::{AssumedErrorBounds, TriggerQpc};
    use crate::wav_store::{FinishMode, WavStore};
    use serde_json::json;
    use std::io::{Seek, SeekFrom};

    fn metadata() -> LegacyMetadata {
        LegacyMetadata {
            product_model: "M1".into(),
            record_date: "2026-11-16T12:00:00+08:00".into(),
            barcode: Some("SN/invalid-path-is-metadata".into()),
            analyse_config: Some("Config A".into()),
        }
    }

    fn manifest(path: PathBuf, audio_id: &str, frames: u64) -> CaptureManifest {
        CaptureManifest::new(
            "run-1".into(),
            audio_id.into(),
            path,
            48_000,
            vec![1, 0],
            frames,
            metadata(),
            json!({"config_id": 42}),
            json!({"sn":"SN/invalid-path-is-metadata"}),
            json!({"In1": 2.0}),
        )
        .unwrap()
    }

    fn fixture(frames: u64) -> (tempfile::TempDir, WavStore, ManifestStore) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("recording.wav");
        let wav = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: 48_000,
                channels: 2,
                expected_frames: frames,
            },
        )
        .unwrap();
        let journal =
            ManifestStore::create_new(directory.path(), manifest(path, "audio-1", frames)).unwrap();
        (directory, wav, journal)
    }

    fn database() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        create_audio_table(&connection);
        connection
    }

    fn create_audio_table(connection: &Connection) {
        connection.execute_batch("CREATE TABLE audio_data_table (audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE NOT NULL, product_model TEXT NOT NULL, sample_rate INTEGER NOT NULL, record_date TEXT NOT NULL, labels TEXT, label_source TEXT, barcode TEXT, analyse_config TEXT, config_content TEXT);").unwrap();
    }

    #[test]
    fn record_creation_date_uses_a_real_calendar_and_a_bound_envelope() {
        assert!(valid_bound_record_date("2000-02-29T23:59:59.000001+08:00"));
        for invalid in [
            "2100-02-29T00:00:00.123456+08:00",
            "2026-06-31T00:00:00.123456+08:00",
            "2026-07-01T24:00:00.123456+08:00",
            "2026-07-01T01:59:60.123456+08:00",
            "2026-07-01T01:59:59.123456+07:00",
        ] {
            assert!(!valid_bound_record_date(invalid), "{invalid}");
        }
        let directory = tempfile::tempdir().unwrap();
        let mut snapshot = manifest(directory.path().join("legacy.wav"), "legacy-1", 1);
        snapshot.bound_record_date = Some("2026-07-01T01:59:59.123456+08:00".into());
        let bytes = serde_json::to_string(&snapshot).unwrap();
        let checksum = format!("{:x}", Sha1::digest(bytes.as_bytes()));
        let manifest = RawValue::from_string(bytes).unwrap();
        let legacy_envelope = serde_json::to_vec(&WriteManifestEnvelope {
            manifest: &manifest,
            checksum_sha1: &checksum,
        })
        .unwrap();
        assert!(matches!(parse_manifest(&legacy_envelope),
            Err(ManifestError::Invalid(message)) if message.contains("requires a bound journal")));
    }

    #[cfg(windows)]
    #[test]
    fn reserved_writer_persists_immutable_binding_before_any_audio_and_across_checkpoints() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use crate::journaled_wav::JournaledWav;

        let temporary = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temporary.path()).unwrap();
        let audio_directory = root.join("audio");
        fs::create_dir(&audio_directory).unwrap();
        let db_path = root.join("legacy.db");
        let db = Connection::open(&db_path).unwrap();
        create_audio_table(&db);
        drop(db);

        let logical_wav = audio_directory.join("BOUND01.WAV");
        let prepared = manifest(logical_wav.clone(), "audio-1", 2);
        let reservation_bytes = serde_json::to_vec(&prepared).unwrap();
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) =
            registry.reserve("request-1", &reservation_bytes).unwrap()
        else {
            panic!("fresh reservation did not issue a permit");
        };
        let directory_id = permit.reservation().directory_identity.clone();
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        let initial_report = writer.report();
        let journal_path = initial_report.manifest_path;
        let initial = read_bound_manifest(&journal_path).unwrap();
        assert_eq!(initial.manifest.wav_path, initial_report.wav.path);
        assert_eq!(initial.manifest.phase, ManifestPhase::Prepared);
        assert_eq!(initial.manifest.received_frames, 0);
        assert_eq!(initial.binding.logical_wav_path, logical_wav);
        assert_eq!(initial.binding.request_id, "request-1");
        assert_eq!(initial.binding.volume_serial, directory_id.volume_serial());
        assert_eq!(&initial.binding.directory_file_id, directory_id.file_id());
        let reserved_digest: [u8; 32] = sha2::Sha256::digest(&reservation_bytes).into();
        assert_eq!(initial.binding.reservation_sha256, reserved_digest);
        assert_eq!(fs::metadata(&logical_wav).unwrap().len(), 58);

        writer.record_timing(timing(2)).unwrap();
        writer.append(&[0.25, -0.5]).unwrap();
        assert_eq!(writer.sync().unwrap().wav.durable_frames, 1);
        let checkpoint = read_bound_manifest(&journal_path).unwrap();
        assert_eq!(checkpoint.binding, initial.binding);
        assert_eq!(checkpoint.manifest.durable_frames, 1);
        writer.append(&[0.125, -0.0]).unwrap();
        assert!(
            writer
                .finish(FinishMode::Complete, None)
                .unwrap()
                .audio_complete
        );
        drop(writer);
        let durable = read_bound_manifest(&journal_path).unwrap();
        assert_eq!(durable.binding, initial.binding);
        assert_eq!(durable.manifest.phase, ManifestPhase::AudioDurable);
        verify_recorded_wav_digest(&durable.manifest).unwrap();

        assert!(ManifestStore::open(&journal_path).is_err());
        let ReserveV2Outcome::ExistingV2NeedsRecovery(saved) =
            registry.reserve("request-1", &reservation_bytes).unwrap()
        else {
            panic!("previously reserved request returned a creation permit");
        };
        assert_eq!(saved.manifest_json, reservation_bytes);
        assert_eq!(saved.manifest.wav_path, logical_wav);
        assert_eq!(
            ManifestStore::inspect_reserved(&saved).unwrap(),
            durable.manifest
        );
        assert_eq!(
            ManifestStore::verify_reserved_audio(&saved).unwrap(),
            durable.manifest
        );
        let summary = ManifestStore::lookup_reserved_read_only(&db_path, "request-1", false)
            .unwrap()
            .unwrap();
        assert_eq!(summary.request_id, "request-1");
        assert_eq!(summary.audio_data_id, "audio-1");
        assert_eq!(summary.phase, ManifestPhase::AudioDurable);
        assert_eq!(
            (
                summary.expected_frames,
                summary.received_frames,
                summary.durable_frames
            ),
            (2, 2, 2)
        );
        assert!(summary.audio_complete && !summary.wav_verified);
        assert_eq!(summary.manifest_path, journal_path);
        assert_eq!(summary.wav_path, durable.manifest.wav_path);
        assert!(
            ManifestStore::lookup_reserved_read_only(&db_path, "request-1", true)
                .unwrap()
                .unwrap()
                .wav_verified
        );
        assert!(
            ManifestStore::lookup_reserved_read_only(&db_path, "missing", false)
                .unwrap()
                .is_none()
        );
        let mut different_request = saved.clone();
        different_request.request_id = "request-2".into();
        assert!(matches!(
            ManifestStore::inspect_reserved(&different_request),
            Err(ManifestError::Conflict(_))
        ));

        let audio = fs::read(&logical_wav).unwrap();
        let mut damaged = audio.clone();
        damaged[58] ^= 1;
        fs::write(&logical_wav, damaged).unwrap();
        assert!(matches!(
            ManifestStore::verify_reserved_audio(&saved),
            Err(ManifestError::Invalid(_))
        ));
        fs::write(&logical_wav, &audio).unwrap();

        let retained_wav = logical_wav.with_extension("retained.wav");
        fs::rename(&logical_wav, &retained_wav).unwrap();
        fs::write(&logical_wav, &audio).unwrap();
        assert!(matches!(
            ManifestStore::verify_reserved_audio(&saved),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(fs::read(&retained_wav).unwrap(), audio);
        fs::remove_file(&logical_wav).unwrap();
        fs::rename(&retained_wav, &logical_wav).unwrap();
        assert!(ManifestStore::verify_reserved_audio(&saved).is_ok());

        let original = fs::read(&journal_path).unwrap();
        let mut altered: Value = serde_json::from_slice(&original).unwrap();
        altered["bound_capture"]["binding"]["request_id"] = json!("request-2");
        fs::write(&journal_path, serde_json::to_vec(&altered).unwrap()).unwrap();
        assert!(
            matches!(read_bound_manifest(&journal_path), Err(ManifestError::Invalid(message)) if message.contains("checksum"))
        );
        assert!(logical_wav.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn read_only_lookup_reports_partial_missing_and_replaced_recordings() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};

        let temporary = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temporary.path()).unwrap();
        let directory = root.join("audio");
        fs::create_dir(&directory).unwrap();
        let db_path = root.join("legacy.db");
        let db = Connection::open(&db_path).unwrap();
        create_audio_table(&db);
        drop(db);
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let logical = directory.join("PART0001.WAV");
        let prepared = manifest(logical.clone(), "partial-audio", 2);
        let bytes = serde_json::to_vec(&prepared).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("partial-request", &bytes).unwrap()
        else {
            panic!("expected fresh reservation");
        };
        // A committed reservation without a journal stays missing: lookup does
        // not create either a WAV or a .capture.lock as a side effect.
        assert!(matches!(
            ManifestStore::lookup_reserved_read_only(&db_path, "partial-request", false),
            Err(ManifestError::Io(_))
        ));
        assert!(!logical.exists());
        assert!(!directory.join("partial-audio.capture.lock").exists());
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer.record_timing(timing(2)).unwrap();
        writer.append(&[0.25, -0.5]).unwrap();
        let report = writer
            .finish(FinishMode::Partial, Some("manual stop"))
            .unwrap();
        let journal_path = report.manifest_path;
        drop(writer);
        drop(registry);
        let before_wav = fs::read(&logical).unwrap();
        let before_journal = fs::read(&journal_path).unwrap();
        let before_db = fs::read(&db_path).unwrap();
        let summary = ManifestStore::lookup_reserved_read_only(&db_path, "partial-request", true)
            .unwrap()
            .unwrap();
        assert_eq!(summary.phase, ManifestPhase::Partial);
        assert_eq!((summary.received_frames, summary.durable_frames), (1, 1));
        assert!(!summary.audio_complete && summary.wav_verified);
        assert_eq!(summary.failure.as_deref(), Some("manual stop"));
        assert_eq!(fs::read(&logical).unwrap(), before_wav);
        assert_eq!(fs::read(&journal_path).unwrap(), before_journal);
        assert_eq!(fs::read(&db_path).unwrap(), before_db);

        // Same bytes at a replacement file are not the originally bound file.
        let original = directory.join("ORIGINAL.WAV");
        fs::rename(&logical, &original).unwrap();
        fs::write(&logical, &before_wav).unwrap();
        assert!(
            !ManifestStore::lookup_reserved_read_only(&db_path, "partial-request", false)
                .unwrap()
                .unwrap()
                .wav_verified
        );
        assert!(matches!(
            ManifestStore::lookup_reserved_read_only(&db_path, "partial-request", true),
            Err(ManifestError::Conflict(_))
        ));
        fs::write(&journal_path, b"not a journal").unwrap();
        assert!(matches!(
            ManifestStore::lookup_reserved_read_only(&db_path, "partial-request", false),
            Err(ManifestError::Invalid(_))
        ));
        assert!(ManifestStore::lookup_reserved_read_only(
            &root.join("absent.db"),
            "partial-request",
            false
        )
        .is_err());
    }

    #[cfg(windows)]
    fn save_operator_test_prefix(
        db: &Path,
        number: u8,
        frames: usize,
        operator: bool,
        allowed: bool,
    ) -> (String, PathBuf, PathBuf) {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};

        let request = format!("stopped-{number}");
        let wav = db.parent().unwrap().join(format!("STOP{number}.WAV"));
        let mut prepared = manifest(wav.clone(), &format!("audio-stopped-{number}"), 100);
        prepared.run_id = format!("run-stopped-{number}");
        prepared.config_snapshot = json!({
            "config_id":42,"config_name":"试验配置","selected_channels":[1,0],
            "analysis_duration":0.001,"analysis_window_offset_ms":0,
            "allow_incomplete_recording_analysis":allowed
        });
        let mut registry = CaptureRegistryV2::open(db).unwrap();
        let ReserveV2Outcome::New(permit) = registry
            .reserve(&request, &serde_json::to_vec(&prepared).unwrap())
            .unwrap()
        else {
            panic!("expected a fresh reservation");
        };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer.record_timing(timing(100)).unwrap();
        if frames != 0 {
            writer.append(&vec![0.125; frames * 2]).unwrap();
        }
        let report = if operator {
            let report = writer
                .finish_operator_partial(CLEAN_PARTIAL_REASON)
                .unwrap();
            assert_eq!(
                writer
                    .finish_operator_partial(CLEAN_PARTIAL_REASON)
                    .unwrap()
                    .wav,
                report.wav
            );
            report
        } else {
            let report = writer
                .finish(FinishMode::Partial, Some(CLEAN_PARTIAL_REASON))
                .unwrap();
            let before = fs::read(&report.manifest_path).unwrap();
            assert!(writer
                .finish_operator_partial(CLEAN_PARTIAL_REASON)
                .is_err());
            assert_eq!(fs::read(&report.manifest_path).unwrap(), before);
            report
        };
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        assert!(!report.audio_complete);
        (request, wav, report.manifest_path)
    }

    #[cfg(windows)]
    #[test]
    fn durable_operator_catalog_keeps_only_original_positive_operator_checkpoints() {
        let temporary = tempfile::tempdir().unwrap();
        let db = fs::canonicalize(temporary.path())
            .unwrap()
            .join("legacy.db");
        create_audio_table(&Connection::open(&db).unwrap());
        for (number, frames, operator, allowed, catalog, eligible) in [
            (1, 48, true, true, true, true),
            (2, 47, true, true, true, false),
            (3, 48, true, false, true, false),
            (4, 48, false, true, false, false),
            (5, 0, true, true, false, false),
        ] {
            let (request, _, journal) =
                save_operator_test_prefix(&db, number, frames, operator, allowed);
            let (body, file_id) = read_bound_review_checkpoint(&journal, true).unwrap();
            assert_eq!(body.has_original_operator_checkpoint(file_id), catalog);
            let expected = fs::read(&journal).unwrap();
            let lookup = ManifestStore::lookup_reserved_read_only(&db, &request, false)
                .unwrap()
                .unwrap();
            assert_eq!(lookup.metadata_state, ReservedMetadataState::NoRow);
            assert_eq!(lookup.review_available, eligible);
            let summary =
                ManifestStore::inspect_recoverable_partial(&db, &request, || false).unwrap();
            assert_eq!(summary.is_some(), catalog);
            if let Some(summary) = summary {
                assert_eq!(summary.request_id, request);
                assert_eq!(summary.config_id, 42);
                assert_eq!(summary.config_name, "试验配置");
                assert_eq!(summary.durable_frames, frames as u64);
                assert_eq!(summary.sample_rate, 48_000);
                assert_eq!(summary.record_date, metadata().record_date);
                assert_eq!(summary.eligible, eligible);
            }
            assert_eq!(
                ManifestStore::recover_partial_for_review(&db, &request, || false)
                    .unwrap()
                    .is_some(),
                eligible
            );
            assert_eq!(fs::read(&journal).unwrap(), expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn durable_operator_open_rejects_alias_rows_and_same_bytes_checkpoint_replacement() {
        use crate::record_analysis::{imported::RecordedReview, AnalysisError};

        let temporary = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temporary.path()).unwrap();
        let db = root.join("legacy.db");
        create_audio_table(&Connection::open(&db).unwrap());
        let (request, wav, journal) = save_operator_test_prefix(&db, 1, 48, true, true);
        assert!(matches!(
            ManifestStore::lookup_reserved_read_only_with_cancellation(&db, &request, true, || {
                true
            }),
            Err(ManifestError::Cancelled)
        ));
        let recover = || ManifestStore::recover_partial_for_review(&db, &request, || false);
        let original = recover().unwrap().unwrap();
        assert!(RecordedReview::open_partial(&db, &original, 42, || false).is_ok());

        let bytes = fs::read(&wav).unwrap();
        let mut damaged = bytes.clone();
        damaged[original.manifest().header_bytes as usize] ^= 1;
        fs::write(&wav, damaged).unwrap();
        // Proof reconstruction does no PCM I/O. The review hashes exactly
        // the reopened original payload and rejects the altered bytes.
        let proof = recover().unwrap().unwrap();
        assert!(matches!(
            RecordedReview::open_partial(&db, &proof, 42, || false),
            Err(AnalysisError::Manifest(_))
        ));
        fs::write(&wav, bytes).unwrap();

        let conn = Connection::open(&db).unwrap();
        let alias = original.manifest().audio_data_id.to_ascii_uppercase();
        conn.execute(
            "INSERT INTO audio_data_table(audio_data_id,file_path,product_model,sample_rate,record_date) VALUES (?1, 'unrelated.wav', 'test', 48000, '2026-11-21')",
            [&alias],
        ).unwrap();
        assert!(
            ManifestStore::inspect_recoverable_partial(&db, &request, || false)
                .unwrap()
                .unwrap()
                .eligible
        );
        assert!(recover().unwrap().is_none());
        assert!(RecordedReview::open_partial(&db, &original, 42, || false).is_err());
        conn.execute(
            "DELETE FROM audio_data_table WHERE audio_data_id=?1",
            [&alias],
        )
        .unwrap();
        drop(conn);

        let bytes = fs::read(&journal).unwrap();
        fs::rename(&journal, root.join("terminal-before-replacement.json")).unwrap();
        fs::write(&journal, bytes).unwrap();
        assert!(matches!(recover(), Err(ManifestError::Conflict(_))));
        assert!(
            !ManifestStore::lookup_reserved_read_only(&db, &request, false)
                .unwrap()
                .unwrap()
                .review_available
        );
    }

    #[cfg(windows)]
    #[test]
    fn recovered_partial_review_checks_order_and_frozen_vibration_roles() {
        let directory = tempfile::tempdir().unwrap();
        let mut frozen = manifest(directory.path().join("partial.wav"), "partial", 48_000);
        frozen.durable_frames = 24_000;
        let ordered = [7, 3, 6, 2, 1, 0];
        let mut eligible = |source: &[u16], selected: Value, vibration: Option<Value>, primary: Value| {
            frozen.source_channels = source.to_vec();
            frozen.config_snapshot = json!({
                "config_id":42, "allow_incomplete_recording_analysis":true,
                "analysis_window_offset_ms":0, "analysis_duration":0.2,
                "selected_channels":selected, "vibration_view_channel_index":primary,
                "channels":[{"channel_index":0}]
            });
            if let Some(vibration) = vibration {
                frozen.config_snapshot["vibration_channel_indices"] = vibration;
            }
            partial_review_enabled(&frozen)
        };
        for vibration in [json!([3,2]), json!([3,6,2,1,0])] {
            assert!(eligible(&ordered, json!(ordered), Some(vibration), json!(2)));
        }
        // Older scalar-only mono-vibration recordings are still reviewable.
        assert!(eligible(&[0], json!([0]), None, json!(0)));
        assert!(!eligible(&[0], json!([0]), Some(json!([0])), json!(0)));
        assert!(!eligible(&[0], json!([0]), None, json!(1)));
        assert!(!eligible(&[0], json!([]), None, Value::Null));
        assert!(!eligible(&[0,0], json!([0,0]), None, Value::Null));
        assert!(!eligible(&[0,1], json!([1,0]), None, Value::Null));
        assert!(!eligible(&[0,1,2,3,4,5,6], json!([0,1,2,3,4,5,6]), None, Value::Null));
        for vibration in [json!([0,1]), json!([]), json!("oops"), json!([2])] {
            assert!(!eligible(&[0,1], json!([0,1]), Some(vibration), json!(0)));
        }
        assert!(!eligible(&[0,1], json!([0,1]), Some(json!([2])), json!(2)));
    }

    #[cfg(windows)]
    #[test]
    fn historical_mono_vibration_partial_can_still_be_recovered_for_review() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};

        let temporary = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temporary.path()).unwrap();
        let db = directory.join("legacy.db");
        create_audio_table(&Connection::open(&db).unwrap());
        let prepared = CaptureManifest::new(
            "run-mono".into(), "audio-mono".into(), directory.join("MONO.WAV"),
            48_000, vec![0], 100, metadata(),
            json!({"config_id":42, "selected_channels":[0], "vibration_view_channel_index":0,
                "allow_incomplete_recording_analysis":true, "analysis_duration":0.001,
                "analysis_window_offset_ms":0}),
            json!({}), json!({}),
        ).unwrap();
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        let request = "stopped-mono";
        let ReserveV2Outcome::New(permit) = registry.reserve(request, &serde_json::to_vec(&prepared).unwrap()).unwrap()
        else { panic!("expected a fresh reservation"); };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer.record_timing(timing(100)).unwrap();
        writer.append(&[0.125; 48]).unwrap();
        writer.finish_operator_partial(CLEAN_PARTIAL_REASON).unwrap();
        drop(writer);
        drop(registry);

        let proof = ManifestStore::recover_partial_for_review(&db, request, || false).unwrap().unwrap();
        assert_eq!(proof.manifest().source_channels, [0]);
        assert_eq!(proof.manifest().durable_frames, 48);
        assert_eq!(proof.manifest().config_snapshot, prepared.config_snapshot);
    }

    #[cfg(windows)]
    #[test]
    fn verified_partial_review_uses_the_exact_frame_window_and_never_indexes_audio() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use crate::journaled_wav::ReservedCaptureFinalizer;
        use crate::record_analysis::{
            analyze_recording, analyze_verified_partial_recording, AnalysisError, JudgmentMetric,
        };

        let temporary = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temporary.path()).unwrap();
        let db_path = directory.join("legacy.db");
        create_audio_table(&Connection::open(&db_path).unwrap());

        for frames in [14_399, 14_400] {
            let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
            let request_id = format!("request-{frames}");
            let logical = directory.join(format!("P{frames}.WAV"));
            let mut prepared = manifest(logical.clone(), &format!("partial-{frames}"), 24_000);
            prepared.run_id = format!("run-{frames}");
            prepared.config_snapshot = json!({
                "config_id":42, "selected_channels":[1, 0], "vibration_view_channel_index":0,
                "allow_incomplete_recording_analysis":true,
                "analysis_window_offset_ms":100, "analysis_duration":0.2,
                "channels":[{
                    "channel_index":1, "fft_nfft":64, "stft_nfft":128,
                    "spl_average_upper_enabled":true, "spl_average_upper_limit":120.0
                }]
            });
            // An AI-required frozen plan remains acoustic-only on this path.
            prepared.judgment_ai_required = Some(true);
            prepared.calibration_snapshot = json!({"In2":{"deviation_value":1.0}});
            let bytes = serde_json::to_vec(&prepared).unwrap();
            let ReserveV2Outcome::New(permit) = registry.reserve(&request_id, &bytes).unwrap()
            else {
                panic!("expected a fresh reservation");
            };
            let mut writer = JournaledWav::create_reserved(permit).unwrap();
            writer.record_timing(timing(24_000)).unwrap();
            let samples: Vec<_> = (0..frames)
                .flat_map(|frame| {
                    let sound =
                        (0.15 * (f64::from(frame) * std::f64::consts::TAU / 48.0).sin()) as f32;
                    [sound, 0.0]
                })
                .collect();
            writer.append(&samples).unwrap();
            let report = writer
                .finish(FinishMode::Partial, Some(CLEAN_PARTIAL_REASON))
                .unwrap();
            assert_eq!(report.published_phase, ManifestPhase::Partial);
            let mut owner = ReservedCaptureFinalizer::from_writer(writer);
            let proof = owner.verify_partial_for_review().unwrap().unwrap();
            drop(owner);
            drop(registry);

            let wav = fs::read(&logical).unwrap();
            let journal = fs::read(&report.manifest_path).unwrap();
            let database = fs::read(&db_path).unwrap();
            let analyze =
                || analyze_verified_partial_recording(&db_path, &proof, &directory, || false);
            if frames == 14_399 {
                assert!(matches!(
                    analyze(),
                    Err(AnalysisError::Unavailable("录音未覆盖配置的分析窗口"))
                ));
                continue;
            }
            let analysis = analyze().unwrap();
            assert_eq!((analysis.start_frame, analysis.end_frame), (4_800, 14_400));
            assert_eq!(analysis.channels[0].source_channel, 1);
            assert!(
                analysis.channels[0].loudness.is_some()
                    && analysis.channels[0].stft_score.is_none()
            );
            assert!(analysis
                .judgment
                .checks
                .iter()
                .all(|check| check.metric != JudgmentMetric::Ai));
            assert!(
                analyze_recording(File::open(&logical).unwrap(), proof.manifest(), || false)
                    .is_err()
            );
            assert_eq!(fs::read(&logical).unwrap(), wav);
            assert_eq!(fs::read(&report.manifest_path).unwrap(), journal);
            assert_eq!(fs::read(&db_path).unwrap(), database);
            let state = ManifestStore::lookup_reserved_read_only(&db_path, &request_id, false)
                .unwrap()
                .unwrap();
            assert_eq!(state.metadata_state, ReservedMetadataState::NoRow);

            let mut altered = wav.clone();
            altered[proof.manifest().header_bytes as usize] ^= 1;
            fs::write(&logical, altered).unwrap();
            assert!(matches!(
                analyze(),
                Err(AnalysisError::Manifest(ManifestError::Invalid(_)))
            ));
            fs::write(&logical, &wav).unwrap();

            let previous_journal = directory.join("previous.capture.json");
            fs::rename(&report.manifest_path, &previous_journal).unwrap();
            fs::write(&report.manifest_path, &journal).unwrap();
            assert!(matches!(
                analyze(),
                Err(AnalysisError::Manifest(ManifestError::Conflict(_)))
            ));
            fs::remove_file(&report.manifest_path).unwrap();
            fs::rename(&previous_journal, &report.manifest_path).unwrap();

            fs::rename(&logical, directory.join("PREVIOUS.WAV")).unwrap();
            fs::write(&logical, &wav).unwrap();
            assert!(matches!(
                analyze(),
                Err(AnalysisError::Manifest(ManifestError::Conflict(_)))
            ));
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_writer_failures_preserve_request_and_existing_files() {
        use crate::anchored_wav::AnchorErrorKind;
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use crate::journaled_wav::{JournaledWav, ReservedWriterError};

        let temporary = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temporary.path()).unwrap();
        let db_path = directory.join("legacy.db");
        let db = Connection::open(&db_path).unwrap();
        create_audio_table(&db);
        drop(db);
        let path = directory.join("BOUND01.WAV");
        let prepared = manifest(path.clone(), "audio-1", 2);
        let bytes = serde_json::to_vec(&prepared).unwrap();
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("request-1", &bytes).unwrap() else {
            panic!("fresh reservation did not issue a permit");
        };
        fs::write(&path, b"some other file").unwrap();
        let Err(ReservedWriterError::Creation { reservation, error }) =
            JournaledWav::create_reserved(permit)
        else {
            panic!("an occupied leaf was accepted");
        };
        assert_eq!(error.kind, AnchorErrorKind::AlreadyExists);
        assert!(error.possible_file.is_none());
        assert_eq!(reservation.request_id, "request-1");
        assert_eq!(reservation.manifest_json, bytes);
        assert_eq!(fs::read(&path).unwrap(), b"some other file");
        assert!(!directory.join("audio-1.capture.json").exists());
        assert!(matches!(
            registry.reserve("request-1", &bytes).unwrap(),
            ReserveV2Outcome::ExistingV2NeedsRecovery(_)
        ));

        let new_path = directory.join("BOUND02.WAV");
        let mut prepared = manifest(new_path.clone(), "audio-2", 2);
        prepared.run_id = "run-2".into();
        let bytes = serde_json::to_vec(&prepared).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("request-2", &bytes).unwrap() else {
            panic!("different request did not issue a permit");
        };
        let existing_journal = directory.join("audio-2.capture.json");
        fs::write(&existing_journal, b"existing journal").unwrap();
        let Err(ReservedWriterError::Journal { reservation, error }) =
            JournaledWav::create_reserved(permit)
        else {
            panic!("an occupied journal was accepted");
        };
        assert_eq!(reservation.request_id, "request-2");
        assert_eq!(reservation.manifest_json, bytes);
        assert!(std::fs::exists(error.wav_path.unwrap()).unwrap());
        assert!(std::fs::exists(error.manifest_path.unwrap()).unwrap());
        assert_eq!(fs::metadata(&new_path).unwrap().len(), 58);
        assert_eq!(fs::read(&existing_journal).unwrap(), b"existing journal");
        assert!(matches!(
            registry.reserve("request-2", &bytes).unwrap(),
            ReserveV2Outcome::ExistingV2NeedsRecovery(_)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn bound_commit_uses_the_held_wav_and_original_registry() {
        check_bound_commit(false);
    }

    #[cfg(windows)]
    #[test]
    fn old_bound_commit_and_witness_remain_readable_without_a_new_date() {
        check_bound_commit(true);
    }

    #[cfg(windows)]
    fn check_bound_commit(use_old_witness: bool) {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use std::time::{Duration, UNIX_EPOCH};

        let temporary = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temporary.path()).unwrap();
        let db_path = directory.join("legacy.db");
        let db = Connection::open(&db_path).unwrap();
        create_audio_table(&db);
        drop(db);
        let logical = directory.join("COMMIT01.WAV");
        let prepared = manifest(logical.clone(), "bound-commit", 2);
        let bytes = serde_json::to_vec(&prepared).unwrap();
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("request", &bytes).unwrap() else {
            panic!("fresh recording did not receive a permit");
        };
        let (reservation, file, origin) = permit.create_empty_paired().unwrap().into_bound_parts();
        let spec = WavSpec {
            sample_rate: 48_000,
            channels: 2,
            expected_frames: 2,
        };
        let mut writer = WavStore::from_anchored(file, spec).unwrap();
        let mut journal =
            ManifestStore::create_bound(&reservation, origin, writer.anchored_file()).unwrap();
        // Clock evidence here is synthetic. The production caller must supply
        // qualified evidence from the actual source during acquisition.
        journal
            .record_timing_with_evidence(timing(2), evidence())
            .unwrap();
        writer.append(&[0.25, -0.25, 0.5, -0.5]).unwrap();
        let report = writer.finish(FinishMode::Complete);
        journal
            .mark_audio_durable_with_digest(&report, writer.durable_payload_digest().unwrap())
            .unwrap();
        assert!(journal
            .commit_bound_metadata(writer.anchored_file(), &mut registry)
            .is_err());
        journal.approve_timing().unwrap();

        let mut another_registry = CaptureRegistryV2::open(&db_path).unwrap();
        assert!(journal
            .commit_bound_metadata(writer.anchored_file(), &mut another_registry)
            .is_err());
        let moved = logical.with_extension("moved");
        assert!(fs::rename(&logical, &moved).is_err());
        assert!(journal.snapshot().bound_record_date.is_none());

        let mut db = Connection::open(&db_path).unwrap();
        if use_old_witness {
            let transaction = db.transaction().unwrap();
            let expected = expected_metadata_row(journal.snapshot()).unwrap();
            let digest = metadata_witness_digest(
                journal.snapshot(),
                journal.binding.as_ref().unwrap(),
                &expected,
            )
            .unwrap();
            transaction
                .execute(
                    "INSERT INTO audio_data_table VALUES (?1,?2,?3,?4,?5,NULL,NULL,?6,?7,?8)",
                    params![
                        expected.audio_data_id,
                        expected.file_path,
                        expected.product_model,
                        expected.sample_rate,
                        expected.record_date,
                        expected.barcode,
                        expected.analyse_config,
                        expected.config_content
                    ],
                )
                .unwrap();
            crate::capture_registry_v2::insert_metadata_commit_witness(
                &transaction,
                "request",
                &digest,
            )
            .unwrap();
            transaction.commit().unwrap();
        }
        assert_eq!(
            journal
                .commit_bound_metadata_with_clock(writer.anchored_file(), &mut registry, || {
                    assert!(
                        !use_old_witness,
                        "a previously witnessed date must be reused"
                    );
                    UNIX_EPOCH + Duration::new(1_794_844_800, 123_456_789)
                })
                .unwrap(),
            if use_old_witness {
                MetadataCommit::AlreadyPresent
            } else {
                MetadataCommit::Inserted
            }
        );
        assert_eq!(
            journal
                .commit_bound_metadata_with_clock(writer.anchored_file(), &mut registry, || {
                    panic!("the published recording date must not be reacquired")
                })
                .unwrap(),
            MetadataCommit::AlreadyPresent
        );
        let actual_date = "2026-11-17T00:00:00.123456+08:00";
        let expected_date = if use_old_witness {
            prepared.legacy.record_date.as_str()
        } else {
            actual_date
        };
        let row: (String, String, String) = db
            .query_row(
                "SELECT audio_data_id,file_path,record_date FROM audio_data_table",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "bound-commit".into(),
                report.path.to_str().unwrap().into(),
                expected_date.into()
            )
        );
        assert_ne!(report.path, logical);
        assert!(fs::rename(&logical, &moved).is_err());
        drop(journal);
        drop(writer);
        let saved = ManifestStore::verify_reserved_audio(&reservation).unwrap();
        assert_eq!(saved.phase, ManifestPhase::MetadataCommitted);
        assert_eq!(saved.legacy.record_date, prepared.legacy.record_date);
        assert_eq!(
            saved.bound_record_date.as_deref(),
            (!use_old_witness).then_some(actual_date)
        );
        let recovered = ManifestStore::lookup_reserved_read_only(&db_path, "request", false)
            .unwrap()
            .unwrap();
        assert_eq!(
            recovered.metadata_state,
            ReservedMetadataState::CommittedPresent
        );
    }

    #[cfg(windows)]
    struct JudgmentFixture {
        _directory: tempfile::TempDir,
        db_path: PathBuf,
        wav_path: PathBuf,
        manifest_path: PathBuf,
    }

    #[cfg(windows)]
    const JUDGMENT_REQUEST: &str = "judgment-request";
    #[cfg(windows)]
    const JUDGMENT_AUDIO: &str = "judgment-audio";

    #[cfg(windows)]
    impl JudgmentFixture {
        fn new() -> Self {
            Self::with_required_ai(false)
        }

        fn with_required_ai(required: bool) -> Self {
            use crate::capture_registry_v2::ReserveV2Outcome;
            let temporary = tempfile::tempdir().unwrap();
            let directory = fs::canonicalize(temporary.path()).unwrap();
            let db_path = directory.join("legacy.db");
            create_audio_table(&Connection::open(&db_path).unwrap());
            let wav_path = directory.join("JUDGMENT.WAV");
            let mut prepared = manifest(wav_path.clone(), JUDGMENT_AUDIO, 2);
            prepared.judgment_ai_required = Some(required);
            prepared.frozen_ai_tool = required.then(|| FrozenAiTool {
                toolchain_id: "fixture-tool".into(),
                revision: "a".repeat(64),
                timeout_ms: 1000,
            });
            let bytes = serde_json::to_vec(&prepared).unwrap();
            let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
            let ReserveV2Outcome::New(permit) = registry.reserve(JUDGMENT_REQUEST, &bytes).unwrap()
            else {
                panic!("fresh recording did not receive a permit");
            };
            let (receipt, file, origin) = permit.create_empty_paired().unwrap().into_bound_parts();
            let spec = WavSpec {
                sample_rate: 48_000,
                channels: 2,
                expected_frames: 2,
            };
            let mut writer = WavStore::from_anchored(file, spec).unwrap();
            let mut journal =
                ManifestStore::create_bound(&receipt, origin, writer.anchored_file()).unwrap();
            journal
                .record_timing_with_evidence(timing(2), evidence())
                .unwrap();
            writer.append(&[0.25, -0.25, 0.5, -0.5]).unwrap();
            let report = writer.finish(FinishMode::Complete);
            journal
                .mark_audio_durable_with_digest(&report, writer.durable_payload_digest().unwrap())
                .unwrap();
            journal.approve_timing().unwrap();
            assert_eq!(
                journal
                    .commit_bound_metadata(writer.anchored_file(), &mut registry)
                    .unwrap(),
                MetadataCommit::Inserted
            );
            Self {
                _directory: temporary,
                db_path,
                wav_path,
                manifest_path: journal.path().to_owned(),
            }
        }

        fn read(&self) -> Result<CommittedJudgment, ManifestError> {
            ManifestStore::read_committed_judgment(&self.db_path, JUDGMENT_REQUEST)
        }

        fn write(
            &self,
            label: JudgmentLabel,
            source: JudgmentSource,
        ) -> Result<CommittedJudgment, ManifestError> {
            ManifestStore::write_committed_judgment(
                &self.db_path,
                JUDGMENT_REQUEST,
                JUDGMENT_AUDIO,
                label,
                source,
            )
        }
    }

    #[cfg(windows)]
    #[test]
    fn ai_receipt_commits_with_the_label_and_preserves_an_existing_manual_decision() {
        let fixture = JudgmentFixture::with_required_ai(true);
        let mut db = Connection::open(&fixture.db_path).unwrap();
        crate::record_identity::install(&mut db).unwrap();
        db.execute_batch(
            "CREATE TABLE ai_receipt_fixture(request_id TEXT PRIMARY KEY);
            CREATE TRIGGER fail_label BEFORE UPDATE OF labels ON audio_data_table
            BEGIN SELECT RAISE(ABORT, 'fixture label failure'); END;",
        )
        .unwrap();
        let publish = || {
            ManifestStore::write_committed_ai_analysis(
                &fixture.db_path,
                JUDGMENT_REQUEST,
                JUDGMENT_AUDIO,
                Some(JudgmentLabel::Ok),
                |tx, manifest| {
                    assert_eq!(
                        manifest.frozen_ai_tool.as_ref().unwrap().toolchain_id,
                        "fixture-tool"
                    );
                    tx.execute("INSERT INTO ai_receipt_fixture VALUES ('attempt')", [])
                        .map_err(metadata_database_error)?;
                    Ok(())
                },
            )
        };
        let count = || {
            db.query_row("SELECT count(*) FROM ai_receipt_fixture", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert!(publish().is_err());
        assert_eq!(count(), 0);
        assert_eq!(fixture.read().unwrap().label, None);
        db.execute_batch("DROP TRIGGER fail_label").unwrap();
        let manual = fixture
            .write(JudgmentLabel::Ng, JudgmentSource::Manual)
            .unwrap();
        assert_eq!(publish().unwrap(), manual);
        assert_eq!(count(), 1);
        assert_eq!(fixture.read().unwrap(), manual);
    }

    #[cfg(windows)]
    fn deletion_identity(db: &mut Connection) -> crate::record_identity::RecordIdentity {
        let row = metadata_row(db, JUDGMENT_AUDIO).unwrap().unwrap();
        let labels =
            ManifestStore::read_committed_judgment(Path::new(db.path().unwrap()), JUDGMENT_REQUEST)
                .unwrap();
        let snapshot = crate::record_delete::RecordSnapshot {
            audio_data_id: row.audio_data_id,
            file_path: row.file_path,
            sample_rate: row.sample_rate,
            record_date: Some(row.record_date),
            product_model: Some(row.product_model),
            barcode: row.barcode,
            labels: labels.label,
            label_source: labels.label_source,
            analyse_config: row.analyse_config,
        };
        crate::record_identity::install(db).unwrap();
        crate::record_delete::prepare_delete_identities(db, &[snapshot], || false)
            .unwrap()
            .pop()
            .unwrap()
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn verified_record_delete_preserves_native_witness_and_journal_with_or_without_wav() {
        for missing in [false, true] {
            let fixture = JudgmentFixture::new();
            let mut db = Connection::open(&fixture.db_path).unwrap();
            let before_journal = fs::read(&fixture.manifest_path).unwrap();
            let witness =
                |db: &Connection| {
                    db.query_row(
                "SELECT witness_sha256 FROM capture_metadata_commits_v2 WHERE request_id=?1",
                [JUDGMENT_REQUEST], |row| row.get::<_, Vec<u8>>(0),
            ).unwrap()
                };
            let before_witness = witness(&db);
            if missing {
                fs::remove_file(&fixture.wav_path).unwrap();
            }
            let identity = deletion_identity(&mut db);
            assert_eq!(identity.has_audio_file(), !missing);
            assert_eq!(
                crate::record_delete::delete_verified(&mut db, &identity, 0, || false)
                    .unwrap()
                    .record_id,
                JUDGMENT_AUDIO
            );
            assert!(metadata_row(&db, JUDGMENT_AUDIO).unwrap().is_none());
            assert!(!fixture.wav_path.exists());
            assert_eq!(fs::read(&fixture.manifest_path).unwrap(), before_journal);
            assert_eq!(witness(&db), before_witness);
            assert_eq!(
                ManifestStore::lookup_reserved_read_only(&fixture.db_path, JUDGMENT_REQUEST, false)
                    .unwrap()
                    .unwrap()
                    .metadata_state,
                ReservedMetadataState::CommittedMissing
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn verified_record_delete_rejects_wav_payload_that_differs_from_the_native_witness() {
        use std::io::Write;

        let fixture = JudgmentFixture::new();
        let mut db = Connection::open(&fixture.db_path).unwrap();
        let mut wav = OpenOptions::new()
            .write(true)
            .open(&fixture.wav_path)
            .unwrap();
        wav.seek(SeekFrom::End(-4)).unwrap();
        wav.write_all(&0.125_f32.to_le_bytes()).unwrap();
        drop(wav);
        let identity = deletion_identity(&mut db);
        assert!(identity.has_audio_file());
        let tampered = fs::read(&fixture.wav_path).unwrap();
        let error =
            crate::record_delete::delete_verified(&mut db, &identity, 0, || false).unwrap_err();
        assert_eq!(error.0, "UNPROVEN_RECORD");
        assert!(metadata_row(&db, JUDGMENT_AUDIO).unwrap().is_some());
        assert_eq!(fs::read(&fixture.wav_path).unwrap(), tampered);
    }

    #[cfg(windows)]
    #[test]
    fn committed_judgment_keeps_legacy_snapshot_and_manual_precedence() {
        use JudgmentLabel::{Ng, Ok as Pass};
        use JudgmentSource::{Auto, Manual};
        let fixture = JudgmentFixture::new();
        let journal = fs::read(&fixture.manifest_path).unwrap();
        let mut db = Connection::open(&fixture.db_path).unwrap();
        crate::record_identity::install(&mut db).unwrap();
        assert_eq!(
            fixture.read().unwrap(),
            CommittedJudgment {
                audio_data_id: JUDGMENT_AUDIO.into(),
                label: None,
                label_source: None,
            }
        );
        let auto = fixture.write(Pass, Auto).unwrap();
        assert_eq!(auto.label.as_deref(), Some("OK"));
        assert_eq!(auto.label_source.as_deref(), Some("auto"));
        assert_eq!(fixture.write(Ng, Auto).unwrap(), auto);
        let manual = fixture.write(Ng, Manual).unwrap();
        assert_eq!(manual.label.as_deref(), Some("NG"));
        assert_eq!(manual.label_source.as_deref(), Some("manual"));
        assert_eq!(fixture.write(Pass, Auto).unwrap(), manual);
        assert_eq!(fixture.write(Ng, Manual).unwrap(), manual);
        assert_eq!(fixture.read().unwrap(), manual);
        let generation: i64 = db
            .query_row(
                "SELECT generation FROM jingchen_record_identity_meta",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            generation, 2,
            "only actual changes should advance the identity generation"
        );
        assert_eq!(fs::read(&fixture.manifest_path).unwrap(), journal);
        assert_eq!(
            ManifestStore::lookup_reserved_read_only(&fixture.db_path, JUDGMENT_REQUEST, true)
                .unwrap()
                .unwrap()
                .metadata_state,
            ReservedMetadataState::CommittedPresent
        );
        let saved = read_bound_manifest(&fixture.manifest_path)
            .unwrap()
            .manifest;
        assert_eq!(saved.judgment_ai_required, Some(false));
        let content: String = db
            .query_row("SELECT config_content FROM audio_data_table", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&content).unwrap(),
            saved.config_snapshot
        );
    }

    #[cfg(windows)]
    #[test]
    fn committed_judgment_serializes_with_the_old_writer() {
        let fixture = JudgmentFixture::new();
        let mut db = Connection::open(&fixture.db_path).unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "UPDATE audio_data_table SET labels='NG', label_source='manual' WHERE audio_data_id=?1",
            [JUDGMENT_AUDIO],
        )
        .unwrap();
        assert!(matches!(
            fixture.write(JudgmentLabel::Ok, JudgmentSource::Auto),
            Err(ManifestError::Database(_))
        ));
        tx.commit().unwrap();
        let actual = fixture
            .write(JudgmentLabel::Ok, JudgmentSource::Auto)
            .unwrap();
        assert_eq!(actual.label.as_deref(), Some("NG"));
        assert_eq!(actual.label_source.as_deref(), Some("manual"));
        assert_eq!(fixture.read().unwrap(), actual);
    }

    #[cfg(windows)]
    #[test]
    fn committed_judgment_rejects_wrong_id_replaced_wav_and_extra_writes() {
        let fixture = JudgmentFixture::new();
        let db = Connection::open(&fixture.db_path).unwrap();
        let original = fixture.read().unwrap();
        assert!(matches!(
            ManifestStore::write_committed_judgment(
                &fixture.db_path,
                JUDGMENT_REQUEST,
                "other-audio",
                JudgmentLabel::Ok,
                JudgmentSource::Manual
            ),
            Err(ManifestError::Conflict(_))
        ));
        db.execute_batch(
            "CREATE TABLE label_side_effect (label TEXT);
            CREATE TRIGGER update_unrelated AFTER UPDATE OF labels ON audio_data_table
            BEGIN INSERT INTO label_side_effect VALUES (NEW.labels); END;",
        )
        .unwrap();
        assert!(matches!(
            fixture.write(JudgmentLabel::Ok, JudgmentSource::Manual),
            Err(ManifestError::Conflict(_))
        ));
        let extra_rows: i64 = db
            .query_row("SELECT count(*) FROM label_side_effect", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(extra_rows, 0);
        assert_eq!(fixture.read().unwrap(), original);
        db.execute_batch("DROP TRIGGER update_unrelated").unwrap();
        let moved = fixture.wav_path.with_extension("preserved");
        fs::rename(&fixture.wav_path, &moved).unwrap();
        fs::copy(&moved, &fixture.wav_path).unwrap();
        assert!(matches!(
            fixture.write(JudgmentLabel::Ng, JudgmentSource::Manual),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(fixture.read().unwrap(), original);
    }

    #[cfg(windows)]
    #[test]
    fn reserved_commit_witness_survives_a_failed_terminal_journal_publish() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        use ReservedMetadataState::*;

        let temporary = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temporary.path()).unwrap();
        let db_path = directory.join("legacy.db");
        let db = Connection::open(&db_path).unwrap();
        create_audio_table(&db);
        let prepared = manifest(directory.join("COMMIT02.WAV"), "bound-recovery", 2);
        let bytes = serde_json::to_vec(&prepared).unwrap();
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("metadata-window", &bytes).unwrap()
        else {
            panic!("fresh recording did not receive a permit");
        };
        let (reservation, file, origin) = permit.create_empty_paired().unwrap().into_bound_parts();
        let spec = WavSpec {
            sample_rate: 48_000,
            channels: 2,
            expected_frames: 2,
        };
        let mut writer = WavStore::from_anchored(file, spec).unwrap();
        let mut journal =
            ManifestStore::create_bound(&reservation, origin, writer.anchored_file()).unwrap();
        journal
            .record_timing_with_evidence(timing(2), evidence())
            .unwrap();
        writer.append(&[0.25, -0.25, 0.5, -0.5]).unwrap();
        let report = writer.finish(FinishMode::Complete);
        journal
            .mark_audio_durable_with_digest(&report, writer.durable_payload_digest().unwrap())
            .unwrap();
        journal.approve_timing().unwrap();

        let lookup = |verify_wav| {
            ManifestStore::lookup_reserved_read_only(&db_path, "metadata-window", verify_wav)
                .unwrap()
                .unwrap()
        };
        let row_counts = || -> (i64, i64) {
            db.query_row("SELECT (SELECT count(*) FROM audio_data_table), (SELECT count(*) FROM capture_metadata_commits_v2)", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap()
        };
        assert_eq!(lookup(false).metadata_state, NoRow);
        db.execute_batch("DROP TABLE capture_metadata_commits_v2;")
            .unwrap();
        let row = expected_metadata_row(journal.snapshot()).unwrap();
        db.execute(
            "INSERT INTO audio_data_table VALUES (?1,?2,?3,?4,?5,NULL,NULL,?6,?7,?8)",
            params![
                row.audio_data_id,
                row.file_path,
                row.product_model,
                row.sample_rate,
                row.record_date,
                row.barcode,
                row.analyse_config,
                row.config_content
            ],
        )
        .unwrap();
        assert_eq!(lookup(false).metadata_state, UnattributedMatch);
        let witness_objects: i64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='capture_metadata_commits_v2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(witness_objects, 0);
        // Reopening makes only the additive schema change; the historical
        // row is not rewritten or retrospectively assigned a witness.
        assert!(matches!(
            journal.commit_bound_metadata_with_clock(writer.anchored_file(), &mut registry, || {
                panic!("a pre-existing row cannot authorize staging a timestamp")
            }),
            Err(ManifestError::Conflict(_))
        ));
        assert!(journal.snapshot().bound_record_date.is_none());
        db.execute_batch("UPDATE audio_data_table SET product_model='changed';")
            .unwrap();
        assert_eq!(lookup(false).metadata_state, UnattributedConflict);
        db.execute_batch("DELETE FROM audio_data_table;").unwrap();

        // Simulate a database failure after the creation date is durable but
        // before the witness and business metadata transaction commits.
        assert!(matches!(
            journal.commit_bound_metadata(writer.anchored_file(), &mut registry),
            Err(ManifestError::Database(_))
        ));
        assert_eq!(lookup(false).metadata_state, NoRow);
        let original_date = journal.snapshot().bound_record_date.clone().unwrap();
        let saved_date = read_bound_manifest(journal.path())
            .unwrap()
            .manifest
            .bound_record_date;
        assert_eq!(saved_date.as_deref(), Some(original_date.as_str()));
        drop(CaptureRegistryV2::open(&db_path).unwrap());
        assert_eq!(row_counts(), (0, 0));

        // Deny delete sharing on the current manifest, preventing the actual
        // Windows replacement while leaving reads and SQLite commits available.
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(journal.path())
            .unwrap();
        assert!(matches!(
            journal.commit_bound_metadata_with_clock(writer.anchored_file(), &mut registry, || {
                panic!("a retried insert must use the durable date")
            }),
            Err(ManifestError::JournalAfterDatabaseCommit(_))
        ));
        assert_eq!(row_counts(), (1, 1));
        let journal_path = journal.path().to_owned();
        drop(locked);
        drop(journal);
        drop(writer);
        drop(registry);
        let recovered = lookup(true);
        assert_eq!(recovered.metadata_state, CommittedPresent);
        assert_eq!(recovered.phase, ManifestPhase::AudioDurable);
        assert!(recovered.wav_verified);

        db.execute_batch("UPDATE audio_data_table SET labels='OK',label_source='manual';")
            .unwrap();
        assert_eq!(lookup(false).metadata_state, CommittedPresent);
        db.execute_batch("UPDATE audio_data_table SET sample_rate=1;")
            .unwrap();
        assert_eq!(lookup(false).metadata_state, CommittedConflict);
        db.execute_batch("DELETE FROM audio_data_table;").unwrap();
        assert_eq!(lookup(false).metadata_state, CommittedMissing);
        assert_eq!(row_counts(), (0, 1));
        for sql in [
            "UPDATE capture_metadata_commits_v2 SET witness_sha256=zeroblob(32)",
            "DELETE FROM capture_metadata_commits_v2",
            "INSERT OR REPLACE INTO capture_metadata_commits_v2 VALUES ('metadata-window',zeroblob(32))",
        ] {
            assert!(db.execute_batch(sql).is_err(), "{sql}");
        }
        let mut checkpoint = read_bound_manifest(&journal_path).unwrap();
        checkpoint.manifest.bound_record_date = Some("1900-01-01T00:00:00.000001+08:00".into());
        write_bound_manifest(
            &journal_path,
            &checkpoint.manifest,
            &checkpoint.binding,
            true,
        )
        .unwrap();
        assert_eq!(lookup(false).metadata_state, WitnessMismatch);
        db.execute_batch("DROP TABLE audio_data_table;").unwrap();
        assert!(
            matches!(ManifestStore::lookup_reserved_read_only(&db_path, "metadata-window", false), Err(ManifestError::Database(message)) if message.contains("audio_data_table is missing"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn known_empty_failure_settles_reserved_finalizer_without_indexing_audio() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use crate::journaled_wav::ReservedCaptureFinalizer;

        let temporary = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temporary.path()).unwrap();
        let db_path = directory.join("legacy.db");
        create_audio_table(&Connection::open(&db_path).unwrap());
        let prepared = manifest(directory.join("BOUND00.WAV"), "empty-failure", 2);
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let bytes = serde_json::to_vec(&prepared).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("request-empty", &bytes).unwrap()
        else {
            panic!("fresh recording did not receive a permit");
        };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        let reason = "input clock changed before the first frame";
        let report = writer.finish(FinishMode::Partial, Some(reason)).unwrap();
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        assert_eq!(report.wav.durable_frames, 0);
        assert!(report.wav.header_durable);

        let mut owner = ReservedCaptureFinalizer::from_writer(writer);
        owner.verify_preserved_audio().unwrap();
        assert!(!owner.is_audio_complete());
        assert!(owner.commit_fresh_source_metadata(&mut registry).is_err());
        drop(owner);

        let preserved = ManifestStore::lookup_reserved_read_only(&db_path, "request-empty", false)
            .unwrap()
            .unwrap();
        assert_eq!(preserved.phase, ManifestPhase::Partial);
        assert_eq!(preserved.failure.as_deref(), Some(reason));
        assert_eq!(preserved.metadata_state, ReservedMetadataState::NoRow);
        assert_eq!(fs::metadata(&preserved.wav_path).unwrap().len(), 58);

        // A restart lookup can verify the original empty failure WAV without
        // treating its header as an audio prefix or permitting review/commit.
        let checked = ManifestStore::lookup_reserved_read_only(&db_path, "request-empty", true)
            .unwrap()
            .unwrap();
        assert!(checked.wav_verified);
        assert!(!checked.prefix_wav_verified && checked.prefix_checkpoint.is_none());
        assert!(!checked.review_available && !checked.audio_complete);
        assert_eq!((checked.received_frames, checked.written_frames, checked.durable_frames), (0, 0, 0));

        let logical_wav = directory.join("BOUND00.WAV");
        let original = fs::read(&logical_wav).unwrap();
        let checkpoint = read_bound_manifest(&checked.manifest_path).unwrap();
        let mut wav = File::open(&logical_wav).unwrap();
        assert!(verify_recorded_wav_digest_reader_cancellable(
            &checkpoint.manifest,
            &mut wav,
            &|| false,
        )
        .is_err());
        let calls = std::cell::Cell::new(0);
        assert!(matches!(
            verify_wav_digest_reader_cancellable(&checkpoint.manifest, &mut wav, &|| {
                calls.set(calls.get() + 1);
                calls.get() >= 3
            }, true),
            Err(ManifestError::Cancelled)
        ));
        drop(wav);

        let mut bad_header = original.clone();
        bad_header[54] ^= 1;
        let mut trailing = original.clone();
        trailing.push(0);
        for invalid in [&bad_header[..], &trailing[..], &original[..57]] {
            fs::write(&logical_wav, invalid).unwrap();
            assert!(ManifestStore::lookup_reserved_read_only(&db_path, "request-empty", true).is_err());
        }
        fs::write(&logical_wav, &original).unwrap();
        assert!(ManifestStore::lookup_reserved_read_only(&db_path, "request-empty", true)
            .unwrap().unwrap().wav_verified);

        // Identical bytes at a replacement path must not impersonate the
        // file identity that the reservation bound before the failure.
        let moved = directory.join("MOVED00.WAV");
        fs::rename(&logical_wav, &moved).unwrap();
        fs::write(&logical_wav, &original).unwrap();
        assert!(matches!(
            ManifestStore::lookup_reserved_read_only(&db_path, "request-empty", true),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(fs::read(&moved).unwrap(), original);
    }

    #[cfg(windows)]
    #[test]
    fn crashed_reserved_writer_leaves_same_wav_prefix_verified_by_original_reservation() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};

        const CHILD_ROOT: &str = "JINGCHEN_TEST_RESERVED_CRASH_ROOT";
        let child_root = std::env::var_os(CHILD_ROOT);
        let temporary = child_root.is_none().then(|| tempfile::tempdir().unwrap());
        let directory = child_root
            .map(PathBuf::from)
            .unwrap_or_else(|| fs::canonicalize(temporary.as_ref().unwrap().path()).unwrap());
        let db_path = directory.join("legacy.db");
        let prepared = manifest(directory.join("BOUND01.WAV"), "crash", 4);
        let bytes = serde_json::to_vec(&prepared).unwrap();

        if temporary.is_none() {
            let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
            let ReserveV2Outcome::New(permit) = registry.reserve("request-crash", &bytes).unwrap()
            else {
                panic!("child did not get creation permit");
            };
            let mut writer = JournaledWav::create_reserved(permit).unwrap();
            writer.record_timing(timing(4)).unwrap();
            writer.append(&[0.5, -0.5, 0.25, -0.25]).unwrap();
            assert_eq!(writer.sync().unwrap().wav.durable_frames, 2);
            std::process::exit(0); // No writer or journal destructor runs.
        }

        let db = Connection::open(&db_path).unwrap();
        create_audio_table(&db);
        drop(db);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("capture_manifest::tests::crashed_reserved_writer_leaves_same_wav_prefix_verified_by_original_reservation")
            .arg("--test-threads=1")
            .env(CHILD_ROOT, &directory)
            .status()
            .unwrap();
        assert!(status.success());
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::ExistingV2NeedsRecovery(reservation) =
            registry.reserve("request-crash", &bytes).unwrap()
        else {
            panic!("crashed reservation allowed another writer");
        };
        let verified = ManifestStore::verify_reserved_audio(&reservation).unwrap();
        assert_eq!(verified.phase, ManifestPhase::Capturing);
        assert_eq!(verified.durable_frames, 2);
        assert!(!verified.audio_complete);
        let db = Connection::open(db_path).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM main.audio_data_table", [], |row| row
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
    }

    fn timing(frames: u64) -> CaptureBounds {
        CaptureBounds {
            requested_monotonic_seconds: 1.0,
            attach_sample: 0,
            attach_monotonic_seconds: 1.0 + 0.5 / 48_000.0,
            timing_quality: TimingQuality::EstimatedCaptureClock,
            warmup_frames: 2400,
            target_frames: frames,
            retained_start: 2400,
            retained_end: 2400 + frames,
        }
    }

    // Synthetic evidence exercises the durable gate; it is not evidence that
    // any real device or callback clock has been calibrated.
    fn evidence() -> ClockEvidence {
        ClockEvidence {
            version: 1,
            source: ClockEvidenceSource::CalibratedWasapiQpc,
            calibration_revision: 1,
            max_error_seconds: 0.1 / 48_000.0,
        }
    }

    fn candidate_plan(low: u64, high: u64, target: u64) -> CandidateCoverage {
        CandidateCoverage::new(
            CandidateRange {
                earliest: low,
                latest: high,
                sample_rate: 48_000,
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
            target,
        )
        .unwrap()
    }

    fn candidate_bounds() -> CaptureBounds {
        CaptureBounds {
            requested_monotonic_seconds: 0.1,
            attach_monotonic_seconds: 0.1,
            attach_sample: 100,
            timing_quality: TimingQuality::UnverifiedCaptureClock,
            warmup_frames: 2_400,
            target_frames: 6,
            retained_start: 2_500,
            retained_end: 2_506,
        }
    }

    #[test]
    fn candidate_envelope_syncs_without_claiming_a_business_window_or_storing_float_time() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("candidate.wav");
        let plan = candidate_plan(100, 102, 4);
        let prepared = manifest(path, "candidate", 6)
            .with_candidate_coverage(
                &plan,
                Some(TriggerOrigin::Plc {
                    worker_generation: 11,
                    sequence: 2,
                }),
            )
            .unwrap();
        assert_eq!(prepared.version, CANDIDATE_MANIFEST_VERSION);
        let mut writer = JournaledWav::create_new(directory.path(), prepared).unwrap();
        writer
            .record_candidate_timing(candidate_bounds(), 7)
            .unwrap();
        writer.append(&[0.1; 12]).unwrap();
        let complete = writer.finish(FinishMode::Complete, None).unwrap();
        assert_eq!(complete.published_phase, ManifestPhase::EnvelopeDurable);
        assert!(complete.envelope_durable);
        assert!(!complete.audio_complete);
        let journal_path = complete.manifest_path.clone();
        drop(writer);

        let mut journal = ManifestStore::open(&journal_path).unwrap();
        let saved = journal.snapshot();
        assert_eq!(saved.phase, ManifestPhase::EnvelopeDurable);
        assert!(!saved.audio_complete);
        assert!(saved.timing.is_none());
        let coverage = saved.candidate_coverage.as_ref().unwrap();
        assert_eq!(
            (
                coverage.earliest_attach,
                coverage.latest_attach,
                coverage.business_target_frames
            ),
            (100, 102, 4)
        );
        verify_recorded_wav_digest(saved).unwrap();
        let digest = saved.payload_digest.unwrap();
        journal
            .mark_audio_durable_with_digest(&complete.wav, digest)
            .unwrap();
        let mut changed_digest = digest;
        changed_digest.sha256[0] ^= 1;
        assert!(matches!(
            journal.mark_audio_durable_with_digest(&complete.wav, changed_digest),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(journal.snapshot().payload_digest, Some(digest));
        assert!(journal.approve_timing().is_err());
        assert!(journal
            .record_timing_with_evidence(candidate_bounds(), evidence())
            .is_err());
        let mut db = database();
        assert!(journal.commit_metadata(&mut db).is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(journal
            .mark_partial(
                &complete.wav,
                "should not replace a finalized envelope".into()
            )
            .is_err());
        let mut forged = journal.snapshot().clone();
        forged.timing = Some(CaptureTiming {
            bounds: candidate_bounds(),
            approved: true,
            clock_evidence: Some(evidence()),
            fresh_source_generation: None,
        });
        assert!(forged.validate().is_err());
        forged.timing = None;
        forged.phase = ManifestPhase::MetadataCommitted;
        assert!(forged.validate().is_err());
        forged.phase = ManifestPhase::AudioDurable;
        forged.audio_complete = true;
        assert!(forged.validate().is_err());
        forged.phase = ManifestPhase::EnvelopeDurable;
        forged.audio_complete = false;
        forged.payload_digest = None;
        assert!(forged.validate().is_err());
        forged = journal.snapshot().clone();
        forged.candidate_coverage.as_mut().unwrap().saved_end += 1;
        assert!(forged.validate().is_err());
        forged = journal.snapshot().clone();
        forged.version = MANIFEST_VERSION;
        assert!(forged.validate().is_err());
    }

    #[test]
    fn candidate_barrier_rejects_wrong_generation_and_v1_timing() {
        for mode in 0..4 {
            let directory = tempfile::tempdir().unwrap();
            let prepared = manifest(directory.path().join("candidate.wav"), "candidate", 6)
                .with_candidate_coverage(&candidate_plan(100, 102, 4), None)
                .unwrap();
            let mut writer = JournaledWav::create_new(directory.path(), prepared).unwrap();
            let result = match mode {
                0 => writer.record_timing(candidate_bounds()),
                1 => writer.record_candidate_timing(candidate_bounds(), 8),
                2 => {
                    let mut bounds = candidate_bounds();
                    bounds.attach_sample += 1;
                    writer.record_candidate_timing(bounds, 7)
                }
                _ => writer.append(&[0.1; 12]),
            };
            assert!(result.is_err());
            assert!(!writer.report().audio_complete);
            assert!(!writer.report().envelope_durable);
            assert!(writer.append(&[0.1; 12]).is_err());
        }
    }

    #[test]
    fn unique_declared_candidate_is_still_only_an_unapproved_envelope() {
        let directory = tempfile::tempdir().unwrap();
        let prepared = manifest(directory.path().join("unique.wav"), "unique", 4)
            .with_candidate_coverage(&candidate_plan(100, 100, 4), None)
            .unwrap();
        let mut bounds = candidate_bounds();
        bounds.target_frames = 4;
        bounds.retained_end = 2_504;
        let mut writer = JournaledWav::create_new(directory.path(), prepared).unwrap();
        writer.record_candidate_timing(bounds, 7).unwrap();
        writer.append(&[0.2; 8]).unwrap();
        let complete = writer.finish(FinishMode::Complete, None).unwrap();
        assert!(complete.envelope_durable);
        assert!(!complete.audio_complete);
        let path = complete.manifest_path.clone();
        drop(writer);
        let mut journal = ManifestStore::open(&path).unwrap();
        assert!(journal.approve_timing().is_err());
        assert!(journal.commit_metadata(&mut database()).is_err());
    }

    #[test]
    fn dropped_candidate_envelope_marks_a_synced_partial_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let prepared = manifest(directory.path().join("partial.wav"), "partial", 6)
            .with_candidate_coverage(&candidate_plan(100, 102, 4), None)
            .unwrap();
        let mut writer = JournaledWav::create_new(directory.path(), prepared).unwrap();
        writer
            .record_candidate_timing(candidate_bounds(), 7)
            .unwrap();
        writer.append(&[0.2; 4]).unwrap();
        let checkpoint = writer.sync().unwrap();
        assert_eq!(checkpoint.wav.durable_frames, 2);
        let path = checkpoint.manifest_path;
        drop(writer);
        let mut journal = ManifestStore::open(&path).unwrap();
        assert_eq!(journal.snapshot().phase, ManifestPhase::Partial);
        assert_eq!(journal.snapshot().durable_frames, 2);
        assert!(!journal.snapshot().audio_complete);
        verify_recorded_wav_digest(journal.snapshot()).unwrap();
        assert!(journal.commit_metadata(&mut database()).is_err());
        assert!(journal.snapshot().wav_path.exists());
    }

    #[test]
    fn crashed_candidate_writer_preserves_the_last_synced_prefix_for_recovery() {
        const CHILD_ROOT: &str = "JINGCHEN_TEST_CANDIDATE_CRASH_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let directory = PathBuf::from(root);
            let prepared = manifest(directory.join("crash.wav"), "crash", 6)
                .with_candidate_coverage(&candidate_plan(100, 102, 4), None)
                .unwrap();
            let mut writer = JournaledWav::create_new(&directory, prepared).unwrap();
            writer
                .record_candidate_timing(candidate_bounds(), 7)
                .unwrap();
            writer.append(&[0.2; 4]).unwrap();
            assert_eq!(writer.sync().unwrap().wav.durable_frames, 2);
            // Bypass destructors to model a process crash after a checkpoint.
            std::process::exit(0);
        }
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact").arg("capture_manifest::tests::crashed_candidate_writer_preserves_the_last_synced_prefix_for_recovery")
            .arg("--test-threads=1").env(CHILD_ROOT, &directory).status().unwrap();
        assert!(result.success());
        let path = directory.join("crash.capture.json");
        let mut journal = ManifestStore::open(&path).unwrap();
        assert_eq!(journal.snapshot().phase, ManifestPhase::Capturing);
        assert_eq!(journal.snapshot().durable_frames, 2);
        assert!(!journal.snapshot().audio_complete);
        verify_recorded_wav_digest(journal.snapshot()).unwrap();
        assert!(journal.commit_metadata(&mut database()).is_err());
        assert!(journal.snapshot().wav_path.exists());
    }

    #[test]
    fn candidate_wav_spec_selects_rf64_when_guard_frames_cross_the_riff_limit() {
        let directory = tempfile::tempdir().unwrap();
        let last_riff_frames = (u64::from(u32::MAX) - 50) / 8;
        let narrow = candidate_plan(100, 100, last_riff_frames);
        let riff = manifest(
            directory.path().join("riff.wav"),
            "riff",
            narrow.saved_frames(),
        )
        .with_candidate_coverage(&narrow, None)
        .unwrap();
        assert_eq!(riff.container, ManifestContainer::Riff);
        let wider = candidate_plan(100, 102, last_riff_frames);
        let rf64 = manifest(
            directory.path().join("rf64.wav"),
            "rf64",
            wider.saved_frames(),
        )
        .with_candidate_coverage(&wider, None)
        .unwrap();
        assert_eq!(rf64.container, ManifestContainer::Rf64);
        assert_eq!(
            rf64.candidate_coverage.unwrap().business_target_frames,
            last_riff_frames
        );
    }

    #[test]
    fn v1_encoding_stays_readable_and_old_schema_rejects_real_v2() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct OldV1 {
            version: u32,
            run_id: Value,
            audio_data_id: Value,
            wav_path: Value,
            sample_rate: Value,
            container: Value,
            sample_format: Value,
            header_bytes: Value,
            source_channels: Value,
            expected_frames: Value,
            received_frames: Value,
            written_frames: Value,
            durable_frames: Value,
            header_durable: Value,
            #[serde(default)]
            payload_digest: Option<Value>,
            phase: Value,
            audio_complete: Value,
            failure: Value,
            legacy: Value,
            config_snapshot: Value,
            workorder_snapshot: Value,
            calibration_snapshot: Value,
            #[serde(default)]
            timing: Option<Value>,
        }
        let directory = tempfile::tempdir().unwrap();
        let v1 = manifest(directory.path().join("legacy.wav"), "legacy", 6);
        let value = serde_json::to_value(&v1).unwrap();
        assert!(value.get("candidate_coverage").is_none());
        assert_eq!(
            serde_json::from_value::<OldV1>(value).unwrap().version,
            MANIFEST_VERSION
        );
        let mut touched = v1.clone();
        touched.header_durable = true;
        assert!(touched
            .with_candidate_coverage(&candidate_plan(100, 102, 4), None)
            .is_err());
        let v2 = v1
            .with_candidate_coverage(&candidate_plan(100, 102, 4), None)
            .unwrap();
        let value = serde_json::to_value(&v2).unwrap();
        assert_eq!(value["version"], CANDIDATE_MANIFEST_VERSION);
        assert!(serde_json::from_value::<OldV1>(value).is_err());
    }

    #[test]
    fn synced_prefix_digest_and_final_digest_cannot_change_at_the_same_frame_count() {
        let (_directory, mut wav, mut journal) = fixture(2);
        wav.append(&[0.1, 0.2]).unwrap();
        let report = wav.sync().unwrap();
        let digest = wav.durable_payload_digest().unwrap();
        journal.checkpoint_with_digest(&report, digest).unwrap();
        let mut altered = digest;
        altered.sha256[0] ^= 1;
        assert!(matches!(
            journal.checkpoint_with_digest(&report, altered),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(journal.snapshot().payload_digest, Some(digest));
        wav.append(&[0.3, 0.4]).unwrap();
        let complete = wav.finish(FinishMode::Complete);
        let final_digest = wav.durable_payload_digest().unwrap();
        journal
            .mark_audio_durable_with_digest(&complete, final_digest)
            .unwrap();
        journal
            .mark_audio_durable_with_digest(&complete, final_digest)
            .unwrap();
        let path = journal.path().to_owned();
        let mut forged = final_digest;
        forged.sha256[1] ^= 1;
        assert!(matches!(
            journal.mark_audio_durable_with_digest(&complete, forged),
            Err(ManifestError::Conflict(_))
        ));
        drop(journal);
        let mut reopened = ManifestStore::open(&path).unwrap();
        reopened
            .mark_audio_durable_with_digest(&complete, final_digest)
            .unwrap();
        assert!(matches!(
            reopened.mark_audio_durable_with_digest(&complete, forged),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(reopened.snapshot().payload_digest, Some(final_digest));
    }

    #[test]
    fn partial_retry_cannot_overwrite_the_first_failure_reason() {
        let (_directory, mut wav, mut journal) = fixture(2);
        wav.append(&[0.1, 0.2]).unwrap();
        let mut report = wav.finish(FinishMode::Partial);
        report.error = Some("device invalidated".into());
        journal
            .mark_partial(&report, "device invalidated".into())
            .unwrap();
        let journal_path = journal.path().to_owned();
        let original = fs::read(&journal_path).unwrap();
        let mut later = report.clone();
        later.error = Some("disk failure".into());
        assert!(matches!(
            journal.checkpoint(&later),
            Err(ManifestError::Conflict(_))
        ));
        assert!(matches!(
            journal.mark_partial(&later, "disk failure".into()),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(fs::read(&journal_path).unwrap(), original);
        journal
            .mark_partial(&report, "device invalidated".into())
            .unwrap();
        drop(journal);
        let reopened = ManifestStore::open(&journal_path).unwrap();
        assert_eq!(
            reopened.snapshot().failure.as_deref(),
            Some("device invalidated")
        );
    }

    fn approve(journal: &mut ManifestStore, frames: u64) {
        journal
            .record_timing_with_evidence(timing(frames), evidence())
            .unwrap();
        journal.approve_timing().unwrap();
    }

    fn finish_with_digest(wav: &mut WavStore, journal: &mut ManifestStore) {
        let report = wav.finish(FinishMode::Complete);
        let digest = wav.durable_payload_digest().expect("complete WAV digest");
        journal
            .mark_audio_durable_with_digest(&report, digest)
            .unwrap();
    }

    fn readable_recording() -> (tempfile::TempDir, CaptureManifest, Vec<u8>) {
        let (directory, mut wav, mut journal) = fixture(2);
        wav.append(&[0.25, -0.5, 1.0, -1.0]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        let snapshot = journal.snapshot().clone();
        drop(wav);
        drop(journal);
        let bytes = fs::read(&snapshot.wav_path).unwrap();
        (directory, snapshot, bytes)
    }

    #[test]
    fn same_reader_checks_restore_cursor_for_valid_and_corrupt_wavs() {
        use std::io::Cursor;

        let (_directory, snapshot, bytes) = readable_recording();
        let mut reader = Cursor::new(bytes.clone());
        reader.set_position(11);
        validate_recorded_wav_header_reader(&snapshot, &mut reader).unwrap();
        assert_eq!(reader.position(), 11);
        verify_recorded_wav_digest_reader(&snapshot, &mut reader).unwrap();
        assert_eq!(reader.position(), 11);
        let mut wrong_digest = snapshot.clone();
        wrong_digest.payload_digest.as_mut().unwrap().sha256[0] ^= 1;
        assert!(verify_recorded_wav_digest_reader(&wrong_digest, &mut reader).is_err());
        assert_eq!(reader.position(), 11);
        reader.set_position(4096);
        validate_recorded_wav_header_reader(&snapshot, &mut reader).unwrap();
        verify_recorded_wav_digest_reader(&snapshot, &mut reader).unwrap();
        assert_eq!(reader.position(), 4096);

        let mut header_corrupt = bytes.clone();
        header_corrupt[0] ^= 1;
        let mut reader = Cursor::new(header_corrupt);
        reader.set_position(11);
        assert!(validate_recorded_wav_header_reader(&snapshot, &mut reader).is_err());
        assert_eq!(reader.position(), 11);
        assert!(verify_recorded_wav_digest_reader(&snapshot, &mut reader).is_err());
        assert_eq!(reader.position(), 11);

        let mut payload_corrupt = bytes.clone();
        payload_corrupt[58] ^= 1;
        let mut reader = Cursor::new(payload_corrupt);
        reader.set_position(11);
        validate_recorded_wav_header_reader(&snapshot, &mut reader).unwrap();
        assert!(verify_recorded_wav_digest_reader(&snapshot, &mut reader).is_err());
        assert_eq!(reader.position(), 11);

        let mut trailing = bytes;
        trailing.push(42);
        let mut reader = Cursor::new(trailing);
        reader.set_position(11);
        assert!(validate_recorded_wav_header_reader(&snapshot, &mut reader).is_err());
        assert_eq!(reader.position(), 11);
        assert!(verify_recorded_wav_digest_reader(&snapshot, &mut reader).is_err());
        assert_eq!(reader.position(), 11);
    }

    #[test]
    fn same_reader_header_check_accepts_empty_riff_and_rf64_without_payload_allocation() {
        use std::io::Cursor;

        let (directory, wav, journal) = fixture(2);
        let mut prepared = journal.snapshot().clone();
        prepared.header_durable = true;
        let mut reader = Cursor::new(fs::read(&prepared.wav_path).unwrap());
        reader.set_position(7);
        validate_recorded_wav_header_reader(&prepared, &mut reader).unwrap();
        assert_eq!(reader.position(), 7);
        assert!(verify_recorded_wav_digest_reader(&prepared, &mut reader).is_err());
        assert_eq!(reader.position(), 7);
        drop(journal);
        drop(wav);

        let path = directory.path().join("large.wav");
        let frames = (u32::MAX as u64 / 8) + 100;
        let wav = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: 48_000,
                channels: 2,
                expected_frames: frames,
            },
        )
        .unwrap();
        let mut prepared = manifest(path.clone(), "large-1", frames);
        prepared.header_durable = true;
        assert_eq!(prepared.container, ManifestContainer::Rf64);
        let mut reader = Cursor::new(fs::read(path).unwrap());
        reader.set_position(13);
        validate_recorded_wav_header_reader(&prepared, &mut reader).unwrap();
        assert_eq!(reader.position(), 13);
        drop(wav);
    }

    #[test]
    fn empty_failure_witness_requires_zero_counts_exact_digest_and_generated_header() {
        use std::io::Cursor;

        let (_directory, mut wav, mut journal) = fixture(2);
        let report = wav.finish(FinishMode::Partial);
        journal
            .mark_partial_with_digest(
                &report,
                "stopped before the first frame".into(),
                wav.durable_payload_digest().unwrap(),
            )
            .unwrap();
        drop(wav);
        let manifest = journal.snapshot();
        let bytes = fs::read(&manifest.wav_path).unwrap();
        let mut reader = Cursor::new(bytes.clone());
        reader.set_position(7);
        verify_empty_failure_wav_reader(manifest, &mut reader).unwrap();
        assert_eq!(reader.position(), 7);

        let mut unknown = manifest.clone();
        unknown.payload_digest = None;
        assert!(verify_empty_failure_wav_reader(&unknown, &mut reader).is_err());
        let mut wrong_digest = manifest.clone();
        wrong_digest.payload_digest.as_mut().unwrap().sha256[0] ^= 1;
        assert!(verify_empty_failure_wav_reader(&wrong_digest, &mut reader).is_err());
        let mut lost_frames = manifest.clone();
        lost_frames.received_frames = 1;
        assert!(verify_empty_failure_wav_reader(&lost_frames, &mut reader).is_err());
        let mut open_checkpoint = manifest.clone();
        open_checkpoint.phase = ManifestPhase::Capturing;
        open_checkpoint.failure = None;
        assert!(verify_empty_failure_wav_reader(&open_checkpoint, &mut reader).is_err());
        assert_eq!(reader.position(), 7);

        let mut bad_header = bytes.clone();
        bad_header[54] = 4;
        let mut trailing = bytes.clone();
        trailing.push(0);
        for corrupted in [bad_header, trailing, bytes[..57].to_vec()] {
            let mut reader = Cursor::new(corrupted);
            reader.set_position(7);
            assert!(verify_empty_failure_wav_reader(manifest, &mut reader).is_err());
            assert_eq!(reader.position(), 7);
        }
    }

    struct FaultingWavReader {
        cursor: std::io::Cursor<Vec<u8>>,
        fail_read_at: Option<u64>,
        fail_restore_to: Option<u64>,
        fail_seek_end_once: bool,
        grow_at_read: Option<u64>,
        grew: bool,
        max_read: usize,
    }

    impl Read for FaultingWavReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            self.max_read = self.max_read.max(output.len());
            let start = self.cursor.position();
            let count = if let Some(limit) = self.fail_read_at {
                if start >= limit {
                    return Err(io::Error::other("injected WAV read failure"));
                }
                output.len().min((limit - start) as usize)
            } else {
                output.len()
            };
            let read = self.cursor.read(&mut output[..count])?;
            if !self.grew && self.grow_at_read.is_some_and(|offset| start >= offset) {
                self.cursor.get_mut().push(42);
                self.grew = true;
            }
            Ok(read)
        }
    }

    impl Seek for FaultingWavReader {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            if matches!(position, SeekFrom::End(0)) && self.fail_seek_end_once {
                self.fail_seek_end_once = false;
                return Err(io::Error::other("injected length seek failure"));
            }
            if matches!(position, SeekFrom::Start(value) if Some(value) == self.fail_restore_to) {
                return Err(io::Error::other("injected cursor restore failure"));
            }
            self.cursor.seek(position)
        }
    }

    #[test]
    fn same_reader_restores_after_header_and_payload_io_failures() {
        use std::io::Cursor;

        let (_directory, snapshot, bytes) = readable_recording();
        for (limit, check_payload) in [(10, false), (58, true)] {
            let mut reader = FaultingWavReader {
                cursor: Cursor::new(bytes.clone()),
                fail_read_at: Some(limit),
                fail_restore_to: None,
                fail_seek_end_once: false,
                grow_at_read: None,
                grew: false,
                max_read: 0,
            };
            reader.cursor.set_position(11);
            let error = if check_payload {
                verify_recorded_wav_digest_reader(&snapshot, &mut reader)
            } else {
                validate_recorded_wav_header_reader(&snapshot, &mut reader)
            }
            .unwrap_err();
            assert!(error.to_string().contains("injected WAV read failure"));
            assert_eq!(reader.cursor.position(), 11);
            assert!(reader.max_read <= 64 * 1024);
            assert_eq!(reader.cursor.into_inner(), bytes);
        }

        let mut reader = FaultingWavReader {
            cursor: Cursor::new(bytes),
            fail_read_at: Some(58),
            fail_restore_to: Some(11),
            fail_seek_end_once: false,
            grow_at_read: None,
            grew: false,
            max_read: 0,
        };
        reader.cursor.set_position(11);
        let error = verify_recorded_wav_digest_reader(&snapshot, &mut reader).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("cannot restore WAV position"));
        assert!(message.contains("injected cursor restore failure"));
        assert!(message.contains("injected WAV read failure"));

        let mut reader = FaultingWavReader {
            cursor: Cursor::new(reader.cursor.into_inner()),
            fail_read_at: None,
            fail_restore_to: None,
            fail_seek_end_once: true,
            grow_at_read: None,
            grew: false,
            max_read: 0,
        };
        reader.cursor.set_position(11);
        let error = validate_recorded_wav_header_reader(&snapshot, &mut reader).unwrap_err();
        assert!(error.to_string().contains("injected length seek failure"));
        assert_eq!(reader.cursor.position(), 11);

        reader.fail_restore_to = Some(11);
        let error = verify_recorded_wav_digest_reader(&snapshot, &mut reader).unwrap_err();
        assert!(error
            .to_string()
            .contains("injected cursor restore failure"));
    }

    #[test]
    fn same_reader_rejects_growth_during_payload_scan_and_restores_cursor() {
        let (_directory, snapshot, bytes) = readable_recording();
        let mut reader = FaultingWavReader {
            cursor: std::io::Cursor::new(bytes),
            fail_read_at: None,
            fail_restore_to: None,
            fail_seek_end_once: false,
            grow_at_read: Some(58),
            grew: false,
            max_read: 0,
        };
        reader.cursor.set_position(11);
        let error = verify_recorded_wav_digest_reader(&snapshot, &mut reader).unwrap_err();
        assert!(reader.grew);
        assert!(error
            .to_string()
            .contains("length changed while reading the payload"));
        assert_eq!(reader.cursor.position(), 11);
    }

    #[test]
    fn real_file_checks_keep_position_and_commit_rejects_later_growth() {
        let (_directory, mut wav, mut journal) = fixture(2);
        approve(&mut journal, 2);
        wav.append(&[0.25, -0.5, 1.0, -1.0]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);
        let snapshot = journal.snapshot().clone();
        let mut file = File::open(&snapshot.wav_path).unwrap();
        file.seek(SeekFrom::Start(11)).unwrap();
        validate_recorded_wav_header_reader(&snapshot, &mut file).unwrap();
        assert_eq!(file.stream_position().unwrap(), 11);
        verify_recorded_wav_digest_reader(&snapshot, &mut file).unwrap();
        assert_eq!(file.stream_position().unwrap(), 11);
        drop(file);

        let mut db = database();
        assert_eq!(
            journal.commit_metadata(&mut db).unwrap(),
            MetadataCommit::Inserted
        );
        let mut file = OpenOptions::new()
            .append(true)
            .open(&snapshot.wav_path)
            .unwrap();
        file.write_all(&[42]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(verify_recorded_wav_digest(journal.snapshot()).is_err());
        assert!(journal.commit_metadata(&mut db).is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn initial_manifest_requires_empty_wav_and_never_replaces_existing_journal() {
        let (directory, mut wav, journal) = fixture(4);
        let journal_path = journal.path().to_owned();
        let original = fs::read(&journal_path).unwrap();
        assert!(matches!(
            ManifestStore::open(&journal_path),
            Err(ManifestError::Busy(_))
        ));
        drop(journal);
        assert!(matches!(
            ManifestStore::create_new(
                directory.path(),
                manifest(directory.path().join("recording.wav"), "audio-1", 4)
            ),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(fs::read(&journal_path).unwrap(), original);
        wav.append(&[0.1, 0.2]).unwrap();
        let other = manifest(directory.path().join("recording.wav"), "audio-2", 4);
        assert!(ManifestStore::create_new(directory.path(), other).is_err());
        assert!(!directory.path().join("audio-2.capture.json").exists());
    }

    #[cfg(windows)]
    #[test]
    fn held_windows_journal_lock_cannot_be_moved_out_of_the_lock_namespace() {
        let (directory, _wav, journal) = fixture(1);
        let lock_path = directory.path().join("audio-1.capture.lock");
        let renamed = directory.path().join("renamed-lock");
        assert!(fs::rename(&lock_path, &renamed).is_err());
        assert!(fs::remove_file(&lock_path).is_err());
        assert!(matches!(
            ManifestStore::open(journal.path()),
            Err(ManifestError::Busy(_))
        ));

        drop(journal);
        fs::rename(&lock_path, &renamed).unwrap();
        assert!(renamed.is_file());
    }

    #[test]
    fn checkpoint_survives_restart_and_scans_confirmed_prefix() {
        let (directory, mut wav, mut journal) = fixture(4);
        wav.append(&[0.1, 0.2, 0.3, 0.4]).unwrap();
        let checkpoint = wav.sync().unwrap();
        journal.checkpoint(&checkpoint).unwrap();
        let journal_path = journal.path().to_owned();
        drop(journal);
        let entries = scan_recovery(directory.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].manifest.as_ref().unwrap().phase,
            ManifestPhase::Capturing
        );
        assert_eq!(entries[0].manifest.as_ref().unwrap().durable_frames, 2);
        assert!(entries[0].wav_header_validation.as_ref().unwrap().is_ok());
        let reopened = ManifestStore::open(&journal_path).unwrap();
        assert_eq!(reopened.snapshot().source_channels, [1, 0]);
        assert_eq!(
            reopened.snapshot().workorder_snapshot["sn"],
            "SN/invalid-path-is-metadata"
        );
    }

    #[test]
    fn payload_digest_tracks_exact_durable_frames_and_stale_evidence_is_cleared() {
        let (_directory, mut wav, mut journal) = fixture(2);
        wav.append(&[0.1, 0.2]).unwrap();
        let first = wav.sync().unwrap();
        let digest = wav.durable_payload_digest().unwrap();
        let bad = DurablePayloadDigest {
            frames: 2,
            ..digest
        };
        assert!(journal.checkpoint_with_digest(&first, bad).is_err());
        assert_eq!(journal.snapshot().durable_frames, 0);
        journal.checkpoint_with_digest(&first, digest).unwrap();
        assert_eq!(journal.snapshot().payload_digest, Some(digest));

        wav.append(&[0.3, 0.4]).unwrap();
        let second = wav.sync().unwrap();
        journal.checkpoint(&second).unwrap();
        assert_eq!(journal.snapshot().payload_digest, None);
        let report = wav.finish(FinishMode::Complete);
        let final_digest = wav.durable_payload_digest().unwrap();
        journal
            .mark_audio_durable_with_digest(&report, final_digest)
            .unwrap();
        let path = journal.path().to_owned();
        drop(journal);
        let reopened = ManifestStore::open(&path).unwrap();
        assert_eq!(reopened.snapshot().payload_digest, Some(final_digest));
        assert_eq!(final_digest.frames, 2);
    }

    #[test]
    fn failed_writer_keeps_only_its_last_published_positive_checkpoint() {
        let (_directory, mut wav, mut journal) = fixture(3);
        wav.append(&[0.1, -0.2]).unwrap();
        let checkpoint = wav.sync().unwrap();
        let digest = wav.durable_payload_digest().unwrap();
        journal.checkpoint_with_digest(&checkpoint, digest).unwrap();
        let previous = journal.snapshot().clone();

        // Model a failure after another whole frame was written and after
        // best-effort finalization advanced the physical header. The newer
        // report cannot promote that frame into the prior journal proof.
        wav.append(&[0.3, -0.4]).unwrap();
        let mut failed = wav.finish(FinishMode::Partial);
        failed.error = Some("injected write failure".into());
        assert_eq!(failed.durable_frames, 2);
        journal.mark_failure_preserving_checkpoint(&failed, "injected write failure".into()).unwrap();
        let saved = journal.snapshot();
        assert_eq!(saved.phase, ManifestPhase::Partial);
        assert_eq!(saved.failure.as_deref(), Some("injected write failure"));
        assert!(!saved.audio_complete);
        assert_eq!((saved.received_frames, saved.written_frames, saved.durable_frames),
            (previous.received_frames, previous.written_frames, previous.durable_frames));
        assert_eq!(saved.payload_digest, Some(digest));
        assert!(validate_recorded_wav_header(saved).is_err(), "new header is not the old checkpoint");
        let path = journal.path().to_owned();
        drop(journal);
        let reopened = ManifestStore::open(&path).unwrap();
        assert_eq!(reopened.snapshot().payload_digest, Some(digest));
        assert_eq!(reopened.snapshot().phase, ManifestPhase::Partial);

        #[cfg(windows)]
        {
            let bytes = fs::read(&checkpoint.path).unwrap();
            let mut input = std::io::Cursor::new(bytes.clone());
            let mut overlap = Vec::new();
            confirmed_prefix::verify_prefix_with_overlap(
                reopened.snapshot(), digest, &mut input, 0, &mut overlap, &|| false,
            ).unwrap();
            let offset = reopened.snapshot().header_bytes as usize;
            assert_eq!(overlap, bytes[offset..offset + 8]);
            assert_eq!(confirmed_prefix::recoverable_digest(reopened.snapshot()), Some(digest));
        }
    }

    #[test]
    fn failure_checkpoint_rejects_regression_and_preserves_old_fallback_without_digest() {
        let (_directory, mut wav, mut journal) = fixture(3);
        wav.append(&[0.1, 0.2]).unwrap();
        let checkpoint = wav.sync().unwrap();
        let digest = wav.durable_payload_digest().unwrap();
        journal.checkpoint_with_digest(&checkpoint, digest).unwrap();
        let before = journal.snapshot().clone();
        let mut failed = wav.finish(FinishMode::Partial);
        failed.error = Some("write failed".into());
        failed.written_frames = 0;
        assert!(journal.mark_failure_preserving_checkpoint(&failed, "write failed".into()).is_err());
        assert_eq!(journal.snapshot(), &before);

        let (_directory, mut wav, mut journal) = fixture(3);
        wav.append(&[0.1, 0.2]).unwrap();
        let mut failed = wav.finish(FinishMode::Partial);
        failed.error = Some("write failed".into());
        journal.mark_failure_preserving_checkpoint(&failed, "write failed".into()).unwrap();
        assert_eq!(journal.snapshot().phase, ManifestPhase::Partial);
        assert_eq!(journal.snapshot().payload_digest, None);
        assert_eq!(journal.snapshot().durable_frames, failed.durable_frames);
    }

    #[test]
    fn metadata_commit_is_idempotent_and_never_overwrites_manual_labels() {
        let (_directory, mut wav, mut journal) = fixture(2);
        approve(&mut journal, 2);
        wav.append(&[0.1, 0.2, 0.3, 0.4]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);
        let mut db = database();
        assert_eq!(
            journal.commit_metadata(&mut db).unwrap(),
            MetadataCommit::Inserted
        );
        db.execute("UPDATE audio_data_table SET labels='OK', label_source='manual' WHERE audio_data_id='audio-1'", []).unwrap();
        assert_eq!(
            journal.commit_metadata(&mut db).unwrap(),
            MetadataCommit::AlreadyPresent
        );
        let row: (String, String) = db
            .query_row(
                "SELECT labels, label_source FROM audio_data_table",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("OK".into(), "manual".into()));
        assert_eq!(journal.snapshot().phase, ManifestPhase::MetadataCommitted);
    }

    #[test]
    fn committed_record_missing_from_database_is_never_recreated() {
        let (_directory, mut wav, mut journal) = fixture(1);
        approve(&mut journal, 1);
        wav.append(&[0.1, 0.2]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);

        let mut db = database();
        assert_eq!(
            journal.commit_metadata(&mut db).unwrap(),
            MetadataCommit::Inserted
        );
        db.execute("DELETE FROM main.audio_data_table", []).unwrap();
        let journal_path = journal.path().to_owned();
        let original = fs::read(&journal_path).unwrap();
        drop(journal);

        let mut recovered = ManifestStore::open(&journal_path).unwrap();
        assert!(matches!(
            recovered.commit_metadata(&mut db),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(fs::read(journal_path).unwrap(), original);
        assert_eq!(
            db.query_row("SELECT count(*) FROM main.audio_data_table", [], |row| row
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
        assert!(recovered.snapshot().wav_path.is_file());
    }

    #[test]
    fn legacy_metadata_accepts_only_the_installed_identity_trigger_effect() {
        let (directory, mut wav, mut journal) = fixture(1);
        approve(&mut journal, 1);
        wav.append(&[0.1, 0.2]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);

        let mut db = Connection::open(directory.path().join("legacy.sqlite3")).unwrap();
        create_audio_table(&db);
        crate::record_identity::install(&mut db).unwrap();
        db.execute_batch("CREATE TABLE side_effect(value INTEGER); INSERT INTO side_effect VALUES(0); CREATE TRIGGER unexpected AFTER INSERT ON audio_data_table BEGIN UPDATE side_effect SET value=value+1; END;").unwrap();
        assert!(matches!(
            journal.commit_metadata(&mut db),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(journal.snapshot().phase, ManifestPhase::AudioDurable);
        assert_eq!(
            db.query_row("SELECT value FROM side_effect", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        db.execute_batch("DROP TRIGGER unexpected;").unwrap();

        assert_eq!(
            journal.commit_metadata(&mut db).unwrap(),
            MetadataCommit::Inserted
        );
        assert_eq!(
            journal.commit_metadata(&mut db).unwrap(),
            MetadataCommit::AlreadyPresent
        );
        assert_eq!(
            db.query_row(
                "SELECT generation FROM main.jingchen_record_identity_meta",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[cfg(windows)]
    #[test]
    fn metadata_commit_waits_for_writer_exit_and_holds_the_wav_handle() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let (_directory, mut wav, mut journal) = fixture(2);
        approve(&mut journal, 2);
        wav.append(&[0.1, 0.2, 0.3, 0.4]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        let mut db = database();
        assert!(journal.commit_metadata(&mut db).is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(wav);

        let guard = open_complete_wav_for_commit(journal.snapshot()).unwrap();
        assert!(OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ)
            .open(&journal.snapshot().wav_path)
            .is_err());
        assert!(fs::rename(
            &journal.snapshot().wav_path,
            journal.snapshot().wav_path.with_extension("moved")
        )
        .is_err());
        drop(guard);
        assert_eq!(
            journal.commit_metadata(&mut db).unwrap(),
            MetadataCommit::Inserted
        );
    }

    #[test]
    fn metadata_commit_rolls_back_implicit_replace_and_trigger_side_effects() {
        let (_directory, mut wav, mut journal) = fixture(1);
        approve(&mut journal, 1);
        wav.append(&[0.1, 0.2]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);

        let mut replace = Connection::open_in_memory().unwrap();
        replace.execute_batch("CREATE TABLE audio_data_table (audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE NOT NULL, product_model TEXT UNIQUE ON CONFLICT REPLACE NOT NULL, sample_rate INTEGER NOT NULL, record_date TEXT NOT NULL, labels TEXT, label_source TEXT, barcode TEXT, analyse_config TEXT, config_content TEXT); INSERT INTO audio_data_table VALUES ('old','old.wav','M1',48000,'old',NULL,NULL,NULL,NULL,NULL);").unwrap();
        assert!(matches!(
            journal.commit_metadata(&mut replace),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(
            replace
                .query_row("SELECT audio_data_id FROM audio_data_table", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            "old"
        );

        let mut effects = database();
        effects.execute_batch("CREATE TABLE side_effect(value INTEGER); INSERT INTO side_effect VALUES(0); CREATE TRIGGER unexpected AFTER INSERT ON audio_data_table BEGIN UPDATE side_effect SET value=value+1; END;").unwrap();
        assert!(matches!(
            journal.commit_metadata(&mut effects),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(
            effects
                .query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            effects
                .query_row("SELECT value FROM side_effect", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(journal.snapshot().phase, ManifestPhase::AudioDurable);
    }

    #[test]
    fn metadata_commit_rejects_affinity_that_changes_the_recording_id() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("recording.wav");
        let mut wav = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: 48_000,
                channels: 2,
                expected_frames: 1,
            },
        )
        .unwrap();
        let mut journal =
            ManifestStore::create_new(directory.path(), manifest(path, "00123", 1)).unwrap();
        approve(&mut journal, 1);
        wav.append(&[0.1, 0.2]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE audio_data_table (audio_data_id INTEGER PRIMARY KEY, file_path TEXT UNIQUE NOT NULL, product_model TEXT NOT NULL, sample_rate INTEGER NOT NULL, record_date TEXT NOT NULL, labels TEXT, label_source TEXT, barcode TEXT, analyse_config TEXT, config_content TEXT);").unwrap();
        assert!(journal.commit_metadata(&mut db).is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(journal.snapshot().phase, ManifestPhase::AudioDurable);
    }

    #[test]
    fn metadata_commit_rejects_case_variant_legacy_id() {
        let (_directory, mut wav, mut journal) = fixture(1);
        approve(&mut journal, 1);
        wav.append(&[0.1, 0.2]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);
        let mut db = database();
        let saved = journal.snapshot();
        db.execute(
            "INSERT INTO audio_data_table VALUES (?1,?2,?3,?4,?5,NULL,NULL,?6,?7,?8)",
            params![
                "AUDIO-1",
                saved.wav_path.to_str().unwrap(),
                saved.legacy.product_model,
                saved.sample_rate,
                saved.legacy.record_date,
                saved.legacy.barcode,
                saved.legacy.analyse_config,
                serde_json::to_string(&saved.config_snapshot).unwrap(),
            ],
        )
        .unwrap();
        assert!(matches!(
            journal.commit_metadata(&mut db),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(
            db.query_row("SELECT audio_data_id FROM audio_data_table", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            "AUDIO-1"
        );
        assert_eq!(journal.snapshot().phase, ManifestPhase::AudioDurable);
    }

    #[test]
    fn metadata_commit_detects_same_length_payload_change_without_modifying_audio() {
        let (_directory, mut wav, mut journal) = fixture(1);
        approve(&mut journal, 1);
        wav.append(&[0.1, 0.2]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);
        assert!(verify_recorded_wav_digest(journal.snapshot()).is_ok());
        let path = journal.snapshot().wav_path.clone();
        let mut corrupted = fs::read(&path).unwrap();
        corrupted[58] ^= 1;
        fs::write(&path, &corrupted).unwrap();
        assert!(validate_recorded_wav_header(journal.snapshot()).is_ok());
        assert!(verify_recorded_wav_digest(journal.snapshot()).is_err());
        let before_journal = fs::read(journal.path()).unwrap();
        let mut db = database();
        assert!(matches!(
            journal.commit_metadata(&mut db),
            Err(ManifestError::Invalid(_))
        ));
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(fs::read(&path).unwrap(), corrupted);
        assert_eq!(fs::read(journal.path()).unwrap(), before_journal);
    }

    #[test]
    fn old_approved_journal_without_payload_digest_remains_readable_but_needs_recovery() {
        let (_directory, mut wav, mut journal) = fixture(1);
        approve(&mut journal, 1);
        wav.append(&[0.1, 0.2]).unwrap();
        journal
            .mark_audio_durable(&wav.finish(FinishMode::Complete))
            .unwrap();
        drop(wav);
        let path = journal.path().to_owned();
        let original = fs::read(&path).unwrap();
        drop(journal);
        let mut reopened = ManifestStore::open(&path).unwrap();
        assert!(reopened.snapshot().payload_digest.is_none());
        let mut db = database();
        assert!(
            matches!(reopened.commit_metadata(&mut db), Err(ManifestError::Invalid(message)) if message.contains("digest"))
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn crash_after_database_commit_is_recovered_without_duplicate_insert() {
        let (_directory, mut wav, mut journal) = fixture(1);
        approve(&mut journal, 1);
        wav.append(&[0.1, 0.2]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);
        let path = journal.path().to_owned();
        let mut db = database();
        let config = serde_json::to_string(&journal.snapshot().config_snapshot).unwrap();
        db.execute(
            "INSERT INTO audio_data_table VALUES (?1,?2,?3,?4,?5,NULL,NULL,?6,?7,?8)",
            params![
                journal.snapshot().audio_data_id,
                journal.snapshot().wav_path.to_str().unwrap(),
                journal.snapshot().legacy.product_model,
                journal.snapshot().sample_rate,
                journal.snapshot().legacy.record_date,
                journal.snapshot().legacy.barcode,
                journal.snapshot().legacy.analyse_config,
                config,
            ],
        )
        .unwrap();
        drop(journal);
        let mut recovered = ManifestStore::open(&path).unwrap();
        assert_eq!(recovered.snapshot().phase, ManifestPhase::AudioDurable);
        assert_eq!(
            recovered.commit_metadata(&mut db).unwrap(),
            MetadataCommit::AlreadyPresent
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn database_unavailable_and_conflicts_leave_audio_and_journal_intact() {
        let (_directory, mut wav, mut journal) = fixture(1);
        approve(&mut journal, 1);
        wav.append(&[0.5, -0.5]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);
        let original = fs::read(journal.path()).unwrap();
        let audio = fs::read(&journal.snapshot().wav_path).unwrap();
        let mut readonly = database();
        readonly.execute_batch("PRAGMA query_only = ON").unwrap();
        assert!(matches!(
            journal.commit_metadata(&mut readonly),
            Err(ManifestError::Database(_))
        ));
        assert_eq!(fs::read(journal.path()).unwrap(), original);
        assert_eq!(fs::read(&journal.snapshot().wav_path).unwrap(), audio);
        let mut conflict = database();
        conflict.execute("INSERT INTO audio_data_table VALUES ('audio-1','other.wav','other',1,'x',NULL,NULL,NULL,NULL,NULL)", []).unwrap();
        assert!(matches!(
            journal.commit_metadata(&mut conflict),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(fs::read(journal.path()).unwrap(), original);
        let mut path_conflict = database();
        path_conflict.execute("INSERT INTO audio_data_table VALUES ('another',?1,'other',1,'x',NULL,NULL,NULL,NULL,NULL)", [journal.snapshot().wav_path.to_str().unwrap()]).unwrap();
        assert!(matches!(
            journal.commit_metadata(&mut path_conflict),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(
            path_conflict
                .query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn rejects_bad_frame_counts_and_scan_reports_corrupt_files() {
        let (directory, mut wav, mut journal) = fixture(2);
        let mut impossible = wav.report();
        impossible.received_frames = 1;
        impossible.written_frames = 2;
        impossible.durable_frames = 2;
        assert!(journal.checkpoint(&impossible).is_err());
        assert_eq!(journal.snapshot().phase, ManifestPhase::Prepared);
        wav.append(&[0.1, 0.2, 0.3, 0.4]).unwrap();
        journal
            .mark_audio_durable(&wav.finish(FinishMode::Complete))
            .unwrap();
        let path = journal.snapshot().wav_path.clone();
        drop(journal);
        let mut file = OpenOptions::new().write(true).open(path).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"BAD!").unwrap();
        file.sync_all().unwrap();
        fs::write(directory.path().join("broken.capture.json"), b"{broken").unwrap();
        let entries = scan_recovery(directory.path()).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|entry| entry.manifest.is_err()));
        assert!(entries.iter().any(|entry| entry.manifest.is_ok()
            && entry.wav_header_validation.as_ref().unwrap().is_err()));
    }

    #[test]
    fn rf64_container_information_is_preserved_without_large_allocation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("large.wav");
        let frames = (u32::MAX as u64 / 8) + 100;
        let _wav = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: 48_000,
                channels: 2,
                expected_frames: frames,
            },
        )
        .unwrap();
        let value = manifest(path, "large-1", frames);
        assert_eq!(value.container, ManifestContainer::Rf64);
        assert_eq!(value.header_bytes, 94);
        let journal = ManifestStore::create_new(directory.path(), value).unwrap();
        assert_eq!(
            journal.snapshot().sample_format,
            ManifestSampleFormat::IeeeFloat32LittleEndian
        );
    }

    #[test]
    fn partial_recording_is_never_inserted_into_legacy_table() {
        let (_directory, mut wav, mut journal) = fixture(4);
        wav.append(&[0.1, 0.2]).unwrap();
        journal
            .mark_partial(
                &wav.finish(FinishMode::Partial),
                "device disconnected".into(),
            )
            .unwrap();
        let before = fs::read(journal.path()).unwrap();
        let mut db = database();
        assert!(matches!(
            journal.commit_metadata(&mut db),
            Err(ManifestError::Invalid(_))
        ));
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(fs::read(journal.path()).unwrap(), before);
        assert!(journal.snapshot().wav_path.exists());
    }

    #[test]
    fn legacy_journal_without_timing_stays_readable_but_cannot_be_committed() {
        let (_directory, mut wav, mut journal) = fixture(1);
        wav.append(&[0.1, 0.2]).unwrap();
        journal
            .mark_audio_durable(&wav.finish(FinishMode::Complete))
            .unwrap();
        let path = journal.path().to_owned();
        let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(raw["manifest"].get("timing").is_none());
        drop(journal);
        let mut recovered = ManifestStore::open(&path).unwrap();
        assert!(recovered.snapshot().timing.is_none());
        let before = fs::read(&path).unwrap();
        let mut db = database();
        assert!(
            matches!(recovered.commit_metadata(&mut db), Err(ManifestError::Invalid(message)) if message.contains("timing"))
        );
        assert!(recovered.record_timing(timing(1)).is_err());
        assert_eq!(fs::read(path).unwrap(), before);
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn recorded_but_unapproved_timing_survives_restart_and_cannot_commit() {
        let (_directory, mut wav, mut journal) = fixture(1);
        journal
            .record_timing_with_evidence(timing(1), evidence())
            .unwrap();
        wav.append(&[0.1, 0.2]).unwrap();
        finish_with_digest(&mut wav, &mut journal);
        drop(wav);
        let path = journal.path().to_owned();
        drop(journal);
        let mut recovered = ManifestStore::open(&path).unwrap();
        assert_eq!(recovered.snapshot().timing.unwrap().bounds, timing(1));
        assert!(!recovered.snapshot().timing.unwrap().approved);
        let mut db = database();
        assert!(recovered.commit_metadata(&mut db).is_err());
        recovered.approve_timing().unwrap();
        recovered.approve_timing().unwrap();
        drop(recovered);
        let mut reopened = ManifestStore::open(&path).unwrap();
        assert!(reopened.snapshot().timing.unwrap().approved);
        assert_eq!(
            reopened.commit_metadata(&mut db).unwrap(),
            MetadataCommit::Inserted
        );
        assert_eq!(
            reopened.commit_metadata(&mut db).unwrap(),
            MetadataCommit::AlreadyPresent
        );
    }

    #[test]
    fn degraded_or_more_than_one_frame_offset_cannot_be_approved() {
        let frame = 1.0 / 48_000.0;
        for (quality, delta) in [
            (TimingQuality::CallbackBoundary, 0.0),
            (TimingQuality::EstimatedLateStart, 0.0),
            (TimingQuality::UnverifiedCaptureClock, 0.0),
            (TimingQuality::EstimatedCaptureClock, frame * 1.1),
            (TimingQuality::EstimatedCaptureClock, -frame * 0.1),
        ] {
            let (_directory, _wav, mut journal) = fixture(1);
            let mut bounds = timing(1);
            bounds.timing_quality = quality;
            bounds.attach_monotonic_seconds = bounds.requested_monotonic_seconds + delta;
            journal
                .record_timing_with_evidence(bounds, evidence())
                .unwrap();
            let before = fs::read(journal.path()).unwrap();
            assert!(journal.approve_timing().is_err(), "{quality:?}, {delta}");
            assert_eq!(fs::read(journal.path()).unwrap(), before);
            assert!(!journal.snapshot().timing.unwrap().approved);
        }
    }

    #[test]
    fn unverified_clock_cannot_be_approved_or_committed_after_recovery() {
        let (_directory, mut wav, mut journal) = fixture(1);
        let mut bounds = timing(1);
        bounds.timing_quality = TimingQuality::UnverifiedCaptureClock;
        journal.record_timing(bounds).unwrap();
        wav.append(&[0.1, 0.2]).unwrap();
        journal
            .mark_audio_durable(&wav.finish(FinishMode::Complete))
            .unwrap();
        let path = journal.path().to_owned();
        drop(journal);

        let mut recovered = ManifestStore::open(&path).unwrap();
        assert_eq!(recovered.snapshot().timing.unwrap().bounds, bounds);
        let before = fs::read(&path).unwrap();
        let mut db = database();
        assert!(recovered.approve_timing().is_err());
        assert!(recovered.commit_metadata(&mut db).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );

        // A legacy-style, checksum-valid journal with a stored approval remains
        // readable, but the persisted boolean alone can never permit a commit.
        let mut forged = recovered.snapshot().clone();
        forged.timing.as_mut().unwrap().approved = true;
        drop(recovered);
        fs::write(
            &path,
            serde_json::to_vec(&envelope(&forged).unwrap()).unwrap(),
        )
        .unwrap();
        let mut reopened = ManifestStore::open(&path).unwrap();
        assert!(reopened.approve_timing().is_err());
        assert!(reopened.commit_metadata(&mut db).is_err());
    }

    #[test]
    fn legacy_approved_estimate_remains_readable_but_cannot_be_recommitted() {
        let (_directory, mut wav, mut journal) = fixture(1);
        journal.record_timing(timing(1)).unwrap();
        wav.append(&[0.1, 0.2]).unwrap();
        journal
            .mark_audio_durable(&wav.finish(FinishMode::Complete))
            .unwrap();
        let path = journal.path().to_owned();
        let mut legacy = journal.snapshot().clone();
        legacy.timing.as_mut().unwrap().approved = true;
        drop(journal);
        // This is the pre-evidence encoding, including its original checksum.
        let bytes = serde_json::to_vec(&envelope(&legacy).unwrap()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("clock_evidence"));
        fs::write(&path, &bytes).unwrap();
        let mut recovered = ManifestStore::open(&path).unwrap();
        assert!(recovered.snapshot().timing.unwrap().approved);
        assert!(recovered
            .snapshot()
            .timing
            .unwrap()
            .clock_evidence
            .is_none());
        assert!(recovered.approve_timing().is_err());
        let mut db = database();
        assert!(recovered.commit_metadata(&mut db).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn evidence_requires_a_supported_source_version_and_bounded_full_error() {
        let mut cases = Vec::new();
        let mut unsupported = evidence();
        unsupported.version += 1;
        cases.push(unsupported);
        let mut untrusted = evidence();
        untrusted.source = ClockEvidenceSource::Unverified;
        cases.push(untrusted);
        let mut missing_calibration = evidence();
        missing_calibration.calibration_revision = 0;
        cases.push(missing_calibration);
        let mut too_uncertain = evidence();
        too_uncertain.max_error_seconds = 0.6 / 48_000.0;
        cases.push(too_uncertain);
        for candidate in cases {
            let (_directory, _wav, mut journal) = fixture(1);
            journal
                .record_timing_with_evidence(timing(1), candidate)
                .unwrap();
            assert!(journal.approve_timing().is_err(), "{candidate:?}");
        }

        let (_directory, _wav, mut journal) = fixture(1);
        let mut invalid = evidence();
        invalid.max_error_seconds = f64::NAN;
        assert!(journal
            .record_timing_with_evidence(timing(1), invalid)
            .is_err());
        assert!(journal.snapshot().timing.is_none());
    }

    #[test]
    fn evidence_cannot_be_added_or_changed_after_timing_was_recorded() {
        let (_directory, _wav, mut journal) = fixture(1);
        journal.record_timing(timing(1)).unwrap();
        assert!(matches!(
            journal.record_timing_with_evidence(timing(1), evidence()),
            Err(ManifestError::Conflict(_))
        ));
        assert!(journal.snapshot().timing.unwrap().clock_evidence.is_none());
    }

    #[test]
    fn one_frame_with_rounding_is_approvable_but_timing_cannot_be_replaced() {
        let (_directory, _wav, mut journal) = fixture(1);
        let mut bounds = timing(1);
        bounds.attach_monotonic_seconds =
            bounds.requested_monotonic_seconds + 1.0 / 48_000.0 - evidence().max_error_seconds;
        journal
            .record_timing_with_evidence(bounds, evidence())
            .unwrap();
        journal
            .record_timing_with_evidence(bounds, evidence())
            .unwrap();
        journal.approve_timing().unwrap();
        let mut different = bounds;
        different.attach_monotonic_seconds += 0.001;
        assert!(matches!(
            journal.record_timing_with_evidence(different, evidence()),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(journal.snapshot().timing.unwrap().bounds, bounds);
    }

    #[test]
    fn invalid_bounds_and_audio_already_written_cannot_create_timing() {
        let (_directory, mut wav, mut journal) = fixture(1);
        let mut invalid = timing(1);
        invalid.requested_monotonic_seconds = f64::NAN;
        assert!(journal.record_timing(invalid).is_err());
        invalid = timing(1);
        invalid.retained_end += 1;
        assert!(journal.record_timing(invalid).is_err());
        wav.append(&[0.1, 0.2]).unwrap();
        assert!(journal.record_timing(timing(1)).is_err());
        assert!(journal.snapshot().timing.is_none());
    }

    #[test]
    fn newer_wav_than_manifest_is_reported_for_recovery_without_modifying_source() {
        let (directory, mut wav, mut journal) = fixture(4);
        wav.append(&[0.1, 0.2]).unwrap();
        journal.checkpoint(&wav.sync().unwrap()).unwrap();
        wav.append(&[0.3, 0.4]).unwrap();
        wav.sync().unwrap(); // crash before updating the manifest
        let wav_path = journal.snapshot().wav_path.clone();
        let original = fs::read(&wav_path).unwrap();
        drop(journal);
        let entries = scan_recovery(directory.path()).unwrap();
        assert_eq!(entries[0].manifest.as_ref().unwrap().durable_frames, 1);
        assert!(entries[0].wav_header_validation.as_ref().unwrap().is_err());
        assert_eq!(fs::read(&wav_path).unwrap(), original);
    }

    #[test]
    fn interrupted_staging_and_unknown_versions_are_visible_but_never_promoted() {
        let (directory, _wav, journal) = fixture(2);
        let staging = directory.path().join(".capture-staging-interrupted.json");
        fs::write(
            &staging,
            serde_json::to_vec(&envelope(journal.snapshot()).unwrap()).unwrap(),
        )
        .unwrap();
        let mut newer = journal.snapshot().clone();
        newer.version = CANDIDATE_MANIFEST_VERSION + 1;
        let unknown = directory.path().join("future.capture.json");
        fs::write(
            &unknown,
            serde_json::to_vec(&envelope(&newer).unwrap()).unwrap(),
        )
        .unwrap();
        let entries = scan_recovery(directory.path()).unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.path == staging && entry.staging && entry.manifest.is_ok()));
        assert!(entries
            .iter()
            .any(|entry| entry.path == unknown && entry.manifest.is_err()));
        assert!(staging.exists());
        assert!(unknown.exists());
    }

    #[test]
    fn changed_journal_is_not_overwritten_or_committed() {
        let (_directory, mut wav, mut journal) = fixture(2);
        wav.append(&[0.1, 0.2, 0.3, 0.4]).unwrap();
        journal
            .mark_audio_durable(&wav.finish(FinishMode::Complete))
            .unwrap();
        let mut external = journal.snapshot().clone();
        external.legacy.product_model = "different".into();
        let external_bytes = serde_json::to_vec(&envelope(&external).unwrap()).unwrap();
        fs::write(journal.path(), &external_bytes).unwrap();
        let mut db = database();
        assert!(matches!(
            journal.commit_metadata(&mut db),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(fs::read(journal.path()).unwrap(), external_bytes);
    }

    #[test]
    fn checksum_detects_json_corruption_even_when_document_still_parses() {
        let (directory, _wav, journal) = fixture(2);
        let mut value: Value = serde_json::from_slice(&fs::read(journal.path()).unwrap()).unwrap();
        value["manifest"]["legacy"]["product_model"] = json!("unexpected change");
        fs::write(journal.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        let entries = scan_recovery(directory.path()).unwrap();
        assert!(
            matches!(&entries[0].manifest, Err(ManifestError::Invalid(message)) if message.contains("checksum"))
        );
    }

    #[test]
    fn original_hardware_timing_float_survives_persistence_and_checkpoint() {
        let (_directory, mut wav, mut journal) = fixture(1);
        let mut bounds = timing(1);
        bounds.requested_monotonic_seconds = 0.0383412;
        bounds.attach_monotonic_seconds = f64::from_bits(0x3faab399f5dfeb8d);
        bounds.timing_quality = TimingQuality::EstimatedLateStart;
        assert_eq!(
            format!("{:?}", bounds.attach_monotonic_seconds),
            "0.052151499999999996"
        );
        journal.record_timing(bounds).unwrap();
        wav.append(&[0.1, 0.2]).unwrap();
        // Checkpoint reads the just-published manifest before replacing it;
        // this is where the real capture previously hit checksum mismatch.
        journal.checkpoint(&wav.sync().unwrap()).unwrap();
        let path = journal.path().to_owned();
        drop(journal);
        let recovered = ManifestStore::open(&path).unwrap();
        let recovered_bounds = recovered.snapshot().timing.unwrap().bounds;
        assert_eq!(
            recovered_bounds.attach_monotonic_seconds.to_bits(),
            bounds.attach_monotonic_seconds.to_bits()
        );
        assert_eq!(
            recovered_bounds.requested_monotonic_seconds.to_bits(),
            bounds.requested_monotonic_seconds.to_bits()
        );
    }

    #[test]
    fn float_vectors_roundtrip_for_timing_and_nested_snapshots() {
        let values = [
            0.0_f64,
            -0.0,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            0.052151499999999996,
            0.1,
            1.0000000000000002,
            1e-100,
            1e100,
            f64::MAX,
        ];
        for value in values {
            let (_directory, _wav, mut journal) = fixture(1);
            let mut bounds = timing(1);
            bounds.requested_monotonic_seconds = value;
            bounds.attach_monotonic_seconds = value;
            bounds.timing_quality = TimingQuality::UnverifiedCaptureClock;
            journal.record_timing(bounds).unwrap();
            let mut next = journal.snapshot().clone();
            next.config_snapshot = json!({"nested": {"numeric_value": value}});
            journal.replace(next).unwrap();
            let path = journal.path().to_owned();
            drop(journal);
            let recovered = ManifestStore::open(&path).unwrap();
            let actual = recovered.snapshot();
            assert_eq!(
                actual
                    .timing
                    .unwrap()
                    .bounds
                    .requested_monotonic_seconds
                    .to_bits(),
                value.to_bits(),
                "{value:?}"
            );
            assert_eq!(
                actual.config_snapshot["nested"]["numeric_value"]
                    .as_f64()
                    .unwrap()
                    .to_bits(),
                value.to_bits(),
                "{value:?}"
            );
        }
    }

    #[test]
    fn checksum_rejects_lexical_changes_even_if_parsed_value_is_unchanged() {
        let (_directory, _wav, journal) = fixture(1);
        let path = journal.path().to_owned();
        let original = fs::read_to_string(&path).unwrap();
        assert!(original.contains("\"version\":1"));
        let modified = original.replacen("\"version\":1", "\"version\": 1", 1);
        drop(journal);
        fs::write(&path, modified.as_bytes()).unwrap();
        assert!(
            matches!(ManifestStore::open(&path), Err(ManifestError::Invalid(message)) if message.contains("checksum"))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), modified);
    }

    #[test]
    fn oversized_manifest_is_never_published_and_oversized_existing_file_is_retained() {
        let (directory, _wav, mut journal) = fixture(1);
        let path = journal.path().to_owned();
        let original = fs::read(&path).unwrap();
        let mut next = journal.snapshot().clone();
        next.config_snapshot = json!("x".repeat(MAX_MANIFEST_BYTES));
        assert!(matches!(
            journal.replace(next),
            Err(ManifestError::Invalid(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(directory.path().join("recording.wav").exists());
        drop(journal);

        let oversized = File::options().write(true).open(&path).unwrap();
        oversized.set_len((MAX_MANIFEST_BYTES as u64) + 1).unwrap();
        drop(oversized);
        assert!(
            matches!(ManifestStore::open(&path), Err(ManifestError::Invalid(message)) if message.contains("size limit"))
        );
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            (MAX_MANIFEST_BYTES as u64) + 1
        );
        assert!(directory.path().join("recording.wav").exists());
    }

    #[test]
    fn initial_oversized_manifest_does_not_publish_or_remove_the_empty_wav() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("oversized.wav");
        let _wav = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: 48_000,
                channels: 2,
                expected_frames: 1,
            },
        )
        .unwrap();
        let mut capture = manifest(path.clone(), "oversized", 1);
        capture.config_snapshot = json!("x".repeat(MAX_MANIFEST_BYTES));
        assert!(matches!(
            ManifestStore::create_new(directory.path(), capture),
            Err(ManifestError::Invalid(_))
        ));
        assert!(path.exists());
        assert!(!directory.path().join("oversized.capture.json").exists());
    }

    #[test]
    fn recovery_scan_limits_entries_actual_bytes_and_directory_walk_without_deleting_files() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.capture.json");
        let second = directory.path().join("second.capture.json");
        let wav = directory.path().join("recording.wav");
        fs::write(&first, b"invalid-first").unwrap();
        fs::write(&second, b"invalid-second").unwrap();
        fs::write(&wav, b"untouched audio").unwrap();

        let (prefix, error) = read_bounded_manifest_bytes(&first, 4);
        assert!(error.is_none());
        assert_eq!(
            prefix.len(),
            5,
            "bounded read may consume at most one sentinel byte"
        );
        assert!(
            matches!(scan_recovery_with_limits(directory.path(), 1, 128, 16),
            Err(ManifestError::Invalid(message)) if message.contains("entry limit"))
        );
        assert!(
            matches!(scan_recovery_with_limits(directory.path(), 8, 4, 16),
            Err(ManifestError::Invalid(message)) if message.contains("byte limit"))
        );
        assert!(
            matches!(scan_recovery_with_limits(directory.path(), 8, 128, 1),
            Err(ManifestError::Invalid(message)) if message.contains("directory entry limit"))
        );
        assert_eq!(fs::read(first).unwrap(), b"invalid-first");
        assert_eq!(fs::read(second).unwrap(), b"invalid-second");
        assert_eq!(fs::read(wav).unwrap(), b"untouched audio");
    }
}
