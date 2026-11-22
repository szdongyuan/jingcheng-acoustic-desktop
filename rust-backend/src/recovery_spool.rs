//! Self-checking, no-clobber storage for stopped-source recovery fragments.
//!
//! This is a library primitive, not an actor or production recovery flow. It
//! writes to an already exclusively created, pinned `.JCR` handle. The caller
//! must retain the original RAM until it has matched the returned receipt to
//! its complete immutable snapshot and acknowledged it on the owning worker.
//! A failed write leaves the original intact and the possible file in place;
//! the file may already be durable, so inspect it and do not automatically
//! retry under another name. The result is not proof of physical timing,
//! continuity, or business success.
//!
//! Every v1 RawInput file lacks an engine-commit state. Its owner fields are
//! diagnostic snapshots only, including after reopening in another process;
//! they must not authorize replay, release, or business completion. v2 adds
//! a declared state but still requires comparison with the stopped owner.
//! V3 preserves a bounded whole stopped-source batch with absolute input
//! coordinates. Even a synced batch is evidence, not permission to release
//! RAM, replay a block, infer an owner, or declare the recording complete.

#![cfg(windows)]

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::anchored_wav::{AnchoredFileIdentity, AnchoredRecovery, DirectoryIdentity};
use crate::audio::CaptureBounds;
use crate::capture_manifest::CaptureManifest;

const MAGIC_V1: &[u8; 8] = b"JCRAW001";
const MAGIC_V2: &[u8; 8] = b"JCRAW002";
const MAGIC_V3: &[u8; 8] = b"JCRAW003";
// A different magic keeps diagnostic projected data out of all v1-v3 raw and
// live readers. The declared owner and offsets are never a handoff proof.
const MAGIC_PROJECTED_DIAGNOSTIC: &[u8; 8] = b"JCPRJ001";
const END_MAGIC: &[u8; 8] = b"JCREND01";
const HEADER_LEN: u64 = 20;
const FOOTER_LEN: u64 = 40;
pub const MAX_RECOVERY_METADATA_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_RECOVERY_SAMPLES: u64 = 16 * 1024 * 1024;
/// The original ledger and its pending-only queue each have their own bound.
pub const MAX_DIAGNOSTIC_PROJECTED_SAMPLES: u64 = 2 * MAX_RECOVERY_SAMPLES;
/// Limits match the bounded CPAL input pool; they do not reserve that much RAM.
pub const MAX_RAW_BATCH_SAMPLES: u64 = 128 * 1024 * 1024;
pub const MAX_RAW_BATCH_BLOCK_SAMPLES: u64 = 1024 * 1024;
pub const MAX_RAW_BATCH_BLOCKS: usize = 8192;
pub const MAX_RAW_BATCH_METADATA_BYTES: usize = 8 * 1024 * 1024;
const MAX_OWNERS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryKind {
    /// Absolute input-stream frame indices; all input channels are preserved.
    RawInput,
    /// Session-relative frame indices, in selected channel order.
    Live,
    /// Session-relative frame indices, in selected channel order.
    History,
}

/// Recorded only in v2 raw containers. A missing v1 field is Unknown and
/// cannot authorize replay or release based on an assumed state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawCommitState {
    Committed,
    NotCommitted,
}

/// Raw software timing fields are stored as exact IEEE-754 bit patterns; QPC
/// nanoseconds use decimal strings so their full u128 value survives JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawObservation {
    /// Original whole CPAL block, even if this file stores only one fragment.
    pub block_start: u64,
    pub block_frames: u64,
    /// None means the legacy file did not record whether the engine accepted
    /// the block; callers must not infer or automatically resolve that state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_commit_state: Option<RawCommitState>,
    pub callback_seconds_bits: u64,
    pub capture_delay_seconds_bits: Option<u64>,
    pub capture_clock_verified: bool,
    pub wasapi_capture_nanos: Option<String>,
    pub wasapi_callback_nanos: Option<String>,
    pub wasapi_validity: Option<String>,
    pub first_unprojected_sample: Option<u64>,
    pub first_software_rejected_sample: Option<u64>,
    pub backend_faults: u32,
    pub input_fault: Option<String>,
}

/// The originating actor must populate every known owner and original request,
/// including the full frozen manifest when one existed. A missing field stays
/// missing; this container never infers identities or capture boundaries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedOwner {
    pub capture_id: u64,
    pub run_id: Option<String>,
    pub audio_data_id: Option<String>,
    pub planned_wav_path: Option<PathBuf>,
    pub actual_wav_path: Option<PathBuf>,
    pub channels: Vec<usize>,
    pub bounds: Option<CaptureBounds>,
    pub requested_seconds_bits: Option<u64>,
    pub warmup_frames: Option<u64>,
    pub target_frames: Option<u64>,
    pub durable_frames: u64,
    pub original_manifest: Option<CaptureManifest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryDescriptor {
    pub version: u32,
    pub kind: RecoveryKind,
    pub stream_generation: Option<u64>,
    pub sample_rate: u32,
    /// Physical source channel numbers, in stored interleaved column order.
    pub source_channels: Vec<usize>,
    pub start_frame: u64,
    pub frames: u64,
    pub raw_observation: Option<RawObservation>,
    pub owners: Vec<SavedOwner>,
}

/// A V3 source declaration requiring comparison with independent evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawBatchOrigin {
    /// Declarations must be compared to independent trusted records; they are
    /// not inferred from, or authenticated by, diagnostic owner snapshots.
    pub request_id: String,
    pub generation_reserved_at: String,
    pub reservation_sha256: [u8; 32],
    pub run_id: String,
    pub audio_data_id: String,
}

fn valid_raw_origin_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

// Match the stream-generation registry's bounded SQLite UTC shape. This is a
// shallow consistency check, not an independently authenticated timestamp.
fn valid_raw_origin_time(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 24 { return false; }
    for (index, &byte) in bytes.iter().enumerate() {
        let expected = match index {
            4 | 7 => Some(b'-'), 10 => Some(b'T'), 13 | 16 => Some(b':'),
            19 => Some(b'.'), 23 => Some(b'Z'), _ => None,
        };
        if expected.map_or(!byte.is_ascii_digit(), |expected| byte != expected) { return false; }
    }
    let pair = |index: usize| (bytes[index] - b'0') * 10 + bytes[index + 1] - b'0';
    (1..=12).contains(&pair(5)) && (1..=31).contains(&pair(8))
        && pair(11) <= 23 && pair(14) <= 59 && pair(17) <= 59
}

/// V3 raw batches preserve complete CPAL blocks in absolute stream-frame
/// coordinates, not WAV offsets. The owners and commit states are recorded
/// observations: in particular, None is Unknown, never "not committed".
/// The caller must independently bind the batch to trusted request, generation,
/// reservation and file-identity evidence. This format does not authenticate
/// those declarations or prove the device captured a continuous signal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawBatchDescriptor {
    pub version: u32,
    pub stream_generation: u64,
    pub sample_rate: u32,
    pub source_channels: Vec<usize>,
    /// Frozen software input-acceptance boundary, exclusive. This is not a
    /// device continuity or business-recording completeness guarantee.
    pub accepted_through: u64,
    pub blocks: Vec<RawObservation>,
    /// Diagnostic snapshots; they cannot alone establish block ownership.
    pub owners: Vec<SavedOwner>,
    /// Optional untrusted origin claim. Earlier V3 batches omitted it and must
    /// remain readable; absence cannot authorize owner association or release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RawBatchOrigin>,
}

/// An observed ledger range, not an assertion that the recording owns it.
/// The original sample count is stored independently of the declared frame
/// coordinates so even an interrupted or inconsistent ledger can be kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticProjectedBlock {
    pub start_frame: u64,
    pub end_frame: u64,
    pub sample_count: u64,
}

/// These are the original pending command's declarations, not a proven
/// position for the allocation or evidence of writer-channel coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticProjectedPendingBlock {
    pub declared_start_frame: u64,
    pub declared_frames: u64,
    pub sample_count: u64,
}

/// Diagnostic copy of a possibly interrupted coordinator update. Floating
/// times are IEEE-754 bits, including negative zero and non-finite values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticProjectedBounds {
    pub requested_seconds_bits: u64,
    pub attach_sample: u64,
    pub attach_seconds_bits: u64,
    pub timing_quality: crate::audio::TimingQuality,
    pub warmup_frames: u64,
    pub target_frames: u64,
    pub retained_start: u64,
    pub retained_end: u64,
}

/// These are observations, not a proven owner, timing, or coverage claim.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticProjectedOwner {
    pub capture_id: u64,
    pub run_id: Option<String>,
    pub audio_data_id: Option<String>,
    pub planned_wav_path: Option<PathBuf>,
    pub actual_wav_path: Option<PathBuf>,
    pub bounds: Option<DiagnosticProjectedBounds>,
    pub requested_seconds_bits: Option<u64>,
    pub warmup_frames: Option<u64>,
    pub target_frames: Option<u64>,
    pub durable_frames: u64,
    pub original_manifest: Option<CaptureManifest>,
}

/// Exact ledger entries in their original order. Offsets are declared
/// session-relative coordinates; gaps, overlap and order are not repaired.
/// Only an independent receipt binds the file to the original request and
/// stream generation. No contents of this descriptor authorize release.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticProjectedDescriptor {
    pub version: u32,
    pub stream_generation: u64,
    pub sample_rate: u32,
    pub source_channels: Vec<usize>,
    pub owner: DiagnosticProjectedOwner,
    pub blocks: Vec<DiagnosticProjectedBlock>,
    /// Queued Data payloads not represented by any same-Arc ledger entry,
    /// preserving queue order. Earlier JCPRJ001 files omitted an empty list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_blocks: Vec<DiagnosticProjectedPendingBlock>,
}

