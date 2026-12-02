//! Independently journaled, zero-warmup WAV artifact for one develop run.
//!
//! This module owns storage, not the CPAL callback or the run database. The
//! caller must retain source blocks until ownership is transferred here,
//! persist the artifact identity with the accepted run before activation,
//! and prove source continuity and trigger timing separately. A synced WAV is
//! not a business result. All methods can block and belong on a storage worker.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::{
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use crate::anchored_wav::{
    AnchoredDirectory, AnchoredFileIdentity, AnchoredJournalStamp, AnchoredReadRecovery,
    AnchoredReadWav, AnchoredRecovery, AnchoredWav, AnchoredWavStamp, AudioOpenError,
    DirectoryIdentity,
};
use crate::wav_calibration_metadata::build_capture_metadata;
use crate::wav_validation::WavEncoding;
use crate::wav_store::{
    checked_riff_size, DurablePayloadDigest, FinishMode, WavOutcome, WavReport, WavSpec, WavStore,
};

const MAGIC: &[u8; 8] = b"JCDV0001";
pub const MAX_CONTEXT_BYTES: usize = 128 * 1024;
const MAX_TRIGGER_BYTES: usize = 8 * 1024;
const MAX_RECORD_BYTES: usize = 256 * 1024;
const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const MAX_PENDING_BLOCKS: usize = 8192;
const MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;

/// All facts are frozen before a trigger. Context carries the caller's
/// immutable config/workorder/calibration snapshot, not a clock approval.
#[derive(Debug, Clone)]
pub struct DevelopAudioSpec {
    pub run_id: String,
    pub audio_id: String,
    pub save_job_id: String,
    pub source_identity: String,
    pub source_generation: u64,
    pub wav: WavSpec,
    /// Physical source indices, in the order written to the WAV.
    pub source_channels: Vec<u16>,
    /// Encoded RIFF calibration metadata from the same frozen context, or empty for legacy WAVs.
    pub calibration_trailer: Vec<u8>,
    pub context: Value,
}

/// Persist this exact object in the accepted run before calling activate.
/// File/directory identities use the existing anchored-file serde format.
/// Paths must be UTF-8 to be serialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopArtifactIdentity {
    pub run_id: String,
    pub audio_id: String,
    pub save_job_id: String,
    pub source_identity: String,
    pub source_generation: u64,
    pub logical_wav_path: PathBuf,
    pub wav_guid_path: PathBuf,
    pub journal_guid_path: PathBuf,
    pub directory_identity: DirectoryIdentity,
    pub wav_file_identity: AnchoredFileIdentity,
    pub journal_file_identity: AnchoredFileIdentity,
    pub sample_rate: u32,
    pub channels: u16,
    pub source_channels: Vec<u16>,
    pub expected_frames: u64,
    pub header_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub trailer_bytes: u64,
    pub container: String,
    pub sample_format: String,
    /// Digest of the exact bounded JSON context that was journaled at prepare.
    /// The caller must independently compare that context to run_v2.
    pub context_sha256: [u8; 32],
}

impl DevelopArtifactIdentity {
    pub fn encoding(&self) -> Result<WavEncoding, String> {
        match self.sample_format.as_str() {
            "PCM_S16LE" => Ok(WavEncoding::Pcm),
            "IEEE_FLOAT32LE" | "FLOAT32" => Ok(WavEncoding::IeeeFloat),
            _ => Err("persisted audio sample format is invalid".into()),
        }
    }