impl DiagnosticProjectedDescriptor {
    fn validate(&self) -> io::Result<u64> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid diagnostic projected descriptor");
        if self.version != 1 || self.stream_generation == 0 || self.sample_rate == 0
            || self.source_channels.is_empty() || self.source_channels.len() > u16::MAX as usize
            || (self.blocks.is_empty() && self.pending_blocks.is_empty())
            || self.blocks.len() > MAX_RAW_BATCH_BLOCKS
            || self.pending_blocks.len() > MAX_RAW_BATCH_BLOCKS {
            return Err(invalid());
        }
        let ledger_samples = self.blocks.iter().try_fold(0_u64, |total, block| {
            total.checked_add(block.sample_count)
                .filter(|count| *count <= MAX_DIAGNOSTIC_PROJECTED_SAMPLES)
                .ok_or_else(invalid)
        })?;
        self.pending_blocks.iter().try_fold(ledger_samples, |total, block| {
            total.checked_add(block.sample_count)
                .filter(|count| *count <= MAX_DIAGNOSTIC_PROJECTED_SAMPLES)
                .ok_or_else(invalid)
        })
    }
}

impl RawBatchDescriptor {
    fn validate(&self) -> io::Result<u64> {
        let channels = self.source_channels.len();
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid raw batch descriptor");
        if self.version != 3 || self.stream_generation == 0 || self.sample_rate == 0
            || channels == 0 || channels > u16::MAX as usize
            || self.source_channels.iter().copied().ne(0..channels)
            || self.blocks.is_empty() || self.blocks.len() > MAX_RAW_BATCH_BLOCKS
            || self.owners.len() > MAX_OWNERS
            || self.origin.as_ref().is_some_and(|origin| {
                !valid_raw_origin_id(&origin.request_id)
                    || !valid_raw_origin_id(&origin.run_id)
                    || !valid_raw_origin_id(&origin.audio_data_id)
                    || !valid_raw_origin_time(&origin.generation_reserved_at)
            })
        {
            return Err(invalid());
        }
        let mut previous_end = None;
        let mut total = 0u64;
        for block in &self.blocks {
            let end = block.block_start.checked_add(block.block_frames).ok_or_else(invalid)?;
            let count = block.block_frames.checked_mul(channels as u64).ok_or_else(invalid)?;
            if block.block_frames == 0 || count > MAX_RAW_BATCH_BLOCK_SAMPLES
                || end > self.accepted_through
                || previous_end.is_some_and(|previous| block.block_start < previous)
            {
                return Err(invalid());
            }
            total = total.checked_add(count).filter(|count| *count <= MAX_RAW_BATCH_SAMPLES)
                .ok_or_else(invalid)?;
            previous_end = Some(end);
        }
        Ok(total)
    }
}

impl RecoveryDescriptor {
    fn validate(&self, samples: u64) -> io::Result<()> {
        let channels = self.source_channels.len();
        let state = self
            .raw_observation
            .as_ref()
            .and_then(|raw| raw.engine_commit_state);
        let version_valid = matches!(
            (self.version, self.kind, state),
            (1, _, None) | (2, RecoveryKind::RawInput, Some(_))
        );
        if !version_valid
            || self.sample_rate == 0
            || self.frames == 0
            || channels == 0
            || channels > u16::MAX as usize
            || self.owners.len() > MAX_OWNERS
            || self.stream_generation == Some(0)
            || self.start_frame.checked_add(self.frames).is_none()
            || self.frames.checked_mul(channels as u64) != Some(samples)
            || samples > MAX_RECOVERY_SAMPLES
            || (self.kind == RecoveryKind::RawInput) != self.raw_observation.is_some()
            || (self.kind != RecoveryKind::RawInput && self.owners.len() != 1)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid recovery descriptor or sample count",
            ));
        }
        let mut channel_ids = Vec::new();
        channel_ids
            .try_reserve_exact(channels)
            .map_err(|_| io::Error::other("cannot allocate recovery channel validation"))?;
        channel_ids.extend_from_slice(&self.source_channels);
        channel_ids.sort_unstable();
        if channel_ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate recovery source channel",
            ));
        }
        if self.kind == RecoveryKind::RawInput
            && self.source_channels.iter().copied().ne(0..channels)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "raw input must preserve all source channels in order",
            ));
        }
        if let Some(raw) = &self.raw_observation {
            let end = self.start_frame + self.frames;
            if raw.block_frames == 0
                || self.start_frame < raw.block_start
                || raw
                    .block_start
                    .checked_add(raw.block_frames)
                    .is_none_or(|block_end| end > block_end)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "fragment exceeds the original input block",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct RecoverySpoolError {
    /// The exclusive create has already happened. This file may be partial;
    /// never overwrite, silently delete it, or automatically retry with a
    /// different name after an uncertain write/sync result.
    pub possible_file: PathBuf,
    pub message: String,
}
impl std::fmt::Display for RecoverySpoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "recovery file {}: {}",
            self.possible_file.display(),
            self.message
        )
    }
}
impl std::error::Error for RecoverySpoolError {}

/// Receipt and pinned file remain together until the owner has acknowledged
/// the exact snapshot. A successful file is not automatically imported.
pub struct PersistedRecovery {
    file: AnchoredRecovery,
    descriptor: RecoveryDescriptor,
    digest: [u8; 32],
    payload_digest: [u8; 32],
}

/// The held handle and parent anchors remain alive with this receipt. Neither
/// it nor its hashes authorize dropping/replaying the original input blocks.
pub struct PersistedRawBatch {
    file: AnchoredRecovery,
    descriptor: RawBatchDescriptor,
    digest: [u8; 32],
    payload_digest: [u8; 32],
}

/// A synced diagnostic copy. It is deliberately not a live handoff token.
pub struct PersistedDiagnosticProjected {
    file: AnchoredRecovery,
    descriptor: DiagnosticProjectedDescriptor,
    digest: [u8; 32],
    payload_digest: [u8; 32],
}
impl PersistedDiagnosticProjected {
    pub fn descriptor(&self) -> &DiagnosticProjectedDescriptor { &self.descriptor }
    pub fn digest(&self) -> [u8; 32] { self.digest }
    pub fn payload_digest(&self) -> [u8; 32] { self.payload_digest }
    pub fn resolved_guid_path(&self) -> &Path { self.file.resolved_guid_path() }
    pub fn directory_identity(&self) -> &DirectoryIdentity { self.file.directory_identity() }
    pub fn file_identity(&self) -> &AnchoredFileIdentity { self.file.file_identity() }
}
impl PersistedRawBatch {
    pub fn descriptor(&self) -> &RawBatchDescriptor { &self.descriptor }
    pub fn digest(&self) -> [u8; 32] { self.digest }
    pub fn payload_digest(&self) -> [u8; 32] { self.payload_digest }
    pub fn resolved_guid_path(&self) -> &Path { self.file.resolved_guid_path() }
    pub fn directory_identity(&self) -> &DirectoryIdentity { self.file.directory_identity() }
    pub fn file_identity(&self) -> &AnchoredFileIdentity { self.file.file_identity() }
}
impl PersistedRecovery {
    pub fn descriptor(&self) -> &RecoveryDescriptor {
        &self.descriptor
    }
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
    /// SHA-256 of exact little-endian f32 bytes, suitable for comparison with
    /// the original worker-owned block before any release acknowledgement.
    pub fn payload_digest(&self) -> [u8; 32] {
        self.payload_digest
    }
    pub fn resolved_guid_path(&self) -> &Path {
        self.file.resolved_guid_path()
    }
    pub fn directory_identity(&self) -> &DirectoryIdentity {
        self.file.directory_identity()
    }
    /// Persist this identity together with the GUID path and directory ID;
    /// it must be independently checked on any future read-only reopen.
    pub fn file_identity(&self) -> &AnchoredFileIdentity {
        self.file.file_identity()
    }
}

struct LimitedBuffer(Vec<u8>, usize);
impl Write for LimitedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.1.saturating_sub(self.0.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "recovery metadata exceeds limit",
            ));
        }
        self.0
            .try_reserve(bytes.len())
            .map_err(|_| io::Error::other("cannot allocate recovery metadata"))?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn hashed_write(file: &mut impl Write, digest: &mut Sha256, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    digest.update(bytes);
    Ok(())
}

/// Digest an original in-memory sample slice using the container's exact
/// little-endian f32 representation, without allocating a second sample copy.
pub fn sample_digest(samples: &[f32]) -> [u8; 32] {
    sample_digest_fragments(std::iter::once(samples))
}

/// Hash consecutive sample slices without joining them or changing f32 bits.
/// This does not validate their frame coordinates or authorize releasing RAM.
pub fn sample_digest_fragments<'a>(fragments: impl IntoIterator<Item = &'a [f32]>) -> [u8; 32] {
    let mut digest = Sha256::new();
    let mut chunk = [0u8; 16 * 1024];
    for samples in fragments {
        for block in samples.chunks(chunk.len() / 4) {
            for (sample, output) in block.iter().zip(chunk.chunks_exact_mut(4)) {
                output.copy_from_slice(&sample.to_bits().to_le_bytes());
            }
            digest.update(&chunk[..block.len() * 4]);
        }
    }
    digest.finalize().into()
}