    pub fn payload_bytes(&self, frames: u64) -> Result<u64, String> {
        prefix_bytes(self.channels, frames, self.encoding()?)
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Whole, already-projected interleaved frames. A caller may submit the same
/// physical input to multiple run owners, but must do so without reordering.
#[derive(Debug, Clone)]
pub struct ProjectedChunk {
    pub source_generation: u64,
    pub first_source_frame: u64,
    pub samples: Arc<[f32]>,
}

#[derive(Debug)]
pub enum AppendFailure {
    /// No ownership or samples transferred. Retain this exact input chunk.
    NotAccepted {
        reason: String,
        chunk: ProjectedChunk,
    },
    /// The writer retains the original chunk; a write may have been partial.
    /// Never replay it to this WAV.
    Retained { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevelopAudioPhase {
    Prepared,
    Active,
    Bound,
    Sealed,
    PublishedObserved,
    Partial,
    Failed,
}

#[derive(Debug, Clone)]
pub struct DevelopAudioProgress {
    pub phase: DevelopAudioPhase,
    pub received_frames: u64,
    pub written_frames: u64,
    /// Only the WAV+JCR jointly synced checkpoint, not the last write.
    pub durable_frames: u64,
    pub pending_blocks: usize,
    pub pending_bytes: usize,
}

/// A file-level seal only. It does not prove source continuity, trigger
/// precision, full-read verification or run database publication.
#[derive(Debug, Clone)]
pub struct DevelopAudioSeal {
    pub identity: DevelopArtifactIdentity,
    pub first_source_frame: u64,
    pub end_source_frame: u64,
    pub digest: DurablePayloadDigest,
}

struct CreationCustody {
    _wav: Option<WavStore<AnchoredWav>>,
    _journal: Option<AnchoredRecovery>,
}

/// An error after creation may own the original file handles. Retain the
/// error until the stable run reservation and the named files are reconciled.
#[must_use = "retain creation failures with possible files until reconciled"]
pub struct DevelopCreateFailure {
    pub reason: String,
    pub wav_path: Option<PathBuf>,
    pub journal_path: Option<PathBuf>,
    pub possible_unverified_file: bool,
    custody: Option<CreationCustody>,
}

impl std::fmt::Debug for DevelopCreateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevelopCreateFailure")
            .field("reason", &self.reason)
            .field("wav_path", &self.wav_path)
            .field("journal_path", &self.journal_path)
            .field("possible_unverified_file", &self.possible_unverified_file)
            .field("held_handles", &self.custody.is_some())
            .finish()
    }
}
impl std::fmt::Display for DevelopCreateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}
impl std::error::Error for DevelopCreateFailure {}
impl DevelopCreateFailure {
    pub fn holds_original_handles(&self) -> bool {
        self.custody.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum JournalEntry {
    Prepared {
        identity: DevelopArtifactIdentity,
        context: Value,
    },
    Bound {
        first_source_frame: u64,
        trigger: Value,
    },
    Checkpoint {
        frames: u64,
        sha256: [u8; 32],
    },
    Sealed {
        frames: u64,
        sha256: [u8; 32],
    },
    Partial {
        reason: String,
    },
    /// An application declaration; recovery must still recheck run_v2.
    PublicationObserved {
        causal_revision: u64,
    },
}

#[derive(Default)]
struct JournalPosition {
    sequence: u64,
    previous_hash: [u8; 32],
}

trait JournalFile: Read + Write + Seek {
    fn sync_all(&mut self) -> io::Result<()>;
}
impl JournalFile for AnchoredRecovery {
    fn sync_all(&mut self) -> io::Result<()> {
        AnchoredRecovery::sync_all(self)
    }
}

struct LimitedBytes {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for LimitedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_none_or(|size| size > self.limit)
        {
            return Err(io::Error::other("journal JSON exceeds its limit"));
        }
        self.bytes
            .try_reserve(bytes.len())
            .map_err(|_| io::Error::other("journal allocation failed"))?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_bounded(value: &impl Serialize, limit: usize) -> Result<Vec<u8>, String> {
    let mut out = LimitedBytes {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut out, value).map_err(|error| error.to_string())?;
    Ok(out.bytes)
}

fn journal_append<W: JournalFile>(
    file: &mut W,
    position: &mut JournalPosition,
    entry: &JournalEntry,
) -> Result<(), String> {
    let body = encode_bounded(entry, MAX_RECORD_BYTES)?;
    let len = u32::try_from(body.len()).map_err(|_| "journal record is too large")?;
    let mut frame = Vec::new();
    frame
        .try_reserve_exact(4 + 8 + 32 + body.len() + 32)
        .map_err(|_| "journal record allocation failed")?;
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&position.sequence.to_le_bytes());
    frame.extend_from_slice(&position.previous_hash);
    frame.extend_from_slice(&body);
    let hash: [u8; 32] = Sha256::digest(&frame).into();
    frame.extend_from_slice(&hash);
    let start = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    if start
        .checked_add(frame.len() as u64)
        .is_none_or(|end| end > MAX_JOURNAL_BYTES)
    {
        return Err("journal size limit reached".into());
    }
    let next = position
        .sequence
        .checked_add(1)
        .ok_or("journal sequence overflow")?;
    file.write_all(&frame).map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    // Check the exact new record through the same locked handle.
    file.seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    let mut observed = [0u8; 8192];
    for chunk in frame.chunks(observed.len()) {
        file.read_exact(&mut observed[..chunk.len()])
            .map_err(|e| e.to_string())?;
        if &observed[..chunk.len()] != chunk {
            return Err("journal record readback mismatch".into());
        }
    }
    position.sequence = next;
    position.previous_hash = hash;
    Ok(())
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn validate_spec(spec: &DevelopAudioSpec, max_pending_bytes: usize) -> Result<(), String> {
    if !valid_identifier(&spec.run_id)
        || !valid_identifier(&spec.audio_id)
        || !valid_identifier(&spec.save_job_id)
        || spec.source_identity.is_empty()
        || spec.source_identity.len() > 4096
        || spec.source_identity.contains('\0')
        || spec.source_generation == 0
    {
        return Err("invalid run, audio, source identity or generation".into());
    }
    if spec.source_channels.is_empty()
        || spec.source_channels.len() != usize::from(spec.wav.channels)
        || spec.source_channels.len() > 508
        || spec
            .source_channels
            .iter()
            .enumerate()
            .any(|(i, channel)| spec.source_channels[..i].contains(channel))
    {
        return Err("invalid physical channel mapping".into());
    }
    if !(1..=MAX_PENDING_BYTES).contains(&max_pending_bytes) {
        return Err("invalid per-run pending sample budget".into());
    }
    if !spec.context.is_object() {
        return Err("frozen run context must be an object".into());
    }
    encode_bounded(&spec.context, MAX_CONTEXT_BYTES)?;
    Ok(())
}

/// One run's original WAV, JCR, pending PCM and directory anchors. The
/// application must keep this owner through verification and publication.
#[must_use = "retain the writer until all audio and run ownership is reconciled"]
pub struct DevelopAudioWriter {
    identity: DevelopArtifactIdentity,
    wav: WavStore<AnchoredWav>,
    journal: AnchoredRecovery,
    journal_position: JournalPosition,
    journal_failed: bool,
    phase: DevelopAudioPhase,
    first_source_frame: Option<u64>,
    accepted_frames: u64,
    durable: Option<DurablePayloadDigest>,
    pending: VecDeque<ProjectedChunk>,
    pending_bytes: usize,
    max_pending_bytes: usize,
    seal: Option<DevelopAudioSeal>,
}

impl DevelopAudioWriter {
    /// Create an empty WAV and its synced independent journal. The directory
    /// must already exist and be absolute. The leaf follows the anchored
    /// writer's uppercase 8.3 rule, e.g. A1234567.WAV; its same-stem JCR is
    /// created exclusively. No input samples are accepted here.
    pub fn create(
        directory: &Path,
        wav_leaf: &str,
        spec: DevelopAudioSpec,
        max_pending_bytes: usize,
    ) -> Result<Self, DevelopCreateFailure> {
        let fail = |reason: String| DevelopCreateFailure {
            reason,
            wav_path: None,
            journal_path: None,
            possible_unverified_file: false,
            custody: None,
        };
        validate_spec(&spec, max_pending_bytes).map_err(fail)?;
        if !directory.is_absolute() {
            return Err(fail("audio directory must be absolute".into()));
        }
        let stem = wav_leaf
            .strip_suffix(".WAV")
            .filter(|stem| {
                (1..=8).contains(&stem.len())
                    && stem
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            })
            .ok_or_else(|| fail("WAV leaf must use the uppercase 8.3 format".into()))?;
        let journal_leaf = format!("{stem}.JCR");
        let header_bytes = spec.wav.header_len().map_err(fail)?;
        let trailer_bytes = spec.calibration_trailer.len() as u64;
        let pcm_bytes = prefix_bytes(spec.wav.channels, spec.wav.expected_frames, WavEncoding::IeeeFloat).map_err(fail)?;
        checked_riff_size(header_bytes, pcm_bytes, trailer_bytes).map_err(fail)?;
        let context_sha256: [u8; 32] =
            Sha256::digest(encode_bounded(&spec.context, MAX_CONTEXT_BYTES).map_err(fail)?).into();
        let directory_anchor =
            AnchoredDirectory::open(directory).map_err(|error| fail(error.to_string()))?;
        let directory_identity = directory_anchor.identity().clone();
        let wav = directory_anchor
            .create_wav(wav_leaf, &directory_identity)
            .map_err(|error| DevelopCreateFailure {
                reason: error.to_string(),
                wav_path: error.possible_file,
                journal_path: None,
                possible_unverified_file: true,
                custody: None,
            })?;
        let logical_wav_path = wav.path().to_owned();
        let wav_guid_path = wav.resolved_guid_path().to_owned();
        let wav_file_identity = wav.file_identity().clone();
        let wav = WavStore::from_anchored_with_trailer(wav, spec.wav, spec.calibration_trailer)
            .map_err(|error| DevelopCreateFailure {
                reason: error.message,
                wav_path: error.path,
                journal_path: None,
                possible_unverified_file: true,
                custody: None,
            })?;
        let journal_directory = match AnchoredDirectory::open(directory) {
            Ok(anchor) if anchor.identity() == &directory_identity => anchor,
            Ok(_) => {
                return Err(DevelopCreateFailure {
                    reason: "journal directory identity changed".into(),
                    wav_path: Some(wav_guid_path),
                    journal_path: None,
                    possible_unverified_file: false,
                    custody: Some(CreationCustody {
                        _wav: Some(wav),
                        _journal: None,
                    }),
                })
            }
            Err(error) => {
                return Err(DevelopCreateFailure {
                    reason: error.to_string(),
                    wav_path: Some(wav_guid_path),
                    journal_path: None,
                    possible_unverified_file: false,
                    custody: Some(CreationCustody {
                        _wav: Some(wav),
                        _journal: None,
                    }),
                })
            }
        };
        let mut journal =
            match journal_directory.create_recovery(&journal_leaf, &directory_identity) {
                Ok(journal) => journal,
                Err(error) => {
                    return Err(DevelopCreateFailure {
                        reason: error.to_string(),
                        wav_path: Some(wav_guid_path),
                        journal_path: error.possible_file,
                        possible_unverified_file: true,
                        custody: Some(CreationCustody {
                            _wav: Some(wav),
                            _journal: None,
                        }),
                    })
                }
            };
        let journal_guid_path = journal.resolved_guid_path().to_owned();
        let identity = DevelopArtifactIdentity {
            run_id: spec.run_id,
            audio_id: spec.audio_id,
            save_job_id: spec.save_job_id,
            source_identity: spec.source_identity,
            source_generation: spec.source_generation,
            logical_wav_path,
            wav_guid_path: wav_guid_path.clone(),
            journal_guid_path: journal_guid_path.clone(),
            directory_identity,
            wav_file_identity,
            journal_file_identity: journal.file_identity().clone(),
            sample_rate: spec.wav.sample_rate,
            channels: spec.wav.channels,
            source_channels: spec.source_channels,
            expected_frames: spec.wav.expected_frames,
            header_bytes,
            trailer_bytes,
            container: "RIFF".into(),
            sample_format: "IEEE_FLOAT32LE".into(),
            context_sha256,
        };
        let mut journal_position = JournalPosition::default();
        let prepared = JournalEntry::Prepared {
            identity: identity.clone(),
            context: spec.context,
        };
        let initialized = journal
            .write_all(MAGIC)
            .and_then(|_| journal.flush())
            .and_then(|_| journal.sync_all())
            .and_then(|_| journal.seek(SeekFrom::Start(0)).map(|_| ()))
            .and_then(|_| {
                let mut observed = [0u8; 8];
                journal.read_exact(&mut observed)?;
                if &observed != MAGIC {
                    return Err(io::Error::other("journal magic readback mismatch"));
                }
                Ok(())
            })
            .map_err(|error| error.to_string())
            .and_then(|_| journal_append(&mut journal, &mut journal_position, &prepared));
        if let Err(reason) = initialized {
            return Err(DevelopCreateFailure {
                reason,
                wav_path: Some(wav_guid_path),
                journal_path: Some(journal_guid_path),
                possible_unverified_file: true,
                custody: Some(CreationCustody {
                    _wav: Some(wav),
                    _journal: Some(journal),
                }),
            });
        }
        Ok(Self {
            identity,
            wav,
            journal,
            journal_position,
            journal_failed: false,
            phase: DevelopAudioPhase::Prepared,
            first_source_frame: None,
            accepted_frames: 0,
            durable: None,
            pending: VecDeque::new(),
            pending_bytes: 0,
            max_pending_bytes,
            seal: None,
        })
    }

    pub fn identity(&self) -> &DevelopArtifactIdentity {
        &self.identity
    }

    /// This only checks equality with this owner. It is the trusted caller's
    /// responsibility to call it after the exact run_v2 acceptance committed;
    /// a timeout or unverified database result must never call this method.
    pub fn activate(&mut self, accepted: &DevelopArtifactIdentity) -> Result<(), String> {
        if self.phase != DevelopAudioPhase::Prepared || accepted != &self.identity {
            return Err("run acceptance does not match this prepared artifact".into());
        }
        self.phase = DevelopAudioPhase::Active;
        Ok(())
    }

    /// Bind the original trigger observation to the first physical source
    /// frame. There is no implicit 50 ms warmup. The observation is recorded
    /// without asserting it is calibrated or physically accurate.
    pub fn bind_window(&mut self, first_source_frame: u64, trigger: Value) -> Result<(), String> {
        if self.phase != DevelopAudioPhase::Active {
            return Err("artifact is not waiting for a window".into());
        }
        first_source_frame
            .checked_add(self.identity.expected_frames)
            .ok_or("source frame interval overflows")?;
        if !trigger.is_object() {
            return Err("trigger observation must be an object".into());
        }
        encode_bounded(&trigger, MAX_TRIGGER_BYTES)?;
        self.phase = DevelopAudioPhase::Failed;
        self.journal_failed = true;
        if let Err(error) = journal_append(
            &mut self.journal,
            &mut self.journal_position,
            &JournalEntry::Bound {
                first_source_frame,
                trigger,
            },
        ) {
            return Err(format!("cannot sync window binding: {error}"));
        }
        self.journal_failed = false;
        self.first_source_frame = Some(first_source_frame);
        self.phase = DevelopAudioPhase::Bound;
        Ok(())
    }

    /// Transfer one entire block and synchronously append on the storage
    /// worker. Accepted blocks remain owned here until a WAV+JCR checkpoint
    /// succeeds. Cancellation before transfer returns the original block.
    pub fn append_projected(
        &mut self,
        chunk: ProjectedChunk,
        cancelled: &impl Fn() -> bool,
    ) -> Result<DevelopAudioProgress, AppendFailure> {
        let not_accepted = |reason: &str, chunk| AppendFailure::NotAccepted {
            reason: reason.into(),
            chunk,
        };
        let cancelled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cancelled));
        if !matches!(cancelled, Ok(false)) {
            return Err(not_accepted(
                "audio append cancelled or cancellation check panicked",
                chunk,
            ));
        }
        if self.phase != DevelopAudioPhase::Bound {
            return Err(not_accepted("audio window is not accepting blocks", chunk));
        }
        let first = self
            .first_source_frame
            .expect("bound window has a first frame");
        let expected = first.checked_add(self.accepted_frames);
        let channels = usize::from(self.identity.channels);
        let bytes = chunk.samples.len().checked_mul(std::mem::size_of::<f32>());
        let valid = chunk.source_generation == self.identity.source_generation
            && Some(chunk.first_source_frame) == expected
            && !chunk.samples.is_empty()
            && chunk.samples.len() % channels == 0
            && bytes.is_some_and(|bytes| bytes <= MAX_CHUNK_BYTES)
            && self
                .accepted_frames
                .checked_add((chunk.samples.len() / channels) as u64)
                .is_some_and(|frames| frames <= self.identity.expected_frames);
        if !valid {
            self.phase = DevelopAudioPhase::Failed;
            return Err(not_accepted(
                "audio block generation, frame order or geometry is invalid",
                chunk,
            ));
        }
        let bytes = bytes.expect("validated sample byte length");
        if self.pending.len() >= MAX_PENDING_BLOCKS
            || self
                .pending_bytes
                .checked_add(bytes)
                .is_none_or(|total| total > self.max_pending_bytes)
            || self.pending.try_reserve(1).is_err()
        {
            self.phase = DevelopAudioPhase::Failed;
            return Err(not_accepted("uncheckpointed audio budget exhausted", chunk));
        }
        let frames = (chunk.samples.len() / channels) as u64;
        self.pending.push_back(chunk);
        self.pending_bytes += bytes;
        // A panic or partial write retains the block, and cannot permit retry.
        self.phase = DevelopAudioPhase::Failed;
        let samples = &self.pending.back().expect("just retained").samples;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.wav.append(samples))) {
            Ok(Ok(())) => {
                self.accepted_frames += frames;
                self.phase = DevelopAudioPhase::Bound;
                Ok(self.progress())
            }
            Ok(Err(error)) => Err(AppendFailure::Retained {
                reason: error.to_string(),
            }),
            Err(_) => Err(AppendFailure::Retained {
                reason: "WAV append panicked; outcome unknown".into(),
            }),
        }
    }

    pub fn progress(&self) -> DevelopAudioProgress {
        let report = self.wav.report();
        DevelopAudioProgress {
            phase: self.phase,
            received_frames: self.accepted_frames,
            written_frames: report.written_frames,
            durable_frames: self.durable.map_or(0, |value| value.frames),
            pending_blocks: self.pending.len(),
            pending_bytes: self.pending_bytes,
        }
    }

    pub fn durable_payload(&self) -> Option<DurablePayloadDigest> {
        self.durable
    }

    /// Read-only access to every original uncheckpointed allocation. These
    /// chunks are not safe to replay to the same file after a write failure.
    pub fn uncheckpointed_chunks(&self) -> impl Iterator<Item = &ProjectedChunk> {
        self.pending.iter()
    }

    fn record_checkpoint(&mut self, report: &WavReport) -> Result<(), String> {
        if report.error.is_some()
            || !report.header_durable
            || report.received_frames != self.accepted_frames
            || report.written_frames != self.accepted_frames
            || report.durable_frames != self.accepted_frames
        {
            return Err("WAV checkpoint does not match accepted frames".into());
        }
        let digest = self
            .wav
            .durable_payload_digest()
            .filter(|digest| digest.frames == self.accepted_frames)
            .ok_or("WAV checkpoint digest is unavailable")?;
        if self.durable != Some(digest) {
            self.journal_failed = true;
            if let Err(error) = journal_append(
                &mut self.journal,
                &mut self.journal_position,
                &JournalEntry::Checkpoint {
                    frames: digest.frames,
                    sha256: digest.sha256,
                },
            ) {
                return Err(format!("cannot sync audio checkpoint: {error}"));
            }
            self.journal_failed = false;
            self.durable = Some(digest);
        }
        self.pending.clear();
        self.pending_bytes = 0;
        Ok(())
    }

    pub fn checkpoint(&mut self) -> Result<DevelopAudioProgress, String> {
        if self.phase != DevelopAudioPhase::Bound {
            return Err("audio window cannot be checkpointed".into());
        }
        self.phase = DevelopAudioPhase::Failed;
        let report = self.wav.sync().map_err(|error| error.to_string())?;
        self.record_checkpoint(&report)?;
        self.phase = DevelopAudioPhase::Bound;
        Ok(self.progress())
    }

    /// Seal the whole file after all expected projected frames have been
    /// accepted. This synchronizes WAV and journal but performs no full scan,
    /// no source-integrity approval and no run database mutation.
    pub fn seal_complete(&mut self) -> Result<DevelopAudioSeal, String> {
        if self.phase == DevelopAudioPhase::Sealed {
            return self
                .seal
                .clone()
                .ok_or_else(|| "sealed evidence is missing".into());
        }
        if self.phase != DevelopAudioPhase::Bound
            || self.accepted_frames != self.identity.expected_frames
        {
            return Err("audio target is not fully received".into());
        }
        self.phase = DevelopAudioPhase::Failed;
        let report = self.wav.finish(FinishMode::Complete);
        if report.outcome != WavOutcome::Complete {
            return Err(report
                .error
                .unwrap_or_else(|| "WAV finalization is incomplete".into()));
        }
        self.record_checkpoint(&report)?;
        let digest = self.durable.ok_or("final checkpoint is missing")?;
        self.journal_failed = true;
        if let Err(error) = journal_append(
            &mut self.journal,
            &mut self.journal_position,
            &JournalEntry::Sealed {
                frames: digest.frames,
                sha256: digest.sha256,
            },
        ) {
            return Err(format!("cannot sync file seal: {error}"));
        }
        self.journal_failed = false;
        let first = self
            .first_source_frame
            .expect("bound window has a first frame");
        let seal = DevelopAudioSeal {
            identity: self.identity.clone(),
            first_source_frame: first,
            end_source_frame: first + self.identity.expected_frames,
            digest,
        };
        self.seal = Some(seal.clone());
        self.phase = DevelopAudioPhase::Sealed;
        Ok(seal)
    }

    /// Finish a stopped/faulted run without claiming completeness. Existing
    /// uncheckpointed chunks remain owned if either sync or journal fails.
    pub fn finish_partial(&mut self, reason: &str) -> Result<DevelopAudioProgress, String> {
        if reason.trim().is_empty() || reason.len() > 4096 {
            return Err("partial reason is empty or too long".into());
        }
        if matches!(
            self.phase,
            DevelopAudioPhase::Sealed
                | DevelopAudioPhase::PublishedObserved
                | DevelopAudioPhase::Partial
        ) {
            return Err("terminal audio cannot be finalized again".into());
        }
        self.phase = DevelopAudioPhase::Failed;
        let report = self.wav.finish(FinishMode::Partial);
        let mut error = report.error.clone().or_else(|| {
            self.journal_failed
                .then(|| "journal outcome is unconfirmed".to_owned())
        });
        if error.is_none() && self.first_source_frame.is_some() {
            if let Err(detail) = self.record_checkpoint(&report) {
                error = Some(detail);
            }
        }
        if !self.journal_failed {
            self.journal_failed = true;
            if let Err(detail) = journal_append(
                &mut self.journal,
                &mut self.journal_position,
                &JournalEntry::Partial {
                    reason: reason.to_owned(),
                },
            ) {
                error = Some(detail);
            } else {
                self.journal_failed = false;
            }
        }
        if let Some(error) = error {
            return Err(error);
        }
        self.phase = DevelopAudioPhase::Partial;
        Ok(self.progress())
    }

    /// Borrow the original pinned WAV after file-level completion. The closure
    /// must perform structural/hash validation and complete the database write
    /// while this borrow is held. No full WAV scan occurs here. The callback
    /// cannot write the file; cancellation is checked at each read/seek.
    /// This does not approve source continuity or physical trigger timing.
    pub fn with_held_completed_wav<T>(
        &mut self,
        cancelled: &impl Fn() -> bool,
        consume: impl FnOnce(&mut dyn HeldAudioReader, &DevelopAudioSeal) -> T,
    ) -> Result<T, String> {
        if self.phase != DevelopAudioPhase::Sealed {
            return Err("a completed, unpublished file seal is required".into());
        }
        let seal = self.seal.as_ref().ok_or("file seal is missing")?;
        let mut reader = CancellableReader {
            inner: self.wav.anchored_reader(),
            cancelled,
        };
        Ok(consume(&mut reader, seal))
    }

    /// Record the caller's observation after its separately verified database
    /// commit. The journal entry is not an independent DB receipt: recovery
    /// must recheck the exact run and artifact identity.
    pub fn note_publication_observed(
        &mut self,
        run_id: &str,
        audio_id: &str,
        causal_revision: u64,
    ) -> Result<(), String> {
        if self.phase != DevelopAudioPhase::Sealed
            || run_id != self.identity.run_id
            || audio_id != self.identity.audio_id
        {
            return Err("publication does not match this sealed artifact".into());
        }
        self.phase = DevelopAudioPhase::Failed;
        self.journal_failed = true;
        if let Err(error) = journal_append(
            &mut self.journal,
            &mut self.journal_position,
            &JournalEntry::PublicationObserved { causal_revision },
        ) {
            return Err(format!("cannot sync publication observation: {error}"));
        }
        self.journal_failed = false;
        self.phase = DevelopAudioPhase::PublishedObserved;
        Ok(())
    }
}

/// A read-only borrowed view; this trait deliberately exposes no file handle.
pub trait HeldAudioReader: Read + Seek {}
impl<T: Read + Seek + ?Sized> HeldAudioReader for T {}

struct CancellableReader<'a, R: ?Sized, F: ?Sized> {
    inner: &'a mut R,
    cancelled: &'a F,
}
impl<R: Read + ?Sized, F: Fn() -> bool + ?Sized> Read for CancellableReader<'_, R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if cancelled_or_panicked(self.cancelled) {
            return Err(io::Error::other("audio verification cancelled"));
        }
        self.inner.read(buffer)
    }
}
impl<R: Seek + ?Sized, F: Fn() -> bool + ?Sized> Seek for CancellableReader<'_, R, F> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if cancelled_or_panicked(self.cancelled) {
            return Err(io::Error::other("audio verification cancelled"));
        }
        self.inner.seek(position)
    }
}

/// A truncated/corrupt tail does not invalidate earlier independently synced
/// records, but it prevents interpreting later bytes as a completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryJournalTail {
    Clean,
    Truncated,
    Corrupt,
}

#[derive(Debug, Clone)]
pub struct DevelopRecoverySnapshot {
    pub identity: DevelopArtifactIdentity,
    pub context: Value,
    pub first_source_frame: Option<u64>,
    pub trigger: Option<Value>,
    pub checkpoint: Option<DurablePayloadDigest>,
    pub sealed: bool,
    pub partial_reason: Option<String>,
    /// A caller declaration, not a verified run database result.
    pub publication_observed: Option<u64>,
    pub tail: RecoveryJournalTail,
}

/// Owns readonly handles to the original WAV/JCR and their pinned ancestors.
/// Identity must come from the separately persisted accepted run, not merely
/// from the journal. Opening this object never acknowledges or changes data.
pub struct DevelopRecovery {
    snapshot: DevelopRecoverySnapshot,
    wav: AnchoredReadWav,
    _journal: AnchoredReadRecovery,
    verified_complete: Option<DurablePayloadDigest>,
}