trait DurableRecoveryFile: Read + Write + Seek {
    fn sync_recovery(&mut self) -> io::Result<()>;
}
impl DurableRecoveryFile for AnchoredRecovery {
    fn sync_recovery(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

fn write_verified(
    file: &mut impl DurableRecoveryFile,
    descriptor: &RecoveryDescriptor,
    samples: &[f32],
) -> io::Result<([u8; 32], [u8; 32])> {
    let sample_count =
        u64::try_from(samples.len()).map_err(|_| io::Error::other("sample count overflow"))?;
    descriptor.validate(sample_count)?;
    write_verified_chunks(file, descriptor, std::iter::once(Ok(samples)))
}

fn write_verified_chunks<'a>(
    file: &mut impl DurableRecoveryFile,
    descriptor: &RecoveryDescriptor,
    fragments: impl IntoIterator<Item = io::Result<&'a [f32]>>,
) -> io::Result<([u8; 32], [u8; 32])> {
    let sample_count = descriptor.frames
        .checked_mul(u64::try_from(descriptor.source_channels.len())
            .map_err(|_| io::Error::other("channel count overflow"))?)
        .ok_or_else(|| io::Error::other("sample count overflow"))?;
    descriptor.validate(sample_count)?;
    let mut metadata = LimitedBuffer(Vec::new(), MAX_RECOVERY_METADATA_BYTES);
    serde_json::to_writer(&mut metadata, descriptor)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let magic = if descriptor.version == 1 { MAGIC_V1 } else { MAGIC_V2 };
    let (expected, expected_payload) =
        write_container(file, magic, &metadata.0, sample_count, fragments)?;
    let inspected = inspect_recovery(file)?;
    if inspected.digest != expected
        || inspected.payload_digest != expected_payload
        || inspected.descriptor != *descriptor
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery verification disagrees with source",
        ));
    }
    Ok((expected, expected_payload))
}

/// The common streaming container transport; versions validate their own
/// metadata and source spans before providing each fragment. No payload is
/// collected in memory, and a receipt is issued only after a sync and readback.
fn write_container<'a>(
    file: &mut impl DurableRecoveryFile,
    magic: &[u8; 8],
    metadata: &[u8],
    sample_count: u64,
    fragments: impl IntoIterator<Item = io::Result<&'a [f32]>>,
) -> io::Result<([u8; 32], [u8; 32])> {
    let metadata_len = u32::try_from(metadata.len())
        .map_err(|_| io::Error::other("metadata length overflow"))?;
    if file.seek(SeekFrom::End(0))? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "recovery handle is not empty",
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut digest = Sha256::new();
    let mut payload_digest = Sha256::new();
    hashed_write(file, &mut digest, magic)?;
    hashed_write(file, &mut digest, &metadata_len.to_le_bytes())?;
    hashed_write(file, &mut digest, &sample_count.to_le_bytes())?;
    hashed_write(file, &mut digest, metadata)?;
    let mut chunk = [0u8; 16 * 1024];
    let mut written = 0u64;
    for samples in fragments {
        let samples = samples?;
        if samples.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "empty recovery fragment is not permitted"));
        }
        let next = written.checked_add(u64::try_from(samples.len())
            .map_err(|_| io::Error::other("sample count overflow"))?)
            .ok_or_else(|| io::Error::other("sample count overflow"))?;
        if next > sample_count {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "recovery fragments exceed the declared sample count"));
        }
        for block in samples.chunks(chunk.len() / 4) {
            for (sample, output) in block.iter().zip(chunk.chunks_exact_mut(4)) {
                output.copy_from_slice(&sample.to_bits().to_le_bytes());
            }
            payload_digest.update(&chunk[..block.len() * 4]);
            hashed_write(file, &mut digest, &chunk[..block.len() * 4])?;
        }
        written = next;
    }
    if written != sample_count {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            "recovery fragments do not contain all declared samples"));
    }
    let expected: [u8; 32] = digest.finalize().into();
    file.write_all(&expected)?;
    file.write_all(END_MAGIC)?;
    file.flush()?;
    file.sync_recovery()?;
    let expected_payload: [u8; 32] = payload_digest.finalize().into();
    Ok((expected, expected_payload))
}

/// Create the container only after capture has stopped. `file` must come
/// from `AnchoredDirectory::create_recovery`; its held handle and ancestor
/// locks survive in the success receipt. No I/O belongs on the capture thread.
pub fn persist_recovery(
    mut file: AnchoredRecovery,
    descriptor: RecoveryDescriptor,
    samples: &[f32],
) -> Result<PersistedRecovery, RecoverySpoolError> {
    let path = file.resolved_guid_path().to_owned();
    let (digest, payload_digest) =
        write_verified(&mut file, &descriptor, samples).map_err(|error| RecoverySpoolError {
            possible_file: path,
            message: error.to_string(),
        })?;
    Ok(PersistedRecovery {
        file,
        descriptor,
        digest,
        payload_digest,
    })
}

fn persist_checked_fragments<'a>(
    mut file: AnchoredRecovery,
    descriptor: RecoveryDescriptor,
    fragments: impl IntoIterator<Item = io::Result<&'a [f32]>>,
) -> Result<PersistedRecovery, RecoverySpoolError> {
    let path = file.resolved_guid_path().to_owned();
    let (digest, payload_digest) = write_verified_chunks(&mut file, &descriptor, fragments)
        .map_err(|error| RecoverySpoolError { possible_file: path, message: error.to_string() })?;
    Ok(PersistedRecovery { file, descriptor, digest, payload_digest })
}

/// Write multiple slices as one continuous JCR. Slices are not concatenated in
/// memory. Their total must equal the descriptor; the caller must separately
/// establish their order and frame coordinates. Empty slices are rejected.
pub fn persist_recovery_fragments<'a>(
    file: AnchoredRecovery,
    descriptor: RecoveryDescriptor,
    fragments: impl IntoIterator<Item = &'a [f32]>,
) -> Result<PersistedRecovery, RecoverySpoolError> {
    persist_checked_fragments(file, descriptor, fragments.into_iter().map(Ok))
}

/// Write contiguous, frame-aligned blocks while checking their absolute or
/// session-relative starts against the descriptor. The data source must be a
/// frozen stopped-source snapshot; this function only proves the supplied
/// spans join in order and that the JCR matches those supplied sample bits.
pub fn persist_recovery_spans<'a>(
    file: AnchoredRecovery,
    descriptor: RecoveryDescriptor,
    spans: impl IntoIterator<Item = (u64, &'a [f32])>,
) -> Result<PersistedRecovery, RecoverySpoolError> {
    let channels = descriptor.source_channels.len();
    let mut next_frame = descriptor.start_frame;
    let end = descriptor.start_frame.checked_add(descriptor.frames);
    let checked = spans.into_iter().map(move |(start, samples)| {
        if channels == 0 || samples.is_empty() || samples.len() % channels != 0
            || start != next_frame
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "recovery spans are empty, noncontiguous, or not frame-aligned"));
        }
        let frames = u64::try_from(samples.len() / channels)
            .map_err(|_| io::Error::other("recovery span length overflow"))?;
        next_frame = next_frame.checked_add(frames)
            .filter(|next| end.is_some_and(|end| *next <= end))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput,
                "recovery span exceeds the declared frame range"))?;
        Ok(samples)
    });
    persist_checked_fragments(file, descriptor, checked)
}

fn write_verified_raw_batch<'a>(
    file: &mut impl DurableRecoveryFile,
    descriptor: &RawBatchDescriptor,
    blocks: impl IntoIterator<Item = (u64, &'a [f32])>,
) -> io::Result<([u8; 32], [u8; 32])> {
    let sample_count = descriptor.validate()?;
    let mut metadata = LimitedBuffer(Vec::new(), MAX_RAW_BATCH_METADATA_BYTES);
    serde_json::to_writer(&mut metadata, descriptor)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let channels = descriptor.source_channels.len() as u64;
    let checked = blocks.into_iter().enumerate().map(|(index, (start, samples))| {
        let observation = descriptor.blocks.get(index).ok_or_else(||
            io::Error::new(io::ErrorKind::InvalidInput, "extra raw batch block"))?;
        let expected = observation.block_frames.checked_mul(channels)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "raw block length overflow"))?;
        if start != observation.block_start || u64::try_from(samples.len()).ok() != Some(expected) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "raw batch data does not match its complete declared block"));
        }
        Ok(samples)
    });
    let (digest, payload_digest) =
        write_container(file, MAGIC_V3, &metadata.0, sample_count, checked)?;
    let inspected = inspect_raw_batch_with_cancellation(file, || false)?;
    if inspected.descriptor != *descriptor || inspected.digest != digest
        || inspected.payload_digest != payload_digest
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData,
            "raw batch verification disagrees with source"));
    }
    Ok((digest, payload_digest))
}

/// Persist complete stopped-source blocks using one synced, self-checking JCR.
/// Each item must be exactly one corresponding original block; gaps are recorded
/// explicitly by absolute frame ranges and never filled. A failed operation may
/// leave an incomplete or already-synced file and never releases source RAM.
pub fn persist_raw_batch<'a>(
    mut file: AnchoredRecovery,
    descriptor: RawBatchDescriptor,
    blocks: impl IntoIterator<Item = (u64, &'a [f32])>,
) -> Result<PersistedRawBatch, RecoverySpoolError> {
    let path = file.resolved_guid_path().to_owned();
    let (digest, payload_digest) = write_verified_raw_batch(&mut file, &descriptor, blocks)
        .map_err(|error| RecoverySpoolError { possible_file: path, message: error.to_string() })?;
    Ok(PersistedRawBatch { file, descriptor, digest, payload_digest })
}