#[derive(Debug, Clone)]
pub struct DevelopConfirmedPrefix {
    pub source_start: u64,
    pub source_end: u64,
    pub digest: DurablePayloadDigest,
    pub journal_tail: RecoveryJournalTail,
}

fn check_recovery_identity(identity: &DevelopArtifactIdentity) -> Result<(), String> {
    let wav = WavSpec {
        sample_rate: identity.sample_rate,
        channels: identity.channels,
        expected_frames: identity.expected_frames,
    };
    let header_bytes = match identity.encoding()? {
        WavEncoding::Pcm => wav.pcm16_header_len()?,
        WavEncoding::IeeeFloat => wav.header_len()?,
    };
    if !valid_identifier(&identity.run_id)
        || !valid_identifier(&identity.audio_id)
        || !valid_identifier(&identity.save_job_id)
        || identity.source_identity.is_empty()
        || identity.source_identity.len() > 4096
        || identity.source_identity.contains('\0')
        || identity.source_generation == 0
        || identity.source_channels.len() != usize::from(identity.channels)
        || identity.source_channels.is_empty()
        || identity.source_channels.len() > 508
        || identity
            .source_channels
            .iter()
            .enumerate()
            .any(|(i, channel)| identity.source_channels[..i].contains(channel))
        || header_bytes != identity.header_bytes
        || identity.container != "RIFF"
        || identity.wav_guid_path.parent() != identity.journal_guid_path.parent()
    {
        return Err("persisted audio identity is invalid".into());
    }
    // The actual WAV can be a shorter checkpoint with no trailer yet.
    checked_riff_size(identity.header_bytes, identity.payload_bytes(identity.expected_frames)?, identity.trailer_bytes)?;
    Ok(())
}

fn cancelled_or_panicked<F: Fn() -> bool + ?Sized>(cancelled: &F) -> bool {
    !matches!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(cancelled)),
        Ok(false)
    )
}

/// Read exactly one frame, distinguishing a clean record boundary from a
/// torn trailing frame. Each allocation is limited to MAX_RECORD_BYTES.
fn read_record(
    file: &mut impl Read,
    cancelled: &impl Fn() -> bool,
    position: &JournalPosition,
    consumed: &mut u64,
) -> Result<Result<Option<JournalEntry>, RecoveryJournalTail>, String> {
    let mut len_bytes = [0u8; 4];
    let mut read = 0usize;
    while read < len_bytes.len() {
        if cancelled_or_panicked(cancelled) {
            return Err("recovery cancelled".into());
        }
        match file.read(&mut len_bytes[read..]) {
            Ok(0) if read == 0 => return Ok(Ok(None)),
            Ok(0) => return Ok(Err(RecoveryJournalTail::Truncated)),
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("cannot read journal: {error}")),
        }
    }
    let body_len = u32::from_le_bytes(len_bytes) as usize;
    if body_len > MAX_RECORD_BYTES {
        return Ok(Err(RecoveryJournalTail::Corrupt));
    }
    let total = 4usize + 8 + 32 + body_len + 32;
    if consumed
        .checked_add(total as u64)
        .is_none_or(|size| size > MAX_JOURNAL_BYTES)
    {
        return Ok(Err(RecoveryJournalTail::Corrupt));
    }
    let mut frame = Vec::new();
    frame
        .try_reserve_exact(total)
        .map_err(|_| "cannot allocate journal record")?;
    frame.extend_from_slice(&len_bytes);
    frame.resize(total, 0);
    let mut offset = 4;
    while offset < total {
        if cancelled_or_panicked(cancelled) {
            return Err("recovery cancelled".into());
        }
        match file.read(&mut frame[offset..]) {
            Ok(0) => return Ok(Err(RecoveryJournalTail::Truncated)),
            Ok(count) => offset += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("cannot read journal: {error}")),
        }
    }
    let sequence = u64::from_le_bytes(frame[4..12].try_into().expect("fixed header"));
    let hash: [u8; 32] = Sha256::digest(&frame[..total - 32]).into();
    if sequence != position.sequence
        || frame[12..44] != position.previous_hash
        || frame[total - 32..] != hash
    {
        return Ok(Err(RecoveryJournalTail::Corrupt));
    }
    let entry = match serde_json::from_slice(&frame[44..total - 32]) {
        Ok(entry) => entry,
        Err(_) => return Ok(Err(RecoveryJournalTail::Corrupt)),
    };
    *consumed += total as u64;
    Ok(Ok(Some(entry)))
}

fn scan_journal(
    file: &mut (impl Read + Seek),
    expected: &DevelopArtifactIdentity,
    cancelled: &impl Fn() -> bool,
) -> Result<DevelopRecoverySnapshot, String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)
        .map_err(|error| format!("cannot read journal magic: {error}"))?;
    if &magic != MAGIC {
        return Err("unsupported recording journal".into());
    }
    let mut position = JournalPosition::default();
    let mut consumed = MAGIC.len() as u64;
    let mut snapshot: Option<DevelopRecoverySnapshot> = None;
    let mut terminal = false;
    let tail = loop {
        let before = position.sequence;
        let entry = match read_record(file, cancelled, &position, &mut consumed)? {
            Ok(Some(entry)) => entry,
            Ok(None) => break RecoveryJournalTail::Clean,
            Err(tail) => break tail,
        };
        // Recompute the next hash without serializing parsed floating values.
        // read_record left the cursor after the complete original frame.
        let end = file.stream_position().map_err(|error| error.to_string())?;
        file.seek(SeekFrom::Start(end - 32))
            .map_err(|error| error.to_string())?;
        file.read_exact(&mut position.previous_hash)
            .map_err(|error| error.to_string())?;
        position.sequence = before.checked_add(1).ok_or("journal sequence overflow")?;
        let valid = if terminal {
            false
        } else {
            match (&mut snapshot, entry) {
                (None, JournalEntry::Prepared { identity, context })
                    if identity == *expected
                        && context.is_object()
                        && encode_bounded(&context, MAX_CONTEXT_BYTES).is_ok_and(|bytes| {
                            <[u8; 32]>::from(Sha256::digest(bytes)) == identity.context_sha256
                        }) =>
                {
                    snapshot = Some(DevelopRecoverySnapshot {
                        identity,
                        context,
                        first_source_frame: None,
                        trigger: None,
                        checkpoint: None,
                        sealed: false,
                        partial_reason: None,
                        publication_observed: None,
                        tail: RecoveryJournalTail::Clean,
                    });
                    true
                }
                (
                    Some(state),
                    JournalEntry::Bound {
                        first_source_frame,
                        trigger,
                    },
                ) if state.first_source_frame.is_none()
                    && state.checkpoint.is_none()
                    && trigger.is_object()
                    && encode_bounded(&trigger, MAX_TRIGGER_BYTES).is_ok()
                    && first_source_frame
                        .checked_add(expected.expected_frames)
                        .is_some() =>
                {
                    state.first_source_frame = Some(first_source_frame);
                    state.trigger = Some(trigger);
                    true
                }
                (Some(state), JournalEntry::Checkpoint { frames, sha256 })
                    if state.first_source_frame.is_some()
                        && !state.sealed
                        && frames <= expected.expected_frames
                        && state.checkpoint.is_none_or(|old| {
                            frames > old.frames || (frames == old.frames && sha256 == old.sha256)
                        }) =>
                {
                    state.checkpoint = Some(DurablePayloadDigest { frames, sha256 });
                    true
                }
                (Some(state), JournalEntry::Sealed { frames, sha256 })
                    if !state.sealed
                        && frames == expected.expected_frames
                        && state.checkpoint == Some(DurablePayloadDigest { frames, sha256 }) =>
                {
                    state.sealed = true;
                    true
                }
                (Some(state), JournalEntry::Partial { reason })
                    if !state.sealed && !reason.trim().is_empty() && reason.len() <= 4096 =>
                {
                    state.partial_reason = Some(reason);
                    terminal = true;
                    true
                }
                (Some(state), JournalEntry::PublicationObserved { causal_revision })
                    if state.sealed =>
                {
                    state.publication_observed = Some(causal_revision);
                    terminal = true;
                    true
                }
                _ => false,
            }
        };
        if !valid {
            break RecoveryJournalTail::Corrupt;
        }
    };
    let mut snapshot = snapshot.ok_or("journal lacks a valid prepared identity")?;
    snapshot.tail = tail;
    Ok(snapshot)
}

impl DevelopRecovery {
    pub fn open(
        identity: &DevelopArtifactIdentity,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, String> {
        Self::open_typed(identity, cancelled).map_err(AudioOpenError::into_inner)
    }

    pub fn open_typed(
        identity: &DevelopArtifactIdentity,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AudioOpenError<String>> {
        if cancelled_or_panicked(cancelled) {
            return Err("recovery cancelled".to_owned().into());
        }
        check_recovery_identity(identity)?;
        let mut journal = Self::open_journal(identity)?;
        let snapshot = scan_journal(&mut journal, identity, cancelled)?;
        let wav = Self::open_wav(identity, Some(identity.wav_file_identity.file_id()))?;
        Ok(Self {
            snapshot,
            wav,
            _journal: journal,
            verified_complete: None,
        })
    }

    fn open_journal(identity: &DevelopArtifactIdentity) -> Result<AnchoredReadRecovery, String> {
        AnchoredDirectory::open_existing_recovery(
            &identity.journal_guid_path,
            &identity.directory_identity,
            &identity.journal_file_identity,
        )
        .map_err(|error| error.to_string())
    }

    fn open_wav(
        identity: &DevelopArtifactIdentity,
        expected_file_id: Option<&[u8; 16]>,
    ) -> Result<AnchoredReadWav, AudioOpenError<String>> {
        let parent = identity
            .wav_guid_path
            .parent()
            .ok_or_else(|| "WAV parent missing".to_owned())?;
        let name = identity
            .wav_guid_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "invalid WAV leaf".to_owned())?;
        let directory =
            AnchoredDirectory::open_persisted(parent).map_err(|error| error.to_string())?;
        if directory.identity() != &identity.directory_identity {
            return Err("WAV directory identity changed".to_owned().into());
        }
        let wav = match expected_file_id {
            Some(expected) => directory.open_existing_wav(name, expected),
            None => directory.open_read_wav(name, None),
        }
        .map_err(|error| error.into_audio_open_error(|error| error.to_string()))?;
        if wav.resolved_guid_path() != identity.wav_guid_path {
            return Err("WAV path identity changed".to_owned().into());
        }
        Ok(wav)
    }

    pub fn wav_stamp(&self) -> Result<(PathBuf, AnchoredWavStamp), String> {
        self.wav.wav_stamp().map_err(|error| error.to_string())
    }

    pub fn journal_stamp(&self) -> AnchoredJournalStamp {
        self._journal.stamp()
    }

    /// Cheap custody check for a frontend grid whose prior identity was lost.
    /// Do not scan the journal, hash the PCM, or validate a chart on this path.
    pub fn probe_files(identity: &DevelopArtifactIdentity) -> Result<(), AudioOpenError<String>> {
        check_recovery_identity(identity)?;
        let _journal = Self::open_journal(identity)?;
        Self::open_wav(identity, None).map(drop)
    }

    pub fn snapshot(&self) -> &DevelopRecoverySnapshot {
        &self.snapshot
    }

    /// Verify the entire RIFF WAV file and its original synced seal using
    /// this same pinned read-only handle. This is file evidence only: the
    /// caller must separately establish the exact registered audio row and
    /// recheck that database authority before publishing an analysis result.
    pub fn verify_complete_wav(
        &mut self,
        cancelled: &impl Fn() -> bool,
    ) -> Result<DurablePayloadDigest, String> {
        self.verified_complete = None;
        let identity = &self.snapshot.identity;
        let digest = self
            .snapshot
            .checkpoint
            .filter(|digest| digest.frames == identity.expected_frames)
            .ok_or("complete WAV checkpoint is missing")?;
        if !self.snapshot.sealed || self.snapshot.tail != RecoveryJournalTail::Clean {
            return Err("a clean complete RIFF WAV seal is required".into());
        }
        let encoding = identity.encoding()?;
        let expected_bytes = identity.payload_bytes(identity.expected_frames)?;
        let trailer = self.rebuild_calibration_trailer()?;
        let mut reader = CancellableReader {
            inner: &mut self.wav,
            cancelled,
        };
        verify_capture_wav_trailer(&mut reader, identity.header_bytes, expected_bytes, &trailer)?;
        if encoding == WavEncoding::IeeeFloat {
            let header = finished_riff_header(WavSpec {
                sample_rate: identity.sample_rate,
                channels: identity.channels,
                expected_frames: identity.expected_frames,
            }, encoding, identity.trailer_bytes)?;
            let position = reader.stream_position().map_err(|error| error.to_string())?;
            reader.rewind().map_err(|error| error.to_string())?;
            let mut actual = vec![0; header.len()];
            reader.read_exact(&mut actual).map_err(|error| error.to_string())?;
            reader.seek(SeekFrom::Start(position)).map_err(|error| error.to_string())?;
            if actual != header {
                return Err("complete Float32 WAV header does not match its seal".into());
            }
        }
        let (info, sha256) =
            crate::wav_validation::validate_wav_and_hash(&mut reader, identity.sample_rate)
                .map_err(|error| error.to_string())?;
        if info.container != crate::wav_validation::WavContainer::Riff
            || info.encoding != encoding
            || info.bits_per_sample != sample_bytes(encoding) as u16 * 8
            || info.channels != identity.channels
            || info.frames != identity.expected_frames
            || info.data_bytes != expected_bytes
            || sha256 != digest.sha256
        {
            return Err("complete WAV structure or PCM digest does not match its seal".into());
        }
        if cancelled_or_panicked(cancelled) {
            return Err("WAV verification cancelled".into());
        }
        self.verified_complete = Some(digest);
        Ok(digest)
    }

    /// A read-only, cancellable borrow of the very same file after successful
    /// verification. The pinned file and its ancestors remain held throughout
    /// the closure. This cannot create a run/audio or analysis receipt.
    pub fn with_verified_complete_wav<T>(
        &mut self,
        cancelled: &impl Fn() -> bool,
        consume: impl FnOnce(&mut dyn HeldAudioReader, DurablePayloadDigest) -> T,
    ) -> Result<T, String> {
        let digest = self
            .verified_complete
            .ok_or("complete WAV has not been verified")?;
        if cancelled_or_panicked(cancelled) {
            return Err("WAV reading cancelled".into());
        }
        let mut reader = CancellableReader {
            inner: &mut self.wav,
            cancelled,
        };
        Ok(consume(&mut reader, digest))
    }

    /// Independently hash only the already-confirmed encoded prefix. The WAV
    /// header may be newer or torn and is not used to invent additional frames.
    pub fn verify_confirmed_prefix(
        &mut self,
        cancelled: &impl Fn() -> bool,
    ) -> Result<DevelopConfirmedPrefix, String> {
        let prefix = self.confirmed_prefix()?;
        self.transfer_confirmed_prefix(&prefix, &mut io::sink(), cancelled)?;
        Ok(prefix)
    }

    /// Write a separate verified WAV copy into the original, explicitly
    /// selected run-audio directory's recovered subdirectory. The callback
    /// rechecks external (e.g. SQLite) authority immediately before publication.
    pub fn export_confirmed_prefix(
        &mut self,
        run_audio_dir: &Path,
        cancelled: &impl Fn() -> bool,
        before_publish: impl FnOnce() -> Result<(), String>,
    ) -> Result<DevelopRecoveredCopy, String> {
        let prefix = self.confirmed_prefix()?;
        let source_identity = self.snapshot.identity.clone();
        let spec = WavSpec {
            sample_rate: source_identity.sample_rate,
            channels: source_identity.channels,
            expected_frames: prefix.digest.frames,
        };
        let encoding = source_identity.encoding()?;
        let transcript_schema = match encoding {
            WavEncoding::Pcm => "develop-recovered-pcm16/v1",
            WavEncoding::IeeeFloat => "develop-recovered-float32/v1",
        };
        let pcm_bytes = source_identity.payload_bytes(prefix.digest.frames)?;
        let trailer = self.rebuild_calibration_trailer()?;
        let header = finished_riff_header(spec, encoding, trailer.len() as u64)?;
        let header_bytes = header.len() as u64;
        check_copy_cancellation(cancelled)?;
        let source = AnchoredDirectory::open(run_audio_dir).map_err(|error| error.to_string())?;
        if source.identity() != &source_identity.directory_identity
            || Some(source.resolved_guid_directory()) != source_identity.wav_guid_path.parent()
            || Some(source.resolved_guid_directory()) != source_identity.journal_guid_path.parent()
        {
            return Err(
                "recovery output must be beneath the original application run-audio directory"
                    .into(),
            );
        }

        let requested_output = run_audio_dir.join("recovered");
        let physical_output = source.resolved_guid_directory().join("recovered");
        match fs::create_dir(&physical_output) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
        let output =
            AnchoredDirectory::open(&requested_output).map_err(|error| error.to_string())?;
        let physical_root = output.resolved_guid_directory();
        if physical_root.parent() != Some(source.resolved_guid_directory())
            || !physical_root
                .file_name()
                .and_then(|leaf| leaf.to_str())
                .is_some_and(|leaf| leaf.eq_ignore_ascii_case("recovered"))
            || output.identity().volume_guid() != source.identity().volume_guid()
            || output.identity().volume_serial() != source.identity().volume_serial()
        {
            return Err("recovered directory is not the pinned same-volume child".into());
        }
        check_copy_cancellation(cancelled)?;
        let mut staged = tempfile::Builder::new()
            .prefix(&format!("recovered-{}-", source_identity.run_id))
            .suffix(".wav.part")
            .rand_bytes(24)
            .disable_cleanup(true)
            .make_in(physical_root, |path| {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(path)
            })
            .map_err(|error| error.to_string())?;
        let staging_path = staged.path().to_path_buf();
        let staging_leaf = staging_path
            .file_name()
            .and_then(|leaf| leaf.to_str())
            .ok_or("invalid recovery staging leaf")?;
        let name = staging_leaf
            .strip_suffix(".part")
            .ok_or("invalid recovery staging suffix")?;
        let final_path = physical_root.join(name);
        let transcript_path = physical_root.join(format!("{name}.recovery.jsonl"));
        let report = DevelopRecoveredCopy {
            path: final_path.clone(),
            transcript_path: transcript_path.clone(),
            prefix,
        };
        let copied = (|| {
            let file_identity = copy_file_identity(staged.as_file())?;
            let mut transcript = OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&transcript_path)
                .map_err(|error| error.to_string())?;
            append_copy_record(
                &mut transcript,
                serde_json::json!({
                    "schema": transcript_schema, "phase": "prepared",
                    "run_id": source_identity.run_id, "audio_id": source_identity.audio_id,
                    "source_wav": source_identity.wav_guid_path, "source_journal": source_identity.journal_guid_path,
                    "source_generation": source_identity.source_generation.to_string(),
                    "source_start": report.prefix.source_start.to_string(), "source_end_exclusive": report.prefix.source_end.to_string(),
                    "frames": report.prefix.digest.frames.to_string(), "sample_rate": spec.sample_rate, "channels": spec.channels,
                    "journal_tail": report.prefix.journal_tail, "pcm16_sha256": report.prefix.digest.sha256,
                    "staging_leaf": staging_leaf, "output_leaf": name, "copy_file_id": file_identity.1,
                    "business_completion_proved": false,
                }),
            )?;
            staged
                .write_all(&header)
                .map_err(|error| error.to_string())?;
            self.transfer_confirmed_prefix(&report.prefix, staged.as_file_mut(), cancelled)?;
            staged
                .write_all(&trailer)
                .map_err(|error| error.to_string())?;
            staged
                .as_file()
                .sync_all()
                .map_err(|error| error.to_string())?;
            let mut reader = CancellableReader {
                inner: staged.as_file_mut(),
                cancelled,
            };
            let expected_bytes =
                verify_capture_wav_trailer(&mut reader, header_bytes, pcm_bytes, &trailer)?;
            let (wav, hash) =
                crate::wav_validation::validate_wav_and_hash(&mut reader, spec.sample_rate)
                    .map_err(|error| error.to_string())?;
            if wav.encoding != encoding
                || wav.bits_per_sample != sample_bytes(encoding) as u16 * 8
                || wav.channels != spec.channels
                || wav.frames != spec.expected_frames
                || wav.data_bytes != pcm_bytes
                || hash != report.prefix.digest.sha256
            {
                return Err(
                    "read-back of recovered WAV differs from the original checkpoint".into(),
                );
            }
            before_publish()?;
            // On success the already synced data will only change names.
            // This intent record also covers a lost publication acknowledgement.
            append_copy_record(
                &mut transcript,
                serde_json::json!({
                    "phase": "verified_for_publication", "file_bytes": expected_bytes.to_string(),
                    "pcm16_sha256": report.prefix.digest.sha256,
                }),
            )?;
            check_copy_cancellation(cancelled)?;
            let published = staged
                .persist_noclobber(&final_path)
                .map_err(|failure| failure.error.to_string())?;
            let probe = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&final_path)
                .map_err(|error| error.to_string())?;
            if copy_file_identity(&probe)? != file_identity
                || copy_file_identity(&published)? != file_identity
            {
                return Err(
                    "published recovery pathname differs from the verified file identity".into(),
                );
            }
            published.sync_all().map_err(|error| error.to_string())?;
            append_copy_record(&mut transcript, serde_json::json!({ "phase":"published" }))?;
            Ok::<_, String>(())
        })();
        copied.map_err(|error| {
            format!(
                "{error} (staging: {}, output candidate: {}, transcript: {})",
                staging_path.display(),
                final_path.display(),
                transcript_path.display()
            )
        })?;
        Ok(report)
    }

    fn rebuild_calibration_trailer(&self) -> Result<Vec<u8>, String> {
        let identity = &self.snapshot.identity;
        if identity.trailer_bytes == 0 {
            return Ok(Vec::new());
        }
        // scan_journal authenticated Prepared.context against the accepted identity.
        let trailer = build_capture_metadata(
            &identity.source_channels,
            &self.snapshot.context["calibration"],
        )?
        .encode_info_list_chunk()
        .map_err(|error| error.to_string())?;
        if trailer.len() as u64 != identity.trailer_bytes {
            return Err("rebuilt calibration trailer length differs from its saved identity".into());
        }
        Ok(trailer)
    }

    fn confirmed_prefix(&self) -> Result<DevelopConfirmedPrefix, String> {
        let digest = self
            .snapshot
            .checkpoint
            .filter(|value| value.frames > 0)
            .ok_or("no positive durable checkpoint")?;
        let source_start = self
            .snapshot
            .first_source_frame
            .ok_or("window binding missing")?;
        let source_end = source_start
            .checked_add(digest.frames)
            .ok_or("source interval overflow")?;
        Ok(DevelopConfirmedPrefix {
            source_start,
            source_end,
            digest,
            journal_tail: self.snapshot.tail,
        })
    }

    fn transfer_confirmed_prefix(
        &mut self,
        prefix: &DevelopConfirmedPrefix,
        destination: &mut impl Write,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut left = self.snapshot.identity.payload_bytes(prefix.digest.frames)?;
        let mut reader = CancellableReader {
            inner: &mut self.wav,
            cancelled,
        };
        reader
            .seek(SeekFrom::Start(self.snapshot.identity.header_bytes))
            .map_err(|error| error.to_string())?;
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        while left > 0 {
            let length = left.min(buffer.len() as u64) as usize;
            let bytes = &mut buffer[..length];
            reader
                .read_exact(bytes)
                .map_err(|error| error.to_string())?;
            destination
                .write_all(bytes)
                .map_err(|error| error.to_string())?;
            hash.update(bytes);
            left -= length as u64;
        }
        let observed: [u8; 32] = hash.finalize().into();
        if observed != prefix.digest.sha256 {
            return Err("confirmed WAV prefix checksum mismatch".into());
        }
        check_copy_cancellation(cancelled)
    }
}