fn write_verified_diagnostic_projected<'a>(
    file: &mut impl DurableRecoveryFile,
    descriptor: &DiagnosticProjectedDescriptor,
    blocks: impl IntoIterator<Item = (u64, u64, &'a [f32])>,
    pending: impl IntoIterator<Item = (u64, u64, &'a [f32])>,
) -> io::Result<([u8; 32], [u8; 32])> {
    let sample_count = descriptor.validate()?;
    let mut metadata = LimitedBuffer(Vec::new(), MAX_RAW_BATCH_METADATA_BYTES);
    serde_json::to_writer(&mut metadata, descriptor)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut supplied = 0_usize;
    let checked_blocks = blocks.into_iter().enumerate().map(|(index, (start, end, samples))| {
        supplied += 1;
        let observed = descriptor.blocks.get(index).ok_or_else(||
            io::Error::new(io::ErrorKind::InvalidInput, "extra projected diagnostic block"))?;
        if start != observed.start_frame || end != observed.end_frame
            || u64::try_from(samples.len()).ok() != Some(observed.sample_count) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "projected diagnostic block differs from its observation"));
        }
        Ok(samples)
    });
    let mut supplied_pending = 0_usize;
    let checked_pending = pending.into_iter().enumerate().map(|(index, (start, frames, samples))| {
        supplied_pending += 1;
        let observed = descriptor.pending_blocks.get(index).ok_or_else(||
            io::Error::new(io::ErrorKind::InvalidInput, "extra pending projected block"))?;
        if start != observed.declared_start_frame || frames != observed.declared_frames
            || u64::try_from(samples.len()).ok() != Some(observed.sample_count) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "pending projected block differs from its declaration"));
        }
        Ok(samples)
    });
    let checked = checked_blocks.chain(checked_pending)
        .filter(|result| !result.as_ref().is_ok_and(|samples| samples.is_empty()));
    let (digest, payload_digest) = write_container(
        file, MAGIC_PROJECTED_DIAGNOSTIC, &metadata.0, sample_count, checked,
    )?;
    if supplied != descriptor.blocks.len() || supplied_pending != descriptor.pending_blocks.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            "projected diagnostic snapshot is missing a block"));
    }
    let inspected = inspect_diagnostic_projected_with_cancellation(file, || false)?;
    if inspected.descriptor != *descriptor || inspected.digest != digest
        || inspected.payload_digest != payload_digest {
        return Err(io::Error::new(io::ErrorKind::InvalidData,
            "projected diagnostic readback differs from the snapshot"));
    }
    Ok((digest, payload_digest))
}

/// Persist exact, possibly conflicting ledger observations. This operation
/// never acknowledges the source or establishes session coverage.
pub fn persist_diagnostic_projected<'a>(
    mut file: AnchoredRecovery,
    descriptor: DiagnosticProjectedDescriptor,
    blocks: impl IntoIterator<Item = (u64, u64, &'a [f32])>,
    pending: impl IntoIterator<Item = (u64, u64, &'a [f32])>,
) -> Result<PersistedDiagnosticProjected, RecoverySpoolError> {
    let path = file.resolved_guid_path().to_owned();
    let (digest, payload_digest) =
        write_verified_diagnostic_projected(&mut file, &descriptor, blocks, pending)
            .map_err(|error| RecoverySpoolError { possible_file: path, message: error.to_string() })?;
    Ok(PersistedDiagnosticProjected { file, descriptor, digest, payload_digest })
}

#[derive(Debug, Clone)]
pub struct RecoveryInspection {
    pub descriptor: RecoveryDescriptor,
    pub sample_count: u64,
    pub digest: [u8; 32],
    pub payload_digest: [u8; 32],
}

#[derive(Debug, Clone)]
pub struct RawBatchInspection {
    pub descriptor: RawBatchDescriptor,
    pub sample_count: u64,
    pub digest: [u8; 32],
    pub payload_digest: [u8; 32],
}

#[derive(Debug, Clone)]
pub struct DiagnosticProjectedInspection {
    pub descriptor: DiagnosticProjectedDescriptor,
    pub sample_count: u64,
    pub digest: [u8; 32],
    pub payload_digest: [u8; 32],
}

struct ContainerInspection<T> {
    descriptor: T,
    sample_count: u64,
    digest: [u8; 32],
    payload_digest: [u8; 32],
}

/// Inspect a complete file without changing it. This validates the container,
/// not external identities, physical timing, or whether its owner may ack.
pub fn inspect_recovery(file: &mut (impl Read + Seek)) -> io::Result<RecoveryInspection> {
    inspect_recovery_with_cancellation(file, || false)
}

/// Inspect with cancellation at bounded read boundaries. A blocked OS read or
/// seek itself cannot be interrupted here. `Interrupted` never constitutes a
/// successful verification and leaves the source and file untouched.
pub fn inspect_recovery_with_cancellation(
    file: &mut (impl Read + Seek),
    cancelled: impl Fn() -> bool,
) -> io::Result<RecoveryInspection> {
    let inspected = inspect_container::<RecoveryDescriptor>(
        file, &[MAGIC_V1, MAGIC_V2], MAX_RECOVERY_METADATA_BYTES,
        MAX_RECOVERY_SAMPLES, cancelled,
        |descriptor, magic, sample_count| {
            let version = if magic == MAGIC_V1 { 1 } else { 2 };
            if descriptor.version != version {
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    "recovery magic and descriptor version differ"));
            }
            descriptor.validate(sample_count)
        },
    )?;
    Ok(RecoveryInspection { descriptor: inspected.descriptor, sample_count: inspected.sample_count,
        digest: inspected.digest, payload_digest: inspected.payload_digest })
}

/// Recheck a complete V3 batch without modifying it. Identity and provenance
/// must be checked independently using the pinned file and trusted receipt.
pub fn inspect_raw_batch_with_cancellation(
    file: &mut (impl Read + Seek),
    cancelled: impl Fn() -> bool,
) -> io::Result<RawBatchInspection> {
    let inspected = inspect_container::<RawBatchDescriptor>(
        file, &[MAGIC_V3], MAX_RAW_BATCH_METADATA_BYTES,
        MAX_RAW_BATCH_SAMPLES, cancelled,
        |descriptor, _, sample_count| {
            if descriptor.validate()? != sample_count {
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    "raw batch payload length differs from block metadata"));
            }
            Ok(())
        },
    )?;
    Ok(RawBatchInspection { descriptor: inspected.descriptor, sample_count: inspected.sample_count,
        digest: inspected.digest, payload_digest: inspected.payload_digest })
}

/// Verify the diagnostic file without treating declared ranges as coverage.
pub fn inspect_diagnostic_projected_with_cancellation(
    file: &mut (impl Read + Seek),
    cancelled: impl Fn() -> bool,
) -> io::Result<DiagnosticProjectedInspection> {
    let inspected = inspect_container::<DiagnosticProjectedDescriptor>(
        file, &[MAGIC_PROJECTED_DIAGNOSTIC], MAX_RAW_BATCH_METADATA_BYTES,
        MAX_DIAGNOSTIC_PROJECTED_SAMPLES, cancelled,
        |descriptor, _, sample_count| {
            if descriptor.validate()? != sample_count {
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    "projected diagnostic sample count differs from metadata"));
            }
            Ok(())
        },
    )?;
    Ok(DiagnosticProjectedInspection { descriptor: inspected.descriptor,
        sample_count: inspected.sample_count, digest: inspected.digest,
        payload_digest: inspected.payload_digest })
}

fn inspect_container<T: DeserializeOwned>(
    file: &mut (impl Read + Seek),
    accepted_magic: &[&[u8; 8]],
    max_metadata_bytes: usize,
    max_samples: u64,
    cancelled: impl Fn() -> bool,
    validate: impl FnOnce(&T, &[u8; 8], u64) -> io::Result<()>,
) -> io::Result<ContainerInspection<T>> {
    let check = || {
        if cancelled() {
            Err(io::Error::new(io::ErrorKind::Interrupted, "recovery inspection cancelled"))
        } else {
            Ok(())
        }
    };
    check()?;
    let length = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; HEADER_LEN as usize];
    file.read_exact(&mut header)?;
    let magic: &[u8; 8] = header[..8].try_into().unwrap();
    if !accepted_magic.contains(&magic) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown recovery format",
        ));
    }
    let metadata_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let sample_count = u64::from_le_bytes(header[12..20].try_into().unwrap());
    if metadata_len > max_metadata_bytes || sample_count > max_samples {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery file exceeds limits",
        ));
    }
    let expected_len = HEADER_LEN
        .checked_add(metadata_len as u64)
        .and_then(|n| {
            sample_count
                .checked_mul(4)
                .and_then(|bytes| n.checked_add(bytes))
        })
        .and_then(|n| n.checked_add(FOOTER_LEN))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "recovery length overflow"))?;
    if length != expected_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete recovery file",
        ));
    }
    let mut metadata = Vec::new();
    metadata
        .try_reserve_exact(metadata_len)
        .map_err(|_| io::Error::other("cannot allocate recovery metadata"))?;
    metadata.resize(metadata_len, 0);
    file.read_exact(&mut metadata)?;
    check()?;
    let descriptor: T = serde_json::from_slice(&metadata)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    validate(&descriptor, magic, sample_count)?;
    let mut digest = Sha256::new();
    let mut payload_digest = Sha256::new();
    digest.update(header);
    digest.update(&metadata);
    let mut remaining = sample_count * 4;
    let mut buffer = [0u8; 16 * 1024];
    while remaining != 0 {
        check()?;
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count])?;
        digest.update(&buffer[..count]);
        payload_digest.update(&buffer[..count]);
        remaining -= count as u64;
    }
    let actual: [u8; 32] = digest.finalize().into();
    let mut stored = [0u8; 32];
    let mut end = [0u8; 8];
    check()?;
    file.read_exact(&mut stored)?;
    file.read_exact(&mut end)?;
    check()?;
    if stored != actual || &end != END_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery checksum or footer mismatch",
        ));
    }
    Ok(ContainerInspection {
        descriptor,
        sample_count,
        digest: actual,
        payload_digest: payload_digest.finalize().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anchored_wav::AnchoredDirectory;
    use std::fs::{self, OpenOptions};
    use std::io::Cursor;

    struct FaultyFile {
        cursor: Cursor<Vec<u8>>,
        written: usize,
        fail_after: Option<usize>,
        fail_sync: bool,
        corrupt_on_sync: bool,
    }
    impl FaultyFile {
        fn new() -> Self {
            Self {
                cursor: Cursor::new(Vec::new()),
                written: 0,
                fail_after: None,
                fail_sync: false,
                corrupt_on_sync: false,
            }
        }
    }
    impl Read for FaultyFile {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.cursor.read(bytes)
        }
    }
    impl Write for FaultyFile {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let allowed = self.fail_after.map_or(bytes.len(), |limit| {
                bytes.len().min(limit.saturating_sub(self.written))
            });
            if allowed == 0 {
                return Err(io::Error::other("injected short write"));
            }
            let count = self.cursor.write(&bytes[..allowed])?;
            self.written += count;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Seek for FaultyFile {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.cursor.seek(position)
        }
    }
    impl DurableRecoveryFile for FaultyFile {
        fn sync_recovery(&mut self) -> io::Result<()> {
            if self.fail_sync {
                return Err(io::Error::other("injected sync failure"));
            }
            if self.corrupt_on_sync {
                let bytes = self.cursor.get_mut();
                let position = bytes.len() - FOOTER_LEN as usize - 1;
                bytes[position] ^= 1;
            }
            Ok(())
        }
    }

    fn descriptor() -> RecoveryDescriptor {
        RecoveryDescriptor {
            version: 1,
            kind: RecoveryKind::RawInput,
            stream_generation: Some(7),
            sample_rate: 48_000,
            source_channels: vec![0, 1],
            start_frame: 100,
            frames: 2,
            raw_observation: Some(RawObservation {
                block_start: 100,
                block_frames: 2,
                engine_commit_state: None,
                callback_seconds_bits: 1.5_f64.to_bits(),
                capture_delay_seconds_bits: Some(0.01_f64.to_bits()),
                capture_clock_verified: false,
                wasapi_capture_nanos: Some(u128::MAX.to_string()),
                wasapi_callback_nanos: Some(u128::MAX.to_string()),
                wasapi_validity: Some("diagnostic".into()),
                first_unprojected_sample: Some(100),
                first_software_rejected_sample: None,
                backend_faults: 1,
                input_fault: None,
            }),
            owners: vec![],
        }
    }

    fn create(directory: &Path, name: &str) -> AnchoredRecovery {
        let anchor = AnchoredDirectory::open(directory).unwrap();
        let identity = anchor.identity().clone();
        anchor.create_recovery(name, &identity).unwrap()
    }

    fn diagnostic_descriptor() -> DiagnosticProjectedDescriptor {
        DiagnosticProjectedDescriptor {
            version: 1,
            stream_generation: 7,
            sample_rate: 48_000,
            source_channels: vec![1, 0],
            owner: DiagnosticProjectedOwner {
                capture_id: 3,
                run_id: None,
                audio_data_id: None,
                planned_wav_path: None,
                actual_wav_path: None,
                bounds: Some(DiagnosticProjectedBounds {
                    requested_seconds_bits: (-0.0_f64).to_bits(),
                    attach_sample: 0,
                    attach_seconds_bits: f64::NAN.to_bits(),
                    timing_quality: crate::audio::TimingQuality::UnverifiedCaptureClock,
                    warmup_frames: 3,
                    target_frames: 100,
                    retained_start: 3,
                    retained_end: 103,
                }),
                requested_seconds_bits: Some(f64::INFINITY.to_bits()),
                warmup_frames: Some(3),
                target_frames: Some(100),
                durable_frames: 2,
                original_manifest: None,
            },
            blocks: vec![
                DiagnosticProjectedBlock { start_frame: 2, end_frame: 3, sample_count: 4 },
                DiagnosticProjectedBlock { start_frame: 10, end_frame: 10, sample_count: 3 },
                DiagnosticProjectedBlock { start_frame: 4, end_frame: 1, sample_count: 0 },
            ],
            pending_blocks: vec![
                DiagnosticProjectedPendingBlock { declared_start_frame: u64::MAX, declared_frames: 0, sample_count: 2 },
                DiagnosticProjectedPendingBlock { declared_start_frame: 8, declared_frames: u64::MAX, sample_count: 1 },
            ],
        }
    }

    #[test]
    fn diagnostic_projected_preserves_gaps_conflicts_order_and_exact_bits() {
        let descriptor = diagnostic_descriptor();
        let first = [0.0, -0.0, f32::from_bits(0x7fc01234), 1.0];
        let second = [2.0, -3.0, f32::from_bits(0xff800000)];
        let pending_first = [0.375, -0.0];
        let pending_second = [f32::from_bits(0x7f800001)];
        let mut file = FaultyFile::new();
        let (_, digest) = write_verified_diagnostic_projected(&mut file, &descriptor, [
            (2, 3, first.as_slice()), (10, 10, second.as_slice()), (4, 1, &[]),
        ], [
            (u64::MAX, 0, pending_first.as_slice()), (8, u64::MAX, pending_second.as_slice()),
        ]).unwrap();
        let inspection = inspect_diagnostic_projected_with_cancellation(&mut file, || false).unwrap();
        assert_eq!(inspection.descriptor, descriptor);
        assert_eq!(inspection.sample_count, 10);
        assert_eq!(digest, sample_digest_fragments([
            first.as_slice(), second.as_slice(), pending_first.as_slice(), pending_second.as_slice(),
        ]));
        let bytes = file.cursor.get_ref();
        assert_eq!(&bytes[..8], MAGIC_PROJECTED_DIAGNOSTIC);
        let metadata_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let expected: Vec<u8> = first.iter().chain(second.iter()).chain(pending_first.iter()).chain(pending_second.iter())
            .flat_map(|sample| sample.to_bits().to_le_bytes()).collect();
        assert_eq!(&bytes[20 + metadata_len..20 + metadata_len + expected.len()], expected);
        assert!(inspect_recovery(&mut file).is_err());
        assert!(inspect_raw_batch_with_cancellation(&mut file, || false).is_err());
        assert_eq!(inspect_diagnostic_projected_with_cancellation(&mut file, || true).unwrap_err().kind(),
            io::ErrorKind::Interrupted);
    }

    #[test]
    fn diagnostic_projected_rejects_lost_blocks_and_failed_sync_or_readback() {
        let descriptor = diagnostic_descriptor();
        let first = [0.0; 4];
        let second = [0.5; 3];
        let pending_first = [1.0; 2];
        let pending_second = [2.0; 1];
        for stage in 0..6 {
            let mut file = FaultyFile::new();
            file.fail_sync = stage == 2;
            file.corrupt_on_sync = stage == 3;
            let blocks: Vec<(u64, u64, &[f32])> = match stage {
                0 => vec![(2, 4, &first), (10, 10, &second), (4, 1, &[])],
                1 => vec![(2, 3, &first), (10, 10, &second)],
                _ => vec![(2, 3, &first), (10, 10, &second), (4, 1, &[])],
            };
            let pending: Vec<(u64, u64, &[f32])> = match stage {
                4 => vec![(u64::MAX, 1, &pending_first), (8, u64::MAX, &pending_second)],
                5 => vec![(u64::MAX, 0, &pending_first)],
                _ => vec![(u64::MAX, 0, &pending_first), (8, u64::MAX, &pending_second)],
            };
            assert!(write_verified_diagnostic_projected(&mut file, &descriptor, blocks, pending).is_err());
        }
    }

    #[test]
    fn diagnostic_projected_accepts_pending_without_ledger_and_reads_earlier_format() {
        let mut descriptor = diagnostic_descriptor();
        descriptor.blocks.clear();
        let first = [0.375, -0.0];
        let second = [f32::from_bits(0x7fc01234)];
        let mut file = FaultyFile::new();
        write_verified_diagnostic_projected(&mut file, &descriptor, [], [
            (u64::MAX, 0, first.as_slice()), (8, u64::MAX, second.as_slice()),
        ]).unwrap();
        assert_eq!(inspect_diagnostic_projected_with_cancellation(&mut file, || false).unwrap().descriptor,
            descriptor);
        descriptor.blocks.push(DiagnosticProjectedBlock { start_frame: 0, end_frame: 1, sample_count: 2 });
        descriptor.pending_blocks.clear();
        let old_json = serde_json::to_vec(&descriptor).unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&old_json).unwrap().get("pending_blocks").is_none());
        assert_eq!(serde_json::to_vec(&serde_json::from_slice::<DiagnosticProjectedDescriptor>(&old_json).unwrap()).unwrap(), old_json);
    }

    fn raw_batch_descriptor() -> RawBatchDescriptor {
        let observation = descriptor().raw_observation.unwrap();
        let mut first = observation.clone();
        first.engine_commit_state = Some(RawCommitState::Committed);
        let mut second = observation.clone();
        second.block_start = 104;
        second.block_frames = 1;
        second.engine_commit_state = Some(RawCommitState::NotCommitted);
        let mut third = observation;
        third.block_start = 105;
        third.block_frames = 2;
        third.engine_commit_state = None;
        RawBatchDescriptor {
            version: 3, stream_generation: 7, sample_rate: 48_000,
            source_channels: vec![0, 1], accepted_through: 107,
            blocks: vec![first, second, third], owners: vec![], origin: None,
        }
    }

    #[test]
    fn raw_batch_origin_is_optional_bounded_and_survives_readback() {
        let legacy = raw_batch_descriptor();
        let json = serde_json::to_vec(&legacy).unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&json).unwrap().get("origin").is_none());
        assert_eq!(serde_json::from_slice::<RawBatchDescriptor>(&json).unwrap().origin, None);

        let mut with_origin = legacy.clone();
        let origin = RawBatchOrigin {
            request_id: "request_1".into(),
            generation_reserved_at: "2026-11-21T12:34:56.789Z".into(),
            reservation_sha256: [0xa5; 32],
            run_id: "run-1".into(),
            audio_data_id: "audio_1".into(),
        };
        with_origin.origin = Some(origin.clone());
        let a = [0.125; 4]; let b = [0.25; 2]; let c = [0.5; 4];
        let blocks = [(100, a.as_slice()), (104, b.as_slice()), (105, c.as_slice())];
        let mut file = FaultyFile::new();
        write_verified_raw_batch(&mut file, &with_origin, blocks).unwrap();
        assert_eq!(inspect_raw_batch_with_cancellation(&mut file, || false).unwrap().descriptor.origin,
            Some(origin));

        for field in ["request_id", "run_id", "audio_data_id", "generation_reserved_at"] {
            let mut invalid = with_origin.clone();
            let claim = invalid.origin.as_mut().unwrap();
            match field {
                "request_id" => claim.request_id = "bad/id".into(),
                "run_id" => claim.run_id = "x".repeat(129),
                "audio_data_id" => claim.audio_data_id.clear(),
                _ => claim.generation_reserved_at = "2026-99-21T12:34:56.789Z".into(),
            }
            assert!(invalid.validate().is_err());
            // Even a structurally valid, re-hashed file cannot smuggle an
            // invalid declaration through the read-side descriptor checks.
            let metadata = serde_json::to_vec(&invalid).unwrap();
            let mut forged = FaultyFile::new();
            write_container(&mut forged, MAGIC_V3, &metadata, 10,
                [Ok(a.as_slice()), Ok(b.as_slice()), Ok(c.as_slice())]).unwrap();
            assert!(inspect_raw_batch_with_cancellation(&mut forged, || false).is_err());
        }
    }

    #[test]
    fn raw_batch_roundtrip_preserves_absolute_gaps_states_and_sample_bits() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let expected = raw_batch_descriptor();
        let first = [0.0, -0.0, f32::from_bits(0x7fc01234), -0.125];
        let second = [1.0, -1.0];
        let third = [0.5, -0.5, 2.0, f32::from_bits(0x7f800001)];
        let saved = persist_raw_batch(create(&directory, "BATCH001.JCR"), expected.clone(), [
            (100, first.as_slice()), (104, second.as_slice()), (105, third.as_slice()),
        ]).unwrap();
        assert_eq!(saved.descriptor(), &expected);
        assert_eq!(saved.payload_digest(), sample_digest_fragments([
            first.as_slice(), second.as_slice(), third.as_slice(),
        ]));
        let path = saved.resolved_guid_path().to_owned();
        let dir_id = saved.directory_identity().clone();
        let file_id = saved.file_identity().clone();
        let digest = saved.digest();
        drop(saved);
        let mut reader = AnchoredDirectory::open_existing_recovery(&path, &dir_id, &file_id).unwrap();
        let checked = inspect_raw_batch_with_cancellation(&mut reader, || false).unwrap();
        assert_eq!(checked.descriptor, expected);
        assert_eq!(checked.sample_count, 10);
        assert_eq!(checked.digest, digest);
        assert_eq!(checked.payload_digest, sample_digest_fragments([
            first.as_slice(), second.as_slice(), third.as_slice(),
        ]));
        assert!(inspect_recovery(&mut reader).is_err()); // old readers reject v3
        let mut header = [0u8; HEADER_LEN as usize];
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_exact(&mut header).unwrap();
        assert_eq!(&header[..8], MAGIC_V3);
        let metadata_len = u32::from_le_bytes(header[8..12].try_into().unwrap());
        reader.seek(SeekFrom::Start(HEADER_LEN + u64::from(metadata_len))).unwrap();
        for expected_sample in first.iter().chain(second.iter()).chain(third.iter()) {
            let mut bytes = [0u8; 4];
            reader.read_exact(&mut bytes).unwrap();
            assert_eq!(u32::from_le_bytes(bytes), expected_sample.to_bits());
        }
    }

    #[test]
    fn raw_batch_rejects_overlap_invalid_boundaries_or_incomplete_blocks() {
        let valid = raw_batch_descriptor();
        let samples = [0.25; 4];
        let mut malformed = Vec::new();
        let mut value = valid.clone(); value.blocks[1].block_start = 101; malformed.push(value);
        let mut value = valid.clone(); value.blocks[1].block_start = 99; malformed.push(value);
        let mut value = valid.clone(); value.blocks[2].block_frames = 0; malformed.push(value);
        let mut value = valid.clone(); value.accepted_through = 106; malformed.push(value);
        let mut value = valid.clone(); value.blocks[2].block_start = u64::MAX; malformed.push(value);
        let mut value = valid.clone(); value.source_channels = vec![1, 0]; malformed.push(value);
        let mut value = valid.clone(); value.stream_generation = 0; malformed.push(value);
        let mut value = valid.clone(); value.version = 2; malformed.push(value);
        let mut value = valid.clone(); value.blocks.clear(); malformed.push(value);
        for invalid in malformed {
            let mut file = FaultyFile::new();
            assert!(write_verified_raw_batch(&mut file, &invalid, []).is_err());
            assert!(file.cursor.get_ref().is_empty());
        }
        let cases = [
            vec![(100, &samples[..4]), (104, &samples[..2])], // missing final block
            vec![(100, &samples[..4]), (105, &samples[..2]), (105, &samples[..4])],
            vec![(100, &samples[..3]), (104, &samples[..2]), (105, &samples[..4])],
            vec![(100, &samples[..4]), (104, &samples[..2]), (105, &samples[..4]), (107, &samples[..2])],
        ];
        for blocks in cases {
            let mut file = FaultyFile::new();
            assert!(write_verified_raw_batch(&mut file, &valid, blocks).is_err());
            assert!(inspect_raw_batch_with_cancellation(&mut file, || false).is_err());
        }
        let mut too_large = valid.clone();
        too_large.blocks[0].block_frames = MAX_RAW_BATCH_BLOCK_SAMPLES;
        assert!(too_large.validate().is_err()); // two channels exceed 4 MiB
        let mut too_many = valid.clone();
        too_many.blocks.resize(MAX_RAW_BATCH_BLOCKS + 1, valid.blocks[0].clone());
        assert!(too_many.validate().is_err());
    }

    #[test]
    fn raw_batch_sync_damage_cancellation_and_cross_version_fail_closed() {
        let desc = raw_batch_descriptor();
        let a = [0.125; 4];
        let b = [0.25; 2];
        let c = [0.5; 4];
        let blocks = [(100, a.as_slice()), (104, b.as_slice()), (105, c.as_slice())];
        let mut short = FaultyFile::new();
        short.fail_after = Some(30);
        assert!(write_verified_raw_batch(&mut short, &desc, blocks).is_err());
        assert!(inspect_raw_batch_with_cancellation(&mut short, || false).is_err());
        let mut unsynced = FaultyFile::new();
        unsynced.fail_sync = true;
        assert!(write_verified_raw_batch(&mut unsynced, &desc, blocks).is_err());
        assert!(inspect_raw_batch_with_cancellation(&mut unsynced, || false).is_ok());
        let mut corrupt = FaultyFile::new();
        corrupt.corrupt_on_sync = true;
        assert!(write_verified_raw_batch(&mut corrupt, &desc, blocks).is_err());
        let mut good = FaultyFile::new();
        write_verified_raw_batch(&mut good, &desc, blocks).unwrap();
        assert!(inspect_recovery(&mut good).is_err());
        assert_eq!(inspect_raw_batch_with_cancellation(&mut good, || true).unwrap_err().kind(),
            io::ErrorKind::Interrupted);
        let mut old = FaultyFile::new();
        write_verified(&mut old, &descriptor(), &a).unwrap();
        assert!(inspect_raw_batch_with_cancellation(&mut old, || false).is_err());
        let mut changed = good.cursor.get_ref().clone();
        let payload_end = changed.len() - FOOTER_LEN as usize;
        changed[payload_end - 1] ^= 1;
        assert!(inspect_raw_batch_with_cancellation(&mut Cursor::new(changed), || false).is_err());
        let mut truncated = good.cursor.get_ref().clone();
        truncated.pop();
        assert!(inspect_raw_batch_with_cancellation(&mut Cursor::new(truncated), || false).is_err());
        // A correctly re-hashed container with structurally impossible block
        // metadata remains invalid even when its byte checksum is intact.
        let mut invalid_desc = desc.clone();
        invalid_desc.blocks[1].block_start = 101;
        let metadata = serde_json::to_vec(&invalid_desc).unwrap();
        let mut forged = FaultyFile::new();
        write_container(&mut forged, MAGIC_V3, &metadata, 10,
            [Ok(a.as_slice()), Ok(b.as_slice()), Ok(c.as_slice())]).unwrap();
        assert!(inspect_raw_batch_with_cancellation(&mut forged, || false).is_err());
    }

    #[test]
    fn synced_recovery_preserves_float_bits_metadata_and_digest() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), -0.125];
        let expected = descriptor();
        let saved = persist_recovery(
            create(&directory, "FRAG0001.JCR"),
            expected.clone(),
            &samples,
        )
        .unwrap();
        assert_eq!(saved.descriptor(), &expected);
        assert_eq!(saved.directory_identity().volume_guid().len(), 49);
        assert!(saved
            .resolved_guid_path()
            .to_string_lossy()
            .starts_with(r"\\?\Volume{"));
        let mut input = fs::File::open(directory.join("FRAG0001.JCR")).unwrap();
        let checked = inspect_recovery(&mut input).unwrap();
        assert_eq!(checked.descriptor, expected);
        assert_eq!(checked.digest, saved.digest());
        assert_eq!(checked.payload_digest, saved.payload_digest());
        assert_eq!(sample_digest(&samples), saved.payload_digest());
        let mut header = [0u8; HEADER_LEN as usize];
        input.seek(SeekFrom::Start(0)).unwrap();
        input.read_exact(&mut header).unwrap();
        let metadata_len = u32::from_le_bytes(header[8..12].try_into().unwrap());
        input
            .seek(SeekFrom::Start(HEADER_LEN + u64::from(metadata_len)))
            .unwrap();
        for expected in samples {
            let mut bytes = [0u8; 4];
            input.read_exact(&mut bytes).unwrap();
            assert_eq!(u32::from_le_bytes(bytes), expected.to_bits());
        }
    }

    #[test]
    fn consecutive_spans_produce_the_same_container_and_exact_sample_digest() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), -0.125];
        let baseline = persist_recovery(create(&directory, "SINGLE01.JCR"), descriptor(), &samples).unwrap();
        let split = persist_recovery_spans(create(&directory, "SPANS001.JCR"), descriptor(), [
            (100, &samples[..2]), (101, &samples[2..]),
        ]).unwrap();
        let fragmented = persist_recovery_fragments(create(&directory, "FRAGS001.JCR"), descriptor(), [
            &samples[..1], &samples[1..3], &samples[3..],
        ]).unwrap();
        assert_eq!(baseline.digest(), split.digest());
        assert_eq!(baseline.digest(), fragmented.digest());
        assert_eq!(baseline.payload_digest(), split.payload_digest());
        assert_eq!(sample_digest_fragments([&samples[..2], &samples[2..]]), split.payload_digest());
        assert_eq!(sample_digest(&samples), fragmented.payload_digest());
        let mut file = fs::File::open(directory.join("SPANS001.JCR")).unwrap();
        let verified = inspect_recovery(&mut file).unwrap();
        assert_eq!(verified.sample_count, 4);
        assert_eq!(verified.descriptor, descriptor());
        assert_eq!(verified.digest, split.digest());
    }

    #[test]
    fn gaps_overlaps_partial_frames_and_incomplete_spans_never_get_a_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), 0.5];
        let original = sample_digest(&samples);
        let cases = [
            vec![(100, &samples[..2]), (102, &samples[2..])],
            vec![(100, &samples[..2]), (100, &samples[2..])],
            vec![(100, &samples[..1])],
            vec![(100, &samples[..2])],
            vec![(100, &samples[..2]), (101, &samples[2..]), (102, &samples[..2])],
            vec![(100, &samples[..0])],
        ];
        for (index, spans) in cases.into_iter().enumerate() {
            let name = format!("GAP{index:05}.JCR");
            let error = persist_recovery_spans(create(&directory, &name), descriptor(), spans)
                .err().expect("invalid spans must be refused");
            assert!(error.possible_file.to_string_lossy().starts_with(r"\\?\Volume{"));
            let mut retained = fs::File::open(directory.join(&name)).unwrap();
            assert!(inspect_recovery(&mut retained).is_err());
            assert_eq!(sample_digest(&samples), original);
        }
    }

    #[test]
    fn recovery_reopen_checks_persisted_identity_and_blocks_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), 0.5];
        let saved = persist_recovery(create(&directory, "READ0001.JCR"), descriptor(), &samples).unwrap();
        let path = saved.resolved_guid_path().to_owned();
        let dir_id = saved.directory_identity().clone();
        let file_id = saved.file_identity().clone();
        let expected_digest = saved.digest();
        // The writer handle already prevents a second reader from granting
        // write sharing, so inspect only after the original receipt drops.
        assert!(AnchoredDirectory::open_existing_recovery(&path, &dir_id, &file_id).is_err());
        drop(saved);
        let other_dir = directory.join("other");
        fs::create_dir(&other_dir).unwrap();
        let wrong_dir = AnchoredDirectory::open(&other_dir).unwrap().identity().clone();
        assert!(AnchoredDirectory::open_existing_recovery(&path, &wrong_dir, &file_id).is_err());
        fs::hard_link(directory.join("READ0001.JCR"), directory.join("ALIAS001.JCR")).unwrap();
        let hardlink = path.with_file_name("ALIAS001.JCR");
        assert!(AnchoredDirectory::open_existing_recovery(&path, &dir_id, &file_id).is_err());
        assert!(AnchoredDirectory::open_existing_recovery(&hardlink, &dir_id, &file_id).is_err());
        fs::remove_file(directory.join("ALIAS001.JCR")).unwrap();
        let mut reader = AnchoredDirectory::open_existing_recovery(&path, &dir_id, &file_id).unwrap();
        assert_eq!(reader.directory_identity(), &dir_id);
        assert_eq!(reader.file_identity(), &file_id);
        assert_eq!(inspect_recovery(&mut reader).unwrap().digest, expected_digest);
        assert!(OpenOptions::new().write(true).open(directory.join("READ0001.JCR")).is_err());
        assert!(fs::rename(directory.join("READ0001.JCR"), directory.join("READSAVE.JCR")).is_err());
        let alias = path.with_file_name("read0001.JCR");
        assert!(AnchoredDirectory::open_existing_recovery(&alias, &dir_id, &file_id).is_err());
        drop(reader);
        let original = fs::read(directory.join("READ0001.JCR")).unwrap();
        fs::rename(directory.join("READ0001.JCR"), directory.join("READSAVE.JCR")).unwrap();
        fs::write(directory.join("READ0001.JCR"), original).unwrap();
        assert!(AnchoredDirectory::open_existing_recovery(&path, &dir_id, &file_id).is_err());
    }

    #[test]
    fn recovery_identity_and_digest_survive_a_process_restart() {
        const CHILD: &str = "JINGCHEN_RECOVERY_REOPEN_TEST";
        #[derive(Serialize, Deserialize)]
        struct Evidence {
            path: PathBuf,
            directory: DirectoryIdentity,
            file: AnchoredFileIdentity,
            digest: [u8; 32],
            payload_digest: [u8; 32],
        }
        if let Some(payload) = std::env::var_os(CHILD) {
            let evidence: Evidence = serde_json::from_str(&payload.to_string_lossy()).unwrap();
            let mut reader = AnchoredDirectory::open_existing_recovery(
                &evidence.path, &evidence.directory, &evidence.file,
            ).unwrap();
            let inspected = inspect_recovery(&mut reader).unwrap();
            assert_eq!(inspected.digest, evidence.digest);
            assert_eq!(inspected.payload_digest, evidence.payload_digest);
            assert_eq!(inspected.descriptor, descriptor());
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), 0.5];
        let saved = persist_recovery(create(&directory, "REOPEN01.JCR"), descriptor(), &samples).unwrap();
        let evidence = Evidence {
            path: saved.resolved_guid_path().to_owned(),
            directory: saved.directory_identity().clone(),
            file: saved.file_identity().clone(),
            digest: saved.digest(),
            payload_digest: saved.payload_digest(),
        };
        let payload = serde_json::to_string(&evidence).unwrap();
        drop(saved);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.env_clear().args(["--exact", "recovery_spool::tests::recovery_identity_and_digest_survive_a_process_restart"])
            .env(CHILD, payload);
        if let Some(root) = std::env::var_os("SystemRoot") {
            child.env("SystemRoot", root);
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("running 1 test")
            && stdout.contains("recovery_identity_and_digest_survive_a_process_restart ... ok"),
            "child did not run the recovery test successfully: {stdout}");
    }

    #[test]
    fn altered_or_incomplete_files_never_validate() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let saved =
            persist_recovery(create(&directory, "FRAG0002.JCR"), descriptor(), &[0.0; 4]).unwrap();
        drop(saved);
        let path = directory.join("FRAG0002.JCR");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let length = file.seek(SeekFrom::End(0)).unwrap();
        file.seek(SeekFrom::Start(length - FOOTER_LEN - 1)).unwrap();
        file.write_all(&[0x80]).unwrap();
        assert!(inspect_recovery(&mut file).is_err());
        file.set_len(length - 1).unwrap();
        assert!(inspect_recovery(&mut file).is_err());
    }

    #[test]
    fn invalid_description_and_nonempty_handle_leave_existing_bytes_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let file = create(&directory, "FRAG0003.JCR");
        let mut invalid = descriptor();
        invalid.source_channels = vec![1, 0];
        let error = persist_recovery(file, invalid, &[0.0; 4]).err().unwrap();
        assert!(error
            .possible_file
            .to_string_lossy()
            .starts_with(r"\\?\Volume{"));
        assert_eq!(
            fs::metadata(directory.join("FRAG0003.JCR")).unwrap().len(),
            0
        );
        let mut file = create(&directory, "FRAG0004.JCR");
        file.write_all(b"existing").unwrap();
        assert!(persist_recovery(file, descriptor(), &[0.0; 4]).is_err());
        assert_eq!(
            fs::read(directory.join("FRAG0004.JCR")).unwrap(),
            b"existing"
        );
    }

    #[test]
    fn fragments_retain_the_original_raw_block_coordinates() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut first = descriptor();
        first.frames = 1;
        let mut second = first.clone();
        second.start_frame = 101;
        let first_file = persist_recovery(
            create(&directory, "FRAG0005.JCR"),
            first.clone(),
            &[0.1, 0.2],
        )
        .unwrap();
        let second_file = persist_recovery(
            create(&directory, "FRAG0006.JCR"),
            second.clone(),
            &[0.3, 0.4],
        )
        .unwrap();
        assert_eq!(
            first_file.descriptor().raw_observation,
            second_file.descriptor().raw_observation
        );
        assert_eq!(
            first_file.descriptor().start_frame + first_file.descriptor().frames,
            second_file.descriptor().start_frame
        );
        second.start_frame = 102;
        assert!(persist_recovery(create(&directory, "FRAG0007.JCR"), second, &[0.0; 2]).is_err());
    }

    #[test]
    fn legacy_raw_is_unknown_and_v2_records_exact_commit_state() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let legacy = descriptor();
        let json = serde_json::to_value(&legacy).unwrap();
        assert!(json["raw_observation"].get("engine_commit_state").is_none());
        let old = persist_recovery(
            create(&directory, "STATE001.JCR"),
            legacy.clone(),
            &[0.0; 4],
        )
        .unwrap();
        assert_eq!(
            old.descriptor()
                .raw_observation
                .as_ref()
                .unwrap()
                .engine_commit_state,
            None
        );
        for (name, state) in [
            ("STATE002.JCR", RawCommitState::NotCommitted),
            ("STATE003.JCR", RawCommitState::Committed),
        ] {
            let mut current = legacy.clone();
            current.version = 2;
            current
                .raw_observation
                .as_mut()
                .unwrap()
                .engine_commit_state = Some(state);
            let saved =
                persist_recovery(create(&directory, name), current.clone(), &[0.0; 4]).unwrap();
            let mut file = fs::File::open(directory.join(name)).unwrap();
            let mut magic = [0u8; 8];
            file.read_exact(&mut magic).unwrap();
            assert_eq!(&magic, MAGIC_V2);
            assert_eq!(inspect_recovery(&mut file).unwrap().descriptor, current);
            assert_eq!(
                saved
                    .descriptor()
                    .raw_observation
                    .as_ref()
                    .unwrap()
                    .engine_commit_state,
                Some(state)
            );
            let mut forged = fs::read(directory.join(name)).unwrap();
            forged[..8].copy_from_slice(MAGIC_V1);
            let footer = forged.len() - FOOTER_LEN as usize;
            let checksum: [u8; 32] = Sha256::digest(&forged[..footer]).into();
            forged[footer..footer + 32].copy_from_slice(&checksum);
            assert!(inspect_recovery(&mut Cursor::new(forged)).is_err());
        }
        let mut missing = legacy.clone();
        missing.version = 2;
        assert!(missing.validate(4).is_err());
        let mut forged = legacy.clone();
        forged.raw_observation.as_mut().unwrap().engine_commit_state =
            Some(RawCommitState::Committed);
        assert!(forged.validate(4).is_err());
        let mut future = legacy;
        future.version = 3;
        assert!(future.validate(4).is_err());
    }

    #[test]
    fn frozen_manifest_and_owner_context_survive_a_live_fragment() {
        use crate::capture_manifest::LegacyMetadata;
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let path = directory.join("ORIG0001.WAV");
        let manifest = CaptureManifest::new(
            "run1".into(),
            "audio1".into(),
            path.clone(),
            48_000,
            vec![1, 3],
            2,
            LegacyMetadata {
                product_model: "model".into(),
                record_date: "2026-11-16T12:00:00+08:00".into(),
                barcode: Some("serial".into()),
                analyse_config: None,
            },
            serde_json::json!({"channels": [1, 3], "limit": 0.125}),
            serde_json::json!({"workorder": "W123"}),
            serde_json::json!({"calibration": [1.0, 2.0]}),
        )
        .unwrap();
        let owner = SavedOwner {
            capture_id: 8,
            run_id: Some("run1".into()),
            audio_data_id: Some("audio1".into()),
            planned_wav_path: Some(path),
            actual_wav_path: None,
            channels: vec![1, 3],
            bounds: None,
            requested_seconds_bits: Some(0.125_f64.to_bits()),
            warmup_frames: Some(2_400),
            target_frames: Some(2),
            durable_frames: 0,
            original_manifest: Some(manifest),
        };
        let expected = RecoveryDescriptor {
            version: 1,
            kind: RecoveryKind::Live,
            stream_generation: Some(9),
            sample_rate: 48_000,
            source_channels: vec![1, 3],
            start_frame: 0,
            frames: 2,
            raw_observation: None,
            owners: vec![owner],
        };
        let saved = persist_recovery(
            create(&directory, "FRAG0008.JCR"),
            expected.clone(),
            &[1.0, 2.0, 3.0, 4.0],
        )
        .unwrap();
        let mut file = fs::File::open(directory.join("FRAG0008.JCR")).unwrap();
        assert_eq!(inspect_recovery(&mut file).unwrap().descriptor, expected);
        assert_eq!(saved.payload_digest(), sample_digest(&[1.0, 2.0, 3.0, 4.0]));
    }

    #[test]
    fn short_write_sync_failure_or_readback_corruption_never_produce_success() {
        let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), 0.5];
        let original_digest = sample_digest(&samples);
        let mut short = FaultyFile::new();
        short.fail_after = Some(30);
        assert!(write_verified(&mut short, &descriptor(), &samples).is_err());
        assert!(inspect_recovery(&mut short).is_err());
        let mut unsynced = FaultyFile::new();
        unsynced.fail_sync = true;
        assert!(write_verified(&mut unsynced, &descriptor(), &samples).is_err());
        // A syntactically complete file still cannot produce a receipt if the
        // synchronization result was an error or unknown.
        assert!(inspect_recovery(&mut unsynced).is_ok());
        let mut corrupted = FaultyFile::new();
        corrupted.corrupt_on_sync = true;
        assert!(write_verified(&mut corrupted, &descriptor(), &samples).is_err());
        assert_eq!(sample_digest(&samples), original_digest);
    }

    #[test]
    fn streamed_short_write_or_sync_failure_never_produces_a_receipt() {
        let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), 0.5];
        let mut reference = FaultyFile::new();
        write_verified(&mut reference, &descriptor(), &samples).unwrap();
        let metadata_len = u32::from_le_bytes(reference.cursor.get_ref()[8..12].try_into().unwrap()) as usize;
        let mut short = FaultyFile::new();
        // Fail after a complete first fragment and a byte of the second.
        short.fail_after = Some(HEADER_LEN as usize + metadata_len + 9);
        let fragments = [&samples[..2], &samples[2..]];
        assert!(write_verified_chunks(&mut short, &descriptor(), fragments.into_iter().map(Ok)).is_err());
        assert!(inspect_recovery(&mut short).is_err());
        let mut unsynced = FaultyFile::new();
        unsynced.fail_sync = true;
        assert!(write_verified_chunks(&mut unsynced, &descriptor(), fragments.into_iter().map(Ok)).is_err());
        assert_eq!(sample_digest(&samples), sample_digest_fragments(fragments));
    }

    #[test]
    fn interrupted_inspection_cannot_be_mistaken_for_verified_content() {
        let samples = vec![0.5; 5_000];
        let mut description = descriptor();
        description.frames = 2_500;
        description.raw_observation.as_mut().unwrap().block_frames = 2_500;
        let mut file = FaultyFile::new();
        write_verified(&mut file, &description, &samples).unwrap();
        let checks = std::cell::Cell::new(0usize);
        let failure = inspect_recovery_with_cancellation(&mut file, || {
            let next = checks.get() + 1;
            checks.set(next);
            next >= 4
        }).unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::Interrupted);
        assert_eq!(inspect_recovery(&mut file).unwrap().descriptor, description);
    }
}