/// Verify the exact file length and the bytes after the PCM payload on the held WAV.
/// Pair this with structural validation and PCM digest verification.
pub fn verify_capture_wav_trailer(
    reader: &mut (impl Read + Seek),
    header_bytes: u64,
    data_bytes: u64,
    expected: &[u8],
) -> Result<u64, String> {
    let data_end = header_bytes
        .checked_add(data_bytes)
        .ok_or("WAV payload end overflow")?;
    let file_size = data_end
        .checked_add(expected.len() as u64)
        .ok_or("WAV file size overflow")?;
    let initial = reader.stream_position().map_err(|error| error.to_string())?;
    let result = (|| {
        if reader.seek(SeekFrom::End(0))? != file_size {
            return Err(io::Error::other("WAV length differs from its saved identity"));
        }
        if !expected.is_empty() {
            reader.seek(SeekFrom::Start(data_end))?;
            let mut buffer = [0; 8192];
            for chunk in expected.chunks(buffer.len()) {
                let actual = &mut buffer[..chunk.len()];
                reader.read_exact(actual)?;
                if actual != chunk {
                    return Err(io::Error::other(
                        "WAV calibration trailer differs from frozen capture evidence",
                    ));
                }
            }
        }
        Ok(file_size)
    })();
    reader
        .seek(SeekFrom::Start(initial))
        .map_err(|error| error.to_string())?;
    result.map_err(|error| error.to_string())
}

#[derive(Debug)]
pub struct DevelopRecoveredCopy {
    pub path: PathBuf,
    pub transcript_path: PathBuf,
    pub prefix: DevelopConfirmedPrefix,
}

fn sample_bytes(encoding: WavEncoding) -> u64 {
    match encoding {
        WavEncoding::Pcm => 2,
        WavEncoding::IeeeFloat => 4,
    }
}

fn prefix_bytes(channels: u16, frames: u64, encoding: WavEncoding) -> Result<u64, String> {
    frames
        .checked_mul(u64::from(channels) * sample_bytes(encoding))
        .ok_or_else(|| "WAV payload size overflow".into())
}

fn finished_riff_header(spec: WavSpec, encoding: WavEncoding, trailer_bytes: u64) -> Result<Vec<u8>, String> {
    let mut header = match encoding {
        WavEncoding::Pcm => spec.pcm16_finished_header()?,
        WavEncoding::IeeeFloat => spec.float32_finished_header()?,
    };
    let payload_bytes = prefix_bytes(spec.channels, spec.expected_frames, encoding)?;
    let riff_size = checked_riff_size(header.len() as u64, payload_bytes, trailer_bytes)?;
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Ok(header)
}

fn check_copy_cancellation(cancelled: &impl Fn() -> bool) -> Result<(), String> {
    if cancelled_or_panicked(cancelled) {
        return Err("recovery copy cancelled".into());
    }
    Ok(())
}

fn append_copy_record(file: &mut File, record: Value) -> Result<(), String> {
    serde_json::to_writer(&mut *file, &record).map_err(|error| error.to_string())?;
    file.write_all(b"\n").map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())
}

fn copy_file_identity(file: &File) -> Result<(u64, [u8; 16]), String> {
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("recovery destination must be a regular file".into());
    }
    let mut info = FILE_ID_INFO::default();
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    fn spec(run: &str) -> DevelopAudioSpec {
        DevelopAudioSpec {
            run_id: run.into(),
            audio_id: format!("{run}-audio"),
            save_job_id: format!("{run}-save"),
            source_identity: "WASAPI:input-1".into(),
            source_generation: 42,
            wav: WavSpec {
                sample_rate: 48_000,
                channels: 2,
                expected_frames: 6,
            },
            source_channels: vec![4, 0],
            calibration_trailer: Vec::new(),
            context: json!({"config":{"id":run},"workorder":{"id":"w"}}),
        }
    }

    fn chunk(first_source_frame: u64, values: &[f32]) -> ProjectedChunk {
        ProjectedChunk {
            source_generation: 42,
            first_source_frame,
            samples: Arc::from(values),
        }
    }

    fn directory() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(temp.path()).unwrap();
        (temp, path)
    }

    fn bound_writer(path: &Path, leaf: &str, run: &str, first: u64) -> DevelopAudioWriter {
        bound_writer_with_spec(path, leaf, spec(run), first)
    }

    fn bound_writer_with_spec(
        path: &Path,
        leaf: &str,
        spec: DevelopAudioSpec,
        first: u64,
    ) -> DevelopAudioWriter {
        let mut writer = DevelopAudioWriter::create(path, leaf, spec, 4096).unwrap();
        let identity = writer.identity().clone();
        writer.activate(&identity).unwrap();
        writer
            .bind_window(first, json!({"clock":"diagnostic"}))
            .unwrap();
        writer
    }

    fn calibrated_spec() -> DevelopAudioSpec {
        let mut spec = spec("run-calibrated");
        spec.context["calibration"] = json!({
            "hardware_id": 3, "calibration_revision": 4,
            "channels": [[0, false, 0, null], [4, true, 1, 94.0]],
            "channel_standard_spls": [[4, 94.0]],
        });
        let metadata =
            build_capture_metadata(&spec.source_channels, &spec.context["calibration"]).unwrap();
        spec.calibration_trailer = metadata.encode_info_list_chunk().unwrap();
        spec
    }

    fn assert_calibrated_wav(bytes: &[u8], frames: u64, expected_trailer: &[u8]) -> [u8; 32] {
        use crate::{
            playback_wav::WavStream, wav_calibration_metadata::read_from_reader,
            wav_validation::validate_wav_and_hash,
        };
        let end = 58 + frames as usize * 8;
        assert_eq!(&bytes[end..], expected_trailer);
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize + 8,
            bytes.len()
        );
        let channels = read_from_reader(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap()
            .recorded_channels;
        assert_eq!(channels.len(), 2);
        let (first, second) = (&channels[0], &channels[1]);
        assert_eq!(
            (first.wav_channel_index, first.physical_input_channel),
            (0, Some(4))
        );
        assert!(first.calibrated);
        assert_eq!(first.v2pa_factor, Some(20e-6 * 10.0_f64.powf(94.0 / 20.0)));
        assert_eq!(first.standard_spl, Some(94.0));
        assert_eq!(
            (second.wav_channel_index, second.physical_input_channel),
            (1, Some(0))
        );
        assert!(!second.calibrated);
        assert_eq!((second.v2pa_factor, second.standard_spl), (None, None));
        let (info, digest) = validate_wav_and_hash(&mut Cursor::new(bytes), 48_000).unwrap();
        assert_eq!(info.frames, frames);
        assert_eq!(
            WavStream::open(Cursor::new(bytes)).unwrap().info().frames,
            frames
        );
        assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(&bytes[58..end])));
        digest
    }

    #[test]
    fn interrupted_float_capture_recovers_only_the_bit_exact_checkpoint() {
        let (_temp, directory) = directory();
        let mut writer = bound_writer(&directory, "FLOAT001.WAV", "run-float", 99);
        let samples = [0.0001_f32, -0.0, 3.5, -2.5];
        writer.append_projected(chunk(99, &samples), &|| false).unwrap();
        writer.checkpoint().unwrap();
        writer.append_projected(chunk(101, &[0.5, -0.5]), &|| false).unwrap();
        let identity = writer.identity().clone();
        assert_eq!((identity.sample_format.as_str(), identity.header_bytes), ("IEEE_FLOAT32LE", 58));
        drop(writer);
        // A torn RIFF header is irrelevant to the authenticated checkpoint.
        OpenOptions::new().write(true).open(&identity.logical_wav_path).unwrap().write_all(b"torn").unwrap();
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        let report = recovery.export_confirmed_prefix(&directory, &|| false, || Ok(())).unwrap();
        let bytes = fs::read(report.path).unwrap();
        let payload: Vec<_> = samples.into_iter().flat_map(f32::to_le_bytes).collect();
        assert_eq!(&bytes[38..42], b"fact");
        assert_eq!(&bytes[46..50], &2u32.to_le_bytes());
        assert_eq!(&bytes[58..], payload);
        assert_eq!(report.prefix.digest.sha256, <[u8; 32]>::from(Sha256::digest(payload)));
    }

    #[test]
    fn restart_rebuilds_calibration_for_a_checkpoint_with_no_trailer_on_disk() {
        let (_temp, directory) = directory();
        let spec = calibrated_spec();
        let expected_trailer = spec.calibration_trailer.clone();
        let mut writer = bound_writer_with_spec(&directory, "CAL00001.WAV", spec, 99);
        let identity = writer.identity().clone();
        writer
            .append_projected(chunk(99, &[0.5, -0.5, 1.0, -1.0]), &|| false)
            .unwrap();
        writer.checkpoint().unwrap();
        drop(writer);

        let original = fs::read(&identity.logical_wav_path).unwrap();
        assert_eq!(original.len(), 74);
        let identity = serde_json::from_slice(&serde_json::to_vec(&identity).unwrap()).unwrap();
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert!(!recovery.snapshot().sealed);
        let report = recovery
            .export_confirmed_prefix(&directory, &|| false, || Ok(()))
            .unwrap();
        assert_ne!(report.path, identity.logical_wav_path);
        assert_eq!(fs::read(&identity.logical_wav_path).unwrap(), original);
        let copied = fs::read(&report.path).unwrap();
        assert_eq!(&copied[58..74], &original[58..]);
        assert_eq!(report.prefix.digest.frames, 2);
        assert_eq!(
            assert_calibrated_wav(&copied, 2, &expected_trailer),
            report.prefix.digest.sha256
        );
    }

    #[test]
    fn sealed_calibration_is_verified_byte_for_byte_after_restart() {
        let (_temp, directory) = directory();
        let spec = calibrated_spec();
        let expected_trailer = spec.calibration_trailer.clone();
        let mut writer = bound_writer_with_spec(&directory, "CAL00002.WAV", spec, 0);
        let identity = writer.identity().clone();
        writer
            .append_projected(chunk(0, &[0.5, -0.5].repeat(6)), &|| false)
            .unwrap();
        let seal = writer.seal_complete().unwrap();
        assert_eq!(seal.identity.trailer_bytes, expected_trailer.len() as u64);
        drop(writer);

        let bytes = fs::read(&identity.logical_wav_path).unwrap();
        assert_eq!(
            assert_calibrated_wav(&bytes, 6, &expected_trailer),
            seal.digest.sha256
        );
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert_eq!(
            recovery.verify_complete_wav(&|| false).unwrap(),
            seal.digest
        );
        drop(recovery);

        let field = b"\"standard_spl\":94.0";
        let offset = bytes
            .windows(field.len())
            .position(|window| window == field)
            .unwrap();
        let mut file = OpenOptions::new()
            .write(true)
            .open(&identity.logical_wav_path)
            .unwrap();
        file.seek(SeekFrom::Start((offset + field.len() - 4) as u64))
            .unwrap();
        file.write_all(b"84.0").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert_eq!(
            recovery.verify_confirmed_prefix(&|| false).unwrap().digest,
            seal.digest
        );
        assert!(recovery
            .verify_complete_wav(&|| false)
            .unwrap_err()
            .contains("trailer"));
    }

    #[test]
    fn writer_and_recovery_check_projected_riff_size_and_alignment() {
        let (_temp, directory) = directory();
        for (frames, trailer) in [
            (1, vec![0; 1]),
            ((u64::from(u32::MAX) - 36) / 4, vec![0; 12]),
        ] {
            let mut spec = spec("run-invalid");
            spec.wav.expected_frames = frames;
            spec.calibration_trailer = trailer;
            assert!(DevelopAudioWriter::create(&directory, "CAL00003.WAV", spec, 4096).is_err());
            assert!(!directory.join("CAL00003.WAV").exists());
        }
        let writer = bound_writer(&directory, "CAL00004.WAV", "run-geometry", 0);
        for size in [1, u64::from(u32::MAX) + 1, u64::MAX - 1] {
            let mut identity = writer.identity().clone();
            identity.trailer_bytes = size;
            assert!(check_recovery_identity(&identity).is_err());
        }
    }

    #[test]
    fn recovery_copy_preserves_interleaving_and_only_publishes_verified_frames() {
        let (_temp, directory) = directory();
        let mut writer = bound_writer(&directory, "RUN00001.WAV", "run-copy", 99);
        writer
            .append_projected(chunk(99, &[-1.0, 1.0, 0.5, -0.5]), &|| false)
            .unwrap();
        writer.checkpoint().unwrap();
        let legacy_identity = serde_json::to_string(writer.identity()).unwrap();
        assert!(!legacy_identity.contains("\"trailer_bytes\""));
        let identity: DevelopArtifactIdentity = serde_json::from_str(&legacy_identity).unwrap();
        assert_eq!(identity.trailer_bytes, 0);
        assert_eq!(serde_json::to_string(&identity).unwrap(), legacy_identity);
        drop(writer);

        // Reject an output root carrying a different physical identity.
        let (_other, elsewhere) = crate::develop_capture_audio::tests::directory();
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert!(recovery
            .export_confirmed_prefix(&elsewhere, &|| false, || Ok(()))
            .is_err());
        assert!(!elsewhere.join("recovered").exists());
        let report = recovery
            .export_confirmed_prefix(&directory, &|| false, || Ok(()))
            .unwrap();
        assert_eq!(
            (report.prefix.source_start, report.prefix.source_end),
            (99, 101)
        );
        let bytes = fs::read(&report.path).unwrap();
        let expected: Vec<_> = [-1.0_f32, 1.0, 0.5, -0.5].into_iter().flat_map(f32::to_le_bytes).collect();
        assert_eq!(&bytes[58..], expected);
        let transcript = fs::read_to_string(&report.transcript_path).unwrap();
        let records: Vec<Value> = transcript
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records[0]["phase"], "prepared");
        assert_eq!(records[1]["phase"], "verified_for_publication");
        assert_eq!(records[2]["phase"], "published");
        assert_eq!(records[0]["channels"], 2);
        assert_eq!(
            report.path.parent().unwrap().file_name().unwrap(),
            "recovered"
        );
    }

    #[test]
    fn cancelled_prefix_copy_retains_staging_evidence_and_no_final_wav() {
        let (_temp, directory) = directory();
        let mut writer = bound_writer(&directory, "RUN00001.WAV", "run-cancel-copy", 0);
        writer
            .append_projected(chunk(0, &[0.5, -0.5]), &|| false)
            .unwrap();
        writer.checkpoint().unwrap();
        let identity = writer.identity().clone();
        drop(writer);
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        let cancelled = std::cell::Cell::new(false);
        let error = recovery
            .export_confirmed_prefix(&directory, &|| cancelled.get(), || {
                cancelled.set(true);
                Ok(())
            })
            .unwrap_err();
        assert!(error.contains("cancelled"));
        let files: Vec<String> = fs::read_dir(directory.join("recovered"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(files.iter().any(|name| name.ends_with(".wav.part")));
        assert!(files
            .iter()
            .any(|name| name.ends_with(".wav.recovery.jsonl")));
        assert!(!files.iter().any(|name| name.ends_with(".wav")));
    }

    #[test]
    fn complete_float_capture_keeps_zero_warmup_and_uses_one_held_read() {
        let (_temp, path) = directory();
        let mut writer = bound_writer(&path, "RUN00001.WAV", "run-one", 0);
        let first = chunk(0, &[-1.0, 1.0, 0.5, -0.5]);
        writer.append_projected(first, &|| false).unwrap();
        assert_eq!(writer.progress().received_frames, 2);
        assert_eq!(writer.progress().durable_frames, 0);
        let checkpoint = writer.checkpoint().unwrap();
        assert_eq!(checkpoint.durable_frames, 2);
        assert_eq!(checkpoint.pending_blocks, 0);
        writer
            .append_projected(
                chunk(2, &[0.0, 0.25, -0.25, 0.0, 0.1, -0.1, 1.0, -1.0]),
                &|| false,
            )
            .unwrap();
        let seal = writer.seal_complete().unwrap();
        assert_eq!((seal.first_source_frame, seal.end_source_frame), (0, 6));
        assert_eq!(seal.digest.frames, 6);
        writer
            .with_held_completed_wav(&|| false, |reader, captured| {
                let mut reader = reader;
                let (info, digest) =
                    crate::wav_validation::validate_wav_and_hash(&mut reader, 48_000).unwrap();
                assert_eq!(info.encoding, WavEncoding::IeeeFloat);
                assert_eq!((info.frames, info.channels, info.bits_per_sample), (6, 2, 32));
                assert_eq!(digest, captured.digest.sha256);
                reader
                    .seek(SeekFrom::Start(captured.identity.header_bytes))
                    .unwrap();
                let mut first_frame = [0u8; 8];
                reader.read_exact(&mut first_frame).unwrap();
                assert_eq!(&first_frame[..4], &(-1.0_f32).to_le_bytes());
                assert_eq!(&first_frame[4..], &1.0_f32.to_le_bytes());
            })
            .unwrap();
        // Audio publication does not advance the develop run revision.
        writer
            .note_publication_observed("run-one", "run-one-audio", 0)
            .unwrap();
        let identity = writer.identity().clone();
        drop(writer);
        let mut recovered = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert!(recovered.snapshot().sealed);
        assert_eq!(recovered.snapshot().publication_observed, Some(0));
        assert_eq!(
            recovered.verify_confirmed_prefix(&|| false).unwrap().digest,
            seal.digest
        );
    }

    #[test]
    fn failed_block_preserves_original_and_restart_reads_only_prior_checkpoint() {
        let (_temp, path) = directory();
        let mut writer = bound_writer(&path, "RUN00002.WAV", "run-two", 31);
        writer
            .append_projected(chunk(31, &[0.0, 0.5, -0.5, 1.0]), &|| false)
            .unwrap();
        assert_eq!(writer.checkpoint().unwrap().durable_frames, 2);
        let bad = chunk(33, &[f32::NAN, 0.0]);
        let original = Arc::clone(&bad.samples);
        assert!(matches!(
            writer.append_projected(bad, &|| false),
            Err(AppendFailure::Retained { .. })
        ));
        assert!(Arc::ptr_eq(
            &writer.uncheckpointed_chunks().next().unwrap().samples,
            &original
        ));
        assert!(writer.finish_partial("device failed").is_err());
        assert_eq!(writer.progress().durable_frames, 2);
        let identity = writer.identity().clone();
        drop(writer);
        let mut recovered = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert_eq!(
            recovered.snapshot().partial_reason.as_deref(),
            Some("device failed")
        );
        assert!(!recovered.snapshot().sealed);
        let prefix = recovered.verify_confirmed_prefix(&|| false).unwrap();
        assert_eq!(
            (prefix.source_start, prefix.source_end, prefix.digest.frames),
            (31, 33, 2)
        );
    }

    #[test]
    fn cancellation_and_budget_failure_return_the_untransferred_block() {
        let (_temp, path) = directory();
        let mut writer =
            DevelopAudioWriter::create(&path, "RUN00003.WAV", spec("run-three"), 16).unwrap();
        writer.activate(&writer.identity().clone()).unwrap();
        writer
            .bind_window(10, json!({"clock":"unverified"}))
            .unwrap();
        let input = chunk(10, &[0.0, 0.0, 0.1, 0.2]);
        let original = Arc::clone(&input.samples);
        match writer.append_projected(input, &|| true) {
            Err(AppendFailure::NotAccepted { chunk, .. }) => {
                assert!(Arc::ptr_eq(&original, &chunk.samples));
                writer.append_projected(chunk, &|| false).unwrap();
            }
            _ => panic!("cancel must return the original block"),
        }
        let input = chunk(12, &[0.0, 0.0]);
        let original = Arc::clone(&input.samples);
        match writer.append_projected(input, &|| false) {
            Err(AppendFailure::NotAccepted { chunk, .. }) => {
                assert!(Arc::ptr_eq(&original, &chunk.samples))
            }
            _ => panic!("budget must return the original block"),
        }
        assert_eq!(writer.uncheckpointed_chunks().count(), 1);
        assert_eq!(writer.progress().phase, DevelopAudioPhase::Failed);
    }

    #[test]
    fn retained_checkpoint_survives_a_torn_later_journal_record() {
        let (_temp, path) = directory();
        let mut writer = bound_writer(&path, "RUN00004.WAV", "run-four", 50);
        writer
            .append_projected(chunk(50, &[0.2, -0.2, 0.3, -0.3]), &|| false)
            .unwrap();
        writer.checkpoint().unwrap();
        writer
            .append_projected(chunk(52, &[0.4, -0.4]), &|| false)
            .unwrap();
        let identity = writer.identity().clone();
        drop(writer);
        // Simulate a process crash while starting the next record.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path.join("RUN00004.JCR"))
            .unwrap();
        file.write_all(&[0x30, 0x00]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut recovered = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert_eq!(recovered.snapshot().tail, RecoveryJournalTail::Truncated);
        let prefix = recovered.verify_confirmed_prefix(&|| false).unwrap();
        assert_eq!((prefix.source_start, prefix.source_end), (50, 52));
        assert_eq!(prefix.digest.frames, 2);
        assert!(!recovered.snapshot().sealed);
    }

    #[test]
    fn each_run_has_an_independent_file_and_overlap_preserves_pcm_order() {
        let (_temp, path) = directory();
        let mut first = bound_writer(&path, "RUN00005.WAV", "run-five", 20);
        let mut second = bound_writer(&path, "RUN00006.WAV", "run-six", 22);
        assert_ne!(
            first.identity().wav_file_identity,
            second.identity().wav_file_identity
        );
        first
            .append_projected(
                chunk(
                    20,
                    &[
                        -0.8, 0.8, -0.6, 0.6, -0.4, 0.4, -0.2, 0.2, 0.0, 0.0, 0.2, -0.2,
                    ],
                ),
                &|| false,
            )
            .unwrap();
        second
            .append_projected(
                chunk(
                    22,
                    &[
                        -0.4, 0.4, -0.2, 0.2, 0.0, 0.0, 0.2, -0.2, 0.4, -0.4, 0.6, -0.6,
                    ],
                ),
                &|| false,
            )
            .unwrap();
        first.seal_complete().unwrap();
        second.seal_complete().unwrap();
        let mut first_overlap = [0u8; 4 * 2 * 4];
        let mut second_overlap = [0u8; 4 * 2 * 4];
        first
            .with_held_completed_wav(&|| false, |reader, seal| {
                reader
                    .seek(SeekFrom::Start(seal.identity.header_bytes + 2 * 2 * 4))
                    .unwrap();
                reader.read_exact(&mut first_overlap).unwrap();
            })
            .unwrap();
        second
            .with_held_completed_wav(&|| false, |reader, seal| {
                reader
                    .seek(SeekFrom::Start(seal.identity.header_bytes))
                    .unwrap();
                reader.read_exact(&mut second_overlap).unwrap();
            })
            .unwrap();
        assert_eq!(first_overlap, second_overlap);
    }

    #[test]
    fn reopened_complete_reader_requires_a_full_hash_before_borrowing() {
        let (_temp, path) = directory();
        let mut writer = bound_writer(&path, "RUN00008.WAV", "run-eight", 0);
        writer
            .append_projected(
                chunk(
                    0,
                    &[
                        0.5, -0.5, 0.0, 0.0, 0.1, -0.1, 0.2, -0.2, 0.3, -0.3, 1.0, -1.0,
                    ],
                ),
                &|| false,
            )
            .unwrap();
        let seal = writer.seal_complete().unwrap();
        let identity = writer.identity().clone();
        drop(writer);
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert!(recovery
            .with_verified_complete_wav(&|| false, |_, _| ())
            .is_err());
        assert!(recovery.verify_complete_wav(&|| true).is_err());
        assert!(recovery
            .with_verified_complete_wav(&|| false, |_, _| ())
            .is_err());
        assert_eq!(
            recovery.verify_complete_wav(&|| false).unwrap(),
            seal.digest
        );
        assert!(std::fs::OpenOptions::new()
            .write(true)
            .open(&identity.logical_wav_path)
            .is_err());
        recovery
            .with_verified_complete_wav(&|| false, |reader, digest| {
                assert_eq!(digest, seal.digest);
                reader.seek(SeekFrom::Start(identity.header_bytes)).unwrap();
                let mut samples = [0u8; 8];
                reader.read_exact(&mut samples).unwrap();
                assert_eq!(&samples[..4], &0.5_f32.to_le_bytes());
                assert_eq!(&samples[4..], &(-0.5_f32).to_le_bytes());
            })
            .unwrap();
    }

    #[test]
    fn seal_rejects_a_missing_float_fact_chunk_without_discarding_the_prefix() {
        let (_temp, path) = directory();
        let mut writer = bound_writer(&path, "FACTTEST.WAV", "run-fact", 0);
        writer.append_projected(chunk(0, &[3.5, -0.0001].repeat(6)), &|| false).unwrap();
        let seal = writer.seal_complete().unwrap();
        let identity = writer.identity().clone();
        drop(writer);
        let mut file = OpenOptions::new().write(true).open(&identity.logical_wav_path).unwrap();
        file.seek(SeekFrom::Start(38)).unwrap();
        file.write_all(b"JUNK").unwrap();
        drop(file);
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert_eq!(recovery.verify_confirmed_prefix(&|| false).unwrap().digest, seal.digest);
        assert!(recovery.verify_complete_wav(&|| false).unwrap_err().contains("header"));
    }

    #[test]
    fn recovery_rejects_a_changed_confirmed_payload_and_wrong_identity() {
        let (_temp, path) = directory();
        let mut writer = bound_writer(&path, "RUN00007.WAV", "run-seven", 7);
        writer
            .append_projected(chunk(7, &[0.2, -0.2, 0.3, -0.3]), &|| false)
            .unwrap();
        writer.checkpoint().unwrap();
        let identity = writer.identity().clone();
        drop(writer);
        let mut other = identity.clone();
        other.run_id = "different-run".into();
        assert!(DevelopRecovery::open(&other, &|| false).is_err());
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(path.join("RUN00007.WAV"))
            .unwrap();
        file.seek(SeekFrom::Start(identity.header_bytes)).unwrap();
        file.write_all(&[0x77]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut recovery = DevelopRecovery::open(&identity, &|| false).unwrap();
        assert!(recovery.verify_confirmed_prefix(&|| false).is_err());
    }

    struct TestJournal {
        file: Cursor<Vec<u8>>,
        fail_sync: bool,
    }
    impl Read for TestJournal {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.file.read(b)
        }
    }
    impl Write for TestJournal {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.file.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Seek for TestJournal {
        fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
            self.file.seek(p)
        }
    }
    impl JournalFile for TestJournal {
        fn sync_all(&mut self) -> io::Result<()> {
            if self.fail_sync {
                Err(io::Error::other("injected sync failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn journal_sync_failure_cannot_advance_checkpoint_position() {
        let mut file = TestJournal {
            file: Cursor::new(Vec::new()),
            fail_sync: true,
        };
        let mut position = JournalPosition::default();
        let entry = JournalEntry::Checkpoint {
            frames: 2,
            sha256: [7; 32],
        };
        assert!(journal_append(&mut file, &mut position, &entry).is_err());
        assert_eq!(position.sequence, 0);
        assert_eq!(position.previous_hash, [0; 32]);
        assert!(!file.file.into_inner().is_empty());
    }
}
