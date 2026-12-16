//! Shared capture windows and asynchronous, bounded WAV persistence.
//!
//! This is a library workflow, not a production RPC. The caller must keep its
//! input stream and this engine on a dedicated capture thread and persist the
//! returned recording metadata before declaring the whole test successful.

mod live_monitor;
mod live_preview;

pub use live_monitor::{
    live_monitor_channel, live_monitor_channel_with_options, LiveMonitorControl,
    LiveMonitorReceiver, LiveMonitorSender, LiveMonitorSnapshot,
};
pub use live_preview::{
    live_preview_channel, LivePreviewChunk, LivePreviewReceiver, LivePreviewSender,
    LIVE_PREVIEW_PACKET_FRAMES,
};

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::{frames_for_duration, AudioBlock, CaptureBounds, CaptureCoordinator, CaptureId, CaptureSnapshot, CaptureStart};
use crate::capture_manifest::{CaptureManifest, ManifestPhase, MANIFEST_VERSION, CANDIDATE_MANIFEST_VERSION};
use crate::candidate_coverage::CandidateCoverage;
use crate::candidate_manifest::StoredCandidateCoverage;
use crate::journaled_wav::{JournaledError, JournaledReport, JournaledWav};
use crate::pretrigger_ring::{PinId, PretriggerRing, TransferAcknowledgement};
#[cfg(windows)]
use crate::pretrigger_ring::{RetentionGuardId, RetentionRequest, RetentionReservationId,
    RetentionReservationState, RetentionResolution, RetentionResolveError, RingRecoverySnapshot};
use crate::wav_store::{FinishMode, WavError, WavFile, WavOutcome, WavReport, WavSpec, WavStore};

const MAX_RECOVERY_SAMPLES_PER_SESSION: usize = 16 * 1024 * 1024;
const MAX_RECOVERY_BLOCKS_PER_SESSION: usize = 8192;
const MAX_RECOVERY_MANIFEST_BYTES: usize = 128 * 1024;
#[cfg(windows)]
const MAX_RAW_BATCH_METADATA_BYTES: usize = 8 * 1024 * 1024;
#[cfg(windows)]
const MAX_RAW_BATCH_OWNERS: usize = 128;
#[cfg(windows)]
const MAX_RAW_BATCH_BLOCKS: usize = 8192;
// Conservative headroom for a v2 coverage declaration plus changes in frame
// count and container fields. Checked during preparation, before the event.
const MAX_PREPARED_ENVELOPE_OVERHEAD_BYTES: usize = 2048;
const MAX_JOURNAL_IDENTITIES: usize = 256;
/// Undurable history and live sample layouts across every engine share this
/// hard cap. Ring/CPAL queues, allocator rounding and metadata are separate.
const MAX_PROCESS_HISTORY_BYTES: usize = 64 * 1024 * 1024;
static PROCESS_HISTORY_BYTES: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
thread_local! { static SNAPSHOT_SERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
fn note_snapshot_serialization() { SNAPSHOT_SERIALIZATIONS.with(|count| count.set(count.get() + 1)); }

struct HistoryBudget { limit: usize, used: AtomicUsize }
struct HistoryLease { budget: Arc<HistoryBudget>, bytes: usize }

fn reserve_counter(counter: &AtomicUsize, limit: usize, bytes: usize) -> bool {
    counter.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
        used.checked_add(bytes).filter(|next| *next <= limit)
    }).is_ok()
}

impl HistoryBudget {
    fn reserve(self: &Arc<Self>, bytes: usize) -> Result<HistoryLease, String> {
        if !reserve_counter(&PROCESS_HISTORY_BYTES, MAX_PROCESS_HISTORY_BYTES, bytes) {
            return Err("process history batch budget exhausted".into());
        }
        if !reserve_counter(&self.used, self.limit, bytes) {
            PROCESS_HISTORY_BYTES.fetch_sub(bytes, Ordering::AcqRel);
            return Err("engine history batch budget exhausted".into());
        }
        Ok(HistoryLease { budget: Arc::clone(self), bytes })
    }
}

impl Drop for HistoryLease {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
        PROCESS_HISTORY_BYTES.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// The requested allocation layout matches the bytes charged to the budget.
/// Allocator metadata and underlying allocation rounding are not included;
/// this is not an exact cap on the process's physical memory consumption.
fn allocate_history_samples(count: usize) -> Result<Box<[f32]>, String> {
    if count == 0 { return Ok(Box::new([])); }
    let layout = std::alloc::Layout::array::<f32>(count).map_err(|_| "history sample layout overflow")?;
    // SAFETY: nonzero valid f32 layout; a null result is handled; zeroed f32
    // bytes are valid; Box owns exactly this slice and deallocates this layout.
    let pointer = unsafe { std::alloc::alloc_zeroed(layout).cast::<f32>() };
    if pointer.is_null() { return Err("cannot allocate history batch".into()); }
    let slice = std::ptr::slice_from_raw_parts_mut(pointer, count);
    Ok(unsafe { Box::from_raw(slice) })
}

struct HistoryPayload { samples: Box<[f32]>, _lease: HistoryLease }

#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryMetadata {
    pub sample_rate: u32,
    /// None means the legacy call path did not supply a stream generation;
    /// such metadata is incomplete and must not be presented as verified.
    pub stream_generation: Option<u64>,
    pub run_id: Option<String>,
    pub audio_data_id: Option<String>,
    pub planned_wav_path: Option<PathBuf>,
    pub actual_wav_path: Option<PathBuf>,
    pub channels: Vec<usize>,
    pub bounds: Option<CaptureBounds>,
    pub requested_monotonic_seconds: Option<f64>,
    pub warmup_frames: Option<u64>,
    pub target_frames: Option<u64>,
    pub durable_frames: u64,
    /// The original immutable request, including configuration, work order
    /// and calibration snapshots, even if writer creation failed.
    pub manifest_snapshot: Option<CaptureManifest>,
}

#[derive(Clone)]
struct RecoveryIdentity { run_id: String, audio_data_id: String, planned_wav_path: PathBuf, manifest: CaptureManifest }

#[cfg(windows)]
#[derive(Debug)]
struct JournalLeaf(Vec<u16>);
#[cfg(not(windows))]
#[derive(Debug)]
struct JournalLeaf(std::ffi::OsString);

#[derive(Debug)]
struct JournalIdentity { run_id: String, audio_data_id: String, wav_path: PathBuf, leaf: JournalLeaf, pending: bool }

/// Internal one-use admission token. An accepted or unknown identity remains
/// remembered for the engine lifetime even after its session retires.
#[derive(Debug)]
struct JournalPermit { index: usize }

/// Fixture-only simulation of an exhausted writer admission followed by an
/// allocator refusal. The production failure branch still owns the outcome.
#[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
struct MixedAdmissionFixture {
    after_sample: u64,
    waiting_since: Option<Instant>,
    inject_next_data_reservation_failure: bool,
    fired: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JournalReservationError { Conflict, Capacity, Invalid }

#[cfg(windows)]
fn journal_leaf(path: &Path) -> Result<JournalLeaf, JournalReservationError> {
    use std::os::windows::ffi::OsStrExt;
    let leaf = path.file_name().ok_or(JournalReservationError::Invalid)?;
    let len = leaf.encode_wide().count();
    if len == 0 || len > 255 { return Err(JournalReservationError::Invalid); }
    let mut units = Vec::new();
    units.try_reserve_exact(len).map_err(|_| JournalReservationError::Capacity)?;
    units.extend(leaf.encode_wide());
    Ok(JournalLeaf(units))
}
#[cfg(not(windows))]
fn journal_leaf(path: &Path) -> Result<JournalLeaf, JournalReservationError> {
    let leaf = path.file_name().ok_or(JournalReservationError::Invalid)?;
    if leaf.is_empty() || leaf.len() > 255 { return Err(JournalReservationError::Invalid); }
    let mut owned = std::ffi::OsString::new();
    owned.try_reserve(leaf.len()).map_err(|_| JournalReservationError::Capacity)?;
    owned.push(leaf);
    Ok(JournalLeaf(owned))
}

/// Compare pre-encoded names without allocating inside the identity scan.
/// This is a worker-lifetime collision check, not an anchored filesystem
/// identity, cross-process reservation, or guarantee about short-name aliases.
#[cfg(windows)]
fn journal_same_leaf(left: &JournalLeaf, right: &JournalLeaf) -> Result<bool, JournalReservationError> {
    use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN};
    match unsafe { CompareStringOrdinal(left.0.as_ptr(), left.0.len() as i32,
        right.0.as_ptr(), right.0.len() as i32, 1) } {
        CSTR_EQUAL => Ok(true),
        CSTR_LESS_THAN | CSTR_GREATER_THAN => Ok(false),
        _ => Err(JournalReservationError::Invalid),
    }
}
#[cfg(not(windows))]
fn journal_same_leaf(left: &JournalLeaf, right: &JournalLeaf) -> Result<bool, JournalReservationError> {
    Ok(left.0 == right.0)
}

fn reservation_message(error: JournalReservationError) -> String {
    match error {
        JournalReservationError::Conflict => "capture run, audio ID or WAV filename already reserved",
        JournalReservationError::Capacity => "capture identity reservation capacity exhausted",
        JournalReservationError::Invalid => "capture identity or filename is invalid",
    }.into()
}

fn valid_wav_suffix(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"))
}

struct ManifestByteLimit { written: usize }
impl std::io::Write for ManifestByteLimit {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.written = self.written.checked_add(bytes.len()).filter(|n| *n <= MAX_RECOVERY_MANIFEST_BYTES)
            .ok_or_else(|| std::io::Error::other("recovery manifest exceeds byte limit"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

fn validate_envelope_snapshot(value: &serde_json::Value, depth: usize, nodes: &mut usize) -> Result<(), String> {
    if depth > 64 || *nodes >= 16_384 { return Err("capture snapshot nesting or node limit exceeded".into()); }
    *nodes += 1;
    match value {
        serde_json::Value::Array(values) => for item in values { validate_envelope_snapshot(item, depth + 1, nodes)?; },
        serde_json::Value::Object(values) => for item in values.values() { validate_envelope_snapshot(item, depth + 1, nodes)?; },
        _ => {}
    }
    Ok(())
}

fn validate_recovery_manifest(manifest: &CaptureManifest) -> Result<(), String> {
    let mut nodes = 0;
    for value in [&manifest.config_snapshot, &manifest.workorder_snapshot, &manifest.calibration_snapshot] {
        validate_envelope_snapshot(value, 0, &mut nodes)?;
    }
    #[cfg(test)] note_snapshot_serialization();
    serde_json::to_writer(ManifestByteLimit { written:0 }, manifest)
        .map_err(|error| format!("cannot retain recovery manifest: {error}"))
}

/// Shared immutable recovery data. The memory remains charged to the budget
/// until every copy of this handle is dropped.
#[derive(Clone)]
pub struct HistoryRecovery {
    pub capture_id: CaptureId,
    pub bounds: CaptureBounds,
    pub frames: u64,
    pub channels: Vec<usize>,
    pub metadata: RecoveryMetadata,
    payload: Arc<HistoryPayload>,
}
impl HistoryRecovery {
    pub fn samples(&self) -> &[f32] { &self.payload.samples }
}

#[cfg(test)]
pub(crate) fn test_history_recovery(
    capture_id: CaptureId, bounds: CaptureBounds, frames: u64, channels: Vec<usize>,
    metadata: RecoveryMetadata, samples: &[f32],
) -> HistoryRecovery {
    let budget = Arc::new(HistoryBudget { limit: MAX_PROCESS_HISTORY_BYTES, used: AtomicUsize::new(0) });
    let lease = budget.reserve(samples.len() * std::mem::size_of::<f32>()).unwrap();
    let mut output = allocate_history_samples(samples.len()).unwrap();
    output.copy_from_slice(samples);
    HistoryRecovery { capture_id, bounds, frames, channels, metadata,
        payload: Arc::new(HistoryPayload { samples: output, _lease: lease }) }
}

struct RetainedHistory { bounds: CaptureBounds, frames: u64, payload: Arc<HistoryPayload> }

struct RetainedLive { start: u64, end: u64, payload: Arc<HistoryPayload> }

struct StagedLive<'pcm> {
    id: CaptureId,
    start: u64,
    end: u64,
    payload: Arc<HistoryPayload>,
    source_pcm: &'pcm [f32],
}

#[derive(Debug)]
pub struct CaptureInputError {
    pub reason: String,
    /// False means no shared cursor or owner was advanced. The caller must
    /// retain the original source block until it is retried or recovered.
    pub committed: bool,
}

/// A contiguous session-relative live block retained outside the original WAV.
#[derive(Clone)]
pub struct LiveRecoveryBlock {
    pub start: u64,
    pub end: u64,
    payload: Arc<HistoryPayload>,
}
impl LiveRecoveryBlock { pub fn samples(&self) -> &[f32] { &self.payload.samples } }

pub struct LiveRecovery {
    pub capture_id: CaptureId,
    pub metadata: RecoveryMetadata,
    pub blocks: Vec<LiveRecoveryBlock>,
}

/// Diagnostic observations of the still-owned projection ledger after an
/// interrupted input handoff. Ranges, ordering, bounds and durable counters
/// may reflect a partially updated engine; no continuity, timing, write, or
/// acknowledgement claim is made. Samples share the original budgeted Arc.
#[cfg(windows)]
#[doc(hidden)]
#[must_use = "this diagnostic snapshot keeps original input and projection evidence alive"]
pub struct DiagnosticProjectedRecovery {
    recovery: LiveRecovery,
    raw_batch: RawRecoveryBatch,
    pending_blocks: Vec<DiagnosticPendingData>,
    // Includes declarations sharing an Arc with the ledger, so retirement
    // can recheck the exact resident producer queue without exporting them a
    // second time in the diagnostic archive.
    pending_provenance: Vec<DiagnosticPendingData>,
    authority: Arc<()>,
}

/// An observed pending writer command not exactly represented by a ledger
/// declaration. Start/frames are unverified, not an inference or a claim that
/// the writer accepted the command.
#[cfg(windows)]
#[doc(hidden)]
pub struct DiagnosticPendingData {
    start_frame: u64,
    declared_frames: u64,
    payload: Arc<HistoryPayload>,
}

#[cfg(windows)]
impl DiagnosticPendingData {
    pub fn start_frame(&self) -> u64 { self.start_frame }
    pub fn declared_frames(&self) -> u64 { self.declared_frames }
    pub fn samples(&self) -> &[f32] { &self.payload.samples }
}

#[cfg(windows)]
impl DiagnosticProjectedRecovery {
    pub fn capture_id(&self) -> CaptureId { self.recovery.capture_id }
    pub fn metadata(&self) -> &RecoveryMetadata { &self.recovery.metadata }
    pub fn blocks(&self) -> &[LiveRecoveryBlock] { &self.recovery.blocks }
    /// Pending-only declarations in their original writer-command order.
    /// Writer-channel and writer-local payloads cannot be enumerated here.
    pub fn pending_blocks(&self) -> &[DiagnosticPendingData] { &self.pending_blocks }
    pub fn recovery(&self) -> &LiveRecovery { &self.recovery }
    pub fn raw_batch(&self) -> &RawRecoveryBatch { &self.raw_batch }
    pub fn generation(&self) -> &crate::stream_generation_registry::GenerationReservation {
        self.raw_batch.generation()
    }
    pub fn reservation_fingerprint(&self) -> [u8; 32] { self.raw_batch.reservation_fingerprint() }
    pub fn manifest(&self) -> &CaptureManifest { self.raw_batch.manifest() }
}

/// Read-only status for the original reserved recording's live ledger.
/// A snapshot shares PCM allocations with the worker and is not persistence.
#[cfg(windows)]
#[doc(hidden)]
pub enum ReservedLiveRecoverySnapshot {
    Waiting,
    Empty,
    Ready(LiveRecovery),
}

#[cfg(windows)]
fn same_recovery_bounds(left: Option<CaptureBounds>, right: Option<CaptureBounds>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.requested_monotonic_seconds.to_bits() == right.requested_monotonic_seconds.to_bits()
                && left.attach_sample == right.attach_sample
                && left.attach_monotonic_seconds.to_bits() == right.attach_monotonic_seconds.to_bits()
                && left.timing_quality == right.timing_quality
                && left.warmup_frames == right.warmup_frames
                && left.target_frames == right.target_frames
                && left.retained_start == right.retained_start
                && left.retained_end == right.retained_end
        }
        _ => false,
    }
}

/// Compare the immutable source allocation and all interpretation metadata.
/// Float bits and serialized manifest preserve signed zero; ordinary JSON
/// value equality alone is not an adequate identity comparison.
#[cfg(windows)]
fn same_live_recovery(left: &LiveRecovery, right: &LiveRecovery) -> Result<bool, String> {
    let (a, b) = (&left.metadata, &right.metadata);
    if left.capture_id != right.capture_id || left.blocks.len() != right.blocks.len()
        || a.sample_rate != b.sample_rate || a.stream_generation != b.stream_generation
        || a.run_id != b.run_id || a.audio_data_id != b.audio_data_id
        || a.planned_wav_path != b.planned_wav_path || a.actual_wav_path != b.actual_wav_path
        || a.channels != b.channels || !same_recovery_bounds(a.bounds, b.bounds)
        || a.requested_monotonic_seconds.map(f64::to_bits) != b.requested_monotonic_seconds.map(f64::to_bits)
        || a.warmup_frames != b.warmup_frames || a.target_frames != b.target_frames
        || a.durable_frames != b.durable_frames {
        return Ok(false);
    }
    match (&a.manifest_snapshot, &b.manifest_snapshot) {
        (Some(a), Some(b)) => {
            let a = serde_json::to_vec(a).map_err(|error| format!("cannot compare original manifest: {error}"))?;
            let b = serde_json::to_vec(b).map_err(|error| format!("cannot compare archived manifest: {error}"))?;
            if a != b { return Ok(false); }
        }
        (None, None) => {},
        _ => return Ok(false),
    }
    Ok(left.blocks.iter().zip(&right.blocks).all(|(a, b)| {
        a.start == b.start && a.end == b.end && Arc::ptr_eq(&a.payload, &b.payload)
    }))
}

#[cfg(windows)]
fn same_diagnostic_recovery(left: &DiagnosticProjectedRecovery, right: &DiagnosticProjectedRecovery) -> Result<bool, String> {
    if !left.raw_batch.same_original_batch(&right.raw_batch)
        || !same_live_recovery(&left.recovery, &right.recovery)?
        || left.pending_blocks.len() != right.pending_blocks.len()
        || left.pending_provenance.len() != right.pending_provenance.len() {
        return Ok(false);
    }
    let same_pending = |a: &DiagnosticPendingData, b: &DiagnosticPendingData| {
        a.start_frame == b.start_frame && a.declared_frames == b.declared_frames
            && Arc::ptr_eq(&a.payload, &b.payload)
    };
    Ok(left.pending_blocks.iter().zip(&right.pending_blocks).all(|(a, b)| same_pending(a, b))
        && left.pending_provenance.iter().zip(&right.pending_provenance).all(|(a, b)| same_pending(a, b)))
}

#[cfg(windows)]
fn unknown_custody_data_covered(command: &WriterCommand, diagnostic: &DiagnosticProjectedRecovery) -> bool {
    let WriterCommand::Data { start, frames, payload } = command else { return false };
    diagnostic.blocks().iter().any(|block| {
        block.start == *start && block.end.checked_sub(block.start) == Some(*frames)
            && Arc::ptr_eq(&block.payload, payload)
    }) || diagnostic.pending_blocks().iter().any(|block| {
        block.start_frame == *start && block.declared_frames == *frames
            && Arc::ptr_eq(&block.payload, payload)
    })
}

#[cfg(windows)]
fn park_failed_writer_queue(custody: &mut ReservedWriterCustody) -> Result<(), String> {
    loop {
        // Reserve before taking ownership from the receiver. On any failure
        // the existing active/trailing/parked commands remain held.
        if custody.queued.len() >= MAX_RECOVERY_BLOCKS_PER_SESSION + 2 {
            return Err("failed writer queue exceeds its bounded diagnostic custody".into());
        }
        custody.queued.try_reserve(1).map_err(|_| "cannot reserve failed writer custody")?;
        match custody.receiver.try_recv() {
            Ok(command) => custody.queued.push_back(command),
            Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => return Ok(()),
        }
    }
}

fn acknowledge_history_pin(ring: &mut PretriggerRing, pin: Option<PinId>) -> Result<(), String> {
    if let Some(pin) = pin {
        match ring.acknowledge_transfer(pin, TransferAcknowledgement::WriterQueueAccepted) {
            Ok(true) => {}
            Ok(false) => return Err("history pin did not release after acceptance".into()),
            Err(error) => return Err(format!("{error:?}")),
        }
    }
    Ok(())
}

/// Audio delivery and audio durability are separate milestones. A durable WAV
/// still requires a successful database transaction before the test is complete.
#[derive(Debug, Clone)]
pub enum CaptureEvent {
    /// The complete model-conditional envelope was received; this is not a
    /// selected trigger, business recording, or storage confirmation.
    EnvelopeReceived { id: CaptureId, frames: u64 },
    EnvelopePartialReceived { id: CaptureId, frames: u64 },
    /// An envelope prefix and its v2 manifest have both been synced.
    EnvelopeProgress { id: CaptureId, frames: u64, manifest_path: PathBuf },
    /// The whole declared envelope, its digest and v2 manifest were synced.
    /// It still has no approved trigger or legacy database record.
    EnvelopeDurable { id: CaptureId, report: JournaledReport, early: bool },
    /// A stopped/failed envelope; its model and original request remain in v2.
    EnvelopePartial { id: CaptureId, report: WavReport, manifest_path: PathBuf },
    AudioReceived {
        id: CaptureId,
        frames: u64,
    },
    /// Received after a source fault or manual stop; continuity is unconfirmed.
    PartialReceived {
        id: CaptureId,
        frames: u64,
    },
    AudioDurable {
        id: CaptureId,
        report: WavReport,
    },
    /// Fixed-WASAPI packet cutoff proved this session before shared-stream stop.
    AudioDurableEarly {
        id: CaptureId,
        report: WavReport,
    },
    /// Both WAV and its terminal manifest were synchronized. Trigger quality
    /// and metadata commit remain separate requirements for business success.
    JournaledDurable {
        id: CaptureId,
        report: WavReport,
        manifest_path: PathBuf,
        early: bool,
    },
    Partial {
        id: CaptureId,
        report: WavReport,
    },
    JournaledPartial {
        id: CaptureId,
        report: WavReport,
        manifest_path: PathBuf,
    },
    StoreFailed {
        id: CaptureId,
        error: WavError,
    },
    SourceFailed {
        reason: String,
    },
    RealtimePriorityDenied,
    /// A synced WAV/header prefix; this is not final test completion.
    DurableProgress {
        id: CaptureId,
        frames: u64,
    },
    JournaledProgress {
        id: CaptureId,
        frames: u64,
        manifest_path: PathBuf,
    },
}

impl CaptureEvent {
    fn capture_id(&self) -> Option<CaptureId> {
        match self {
            Self::EnvelopeReceived { id, .. } | Self::EnvelopePartialReceived { id, .. } | Self::EnvelopeProgress { id, .. }
            | Self::EnvelopeDurable { id, .. } | Self::EnvelopePartial { id, .. }
            | Self::AudioReceived { id, .. } | Self::PartialReceived { id, .. }
            | Self::AudioDurable { id, .. } | Self::AudioDurableEarly { id, .. }
            | Self::JournaledDurable { id, .. } | Self::Partial { id, .. }
            | Self::JournaledPartial { id, .. } | Self::StoreFailed { id, .. }
            | Self::DurableProgress { id, .. } | Self::JournaledProgress { id, .. } => Some(*id),
            Self::SourceFailed { .. } | Self::RealtimePriorityDenied => None,
        }
    }
}

/// A timeout leaves the worker alive so callers can wait again. Events already
/// taken by the caller before this operation are not repeated.
#[derive(Debug)]
pub struct ShutdownReport {
    pub source_quiescent: Option<bool>,
    pub writers_settled: bool,
    pub events: Vec<CaptureEvent>,
}

/// Internal proof result for a source that has never admitted a window or
/// attempted application capture. The owner remains held on non-release.
#[cfg(windows)]
pub(crate) enum EmptySourceRetirement {
    Pending,
    Released(crate::cpal_input::StopReport),
    Unconfirmed(String),
}

trait Sink: Send {
    fn record_timing(&mut self, _bounds: CaptureBounds) -> Result<(), WavError> { Ok(()) }
    /// Non-candidate sinks fail closed instead of treating a v2 timing
    /// barrier as a legacy single-window timing command.
    fn record_candidate_timing(&mut self, _bounds: CaptureBounds, _generation: u64) -> Result<(), WavError> {
        Err(WavError { path:None, message:"candidate timing unsupported by sink".into() })
    }
    /// Only a successful v2 journal may supply an envelope terminal receipt.
    fn envelope_report(&self) -> Option<JournaledReport> { None }
    fn append(&mut self, data: &[f32]) -> Result<(), WavError>;
    fn finish(&mut self, mode: FinishMode, reason: Option<&str>) -> WavReport;
    fn finish_operator_partial(&mut self, reason: &str) -> WavReport {
        self.finish(FinishMode::Partial, Some(reason))
    }
    fn report(&self) -> WavReport;
    fn sync(&mut self) -> Result<WavReport, WavError>;
    #[cfg(windows)]
    fn publish_reserved_finalizer(&mut self) -> Result<(), WavError> {
        Err(WavError { path:None, message:"sink has no reserved finalizer".into() })
    }
}

const MAX_SINK_ERROR_BYTES: usize = 4096;

// Keep both the context and the underlying fault without allowing either to
// grow an unbounded report. Truncation preserves UTF-8 and is made visible.
fn append_bounded_message(output: &mut String, value: &str, limit: usize) {
    if value.len() <= limit {
        output.push_str(value);
        return;
    }
    const ELLIPSIS: &str = "…";
    let mut end = limit.saturating_sub(ELLIPSIS.len()).min(value.len());
    while !value.is_char_boundary(end) { end -= 1; }
    output.push_str(&value[..end]);
    if limit >= ELLIPSIS.len() { output.push_str(ELLIPSIS); }
}

fn sink_error_message(message: &str, underlying: Option<&str>) -> String {
    let mut output = String::new();
    if let Some(detail) = underlying.filter(|detail| !detail.is_empty() && *detail != message) {
        let reserve = detail.len().min(MAX_SINK_ERROR_BYTES / 2);
        let first_limit = MAX_SINK_ERROR_BYTES - 2 - reserve;
        append_bounded_message(&mut output, message, first_limit);
        output.push_str("; ");
        let remaining = MAX_SINK_ERROR_BYTES - output.len();
        append_bounded_message(&mut output, detail, remaining);
    } else {
        append_bounded_message(&mut output, message, MAX_SINK_ERROR_BYTES);
    }
    output
}

impl Sink for WavStore {
    fn append(&mut self, data: &[f32]) -> Result<(), WavError> {
        WavStore::append(self, data)
    }
    fn finish(&mut self, mode: FinishMode, reason: Option<&str>) -> WavReport {
        let mut report = WavStore::finish(self, if reason.is_some() { FinishMode::Partial } else { mode });
        // A normal partial stop is not itself a storage fault; its reason is
        // already supplied by the source/stop path. A contradictory request
        // for completion with a reason must be visible as a failure.
        if let (FinishMode::Complete, Some(reason)) = (mode, reason) {
            report.outcome = WavOutcome::Partial;
            let reason = if reason.trim().is_empty() { "capture stop reason was empty or blank" } else { reason };
            report.error = Some(sink_error_message(reason, report.error.as_deref()));
        }
        report
    }
    fn report(&self) -> WavReport {
        WavStore::report(self)
    }
    fn sync(&mut self) -> Result<WavReport, WavError> {
        WavStore::sync(self)
    }
}

fn journal_error(error: JournaledError) -> WavError {
    WavError { path: error.wav_path.clone(), message: error.to_string() }
}

fn journal_finish_error(error: JournaledError, fallback: impl FnOnce() -> WavReport) -> WavReport {
    let mut report = error.report.map(|report| report.wav).unwrap_or_else(fallback);
    report.outcome = WavOutcome::Partial;
    report.error = Some(sink_error_message(&error.message, report.error.as_deref()));
    report
}

impl<W: WavFile + Send> Sink for JournaledWav<W> {
    fn record_timing(&mut self, bounds: CaptureBounds) -> Result<(), WavError> {
        JournaledWav::record_timing(self, bounds).map_err(journal_error)
    }
    fn record_candidate_timing(&mut self, bounds: CaptureBounds, generation: u64) -> Result<(), WavError> {
        JournaledWav::record_candidate_timing(self, bounds, generation).map_err(journal_error)
    }
    fn envelope_report(&self) -> Option<JournaledReport> {
        let report = JournaledWav::report(self);
        report.envelope_durable.then_some(report)
    }
    fn append(&mut self, data: &[f32]) -> Result<(), WavError> {
        JournaledWav::append(self, data).map_err(journal_error)
    }
    fn finish(&mut self, mode: FinishMode, reason: Option<&str>) -> WavReport {
        match JournaledWav::finish(self, mode, reason) {
            Ok(report) => report.wav,
            Err(error) => journal_finish_error(error, || JournaledWav::report(self).wav),
        }
    }
    fn finish_operator_partial(&mut self, reason: &str) -> WavReport {
        match JournaledWav::finish_operator_partial(self, reason) {
            Ok(report) => report.wav,
            Err(error) => journal_finish_error(error, || JournaledWav::report(self).wav),
        }
    }
    fn report(&self) -> WavReport { JournaledWav::report(self).wav }
    fn sync(&mut self) -> Result<WavReport, WavError> {
        JournaledWav::sync(self).map(|report| report.wav).map_err(journal_error)
    }
}

trait SinkFactory: Send + Sync {
    fn create(&self, directory: &Path, spec: WavSpec) -> Result<Box<dyn Sink>, WavError>;
    fn recovery_identity(&self) -> Result<Option<Arc<RecoveryIdentity>>, String> { Ok(None) }
    #[cfg(windows)]
    fn reserved_handoff(&self) -> Option<Arc<ReservedHandoff>> { None }
}

struct FileFactory;
impl SinkFactory for FileFactory {
    fn create(&self, directory: &Path, spec: WavSpec) -> Result<Box<dyn Sink>, WavError> {
        Ok(Box::new(WavStore::create_unique(directory, spec)?))
    }
}

struct JournaledFactory {
    manifest: CaptureManifest,
    // Only set by the private prepared-envelope path after freezing and
    // validating the immutable template before observing the trigger.
    recovery_prevalidated: bool,
}
impl SinkFactory for JournaledFactory {
    fn create(&self, directory: &Path, spec: WavSpec) -> Result<Box<dyn Sink>, WavError> {
        if self.manifest.sample_rate != spec.sample_rate
            || self.manifest.source_channels.len() != usize::from(spec.channels)
            || self.manifest.expected_frames != spec.expected_frames {
            return Err(WavError { path: None, message: "manifest and WAV specification differ".into() });
        }
        std::fs::create_dir_all(directory).map_err(|error| WavError {
            path: None, message: format!("cannot create recording directory: {error}"),
        })?;
        Ok(Box::new(JournaledWav::create_new(directory, self.manifest.clone()).map_err(journal_error)?))
    }
    fn recovery_identity(&self) -> Result<Option<Arc<RecoveryIdentity>>, String> {
        if !self.recovery_prevalidated { validate_recovery_manifest(&self.manifest)?; }
        Ok(Some(Arc::new(RecoveryIdentity { run_id: self.manifest.run_id.clone(), audio_data_id: self.manifest.audio_data_id.clone(),
            planned_wav_path: self.manifest.wav_path.clone(), manifest: self.manifest.clone() })))
    }
}

/// An exclusively reserved, already initialized single-window writer.
/// Construct and drop this off the capture thread: creation and an unfinished
/// writer's drop can write and synchronize files. It is not a production
/// acquisition permit or proof of source/trigger integrity.
#[cfg(windows)]
#[must_use = "retain the reserved writer for submission or recovery"]
pub struct PreparedReservedCapture {
    factory: Arc<ReservedFactory>,
    leaf: Option<JournalLeaf>,
}

/// Move-only capability for preparing a writer for one particular engine and
/// its current stream generation. Obtaining it does no I/O. It does not grant
/// access to another engine even if both have the same audio specification.
#[cfg(windows)]
#[derive(Debug)]
#[must_use = "the owner token is required to prepare this engine's writer"]
pub struct ReservedCaptureOwner {
    marker: Arc<()>,
    stream_generation: Option<u64>,
}

#[cfg(windows)]
#[derive(Debug)]
pub enum PreparedReservedCreateError {
    /// No WAV was created by this attempt; the original permit remains usable.
    Invalid { reason: String, permit: crate::capture_registry_v2::NewCapturePermitV2, owner: ReservedCaptureOwner },
    /// Creation may have had side effects; retain and inspect this error's
    /// reservation and possible paths before deciding on recovery.
    Create(crate::journaled_wav::ReservedWriterError),
}

#[cfg(windows)]
impl std::fmt::Display for PreparedReservedCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid { reason, .. } => write!(f, "invalid reserved capture: {reason}"),
            Self::Create(error) => write!(f, "cannot prepare reserved capture: {error}"),
        }
    }
}
#[cfg(windows)]
impl std::error::Error for PreparedReservedCreateError {}

#[cfg(windows)]
impl std::fmt::Debug for PreparedReservedCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedReservedCapture")
            .field("run_id", &self.factory.identity.run_id)
            .field("actual_wav_path", &self.factory.actual_wav_path)
            .field("manifest_path", &self.factory.manifest_path)
            .finish_non_exhaustive()
    }
}

#[cfg(windows)]
impl PreparedReservedCapture {
    /// Initialize WAV and bound journal from the one-use registry permit.
    /// This may perform filesystem I/O and must run before the trigger.
    pub fn create(owner: ReservedCaptureOwner, permit: crate::capture_registry_v2::NewCapturePermitV2)
        -> Result<Self, PreparedReservedCreateError> {
        let check = (|| {
            let manifest = &permit.reservation().manifest;
            if manifest.version != MANIFEST_VERSION || manifest.phase != ManifestPhase::Prepared
                || manifest.candidate_coverage.is_some() {
                return Err("reserved manifest is not a prepared single-window request".to_string());
            }
            let count = u16::try_from(manifest.source_channels.len()).map_err(|_| "too many source channels".to_string())?;
            if count == 0 || manifest.sample_rate == 0 || manifest.expected_frames == 0 {
                return Err("reserved WAV specification is invalid".to_string());
            }
            validate_recovery_manifest(manifest)?;
            Ok((CaptureEngine::journal_key(manifest).map_err(reservation_message)?, count))
        })();
        let (leaf, channels) = match check {
            Ok(value) => value,
            Err(reason) => return Err(PreparedReservedCreateError::Invalid { reason, permit, owner }),
        };
        let manifest = permit.reservation().manifest.clone();
        let spec = WavSpec { sample_rate:manifest.sample_rate,
            channels, expected_frames:manifest.expected_frames };
        let identity = Arc::new(RecoveryIdentity { run_id:manifest.run_id.clone(), audio_data_id:manifest.audio_data_id.clone(),
            planned_wav_path:manifest.wav_path.clone(), manifest });
        let writer = JournaledWav::create_reserved(permit).map_err(PreparedReservedCreateError::Create)?;
        let report = writer.report();
        Ok(Self { factory:Arc::new(ReservedFactory { handoff:Arc::new(ReservedHandoff {
            state:std::sync::Mutex::new(ReservedHandoffState::Prepared(writer)),
            custody:std::sync::Mutex::new(None) }), identity, owner,
            spec, actual_wav_path:report.wav.path, manifest_path:report.manifest_path }), leaf:Some(leaf) })
    }

    pub fn logical_manifest(&self) -> &CaptureManifest { &self.factory.identity.manifest }
    pub fn actual_wav_path(&self) -> &Path { &self.factory.actual_wav_path }
    pub fn manifest_path(&self) -> &Path { &self.factory.manifest_path }
}

#[cfg(windows)]
struct ReservedFactory {
    handoff: Arc<ReservedHandoff>,
    identity: Arc<RecoveryIdentity>,
    owner: ReservedCaptureOwner,
    spec: WavSpec,
    actual_wav_path: PathBuf,
    manifest_path: PathBuf,
}

#[cfg(windows)]
struct ReservedHandoff {
    state: std::sync::Mutex<ReservedHandoffState>,
    // On error/unwind retain the receiver and in-flight command rather than
    // dropping queued PCM. A panic also keeps the original sink here.
    custody: std::sync::Mutex<Option<ReservedWriterCustody>>,
}

#[cfg(windows)]
fn reserved_writer_custody_clear(handoff: &ReservedHandoff) -> bool {
    handoff.custody.try_lock().is_ok_and(|custody| custody.is_none())
}

/// Evidence issued by the engine when it hands off an engine-confirmed
/// complete fresh-source capture. Its bounds come from the source cursor.
#[cfg(windows)]
pub(crate) struct FreshSourceCompletion {
    generation: u64,
    bounds: CaptureBounds,
}

#[cfg(windows)]
impl FreshSourceCompletion {
    pub(crate) fn generation(&self) -> u64 { self.generation }
    pub(crate) fn bounds(&self) -> CaptureBounds { self.bounds }
}

#[cfg(windows)]
enum ReservedHandoffState {
    Prepared(JournaledWav<crate::anchored_wav::AnchoredWav>),
    Running,
    Ready(crate::journaled_wav::ReservedCaptureFinalizer),
    Taken,
    // An impossible duplicate or out-of-order return is retained, never
    // overwritten or offered as an unambiguous final owner.
    Conflicted(Vec<crate::journaled_wav::ReservedCaptureFinalizer>),
}

#[cfg(windows)]
struct ReservedSink {
    writer: Option<JournaledWav<crate::anchored_wav::AnchoredWav>>,
    handoff: Arc<ReservedHandoff>,
}

#[cfg(windows)]
impl Sink for ReservedSink {
    fn record_timing(&mut self, bounds: CaptureBounds) -> Result<(), WavError> {
        Sink::record_timing(self.writer.as_mut().expect("reserved writer is held"), bounds)
    }
    fn append(&mut self, data: &[f32]) -> Result<(), WavError> {
        Sink::append(self.writer.as_mut().expect("reserved writer is held"), data)
    }
    fn finish(&mut self, mode: FinishMode, reason: Option<&str>) -> WavReport {
        Sink::finish(self.writer.as_mut().expect("reserved writer is held"), mode, reason)
    }
    fn finish_operator_partial(&mut self, reason: &str) -> WavReport {
        Sink::finish_operator_partial(self.writer.as_mut().expect("reserved writer is held"), reason)
    }
    fn report(&self) -> WavReport { Sink::report(self.writer.as_ref().expect("reserved writer is held")) }
    fn sync(&mut self) -> Result<WavReport, WavError> { Sink::sync(self.writer.as_mut().expect("reserved writer is held")) }
    fn publish_reserved_finalizer(&mut self) -> Result<(), WavError> {
        let mut state = self.handoff.state.lock().map_err(|_| WavError {
            path:None, message:"reserved finalizer ownership is poisoned".into(),
        })?;
        if !matches!(*state, ReservedHandoffState::Running) || self.writer.is_none() {
            return Err(WavError { path:None, message:"reserved finalizer ownership is conflicting".into() });
        }
        // This move and the small finalizer construction are infallible after
        // the state is checked; no Drop is treated as proof of a flush.
        let writer = self.writer.take().expect("checked reserved writer");
        *state = ReservedHandoffState::Ready(crate::journaled_wav::ReservedCaptureFinalizer::from_writer(writer));
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for ReservedSink {
    fn drop(&mut self) {
        let Some(writer) = self.writer.take() else { return; };
        let finalizer = crate::journaled_wav::ReservedCaptureFinalizer::from_writer(writer);
        let mut state = self.handoff.state.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::mem::replace(&mut *state, ReservedHandoffState::Running);
        *state = match previous {
            ReservedHandoffState::Running => ReservedHandoffState::Ready(finalizer),
            ReservedHandoffState::Prepared(writer) => ReservedHandoffState::Conflicted(vec![
                crate::journaled_wav::ReservedCaptureFinalizer::from_writer(writer), finalizer]),
            ReservedHandoffState::Ready(other) => ReservedHandoffState::Conflicted(vec![other, finalizer]),
            ReservedHandoffState::Taken => ReservedHandoffState::Conflicted(vec![finalizer]),
            ReservedHandoffState::Conflicted(mut owners) => { owners.push(finalizer); ReservedHandoffState::Conflicted(owners) }
        };
    }
}

#[cfg(windows)]
impl SinkFactory for ReservedFactory {
    fn create(&self, directory: &Path, spec: WavSpec) -> Result<Box<dyn Sink>, WavError> {
        if spec != self.spec || self.identity.planned_wav_path.parent() != Some(directory) {
            return Err(WavError { path:Some(self.actual_wav_path.clone()), message:"prepared writer specification differs".into() });
        }
        // Allocate the empty holder before taking the original writer out of
        // its persistent handoff state. An unwind cannot drop the writer in
        // the gap between extraction and assignment.
        let mut sink = Box::new(ReservedSink { writer:None, handoff:Arc::clone(&self.handoff) });
        let mut state = self.handoff.state.lock().map_err(|_| WavError {
            path:Some(self.actual_wav_path.clone()), message:"prepared writer ownership is unknown".into() })?;
        let previous = std::mem::replace(&mut *state, ReservedHandoffState::Running);
        match previous {
            ReservedHandoffState::Prepared(writer) => { sink.writer = Some(writer); Ok(sink) },
            other => {
                *state = other;
                Err(WavError { path:Some(self.actual_wav_path.clone()), message:"prepared writer was already consumed".into() })
            }
        }
    }
    fn recovery_identity(&self) -> Result<Option<Arc<RecoveryIdentity>>, String> {
        Ok(Some(Arc::clone(&self.identity)))
    }
    fn reserved_handoff(&self) -> Option<Arc<ReservedHandoff>> { Some(Arc::clone(&self.handoff)) }
}

/// Retains an uncertain writer handoff for inspection. It has no retry API;
/// dropping the last handle can finalize an incomplete writer, so keep it off
/// the capture thread and reconcile the reservation and possible files.
#[cfg(windows)]
#[must_use = "an uncertain reserved writer must be retained for recovery"]
pub struct UnknownReservedCapture { factory: Arc<ReservedFactory> }

#[cfg(windows)]
impl UnknownReservedCapture {
    pub fn logical_manifest(&self) -> &CaptureManifest { &self.factory.identity.manifest }
    pub fn actual_wav_path(&self) -> &Path { &self.factory.actual_wav_path }
    pub fn manifest_path(&self) -> &Path { &self.factory.manifest_path }
}
#[cfg(windows)]
impl std::fmt::Debug for UnknownReservedCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnknownReservedCapture").field("manifest_path", &self.factory.manifest_path).finish_non_exhaustive()
    }
}

#[cfg(windows)]
#[derive(Debug)]
pub enum PreparedReservedRequestError {
    NotSubmitted { reason: String, prepared: PreparedReservedCapture },
    OutcomeUnknown { reason: String, capture_id: Option<CaptureId>, recovery: UnknownReservedCapture },
}

#[cfg(windows)]
impl std::fmt::Display for PreparedReservedRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSubmitted { reason, .. } => write!(f, "reserved capture was not submitted: {reason}"),
            Self::OutcomeUnknown { reason, .. } => write!(f, "reserved capture outcome is unknown: {reason}"),
        }
    }
}
#[cfg(windows)]
impl std::error::Error for PreparedReservedRequestError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceFinish {
    Complete,
    Partial,
    OperatorPartial,
}

enum WriterCommand {
    Timing(CaptureBounds),
    HistorySeed {
        bounds: CaptureBounds,
        frames: u64,
        payload: Arc<HistoryPayload>,
        candidate_generation: Option<u64>,
    },
    Data {
        start: u64,
        frames: u64,
        payload: Arc<HistoryPayload>,
    },
    Finish { mode: FinishMode, reason: Option<String>, operator_prefix_frames: Option<u64> },
    #[cfg(windows)]
    DiagnosticPartial {
        authority: Arc<()>,
        marker: Arc<()>,
        reply: SyncSender<DiagnosticWriterAck>,
        #[cfg(test)]
        panic_after_ack: bool,
    },
}

#[cfg(windows)]
struct DiagnosticWriterAck { authority: Arc<()>, marker: Arc<()>, report: WavReport }

#[cfg(windows)]
#[derive(Clone, Copy)]
enum ReturnedWriterFailureKind { Append, Sync }

#[cfg(windows)]
struct ReturnedWriterFailure { detail: String, report: WavReport }

#[cfg(windows)]
struct ReservedWriterCustody {
    receiver: Receiver<WriterCommand>,
    active: Option<WriterCommand>,
    trailing: Option<WriterCommand>,
    queued: VecDeque<WriterCommand>,
    sink: Option<Box<dyn Sink>>,
    returned_failure: Option<ReturnedWriterFailure>,
}

#[cfg(windows)]
enum UnknownRetirementState {
    Sending,
    Sent,
    Acknowledged { report: WavReport, joined: bool },
    Failed,
}

#[cfg(windows)]
struct UnknownWriterRetirement {
    authority: Arc<()>,
    marker: Arc<()>,
    reply: Receiver<DiagnosticWriterAck>,
    state: UnknownRetirementState,
}

/// Original failed-writer commands and receiver, with the optional unsent
/// diagnostic reply receiver. Its private fields keep every allocation and
/// declaration alive until the enclosing verified owner is released.
#[cfg(windows)]
#[doc(hidden)]
#[must_use = "retain failed writer command custody until recovery is verified"]
#[allow(dead_code)]
pub struct RetiredFailedWriterCustody(ReservedWriterCustody, Option<UnknownWriterRetirement>);

/// The original writer owner after an explicit, identity-bound retirement.
/// Neither outcome acknowledges or releases the source and projection data.
#[cfg(windows)]
#[doc(hidden)]
pub enum RetiredUnknownWriter {
    CleanPartial(crate::journaled_wav::ReservedCaptureFinalizer),
    FailedCheckpoint {
        finalizer: crate::journaled_wav::ReservedCaptureFinalizer,
        failure_detail: String,
        _commands: RetiredFailedWriterCustody,
    },
}

enum WriterEvent {
    Created {
        id: CaptureId,
        path: PathBuf,
    },
    DurableProgress {
        id: CaptureId,
        report: WavReport,
    },
    Failed {
        id: CaptureId,
        error: WavError,
        recovery_report_pending: bool,
    },
    Finished {
        id: CaptureId,
        report: WavReport,
        envelope: Option<JournaledReport>,
    },
}

struct Session {
    channels: Vec<usize>,
    expected_frames: u64,
    writer: SyncSender<WriterCommand>,
    received_announced: bool,
    pending_finish: Option<SourceFinish>,
    finish_sent: Option<FinishMode>,
    terminal: bool,
    path: Option<PathBuf>,
    manifest_path: Option<PathBuf>,
    timing_announced: bool,
    recovery_report_pending: bool,
    pending_data: VecDeque<WriterCommand>,
    pending_samples: usize,
    failed: bool,
    early_finalizing: bool,
    writer_thread: Option<thread::JoinHandle<()>>,
    writer_joined: bool,
    writer_join_failed: bool,
    history_recovery: Option<RetainedHistory>,
    live_recovery: VecDeque<RetainedLive>,
    live_recovery_samples: usize,
    durable_through: u64,
    stream_generation: Option<u64>,
    recovery_identity: Option<Arc<RecoveryIdentity>>,
    #[cfg(windows)]
    reserved_handoff: Option<Arc<ReservedHandoff>>,
}

#[cfg(windows)]
fn custody_command_is_retained_live(command: &WriterCommand, session: &Session) -> bool {
    let WriterCommand::Data { start, frames, payload } = command else { return false };
    let Some(end) = start.checked_add(*frames) else { return false };
    *frames != 0 && session.live_recovery.iter().any(|block| {
        block.start == *start && block.end == end && Arc::ptr_eq(&block.payload, payload)
    })
}

/// Once a failed ordinary writer has joined and its producer is closed, only
/// relinquish command handles that are exact duplicates of the still-held
/// live ledger. An unmatched or control command remains in custody. The
/// ledger itself is never changed here and still needs its sealed proof.
#[cfg(windows)]
fn reconcile_reserved_writer_custody(session: &Session, producer_closed: bool) -> Result<(), String> {
    let handoff = session.reserved_handoff.as_ref().ok_or("reserved writer handoff is missing")?;
    let mut slot = handoff.custody.try_lock().map_err(|_| "reserved writer custody is unavailable")?;
    let Some(custody) = slot.as_mut() else { return Ok(()) };
    if !producer_closed || !session.terminal || !session.failed || !session.writer_joined
        || session.writer_join_failed || session.writer_thread.is_some() || session.history_recovery.is_some()
        || custody.sink.is_some() {
        return Err("reserved writer custody has not reached a known failed-writer barrier".into());
    }
    if custody.active.as_ref().is_some_and(|command| !custody_command_is_retained_live(command, session))
        || custody.trailing.as_ref().is_some_and(|command| !custody_command_is_retained_live(command, session)) {
        return Err("reserved writer active or trailing command is not an exact retained live block".into());
    }
    custody.active = None;
    custody.trailing = None;
    while let Some(command) = custody.queued.front() {
        if !custody_command_is_retained_live(command, session) {
            return Err("reserved writer parked command is not an exact retained live block".into());
        }
        custody.queued.pop_front();
    }
    loop {
        match custody.receiver.try_recv() {
            Ok(command) if custody_command_is_retained_live(&command, session) => drop(command),
            Ok(command) => {
                custody.trailing = Some(command);
                return Err("reserved writer queued command is not an exact retained live block".into());
            }
            Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
        }
    }
    *slot = None;
    Ok(())
}

fn session_is_envelope(session: &Session) -> bool {
    session.recovery_identity.as_ref()
        .is_some_and(|identity| identity.manifest.version == CANDIDATE_MANIFEST_VERSION)
}

/// An envelope's received count describes its wider file range. It does not
/// select a trigger or assert completion of the original business window.
#[derive(Debug, Clone)]
pub struct EnvelopeSnapshot {
    pub id: CaptureId,
    pub coverage: StoredCandidateCoverage,
    pub received_frames: u64,
    pub received_envelope: bool,
}

/// Stage every owner's projection and ledger slot before committing the shared
/// input cursor. On any error the caller still owns the unchanged source block.
fn stage_live_block<'pcm>(
    coordinator: &mut CaptureCoordinator,
    sessions: &mut BTreeMap<CaptureId, Session>,
    budget: &Arc<HistoryBudget>,
    input_channels: usize,
    block: AudioBlock<'pcm>,
    allow_failed_source: bool,
) -> Result<Vec<StagedLive<'pcm>>, String> {
    let plan = coordinator.prepare_block(block).map_err(|error| error.to_string())?;
    let mut staged = Vec::new();
    staged.try_reserve_exact(plan.retained().len()).map_err(|_| "cannot allocate live projection plan")?;
    for slice in plan.retained() {
        let session = sessions.get_mut(&slice.capture_id).ok_or("retained block has no writer session")?;
        if (session.failed || session.terminal) && !allow_failed_source {
            return Err("writer is unavailable for a live block".into());
        }
        let frames = usize::try_from(slice.sample_end - slice.sample_start).map_err(|_| "live frame count overflow")?;
        let count = frames.checked_mul(session.channels.len()).ok_or("live sample count overflow")?;
        let retained_samples = session.live_recovery_samples
            .checked_add(session.history_recovery.as_ref().map_or(0, |history| history.payload.samples.len()))
            .and_then(|existing| existing.checked_add(count)).ok_or("live recovery sample count overflow")?;
        if retained_samples > MAX_RECOVERY_SAMPLES_PER_SESSION || session.live_recovery.len() >= MAX_RECOVERY_BLOCKS_PER_SESSION {
            return Err(format!("live recovery budget exhausted for session {}", slice.capture_id));
        }
        session.live_recovery.try_reserve(1).map_err(|_| "cannot reserve live recovery slot")?;
        let bytes = count.checked_mul(std::mem::size_of::<f32>()).ok_or("live sample byte count overflow")?;
        let lease = budget.reserve(bytes)?;
        let mut samples = allocate_history_samples(count)?;
        let mut index = 0;
        for frame in slice.data.chunks_exact(input_channels) {
            for &channel in &session.channels {
                samples[index] = frame[channel];
                index += 1;
            }
        }
        let payload = Arc::new(HistoryPayload { samples, _lease: lease });
        staged.push(StagedLive {
            id: slice.capture_id,
            start: slice.sample_start,
            end: slice.sample_end,
            payload,
            source_pcm: slice.data,
        });
    }
    // All capacity and projections were reserved; these pushes cannot allocate.
    for item in &staged {
        let session = sessions.get_mut(&item.id).expect("planned writer session exists");
        session.live_recovery_samples += item.payload.samples.len();
        session.live_recovery.push_back(RetainedLive { start: item.start, end: item.end, payload: Arc::clone(&item.payload) });
    }
    let _ = plan.commit();
    Ok(staged)
}

fn confirm_durable_prefix(session: &mut Session, report: &WavReport, committed_frames: u64,
    retain_evidence: bool, retain_reserved_evidence: bool) -> bool {
    if !report.header_durable || report.error.is_some()
        || session.path.as_ref() != Some(&report.path)
        || report.expected_frames != session.expected_frames
        || report.received_frames > committed_frames
        || report.written_frames > committed_frames
        || report.durable_frames > committed_frames
        || report.durable_frames < session.durable_through
        || report.durable_frames > report.written_frames
        || report.written_frames > report.received_frames
        || report.received_frames > report.expected_frames {
        return false;
    }
    session.durable_through = report.durable_frames;
    #[cfg(windows)]
    let is_reserved = session.reserved_handoff.is_some();
    #[cfg(not(windows))]
    let is_reserved = false;
    if (retain_evidence && session_is_envelope(session)) || (retain_reserved_evidence && is_reserved) { return true; }
    if session.history_recovery.as_ref().is_some_and(|history| report.durable_frames >= history.frames) {
        session.history_recovery = None;
    }
    while session.live_recovery.front().is_some_and(|block| block.end <= report.durable_frames) {
        let block = session.live_recovery.pop_front().expect("front was present");
        session.live_recovery_samples -= block.payload.samples.len();
    }
    true
}

/// Owns sample-boundary bookkeeping. WAV creation, writing and syncing run on
/// independent writer threads through finite nonblocking queues.
pub struct CaptureEngine {
    coordinator: CaptureCoordinator,
    sample_rate: u32,
    input_channels: usize,
    writer_queue_capacity: usize,
    checkpoint_interval: Duration,
    factory: Arc<dyn SinkFactory>,
    writer_events_tx: mpsc::Sender<WriterEvent>,
    writer_events_rx: Receiver<WriterEvent>,
    sessions: BTreeMap<CaptureId, Session>,
    live_preview: Option<(CaptureId, LivePreviewSender)>,
    live_monitor: Option<(CaptureId, LiveMonitorSender, Instant)>,
    journal_identities: Vec<JournalIdentity>,
    events: Vec<CaptureEvent>,
    failure: Option<String>,
    finishing: bool,
    history_budget: Arc<HistoryBudget>,
    stream_generation: Option<u64>,
    source_quiescent_for_recovery: bool,
    /// A prepared v2 handoff became uncertain. Keep all v2 in-memory ledgers
    /// even if a later writer checkpoint appears durable; only a future
    /// version-aware reconciliation may release them.
    retain_candidate_evidence: bool,
    #[cfg(windows)]
    reserved_owner_marker: Arc<()>,
    #[cfg(windows)]
    reserved_unknown: Option<Arc<ReservedFactory>>,
    #[cfg(windows)]
    retain_reserved_history_evidence: bool,
    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    test_mixed_admission: Option<MixedAdmissionFixture>,
    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    test_unknown_failure_frame: Option<u64>,
}

impl CaptureEngine {
    fn journal_key(manifest: &CaptureManifest) -> Result<JournalLeaf, JournalReservationError> {
        let valid_id = |id: &str| !id.is_empty() && id.len() <= 128
            && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
        if !valid_id(&manifest.run_id) || !valid_id(&manifest.audio_data_id)
            || manifest.run_id.eq_ignore_ascii_case(&manifest.audio_data_id)
            || !manifest.wav_path.is_absolute() || manifest.wav_path.as_os_str().len() > 4096
            || manifest.wav_path.file_name().is_none_or(|leaf| leaf.is_empty() || leaf.len() > 255)
            || !valid_wav_suffix(&manifest.wav_path) {
            return Err(JournalReservationError::Invalid);
        }
        #[cfg(windows)]
        if validate_capture_path(&manifest.wav_path).is_err() {
            return Err(JournalReservationError::Invalid);
        }
        journal_leaf(&manifest.wav_path)
    }

    fn check_journal_identity(&self, manifest: &CaptureManifest, leaf: &JournalLeaf) -> Result<(), JournalReservationError> {
        for existing in &self.journal_identities {
            if existing.run_id.eq_ignore_ascii_case(&manifest.run_id)
                || existing.run_id.eq_ignore_ascii_case(&manifest.audio_data_id)
                || existing.audio_data_id.eq_ignore_ascii_case(&manifest.run_id)
                || existing.audio_data_id.eq_ignore_ascii_case(&manifest.audio_data_id)
                || journal_same_leaf(&existing.leaf, leaf)? {
                return Err(JournalReservationError::Conflict);
            }
        }
        if self.journal_identities.len() >= MAX_JOURNAL_IDENTITIES { return Err(JournalReservationError::Capacity); }
        Ok(())
    }

    fn reserve_journal_identity(&mut self, manifest: &CaptureManifest) -> Result<JournalPermit, JournalReservationError> {
        let leaf = Self::journal_key(manifest)?;
        self.reserve_journal_identity_with_leaf(manifest, leaf)
    }

    fn reserve_journal_identity_with_leaf(&mut self, manifest: &CaptureManifest, leaf: JournalLeaf) -> Result<JournalPermit, JournalReservationError> {
        self.check_journal_identity(manifest, &leaf)?;
        self.journal_identities.try_reserve(1).map_err(|_| JournalReservationError::Capacity)?;
        let permit = JournalPermit { index:self.journal_identities.len() };
        self.journal_identities.push(JournalIdentity { run_id:manifest.run_id.clone(),
            audio_data_id:manifest.audio_data_id.clone(), wav_path:manifest.wav_path.clone(), leaf, pending:true });
        Ok(permit)
    }

    fn consume_journal_permit(&mut self, permit: JournalPermit, manifest: &CaptureManifest) -> Result<(), String> {
        let entry = self.journal_identities.get_mut(permit.index).ok_or("journal reservation is missing")?;
        if !entry.pending || entry.run_id != manifest.run_id || entry.audio_data_id != manifest.audio_data_id
            || entry.wav_path != manifest.wav_path {
            return Err("journal reservation does not match this request".into());
        }
        entry.pending = false;
        Ok(())
    }

    /// Safe only within the same synchronous admission turn before any pin,
    /// owner or writer was created; callers leave uncertain entries in place.
    fn cancel_unsubmitted_journal_permit(&mut self, permit: JournalPermit) -> bool {
        if permit.index + 1 == self.journal_identities.len()
            && self.journal_identities.last().is_some_and(|entry| entry.pending) {
            self.journal_identities.pop();
            true
        } else { false }
    }

    pub fn new(
        sample_rate: u32,
        input_channels: usize,
        writer_queue_capacity: usize,
    ) -> Result<Self, String> {
        Self::with_factory(
            sample_rate,
            input_channels,
            writer_queue_capacity,
            Arc::new(FileFactory),
        )
    }

    fn with_factory(
        sample_rate: u32,
        input_channels: usize,
        writer_queue_capacity: usize,
        factory: Arc<dyn SinkFactory>,
    ) -> Result<Self, String> {
        if writer_queue_capacity == 0 {
            return Err("writer queue capacity must be positive".into());
        }
        let coordinator =
            CaptureCoordinator::new(sample_rate, input_channels).map_err(|e| e.to_string())?;
        let (writer_events_tx, writer_events_rx) = mpsc::channel();
        Ok(Self {
            coordinator,
            sample_rate,
            input_channels,
            writer_queue_capacity,
            checkpoint_interval: Duration::from_secs(2),
            factory,
            writer_events_tx,
            writer_events_rx,
            sessions: BTreeMap::new(),
            live_preview: None,
            live_monitor: None,
            journal_identities: Vec::new(),
            events: Vec::new(),
            failure: None,
            finishing: false,
            history_budget: Arc::new(HistoryBudget { limit: MAX_PROCESS_HISTORY_BYTES, used: AtomicUsize::new(0) }),
            stream_generation: None,
            source_quiescent_for_recovery: false,
            retain_candidate_evidence: false,
            #[cfg(windows)]
            reserved_owner_marker: Arc::new(()),
            #[cfg(windows)]
            reserved_unknown: None,
            #[cfg(windows)]
            retain_reserved_history_evidence: false,
            #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
            test_mixed_admission: None,
            #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
            test_unknown_failure_frame: None,
        })
    }

    #[cfg(windows)]
    fn attach_live_preview(&mut self, id: CaptureId, preview: LivePreviewSender) {
        if self.sessions.get(&id).is_some_and(|session| {
            preview.matches_source(self.sample_rate, &session.channels)
        }) {
            self.live_preview = Some((id, preview));
        }
    }

    #[cfg(windows)]
    fn attach_live_monitor(&mut self, id: CaptureId, monitor: LiveMonitorSender, clock: Instant) -> bool {
        if self.finishing || self.failure.is_some() || self.live_monitor.is_some()
            || self.coordinator.next_sample() != 0 || !self.sessions.contains_key(&id)
            || !monitor.matches_source(self.sample_rate, self.input_channels)
        {
            return false;
        }
        self.live_monitor = Some((id, monitor, clock));
        true
    }

    fn stop_live_monitor(&self) {
        if let Some((_, monitor, _)) = &self.live_monitor {
            monitor.stop();
        }
    }

    /// Capture this engine's identity/generation before preparing a reserved
    /// writer on a storage thread. Reopening or changing generation invalidates
    /// the resulting capability for any other engine or generation.
    #[cfg(windows)]
    pub fn reserved_capture_owner(&self) -> ReservedCaptureOwner {
        ReservedCaptureOwner { marker:Arc::clone(&self.reserved_owner_marker), stream_generation:self.stream_generation }
    }

    #[cfg(windows)]
    fn retain_unknown_reserved(&mut self, factory: &Arc<ReservedFactory>, message: &str) {
        self.retain_reserved_history_evidence = true;
        self.reserved_unknown = Some(Arc::clone(factory));
        self.fail_source(message.to_owned());
    }

    /// Set the maximum nominal interval between WAV checkpoints. Slow storage
    /// may delay a checkpoint; no filesystem operation runs in the callback.
    pub fn set_checkpoint_interval(&mut self, interval: Duration) -> Result<(), String> {
        if interval.is_zero() || !self.sessions.is_empty() {
            return Err(
                "checkpoint interval must be positive and set before sessions start".into(),
            );
        }
        self.checkpoint_interval = interval;
        Ok(())
    }

    /// Limit concurrent history and live recovery sample buffers for this
    /// engine. The process-wide cap is enforced separately. Ring storage,
    /// queue metadata and allocator overhead are not included in this budget.
    pub fn set_history_batch_limit(&mut self, bytes: usize) -> Result<(), String> {
        if !self.sessions.is_empty() || self.history_budget.used.load(Ordering::Acquire) != 0
            || bytes > MAX_PROCESS_HISTORY_BYTES {
            return Err("history batch limit must be set before sessions and fit the process cap".into());
        }
        self.history_budget = Arc::new(HistoryBudget { limit: bytes, used: AtomicUsize::new(0) });
        Ok(())
    }

    pub fn history_batch_bytes(&self) -> usize { self.history_budget.used.load(Ordering::Acquire) }

    pub fn set_recovery_sample_limit(&mut self, bytes: usize) -> Result<(), String> {
        self.set_history_batch_limit(bytes)
    }

    pub fn recovery_sample_bytes(&self) -> usize { self.history_batch_bytes() }

    /// The owner assigns a nonzero generation unique to this source reopening.
    pub fn set_stream_generation(&mut self, generation: u64) -> Result<(), String> {
        if generation == 0 || self.coordinator.next_sample() != 0 || !self.sessions.is_empty()
            || self.stream_generation.is_some() {
            return Err("stream generation must be set once before input and sessions".into());
        }
        self.stream_generation = Some(generation);
        Ok(())
    }

    /// Experimental library-only historical window. The caller must establish
    /// that the trigger/QPC candidates are unambiguous, physical timing is not
    /// approved, and `pin` exactly covers the required retained history. The
    /// source must have been bound with `set_stream_generation` before input or
    /// sessions; the ring and all input must belong to that same source. The
    /// caller must assign a generation unique across reopens. Never call from CPAL.
    pub fn request_history(
        &mut self,
        bounds: CaptureBounds,
        channels: Vec<usize>,
        directory: PathBuf,
        ring: &mut PretriggerRing,
        generation: u64,
        pin: Option<PinId>,
    ) -> Result<CaptureId, String> {
        self.request_history_inner(bounds, channels, directory, Arc::clone(&self.factory), None,
            ring, generation, pin, |sender, command| sender.try_send(command),
            |ring, pin| acknowledge_history_pin(ring, pin))
    }

    /// Same experimental handoff with a preassigned WAV and journal. The
    /// writer persists timing before touching the history seed's samples.
    pub fn request_journaled_history(
        &mut self,
        bounds: CaptureBounds,
        channels: Vec<usize>,
        directory: PathBuf,
        manifest: CaptureManifest,
        ring: &mut PretriggerRing,
        generation: u64,
        pin: Option<PinId>,
    ) -> Result<CaptureId, String> {
        self.request_journaled_history_reserved(bounds, channels, directory, manifest, ring, generation, pin, None)
    }

    fn request_journaled_history_reserved(
        &mut self,
        bounds: CaptureBounds,
        channels: Vec<usize>,
        directory: PathBuf,
        manifest: CaptureManifest,
        ring: &mut PretriggerRing,
        generation: u64,
        pin: Option<PinId>,
        permit: Option<JournalPermit>,
    ) -> Result<CaptureId, String> {
        if manifest.version != MANIFEST_VERSION {
            return Err("unsupported manifest version for single-window recording".into());
        }
        let source_channels = channels.iter().map(|&channel| u16::try_from(channel))
            .collect::<Result<Vec<_>, _>>().map_err(|_| "source channel index exceeds manifest limits")?;
        let safe_id = |value: &str| !value.is_empty() && value.len() <= 128
            && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
        if !safe_id(&manifest.run_id) || !safe_id(&manifest.audio_data_id)
            || !directory.is_absolute() || manifest.wav_path.parent() != Some(directory.as_path())
            || manifest.phase != ManifestPhase::Prepared || manifest.sample_rate != self.sample_rate
            || manifest.expected_frames != bounds.target_frames || manifest.source_channels != source_channels {
            return Err("capture manifest does not match the historical recording".into());
        }
        validate_recovery_manifest(&manifest)?;
        let permit = match permit {
            Some(permit) => permit,
            None => self.reserve_journal_identity(&manifest).map_err(reservation_message)?,
        };
        self.consume_journal_permit(permit, &manifest)?;
        let manifest_path = directory.join(format!("{}.capture.json", manifest.audio_data_id));
        let factory: Arc<dyn SinkFactory> = Arc::new(JournaledFactory { manifest, recovery_prevalidated:false });
        self.request_history_inner(bounds, channels, directory, factory, Some(manifest_path),
            ring, generation, pin, |sender, command| sender.try_send(command),
            |ring, pin| acknowledge_history_pin(ring, pin))
    }

    /// Experimental, explicitly requested envelope-only handoff. The plan is
    /// a software declaration, not proof of the physical trigger or input
    /// provenance. Production must bind it to a trusted source owner and a
    /// durable pre-trigger reservation; legacy v1 entry points remain closed
    /// to v2 and this method never commits business metadata.
    pub fn request_envelope_history(
        &mut self,
        bounds: CaptureBounds,
        channels: Vec<usize>,
        directory: PathBuf,
        manifest: CaptureManifest,
        plan: &CandidateCoverage,
        ring: &mut PretriggerRing,
        generation: u64,
        pin: Option<PinId>,
    ) -> Result<CaptureId, String> {
        self.request_envelope_history_reserved(bounds, channels, directory, manifest, plan, ring, generation, pin, None)
    }

    fn request_envelope_history_reserved(
        &mut self,
        bounds: CaptureBounds,
        channels: Vec<usize>,
        directory: PathBuf,
        manifest: CaptureManifest,
        plan: &CandidateCoverage,
        ring: &mut PretriggerRing,
        generation: u64,
        pin: Option<PinId>,
        permit: Option<JournalPermit>,
    ) -> Result<CaptureId, String> {
        let candidates = plan.candidates();
        let saved = plan.saved_range();
        let source_channels = channels.iter().map(|&channel| u16::try_from(channel))
            .collect::<Result<Vec<_>, _>>().map_err(|_| "source channel index exceeds manifest limits")?;
        if generation == 0 || candidates.trigger.generation != generation
            || candidates.sample_rate != self.sample_rate || manifest.version != CANDIDATE_MANIFEST_VERSION
            || manifest.phase != ManifestPhase::Prepared || manifest.sample_rate != self.sample_rate
            || manifest.expected_frames != plan.saved_frames() || manifest.source_channels != source_channels
            || !directory.is_absolute() || manifest.wav_path.parent() != Some(directory.as_path())
            || bounds.attach_sample != candidates.earliest || bounds.warmup_frames != plan.warmup_frames()
            || bounds.target_frames != plan.saved_frames() || bounds.retained_start != saved.start
            || bounds.retained_end != saved.end
            || bounds.timing_quality != crate::audio::TimingQuality::UnverifiedCaptureClock
            || manifest.candidate_coverage.as_ref() != Some(&StoredCandidateCoverage::from_plan(plan, None)) {
            return Err("candidate envelope, generation, manifest or sample bounds differ".into());
        }
        // Reject forged started manifests before creating a writer. Bounded
        // metadata is serialized exactly so signed zero and other snapshot
        // details are not silently equated by PartialEq.
        validate_recovery_manifest(&manifest)?;
        let expected = manifest.canonical_prepared()
            .and_then(|value| value.with_candidate_coverage(plan, None))
            .map_err(|error| format!("invalid candidate manifest: {error}"))?;
        #[cfg(test)] note_snapshot_serialization();
        if serde_json::to_vec(&expected).map_err(|error| error.to_string())?
            != serde_json::to_vec(&manifest).map_err(|error| error.to_string())? {
            return Err("candidate manifest is not in its original prepared state".into());
        }
        let permit = match permit {
            Some(permit) => permit,
            None => self.reserve_journal_identity(&manifest).map_err(reservation_message)?,
        };
        self.consume_journal_permit(permit, &manifest)?;
        let manifest_path = directory.join(format!("{}.capture.json", manifest.audio_data_id));
        let factory: Arc<dyn SinkFactory> = Arc::new(JournaledFactory { manifest, recovery_prevalidated:false });
        self.request_history_inner(bounds, channels, directory, factory, Some(manifest_path),
            ring, generation, pin, |sender, command| sender.try_send(command),
            |ring, pin| acknowledge_history_pin(ring, pin))
    }

    /// Private path for a manifest freshly derived from a worker-owned,
    /// prevalidated immutable template. Public caller-supplied v2 manifests
    /// always use the full bounded validation above.
    #[cfg(windows)]
    fn request_prepared_envelope_history(
        &mut self,
        bounds: CaptureBounds,
        channels: Vec<usize>,
        directory: PathBuf,
        manifest: CaptureManifest,
        plan: &CandidateCoverage,
        ring: &mut PretriggerRing,
        generation: u64,
        pin: Option<PinId>,
        permit: JournalPermit,
    ) -> Result<CaptureId, String> {
        let candidates = plan.candidates();
        let saved = plan.saved_range();
        if generation == 0 || candidates.trigger.generation != generation
            || candidates.sample_rate != self.sample_rate || manifest.version != CANDIDATE_MANIFEST_VERSION
            || manifest.phase != ManifestPhase::Prepared || manifest.sample_rate != self.sample_rate
            || manifest.expected_frames != plan.saved_frames()
            || !channels.iter().copied().eq(manifest.source_channels.iter().copied().map(usize::from))
            || !directory.is_absolute() || manifest.wav_path.parent() != Some(directory.as_path())
            || bounds.attach_sample != candidates.earliest || bounds.warmup_frames != plan.warmup_frames()
            || bounds.target_frames != plan.saved_frames() || bounds.retained_start != saved.start
            || bounds.retained_end != saved.end
            || bounds.timing_quality != crate::audio::TimingQuality::UnverifiedCaptureClock
            || manifest.candidate_coverage.as_ref() != Some(&StoredCandidateCoverage::from_plan(plan, None)) {
            return Err("prepared candidate envelope, generation or sample bounds differ".into());
        }
        self.consume_journal_permit(permit, &manifest)?;
        let manifest_path = directory.join(format!("{}.capture.json", manifest.audio_data_id));
        let factory: Arc<dyn SinkFactory> = Arc::new(JournaledFactory { manifest, recovery_prevalidated:true });
        self.request_history_inner(bounds, channels, directory, factory, Some(manifest_path),
            ring, generation, pin, |sender, command| sender.try_send(command),
            |ring, pin| acknowledge_history_pin(ring, pin))
    }

    /// A successful history admission must leave this exact owner registered
    /// at the unchanged shared input cursor, with its seed retained and a
    /// writer thread installed. It does not claim that the writer is durable.
    fn history_owner_ready(&self, id: CaptureId, bounds: CaptureBounds, generation: u64,
        cursor: u64, history_frames: u64) -> bool {
        if self.finishing || self.failure.is_some() || self.stream_generation != Some(generation)
            || self.coordinator.next_sample() != cursor { return false; }
        let Some(session) = self.sessions.get(&id) else { return false; };
        if session.failed || session.terminal || session.writer_thread.is_none()
            || session.stream_generation != Some(generation) { return false; }
        self.coordinator.snapshot(id).is_ok_and(|snapshot| snapshot.bounds == Some(bounds)
            && snapshot.retained_frames == history_frames && snapshot.target_frames == bounds.target_frames)
    }

    fn request_history_inner<A, K>(
        &mut self,
        bounds: CaptureBounds,
        channels: Vec<usize>,
        directory: PathBuf,
        factory: Arc<dyn SinkFactory>,
        manifest_path: Option<PathBuf>,
        ring: &mut PretriggerRing,
        generation: u64,
        pin: Option<PinId>,
        admit: A,
        acknowledge: K,
    ) -> Result<CaptureId, String>
    where
        A: FnOnce(&SyncSender<WriterCommand>, WriterCommand) -> Result<(), TrySendError<WriterCommand>>,
        K: FnOnce(&mut PretriggerRing, Option<PinId>) -> Result<(), String>,
    {
        self.poll_writers();
        if self.finishing || self.failure.is_some() { return Err("capture is not accepting new sessions".into()); }
        if generation != ring.generation() || ring.sample_rate() != self.sample_rate || ring.channels() != self.input_channels {
            return Err("history stream generation or format differs".into());
        }
        if self.stream_generation != Some(generation) {
            return Err("history generation is missing or differs from the configured source".into());
        }
        let cursor = self.coordinator.next_sample();
        if ring.retained_range().map_or(cursor != 0, |range| range.end != cursor) || ring.fault().is_some() {
            return Err("history and live input cursors differ or history faulted".into());
        }
        if channels.is_empty() || channels.len() > u16::MAX as usize
            || channels.iter().any(|&channel| channel >= self.input_channels) {
            return Err("selected input channels are invalid".into());
        }
        let mut unique = channels.clone();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() != channels.len() { return Err("selected channels contain duplicates".into()); }
        let recovery_identity = factory.recovery_identity()?;
        #[cfg(windows)]
        let reserved_handoff = factory.reserved_handoff();
        let envelope = recovery_identity.as_ref().is_some_and(|identity| identity.manifest.version == CANDIDATE_MANIFEST_VERSION);
        let handoff = self.coordinator.prepare_history_window(bounds).map_err(|error| error.to_string())?;
        let info = handoff.info();
        let history = info.history_range();
        match pin {
            Some(id) if !history.is_empty() && ring.pin_range(id).map_err(|e| format!("invalid history pin: {e:?}"))? == history => {}
            None if history.is_empty() => {}
            _ => return Err("history pin must cover exactly the required prefix".into()),
        }
        let count = usize::try_from(info.history_frames()).ok()
            .and_then(|frames| frames.checked_mul(channels.len()))
            .ok_or("history sample count overflow")?;
        let bytes = count.checked_mul(std::mem::size_of::<f32>()).ok_or("history byte count overflow")?;
        let lease = self.history_budget.reserve(bytes)?;
        let mut samples = allocate_history_samples(count)?;
        if let Some(pin) = pin {
            ring.copy_projected(pin, &channels, &mut samples).map_err(|error| format!("history projection failed: {error:?}"))?;
        }
        let payload = Arc::new(HistoryPayload { samples, _lease: lease });
        let spec = WavSpec { sample_rate: self.sample_rate, channels: channels.len() as u16,
            expected_frames: bounds.target_frames };
        let (sender, receiver) = mpsc::sync_channel(self.writer_queue_capacity);
        let id = info.capture_id;
        self.sessions.insert(id, Session {
            channels, expected_frames: bounds.target_frames, writer: sender.clone(), received_announced: false, pending_finish: None, finish_sent: None,
            terminal: false, path: None, manifest_path, timing_announced: true,
            recovery_report_pending: false, pending_data: VecDeque::new(), pending_samples: 0,
            failed: false, early_finalizing: false, writer_thread: None, writer_joined:false, writer_join_failed:false,
            history_recovery: (info.history_frames() != 0).then(|| RetainedHistory {
                bounds, frames: info.history_frames(), payload: Arc::clone(&payload) }),
            live_recovery: VecDeque::new(), live_recovery_samples: 0, durable_through: 0,
            stream_generation: Some(generation), recovery_identity,
            #[cfg(windows)] reserved_handoff,
        });
        let command = WriterCommand::HistorySeed { bounds, frames:info.history_frames(), payload,
            candidate_generation:envelope.then_some(generation) };
        let uncertain = {
            let admission = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handoff.try_handoff(|_| admit(&sender, command))
            }));
            match admission {
                Ok(Ok(_)) => false,
                Ok(Err((handoff, error))) => {
                    drop(handoff);
                    self.sessions.remove(&id);
                    if let Some(pin) = pin { let _ = ring.acknowledge_transfer(pin, TransferAcknowledgement::NotAccepted); }
                    return Err(match error { TrySendError::Full(_) => "history writer queue full", TrySendError::Disconnected(_) => "history writer disconnected" }.into());
                }
                Err(_) => true,
            }
        };
        let events = self.writer_events_tx.clone();
        let checkpoint_interval = self.checkpoint_interval;
        let writer = thread::Builder::new().name(format!("wav-writer-{id}")).spawn(move || {
            let panic_events = events.clone();
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_writer(id, directory, spec, factory, receiver, events, checkpoint_interval, false)
            })).is_err() {
                let _ = panic_events.send(WriterEvent::Failed { id, error: WavError {
                    path: None, message: "audio writer panicked".into() }, recovery_report_pending: false });
            }
        });
        match writer {
            Ok(writer) => self.sessions.get_mut(&id).unwrap().writer_thread = Some(writer),
            Err(error) => {
                if let Some(pin) = pin { let _ = ring.acknowledge_transfer(pin, TransferAcknowledgement::NotAccepted); }
                let session = self.sessions.get_mut(&id).unwrap();
                session.failed = true;
                session.terminal = true;
                let error = WavError { path: None, message: format!("cannot start history writer: {error}") };
                self.events.push(CaptureEvent::StoreFailed { id, error: error.clone() });
                self.fail_source(format!("audio storage failed for session {id}: {error}"));
                return Ok(id);
            }
        }
        if uncertain {
            let session = self.sessions.get_mut(&id).unwrap();
            session.failed = true;
            session.pending_finish = Some(SourceFinish::Partial);
            self.fail_source("history queue admission panicked; transfer outcome is unknown".into());
            return Ok(id);
        }
        // try_handoff returned normally, but check the installed owner and
        // boundary before surrendering the only ring protection. `Ok(id)`
        // elsewhere also covers failed/uncertain writer setup.
        if !self.history_owner_ready(id, bounds, generation, info.cursor_at_prepare, info.history_frames()) {
            let session = self.sessions.get_mut(&id).unwrap();
            session.failed = true;
            session.pending_finish = Some(SourceFinish::Partial);
            self.fail_source("history owner was not ready after admission".into());
            return Ok(id);
        }
        if let Err(error) = acknowledge(ring, pin) {
            let session = self.sessions.get_mut(&id).unwrap();
            session.failed = true;
            session.pending_finish = Some(SourceFinish::Partial);
            self.fail_source(format!("history queue accepted data but pin acknowledgement failed: {error}"));
            return Ok(id);
        }
        if info.history_frames() == bounds.target_frames {
            self.sessions.get_mut(&id).unwrap().received_announced = true;
            self.events.push(if envelope { CaptureEvent::EnvelopeReceived { id, frames:info.history_frames() } }
                else { CaptureEvent::AudioReceived { id, frames:info.history_frames() } });
        }
        Ok(id)
    }

    /// Register before accepting the next input block. `requested_at` must use
    /// the same monotonic origin as that block's timestamp.
    pub fn request(
        &mut self,
        duration: f64,
        requested_at: f64,
        channels: Vec<usize>,
        directory: PathBuf,
    ) -> Result<CaptureId, String> {
        self.request_with_factory(duration, CaptureStart::Trigger(requested_at), channels, directory, Arc::clone(&self.factory), None)
    }

    /// Production-oriented writer setup: the preassigned, absolute WAV path
    /// and metadata journal are created on the writer before its first sample.
    /// Completion still requires trigger validation and a database transaction.
    pub fn request_journaled(
        &mut self,
        duration: f64,
        requested_at: f64,
        channels: Vec<usize>,
        directory: PathBuf,
        manifest: CaptureManifest,
    ) -> Result<CaptureId, String> {
        if manifest.version != MANIFEST_VERSION {
            return Err("unsupported manifest version for single-window recording".into());
        }
        let expected_frames = frames_for_duration(self.sample_rate, duration).map_err(|error| error.to_string())?;
        let source_channels = channels.iter().map(|&channel| u16::try_from(channel))
            .collect::<Result<Vec<_>, _>>().map_err(|_| "source channel index exceeds manifest limits")?;
        let safe_id = |value: &str| !value.is_empty() && value.len() <= 128
            && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
        if !safe_id(&manifest.run_id) || !safe_id(&manifest.audio_data_id)
            || !directory.is_absolute() || manifest.wav_path.parent() != Some(directory.as_path())
            || manifest.phase != ManifestPhase::Prepared || manifest.sample_rate != self.sample_rate
            || manifest.expected_frames != expected_frames || manifest.source_channels != source_channels {
            return Err("capture manifest does not match the requested recording".into());
        }
        validate_recovery_manifest(&manifest)?;
        let permit = self.reserve_journal_identity(&manifest).map_err(reservation_message)?;
        self.consume_journal_permit(permit, &manifest)?;
        let manifest_path = directory.join(format!("{}.capture.json", manifest.audio_data_id));
        let factory: Arc<dyn SinkFactory> = Arc::new(JournaledFactory { manifest, recovery_prevalidated:false });
        self.request_with_factory(duration, CaptureStart::Trigger(requested_at), channels, directory, factory, Some(manifest_path))
    }

    /// Admit one ordinary single-window reserved writer already initialized on
    /// a storage thread. This performs no WAV/journal creation, database work
    /// or first journal sync. A known rejection returns the exact prepared
    /// writer; an uncertain handoff is retained separately and cannot retry.
    /// Thread creation and queue allocation still occur here, so this is not a
    /// real-time or production capture API.
    #[cfg(windows)]
    pub fn request_prepared_reserved(
        &mut self,
        duration: f64,
        requested_at: f64,
        channels: Vec<usize>,
        prepared: PreparedReservedCapture,
    ) -> Result<CaptureId, PreparedReservedRequestError> {
        self.request_prepared_reserved_with_start(duration, CaptureStart::Trigger(requested_at), channels, prepared)
    }

    #[cfg(windows)]
    fn request_prepared_reserved_with_start(
        &mut self,
        duration: f64,
        start: CaptureStart,
        channels: Vec<usize>,
        mut prepared: PreparedReservedCapture,
    ) -> Result<CaptureId, PreparedReservedRequestError> {
        let validation = (|| -> Result<PathBuf, String> {
            if !Arc::ptr_eq(&prepared.factory.owner.marker, &self.reserved_owner_marker)
                || prepared.factory.owner.stream_generation != self.stream_generation {
                return Err("prepared writer belongs to another engine or stream generation".into());
            }
            if self.finishing || self.failure.is_some() || !self.sessions.is_empty() {
                return Err("reserved single-window capture requires an available single-owner engine".into());
            }
            if !start.requested_at().is_finite() { return Err("capture timestamp must be finite".into()); }
            let manifest = &prepared.factory.identity.manifest;
            let expected_frames = frames_for_duration(self.sample_rate, duration).map_err(|error| error.to_string())?;
            if expected_frames == 0 || self.sample_rate != prepared.factory.spec.sample_rate
                || expected_frames != prepared.factory.spec.expected_frames
                || channels.is_empty() || channels.len() != usize::from(prepared.factory.spec.channels)
                || channels.iter().any(|&channel| channel >= self.input_channels)
                || channels.iter().enumerate().any(|(index, channel)| channels[..index].contains(channel))
                || manifest.source_channels.iter().copied().map(usize::from).ne(channels.iter().copied()) {
                return Err("prepared writer specification or selected channels differ".into());
            }
            let leaf = prepared.leaf.as_ref().ok_or("prepared identity was already consumed")?;
            self.check_journal_identity(manifest, leaf).map_err(reservation_message)?;
            self.journal_identities.try_reserve(1).map_err(|_| "cannot reserve capture identity")?;
            manifest.wav_path.parent().map(Path::to_owned).ok_or_else(|| "prepared WAV directory is missing".into())
        })();
        let directory = match validation {
            Ok(directory) => directory,
            Err(reason) => return Err(PreparedReservedRequestError::NotSubmitted { reason, prepared }),
        };

        let identity = &prepared.factory.identity;
        let permit = JournalPermit { index:self.journal_identities.len() };
        self.journal_identities.push(JournalIdentity { run_id:identity.run_id.clone(),
            audio_data_id:identity.audio_data_id.clone(), wav_path:identity.planned_wav_path.clone(),
            leaf:prepared.leaf.take().expect("prepared leaf validated"), pending:true });
        let factory: Arc<dyn SinkFactory> = prepared.factory.clone();
        let manifest_path = prepared.factory.manifest_path.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.request_with_factory(duration, start, channels, directory, factory, Some(manifest_path))
        }));
        match result {
            Ok(Ok(id)) => {
                if let Err(reason) = self.consume_journal_permit(permit, &prepared.factory.identity.manifest) {
                    self.retain_unknown_reserved(&prepared.factory, "reserved writer admission outcome is unknown");
                    return Err(PreparedReservedRequestError::OutcomeUnknown { reason, capture_id:Some(id),
                        recovery:UnknownReservedCapture { factory:prepared.factory } });
                }
                Ok(id)
            }
            Ok(Err(reason)) => {
                // An explicit rejection is retryable only if neither the
                // writer nor its pending identity left our ownership.
                let writer_held = Arc::get_mut(&mut prepared.factory)
                    .and_then(|factory| Arc::get_mut(&mut factory.handoff))
                    .and_then(|handoff| handoff.state.get_mut().ok())
                    .is_some_and(|state| matches!(state, ReservedHandoffState::Prepared(_)));
                let pending = permit.index + 1 == self.journal_identities.len()
                    && self.journal_identities.last().is_some_and(|entry| entry.pending);
                if writer_held && pending {
                    prepared.leaf = Some(self.journal_identities.pop().expect("pending entry checked").leaf);
                    return Err(PreparedReservedRequestError::NotSubmitted { reason, prepared });
                }
                self.retain_unknown_reserved(&prepared.factory, "reserved writer ownership became unknown");
                Err(PreparedReservedRequestError::OutcomeUnknown { reason, capture_id:None,
                    recovery:UnknownReservedCapture { factory:prepared.factory } })
            }
            Err(_) => {
                self.retain_unknown_reserved(&prepared.factory, "reserved writer admission panicked; outcome is unknown");
                Err(PreparedReservedRequestError::OutcomeUnknown { reason:"admission panicked".into(), capture_id:None,
                    recovery:UnknownReservedCapture { factory:prepared.factory } })
            }
        }
    }

    fn request_with_factory(
        &mut self,
        duration: f64,
        start: CaptureStart,
        channels: Vec<usize>,
        directory: PathBuf,
        factory: Arc<dyn SinkFactory>,
        manifest_path: Option<PathBuf>,
    ) -> Result<CaptureId, String> {
        self.poll_writers();
        if self.finishing || self.failure.is_some() {
            return Err("capture is not accepting new sessions".into());
        }
        if channels.is_empty()
            || channels.len() > u16::MAX as usize
            || channels
                .iter()
                .any(|&channel| channel >= self.input_channels)
        {
            return Err("selected input channels are invalid".into());
        }
        let mut unique = channels.clone();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() != channels.len() {
            return Err("selected channels contain duplicates".into());
        }
        let expected_frames =
            frames_for_duration(self.sample_rate, duration).map_err(|e| e.to_string())?;
        if expected_frames == 0 {
            return Err("recording duration must be positive".into());
        }
        let recovery_identity = factory.recovery_identity()?;
        #[cfg(windows)]
        let reserved_handoff = factory.reserved_handoff();
        let id = self
            .coordinator
            .request_with_start(duration, start)
            .map_err(|e| e.to_string())?;
        let spec = WavSpec {
            sample_rate: self.sample_rate,
            channels: channels.len() as u16,
            expected_frames,
        };
        let (sender, receiver) = mpsc::sync_channel(self.writer_queue_capacity);
        let events = self.writer_events_tx.clone();
        let checkpoint_interval = self.checkpoint_interval;
        let writer_thread = match thread::Builder::new()
            .name(format!("wav-writer-{id}"))
            .spawn(move || {
                let panic_events = events.clone();
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_writer(
                        id,
                        directory,
                        spec,
                        factory,
                        receiver,
                        events,
                        checkpoint_interval,
                        true,
                    )
                }))
                .is_err()
                {
                    let _ = panic_events.send(WriterEvent::Failed {
                        id,
                        error: WavError {
                            path: None,
                            message: "audio writer panicked".into(),
                        },
                        recovery_report_pending: false,
                    });
                }
            }) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = self.coordinator.release(id);
                return Err(format!("cannot start audio writer: {error}"));
            }
        };
        self.sessions.insert(
            id,
            Session {
                channels,
                expected_frames,
                writer: sender,
                received_announced: false,
                pending_finish: None,
                finish_sent: None,
                terminal: false,
                path: None,
                manifest_path,
                timing_announced: false,
                recovery_report_pending: false,
                pending_data: VecDeque::new(),
                pending_samples: 0,
                failed: false,
                early_finalizing: false,
                writer_thread: Some(writer_thread),
                writer_joined: false,
                writer_join_failed: false,
                history_recovery: None,
                live_recovery: VecDeque::new(),
                live_recovery_samples: 0,
                durable_through: 0,
                stream_generation: self.stream_generation,
                recovery_identity,
                #[cfg(windows)] reserved_handoff,
            },
        );
        Ok(id)
    }

    /// Compatibility wrapper for synthetic callers. Errors are reduced to a
    /// string and do not indicate whether the shared cursor committed. A
    /// caller cannot safely release the source block on error based on this
    /// API; production input must use `accept_with_status` or CpalCaptureWorker.
    pub fn accept(&mut self, block: AudioBlock<'_>) -> Result<(), String> {
        self.accept_inner(block, false).map_err(|error| error.reason)
    }

    /// Ownership-aware ingest. On `committed=false` the caller must keep the
    /// original audio alive; on `committed=true` every owner has an accounted
    /// recovery copy even if a writer queue subsequently failed.
    pub fn accept_with_status(&mut self, block: AudioBlock<'_>) -> Result<(), CaptureInputError> {
        self.accept_inner(block, false)
    }

    /// After a source fault, queued blocks can still be preserved in their
    /// callback order as an explicitly partial recording. Device continuity
    /// around the fault is not asserted, and a failed writer is never retried.
    #[cfg(test)]
    fn accept_partial(&mut self, block: AudioBlock<'_>) -> Result<(), String> {
        self.accept_inner(block, true).map_err(|error| error.reason)
    }

    fn accept_inner(
        &mut self,
        block: AudioBlock<'_>,
        allow_failed_source: bool,
    ) -> Result<(), CaptureInputError> {
        self.poll_writers();
        if self.finishing {
            return Err(CaptureInputError { reason: "capture is already finalizing".into(), committed: false });
        }
        if !allow_failed_source && self.failure.is_some() {
            return Err(CaptureInputError { reason: self.failure.clone().unwrap_or_else(|| "audio writer failed".into()), committed: false });
        }
        let callback_time = block.callback_monotonic_seconds;
        let retained = match stage_live_block(&mut self.coordinator, &mut self.sessions,
            &self.history_budget, self.input_channels, block, allow_failed_source) {
            Ok(value) => value,
            Err(error) => {
                let reason = error;
                self.fail_source(reason.clone());
                return Err(CaptureInputError { reason, committed: false });
            }
        };
        let mut pending_failure = None;
        // The journal receives the resolved source clock before any samples.
        // The writer can sync this metadata without blocking the input callback.
        for (&id, session) in &mut self.sessions {
            if session.manifest_path.is_none() || session.timing_announced || session.failed || session.terminal {
                continue;
            }
            let Some(bounds) = self.coordinator.snapshot(id).map_err(|error| CaptureInputError { reason:error.to_string(), committed:true })?.bounds else { continue };
            let command = WriterCommand::Timing(bounds);
            if session.pending_data.is_empty() {
                match session.writer.try_send(command) {
                    Ok(()) => session.timing_announced = true,
                    Err(TrySendError::Full(command)) => {
                        if session.pending_data.try_reserve(1).is_err() {
                            session.failed = true;
                            pending_failure.get_or_insert_with(|| format!("cannot retain timing command for session {id}"));
                            continue;
                        }
                        session.pending_data.push_back(command);
                        session.timing_announced = true;
                        pending_failure.get_or_insert_with(|| format!("audio writer queue full for session {id}"));
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        session.failed = true;
                        pending_failure.get_or_insert_with(|| format!("audio writer stopped for session {id}"));
                    }
                }
            } else {
                if session.pending_data.try_reserve(1).is_err() {
                    session.failed = true;
                    pending_failure.get_or_insert_with(|| format!("cannot retain timing command for session {id}"));
                    continue;
                }
                session.pending_data.push_back(command);
                session.timing_announced = true;
                pending_failure.get_or_insert_with(|| format!("audio writer queue full for session {id}"));
            }
        }
        for slice in retained {
            #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
            let inject_pending_failure = self.test_mixed_admission.as_mut().is_some_and(|fixture| {
                std::mem::take(&mut fixture.inject_next_data_reservation_failure)
            });
            let Some(session) = self.sessions.get_mut(&slice.id) else {
                let reason = "retained block has no writer session".to_owned();
                self.fail_source(reason.clone());
                return Err(CaptureInputError { reason, committed:true });
            };
            if session.failed || session.terminal {
                continue;
            }
            let frames = slice.end - slice.start;
            let sample_count = slice.payload.samples.len();
            let command = WriterCommand::Data {
                start: slice.start,
                frames,
                payload: slice.payload,
            };
            let pending = if session.pending_data.is_empty() {
                // Fixture-only Full emulates writer backpressure, but the
                // command then enters the exact normal pending-data branch.
                #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
                let admission = if inject_pending_failure {
                    Err(TrySendError::Full(command))
                } else {
                    session.writer.try_send(command)
                };
                #[cfg(not(all(windows, debug_assertions, feature = "capture-test-faults")))]
                let admission = session.writer.try_send(command);
                match admission {
                    Ok(()) => None,
                    Err(TrySendError::Full(command)) => Some(command),
                    Err(TrySendError::Disconnected(_)) => {
                        session.failed = true;
                        pending_failure.get_or_insert_with(|| {
                            format!("audio writer stopped for session {}", slice.id)
                        });
                        continue;
                    }
                }
            } else {
                Some(command)
            };
            if let Some(command) = pending {
                if session.pending_samples.saturating_add(sample_count)
                    > MAX_RECOVERY_SAMPLES_PER_SESSION
                {
                    session.failed = true;
                    pending_failure.get_or_insert_with(|| {
                        format!(
                            "audio recovery buffer full for session {}",
                            slice.id
                        )
                    });
                    continue;
                }
                #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
                let reservation_failed = inject_pending_failure || session.pending_data.try_reserve(1).is_err();
                #[cfg(not(all(windows, debug_assertions, feature = "capture-test-faults")))]
                let reservation_failed = session.pending_data.try_reserve(1).is_err();
                if reservation_failed {
                    session.failed = true;
                    pending_failure.get_or_insert_with(|| format!("cannot retain pending writer command for session {}", slice.id));
                    continue;
                }
                session.pending_samples += sample_count;
                session.pending_data.push_back(command);
                pending_failure.get_or_insert_with(|| {
                    format!("audio writer queue full for session {}", slice.id)
                });
            } else if !allow_failed_source {
                if let Some((_, monitor, clock)) = self.live_monitor.as_mut().filter(|(id, _, _)| *id == slice.id) {
                    let observed_at = Duration::try_from_secs_f64(callback_time).ok()
                        .and_then(|offset| clock.checked_add(offset));
                    if let Some(observed_at) = observed_at {
                        // The source view ends with this accept call. The tap
                        // copies one physical lane only after writer admission.
                        monitor.publish(slice.start, observed_at, slice.source_pcm);
                    }
                }
                if let Some((_, preview)) = self.live_preview.as_mut().filter(|(id, _)| *id == slice.id) {
                    // The WAV queue already owns the projected block. Borrow
                    // the existing ledger copy for preview, without retaining
                    // the recorder's Arc or extending its budget lifetime.
                    if let Some(block) = session.live_recovery.back()
                        .filter(|block| block.start == slice.start && block.end == slice.end) {
                        preview.publish(block.start, &block.payload.samples);
                    }
                }
            }
            if !session.received_announced
                && self
                    .coordinator
                    .snapshot(slice.id)
                    .map_err(|e| CaptureInputError { reason:e.to_string(), committed:true })?
                    .complete
            {
                session.received_announced = true;
                let event = match (session_is_envelope(session), allow_failed_source) {
                    (true, true) => CaptureEvent::EnvelopePartialReceived { id:slice.id, frames:slice.end },
                    (true, false) => CaptureEvent::EnvelopeReceived { id:slice.id, frames:slice.end },
                    (false, true) => CaptureEvent::PartialReceived { id:slice.id, frames:slice.end },
                    (false, false) => CaptureEvent::AudioReceived { id:slice.id, frames:slice.end },
                };
                self.events.push(event);
            }
        }
        if let Some(reason) = pending_failure {
            self.fail_source(reason.clone());
            if !allow_failed_source {
                return Err(CaptureInputError { reason, committed:true });
            }
        }
        Ok(())
    }

    pub fn all_received(&self) -> bool {
        !self.sessions.is_empty()
            && self.sessions.iter().all(|(&id, session)| {
                !session.failed
                    && self
                        .coordinator
                        .snapshot(id)
                        .is_ok_and(|snapshot| snapshot.complete)
            })
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// The actor must inspect timing quality before claiming a trigger-aligned
    /// test. WAV durability by itself says nothing about trigger accuracy.
    pub fn snapshot(&self, id: CaptureId) -> Result<CaptureSnapshot, String> {
        if self.sessions.get(&id).is_some_and(session_is_envelope) {
            return Err("candidate envelope requires envelope_snapshot".into());
        }
        self.coordinator.snapshot(id).map_err(|error| error.to_string())
    }

    pub fn envelope_snapshot(&self, id: CaptureId) -> Result<EnvelopeSnapshot, String> {
        let session = self.sessions.get(&id).ok_or("unknown capture session")?;
        let coverage = session.recovery_identity.as_ref()
            .filter(|identity| identity.manifest.version == CANDIDATE_MANIFEST_VERSION)
            .and_then(|identity| identity.manifest.candidate_coverage.clone())
            .ok_or("capture session is not a candidate envelope")?;
        let snapshot = self.coordinator.snapshot(id).map_err(|error| error.to_string())?;
        Ok(EnvelopeSnapshot { id, coverage, received_frames:snapshot.retained_frames,
            received_envelope:snapshot.complete })
    }

    /// Release an individually completed session while keeping the source
    /// open. The caller must first take its events and durably retain any
    /// business state; a terminal event alone does not mean the thread exited.
    /// The returned `complete` only describes received frames, not file
    /// durability or a successful business result.
    pub fn retire(&mut self, id: CaptureId) -> Result<CaptureSnapshot, String> {
        if self.sessions.get(&id).is_some_and(session_is_envelope) {
            return Err("candidate envelope requires retire_envelope".into());
        }
        self.retire_inner(id)
    }

    pub fn retire_envelope(&mut self, id: CaptureId) -> Result<EnvelopeSnapshot, String> {
        let snapshot = self.envelope_snapshot(id)?;
        self.retire_inner(id)?;
        Ok(snapshot)
    }

    /// Take the stopped reserved writer's still-held WAV and journal exactly
    /// once. `None` means its writer has not yet exited. A partial/failed
    /// owner is returned for recovery but cannot approve or commit a window.
    /// The returned owner, not a file path, must remain alive until reconciled.
    #[cfg(windows)]
    pub fn take_reserved_finalizer(&mut self, id: CaptureId)
        -> Result<Option<crate::journaled_wav::ReservedCaptureFinalizer>, String> {
        self.poll_writers();
        if self.reserved_unknown.is_some() { return Err("reserved writer outcome remains unknown".into()); }
        let producer_closed = self.finishing && self.sessions.len() == 1 && self.coordinator.owner_count() == 1;
        let session = self.sessions.get(&id).ok_or("unknown capture session")?;
        let handoff = session.reserved_handoff.as_ref().ok_or("capture has no reserved writer")?;
        if !session.terminal || session.writer_thread.is_some() || session.recovery_report_pending {
            return Ok(None);
        }
        if session.writer_join_failed { return Err("reserved writer thread join failed".into()); }
        if !reserved_writer_custody_clear(handoff) {
            reconcile_reserved_writer_custody(session, producer_closed)?;
        }
        let complete = self.coordinator.snapshot(id).ok().filter(|snapshot| {
            !session.failed && session.finish_sent == Some(FinishMode::Complete)
                && snapshot.complete && snapshot.target_frames == session.expected_frames
        });
        let fresh_source = complete.as_ref().and_then(|snapshot| {
            let bounds = snapshot.bounds?;
            let generation = session.stream_generation?;
            (bounds.timing_quality == crate::audio::TimingQuality::FreshSourceStart
                && bounds.attach_sample == 0).then_some(FreshSourceCompletion { generation, bounds })
        });
        let mut state = handoff.state.lock().map_err(|_| "reserved finalizer state is unknown")?;
        let previous = std::mem::replace(&mut *state, ReservedHandoffState::Taken);
        let mut finalizer = match previous {
            ReservedHandoffState::Ready(finalizer) => finalizer,
            ReservedHandoffState::Prepared(writer) => crate::journaled_wav::ReservedCaptureFinalizer::from_writer(writer),
            other => {
                *state = other;
                return Err("reserved finalizer was already taken or its ownership is unknown".into());
            }
        };
        finalizer.set_engine_completion(complete.is_some(), fresh_source);
        Ok(Some(finalizer))
    }

    fn retire_inner(&mut self, id: CaptureId) -> Result<CaptureSnapshot, String> {
        #[cfg(windows)]
        if self.reserved_unknown.is_some() { return Err("reserved writer outcome remains unknown".into()); }
        self.poll_writers();
        let session = self.sessions.get(&id).ok_or("unknown capture session")?;
        #[cfg(windows)]
        if let Some(handoff) = &session.reserved_handoff {
            if !reserved_writer_custody_clear(handoff) {
                return Err("reserved writer retains unresolved active or queued commands".into());
            }
            let state = handoff.state.lock().map_err(|_| "reserved finalizer state is unknown")?;
            if !matches!(*state, ReservedHandoffState::Taken) {
                return Err("reserved finalizer must be taken before retirement".into());
            }
        }
        if !session.terminal || session.writer_thread.is_some() || session.recovery_report_pending {
            return Err("capture writer has not fully exited".into());
        }
        if session.history_recovery.is_some() {
            return Err("unsaved history recovery must be persisted before retirement".into());
        }
        if !session.live_recovery.is_empty() {
            return Err("unsaved live recovery must be persisted before retirement".into());
        }
        if !self.finishing && !self.coordinator.snapshot(id).map_err(|error| error.to_string())?.complete {
            return Err("an incomplete session cannot retire before source finalization".into());
        }
        if self.events.iter().any(|event| event.capture_id() == Some(id)) {
            return Err("capture events must be taken before retirement".into());
        }
        let snapshot = self.coordinator.release(id).map_err(|error| error.to_string())?;
        self.sessions.remove(&id);
        Ok(snapshot)
    }

    /// Inspect an unsaved history prefix only after its writer has stopped.
    /// This immutable handle shares the same accounted allocation; callers must
    /// save it to an independent recovery destination, never retry a failed
    /// append against the original WAV whose partial writes may be unknown.
    pub fn history_recovery(&mut self, id: CaptureId) -> Result<HistoryRecovery, String> {
        self.poll_writers();
        let session = self.sessions.get(&id).ok_or("unknown capture session")?;
        if session_is_envelope(session) { return Err("candidate envelope requires version-aware recovery".into()); }
        if !session.terminal || session.writer_thread.is_some() || session.recovery_report_pending {
            return Err("capture writer has not fully exited".into());
        }
        let history = session.history_recovery.as_ref().ok_or("no unsaved history recovery")?;
        Ok(HistoryRecovery { capture_id: id, bounds: history.bounds, frames: history.frames,
            channels: session.channels.clone(), metadata: self.recovery_metadata(id, session), payload: Arc::clone(&history.payload) })
    }

    /// Call only after the complete recovery buffer and identifying metadata
    /// have been durably stored elsewhere. The coordinator cannot verify an
    /// external destination; a false acknowledgement can lose data.
    pub(crate) fn acknowledge_history_recovery_persisted(&mut self, id: CaptureId) -> Result<(), String> {
        #[cfg(windows)]
        if self.retain_reserved_history_evidence { return Err("reserved history outcome requires recovery".into()); }
        self.poll_writers();
        let session = self.sessions.get_mut(&id).ok_or("unknown capture session")?;
        if session_is_envelope(session) { return Err("candidate envelope requires version-aware recovery".into()); }
        if !session.terminal || session.writer_thread.is_some() || session.recovery_report_pending {
            return Err("capture writer has not fully exited".into());
        }
        session.history_recovery.take().ok_or("no unsaved history recovery")?;
        Ok(())
    }

    fn recovery_metadata(&self, id: CaptureId, session: &Session) -> RecoveryMetadata {
        let request = self.coordinator.request_spec(id).ok();
        RecoveryMetadata {
            sample_rate: self.sample_rate,
            stream_generation: session.stream_generation,
            run_id: session.recovery_identity.as_ref().map(|identity| identity.run_id.clone()),
            audio_data_id: session.recovery_identity.as_ref().map(|identity| identity.audio_data_id.clone()),
            planned_wav_path: session.recovery_identity.as_ref().map(|identity| identity.planned_wav_path.clone()),
            actual_wav_path: session.path.clone(), channels: session.channels.clone(),
            bounds: self.coordinator.snapshot(id).ok().and_then(|snapshot| snapshot.bounds),
            requested_monotonic_seconds: request.map(|value| value.requested_monotonic_seconds),
            warmup_frames: request.map(|value| value.warmup_frames),
            target_frames: request.map(|value| value.target_frames),
            durable_frames: session.durable_through,
            manifest_snapshot: session.recovery_identity.as_ref().map(|identity| identity.manifest.clone()),
        }
    }

    /// Return unsynchronized live blocks after the source has been finalized
    /// and this writer has exited. Blocks retain their session-relative frame
    /// ranges, including any overlap with the last durable checkpoint.
    pub fn live_recovery(&mut self, id: CaptureId) -> Result<LiveRecovery, String> {
        self.poll_writers();
        if !self.finishing && !self.source_quiescent_for_recovery { return Err("source must be stopped before live recovery".into()); }
        let session = self.sessions.get(&id).ok_or("unknown capture session")?;
        if session_is_envelope(session) { return Err("candidate envelope requires version-aware recovery".into()); }
        if !session.terminal || session.writer_thread.is_some() || session.recovery_report_pending {
            return Err("capture writer has not fully exited".into());
        }
        if session.live_recovery.is_empty() { return Err("no unsaved live recovery".into()); }
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(session.live_recovery.len()).map_err(|_| "cannot allocate recovery descriptors")?;
        for block in &session.live_recovery {
            blocks.push(LiveRecoveryBlock { start: block.start, end: block.end, payload: Arc::clone(&block.payload) });
        }
        Ok(LiveRecovery { capture_id: id, metadata: self.recovery_metadata(id, session), blocks })
    }

    /// Acknowledge a complete contiguous ledger prefix only after those blocks
    /// and identifying metadata have been durably stored elsewhere. Later
    /// blocks appended after a recovery snapshot are never implicitly cleared.
    pub(crate) fn acknowledge_live_recovery_persisted(&mut self, id: CaptureId, through: u64) -> Result<(), String> {
        #[cfg(windows)]
        if self.retain_reserved_history_evidence { return Err("reserved history outcome requires recovery".into()); }
        self.poll_writers();
        if !self.finishing && !self.source_quiescent_for_recovery { return Err("source must be stopped before live recovery".into()); }
        let session = self.sessions.get_mut(&id).ok_or("unknown capture session")?;
        if session_is_envelope(session) { return Err("candidate envelope requires version-aware recovery".into()); }
        if !session.terminal || session.writer_thread.is_some() || session.recovery_report_pending {
            return Err("capture writer has not fully exited".into());
        }
        if session.live_recovery.is_empty() { return Err("no unsaved live recovery".into()); }
        let mut previous = None;
        let mut count = 0;
        let mut matched = false;
        for block in &session.live_recovery {
            if previous.is_some_and(|end| end != block.start) { return Err("live recovery blocks are not contiguous".into()); }
            previous = Some(block.end);
            count += 1;
            if block.end == through { matched = true; break; }
            if block.end > through { break; }
        }
        if !matched { return Err("recovery acknowledgement must end at a retained block boundary".into()); }
        for _ in 0..count {
            let block = session.live_recovery.pop_front().expect("checked recovery prefix");
            session.live_recovery_samples -= block.payload.samples.len();
        }
        Ok(())
    }

    /// The cutoff is an absolute count of fixed-WASAPI frames checked by CPAL
    /// and successfully released to the host. It must not be inferred from
    /// sample counts for ASIO or a backend without the patched guarantee.
    fn certify_wasapi_prefix(&mut self, clean_through: u64) {
        self.poll_writers();
        if self.finishing || self.failure.is_some() {
            return;
        }
        for (&id, session) in &mut self.sessions {
            if session.failed
                || session.terminal
                || session.early_finalizing
                || !session.pending_data.is_empty()
            {
                continue;
            }
            let Ok(snapshot) = self.coordinator.snapshot(id) else {
                continue;
            };
            let Some(bounds) = snapshot.bounds else {
                continue;
            };
            if snapshot.complete && bounds.retained_end <= clean_through {
                session.early_finalizing = true;
                session.pending_finish = Some(SourceFinish::Complete);
            }
        }
        self.poll_writers();
    }

    pub fn fail_source(&mut self, reason: String) {
        self.stop_live_monitor();
        if self.failure.is_none() {
            self.events.push(CaptureEvent::SourceFailed {
                reason: reason.clone(),
            });
            self.failure = Some(reason);
        }
    }

    /// Only call once acquisition has stopped, callbacks have retired and the
    /// source queue is drained. `source_clean` must be false for a manual stop,
    /// device fault, unconfirmed close, or any unknown continuity condition.
    pub fn finish(&mut self, source_clean: bool) {
        self.finish_from_source(if source_clean { SourceFinish::Complete } else { SourceFinish::Partial });
    }

    fn finish_from_source(&mut self, finish: SourceFinish) {
        self.stop_live_monitor();
        if self.finishing {
            return;
        }
        self.finishing = true;
        self.coordinator.close_requests();
        for (&id, session) in &mut self.sessions {
            if session.early_finalizing {
                continue;
            }
            let finish = if self.failure.is_some() || session.failed
                || (finish == SourceFinish::Complete
                    && !self.coordinator.freeze(id).is_ok_and(|snapshot| snapshot.complete)) {
                SourceFinish::Partial
            } else {
                finish
            };
            session.pending_finish = Some(finish);
        }
        self.poll_writers();
    }

    /// Progress finalization without waiting for a slow writer. Call repeatedly
    /// until `settled()`; drain events after each call.
    pub fn poll_writers(&mut self) {
        let retain_candidate_evidence = self.retain_candidate_evidence;
        #[cfg(windows)]
        let retain_reserved_evidence = self.retain_reserved_history_evidence;
        #[cfg(not(windows))]
        let retain_reserved_evidence = false;
        while let Ok(event) = self.writer_events_rx.try_recv() {
            match event {
                WriterEvent::Created { id, path } => {
                    if let Some(session) = self.sessions.get_mut(&id) {
                        session.path = Some(path);
                    }
                }
                WriterEvent::DurableProgress { id, report } => {
                    let frames = report.durable_frames;
                    let committed = self.coordinator.snapshot(id).ok().map(|snapshot| snapshot.retained_frames);
                    let valid = self.sessions.get_mut(&id).is_some_and(|session| {
                        !session.failed && report.outcome == WavOutcome::Recording
                            && committed.is_some_and(|frames| confirm_durable_prefix(session, &report, frames, retain_candidate_evidence, retain_reserved_evidence))
                    });
                    if !valid {
                        if let Some(session) = self.sessions.get_mut(&id) { session.failed = true; }
                        let error = WavError { path: Some(report.path), message: "invalid or nonmonotonic durable checkpoint".into() };
                        self.events.push(CaptureEvent::StoreFailed { id, error: error.clone() });
                        self.fail_source(format!("audio storage failed for session {id}: {error}"));
                        continue;
                    }
                    match self.sessions.get(&id) {
                        Some(session) if session_is_envelope(session) => {
                            if let Some(manifest_path) = session.manifest_path.clone() {
                                self.events.push(CaptureEvent::EnvelopeProgress { id, frames, manifest_path });
                            } else {
                                self.fail_source("candidate envelope is missing its manifest path".into());
                            }
                        }
                        Some(session) => match session.manifest_path.clone() {
                            Some(manifest_path) => self.events.push(CaptureEvent::JournaledProgress { id, frames, manifest_path }),
                            None => self.events.push(CaptureEvent::DurableProgress { id, frames }),
                        },
                        None => self.fail_source("durable checkpoint has no capture owner".into()),
                    }
                }
                WriterEvent::Failed {
                    id,
                    mut error,
                    recovery_report_pending,
                } => {
                    if let Some(session) = self.sessions.get_mut(&id) {
                        if error.path.is_none() {
                            error.path = session.path.clone();
                        }
                        session.recovery_report_pending = recovery_report_pending;
                        session.failed = true;
                        session.pending_data.clear();
                        session.pending_samples = 0;
                    }
                    self.events.push(CaptureEvent::StoreFailed {
                        id,
                        error: error.clone(),
                    });
                    if !recovery_report_pending {
                        if let Some(session) = self.sessions.get_mut(&id) {
                            session.terminal = true;
                        }
                    }
                    self.fail_source(format!("audio storage failed for session {id}: {error}"));
                }
                WriterEvent::Finished { id, mut report, envelope } => {
                    let snapshot = self.coordinator.snapshot(id).ok();
                    let committed = snapshot.as_ref().map(|snapshot| snapshot.retained_frames);
                    let (early, manifest_path, previously_failed, is_envelope) = if let Some(session) = self.sessions.get_mut(&id) {
                        session.terminal = true;
                        session.recovery_report_pending = false;
                        let is_envelope = session_is_envelope(session);
                        if report.outcome == WavOutcome::Complete {
                            let valid_envelope = envelope.as_ref().is_some_and(|saved|
                                saved.envelope_durable && !saved.audio_complete && saved.failure.is_none()
                                    && saved.published_phase == ManifestPhase::EnvelopeDurable
                                    && Some(&saved.manifest_path) == session.manifest_path.as_ref()
                                    && saved.wav == report);
                            if (is_envelope && !valid_envelope) || (!is_envelope && envelope.is_some()) {
                                report.outcome = WavOutcome::Partial;
                                report.error.get_or_insert_with(|| "writer terminal does not match its capture kind".into());
                            }
                        }
                        if report.outcome == WavOutcome::Complete && (session.finish_sent != Some(FinishMode::Complete)
                            || !snapshot.as_ref().is_some_and(|snapshot| snapshot.complete && snapshot.target_frames == session.expected_frames)
                            || report.received_frames != session.expected_frames
                            || report.written_frames != session.expected_frames
                            || report.durable_frames != session.expected_frames) {
                            report.outcome = WavOutcome::Partial;
                            report.error.get_or_insert_with(|| "complete report lacks a complete accepted and durable window".into());
                        }
                        if !session.failed && report.error.is_none() && (!matches!(report.outcome, WavOutcome::Complete | WavOutcome::Partial)
                            || !committed.is_some_and(|frames| confirm_durable_prefix(session, &report, frames, retain_candidate_evidence, retain_reserved_evidence))) {
                            report.outcome = WavOutcome::Partial;
                            report.error = Some("invalid or nonmonotonic final persistence report".into());
                        }
                        (session.early_finalizing, session.manifest_path.clone(), session.failed, is_envelope)
                    } else {
                        (false, None, false, false)
                    };
                    if previously_failed && report.outcome == WavOutcome::Complete {
                        report.outcome = WavOutcome::Partial;
                        if report.error.is_none() {
                            report.error = Some("session previously encountered a storage or protocol failure".into());
                        }
                    }
                    if let Some(reason) = report.error.clone() {
                        // Final sync/journal errors must never be hidden behind
                        // a settled partial event or a complete WAV outcome.
                        report.outcome = WavOutcome::Partial;
                        if !previously_failed {
                            if let Some(session) = self.sessions.get_mut(&id) { session.failed = true; }
                            let message = if let Some(path) = &manifest_path {
                                format!("{reason}; capture manifest: {}", path.display())
                            } else { reason };
                            let error = WavError { path: Some(report.path.clone()), message };
                            self.events.push(CaptureEvent::StoreFailed { id, error: error.clone() });
                            self.fail_source(format!("audio storage failed for session {id}: {error}"));
                        }
                    }
                    if is_envelope {
                        if report.outcome == WavOutcome::Complete {
                            // Checked above: only the matching synced v2 report
                            // can produce this non-business completion event.
                            self.events.push(CaptureEvent::EnvelopeDurable { id, report:envelope.expect("validated envelope report"), early });
                        } else if let Some(manifest_path) = manifest_path {
                            self.events.push(CaptureEvent::EnvelopePartial { id, report, manifest_path });
                        } else {
                            self.fail_source("candidate envelope is missing its manifest path".into());
                        }
                    } else if report.outcome == WavOutcome::Complete {
                        if let Some(manifest_path) = manifest_path {
                            self.events.push(CaptureEvent::JournaledDurable { id, report, manifest_path, early });
                        } else if early {
                            self.events
                                .push(CaptureEvent::AudioDurableEarly { id, report });
                        } else {
                            self.events.push(CaptureEvent::AudioDurable { id, report });
                        }
                    } else {
                        if let Some(manifest_path) = manifest_path {
                            self.events.push(CaptureEvent::JournaledPartial { id, report, manifest_path });
                        } else {
                            self.events.push(CaptureEvent::Partial { id, report });
                        }
                    }
                }
            }
        }
        let mut disconnected = Vec::new();
        let source_failure = self.failure.clone();
        for (&id, session) in &mut self.sessions {
            if session.terminal || session.recovery_report_pending {
                continue;
            }
            while let Some(command) = session.pending_data.pop_front() {
                let sample_count = match &command {
                    WriterCommand::Data { payload, .. } => payload.samples.len(),
                    WriterCommand::HistorySeed { payload, .. } => payload.samples.len(),
                    WriterCommand::Timing(_) | WriterCommand::Finish { .. } => 0,
                    #[cfg(windows)] WriterCommand::DiagnosticPartial { .. } => 0,
                };
                match session.writer.try_send(command) {
                    Ok(()) => session.pending_samples -= sample_count,
                    Err(TrySendError::Full(command)) => {
                        session.pending_data.push_front(command);
                        break;
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        session.failed = true;
                        session.pending_data.clear();
                        session.pending_samples = 0;
                        disconnected.push((id, session.path.clone()));
                        break;
                    }
                }
            }
            if !session.pending_data.is_empty() {
                continue;
            }
            let Some(finish) = session.pending_finish else {
                continue;
            };
            let mode = if finish == SourceFinish::Complete { FinishMode::Complete } else { FinishMode::Partial };
            let operator_prefix_frames = if finish == SourceFinish::OperatorPartial
                && source_failure.is_none() && !session.failed {
                self.coordinator.snapshot(id).ok().map(|snapshot| snapshot.retained_frames).filter(|frames| *frames > 0)
            } else {
                None
            };
            let reason = if mode == FinishMode::Partial {
                Some(source_failure.clone().unwrap_or_else(|| "recording stopped before completion".into()))
            } else { None };
            match session.writer.try_send(WriterCommand::Finish { mode, reason, operator_prefix_frames }) {
                Ok(()) => { session.pending_finish = None; session.finish_sent = Some(mode); },
                Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => {
                    session.terminal = true;
                    disconnected.push((id, session.path.clone()));
                }
            }
        }
        for (id, path) in disconnected {
            let error = WavError {
                path,
                message: "audio writer terminated before finalization".into(),
            };
            self.events.push(CaptureEvent::StoreFailed {
                id,
                error: error.clone(),
            });
            self.fail_source(format!("audio storage failed for session {id}: {error}"));
        }

        // A terminal report is sent before the thread exits. Only join a
        // finished thread, keeping all polling and shutdown time-bounded.
        let mut join_failures = Vec::new();
        for (&id, session) in &mut self.sessions {
            if session.terminal
                && session
                    .writer_thread
                    .as_ref()
                    .is_some_and(|handle| handle.is_finished())
            {
                if let Some(handle) = session.writer_thread.take() {
                    match handle.join() {
                        Ok(()) => session.writer_joined = true,
                        Err(_) => {
                            session.writer_join_failed = true;
                            session.failed = true;
                            join_failures.push((id, session.path.clone()));
                        }
                    }
                }
            }
        }
        for (id, path) in join_failures {
            let error = WavError { path, message:"audio writer thread join failed".into() };
            self.events.push(CaptureEvent::StoreFailed { id, error:error.clone() });
            self.fail_source(format!("audio storage failed for session {id}: {error}"));
        }
    }

    pub fn take_events(&mut self) -> Vec<CaptureEvent> {
        self.poll_writers();
        std::mem::take(&mut self.events)
    }
    pub fn settled(&mut self) -> bool {
        self.poll_writers();
        #[cfg(windows)]
        if self.reserved_unknown.is_some() { return false; }
        #[cfg(windows)]
        if self.sessions.values().any(|session| session.reserved_handoff.as_ref().is_some_and(|handoff|
            !reserved_writer_custody_clear(handoff)
                || !handoff.state.lock().is_ok_and(|state| matches!(*state, ReservedHandoffState::Taken)))) {
            return false;
        }
        self.finishing
            && self
                .sessions
                .values()
                .all(|session| session.terminal && session.writer_thread.is_none() && !session.writer_join_failed
                    && session.history_recovery.is_none() && session.live_recovery.is_empty())
    }

    /// Stop all unfinished sessions as partial and wait for writer threads to
    /// sync/finalize. Never invoke from an audio callback or GUI thread.
    pub fn shutdown(&mut self, timeout: Duration) -> ShutdownReport {
        if !self.finishing {
            self.finish(false);
        }
        let start = Instant::now();
        let mut events = Vec::new();
        loop {
            events.extend(self.take_events());
            if self.settled() {
                events.extend(self.take_events());
                return ShutdownReport {
                    source_quiescent: None,
                    writers_settled: true,
                    events,
                };
            }
            if start.elapsed() >= timeout {
                return ShutdownReport {
                    source_quiescent: None,
                    writers_settled: false,
                    events,
                };
            }
            thread::sleep(Duration::from_millis(1).min(timeout.saturating_sub(start.elapsed())));
        }
    }
}

fn run_writer(
    id: CaptureId,
    directory: PathBuf,
    spec: WavSpec,
    factory: Arc<dyn SinkFactory>,
    receiver: Receiver<WriterCommand>,
    events: mpsc::Sender<WriterEvent>,
    checkpoint_interval: Duration,
    ordinary: bool,
) {
    #[cfg(windows)]
    if ordinary {
        if let Some(handoff) = factory.reserved_handoff() {
            run_reserved_writer(id, directory, spec, factory, receiver, events, checkpoint_interval, handoff);
            return;
        }
    }
    #[cfg(not(windows))]
    let _ = ordinary;
    let mut store = match factory.create(&directory, spec) {
        Ok(store) => store,
        Err(error) => {
            let _ = events.send(WriterEvent::Failed {
                id,
                error,
                recovery_report_pending: false,
            });
            return;
        }
    };
    let _ = events.send(WriterEvent::Created {
        id,
        path: store.report().path,
    });
    let mut next = 0_u64;
    let mut timing_recorded = false;
    let mut last_checkpoint = Instant::now();
    let mut dirty = false;
    loop {
        let wait = checkpoint_interval.saturating_sub(last_checkpoint.elapsed());
        let command = match receiver.recv_timeout(wait) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if dirty && !checkpoint_writer(id, &mut *store, &events) {
                    return;
                }
                dirty = false;
                last_checkpoint = Instant::now();
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let report = store.finish(FinishMode::Partial, Some("writer command channel closed"));
                let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
                return;
            }
        };
        match command {
            WriterCommand::Timing(bounds) => {
                if let Err(error) = store.record_timing(bounds) {
                    let reason = error.message.clone();
                    let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending: true });
                    let report = store.finish(FinishMode::Partial, Some(&reason));
                    let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
                    return;
                }
                timing_recorded = true;
            }
            WriterCommand::HistorySeed { bounds, frames, payload, candidate_generation } => {
                let expected_samples = usize::try_from(frames).ok()
                    .and_then(|count| count.checked_mul(usize::from(spec.channels)));
                if timing_recorded || next != 0 || frames > spec.expected_frames
                    || bounds.target_frames != spec.expected_frames
                    || expected_samples != Some(payload.samples.len())
                {
                    let error = WavError { path: None, message: "invalid atomic history seed".into() };
                    let reason = error.message.clone();
                    let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending: true });
                    let report = store.finish(FinishMode::Partial, Some(&reason));
                    let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
                    return;
                }
                let timing = match candidate_generation {
                    Some(generation) => store.record_candidate_timing(bounds, generation),
                    None => store.record_timing(bounds),
                };
                if let Err(error) = timing {
                    let reason = error.message.clone();
                    let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending: true });
                    let report = store.finish(FinishMode::Partial, Some(&reason));
                    let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
                    return;
                }
                timing_recorded = true;
                if frames != 0 {
                    if let Err(error) = store.append(&payload.samples) {
                        let reason = error.message.clone();
                        let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending: true });
                        let report = store.finish(FinishMode::Partial, Some(&reason));
                        let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
                        return;
                    }
                    next = frames;
                    dirty = true;
                    if last_checkpoint.elapsed() >= checkpoint_interval {
                        if !checkpoint_writer(id, &mut *store, &events) { return; }
                        dirty = false;
                        last_checkpoint = Instant::now();
                    }
                }
            }
            WriterCommand::Data {
                start,
                frames,
                payload,
            } => {
                let expected_samples = usize::try_from(frames).ok()
                    .and_then(|count| count.checked_mul(usize::from(spec.channels)));
                let end = next.checked_add(frames);
                if start != next || frames == 0 || expected_samples != Some(payload.samples.len())
                    || end.is_none_or(|end| end > spec.expected_frames) {
                    let error = WavError {
                        path: None,
                        message: format!(
                            "writer received an invalid or discontinuous block: expected {next}, got {start}"
                        ),
                    };
                    let reason = error.message.clone();
                    let _ = events.send(WriterEvent::Failed {
                        id,
                        error,
                        recovery_report_pending: true,
                    });
                    let report = store.finish(FinishMode::Partial, Some(&reason));
                    let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
                    return;
                }
                if let Err(error) = store.append(&payload.samples) {
                    let reason = error.message.clone();
                    let _ = events.send(WriterEvent::Failed {
                        id,
                        error,
                        recovery_report_pending: true,
                    });
                    let report = store.finish(FinishMode::Partial, Some(&reason));
                    let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
                    return;
                }
                next = end.unwrap();
                dirty = true;
                if last_checkpoint.elapsed() >= checkpoint_interval {
                    if !checkpoint_writer(id, &mut *store, &events) {
                        return;
                    }
                    dirty = false;
                    last_checkpoint = Instant::now();
                }
            }
            WriterCommand::Finish { mode, reason, operator_prefix_frames } => {
                let operator_reason = operator_prefix_frames.zip(reason.as_deref()).filter(|(frames, _)| {
                    let report = store.report();
                    report.error.is_none() && report.received_frames == *frames && report.written_frames == *frames
                });
                let report = if let Some((_, reason)) = operator_reason {
                    store.finish_operator_partial(reason)
                } else {
                    store.finish(mode, reason.as_deref())
                };
                let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
                return;
            }
            #[cfg(windows)]
            WriterCommand::DiagnosticPartial { .. } => {
                let _ = events.send(WriterEvent::Failed { id, error:WavError {
                    path:None, message:"diagnostic retirement requires a reserved writer".into(),
                }, recovery_report_pending:false });
                return;
            }
        }
    }
}

#[cfg(windows)]
enum ReservedWriterExit { Success, Failed, ReturnedFailure(ReturnedWriterFailure) }

#[cfg(windows)]
fn returned_failure_exit(failure: Option<ReturnedWriterFailure>) -> ReservedWriterExit {
    failure.map_or(ReservedWriterExit::Failed, ReservedWriterExit::ReturnedFailure)
}

#[cfg(windows)]
fn retain_reserved_writer_custody(handoff: &ReservedHandoff, custody: ReservedWriterCustody) {
    let mut slot = handoff.custody.lock().unwrap_or_else(|error| error.into_inner());
    if slot.is_none() {
        *slot = Some(custody);
    } else {
        // A conflicting custody state is never silently dropped. There is no
        // safe way to infer which receiver/sink is authoritative.
        std::mem::forget(custody);
    }
}

#[cfg(windows)]
fn reserved_writer_tail_empty(custody: &mut ReservedWriterCustody) -> bool {
    match custody.receiver.try_recv() {
        Err(mpsc::TryRecvError::Empty) => true,
        Ok(command) => { custody.trailing = Some(command); false }
        Err(mpsc::TryRecvError::Disconnected) => false,
    }
}

#[cfg(windows)]
fn reserved_writer_failed(
    id: CaptureId, error: WavError, custody: &mut ReservedWriterCustody,
    events: &mpsc::Sender<WriterEvent>, kind: Option<ReturnedWriterFailureKind>,
) -> Option<ReturnedWriterFailure> {
    let reason = error.message.clone();
    let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending:true });
    if let Some(sink) = custody.sink.as_mut() {
        let report = sink.finish(FinishMode::Partial, Some(&reason));
        let returned = kind.map(|kind| ReturnedWriterFailure {
            detail:sink_error_message(match kind {
                ReturnedWriterFailureKind::Append => "writer append failed",
                ReturnedWriterFailureKind::Sync => "writer checkpoint failed",
            }, Some(&reason)),
            report:sink.report(),
        });
        let _ = events.send(WriterEvent::Finished { id, report, envelope:sink.envelope_report() });
        // A returned finish result is retained in the original owner, but it
        // is not a diagnostic-retirement acknowledgement.
        if sink.publish_reserved_finalizer().is_ok() {
            custody.sink = None;
            return returned;
        }
    }
    None
}

#[cfg(windows)]
fn checkpoint_reserved_writer(
    id: CaptureId, custody: &mut ReservedWriterCustody, events: &mpsc::Sender<WriterEvent>,
) -> Result<(), Option<ReturnedWriterFailure>> {
    match custody.sink.as_mut().expect("sink installed").sync() {
        Ok(report) => { let _ = events.send(WriterEvent::DurableProgress { id, report }); Ok(()) }
        Err(error) => Err(reserved_writer_failed(id, error, custody, events, Some(ReturnedWriterFailureKind::Sync))),
    }
}

#[cfg(windows)]
fn run_reserved_writer_loop(
    id: CaptureId, directory: &Path, spec: WavSpec, factory: &Arc<dyn SinkFactory>,
    custody: &mut ReservedWriterCustody, events: &mpsc::Sender<WriterEvent>,
    checkpoint_interval: Duration,
) -> ReservedWriterExit {
    match factory.create(directory, spec) {
        Ok(sink) => custody.sink = Some(sink),
        Err(error) => {
            let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending:false });
            return ReservedWriterExit::Failed;
        }
    }
    let _ = events.send(WriterEvent::Created { id, path:custody.sink.as_ref().expect("sink installed").report().path });
    let mut next = 0_u64;
    let mut last_checkpoint = Instant::now();
    let mut dirty = false;
    loop {
        if custody.active.is_none() {
            let wait = checkpoint_interval.saturating_sub(last_checkpoint.elapsed());
            match custody.receiver.recv_timeout(wait) {
                Ok(command) => custody.active = Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if dirty {
                        if let Err(failure) = checkpoint_reserved_writer(id, custody, events) {
                            return returned_failure_exit(failure);
                        }
                    }
                    dirty = false;
                    last_checkpoint = Instant::now();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let error = WavError { path:None, message:"writer command channel closed".into() };
                    let _ = reserved_writer_failed(id, error, custody, events, None);
                    return ReservedWriterExit::Failed;
                }
            }
        }
        match custody.active.as_ref().expect("active command is held") {
            WriterCommand::Timing(bounds) => {
                let result = custody.sink.as_mut().expect("sink installed").record_timing(*bounds);
                if let Err(error) = result {
                    let _ = reserved_writer_failed(id, error, custody, events, None);
                    return ReservedWriterExit::Failed;
                }
                custody.active = None;
            }
            WriterCommand::HistorySeed { .. } => {
                let error = WavError { path:None, message:"ordinary reserved writer received a history seed".into() };
                let _ = reserved_writer_failed(id, error, custody, events, None);
                return ReservedWriterExit::Failed;
            }
            WriterCommand::Data { start, frames, payload } => {
                let expected = usize::try_from(*frames).ok()
                    .and_then(|count| count.checked_mul(usize::from(spec.channels)));
                let end = next.checked_add(*frames);
                if *start != next || *frames == 0 || expected != Some(payload.samples.len())
                    || end.is_none_or(|value| value > spec.expected_frames) {
                    let error = WavError { path:None, message:format!(
                        "writer received an invalid or discontinuous block: expected {next}, got {start}") };
                    let _ = reserved_writer_failed(id, error, custody, events, None);
                    return ReservedWriterExit::Failed;
                }
                let result = custody.sink.as_mut().expect("sink installed").append(&payload.samples);
                if let Err(error) = result {
                    let failure = reserved_writer_failed(id, error, custody, events, Some(ReturnedWriterFailureKind::Append));
                    return returned_failure_exit(failure);
                }
                next = end.expect("end was checked");
                dirty = true;
                if last_checkpoint.elapsed() >= checkpoint_interval {
                    if let Err(failure) = checkpoint_reserved_writer(id, custody, events) {
                        return returned_failure_exit(failure);
                    }
                    dirty = false;
                    last_checkpoint = Instant::now();
                }
                custody.active = None;
            }
            WriterCommand::Finish { mode, reason, operator_prefix_frames } => {
                let mode = *mode;
                let reason = reason.clone();
                let operator_prefix_frames = *operator_prefix_frames;
                if !reserved_writer_tail_empty(custody) {
                    let error = WavError { path:None, message:"reserved writer has commands after finish".into() };
                    let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending:false });
                    return ReservedWriterExit::Failed;
                }
                let sink = custody.sink.as_mut().expect("sink installed");
                let operator_reason = operator_prefix_frames.zip(reason.as_deref()).filter(|(frames, _)| {
                    let report = sink.report();
                    report.error.is_none() && report.received_frames == *frames && report.written_frames == *frames
                });
                let report = if let Some((_, reason)) = operator_reason {
                    sink.finish_operator_partial(reason)
                } else { sink.finish(mode, reason.as_deref()) };
                let envelope = sink.envelope_report();
                let failed = report.error.is_some();
                if let Err(error) = sink.publish_reserved_finalizer() {
                    let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending:false });
                    return ReservedWriterExit::Failed;
                }
                custody.sink = None;
                let _ = events.send(WriterEvent::Finished { id, report, envelope });
                if failed { return ReservedWriterExit::Failed; }
                custody.active = None;
                return ReservedWriterExit::Success;
            }
            WriterCommand::DiagnosticPartial { authority, marker, reply, #[cfg(test)] panic_after_ack } => {
                let authority = Arc::clone(authority);
                let marker = Arc::clone(marker);
                let reply = reply.clone();
                #[cfg(test)]
                let panic_after_ack = *panic_after_ack;
                if !reserved_writer_tail_empty(custody) {
                    let _ = events.send(WriterEvent::Failed { id, error:WavError {
                        path:None, message:"reserved writer has commands after diagnostic marker".into(),
                    }, recovery_report_pending:false });
                    return ReservedWriterExit::Failed;
                }
                let sink = custody.sink.as_mut().expect("sink installed");
                let report = sink.finish(FinishMode::Partial, Some("input handoff outcome unknown"));
                if report.outcome != WavOutcome::Partial || report.error.is_some() || !report.header_durable
                    || report.expected_frames != spec.expected_frames
                    || report.received_frames != report.written_frames || report.written_frames != report.durable_frames {
                    let _ = events.send(WriterEvent::Failed { id, error:WavError {
                        path:Some(report.path.clone()), message:"diagnostic partial finalization was not confirmed".into(),
                    }, recovery_report_pending:false });
                    return ReservedWriterExit::Failed;
                }
                if let Err(error) = sink.publish_reserved_finalizer() {
                    let _ = events.send(WriterEvent::Failed { id, error, recovery_report_pending:false });
                    return ReservedWriterExit::Failed;
                }
                custody.sink = None;
                if !reserved_writer_tail_empty(custody) {
                    let _ = events.send(WriterEvent::Failed { id, error:WavError {
                        path:None, message:"reserved writer has late commands after diagnostic marker".into(),
                    }, recovery_report_pending:false });
                    return ReservedWriterExit::Failed;
                }
                if reply.try_send(DiagnosticWriterAck { authority, marker, report }).is_err() {
                    return ReservedWriterExit::Failed;
                }
                #[cfg(test)]
                if panic_after_ack { panic!("injected writer panic after diagnostic acknowledgement"); }
                custody.active = None;
                return ReservedWriterExit::Success;
            }
        }
    }
}

#[cfg(windows)]
fn run_reserved_writer(
    id: CaptureId, directory: PathBuf, spec: WavSpec, factory: Arc<dyn SinkFactory>,
    receiver: Receiver<WriterCommand>, events: mpsc::Sender<WriterEvent>,
    checkpoint_interval: Duration, handoff: Arc<ReservedHandoff>,
) {
    let mut custody = ReservedWriterCustody { receiver, active:None, trailing:None,
        queued:VecDeque::new(), sink:None, returned_failure:None };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_reserved_writer_loop(id, &directory, spec, &factory, &mut custody, &events, checkpoint_interval)
    }));
    match outcome {
        Ok(ReservedWriterExit::Success) => {}
        Ok(ReservedWriterExit::Failed) => retain_reserved_writer_custody(&handoff, custody),
        Ok(ReservedWriterExit::ReturnedFailure(failure)) => {
            custody.returned_failure = Some(failure);
            retain_reserved_writer_custody(&handoff, custody);
        }
        Err(payload) => {
            std::mem::forget(payload);
            retain_reserved_writer_custody(&handoff, custody);
            let _ = events.send(WriterEvent::Failed { id, error:WavError {
                path:None, message:"audio writer panicked".into(),
            }, recovery_report_pending:false });
        }
    }
}

fn checkpoint_writer(
    id: CaptureId,
    store: &mut dyn Sink,
    events: &mpsc::Sender<WriterEvent>,
) -> bool {
    match store.sync() {
        Ok(report) => {
            let _ = events.send(WriterEvent::DurableProgress { id, report });
            true
        }
        Err(error) => {
            let reason = error.message.clone();
            let _ = events.send(WriterEvent::Failed {
                id,
                error,
                recovery_report_pending: true,
            });
            let report = store.finish(FinishMode::Partial, Some(&reason));
            let _ = events.send(WriterEvent::Finished { id, report, envelope:store.envelope_report() });
            false
        }
    }
}

/// Windows CPAL source integration. Keep this value on its owning capture
/// thread and call `pump` regularly; UI/IPC and file writes are not involved in
/// the CPAL callback. No database state is changed by this component.
#[cfg(windows)]
pub struct CpalCaptureWorker {
    input: crate::cpal_input::InputStream,
    engine: CaptureEngine,
    input_filter: Option<CaptureInputFilter>,
    timeout: std::time::Duration,
    stop_timeout: std::time::Duration,
    source_stopped: bool,
    priority_warning_sent: bool,
    source_quiescent: Option<bool>,
    pending_finalization: Option<SourceFinish>,
    host: crate::cpal_input::HostKind,
    started: bool,
    keep_stream_open: bool,
    pending_input: Option<crate::cpal_input::InputChunk>,
    // True only after the engine explicitly rejected this same whole block.
    pending_input_rejected: bool,
    // A block is placed here before any engine/ring operation. If that
    // operation unwinds, the slot remains held with an unknown commit state.
    inflight_input: Option<crate::cpal_input::InputChunk>,
    inflight_unknown: bool,
    // Already committed to the engine but not into the pretrigger ring.
    // It is recovery-only and must never be fed to the engine a second time.
    committed_input: Option<crate::cpal_input::InputChunk>,
    raw_diversion: bool,
    first_unprojected_sample: Option<u64>,
    pretrigger: Option<PretriggerState>,
    raw_recovery_batch: Option<Arc<RawRecoveryBatchInner>>,
    unknown_retirement: Option<UnknownWriterRetirement>,
    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    test_uncommitted_failure_frame: Option<u64>,
}

#[cfg(windows)]
struct CaptureInputFilter {
    highpass: crate::dsp::ChannelHighPassBank,
    exempt_mask: Vec<bool>,
    scratch: Box<[f32]>,
    // Packet start is unique within this worker's single source generation.
    // It remains the same when the raw chunk moves between the retry slots.
    staged_start: Option<u64>,
}

/// Explicitly enabled, library-only pretrigger capacity. The requested memory
/// layout includes the sample ring, its packet/pin indexes, the extra
/// stream-clock packet index, and packet evidence for each prepared request.
/// Allocator rounding, input queues and writer
/// recovery ledgers are separate. Request snapshot heaps and path/channel
/// buffers are separately bounded, but not charged to this amount. A
/// process-wide budget across workers is not implemented; production must
/// provide one before enabling this prototype and prebuild static intents.
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
pub struct PretriggerOptions {
    pub capacity_frames: usize,
    pub max_packets: usize,
    pub max_pins: usize,
    pub memory_limit_bytes: usize,
    /// Idempotency is bounded to this worker's lifetime; durable reservations
    /// across worker or process restarts are not provided by this interface.
    pub max_remembered_requests: usize,
}

/// The QPC and Instant are an unverified caller declaration of one event.
/// This API cannot prove they were sampled together or bound physical timing;
/// a future actor must capture and bind both as one indivisible trigger.
/// The stream generation must be unique to the actual source opening.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq)]
pub struct PretriggerRequest {
    pub trigger: crate::pretrigger_ring::GenerationTrigger,
    pub observed_at: Instant,
    pub assumed_errors: Option<crate::qpc_alignment::AssumedErrorBounds>,
    pub max_adjacent_error_ns: u64,
    pub duration_seconds: f64,
    pub channels: Vec<usize>,
    pub directory: PathBuf,
    pub manifest: CaptureManifest,
}

/// Static fields frozen before the trigger. This experimental request has no
/// authority to record by itself and is not a durable cross-process reserve.
#[cfg(windows)]
#[derive(Debug, Clone)]
pub struct StaticEnvelopeRequest {
    pub duration_seconds: f64,
    pub channels: Vec<usize>,
    pub directory: PathBuf,
    /// An untouched v1 prepared template with the business frame count T.
    pub manifest: CaptureManifest,
}

/// The event is a caller declaration; the two clocks and their relationship
/// to physical input remain unverified.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PretriggerObservation {
    pub trigger: crate::pretrigger_ring::GenerationTrigger,
    pub observed_at: Instant,
    pub assumed_errors: Option<crate::qpc_alignment::AssumedErrorBounds>,
    pub max_adjacent_error_ns: u64,
}

/// A unique in-process preparation token; dropping it never reissues the ID.
/// Its data remain frozen in the owning worker. Preparation does not prebuild
/// a writer or guarantee a real-time deadline.
///
/// ```compile_fail
/// use jingchen_backend::capture_worker::PreparedEnvelope;
/// fn duplicate(value: &PreparedEnvelope) -> PreparedEnvelope { value.clone() }
/// ```
#[cfg(windows)]
#[must_use = "retain or explicitly inspect the prepared request"]
#[derive(Debug)]
pub struct PreparedEnvelope { authority: Arc<()>, slot: usize, generation: u64, digest: [u8; 32] }

#[cfg(windows)]
impl PreparedEnvelope {
    pub fn manifest_digest(&self) -> [u8; 32] { self.digest }
    // Binding is private: public callers submit the event directly so the
    // worker records it before any bound retry token can be dropped.
    fn bind(self, observation: PretriggerObservation) -> BoundEnvelope {
        BoundEnvelope { prepared:self, observation }
    }
}

#[cfg(windows)]
/// A frozen event and its one-use preparation token.
///
/// ```compile_fail
/// use jingchen_backend::capture_worker::BoundEnvelope;
/// fn duplicate(value: &BoundEnvelope) -> BoundEnvelope { value.clone() }
/// ```
#[must_use = "retry only the same event or keep it for inspection"]
#[derive(Debug)]
pub struct BoundEnvelope { prepared: PreparedEnvelope, observation: PretriggerObservation }
#[cfg(windows)]
impl BoundEnvelope {
    pub fn observation(&self) -> PretriggerObservation { self.observation }
}

#[cfg(windows)]
#[must_use = "retain the returned token for known-unsubmitted outcomes"]
#[derive(Debug)]
pub enum PreparedEnvelopeError {
    /// No owner or writer handoff occurred. The worker may already hold a
    /// protected history reservation; only this exact event may be retried.
    /// HistoryUnavailable may remain permanent.
    NotSubmitted { reason: PretriggerError, bound: BoundEnvelope },
    /// A pin/owner/writer may have changed. The worker retains its snapshot;
    /// never manufacture or replay a replacement token.
    OutcomeUnknown { reason: String },
}

/// Static historical-window slot tied to one already-created reserved WAV.
/// It does not certify the QPC/Instant relationship or physical trigger time.
#[cfg(windows)]
#[must_use = "retain the prepared history slot with its reserved writer"]
pub struct PreparedReservedHistory {
    prepared: PreparedEnvelope,
    factory: Arc<ReservedFactory>,
}
#[cfg(windows)]
impl std::fmt::Debug for PreparedReservedHistory {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedReservedHistory").finish_non_exhaustive()
    }
}

/// The same immutable event and its protected retained history. Only a
/// NeedMoreAudio result permits another submission of this value.
#[cfg(windows)]
#[must_use = "retain or explicitly cancel the bound historical event"]
pub struct BoundReservedHistory {
    bound: BoundEnvelope,
    factory: Arc<ReservedFactory>,
    retryable: bool,
}
#[cfg(windows)]
impl std::fmt::Debug for BoundReservedHistory {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundReservedHistory").field("observation", &self.bound.observation)
            .field("retryable", &self.retryable).finish_non_exhaustive()
    }
}

#[cfg(windows)]
impl BoundReservedHistory {
    pub fn observation(&self) -> PretriggerObservation { self.bound.observation() }
}

#[cfg(windows)]
#[must_use = "retain the writer and bound event or the unknown recovery owner"]
#[derive(Debug)]
pub enum ReservedHistoryError {
    NotSubmitted { reason: PretriggerError, bound: BoundReservedHistory, prepared: PreparedReservedCapture },
    OutcomeUnknown { reason: String, capture_id: Option<CaptureId>, recovery: UnknownReservedCapture },
}

#[cfg(windows)]
#[must_use = "retain an uncancelled history event for recovery"]
#[derive(Debug)]
pub enum ReservedHistoryCancelError {
    NotCancelled { reason: PretriggerError, bound: BoundReservedHistory },
    OutcomeUnknown { reason: String },
}

#[cfg(windows)]
impl std::fmt::Display for ReservedHistoryError {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSubmitted { reason, .. } => write!(f, "reserved history not submitted: {reason:?}"),
            Self::OutcomeUnknown { reason, .. } => write!(f, "reserved history outcome unknown: {reason}"),
        }
    }
}
#[cfg(windows)]
impl std::error::Error for ReservedHistoryError {}
#[cfg(windows)]
impl std::fmt::Display for ReservedHistoryCancelError {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCancelled { reason, .. } => write!(f, "reserved history was not cancelled: {reason:?}"),
            Self::OutcomeUnknown { reason } => write!(f, "reserved history cancellation outcome unknown: {reason}"),
        }
    }
}
#[cfg(windows)]
impl std::error::Error for ReservedHistoryCancelError {}

#[cfg(windows)]
fn reserved_history_not_submitted(reason:PretriggerError, mut bound:BoundReservedHistory,
    prepared:PreparedReservedCapture) -> ReservedHistoryError {
    bound.retryable = reason == PretriggerError::NeedMoreAudio;
    ReservedHistoryError::NotSubmitted { reason, bound, prepared }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparedEnvelopeStatus { Ready, Bound, Accepted(CaptureId), OutcomeUnknown, Cancelled }

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PretriggerAccepted { pub id: CaptureId, pub existing: bool }

/// `NotSubmitted` outcomes happen before any writer handoff. An unknown
/// outcome must be queried by retrying the identical request, never replacing
/// it with a new run. A retained pin must be explicitly recovered first.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PretriggerError {
    Disabled,
    SourceUnavailable,
    GenerationMismatch,
    NeedMoreAudio,
    HistoryUnavailable,
    Ambiguous { earliest: u64, latest: u64 },
    UnusableTimestamp,
    InvalidRequest(String),
    OutcomeUnknown,
    Conflict,
    CapacityReached,
    RetainedPin,
    OrphanedHistory,
}

#[cfg(windows)]
#[derive(Clone, Copy)]
struct PacketStreamTime { start: u64, end: u64, capture_start_seconds: Option<f64>,
    callback_monotonic_seconds:f64, capture_delay_seconds:Option<f64>, capture_clock_verified:bool,
    wasapi_qpc:Option<crate::cpal_input::WasapiQpcDiagnostic> }

/// Exact worker-observed packet clock fields. Missing packet mappings and
/// invalid WASAPI diagnostics remain distinct; no timing accuracy is implied.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidatePacketClockEvidence {
    pub callback_monotonic_seconds_bits:u64,
    pub capture_delay_seconds_bits:Option<u64>,
    pub capture_start_seconds_bits:Option<u64>,
    pub capture_clock_verified:bool,
    pub wasapi_qpc:Option<crate::cpal_input::WasapiQpcDiagnostic>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidatePacketEvidence {
    /// Original and clipped ring packet coordinates plus the exact QPC value
    /// supplied to the model; this may be None even if the raw diagnostic is present.
    pub packet:crate::pretrigger_ring::PacketInfo,
    pub original_clock:Option<CandidatePacketClockEvidence>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateEvidenceOutcome {
    Scanning, NeedMoreAudio, HistoryUnavailable, UnusableTimestamp, Rejected, Resolved, Panicked,
}

#[cfg(windows)]
struct FrozenCandidateTiming {
    observation:PretriggerObservation,
    stream_generation:u64,
    scan_cursor:u64,
    retained:Option<std::ops::Range<u64>>,
    ring_fault:Option<crate::pretrigger_ring::RingFault>,
    sample_rate:u32,
    target_frames:u64,
    warmup_frames:u64,
    requested_monotonic_seconds_bits:Option<u64>,
    outcome:CandidateEvidenceOutcome,
    candidate_error:Option<crate::pretrigger_alignment::CandidateError>,
    bounds:Option<CaptureBounds>,
    plan:Option<CandidateCoverage>,
}

/// Immutable snapshot of one software candidate calculation. Its event and
/// model assumptions are not proof of physical trigger or device accuracy.
#[cfg(windows)]
pub struct CandidateTimingEvidence<'a> {
    pub model_version:u32,
    pub observation:PretriggerObservation,
    pub stream_generation:u64,
    /// Absolute next source frame at this scan, including an empty ring.
    pub scan_cursor:u64,
    pub retained:Option<std::ops::Range<u64>>,
    pub ring_fault:Option<crate::pretrigger_ring::RingFault>,
    pub sample_rate:u32,
    /// Business duration T and the 50 ms warmup W fixed at preparation.
    pub target_frames:u64,
    pub warmup_frames:u64,
    /// Exact f64 result used by the worker if trigger-to-stream mapping
    /// succeeded; None stays missing. This is not a portable Instant.
    pub requested_monotonic_seconds_bits:Option<u64>,
    pub outcome:CandidateEvidenceOutcome,
    pub candidate_error:Option<&'a crate::pretrigger_alignment::CandidateError>,
    pub bounds:Option<CaptureBounds>,
    pub plan:Option<&'a CandidateCoverage>,
    pub packets:&'a [CandidatePacketEvidence],
}

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateEvidenceRecomputeError {
    UnsupportedModel,
    CursorMismatch,
    Model(crate::pretrigger_alignment::CandidateError),
}

#[cfg(windows)]
impl CandidateTimingEvidence<'_> {
    /// Re-run only the saved software model, not a physical timing check.
    pub fn recompute(&self) -> Result<crate::pretrigger_alignment::CandidateRange, CandidateEvidenceRecomputeError> {
        if self.model_version != crate::pretrigger_alignment::RETAINED_CANDIDATE_MODEL_VERSION {
            return Err(CandidateEvidenceRecomputeError::UnsupportedModel);
        }
        if self.retained.as_ref().is_some_and(|range| range.end != self.scan_cursor) {
            return Err(CandidateEvidenceRecomputeError::CursorMismatch);
        }
        crate::pretrigger_alignment::retained_candidates_from_packets(self.stream_generation, self.sample_rate,
            self.retained.clone(), self.ring_fault, self.observation.trigger, self.observation.assumed_errors,
            self.observation.max_adjacent_error_ns, self.packets.iter().map(|item| item.packet))
            .map_err(CandidateEvidenceRecomputeError::Model)
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum PretriggerKind { SingleWindow, CandidateEnvelope }

#[cfg(windows)]
struct PretriggerIntent {
    request: PretriggerRequest,
    manifest_digest: [u8; 32],
    kind: PretriggerKind,
    envelope_manifest: Option<CaptureManifest>,
    result: Option<CaptureId>,
}

#[cfg(windows)]
struct PreparedEnvelopeSlot {
    request: StaticEnvelopeRequest,
    target_frames: u64,
    warmup_frames: u64,
    manifest_digest: [u8; 32],
    permit: Option<JournalPermit>,
    status: PreparedEnvelopeStatus,
    observation: Option<PretriggerObservation>,
    envelope_manifest: Option<CaptureManifest>,
    /// Filled in-place before the ring installs a protected slot, so unwind
    /// cannot lose its identity. None does not prove old data are protected.
    reservation: Option<RetentionReservationId>,
    /// Allocated and charged before source start; never grows on trigger.
    timing_packets: Vec<CandidatePacketEvidence>,
    timing: Option<FrozenCandidateTiming>,
    reserved_history: bool,
}

#[cfg(windows)]
struct RetainedPretriggerPin {
    pin: PinId,
    bounds: CaptureBounds,
    request: PretriggerRequest,
    /// Full v2 declaration if the pinned range belongs to an envelope.
    envelope_manifest: Option<CaptureManifest>,
    capture_id: Option<CaptureId>,
}

#[cfg(windows)]
struct OrphanedPretriggerRange {
    start: u64,
    end: u64,
    bounds: CaptureBounds,
    request: PretriggerRequest,
    envelope_manifest: Option<CaptureManifest>,
    reason: String,
}

#[cfg(windows)]
struct PretriggerState {
    ring: PretriggerRing,
    packet_times: VecDeque<PacketStreamTime>,
    max_packets: usize,
    max_requests: usize,
    intents: Vec<PretriggerIntent>,
    prepared: Vec<PreparedEnvelopeSlot>,
    authority: Arc<()>,
    retained_pin: Option<RetainedPretriggerPin>,
    orphaned_range: Option<OrphanedPretriggerRange>,
    disabled: bool,
    memory_limit_bytes: usize,
    accounted_bytes: usize,
}

#[cfg(windows)]
fn check_pretrigger_json(value: &serde_json::Value, depth: usize, nodes: &mut usize) -> Result<(), PretriggerError> {
    if depth > 64 || *nodes >= 16_384 {
        return Err(PretriggerError::InvalidRequest("pretrigger snapshot nesting or node limit exceeded".into()));
    }
    *nodes += 1;
    match value {
        serde_json::Value::Array(values) => {
            for item in values { check_pretrigger_json(item, depth + 1, nodes)?; }
        }
        serde_json::Value::Object(values) => {
            for item in values.values() { check_pretrigger_json(item, depth + 1, nodes)?; }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(windows)]
struct PretriggerManifestDigest { written: usize, hash: sha2::Sha256 }
#[cfg(windows)]
impl std::io::Write for PretriggerManifestDigest {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        self.written = self.written.checked_add(bytes.len()).filter(|&n| n <= MAX_RECOVERY_MANIFEST_BYTES)
            .ok_or_else(|| std::io::Error::other("pretrigger manifest exceeds byte limit"))?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[cfg(windows)]
fn same_pretrigger_request(left: &PretriggerRequest, left_digest: &[u8; 32],
    right: &PretriggerRequest, right_digest: &[u8; 32]) -> bool {
    left_digest == right_digest && left.trigger == right.trigger && left.observed_at == right.observed_at
        && left.assumed_errors == right.assumed_errors && left.max_adjacent_error_ns == right.max_adjacent_error_ns
        && left.duration_seconds.to_bits() == right.duration_seconds.to_bits()
        && left.channels == right.channels && left.directory == right.directory
}

#[cfg(windows)]
fn pretrigger_reservation_error(error: JournalReservationError) -> PretriggerError {
    match error {
        JournalReservationError::Conflict => PretriggerError::Conflict,
        JournalReservationError::Capacity => PretriggerError::CapacityReached,
        JournalReservationError::Invalid => PretriggerError::InvalidRequest(reservation_message(error)),
    }
}

#[cfg(windows)]
fn reserved_pretrigger_component(name: &str) -> bool {
    // Match the registry's device-name exclusions, and conservatively reject
    // the Windows superscript aliases and additional console device names.
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$") {
        return true;
    }
    stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
}

#[cfg(windows)]
pub(crate) fn validate_capture_path(path: &Path) -> Result<(), PretriggerError> {
    use std::path::{Component, Prefix};
    let invalid = || PretriggerError::InvalidRequest("pretrigger path has an unsafe Windows form".into());
    let text = path.to_str().filter(|text| !text.is_empty() && text.len() <= 4096).ok_or_else(invalid)?;
    if text.trim() != text || !valid_wav_suffix(path)
        || text.split(['/', '\\']).any(|part| part == "." || part == "..") {
        return Err(invalid());
    }
    match path.components().next() {
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) => {}
        _ => return Err(invalid()),
    }
    for component in path.components() {
        if let Component::Normal(name) = component {
            let name = name.to_str().ok_or_else(invalid)?;
            if name.is_empty() || name.ends_with([' ', '.']) || name.chars().any(|ch|
                ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
                || reserved_pretrigger_component(name) {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
struct StaticPretriggerRef<'a> {
    duration_seconds: f64,
    channels: &'a [usize],
    directory: &'a Path,
    manifest: &'a CaptureManifest,
}

#[cfg(windows)]
fn validate_pretrigger_static(request: StaticPretriggerRef<'_>, sample_rate: u32,
    input_channels: usize) -> Result<(u64, [u8; 32], usize), PretriggerError> {
    use sha2::Digest;
    let invalid = |message: &str| PretriggerError::InvalidRequest(message.into());
    if request.channels.is_empty() || request.channels.len() > 1024
        || request.channels.iter().any(|&channel| channel >= input_channels)
        || request.directory.as_os_str().len() > 4096 || request.manifest.wav_path.as_os_str().len() > 4096
        || !request.directory.is_absolute() || request.manifest.wav_path.parent() != Some(request.directory) {
        return Err(invalid("invalid pretrigger generation, channels or output path"));
    }
    let mut channels = request.channels.to_vec();
    channels.sort_unstable();
    channels.dedup();
    if channels.len() != request.channels.len() { return Err(invalid("pretrigger channels contain duplicates")); }
    let target = frames_for_duration(sample_rate, request.duration_seconds)
        .map_err(|error| invalid(&error.to_string()))?;
    let source_channels = request.channels.iter().map(|&channel| u16::try_from(channel))
        .collect::<Result<Vec<_>, _>>().map_err(|_| invalid("pretrigger channel index overflow"))?;
    let manifest = request.manifest;
    if manifest.run_id.eq_ignore_ascii_case(&manifest.audio_data_id) {
        return Err(invalid("pretrigger run and audio IDs must differ"));
    }
    validate_capture_path(&manifest.wav_path)?;
    if target == 0 || manifest.version != MANIFEST_VERSION || manifest.phase != ManifestPhase::Prepared
        || manifest.sample_rate != sample_rate || manifest.expected_frames != target
        || manifest.source_channels != source_channels {
        return Err(invalid("manifest does not describe a prepared v1 pretrigger window"));
    }
    let mut nodes = 0;
    for value in [&manifest.config_snapshot, &manifest.workorder_snapshot, &manifest.calibration_snapshot] {
        check_pretrigger_json(value, 0, &mut nodes)?;
    }
    let mut digest = PretriggerManifestDigest { written:0, hash:sha2::Sha256::new() };
    #[cfg(test)] note_snapshot_serialization();
    serde_json::to_writer(&mut digest, manifest).map_err(|_| invalid("pretrigger manifest exceeds its bounded size"))?;
    let manifest_bytes = digest.written;
    let manifest_digest = digest.hash.finalize().into();
    // After the size/depth checks it is safe to make the bounded clones needed
    // to confirm this is the original, untouched v1 reservation.
    let prepared = manifest.canonical_prepared().map_err(|error| invalid(&error.to_string()))?;
    if prepared != *manifest { return Err(invalid("pretrigger manifest is not in its original prepared state")); }
    Ok((target, manifest_digest, manifest_bytes))
}

#[cfg(windows)]
fn validate_pretrigger_request(request: &PretriggerRequest, sample_rate: u32,
    input_channels: usize) -> Result<(u64, [u8; 32]), PretriggerError> {
    if request.trigger.generation == 0 { return Err(PretriggerError::InvalidRequest("invalid pretrigger generation".into())); }
    validate_pretrigger_static(StaticPretriggerRef { duration_seconds:request.duration_seconds,
        channels:&request.channels, directory:&request.directory, manifest:&request.manifest }, sample_rate, input_channels)
        .map(|(target, digest, _)| (target, digest))
}

#[cfg(windows)]
impl PretriggerState {
    fn new(generation: u64, sample_rate: u32, channels: usize, options: PretriggerOptions) -> Result<Self, String> {
        if options.max_packets == 0 || options.max_packets > 4096 || options.max_pins == 0 || options.max_pins > 16 {
            return Err("pretrigger packet or pin capacity is invalid".into());
        }
        if options.max_remembered_requests == 0 || options.max_remembered_requests > 16 {
            return Err("pretrigger request capacity must be between 1 and 16".into());
        }
        let mut packet_times = VecDeque::new();
        packet_times.try_reserve_exact(options.max_packets).map_err(|_| "cannot allocate packet clock index")?;
        let mut intents = Vec::new();
        intents.try_reserve_exact(options.max_remembered_requests).map_err(|_| "cannot allocate pretrigger request slots")?;
        let mut prepared = Vec::new();
        prepared.try_reserve_exact(options.max_remembered_requests).map_err(|_| "cannot allocate prepared envelope slots")?;
        // Vec/VecDeque may expose a larger capacity than requested. Charge
        // that capacity, while allocator metadata/rounding remain separate.
        let time_bytes = packet_times.capacity().checked_mul(std::mem::size_of::<PacketStreamTime>())
            .ok_or("pretrigger packet-clock capacity overflow")?;
        let slot_bytes = intents.capacity().checked_mul(std::mem::size_of::<PretriggerIntent>())
            .ok_or("pretrigger request capacity overflow")?;
        let prepared_bytes = prepared.capacity().checked_mul(std::mem::size_of::<PreparedEnvelopeSlot>())
            .ok_or("prepared envelope capacity overflow")?;
        let ring_limit = options.memory_limit_bytes.checked_sub(time_bytes)
            .and_then(|bytes| bytes.checked_sub(slot_bytes))
            .and_then(|bytes| bytes.checked_sub(prepared_bytes))
            .ok_or("pretrigger memory budget too small")?;
        let ring = PretriggerRing::new(generation, sample_rate, u16::try_from(channels)
            .map_err(|_| "too many pretrigger input channels")?, options.capacity_frames,
            options.max_packets, options.max_pins, ring_limit)
            .map_err(|error| format!("cannot allocate pretrigger ring: {error:?}"))?;
        let accounted_bytes = time_bytes.checked_add(slot_bytes)
            .and_then(|bytes| bytes.checked_add(prepared_bytes))
            .and_then(|bytes| ring.allocated_bytes().ok().and_then(|ring_bytes| bytes.checked_add(ring_bytes)))
            .filter(|bytes| *bytes <= options.memory_limit_bytes)
            .ok_or("pretrigger allocation accounting overflow")?;
        Ok(Self { ring, packet_times, max_packets:options.max_packets,
            max_requests:options.max_remembered_requests, intents, prepared, authority:Arc::new(()),
            retained_pin:None, orphaned_range:None, disabled:false,
            memory_limit_bytes:options.memory_limit_bytes, accounted_bytes })
    }
}

/// A retained pin's immutable metadata. Copy all of its selected-channel
/// samples to a bounded recovery buffer before explicitly acknowledging it.
#[cfg(windows)]
pub struct PretriggerPinRecovery<'a> {
    pub request: &'a PretriggerRequest,
    /// None for v1; Some preserves the exact v2 envelope declaration.
    pub envelope_manifest: Option<&'a CaptureManifest>,
    pub bounds: CaptureBounds,
    pub capture_id: Option<CaptureId>,
    pub frames: u64,
}

/// The admitted/pending request retained after an indeterminate operation.
/// Its presence does not prove that any writer accepted data.
#[cfg(windows)]
pub struct PendingPretriggerIntent<'a> {
    pub request: &'a PretriggerRequest,
    pub envelope_manifest: Option<&'a CaptureManifest>,
}

/// Read-only recovery context for a prepared request. An unknown result does
/// not establish whether the writer accepted data or permit replay.
#[cfg(windows)]
pub struct PreparedEnvelopeRecovery<'a> {
    pub request: &'a StaticEnvelopeRequest,
    /// SHA-256 computed from the worker's prepared template serialization;
    /// it is not a hash of any original external JSON text.
    pub manifest_digest: [u8; 32],
    pub observation: Option<PretriggerObservation>,
    pub envelope_manifest: Option<&'a CaptureManifest>,
    pub status: PreparedEnvelopeStatus,
    pub reservation_state: Option<RetentionReservationState>,
    /// In-memory evidence only; the source and all recovery chunks remain
    /// separate, and this snapshot does not establish physical completeness.
    pub ring_snapshot: RingRecoverySnapshot,
    pub packets: Vec<PretriggerPacketRecovery>,
}

/// Original packet diagnostic and monotonic mapping as seen by the worker.
/// None and invalid QPC validity are retained exactly, not reconstructed.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PretriggerPacketRecovery {
    pub start:u64,
    pub end:u64,
    pub capture_start_seconds:Option<f64>,
    pub callback_monotonic_seconds:f64,
    pub capture_delay_seconds:Option<f64>,
    pub capture_clock_verified:bool,
    pub wasapi_qpc:Option<crate::cpal_input::WasapiQpcDiagnostic>,
}

#[cfg(windows)]
struct ResolvedPreparedEnvelope {
    bounds: CaptureBounds,
    plan: CandidateCoverage,
    history_end: u64,
}

#[cfg(windows)]
enum PreparedGuardError { Known(PretriggerError), Unknown(String) }

#[cfg(windows)]
fn derive_prepared_envelope_manifest(template: &CaptureManifest, plan: &CandidateCoverage) -> Result<CaptureManifest, String> {
    if template.version != MANIFEST_VERSION || template.phase != ManifestPhase::Prepared
        || template.sample_rate != plan.candidates().sample_rate || template.expected_frames != plan.target_frames() {
        return Err("prepared template and candidate business target differ".into());
    }
    CaptureManifest::new(template.run_id.clone(), template.audio_data_id.clone(), template.wav_path.clone(),
        template.sample_rate, template.source_channels.clone(), plan.saved_frames(), template.legacy.clone(),
        template.config_snapshot.clone(), template.workorder_snapshot.clone(), template.calibration_snapshot.clone())
        .and_then(|value| value.with_candidate_coverage(plan, None))
        .map_err(|error| format!("candidate manifest: {error}"))
}

/// Ring bytes remain held after an unexpected pin-resource failure, but this
/// prototype has no unpinned copy/ack API and cannot claim recovery complete.
#[cfg(windows)]
pub struct OrphanedPretriggerHistory<'a> {
    pub request: &'a PretriggerRequest,
    pub envelope_manifest: Option<&'a CaptureManifest>,
    pub bounds: CaptureBounds,
    pub start: u64,
    pub end: u64,
    pub reason: &'a str,
}

/// Whether a raw recovery block has already crossed the engine owner boundary.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputCommitState { Committed, NotCommitted, Unknown }

/// A callback-owned source block kept alive for recovery. The caller must
/// persist the entire block and identifying metadata before acknowledging it;
/// a raw block is not a complete business recording.
#[cfg(windows)]
pub struct RawInputRecovery<'a> {
    pub sample_start: u64,
    pub frames: u64,
    pub sample_rate: u32,
    pub stream_generation: Option<u64>,
    /// Unknown also covers an interrupted in-flight engine handoff. Such a
    /// block cannot be safely replayed or deemed committed by inference.
    pub engine_commit_state: InputCommitState,
    pub channels: usize,
    pub callback_monotonic_seconds: f64,
    pub capture_delay_seconds: Option<f64>,
    pub capture_clock_verified: bool,
    pub wasapi_qpc: Option<crate::cpal_input::WasapiQpcDiagnostic>,
    pub samples: &'a [f32],
}

/// Whether captured owner metadata can be interpreted as a coherent frozen
/// worker snapshot. A panic or unresolved history makes it diagnostic only.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawBatchOwnerQuality { MatchedWorkerSnapshot, DiagnosticOnly }

#[cfg(windows)]
struct RetainedRawChunk {
    state: InputCommitState,
    chunk: crate::cpal_input::InputChunk,
}

#[cfg(windows)]
struct RawRecoveryBatchInner {
    generation: crate::stream_generation_registry::GenerationReservation,
    reservation_fingerprint: [u8; 32],
    original_manifest: CaptureManifest,
    sample_rate: u32,
    channels: usize,
    source: SourceRecoveryStatus,
    accepted_through: u64,
    // Captured only when the original engine handoff explicitly returned
    // committed=false. A merely queued or otherwise held block is not proof
    // of the precise rejection boundary.
    rejected_start: Option<u64>,
    queued_at_freeze: usize,
    owners: Vec<(CaptureId, RecoveryMetadata)>,
    owner_quality: RawBatchOwnerQuality,
    blocks: Vec<RetainedRawChunk>,
    has_unknown_commit: bool,
    expected_blocks: usize,
    software_contiguous_to_accepted: bool,
    writer_finalization_allowed: bool,
    complete: bool,
}

/// Immutable handle over the original CPAL pool slots held by the stopped
/// worker. A clone shares samples; no PCM is copied and no slot is released.
/// Bits are the accepted normalized f32 samples, not a claim about the
/// original integer/native device encoding or physical signal. This is a
/// diagnostic recovery snapshot, not a persistence or replay permit.
#[cfg(windows)]
#[derive(Clone)]
#[must_use = "the worker retains the original blocks until recovery is reconciled"]
pub struct RawRecoveryBatch(Arc<RawRecoveryBatchInner>);

#[cfg(windows)]
impl RawRecoveryBatch {
    pub fn len(&self) -> usize { self.0.blocks.len() }
    pub fn is_empty(&self) -> bool { self.0.blocks.is_empty() }
    pub fn generation(&self) -> &crate::stream_generation_registry::GenerationReservation { &self.0.generation }
    pub fn reservation_fingerprint(&self) -> [u8; 32] { self.0.reservation_fingerprint }
    pub fn manifest(&self) -> &CaptureManifest { &self.0.original_manifest }
    pub fn original_manifest(&self) -> &CaptureManifest { &self.0.original_manifest }
    pub fn source_status(&self) -> SourceRecoveryStatus { self.0.source }
    pub fn accepted_through(&self) -> u64 { self.0.accepted_through }
    pub fn queued_at_freeze(&self) -> usize { self.0.queued_at_freeze }
    pub fn owners(&self) -> &[(CaptureId, RecoveryMetadata)] { &self.0.owners }
    pub fn owner_quality(&self) -> RawBatchOwnerQuality { self.0.owner_quality }
    /// A frozen source block has an indeterminate engine handoff. This is an
    /// observation only; it does not prove whether the block was projected.
    pub fn has_unknown_commit(&self) -> bool { self.0.has_unknown_commit }
    /// Software queue numbering only; native/physical loss can predate it.
    pub fn software_contiguous_to_accepted(&self) -> bool { self.0.software_contiguous_to_accepted }
    /// Whether the already-projected writer could safely be finished as
    /// partial without resolving this raw batch.
    pub fn writer_finalization_allowed(&self) -> bool { self.0.writer_finalization_allowed }
    pub(crate) fn same_original_batch(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
    pub fn block(&self, index: usize) -> Option<RawInputRecovery<'_>> {
        let held = self.0.blocks.get(index)?;
        let block = held.chunk.as_audio_block();
        Some(RawInputRecovery {
            sample_start: block.sample_start,
            frames: (block.data.len() / self.0.channels) as u64,
            sample_rate: self.0.sample_rate,
            stream_generation: Some(self.0.generation.generation.get()),
            engine_commit_state: held.state,
            channels: self.0.channels,
            callback_monotonic_seconds: block.callback_monotonic_seconds,
            capture_delay_seconds: block.capture_delay_seconds,
            capture_clock_verified: block.capture_clock_verified,
            wasapi_qpc: held.chunk.wasapi_qpc_diagnostic(),
            samples: block.data,
        })
    }
}

#[cfg(windows)]
struct RawMetadataLimit { bytes: usize }

#[cfg(windows)]
impl std::io::Write for RawMetadataLimit {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.checked_add(bytes.len())
            .filter(|&value| value <= MAX_RAW_BATCH_METADATA_BYTES)
            .ok_or_else(|| std::io::Error::other("raw recovery metadata exceeds 8 MiB"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRecoveryStatus {
    pub source_quiescent: Option<bool>,
    pub pending_start: Option<u64>,
    /// First known unprojected software frame; an earlier Unknown block or
    /// native driver loss may precede it.
    pub first_unprojected_sample: Option<u64>,
    /// The software queue's first rejected frame, only after quiescence. This
    /// does not rule out an earlier native device/driver loss.
    pub first_software_rejected_sample: Option<u64>,
    pub backend_faults: u32,
    pub input_fault: Option<crate::cpal_input::InputFault>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAvailability { Absent, Waiting, Ready }

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecoveryInventory {
    pub capture_id: CaptureId,
    /// The generic history/live acknowledgement paths must not consume v2.
    pub candidate_envelope: bool,
    pub history: RecoveryAvailability,
    pub live: RecoveryAvailability,
    pub live_blocks: usize,
    pub history_frames: Option<u64>,
    pub live_ranges: Vec<(u64, u64)>,
}

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryInventory {
    pub source: SourceRecoveryStatus,
    pub source_stopped: bool,
    pub queued_input_blocks: usize,
    /// Original CPAL slots frozen for an independent raw backup. These remain
    /// owned by the worker and prevent shutdown until separately reconciled.
    pub retained_raw_blocks: usize,
    /// An earlier block already committed to the engine but not the history
    /// ring; it must be recovered before later uncommitted raw input.
    pub committed_input_start: Option<u64>,
    /// An operation panicked while holding this block. Engine commit state is
    /// unknown, so neither replay nor acknowledgement can be inferred.
    pub unknown_input_start: Option<u64>,
    /// These pretrigger recovery cases are not yet consumable by the actor.
    pub pretrigger_pin_retained: bool,
    pub pretrigger_orphaned_range: Option<(u64, u64)>,
    pub pretrigger_outcome_unknown: bool,
    /// A frozen event is known unsubmitted and awaits retry or explicit cancel.
    pub prepared_event_pending: bool,
    /// The count includes any capability whose handoff remains unresolved.
    pub prepared_protections: usize,
    pub prepared_protection_unknown: bool,
    pub raw_ready: bool,
    pub finalization_pending: bool,
    pub sessions: Vec<SessionRecoveryInventory>,
}

#[cfg(windows)]
fn source_recovery_status(
    source_quiescent: Option<bool>, pending_start: Option<u64>, first_unprojected_sample: Option<u64>,
    input_fault: Option<crate::cpal_input::InputFault>, backend_faults: u32, accepted_through: u64,
) -> SourceRecoveryStatus {
    SourceRecoveryStatus { source_quiescent, pending_start, first_unprojected_sample,
        first_software_rejected_sample: if source_quiescent == Some(true)
            && input_fault == Some(crate::cpal_input::InputFault::QueueFull) { Some(accepted_through) } else { None },
        backend_faults, input_fault }
}

#[cfg(windows)]
impl CpalCaptureWorker {
    pub fn open(
        config: &crate::cpal_input::InputConfig,
        writer_queue_capacity: usize,
    ) -> Result<Self, String> {
        Self::open_with_filter(config, writer_queue_capacity, crate::audio::CaptureFilterPolicy::disabled())
    }

    pub(crate) fn open_with_filter(
        config: &crate::cpal_input::InputConfig,
        writer_queue_capacity: usize,
        filter_policy: crate::audio::CaptureFilterPolicy,
    ) -> Result<Self, String> {
        Self::open_with_policy(config, writer_queue_capacity, filter_policy, crate::cpal_input::InputStream::open)
    }

    pub(crate) fn open_for_recording(
        config: &crate::cpal_input::InputConfig,
        writer_queue_capacity: usize,
        filter_policy: crate::audio::CaptureFilterPolicy,
    ) -> Result<Self, String> {
        Self::open_with_policy(config, writer_queue_capacity, filter_policy, crate::cpal_input::InputStream::open_for_recording)
    }

    pub(crate) fn open_for_recording_with_asio_monitor(
        config: &crate::cpal_input::InputConfig,
        writer_queue_capacity: usize,
        filter_policy: crate::audio::CaptureFilterPolicy,
        monitor: crate::cpal_input::AsioMonitorRequest,
    ) -> Result<(Self, Option<String>), String> {
        let mut monitor_error = None;
        let worker = Self::open_with_policy(config, writer_queue_capacity, filter_policy, |config| {
            let (input, error) =
                crate::cpal_input::InputStream::open_for_recording_with_asio_monitor(config, monitor)?;
            monitor_error = error;
            Ok(input)
        })?;
        Ok((worker, monitor_error))
    }

    fn open_with_policy(
        config: &crate::cpal_input::InputConfig,
        writer_queue_capacity: usize,
        filter_policy: crate::audio::CaptureFilterPolicy,
        open_input: impl FnOnce(&crate::cpal_input::InputConfig) -> Result<crate::cpal_input::InputStream, String>,
    ) -> Result<Self, String> {
        let channels = usize::from(config.channels);
        let engine = CaptureEngine::new(config.sample_rate, channels, writer_queue_capacity)?;
        config.validate_buffers()?;
        let input_filter = if filter_policy.highpass_20hz_enabled {
            let highpass = crate::dsp::ChannelHighPassBank::new(
                channels, filter_policy.cutoff_hz(), f64::from(config.sample_rate),
            ).map_err(|error| format!("cannot configure capture high-pass filter: {error:?}"))?;
            let samples = config.max_callback_frames * channels; // Checked by validate_buffers.
            let mut scratch = Vec::new();
            scratch.try_reserve_exact(samples).map_err(|error| error.to_string())?;
            scratch.resize(samples, 0.0);
            // DSP runs on all hardware lanes before the recording and monitor taps.
            let exempt_mask = (0..channels)
                .map(|hw_ch| !filter_policy.filters_channel(hw_ch as u16))
                .collect();
            Some(CaptureInputFilter {
                highpass,
                exempt_mask,
                scratch: scratch.into_boxed_slice(),
                staged_start: None,
            })
        } else {
            None
        };
        let input = open_input(config)?;
        Ok(Self {
            input,
            engine,
            input_filter,
            timeout: std::time::Duration::from_secs(2),
            stop_timeout: std::time::Duration::from_secs(2),
            source_stopped: false,
            priority_warning_sent: false,
            source_quiescent: None,
            pending_finalization: None,
            host: config.host,
            started: false,
            keep_stream_open: false,
            pending_input: None,
            pending_input_rejected: false,
            inflight_input: None,
            inflight_unknown: false,
            committed_input: None,
            raw_diversion: false,
            first_unprojected_sample: None,
            pretrigger: None,
            raw_recovery_batch: None,
            unknown_retirement: None,
            #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
            test_uncommitted_failure_frame: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn synthetic_unstarted_for_retirement(
        config: &crate::cpal_input::InputConfig, writer_queue_capacity: usize,
    ) -> Result<Self, String> {
        Self::open_with_policy(config, writer_queue_capacity, crate::audio::CaptureFilterPolicy::disabled(),
            crate::cpal_input::InputStream::synthetic_unstarted)
    }

    #[cfg(test)]
    pub(crate) fn synthetic_retirement_source_failure(&mut self) {
        self.engine.fail_source("injected prestart source failure".into());
    }

    #[cfg(test)]
    pub(crate) fn synthetic_retirement_defer_wasapi(&mut self) -> std::sync::mpsc::SyncSender<Option<String>> {
        self.input.synthetic_defer_teardown()
    }

    #[cfg(test)]
    pub(crate) fn synthetic_retirement_defer_asio(&mut self) -> std::sync::mpsc::SyncSender<Result<(), String>> {
        self.input.synthetic_defer_asio_teardown()
    }

    #[cfg(test)]
    pub(crate) fn synthetic_retirement_failed_start(&mut self, samples: &[f32]) -> Result<(), String> {
        self.start_with(|input| input.synthetic_start(&[samples], Err("injected start failure".into())))
    }

    #[cfg(test)]
    pub(crate) fn synthetic_retirement_queued(&self) -> (usize, u64) {
        (self.input.queued_blocks(), self.input.accepted_through())
    }

    #[cfg(test)]
    pub(crate) fn synthetic_recovery_start(&mut self) -> Result<(), String> {
        self.start_with(|input| input.synthetic_start(&[], Ok(())))
    }

    #[cfg(test)]
    pub(crate) fn synthetic_recovery_push(&mut self, samples: &[f32]) {
        self.input.synthetic_push(samples, None);
    }

    #[cfg(test)]
    pub(crate) fn synthetic_recovery_fail_writer(&mut self, id: CaptureId) {
        self.engine.sessions.get_mut(&id).expect("synthetic reserved session").failed = true;
        self.engine.fail_source("injected writer failure".into());
    }

    pub(crate) fn try_share_wasapi_monitor(&self) -> Result<crate::audio_process_lease::WasapiMonitorPermit, String> {
        self.input.try_share_wasapi_monitor()
    }

    pub fn start(&mut self) -> Result<(), String> {
        self.start_with(crate::cpal_input::InputStream::start)
    }

    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    pub(crate) fn set_test_uncommitted_failure_frame(&mut self, threshold: u64) -> Result<(), String> {
        if self.started || self.source_stopped || self.pending_input.is_some()
            || self.inflight_input.is_some() || self.committed_input.is_some()
            || self.test_uncommitted_failure_frame.is_some() || self.engine.test_mixed_admission.is_some()
            || self.engine.test_unknown_failure_frame.is_some() {
            return Err("test raw failure must be configured once before source start".into());
        }
        self.test_uncommitted_failure_frame = Some(threshold);
        Ok(())
    }

    /// Test fixture only: once a normally synced positive prefix exists,
    /// simulate writer-channel Full and pending-command allocation failure at
    /// or after this absolute source frame. The following real queued input
    /// block is rejected before projection by the existing raw test hook.
    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    pub(crate) fn set_test_mixed_admission_failure_frame(&mut self, threshold: u64) -> Result<(), String> {
        if threshold == 0 || self.started || self.source_stopped || self.pending_input.is_some()
            || self.inflight_input.is_some() || self.committed_input.is_some()
            || self.test_uncommitted_failure_frame.is_some() || self.engine.test_mixed_admission.is_some()
            || self.engine.test_unknown_failure_frame.is_some() {
            return Err("test mixed failure must be configured once before source start".into());
        }
        self.engine.test_mixed_admission = Some(MixedAdmissionFixture {
            after_sample: threshold, waiting_since: None,
            inject_next_data_reservation_failure: false, fired: false,
        });
        Ok(())
    }

    /// Test fixture only: process an ordinary source block at or after the
    /// absolute frame threshold through the real engine, then panic before
    /// the worker acknowledges the input slot. The regular panic guard keeps
    /// that slot as Unknown; no commit state is manufactured for recovery.
    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    pub(crate) fn set_test_unknown_failure_frame(&mut self, threshold: u64) -> Result<(), String> {
        if self.started || self.source_stopped || self.pending_input.is_some()
            || self.inflight_input.is_some() || self.committed_input.is_some()
            || self.test_uncommitted_failure_frame.is_some() || self.engine.test_mixed_admission.is_some()
            || self.engine.test_unknown_failure_frame.is_some() {
            return Err("test unknown failure must be configured once before source start".into());
        }
        self.engine.test_unknown_failure_frame = Some(threshold);
        Ok(())
    }

    pub(crate) fn attach_live_preview(&mut self, id: CaptureId, preview: LivePreviewSender) {
        self.engine.attach_live_preview(id, preview);
    }

    pub(crate) fn attach_live_monitor(&mut self, id: CaptureId, monitor: LiveMonitorSender) -> bool {
        self.started && !self.source_stopped
            && self.engine.attach_live_monitor(id, monitor, self.input.stream_clock_origin())
    }

    fn start_with(
        &mut self,
        start: impl FnOnce(&mut crate::cpal_input::InputStream) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Err(error) = start(&mut self.input) {
            self.engine
                .fail_source(format!("cannot start input stream: {error}"));
            return Err(error);
        }
        self.started = true;
        Ok(())
    }

    /// Fixed WASAPI can certify a completed prefix while continuing to pump a
    /// shared, prewarmed input. ASIO has no such independent cutoff proof.
    /// Configure before starting; the owner must pump even with no sessions.
    pub fn set_keep_stream_open(&mut self, keep_open: bool) -> Result<(), String> {
        if self.started || self.source_stopped { return Err("configure stream lifetime before starting capture".into()); }
        if !keep_open && self.pretrigger.is_some() { return Err("pretrigger requires the stream to stay open".into()); }
        if keep_open && (self.host != crate::cpal_input::HostKind::Wasapi || !self.input.supports_clean_prefix()) {
            return Err("prewarmed shared capture requires a fixed WASAPI input with prefix certification".into());
        }
        self.keep_stream_open = keep_open;
        Ok(())
    }

    /// Preallocate an optional ring for an already generation-bound, fixed
    /// WASAPI stream. Every callback remains independent of the ring: the
    /// worker alone writes it after the engine accepts each input block.
    /// This prototype does not provide a process-wide multi-worker budget.
    pub fn enable_pretrigger(&mut self, options: PretriggerOptions) -> Result<(), String> {
        if self.started || self.source_stopped || !self.keep_stream_open || self.pretrigger.is_some()
            || self.host != crate::cpal_input::HostKind::Wasapi
            || self.engine.coordinator.next_sample() != 0 || !self.engine.sessions.is_empty() {
            return Err("pretrigger requires an unstarted, fixed, generation-bound WASAPI stream".into());
        }
        let generation = self.engine.stream_generation.ok_or("set stream generation before enabling pretrigger")?;
        self.pretrigger = Some(PretriggerState::new(generation, self.engine.sample_rate, self.engine.input_channels, options)?);
        Ok(())
    }

    pub fn set_checkpoint_interval(&mut self, interval: Duration) -> Result<(), String> {
        self.engine.set_checkpoint_interval(interval)
    }

    /// Set a generation unique to this particular source open before starting.
    /// The creator, not this worker, is responsible for never reusing it.
    pub fn set_stream_generation(&mut self, generation: u64) -> Result<(), String> {
        if self.started || self.source_stopped { return Err("set stream generation before starting capture".into()); }
        self.engine.set_stream_generation(generation)
    }

    /// Obtain the generation-bound capability before preparing a reserved
    /// writer off the capture thread. It carries no physical-clock approval.
    pub fn reserved_capture_owner(&self) -> Result<ReservedCaptureOwner, String> {
        if self.engine.stream_generation.is_none() || self.source_stopped || self.inflight_unknown
            || self.inflight_input.is_some() || self.committed_input.is_some() || self.engine.failure().is_some() {
            return Err("set a stream generation and resolve source failures before preparing".into());
        }
        Ok(self.engine.reserved_capture_owner())
    }

    fn validate_unstarted_empty(
        &self, generation: Option<u64>, owner: Option<&ReservedCaptureOwner>,
    ) -> Result<(), String> {
        if generation == Some(0) || self.engine.stream_generation != generation {
            return Err("preparation generation does not match this input".into());
        }
        if owner.is_some_and(|owner| !Arc::ptr_eq(&owner.marker, &self.engine.reserved_owner_marker)
            || generation.is_none() || owner.stream_generation != generation) {
            return Err("reserved owner belongs to another input or generation".into());
        }
        if self.started || self.source_stopped || self.source_quiescent.is_some()
            || self.pending_finalization.is_some() || !self.input.never_started_and_empty()
            || self.pending_input.is_some() || self.pending_input_rejected || self.inflight_input.is_some()
            || self.inflight_unknown || self.committed_input.is_some() || self.raw_diversion
            || self.first_unprojected_sample.is_some() || self.raw_recovery_batch.is_some()
        {
            return Err("input start or queued source ownership cannot be ruled out".into());
        }
        if self.engine.finishing || !self.engine.sessions.is_empty()
            || self.engine.coordinator.owner_count() != 0 || self.engine.coordinator.next_sample() != 0
            || !self.engine.journal_identities.is_empty() || self.engine.reserved_unknown.is_some()
            || self.engine.history_batch_bytes() != 0 || self.engine.live_preview.is_some()
            || self.engine.live_monitor.is_some() || self.engine.retain_candidate_evidence
            || self.engine.retain_reserved_history_evidence
        {
            return Err("writer, session or recovery ownership cannot be ruled out".into());
        }
        if self.pretrigger.as_ref().is_some_and(|history| {
            history.ring.retained_range().is_some() || history.ring.fault().is_some()
                || !history.packet_times.is_empty() || !history.intents.is_empty()
                || !history.prepared.is_empty() || history.retained_pin.is_some()
                || history.orphaned_range.is_some()
        }) {
            return Err("pretrigger sample or event ownership cannot be ruled out".into());
        }
        Ok(())
    }

    /// Stop an empty never-started source without draining the normal capture
    /// queue. This must run on the source's owner thread; timeout retains it.
    pub(crate) fn retire_unstarted_empty(
        &mut self, generation: Option<u64>, owner: Option<&ReservedCaptureOwner>, timeout: Duration,
    ) -> EmptySourceRetirement {
        if let Err(error) = self.validate_unstarted_empty(generation, owner) {
            return EmptySourceRetirement::Unconfirmed(error);
        }
        let report = self.input.stop_unstarted(timeout);
        if self.input.closed_and_quiescent(&report) {
            if let Err(error) = self.validate_unstarted_empty(generation, owner) {
                return EmptySourceRetirement::Unconfirmed(error);
            }
            return EmptySourceRetirement::Released(report);
        }
        if self.input.retirement_close_invalid() {
            return EmptySourceRetirement::Unconfirmed("native close contradicted an active application callback".into());
        }
        if self.input.stop_waiting() {
            EmptySourceRetirement::Pending
        } else {
            EmptySourceRetirement::Unconfirmed(format!("native input close is not confirmed: {report:?}"))
        }
    }

    pub fn request(
        &mut self,
        duration: f64,
        channels: Vec<usize>,
        directory: PathBuf,
    ) -> Result<CaptureId, String> {
        self.request_at(duration, channels, directory, Instant::now())
    }

    /// The caller captures the trigger time before queueing the command. If
    /// the stream was not ready or has already discarded the relevant input,
    /// reject the request instead of silently shifting the recording window.
    pub fn request_at(
        &mut self,
        duration: f64,
        channels: Vec<usize>,
        directory: PathBuf,
        trigger: Instant,
    ) -> Result<CaptureId, String> {
        self.latch_abandoned_inflight();
        if self.source_stopped || self.inflight_input.is_some() || self.committed_input.is_some() {
            return Err("capture stream has stopped".into());
        }
        let requested_at = self.input.trigger_seconds(trigger)?;
        self.engine.request(
            duration,
            requested_at,
            channels,
            directory,
        )
    }

    pub fn request_journaled_at(
        &mut self,
        duration: f64,
        channels: Vec<usize>,
        directory: PathBuf,
        trigger: Instant,
        manifest: CaptureManifest,
    ) -> Result<CaptureId, String> {
        self.latch_abandoned_inflight();
        if self.source_stopped || self.inflight_input.is_some() || self.committed_input.is_some() {
            return Err("capture stream is stopped or has unresolved input".into());
        }
        let requested_at = self.input.trigger_seconds(trigger)?;
        self.engine.request_journaled(duration, requested_at, channels, directory, manifest)
    }

    /// Submit an already prepared owner using the original trigger Instant.
    /// Locally rejected triggers return the same unsubmitted writer.
    pub fn request_prepared_reserved_at(&mut self, duration: f64, channels: Vec<usize>, trigger: Instant,
        prepared: PreparedReservedCapture) -> Result<CaptureId, PreparedReservedRequestError> {
        self.latch_abandoned_inflight();
        if self.engine.stream_generation.is_none() || self.source_stopped || self.inflight_unknown
            || self.inflight_input.is_some() || self.committed_input.is_some() {
            return Err(PreparedReservedRequestError::NotSubmitted {
                reason:"capture stream is stopped, lacks a generation or has unresolved input".into(), prepared });
        }
        let requested_at = match self.input.trigger_seconds(trigger) {
            Ok(value) => value,
            Err(reason) => return Err(PreparedReservedRequestError::NotSubmitted { reason, prepared }),
        };
        self.engine.request_prepared_reserved(duration, requested_at, channels, prepared)
    }

    /// Install the prepared owner at frame zero before the input can accept
    /// its first callback. This is a source coordinate, not event alignment.
    pub(crate) fn request_prepared_reserved_from_source_start(
        &mut self,
        duration: f64,
        channels: Vec<usize>,
        prepared: PreparedReservedCapture,
    ) -> Result<CaptureId, PreparedReservedRequestError> {
        self.latch_abandoned_inflight();
        if self.started || self.source_stopped || !self.input.can_arm_fresh_source()
            || self.engine.stream_generation.is_none() || self.keep_stream_open || self.pretrigger.is_some()
            || self.inflight_unknown || self.pending_input.is_some()
            || self.inflight_input.is_some() || self.committed_input.is_some() {
            return Err(PreparedReservedRequestError::NotSubmitted {
                reason: "source-start capture requires a fresh reserved input stream".into(),
                prepared,
            });
        }
        let start = CaptureStart::FreshSource(self.input.monotonic_seconds());
        self.engine.request_prepared_reserved_with_start(duration, start, channels, prepared)
    }

    /// Receive the existing stopped writer without releasing its WAV/journal
    /// locks. Unresolved source or history ownership remains a recovery gate.
    pub fn take_reserved_finalizer(&mut self, id: CaptureId)
        -> Result<Option<crate::journaled_wav::ReservedCaptureFinalizer>, String> {
        if self.raw_recovery_batch.is_some() && !self.frozen_raw_allows_live_snapshot() {
            return Err("frozen raw input still requires recovery".into());
        }
        self.latch_abandoned_inflight();
        if self.pending_input.is_some() || self.inflight_input.is_some() || self.inflight_unknown
            || self.committed_input.is_some() || self.pending_finalization.is_some()
            || self.pretrigger_ownership_unresolved() {
            return Err("source input or history still has unresolved ownership".into());
        }
        self.engine.take_reserved_finalizer(id)
    }

    /// Freeze static envelope fields and reserve their in-process identity
    /// before starting the source. No QPC event, writer, WAV, or persistent DB
    /// reservation is created here. This prototype cannot arm more requests
    /// after the stream starts and cannot guarantee cross-process uniqueness.
    pub fn prepare_envelope(&mut self, request: StaticEnvelopeRequest) -> Result<PreparedEnvelope, PretriggerError> {
        self.prepare_envelope_with_packet_reserve(request, |buffer, count|
            buffer.try_reserve_exact(count).map_err(|_| ()))
    }

    /// Prepare an exact single-window history slot for the already-held WAV.
    /// This is fixed-WASAPI-only and must be called before source start. The
    /// original writer and its issuing engine are bound by private identity.
    pub fn prepare_reserved_history(&mut self, duration_seconds:f64, channels:Vec<usize>,
        writer:&PreparedReservedCapture) -> Result<PreparedReservedHistory, PretriggerError> {
        if !self.engine.sessions.is_empty() {
            return Err(PretriggerError::InvalidRequest("reserved history requires a single-owner engine".into()));
        }
        if !Arc::ptr_eq(&writer.factory.owner.marker, &self.engine.reserved_owner_marker)
            || writer.factory.owner.stream_generation != self.engine.stream_generation {
            return Err(PretriggerError::InvalidRequest("reserved writer belongs to another source".into()));
        }
        let manifest = writer.logical_manifest().clone();
        let directory = manifest.wav_path.parent().ok_or_else(||
            PretriggerError::InvalidRequest("reserved WAV directory is missing".into()))?.to_owned();
        let prepared = self.prepare_envelope(StaticEnvelopeRequest {
            duration_seconds, channels, directory, manifest,
        })?;
        self.pretrigger.as_mut().expect("prepared history exists").prepared[prepared.slot].reserved_history = true;
        Ok(PreparedReservedHistory { prepared, factory:Arc::clone(&writer.factory) })
    }

    fn prepare_envelope_with_packet_reserve<F>(&mut self, request: StaticEnvelopeRequest, reserve:F)
        -> Result<PreparedEnvelope, PretriggerError>
    where F:FnOnce(&mut Vec<CandidatePacketEvidence>, usize) -> Result<(), ()> {
        let history = self.pretrigger.as_ref().ok_or(PretriggerError::Disabled)?;
        if self.started || self.source_stopped || !self.keep_stream_open || history.disabled
            || self.pending_input.is_some() || self.inflight_input.is_some() || self.committed_input.is_some()
            || self.engine.failure().is_some() {
            return Err(PretriggerError::SourceUnavailable);
        }
        if history.intents.iter().any(|intent| intent.result.is_none())
            || history.prepared.iter().any(|slot| slot.status == PreparedEnvelopeStatus::OutcomeUnknown) {
            return Err(PretriggerError::OutcomeUnknown);
        }
        if history.retained_pin.is_some() { return Err(PretriggerError::RetainedPin); }
        if history.orphaned_range.is_some() { return Err(PretriggerError::OrphanedHistory); }
        if history.intents.len().saturating_add(history.prepared.len()) >= history.max_requests {
            return Err(PretriggerError::CapacityReached);
        }
        let generation = self.engine.stream_generation.ok_or(PretriggerError::GenerationMismatch)?;
        if generation == 0 || generation != history.ring.generation() { return Err(PretriggerError::GenerationMismatch); }
        let (target_frames, manifest_digest, manifest_bytes) = validate_pretrigger_static(
            StaticPretriggerRef { duration_seconds:request.duration_seconds, channels:&request.channels,
                directory:&request.directory, manifest:&request.manifest }, self.engine.sample_rate, self.engine.input_channels)?;
        if manifest_bytes > MAX_RECOVERY_MANIFEST_BYTES - MAX_PREPARED_ENVELOPE_OVERHEAD_BYTES {
            return Err(PretriggerError::InvalidRequest("prepared template leaves insufficient space for v2 coverage".into()));
        }
        let warmup_frames = frames_for_duration(self.engine.sample_rate, crate::audio::SESSION_WARMUP_SECONDS)
            .map_err(|error| PretriggerError::InvalidRequest(format!("invalid prepared warmup: {error}")))?;
        let maximum_packets = history.max_packets;
        let minimum_bytes = maximum_packets.checked_mul(std::mem::size_of::<CandidatePacketEvidence>())
            .and_then(|bytes| history.accounted_bytes.checked_add(bytes))
            .filter(|bytes| *bytes <= history.memory_limit_bytes).ok_or(PretriggerError::CapacityReached)?;
        let mut timing_packets = Vec::new();
        reserve(&mut timing_packets, maximum_packets).map_err(|_| PretriggerError::CapacityReached)?;
        if timing_packets.capacity() < maximum_packets || !timing_packets.is_empty() {
            return Err(PretriggerError::CapacityReached);
        }
        let accounted_bytes = timing_packets.capacity().checked_mul(std::mem::size_of::<CandidatePacketEvidence>())
            .and_then(|bytes| history.accounted_bytes.checked_add(bytes))
            .filter(|bytes| *bytes >= minimum_bytes && *bytes <= history.memory_limit_bytes)
            .ok_or(PretriggerError::CapacityReached)?;
        let permit = self.engine.reserve_journal_identity(&request.manifest).map_err(pretrigger_reservation_error)?;
        let history = self.pretrigger.as_mut().expect("pretrigger checked above");
        let slot = history.prepared.len();
        history.prepared.push(PreparedEnvelopeSlot { request, target_frames, warmup_frames, manifest_digest,
            permit:Some(permit), status:PreparedEnvelopeStatus::Ready, observation:None, envelope_manifest:None,
            reservation:None, timing_packets, timing:None, reserved_history:false });
        history.accounted_bytes = accounted_bytes;
        Ok(PreparedEnvelope { authority:Arc::clone(&history.authority), slot, generation, digest:manifest_digest })
    }

    /// Read-only status. IDs and their states are remembered only for this
    /// worker lifetime; Accepted does not imply disk or business completion.
    pub fn prepared_envelope_status(&self, run_id: &str) -> Option<PreparedEnvelopeStatus> {
        self.pretrigger.as_ref()?.prepared.iter()
            .find(|slot| slot.request.manifest.run_id == run_id).map(|slot| slot.status)
    }

    /// Read-only in-process evidence. A caller must release this borrow before
    /// pumping input; no file I/O or persistence receipt is implied.
    pub fn prepared_timing_evidence(&self, run_id:&str) -> Result<Option<CandidateTimingEvidence<'_>>, String> {
        let Some(history) = &self.pretrigger else { return Ok(None); };
        let Some(slot) = history.prepared.iter().find(|slot| slot.request.manifest.run_id == run_id) else { return Ok(None); };
        let Some(timing) = &slot.timing else { return Ok(None); };
        Ok(Some(CandidateTimingEvidence {
            model_version:crate::pretrigger_alignment::RETAINED_CANDIDATE_MODEL_VERSION,
            observation:timing.observation, stream_generation:timing.stream_generation, scan_cursor:timing.scan_cursor,
            retained:timing.retained.clone(), ring_fault:timing.ring_fault,
            sample_rate:timing.sample_rate, target_frames:timing.target_frames, warmup_frames:timing.warmup_frames,
            requested_monotonic_seconds_bits:timing.requested_monotonic_seconds_bits,
            outcome:timing.outcome, candidate_error:timing.candidate_error.as_ref(),
            bounds:timing.bounds, plan:timing.plan.as_ref(), packets:&slot.timing_packets,
        }))
    }

    /// Explicitly abandon a known-unsubmitted bound event. The immutable ID
    /// remains reserved as a tombstone for this worker lifetime; this does not
    /// claim that the event's audio was recorded.
    pub fn cancel_bound_envelope(&mut self, bound: BoundEnvelope) -> Result<(), PreparedEnvelopeError> {
        if self.raw_recovery_batch.is_some() {
            return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound });
        }
        self.latch_abandoned_inflight();
        if self.pretrigger.as_ref().is_some_and(|history| Arc::ptr_eq(&bound.prepared.authority, &history.authority)
            && history.prepared.get(bound.prepared.slot).is_some_and(|slot| slot.status == PreparedEnvelopeStatus::OutcomeUnknown)) {
            return Err(PreparedEnvelopeError::OutcomeUnknown { reason:"prepared event outcome is unknown".into() });
        }
        if self.inflight_input.is_some() || self.committed_input.is_some() || self.pending_input.is_some()
            || (self.source_stopped && (self.source_quiescent != Some(true)
                || self.pending_finalization.is_some() || self.input.queued_blocks() != 0))
            || (!self.source_stopped && (self.engine.failure().is_some()
                || self.pretrigger.as_ref().is_some_and(|history| history.disabled))) {
            return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound });
        }
        let Some(history) = self.pretrigger.as_mut() else {
            return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::Disabled, bound });
        };
        if !Arc::ptr_eq(&bound.prepared.authority, &history.authority) {
            return Err(PreparedEnvelopeError::NotSubmitted {
                reason:PretriggerError::InvalidRequest("prepared token belongs to a different worker".into()), bound });
        }
        let Some(slot) = history.prepared.get_mut(bound.prepared.slot) else {
            return Err(PreparedEnvelopeError::NotSubmitted {
                reason:PretriggerError::InvalidRequest("prepared slot is unavailable".into()), bound });
        };
        if !matches!(slot.status, PreparedEnvelopeStatus::Ready | PreparedEnvelopeStatus::Bound)
            || slot.permit.is_none() || slot.manifest_digest != bound.prepared.digest
            || (slot.status == PreparedEnvelopeStatus::Bound && slot.observation != Some(bound.observation)) {
            return Err(PreparedEnvelopeError::OutcomeUnknown { reason:"prepared slot is already resolved or uncertain".into() });
        }
        slot.observation = Some(bound.observation);
        if let Some(reservation) = slot.reservation {
            slot.status = PreparedEnvelopeStatus::OutcomeUnknown;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| history.ring.cancel_retention(reservation)));
            match outcome {
                Ok(Ok(())) => slot.reservation = None,
                Ok(Err(_)) => {
                    slot.status = PreparedEnvelopeStatus::Bound;
                    return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound });
                }
                Err(_) => {
                    self.freeze_prepared_source("prepared guard cancellation outcome is unknown");
                    return Err(PreparedEnvelopeError::OutcomeUnknown { reason:"prepared guard cancellation outcome is unknown".into() });
                }
            }
        }
        slot.status = PreparedEnvelopeStatus::Cancelled;
        drop(slot.permit.take());
        Ok(())
    }

    /// If a bound token was lost during a caller unwind, an operator can
    /// explicitly abandon the recorded, known-unsubmitted event after source
    /// quiescence. This cannot cancel or reissue an unknown/accepted request.
    pub fn cancel_stopped_bound_envelope(&mut self, run_id: &str) -> Result<(), String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before cancellation".into()); }
        if self.inflight_input.is_some() || self.committed_input.is_some() || self.pending_input.is_some()
            || self.pending_finalization.is_some() || self.input.queued_blocks() != 0 {
            return Err("source recovery input remains unresolved".into());
        }
        let history = self.pretrigger.as_mut().ok_or("pretrigger is disabled")?;
        let slot = history.prepared.iter_mut().find(|slot| slot.request.manifest.run_id == run_id)
            .ok_or("prepared run not found")?;
        if slot.status != PreparedEnvelopeStatus::Bound || slot.observation.is_none() || slot.permit.is_none() {
            return Err("prepared event is not known unsubmitted".into());
        }
        if let Some(reservation) = slot.reservation {
            slot.status = PreparedEnvelopeStatus::OutcomeUnknown;
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| history.ring.cancel_retention(reservation))) {
                Ok(Ok(())) => slot.reservation = None,
                Ok(Err(error)) => {
                    slot.status = PreparedEnvelopeStatus::Bound;
                    return Err(format!("cannot cancel retained history: {error:?}"));
                }
                Err(_) => {
                    history.disabled = true;
                    self.engine.retain_candidate_evidence = true;
                    self.engine.fail_source("prepared guard cancellation outcome is unknown".into());
                    return Err("prepared guard cancellation outcome is unknown".into());
                }
            }
        }
        slot.status = PreparedEnvelopeStatus::Cancelled;
        drop(slot.permit.take());
        Ok(())
    }

    fn resolve_prepared_envelope(&self, bound: &BoundEnvelope,
        candidate_error:&mut Option<crate::pretrigger_alignment::CandidateError>,
        requested_monotonic_seconds_bits:&mut Option<u64>) -> Result<ResolvedPreparedEnvelope, PretriggerError> {
        use crate::pretrigger_alignment::{retained_candidates, CandidateError};
        let history = self.pretrigger.as_ref().ok_or(PretriggerError::Disabled)?;
        if !Arc::ptr_eq(&bound.prepared.authority, &history.authority) {
            return Err(PretriggerError::InvalidRequest("prepared token belongs to a different worker".into()));
        }
        let slot = history.prepared.get(bound.prepared.slot)
            .ok_or_else(|| PretriggerError::InvalidRequest("prepared slot is unavailable".into()))?;
        if slot.status != PreparedEnvelopeStatus::Bound || slot.permit.is_none()
            || slot.observation != Some(bound.observation)
            || slot.manifest_digest != bound.prepared.digest {
            return Err(PretriggerError::OutcomeUnknown);
        }
        if history.intents.iter().any(|intent| intent.result.is_none())
            || history.prepared.iter().any(|candidate| candidate.status == PreparedEnvelopeStatus::OutcomeUnknown) {
            return Err(PretriggerError::OutcomeUnknown);
        }
        if history.retained_pin.is_some() { return Err(PretriggerError::RetainedPin); }
        if history.orphaned_range.is_some() { return Err(PretriggerError::OrphanedHistory); }
        if !self.started || !self.keep_stream_open || self.source_stopped || history.disabled
            || self.pending_input.is_some() || self.inflight_input.is_some() || self.committed_input.is_some()
            || self.source_failure().is_some() {
            return Err(PretriggerError::SourceUnavailable);
        }
        let event = bound.observation;
        if bound.prepared.generation == 0 || event.trigger.generation != bound.prepared.generation
            || self.engine.stream_generation != Some(bound.prepared.generation)
            || history.ring.generation() != bound.prepared.generation {
            return Err(PretriggerError::GenerationMismatch);
        }
        let requested_at = self.input.trigger_seconds(event.observed_at).map_err(PretriggerError::InvalidRequest)?;
        *requested_monotonic_seconds_bits = Some(requested_at.to_bits());
        let cursor = self.engine.coordinator.next_sample();
        let retained = history.ring.retained_range().ok_or(PretriggerError::NeedMoreAudio)?;
        if retained.end != cursor || history.ring.fault().is_some() { return Err(PretriggerError::SourceUnavailable); }
        let candidates = retained_candidates(&history.ring, event.trigger, event.assumed_errors,
            event.max_adjacent_error_ns).map_err(|error| {
                *candidate_error = Some(error.clone());
                match error {
                CandidateError::HistoryUnavailable => PretriggerError::HistoryUnavailable,
                CandidateError::NeedMoreAudio => PretriggerError::NeedMoreAudio,
                CandidateError::Ring(crate::pretrigger_ring::RingError::GenerationMismatch) => PretriggerError::GenerationMismatch,
                _ => PretriggerError::UnusableTimestamp,
            }})?;
        let plan = CandidateCoverage::new(candidates, slot.target_frames)
            .map_err(|error| PretriggerError::InvalidRequest(format!("invalid candidate coverage: {error:?}")))?;
        if plan.warmup_frames() != slot.warmup_frames {
            return Err(PretriggerError::InvalidRequest("prepared warmup differs from the candidate model".into()));
        }
        let attach = candidates.earliest;
        let mut matched_packet = None;
        history.ring.visit_retained_packets(event.trigger.generation, |packet| {
            if packet.packet_start <= attach && attach < packet.packet_end {
                matched_packet = Some((packet.packet_start, packet.packet_end));
            }
        }).map_err(|_| PretriggerError::UnusableTimestamp)?;
        let (packet_start, packet_end) = matched_packet.ok_or(PretriggerError::UnusableTimestamp)?;
        let capture_start = history.packet_times.iter().find_map(|packet| {
            (packet.start == packet_start && packet.end == packet_end).then_some(packet.capture_start_seconds).flatten()
        }).ok_or(PretriggerError::UnusableTimestamp)?;
        let attach_seconds = capture_start + (attach - packet_start) as f64 / f64::from(self.engine.sample_rate);
        if !attach_seconds.is_finite() || attach_seconds < 0.0 { return Err(PretriggerError::UnusableTimestamp); }
        let range = plan.saved_range();
        let history_end = range.end.min(cursor).max(range.start);
        if history_end > range.start && range.start < retained.start { return Err(PretriggerError::HistoryUnavailable); }
        let bounds = CaptureBounds { requested_monotonic_seconds:requested_at, attach_sample:attach,
            attach_monotonic_seconds:attach_seconds, timing_quality:crate::audio::TimingQuality::UnverifiedCaptureClock,
            warmup_frames:plan.warmup_frames(), target_frames:plan.saved_frames(),
            retained_start:range.start, retained_end:range.end };
        Ok(ResolvedPreparedEnvelope { bounds, plan, history_end })
    }

    /// Submit exactly the event frozen into this one-use token. Only a
    /// known-unsubmitted outcome returns the same bound event for retry.
    /// This prototype still copies history and starts a writer after the
    /// event; it does not guarantee any capture scheduling deadline.
    pub fn submit_prepared_envelope(&mut self, prepared: PreparedEnvelope, observation: PretriggerObservation)
        -> Result<PretriggerAccepted, PreparedEnvelopeError> {
        self.retry_prepared_envelope(prepared.bind(observation))
    }

    /// Retry the exact immutable event returned by a known-unsubmitted result.
    pub fn retry_prepared_envelope(&mut self, bound: BoundEnvelope)
        -> Result<PretriggerAccepted, PreparedEnvelopeError> {
        if self.raw_recovery_batch.is_some() {
            return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound });
        }
        self.latch_abandoned_inflight();
        self.submit_prepared_envelope_with_pin(bound, |ring, guard, plan| ring.resolve_retention(guard, plan),
            |engine, bounds, channels, directory, manifest, plan, ring, generation, pin, permit| {
                engine.request_prepared_envelope_history(bounds, channels, directory, manifest, plan, ring, generation, pin, permit)
            })
    }

    fn submit_prepared_envelope_with_pin<P, F>(&mut self, bound: BoundEnvelope, pin_history: P, handoff: F)
        -> Result<PretriggerAccepted, PreparedEnvelopeError>
    where P: FnOnce(&mut PretriggerRing, RetentionGuardId, &CandidateCoverage) -> Result<RetentionResolution, RetentionResolveError>,
        F: FnOnce(&mut CaptureEngine, CaptureBounds, Vec<usize>, PathBuf, CaptureManifest, &CandidateCoverage,
            &mut PretriggerRing, u64, Option<PinId>, JournalPermit) -> Result<CaptureId, String> {
        self.submit_prepared_envelope_with_hooks(bound, || {}, || {}, pin_history, handoff)
    }

    fn freeze_bound_planning_panic(&mut self, bound: &BoundEnvelope, reason: &str) {
        if let Some(history) = self.pretrigger.as_mut() {
            if Arc::ptr_eq(&bound.prepared.authority, &history.authority)
                && history.prepared.get(bound.prepared.slot).is_some_and(|slot|
                    slot.status == PreparedEnvelopeStatus::Bound && slot.observation == Some(bound.observation)) {
                history.disabled = true;
                self.engine.fail_source(reason.to_owned());
            }
        }
    }

    fn freeze_prepared_source(&mut self, reason: &str) {
        if self.pretrigger.as_ref().is_some_and(|history| history.prepared.iter()
            .any(|slot| slot.status == PreparedEnvelopeStatus::OutcomeUnknown)) {
            self.engine.retain_candidate_evidence = true;
        }
        if let Some(history) = &mut self.pretrigger { history.disabled = true; }
        self.engine.fail_source(reason.to_owned());
        // Prevent the callback queue from continuing indefinitely when no
        // ring slot could be installed. A non-quiescent stop remains explicit.
        if !self.source_stopped { self.stop_inner(SourceFinish::Partial, self.stop_timeout, None); }
    }

    /// A valid bound event is protected before any candidate scan can return
    /// NeedMoreAudio. The capability is written directly into its stable slot.
    fn ensure_prepared_guard(&mut self, bound: &BoundEnvelope) -> Result<RetentionGuardId, PreparedGuardError> {
        self.ensure_prepared_guard_with(bound, || {})
    }

    fn ensure_prepared_guard_with<F>(&mut self, bound: &BoundEnvelope, after_reserve: F)
        -> Result<RetentionGuardId, PreparedGuardError> where F: FnOnce() {
        let Some(history) = self.pretrigger.as_ref() else { return Err(PreparedGuardError::Known(PretriggerError::Disabled)); };
        if !Arc::ptr_eq(&bound.prepared.authority, &history.authority) {
            return Err(PreparedGuardError::Known(PretriggerError::InvalidRequest("prepared token belongs to a different worker".into())));
        }
        let Some(slot) = history.prepared.get(bound.prepared.slot) else {
            return Err(PreparedGuardError::Known(PretriggerError::InvalidRequest("prepared slot is unavailable".into())));
        };
        if slot.status != PreparedEnvelopeStatus::Bound || slot.permit.is_none()
            || slot.observation != Some(bound.observation) || slot.manifest_digest != bound.prepared.digest {
            return Err(PreparedGuardError::Unknown("prepared event state is uncertain".into()));
        }
        if bound.prepared.generation == 0 || bound.observation.trigger.generation != bound.prepared.generation
            || self.engine.stream_generation != Some(bound.prepared.generation)
            || history.ring.generation() != bound.prepared.generation {
            return Err(PreparedGuardError::Known(PretriggerError::GenerationMismatch));
        }
        let cursor = self.engine.coordinator.next_sample();
        let usable = self.started && self.keep_stream_open && !self.source_stopped && !history.disabled
            && self.pending_input.is_none() && self.inflight_input.is_none() && self.committed_input.is_none()
            && self.source_failure().is_none() && history.ring.fault().is_none()
            && history.ring.retained_range().map_or(cursor == 0, |range| range.end == cursor)
            && history.retained_pin.is_none() && history.orphaned_range.is_none()
            && !history.intents.iter().any(|intent| intent.result.is_none())
            && !history.prepared.iter().any(|other| other.status == PreparedEnvelopeStatus::OutcomeUnknown);
        if !usable {
            if !self.source_stopped { self.freeze_prepared_source("prepared event could not establish protected history"); }
            return Err(PreparedGuardError::Known(PretriggerError::SourceUnavailable));
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let history = self.pretrigger.as_mut().expect("checked pretrigger");
            let slot = &mut history.prepared[bound.prepared.slot];
            let request = RetentionRequest { trigger:bound.observation.trigger,
                assumed_errors:bound.observation.assumed_errors,
                max_adjacent_error_ns:bound.observation.max_adjacent_error_ns,
                business_frames:slot.target_frames };
            if slot.reservation.is_none() {
                history.ring.reserve_retention(request, cursor, &mut slot.reservation)?;
            }
            after_reserve();
            let id = slot.reservation.ok_or(crate::pretrigger_ring::RingError::InvalidReservation)?;
            match history.ring.retention_reservation_state(id)? {
                RetentionReservationState::Reserved => history.ring.install_reserved_retention(id),
                RetentionReservationState::Guarded(guard) => Ok(guard),
                _ => Err(crate::pretrigger_ring::RingError::InvalidReservation),
            }
        }));
        match result {
            Ok(Ok(guard)) => Ok(guard),
            Ok(Err(error)) => {
                let history = self.pretrigger.as_mut().expect("checked pretrigger");
                let slot = &mut history.prepared[bound.prepared.slot];
                let unknown = slot.reservation.is_some_and(|id| !matches!(history.ring.retention_reservation_state(id),
                    Ok(RetentionReservationState::Reserved | RetentionReservationState::Guarded(_))));
                if unknown { slot.status = PreparedEnvelopeStatus::OutcomeUnknown; }
                self.freeze_prepared_source("prepared event history reservation failed");
                if unknown { Err(PreparedGuardError::Unknown(format!("history reservation outcome is unknown: {error:?}"))) }
                else { Err(PreparedGuardError::Known(if error == crate::pretrigger_ring::RingError::PinLimit {
                    PretriggerError::CapacityReached
                } else { PretriggerError::SourceUnavailable })) }
            }
            Err(_) => {
                if let Some(slot) = self.pretrigger.as_mut().and_then(|history| history.prepared.get_mut(bound.prepared.slot)) {
                    slot.status = PreparedEnvelopeStatus::OutcomeUnknown;
                }
                self.freeze_prepared_source("prepared history reservation panicked; outcome is unknown");
                Err(PreparedGuardError::Unknown("prepared history reservation outcome is unknown".into()))
            }
        }
    }

    /// Freeze exactly the packet inputs visible to this scan. Ring and clock
    /// metadata are visited in source order; the vector was preallocated and
    /// charged before stream startup. Overflow never produces a partial proof.
    fn freeze_candidate_timing(&mut self, bound:&BoundEnvelope) -> Result<(), PretriggerError> {
        let scan_cursor = self.engine.coordinator.next_sample();
        let history = self.pretrigger.as_mut().ok_or(PretriggerError::Disabled)?;
        let retained = history.ring.retained_range();
        if retained.as_ref().is_some_and(|range| range.end != scan_cursor) {
            return Err(PretriggerError::SourceUnavailable);
        }
        let ring_fault = history.ring.fault();
        let sample_rate = history.ring.sample_rate();
        let stream_generation = history.ring.generation();
        let max_packets = history.max_packets;
        let slot = history.prepared.get_mut(bound.prepared.slot).ok_or(PretriggerError::OutcomeUnknown)?;
        if slot.status != PreparedEnvelopeStatus::Bound || slot.observation != Some(bound.observation) {
            return Err(PretriggerError::OutcomeUnknown);
        }
        slot.timing = None;
        slot.timing_packets.clear();
        let mut clocks = history.packet_times.iter().peekable();
        let mut overflow = false;
        history.ring.visit_retained_packets(bound.prepared.generation, |packet| {
            if slot.timing_packets.len() >= max_packets
                || slot.timing_packets.len() >= slot.timing_packets.capacity() {
                overflow = true;
                return;
            }
            while clocks.peek().is_some_and(|clock| clock.end <= packet.packet_start) { clocks.next(); }
            let original_clock = clocks.peek().filter(|clock|
                clock.start == packet.packet_start && clock.end == packet.packet_end).map(|clock| CandidatePacketClockEvidence {
                    callback_monotonic_seconds_bits:clock.callback_monotonic_seconds.to_bits(),
                    capture_delay_seconds_bits:clock.capture_delay_seconds.map(f64::to_bits),
                    capture_start_seconds_bits:clock.capture_start_seconds.map(f64::to_bits),
                    capture_clock_verified:clock.capture_clock_verified, wasapi_qpc:clock.wasapi_qpc,
                });
            slot.timing_packets.push(CandidatePacketEvidence { packet, original_clock });
        }).map_err(|_| PretriggerError::SourceUnavailable)?;
        if overflow {
            slot.timing_packets.clear();
            return Err(PretriggerError::CapacityReached);
        }
        slot.timing = Some(FrozenCandidateTiming { observation:bound.observation, stream_generation, scan_cursor, retained, ring_fault,
            sample_rate, target_frames:slot.target_frames, warmup_frames:slot.warmup_frames,
            requested_monotonic_seconds_bits:None, outcome:CandidateEvidenceOutcome::Scanning,
            candidate_error:None, bounds:None, plan:None });
        Ok(())
    }

    fn record_candidate_timing(&mut self, bound:&BoundEnvelope, result:&Result<ResolvedPreparedEnvelope, PretriggerError>,
        candidate_error:Option<crate::pretrigger_alignment::CandidateError>, requested_monotonic_seconds_bits:Option<u64>) -> Result<(), PretriggerError> {
        let Some(timing) = self.pretrigger.as_mut().and_then(|history| history.prepared.get_mut(bound.prepared.slot))
            .and_then(|slot| slot.timing.as_mut()) else { return Err(PretriggerError::SourceUnavailable); };
        if timing.observation != bound.observation || timing.outcome != CandidateEvidenceOutcome::Scanning {
            return Err(PretriggerError::SourceUnavailable);
        }
        timing.candidate_error = candidate_error;
        timing.requested_monotonic_seconds_bits = requested_monotonic_seconds_bits;
        match result {
            Ok(resolved) => {
                timing.outcome = CandidateEvidenceOutcome::Resolved;
                timing.bounds = Some(resolved.bounds);
                timing.plan = Some(resolved.plan.clone());
            }
            Err(PretriggerError::NeedMoreAudio) => timing.outcome = CandidateEvidenceOutcome::NeedMoreAudio,
            Err(PretriggerError::HistoryUnavailable) => timing.outcome = CandidateEvidenceOutcome::HistoryUnavailable,
            Err(PretriggerError::UnusableTimestamp) => timing.outcome = CandidateEvidenceOutcome::UnusableTimestamp,
            Err(_) => timing.outcome = CandidateEvidenceOutcome::Rejected,
        }
        Ok(())
    }

    /// Bind one event to a prepared, already-open WAV. The observation is the
    /// caller's QPC/Instant pair; unique means unique only under its stated
    /// software model. The original file is never reopened or replaced.
    pub fn submit_reserved_history(&mut self, prepared:PreparedReservedHistory,
        observation:PretriggerObservation, writer:PreparedReservedCapture)
        -> Result<CaptureId, ReservedHistoryError> {
        let bound = BoundReservedHistory { bound:prepared.prepared.bind(observation),
            factory:prepared.factory, retryable:true };
        self.retry_reserved_history(bound, writer)
    }

    /// Retry only a prior NeedMoreAudio with the exact same bound event and
    /// prepared writer. Other errors retain the event for explicit cancellation.
    pub fn retry_reserved_history(&mut self, mut bound:BoundReservedHistory,
        writer:PreparedReservedCapture) -> Result<CaptureId, ReservedHistoryError> {
        if self.raw_recovery_batch.is_some() {
            return Err(ReservedHistoryError::NotSubmitted {
                reason:PretriggerError::SourceUnavailable, bound, prepared:writer,
            });
        }
        if !bound.retryable || !Arc::ptr_eq(&bound.factory, &writer.factory)
            || !Arc::ptr_eq(&writer.factory.owner.marker, &self.engine.reserved_owner_marker)
            || writer.factory.owner.stream_generation != self.engine.stream_generation
            || !self.engine.sessions.is_empty() {
            bound.retryable = false;
            return Err(ReservedHistoryError::NotSubmitted { reason:PretriggerError::InvalidRequest(
                "reserved history owner differs or this event cannot be retried".into()), bound, prepared:writer });
        }
        self.latch_abandoned_inflight();
        if let Some(history) = self.pretrigger.as_mut() {
            if Arc::ptr_eq(&bound.bound.prepared.authority, &history.authority) {
                if let Some(slot) = history.prepared.get_mut(bound.bound.prepared.slot) {
                    match slot.status {
                        PreparedEnvelopeStatus::Ready if slot.permit.is_some() => {
                            slot.observation = Some(bound.bound.observation);
                            slot.status = PreparedEnvelopeStatus::Bound;
                        }
                        PreparedEnvelopeStatus::Bound if slot.permit.is_some()
                            && slot.observation == Some(bound.bound.observation) => {}
                        _ => return Err(self.reserved_history_unknown(bound, writer,
                            "reserved history slot is already resolved or uncertain".into(), None)),
                    }
                }
            }
        }
        let guard = match self.ensure_prepared_guard(&bound.bound) {
            Ok(guard) => guard,
            Err(PreparedGuardError::Known(reason)) => return Err(reserved_history_not_submitted(reason, bound, writer)),
            Err(PreparedGuardError::Unknown(reason)) => return Err(self.reserved_history_unknown(bound, writer, reason, None)),
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.freeze_candidate_timing(&bound.bound))) {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                self.freeze_prepared_source("reserved history packet evidence could not be frozen");
                return Err(reserved_history_not_submitted(reason, bound, writer));
            }
            Err(_) => {
                self.freeze_bound_planning_panic(&bound.bound, "reserved history evidence freeze panicked");
                return Err(reserved_history_not_submitted(PretriggerError::SourceUnavailable, bound, writer));
            }
        }
        let mut candidate_error = None;
        let mut requested_bits = None;
        let planning = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            self.resolve_prepared_envelope(&bound.bound, &mut candidate_error, &mut requested_bits)));
        let resolved = match planning {
            Ok(result) => {
                if let Err(reason) = self.record_candidate_timing(&bound.bound, &result, candidate_error, requested_bits) {
                    self.freeze_prepared_source("reserved history evidence outcome is unavailable");
                    return Err(reserved_history_not_submitted(reason, bound, writer));
                }
                match result {
                    Ok(value) => value,
                    Err(reason) => return Err(reserved_history_not_submitted(reason, bound, writer)),
                }
            }
            Err(_) => {
                self.freeze_bound_planning_panic(&bound.bound, "reserved history resolution panicked");
                return Err(reserved_history_not_submitted(PretriggerError::SourceUnavailable, bound, writer));
            }
        };
        let candidates = resolved.plan.candidates();
        if candidates.unique_under_model().is_none() {
            if let Some(timing) = self.pretrigger.as_mut().and_then(|history|
                history.prepared.get_mut(bound.bound.prepared.slot)).and_then(|slot| slot.timing.as_mut()) {
                // A rejected single window must not masquerade as an accepted
                // earliest-frame envelope in diagnostic recovery. The full
                // model input remains frozen and can recompute both limits.
                timing.outcome = CandidateEvidenceOutcome::Rejected;
                timing.bounds = None;
                timing.plan = None;
            }
            return Err(reserved_history_not_submitted(PretriggerError::Ambiguous {
                earliest:candidates.earliest, latest:candidates.latest }, bound, writer));
        }
        let slot_index = bound.bound.prepared.slot;
        let generation = bound.bound.prepared.generation;
        let cursor = self.engine.coordinator.next_sample();
        let start = resolved.bounds.retained_start;
        let history = self.pretrigger.as_mut().expect("resolved history exists");
        history.prepared[slot_index].status = PreparedEnvelopeStatus::OutcomeUnknown;
        let Some(reservation) = history.prepared[slot_index].reservation else {
            return Err(self.reserved_history_unknown(bound, writer, "history guard disappeared".into(), None));
        };
        let conversion = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            history.ring.resolve_retention(guard, &resolved.plan)));
        let resolution = match conversion {
            Ok(Ok(value)) => value,
            Ok(Err(error)) if history.ring.retention_reservation_state(reservation)
                == Ok(RetentionReservationState::Guarded(guard)) && matches!(error,
                    RetentionResolveError::Ring(crate::pretrigger_ring::RingError::HistoryUnavailable)
                    | RetentionResolveError::Candidate(crate::pretrigger_alignment::CandidateError::HistoryUnavailable)
                    | RetentionResolveError::Candidate(crate::pretrigger_alignment::CandidateError::NeedMoreAudio)) => {
                history.prepared[slot_index].status = PreparedEnvelopeStatus::Bound;
                let reason = if matches!(error, RetentionResolveError::Candidate(crate::pretrigger_alignment::CandidateError::NeedMoreAudio)) {
                    PretriggerError::NeedMoreAudio
                } else { PretriggerError::HistoryUnavailable };
                return Err(reserved_history_not_submitted(reason, bound, writer));
            }
            _ => return Err(self.reserved_history_unknown(bound, writer,
                "reserved history guard conversion outcome is unknown".into(), None)),
        };
        let (pin, fence) = match resolution {
            RetentionResolution::Pinned(pin) if resolved.history_end > start
                && history.ring.pin_range(pin) == Ok(start..resolved.history_end) => (Some(pin), None),
            RetentionResolution::Empty(fence) if resolved.history_end == start => (None, Some(fence)),
            _ => return Err(self.reserved_history_unknown(bound, writer,
                "reserved history conversion produced unexpected protection".into(), None)),
        };
        let Some(permit) = history.prepared[slot_index].permit.take() else {
            return Err(self.reserved_history_unknown(bound, writer, "history identity permit disappeared".into(), None));
        };
        let request = &history.prepared[slot_index].request;
        let channels = request.channels.clone();
        let directory = request.directory.clone();
        let manifest_path = writer.factory.manifest_path.clone();
        let factory = Arc::clone(&writer.factory);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.engine.consume_journal_permit(permit, &factory.identity.manifest)?;
            let sink:Arc<dyn SinkFactory> = factory;
            self.engine.request_history_inner(resolved.bounds, channels, directory, sink, Some(manifest_path),
                &mut history.ring, generation, pin, |sender, command| sender.try_send(command),
                |ring, pin| acknowledge_history_pin(ring, pin))
        }));
        let id = match outcome {
            Ok(Ok(id)) => id,
            _ => return Err(self.reserved_history_unknown(bound, writer,
                "reserved history writer handoff outcome is unknown".into(), None)),
        };
        let ready = self.engine.history_owner_ready(id, resolved.bounds, generation,
            cursor, resolved.history_end - start)
            && history.ring.retained_range().is_some_and(|range| range.end == cursor)
            && history.ring.fault().is_none();
        let protected = match (pin, fence, history.ring.retention_reservation_state(reservation)) {
            (Some(_), None, Ok(RetentionReservationState::AbsentOrReleased)) => true,
            (None, Some(expected), Ok(RetentionReservationState::EmptyFence(actual))) => expected == actual,
            _ => false,
        };
        if !ready || !protected {
            return Err(self.reserved_history_unknown(bound, writer,
                "reserved history owner handoff was not confirmed".into(), Some(id)));
        }
        if let Some(fence) = fence {
            let release = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                history.ring.release_empty_fence(fence, cursor)));
            if !matches!(release, Ok(Ok(()))) {
                return Err(self.reserved_history_unknown(bound, writer,
                    "reserved empty-history fence release is unknown".into(), Some(id)));
            }
        }
        history.prepared[slot_index].reservation = None;
        history.prepared[slot_index].status = PreparedEnvelopeStatus::Accepted(id);
        Ok(id)
    }

    fn reserved_history_unknown(&mut self, bound:BoundReservedHistory, writer:PreparedReservedCapture,
        reason:String, capture_id:Option<CaptureId>) -> ReservedHistoryError {
        if let Some(history) = &mut self.pretrigger {
            if Arc::ptr_eq(&bound.bound.prepared.authority, &history.authority) {
                if let Some(slot) = history.prepared.get_mut(bound.bound.prepared.slot) {
                    slot.status = PreparedEnvelopeStatus::OutcomeUnknown;
                }
            }
        }
        self.engine.retain_unknown_reserved(&writer.factory, &reason);
        self.freeze_prepared_source(&reason);
        ReservedHistoryError::OutcomeUnknown { reason, capture_id,
            recovery:UnknownReservedCapture { factory:writer.factory } }
    }

    /// Explicitly cancel a known-unsubmitted event. Failure returns the same
    /// capability, or leaves it in the worker's unknown recovery state.
    pub fn cancel_reserved_history(&mut self, bound:BoundReservedHistory)
        -> Result<(), ReservedHistoryCancelError> {
        let BoundReservedHistory { bound, factory, retryable } = bound;
        match self.cancel_bound_envelope(bound) {
            Ok(()) => Ok(()),
            Err(PreparedEnvelopeError::NotSubmitted { reason, bound }) => Err(
                ReservedHistoryCancelError::NotCancelled { reason,
                    bound:BoundReservedHistory { bound, factory, retryable } }),
            Err(PreparedEnvelopeError::OutcomeUnknown { reason }) =>
                Err(ReservedHistoryCancelError::OutcomeUnknown { reason }),
        }
    }

    fn submit_prepared_envelope_with_hooks<H, M, P, F>(&mut self, bound: BoundEnvelope,
        before_resolve: H, before_manifest: M, pin_history: P, handoff: F)
        -> Result<PretriggerAccepted, PreparedEnvelopeError>
    where H: FnOnce(), M: FnOnce(),
        P: FnOnce(&mut PretriggerRing, RetentionGuardId, &CandidateCoverage) -> Result<RetentionResolution, RetentionResolveError>,
        F: FnOnce(&mut CaptureEngine, CaptureBounds, Vec<usize>, PathBuf, CaptureManifest, &CandidateCoverage,
            &mut PretriggerRing, u64, Option<PinId>, JournalPermit) -> Result<CaptureId, String> {
        if self.raw_recovery_batch.is_some() {
            return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound });
        }
        // Preserve the observed event before any potentially panicking
        // candidate scan or manifest reconstruction. A known-unsubmitted
        // result leaves it bound to the same token, never a replacement event.
        if let Some(history) = self.pretrigger.as_mut() {
            if Arc::ptr_eq(&bound.prepared.authority, &history.authority) {
                if let Some(slot) = history.prepared.get_mut(bound.prepared.slot) {
                    match slot.status {
                        PreparedEnvelopeStatus::Ready if slot.permit.is_some() => {
                            slot.observation = Some(bound.observation);
                            slot.status = PreparedEnvelopeStatus::Bound;
                        }
                        PreparedEnvelopeStatus::Bound if slot.permit.is_some()
                            && slot.observation == Some(bound.observation) => {}
                        _ => return Err(PreparedEnvelopeError::OutcomeUnknown {
                            reason:"prepared slot is already resolved or uncertain".into() }),
                    }
                }
            }
        }
        let guard = match self.ensure_prepared_guard(&bound) {
            Ok(guard) => guard,
            Err(PreparedGuardError::Known(reason)) => return Err(PreparedEnvelopeError::NotSubmitted { reason, bound }),
            Err(PreparedGuardError::Unknown(reason)) => return Err(PreparedEnvelopeError::OutcomeUnknown { reason }),
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.freeze_candidate_timing(&bound))) {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                self.freeze_prepared_source("candidate packet evidence could not be frozen");
                return Err(PreparedEnvelopeError::NotSubmitted { reason, bound });
            }
            Err(_) => {
                self.freeze_prepared_source("candidate packet evidence freeze panicked");
                return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound });
            }
        }
        let mut candidate_error = None;
        let mut requested_monotonic_seconds_bits = None;
        let planning = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            before_resolve();
            self.resolve_prepared_envelope(&bound, &mut candidate_error, &mut requested_monotonic_seconds_bits)
        }));
        let resolved = match planning {
            Ok(result) => {
                if let Err(reason) = self.record_candidate_timing(&bound, &result, candidate_error, requested_monotonic_seconds_bits) {
                    self.freeze_prepared_source("candidate packet evidence outcome is unavailable");
                    return Err(PreparedEnvelopeError::NotSubmitted { reason, bound });
                }
                match result {
                    Ok(value) => value,
                    Err(reason) => return Err(PreparedEnvelopeError::NotSubmitted { reason, bound }),
                }
            }
            Err(_) => {
                if let Some(timing) = self.pretrigger.as_mut().and_then(|history| history.prepared.get_mut(bound.prepared.slot))
                    .and_then(|slot| slot.timing.as_mut()) {
                    timing.outcome = CandidateEvidenceOutcome::Panicked;
                    timing.candidate_error = candidate_error;
                    timing.requested_monotonic_seconds_bits = requested_monotonic_seconds_bits;
                }
                self.freeze_bound_planning_panic(&bound, "prepared candidate resolution panicked; source frozen");
                return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound });
            }
        };
        let materialized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(PretriggerRequest, CaptureManifest), String> {
            before_manifest();
            let slot = &self.pretrigger.as_ref().expect("resolved history").prepared[bound.prepared.slot];
            let static_request = &slot.request;
            let template = &static_request.manifest;
            // N is event-dependent; reconstruct rather than mutate the v1
            // template so the RIFF/RF64 choice uses the final envelope size.
            let manifest = derive_prepared_envelope_manifest(template, &resolved.plan)?;
            let event = bound.observation;
            let request = PretriggerRequest { trigger:event.trigger, observed_at:event.observed_at,
                assumed_errors:event.assumed_errors, max_adjacent_error_ns:event.max_adjacent_error_ns,
                duration_seconds:static_request.duration_seconds, channels:static_request.channels.clone(),
                directory:static_request.directory.clone(), manifest:template.clone() };
            Ok((request, manifest))
        }));
        let (request, manifest) = match materialized {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => return Err(PreparedEnvelopeError::NotSubmitted {
                reason:PretriggerError::InvalidRequest(error), bound }),
            Err(_) => {
                self.freeze_bound_planning_panic(&bound, "prepared candidate construction panicked; source frozen");
                return Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound });
            }
        };
        let history = self.pretrigger.as_mut().expect("resolved history");
        let slot = &mut history.prepared[bound.prepared.slot];
        // Record the frozen event and exact v2 declaration before any pin or
        // writer handoff, and assume Unknown until their outcome is known.
        slot.observation = Some(bound.observation);
        slot.envelope_manifest = Some(manifest.clone());
        slot.status = PreparedEnvelopeStatus::OutcomeUnknown;
        let Some(reservation) = slot.reservation else {
            self.freeze_prepared_source("prepared history reservation disappeared");
            return Err(PreparedEnvelopeError::OutcomeUnknown { reason:"prepared history reservation disappeared".into() });
        };
        let start = resolved.bounds.retained_start;
        let cursor = self.engine.coordinator.next_sample();
        let conversion = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            pin_history(&mut history.ring, guard, &resolved.plan)));
        let resolution = match conversion {
            Ok(Ok(value)) => value,
            Ok(Err(error)) if history.ring.retention_reservation_state(reservation)
                == Ok(RetentionReservationState::Guarded(guard))
                && matches!(error, RetentionResolveError::Ring(crate::pretrigger_ring::RingError::HistoryUnavailable)
                    | RetentionResolveError::Candidate(crate::pretrigger_alignment::CandidateError::HistoryUnavailable)
                    | RetentionResolveError::Candidate(crate::pretrigger_alignment::CandidateError::NeedMoreAudio)) => {
                let slot = &mut history.prepared[bound.prepared.slot];
                slot.status = PreparedEnvelopeStatus::Bound;
                slot.envelope_manifest = None;
                let reason = if matches!(error, RetentionResolveError::Candidate(crate::pretrigger_alignment::CandidateError::NeedMoreAudio)) {
                    PretriggerError::NeedMoreAudio
                } else { PretriggerError::HistoryUnavailable };
                return Err(PreparedEnvelopeError::NotSubmitted { reason, bound });
            }
            outcome => {
                let reason = match outcome {
                    Ok(Err(error)) => format!("prepared history conversion outcome is unknown: {error:?}"),
                    Err(_) => "prepared history conversion panicked; outcome is unknown".to_owned(),
                    _ => unreachable!(),
                };
                if let Ok(RetentionReservationState::Pinned(pin)) = history.ring.retention_reservation_state(reservation) {
                    history.retained_pin = Some(RetainedPretriggerPin { pin, bounds:resolved.bounds,
                        request, envelope_manifest:Some(manifest), capture_id:None });
                }
                self.freeze_prepared_source(&reason);
                return Err(PreparedEnvelopeError::OutcomeUnknown { reason });
            }
        };
        let (pin, fence) = match resolution {
            RetentionResolution::Pinned(pin) if resolved.history_end > start
                && history.ring.pin_range(pin) == Ok(start..resolved.history_end) => (Some(pin), None),
            RetentionResolution::Empty(fence) if resolved.history_end == start => (None, Some(fence)),
            _ => {
                self.freeze_prepared_source("prepared history conversion returned unexpected protection");
                return Err(PreparedEnvelopeError::OutcomeUnknown { reason:"prepared history conversion returned unexpected protection".into() });
            }
        };
        let Some(permit) = history.prepared[bound.prepared.slot].permit.take() else {
            self.freeze_prepared_source("prepared journal permit disappeared");
            return Err(PreparedEnvelopeError::OutcomeUnknown { reason:"prepared journal permit disappeared".into() });
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            handoff(&mut self.engine, resolved.bounds, request.channels.clone(), request.directory.clone(),
                manifest.clone(), &resolved.plan, &mut history.ring, bound.prepared.generation, pin, permit)));
        match outcome {
            Ok(Ok(id)) => {
                let ready = self.engine.history_owner_ready(id, resolved.bounds, bound.prepared.generation,
                    cursor, resolved.history_end - start)
                    && self.engine.sessions.get(&id).is_some_and(session_is_envelope)
                    && history.ring.retained_range().is_some_and(|range| range.end == cursor)
                    && history.ring.fault().is_none();
                let protection_ready = match (pin, fence, history.ring.retention_reservation_state(reservation)) {
                    (Some(_), None, Ok(RetentionReservationState::AbsentOrReleased)) => true,
                    (None, Some(expected), Ok(RetentionReservationState::EmptyFence(actual))) => expected == actual,
                    _ => false,
                };
                if !ready || !protection_ready {
                    if let Some(pin) = pin.filter(|pin| history.ring.pin_range(*pin).is_ok()) {
                        history.retained_pin = Some(RetainedPretriggerPin { pin, bounds:resolved.bounds,
                            request, envelope_manifest:Some(manifest), capture_id:Some(id) });
                    }
                    self.freeze_prepared_source("prepared envelope owner handoff was not confirmed");
                    return Err(PreparedEnvelopeError::OutcomeUnknown { reason:"prepared envelope owner handoff was not confirmed".into() });
                }
                if let Some(fence) = fence {
                    let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                        history.ring.release_empty_fence(fence, cursor)));
                    if !matches!(released, Ok(Ok(()))) {
                        self.freeze_prepared_source("prepared empty-history fence release is unknown");
                        return Err(PreparedEnvelopeError::OutcomeUnknown { reason:"prepared empty-history fence release is unknown".into() });
                    }
                }
                history.prepared[bound.prepared.slot].reservation = None;
                history.prepared[bound.prepared.slot].status = PreparedEnvelopeStatus::Accepted(id);
                Ok(PretriggerAccepted { id, existing:false })
            }
            outcome => {
                let reason = match outcome {
                    Ok(Err(error)) => format!("prepared envelope admission outcome is unknown: {error}"),
                    Err(_) => "prepared envelope admission panicked; outcome is unknown".into(),
                    _ => unreachable!(),
                };
                if let Some(pin) = pin {
                    if history.ring.pin_range(pin).is_ok() {
                        history.retained_pin = Some(RetainedPretriggerPin { pin, bounds:resolved.bounds,
                            request, envelope_manifest:Some(manifest), capture_id:None });
                    }
                }
                self.freeze_prepared_source(&reason);
                Err(PreparedEnvelopeError::OutcomeUnknown { reason })
            }
        }
    }

    /// Prototype only: submit a model-unique historical window on the same
    /// fixed WASAPI stream. `trigger.qpc` and `observed_at` are caller-supplied
    /// and are *not* authenticated as a single event. Their association and
    /// physical trigger/ADC accuracy must not be inferred or approved here.
    /// Retry only the identical request: accepted and pending run IDs are
    /// remembered for this worker's lifetime, not across process restarts.
    pub fn request_pretrigger_journaled(&mut self, request: PretriggerRequest)
        -> Result<PretriggerAccepted, PretriggerError> {
        self.request_pretrigger_with(request, |engine, bounds, channels, directory, manifest, ring, generation, pin, permit| {
            engine.request_journaled_history_reserved(bounds, channels, directory, manifest, ring, generation, pin, Some(permit))
        })
    }

    /// Experimental v2 path that records the union of every model candidate
    /// instead of choosing one. It remains opt-in, is not a production RPC,
    /// and its completed file is not a business recording or timing approval.
    pub fn request_pretrigger_envelope(&mut self, request: PretriggerRequest)
        -> Result<PretriggerAccepted, PretriggerError> {
        self.request_pretrigger_kind_with_pin(request, PretriggerKind::CandidateEnvelope,
            |ring, generation, range| ring.pin(generation, range),
            |engine, bounds, channels, directory, manifest, ring, generation, pin, plan, permit| {
                engine.request_envelope_history_reserved(bounds, channels, directory, manifest,
                    plan.ok_or("candidate plan is missing")?, ring, generation, pin, Some(permit))
            })
    }

    fn request_pretrigger_with<F>(&mut self, request: PretriggerRequest, handoff: F)
        -> Result<PretriggerAccepted, PretriggerError>
    where F: FnOnce(&mut CaptureEngine, CaptureBounds, Vec<usize>, PathBuf, CaptureManifest,
        &mut PretriggerRing, u64, Option<PinId>, JournalPermit) -> Result<CaptureId, String> {
        self.request_pretrigger_with_pin(request, |ring, generation, range| ring.pin(generation, range), handoff)
    }

    fn request_pretrigger_with_pin<P, F>(&mut self, request: PretriggerRequest, pin_history: P, handoff: F)
        -> Result<PretriggerAccepted, PretriggerError>
    where P: FnOnce(&mut PretriggerRing, u64, std::ops::Range<u64>) -> Result<PinId, crate::pretrigger_ring::RingError>,
        F: FnOnce(&mut CaptureEngine, CaptureBounds, Vec<usize>, PathBuf, CaptureManifest,
            &mut PretriggerRing, u64, Option<PinId>, JournalPermit) -> Result<CaptureId, String> {
        self.request_pretrigger_kind_with_pin(request, PretriggerKind::SingleWindow, pin_history,
            |engine, bounds, channels, directory, manifest, ring, generation, pin, _, permit| {
                handoff(engine, bounds, channels, directory, manifest, ring, generation, pin, permit)
            })
    }

    fn request_pretrigger_kind_with_pin<P, F>(&mut self, request: PretriggerRequest, kind: PretriggerKind,
        pin_history: P, handoff: F) -> Result<PretriggerAccepted, PretriggerError>
    where P: FnOnce(&mut PretriggerRing, u64, std::ops::Range<u64>) -> Result<PinId, crate::pretrigger_ring::RingError>,
        F: FnOnce(&mut CaptureEngine, CaptureBounds, Vec<usize>, PathBuf, CaptureManifest,
            &mut PretriggerRing, u64, Option<PinId>, Option<&CandidateCoverage>, JournalPermit) -> Result<CaptureId, String> {
        if self.raw_recovery_batch.is_some() { return Err(PretriggerError::SourceUnavailable); }
        use crate::pretrigger_alignment::{retained_candidates, CandidateError};
        let (target, manifest_digest) = validate_pretrigger_request(&request, self.engine.sample_rate, self.engine.input_channels)?;
        let history = self.pretrigger.as_ref().ok_or(PretriggerError::Disabled)?;
        for intent in &history.intents {
            if intent.request.manifest.run_id.eq_ignore_ascii_case(&request.manifest.run_id) {
                if intent.kind != kind || !same_pretrigger_request(&intent.request, &intent.manifest_digest, &request, &manifest_digest) {
                    return Err(PretriggerError::Conflict);
                }
                return intent.result.map(|id| PretriggerAccepted { id, existing:true })
                    .ok_or(PretriggerError::OutcomeUnknown);
            }
        }
        // Every admitted pretrigger and ordinary journal request is held by
        // the engine-wide identity table, including retired sessions. Encode
        // the proposed leaf once, then compare cached UTF-16 without repeated
        // allocations before doing packet scans or touching any history pin.
        let leaf = CaptureEngine::journal_key(&request.manifest).map_err(pretrigger_reservation_error)?;
        self.engine.check_journal_identity(&request.manifest, &leaf).map_err(pretrigger_reservation_error)?;
        if history.intents.iter().any(|intent| intent.result.is_none())
            || history.prepared.iter().any(|slot| slot.status == PreparedEnvelopeStatus::OutcomeUnknown) {
            return Err(PretriggerError::OutcomeUnknown);
        }
        if history.retained_pin.is_some() { return Err(PretriggerError::RetainedPin); }
        if history.orphaned_range.is_some() { return Err(PretriggerError::OrphanedHistory); }
        if !self.started || !self.keep_stream_open || self.source_stopped || history.disabled
            || self.pending_input.is_some() || self.inflight_input.is_some() || self.committed_input.is_some()
            || self.source_failure().is_some() {
            return Err(PretriggerError::SourceUnavailable);
        }
        if self.engine.stream_generation != Some(request.trigger.generation)
            || history.ring.generation() != request.trigger.generation {
            return Err(PretriggerError::GenerationMismatch);
        }
        if history.intents.len().saturating_add(history.prepared.len()) >= history.max_requests {
            return Err(PretriggerError::CapacityReached);
        }
        let requested_at = self.input.trigger_seconds(request.observed_at)
            .map_err(PretriggerError::InvalidRequest)?;
        let cursor = self.engine.coordinator.next_sample();
        let retained = history.ring.retained_range().ok_or(PretriggerError::NeedMoreAudio)?;
        if retained.end != cursor || history.ring.fault().is_some() { return Err(PretriggerError::SourceUnavailable); }
        let candidates = retained_candidates(&history.ring, request.trigger, request.assumed_errors,
            request.max_adjacent_error_ns).map_err(|error| match error {
                CandidateError::HistoryUnavailable => PretriggerError::HistoryUnavailable,
                CandidateError::NeedMoreAudio => PretriggerError::NeedMoreAudio,
                CandidateError::Ring(crate::pretrigger_ring::RingError::GenerationMismatch) => PretriggerError::GenerationMismatch,
                _ => PretriggerError::UnusableTimestamp,
            })?;
        let plan = if kind == PretriggerKind::CandidateEnvelope {
            Some(CandidateCoverage::new(candidates, target)
                .map_err(|error| PretriggerError::InvalidRequest(format!("invalid candidate coverage: {error:?}")))?)
        } else { None };
        let attach = if plan.is_some() { candidates.earliest } else {
            candidates.unique_under_model().ok_or(PretriggerError::Ambiguous {
                earliest:candidates.earliest, latest:candidates.latest })?
        };
        let mut matched_packet = None;
        history.ring.visit_retained_packets(request.trigger.generation, |packet| {
            if packet.packet_start <= attach && attach < packet.packet_end {
                matched_packet = Some((packet.packet_start, packet.packet_end));
            }
        }).map_err(|_| PretriggerError::UnusableTimestamp)?;
        let (packet_start, packet_end) = matched_packet.ok_or(PretriggerError::UnusableTimestamp)?;
        let capture_start = history.packet_times.iter().find_map(|packet| {
            (packet.start == packet_start && packet.end == packet_end).then_some(packet.capture_start_seconds).flatten()
        }).ok_or(PretriggerError::UnusableTimestamp)?;
        let attach_seconds = capture_start + (attach - packet_start) as f64 / f64::from(self.engine.sample_rate);
        if !attach_seconds.is_finite() || attach_seconds < 0.0 { return Err(PretriggerError::UnusableTimestamp); }
        let warmup = frames_for_duration(self.engine.sample_rate, crate::audio::SESSION_WARMUP_SECONDS)
            .map_err(|error| PretriggerError::InvalidRequest(error.to_string()))?;
        let retained_start = attach.checked_add(warmup)
            .ok_or_else(|| PretriggerError::InvalidRequest("pretrigger warmup overflows frame coordinates".into()))?;
        let file_frames = plan.as_ref().map_or(target, CandidateCoverage::saved_frames);
        let retained_end = retained_start.checked_add(file_frames)
            .ok_or_else(|| PretriggerError::InvalidRequest("pretrigger window overflows frame coordinates".into()))?;
        let history_end = retained_end.min(cursor).max(retained_start);
        if history_end > retained_start && retained_start < retained.start {
            return Err(PretriggerError::HistoryUnavailable);
        }
        let bounds = CaptureBounds { requested_monotonic_seconds:requested_at, attach_sample:attach,
            attach_monotonic_seconds:attach_seconds, timing_quality:crate::audio::TimingQuality::UnverifiedCaptureClock,
            warmup_frames:warmup, target_frames:file_frames, retained_start, retained_end };

        // Recompute the format from the envelope length: guard frames can
        // cross the RIFF/RF64 boundary. Never mutate a prepared v1 manifest.
        let manifest = match &plan {
            Some(plan) => CaptureManifest::new(request.manifest.run_id.clone(), request.manifest.audio_data_id.clone(),
                request.manifest.wav_path.clone(), request.manifest.sample_rate, request.manifest.source_channels.clone(),
                file_frames, request.manifest.legacy.clone(), request.manifest.config_snapshot.clone(),
                request.manifest.workorder_snapshot.clone(), request.manifest.calibration_snapshot.clone())
                .and_then(|value| value.with_candidate_coverage(plan, None))
                .map_err(|error| PretriggerError::InvalidRequest(format!("candidate manifest: {error}")))?,
            None => request.manifest.clone(),
        };
        #[cfg(test)] note_snapshot_serialization();
        serde_json::to_writer(ManifestByteLimit { written:0 }, &manifest)
            .map_err(|error| PretriggerError::InvalidRequest(format!("candidate manifest exceeds recovery limit: {error}")))?;
        if manifest.run_id != request.manifest.run_id || manifest.audio_data_id != request.manifest.audio_data_id
            || manifest.wav_path != request.manifest.wav_path {
            return Err(PretriggerError::InvalidRequest("candidate reconstruction changed its identity".into()));
        }
        let envelope_manifest = plan.as_ref().map(|_| manifest.clone());

        // The same engine-wide namespace covers ordinary and pretrigger
        // requests, including retired sessions. Reserve before pin or owner
        // admission so conflicts cannot disturb an existing recording.
        let permit = self.engine.reserve_journal_identity_with_leaf(&manifest, leaf)
            .map_err(pretrigger_reservation_error)?;

        // All large request fields were bounded before this clone. Reserve the
        // slot before a writer can accept data so an unwind cannot make a
        // repeated run look unsubmitted. Pending is intentionally unresolved.
        let history = self.pretrigger.as_mut().expect("pretrigger checked above");
        history.intents.push(PretriggerIntent { request:request.clone(), manifest_digest, kind,
            envelope_manifest:envelope_manifest.clone(), result:None });
        let index = history.intents.len() - 1;
        let pin = if history_end > retained_start {
            let pin_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pin_history(&mut history.ring, request.trigger.generation, retained_start..history_end)
            }));
            match pin_result {
                Ok(Ok(pin)) => Some(pin),
                Ok(Err(error)) => {
                    history.intents.pop();
                    if error == crate::pretrigger_ring::RingError::HistoryUnavailable {
                        let _ = self.engine.cancel_unsubmitted_journal_permit(permit);
                        return Err(PretriggerError::HistoryUnavailable);
                    }
                    let reason = format!("cannot pin retained pretrigger history: {error:?}");
                    history.orphaned_range = Some(OrphanedPretriggerRange { start:retained_start,
                        end:history_end, bounds, request, envelope_manifest, reason:reason.clone() });
                    history.disabled = true;
                    self.engine.fail_source(reason);
                    return Err(PretriggerError::OrphanedHistory);
                }
                Err(_) => {
                    // The callee may have installed a pin before unwinding;
                    // never infer its state or retry this admission.
                    let reason = "pretrigger pin outcome is unknown after panic".to_owned();
                    history.orphaned_range = Some(OrphanedPretriggerRange { start:retained_start,
                        end:history_end, bounds, request, envelope_manifest, reason:reason.clone() });
                    history.disabled = true;
                    if kind == PretriggerKind::CandidateEnvelope { self.engine.retain_candidate_evidence = true; }
                    self.engine.fail_source(reason);
                    return Err(PretriggerError::OutcomeUnknown);
                }
            }
        } else { None };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handoff(&mut self.engine, bounds, request.channels.clone(), request.directory.clone(),
                manifest, &mut history.ring, request.trigger.generation, pin, plan.as_ref(), permit)
        }));
        match outcome {
            Err(_) => {
                if let Some(pin) = pin {
                    if history.ring.pin_range(pin).is_ok() {
                        history.retained_pin = Some(RetainedPretriggerPin { pin, bounds, request, envelope_manifest, capture_id:None });
                    }
                }
                history.disabled = true;
                if kind == PretriggerKind::CandidateEnvelope { self.engine.retain_candidate_evidence = true; }
                self.engine.fail_source("pretrigger writer admission panicked; outcome is unknown".into());
                Err(PretriggerError::OutcomeUnknown)
            }
            Ok(Err(reason)) if kind == PretriggerKind::CandidateEnvelope => {
                // This handoff returns only a String and may already have
                // consumed the permit, installed an owner, or admitted the
                // seed. Keep its original v2 intent and forbid replay; Err
                // alone cannot establish that no side effects occurred.
                if let Some(pin) = pin {
                    if history.ring.pin_range(pin).is_ok() {
                        history.retained_pin = Some(RetainedPretriggerPin { pin, bounds, request,
                            envelope_manifest, capture_id:None });
                    }
                }
                history.disabled = true;
                self.engine.retain_candidate_evidence = true;
                self.engine.fail_source(format!("candidate envelope admission outcome is unknown: {reason}"));
                Err(PretriggerError::OutcomeUnknown)
            }
            Ok(Err(reason)) => {
                history.intents.pop();
                if let Some(pin) = pin {
                    if history.ring.pin_range(pin).is_ok() {
                        history.retained_pin = Some(RetainedPretriggerPin { pin, bounds, request, envelope_manifest, capture_id:None });
                        history.disabled = true;
                        self.engine.fail_source(format!("pretrigger handoff failed and its history remains pinned: {reason}"));
                        return Err(PretriggerError::RetainedPin);
                    }
                }
                Err(PretriggerError::InvalidRequest(reason))
            }
            Ok(Ok(id)) => {
                history.intents[index].result = Some(id);
                if let Some(pin) = pin {
                    if history.ring.pin_range(pin).is_ok() {
                        history.retained_pin = Some(RetainedPretriggerPin { pin, bounds, request, envelope_manifest, capture_id:Some(id) });
                        history.disabled = true;
                        self.engine.fail_source("accepted pretrigger history still has a retained pin".into());
                    }
                }
                Ok(PretriggerAccepted { id, existing:false })
            }
        }
    }

    // On a committed engine error the chunk has already crossed the owner
    // boundary: never put it back into pending_input. Once ring continuity is
    // unknown, freeze it for recovery and reject all new historical starts.
    fn accept_input_chunk(engine: &mut CaptureEngine, pretrigger: &mut Option<PretriggerState>,
        source_stopped: bool, chunk: &crate::cpal_input::InputChunk, block: AudioBlock<'_>,
        allow_failed_source: bool) -> Result<(), CaptureInputError> {
        if let Err(error) = engine.accept_inner(AudioBlock { ..block }, allow_failed_source) {
            if error.committed {
                if let Some(history) = pretrigger { history.disabled = true; }
                engine.fail_source(error.reason.clone());
            }
            return Err(error);
        }
        if engine.failure().is_some() {
            if let Some(history) = pretrigger.as_mut() { history.disabled = true; }
        }
        let Some(history) = pretrigger else { return Ok(()); };
        if history.disabled { return Ok(()); }
        // A bound guard still owns future queued audio after stop. Drain those
        // committed blocks into the ring and clock index in the same order;
        // without a pending guard no new historical start is possible.
        if source_stopped && !history.prepared.iter().any(|slot|
            slot.status == PreparedEnvelopeStatus::Bound && slot.reservation.is_some()) { return Ok(()); }
        let qpc = chunk.wasapi_qpc_diagnostic().and_then(|diagnostic| {
            (diagnostic.validity == crate::cpal_input::WasapiQpcValidity::Valid).then_some(
                crate::pretrigger_ring::RawPacketQpc { capture_nanos:diagnostic.capture_nanos,
                    callback_nanos:diagnostic.callback_nanos })
        });
        let end = u64::try_from(block.data.len() / engine.input_channels).ok()
            .and_then(|frames| block.sample_start.checked_add(frames));
        let result = match end {
            Some(end) => history.ring.push(history.ring.generation(), block.sample_start, block.data, qpc)
                .map(|_| end),
            None => Err(crate::pretrigger_ring::RingError::Faulted(crate::pretrigger_ring::RingFault::FrameOverflow)),
        };
        let end = match result {
            Ok(end) => end,
            Err(error) => {
                history.disabled = true;
                let reason = format!("pretrigger ring rejected an already accepted input block: {error:?}");
                engine.fail_source(reason.clone());
                return Err(CaptureInputError { reason, committed:true });
            }
        };
        let capture_start_seconds = block.capture_delay_seconds
            .filter(|delay| delay.is_finite() && *delay >= 0.0 && block.callback_monotonic_seconds.is_finite())
            .and_then(|delay| {
                let capture_start = block.callback_monotonic_seconds - delay;
                (capture_start.is_finite() && capture_start >= 0.0).then_some(capture_start)
            });
        if history.packet_times.len() == history.max_packets { history.packet_times.pop_front(); }
        history.packet_times.push_back(PacketStreamTime { start:block.sample_start, end, capture_start_seconds,
            callback_monotonic_seconds:block.callback_monotonic_seconds,
            capture_delay_seconds:block.capture_delay_seconds, capture_clock_verified:block.capture_clock_verified,
            wasapi_qpc:chunk.wasapi_qpc_diagnostic() });
        Ok(())
    }

    fn dispatch_inflight(&mut self, allow_failed_source: bool) -> bool {
        self.dispatch_inflight_with(allow_failed_source, Self::accept_input_chunk)
    }

    /// Fixture-only, nonblocking two-block staging. Keep the first chunk in
    /// the normal pending slot (not rejected) until a later real input chunk
    /// has entered the ready queue. This never runs on a CPAL callback.
    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    fn defer_or_arm_mixed_admission_fixture(&mut self) -> bool {
        let Some(fixture) = self.engine.test_mixed_admission.as_ref() else { return false };
        if fixture.fired { return false; }
        let Some(chunk) = self.inflight_input.as_ref() else { return false };
        let block = chunk.as_audio_block();
        if block.sample_start < fixture.after_sample || self.pretrigger.is_some()
            || self.engine.sessions.len() != 1 { return false; }
        let Some((&id, session)) = self.engine.sessions.iter().next() else { return false };
        let Ok(snapshot) = self.engine.coordinator.snapshot(id) else { return false };
        let Some(bounds) = snapshot.bounds else { return false };
        if session.reserved_handoff.is_none() || session.failed || session.terminal
            || !session.timing_announced || session.durable_through == 0
            || snapshot.retained_frames == 0 || snapshot.complete { return false; }
        let frames = u64::try_from(block.data.len() / self.engine.input_channels).ok();
        let end = frames.and_then(|frames| block.sample_start.checked_add(frames));
        let Some(end) = end.filter(|end| *end > block.sample_start && *end < bounds.retained_end) else {
            return false;
        };
        if !session.pending_data.is_empty() || session.pending_data.capacity() != 0 {
            self.engine.fail_source("test mixed fixture cannot model a fresh pending allocation".into());
            self.pending_input = self.inflight_input.take();
            self.pending_input_rejected = false;
            return true;
        }
        if self.input.queued_blocks() == 0 {
            let fixture = self.engine.test_mixed_admission.as_mut().expect("fixture was checked");
            let since = fixture.waiting_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(250) {
                fixture.fired = true;
                self.engine.fail_source("test mixed fixture timed out waiting for a later input block".into());
            }
            self.pending_input = self.inflight_input.take();
            self.pending_input_rejected = false;
            return true;
        }
        let fixture = self.engine.test_mixed_admission.as_mut().expect("fixture was checked");
        fixture.fired = true;
        fixture.inject_next_data_reservation_failure = true;
        self.test_uncommitted_failure_frame = Some(end);
        false
    }

    // The slot is populated before entering any fallible engine/ring code.
    // A panic leaves the source chunk owned by the worker with commit state
    // Unknown; neither the engine cursor nor a partially populated ledger can
    // be used to infer whether it is safe to replay.
    fn dispatch_inflight_with<F>(&mut self, allow_failed_source: bool, operation: F) -> bool
    where F: FnOnce(&mut CaptureEngine, &mut Option<PretriggerState>, bool,
        &crate::cpal_input::InputChunk, AudioBlock<'_>, bool) -> Result<(), CaptureInputError> {
        if self.inflight_unknown || self.committed_input.is_some() || self.inflight_input.is_none() {
            self.inflight_unknown |= self.inflight_input.is_some();
            if let Some(history) = &mut self.pretrigger { history.disabled = true; }
            self.engine.fail_source("invalid in-flight input ownership state".into());
            return false;
        }
        #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
        if self.test_uncommitted_failure_frame.is_some_and(|threshold| {
            self.inflight_input.as_ref().is_some_and(|chunk| chunk.as_audio_block().sample_start >= threshold)
        }) {
            self.engine.fail_source("injected pre-projection input failure".into());
            if let Some(history) = &mut self.pretrigger { history.disabled = true; }
            self.pending_input = self.inflight_input.take();
            self.pending_input_rejected = true;
            return false;
        }
        #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
        let test_unknown_probe = self.engine.test_unknown_failure_frame.and_then(|threshold| {
            let chunk = self.inflight_input.as_ref()?;
            if allow_failed_source || self.source_stopped || self.pretrigger.is_some()
                || chunk.as_audio_block().sample_start < threshold || self.engine.sessions.len() != 1 {
                return None;
            }
            let (&id, session) = self.engine.sessions.iter().next()?;
            if session.reserved_handoff.is_none() || session_is_envelope(session)
                || session.history_recovery.is_some() || session.failed || session.terminal {
                return None;
            }
            let snapshot = self.engine.coordinator.snapshot(id).ok()?;
            Some((id, snapshot.retained_frames))
        });
        let source_stopped = self.source_stopped;
        let outcome = {
            let engine = &mut self.engine;
            let history = &mut self.pretrigger;
            let input_filter = &mut self.input_filter;
            let chunk = self.inflight_input.as_ref().expect("checked in-flight input");
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut block = chunk.as_audio_block();
                // Both pump and stopped-source drain dispatch through this
                // slot. Only the view changes; raw custody never does.
                if let Some(filter) = input_filter {
                    let scratch = &mut filter.scratch[..block.data.len()];
                    if filter.staged_start != Some(block.sample_start) {
                        if let Err(error) = filter.highpass.process_interleaved_exempt_into(
                            block.data, scratch, &filter.exempt_mask,
                        ) {
                            let reason = format!("cannot filter capture input: {error:?}");
                            engine.fail_source(reason.clone());
                            return Err(CaptureInputError { reason, committed: false });
                        }
                        filter.staged_start = Some(block.sample_start);
                    }
                    block.data = scratch;
                }
                let result = operation(engine, history, source_stopped, chunk, block, allow_failed_source);
                #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
                if result.is_ok() && test_unknown_probe.is_some_and(|(id, previous)| {
                    engine.coordinator.snapshot(id).is_ok_and(|current| current.retained_frames > previous)
                }) {
                    engine.test_unknown_failure_frame = None;
                    panic!("injected fixture after input projection before acknowledgement");
                }
                result
            }))
        };
        match outcome {
            Ok(Ok(())) => {
                let chunk = self.inflight_input.take().expect("in-flight input remains owned");
                if source_stopped && self.pretrigger.as_ref().is_some_and(|history| history.disabled) {
                    self.committed_input = Some(chunk);
                    false
                } else {
                    true
                }
            }
            Ok(Err(error)) => {
                if allow_failed_source && self.engine.failure().is_some() {
                    if let Some(history) = &mut self.pretrigger { history.disabled = true; }
                }
                let chunk = self.inflight_input.take().expect("in-flight input remains owned");
                if error.committed && self.pretrigger.is_some() { self.committed_input = Some(chunk); }
                else if !error.committed { self.pending_input = Some(chunk); self.pending_input_rejected = true; }
                false
            }
            Err(_) => {
                self.inflight_unknown = true;
                if let Some(history) = &mut self.pretrigger { history.disabled = true; }
                self.engine.fail_source("input dispatch panicked; block commit state is unknown".into());
                false
            }
        }
    }

    // Any in-flight slot visible between worker calls represents an abandoned
    // operation. Freeze history before any subsequent pump or shutdown work.
    fn latch_abandoned_inflight(&mut self) {
        if self.pretrigger.as_ref().is_some_and(|history| history.prepared.iter()
            .any(|slot| slot.reserved_history && slot.status == PreparedEnvelopeStatus::OutcomeUnknown)) {
            self.engine.retain_reserved_history_evidence = true;
        }
        if self.pretrigger.as_ref().is_some_and(|history| history.prepared.iter()
            .any(|slot| slot.status == PreparedEnvelopeStatus::OutcomeUnknown)
            || history.intents.iter().any(|intent| intent.kind == PretriggerKind::CandidateEnvelope && intent.result.is_none())) {
            self.engine.retain_candidate_evidence = true;
        }
        if self.inflight_input.is_some() {
            self.inflight_unknown = true;
            if let Some(history) = &mut self.pretrigger { history.disabled = true; }
            self.engine.fail_source("input dispatch was interrupted; block commit state is unknown".into());
        }
        let protection_unknown = self.pretrigger.as_ref().is_some_and(|history| !history.disabled
            && (history.intents.iter().any(|intent| intent.kind == PretriggerKind::CandidateEnvelope && intent.result.is_none())
            || history.prepared.iter().any(|slot| {
                if slot.status == PreparedEnvelopeStatus::OutcomeUnknown { return true; }
                if slot.status != PreparedEnvelopeStatus::Bound { return false; }
                !slot.reservation.is_some_and(|id| matches!(history.ring.retention_reservation_state(id),
                    Ok(RetentionReservationState::Guarded(_))))
            })));
        if protection_unknown {
            if let Some(history) = &mut self.pretrigger { history.disabled = true; }
            self.engine.fail_source("prepared event protection was interrupted or not installed".into());
        }
    }

    fn take_control_events(&mut self) -> Vec<CaptureEvent> {
        if self.raw_recovery_batch.as_ref().is_some_and(|batch| batch.complete && batch.writer_finalization_allowed) {
            self.engine.take_events()
        } else if self.inflight_input.is_some() || self.raw_recovery_batch.is_some() {
            // A partially modified ledger must not be retired by processing a
            // writer checkpoint until the unknown block is reconciled.
            std::mem::take(&mut self.engine.events)
        } else {
            self.engine.take_events()
        }
    }

    /// Deliver immediately available input and writer events. A session's
    /// AudioReceived event does not stop other overlapping sessions. Automatic
    /// stop happens only after all registered windows have received their goal.
    pub fn pump(&mut self) -> Vec<CaptureEvent> {
        if self.raw_recovery_batch.is_some() { return self.take_control_events(); }
        self.latch_abandoned_inflight();
        if self.inflight_input.is_some() {
            if !self.source_stopped { self.stop_inner(SourceFinish::Partial, self.stop_timeout, None); }
            return self.take_control_events();
        }
        self.engine.poll_writers();
        if !self.priority_warning_sent && self.input.realtime_denied() {
            self.priority_warning_sent = true;
            self.engine
                .events
                .push(CaptureEvent::RealtimePriorityDenied);
        }
        if !self.source_stopped {
            self.input.check_timeout(self.timeout);
            if let Some(reason) = self.source_failure() {
                self.engine.fail_source(reason);
                self.stop_inner(SourceFinish::Partial, self.stop_timeout, None);
            } else {
                // Bound one pump call so input, writer and control work remain responsive.
                for _ in 0..64 {
                    if self.inflight_input.is_some() || self.committed_input.is_some() { break; }
                    let pending = self.pending_input.take();
                    if pending.is_some() { self.pending_input_rejected = false; }
                    self.inflight_input = pending.or_else(|| self.input.try_recv());
                    if self.inflight_input.is_none() { break; }
                    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
                    if self.defer_or_arm_mixed_admission_fixture() { break; }
                    if !self.dispatch_inflight(false) { break; }
                    if self.source_failure().is_some() {
                        break;
                    }
                }
                if self.inflight_input.is_some() {
                    self.stop_inner(SourceFinish::Partial, self.stop_timeout, None);
                } else if let Some(reason) = self.source_failure() {
                    self.engine.fail_source(reason);
                    self.stop_inner(SourceFinish::Partial, self.stop_timeout, None);
                } else {
                    if let Some(cutoff) = self.input.clean_through_frames() {
                        self.engine.certify_wasapi_prefix(cutoff);
                    }
                    if !self.keep_stream_open && self.engine.all_received() {
                        self.stop_inner(SourceFinish::Complete, self.stop_timeout, None);
                    }
                }
            }
        } else if self.pending_finalization.is_some() {
            if self.source_quiescent != Some(true) {
                let report = self.input.stop(Duration::ZERO);
                self.observe_input_stop(report);
            }
            if self.source_quiescent == Some(true) {
                self.finalize_stopped_source(None);
            }
        }
        self.take_control_events()
    }

    fn source_failure(&self) -> Option<String> {
        if let Some(reason) = self.engine.failure() {
            return Some(reason.to_owned());
        }
        let bits = self.input.backend_faults();
        if bits != 0 {
            let detail = self
                .input
                .diagnostic()
                .map(|value| {
                    format!(
                        "stage={}, hresult=0x{:08x}, context_a={}, context_b={}",
                        value.stage, value.hresult as u32, value.context_a, value.context_b,
                    )
                })
                .unwrap_or_else(|| "no backend diagnostic".into());
            return Some(format!(
                "audio input capture integrity fault bits: 0x{bits:x}, {detail}"
            ));
        }
        self.input
            .fault()
            .map(|fault| format!("input fault: {fault:?}"))
    }

    /// User stop preserves the valid received prefix but is never automatically
    /// promoted to a complete test.
    pub fn stop_partial(&mut self) {
        self.stop_inner(SourceFinish::Partial, self.stop_timeout, None);
    }

    /// A one-window owner using a prewarmed source may close it after the
    /// entire requested window is received. Source faults still force Partial.
    pub(crate) fn stop_received_reserved_window(&mut self) {
        if self.keep_stream_open && !self.source_stopped && self.engine.all_received()
            && self.source_failure().is_none() {
            self.stop_inner(SourceFinish::Complete, self.stop_timeout, None);
        }
    }

    fn stop_inner(&mut self, finish: SourceFinish, stop_timeout: Duration, deadline: Option<Instant>) {
        self.engine.stop_live_monitor();
        if self.source_stopped {
            return;
        }
        self.latch_abandoned_inflight();
        if self.source_failure().is_some() {
            if let Some(history) = &mut self.pretrigger { history.disabled = true; }
        }
        self.source_stopped = true;
        self.pending_finalization = Some(finish);
        let report = self.input.stop(stop_timeout);
        self.observe_input_stop(report);
        if self.source_quiescent == Some(true) {
            self.finalize_stopped_source(deadline);
        }
    }

    fn observe_input_stop(&mut self, report: crate::cpal_input::StopReport) {
        self.source_quiescent = Some(report.quiescent);
        if report.capture_failed() {
            if let Some(history) = &mut self.pretrigger { history.disabled = true; }
            self.engine
                .fail_source(format!("input stop was not clean: {report:?}"));
            self.pending_finalization = Some(SourceFinish::Partial);
        }
    }

    fn finalize_stopped_source(&mut self, deadline: Option<Instant>) {
        let Some(finish) = self.pending_finalization else {
            return;
        };
        if deadline.is_some_and(|limit| Instant::now() >= limit) { return; }
        self.engine.source_quiescent_for_recovery = true;
        // Hold the earlier committed raw block until a caller has recovered it;
        // do not accumulate or reorder more unprojected blocks in memory.
        if self.committed_input.is_some() || self.inflight_input.is_some() { return; }
        if self.raw_diversion {
            if self.pending_input.is_none() { self.pending_input = self.input.try_recv(); self.pending_input_rejected = false; }
            if self.pending_input.is_some() { return; }
            self.pending_finalization = None;
            self.engine.finish(false);
            return;
        }
        // Only after callbacks retire can the accepted queue be drained fully.
        // On a device fault the resulting prefix remains explicitly partial.
        for _ in 0..64 {
            if deadline.is_some_and(|limit| Instant::now() >= limit) { return; }
            let pending = self.pending_input.take();
            if pending.is_some() { self.pending_input_rejected = false; }
            self.inflight_input = pending.or_else(|| self.input.try_recv());
            if self.inflight_input.is_none() {
                // Once the closed source is drained, its stop provenance
                // travels with the writer even if the login session ends.
                self.pending_finalization = None;
                if finish == SourceFinish::OperatorPartial && self.source_failure().is_some() {
                    self.engine.finish_from_source(SourceFinish::Partial);
                } else {
                    self.engine.finish_from_source(finish);
                }
                return;
            }
            if !self.dispatch_inflight(true) {
                self.pending_finalization = Some(SourceFinish::Partial);
                return;
            }
        }
    }

    pub fn source_recovery_status(&self) -> SourceRecoveryStatus {
        source_recovery_status(self.source_quiescent,
            self.pending_input.as_ref().map(|chunk| chunk.as_audio_block().sample_start),
            self.first_unprojected_sample, self.input.fault(), self.input.backend_faults(),
            self.input.accepted_through())
    }

    /// Cheap gate for control-plane recovery operations. No queues or
    /// per-session ledgers are scanned while input callbacks may still run.
    pub fn source_recovery_ready(&self) -> bool {
        self.source_stopped && self.source_quiescent == Some(true)
    }

    /// The acceptance barrier alone can precede native ASIO closure. Retry
    /// the same input's nonblocking stop state and check that native stream,
    /// callbacks and its device lease have actually retired.
    pub(crate) fn native_source_closed_for_handoff(&mut self) -> bool {
        if !self.source_recovery_ready() { return false; }
        let report = self.input.stop(Duration::ZERO);
        self.input.closed_and_quiescent(&report)
    }

    /// Original immutable reserved request, when its admitted engine owner is
    /// still present. Unknown handoffs must be obtained from their own token.
    pub(crate) fn reserved_manifest_for_raw(&self, id: CaptureId) -> Result<&CaptureManifest, String> {
        let session = self.engine.sessions.get(&id).ok_or("reserved raw owner is missing")?;
        if session.reserved_handoff.is_none() { return Err("raw owner is not reserved".into()); }
        Ok(&session.recovery_identity.as_ref().ok_or("reserved raw identity is missing")?.manifest)
    }

    pub(crate) fn held_raw_recovery_batch(&self) -> Option<RawRecoveryBatch> {
        self.raw_recovery_batch.as_ref().filter(|batch| batch.complete)
            .map(|batch| RawRecoveryBatch(Arc::clone(batch)))
    }

    /// Observe every projection block still held for the original ordinary
    /// reserved owner after an unknown input handoff. This is not a live or raw
    /// handoff: it neither polls the writer nor certifies coordinates, counts,
    /// timing, continuity, persistence, or native device closure. In
    /// particular, overlapping raw and projected evidence stays separate.
    /// `None` means only that the current ledger has no visible blocks.
    #[doc(hidden)]
    pub fn snapshot_unknown_projected_pcm(
        &self, id: CaptureId, raw: &RawRecoveryBatch,
    ) -> Result<Option<DiagnosticProjectedRecovery>, String> {
        if !self.source_recovery_ready() {
            return Err("input acceptance gate is not stopped for diagnostic recovery".into());
        }
        let batch = self.raw_recovery_batch.as_ref().ok_or("frozen raw input is not held")?;
        if !Arc::ptr_eq(batch, &raw.0) {
            return Err("diagnostic raw batch is not the original frozen batch".into());
        }
        if !batch.complete || !batch.has_unknown_commit || batch.writer_finalization_allowed
            || !batch.blocks.iter().any(|block| block.state == InputCommitState::Unknown)
            || !self.raw_diversion || self.inflight_input.is_some() || self.committed_input.is_some()
            || self.pending_input.is_some() || self.input.queued_blocks() != 0
            || batch.accepted_through != self.input.accepted_through()
            || self.pretrigger.is_some() || self.engine.retain_reserved_history_evidence
            || self.engine.retain_candidate_evidence || self.engine.reserved_unknown.is_some() {
            return Err("input ownership is not a frozen ordinary Unknown batch".into());
        }
        if self.engine.sessions.len() != 1 || self.engine.coordinator.owner_count() != 1
            || batch.owners.len() != 1 || batch.owners[0].0 != id {
            return Err("diagnostic projection requires the original single owner".into());
        }
        let session = self.engine.sessions.get(&id).ok_or("reserved projection owner is missing")?;
        let identity = session.recovery_identity.as_ref().ok_or("reserved projection identity is missing")?;
        let owner = &batch.owners[0].1;
        let generation = batch.generation.generation.get();
        if generation == 0 || self.engine.stream_generation != Some(generation)
            || session.stream_generation != Some(generation) || owner.stream_generation != Some(generation)
            || session.reserved_handoff.is_none() || session.history_recovery.is_some() || session_is_envelope(session)
            || batch.original_manifest.version != MANIFEST_VERSION
            || batch.original_manifest.phase != ManifestPhase::Prepared || batch.original_manifest.candidate_coverage.is_some()
            || batch.sample_rate != self.engine.sample_rate || owner.sample_rate != batch.sample_rate
            || batch.original_manifest.sample_rate != batch.sample_rate || batch.channels != self.engine.input_channels
            || session.channels.is_empty() || session.channels.iter().any(|&channel| channel >= batch.channels)
            || owner.channels != session.channels
            || !batch.original_manifest.source_channels.iter().copied().map(usize::from).eq(session.channels.iter().copied())
            || owner.run_id.as_deref() != Some(identity.run_id.as_str())
            || owner.audio_data_id.as_deref() != Some(identity.audio_data_id.as_str())
            || owner.planned_wav_path.as_ref() != Some(&identity.planned_wav_path) {
            return Err("diagnostic projection owner or channel identity differs".into());
        }
        let original = serde_json::to_vec(&batch.original_manifest).map_err(|error| error.to_string())?;
        if serde_json::to_vec(&identity.manifest).map_err(|error| error.to_string())? != original
            || owner.manifest_snapshot.as_ref().map(serde_json::to_vec).transpose()
                .map_err(|error| error.to_string())?.as_deref() != Some(original.as_slice()) {
            return Err("diagnostic projection original manifest differs".into());
        }
        if session.live_recovery.len() > MAX_RECOVERY_BLOCKS_PER_SESSION {
            return Err("diagnostic projection block count exceeds its recovery bound".into());
        }
        // A pending Data command is covered only by the same allocation and
        // exact valid ledger declaration. A different or malformed declaration
        // must be exported independently, even if it shares PCM bytes.
        let mut ledger_ranges = std::collections::HashSet::new();
        ledger_ranges.try_reserve(session.live_recovery.len())
            .map_err(|_| "cannot reserve diagnostic allocation identities")?;
        for block in &session.live_recovery {
            if let Some(frames) = block.end.checked_sub(block.start).filter(|&frames| frames != 0) {
                let samples = usize::try_from(frames).ok().and_then(|frames| frames.checked_mul(session.channels.len()));
                if samples == Some(block.payload.samples.len()) {
                    ledger_ranges.insert((Arc::as_ptr(&block.payload), block.start, frames));
                }
            }
        }
        let mut pending_count = 0_usize;
        let mut pending_total = 0_usize;
        for command in &session.pending_data {
            match command {
                WriterCommand::Data { start, frames, payload } => {
                    pending_total = pending_total.checked_add(1)
                        .filter(|&count| count <= MAX_RECOVERY_BLOCKS_PER_SESSION)
                        .ok_or("diagnostic pending block count exceeds its recovery bound")?;
                    if !ledger_ranges.contains(&(Arc::as_ptr(payload), *start, *frames)) { pending_count += 1; }
                }
                WriterCommand::HistorySeed { .. } => {
                    return Err("diagnostic projection cannot identify a history command as ordinary input".into());
                }
                _ => {}
            }
        }
        if session.live_recovery.is_empty() && pending_count == 0 { return Ok(None); }
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(session.live_recovery.len())
            .map_err(|_| "cannot reserve diagnostic projection descriptors")?;
        for block in &session.live_recovery {
            // Preserve actual ranges and sample lengths verbatim, including
            // an incoherent declaration after a partial panic. Boxed slices
            // themselves remain valid and immutable.
            blocks.push(LiveRecoveryBlock {
                start:block.start, end:block.end, payload:Arc::clone(&block.payload),
            });
        }
        let mut pending_blocks = Vec::new();
        pending_blocks.try_reserve_exact(pending_count)
            .map_err(|_| "cannot reserve diagnostic pending descriptors")?;
        let mut pending_provenance = Vec::new();
        pending_provenance.try_reserve_exact(pending_total)
            .map_err(|_| "cannot reserve diagnostic pending provenance")?;
        for command in &session.pending_data {
            if let WriterCommand::Data { start, frames, payload } = command {
                pending_provenance.push(DiagnosticPendingData {
                    start_frame:*start, declared_frames:*frames, payload:Arc::clone(payload),
                });
                if !ledger_ranges.contains(&(Arc::as_ptr(payload), *start, *frames)) {
                    pending_blocks.push(DiagnosticPendingData {
                        start_frame:*start, declared_frames:*frames, payload:Arc::clone(payload),
                    });
                }
            }
        }
        Ok(Some(DiagnosticProjectedRecovery {
            recovery:LiveRecovery { capture_id:id, metadata:owner.clone(), blocks },
            raw_batch:RawRecoveryBatch(Arc::clone(batch)),
            pending_blocks,
            pending_provenance,
            authority:Arc::new(()),
        }))
    }

    /// A returned append/sync failure is distinct from a panic or a failed
    /// diagnostic marker. Keep all writer commands parked even when each is
    /// already represented by the independently held diagnostic snapshot.
    fn retire_failed_unknown_writer(
        &mut self, id: CaptureId, diagnostic: &DiagnosticProjectedRecovery,
        handoff: &Arc<ReservedHandoff>, expected_frames: u64,
    ) -> Result<Option<RetiredUnknownWriter>, String> {
        {
            let session = self.engine.sessions.get_mut(&id).ok_or("reserved writer owner is missing")?;
            if session.writer_join_failed { return Err("reserved writer thread join failed".into()); }
            if !session.writer_joined {
                let thread = session.writer_thread.as_ref().ok_or("reserved writer join handle is missing")?;
                if !thread.is_finished() { return Ok(None); }
                let thread = session.writer_thread.take().expect("writer handle was checked");
                if thread.join().is_err() {
                    session.writer_join_failed = true;
                    return Err("reserved writer panicked during failed-writer retirement".into());
                }
                session.writer_joined = true;
            }
        }
        let mut slot = match handoff.custody.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err("reserved writer custody is poisoned".into()),
        };
        let custody = slot.as_mut().ok_or("failed writer custody is no longer held")?;
        if custody.sink.is_some() || custody.returned_failure.is_none() {
            return Err("writer did not explicitly publish a returned append or checkpoint failure".into());
        }
        park_failed_writer_queue(custody)?;
        let marker = match self.unknown_retirement.as_mut() {
            None => None,
            Some(retirement) => {
                if !Arc::ptr_eq(&retirement.authority, &diagnostic.authority)
                    || !matches!(&retirement.state, UnknownRetirementState::Sent) {
                    return Err("diagnostic marker outcome is not an unconsumed send".into());
                }
                match retirement.reply.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => Some((Arc::clone(&retirement.authority), Arc::clone(&retirement.marker))),
                    _ => {
                        retirement.state = UnknownRetirementState::Failed;
                        return Err("diagnostic marker has an acknowledgement or missing sender".into());
                    }
                }
            }
        };
        for command in custody.active.iter().chain(custody.trailing.iter()) {
            if !unknown_custody_data_covered(command, diagnostic) {
                return Err("failed writer active or trailing command lacks exact archived coverage".into());
            }
        }
        let mut marker_seen = false;
        for command in &custody.queued {
            match command {
                WriterCommand::Data { .. } if !marker_seen && unknown_custody_data_covered(command, diagnostic) => {},
                WriterCommand::DiagnosticPartial { authority, marker:actual, .. } if !marker_seen
                    && marker.as_ref().is_some_and(|(expected_authority, expected_marker)| {
                        Arc::ptr_eq(authority, expected_authority) && Arc::ptr_eq(actual, expected_marker)
                    }) => marker_seen = true,
                _ => return Err("failed writer queue contains uncovered, conflicting, or post-marker commands".into()),
            }
        }
        if marker.is_some() != marker_seen {
            return Err("failed writer diagnostic marker is missing or unrecognized".into());
        }
        let failure = custody.returned_failure.as_ref().expect("returned failure was checked");
        if failure.report.outcome != WavOutcome::Partial || failure.report.expected_frames != expected_frames {
            return Err("returned writer failure report does not match the original partial".into());
        }
        let mut detail = String::new();
        detail.try_reserve_exact(failure.detail.len()).map_err(|_| "cannot retain writer failure detail")?;
        detail.push_str(&failure.detail);
        let mut state = match handoff.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err("reserved writer handoff is poisoned".into()),
        };
        if !matches!(&*state, ReservedHandoffState::Ready(finalizer) if finalizer.report().wav == failure.report) {
            return Err("returned failure does not match the original published finalizer".into());
        }
        let retirement = self.unknown_retirement.take();
        if marker_seen != retirement.is_some() {
            self.unknown_retirement = retirement;
            return Err("failed writer marker ownership changed before transfer".into());
        }
        let Some(commands) = slot.take() else {
            self.unknown_retirement = retirement;
            return Err("failed writer command custody changed before transfer".into());
        };
        let previous = std::mem::replace(&mut *state, ReservedHandoffState::Taken);
        match previous {
            ReservedHandoffState::Ready(mut finalizer) => {
                finalizer.set_engine_completion(false, None);
                Ok(Some(RetiredUnknownWriter::FailedCheckpoint {
                    finalizer, failure_detail:detail,
                    _commands:RetiredFailedWriterCustody(commands, retirement),
                }))
            }
            other => {
                *state = other;
                *slot = Some(commands);
                self.unknown_retirement = retirement;
                Err("failed writer finalizer ownership changed before transfer".into())
            }
        }
    }

    /// Explicitly finish the original ordinary writer after an unknown input
    /// handoff. The raw slots and every producer-side projection remain held;
    /// this does not acknowledge PCM or release any capture/storage lease.
    /// `None` is retryable. The caller must retain the same diagnostic and its
    /// independently verified archive custody before and after this operation.
    pub(crate) fn retire_unknown_writer(
        &mut self, id: CaptureId, diagnostic: &DiagnosticProjectedRecovery,
    ) -> Result<Option<RetiredUnknownWriter>, String> {
        if !self.native_source_closed_for_handoff() { return Ok(None); }
        if self.unknown_retirement.as_ref().is_some_and(|state| !Arc::ptr_eq(&state.authority, &diagnostic.authority)) {
            return Err("another diagnostic snapshot owns writer retirement".into());
        }
        let comparison = self.snapshot_unknown_projected_pcm(id, diagnostic.raw_batch())
            .and_then(|current| current.ok_or_else(|| "unknown projection is no longer held".into()))
            .and_then(|current| same_diagnostic_recovery(&current, diagnostic));
        match comparison {
            Ok(true) => {},
            Ok(false) => {
                if let Some(state) = &mut self.unknown_retirement { state.state = UnknownRetirementState::Failed; }
                return Err("unknown projection or producer provenance changed".into());
            }
            Err(error) => {
                if let Some(state) = &mut self.unknown_retirement { state.state = UnknownRetirementState::Failed; }
                return Err(error);
            }
        }
        let (sender, handoff, expected_frames, already_finished, session_failed) = {
            let session = self.engine.sessions.get(&id).ok_or("reserved writer owner is missing")?;
            if session_is_envelope(session) || session.history_recovery.is_some()
                || session.pending_finish.is_some() || session.finish_sent.is_some() || session.early_finalizing
                || self.engine.finishing || session.pending_data.iter().any(|command| !matches!(command, WriterCommand::Data { .. })) {
                return Err("reserved writer has prior completion, failure, or unsupported pending commands".into());
            }
            let handoff = session.reserved_handoff.as_ref().ok_or("reserved writer handoff is missing")?;
            let finished = session.writer_thread.as_ref().is_none_or(|thread| thread.is_finished());
            (session.writer.clone(), Arc::clone(handoff), session.expected_frames, finished,
                session.failed || session.terminal || session.recovery_report_pending || session.writer_join_failed)
        };
        let has_custody = match handoff.custody.try_lock() {
            Ok(custody) => custody.is_some(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err("reserved writer custody is poisoned".into()),
        };
        if has_custody {
            return self.retire_failed_unknown_writer(id, diagnostic, &handoff, expected_frames);
        }
        if session_failed { return Err("reserved writer has an unconfirmed prior failure".into()); }
        if self.unknown_retirement.is_none() {
            if already_finished { return Err("reserved writer exited before diagnostic retirement".into()); }
            match handoff.state.try_lock() {
                Ok(state) if matches!(*state, ReservedHandoffState::Prepared(_) | ReservedHandoffState::Running) => {},
                Ok(_) => return Err("reserved writer has prior or conflicting completion".into()),
                Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
                Err(std::sync::TryLockError::Poisoned(_)) => return Err("reserved writer handoff is poisoned".into()),
            }
            let (reply, receiver) = mpsc::sync_channel(1);
            let marker = Arc::new(());
            self.unknown_retirement = Some(UnknownWriterRetirement {
                authority:Arc::clone(&diagnostic.authority), marker:Arc::clone(&marker),
                reply:receiver, state:UnknownRetirementState::Sending,
            });
            let command = WriterCommand::DiagnosticPartial { authority:Arc::clone(&diagnostic.authority), marker, reply,
                #[cfg(test)] panic_after_ack:false };
            let sent = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sender.try_send(command)));
            match sent {
                Ok(Ok(())) => self.unknown_retirement.as_mut().expect("retirement is held").state = UnknownRetirementState::Sent,
                Ok(Err(TrySendError::Full(_))) => { self.unknown_retirement = None; return Ok(None); }
                Ok(Err(TrySendError::Disconnected(_))) => {
                    self.unknown_retirement.as_mut().expect("retirement is held").state = UnknownRetirementState::Failed;
                    return Err("reserved writer disconnected before diagnostic retirement".into());
                }
                Err(payload) => {
                    std::mem::forget(payload);
                    self.unknown_retirement.as_mut().expect("retirement is held").state = UnknownRetirementState::Failed;
                    return Err("diagnostic writer admission outcome is unknown".into());
                }
            }
        }
        let retirement = self.unknown_retirement.as_mut().expect("retirement is held");
        match &retirement.state {
            UnknownRetirementState::Sending | UnknownRetirementState::Failed => {
                return Err("diagnostic writer retirement is unconfirmed".into());
            }
            UnknownRetirementState::Sent => match retirement.reply.try_recv() {
                Ok(ack) => {
                    if !Arc::ptr_eq(&ack.authority, &retirement.authority) || !Arc::ptr_eq(&ack.marker, &retirement.marker)
                        || ack.report.outcome != WavOutcome::Partial || ack.report.error.is_some()
                        || !ack.report.header_durable || ack.report.expected_frames != expected_frames
                        || ack.report.received_frames != ack.report.written_frames
                        || ack.report.written_frames != ack.report.durable_frames {
                        retirement.state = UnknownRetirementState::Failed;
                        return Err("diagnostic writer acknowledgement is invalid".into());
                    }
                    retirement.state = UnknownRetirementState::Acknowledged { report:ack.report, joined:false };
                }
                Err(mpsc::TryRecvError::Empty) if !already_finished => return Ok(None),
                Err(_) => {
                    retirement.state = UnknownRetirementState::Failed;
                    return Err("diagnostic writer exited without its acknowledgement".into());
                }
            },
            UnknownRetirementState::Acknowledged { .. } => {},
        }
        let joined = matches!(&retirement.state, UnknownRetirementState::Acknowledged { joined:true, .. });
        if !joined {
            let session = self.engine.sessions.get_mut(&id).ok_or("reserved writer owner is missing")?;
            if session.writer_thread.as_ref().is_some_and(|thread| !thread.is_finished()) { return Ok(None); }
            let thread = session.writer_thread.take().ok_or("reserved writer join handle is missing")?;
            if thread.join().is_err() {
                self.engine.sessions.get_mut(&id).expect("owner was checked").writer_join_failed = true;
                self.unknown_retirement.as_mut().expect("retirement is held").state = UnknownRetirementState::Failed;
                return Err("reserved writer panicked during diagnostic retirement".into());
            }
            self.engine.sessions.get_mut(&id).expect("owner was checked").writer_joined = true;
            if let UnknownRetirementState::Acknowledged { joined, .. } = &mut self.unknown_retirement.as_mut().expect("retirement is held").state {
                *joined = true;
            }
        }
        // The writer may have published an ack and then unwound before its
        // thread exited. Joining alone does not rule out retained custody.
        match handoff.custody.try_lock() {
            Ok(custody) if custody.is_none() => {},
            Ok(_) => {
                self.unknown_retirement.as_mut().expect("retirement is held").state = UnknownRetirementState::Failed;
                return Err("reserved writer retained custody after acknowledgement".into());
            }
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                self.unknown_retirement.as_mut().expect("retirement is held").state = UnknownRetirementState::Failed;
                return Err("reserved writer custody is poisoned after acknowledgement".into());
            }
        }
        let expected = match &self.unknown_retirement.as_ref().expect("retirement is held").state {
            UnknownRetirementState::Acknowledged { report, joined:true } => report,
            _ => return Err("diagnostic writer join is unconfirmed".into()),
        };
        let mut state = match handoff.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err("reserved writer handoff is poisoned".into()),
        };
        let matches_ack = matches!(&*state, ReservedHandoffState::Ready(finalizer) if finalizer.report().wav == *expected);
        if !matches_ack {
            drop(state);
            self.unknown_retirement.as_mut().expect("retirement is held").state = UnknownRetirementState::Failed;
            return Err("diagnostic writer finalizer differs from its acknowledgement".into());
        }
        let previous = std::mem::replace(&mut *state, ReservedHandoffState::Taken);
        let ReservedHandoffState::Ready(mut finalizer) = previous else { unreachable!("checked finalizer") };
        finalizer.set_engine_completion(false, None);
        self.unknown_retirement = None;
        Ok(Some(RetiredUnknownWriter::CleanPartial(finalizer)))
    }

    pub(crate) fn raw_recovery_triggered(&self) -> bool {
        self.raw_recovery_batch.is_some() || self.inflight_input.is_some() || self.inflight_unknown
            || self.committed_input.is_some() || self.pending_input_rejected
    }

    /// A known-uncommitted ordinary raw tail does not make the preceding
    /// projected live ledger ambiguous. Both must be preserved independently.
    fn frozen_raw_allows_live_snapshot(&self) -> bool {
        self.pretrigger.is_none() && self.raw_recovery_batch.as_ref().is_some_and(|batch| {
            batch.complete && batch.writer_finalization_allowed
                && batch.blocks.iter().all(|block| block.state == InputCommitState::NotCommitted)
        })
    }

    fn validate_raw_snapshot_budget(&self, manifest: &CaptureManifest, blocks: usize) -> Result<(), String> {
        if self.engine.sessions.len() > MAX_RAW_BATCH_OWNERS {
            return Err("raw recovery owner count exceeds 128".into());
        }
        // Reserve bounded envelope/key space for every RawObservation and
        // owner as well as the full physical source-channel list. This is a
        // serialization budget, not an exact cap on allocator overhead.
        let overhead = blocks.checked_mul(640)
            .and_then(|value| self.engine.sessions.len().checked_mul(1024).and_then(|owners| value.checked_add(owners)))
            .and_then(|value| self.engine.input_channels.checked_mul(8).and_then(|channels| value.checked_add(channels)))
            .and_then(|value| value.checked_add(8192))
            .filter(|&value| value <= MAX_RAW_BATCH_METADATA_BYTES)
            .ok_or("raw recovery metadata exceeds 8 MiB")?;
        let mut limit = RawMetadataLimit { bytes: overhead };
        serde_json::to_writer(&mut limit, manifest).map_err(|error| format!("raw recovery manifest: {error}"))?;
        for (&id, session) in &self.engine.sessions {
            let request = self.engine.coordinator.request_spec(id).ok();
            let bounds = self.engine.coordinator.snapshot(id).ok().and_then(|snapshot| snapshot.bounds);
            let identity = session.recovery_identity.as_ref().map(|identity| (
                &identity.run_id, &identity.audio_data_id, &identity.planned_wav_path, &identity.manifest,
            ));
            serde_json::to_writer(&mut limit, &(id, &session.channels, &session.path,
                session.stream_generation, session.durable_through, identity, bounds,
                request.map(|request| request.requested_monotonic_seconds.to_bits()),
                request.map(|request| request.warmup_frames), request.map(|request| request.target_frames)))
                .map_err(|error| format!("raw recovery owner metadata: {error}"))?;
        }
        Ok(())
    }

    /// Freeze original CPAL pool slots after the input acceptance gate is
    /// sealed. Queue removal transfers ownership into a worker-held Arc; it
    /// never projects, replays, copies PCM, or acknowledges any slot. All
    /// descriptor capacity and metadata are reserved before the first move.
    pub(crate) fn freeze_reserved_raw_recovery(
        &mut self,
        generation: &crate::stream_generation_registry::GenerationReservation,
        reservation_fingerprint: [u8; 32],
        original_manifest: &CaptureManifest,
    ) -> Result<Option<RawRecoveryBatch>, String> {
        if !self.source_recovery_ready() {
            return Err("input acceptance gate has not reached the stopped recovery barrier".into());
        }
        if generation.generation.get() == 0 || self.engine.stream_generation != Some(generation.generation.get()) {
            return Err("raw recovery stream generation is missing or differs".into());
        }
        if original_manifest.version != MANIFEST_VERSION || original_manifest.phase != ManifestPhase::Prepared
            || original_manifest.candidate_coverage.is_some() || original_manifest.sample_rate != self.engine.sample_rate
            || original_manifest.source_channels.is_empty()
            || original_manifest.source_channels.iter().any(|&channel| usize::from(channel) >= self.engine.input_channels) {
            return Err("original raw recovery request does not match the input".into());
        }
        if let Some(batch) = self.raw_recovery_batch.as_ref() {
            if batch.generation != *generation || batch.reservation_fingerprint != reservation_fingerprint
                || serde_json::to_vec(&batch.original_manifest).map_err(|error| error.to_string())?
                    != serde_json::to_vec(original_manifest).map_err(|error| error.to_string())? {
                return Err("a different raw recovery batch is already held".into());
            }
            if batch.complete { return Ok(Some(RawRecoveryBatch(Arc::clone(batch)))); }
        } else {
            if self.inflight_unknown && self.inflight_input.is_none() {
                return Err("raw in-flight state is inconsistent; original owners remain held".into());
            }
            if self.pending_input_rejected && self.pending_input.is_none() {
                return Err("rejected raw input is missing; original owners remain held".into());
            }
            // A stopped source may simply have exceeded one drain budget.
            // Freeze only a whole block known rejected, committed-but-held,
            // or interrupted at an unknown engine boundary.
            if !(self.inflight_input.is_some() || self.committed_input.is_some()
                || (self.pending_input_rejected && self.pending_input.is_some())) {
                return Ok(None);
            }
            let queued = self.input.queued_blocks();
            let expected_blocks = queued.checked_add(usize::from(self.pending_input.is_some()))
                .and_then(|count| count.checked_add(usize::from(self.inflight_input.is_some())))
                .and_then(|count| count.checked_add(usize::from(self.committed_input.is_some())))
                .filter(|&count| count <= MAX_RAW_BATCH_BLOCKS)
                .ok_or("raw recovery block count exceeds the input pool bound")?;
            if expected_blocks == 0 { return Ok(None); }
            validate_recovery_manifest(original_manifest)?;
            self.validate_raw_snapshot_budget(original_manifest, expected_blocks)?;
            let mut owners = Vec::new();
            owners.try_reserve_exact(self.engine.sessions.len()).map_err(|_| "cannot reserve raw owner descriptors")?;
            for (&id, session) in &self.engine.sessions {
                owners.push((id, self.engine.recovery_metadata(id, session)));
            }
            let mut blocks = Vec::new();
            blocks.try_reserve_exact(expected_blocks).map_err(|_| "cannot reserve raw block descriptors")?;
            let diagnostic = self.inflight_unknown || self.inflight_input.is_some() || self.pretrigger.is_some()
                || self.raw_diversion || self.first_unprojected_sample.is_some()
                || self.engine.reserved_unknown.is_some() || self.engine.sessions.len() != 1
                || self.engine.sessions.iter().any(|(&id, session)| !session.terminal
                    || session.writer_thread.is_some() || session.recovery_report_pending
                    || self.engine.coordinator.request_spec(id).is_err()
                    || self.engine.coordinator.snapshot(id).is_err());
            let source = self.source_recovery_status();
            let accepted_through = self.input.accepted_through();
            let rejected_start = if self.pending_input_rejected {
                self.pending_input.as_ref().map(|chunk| chunk.as_audio_block().sample_start)
            } else { None };
            let writer_finalization_allowed = self.inflight_input.is_none() && !self.inflight_unknown
                && self.engine.reserved_unknown.is_none() && !self.engine.retain_reserved_history_evidence
                && !self.engine.retain_candidate_evidence && !self.pretrigger_recovery_pending();
            self.raw_recovery_batch = Some(Arc::new(RawRecoveryBatchInner {
                generation:generation.clone(), reservation_fingerprint, original_manifest:original_manifest.clone(),
                sample_rate:self.engine.sample_rate, channels:self.engine.input_channels,
                source, accepted_through, rejected_start,
                queued_at_freeze:queued, owners,
                owner_quality:if diagnostic { RawBatchOwnerQuality::DiagnosticOnly } else { RawBatchOwnerQuality::MatchedWorkerSnapshot },
                blocks, has_unknown_commit:false, expected_blocks,
                software_contiguous_to_accepted:false, writer_finalization_allowed, complete:false,
            }));
            // Set the gate before removing any pool slot. An interrupted freeze
            // leaves already-moved slots in this worker and blocks projection.
            self.raw_diversion = true;
        }
        let batch = Arc::get_mut(self.raw_recovery_batch.as_mut().expect("raw batch installed"))
            .ok_or("incomplete raw batch unexpectedly has external owners")?;
        if let Some(chunk) = self.inflight_input.take() {
            batch.has_unknown_commit = true;
            batch.blocks.push(RetainedRawChunk { state:InputCommitState::Unknown, chunk });
        }
        if let Some(chunk) = self.committed_input.take() {
            batch.blocks.push(RetainedRawChunk { state:InputCommitState::Committed, chunk });
        }
        if let Some(chunk) = self.pending_input.take() {
            batch.blocks.push(RetainedRawChunk { state:InputCommitState::NotCommitted, chunk });
            self.pending_input_rejected = false;
        }
        while batch.blocks.len() < batch.expected_blocks {
            let Some(chunk) = self.input.try_recv() else {
                return Err("raw input queue changed while freezing; moved slots remain held".into());
            };
            batch.blocks.push(RetainedRawChunk { state:InputCommitState::NotCommitted, chunk });
        }
        if self.input.queued_blocks() != 0 {
            return Err("raw input queue exceeded its frozen count; all slots remain held".into());
        }
        batch.blocks.sort_unstable_by_key(|held| held.chunk.as_audio_block().sample_start);
        if let Some(first) = batch.blocks.iter().filter(|held| held.state == InputCommitState::NotCommitted)
            .map(|held| held.chunk.as_audio_block().sample_start).min() {
            batch.source.first_unprojected_sample = Some(batch.source.first_unprojected_sample
                .map_or(first, |previous| previous.min(first)));
        }
        let mut previous = None;
        let mut contiguous = true;
        for held in &batch.blocks {
            let block = held.chunk.as_audio_block();
            let frames = u64::try_from(block.data.len() / batch.channels).ok();
            let end = frames.and_then(|frames| block.sample_start.checked_add(frames));
            if block.data.is_empty() || block.data.len() % batch.channels != 0
                || previous.is_some_and(|end| end != block.sample_start)
                || end.is_none_or(|end| end > batch.accepted_through) {
                contiguous = false;
            }
            previous = end;
        }
        batch.software_contiguous_to_accepted = contiguous && previous == Some(batch.accepted_through);
        batch.complete = true;
        let finish_writer = batch.writer_finalization_allowed;
        if finish_writer {
            // The raw tail remains in the worker-held Arc. Only already
            // projected writer commands can continue, and only as partial.
            self.pending_finalization = None;
            self.engine.finish_from_source(SourceFinish::Partial);
        }
        Ok(Some(RawRecoveryBatch(Arc::clone(self.raw_recovery_batch.as_ref().expect("raw batch held")))))
    }

    /// Whether a held input block has an unknown dispatch outcome. `None`
    /// means callbacks are not known to be quiescent or the held state is
    /// inconsistent. This reads only worker-owned slots; it neither scans nor
    /// consumes the source queue, and does not prove the source is complete.
    pub fn input_inflight_unknown(&self) -> Option<bool> {
        if !self.source_recovery_ready() { return None; }
        if self.raw_recovery_batch.is_some() { return None; }
        if (self.inflight_input.is_some() && self.committed_input.is_some())
            || (self.inflight_unknown && self.inflight_input.is_none()) {
            return None;
        }
        Some(self.inflight_input.is_some())
    }

    /// Inspect a held or queued raw block without switching the source to raw
    /// diversion. If a queued block is moved into the pending slot, normal
    /// stopped-source draining still owns and processes it on the next pump.
    pub fn raw_input_peek(&mut self) -> Result<Option<RawInputRecovery<'_>>, String> {
        if self.raw_recovery_batch.is_some() { return Err("raw input is held in a frozen batch".into()); }
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before raw recovery".into()); }
        if self.inflight_input.is_some() { return Err("an earlier input block has unknown engine commit state".into()); }
        if self.committed_input.is_some() { return Err("recover the earlier committed raw block first".into()); }
        if self.pending_input.is_none() { self.pending_input = self.input.try_recv(); self.pending_input_rejected = false; }
        let Some(chunk) = self.pending_input.as_ref() else { return Ok(None); };
        let block = chunk.as_audio_block();
        Ok(Some(RawInputRecovery { sample_start: block.sample_start,
            frames: (block.data.len() / self.engine.input_channels) as u64,
            sample_rate: self.engine.sample_rate, stream_generation: self.engine.stream_generation,
            engine_commit_state:InputCommitState::NotCommitted,
            channels: self.engine.input_channels, callback_monotonic_seconds: block.callback_monotonic_seconds,
            capture_delay_seconds: block.capture_delay_seconds, capture_clock_verified: block.capture_clock_verified,
            wasapi_qpc: chunk.wasapi_qpc_diagnostic(), samples: block.data }))
    }

    /// The raw block held across an unwind. `Unknown` is intentional: even a
    /// matching engine cursor cannot prove whether any owner ledger changed.
    /// There is no acknowledgement/replay API until that state is reconciled
    /// by a future trusted recovery protocol.
    pub fn unknown_input_recovery(&self) -> Result<Option<RawInputRecovery<'_>>, String> {
        if self.raw_recovery_batch.is_some() { return Err("raw input is held in a frozen batch".into()); }
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before raw recovery".into()); }
        let Some(chunk) = self.inflight_input.as_ref() else { return Ok(None); };
        if self.committed_input.is_some() { return Err("multiple held input states require manual reconciliation".into()); }
        let block = chunk.as_audio_block();
        Ok(Some(RawInputRecovery { sample_start:block.sample_start,
            frames:(block.data.len() / self.engine.input_channels) as u64,
            sample_rate:self.engine.sample_rate, stream_generation:self.engine.stream_generation,
            engine_commit_state:InputCommitState::Unknown, channels:self.engine.input_channels,
            callback_monotonic_seconds:block.callback_monotonic_seconds,
            capture_delay_seconds:block.capture_delay_seconds, capture_clock_verified:block.capture_clock_verified,
            wasapi_qpc:chunk.wasapi_qpc_diagnostic(), samples:block.data }))
    }

    /// Owner metadata is diagnostic only when the block outcome is Unknown;
    /// a partially modified owner or ledger must not be treated as committed.
    pub fn unknown_input_recovery_metadata(&self) -> Result<Vec<(CaptureId, RecoveryMetadata)>, String> {
        if self.raw_recovery_batch.is_some() { return Err("raw input is held in a frozen batch".into()); }
        if !self.source_recovery_ready() || self.inflight_input.is_none() || self.committed_input.is_some() {
            return Err("no unambiguous unknown-state input block is held".into());
        }
        let mut owners = Vec::new();
        owners.try_reserve_exact(self.engine.sessions.len()).map_err(|_| "cannot allocate raw recovery metadata")?;
        for (&id, session) in &self.engine.sessions {
            owners.push((id, self.engine.recovery_metadata(id, session)));
        }
        Ok(owners)
    }

    /// A block already committed to every live owner but not retained by the
    /// history ring. It is recovery-only: replaying it into the engine would
    /// duplicate accepted frames. This in-memory recovery is not crash safe.
    pub fn committed_input_recovery(&self) -> Result<Option<RawInputRecovery<'_>>, String> {
        if self.raw_recovery_batch.is_some() { return Err("raw input is held in a frozen batch".into()); }
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before raw recovery".into()); }
        if self.inflight_input.is_some() { return Err("an input block has unknown engine commit state".into()); }
        let Some(chunk) = self.committed_input.as_ref() else { return Ok(None); };
        let block = chunk.as_audio_block();
        Ok(Some(RawInputRecovery { sample_start:block.sample_start,
            frames:(block.data.len() / self.engine.input_channels) as u64,
            sample_rate:self.engine.sample_rate, stream_generation:self.engine.stream_generation,
            engine_commit_state:InputCommitState::Committed,
            channels:self.engine.input_channels, callback_monotonic_seconds:block.callback_monotonic_seconds,
            capture_delay_seconds:block.capture_delay_seconds, capture_clock_verified:block.capture_clock_verified,
            wasapi_qpc:chunk.wasapi_qpc_diagnostic(), samples:block.data }))
    }

    pub fn committed_input_recovery_metadata(&self) -> Result<Vec<(CaptureId, RecoveryMetadata)>, String> {
        if self.raw_recovery_batch.is_some() { return Err("raw input is held in a frozen batch".into()); }
        if !self.source_recovery_ready() || self.inflight_input.is_some() || self.committed_input.is_none() {
            return Err("no committed raw recovery block is held".into());
        }
        let mut owners = Vec::new();
        owners.try_reserve_exact(self.engine.sessions.len()).map_err(|_| "cannot allocate raw recovery metadata")?;
        for (&id, session) in &self.engine.sessions {
            owners.push((id, self.engine.recovery_metadata(id, session)));
        }
        Ok(owners)
    }

    /// The caller must first persist the whole raw block and its owner/stream
    /// metadata elsewhere. This does not approve the original recording.
    pub(crate) fn acknowledge_committed_input_persisted(&mut self, sample_start: u64) -> Result<(), String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        if !self.source_recovery_ready() || self.inflight_input.is_some() {
            return Err("source callbacks must be quiescent and unknown input resolved before acknowledgement".into());
        }
        if self.candidate_envelope_unresolved() || self.engine.sessions.values().any(session_is_envelope) {
            return Err("candidate envelope requires version-aware raw recovery".into());
        }
        let chunk = self.committed_input.as_ref().ok_or("no committed raw recovery block is held")?;
        if chunk.as_audio_block().sample_start != sample_start { return Err("committed raw recovery cursor changed".into()); }
        self.committed_input = None;
        Ok(())
    }

    /// Metadata for a historical prefix whose pin was not safely handed off.
    /// It is deliberately unavailable until the source callbacks have stopped.
    pub fn pretrigger_pin_recovery(&self) -> Result<Option<PretriggerPinRecovery<'_>>, String> {
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before pin recovery".into()); }
        let Some(history) = &self.pretrigger else { return Ok(None); };
        let Some(retained) = &history.retained_pin else { return Ok(None); };
        let range = history.ring.pin_range(retained.pin).map_err(|error| format!("invalid retained pin: {error:?}"))?;
        Ok(Some(PretriggerPinRecovery { request:&retained.request, envelope_manifest:retained.envelope_manifest.as_ref(), bounds:retained.bounds,
            capture_id:retained.capture_id, frames:range.end - range.start }))
    }

    pub fn pending_pretrigger_intent(&self) -> Result<Option<PendingPretriggerIntent<'_>>, String> {
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before intent inspection".into()); }
        let Some(history) = &self.pretrigger else { return Ok(None); };
        Ok(history.intents.iter().find(|intent| intent.result.is_none()).map(|intent|
            PendingPretriggerIntent { request:&intent.request, envelope_manifest:intent.envelope_manifest.as_ref() }))
    }

    pub fn prepared_envelope_recovery(&self, run_id: &str) -> Result<Option<PreparedEnvelopeRecovery<'_>>, String> {
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before prepared intent inspection".into()); }
        let Some(history) = &self.pretrigger else { return Ok(None); };
        let Some(slot) = history.prepared.iter().find(|slot| slot.request.manifest.run_id == run_id) else { return Ok(None); };
        let reservation_state = slot.reservation.map(|id| history.ring.retention_reservation_state(id)
            .map_err(|error| format!("cannot inspect prepared protection: {error:?}"))).transpose()?;
        let mut packets = Vec::new();
        packets.try_reserve_exact(history.packet_times.len()).map_err(|_| "cannot allocate packet recovery metadata")?;
        packets.extend(history.packet_times.iter().map(|packet| PretriggerPacketRecovery {
            start:packet.start, end:packet.end, capture_start_seconds:packet.capture_start_seconds,
            callback_monotonic_seconds:packet.callback_monotonic_seconds, capture_delay_seconds:packet.capture_delay_seconds,
            capture_clock_verified:packet.capture_clock_verified, wasapi_qpc:packet.wasapi_qpc }));
        Ok(Some(PreparedEnvelopeRecovery { request:&slot.request, manifest_digest:slot.manifest_digest, observation:slot.observation,
            envelope_manifest:slot.envelope_manifest.as_ref(), status:slot.status, reservation_state,
            ring_snapshot:history.ring.recovery_snapshot(), packets }))
    }

    /// Copy ring evidence without acquiring another protection slot. Held or
    /// queued raw blocks and packet metadata must be recovered separately; a
    /// copy does not acknowledge persistence or an event's completion.
    pub fn copy_prepared_ring_recovery(&self, run_id: &str, snapshot: &RingRecoverySnapshot,
        output: &mut [f32]) -> Result<(), String> {
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before prepared history inspection".into()); }
        let history = self.pretrigger.as_ref().ok_or("pretrigger is disabled")?;
        if !history.prepared.iter().any(|slot| slot.request.manifest.run_id == run_id) {
            return Err("prepared run not found".into());
        }
        history.ring.copy_recovery_snapshot(snapshot, output)
            .map_err(|error| format!("cannot copy prepared history: {error:?}"))
    }

    /// Copy a bounded page of the stopped ring without allocating a full-ring
    /// copy. This is read-only evidence, not a persistence acknowledgement.
    pub fn copy_prepared_ring_recovery_range(&self, run_id: &str, snapshot: &RingRecoverySnapshot,
        range: std::ops::Range<u64>, output: &mut [f32]) -> Result<(), String> {
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before prepared history inspection".into()); }
        let history = self.pretrigger.as_ref().ok_or("pretrigger is disabled")?;
        if !history.prepared.iter().any(|slot| slot.request.manifest.run_id == run_id) {
            return Err("prepared run not found".into());
        }
        history.ring.copy_recovery_range(snapshot, range, output)
            .map_err(|error| format!("cannot copy prepared history page: {error:?}"))
    }

    pub fn visit_prepared_ring_recovery_packets(&self, run_id: &str, snapshot: &RingRecoverySnapshot,
        visit: impl FnMut(crate::pretrigger_ring::PacketInfo)) -> Result<(), String> {
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before prepared packet inspection".into()); }
        let history = self.pretrigger.as_ref().ok_or("pretrigger is disabled")?;
        if !history.prepared.iter().any(|slot| slot.request.manifest.run_id == run_id) {
            return Err("prepared run not found".into());
        }
        history.ring.visit_recovery_packets(snapshot, visit)
            .map_err(|error| format!("cannot inspect prepared packets: {error:?}"))
    }

    /// Inspect an unpinned range after an internal pin-resource failure. It is
    /// held in the stopped ring, but cannot yet be copied or acknowledged via
    /// this prototype, so shutdown deliberately remains incomplete.
    pub fn orphaned_pretrigger_history(&self) -> Result<Option<OrphanedPretriggerHistory<'_>>, String> {
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before history recovery".into()); }
        let Some(history) = &self.pretrigger else { return Ok(None); };
        let Some(orphan) = &history.orphaned_range else { return Ok(None); };
        Ok(Some(OrphanedPretriggerHistory { request:&orphan.request, envelope_manifest:orphan.envelope_manifest.as_ref(), bounds:orphan.bounds,
            start:orphan.start, end:orphan.end, reason:&orphan.reason }))
    }

    /// Copy the entire pinned projection into one caller-owned bounded buffer.
    /// Do not enqueue fragments separately: retries would duplicate frames.
    /// This copy is not itself durable and must not be replayed to the old WAV.
    pub fn copy_pretrigger_pin_recovery(&mut self, output: &mut [f32]) -> Result<(), String> {
        if !self.source_recovery_ready() { return Err("source callbacks must be quiescent before pin recovery".into()); }
        let unresolved = self.candidate_envelope_unresolved();
        let history = self.pretrigger.as_mut().ok_or("pretrigger is disabled")?;
        let retained = history.retained_pin.as_ref().ok_or("no pretrigger pin is retained")?;
        if unresolved || retained.envelope_manifest.is_some() {
            return history.ring.copy_projected_for_recovery(retained.pin, &retained.request.channels, output)
                .map_err(|error| format!("cannot copy retained history: {error:?}"));
        }
        // Reset only the ring's copy marker; this never resends a writer seed.
        history.ring.acknowledge_transfer(retained.pin, TransferAcknowledgement::NotAccepted)
            .map_err(|error| format!("cannot reset recovery copy: {error:?}"))?;
        history.ring.copy_projected(retained.pin, &retained.request.channels, output)
            .map_err(|error| format!("cannot copy retained history: {error:?}"))
    }

    /// Acknowledge only after the complete copied samples and original request
    /// metadata are durably stored outside this worker. This confirms neither
    /// source integrity nor a completed recording.
    pub(crate) fn acknowledge_pretrigger_pin_persisted(&mut self) -> Result<(), String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        if !self.source_recovery_ready() || self.inflight_input.is_some() {
            return Err("source callbacks must be quiescent and unknown input resolved before pin acknowledgement".into());
        }
        if self.candidate_envelope_unresolved() { return Err("candidate envelope recovery remains unresolved".into()); }
        let history = self.pretrigger.as_mut().ok_or("pretrigger is disabled")?;
        let retained = history.retained_pin.as_ref().ok_or("no pretrigger pin is retained")?;
        if retained.envelope_manifest.is_some() { return Err("candidate envelope requires version-aware recovery".into()); }
        if !history.ring.acknowledge_transfer(retained.pin, TransferAcknowledgement::RecoveryCacheAccepted)
            .map_err(|error| format!("cannot acknowledge retained history: {error:?}"))? {
            return Err("history copy was not accepted".into());
        }
        history.retained_pin = None;
        Ok(())
    }

    fn pretrigger_recovery_pending(&self) -> bool {
        self.pretrigger_ownership_unresolved()
            || self.pretrigger.as_ref().is_some_and(|history|
                history.prepared.iter().any(|slot| slot.status == PreparedEnvelopeStatus::Bound || slot.reservation.is_some()))
    }

    // A merely Bound event has not created a pin/owner; it prevents whole
    // shutdown but does not prevent a different settled session from retiring.
    fn pretrigger_ownership_unresolved(&self) -> bool {
        self.pretrigger.as_ref().is_some_and(|history| history.retained_pin.is_some() || history.orphaned_range.is_some()
            || history.intents.iter().any(|intent| intent.result.is_none())
            || history.prepared.iter().any(|slot| slot.status == PreparedEnvelopeStatus::OutcomeUnknown
                || (slot.reservation.is_some() && slot.status != PreparedEnvelopeStatus::Bound)))
    }

    fn candidate_envelope_unresolved(&self) -> bool {
        self.pretrigger.as_ref().is_some_and(|history| history.prepared.iter().any(|slot|
            matches!(slot.status, PreparedEnvelopeStatus::Bound | PreparedEnvelopeStatus::OutcomeUnknown)
                || slot.reservation.is_some())
            || history.intents.iter().any(|intent| intent.kind == PretriggerKind::CandidateEnvelope && intent.result.is_none())
            || history.retained_pin.as_ref().is_some_and(|retained| retained.envelope_manifest.is_some())
            || history.orphaned_range.as_ref().is_some_and(|orphan| orphan.envelope_manifest.is_some()))
    }

    /// Structured inventory; Waiting is distinct from Absent. Queue length is
    /// only a stable snapshot after the source callback becomes quiescent.
    pub fn recovery_inventory(&mut self) -> Result<RecoveryInventory, String> {
        if self.raw_recovery_batch.is_none() {
            self.latch_abandoned_inflight();
            if self.inflight_input.is_none() { self.engine.poll_writers(); }
        }
        let queued = self.input.queued_blocks();
        let source_ready = self.source_stopped && self.source_quiescent == Some(true);
        let mut sessions = Vec::new();
        sessions.try_reserve_exact(self.engine.sessions.len()).map_err(|_| "cannot allocate recovery inventory")?;
        for (&id, session) in &self.engine.sessions {
            let ready = self.raw_recovery_batch.is_none() && !session_is_envelope(session) && self.inflight_input.is_none() && session.terminal
                && session.writer_thread.is_none() && !session.recovery_report_pending;
            let availability = |present: bool, allowed: bool| if !present { RecoveryAvailability::Absent }
                else if ready && allowed { RecoveryAvailability::Ready } else { RecoveryAvailability::Waiting };
            let mut live_ranges = Vec::new();
            live_ranges.try_reserve_exact(session.live_recovery.len()).map_err(|_| "cannot allocate recovery ranges")?;
            live_ranges.extend(session.live_recovery.iter().map(|block| (block.start, block.end)));
            sessions.push(SessionRecoveryInventory { capture_id: id, candidate_envelope:session_is_envelope(session),
                history: availability(session.history_recovery.is_some(), true),
                live: availability(!session.live_recovery.is_empty(), self.engine.finishing || self.engine.source_quiescent_for_recovery),
                live_blocks: session.live_recovery.len(),
                history_frames: session.history_recovery.as_ref().map(|history| history.frames), live_ranges });
        }
        Ok(RecoveryInventory { source: self.source_recovery_status(), source_stopped: self.source_stopped,
            queued_input_blocks: queued, committed_input_start:self.committed_input.as_ref()
                .map(|chunk| chunk.as_audio_block().sample_start),
            retained_raw_blocks:self.raw_recovery_batch.as_ref().map_or(0, |batch| batch.blocks.len()),
            unknown_input_start:self.inflight_input.as_ref().map(|chunk| chunk.as_audio_block().sample_start),
            pretrigger_pin_retained:self.pretrigger.as_ref().is_some_and(|history| history.retained_pin.is_some()),
            pretrigger_orphaned_range:self.pretrigger.as_ref().and_then(|history| history.orphaned_range.as_ref())
                .map(|orphan| (orphan.start, orphan.end)),
            pretrigger_outcome_unknown:self.pretrigger.as_ref().is_some_and(|history| history.intents.iter()
                .any(|intent| intent.result.is_none()) || history.prepared.iter()
                    .any(|slot| slot.status == PreparedEnvelopeStatus::OutcomeUnknown)),
            prepared_event_pending:self.pretrigger.as_ref().is_some_and(|history|
                history.prepared.iter().any(|slot| slot.status == PreparedEnvelopeStatus::Bound)),
            prepared_protections:self.pretrigger.as_ref().map_or(0, |history|
                history.prepared.iter().filter(|slot| slot.reservation.is_some()).count()),
            prepared_protection_unknown:self.pretrigger.as_ref().is_some_and(|history|
                history.prepared.iter().any(|slot| slot.status == PreparedEnvelopeStatus::OutcomeUnknown)),
            raw_ready: source_ready && self.raw_recovery_batch.is_none() && self.inflight_input.is_none() && self.committed_input.is_none()
                && (self.pending_input.is_some() || queued != 0),
            finalization_pending: self.pending_finalization.is_some(), sessions })
    }

    /// Switch to explicit raw recovery once the callback has exited. The held
    /// chunk stays owned by this worker until the caller durably persists it.
    pub fn raw_input_recovery(&mut self) -> Result<Option<RawInputRecovery<'_>>, String> {
        if self.raw_recovery_batch.is_some() { return Err("raw input is held in a frozen batch".into()); }
        if !self.source_stopped || self.source_quiescent != Some(true) {
            return Err("source callbacks must be quiescent before raw recovery".into());
        }
        if self.inflight_input.is_some() { return Err("an earlier input block has unknown engine commit state".into()); }
        if self.committed_input.is_some() { return Err("recover the earlier committed raw block first".into()); }
        if self.pending_input.is_none() { self.pending_input = self.input.try_recv(); self.pending_input_rejected = false; }
        let Some(chunk) = self.pending_input.as_ref() else { return Ok(None); };
        let block = chunk.as_audio_block();
        self.raw_diversion = true;
        self.first_unprojected_sample.get_or_insert(block.sample_start);
        Ok(Some(RawInputRecovery { sample_start: block.sample_start,
            frames: (block.data.len() / self.engine.input_channels) as u64,
            sample_rate: self.engine.sample_rate, stream_generation: self.engine.stream_generation,
            engine_commit_state:InputCommitState::NotCommitted,
            channels: self.engine.input_channels,
            callback_monotonic_seconds: block.callback_monotonic_seconds,
            capture_delay_seconds: block.capture_delay_seconds,
            capture_clock_verified: block.capture_clock_verified,
            wasapi_qpc: chunk.wasapi_qpc_diagnostic(), samples: block.data }))
    }

    /// Identifying snapshots needed alongside raw input when multiple sessions
    /// share the same stream. Missing generation/identity remains explicit.
    pub fn raw_input_recovery_metadata(&self) -> Result<Vec<(CaptureId, RecoveryMetadata)>, String> {
        if self.raw_recovery_batch.is_some() { return Err("raw input is held in a frozen batch".into()); }
        if !self.raw_diversion || self.source_quiescent != Some(true) || self.inflight_input.is_some() {
            return Err("raw recovery is not active".into());
        }
        let mut owners = Vec::new();
        owners.try_reserve_exact(self.engine.sessions.len()).map_err(|_| "cannot allocate raw recovery metadata")?;
        for (&id, session) in &self.engine.sessions {
            owners.push((id, self.engine.recovery_metadata(id, session)));
        }
        Ok(owners)
    }

    /// Metadata corresponding to `raw_input_peek`, without entering raw
    /// diversion or treating the currently unresolved block as persisted.
    pub fn raw_input_peek_metadata(&self) -> Result<Vec<(CaptureId, RecoveryMetadata)>, String> {
        if self.raw_recovery_batch.is_some() { return Err("raw input is held in a frozen batch".into()); }
        if !self.source_recovery_ready() || self.inflight_input.is_some()
            || self.committed_input.is_some() || self.pending_input.is_none() {
            return Err("no quiescent raw input block is held".into());
        }
        let mut owners = Vec::new();
        owners.try_reserve_exact(self.engine.sessions.len()).map_err(|_| "cannot allocate raw recovery metadata")?;
        for (&id, session) in &self.engine.sessions {
            owners.push((id, self.engine.recovery_metadata(id, session)));
        }
        Ok(owners)
    }

    /// Only acknowledge after the complete raw block and its stream/run
    /// metadata are durably stored elsewhere. No WAV completion is implied.
    pub(crate) fn acknowledge_raw_input_persisted(&mut self, sample_start: u64) -> Result<(), String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        if !self.raw_diversion || self.source_quiescent != Some(true)
            || self.inflight_input.is_some() || self.committed_input.is_some() {
            return Err("raw recovery is not active".into());
        }
        if self.candidate_envelope_unresolved() || self.engine.sessions.values().any(session_is_envelope) {
            return Err("candidate envelope requires version-aware raw recovery".into());
        }
        let chunk = self.pending_input.as_ref().ok_or("no raw input block is held")?;
        if chunk.as_audio_block().sample_start != sample_start { return Err("raw recovery cursor changed".into()); }
        self.pending_input.take();
        self.pending_input_rejected = false;
        Ok(())
    }

    pub fn settled(&mut self) -> bool {
        if self.raw_recovery_batch.is_some() { return false; }
        self.latch_abandoned_inflight();
        self.source_quiescent == Some(true)
            && self.pending_finalization.is_none()
            && self.pending_input.is_none()
            && !self.pending_input_rejected
            && self.inflight_input.is_none()
            && self.committed_input.is_none()
            && !self.pretrigger_recovery_pending()
            && self.engine.settled()
    }

    pub fn snapshot(&self, id: CaptureId) -> Result<CaptureSnapshot, String> {
        self.engine.snapshot(id)
    }

    pub(crate) fn stream_clock_origin(&self) -> Instant {
        self.input.stream_clock_origin()
    }

    pub fn envelope_snapshot(&self, id: CaptureId) -> Result<EnvelopeSnapshot, String> {
        self.engine.envelope_snapshot(id)
    }

    pub fn history_recovery(&mut self, id: CaptureId) -> Result<HistoryRecovery, String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        self.latch_abandoned_inflight();
        if self.inflight_input.is_some() { return Err("input commit outcome is unknown".into()); }
        self.engine.history_recovery(id)
    }

    /// Inspect only the one original, non-history reserved recording, without
    /// polling writers, processing events, or releasing any owner/PCM. The
    /// acceptance gate can be sealed even when an ASIO native close failed;
    /// that makes the accepted prefix stable, not the native driver released.
    /// External persistence and V2 receipt validation are still required.
    pub(crate) fn snapshot_reserved_live_recovery(
        &self, id: Option<CaptureId>, generation: u64,
    ) -> Result<ReservedLiveRecoverySnapshot, String> {
        self.snapshot_reserved_live_recovery_after_archive(id, generation, None)
    }

    // `archived_live_through` is private handoff state set only after the
    // exact live ledger was transferred to a sealed proof by its session.
    // It is used solely by the subsequent raw handoff; the ordinary public
    // snapshot continues to require the WAV durable prefix on its own.
    #[cfg(windows)]
    fn snapshot_reserved_live_recovery_after_archive(
        &self, id: Option<CaptureId>, generation: u64, archived_live_through: Option<u64>,
    ) -> Result<ReservedLiveRecoverySnapshot, String> {
        if generation == 0 || self.engine.stream_generation != Some(generation) {
            return Err("reserved recovery generation is missing or differs".into());
        }
        let raw_allows_live = self.frozen_raw_allows_live_snapshot();
        if self.raw_recovery_batch.is_some() && !raw_allows_live
            || self.pending_input_rejected && self.pending_input.is_none()
            || self.pretrigger.is_some() || self.engine.retain_reserved_history_evidence
            || self.engine.reserved_unknown.is_some() || self.raw_diversion && !raw_allows_live
            || self.inflight_unknown || self.inflight_input.is_some() || self.committed_input.is_some() {
            return Err("reserved live recovery has unknown or unsupported input ownership".into());
        }
        if !self.source_recovery_ready() || self.pending_finalization.is_some()
            || self.pending_input.is_some() || self.input.queued_blocks() != 0 || !self.engine.finishing {
            return Ok(ReservedLiveRecoverySnapshot::Waiting);
        }
        let Some(id) = id else {
            if !self.engine.sessions.is_empty() || self.engine.coordinator.owner_count() != 0 {
                return Err("an unsubmitted reserved recording has unexpected owners".into());
            }
            return Ok(ReservedLiveRecoverySnapshot::Empty);
        };
        if self.engine.sessions.len() != 1 || self.engine.coordinator.owner_count() != 1 {
            return Err("reserved live recovery requires exactly one owner".into());
        }
        let session = self.engine.sessions.get(&id).ok_or("reserved capture owner is missing")?;
        if session_is_envelope(session) || session.history_recovery.is_some() {
            return Err("history or candidate-envelope recovery is not a live-only recording".into());
        }
        if !session.terminal || session.writer_thread.is_some() || session.recovery_report_pending {
            return Ok(ReservedLiveRecoverySnapshot::Waiting);
        }
        if !session.pending_data.is_empty() || session.pending_samples != 0 {
            return Err("reserved writer has unresolved pending commands".into());
        }
        let handoff = session.reserved_handoff.as_ref().ok_or("reserved writer handoff is missing")?;
        match handoff.state.try_lock() {
            Ok(state) => match &*state {
                ReservedHandoffState::Taken => {},
                ReservedHandoffState::Conflicted(_) => return Err("reserved writer handoff is conflicted".into()),
                _ => return Ok(ReservedLiveRecoverySnapshot::Waiting),
            },
            Err(std::sync::TryLockError::WouldBlock) => return Ok(ReservedLiveRecoverySnapshot::Waiting),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err("reserved writer handoff is poisoned".into()),
        }
        let identity = session.recovery_identity.as_ref().ok_or("reserved recovery identity is missing")?;
        let manifest = &identity.manifest;
        if session.stream_generation != Some(generation) || manifest.version != MANIFEST_VERSION
            || manifest.phase != ManifestPhase::Prepared || manifest.candidate_coverage.is_some()
            || manifest.sample_rate != self.engine.sample_rate || manifest.expected_frames != session.expected_frames
            || manifest.run_id != identity.run_id || manifest.audio_data_id != identity.audio_data_id
            || manifest.wav_path != identity.planned_wav_path || session.channels.is_empty()
            || !manifest.source_channels.iter().copied().map(usize::from).eq(session.channels.iter().copied())
            || session.path.is_none() || session.manifest_path.is_none() {
            return Err("reserved recovery identity or WAV geometry differs".into());
        }
        let snapshot = self.engine.coordinator.snapshot(id).map_err(|error| error.to_string())?;
        if snapshot.target_frames != session.expected_frames || snapshot.retained_frames > session.expected_frames
            || session.durable_through > snapshot.retained_frames {
            return Err("reserved recovery frame counters are inconsistent".into());
        }
        if session.live_recovery.is_empty() {
            if session.live_recovery_samples != 0 || (session.durable_through != snapshot.retained_frames
                && archived_live_through != Some(snapshot.retained_frames)) {
                return Err("reserved live ledger is missing received frames".into());
            }
            return Ok(ReservedLiveRecoverySnapshot::Empty);
        }
        if snapshot.bounds.is_none() { return Err("reserved live window bounds are unavailable".into()); }
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(session.live_recovery.len()).map_err(|_| "cannot allocate recovery descriptors")?;
        let mut previous = None;
        let mut samples = 0_usize;
        for block in &session.live_recovery {
            let frames = block.end.checked_sub(block.start).filter(|frames| *frames != 0)
                .ok_or("reserved live recovery range is invalid")?;
            let count = usize::try_from(frames).ok().and_then(|frames| frames.checked_mul(session.channels.len()))
                .ok_or("reserved live recovery sample count overflow")?;
            if count != block.payload.samples.len() || previous.is_some_and(|end| end != block.start)
                || block.end > snapshot.retained_frames {
                return Err("reserved live recovery is discontinuous or has invalid geometry".into());
            }
            if previous.is_none() && block.start > session.durable_through {
                return Err("reserved live recovery does not overlap the durable prefix".into());
            }
            samples = samples.checked_add(count).ok_or("reserved live recovery sample count overflow")?;
            previous = Some(block.end);
            blocks.push(LiveRecoveryBlock { start: block.start, end: block.end, payload: Arc::clone(&block.payload) });
        }
        if previous != Some(snapshot.retained_frames) || samples != session.live_recovery_samples {
            return Err("reserved live recovery does not cover its accepted tail".into());
        }
        Ok(ReservedLiveRecoverySnapshot::Ready(LiveRecovery {
            capture_id: id, metadata: self.engine.recovery_metadata(id, session), blocks,
        }))
    }

    /// Caller already verified an opaque, sealed archive against the original
    /// reservation. Recheck the original stopped owner and native barrier,
    /// then clear the entire matching ledger in one non-polling operation.
    /// The supplied immutable snapshot keeps every sample allocation alive.
    pub(crate) fn consume_archived_reserved_live_recovery(
        &mut self, id: CaptureId, generation: u64, archived: &LiveRecovery,
    ) -> Result<(), String> {
        if !self.native_source_closed_for_handoff() {
            return Err("native input or its callbacks have not fully closed".into());
        }
        let current = match self.snapshot_reserved_live_recovery(Some(id), generation)? {
            ReservedLiveRecoverySnapshot::Ready(current) => current,
            ReservedLiveRecoverySnapshot::Waiting => return Err("reserved writer or input is still pending".into()),
            ReservedLiveRecoverySnapshot::Empty => return Err("reserved live recovery is no longer present".into()),
        };
        if !same_live_recovery(&current, archived)? {
            return Err("archived PCM does not match the complete current live ledger".into());
        }
        // All checks are complete. No poll/IPC/IO/partial acknowledgement may
        // intervene between this comparison and removal. Each allocation is
        // still held by the immutable `archived` proof (and `current`).
        let session = self.engine.sessions.get_mut(&id).ok_or("reserved capture owner is missing")?;
        session.live_recovery.clear();
        session.live_recovery_samples = 0;
        Ok(())
    }

    #[cfg(windows)]
    fn validate_archived_reserved_raw_recovery(
        &self,
        id: CaptureId,
        generation: &crate::stream_generation_registry::GenerationReservation,
        reservation_fingerprint: [u8; 32],
        archived: &RawRecoveryBatch,
        finalizer_path: &Path,
        finalizer_expected_frames: u64,
    ) -> Result<u64, String> {
        if !self.source_recovery_ready() {
            return Err("input has not reached its stopped recovery barrier".into());
        }
        let batch = self.raw_recovery_batch.as_ref().ok_or("frozen raw input is no longer present")?;
        if !Arc::ptr_eq(batch, &archived.0) {
            return Err("archived raw PCM does not own the exact frozen input batch".into());
        }
        if !batch.complete || !batch.writer_finalization_allowed
            || batch.generation != *generation || generation.generation.get() == 0
            || self.engine.stream_generation != Some(generation.generation.get())
            || batch.reservation_fingerprint != reservation_fingerprint
            || self.pretrigger.is_some() || self.engine.retain_reserved_history_evidence
            || self.engine.retain_candidate_evidence || self.engine.reserved_unknown.is_some()
            || self.pending_finalization.is_some() || self.pending_input.is_some() || self.pending_input_rejected
            || self.inflight_input.is_some() || self.inflight_unknown || self.committed_input.is_some()
            || self.input.queued_blocks() != 0 || !self.engine.finishing {
            return Err("raw input or its original owner is not safely settled".into());
        }
        if batch.owners.len() != 1 || batch.owners[0].0 != id
            || self.engine.sessions.len() != 1 || self.engine.coordinator.owner_count() != 1
            || batch.blocks.is_empty() || batch.blocks.len() != batch.expected_blocks
            || !batch.software_contiguous_to_accepted
            || batch.accepted_through != self.input.accepted_through()
            || batch.sample_rate != self.engine.sample_rate || batch.channels != self.engine.input_channels
            || batch.channels == 0 {
            return Err("raw batch source, owner, or accepted boundary differs".into());
        }
        let rejected_start = batch.rejected_start.ok_or("raw batch has no proven rejected boundary")?;
        if batch.source.pending_start != Some(rejected_start)
            || batch.source.first_unprojected_sample != Some(rejected_start)
            || self.engine.coordinator.next_sample() != rejected_start {
            return Err("raw rejection and engine cursor do not agree".into());
        }
        let mut cursor = rejected_start;
        for held in &batch.blocks {
            let block = held.chunk.as_audio_block();
            if held.state != InputCommitState::NotCommitted || block.sample_start != cursor
                || block.data.is_empty() || block.data.len() % batch.channels != 0 {
                return Err("raw batch has unknown, committed, or discontinuous input".into());
            }
            let frames = u64::try_from(block.data.len() / batch.channels)
                .map_err(|_| "raw frame count overflow")?;
            cursor = cursor.checked_add(frames).ok_or("raw frame boundary overflow")?;
        }
        if cursor != batch.accepted_through {
            return Err("raw batch does not reach the actual accepted input boundary".into());
        }
        let session = self.engine.sessions.get(&id).ok_or("reserved capture owner is missing")?;
        let identity = session.recovery_identity.as_ref().ok_or("reserved recovery identity is missing")?;
        if session.path.as_deref() != Some(finalizer_path) || session.expected_frames != finalizer_expected_frames
            || serde_json::to_vec(&identity.manifest).map_err(|error| error.to_string())?
                != serde_json::to_vec(&batch.original_manifest).map_err(|error| error.to_string())? {
            return Err("raw batch does not match the held reserved writer".into());
        }
        let snapshot = self.engine.coordinator.snapshot(id).map_err(|error| error.to_string())?;
        let spec = self.engine.coordinator.request_spec(id).map_err(|error| error.to_string())?;
        let frozen_owner = &batch.owners[0].1;
        if frozen_owner.stream_generation != Some(generation.generation.get())
            || frozen_owner.channels != session.channels
            || frozen_owner.warmup_frames != Some(spec.warmup_frames)
            || frozen_owner.target_frames != Some(spec.target_frames)
            || frozen_owner.requested_monotonic_seconds.map(f64::to_bits)
                != Some(spec.requested_monotonic_seconds.to_bits()) {
            return Err("raw batch and original recording window differ".into());
        }
        let projected = match snapshot.bounds {
            Some(bounds) => {
                if bounds.attach_sample.checked_add(bounds.warmup_frames) != Some(bounds.retained_start)
                    || bounds.retained_start.checked_add(bounds.target_frames) != Some(bounds.retained_end)
                    || bounds.target_frames != snapshot.target_frames || bounds.target_frames != session.expected_frames
                    || bounds.warmup_frames != spec.warmup_frames || bounds.target_frames != spec.target_frames
                    || bounds.requested_monotonic_seconds.to_bits() != spec.requested_monotonic_seconds.to_bits()
                    || !same_recovery_bounds(frozen_owner.bounds, Some(bounds)) {
                    return Err("raw batch and original recording bounds differ".into());
                }
                let projected = rejected_start.saturating_sub(bounds.retained_start).min(bounds.target_frames);
                if projected == 0 {
                    let fresh = self.engine.coordinator.is_fresh_source_request(id).map_err(|error| error.to_string())?;
                    let warmup = frames_for_duration(self.engine.sample_rate, crate::audio::SESSION_WARMUP_SECONDS)
                        .map_err(|error| error.to_string())?;
                    if !fresh || bounds.timing_quality != crate::audio::TimingQuality::FreshSourceStart
                        || bounds.attach_sample != 0 || bounds.warmup_frames != warmup
                        || rejected_start > warmup || frozen_owner.sample_rate != self.engine.sample_rate
                        || frozen_owner.durable_frames != 0 {
                        return Err("zero-frame raw boundary is not in the original fresh-source warmup".into());
                    }
                }
                projected
            }
            None => {
                // No Timing command is invented for a first rejected block.
                // Only the original fresh-source registration and cursor 0
                // prove that no projected recording sample preceded it.
                let fresh = self.engine.coordinator.is_fresh_source_request(id).map_err(|error| error.to_string())?;
                let warmup = frames_for_duration(self.engine.sample_rate, crate::audio::SESSION_WARMUP_SECONDS)
                    .map_err(|error| error.to_string())?;
                if !fresh || rejected_start != 0 || frozen_owner.bounds.is_some()
                    || spec.warmup_frames != warmup || spec.target_frames == 0
                    || spec.target_frames != snapshot.target_frames || spec.target_frames != session.expected_frames
                    || frozen_owner.sample_rate != self.engine.sample_rate || frozen_owner.durable_frames != 0 {
                    return Err("original fresh-source bounds are unavailable after the first frame".into());
                }
                0
            }
        };
        if snapshot.retained_frames != projected {
            return Err("original projected recording prefix is unavailable or inconsistent".into());
        }
        Ok(projected)
    }

    /// Before clearing an independent live ledger, ensure a frozen raw tail
    /// is a known, continuous successor to that same owner's projected data.
    /// This is read-only and does not itself establish a native close barrier.
    #[cfg(windows)]
    pub(crate) fn validate_held_raw_before_live(
        &self,
        id: CaptureId,
        generation: &crate::stream_generation_registry::GenerationReservation,
        reservation_fingerprint: [u8; 32],
        finalizer_path: &Path,
        finalizer_expected_frames: u64,
    ) -> Result<Option<u64>, String> {
        let Some(held) = self.raw_recovery_batch.as_ref() else { return Ok(None) };
        let archived = RawRecoveryBatch(Arc::clone(held));
        self.validate_archived_reserved_raw_recovery(
            id, generation, reservation_fingerprint, &archived, finalizer_path, finalizer_expected_frames,
        ).map(Some)
    }

    /// Transfer only the exact immutable raw batch to an already sealed proof.
    /// The proof retains its Arc and original CPAL pool slots; no PCM is
    /// replayed and no WAV, registry, finalizer, or outer lease is released.
    /// The return value is the original owner's proven projected prefix, not
    /// an assertion about native or physical continuity.
    #[cfg(windows)]
    pub(crate) fn consume_archived_reserved_raw_recovery(
        &mut self,
        id: CaptureId,
        generation: &crate::stream_generation_registry::GenerationReservation,
        reservation_fingerprint: [u8; 32],
        archived: &RawRecoveryBatch,
        finalizer_path: &Path,
        finalizer_expected_frames: u64,
        archived_live_through: Option<u64>,
    ) -> Result<u64, String> {
        if !self.native_source_closed_for_handoff() {
            return Err("native input or its callbacks have not fully closed".into());
        }
        let projected = self.validate_archived_reserved_raw_recovery(
            id, generation, reservation_fingerprint, archived, finalizer_path, finalizer_expected_frames,
        )?;
        match self.snapshot_reserved_live_recovery_after_archive(
            Some(id), generation.generation.get(), archived_live_through,
        )? {
            ReservedLiveRecoverySnapshot::Empty => {},
            ReservedLiveRecoverySnapshot::Waiting => return Err("reserved writer is still pending".into()),
            ReservedLiveRecoverySnapshot::Ready(_) => return Err("projected live PCM still requires its own sealed handoff".into()),
        }
        // All comparisons are complete; there is no poll or partial ack
        // before removal. The opaque proof still holds the exact same Arc.
        self.raw_recovery_batch = None;
        Ok(projected)
    }

    pub(crate) fn acknowledge_history_recovery_persisted(&mut self, id: CaptureId) -> Result<(), String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        self.latch_abandoned_inflight();
        if self.inflight_input.is_some() { return Err("input commit outcome is unknown".into()); }
        if self.candidate_envelope_unresolved() { return Err("candidate envelope recovery remains unresolved".into()); }
        self.engine.acknowledge_history_recovery_persisted(id)
    }

    pub fn live_recovery(&mut self, id: CaptureId) -> Result<LiveRecovery, String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        self.latch_abandoned_inflight();
        if self.inflight_input.is_some() { return Err("input commit outcome is unknown".into()); }
        self.engine.live_recovery(id)
    }

    pub(crate) fn acknowledge_live_recovery_persisted(&mut self, id: CaptureId, through: u64) -> Result<(), String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        self.latch_abandoned_inflight();
        if self.inflight_input.is_some() { return Err("input commit outcome is unknown".into()); }
        if self.candidate_envelope_unresolved() { return Err("candidate envelope recovery remains unresolved".into()); }
        self.engine.acknowledge_live_recovery_persisted(id, through)
    }

    pub fn retire(&mut self, id: CaptureId) -> Result<CaptureSnapshot, String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        self.latch_abandoned_inflight();
        if self.pending_input.is_some() || self.pending_input_rejected || self.inflight_input.is_some() || self.committed_input.is_some() || self.pending_finalization.is_some()
            || self.pretrigger_ownership_unresolved() {
            return Err("source input still needs projection or explicit raw recovery".into());
        }
        if !self.source_stopped && !self.engine.snapshot(id)?.complete {
            return Err("an incomplete session cannot retire while source input may still arrive".into());
        }
        self.engine.retire(id)
    }

    pub fn retire_envelope(&mut self, id: CaptureId) -> Result<EnvelopeSnapshot, String> {
        if self.raw_recovery_batch.is_some() { return Err("frozen raw input still requires recovery".into()); }
        self.latch_abandoned_inflight();
        if self.pending_input.is_some() || self.pending_input_rejected || self.inflight_input.is_some() || self.committed_input.is_some() || self.pending_finalization.is_some()
            || self.pretrigger_ownership_unresolved() {
            return Err("source input still needs projection or explicit raw recovery".into());
        }
        if !self.source_stopped && !self.engine.envelope_snapshot(id)?.received_envelope {
            return Err("an incomplete envelope cannot retire while source input may still arrive".into());
        }
        self.engine.retire_envelope(id)
    }

    /// Stop the source, then wait for all WAV writers. A false result must not
    /// be acknowledged as a successful system shutdown; callers can retry.
    pub fn shutdown(&mut self, timeout: Duration) -> ShutdownReport {
        self.shutdown_source(timeout, SourceFinish::Partial)
    }

    #[cfg(windows)]
    pub(crate) fn shutdown_operator_partial(&mut self, timeout: Duration) -> ShutdownReport {
        self.shutdown_source(timeout, SourceFinish::OperatorPartial)
    }

    fn shutdown_source(&mut self, timeout: Duration, finish: SourceFinish) -> ShutdownReport {
        if self.raw_recovery_batch.is_some() {
            return ShutdownReport { source_quiescent:self.source_quiescent,
                writers_settled:false, events:self.take_control_events() };
        }
        let start = Instant::now();
        let deadline = start.checked_add(timeout);
        self.latch_abandoned_inflight();
        if !self.source_stopped {
            self.stop_inner(finish, self.stop_timeout.min(timeout), deadline);
        } else if finish == SourceFinish::Partial && self.pending_finalization == Some(SourceFinish::OperatorPartial) {
            self.pending_finalization = Some(SourceFinish::Partial);
        }
        if self.source_quiescent != Some(true) {
            let retry = self.input.stop(timeout.saturating_sub(start.elapsed()));
            self.observe_input_stop(retry);
        }
        if self.source_quiescent != Some(true) {
            return ShutdownReport {
                source_quiescent: self.source_quiescent,
                writers_settled: false,
                events: self.take_control_events(),
            };
        }
        self.finalize_stopped_source(deadline);
        if self.pending_finalization.is_some() || self.pending_input.is_some() || self.pending_input_rejected || self.inflight_input.is_some() || self.committed_input.is_some()
            || self.pretrigger_recovery_pending() {
            return ShutdownReport { source_quiescent: self.source_quiescent,
                writers_settled: false, events: self.take_control_events() };
        }
        let mut report = self
            .engine
            .shutdown(timeout.saturating_sub(start.elapsed()));
        report.source_quiescent = self.source_quiescent;
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_manifest::{LegacyMetadata, ManifestStore};
    use crate::pretrigger_ring::{PretriggerRing, RingError};
    use serde_json::json;
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    fn block<'a>(start: u64, data: &'a [f32], callback: f64, delay: f64) -> AudioBlock<'a> {
        AudioBlock {
            sample_start: start,
            data,
            callback_monotonic_seconds: callback,
            capture_delay_seconds: Some(delay),
            capture_clock_verified: true,
            input_overflow: false,
        }
    }

    fn history_bounds(attach: u64, target: u64) -> CaptureBounds {
        CaptureBounds { requested_monotonic_seconds: 10.0, attach_sample: attach,
            attach_monotonic_seconds: 10.0, timing_quality: crate::audio::TimingQuality::UnverifiedCaptureClock,
            warmup_frames: 1, target_frames: target, retained_start: attach + 1,
            retained_end: attach + 1 + target }
    }

    fn history_setup(channels: usize) -> (CaptureEngine, PretriggerRing, Vec<f32>) {
        let mut engine = CaptureEngine::new(20, channels, 8).unwrap();
        engine.set_stream_generation(7).unwrap();
        let mut ring = PretriggerRing::new(7, 20, channels as u16, 32, 8, 8, 1_000_000).unwrap();
        let mut input = Vec::new();
        for frame in 0..10 { for channel in 0..channels { input.push(frame as f32 + 100.0 * channel as f32); } }
        ring.push(7, 0, &input, None).unwrap();
        engine.accept(block(0, &input, 10.5, 0.5)).unwrap();
        (engine, ring, input)
    }

    #[cfg(windows)]
    fn synthetic_pretrigger_worker(capacity_frames: usize) -> CpalCaptureWorker {
        synthetic_pretrigger_worker_with_policy(capacity_frames, crate::audio::CaptureFilterPolicy::disabled())
    }

    #[cfg(windows)]
    fn synthetic_pretrigger_worker_with_policy(capacity_frames: usize, policy: crate::audio::CaptureFilterPolicy) -> CpalCaptureWorker {
        use crate::cpal_input::{HostKind, InputConfig, InputStream};
        let config = InputConfig { host:HostKind::Wasapi, device_id:"synthetic".into(), sample_rate:1_000,
            channels:1, channel_scales_v: vec![1.0; 1], max_callback_frames:8, queue_capacity:8, dyblue:None };
        let mut worker = CpalCaptureWorker::open_with_policy(&config, 8, policy, InputStream::synthetic).unwrap();
        worker.set_stream_generation(7).unwrap();
        worker.keep_stream_open = true; // Synthetic input has no native WASAPI prefix proof.
        worker.enable_pretrigger(PretriggerOptions { capacity_frames,
            max_packets:8, max_pins:2, memory_limit_bytes:1_000_000, max_remembered_requests:8 }).unwrap();
        worker.started = true;
        worker.stop_timeout = Duration::from_millis(10);
        worker
    }

    #[cfg(windows)]
    fn feed_pretrigger(worker: &mut CpalCaptureWorker, start: u64, end: u64, delay: Option<f64>) {
        for packet_start in (start..end).step_by(8) {
            let packet_end = (packet_start + 8).min(end);
            let samples: Vec<f32> = (packet_start..packet_end).map(|frame| frame as f32).collect();
            let capture = 1_000_000_000_u128 + u128::from(packet_start) * 1_000_000;
            worker.input.synthetic_push_with_qpc(&samples, delay, capture, capture + 10_000_000);
            let _ = worker.pump();
        }
    }

    #[cfg(windows)]
    fn synthetic_pretrigger_request(directory: &Path, id: &str, trigger_ns: i64, target: u64) -> PretriggerRequest {
        PretriggerRequest {
            trigger:crate::pretrigger_ring::GenerationTrigger { generation:7,
                qpc:crate::qpc_alignment::TriggerQpc::new(trigger_ns / 100, 10_000_000).unwrap() },
            observed_at:Instant::now(), assumed_errors:None, max_adjacent_error_ns:1_000,
            duration_seconds:target as f64 / 1_000.0, channels:vec![0], directory:directory.into(),
            manifest:CaptureManifest::new(format!("run-{id}"), id.into(), directory.join(format!("{id}.wav")),
                1_000, vec![0], target, LegacyMetadata { product_model:"test".into(), record_date:"2026-11-16".into(),
                    barcode:None, analyse_config:None }, json!({}), json!({}), json!({})).unwrap(),
        }
    }

    #[cfg(windows)]
    fn prepare_synthetic_envelope(worker: &mut CpalCaptureWorker, request: &PretriggerRequest) -> (PreparedEnvelope, PretriggerObservation) {
        worker.started = false;
        let prepared = worker.prepare_envelope(StaticEnvelopeRequest { duration_seconds:request.duration_seconds,
            channels:request.channels.clone(), directory:request.directory.clone(), manifest:request.manifest.clone() }).unwrap();
        worker.started = true;
        let observation = PretriggerObservation { trigger:request.trigger, observed_at:request.observed_at,
            assumed_errors:request.assumed_errors, max_adjacent_error_ns:request.max_adjacent_error_ns };
        (prepared, observation)
    }

    #[cfg(windows)]
    #[test]
    fn prepared_envelope_retries_only_its_original_event_and_freezes_static_snapshot() {
        use sha2::Digest;
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let mut request = synthetic_pretrigger_request(&directory, "prepared-retry", 1_008_500_000, 4);
        request.manifest.config_snapshot = json!({"gain": -0.0});
        let expected_digest: [u8; 32] = sha2::Sha256::digest(serde_json::to_vec(&request.manifest).unwrap()).into();
        let before_prepare = SNAPSHOT_SERIALIZATIONS.with(|count| count.get());
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        assert!(SNAPSHOT_SERIALIZATIONS.with(|count| count.get()) > before_prepare);
        assert_eq!(prepared.manifest_digest(), expected_digest);
        assert_eq!(worker.prepared_envelope_status("run-prepared-retry"), Some(PreparedEnvelopeStatus::Ready));
        assert_eq!(worker.engine.journal_identities.len(), 1);
        assert!(worker.engine.journal_identities[0].pending);
        assert!(worker.engine.sessions.is_empty());
        request.manifest.config_snapshot = json!({"gain": 0.0});
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("unexpected prepared outcome: {other:?}"),
        };
        assert_eq!(bound.observation(), observation);
        assert_eq!(worker.prepared_envelope_status("run-prepared-retry"), Some(PreparedEnvelopeStatus::Bound));
        let history = worker.pretrigger.as_ref().unwrap();
        let reservation = history.prepared[0].reservation.unwrap();
        assert!(matches!(history.ring.retention_reservation_state(reservation), Ok(RetentionReservationState::Guarded(_))));
        assert_eq!(history.ring.reservation_snapshot(reservation).unwrap().protected, 0..8);
        feed_pretrigger(&mut worker, 8, 16, Some(0.0));
        let before_submit = SNAPSHOT_SERIALIZATIONS.with(|count| count.get());
        let accepted = worker.retry_prepared_envelope(bound).unwrap();
        assert_eq!(SNAPSHOT_SERIALIZATIONS.with(|count| count.get()), before_submit,
            "the capture owner must not reserialize the frozen static snapshot during submission");
        assert_eq!(worker.prepared_envelope_status("run-prepared-retry"), Some(PreparedEnvelopeStatus::Accepted(accepted.id)));
        assert!(worker.pretrigger.as_ref().unwrap().prepared[0].reservation.is_none());
        let coverage = worker.envelope_snapshot(accepted.id).unwrap().coverage;
        feed_pretrigger(&mut worker, 16, coverage.saved_end, Some(0.0));
        worker.stop_inner(SourceFinish::Complete, Duration::from_secs(1), None);
        let report = worker.shutdown(Duration::from_secs(5));
        assert!(report.writers_settled);
        let saved = report.events.iter().find_map(|event| match event {
            CaptureEvent::EnvelopeDurable { id, report, .. } if *id == accepted.id => Some(report), _ => None,
        }).unwrap();
        assert!(saved.envelope_durable && !saved.audio_complete);
        assert_eq!(samples_in_wav(&saved.wav.path), (coverage.saved_start..coverage.saved_end).map(|frame| frame as f32).collect::<Vec<_>>());
        let journal = ManifestStore::open(&directory.join("prepared-retry.capture.json")).unwrap();
        assert_eq!(journal.snapshot().config_snapshot["gain"].as_f64().unwrap().to_bits(), (-0.0_f64).to_bits());
    }

    #[cfg(windows)]
    #[test]
    fn frozen_candidate_packets_recompute_after_ring_eviction_and_keep_float_bits() {
        use crate::pretrigger_alignment::retained_candidates_from_packets;
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "evidence-wrap", 1_008_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 16, Some(0.0));
        let nan_bits = 0x7ff8_0000_0000_0042_u64;
        let packet = &mut worker.pretrigger.as_mut().unwrap().packet_times[0];
        packet.callback_monotonic_seconds = f64::from_bits(nan_bits);
        packet.capture_delay_seconds = Some(-0.0);
        packet.capture_start_seconds = None;
        let accepted = worker.submit_prepared_envelope(prepared, observation).unwrap();
        let (packets, retained, plan) = {
            let evidence = worker.prepared_timing_evidence("run-evidence-wrap").unwrap().unwrap();
            assert_eq!(evidence.model_version, crate::pretrigger_alignment::RETAINED_CANDIDATE_MODEL_VERSION);
            assert_eq!(evidence.outcome, CandidateEvidenceOutcome::Resolved);
            assert_eq!(evidence.observation, observation);
            assert_eq!(evidence.scan_cursor, 16);
            assert_eq!((evidence.target_frames, evidence.warmup_frames), (4, 50));
            assert_eq!(evidence.requested_monotonic_seconds_bits,
                evidence.bounds.map(|bounds| bounds.requested_monotonic_seconds.to_bits()));
            assert!(evidence.requested_monotonic_seconds_bits.is_some());
            let clock = evidence.packets[0].original_clock.unwrap();
            assert_eq!(clock.callback_monotonic_seconds_bits, nan_bits);
            assert_eq!(clock.capture_delay_seconds_bits, Some((-0.0_f64).to_bits()));
            assert_eq!(clock.capture_start_seconds_bits, None);
            assert!(clock.wasapi_qpc.is_some());
            assert_eq!(evidence.plan.unwrap().candidates().unique_under_model(), Some(9));
            (evidence.packets.to_vec(), evidence.retained.clone(), evidence.plan.unwrap().clone())
        };
        let mut conflicting = worker.prepared_timing_evidence("run-evidence-wrap").unwrap().unwrap();
        conflicting.scan_cursor = 15;
        assert_eq!(conflicting.recompute(), Err(CandidateEvidenceRecomputeError::CursorMismatch));
        feed_pretrigger(&mut worker, 16, 160, Some(0.0));
        assert!(worker.pretrigger.as_ref().unwrap().ring.retained_range().unwrap().start > 0);
        let evidence = worker.prepared_timing_evidence("run-evidence-wrap").unwrap().unwrap();
        assert_eq!(evidence.scan_cursor, 16);
        assert_eq!(evidence.packets, packets.as_slice());
        assert_eq!(evidence.retained, retained);
        let recomputed = retained_candidates_from_packets(observation.trigger.generation, evidence.sample_rate,
            evidence.retained.clone(), evidence.ring_fault, observation.trigger, observation.assumed_errors,
            observation.max_adjacent_error_ns, evidence.packets.iter().map(|item| item.packet)).unwrap();
        assert_eq!((recomputed.earliest, recomputed.latest), (9, 9));
        assert_eq!(recomputed, plan.candidates());
        assert_eq!(evidence.recompute(), Ok(recomputed));
        assert!(worker.envelope_snapshot(accepted.id).unwrap().received_envelope);
        worker.stop_inner(SourceFinish::Complete, Duration::from_secs(1), None);
        assert!(worker.shutdown(Duration::from_secs(5)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn candidate_failure_evidence_preserves_invalid_qpc_and_never_forges_timestamp() {
        use crate::cpal_input::WasapiQpcValidity;
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(32);
        let request = synthetic_pretrigger_request(&directory, "evidence-invalid", 1_004_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        worker.input.synthetic_push_with_qpc(&[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0], Some(0.0), 0, 1_010_000_000);
        let _ = worker.pump();
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::UnusableTimestamp, bound }) => bound,
            other => panic!("expected missing model timestamp: {other:?}"),
        };
        let evidence = worker.prepared_timing_evidence("run-evidence-invalid").unwrap().unwrap();
        assert_eq!(evidence.outcome, CandidateEvidenceOutcome::UnusableTimestamp);
        assert_eq!((evidence.target_frames, evidence.warmup_frames), (4, 50));
        assert!(evidence.requested_monotonic_seconds_bits.is_some());
        assert!(evidence.bounds.is_none());
        assert_eq!(evidence.candidate_error, Some(&crate::pretrigger_alignment::CandidateError::MissingTimestamp { packet_start:0 }));
        assert_eq!(evidence.packets[0].packet.wasapi_qpc, None);
        let raw = evidence.packets[0].original_clock.unwrap().wasapi_qpc.unwrap();
        assert_eq!((raw.capture_nanos, raw.callback_nanos, raw.validity), (0, 1_010_000_000, WasapiQpcValidity::CaptureZero));
        worker.cancel_bound_envelope(bound).unwrap();
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn empty_ring_scan_cursor_stays_frozen_after_later_input() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(32);
        let request = synthetic_pretrigger_request(&directory, "evidence-empty-cursor", 1_008_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("empty ring must remain pending: {other:?}"),
        };
        let evidence = worker.prepared_timing_evidence("run-evidence-empty-cursor").unwrap().unwrap();
        assert_eq!(evidence.outcome, CandidateEvidenceOutcome::NeedMoreAudio);
        assert_eq!(evidence.scan_cursor, 0);
        assert_eq!(evidence.retained, None);
        assert!(evidence.packets.is_empty());
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        assert_eq!(worker.engine.coordinator.next_sample(), 8);
        let evidence = worker.prepared_timing_evidence("run-evidence-empty-cursor").unwrap().unwrap();
        assert_eq!(evidence.scan_cursor, 0);
        assert_eq!(evidence.retained, None);
        assert!(evidence.packets.is_empty());
        worker.cancel_bound_envelope(bound).unwrap();
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn candidate_evidence_keeps_missing_request_mapping_as_none() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(32);
        let mut request = synthetic_pretrigger_request(&directory, "evidence-future-instant", 1_004_500_000, 4);
        request.observed_at = Instant::now() + Duration::from_secs(3_600);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::InvalidRequest(_), bound }) => bound,
            other => panic!("future Instant must not map: {other:?}"),
        };
        let evidence = worker.prepared_timing_evidence("run-evidence-future-instant").unwrap().unwrap();
        assert_eq!(evidence.outcome, CandidateEvidenceOutcome::Rejected);
        assert_eq!((evidence.target_frames, evidence.warmup_frames), (4, 50));
        assert_eq!(evidence.requested_monotonic_seconds_bits, None);
        assert!(evidence.plan.is_none() && evidence.bounds.is_none());
        assert!(evidence.candidate_error.is_none());
        worker.cancel_bound_envelope(bound).unwrap();
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn prepared_packet_budget_and_allocation_fail_before_identity_reservation() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        worker.started = false;
        let request = synthetic_pretrigger_request(&directory, "evidence-budget", 1_008_500_000, 4);
        let make_static = || StaticEnvelopeRequest { duration_seconds:request.duration_seconds,
            channels:request.channels.clone(), directory:request.directory.clone(), manifest:request.manifest.clone() };
        let history = worker.pretrigger.as_ref().unwrap();
        let base = history.accounted_bytes;
        let max_packets = history.max_packets;
        let minimum = max_packets.checked_mul(std::mem::size_of::<CandidatePacketEvidence>()).unwrap();
        worker.pretrigger.as_mut().unwrap().memory_limit_bytes = base + minimum - 1;
        assert!(matches!(worker.prepare_envelope(make_static()), Err(PretriggerError::CapacityReached)));
        assert!(worker.engine.journal_identities.is_empty());
        assert_eq!(worker.pretrigger.as_ref().unwrap().accounted_bytes, base);
        worker.pretrigger.as_mut().unwrap().memory_limit_bytes = usize::MAX;
        assert!(matches!(worker.prepare_envelope_with_packet_reserve(make_static(), |_, _| Err(())), Err(PretriggerError::CapacityReached)));
        assert!(worker.engine.journal_identities.is_empty());
        let _prepared = worker.prepare_envelope(make_static()).unwrap();
        let history = worker.pretrigger.as_ref().unwrap();
        assert_eq!(history.accounted_bytes, base + history.prepared[0].timing_packets.capacity()
            * std::mem::size_of::<CandidatePacketEvidence>());
        assert!(history.prepared[0].timing_packets.capacity() >= max_packets);
    }

    #[cfg(windows)]
    #[test]
    fn evidence_capacity_failure_keeps_the_bound_event_and_guard() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(32);
        let request = synthetic_pretrigger_request(&directory, "evidence-capacity", 1_008_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        // Inject an invariant violation without allowing the trigger to allocate.
        let reserved = std::mem::take(&mut worker.pretrigger.as_mut().unwrap().prepared[0].timing_packets);
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::CapacityReached, bound }) => bound,
            other => panic!("capacity failure must keep the event: {other:?}"),
        };
        assert_eq!(bound.observation(), observation);
        let history = worker.pretrigger.as_ref().unwrap();
        let id = history.prepared[0].reservation.unwrap();
        assert!(matches!(history.ring.retention_reservation_state(id), Ok(RetentionReservationState::Guarded(_))));
        assert_eq!(history.ring.reservation_snapshot(id).unwrap().protected, 0..8);
        assert!(worker.prepared_timing_evidence("run-evidence-capacity").unwrap().is_none());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        drop(reserved);
    }

    #[cfg(windows)]
    #[test]
    fn prepared_token_cannot_be_used_by_another_worker_or_bound_to_another_generation() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut first = synthetic_pretrigger_worker(128);
        let mut second = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "prepared-owner", 1_008_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut first, &request);
        feed_pretrigger(&mut first, 0, 16, Some(0.0));
        feed_pretrigger(&mut second, 0, 16, Some(0.0));
        let bound = match second.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::InvalidRequest(_), bound }) => bound,
            other => panic!("wrong worker must not admit: {other:?}"),
        };
        assert_eq!(bound.observation(), observation);
        assert!(second.engine.sessions.is_empty() && second.engine.journal_identities.is_empty());
        let accepted = first.retry_prepared_envelope(bound).unwrap();
        assert!(first.engine.sessions.contains_key(&accepted.id));
        assert!(first.snapshot(accepted.id).is_err());
        first.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        let _ = first.shutdown(Duration::from_secs(2));
        second.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        let _ = second.shutdown(Duration::from_secs(2));

        let mut wrong_generation = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "prepared-generation", 1_008_500_000, 4);
        let (prepared, mut event) = prepare_synthetic_envelope(&mut wrong_generation, &request);
        feed_pretrigger(&mut wrong_generation, 0, 16, Some(0.0));
        event.trigger.generation = 8;
        let bound = match wrong_generation.submit_prepared_envelope(prepared, event) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::GenerationMismatch, bound }) => bound,
            other => panic!("wrong generation must not admit: {other:?}"),
        };
        assert_eq!(bound.observation(), event);
        assert!(wrong_generation.engine.sessions.is_empty());
        wrong_generation.stop_inner(SourceFinish::Partial, Duration::from_millis(10), None);
        assert!(!wrong_generation.shutdown(Duration::from_secs(1)).writers_settled);
        wrong_generation.cancel_bound_envelope(bound).unwrap();
        assert_eq!(wrong_generation.prepared_envelope_status("run-prepared-generation"), Some(PreparedEnvelopeStatus::Cancelled));
        assert!(wrong_generation.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn prepared_slots_and_identities_are_bounded_and_conflict_with_ordinary_starts() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        worker.started = false;
        let mut prepared = Vec::new();
        let mut first = None;
        for index in 0..8 {
            let request = synthetic_pretrigger_request(&directory, &format!("prepared-cap-{index}"), 1_008_500_000, 4);
            if index == 0 { first = Some(request.clone()); }
            prepared.push(worker.prepare_envelope(StaticEnvelopeRequest { duration_seconds:request.duration_seconds,
                channels:request.channels, directory:request.directory, manifest:request.manifest }).unwrap());
        }
        let overflow = synthetic_pretrigger_request(&directory, "prepared-cap-overflow", 1_008_500_000, 4);
        assert!(matches!(worker.prepare_envelope(StaticEnvelopeRequest { duration_seconds:overflow.duration_seconds,
            channels:overflow.channels, directory:overflow.directory, manifest:overflow.manifest }), Err(PretriggerError::CapacityReached)));
        assert_eq!(worker.engine.journal_identities.len(), 8);
        assert!(worker.engine.sessions.is_empty());
        worker.started = true;
        let first = first.unwrap();
        let error = worker.request_journaled_at(first.duration_seconds, first.channels.clone(), directory.clone(),
            first.observed_at, first.manifest.clone()).unwrap_err();
        assert!(error.contains("already reserved"));
        assert!(worker.engine.sessions.is_empty() && worker.engine.failure().is_none());
        let later = synthetic_pretrigger_request(&directory, "prepared-after-start", 1_008_500_000, 4);
        assert!(matches!(worker.prepare_envelope(StaticEnvelopeRequest { duration_seconds:later.duration_seconds,
            channels:later.channels, directory:later.directory, manifest:later.manifest }), Err(PretriggerError::SourceUnavailable)));
        drop(prepared);
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn bound_unsubmitted_event_blocks_shutdown_until_explicit_cancel() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "prepared-pending", 1_008_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("expected unsubmitted event: {other:?}"),
        };
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        assert!(!worker.shutdown(Duration::from_millis(10)).writers_settled);
        let recovery = worker.prepared_envelope_recovery("run-prepared-pending").unwrap().unwrap();
        assert_eq!(recovery.status, PreparedEnvelopeStatus::Bound);
        assert_eq!(recovery.observation, Some(observation));
        assert!(worker.recovery_inventory().unwrap().prepared_event_pending);
        worker.cancel_bound_envelope(bound).unwrap();
        assert_eq!(worker.prepared_envelope_status("run-prepared-pending"), Some(PreparedEnvelopeStatus::Cancelled));
        assert!(!worker.recovery_inventory().unwrap().prepared_event_pending);
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
        // The cancelled ID remains a tombstone; no later run may silently reuse it.
        assert!(matches!(worker.engine.reserve_journal_identity(&request.manifest), Err(JournalReservationError::Conflict)));
    }

    #[cfg(windows)]
    #[test]
    fn guard_retries_reuse_same_slot_and_cancel_does_not_release_another_event() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let first = synthetic_pretrigger_request(&directory, "guard-first", 1_040_500_000, 4);
        let mut second = synthetic_pretrigger_request(&directory, "guard-second", 1_040_500_000, 4);
        second.observed_at = first.observed_at;
        let (prepared1, observation1) = prepare_synthetic_envelope(&mut worker, &first);
        let (prepared2, observation2) = prepare_synthetic_envelope(&mut worker, &second);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let mut bound1 = match worker.submit_prepared_envelope(prepared1, observation1) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("expected first guard: {other:?}"),
        };
        let bound2 = match worker.submit_prepared_envelope(prepared2, observation2) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("expected second guard: {other:?}"),
        };
        let id1 = worker.pretrigger.as_ref().unwrap().prepared[0].reservation.unwrap();
        let id2 = worker.pretrigger.as_ref().unwrap().prepared[1].reservation.unwrap();
        assert_ne!(id1, id2);
        let first_evidence = worker.prepared_timing_evidence("run-guard-first").unwrap().unwrap();
        let second_evidence = worker.prepared_timing_evidence("run-guard-second").unwrap().unwrap();
        assert_eq!(first_evidence.outcome, CandidateEvidenceOutcome::NeedMoreAudio);
        assert_eq!(second_evidence.outcome, CandidateEvidenceOutcome::NeedMoreAudio);
        assert_eq!((first_evidence.target_frames, first_evidence.warmup_frames), (4, 50));
        assert!(first_evidence.requested_monotonic_seconds_bits.is_some());
        assert!(first_evidence.bounds.is_none());
        assert_eq!(first_evidence.observation, second_evidence.observation);
        assert_eq!(first_evidence.packets, second_evidence.packets);
        assert_ne!(first_evidence.packets.as_ptr(), second_evidence.packets.as_ptr());
        for _ in 0..3 {
            bound1 = match worker.retry_prepared_envelope(bound1) {
                Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
                other => panic!("expected same waiting event: {other:?}"),
            };
            assert_eq!(worker.pretrigger.as_ref().unwrap().prepared[0].reservation, Some(id1));
        }
        worker.cancel_bound_envelope(bound1).unwrap();
        let history = worker.pretrigger.as_ref().unwrap();
        assert_eq!(history.ring.retention_reservation_state(id1), Ok(RetentionReservationState::AbsentOrReleased));
        assert!(matches!(history.ring.retention_reservation_state(id2), Ok(RetentionReservationState::Guarded(_))));
        worker.cancel_bound_envelope(bound2).unwrap();
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn guarded_retry_and_existing_window_share_identical_frames_without_replay() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "guard-overlap", 1_008_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        let old = worker.engine.request(0.1, -1.0, vec![0], directory.clone()).unwrap();
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("expected guard: {other:?}"),
        };
        feed_pretrigger(&mut worker, 8, 16, Some(0.0));
        let before = worker.engine.snapshot(old).unwrap();
        let accepted = worker.retry_prepared_envelope(bound).unwrap();
        assert_eq!(worker.engine.snapshot(old).unwrap(), before);
        let coverage = worker.envelope_snapshot(accepted.id).unwrap().coverage;
        feed_pretrigger(&mut worker, 16, coverage.saved_end, Some(0.0));
        let old_snapshot = worker.engine.snapshot(old).unwrap();
        worker.stop_inner(SourceFinish::Complete, Duration::from_secs(1), None);
        let report = worker.shutdown(Duration::from_secs(5));
        assert!(report.writers_settled);
        let envelope = report.events.iter().find_map(|event| match event {
            CaptureEvent::EnvelopeDurable { id, report, .. } if *id == accepted.id => Some(report), _ => None,
        }).unwrap();
        assert!(envelope.envelope_durable && !envelope.audio_complete);
        let old_path = report.events.iter().find_map(|event| match event {
            CaptureEvent::Partial { id, report } if *id == old => Some(&report.path), _ => None,
        }).unwrap();
        let ordinary = samples_in_wav(old_path);
        let saved = samples_in_wav(&envelope.wav.path);
        let offset = (coverage.saved_start - old_snapshot.bounds.unwrap().retained_start) as usize;
        assert_eq!(saved.iter().map(|value| value.to_bits()).collect::<Vec<_>>(),
            ordinary[offset..offset + saved.len()].iter().map(|value| value.to_bits()).collect::<Vec<_>>());
    }

    #[cfg(windows)]
    #[test]
    fn stop_drains_guarded_input_with_original_invalid_qpc_and_sample_bits() {
        use crate::cpal_input::WasapiQpcValidity;
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(32);
        let request = synthetic_pretrigger_request(&directory, "guard-stop", 1_040_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("expected guard: {other:?}"),
        };
        // CPAL rejects non-finite samples before custody, even for an invalid QPC.
        let bits = [0x8000_0000_u32, 0x3f00_0042, 0x3f80_0000, 0x4000_0000];
        let samples = bits.map(f32::from_bits);
        worker.input.synthetic_push_with_qpc(&samples, Some(0.0), 0, 1_018_000_000);
        worker.input.synthetic_push_with_qpc(&[12.0, 13.0, 14.0, 15.0], Some(0.0), 1_012_000_000, 1_022_000_000);
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        let recovery = worker.prepared_envelope_recovery("run-guard-stop").unwrap().unwrap();
        assert_eq!(recovery.ring_snapshot.retained, Some(0..16));
        assert!(matches!(recovery.reservation_state, Some(RetentionReservationState::Guarded(_))));
        assert_eq!(recovery.packets.len(), 3);
        let invalid = recovery.packets[1].wasapi_qpc.unwrap();
        assert_eq!(invalid.validity, WasapiQpcValidity::CaptureZero);
        assert_eq!((invalid.capture_nanos, invalid.callback_nanos), (0, 1_018_000_000));
        assert_eq!((recovery.packets[1].start, recovery.packets[1].end), (8, 12));
        assert_eq!(recovery.packets[1].capture_delay_seconds, Some(0.0));
        let mut all = [0.0; 16];
        worker.copy_prepared_ring_recovery("run-guard-stop", &recovery.ring_snapshot, &mut all).unwrap();
        assert_eq!(all[8..12].iter().map(|v| v.to_bits()).collect::<Vec<_>>(), bits);
        let mut page = [0.0; 4];
        worker.copy_prepared_ring_recovery_range("run-guard-stop", &recovery.ring_snapshot, 8..12, &mut page).unwrap();
        assert_eq!(page.map(f32::to_bits), bits);
        assert!(worker.copy_prepared_ring_recovery_range("wrong-run", &recovery.ring_snapshot, 8..12, &mut page).is_err());
        let mut descriptors = Vec::new();
        worker.visit_prepared_ring_recovery_packets("run-guard-stop", &recovery.ring_snapshot,
            |packet| descriptors.push(packet)).unwrap();
        assert_eq!(descriptors[1].wasapi_qpc, None); // original invalid diagnostic is retained separately
        assert!(worker.acknowledge_committed_input_persisted(8).is_err());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        worker.cancel_bound_envelope(bound).unwrap();
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn full_guard_keeps_committed_original_block_and_other_owner_is_not_replayed() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(8);
        let request = synthetic_pretrigger_request(&directory, "guard-full", 1_040_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        let existing = worker.engine.request(0.1, -1.0, vec![0], directory.clone()).unwrap();
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("expected guard: {other:?}"),
        };
        worker.input.synthetic_push_with_qpc(&[8.0, 9.0, 10.0, 11.0], Some(0.0), 1_008_000_000, 1_018_000_000);
        worker.input.synthetic_push_with_qpc(&[12.0, 13.0], Some(0.0), 1_012_000_000, 1_022_000_000);
        let _ = worker.pump();
        let raw = worker.committed_input_recovery().unwrap().unwrap();
        assert_eq!((raw.sample_start, raw.frames, raw.engine_commit_state, raw.samples),
            (8, 4, InputCommitState::Committed, &[8.0, 9.0, 10.0, 11.0][..]));
        assert_eq!(raw.wasapi_qpc.unwrap().capture_nanos, 1_008_000_000);
        assert_eq!(worker.engine.coordinator.next_sample(), 12);
        assert_eq!(worker.engine.snapshot(existing).unwrap().retained_frames, 0);
        let recovery = worker.prepared_envelope_recovery("run-guard-full").unwrap().unwrap();
        assert_eq!(recovery.ring_snapshot.retained, Some(0..8));
        assert_eq!(recovery.ring_snapshot.fault, Some(crate::pretrigger_ring::RingFault::ProtectedHistory));
        assert!(worker.acknowledge_committed_input_persisted(8).is_err());
        assert!(matches!(worker.cancel_bound_envelope(bound), Err(PreparedEnvelopeError::NotSubmitted { .. })));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        let _ = worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 12);
        assert_eq!(worker.input.queued_blocks(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn guard_slot_exhaustion_freezes_source_and_keeps_unprotected_event_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(16);
        let request = synthetic_pretrigger_request(&directory, "guard-slot-full", 1_040_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let history = worker.pretrigger.as_mut().unwrap();
        let first = history.ring.pin(7, 0..1).unwrap();
        let second = history.ring.pin(7, 1..2).unwrap();
        worker.input.synthetic_push_with_qpc(&[8.0, 9.0], Some(0.0), 1_008_000_000, 1_018_000_000);
        let _bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::CapacityReached, bound }) => bound,
            other => panic!("slot pressure must stop source: {other:?}"),
        };
        assert!(worker.source_stopped && worker.pretrigger.as_ref().unwrap().disabled);
        let recovery = worker.prepared_envelope_recovery("run-guard-slot-full").unwrap().unwrap();
        assert!(recovery.reservation_state.is_none());
        assert_eq!(recovery.ring_snapshot.retained, Some(0..8));
        let mut samples = [0.0; 8];
        worker.copy_prepared_ring_recovery("run-guard-slot-full", &recovery.ring_snapshot, &mut samples).unwrap();
        assert_eq!(samples, [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        assert_eq!(worker.pretrigger.as_ref().unwrap().ring.pin_range(first), Ok(0..1));
        assert_eq!(worker.pretrigger.as_ref().unwrap().ring.pin_range(second), Ok(1..2));
        assert_eq!(worker.committed_input_recovery().unwrap().unwrap().sample_start, 8);
        assert!(worker.acknowledge_committed_input_persisted(8).is_err());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn successful_return_without_owner_keeps_pin_or_fence_in_unknown_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        for (cursor, expect_pin) in [(16_u64, false), (72, true)] {
            let mut worker = synthetic_pretrigger_worker(128);
            let request = synthetic_pretrigger_request(&directory, &format!("guard-fake-owner-{cursor}"), 1_010_500_000, 16);
            let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
            feed_pretrigger(&mut worker, 0, cursor, Some(0.0));
            let result = worker.submit_prepared_envelope_with_pin(prepared.bind(observation),
                |ring, guard, plan| ring.resolve_retention(guard, plan),
                |_, _, _, _, _, _, _, _, _, _| Ok(99_999));
            assert!(matches!(result, Err(PreparedEnvelopeError::OutcomeUnknown { .. })));
            let recovery = worker.prepared_envelope_recovery(&request.manifest.run_id).unwrap().unwrap();
            assert_eq!(recovery.status, PreparedEnvelopeStatus::OutcomeUnknown);
            match recovery.reservation_state {
                Some(RetentionReservationState::Pinned(_)) if expect_pin => {},
                Some(RetentionReservationState::EmptyFence(_)) if !expect_pin => {},
                other => panic!("protection was released: {other:?}"),
            }
            assert!(worker.recovery_inventory().unwrap().prepared_protection_unknown);
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        }
    }

    #[cfg(windows)]
    #[test]
    fn guard_install_unwind_preserves_reservation_and_never_returns_retry_authority() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(32);
        let request = synthetic_pretrigger_request(&directory, "guard-reserve-panic", 1_040_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let bound = prepared.bind(observation);
        let slot = &mut worker.pretrigger.as_mut().unwrap().prepared[bound.prepared.slot];
        slot.observation = Some(observation);
        slot.status = PreparedEnvelopeStatus::Bound;
        assert!(matches!(worker.ensure_prepared_guard_with(&bound, || panic!("after reservation")),
            Err(PreparedGuardError::Unknown(_))));
        let recovery = worker.prepared_envelope_recovery("run-guard-reserve-panic").unwrap().unwrap();
        assert_eq!(recovery.status, PreparedEnvelopeStatus::OutcomeUnknown);
        assert_eq!(recovery.reservation_state, Some(RetentionReservationState::Reserved));
        assert!(matches!(worker.retry_prepared_envelope(bound), Err(PreparedEnvelopeError::OutcomeUnknown { .. })));
        assert!(worker.cancel_stopped_bound_envelope("run-guard-reserve-panic").is_err());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn bound_event_does_not_block_unrelated_completed_session_retirement() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "prepared-other-retire", 1_072_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        let existing = worker.engine.request(0.004, -1.0, vec![0], directory.clone()).unwrap();
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        assert!(worker.engine.snapshot(existing).unwrap().complete);
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("expected future event: {other:?}"),
        };
        worker.engine.certify_wasapi_prefix(72);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        loop {
            events.extend(worker.engine.take_events());
            if worker.engine.sessions[&existing].terminal && worker.engine.sessions[&existing].writer_thread.is_none() { break; }
            assert!(Instant::now() < deadline, "existing writer did not finish");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::AudioDurableEarly { id, .. } if *id == existing)));
        assert!(worker.retire(existing).unwrap().complete);
        assert_eq!(worker.prepared_envelope_status("run-prepared-other-retire"), Some(PreparedEnvelopeStatus::Bound));
        worker.cancel_bound_envelope(bound).unwrap();
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn stopped_bound_event_can_be_abandoned_without_reissuing_a_lost_token() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "prepared-lost-token", 1_008_500_000, 4);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let bound = match worker.submit_prepared_envelope(prepared, observation) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound }) => bound,
            other => panic!("expected unsubmitted event: {other:?}"),
        };
        assert!(worker.cancel_stopped_bound_envelope("run-prepared-lost-token").is_err());
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        assert!(!worker.shutdown(Duration::from_millis(10)).writers_settled);
        worker.cancel_stopped_bound_envelope("run-prepared-lost-token").unwrap();
        assert!(matches!(worker.retry_prepared_envelope(bound), Err(PreparedEnvelopeError::OutcomeUnknown { .. })));
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
        let record = worker.prepared_envelope_recovery("run-prepared-lost-token").unwrap().unwrap();
        assert_eq!(record.observation, Some(observation));
        assert_eq!(record.status, PreparedEnvelopeStatus::Cancelled);
    }

    #[cfg(windows)]
    #[test]
    fn prepared_pin_panic_keeps_original_event_and_v2_declaration_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        for install_first in [false, true] {
            let mut worker = synthetic_pretrigger_worker(128);
            let request = synthetic_pretrigger_request(&directory,
                if install_first { "prepared-pin-after" } else { "prepared-pin-before" }, 1_012_000_000, 16);
            let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
            feed_pretrigger(&mut worker, 0, 72, Some(0.0));
            let result = worker.submit_prepared_envelope_with_pin(prepared.bind(observation), |ring, guard, plan| {
                if install_first { let _ = ring.resolve_retention(guard, plan).unwrap(); }
                panic!("injected prepared pin panic")
            }, |_, _, _, _, _, _, _, _, _, _| panic!("handoff must not execute"));
            assert!(matches!(result, Err(PreparedEnvelopeError::OutcomeUnknown { .. })));
            assert_eq!(worker.prepared_envelope_status(&request.manifest.run_id), Some(PreparedEnvelopeStatus::OutcomeUnknown));
            assert!(worker.pretrigger.as_ref().unwrap().disabled);
            let _ = worker.pump();
            let recovery = worker.prepared_envelope_recovery(&request.manifest.run_id).unwrap().unwrap();
            assert_eq!(recovery.observation, Some(observation));
            let manifest = recovery.envelope_manifest.unwrap();
            assert_eq!(manifest.version, CANDIDATE_MANIFEST_VERSION);
            assert_eq!(manifest.candidate_coverage.as_ref().unwrap().business_target_frames, 16);
            assert!(worker.recovery_inventory().unwrap().pretrigger_outcome_unknown);
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        }
    }

    #[cfg(windows)]
    #[test]
    fn unknown_v2_pin_recovery_never_marks_an_uncertain_transfer_not_accepted() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "prepared-uncertain-copy", 1_010_500_000, 16);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let result = worker.submit_prepared_envelope_with_pin(prepared.bind(observation), |ring, guard, plan| {
            let pin = match ring.resolve_retention(guard, plan).unwrap() {
                RetentionResolution::Pinned(pin) => pin, _ => panic!("expected history pin"),
            };
            let range = ring.pin_range(pin).unwrap();
            let mut uncertain_copy = vec![0.0; (range.end - range.start) as usize];
            ring.copy_projected(pin, &[0], &mut uncertain_copy).unwrap();
            panic!("transfer outcome is unknown");
        }, |_, _, _, _, _, _, _, _, _, _| panic!("handoff must not run"));
        assert!(matches!(result, Err(PreparedEnvelopeError::OutcomeUnknown { .. })));
        let history = worker.pretrigger.as_ref().unwrap();
        let pin = history.retained_pin.as_ref().unwrap().pin;
        let range = history.ring.pin_range(pin).unwrap();
        let mut recovery = vec![0.0; (range.end - range.start) as usize];
        worker.copy_pretrigger_pin_recovery(&mut recovery).unwrap();
        assert_eq!(recovery, range.clone().map(|frame| frame as f32).collect::<Vec<_>>());
        let history = worker.pretrigger.as_mut().unwrap();
        assert_eq!(history.ring.copy_projected(pin, &[0], &mut recovery), Err(RingError::CopyAlreadyPrepared));
        assert_eq!(history.ring.pin_range(pin), Ok(range));
        assert!(worker.acknowledge_pretrigger_pin_persisted().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn recovery_entry_points_latch_candidate_unknown_before_processing_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        for entry in 0..6 {
            let mut worker = synthetic_pretrigger_worker(128);
            let request = synthetic_pretrigger_request(&directory, &format!("unlatched-{entry}"), 1_010_500_000, 100);
            if entry < 3 {
                let (_prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
                let slot = &mut worker.pretrigger.as_mut().unwrap().prepared[0];
                slot.observation = Some(observation);
                slot.status = PreparedEnvelopeStatus::OutcomeUnknown;
            } else {
                worker.pretrigger.as_mut().unwrap().intents.push(PretriggerIntent {
                    request:request.clone(), manifest_digest:[0; 32], kind:PretriggerKind::CandidateEnvelope,
                    envelope_manifest:None, result:None,
                });
            }
            let id = worker.engine.coordinator.request(0.1, -1.0).unwrap();
            let input = [0.0; 64];
            worker.engine.coordinator.push_block(block(0, &input, 10.5, 0.5)).unwrap();
            let snapshot = worker.engine.coordinator.snapshot(id).unwrap();
            assert!(snapshot.retained_frames >= 4);
            let lease = worker.engine.history_budget.reserve(4 * std::mem::size_of::<f32>()).unwrap();
            let payload = Arc::new(HistoryPayload { samples:vec![1.0, 2.0, 3.0, 4.0].into_boxed_slice(), _lease:lease });
            let path = directory.join(format!("unlatched-{entry}.wav"));
            let mut manifest = request.manifest.clone();
            manifest.version = CANDIDATE_MANIFEST_VERSION;
            let identity = RecoveryIdentity { run_id:manifest.run_id.clone(), audio_data_id:manifest.audio_data_id.clone(),
                planned_wav_path:manifest.wav_path.clone(), manifest };
            let (writer, receiver) = mpsc::sync_channel(2);
            worker.engine.sessions.insert(id, Session { channels:vec![0], expected_frames:100, writer,
                received_announced:false, pending_finish:None, finish_sent:None, terminal:false,
                path:Some(path.clone()), manifest_path:Some(directory.join("unlatched.capture.json")), timing_announced:true,
                recovery_report_pending:false, pending_data:VecDeque::new(), pending_samples:0, failed:false,
                early_finalizing:false, writer_thread:None, writer_joined:false, writer_join_failed:false,
                history_recovery:Some(RetainedHistory { bounds:snapshot.bounds.unwrap(), frames:4, payload }),
                live_recovery:VecDeque::new(), live_recovery_samples:0, durable_through:0,
                stream_generation:Some(7), recovery_identity:Some(Arc::new(identity)), reserved_handoff:None });
            worker.engine.writer_events_tx.send(WriterEvent::DurableProgress { id, report:WavReport {
                path, expected_frames:100, received_frames:4, written_frames:4, durable_frames:4,
                header_durable:true, outcome:WavOutcome::Recording, error:None,
            } }).unwrap();
            assert!(!worker.engine.retain_candidate_evidence);
            match entry % 3 {
                0 => { worker.recovery_inventory().unwrap(); }
                1 => { assert!(worker.history_recovery(id).is_err()); }
                _ => { assert!(worker.live_recovery(id).is_err()); }
            }
            let session = &worker.engine.sessions[&id];
            assert!(worker.engine.retain_candidate_evidence);
            assert_eq!(session.durable_through, 4);
            assert!(session.history_recovery.is_some(), "unknown candidate history was released");
            drop(receiver);
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_history_unknown_latches_before_checkpoint_and_blocks_legacy_ack() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "reserved-latch", 1_010_500_000, 100);
        let (_prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        let slot = &mut worker.pretrigger.as_mut().unwrap().prepared[0];
        slot.reserved_history = true;
        slot.observation = Some(observation);
        slot.status = PreparedEnvelopeStatus::OutcomeUnknown;
        let id = worker.engine.coordinator.request(0.1, -1.0).unwrap();
        worker.engine.coordinator.push_block(block(0, &[0.0; 64], 10.5, 0.5)).unwrap();
        let snapshot = worker.engine.coordinator.snapshot(id).unwrap();
        let lease = worker.engine.history_budget.reserve(16).unwrap();
        let payload = Arc::new(HistoryPayload { samples:vec![1.0, 2.0, 3.0, 4.0].into_boxed_slice(), _lease:lease });
        let path = directory.join("reserved-latch.wav");
        let (writer, receiver) = mpsc::sync_channel(2);
        let mut live = VecDeque::new();
        live.push_back(RetainedLive { start:0, end:4, payload:Arc::clone(&payload) });
        worker.engine.sessions.insert(id, Session { channels:vec![0], expected_frames:100, writer,
            received_announced:false, pending_finish:None, finish_sent:None, terminal:false,
            path:Some(path.clone()), manifest_path:None, timing_announced:true,
            recovery_report_pending:false, pending_data:VecDeque::new(), pending_samples:0, failed:false,
            early_finalizing:false, writer_thread:None, writer_joined:false, writer_join_failed:false,
            history_recovery:Some(RetainedHistory { bounds:snapshot.bounds.unwrap(), frames:4, payload }),
            live_recovery:live, live_recovery_samples:4, durable_through:0,
            stream_generation:Some(7), recovery_identity:None,
            reserved_handoff:Some(Arc::new(ReservedHandoff { state:std::sync::Mutex::new(ReservedHandoffState::Running),
                custody:std::sync::Mutex::new(None) })) });
        worker.engine.writer_events_tx.send(WriterEvent::DurableProgress { id, report:WavReport {
            path, expected_frames:100, received_frames:4, written_frames:4, durable_frames:4,
            header_durable:true, outcome:WavOutcome::Recording, error:None,
        } }).unwrap();
        assert!(!worker.engine.retain_reserved_history_evidence);
        worker.recovery_inventory().unwrap();
        assert!(worker.engine.retain_reserved_history_evidence);
        let session = &worker.engine.sessions[&id];
        assert_eq!(session.durable_through, 4);
        assert!(session.history_recovery.is_some());
        assert_eq!(session.live_recovery.len(), 1);
        assert!(worker.engine.acknowledge_history_recovery_persisted(id).is_err());
        assert!(worker.engine.acknowledge_live_recovery_persisted(id, 4).is_err());
        drop(receiver);
    }

    #[cfg(windows)]
    #[test]
    fn prepared_pure_phase_panic_freezes_source_and_retains_known_unsubmitted_event() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        for stage in 0..2 {
            let mut worker = synthetic_pretrigger_worker(128);
            let request = synthetic_pretrigger_request(&directory, &format!("prepared-pure-panic-{stage}"), 1_012_000_000, 16);
            let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
            feed_pretrigger(&mut worker, 0, 72, Some(0.0));
            let bound = match worker.submit_prepared_envelope_with_hooks(prepared.bind(observation),
                || if stage == 0 { panic!("injected resolution panic") },
                || if stage == 1 { panic!("injected manifest construction panic") },
                |_, _, _| panic!("pin must not run"),
                |_, _, _, _, _, _, _, _, _, _| panic!("handoff must not run")) {
                Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound }) => bound,
                other => panic!("pure-phase panic must remain unsubmitted: {other:?}"),
            };
            assert_eq!(bound.observation(), observation);
            assert_eq!(worker.prepared_envelope_status(&request.manifest.run_id), Some(PreparedEnvelopeStatus::Bound));
            assert!(worker.pretrigger.as_ref().unwrap().disabled);
            assert!(worker.engine.failure().unwrap().contains("panicked"));
            assert!(worker.engine.sessions.is_empty());
            assert!(worker.engine.journal_identities[0].pending);
            let evidence = worker.prepared_timing_evidence(&request.manifest.run_id).unwrap().unwrap();
            assert_eq!((evidence.target_frames, evidence.warmup_frames), (16, 50));
            if stage == 0 {
                assert_eq!(evidence.outcome, CandidateEvidenceOutcome::Panicked);
                assert_eq!(evidence.requested_monotonic_seconds_bits, None);
            } else {
                assert_eq!(evidence.outcome, CandidateEvidenceOutcome::Resolved);
                assert!(evidence.requested_monotonic_seconds_bits.is_some());
            }
            let _ = worker.pump();
            let recovery = worker.prepared_envelope_recovery(&request.manifest.run_id).unwrap().unwrap();
            assert_eq!(recovery.observation, Some(observation));
            assert_eq!(recovery.status, PreparedEnvelopeStatus::Bound);
            assert!(recovery.envelope_manifest.is_none());
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
            worker.cancel_bound_envelope(bound).unwrap();
            assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
        }
    }

    #[cfg(windows)]
    #[test]
    fn prepared_handoff_panic_after_acceptance_never_returns_a_replay_token() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "prepared-handoff", 1_012_000_000, 16);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let result = worker.submit_prepared_envelope_with_pin(prepared.bind(observation),
            |ring, guard, plan| ring.resolve_retention(guard, plan),
            |engine, bounds, channels, directory, manifest, plan, ring, generation, pin, permit| {
                engine.request_prepared_envelope_history(bounds, channels, directory, manifest, plan, ring, generation, pin, permit).unwrap();
                panic!("injected panic after prepared writer admission")
            });
        assert!(matches!(result, Err(PreparedEnvelopeError::OutcomeUnknown { .. })));
        assert_eq!(worker.prepared_envelope_status("run-prepared-handoff"), Some(PreparedEnvelopeStatus::OutcomeUnknown));
        assert_eq!(worker.engine.sessions.len(), 1);
        assert!(worker.engine.retain_candidate_evidence);
        let _ = worker.pump();
        assert!(worker.engine.sessions.values().any(|session| session_is_envelope(session) && session.history_recovery.is_some()));
        let recovered = worker.prepared_envelope_recovery("run-prepared-handoff").unwrap().unwrap();
        assert_eq!(recovered.observation, Some(observation));
        assert_eq!(recovered.envelope_manifest.unwrap().version, CANDIDATE_MANIFEST_VERSION);
        assert!(!worker.shutdown(Duration::from_millis(100)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn prepared_known_expiry_returns_same_bound_event_and_retains_permit() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let request = synthetic_pretrigger_request(&directory, "prepared-expiry", 1_012_000_000, 16);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let bound = match worker.submit_prepared_envelope_with_pin(prepared.bind(observation),
            |_, _, _| Err(RetentionResolveError::Ring(crate::pretrigger_ring::RingError::HistoryUnavailable)),
            |_, _, _, _, _, _, _, _, _, _| panic!("handoff must not occur")) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::HistoryUnavailable, bound }) => bound,
            other => panic!("known expiry must remain retryable: {other:?}"),
        };
        assert_eq!(bound.observation(), observation);
        assert_eq!(worker.prepared_envelope_status("run-prepared-expiry"), Some(PreparedEnvelopeStatus::Bound));
        assert!(worker.engine.sessions.is_empty() && worker.engine.failure().is_none());
        assert!(worker.engine.journal_identities[0].pending);
        let accepted = worker.retry_prepared_envelope(bound).unwrap();
        assert_eq!(worker.prepared_envelope_status("run-prepared-expiry"), Some(PreparedEnvelopeStatus::Accepted(accepted.id)));
        worker.stop_inner(SourceFinish::Partial, Duration::from_secs(1), None);
        let _ = worker.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn prepared_envelope_headroom_exceeds_the_largest_serializable_v2_declaration() {
        let largest = StoredCandidateCoverage { stream_generation:u64::MAX, trigger_qpc_ticks:u64::MAX,
            trigger_qpc_frequency_hz:u64::MAX, trigger_origin:None, earliest_attach:u64::MAX,
            latest_attach:u64::MAX, warmup_frames:u64::MAX, business_target_frames:u64::MAX,
            saved_start:u64::MAX, saved_end:u64::MAX,
            assumed_errors:Some(crate::candidate_manifest::StoredTimingAssumptions { trigger_ns:u64::MAX, capture_ns:u64::MAX }),
            max_adjacent_error_ns:u64::MAX };
        // The extra allowance covers the candidate_coverage key, expected
        // frame count growth and RIFF -> RF64 spelling/header differences.
        assert!(serde_json::to_vec(&largest).unwrap().len() + 128 < MAX_PREPARED_ENVELOPE_OVERHEAD_BYTES);
    }

    #[cfg(windows)]
    #[test]
    fn prepared_candidate_recomputes_rf64_from_final_guard_frames() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let target = (u64::from(u32::MAX) - (58 - 8)) / 4;
        let template = journal_manifest(&directory, "prepared-rf64", target);
        assert_eq!(template.container, crate::capture_manifest::ManifestContainer::Riff);
        let plan = candidate_plan(2, 4, target);
        let derived = derive_prepared_envelope_manifest(&template, &plan).unwrap();
        assert_eq!(derived.container, crate::capture_manifest::ManifestContainer::Rf64);
        assert_eq!(derived.expected_frames, target + 2);
        assert_eq!(derived.candidate_coverage.unwrap().business_target_frames, target);
        assert_eq!(template.expected_frames, target);
        assert_eq!(template.version, MANIFEST_VERSION);
    }

    #[cfg(windows)]
    #[test]
    fn pretrigger_late_overlap_splices_history_once_and_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let old = worker.engine.request(0.1, -1.0, vec![0], directory.clone()).unwrap();
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let old_before = worker.engine.snapshot(old).unwrap();
        let mut request = synthetic_pretrigger_request(&directory, "late-overlap", 1_010_500_000, 16);
        request.manifest.config_snapshot = json!({"gain": -0.0});
        let first = worker.request_pretrigger_journaled(request.clone()).unwrap();
        assert!(!first.existing);
        let retry = worker.request_pretrigger_journaled(request.clone()).unwrap();
        assert_eq!(retry, PretriggerAccepted { id:first.id, existing:true });
        let mut conflict = request.clone();
        conflict.observed_at = Instant::now();
        assert_eq!(worker.request_pretrigger_journaled(conflict), Err(PretriggerError::Conflict));
        let mut signed_zero = request.clone();
        signed_zero.manifest.config_snapshot = json!({"gain": 0.0});
        assert_eq!(worker.request_pretrigger_journaled(signed_zero), Err(PretriggerError::Conflict));
        let mut cross_run = synthetic_pretrigger_request(&directory, "cross-run", 1_010_500_000, 16);
        cross_run.manifest.run_id = request.manifest.audio_data_id.to_ascii_uppercase();
        assert_eq!(worker.request_pretrigger_journaled(cross_run), Err(PretriggerError::Conflict));
        let mut cross_audio = synthetic_pretrigger_request(&directory, "cross-audio", 1_010_500_000, 16);
        cross_audio.manifest.audio_data_id = request.manifest.run_id.to_ascii_uppercase();
        assert_eq!(worker.request_pretrigger_journaled(cross_audio), Err(PretriggerError::Conflict));
        let mut alias = synthetic_pretrigger_request(&directory, "alias-leaf", 1_010_500_000, 16);
        alias.manifest.wav_path = directory.join("LATE-OVERLAP.WAV");
        assert_eq!(worker.request_pretrigger_journaled(alias), Err(PretriggerError::Conflict));
        assert_eq!(worker.engine.snapshot(old).unwrap(), old_before);
        let snapshot = worker.engine.snapshot(first.id).unwrap();
        let bounds = snapshot.bounds.unwrap();
        assert_eq!((bounds.attach_sample, bounds.retained_start, bounds.retained_end), (11, 61, 77));
        assert_eq!(bounds.timing_quality, crate::audio::TimingQuality::UnverifiedCaptureClock);
        assert_eq!(snapshot.retained_frames, 11);
        let full_request = synthetic_pretrigger_request(&directory, "late-full", 1_012_500_000, 8);
        let full = worker.request_pretrigger_journaled(full_request).unwrap();
        assert!(worker.engine.snapshot(full.id).unwrap().complete);
        assert_eq!(worker.engine.snapshot(first.id).unwrap().retained_frames, 11);
        assert_eq!(worker.engine.snapshot(old).unwrap(), old_before);
        feed_pretrigger(&mut worker, 72, 80, Some(0.0));
        assert!(worker.engine.snapshot(first.id).unwrap().complete);
        worker.stop_inner(SourceFinish::Complete, Duration::from_secs(1), None);
        let report = worker.shutdown(Duration::from_secs(5));
        assert!(report.writers_settled);
        let new_path = report.events.iter().find_map(|event| match event {
            CaptureEvent::JournaledDurable { id, report, .. } if *id == first.id => Some(&report.path), _ => None,
        }).unwrap();
        assert_eq!(samples_in_wav(new_path), (61..77).map(|frame| frame as f32).collect::<Vec<_>>());
        let full_path = report.events.iter().find_map(|event| match event {
            CaptureEvent::JournaledDurable { id, report, .. } if *id == full.id => Some(&report.path), _ => None,
        }).unwrap();
        assert_eq!(samples_in_wav(full_path), (63..71).map(|frame| frame as f32).collect::<Vec<_>>());
        let old_path = report.events.iter().find_map(|event| match event {
            CaptureEvent::Partial { id, report } if *id == old => Some(&report.path), _ => None,
        }).unwrap();
        assert_eq!(samples_in_wav(old_path), (old_before.bounds.unwrap().retained_start..80)
            .map(|frame| frame as f32).collect::<Vec<_>>());
        let journal = ManifestStore::open(&directory.join("late-overlap.capture.json")).unwrap();
        assert!(!journal.snapshot().timing.unwrap().approved);
    }

    #[cfg(windows)]
    #[test]
    fn ambiguous_pretrigger_saves_full_envelope_without_replaying_existing_owner() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        let old = worker.engine.request(0.1, -1.0, vec![0], directory.clone()).unwrap();
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let old_before = worker.engine.snapshot(old).unwrap();
        let request = synthetic_pretrigger_request(&directory, "candidate-worker", 1_012_000_000, 16);
        let candidates = crate::pretrigger_alignment::retained_candidates(&worker.pretrigger.as_ref().unwrap().ring,
            request.trigger, request.assumed_errors, request.max_adjacent_error_ns).unwrap();
        assert!(candidates.earliest < candidates.latest);
        assert!(matches!(worker.request_pretrigger_journaled(request.clone()), Err(PretriggerError::Ambiguous { .. })));
        let plan = CandidateCoverage::new(candidates, 16).unwrap();
        let accepted = worker.request_pretrigger_envelope(request.clone()).unwrap();
        assert!(!accepted.existing);
        assert_eq!(worker.request_pretrigger_envelope(request.clone()).unwrap(), PretriggerAccepted { id:accepted.id, existing:true });
        assert_eq!(worker.request_pretrigger_journaled(request.clone()), Err(PretriggerError::Conflict));
        assert_eq!(worker.engine.snapshot(old).unwrap(), old_before);
        assert!(worker.snapshot(accepted.id).is_err());
        let initial = worker.envelope_snapshot(accepted.id).unwrap();
        assert_eq!(initial.coverage.earliest_attach, candidates.earliest);
        assert_eq!(initial.coverage.latest_attach, candidates.latest);
        assert_eq!(initial.coverage.business_target_frames, 16);
        assert_eq!(initial.coverage.saved_start, plan.saved_range().start);
        assert_eq!(initial.coverage.saved_end, plan.saved_range().end);
        if plan.saved_range().end > 72 {
            feed_pretrigger(&mut worker, 72, plan.saved_range().end, Some(0.0));
        }
        assert!(worker.envelope_snapshot(accepted.id).unwrap().received_envelope);
        worker.stop_inner(SourceFinish::Complete, Duration::from_secs(1), None);
        let report = worker.shutdown(Duration::from_secs(5));
        assert!(report.writers_settled);
        let envelope = report.events.iter().find_map(|event| match event {
            CaptureEvent::EnvelopeDurable { id, report, .. } if *id == accepted.id => Some(report), _ => None,
        }).expect("candidate envelope durable event");
        assert!(envelope.envelope_durable && !envelope.audio_complete);
        assert_eq!(envelope.wav.durable_frames, plan.saved_frames());
        assert_eq!(samples_in_wav(&envelope.wav.path), plan.saved_range().map(|frame| frame as f32).collect::<Vec<_>>());
        assert!(!report.events.iter().any(|event| matches!(event,
            CaptureEvent::JournaledDurable { id, .. } | CaptureEvent::AudioDurable { id, .. }
            | CaptureEvent::AudioDurableEarly { id, .. } if *id == accepted.id)));
        let old_path = report.events.iter().find_map(|event| match event {
            CaptureEvent::Partial { id, report } if *id == old => Some(&report.path), _ => None,
        }).unwrap();
        assert_eq!(samples_in_wav(old_path), (old_before.bounds.unwrap().retained_start..plan.saved_range().end)
            .map(|frame| frame as f32).collect::<Vec<_>>());
        let journal = ManifestStore::open(&directory.join("candidate-worker.capture.json")).unwrap();
        assert_eq!(journal.snapshot().phase, ManifestPhase::EnvelopeDurable);
        assert!(!journal.snapshot().audio_complete && journal.snapshot().timing.is_none());
        crate::capture_manifest::verify_recorded_wav_digest(journal.snapshot()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn ordinary_and_envelope_requests_reserve_shared_identities_before_any_pin() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let other = directory.join("other");
        std::fs::create_dir(&other).unwrap();
        let other = std::fs::canonicalize(other).unwrap();
        for envelope_first in [false, true] {
            let mut worker = synthetic_pretrigger_worker(128);
            feed_pretrigger(&mut worker, 0, 72, Some(0.0));
            let id = if envelope_first { "first-envelope" } else { "first-ordinary" };
            let request = synthetic_pretrigger_request(&directory, id, 1_012_000_000, 16);
            let existing = if envelope_first {
                worker.request_pretrigger_envelope(request.clone()).unwrap().id
            } else {
                worker.request_journaled_at(request.duration_seconds, request.channels.clone(), directory.clone(),
                    request.observed_at, request.manifest.clone()).unwrap()
            };
            let initial_owners = worker.engine.sessions.len();
            let initial_cursor = worker.engine.coordinator.next_sample();
            let initial_pin_count = worker.pretrigger.as_ref().unwrap().ring.retained_range();
            for variant in 0..3 {
                let mut conflict = synthetic_pretrigger_request(&other, &format!("conflict-{variant}"), 1_012_000_000, 16);
                match variant {
                    0 => conflict.manifest.audio_data_id = request.manifest.run_id.to_ascii_uppercase(),
                    1 => conflict.manifest.run_id = request.manifest.audio_data_id.to_ascii_uppercase(),
                    _ => conflict.manifest.wav_path = other.join(format!("{}.WAV", id.to_ascii_uppercase())),
                }
                if envelope_first {
                    assert!(worker.request_journaled_at(conflict.duration_seconds, conflict.channels.clone(), other.clone(),
                        conflict.observed_at, conflict.manifest.clone()).unwrap_err().contains("already reserved"));
                } else {
                    assert_eq!(worker.request_pretrigger_envelope(conflict), Err(PretriggerError::Conflict));
                }
                assert_eq!(worker.engine.sessions.len(), initial_owners);
                assert_eq!(worker.engine.coordinator.next_sample(), initial_cursor);
                assert_eq!(worker.pretrigger.as_ref().unwrap().ring.retained_range(), initial_pin_count);
                assert!(worker.pretrigger.as_ref().unwrap().retained_pin.is_none());
                assert!(worker.engine.failure().is_none());
            }
            feed_pretrigger(&mut worker, 72, 160, Some(0.0));
            if envelope_first { assert!(worker.envelope_snapshot(existing).unwrap().received_envelope); }
            else { assert!(worker.snapshot(existing).unwrap().complete); }
            worker.stop_inner(SourceFinish::Complete, Duration::from_secs(1), None);
            let report = worker.shutdown(Duration::from_secs(5));
            assert!(report.writers_settled);
            assert!(report.events.iter().any(|event| match event {
                CaptureEvent::EnvelopeDurable { id, .. } | CaptureEvent::JournaledDurable { id, .. } => *id == existing,
                _ => false,
            }));
            assert!(!report.events.iter().any(|event| matches!(event, CaptureEvent::StoreFailed { .. } | CaptureEvent::SourceFailed { .. })));
        }
    }

    #[cfg(windows)]
    #[test]
    fn pretrigger_future_ambiguity_expiry_and_missing_stream_time_never_submit() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        let future = synthetic_pretrigger_request(&directory, "future", 1_008_500_000, 4);
        assert_eq!(worker.request_pretrigger_journaled(future.clone()), Err(PretriggerError::NeedMoreAudio));
        let mut stale = future.clone();
        stale.trigger.generation = 8;
        assert_eq!(worker.request_pretrigger_journaled(stale), Err(PretriggerError::GenerationMismatch));
        assert!(worker.pretrigger.as_ref().unwrap().intents.is_empty());
        feed_pretrigger(&mut worker, 8, 16, Some(0.0));
        let accepted = worker.request_pretrigger_journaled(future).unwrap();
        assert_eq!(worker.engine.snapshot(accepted.id).unwrap().retained_frames, 0); // warmup still pending
        let boundary = synthetic_pretrigger_request(&directory, "ambiguous", 1_012_000_000, 4);
        assert!(matches!(worker.request_pretrigger_journaled(boundary), Err(PretriggerError::Ambiguous { .. })));
        feed_pretrigger(&mut worker, 16, 88, Some(0.0));
        let expired = synthetic_pretrigger_request(&directory, "expired", 1_000_500_000, 4);
        assert_eq!(worker.request_pretrigger_journaled(expired), Err(PretriggerError::HistoryUnavailable));
        let intents = worker.pretrigger.as_ref().unwrap().intents.len();
        assert_eq!(intents, 1);

        let mut no_time = synthetic_pretrigger_worker(32);
        feed_pretrigger(&mut no_time, 0, 8, None);
        let request = synthetic_pretrigger_request(&directory, "missing-time", 1_003_500_000, 4);
        assert_eq!(no_time.request_pretrigger_journaled(request), Err(PretriggerError::UnusableTimestamp));
        assert!(no_time.pretrigger.as_ref().unwrap().intents.is_empty());
        assert!(no_time.engine.sessions.is_empty());
        no_time.stop_inner(SourceFinish::Partial, Duration::from_millis(10), None);
        worker.stop_inner(SourceFinish::Partial, Duration::from_millis(10), None);
        let _ = worker.shutdown(Duration::from_secs(5));
    }

    #[cfg(windows)]
    #[test]
    fn pretrigger_rejected_writer_budget_keeps_pinned_history_for_recovery() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        worker.engine.set_history_batch_limit(0).unwrap();
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let request = synthetic_pretrigger_request(&directory, "budget-pin", 1_010_500_000, 16);
        assert_eq!(worker.request_pretrigger_journaled(request.clone()), Err(PretriggerError::RetainedPin));
        assert!(worker.pretrigger.as_ref().unwrap().intents.is_empty());
        assert!(worker.engine.sessions.is_empty());
        assert!(worker.pretrigger_pin_recovery().is_err()); // must stop before recovery copies
        let _ = worker.pump();
        let pin = worker.pretrigger_pin_recovery().unwrap().unwrap();
        assert_eq!(pin.request, &request);
        assert_eq!((pin.bounds.retained_start, pin.frames, pin.capture_id), (61, 11, None));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        assert!(worker.acknowledge_pretrigger_pin_persisted().is_err()); // no full copy
        let mut samples = [0.0; 11];
        worker.copy_pretrigger_pin_recovery(&mut samples).unwrap();
        assert_eq!(samples, [61.0, 62.0, 63.0, 64.0, 65.0, 66.0, 67.0, 68.0, 69.0, 70.0, 71.0]);
        let mut output = std::fs::File::create(directory.join("recovered-history.f32")).unwrap();
        for sample in samples { output.write_all(&sample.to_le_bytes()).unwrap(); }
        output.sync_all().unwrap();
        worker.acknowledge_pretrigger_pin_persisted().unwrap();
        assert!(worker.pretrigger_pin_recovery().unwrap().is_none());
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn candidate_pin_failure_keeps_v2_identity_and_cannot_use_legacy_ack() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        worker.engine.set_history_batch_limit(0).unwrap();
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let request = synthetic_pretrigger_request(&directory, "candidate-budget", 1_012_000_000, 16);
        let candidates = crate::pretrigger_alignment::retained_candidates(&worker.pretrigger.as_ref().unwrap().ring,
            request.trigger, request.assumed_errors, request.max_adjacent_error_ns).unwrap();
        let plan = CandidateCoverage::new(candidates, 16).unwrap();
        assert_eq!(worker.request_pretrigger_envelope(request), Err(PretriggerError::OutcomeUnknown));
        assert!(worker.pretrigger.as_ref().unwrap().intents.iter().any(|intent| intent.result.is_none()));
        assert!(worker.engine.retain_candidate_evidence);
        let _ = worker.pump();
        assert!(worker.acknowledge_committed_input_persisted(72).unwrap_err().contains("version-aware"));
        let retained = worker.pretrigger_pin_recovery().unwrap().unwrap();
        let manifest = retained.envelope_manifest.expect("v2 recovery declaration retained");
        assert_eq!(manifest.version, CANDIDATE_MANIFEST_VERSION);
        assert_eq!(manifest.expected_frames, plan.saved_frames());
        assert_eq!(manifest.candidate_coverage.as_ref().unwrap().business_target_frames, 16);
        assert_eq!(retained.bounds.retained_start, plan.saved_range().start);
        let mut samples = vec![0.0; retained.frames as usize];
        worker.copy_pretrigger_pin_recovery(&mut samples).unwrap();
        assert_eq!(samples, (plan.saved_range().start..72).map(|frame| frame as f32).collect::<Vec<_>>());
        assert!(worker.acknowledge_pretrigger_pin_persisted().is_err());
        assert!(worker.pretrigger_pin_recovery().unwrap().is_some());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn unexpected_pin_limit_freezes_orphaned_range_and_blocks_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let history = worker.pretrigger.as_mut().unwrap();
        let first = history.ring.pin(7, 61..72).unwrap();
        let second = history.ring.pin(7, 60..72).unwrap();
        let request = synthetic_pretrigger_request(&directory, "orphan-pin", 1_010_500_000, 16);
        assert_eq!(worker.request_pretrigger_journaled(request.clone()), Err(PretriggerError::OrphanedHistory));
        let _ = worker.pump();
        let orphan = worker.orphaned_pretrigger_history().unwrap().unwrap();
        assert_eq!((orphan.start, orphan.end), (61, 72));
        assert_eq!(orphan.request, &request);
        assert!(orphan.reason.contains("PinLimit"));
        let inventory = worker.recovery_inventory().unwrap();
        assert_eq!(inventory.pretrigger_orphaned_range, Some((61, 72)));
        assert_eq!(worker.pretrigger.as_ref().unwrap().ring.pin_range(first), Ok(61..72));
        assert_eq!(worker.pretrigger.as_ref().unwrap().ring.pin_range(second), Ok(60..72));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn pin_panic_before_or_after_installation_keeps_unknown_intent_and_history() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        for install_first in [false, true] {
            let mut worker = synthetic_pretrigger_worker(128);
            feed_pretrigger(&mut worker, 0, 72, Some(0.0));
            let request = synthetic_pretrigger_request(&directory,
                if install_first { "panic-after-pin" } else { "panic-before-pin" }, 1_010_500_000, 16);
            let result = worker.request_pretrigger_with_pin(request.clone(), |ring, generation, range| {
                if install_first { let _ = ring.pin(generation, range).unwrap(); }
                panic!("injected pin panic")
            }, |_, _, _, _, _, _, _, _, _| panic!("writer must not run after pin panic"));
            assert_eq!(result, Err(PretriggerError::OutcomeUnknown));
            assert!(worker.pretrigger.as_ref().unwrap().disabled);
            assert_eq!(worker.engine.coordinator.next_sample(), 72);
            assert!(worker.engine.sessions.is_empty());
            assert_eq!(worker.request_pretrigger_journaled(request.clone()), Err(PretriggerError::OutcomeUnknown));
            let _ = worker.pump();
            let orphan = worker.orphaned_pretrigger_history().unwrap().unwrap();
            assert_eq!((orphan.start, orphan.end), (61, 72));
            assert_eq!(orphan.request, &request);
            assert!(orphan.reason.contains("unknown"));
            let inventory = worker.recovery_inventory().unwrap();
            assert_eq!(inventory.pretrigger_orphaned_range, Some((61, 72)));
            assert!(inventory.pretrigger_outcome_unknown);
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        }
    }

    #[cfg(windows)]
    #[test]
    fn pretrigger_unknown_handoff_never_starts_a_duplicate_writer() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let request = synthetic_pretrigger_request(&directory, "unknown-handoff", 1_010_500_000, 16);
        let result = worker.request_pretrigger_with(request.clone(),
            |engine, bounds, channels, directory, manifest, ring, generation, pin, permit| {
                engine.request_journaled_history_reserved(bounds, channels, directory, manifest, ring, generation, pin, Some(permit)).unwrap();
                panic!("injected panic after writer accepted history")
            });
        assert_eq!(result, Err(PretriggerError::OutcomeUnknown));
        assert_eq!(worker.engine.sessions.len(), 1);
        assert_eq!(worker.request_pretrigger_journaled(request.clone()), Err(PretriggerError::OutcomeUnknown));
        let mut conflict = request;
        conflict.observed_at = Instant::now();
        assert_eq!(worker.request_pretrigger_journaled(conflict), Err(PretriggerError::Conflict));
        assert_eq!(worker.engine.sessions.len(), 1);
        let _ = worker.pump();
        assert!(!worker.shutdown(Duration::from_millis(100)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn one_stage_v2_handoff_panic_or_error_keeps_intent_and_checkpointed_ledger() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        for after_owner_panic in [false, true] {
            let mut worker = synthetic_pretrigger_worker(128);
            feed_pretrigger(&mut worker, 0, 72, Some(0.0));
            let request = synthetic_pretrigger_request(&directory,
                if after_owner_panic { "legacy-v2-panic" } else { "legacy-v2-error" },
                1_010_500_000, 16);
            let result = worker.request_pretrigger_kind_with_pin(request.clone(), PretriggerKind::CandidateEnvelope,
                |ring, generation, range| ring.pin(generation, range),
                |engine, bounds, channels, directory, manifest, ring, generation, pin, plan, permit| {
                    engine.request_envelope_history_reserved(bounds, channels, directory, manifest,
                        plan.unwrap(), ring, generation, pin, Some(permit)).unwrap();
                    if after_owner_panic { panic!("after v2 owner and seed admission"); }
                    Err("injected error after v2 owner and seed admission".into())
                });
            assert_eq!(result, Err(PretriggerError::OutcomeUnknown));
            assert!(worker.engine.retain_candidate_evidence);
            assert_eq!(worker.pretrigger.as_ref().unwrap().intents.len(), 1);
            assert!(worker.pretrigger.as_ref().unwrap().intents[0].result.is_none());
            assert_eq!(worker.request_pretrigger_envelope(request.clone()), Err(PretriggerError::OutcomeUnknown));
            assert_eq!(worker.engine.sessions.len(), 1);
            let id = *worker.engine.sessions.keys().next().unwrap();
            let session = worker.engine.sessions.get_mut(&id).unwrap();
            assert!(session_is_envelope(session));
            let frames = session.history_recovery.as_ref().unwrap().frames;
            let expected = session.expected_frames;
            let path = session.recovery_identity.as_ref().unwrap().manifest.wav_path.clone();
            session.path = Some(path.clone());
            worker.engine.writer_events_tx.send(WriterEvent::DurableProgress { id, report:WavReport {
                path, expected_frames:expected, received_frames:frames, written_frames:frames,
                durable_frames:frames, header_durable:true, outcome:WavOutcome::Recording, error:None,
            } }).unwrap();
            worker.recovery_inventory().unwrap();
            let session = &worker.engine.sessions[&id];
            assert_eq!(session.durable_through, frames);
            assert!(session.history_recovery.is_some(), "unknown v2 handoff released its retained seed");
            worker.source_stopped = true;
            worker.source_quiescent = Some(true);
            assert!(worker.acknowledge_committed_input_persisted(72).unwrap_err().contains("version-aware"));
            assert!(worker.pending_pretrigger_intent().unwrap().is_some());
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        }
    }

    #[cfg(windows)]
    #[test]
    fn pretrigger_rejects_oversized_intent_before_cloning_or_pinning() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        let mut request = synthetic_pretrigger_request(&directory, "oversized-intent", 1_010_500_000, 16);
        request.manifest.config_snapshot = json!("x".repeat(MAX_RECOVERY_MANIFEST_BYTES + 1));
        assert!(matches!(worker.request_pretrigger_journaled(request), Err(PretriggerError::InvalidRequest(_))));
        assert!(worker.pretrigger.as_ref().unwrap().intents.is_empty());
        assert!(worker.pretrigger.as_ref().unwrap().retained_pin.is_none());
        assert!(worker.engine.sessions.is_empty());
        assert!(worker.engine.failure().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn pretrigger_rejects_reserved_windows_names_before_admission() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(128);
        feed_pretrigger(&mut worker, 0, 72, Some(0.0));
        for name in ["CON.WAV", "nul.wav", "AUX.test.wav", "COM1.wav", "lpt9.WAV", "COM¹.WAV", "CONIN$.wav"] {
            let mut request = synthetic_pretrigger_request(&directory, "reserved", 1_010_500_000, 16);
            request.manifest.wav_path = directory.join(name);
            assert!(matches!(worker.request_pretrigger_journaled(request), Err(PretriggerError::InvalidRequest(_))), "{name}");
        }
        let mut nested = synthetic_pretrigger_request(&directory, "nested-reserved", 1_010_500_000, 16);
        nested.directory = directory.join("CON");
        nested.manifest.wav_path = nested.directory.join("normal.wav");
        assert!(matches!(worker.request_pretrigger_journaled(nested), Err(PretriggerError::InvalidRequest(_))));
        assert!(worker.pretrigger.as_ref().unwrap().intents.is_empty());
        assert!(worker.pretrigger.as_ref().unwrap().retained_pin.is_none());
        assert!(worker.engine.sessions.is_empty());
        assert!(worker.engine.failure().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn pretrigger_ring_follows_only_successfully_committed_input_blocks() {
        let mut worker = synthetic_pretrigger_worker(8);
        worker.input.synthetic_push_with_qpc(&[0.0, 1.0], Some(0.0), 1_000_000_000, 1_010_000_000);
        worker.input.synthetic_push_with_qpc(&[2.0, 3.0], Some(0.0), 1_002_000_000, 1_012_000_000);
        let _ = worker.pump();
        let history = worker.pretrigger.as_ref().unwrap();
        assert!(!history.disabled);
        assert_eq!(worker.engine.coordinator.next_sample(), 4);
        assert_eq!(history.ring.retained_range(), Some(0..4));
        assert_eq!(history.packet_times.len(), 2);
        assert!(history.packet_times.iter().all(|packet| packet.capture_start_seconds.is_some()));
        assert!(worker.committed_input.is_none());
    }

    #[cfg(windows)]
    fn raw_test_request(directory: &Path) -> (crate::stream_generation_registry::GenerationReservation, CaptureManifest) {
        let generation = crate::stream_generation_registry::GenerationReservation {
            request_id:"raw-test".into(), generation:std::num::NonZeroU64::new(7).unwrap(),
            reserved_at:"2026-11-21 00:00:00".into(),
        };
        let manifest = CaptureManifest::new("raw-run".into(), "raw-audio".into(), directory.join("RAW001.WAV"),
            1_000, vec![0], 16, LegacyMetadata { product_model:"test".into(),
                record_date:"2026-11-21".into(), barcode:None, analyse_config:None },
            json!({}), json!({}), json!({})).unwrap();
        (generation, manifest)
    }

    #[cfg(windows)]
    #[test]
    fn frozen_raw_batch_retains_unknown_and_later_queued_original_slots() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RawRecoveryBatch>();
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (generation, manifest) = raw_test_request(&directory);
        let mut worker = synthetic_pretrigger_worker(32);
        worker.input.synthetic_push_with_qpc(&[1.0, -0.0, 3.0, 4.0], Some(0.0), 1_000_000_000, 1_010_000_000);
        worker.input.synthetic_push_with_qpc(&[5.0, 6.0], Some(0.0), 1_004_000_000, 1_014_000_000);
        worker.inflight_input = worker.input.try_recv();
        worker.inflight_unknown = true;
        worker.source_stopped = true;
        worker.source_quiescent = Some(true);
        worker.pending_finalization = Some(SourceFinish::Partial);
        let mut too_large = manifest.clone();
        too_large.config_snapshot = json!("x".repeat(MAX_RECOVERY_MANIFEST_BYTES + 1));
        assert!(worker.freeze_reserved_raw_recovery(&generation, [3;32], &too_large).is_err());
        assert!(worker.inflight_input.is_some() && worker.input.queued_blocks() == 1
            && worker.raw_recovery_batch.is_none() && !worker.raw_diversion);
        let batch = worker.freeze_reserved_raw_recovery(&generation, [3;32], &manifest).unwrap().unwrap();
        assert_eq!(batch.len(), 2);
        assert!(batch.has_unknown_commit());
        assert_eq!(batch.accepted_through(), 6);
        assert_eq!(batch.source_status().first_unprojected_sample, Some(4));
        assert_eq!(batch.queued_at_freeze(), 1);
        assert!(batch.software_contiguous_to_accepted());
        assert_eq!(batch.owner_quality(), RawBatchOwnerQuality::DiagnosticOnly);
        assert_eq!(batch.generation(), &generation);
        assert_eq!(batch.reservation_fingerprint(), [3;32]);
        let first = batch.block(0).unwrap();
        assert_eq!((first.sample_start, first.frames, first.engine_commit_state), (0, 4, InputCommitState::Unknown));
        assert_eq!(first.samples.iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(),
            [1.0f32.to_bits(), (-0.0f32).to_bits(), 3.0f32.to_bits(), 4.0f32.to_bits()]);
        assert_eq!(first.wasapi_qpc.unwrap().capture_nanos, 1_000_000_000);
        let second = batch.block(1).unwrap();
        assert_eq!((second.sample_start, second.frames, second.engine_commit_state, second.samples),
            (4, 2, InputCommitState::NotCommitted, &[5.0, 6.0][..]));
        assert_eq!(worker.input.queued_blocks(), 0);
        assert!(worker.inflight_input.is_none() && worker.raw_recovery_batch.is_some());
        worker.engine.writer_events_tx.send(WriterEvent::Failed { id:999,
            error:WavError { path:None, message:"held event".into() }, recovery_report_pending:false }).unwrap();
        worker.pump();
        assert!(matches!(worker.engine.writer_events_rx.try_recv(), Ok(WriterEvent::Failed { id:999, .. })));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        assert!(worker.retire(999).is_err());
        assert!(worker.unknown_input_recovery().is_err());
        let again = worker.freeze_reserved_raw_recovery(&generation, [3;32], &manifest).unwrap().unwrap();
        assert!(std::ptr::eq(batch.block(0).unwrap().samples.as_ptr(), again.block(0).unwrap().samples.as_ptr()));
        drop((batch, again));
        assert_eq!(worker.held_raw_recovery_batch().unwrap().len(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn frozen_raw_batch_keeps_committed_and_uncommitted_blocks_separate() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (generation, manifest) = raw_test_request(&directory);
        let mut worker = synthetic_pretrigger_worker(4);
        worker.input.synthetic_push_with_qpc(&[0.0,1.0,2.0,3.0], Some(0.0), 1_000_000_000, 1_010_000_000);
        worker.input.synthetic_push_with_qpc(&[4.0,5.0,6.0,7.0,8.0], Some(0.0), 1_004_000_000, 1_014_000_000);
        worker.input.synthetic_push_with_qpc(&[9.0,10.0], Some(0.0), 1_009_000_000, 1_019_000_000);
        worker.pump();
        let batch = worker.freeze_reserved_raw_recovery(&generation, [4;32], &manifest).unwrap().unwrap();
        assert_eq!(batch.len(), 2);
        assert!(!batch.has_unknown_commit());
        assert_eq!(batch.block(0).unwrap().engine_commit_state, InputCommitState::Committed);
        assert_eq!(batch.block(0).unwrap().samples, &[4.0,5.0,6.0,7.0,8.0]);
        assert_eq!(batch.block(1).unwrap().engine_commit_state, InputCommitState::NotCommitted);
        assert_eq!(batch.block(1).unwrap().samples, &[9.0,10.0]);
        assert_eq!(batch.source_status().first_unprojected_sample, Some(9));
        assert!(batch.software_contiguous_to_accepted());
        assert_eq!(worker.pretrigger.as_ref().unwrap().ring.retained_range(), Some(0..4));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn frozen_raw_batch_rejects_prepared_retry_without_touching_its_token_or_slot() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (generation, manifest) = raw_test_request(&directory);
        let mut worker = synthetic_pretrigger_worker(4);
        let request = synthetic_pretrigger_request(&directory, "raw-retry", 1_010_000_000, 16);
        let (prepared, observation) = prepare_synthetic_envelope(&mut worker, &request);
        let slot_index = prepared.slot;
        let digest = prepared.digest;
        let authority = Arc::clone(&prepared.authority);
        worker.input.synthetic_push(&[0.0,1.0,2.0,3.0], None);
        worker.input.synthetic_push(&[4.0,5.0,6.0,7.0,8.0], None);
        worker.pump();
        let batch = worker.freeze_reserved_raw_recovery(&generation, [9;32], &manifest).unwrap().unwrap();
        assert_eq!(batch.block(0).unwrap().engine_commit_state, InputCommitState::Committed);
        let before = worker.pretrigger.as_ref().unwrap().prepared[slot_index].status;
        assert_eq!(before, PreparedEnvelopeStatus::Ready);
        assert!(worker.pretrigger.as_ref().unwrap().prepared[slot_index].observation.is_none());
        let bound = prepared.bind(observation);
        let returned = match worker.retry_prepared_envelope(bound) {
            Err(PreparedEnvelopeError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound }) => bound,
            _ => panic!("frozen raw retry must return the same unsubmitted token"),
        };
        assert!(Arc::ptr_eq(&returned.prepared.authority, &authority));
        assert_eq!((returned.prepared.slot, returned.prepared.digest, returned.observation), (slot_index, digest, observation));
        let slot = &worker.pretrigger.as_ref().unwrap().prepared[slot_index];
        assert_eq!(slot.status, before);
        assert!(slot.observation.is_none() && slot.permit.is_some());
        assert_eq!(worker.request_pretrigger_journaled(request), Err(PretriggerError::SourceUnavailable));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn missing_coordinator_owner_makes_frozen_raw_metadata_diagnostic() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (generation, manifest) = raw_test_request(&directory);
        let mut worker = synthetic_pretrigger_worker(16);
        worker.pretrigger = None;
        install_manual_recovery_session(&mut worker.engine, 42, 4, "unused.wav");
        worker.engine.sessions.get_mut(&42).unwrap().terminal = true;
        assert!(worker.engine.coordinator.request_spec(42).is_err());
        assert!(worker.engine.coordinator.snapshot(42).is_err());
        worker.input.synthetic_push(&[1.0,2.0], None);
        worker.pending_input = worker.input.try_recv();
        worker.pending_input_rejected = true;
        worker.source_stopped = true;
        worker.source_quiescent = Some(true);
        worker.pending_finalization = Some(SourceFinish::Partial);
        let batch = worker.freeze_reserved_raw_recovery(&generation, [1;32], &manifest).unwrap().unwrap();
        assert_eq!(batch.owner_quality(), RawBatchOwnerQuality::DiagnosticOnly);
        assert_eq!(batch.owners().len(), 1);
        assert!(batch.owners()[0].1.bounds.is_none());
        assert_eq!(batch.block(0).unwrap().samples, &[1.0,2.0]);
    }

    #[cfg(windows)]
    #[test]
    fn empty_raw_freeze_does_not_change_shutdown_state() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (generation, manifest) = raw_test_request(&directory);
        let mut worker = synthetic_pretrigger_worker(16);
        worker.source_stopped = true;
        worker.source_quiescent = Some(true);
        assert!(worker.freeze_reserved_raw_recovery(&generation, [1;32], &manifest).unwrap().is_none());
        assert!(!worker.raw_diversion && worker.raw_recovery_batch.is_none());
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn unblocked_stopped_queue_is_not_diverted_by_raw_freeze() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (generation, manifest) = raw_test_request(&directory);
        let mut worker = synthetic_pretrigger_worker(16);
        worker.input.synthetic_push(&[1.0, 2.0], None);
        worker.input.synthetic_push(&[3.0, 4.0], None);
        worker.source_stopped = true;
        worker.source_quiescent = Some(true);
        worker.pending_finalization = Some(SourceFinish::Partial);
        assert_eq!(worker.raw_input_peek().unwrap().unwrap().samples, &[1.0, 2.0]);
        assert!(!worker.pending_input_rejected);
        assert!(worker.freeze_reserved_raw_recovery(&generation, [1;32], &manifest).unwrap().is_none());
        assert!(!worker.raw_diversion && worker.raw_recovery_batch.is_none());
        assert_eq!(worker.input.queued_blocks(), 1);
        worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 4);
        assert!(worker.pending_input.is_none());
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn ring_failure_preserves_committed_raw_blocks_without_replaying_them() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let mut worker = synthetic_pretrigger_worker(4);
        worker.input.synthetic_push_with_qpc(&[0.0, 1.0, 2.0, 3.0], Some(0.0), 1_000_000_000, 1_010_000_000);
        worker.input.synthetic_push_with_qpc(&[4.0, 5.0, 6.0, 7.0, 8.0], Some(0.0), 1_004_000_000, 1_014_000_000);
        worker.input.synthetic_push_with_qpc(&[9.0, 10.0], Some(0.0), 1_009_000_000, 1_019_000_000);
        let _ = worker.pump();
        assert!(worker.pretrigger.as_ref().unwrap().disabled);
        assert_eq!(worker.pretrigger.as_ref().unwrap().ring.retained_range(), Some(0..4));
        assert_eq!(worker.engine.coordinator.next_sample(), 9);
        let raw = worker.committed_input_recovery().unwrap().unwrap();
        assert_eq!((raw.sample_start, raw.frames, raw.samples), (4, 5, &[4.0, 5.0, 6.0, 7.0, 8.0][..]));
        assert_eq!(raw.stream_generation, Some(7));
        assert_eq!(raw.engine_commit_state, InputCommitState::Committed);
        assert!(worker.unknown_input_recovery().unwrap().is_none());
        let inventory = worker.recovery_inventory().unwrap();
        assert_eq!(inventory.committed_input_start, Some(4));
        assert!(!inventory.raw_ready);
        assert!(worker.raw_input_peek().err().unwrap().contains("earlier committed"));
        assert!(worker.raw_input_recovery().err().unwrap().contains("earlier committed"));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        let mut output = std::fs::File::create(temp.path().join("committed-first.f32")).unwrap();
        for sample in worker.committed_input_recovery().unwrap().unwrap().samples {
            output.write_all(&sample.to_le_bytes()).unwrap();
        }
        output.sync_all().unwrap();
        worker.acknowledge_committed_input_persisted(4).unwrap();
        let _ = worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 11);
        let raw = worker.committed_input_recovery().unwrap().unwrap();
        assert_eq!((raw.sample_start, raw.samples), (9, &[9.0, 10.0][..]));
        let mut output = std::fs::File::create(temp.path().join("committed-second.f32")).unwrap();
        for sample in raw.samples { output.write_all(&sample.to_le_bytes()).unwrap(); }
        output.sync_all().unwrap();
        worker.acknowledge_committed_input_persisted(9).unwrap();
        let _ = worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 11);
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn capture_highpass_is_shared_by_ring_wav_preview_and_monitor_after_retry_and_drain() {
        use crate::audio::CaptureFilterPolicy;
        use crate::cpal_input::{HostKind, InputConfig, InputStream};
        use crate::dsp::{ChannelHighPassBank, CAPTURE_HIGHPASS_CUTOFF_HZ};
        const RATE: u32 = 8000;
        const WARMUP: usize = 400;
        const LIVE: usize = 16_000;
        const DRAIN: usize = 8_000;
        let config = InputConfig { host: HostKind::Wasapi, device_id: "synthetic".into(), sample_rate: RATE,
            channels: 2, channel_scales_v: vec![1.0; 2], max_callback_frames: 4096, queue_capacity: 8, dyblue: None };
        let policy = CaptureFilterPolicy::new(true, &[1], 0);
        let mut worker = CpalCaptureWorker::open_with_policy(&config, 128, policy, InputStream::synthetic_unstarted).unwrap();
        worker.set_stream_generation(7).unwrap();
        worker.keep_stream_open = true;
        worker.enable_pretrigger(PretriggerOptions { capacity_frames: LIVE, max_packets: 32,
            max_pins: 2, memory_limit_bytes: 1_000_000, max_remembered_requests: 4 }).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let id = worker.engine.request_with_factory((LIVE + DRAIN - WARMUP) as f64 / f64::from(RATE),
            CaptureStart::FreshSource(0.0), vec![0, 1], temp.path().into(), Arc::new(FileFactory), None).unwrap();
        worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();
        let (preview, preview_rx) = live_preview_channel(RATE, &[0, 1]).unwrap();
        worker.attach_live_preview(id, preview);
        let (monitor, mut monitor_rx, _) = live_monitor_channel_with_options(RATE, 2, 0, 0.0, 3000, 0, 0).unwrap();
        assert!(worker.attach_live_monitor(id, monitor));
        let raw: Vec<_> = (0..LIVE + DRAIN).flat_map(|i| {
            let t = std::f64::consts::TAU * i as f64 / f64::from(RATE);
            let sample = (0.3 * (t * 5.0).sin() + 0.2 * (t * 1000.0).sin()) as f32;
            [sample, if i == WARMUP { -0.0 } else { sample }]
        }).collect();
        let mut expected = vec![0.; raw.len()];
        ChannelHighPassBank::new(2, CAPTURE_HIGHPASS_CUTOFF_HZ, f64::from(RATE)).unwrap()
            .process_interleaved_masked_into(&raw, &mut expected, Some(1)).unwrap();
        let bits = |samples: &[f32]| samples.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        let mut events = Vec::new();
        let mut preview_packets = 0;
        for (i, packet) in raw[..2 * LIVE].chunks(8000).enumerate() {
            worker.input.synthetic_push(packet, None);
            if i == 1 {
                worker.inflight_input = worker.input.try_recv();
                assert!(!worker.dispatch_inflight_with(false, |_, _, _, _, block, _| {
                    let start = 2 * block.sample_start as usize;
                    assert!(bits(block.data) == bits(&expected[start..start + block.data.len()]));
                    Err(CaptureInputError { reason: "uncommitted fixture rejection".into(), committed: false })
                }));
                assert!(worker.pending_input_rejected);
                assert_eq!(bits(worker.pending_input.as_ref().unwrap().as_audio_block().data), bits(packet));
            }
            events.extend(worker.pump());
            while let Some(packet) = preview_rx.try_recv() {
                let start = 2 * (WARMUP + packet.start_frame() as usize);
                preview_packets += 1;
                assert!(bits(packet.samples()) == bits(&expected[start..start + packet.samples().len()]), "preview must match one filter pass");
            }
        }
        assert!(preview_packets > 0);
        let ring = &worker.pretrigger.as_ref().unwrap().ring;
        let mut retained = vec![0.; LIVE * 2];
        ring.copy_recovery_snapshot(&ring.recovery_snapshot(), &mut retained).unwrap();
        assert_eq!(bits(&retained), bits(&expected[..2 * LIVE]));
        worker.engine.live_monitor.take().unwrap().1.finish_gracefully();
        let mut monitored = vec![0.; LIVE - WARMUP];
        assert_eq!(monitor_rx.fill_at(&mut monitored, 1, worker.input.stream_clock_origin()), LIVE - WARMUP);
        // Playout applies its own 64-frame EOF fade, after the capture tap.
        let steady = monitored.len() - 64;
        assert!(monitored[..steady].iter().copied().eq(expected[2 * WARMUP..].chunks_exact(2).take(steady).map(|f| f[0])));
        assert_eq!(monitored.last(), Some(&0.0));
        for packet in raw[2 * LIVE..].chunks(8000) { worker.input.synthetic_push(packet, None); }
        assert_eq!(worker.engine.coordinator.next_sample(), LIVE as u64);
        events.extend(worker.shutdown(Duration::from_secs(5)).events);
        assert_eq!(worker.engine.coordinator.next_sample(), (LIVE + DRAIN) as u64);
        let path = events.iter().find_map(|event| match event {
            CaptureEvent::AudioDurable { report, .. } | CaptureEvent::Partial { report, .. } => Some(&report.path),
            _ => None,
        }).expect("completed WAV");
        assert!(bits(&samples_in_wav(path)) == bits(&expected[2 * WARMUP..]), "WAV must include the filtered stopped-source drain");
    }

    #[cfg(windows)]
    #[test]
    fn capture_highpass_exempts_both_vibration_inputs_before_six_lane_projection() {
        use crate::audio::CaptureFilterPolicy;
        use crate::cpal_input::{HostKind, InputConfig, InputStream};
        use crate::dsp::ChannelHighPassBank;

        const RATE: u32 = 8000;
        const HARDWARE: usize = 8;
        const WARMUP: usize = 400;
        const FRAMES: usize = 4000;
        let selected = [7, 3, 6, 2, 1, 0];
        let config = InputConfig {
            host: HostKind::Wasapi, device_id: "synthetic".into(), sample_rate: RATE,
            channels: HARDWARE as u16, channel_scales_v: vec![1.0; HARDWARE],
            max_callback_frames: 4096, queue_capacity: 8, dyblue: None,
        };
        let policy = CaptureFilterPolicy::new(true, &[2, 3], 20_000);
        let mut worker = CpalCaptureWorker::open_with_policy(&config, 128, policy, InputStream::synthetic_unstarted).unwrap();
        worker.keep_stream_open = true;
        let temp = tempfile::tempdir().unwrap();
        let id = worker.engine.request_with_factory((FRAMES - WARMUP) as f64 / f64::from(RATE),
            CaptureStart::FreshSource(0.0), selected.to_vec(), temp.path().into(), Arc::new(FileFactory), None).unwrap();
        worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();
        // CH5 (physical index 4) is intentionally not in the WAV selection.
        let (monitor, mut monitor_rx, _) = live_monitor_channel_with_options(RATE, HARDWARE, 4, 0.0, 1000, 0, 0).unwrap();
        assert!(worker.attach_live_monitor(id, monitor));
        let raw: Vec<_> = (0..FRAMES).flat_map(|frame| {
            std::array::from_fn::<_, HARDWARE, _>(|ch| {
                if frame == WARMUP && (ch == 2 || ch == 3) { -0.0 }
                else { (ch + 1) as f32 * (0.03125 + 0.015625 * (frame % 5) as f32) }
            })
        }).collect();
        let mut expected = vec![0.0; raw.len()];
        // Reference runs a filter on every lane, then restores both raw lanes.
        ChannelHighPassBank::new(HARDWARE, 20.0, f64::from(RATE)).unwrap()
            .process_interleaved_into(&raw, &mut expected).unwrap();
        for (original, filtered) in raw.chunks_exact(HARDWARE).zip(expected.chunks_exact_mut(HARDWARE)) {
            filtered[2..4].copy_from_slice(&original[2..4]);
        }
        let mut events = Vec::new();
        for packet in raw.chunks(1000 * HARDWARE) {
            worker.input.synthetic_push(packet, None);
            events.extend(worker.pump());
            assert_eq!(worker.engine.failure(), None, "full hardware block must fit the filter mask");
        }
        worker.engine.live_monitor.take().unwrap().1.finish_gracefully();
        let mut monitored = vec![0.0; FRAMES - WARMUP - 64];
        assert_eq!(monitor_rx.fill_at(&mut monitored, 1, worker.input.stream_clock_origin()), monitored.len());
        assert!(monitored.iter().copied().eq(expected.chunks_exact(HARDWARE).skip(WARMUP)
            .take(monitored.len()).map(|f| f[4])));
        worker.stop_received_reserved_window();
        events.extend(worker.shutdown(Duration::from_secs(5)).events);
        let path = events.iter().find_map(|event| match event {
            CaptureEvent::AudioDurable { report, .. } => Some(&report.path),
            _ => None,
        }).expect("six-lane recording completed without DSP errors");
        let expected_bits: Vec<_> = expected.chunks_exact(HARDWARE).skip(WARMUP)
            .flat_map(|frame| selected.map(|ch| frame[ch].to_bits())).collect();
        let actual_bits: Vec<_> = samples_in_wav(path).iter().map(|sample| sample.to_bits()).collect();
        assert!(actual_bits == expected_bits, "both vibration lanes must be raw bit-for-bit; acoustic lanes must be filtered");
    }

    #[cfg(windows)]
    #[test]
    fn engine_budget_rejection_keeps_uncommitted_input_out_of_ring() {
        let temp = tempfile::tempdir().unwrap();
        let mut worker = synthetic_pretrigger_worker(64);
        worker.engine.set_history_batch_limit(0).unwrap();
        worker.engine.request(0.01, -1.0, vec![0], temp.path().into()).unwrap();
        for packet in 0..8_u128 {
            worker.input.synthetic_push_with_qpc(&[0.0; 8], Some(0.0),
                1_000_000_000 + packet * 8_000_000, 1_010_000_000 + packet * 8_000_000);
        }
        let _ = worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 56);
        assert_eq!(worker.pretrigger.as_ref().unwrap().ring.retained_range(), Some(0..56));
        assert!(worker.pending_input.is_some());
        assert!(worker.committed_input.is_none());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn capture_highpass_queue_full_keeps_filtered_writer_and_bit_exact_raw_recovery() {
        use crate::audio::CaptureFilterPolicy;
        use crate::dsp::{ChannelHighPassBank, CAPTURE_HIGHPASS_CUTOFF_HZ};
        let policy = CaptureFilterPolicy::new(true, &[], 0);
        let mut worker = synthetic_pretrigger_worker_with_policy(64, policy);
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let id = worker.engine.request_with_factory(0.1, CaptureStart::FreshSource(0.0), vec![0],
            directory.clone(), Arc::new(FileFactory), None).unwrap();
        for _ in 0..6 {
            worker.input.synthetic_push(&[0.25; 8], None);
            worker.pump();
        }
        let (blocked, _receiver) = mpsc::sync_channel(0);
        let writer = std::mem::replace(&mut worker.engine.sessions.get_mut(&id).unwrap().writer, blocked);
        let raw = [0.25, 0.5, -0.0, 0.75, -0.5, 0.125, 0.5, -0.25];
        worker.input.synthetic_push(&raw, None);
        worker.input.synthetic_push(&[-0.0, 0.75], None);
        worker.pump();
        assert!(worker.engine.failure().unwrap().contains("queue full"));
        assert_eq!(worker.engine.coordinator.next_sample(), 56);
        assert!(worker.pending_input.is_none());
        assert_eq!(worker.pretrigger.as_ref().unwrap().ring.retained_range(), Some(0..48));
        let mut expected = [0.; 8];
        ChannelHighPassBank::new(1, CAPTURE_HIGHPASS_CUTOFF_HZ, 1000.0).unwrap()
            .process_interleaved_into(&raw, &mut expected).unwrap();
        let processed = &worker.engine.sessions[&id].live_recovery[0].payload.samples;
        assert_eq!(processed.as_ref(), &expected[2..]);
        let bits = |samples: &[f32]| samples.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(worker.committed_input_recovery().unwrap().unwrap().samples), bits(&raw));
        let (generation, manifest) = raw_test_request(&directory);
        let batch = worker.freeze_reserved_raw_recovery(&generation, [9; 32], &manifest).unwrap().unwrap();
        let committed = batch.block(0).unwrap();
        assert_eq!(committed.engine_commit_state, InputCommitState::Committed);
        assert_eq!(bits(committed.samples), bits(&raw));
        let queued = batch.block(1).unwrap();
        assert_eq!(queued.engine_commit_state, InputCommitState::NotCommitted);
        assert_eq!(bits(queued.samples), bits(&[-0.0, 0.75]));
        worker.engine.sessions.get_mut(&id).unwrap().writer = writer;
    }

    #[cfg(windows)]
    #[test]
    fn committed_engine_error_retains_raw_chunk_without_replay() {
        let mut worker = synthetic_pretrigger_worker(8);
        let id = worker.engine.coordinator.request(0.1, -1.0).unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver); // timing admission fails after the source cursor commits
        worker.engine.sessions.insert(id, Session {
            channels:vec![0], expected_frames:100, writer:sender, received_announced:false,
            pending_finish:None, finish_sent:None, terminal:false, path:None,
            manifest_path:Some("disconnected.capture.json".into()), timing_announced:false,
            recovery_report_pending:false, pending_data:VecDeque::new(), pending_samples:0,
            failed:false, early_finalizing:false, writer_thread:None, writer_joined:false, writer_join_failed:false, history_recovery:None,
            live_recovery:VecDeque::new(), live_recovery_samples:0, durable_through:0,
            stream_generation:Some(7), recovery_identity:None, reserved_handoff:None,
        });
        worker.input.synthetic_push_with_qpc(&[7.0, 8.0], Some(0.0), 1_000_000_000, 1_010_000_000);
        let _ = worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 2);
        assert!(worker.pretrigger.as_ref().unwrap().disabled);
        assert!(worker.pretrigger.as_ref().unwrap().ring.retained_range().is_none());
        assert!(worker.pending_input.is_none());
        let raw = worker.committed_input_recovery().unwrap().unwrap();
        assert_eq!(raw.engine_commit_state, InputCommitState::Committed);
        assert_eq!((raw.sample_start, raw.frames, raw.samples), (0, 2, &[7.0, 8.0][..]));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn dispatch_unwind_preserves_unknown_input_at_every_commit_boundary() {
        let temp = tempfile::tempdir().unwrap();
        for stage in 0..4 {
            let mut worker = synthetic_pretrigger_worker(16);
            let id = worker.engine.coordinator.request(0.1, -1.0).unwrap();
            let (sender, receiver) = mpsc::sync_channel(4);
            worker.engine.sessions.insert(id, Session {
                channels:vec![0], expected_frames:100, writer:sender, received_announced:false,
                pending_finish:None, finish_sent:None, terminal:false, path:None, manifest_path:None,
                timing_announced:false, recovery_report_pending:false, pending_data:VecDeque::new(),
                pending_samples:0, failed:false, early_finalizing:false, writer_thread:None, writer_joined:false, writer_join_failed:false,
                history_recovery:None, live_recovery:VecDeque::new(), live_recovery_samples:0,
                durable_through:0, stream_generation:Some(7), recovery_identity:None, reserved_handoff:None,
            });
            worker.input.synthetic_push_with_qpc(&[1.0, 2.0, 3.0, 4.0], Some(0.0), 1_000_000_000, 1_010_000_000);
            worker.input.synthetic_push_with_qpc(&[5.0, 6.0], Some(0.0), 1_004_000_000, 1_014_000_000);
            worker.inflight_input = worker.input.try_recv();
            assert!(!worker.dispatch_inflight_with(false, |engine, history, stopped, chunk, block, allow| {
                match stage {
                    0 => panic!("before engine commit"),
                    1 => {
                        let lease = engine.history_budget.reserve(4).unwrap();
                        let payload = Arc::new(HistoryPayload { samples:vec![1.0].into_boxed_slice(), _lease:lease });
                        let session = engine.sessions.get_mut(&id).unwrap();
                        session.live_recovery.push_back(RetainedLive { start:0, end:1, payload });
                        session.live_recovery_samples = 1;
                        panic!("after one ledger update before cursor commit");
                    }
                    2 => { engine.accept_inner(block, allow).unwrap(); panic!("after engine commit"); }
                    _ => {
                        CpalCaptureWorker::accept_input_chunk(engine, history, stopped, chunk, block, allow).unwrap();
                        panic!("after ring update");
                    }
                }
            }));
            assert!(worker.inflight_unknown);
            assert!(worker.pretrigger.as_ref().unwrap().disabled);
            assert_eq!(worker.engine.coordinator.next_sample(), if stage < 2 { 0 } else { 4 });
            // A queued writer event must not retire/clear potentially partial
            // ledger state while the input outcome is unknown.
            worker.engine.writer_events_tx.send(WriterEvent::Failed { id, error:WavError {
                path:None, message:"queued writer event".into() }, recovery_report_pending:false }).unwrap();
            let _ = worker.pump();
            let raw = worker.unknown_input_recovery().unwrap().unwrap();
            assert_eq!((raw.sample_start, raw.frames, raw.engine_commit_state, raw.samples),
                (0, 4, InputCommitState::Unknown, &[1.0, 2.0, 3.0, 4.0][..]));
            assert_eq!(raw.stream_generation, Some(7));
            let inventory = worker.recovery_inventory().unwrap();
            assert_eq!(inventory.unknown_input_start, Some(0));
            assert!(!inventory.raw_ready);
            assert!(worker.raw_input_peek().err().unwrap().contains("unknown"));
            assert!(worker.committed_input_recovery().is_err());
            assert!(worker.history_recovery(id).is_err());
            assert!(worker.live_recovery(id).is_err());
            assert!(worker.retire(id).is_err());
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
            let _ = worker.pump();
            assert_eq!(worker.input.queued_blocks(), 1);
            assert_eq!(worker.engine.coordinator.next_sample(), if stage < 2 { 0 } else { 4 });
            assert!(matches!(worker.engine.writer_events_rx.try_recv(), Ok(WriterEvent::Failed { id:current, .. }) if current == id));
            if stage == 1 { assert_eq!(worker.engine.sessions[&id].live_recovery.len(), 1); }
            drop(receiver);
        }
        drop(temp);
    }

    #[cfg(windows)]
    #[test]
    fn drain_unwind_keeps_unknown_block_ahead_of_later_queue() {
        let mut worker = synthetic_pretrigger_worker(16);
        worker.input.synthetic_push_with_qpc(&[1.0, 2.0], Some(0.0), 1_000_000_000, 1_010_000_000);
        worker.input.synthetic_push_with_qpc(&[3.0, 4.0], Some(0.0), 1_002_000_000, 1_012_000_000);
        worker.source_stopped = true;
        worker.source_quiescent = Some(true);
        worker.pending_finalization = Some(SourceFinish::Partial);
        worker.inflight_input = worker.input.try_recv();
        assert!(!worker.dispatch_inflight_with(true, |engine, _, _, _, block, _| {
            engine.accept_inner(block, true).unwrap();
            panic!("drain outcome unknown")
        }));
        worker.finalize_stopped_source(None);
        assert_eq!(worker.engine.coordinator.next_sample(), 2);
        assert_eq!(worker.input.queued_blocks(), 1);
        assert_eq!(worker.unknown_input_recovery().unwrap().unwrap().engine_commit_state, InputCommitState::Unknown);
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn simultaneous_unknown_and_committed_blocks_require_manual_reconciliation() {
        let mut worker = synthetic_pretrigger_worker(16);
        worker.input.synthetic_push_with_qpc(&[1.0, 2.0], Some(0.0), 1_000_000_000, 1_010_000_000);
        worker.input.synthetic_push_with_qpc(&[3.0, 4.0], Some(0.0), 1_002_000_000, 1_012_000_000);
        worker.inflight_input = worker.input.try_recv();
        worker.inflight_unknown = true;
        worker.committed_input = worker.input.try_recv();
        worker.source_stopped = true;
        worker.source_quiescent = Some(true);
        worker.pending_finalization = Some(SourceFinish::Partial);
        assert_eq!(worker.input_inflight_unknown(), None);
        assert!(worker.unknown_input_recovery().is_err());
        assert!(worker.committed_input_recovery().is_err());
        assert!(worker.raw_input_peek().is_err());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn inflight_diagnostic_requires_quiescence_and_never_consumes_queue() {
        let mut worker = synthetic_pretrigger_worker(16);
        assert_eq!(worker.input_inflight_unknown(), None);
        worker.source_stopped = true;
        worker.source_quiescent = Some(false);
        assert_eq!(worker.input_inflight_unknown(), None);
        worker.source_quiescent = Some(true);
        worker.input.synthetic_push_with_qpc(&[1.0, 2.0], Some(0.0), 1_000_000_000, 1_010_000_000);
        worker.input.synthetic_push_with_qpc(&[3.0, 4.0], Some(0.0), 1_002_000_000, 1_012_000_000);
        assert_eq!(worker.input_inflight_unknown(), Some(false));
        assert_eq!(worker.input.queued_blocks(), 2);
        worker.inflight_input = worker.input.try_recv();
        assert_eq!(worker.input_inflight_unknown(), Some(true));
        worker.inflight_unknown = true;
        assert_eq!(worker.input_inflight_unknown(), Some(true));
        assert_eq!(worker.input.queued_blocks(), 1);
        worker.committed_input = worker.inflight_input.take();
        assert_eq!(worker.input_inflight_unknown(), None);
        worker.inflight_unknown = false;
        assert_eq!(worker.input_inflight_unknown(), Some(false));
        worker.inflight_input = worker.input.try_recv();
        assert_eq!(worker.input_inflight_unknown(), None);
    }

    #[cfg(windows)]
    #[test]
    fn jcev_diagnostic_preserves_unknown_inflight_and_ring_evidence() {
        use crate::anchored_wav::AnchoredDirectory;
        use crate::candidate_evidence_adapter::{plan_diagnostic_ring, persist_diagnostic_ring};
        use crate::candidate_evidence_store::{EvidencePresence, EvidenceValue};
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut worker = synthetic_pretrigger_worker(16);
        let request = synthetic_pretrigger_request(&directory, "jcev-unknown", 1_008_500_000, 4);
        let (_prepared, _) = prepare_synthetic_envelope(&mut worker, &request);
        feed_pretrigger(&mut worker, 0, 8, Some(0.0));
        worker.input.synthetic_push_with_qpc(&[8.0, 9.0], Some(0.0), 1_008_000_000, 1_018_000_000);
        worker.inflight_input = worker.input.try_recv();
        worker.inflight_unknown = true;
        worker.source_stopped = true;
        worker.source_quiescent = Some(true);
        let snapshot = worker.prepared_envelope_recovery(&request.manifest.run_id).unwrap().unwrap().ring_snapshot;
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let plan = plan_diagnostic_ring(&worker, &request.manifest.run_id, "unknown-input", identity.clone()).unwrap();
        assert_eq!(plan.descriptor().source.inflight_unknown, EvidenceValue::Included(true));
        assert_eq!(plan.descriptor().presence.ring, EvidencePresence::Unknown);
        assert_eq!(plan.descriptor().ring_packets_presence, EvidencePresence::Unknown);
        assert_eq!(plan.descriptor().ring_packets.len(), 1);
        let file = anchor.create_recovery("JCEV2001.JCR", &identity).unwrap();
        let mut artifact = persist_diagnostic_ring(&worker, plan, file).unwrap();
        let mut bits = Vec::new();
        let verified = artifact.receipt_mut().visit_pages(|_, _, bytes| {
            bits.extend(bytes.chunks_exact(4).map(|value| u32::from_le_bytes(value.try_into().unwrap())));
            Ok(())
        }).unwrap();
        assert_eq!(verified.sample_count(), 8);
        assert_eq!(bits, (0..8).map(|value| (value as f32).to_bits()).collect::<Vec<_>>());
        assert_eq!(worker.unknown_input_recovery().unwrap().unwrap().samples, &[8.0, 9.0]);
        assert_eq!(worker.prepared_envelope_recovery(&request.manifest.run_id).unwrap().unwrap().ring_snapshot, snapshot);

        worker.input.synthetic_push_with_qpc(&[10.0, 11.0], Some(0.0), 1_010_000_000, 1_020_000_000);
        worker.committed_input = worker.input.try_recv();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let plan = plan_diagnostic_ring(&worker, &request.manifest.run_id, "ambiguous-input", anchor.identity().clone()).unwrap();
        assert_eq!(plan.descriptor().source.inflight_unknown, EvidenceValue::Unknown);
        assert_eq!(plan.descriptor().presence.ring, EvidencePresence::Unknown);
        assert_eq!(plan.descriptor().ring_packets_presence, EvidencePresence::Unknown);
    }

    #[cfg(windows)]
    #[test]
    fn source_fault_freezes_ring_before_draining_unowned_audio() {
        use crate::cpal_input::InputFault;
        let mut worker = synthetic_pretrigger_worker(32);
        for sample in 0..9_u128 {
            worker.input.synthetic_push_with_qpc(&[sample as f32], Some(0.0),
                1_000_000_000 + sample * 1_000_000, 1_010_000_000 + sample * 1_000_000);
        }
        assert_eq!(worker.input.fault(), Some(InputFault::QueueFull));
        let _ = worker.pump();
        assert!(worker.pretrigger.as_ref().unwrap().disabled);
        assert!(worker.pretrigger.as_ref().unwrap().ring.retained_range().is_none());
        assert_eq!(worker.engine.coordinator.next_sample(), 1);
        let raw = worker.committed_input_recovery().unwrap().unwrap();
        assert_eq!((raw.sample_start, raw.engine_commit_state, raw.samples),
            (0, InputCommitState::Committed, &[0.0][..]));
        assert!(worker.raw_input_peek().err().unwrap().contains("earlier committed"));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    fn wait_history_writer_stopped(engine: &mut CaptureEngine, id: CaptureId, events: &mut Vec<CaptureEvent>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            events.extend(engine.take_events());
            let session = &engine.sessions[&id];
            if session.terminal && session.writer_thread.is_none() && !session.recovery_report_pending { return; }
            assert!(Instant::now() < deadline, "history writer did not stop");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn persist_live_for_test(engine: &mut CaptureEngine, id: CaptureId, events: &mut Vec<CaptureEvent>) {
        use std::io::Write;
        wait_history_writer_stopped(engine, id, events);
        let recovery = engine.live_recovery(id).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut file = std::fs::File::create(temp.path().join("recovery.bin")).unwrap();
        for sample in recovery.blocks.iter().flat_map(|block| block.samples()) {
            file.write_all(&sample.to_le_bytes()).unwrap();
        }
        file.sync_all().unwrap();
        engine.acknowledge_live_recovery_persisted(id, recovery.blocks.last().unwrap().end).unwrap();
    }

    fn persist_history_for_test(engine: &mut CaptureEngine, id: CaptureId, events: &mut Vec<CaptureEvent>) {
        use std::io::Write;
        wait_history_writer_stopped(engine, id, events);
        let recovery = engine.history_recovery(id).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut file = std::fs::File::create(temp.path().join("history.bin")).unwrap();
        for sample in recovery.samples() { file.write_all(&sample.to_le_bytes()).unwrap(); }
        file.sync_all().unwrap();
        engine.acknowledge_history_recovery_persisted(id).unwrap();
    }

    #[test]
    fn history_seed_and_live_frames_join_without_replaying_old_owner() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(20, 2, 8).unwrap();
        engine.set_stream_generation(7).unwrap();
        let old = engine.request(0.75, 10.0, vec![0], directory.path().into()).unwrap();
        let mut ring = PretriggerRing::new(7, 20, 2, 32, 8, 8, 1_000_000).unwrap();
        let first: Vec<f32> = (0..10).flat_map(|n| [n as f32, n as f32 + 100.0]).collect();
        ring.push(7, 0, &first, None).unwrap();
        engine.accept(block(0, &first, 10.5, 0.5)).unwrap();
        let pin = ring.pin(7, 4..10).unwrap();
        let new = engine.request_history(history_bounds(3, 12), vec![1], directory.path().into(),
            &mut ring, 7, Some(pin)).unwrap();
        assert_eq!(ring.pin_range(pin), Err(RingError::InvalidPin));
        assert_eq!(engine.snapshot(old).unwrap().retained_frames, 9);
        assert_eq!(engine.snapshot(new).unwrap().retained_frames, 6);
        let tail: Vec<f32> = (10..16).flat_map(|n| [n as f32, n as f32 + 100.0]).collect();
        ring.push(7, 10, &tail, None).unwrap();
        engine.accept(block(10, &tail, 10.8, 0.3)).unwrap();
        engine.finish(true);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        let path = |id| events.iter().find_map(|event| match event {
            CaptureEvent::AudioDurable { id: current, report } if *current == id => Some(report.path.clone()), _ => None,
        }).unwrap();
        assert_eq!(samples_in_wav(&path(old)), (1..16).map(|n| n as f32).collect::<Vec<_>>());
        assert_eq!(samples_in_wav(&path(new)), (4..16).map(|n| n as f32 + 100.0).collect::<Vec<_>>());
        assert_eq!(engine.history_batch_bytes(), 0);
    }

    #[test]
    fn history_rejects_unbound_or_different_source_before_handoff() {
        // Both sources have the same format and sample coordinates, but carry
        // different samples. A missing or wrong binding must not let B's
        // history be joined to A's subsequent input.
        for configured_generation in [None, Some(8)] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let mut engine = CaptureEngine::new(20, 2, 8).unwrap();
            if let Some(generation) = configured_generation {
                engine.set_stream_generation(generation).unwrap();
            }
            let existing = engine.request(0.75, 10.0, vec![0], directory.clone()).unwrap();
            let source_a: Vec<f32> = (0..10).flat_map(|n| [n as f32, n as f32 + 100.0]).collect();
            engine.accept(block(0, &source_a, 10.5, 0.5)).unwrap();
            let before = engine.snapshot(existing).unwrap();
            let mut ring = PretriggerRing::new(7, 20, 2, 32, 8, 8, 1_000_000).unwrap();
            let source_b: Vec<f32> = (0..10).flat_map(|n| [n as f32 + 1000.0, n as f32 + 1100.0]).collect();
            ring.push(7, 0, &source_b, None).unwrap();
            let pin = ring.pin(7, 3..7).unwrap();
            let factory = Arc::clone(&engine.factory);

            let error = engine.request_history_inner(history_bounds(2, 4), vec![1], directory.clone(),
                factory, None, &mut ring, 7, Some(pin),
                |_, _| panic!("a different source must not reach writer admission"),
                |_, _| panic!("a different source must not acknowledge its pin"))
                .unwrap_err();
            assert!(error.contains("generation"));

            // Exercise the public journaled entry as well: neither a writer
            // nor its WAV/manifest may be created by a rejected request.
            let manifest = journal_manifest(&directory, "rejected-source", 4);
            let error = engine.request_journaled_history(history_bounds(2, 4), vec![1], directory.clone(),
                manifest.clone(), &mut ring, 7, Some(pin)).unwrap_err();
            assert!(error.contains("generation"));
            assert!(!manifest.wav_path.exists());
            assert!(!directory.join("rejected-source.capture.json").exists());
            assert_eq!(engine.coordinator.next_sample(), 10);
            assert_eq!(engine.coordinator.owner_count(), 1);
            assert_eq!(engine.sessions.len(), 1);
            assert_eq!(engine.snapshot(existing).unwrap(), before);
            assert_eq!(ring.pin_range(pin), Ok(3..7));
            let mut preserved = [0.0; 4];
            ring.copy_projected(pin, &[1], &mut preserved).unwrap();
            assert_eq!(preserved, [1103.0, 1104.0, 1105.0, 1106.0]);
            assert!(engine.set_stream_generation(7).is_err());

            let tail: Vec<f32> = (10..16).flat_map(|n| [n as f32, n as f32 + 100.0]).collect();
            engine.accept(block(10, &tail, 10.8, 0.3)).unwrap();
            engine.finish(true);
            let mut events = Vec::new();
            wait_for_finish(&mut engine, &mut events);
            let path = events.iter().find_map(|event| match event {
                CaptureEvent::AudioDurable { id, report } if *id == existing => Some(&report.path),
                _ => None,
            }).unwrap();
            assert_eq!(samples_in_wav(path), (1..16).map(|n| n as f32).collect::<Vec<_>>());
        }
    }

    #[test]
    fn full_history_announces_received_and_empty_history_waits_for_warmup() {
        let directory = tempfile::tempdir().unwrap();
        let (mut engine, mut ring, _) = history_setup(1);
        let pin = ring.pin(7, 3..7).unwrap();
        let full = engine.request_history(history_bounds(2, 4), vec![0], directory.path().into(),
            &mut ring, 7, Some(pin)).unwrap();
        assert!(engine.take_events().iter().any(|event| matches!(event, CaptureEvent::AudioReceived { id, frames:4 } if *id == full)));
        assert!(engine.snapshot(full).unwrap().complete);
        let future = engine.request_history(history_bounds(10, 3), vec![0], directory.path().into(),
            &mut ring, 7, None).unwrap();
        assert_eq!(engine.snapshot(future).unwrap().retained_frames, 0);
        let tail = [10.0, 11.0, 12.0, 13.0];
        ring.push(7, 10, &tail, None).unwrap();
        engine.accept(block(10, &tail, 10.7, 0.2)).unwrap();
        engine.finish(true);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        let path = |id| events.iter().find_map(|event| match event {
            CaptureEvent::AudioDurable { id: current, report } if *current == id => Some(report.path.clone()), _ => None,
        }).unwrap();
        assert_eq!(samples_in_wav(&path(full)), [3.0, 4.0, 5.0, 6.0]);
        assert_eq!(samples_in_wav(&path(future)), [11.0, 12.0, 13.0]);
    }

    #[test]
    fn journaled_history_persists_unverified_timing_before_audio() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut engine, mut ring, _) = history_setup(2);
        let manifest = journal_manifest(&directory, "history-seed", 4);
        let pin = ring.pin(7, 3..7).unwrap();
        let id = engine.request_journaled_history(history_bounds(2, 4), vec![1], directory.clone(),
            manifest, &mut ring, 7, Some(pin)).unwrap();
        engine.finish(true);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { id: current, .. } if *current == id)));
        assert_eq!(samples_in_wav(&directory.join("history-seed.wav")), [103.0, 104.0, 105.0, 106.0]);
        let journal = ManifestStore::open(&directory.join("history-seed.capture.json")).unwrap();
        let timing = journal.snapshot().timing.unwrap();
        assert_eq!(timing.bounds.timing_quality, crate::audio::TimingQuality::UnverifiedCaptureClock);
        assert!(!timing.approved);
        assert_eq!(journal.snapshot().durable_frames, 4);
    }

    fn candidate_plan(earliest: u64, latest: u64, target: u64) -> CandidateCoverage {
        CandidateCoverage::new(crate::pretrigger_alignment::CandidateRange {
            earliest, latest, sample_rate:20, assumed_errors:None, max_adjacent_error_ns:500_000,
            trigger:crate::pretrigger_ring::GenerationTrigger { generation:7,
                qpc:crate::qpc_alignment::TriggerQpc::new(12, 10_000_000).unwrap() },
        }, target).unwrap()
    }

    #[test]
    fn candidate_history_and_future_frames_are_distinct_from_business_completion() {
        for (earliest, latest, target) in [(2, 4, 2), (6, 8, 5), (10, 12, 4)] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut engine, mut ring, _) = history_setup(2);
            let plan = candidate_plan(earliest, latest, target);
            let bounds = history_bounds(earliest, plan.saved_frames());
            let before = engine.coordinator.next_sample();
            let range = plan.saved_range();
            let pin = if range.start < before { Some(ring.pin(7, range.start..range.end.min(before)).unwrap()) } else { None };
            let manifest = journal_manifest(&directory, "candidate", plan.saved_frames())
                .with_candidate_coverage(&plan, None).unwrap();
            let id = engine.request_envelope_history(bounds, vec![1], directory.clone(), manifest.clone(),
                &plan, &mut ring, 7, pin).unwrap();
            assert!(engine.snapshot(id).is_err());
            let initial = engine.envelope_snapshot(id).unwrap();
            assert_eq!(initial.coverage.business_target_frames, target);
            assert_eq!(initial.coverage.saved_start, range.start);
            assert_eq!(initial.coverage.saved_end, range.end);
            assert_eq!(initial.received_frames, range.end.min(before).saturating_sub(range.start));
            if range.end > before {
                let tail: Vec<f32> = (before..range.end).flat_map(|frame| [frame as f32, frame as f32 + 100.0]).collect();
                engine.accept(block(before, &tail, 11.0, 0.5)).unwrap();
            }
            assert!(engine.envelope_snapshot(id).unwrap().received_envelope);
            engine.finish(true);
            let mut events = Vec::new();
            wait_for_finish(&mut engine, &mut events);
            assert!(events.iter().any(|event| matches!(event, CaptureEvent::EnvelopeReceived { id:current, frames }
                if *current == id && *frames == plan.saved_frames())));
            let report = events.iter().find_map(|event| match event {
                CaptureEvent::EnvelopeDurable { id:current, report, .. } if *current == id => Some(report), _ => None,
            }).expect("candidate envelope durable event");
            assert!(report.envelope_durable && !report.audio_complete);
            assert_eq!(report.published_phase, ManifestPhase::EnvelopeDurable);
            assert_eq!(report.wav.durable_frames, plan.saved_frames());
            assert!(!events.iter().any(|event| matches!(event,
                CaptureEvent::JournaledDurable { id:current, .. } | CaptureEvent::AudioDurable { id:current, .. }
                | CaptureEvent::AudioDurableEarly { id:current, .. } | CaptureEvent::AudioReceived { id:current, .. }
                if *current == id)));
            assert_eq!(samples_in_wav(&manifest.wav_path), range.clone().map(|frame| frame as f32 + 100.0).collect::<Vec<_>>());
            let mut journal = ManifestStore::open(&directory.join("candidate.capture.json")).unwrap();
            assert_eq!(journal.snapshot().phase, ManifestPhase::EnvelopeDurable);
            assert!(!journal.snapshot().audio_complete && journal.snapshot().timing.is_none());
            crate::capture_manifest::verify_recorded_wav_digest(journal.snapshot()).unwrap();
            assert!(journal.commit_metadata(&mut rusqlite::Connection::open_in_memory().unwrap()).is_err());
            assert_eq!(engine.retire_envelope(id).unwrap().coverage.business_target_frames, target);
            let retired_identity = journal_manifest(&directory, "candidate", target);
            let error = engine.request_journaled(target as f64 / 20.0, 11.0, vec![1], directory.clone(), retired_identity).unwrap_err();
            assert!(error.contains("already reserved"));
        }
    }

    #[test]
    fn candidate_mismatch_rejects_before_pin_or_owner_changes() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut engine, mut ring, _) = history_setup(2);
        let plan = candidate_plan(2, 4, 2);
        let manifest = journal_manifest(&directory, "mismatch-envelope", plan.saved_frames())
            .with_candidate_coverage(&plan, None).unwrap();
        let pin = ring.pin(7, 3..7).unwrap();
        let mut wrong_bounds = history_bounds(2, 4);
        wrong_bounds.retained_end -= 1;
        assert!(engine.request_envelope_history(wrong_bounds, vec![1], directory.clone(), manifest.clone(),
            &plan, &mut ring, 7, Some(pin)).is_err());
        assert!(engine.request_envelope_history(history_bounds(2, 4), vec![1], directory.clone(), manifest.clone(),
            &plan, &mut ring, 8, Some(pin)).is_err());
        let mut forged = manifest.clone();
        forged.received_frames = 1;
        assert!(engine.request_envelope_history(history_bounds(2, 4), vec![1], directory.clone(), forged,
            &plan, &mut ring, 7, Some(pin)).is_err());
        assert_eq!(ring.pin_range(pin), Ok(3..7));
        assert!(engine.sessions.is_empty());
        assert_eq!(engine.coordinator.owner_count(), 0);
        assert!(!manifest.wav_path.exists());
    }

    #[test]
    fn journal_wav_suffix_cannot_collide_with_an_existing_manifest_name() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut engine, mut ring, _) = history_setup(2);
        let existing = engine.request_journaled(0.2, 11.0, vec![1], directory.clone(),
            journal_manifest(&directory, "occupied", 4)).unwrap();
        let previous = engine.snapshot(existing).unwrap();
        let mut conflicting = journal_manifest(&directory, "different", 4);
        conflicting.wav_path = directory.join("occupied.capture.json");
        assert!(engine.request_journaled(0.2, 11.0, vec![1], directory.clone(), conflicting).unwrap_err().contains("invalid"));
        let plan = candidate_plan(2, 4, 2);
        let mut conflicting = journal_manifest(&directory, "different-envelope", 4);
        conflicting.wav_path = directory.join("occupied.capture.json");
        let conflicting = conflicting.with_candidate_coverage(&plan, None).unwrap();
        let pin = ring.pin(7, 3..7).unwrap();
        assert!(engine.request_envelope_history(history_bounds(2, 4), vec![1], directory.clone(), conflicting,
            &plan, &mut ring, 7, Some(pin)).unwrap_err().contains("invalid"));
        assert_eq!(ring.pin_range(pin), Ok(3..7));
        assert_eq!(engine.sessions.len(), 1);
        assert_eq!(engine.snapshot(existing).unwrap(), previous);
        assert!(engine.failure().is_none());
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::StoreFailed { .. } | CaptureEvent::SourceFailed { .. })));
    }

    #[cfg(windows)]
    #[test]
    fn direct_engine_rejects_windows_device_names_before_any_owner_or_file() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut engine, mut ring, _) = history_setup(2);
        let plan = candidate_plan(2, 4, 2);
        let pin = ring.pin(7, 3..7).unwrap();
        for name in ["CON.wav", "nul.WAV", "COM¹.wav", "AUX.test.wav"] {
            let mut invalid = journal_manifest(&directory, "invalid", 4);
            invalid.wav_path = directory.join(name);
            assert!(engine.request_journaled(0.2, 11.0, vec![1], directory.clone(), invalid.clone()).unwrap_err().contains("invalid"));
            let invalid = invalid.with_candidate_coverage(&plan, None).unwrap();
            assert!(engine.request_envelope_history(history_bounds(2, 4), vec![1], directory.clone(), invalid,
                &plan, &mut ring, 7, Some(pin)).unwrap_err().contains("invalid"));
        }
        assert_eq!(ring.pin_range(pin), Ok(3..7));
        assert_eq!(engine.coordinator.owner_count(), 0);
        assert!(engine.sessions.is_empty() && engine.journal_identities.is_empty());
        assert!(engine.failure().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn cached_unicode_leaf_uses_windows_ordinal_case_folding() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let other = directory.join("other");
        std::fs::create_dir(&other).unwrap();
        let other = std::fs::canonicalize(other).unwrap();
        let mut engine = CaptureEngine::new(20, 2, 2).unwrap();
        let mut first = journal_manifest(&directory, "first", 4);
        first.wav_path = directory.join("音频É.wav");
        let permit = engine.reserve_journal_identity(&first).unwrap();
        engine.consume_journal_permit(permit, &first).unwrap();
        let mut conflict = journal_manifest(&other, "second", 4);
        conflict.wav_path = other.join("音频é.WAV");
        assert!(matches!(engine.reserve_journal_identity(&conflict), Err(JournalReservationError::Conflict)));
        conflict.wav_path = other.join("音频F.wav");
        let second = engine.reserve_journal_identity(&conflict).unwrap();
        engine.consume_journal_permit(second, &conflict).unwrap();
        assert_eq!(engine.journal_identities.len(), 2);
    }

    #[test]
    fn engine_journal_and_envelope_identities_conflict_before_owner_admission_in_both_directions() {
        for envelope_first in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut engine, mut ring, _) = history_setup(2);
            let plan = candidate_plan(2, 4, 2);
            let envelope = journal_manifest(&directory, "shared-id", 4).with_candidate_coverage(&plan, None).unwrap();
            let ordinary = journal_manifest(&directory, "shared-id", 4);
            if envelope_first {
                let pin = ring.pin(7, 3..7).unwrap();
                let id = engine.request_envelope_history(history_bounds(2, 4), vec![1], directory.clone(), envelope.clone(),
                    &plan, &mut ring, 7, Some(pin)).unwrap();
                let before = engine.envelope_snapshot(id).unwrap();
                let error = engine.request_journaled(0.2, 11.0, vec![1], directory.clone(), ordinary).unwrap_err();
                assert!(error.contains("already reserved"));
                assert_eq!(engine.envelope_snapshot(id).unwrap().received_frames, before.received_frames);
                assert!(engine.failure().is_none());
            } else {
                let id = engine.request_journaled(0.2, 11.0, vec![1], directory.clone(), ordinary).unwrap();
                let before = engine.snapshot(id).unwrap();
                let pin = ring.pin(7, 3..7).unwrap();
                let error = engine.request_envelope_history(history_bounds(2, 4), vec![1], directory.clone(), envelope,
                    &plan, &mut ring, 7, Some(pin)).unwrap_err();
                assert!(error.contains("already reserved"));
                assert_eq!(ring.pin_range(pin), Ok(3..7));
                assert_eq!(engine.snapshot(id).unwrap(), before);
                assert!(engine.failure().is_none());
            }
            assert_eq!(engine.sessions.len(), 1);
            engine.finish(false);
            let mut events = Vec::new();
            wait_for_finish(&mut engine, &mut events);
            assert!(!events.iter().any(|event| matches!(event, CaptureEvent::StoreFailed { .. } | CaptureEvent::SourceFailed { .. })));
        }
    }

    #[test]
    fn single_window_writers_reject_other_manifest_versions_before_admission() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut engine, mut ring, _) = history_setup(2);
        let pin = ring.pin(7, 3..7).unwrap();
        for version in [0, MANIFEST_VERSION + 1, u32::MAX] {
            let mut manifest = journal_manifest(&directory, &format!("unsupported-{version}"), 4);
            manifest.version = version;
            let normal = engine.request_journaled(0.2, 10.0, vec![1], directory.clone(), manifest.clone());
            assert!(normal.unwrap_err().contains("manifest version"));
            let history = engine.request_journaled_history(history_bounds(2, 4), vec![1], directory.clone(),
                manifest.clone(), &mut ring, 7, Some(pin));
            assert!(history.unwrap_err().contains("manifest version"));
            assert!(!manifest.wav_path.exists());
            assert!(!directory.join(format!("unsupported-{version}.capture.json")).exists());
            assert_eq!(engine.coordinator.owner_count(), 0);
            assert!(engine.sessions.is_empty());
            assert_eq!(engine.history_batch_bytes(), 0);
            assert_eq!(ring.pin_range(pin), Ok(3..7));
        }

        // This is a valid v2 envelope, not merely a malformed version field:
        // two candidate business windows need four saved frames in total.
        let plan = crate::candidate_coverage::CandidateCoverage::new(
            crate::pretrigger_alignment::CandidateRange {
                earliest: 2, latest: 4, sample_rate: 20, assumed_errors: None,
                max_adjacent_error_ns: 500_000,
                trigger: crate::pretrigger_ring::GenerationTrigger { generation: 7,
                    qpc: crate::qpc_alignment::TriggerQpc::new(12, 10_000_000).unwrap() },
            }, 2).unwrap();
        let envelope = journal_manifest(&directory, "valid-envelope", 4)
            .with_candidate_coverage(&plan, None).unwrap();
        assert_eq!(envelope.version, crate::capture_manifest::CANDIDATE_MANIFEST_VERSION);
        assert!(engine.request_journaled(0.2, 10.0, vec![1], directory.clone(), envelope.clone())
            .unwrap_err().contains("manifest version"));
        assert!(engine.request_journaled_history(history_bounds(2, 4), vec![1], directory.clone(),
            envelope.clone(), &mut ring, 7, Some(pin)).unwrap_err().contains("manifest version"));
        assert!(!envelope.wav_path.exists());
        assert!(!directory.join("valid-envelope.capture.json").exists());
        assert_eq!(engine.coordinator.owner_count(), 0);
        assert!(engine.sessions.is_empty());
        assert_eq!(ring.pin_range(pin), Ok(3..7));

        // Rejecting a future schema must not consume the historical samples.
        let manifest = journal_manifest(&directory, "still-supported", 4);
        let id = engine.request_journaled_history(history_bounds(2, 4), vec![1], directory.clone(),
            manifest, &mut ring, 7, Some(pin)).unwrap();
        engine.finish(true);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { id: current, .. } if *current == id)));
        assert_eq!(samples_in_wav(&directory.join("still-supported.wav")), [103.0, 104.0, 105.0, 106.0]);
    }

    #[test]
    fn failed_factory_recovery_keeps_preassigned_identity_and_generation() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut engine, mut ring, _) = history_setup(2);
        let manifest = journal_manifest(&directory, "collision-history", 4);
        std::fs::write(&manifest.wav_path, b"existing file").unwrap();
        let pin = ring.pin(7, 3..7).unwrap();
        let id = engine.request_journaled_history(history_bounds(2, 4), vec![1], directory.clone(),
            manifest.clone(), &mut ring, 7, Some(pin)).unwrap();
        engine.finish(false);
        let mut events = Vec::new();
        wait_history_writer_stopped(&mut engine, id, &mut events);
        let recovery = engine.history_recovery(id).unwrap();
        assert_eq!(recovery.metadata.sample_rate, 20);
        assert_eq!(recovery.metadata.stream_generation, Some(7));
        assert_eq!(recovery.metadata.run_id.as_deref(), Some("run-collision-history"));
        assert_eq!(recovery.metadata.audio_data_id.as_deref(), Some("collision-history"));
        assert_eq!(recovery.metadata.planned_wav_path.as_ref(), Some(&manifest.wav_path));
        assert!(recovery.metadata.actual_wav_path.is_none());
        assert_eq!(recovery.metadata.channels, [1]);
        let original = recovery.metadata.manifest_snapshot.as_ref().unwrap();
        assert_eq!(original.config_snapshot, manifest.config_snapshot);
        assert_eq!(original.workorder_snapshot, manifest.workorder_snapshot);
        assert_eq!(original.calibration_snapshot, manifest.calibration_snapshot);
        assert_eq!(recovery.samples(), [103.0, 104.0, 105.0, 106.0]);
        assert_eq!(std::fs::read(&manifest.wav_path).unwrap(), b"existing file");
        let mut file = std::fs::File::create(directory.join("factory-recovery.bin")).unwrap();
        for sample in recovery.samples() { file.write_all(&sample.to_le_bytes()).unwrap(); }
        file.sync_all().unwrap();
        engine.acknowledge_history_recovery_persisted(id).unwrap();
        drop(recovery);
        assert!(engine.settled());
    }

    #[test]
    fn oversized_recovery_manifest_is_rejected_before_owner_or_pin_changes() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut engine, mut ring, _) = history_setup(2);
        let mut manifest = journal_manifest(&directory, "oversized-history", 4);
        manifest.config_snapshot = json!({"oversized": "x".repeat(MAX_RECOVERY_MANIFEST_BYTES + 1)});
        let pin = ring.pin(7, 3..7).unwrap();
        let result = engine.request_journaled_history(history_bounds(2, 4), vec![1], directory,
            manifest, &mut ring, 7, Some(pin));
        assert!(result.unwrap_err().contains("manifest"));
        assert_eq!(engine.coordinator.owner_count(), 0);
        assert_eq!(engine.history_batch_bytes(), 0);
        let mut out = [0.0; 4];
        ring.copy_projected(pin, &[1], &mut out).unwrap();
        assert_eq!(out, [103.0, 104.0, 105.0, 106.0]);
    }

    #[test]
    fn multi_owner_budget_failure_does_not_commit_any_projection() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(20, 1, 4).unwrap();
        engine.set_history_batch_limit(16).unwrap();
        let first = engine.request(1.0, 10.0, vec![0], directory.path().into()).unwrap();
        let second = engine.request(1.0, 10.0, vec![0], directory.path().into()).unwrap();
        let data = [0.0, 1.0, 2.0, 3.0, 4.0];
        let error = engine.accept_with_status(block(0, &data, 10.25, 0.25)).unwrap_err();
        assert!(!error.committed);
        assert!(error.reason.contains("budget"));
        assert_eq!(engine.coordinator.next_sample(), 0);
        assert_eq!(engine.snapshot(first).unwrap().retained_frames, 0);
        assert_eq!(engine.snapshot(second).unwrap().retained_frames, 0);
        assert!(engine.sessions[&first].live_recovery.is_empty());
        assert!(engine.sessions[&second].live_recovery.is_empty());
        assert_eq!(engine.history_batch_bytes(), 0);
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
    }

    fn install_manual_recovery_session(engine: &mut CaptureEngine, id: CaptureId, expected_frames: u64, path: &str) {
        let lease = engine.history_budget.reserve(16).unwrap();
        let mut samples = allocate_history_samples(4).unwrap();
        samples.copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
        let payload = Arc::new(HistoryPayload { samples, _lease: lease });
        let (writer, _) = mpsc::sync_channel(1);
        engine.sessions.insert(id, Session { channels: vec![0], expected_frames, writer,
            received_announced: false, pending_finish: None, finish_sent: Some(FinishMode::Complete), terminal: false,
            path: Some(path.into()), manifest_path: None, timing_announced: true,
            recovery_report_pending: false, pending_data: VecDeque::new(), pending_samples: 0,
            failed: false, early_finalizing: true, writer_thread: None, writer_joined:false, writer_join_failed:false, history_recovery: None,
            live_recovery: VecDeque::from([RetainedLive { start:0, end:4, payload }]),
            live_recovery_samples:4, durable_through:0, stream_generation:None, recovery_identity:None,
            #[cfg(windows)] reserved_handoff:None });
    }

    fn manual_report(path: &str, expected: u64, received: u64, written: u64, durable: u64, outcome: WavOutcome) -> WavReport {
        WavReport { path: path.into(), expected_frames: expected, received_frames: received,
            written_frames: written, durable_frames: durable, header_durable: true, outcome, error: None }
    }

    #[test]
    fn complete_wav_without_envelope_journal_receipt_cannot_release_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let plan = candidate_plan(2, 4, 2);
        let manifest = journal_manifest(&directory, "missing-envelope-receipt", 4)
            .with_candidate_coverage(&plan, None).unwrap();
        let mut engine = CaptureEngine::new(20, 1, 1).unwrap();
        let id = engine.coordinator.request(0.2, 10.0).unwrap();
        engine.coordinator.push_block(block(0, &[0.0; 5], 10.25, 0.25)).unwrap();
        let path = manifest.wav_path.to_str().unwrap().to_owned();
        install_manual_recovery_session(&mut engine, id, 4, &path);
        let session = engine.sessions.get_mut(&id).unwrap();
        session.manifest_path = Some(directory.join("missing-envelope-receipt.capture.json"));
        session.recovery_identity = Some(Arc::new(RecoveryIdentity { run_id:manifest.run_id.clone(),
            audio_data_id:manifest.audio_data_id.clone(), planned_wav_path:manifest.wav_path.clone(), manifest }));
        engine.writer_events_tx.send(WriterEvent::Finished { id,
            report:manual_report(&path, 4, 4, 4, 4, WavOutcome::Complete), envelope:None }).unwrap();
        let events = engine.take_events();
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::EnvelopePartial { id:current, .. } if *current == id)));
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::StoreFailed { id:current, .. } if *current == id)));
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::EnvelopeDurable { id:current, .. }
            | CaptureEvent::JournaledDurable { id:current, .. } if *current == id)));
        assert_eq!(engine.sessions[&id].live_recovery.len(), 1);
        assert_eq!(engine.sessions[&id].durable_through, 0);
        assert!(engine.live_recovery(id).is_err());
        assert!(engine.acknowledge_live_recovery_persisted(id, 4).is_err());
    }

    #[test]
    fn overreported_progress_and_final_never_release_recovery() {
        for final_report in [false, true] {
            let mut engine = CaptureEngine::new(20, 1, 1).unwrap();
            let id = engine.coordinator.request(0.4, 10.0).unwrap();
            engine.coordinator.push_block(block(0, &[0.0; 5], 10.25, 0.25)).unwrap();
            assert_eq!(engine.coordinator.snapshot(id).unwrap().retained_frames, 4);
            install_manual_recovery_session(&mut engine, id, 8, "overreported.wav");
            let report = manual_report("overreported.wav", 8, 5, 5, 5,
                if final_report { WavOutcome::Partial } else { WavOutcome::Recording });
            if final_report { engine.writer_events_tx.send(WriterEvent::Finished { id, report, envelope:None }).unwrap(); }
            else { engine.writer_events_tx.send(WriterEvent::DurableProgress { id, report }).unwrap(); }
            let events = engine.take_events();
            assert!(engine.failure().is_some());
            assert!(events.iter().any(|event| matches!(event, CaptureEvent::StoreFailed { id: current, .. } if *current == id)));
            assert_eq!(engine.sessions[&id].live_recovery.len(), 1);
            assert_eq!(engine.sessions[&id].durable_through, 0);
            assert!(!events.iter().any(|event| matches!(event, CaptureEvent::AudioDurable { id: current, .. } | CaptureEvent::AudioDurableEarly { id: current, .. } if *current == id)));
        }
    }

    #[test]
    fn failed_early_session_cannot_become_complete_but_other_completed_session_remains_complete() {
        let mut engine = CaptureEngine::new(20, 1, 1).unwrap();
        let first = engine.coordinator.request(0.2, 10.0).unwrap();
        let failed = engine.coordinator.request(0.2, 10.0).unwrap();
        engine.coordinator.push_block(block(0, &[0.0; 5], 10.25, 0.25)).unwrap();
        install_manual_recovery_session(&mut engine, first, 4, "first.wav");
        install_manual_recovery_session(&mut engine, failed, 4, "failed.wav");
        engine.writer_events_tx.send(WriterEvent::Finished { id:first,
            report:manual_report("first.wav", 4, 4, 4, 4, WavOutcome::Complete), envelope:None }).unwrap();
        let first_events = engine.take_events();
        assert!(first_events.iter().any(|event| matches!(event, CaptureEvent::AudioDurableEarly { id, .. } if *id == first)));
        assert!(engine.sessions[&first].live_recovery.is_empty());
        engine.writer_events_tx.send(WriterEvent::DurableProgress { id:failed,
            report:manual_report("failed.wav", 4, 4, 3, 4, WavOutcome::Recording) }).unwrap();
        engine.writer_events_tx.send(WriterEvent::Finished { id:failed,
            report:manual_report("failed.wav", 4, 4, 4, 4, WavOutcome::Complete), envelope:None }).unwrap();
        let events = engine.take_events();
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::Partial { id, .. } if *id == failed)));
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::AudioDurable { id, .. } | CaptureEvent::AudioDurableEarly { id, .. } if *id == failed)));
        assert_eq!(engine.sessions[&failed].live_recovery.len(), 1);
        assert_eq!(engine.sessions[&failed].durable_through, 0);
    }

    #[test]
    fn incomplete_or_unrequested_complete_report_is_never_success() {
        for missing_finish in [false, true] {
            let mut engine = CaptureEngine::new(20, 1, 1).unwrap();
            let id = engine.coordinator.request(if missing_finish { 0.2 } else { 0.4 }, 10.0).unwrap();
            engine.coordinator.push_block(block(0, &[0.0; 5], 10.25, 0.25)).unwrap();
            let expected = if missing_finish { 4 } else { 8 };
            install_manual_recovery_session(&mut engine, id, expected, "incomplete.wav");
            if missing_finish { engine.sessions.get_mut(&id).unwrap().finish_sent = None; }
            engine.writer_events_tx.send(WriterEvent::Finished { id,
                report: manual_report("incomplete.wav", expected, 4, 4, 4, WavOutcome::Complete), envelope:None }).unwrap();
            let events = engine.take_events();
            assert!(events.iter().any(|event| matches!(event, CaptureEvent::Partial { id: current, .. } if *current == id)));
            assert!(!events.iter().any(|event| matches!(event, CaptureEvent::AudioDurable { id: current, .. } | CaptureEvent::AudioDurableEarly { id: current, .. } if *current == id)));
            assert!(engine.failure().is_some());
            assert_eq!(engine.sessions[&id].live_recovery.len(), 1);
        }
    }

    #[test]
    fn failed_writer_keeps_queued_pending_and_failed_live_blocks_for_recovery() {
        use std::io::Write;
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered, observed) = mpsc::channel();
        let factory: Arc<dyn SinkFactory> = Arc::new(FakeFactory {
            fail_append: true, gate: Some(gate.clone()), entered: Mutex::new(Some(entered)),
        });
        let mut engine = CaptureEngine::with_factory(20, 1, 1, factory).unwrap();
        let id = engine.request(1.0, 10.0, vec![0], ".".into()).unwrap();
        engine.accept(block(0, &[0.0, 1.0, 2.0, 3.0, 4.0], 10.25, 0.25)).unwrap();
        observed.recv_timeout(Duration::from_secs(2)).unwrap();
        engine.accept(block(5, &[5.0, 6.0, 7.0, 8.0], 10.45, 0.20)).unwrap();
        let error = engine.accept_with_status(block(9, &[9.0, 10.0, 11.0, 12.0], 10.65, 0.20)).unwrap_err();
        assert!(error.committed);
        engine.finish(false);
        {
            let (lock, wake) = &*gate;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
        let mut events = Vec::new();
        wait_history_writer_stopped(&mut engine, id, &mut events);
        assert!(!engine.settled());
        let recovery = engine.live_recovery(id).unwrap();
        assert_eq!(recovery.metadata.durable_frames, 0);
        assert_eq!(recovery.blocks.iter().map(|b| (b.start, b.end)).collect::<Vec<_>>(), vec![(0,4),(4,8),(8,12)]);
        assert_eq!(recovery.blocks.iter().flat_map(|b| b.samples().iter().copied()).collect::<Vec<_>>(),
            (1..13).map(|n| n as f32).collect::<Vec<_>>());
        let temp = tempfile::tempdir().unwrap();
        let mut file = std::fs::File::create(temp.path().join("live-recovery.bin")).unwrap();
        for value in recovery.blocks.iter().flat_map(|block| block.samples()) { file.write_all(&value.to_le_bytes()).unwrap(); }
        file.sync_all().unwrap();
        engine.acknowledge_live_recovery_persisted(id, recovery.blocks.last().unwrap().end).unwrap();
        drop(recovery);
        assert!(engine.settled());
    }

    #[test]
    fn live_recovery_ack_never_clears_blocks_added_after_snapshot() {
        let factory = Arc::new(FakeFactory { fail_append: true, gate: None, entered: Mutex::new(None) });
        let mut engine = CaptureEngine::with_factory(20, 1, 4, factory).unwrap();
        let id = engine.request(1.0, 10.0, vec![0], ".".into()).unwrap();
        engine.accept(block(0, &[0.0, 1.0, 2.0, 3.0, 4.0], 10.25, 0.25)).unwrap();
        let mut events = Vec::new();
        wait_history_writer_stopped(&mut engine, id, &mut events);
        engine.source_quiescent_for_recovery = true;
        let first = engine.live_recovery(id).unwrap();
        assert_eq!(first.blocks.iter().map(|b| (b.start, b.end)).collect::<Vec<_>>(), [(0, 4)]);
        engine.accept_partial(block(5, &[5.0, 6.0, 7.0, 8.0], 10.45, 0.20)).unwrap();
        assert!(engine.acknowledge_live_recovery_persisted(id, 5).is_err());
        engine.acknowledge_live_recovery_persisted(id, 4).unwrap();
        drop(first);
        let second = engine.live_recovery(id).unwrap();
        assert_eq!(second.blocks.iter().map(|b| (b.start, b.end)).collect::<Vec<_>>(), [(4, 8)]);
        assert_eq!(second.blocks[0].samples(), [5.0, 6.0, 7.0, 8.0]);
        engine.finish(false);
        engine.acknowledge_live_recovery_persisted(id, 8).unwrap();
        drop(second);
        assert!(engine.settled());
    }

    #[cfg(windows)]
    #[test]
    fn uncommitted_input_chunk_stays_owned_until_raw_recovery_is_acknowledged() {
        use crate::cpal_input::{HostKind, InputConfig, InputStream};
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let config = InputConfig { host: HostKind::Wasapi, device_id:"synthetic".into(), sample_rate:20,
            channels:1, channel_scales_v: vec![1.0; 1], max_callback_frames:5, queue_capacity:4, dyblue:None };
        let input = InputStream::synthetic(&config).unwrap();
        input.synthetic_push(&[0.0, 1.0, 2.0, 3.0, 4.0], Some(0.25));
        input.synthetic_push(&[5.0, 6.0, 7.0, 8.0], Some(0.20));
        let mut engine = CaptureEngine::new(20, 1, 4).unwrap();
        engine.set_history_batch_limit(0).unwrap();
        engine.set_stream_generation(7).unwrap();
        let id = engine.request(1.0, -1.0, vec![0], directory.path().into()).unwrap();
        let mut worker = CpalCaptureWorker {
            input_filter: None,
            input, engine, timeout: Duration::from_secs(2), stop_timeout: Duration::from_millis(10),
            source_stopped: false, priority_warning_sent: false, source_quiescent: None,
            pending_finalization: None, host: HostKind::Wasapi, started: true, keep_stream_open: false,
            pending_input: None, pending_input_rejected: false, inflight_input: None, inflight_unknown: false, committed_input: None, raw_diversion: false, first_unprojected_sample: None, pretrigger: None, raw_recovery_batch: None, unknown_retirement: None,
            #[cfg(all(debug_assertions, feature = "capture-test-faults"))] test_uncommitted_failure_frame: None,
        };
        let _ = worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 0);
        assert_eq!(worker.source_recovery_status().pending_start, Some(0));
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        let inventory = worker.recovery_inventory().unwrap();
        assert!(inventory.raw_ready);
        assert!(inventory.finalization_pending);
        assert_eq!(inventory.sessions[0].capture_id, id);
        assert_eq!(inventory.sessions[0].history, RecoveryAvailability::Absent);
        assert_eq!(inventory.sessions[0].live, RecoveryAvailability::Absent);
        let raw = worker.raw_input_recovery().unwrap().unwrap();
        assert_eq!((raw.sample_start, raw.frames, raw.stream_generation), (0, 5, Some(7)));
        assert_eq!(raw.samples, [0.0, 1.0, 2.0, 3.0, 4.0]);
        assert!(raw.callback_monotonic_seconds.is_finite());
        assert_eq!(raw.capture_delay_seconds, Some(0.25));
        assert!(!raw.capture_clock_verified);
        let mut first = std::fs::File::create(directory.path().join("raw-0.bin")).unwrap();
        for sample in raw.samples { first.write_all(&sample.to_le_bytes()).unwrap(); }
        first.sync_all().unwrap();
        let metadata = worker.raw_input_recovery_metadata().unwrap();
        assert_eq!(metadata[0].0, id);
        assert_eq!(metadata[0].1.stream_generation, Some(7));
        assert_eq!(metadata[0].1.bounds, None);
        assert_eq!(metadata[0].1.requested_monotonic_seconds, Some(-1.0));
        assert_eq!(metadata[0].1.warmup_frames, Some(1));
        assert_eq!(metadata[0].1.target_frames, Some(20));
        assert_eq!(metadata[0].1.channels, [0]);
        assert!(worker.acknowledge_raw_input_persisted(1).is_err());
        assert_eq!(worker.source_recovery_status().pending_start, Some(0));
        worker.acknowledge_raw_input_persisted(0).unwrap();
        let _ = worker.pump();
        let next = worker.raw_input_recovery().unwrap().unwrap();
        assert_eq!((next.sample_start, next.frames), (5, 4));
        assert_eq!(next.samples, [5.0, 6.0, 7.0, 8.0]);
        let mut second = std::fs::File::create(directory.path().join("raw-5.bin")).unwrap();
        for sample in next.samples { second.write_all(&sample.to_le_bytes()).unwrap(); }
        second.sync_all().unwrap();
        worker.acknowledge_raw_input_persisted(5).unwrap();
        let _ = worker.pump();
        assert_eq!(worker.source_recovery_status().first_unprojected_sample, Some(0));
        assert!(worker.shutdown(Duration::from_secs(2)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn software_queue_full_exposes_first_unaccepted_boundary_after_quiescence() {
        use crate::cpal_input::{HostKind, InputConfig, InputFault, InputStream};
        let config = InputConfig { host: HostKind::Wasapi, device_id:"synthetic".into(), sample_rate:20,
            channels:1, channel_scales_v: vec![1.0; 1], max_callback_frames:1, queue_capacity:2, dyblue:None };
        let input = InputStream::synthetic(&config).unwrap();
        input.synthetic_push(&[1.0], None);
        input.synthetic_push(&[2.0], None);
        input.synthetic_push(&[3.0], None);
        assert_eq!(input.fault(), Some(InputFault::QueueFull));
        let engine = CaptureEngine::new(20, 1, 4).unwrap();
        let mut worker = CpalCaptureWorker {
            input_filter: None,
            input, engine, timeout: Duration::from_secs(2), stop_timeout: Duration::from_millis(10),
            source_stopped: false, priority_warning_sent: false, source_quiescent: None,
            pending_finalization: None, host: HostKind::Wasapi, started: true, keep_stream_open: false,
            pending_input: None, pending_input_rejected: false, inflight_input: None, inflight_unknown: false, committed_input: None, raw_diversion: false, first_unprojected_sample: None, pretrigger: None, raw_recovery_batch: None, unknown_retirement: None,
            #[cfg(all(debug_assertions, feature = "capture-test-faults"))] test_uncommitted_failure_frame: None,
        };
        assert_eq!(worker.source_recovery_status().first_software_rejected_sample, None);
        let _ = worker.pump();
        assert_eq!(worker.source_recovery_status().first_software_rejected_sample, Some(2));
        assert_eq!(worker.engine.coordinator.next_sample(), 2);
        assert!(worker.engine.failure().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn software_rejection_boundary_does_not_claim_native_loss_boundary() {
        use crate::cpal_input::InputFault;
        let status = source_recovery_status(Some(true), None, None, Some(InputFault::QueueFull), 0x1, 123);
        assert_eq!(status.first_software_rejected_sample, Some(123));
        assert_eq!(status.backend_faults, 0x1);
        assert_eq!(status.input_fault, Some(InputFault::QueueFull));
        // A simultaneous backend fault remains independently visible; the
        // software boundary is not reported as the first physical loss.
        let before_fence = source_recovery_status(Some(false), None, None, Some(InputFault::QueueFull), 0x1, 123);
        assert_eq!(before_fence.first_software_rejected_sample, None);
    }

    #[cfg(windows)]
    #[test]
    fn failed_writer_cannot_retire_owner_while_raw_input_is_pending() {
        use crate::cpal_input::{HostKind, InputConfig, InputStream};
        let temp = tempfile::tempdir().unwrap();
        let config = InputConfig { host: HostKind::Wasapi, device_id:"synthetic".into(), sample_rate:20,
            channels:1, channel_scales_v: vec![1.0; 1], max_callback_frames:5, queue_capacity:4, dyblue:None };
        let input = InputStream::synthetic(&config).unwrap();
        input.synthetic_push(&[0.0, 1.0, 2.0, 3.0, 4.0], Some(0.25));
        let mut engine = CaptureEngine::with_factory(20, 1, 4, Arc::new(SeedFailureFactory(SeedFailure::Factory))).unwrap();
        engine.set_history_batch_limit(0).unwrap();
        let id = engine.request(1.0, -1.0, vec![0], temp.path().into()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !engine.sessions[&id].terminal {
            engine.poll_writers();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        let mut worker = CpalCaptureWorker {
            input_filter: None,
            input, engine, timeout: Duration::from_secs(2), stop_timeout: Duration::from_millis(10),
            source_stopped: false, priority_warning_sent: false, source_quiescent: None,
            pending_finalization: None, host: HostKind::Wasapi, started: true, keep_stream_open: false,
            pending_input: None, pending_input_rejected: false, inflight_input: None, inflight_unknown: false, committed_input: None, raw_diversion: false, first_unprojected_sample: None, pretrigger: None, raw_recovery_batch: None, unknown_retirement: None,
            #[cfg(all(debug_assertions, feature = "capture-test-faults"))] test_uncommitted_failure_frame: None,
        };
        let _ = worker.pump();
        assert_eq!(worker.source_recovery_status().pending_start, Some(0));
        assert!(worker.retire(id).unwrap_err().contains("source input"));
        assert_eq!(worker.engine.coordinator.owner_count(), 1);
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        let raw = worker.raw_input_recovery().unwrap().unwrap();
        assert_eq!(raw.samples, [0.0, 1.0, 2.0, 3.0, 4.0]);
    }

    #[cfg(windows)]
    #[test]
    fn zero_timeout_does_not_drain_large_source_queue_and_retry_is_bounded() {
        use crate::cpal_input::{HostKind, InputConfig, InputStream};
        let config = InputConfig { host: HostKind::Wasapi, device_id:"synthetic".into(), sample_rate:20,
            channels:1, channel_scales_v: vec![1.0; 1], max_callback_frames:1, queue_capacity:128, dyblue:None };
        let input = InputStream::synthetic(&config).unwrap();
        for sample in 0..120 { input.synthetic_push(&[sample as f32], None); }
        let engine = CaptureEngine::new(20, 1, 4).unwrap();
        let mut worker = CpalCaptureWorker {
            input_filter: None,
            input, engine, timeout: Duration::from_secs(2), stop_timeout: Duration::from_millis(10),
            source_stopped: true, priority_warning_sent: false, source_quiescent: Some(true),
            pending_finalization: Some(SourceFinish::Partial), host: HostKind::Wasapi, started: true, keep_stream_open: false,
            pending_input: None, pending_input_rejected: false, inflight_input: None, inflight_unknown: false, committed_input: None, raw_diversion: false, first_unprojected_sample: None, pretrigger: None, raw_recovery_batch: None, unknown_retirement: None,
            #[cfg(all(debug_assertions, feature = "capture-test-faults"))] test_uncommitted_failure_frame: None,
        };
        let report = worker.shutdown(Duration::ZERO);
        assert!(!report.writers_settled);
        assert_eq!(worker.engine.coordinator.next_sample(), 0);
        let _ = worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 64);
        assert!(!worker.settled());
        assert!(worker.shutdown(Duration::from_secs(2)).writers_settled);
        assert_eq!(worker.engine.coordinator.next_sample(), 120);
    }

    #[cfg(windows)]
    #[test]
    fn raw_peek_does_not_divert_or_prevent_normal_drain() {
        use crate::cpal_input::{HostKind, InputConfig, InputStream};
        let config = InputConfig { host: HostKind::Wasapi, device_id:"synthetic".into(), sample_rate:20,
            channels:1, channel_scales_v: vec![1.0; 1], max_callback_frames:2, queue_capacity:4, dyblue:None };
        let input = InputStream::synthetic(&config).unwrap();
        input.synthetic_push(&[1.0, 2.0], None);
        let engine = CaptureEngine::new(20, 1, 4).unwrap();
        let mut worker = CpalCaptureWorker {
            input_filter: None,
            input, engine, timeout: Duration::from_secs(2), stop_timeout: Duration::from_millis(10),
            source_stopped: true, priority_warning_sent: false, source_quiescent: Some(true),
            pending_finalization: Some(SourceFinish::Partial), host: HostKind::Wasapi, started: true, keep_stream_open: false,
            pending_input: None, pending_input_rejected: false, inflight_input: None, inflight_unknown: false, committed_input: None, raw_diversion: false, first_unprojected_sample: None, pretrigger: None, raw_recovery_batch: None, unknown_retirement: None,
            #[cfg(all(debug_assertions, feature = "capture-test-faults"))] test_uncommitted_failure_frame: None,
        };
        let raw = worker.raw_input_peek().unwrap().unwrap();
        assert_eq!((raw.sample_start, raw.samples), (0, &[1.0, 2.0][..]));
        assert!(!worker.raw_diversion);
        assert_eq!(worker.source_recovery_status().first_unprojected_sample, None);
        let _ = worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 2);
        assert!(worker.pending_input.is_none());
        assert!(worker.shutdown(Duration::from_secs(2)).writers_settled);
    }

    #[test]
    fn failed_atomic_admission_keeps_pin_and_frees_budget() {
        for disconnected in [false, true] {
            let (mut engine, mut ring, _) = history_setup(1);
            let pin = ring.pin(7, 4..10).unwrap();
            let factory = Arc::clone(&engine.factory);
            let result = engine.request_history_inner(history_bounds(3, 12), vec![0], ".".into(), factory,
                None, &mut ring, 7, Some(pin), |_, command| {
                    Err(if disconnected { TrySendError::Disconnected(command) } else { TrySendError::Full(command) })
                }, acknowledge_history_pin);
            assert!(result.is_err());
            assert_eq!(engine.coordinator.owner_count(), 0);
            assert_eq!(engine.history_batch_bytes(), 0);
            assert_eq!(ring.pin_range(pin), Ok(4..10));
            let mut recovery = [0.0; 6];
            ring.copy_projected(pin, &[0], &mut recovery).unwrap();
            assert_eq!(recovery, [4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        }
    }

    #[test]
    fn admission_panic_after_send_faults_and_never_resends() {
        let directory = tempfile::tempdir().unwrap();
        let (mut engine, mut ring, _) = history_setup(1);
        let pin = ring.pin(7, 4..10).unwrap();
        let factory = Arc::clone(&engine.factory);
        let id = engine.request_history_inner(history_bounds(3, 12), vec![0], directory.path().into(), factory,
            None, &mut ring, 7, Some(pin), |sender, command| {
                assert!(sender.try_send(command).is_ok());
                panic!("after atomic queue admission")
            }, acknowledge_history_pin).unwrap();
        assert!(engine.failure().unwrap().contains("outcome is unknown"));
        assert_eq!(ring.pin_range(pin), Ok(4..10));
        engine.finish(false);
        let mut events = Vec::new();
        persist_history_for_test(&mut engine, id, &mut events);
        wait_for_finish(&mut engine, &mut events);
        let report = events.iter().find_map(|event| match event {
            CaptureEvent::Partial { id: current, report } if *current == id => Some(report), _ => None,
        }).unwrap();
        assert_eq!(samples_in_wav(&report.path), [4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::AudioDurable { id: current, .. } if *current == id)));
        assert_eq!(engine.history_batch_bytes(), 0);
    }

    #[test]
    fn accepted_seed_with_failed_pin_ack_is_partial_and_never_resent() {
        let directory = tempfile::tempdir().unwrap();
        let (mut engine, mut ring, _) = history_setup(1);
        let pin = ring.pin(7, 4..10).unwrap();
        let factory = Arc::clone(&engine.factory);
        let id = engine.request_history_inner(history_bounds(3, 12), vec![0], directory.path().into(), factory,
            None, &mut ring, 7, Some(pin), |sender, command| sender.try_send(command),
            |_, _| Err("injected acknowledgement failure".into())).unwrap();
        assert!(engine.failure().unwrap().contains("acknowledgement failed"));
        assert_eq!(ring.pin_range(pin), Ok(4..10));
        engine.finish(false);
        let mut events = Vec::new();
        persist_history_for_test(&mut engine, id, &mut events);
        wait_for_finish(&mut engine, &mut events);
        let report = events.iter().find_map(|event| match event {
            CaptureEvent::Partial { id: current, report } if *current == id => Some(report), _ => None,
        }).unwrap();
        assert_eq!(samples_in_wav(&report.path), [4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        assert_eq!(engine.history_batch_bytes(), 0);
    }

    fn wait_for_finish(engine: &mut CaptureEngine, events: &mut Vec<CaptureEvent>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            events.extend(engine.take_events());
            if engine.settled() {
                events.extend(engine.take_events());
                break;
            }
            assert!(Instant::now() < deadline, "writer did not finalize");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(windows)]
    fn wait_for_reserved_finalizer(engine: &mut CaptureEngine, id: CaptureId,
        events: &mut Vec<CaptureEvent>) -> crate::journaled_wav::ReservedCaptureFinalizer {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            events.extend(engine.take_events());
            if engine.sessions.get(&id).is_some_and(|session|
                session.terminal && session.writer_thread.is_none() && !session.recovery_report_pending) {
                assert!(!engine.settled(), "unclaimed reserved owner must prevent settlement");
                let report = engine.shutdown(Duration::ZERO);
                assert!(!report.writers_settled);
                events.extend(report.events);
                assert!(engine.retire(id).unwrap_err().contains("finalizer"));
                return engine.take_reserved_finalizer(id).unwrap().expect("terminal owner must be held");
            }
            assert!(Instant::now() < deadline, "reserved writer did not hand off");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn samples_in_wav(path: &Path) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        bytes[58..]
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect()
    }

    fn journal_manifest(directory: &Path, id: &str, frames: u64) -> CaptureManifest {
        CaptureManifest::new(
            format!("run-{id}"), id.into(), directory.join(format!("{id}.wav")),
            20, vec![1], frames,
            LegacyMetadata { product_model:"model".into(), record_date:"2026-11-16T19:00:00+08:00".into(),
                barcode:None, analyse_config:None },
            json!({"config":"frozen"}), json!({}), json!({}),
        ).unwrap()
    }

    #[cfg(windows)]
    const MANUAL_TEST_REQUEST: &str = "manual-test-request";

    #[cfg(windows)]
    type SyntheticFreshCapture = (CpalCaptureWorker, crate::capture_registry_v2::ReservationV2,
        PreparedReservedCapture, crate::capture_registry_v2::CaptureRegistryV2);

    #[cfg(windows)]
    fn synthetic_fresh_reserved_worker(directory: &Path, host: crate::cpal_input::HostKind, generation_request: &str)
        -> SyntheticFreshCapture {
        synthetic_fresh_worker_for_window(directory, host, generation_request, 4, 8, 16, &[1, 0])
    }

    #[cfg(windows)]
    fn synthetic_fresh_worker_for_window(
        directory: &Path, host: crate::cpal_input::HostKind, generation_request: &str,
        target_frames: u64, block_frames: usize, writer_capacity: usize,
        source_channels: &[u16],
    ) -> SyntheticFreshCapture {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use crate::cpal_input::{InputConfig, InputStream};
        use crate::stream_generation_registry::{GenerationReserveOutcome, StreamGenerationRegistry};

        let config = InputConfig {
            host, device_id: "synthetic".into(), sample_rate: 1000, channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: block_frames, queue_capacity: 8, dyblue: None,
        };
        let input = InputStream::synthetic_unstarted(&config).unwrap();
        let engine = CaptureEngine::new(1000, 2, writer_capacity).unwrap();
        let mut worker = CpalCaptureWorker {
            input_filter: None,
            input, engine, timeout: Duration::from_secs(2), stop_timeout: Duration::from_millis(10),
            source_stopped: false, priority_warning_sent: false, source_quiescent: None,
            pending_finalization: None, host, started: false, keep_stream_open: false,
            pending_input: None, pending_input_rejected: false, inflight_input: None, inflight_unknown: false, committed_input: None,
            raw_diversion: false, first_unprojected_sample: None, pretrigger: None, raw_recovery_batch: None,
            unknown_retirement: None,
            #[cfg(all(debug_assertions, feature = "capture-test-faults"))] test_uncommitted_failure_frame: None,
        };
        let db_path = directory.join("manual.db");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT UNIQUE NOT NULL,product_model TEXT NOT NULL,sample_rate INTEGER NOT NULL,record_date TEXT NOT NULL,labels TEXT,label_source TEXT,barcode TEXT,analyse_config TEXT,config_content TEXT)").unwrap();
        drop(db);
        let mut generations = StreamGenerationRegistry::open(&db_path).unwrap();
        let GenerationReserveOutcome::New(generation) = generations.reserve(generation_request).unwrap() else {
            panic!("a new source must reserve a new generation");
        };
        worker.set_stream_generation(generation.into_generation().get()).unwrap();
        drop(generations);
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let manifest = CaptureManifest::new(
            "manual-run".into(), "manual-audio".into(), directory.join("FRESH001.WAV"),
            1_000, source_channels.to_vec(), target_frames,
            LegacyMetadata { product_model: "test".into(), record_date: "2026-11-20".into(),
                barcode: None, analyse_config: None },
            json!({}), json!({}), json!({}),
        ).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve(MANUAL_TEST_REQUEST, &serde_json::to_vec(&manifest).unwrap()).unwrap() else {
            panic!("a fresh writer requires a one-use reservation");
        };
        let reservation = permit.reservation().clone();
        let writer = PreparedReservedCapture::create(worker.reserved_capture_owner().unwrap(), permit).unwrap();
        (worker, reservation, writer, registry)
    }

    #[cfg(windows)]
    fn finish_synthetic_fresh_worker(worker: &mut CpalCaptureWorker, id: CaptureId)
        -> crate::journaled_wav::ReservedCaptureFinalizer {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let stop = worker.shutdown(Duration::from_millis(10));
            assert_eq!(stop.source_quiescent, Some(true));
            if let Some(owner) = worker.take_reserved_finalizer(id).unwrap() {
                assert!(worker.shutdown(Duration::ZERO).writers_settled);
                return owner;
            }
            assert!(Instant::now() < deadline, "fresh-source writer did not finish");
        }
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    #[test]
    fn unknown_projection_snapshot_preserves_original_blocks_without_acknowledgement() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST,
            100, 8, 16, &[1, 0],
        );
        let mut generations = crate::stream_generation_registry::StreamGenerationRegistry::open(&directory.join("manual.db")).unwrap();
        let crate::stream_generation_registry::GenerationReserveOutcome::ExistingNeedsInspection(generation) =
            generations.reserve(MANUAL_TEST_REQUEST).unwrap() else { panic!("synthetic generation should already exist") };
        drop(generations);
        let fingerprint = reservation.fingerprint().unwrap();
        worker.set_test_unknown_failure_frame(64).unwrap();
        assert!(worker.set_test_uncommitted_failure_frame(72).is_err());
        assert!(worker.set_test_mixed_admission_failure_frame(72).is_err());
        let id = worker.request_prepared_reserved_from_source_start(0.100, vec![1,0], writer).unwrap();
        worker.synthetic_recovery_start().unwrap();
        for start in (0..64).step_by(8) {
            let samples:Vec<f32> = (start..start+8).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
            worker.synthetic_recovery_push(&samples);
            worker.pump();
        }
        assert_eq!(worker.snapshot(id).unwrap().retained_frames, 14);
        let mut raw:Vec<f32> = (64..72).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
        raw[0] = -0.0;
        raw[1] = f32::from_bits(0x7fc0_0123);
        worker.synthetic_recovery_push(&raw);
        let events = worker.pump();
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::SourceFailed { reason }
            if reason == "input dispatch panicked; block commit state is unknown")));
        assert!(worker.inflight_unknown && worker.inflight_input.is_some());
        assert_eq!(worker.engine.coordinator.snapshot(id).unwrap().retained_frames, 22,
            "the real engine projected the in-flight block before the test panic");
        let batch = worker.freeze_reserved_raw_recovery(&generation, fingerprint, &reservation.manifest).unwrap().unwrap();
        assert!(batch.has_unknown_commit());
        assert!(!batch.writer_finalization_allowed());
        assert_eq!((batch.block(0).unwrap().sample_start, batch.block(0).unwrap().engine_commit_state),
            (64, InputCommitState::Unknown));
        assert_eq!(batch.block(0).unwrap().samples.iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(),
            raw.iter().map(|sample| sample.to_bits()).collect::<Vec<_>>());
        assert!(worker.snapshot_unknown_projected_pcm(id + 1, &batch).is_err());
        let diagnostic = Arc::new(worker.snapshot_unknown_projected_pcm(id, &batch).unwrap().unwrap());
        assert_eq!(diagnostic.capture_id(), id);
        assert_eq!(diagnostic.generation(), &generation);
        assert_eq!(diagnostic.reservation_fingerprint(), fingerprint);
        assert!(diagnostic.raw_batch().same_original_batch(&batch));
        let last = diagnostic.blocks().last().unwrap();
        assert_eq!((last.start, last.end), (14,22));
        let expected:Vec<u32> = raw.chunks_exact(2).flat_map(|frame| [frame[1].to_bits(), frame[0].to_bits()]).collect();
        assert_eq!(last.samples().iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(), expected);
        assert!(std::ptr::eq(last.samples().as_ptr(),
            worker.engine.sessions[&id].live_recovery.back().unwrap().payload.samples.as_ptr()));
        let database = directory.join("manual.db");
        let raw_saved = crate::capture_pcm_archive::preserve_raw_pcm(&database, &batch).unwrap();
        assert!(raw_saved.handoff.is_none());
        let projected_saved = crate::capture_pcm_archive::preserve_projected_pcm_with_custody(
            &database, Arc::clone(&diagnostic)).unwrap();
        assert!(projected_saved.receipt_error.is_none() && projected_saved.evidence.sync_confirmed);
        let pair = crate::capture_pcm_archive::UnknownCaptureCustody::new(
            raw_saved.diagnostic_custody.expect("raw custody"),
            projected_saved.diagnostic_custody.expect("projected custody"),
        ).unwrap();
        pair.verify_receipts_current().unwrap();
        let native = worker.input.synthetic_defer_teardown();
        assert!(worker.retire_unknown_writer(id, pair.snapshot()).unwrap().is_none());
        native.send(None).unwrap();
        assert!(worker.native_source_closed_for_handoff());
        worker.engine.sessions.get_mut(&id).unwrap().finish_sent = Some(FinishMode::Partial);
        assert!(worker.retire_unknown_writer(id, pair.snapshot()).is_err());
        worker.engine.sessions.get_mut(&id).unwrap().finish_sent = None;

        let (fake_reply, reply_rx) = mpsc::sync_channel(1);
        let fake_report = WavReport { path:"wrong.wav".into(), expected_frames:100, received_frames:0,
            written_frames:0, durable_frames:0, header_durable:true, outcome:WavOutcome::Partial, error:None };
        assert!(fake_reply.try_send(DiagnosticWriterAck { authority:Arc::new(()), marker:Arc::new(()), report:fake_report }).is_ok());
        worker.unknown_retirement = Some(UnknownWriterRetirement {
            authority:Arc::clone(&diagnostic.authority), marker:Arc::new(()), reply:reply_rx, state:UnknownRetirementState::Sent,
        });
        assert!(worker.retire_unknown_writer(id, pair.snapshot()).is_err());
        assert!(matches!(&worker.unknown_retirement.as_ref().unwrap().state, UnknownRetirementState::Failed));
        worker.unknown_retirement = None;
        let (missing_reply, reply_rx) = mpsc::sync_channel(1);
        drop(missing_reply);
        worker.unknown_retirement = Some(UnknownWriterRetirement {
            authority:Arc::clone(&diagnostic.authority), marker:Arc::new(()), reply:reply_rx, state:UnknownRetirementState::Sent,
        });
        assert!(worker.retire_unknown_writer(id, pair.snapshot()).is_err());
        assert!(matches!(&worker.unknown_retirement.as_ref().unwrap().state, UnknownRetirementState::Failed));
        worker.unknown_retirement = None;

        // A genuinely full sender must not admit a marker or change its
        // one-shot state; retain the original writer sender and retry it.
        let (blocked, blocked_rx) = mpsc::sync_channel(1);
        assert!(blocked.try_send(WriterCommand::Timing(diagnostic.metadata().bounds.unwrap())).is_ok());
        let original = std::mem::replace(&mut worker.engine.sessions.get_mut(&id).unwrap().writer, blocked);
        assert!(worker.retire_unknown_writer(id, pair.snapshot()).unwrap().is_none());
        assert!(worker.unknown_retirement.is_none());
        let blocked = std::mem::replace(&mut worker.engine.sessions.get_mut(&id).unwrap().writer, original);
        drop((blocked, blocked_rx));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut different_checked = false;
        let mut finalizer = loop {
            let result = worker.retire_unknown_writer(id, pair.snapshot()).unwrap();
            match result {
                Some(RetiredUnknownWriter::CleanPartial(finalizer)) => break finalizer,
                Some(RetiredUnknownWriter::FailedCheckpoint { .. }) => panic!("writer did not fail"),
                None => {}
            }
            if !different_checked && worker.unknown_retirement.is_some() {
                let different = worker.snapshot_unknown_projected_pcm(id, &batch).unwrap().unwrap();
                assert!(worker.retire_unknown_writer(id, &different).is_err(), "a different snapshot cannot retry the marker");
                different_checked = true;
            }
            assert!(Instant::now() < deadline, "diagnostic writer did not retire");
            thread::sleep(Duration::from_millis(1));
        };
        let report = finalizer.report();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!((report.wav.received_frames, report.wav.written_frames, report.wav.durable_frames), (22,22,22));
        assert!(!finalizer.is_audio_complete());
        assert_eq!(finalizer.verify_diagnostic_retired_wav().unwrap(), 22);
        pair.verify_receipts_current().unwrap();
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        assert_eq!(batch.block(0).unwrap().sample_start, 64);

        // Simulate a partially updated ledger declaration: preserve every
        // boxed slice and its observed values, even if ranges overlap, are
        // reversed, or accounting no longer equals the entries.
        let pending_samples = vec![f32::from_bits(0x7fc0_0456), -0.0].into_boxed_slice();
        let lease = worker.engine.history_budget.reserve(pending_samples.len() * std::mem::size_of::<f32>()).unwrap();
        let pending_payload = Arc::new(HistoryPayload { samples:pending_samples, _lease:lease });
        {
            let session = worker.engine.sessions.get_mut(&id).unwrap();
            assert!(session.pending_data.is_empty());
            let payload = Arc::clone(&session.live_recovery.back().unwrap().payload);
            session.live_recovery.push_front(RetainedLive { start:99, end:1, payload:Arc::clone(&payload) });
            session.live_recovery.push_back(RetainedLive { start:200, end:201, payload:Arc::clone(&payload) });
            // A pending command already represented by the ledger is omitted
            // only when both allocation and valid declaration match exactly.
            session.pending_data.push_back(WriterCommand::Data { start:14, frames:8, payload:Arc::clone(&payload) });
            session.pending_data.push_back(WriterCommand::Data { start:15, frames:8, payload:Arc::clone(&payload) });
            session.pending_data.push_back(WriterCommand::Data { start:u64::MAX, frames:1, payload:Arc::clone(&payload) });
            session.pending_data.push_back(WriterCommand::Data { start:200, frames:1, payload });
            session.pending_data.push_back(WriterCommand::Data {
                start:u64::MAX, frames:u64::MAX, payload:Arc::clone(&pending_payload),
            });
            session.pending_data.push_back(WriterCommand::Data {
                start:9, frames:0, payload:Arc::clone(&pending_payload),
            });
            session.live_recovery_samples = 0;
        }
        let irregular = worker.snapshot_unknown_projected_pcm(id, &batch).unwrap().unwrap();
        assert_eq!((irregular.blocks()[0].start, irregular.blocks()[0].end), (99,1));
        assert_eq!(irregular.blocks()[0].samples().iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(), expected);
        assert_eq!(irregular.blocks().last().unwrap().samples().iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(), expected);
        assert_eq!(irregular.pending_blocks().len(), 5);
        assert_eq!((irregular.pending_blocks()[0].start_frame(), irregular.pending_blocks()[0].declared_frames()), (15,8));
        assert_eq!((irregular.pending_blocks()[1].start_frame(), irregular.pending_blocks()[1].declared_frames()), (u64::MAX,1));
        assert_eq!(irregular.pending_blocks()[0].samples().iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(), expected);
        assert_eq!(irregular.pending_blocks()[1].samples().iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(), expected);
        assert_eq!((irregular.pending_blocks()[2].start_frame(), irregular.pending_blocks()[2].declared_frames()), (200,1));
        assert_eq!(irregular.pending_blocks()[2].samples().iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(), expected);
        assert_eq!((irregular.pending_blocks()[3].start_frame(), irregular.pending_blocks()[3].declared_frames()), (u64::MAX,u64::MAX));
        assert_eq!((irregular.pending_blocks()[4].start_frame(), irregular.pending_blocks()[4].declared_frames()), (9,0));
        for pending in &irregular.pending_blocks()[3..] {
            assert!(std::ptr::eq(pending.samples().as_ptr(), pending_payload.samples.as_ptr()));
            assert_eq!(pending.samples().iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(),
                [0x7fc0_0456, (-0.0f32).to_bits()]);
        }

        // If no ledger entries survive, all pending commands remain visible
        // in order, including allocations that previously shared the ledger.
        worker.engine.sessions.get_mut(&id).unwrap().live_recovery.clear();
        let pending_only = worker.snapshot_unknown_projected_pcm(id, &batch).unwrap().unwrap();
        assert!(pending_only.blocks().is_empty());
        assert_eq!(pending_only.pending_blocks().iter().map(|block| block.start_frame()).collect::<Vec<_>>(),
            [14, 15, u64::MAX, 200, u64::MAX, 9]);
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        assert!(worker.held_raw_recovery_batch().unwrap().has_unknown_commit());
        drop((diagnostic, irregular, pending_only, pending_payload, batch, pair, finalizer));
        // This explicit cleanup applies only to the synthetic fixture; the
        // production owner is retained until separately reconciled.
        let mut session = worker.engine.sessions.remove(&id).unwrap();
        let writer_thread = session.writer_thread.take();
        drop(session);
        if let Some(writer_thread) = writer_thread { writer_thread.join().unwrap(); }
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    #[test]
    fn unknown_returned_append_failure_preserves_covered_custody_with_or_without_marker() {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{LockFileEx, UnlockFileEx,
            FILE_SHARE_READ, FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY};
        use windows_sys::Win32::System::IO::OVERLAPPED;

        for mode in 0..3 {
            let marker_queued = mode != 0;
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
                &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST, 100, 8, 16, &[1,0],
            );
            worker.engine.checkpoint_interval = Duration::from_millis(5);
            let wav_path = writer.actual_wav_path().to_owned();
            let mut generations = crate::stream_generation_registry::StreamGenerationRegistry::open(&directory.join("manual.db")).unwrap();
            let crate::stream_generation_registry::GenerationReserveOutcome::ExistingNeedsInspection(generation) =
                generations.reserve(MANUAL_TEST_REQUEST).unwrap() else { panic!("synthetic generation should exist") };
            drop(generations);
            let fingerprint = reservation.fingerprint().unwrap();
            worker.set_test_unknown_failure_frame(64).unwrap();
            let id = worker.request_prepared_reserved_from_source_start(0.100, vec![1,0], writer).unwrap();
            worker.synthetic_recovery_start().unwrap();
            for start in (0..64).step_by(8) {
                let pcm:Vec<f32> = (start..start+8).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
                worker.synthetic_recovery_push(&pcm);
                worker.pump();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while worker.engine.sessions[&id].durable_through < 14 {
                worker.pump();
                assert!(Instant::now() < deadline, "positive checkpoint did not arrive");
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(worker.engine.sessions[&id].durable_through, 14);
            let lock = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&wav_path).unwrap();
            let mut region = OVERLAPPED::default();
            let offset = reservation.manifest.header_bytes + 14 * 8;
            unsafe {
                region.Anonymous.Anonymous.Offset = offset as u32;
                region.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
                assert_ne!(LockFileEx(lock.as_raw_handle(), LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0, 8, 0, &mut region), 0);
            }
            let pcm:Vec<f32> = (64..72).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
            worker.synthetic_recovery_push(&pcm);
            let events = worker.pump();
            assert!(events.iter().any(|event| matches!(event, CaptureEvent::SourceFailed { reason }
                if reason == "input dispatch panicked; block commit state is unknown")));
            let batch = worker.freeze_reserved_raw_recovery(&generation, fingerprint, &reservation.manifest).unwrap().unwrap();
            let diagnostic = Arc::new(worker.snapshot_unknown_projected_pcm(id, &batch).unwrap().unwrap());
            let block = diagnostic.blocks().last().unwrap();
            let frames = block.end - block.start;
            let wrong_range = WriterCommand::Data { start:block.start + 1, frames, payload:Arc::clone(&block.payload) };
            assert!(!unknown_custody_data_covered(&wrong_range, &diagnostic));
            let copied = Arc::new(HistoryPayload { samples:block.samples().to_vec().into_boxed_slice(),
                _lease:worker.engine.history_budget.reserve(block.samples().len() * std::mem::size_of::<f32>()).unwrap() });
            let wrong_allocation = WriterCommand::Data { start:block.start, frames, payload:copied };
            assert!(!unknown_custody_data_covered(&wrong_allocation, &diagnostic));
            let database = directory.join("manual.db");
            let raw_saved = crate::capture_pcm_archive::preserve_raw_pcm(&database, &batch).unwrap();
            let projected_saved = crate::capture_pcm_archive::preserve_projected_pcm_with_custody(
                &database, Arc::clone(&diagnostic)).unwrap();
            let pair = crate::capture_pcm_archive::UnknownCaptureCustody::new(
                raw_saved.diagnostic_custody.expect("raw custody"),
                projected_saved.diagnostic_custody.expect("projected custody"),
            ).unwrap();
            pair.verify_receipts_current().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.engine.sessions[&id].writer_thread.as_ref().unwrap().is_finished() {
                assert!(Instant::now() < deadline, "locked append did not return");
                thread::sleep(Duration::from_millis(1));
            }
            unsafe { assert_ne!(UnlockFileEx(lock.as_raw_handle(), 0, 8, 0, &mut region), 0); }
            drop(lock);
            if marker_queued {
                let (reply, receiver) = mpsc::sync_channel(1);
                let marker = Arc::new(());
                worker.unknown_retirement = Some(UnknownWriterRetirement {
                    authority:Arc::clone(&diagnostic.authority), marker:Arc::clone(&marker),
                    reply:receiver, state:UnknownRetirementState::Sending,
                });
                assert!(worker.engine.sessions[&id].writer.try_send(WriterCommand::DiagnosticPartial {
                    authority:Arc::clone(&diagnostic.authority), marker, reply, panic_after_ack:false,
                }).is_ok());
                worker.unknown_retirement.as_mut().unwrap().state = UnknownRetirementState::Sent;
                if mode == 2 {
                    assert!(worker.engine.sessions[&id].writer.try_send(WriterCommand::Timing(
                        diagnostic.metadata().bounds.unwrap())).is_ok());
                    assert!(worker.retire_unknown_writer(id, pair.snapshot()).is_err(), "a post-marker control command is not covered");
                    let handoff = worker.engine.sessions[&id].reserved_handoff.as_ref().unwrap();
                    let mut guard = handoff.custody.lock().unwrap();
                    let custody = guard.as_mut().unwrap();
                    assert!(matches!(custody.queued.back(), Some(WriterCommand::Timing(_))));
                    // Test-only cleanup of the deliberately injected command;
                    // the real API never drops an uncovered command.
                    custody.queued.pop_back();
                }
            }
            let outcome = worker.retire_unknown_writer(id, pair.snapshot()).unwrap().expect("returned writer failure should transfer its original owner");
            let RetiredUnknownWriter::FailedCheckpoint { mut finalizer, failure_detail, _commands:commands } = outcome else {
                panic!("a returned append failure must never be a clean partial")
            };
            assert!(failure_detail.contains("writer append failed"));
            assert!(!finalizer.is_audio_complete());
            assert_eq!(finalizer.verify_diagnostic_failed_checkpoint().unwrap(), 14);
            pair.verify_receipts_current().unwrap();
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
            assert_eq!(batch.block(0).unwrap().sample_start, 64);
            let handoff = worker.engine.sessions[&id].reserved_handoff.as_ref().unwrap();
            assert!(reserved_writer_custody_clear(handoff), "the original custody moved into the returned owner");
            assert!(matches!(&commands.0.active, Some(WriterCommand::Data { start:14, frames:8, .. })));
            assert_eq!(commands.0.queued.iter().filter(|command| matches!(command, WriterCommand::DiagnosticPartial { .. })).count(), usize::from(marker_queued));
            assert_eq!(commands.1.is_some(), marker_queued);
            drop((pair, diagnostic, batch, finalizer, commands));
        }
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    #[test]
    fn mixed_pending_allocation_failure_keeps_real_live_and_following_raw() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST,
            100, 8, 16, &[1, 0],
        );
        worker.engine.checkpoint_interval = Duration::from_millis(5);
        assert!(worker.set_test_mixed_admission_failure_frame(0).is_err());
        worker.set_test_mixed_admission_failure_frame(64).unwrap();
        assert!(worker.set_test_uncommitted_failure_frame(72).is_err());
        let generation = crate::stream_generation_registry::GenerationReservation {
            request_id:MANUAL_TEST_REQUEST.into(), generation:std::num::NonZeroU64::new(worker.engine.stream_generation.unwrap()).unwrap(),
            reserved_at:"2026-11-21 00:00:00".into(),
        };
        let fingerprint = reservation.fingerprint().unwrap();
        let id = worker.request_prepared_reserved_from_source_start(0.100, vec![1,0], writer).unwrap();
        worker.synthetic_recovery_start().unwrap();
        for start in (0..64).step_by(8) {
            let pcm:Vec<f32> = (start..start+8).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
            worker.synthetic_recovery_push(&pcm);
            worker.pump();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.engine.sessions[&id].durable_through < 14 {
            worker.pump();
            assert!(Instant::now() < deadline, "positive writer checkpoint did not arrive");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(worker.snapshot(id).unwrap().retained_frames, 14);
        assert_eq!(worker.engine.sessions[&id].durable_through, 14);
        assert_eq!(worker.engine.sessions[&id].pending_data.capacity(), 0);

        // A is retained without marking it rejected while no later real
        // input exists; the hook must not guess the next buffer geometry.
        let a:Vec<f32> = (64..72).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
        worker.synthetic_recovery_push(&a);
        worker.pump();
        assert_eq!(worker.engine.coordinator.next_sample(), 64);
        assert!(worker.pending_input.is_some() && !worker.pending_input_rejected);
        assert!(!worker.raw_recovery_triggered());

        let b:Vec<f32> = (72..80).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
        worker.synthetic_recovery_push(&b);
        let events = worker.pump();
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::SourceFailed { reason }
            if reason.contains("cannot retain pending writer command for session"))));
        assert_eq!(worker.engine.coordinator.next_sample(), 72);
        assert_eq!(worker.snapshot(id).unwrap().retained_frames, 22);
        assert!(worker.engine.sessions[&id].failed);
        assert!(worker.pending_input_rejected);
        assert_eq!(worker.pending_input.as_ref().unwrap().as_audio_block().sample_start, 72);
        let batch = worker.freeze_reserved_raw_recovery(&generation, fingerprint, &reservation.manifest).unwrap().unwrap();
        assert_eq!(batch.accepted_through(), 80);
        assert!(batch.software_contiguous_to_accepted());
        assert_eq!((batch.block(0).unwrap().sample_start, batch.block(0).unwrap().engine_commit_state),
            (72, InputCommitState::NotCommitted));
        assert_eq!(batch.block(0).unwrap().samples, b.as_slice());

        let mut finalizer = loop {
            worker.shutdown(Duration::from_millis(10));
            if let Some(finalizer) = worker.take_reserved_finalizer(id).unwrap() { break finalizer; }
            assert!(Instant::now() < deadline, "writer did not finish normally as partial");
        };
        let report = finalizer.report();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!((report.wav.received_frames, report.wav.written_frames, report.wav.durable_frames), (14,14,14));
        assert!(report.wav.error.is_none());
        assert_eq!(finalizer.verify_normal_partial_for_raw_handoff().unwrap(), 14);
        let live = match worker.snapshot_reserved_live_recovery(Some(id), generation.generation.get()).unwrap() {
            ReservedLiveRecoverySnapshot::Ready(live) => live,
            _ => panic!("the genuinely unadmitted projected block must remain in the live ledger"),
        };
        assert_eq!(live.blocks.iter().map(|block| (block.start, block.end)).collect::<Vec<_>>(), [(14,22)]);
        let expected_live:Vec<f32> = (64..72).flat_map(|frame| [-(frame as f32), frame as f32]).collect();
        assert_eq!(live.blocks[0].samples(), expected_live.as_slice());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
        assert_eq!(batch.block(0).unwrap().sample_start, 72);
        drop((live, batch, finalizer));
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    #[test]
    fn injected_preprojection_failure_retains_raw_tail_and_finishes_projected_writer() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST,
            100, 8, 16, &[1, 0],
        );
        let generation = crate::stream_generation_registry::GenerationReservation {
            request_id:MANUAL_TEST_REQUEST.into(), generation:std::num::NonZeroU64::new(worker.engine.stream_generation.unwrap()).unwrap(),
            reserved_at:"2026-11-21 00:00:00".into(),
        };
        let fingerprint = reservation.fingerprint().unwrap();
        worker.set_test_uncommitted_failure_frame(64).unwrap();
        let id = worker.request_prepared_reserved_from_source_start(0.100, vec![1,0], writer).unwrap();
        worker.synthetic_recovery_start().unwrap();
        assert!(worker.set_test_uncommitted_failure_frame(72).is_err());
        for start in (0..64).step_by(8) {
            let pcm:Vec<f32> = (start..start+8).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
            worker.synthetic_recovery_push(&pcm);
            worker.pump();
        }
        assert_eq!(worker.snapshot(id).unwrap().retained_frames, 14);
        for start in [64, 72] {
            let pcm:Vec<f32> = (start..start+8).flat_map(|frame| [frame as f32, -(frame as f32)]).collect();
            worker.synthetic_recovery_push(&pcm);
        }
        worker.pump();
        assert!(worker.pending_input_rejected);
        assert_eq!(worker.engine.coordinator.next_sample(), 64);
        assert_eq!(worker.input.queued_blocks(), 1);
        // Model a writer/protocol failure after earlier blocks were projected;
        // the live ledger and unprojected raw tail must remain independently
        // available after the writer has finished.
        worker.engine.sessions.get_mut(&id).unwrap().failed = true;
        let batch = worker.freeze_reserved_raw_recovery(&generation, fingerprint, &reservation.manifest).unwrap().unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!((batch.block(0).unwrap().sample_start, batch.block(1).unwrap().sample_start), (64,72));
        assert!(batch.software_contiguous_to_accepted());
        assert!(batch.writer_finalization_allowed());
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.engine.sessions[&id].writer_thread.is_some() {
            assert!(!worker.shutdown(Duration::from_millis(10)).writers_settled);
            assert!(Instant::now() < deadline, "projected writer did not finish");
            thread::sleep(Duration::from_millis(1));
        }
        let session = &worker.engine.sessions[&id];
        assert!(session.terminal);
        assert!(session.reserved_handoff.as_ref().unwrap().state.lock().is_ok_and(|state|
            matches!(*state, ReservedHandoffState::Ready(_))));
        assert_eq!(batch.block(0).unwrap().samples[0], 64.0);
        let finalizer = worker.take_reserved_finalizer(id).unwrap().expect("partial writer owner remains held");
        let live = match worker.snapshot_reserved_live_recovery(Some(id), generation.generation.get()).unwrap() {
            ReservedLiveRecoverySnapshot::Ready(live) => live,
            _ => panic!("projected live ledger must be independently recoverable"),
        };
        assert_eq!(live.blocks.last().unwrap().end, 14);
        assert_eq!(batch.block(0).unwrap().sample_start, 50 + live.blocks.last().unwrap().end);
        let report = finalizer.report();
        assert_eq!(worker.validate_held_raw_before_live(id, &generation, fingerprint,
            &report.wav.path, report.wav.expected_frames).unwrap(), Some(14));
        // A durable raw proof must not discard an independently retained live
        // tail, a mismatched reservation, or an unconfirmed native teardown.
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, None).is_err());
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, [0;32], &batch,
            &report.wav.path, report.wav.expected_frames, Some(14)).is_err());
        let foreign = RawRecoveryBatch(Arc::new(RawRecoveryBatchInner {
            generation:generation.clone(), reservation_fingerprint:fingerprint,
            original_manifest:reservation.manifest.clone(), sample_rate:1_000, channels:2,
            source:batch.source_status(), accepted_through:batch.accepted_through(),
            rejected_start:Some(64), queued_at_freeze:1, owners:Vec::new(),
            owner_quality:RawBatchOwnerQuality::DiagnosticOnly, blocks:Vec::new(), has_unknown_commit:false,
            expected_blocks:2, software_contiguous_to_accepted:true,
            writer_finalization_allowed:true, complete:true,
        }));
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &foreign,
            &report.wav.path, report.wav.expected_frames, Some(14)).is_err(),
            "a different Arc cannot acknowledge the original slots");
        let close = worker.input.synthetic_defer_teardown();
        assert!(!worker.native_source_closed_for_handoff());
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, Some(14)).is_err());
        close.send(None).unwrap();
        assert!(worker.native_source_closed_for_handoff());
        assert_eq!(worker.held_raw_recovery_batch().unwrap().len(), 2);
        assert!(!worker.engine.sessions[&id].live_recovery.is_empty());

        // A claimed coverage marker is never enough while the ledger itself
        // still exists; transfer its exact immutable proof first.
        worker.consume_archived_reserved_live_recovery(id, generation.generation.get(), &live).unwrap();
        assert!(worker.engine.sessions[&id].live_recovery.is_empty());
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, None).is_err());
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, Some(13)).is_err());
        assert_eq!(worker.held_raw_recovery_batch().unwrap().len(), 2);

        // A pending/unknown or already committed block is not an admissible
        // raw tail even if it has the same frame number and source geometry.
        drop(batch);
        for state in [InputCommitState::Unknown, InputCommitState::Committed] {
            Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap().blocks[0].state = state;
            let frozen = worker.held_raw_recovery_batch().unwrap();
            assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &frozen,
                &report.wav.path, report.wav.expected_frames, Some(14)).is_err());
            drop(frozen);
        }
        Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap().blocks[0].state = InputCommitState::NotCommitted;
        Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap().rejected_start = Some(63);
        let wrong_boundary = worker.held_raw_recovery_batch().unwrap();
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &wrong_boundary,
            &report.wav.path, report.wav.expected_frames, Some(14)).is_err(),
            "the original rejection must coincide with the engine cursor");
        drop(wrong_boundary);
        Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap().rejected_start = Some(64);
        Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap().source.first_unprojected_sample = Some(63);
        let earlier = worker.held_raw_recovery_batch().unwrap();
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &earlier,
            &report.wav.path, report.wav.expected_frames, Some(14)).is_err(),
            "an earlier unprojected prefix must remain protected");
        drop(earlier);
        Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap().source.first_unprojected_sample = Some(64);
        let batch = worker.held_raw_recovery_batch().unwrap();
        assert_eq!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, Some(14)).unwrap(), 14);
        assert!(worker.held_raw_recovery_batch().is_none());
        assert_eq!(batch.block(0).unwrap().samples[0], 64.0, "sealed proof still retains the original pool slot");
        assert!(worker.shutdown(Duration::ZERO).writers_settled);
        assert!(std::fs::OpenOptions::new().write(true).open(&report.wav.path).is_err(),
            "raw handoff must retain the original WAV finalizer");
        drop((batch, live, finalizer));
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    #[test]
    fn raw_handoff_accepts_exact_normally_durable_partial_without_a_live_archive() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST, 100, 8, 16, &[1,0],
        );
        let generation = crate::stream_generation_registry::GenerationReservation {
            request_id:MANUAL_TEST_REQUEST.into(), generation:std::num::NonZeroU64::new(worker.engine.stream_generation.unwrap()).unwrap(),
            reserved_at:"2026-11-21 00:00:00".into(),
        };
        let fingerprint = reservation.fingerprint().unwrap();
        worker.set_test_uncommitted_failure_frame(64).unwrap();
        let id = worker.request_prepared_reserved_from_source_start(0.100, vec![1,0], writer).unwrap();
        worker.synthetic_recovery_start().unwrap();
        for _ in 0..8 {
            worker.synthetic_recovery_push(&[0.25;16]);
            worker.pump();
        }
        worker.synthetic_recovery_push(&[-0.0;16]);
        worker.pump();
        assert!(worker.pending_input_rejected);
        let batch = worker.freeze_reserved_raw_recovery(&generation, fingerprint, &reservation.manifest).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let finalizer = loop {
            worker.shutdown(Duration::from_millis(10));
            if let Some(finalizer) = worker.take_reserved_finalizer(id).unwrap() { break finalizer; }
            assert!(Instant::now() < deadline);
        };
        let report = finalizer.report();
        assert_eq!((report.wav.received_frames, report.wav.written_frames, report.wav.durable_frames), (14,14,14));
        assert!(matches!(worker.snapshot_reserved_live_recovery(Some(id), generation.generation.get()).unwrap(),
            ReservedLiveRecoverySnapshot::Empty));
        assert!(worker.native_source_closed_for_handoff());
        assert_eq!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, None).unwrap(), 14);
        assert!(worker.shutdown(Duration::ZERO).writers_settled);
        assert_eq!(batch.block(0).unwrap().samples[0].to_bits(), (-0.0f32).to_bits());
        assert!(std::fs::OpenOptions::new().write(true).open(&report.wav.path).is_err());
        drop((batch, finalizer));
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    fn raw_handoff_zero_projected_exercises_original_source(rejected_start: u64, fresh: bool) {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST, 100, 8, 16, &[1,0],
        );
        let generation = crate::stream_generation_registry::GenerationReservation {
            request_id:MANUAL_TEST_REQUEST.into(), generation:std::num::NonZeroU64::new(worker.engine.stream_generation.unwrap()).unwrap(),
            reserved_at:"2026-11-21 00:00:00".into(),
        };
        let fingerprint = reservation.fingerprint().unwrap();
        worker.set_test_uncommitted_failure_frame(rejected_start).unwrap();
        let id = if fresh {
            worker.request_prepared_reserved_from_source_start(0.100, vec![1,0], writer).unwrap()
        } else {
            worker.engine.request_prepared_reserved(0.100, 0.0, vec![1,0], writer).unwrap()
        };
        worker.synthetic_recovery_start().unwrap();
        let mut cursor = 0;
        while cursor < rejected_start {
            let frames = (rejected_start - cursor).min(8) as usize;
            let samples:Vec<f32> = (0..frames).flat_map(|n| {
                let frame = (cursor + n as u64) as f32;
                [frame, -frame]
            }).collect();
            worker.synthetic_recovery_push(&samples);
            worker.pump();
            cursor += frames as u64;
        }
        assert_eq!(worker.engine.coordinator.next_sample(), rejected_start);
        let snapshot = worker.snapshot(id).unwrap();
        assert_eq!(snapshot.retained_frames, 0);
        if fresh && rejected_start != 0 {
            let bounds = snapshot.bounds.unwrap();
            assert_eq!((bounds.attach_sample, bounds.warmup_frames, bounds.retained_start), (0, 50, 50));
            assert_eq!(bounds.timing_quality, crate::audio::TimingQuality::FreshSourceStart);
        } else if rejected_start == 0 {
            assert!(snapshot.bounds.is_none());
        }
        let raw:Vec<f32> = (0..8).flat_map(|n| {
            let frame = (rejected_start + n) as f32;
            [frame, -frame]
        }).collect();
        worker.synthetic_recovery_push(&raw);
        worker.pump();
        assert!(worker.pending_input_rejected);
        assert_eq!(worker.snapshot(id).unwrap().retained_frames, 0);
        let mut batch = worker.freeze_reserved_raw_recovery(&generation, fingerprint, &reservation.manifest).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finalizer = loop {
            worker.shutdown(Duration::from_millis(10));
            if let Some(finalizer) = worker.take_reserved_finalizer(id).unwrap() { break finalizer; }
            assert!(Instant::now() < deadline);
        };
        let report = finalizer.report();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!((report.wav.received_frames, report.wav.written_frames, report.wav.durable_frames), (0,0,0));
        assert!(report.wav.header_durable && report.wav.error.is_none());
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        finalizer.verify_preserved_audio().expect("normal empty Partial must verify through the original WAV owner");
        let saved = ManifestStore::inspect_reserved(&reservation).unwrap();
        assert_eq!(saved.phase, ManifestPhase::Partial);
        if rejected_start == 0 { assert!(saved.timing.is_none(), "no first callback timing may be invented"); }
        assert_eq!(batch.block(0).unwrap().sample_start, rejected_start);
        assert_eq!(batch.block(0).unwrap().samples, raw.as_slice());

        // Neither a forged rejection boundary nor a mismatched immutable
        // owner snapshot may remove the original pool slot.
        drop(batch);
        Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap().rejected_start = Some(rejected_start + 1);
        batch = worker.held_raw_recovery_batch().unwrap();
        assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, None).is_err());
        drop(batch);
        let inner = Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap();
        inner.rejected_start = Some(rejected_start);
        let original_bounds = inner.owners[0].1.bounds;
        if original_bounds.is_some() {
            inner.owners[0].1.bounds = None;
            batch = worker.held_raw_recovery_batch().unwrap();
            assert!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
                &report.wav.path, report.wav.expected_frames, None).is_err());
            drop(batch);
            Arc::get_mut(worker.raw_recovery_batch.as_mut().unwrap()).unwrap().owners[0].1.bounds = original_bounds;
        }
        batch = worker.held_raw_recovery_batch().unwrap();
        let handoff = worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, None);
        if fresh {
            assert_eq!(handoff.unwrap(), 0);
            assert!(worker.shutdown(Duration::ZERO).writers_settled);
            assert!(worker.held_raw_recovery_batch().is_none());
            assert_eq!(batch.block(0).unwrap().samples, raw.as_slice(), "archive snapshot keeps the original slot");
        } else {
            assert!(handoff.is_err(), "a trigger owner cannot masquerade as FreshSource");
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
            assert_eq!(worker.held_raw_recovery_batch().unwrap().block(0).unwrap().sample_start, rejected_start);
        }
        drop((batch, finalizer));
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    #[test]
    fn raw_handoff_zero_frames_handles_first_block_and_warmup_edges() {
        for boundary in [0, 32, 50] {
            raw_handoff_zero_projected_exercises_original_source(boundary, true);
        }
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    #[test]
    fn raw_handoff_zero_frames_rejects_nonfresh_owner() {
        raw_handoff_zero_projected_exercises_original_source(0, false);
    }

    #[cfg(all(windows, debug_assertions, feature = "capture-test-faults"))]
    #[test]
    fn raw_handoff_keeps_existing_positive_trigger_owner_support() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST, 100, 8, 16, &[1,0],
        );
        let generation = crate::stream_generation_registry::GenerationReservation {
            request_id:MANUAL_TEST_REQUEST.into(), generation:std::num::NonZeroU64::new(worker.engine.stream_generation.unwrap()).unwrap(),
            reserved_at:"2026-11-21 00:00:00".into(),
        };
        let fingerprint = reservation.fingerprint().unwrap();
        worker.set_test_uncommitted_failure_frame(96).unwrap();
        let id = worker.engine.request_prepared_reserved(0.100, 0.0, vec![1,0], writer).unwrap();
        assert_eq!(worker.engine.coordinator.is_fresh_source_request(id), Ok(false));
        worker.synthetic_recovery_start().unwrap();
        for _ in 0..12 {
            worker.synthetic_recovery_push(&[0.25;16]);
            worker.pump();
        }
        let snapshot = worker.snapshot(id).unwrap();
        let bounds = snapshot.bounds.expect("the ordinary trigger must already have resolved");
        assert_ne!(bounds.timing_quality, crate::audio::TimingQuality::FreshSourceStart);
        let projected = 96_u64.saturating_sub(bounds.retained_start).min(bounds.target_frames);
        assert!(projected > 0);
        assert_eq!(snapshot.retained_frames, projected);
        worker.synthetic_recovery_push(&[-0.0;16]);
        worker.pump();
        let batch = worker.freeze_reserved_raw_recovery(&generation, fingerprint, &reservation.manifest).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let finalizer = loop {
            worker.shutdown(Duration::from_millis(10));
            if let Some(finalizer) = worker.take_reserved_finalizer(id).unwrap() { break finalizer; }
            assert!(Instant::now() < deadline);
        };
        let report = finalizer.report();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.wav.durable_frames, projected);
        assert_eq!(worker.consume_archived_reserved_raw_recovery(id, &generation, fingerprint, &batch,
            &report.wav.path, report.wav.expected_frames, None).unwrap(), projected);
        assert!(worker.shutdown(Duration::ZERO).writers_settled);
        assert_eq!(batch.block(0).unwrap().sample_start, 96);
        drop((batch, finalizer));
    }

    #[cfg(windows)]
    #[test]
    fn reserved_live_snapshot_keeps_writer_pcm_and_overlapping_durable_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST,
            8, 64, 16, &[1, 0],
        );
        let generation = worker.engine.stream_generation.unwrap();
        let wav = writer.actual_wav_path().to_owned();
        let id = worker.request_prepared_reserved_from_source_start(0.008, vec![1, 0], writer).unwrap();
        assert!(matches!(worker.snapshot_reserved_live_recovery(Some(id), generation).unwrap(),
            ReservedLiveRecoverySnapshot::Waiting));
        worker.synthetic_recovery_start().unwrap();
        let samples:Vec<f32> = (0..54).flat_map(|n| [n as f32, if n == 51 { -0.0 } else { -(n as f32) }]).collect();
        worker.synthetic_recovery_push(&samples);
        worker.pump();
        assert_eq!(worker.snapshot(id).unwrap().retained_frames, 4);
        worker.synthetic_recovery_fail_writer(id);

        let deadline = Instant::now() + Duration::from_secs(5);
        let finalizer = loop {
            worker.shutdown(Duration::from_millis(10));
            if let Some(owner) = worker.take_reserved_finalizer(id).unwrap() { break owner; }
            assert!(Instant::now() < deadline, "reserved writer did not settle");
        };
        // Model a durable checkpoint inside the first retained block: the
        // whole block must remain available, including its overlapping prefix.
        worker.engine.sessions.get_mut(&id).unwrap().durable_through = 2;
        let before = std::fs::read(&wav).unwrap();
        let budget = worker.engine.history_batch_bytes();
        worker.engine.writer_events_tx.send(WriterEvent::Created { id, path: wav.clone() }).unwrap();
        let recovery = match worker.snapshot_reserved_live_recovery(Some(id), generation).unwrap() {
            ReservedLiveRecoverySnapshot::Ready(recovery) => recovery,
            _ => panic!("terminal reserved live ledger should be readable"),
        };
        assert!(matches!(worker.engine.writer_events_rx.try_recv(), Ok(WriterEvent::Created { id:got, .. }) if got == id),
            "read-only snapshot must not poll writer events");
        assert_eq!(recovery.metadata.manifest_snapshot.as_ref().unwrap(), &reservation.manifest);
        assert_eq!(recovery.metadata.stream_generation, Some(generation));
        assert_eq!(recovery.metadata.durable_frames, 2);
        assert_eq!(recovery.metadata.channels, [1, 0]);
        assert_eq!(recovery.blocks.iter().map(|b| (b.start, b.end)).collect::<Vec<_>>(), [(0, 4)]);
        assert_eq!(recovery.blocks[0].samples().iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            [(-50.0f32).to_bits(), 50.0f32.to_bits(), (-0.0f32).to_bits(), 51.0f32.to_bits(),
                (-52.0f32).to_bits(), 52.0f32.to_bits(), (-53.0f32).to_bits(), 53.0f32.to_bits()]);
        assert!(std::ptr::eq(recovery.blocks[0].samples().as_ptr(),
            worker.engine.sessions[&id].live_recovery[0].payload.samples.as_ptr()));
        assert_eq!(worker.engine.history_batch_bytes(), budget);
        assert_eq!(std::fs::read(&wav).unwrap(), before);
        assert!(std::fs::OpenOptions::new().write(true).open(&wav).is_err(), "finalizer must retain the WAV owner");
        assert!(!worker.shutdown(Duration::ZERO).writers_settled, "snapshot must not acknowledge retained PCM");
        assert!(worker.retire(id).is_err());

        worker.pending_finalization = Some(SourceFinish::Partial);
        assert!(matches!(worker.snapshot_reserved_live_recovery(Some(id), generation).unwrap(),
            ReservedLiveRecoverySnapshot::Waiting));
        worker.pending_finalization = None;
        worker.inflight_unknown = true;
        assert!(worker.snapshot_reserved_live_recovery(Some(id), generation).is_err());
        worker.inflight_unknown = false;
        worker.engine.sessions.get_mut(&id).unwrap().live_recovery[0].start = 1;
        assert!(worker.snapshot_reserved_live_recovery(Some(id), generation).is_err());
        worker.engine.sessions.get_mut(&id).unwrap().live_recovery[0].start = 0;
        assert_eq!(worker.engine.history_batch_bytes(), budget);

        // Sealed application input alone does not prove native closure.
        // A pending native teardown must leave the entire ledger unchanged.
        let close = worker.input.synthetic_defer_teardown();
        assert!(worker.consume_archived_reserved_live_recovery(id, generation, &recovery).is_err());
        assert_eq!(worker.engine.sessions[&id].live_recovery.len(), 1);
        close.send(None).unwrap();

        let snapshot = |worker: &CpalCaptureWorker| match worker.snapshot_reserved_live_recovery(Some(id), generation).unwrap() {
            ReservedLiveRecoverySnapshot::Ready(recovery) => recovery,
            _ => panic!("expected retained recovery"),
        };
        let mut wrong = snapshot(&worker);
        wrong.blocks[0].start += 1;
        assert!(worker.consume_archived_reserved_live_recovery(id, generation, &wrong).is_err());
        assert_eq!(worker.engine.sessions[&id].live_recovery.len(), 1);
        drop(wrong);

        // Equal bytes in a different allocation are not the admitted owner.
        let mut wrong = snapshot(&worker);
        let samples = wrong.blocks[0].samples().to_vec().into_boxed_slice();
        let lease = worker.engine.history_budget.reserve(samples.len() * std::mem::size_of::<f32>()).unwrap();
        wrong.blocks[0].payload = Arc::new(HistoryPayload { samples, _lease:lease });
        assert!(worker.consume_archived_reserved_live_recovery(id, generation, &wrong).is_err());
        assert_eq!(worker.engine.sessions[&id].live_recovery.len(), 1);
        drop(wrong);

        let mut a = snapshot(&worker);
        let mut b = snapshot(&worker);
        a.metadata.requested_monotonic_seconds = Some(0.0);
        b.metadata.requested_monotonic_seconds = Some(-0.0);
        assert!(!same_live_recovery(&a, &b).unwrap());
        b.metadata.requested_monotonic_seconds = Some(0.0);
        a.metadata.manifest_snapshot.as_mut().unwrap().config_snapshot["signed_zero"] = json!(0.0);
        b.metadata.manifest_snapshot.as_mut().unwrap().config_snapshot["signed_zero"] = json!(-0.0);
        assert!(!same_live_recovery(&a, &b).unwrap());
        drop((a, b));

        worker.consume_archived_reserved_live_recovery(id, generation, &recovery).unwrap();
        assert!(worker.engine.sessions[&id].live_recovery.is_empty());
        assert!(worker.shutdown(Duration::ZERO).writers_settled);
        assert!(std::fs::OpenOptions::new().write(true).open(&wav).is_err(),
            "ledger handoff must not release the original finalizer");
        assert_eq!(std::fs::read(&wav).unwrap(), before);
        assert!(worker.consume_archived_reserved_live_recovery(id, generation, &recovery).is_err());
        drop(recovery);
        drop(finalizer);
    }

    #[cfg(windows)]
    #[test]
    fn saturated_live_preview_never_changes_the_reserved_wav() {
        const RATE: u32 = 1000;
        const WARMUP: u64 = 50;
        const BLOCK: usize = 256;
        let (sender, preview) = live_preview_channel(RATE, &[1, 0]).unwrap();
        let packet = preview.packet_frames() as u64;
        let frames = 12 * packet + 17;
        let duration = (frames as f64 - 0.5) / f64::from(RATE);
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, _, writer, _registry) = synthetic_fresh_worker_for_window(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST,
            frames, BLOCK, 128, &[1, 0],
        );
        let path = writer.actual_wav_path().to_owned();
        let id = worker.request_prepared_reserved_from_source_start(duration, vec![1, 0], writer).unwrap();
        worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();
        worker.attach_live_preview(id, sender);

        let source_frame = |frame| [frame as f32, if frame == WARMUP { -0.0 } else { -(frame as f32) }];
        let projected = |range: std::ops::Range<u64>| -> Vec<u32> {
            range.flat_map(|index| {
                let [first, second] = source_frame(index + WARMUP);
                [second.to_bits(), first.to_bits()]
            }).collect()
        };
        let feed = |worker: &mut CpalCaptureWorker, start: u64, end: u64| {
            let mut cursor = start;
            while cursor < end {
                let block_end = (cursor + BLOCK as u64).min(end);
                let samples: Vec<f32> = (cursor..block_end).flat_map(source_frame).collect();
                worker.input.synthetic_push(&samples, None);
                worker.pump();
                cursor = block_end;
            }
        };
        let check_packet = |expected| {
            let chunk = preview.try_recv().expect("complete preview packet");
            assert_eq!(chunk.start_frame(), expected);
            assert_eq!(chunk.samples().iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(),
                projected(expected..expected + packet));
        };

        assert_eq!(preview.sample_rate(), RATE);
        assert_eq!(preview.source_channels(), &[1, 0]);
        let drain_at = WARMUP + 9 * packet;
        feed(&mut worker, 0, drain_at);
        for index in 0..8 {
            check_packet(index * packet);
        }
        assert!(preview.try_recv().is_none());
        feed(&mut worker, drain_at, WARMUP + frames);
        for index in 9..12 {
            check_packet(index * packet);
        }
        assert!(preview.try_recv().is_none());

        let mut owner = finish_synthetic_fresh_worker(&mut worker, id);
        assert!(owner.is_audio_complete());
        assert_eq!(owner.report().wav.durable_frames, frames);
        owner.verify_preserved_audio().unwrap();
        assert_eq!(samples_in_wav(&path).into_iter().map(f32::to_bits).collect::<Vec<_>>(),
            projected(0..frames));
    }

    #[cfg(windows)]
    #[test]
    fn live_monitor_reads_an_unrecorded_lane_and_never_changes_reserved_wav_bytes() {
        const WARMUP: u64 = 50;
        const FRAMES: u64 = 503;
        const BLOCK: usize = 64;
        let source_frame = |frame| {
            let value = (frame as f32 % 128.0) / 256.0;
            [value, if frame == WARMUP { -0.0 } else { -value }]
        };
        let run = |monitor_enabled: bool| {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut worker, _, writer, _registry) = synthetic_fresh_worker_for_window(
                &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST,
                FRAMES, BLOCK, 128, &[1],
            );
            let path = writer.actual_wav_path().to_owned();
            let id = worker.request_prepared_reserved_from_source_start(
                (FRAMES as f64 - 0.5) / 1000.0, vec![1], writer,
            ).unwrap();
            worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();
            let monitor = monitor_enabled.then(|| {
                let (sender, receiver, control) = live_monitor_channel(1000, 2, 0, 0.0).unwrap();
                assert!(worker.attach_live_monitor(id, sender));
                (receiver, control)
            });
            let feed = |worker: &mut CpalCaptureWorker, first: u64, last: u64| {
                let samples: Vec<_> = (first..last).flat_map(source_frame).collect();
                worker.input.synthetic_push(&samples, None);
                worker.pump();
            };
            feed(&mut worker, 0, 40);
            if let Some((_, control)) = monitor.as_ref() {
                assert!(!control.has_input());
            }
            feed(&mut worker, 40, 100);
            let mut monitor = monitor;
            if let Some((receiver, control)) = monitor.as_mut() {
                assert!(control.has_input());
                let mut out = [0.0; 50];
                let now = worker.input.stream_clock_origin();
                assert_eq!(receiver.fill_at(&mut out, 1, now), 50);
                let expected: [f32; 50] = std::array::from_fn(|index| source_frame(WARMUP + index as u64)[0]);
                assert_eq!(out, expected);
            }
            // Keep the optional receiver blocked for the remainder. Include
            // frames beyond the capture's exclusive end in the last callback.
            let mut first = 100;
            let end = WARMUP + FRAMES + 7;
            while first < end {
                let last = (first + BLOCK as u64).min(end);
                feed(&mut worker, first, last);
                first = last;
            }
            if let Some((receiver, control)) = monitor.as_mut() {
                assert!(control.is_stopped());
                assert!(control.snapshot().dropped_frames > 0);
                let mut output = [9.0; 20];
                assert_eq!(receiver.fill(&mut output, 1), 0);
                assert_eq!(output, [0.0; 20]);
            }
            let mut owner = finish_synthetic_fresh_worker(&mut worker, id);
            assert!(owner.is_audio_complete());
            assert_eq!(owner.report().wav.durable_frames, FRAMES);
            owner.verify_preserved_audio().unwrap();
            assert_eq!(samples_in_wav(&path).into_iter().map(f32::to_bits).collect::<Vec<_>>(),
                (WARMUP..WARMUP + FRAMES).map(|frame| source_frame(frame)[1].to_bits()).collect::<Vec<_>>());
            std::fs::read(&path).unwrap()
        };
        assert_eq!(run(false), run(true));
    }

    #[cfg(windows)]
    #[test]
    fn live_monitor_never_starts_for_a_full_writer_or_recovery_input() {
        for recovery in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let mut engine = CaptureEngine::new(1000, 2, 8).unwrap();
            let id = engine.request_with_factory(
                0.1, CaptureStart::FreshSource(0.0), vec![1], temp.path().into(), Arc::new(FileFactory), None,
            ).unwrap();
            let (monitor, _receiver, control) = live_monitor_channel(1000, 2, 0, 0.0).unwrap();
            assert!(engine.attach_live_monitor(id, monitor, Instant::now()));
            let (blocked, _held_receiver) = mpsc::sync_channel(0);
            let original = (!recovery).then(|| {
                std::mem::replace(&mut engine.sessions.get_mut(&id).unwrap().writer, blocked)
            });
            let result = engine.accept_inner(block(0, &[0.25; 200], 0.1, 0.1), recovery);
            if let Some(original) = original {
                let failure = result.unwrap_err();
                assert!(failure.committed && failure.reason.contains("queue full"));
                engine.sessions.get_mut(&id).unwrap().writer = original;
            } else {
                result.unwrap();
            }
            assert!(!control.has_input());
            engine.finish(false);
            wait_for_finish(&mut engine, &mut Vec::new());
            assert!(control.is_stopped());
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_fresh_source_preserves_exact_samples_without_adc_timestamps() {
        use crate::audio::TimingQuality;
        use crate::cpal_input::HostKind;
        for (host, generation_request) in [
            (HostKind::Wasapi, MANUAL_TEST_REQUEST),
            (HostKind::Asio, MANUAL_TEST_REQUEST),
            (HostKind::Wasapi, "unrelated-stream-request"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut worker, reservation, writer, mut registry) = synthetic_fresh_reserved_worker(&directory, host, generation_request);
            let path = writer.actual_wav_path().to_owned();
            let id = worker.request_prepared_reserved_from_source_start(0.004, vec![1, 0], writer).unwrap();
            worker.input.synthetic_push(&[-1.0, -2.0], None);
            assert_eq!(worker.input.accepted_through(), 0);
            assert!(worker.snapshot(id).unwrap().bounds.is_none());
            worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();

            for start in (0..56).step_by(8) {
                let block: Vec<f32> = (start..start + 8)
                    .flat_map(|frame| [frame as f32, 100.0 + frame as f32]).collect();
                worker.input.synthetic_push(&block, None);
                worker.pump();
            }
            let mut finalizer = finish_synthetic_fresh_worker(&mut worker, id);
            assert!(finalizer.is_audio_complete());
            finalizer.verify_preserved_audio().unwrap();
            assert_eq!(finalizer.report().wav.path, path);
            assert_eq!(samples_in_wav(&path), [150.0, 50.0, 151.0, 51.0, 152.0, 52.0, 153.0, 53.0]);
            let saved = ManifestStore::inspect_reserved(&reservation).unwrap();
            let bounds = saved.timing.unwrap().bounds;
            assert_eq!(bounds.timing_quality, TimingQuality::FreshSourceStart);
            assert_eq!((bounds.attach_sample, bounds.retained_start, bounds.retained_end), (0, 50, 54));
            assert_eq!(saved.durable_frames, 4);
            assert!(finalizer.approve_timing().is_err());
            assert!(finalizer.commit_bound_metadata(&mut registry).is_err());
            use crate::capture_manifest::{ManifestError, MetadataCommit, ReservedMetadataState};
            let db_path = directory.join("manual.db");
            let mut other_registry = crate::capture_registry_v2::CaptureRegistryV2::open(&db_path).unwrap();
            assert!(finalizer.commit_fresh_source_metadata(&mut other_registry).is_err());
            if generation_request != MANUAL_TEST_REQUEST {
                assert!(matches!(finalizer.commit_fresh_source_metadata(&mut registry),
                    Err(crate::capture_manifest::FreshSourceCommitError::Metadata(ManifestError::Conflict(message))) if message.contains("stream generation")));
                let recovered = ManifestStore::lookup_reserved_read_only(&db_path, &reservation.request_id, false)
                    .unwrap().unwrap();
                assert_eq!(recovered.metadata_state, ReservedMetadataState::NoRow);
                assert_eq!(recovered.phase, ManifestPhase::AudioDurable);
                continue;
            }
            assert_eq!(finalizer.commit_fresh_source_metadata(&mut registry).unwrap(), MetadataCommit::Inserted);
            assert_eq!(finalizer.commit_fresh_source_metadata(&mut registry).unwrap(), MetadataCommit::AlreadyPresent);
            drop(finalizer);
            let recovered = ManifestStore::lookup_reserved_read_only(&db_path, &reservation.request_id, true)
                .unwrap().unwrap();
            assert_eq!(recovered.metadata_state, ReservedMetadataState::CommittedPresent);
            assert_eq!(recovered.phase, ManifestPhase::MetadataCommitted);
            assert!(recovered.wav_verified);
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_fresh_source_waits_for_a_conclusive_teardown() {
        use crate::cpal_input::HostKind;

        for pause_error in [None, Some("injected pause failure".to_owned())] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut worker, reservation, writer, _registry) =
                synthetic_fresh_reserved_worker(&directory, HostKind::Wasapi, MANUAL_TEST_REQUEST);
            let id = worker.request_prepared_reserved_from_source_start(0.004, vec![1, 0], writer).unwrap();
            worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();
            worker.stop_timeout = Duration::ZERO;
            let stopped = worker.input.synthetic_defer_teardown();

            for _ in 0..7 {
                worker.input.synthetic_push(&[1.0; 16], None);
                worker.pump();
            }
            assert_eq!(worker.source_quiescent, Some(false));
            assert!(!worker.shutdown(Duration::ZERO).writers_settled);
            assert_eq!(worker.pending_finalization, Some(SourceFinish::Complete));
            assert!(worker.engine.failure().is_none());
            assert!(worker.take_reserved_finalizer(id).is_err());

            let complete = pause_error.is_none();
            stopped.send(pause_error).unwrap();
            let finalizer = finish_synthetic_fresh_worker(&mut worker, id);
            assert_eq!(finalizer.is_audio_complete(), complete);
            let manifest = ManifestStore::inspect_reserved(&reservation).unwrap();
            assert_eq!(manifest.durable_frames, 4);
            assert_eq!(manifest.phase, if complete { ManifestPhase::AudioDurable } else { ManifestPhase::Partial });
            if !complete {
                assert!(manifest.failure.unwrap().contains("injected pause failure"));
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_operator_receipt_requires_clean_closed_source_and_surviving_intent() {
        use crate::cpal_input::HostKind;

        for (cleanup, pause_error) in [(false, None), (true, None), (false, Some("pause failed"))] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut worker, reservation, writer, _registry) = synthetic_fresh_worker_for_window(
                &directory, HostKind::Wasapi, MANUAL_TEST_REQUEST, 100, 8, 16, &[1, 0],
            );
            let id = worker.request_prepared_reserved_from_source_start(0.1, vec![1, 0], writer).unwrap();
            worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();
            for _ in 0..7 {
                worker.input.synthetic_push(&[1.0; 16], None);
                worker.pump();
            }
            let stopped = worker.input.synthetic_defer_teardown();
            assert_eq!(worker.shutdown_operator_partial(Duration::ZERO).source_quiescent, Some(false));
            assert_eq!(worker.pending_finalization, Some(SourceFinish::OperatorPartial));
            assert_ne!(ManifestStore::inspect_reserved(&reservation).unwrap().phase, ManifestPhase::Partial);

            if cleanup {
                assert_eq!(worker.shutdown(Duration::ZERO).source_quiescent, Some(false));
                assert_eq!(worker.pending_finalization, Some(SourceFinish::Partial));
            }
            stopped.send(pause_error.map(str::to_owned)).unwrap();
            assert_eq!(worker.shutdown_operator_partial(Duration::from_secs(1)).source_quiescent, Some(true));
            let finalizer = finish_synthetic_fresh_worker(&mut worker, id);
            let summary = finalizer.report();
            assert_eq!(summary.published_phase, ManifestPhase::Partial);
            assert_eq!(summary.wav.durable_frames, 6);
            let checkpoint: serde_json::Value = serde_json::from_slice(&std::fs::read(summary.manifest_path).unwrap()).unwrap();
            assert_eq!(checkpoint["bound_capture"].get("operator_stop").is_some(), !cleanup && pause_error.is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_asio_stop_failure_saves_the_sealed_prefix_as_partial() {
        use crate::cpal_input::HostKind;

        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) =
            synthetic_fresh_reserved_worker(&directory, HostKind::Asio, MANUAL_TEST_REQUEST);
        let id = worker.request_prepared_reserved_from_source_start(0.004, vec![1, 0], writer).unwrap();
        worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();
        worker.stop_timeout = Duration::ZERO;
        let stopped = worker.input.synthetic_defer_asio_teardown();
        for _ in 0..7 {
            worker.input.synthetic_push(&[1.0; 16], None);
            worker.pump();
        }
        assert_eq!(worker.source_quiescent, Some(false));
        stopped.send(Err("injected ASIO native close failure".into())).unwrap();
        let report = worker.input.stop(Duration::ZERO);
        assert!(report.quiescent);
        assert!(!report.native_closed);
        assert!(!report.clean());
        let accepted = worker.input.accepted_through();
        worker.input.synthetic_push(&[2.0; 16], None);
        assert_eq!(worker.input.accepted_through(), accepted);

        let finalizer = finish_synthetic_fresh_worker(&mut worker, id);
        assert!(!finalizer.is_audio_complete());
        let manifest = ManifestStore::inspect_reserved(&reservation).unwrap();
        assert_eq!(manifest.durable_frames, 4);
        assert_eq!(manifest.phase, ManifestPhase::Partial);
        assert!(manifest.failure.unwrap().contains("injected ASIO native close failure"));
    }

    #[cfg(windows)]
    #[test]
    fn reserved_fresh_source_failed_start_or_incomplete_stop_never_completes() {
        use crate::cpal_input::HostKind;
        for play_failed in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut worker, reservation, writer, mut registry) = synthetic_fresh_reserved_worker(&directory, HostKind::Wasapi, MANUAL_TEST_REQUEST);
            let path = writer.actual_wav_path().to_owned();
            let id = worker.request_prepared_reserved_from_source_start(0.004, vec![1, 0], writer).unwrap();
            let result = worker.start_with(|input| {
                if play_failed {
                    // A synchronous driver callback might deliver the entire
                    // window before returning a failed start confirmation.
                    let block = [2.0_f32; 16];
                    let during_play = [block.as_slice(); 7];
                    input.synthetic_start(&during_play, Err("play failed".into()))
                } else {
                    input.synthetic_start(&[], Ok(()))
                }
            });
            assert_eq!(result.is_err(), play_failed);
            if play_failed {
                assert_eq!(worker.input.accepted_through(), 56);
            }
            if !play_failed {
                for frames in [8, 8, 8, 8, 8, 8, 3] {
                    worker.input.synthetic_push(&vec![1.0; frames * 2], None);
                    worker.pump();
                }
            }
            let mut finalizer = finish_synthetic_fresh_worker(&mut worker, id);
            assert!(!finalizer.is_audio_complete());
            assert!(finalizer.commit_fresh_source_metadata(&mut registry).is_err());
            assert_eq!(samples_in_wav(&path), if play_failed { vec![2.0; 8] } else { vec![1.0, 1.0] });
            let saved = ManifestStore::inspect_reserved(&reservation).unwrap();
            assert_eq!(saved.phase, ManifestPhase::Partial);
            assert!(!saved.audio_complete);
            let recovered = ManifestStore::lookup_reserved_read_only(&directory.join("manual.db"), &reservation.request_id, false)
                .unwrap().unwrap();
            assert_eq!(recovered.metadata_state, crate::capture_manifest::ReservedMetadataState::NoRow);
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_fresh_source_cannot_arm_after_play_even_without_audio() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, reservation, writer, _registry) = synthetic_fresh_reserved_worker(&directory, crate::cpal_input::HostKind::Asio, MANUAL_TEST_REQUEST);
        let path = writer.actual_wav_path().to_owned();
        worker.start_with(|input| input.synthetic_start(&[], Ok(()))).unwrap();
        assert_eq!(worker.input.accepted_through(), 0);
        let retained = match worker.request_prepared_reserved_from_source_start(0.004, vec![1, 0], writer) {
            Err(PreparedReservedRequestError::NotSubmitted { prepared, .. }) => prepared,
            other => panic!("a started stream cannot admit a fresh source: {other:?}"),
        };
        assert_eq!(retained.actual_wav_path(), path);
        let saved = ManifestStore::inspect_reserved(&reservation).unwrap();
        assert_eq!(saved.phase, ManifestPhase::Prepared);
        assert!(saved.timing.is_none());
        assert!(worker.engine.sessions.is_empty());
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn reserved_writer_rejects_other_engine_and_mismatch_then_persists_samples() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        std::fs::create_dir(&directory).unwrap();
        let db_path = root.join("legacy.db");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT)").unwrap();
        drop(db);
        let mut manifest = journal_manifest(&directory, "reserved", 4);
        manifest.wav_path = directory.join("RES00001.WAV");
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("prepared-request", &bytes).unwrap() else {
            panic!("expected one-use reservation permit");
        };
        let reservation = permit.reservation().clone();
        let mut engine = CaptureEngine::new(20, 2, 8).unwrap();
        let owner = engine.reserved_capture_owner();
        let prepared = PreparedReservedCapture::create(owner, permit).unwrap();
        assert_eq!(prepared.logical_manifest(), &manifest);
        let actual_wav = prepared.actual_wav_path().to_owned();
        let journal = prepared.manifest_path().to_owned();
        assert!(crate::anchored_wav::is_canonical_volume_path(&actual_wav));
        assert_eq!(std::fs::metadata(&actual_wav).unwrap().len(), 58);
        let initial = crate::capture_manifest::ManifestStore::inspect_reserved(&reservation).unwrap();
        assert_eq!(initial.phase, ManifestPhase::Prepared);
        assert!(initial.timing.is_none());
        let initial_journal = std::fs::read(&journal).unwrap();
        let mut before:Vec<_> = std::fs::read_dir(&directory).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        before.sort();

        let mut other = CaptureEngine::new(20, 2, 8).unwrap();
        let prepared = match other.request_prepared_reserved(0.2, 10.0, vec![1], prepared) {
            Err(PreparedReservedRequestError::NotSubmitted { reason, prepared }) => {
                assert!(reason.contains("another engine"));
                prepared
            }
            other => panic!("another same-spec engine must never accept this writer: {other:?}"),
        };
        assert_eq!(other.coordinator.owner_count(), 0);
        assert!(other.sessions.is_empty() && other.journal_identities.is_empty());
        assert_eq!(std::fs::read(&journal).unwrap(), initial_journal);
        let prepared = match engine.request_prepared_reserved(0.2, 10.0, vec![0], prepared) {
            Err(PreparedReservedRequestError::NotSubmitted { prepared, .. }) => prepared,
            other => panic!("mismatched channels must leave the prepared writer untouched: {other:?}"),
        };
        assert_eq!(engine.coordinator.owner_count(), 0);
        assert!(engine.sessions.is_empty() && engine.journal_identities.is_empty());
        assert_eq!(std::fs::read(&journal).unwrap(), initial_journal);
        let mut after:Vec<_> = std::fs::read_dir(&directory).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        after.sort();
        assert_eq!(after, before);
        assert_eq!(std::fs::metadata(&actual_wav).unwrap().len(), 58);

        let id = engine.request_prepared_reserved(0.2, 10.0, vec![1], prepared).unwrap();
        assert!(engine.take_reserved_finalizer(id).unwrap().is_none());
        let original = &engine.sessions[&id].recovery_identity.as_ref().unwrap().manifest;
        assert_eq!(original, &manifest);
        assert_eq!(original.wav_path, manifest.wav_path);
        let samples:Vec<f32> = (0..5).flat_map(|n| [n as f32, 100.0+n as f32]).collect();
        engine.accept(block(0, &samples, 10.25, 0.25)).unwrap();
        engine.finish(true);
        let mut events = Vec::new();
        let mut finalizer = wait_for_reserved_finalizer(&mut engine, id, &mut events);
        wait_for_finish(&mut engine, &mut events);
        let report = events.iter().find_map(|event| match event {
            CaptureEvent::JournaledDurable { id:current, report, manifest_path, early:false }
                if *current == id && *manifest_path == journal => Some(report),
            _ => None,
        }).expect("reserved writer must report the actual bound journal");
        assert_eq!(report.path, actual_wav);
        assert_eq!(report.durable_frames, 4);
        assert_eq!(samples_in_wav(&report.path), [101.0, 102.0, 103.0, 104.0]);
        let durable = crate::capture_manifest::ManifestStore::inspect_reserved(&reservation).unwrap();
        assert_eq!(durable.phase, ManifestPhase::AudioDurable);
        assert_eq!(durable.wav_path, actual_wav);
        assert_eq!(durable.timing.as_ref().unwrap().bounds, engine.snapshot(id).unwrap().bounds.unwrap());
        assert!(!durable.timing.unwrap().approved);
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::SourceFailed { .. } | CaptureEvent::StoreFailed { .. })));
        assert!(std::fs::OpenOptions::new().write(true).open(&actual_wav).is_err());
        assert!(engine.take_reserved_finalizer(id).is_err());
        assert!(std::fs::OpenOptions::new().write(true).open(&actual_wav).is_err());
        assert!(finalizer.report().audio_complete);
        assert!(finalizer.is_audio_complete());
        finalizer.verify_preserved_audio().unwrap();
        assert!(finalizer.approve_timing().is_err()); // No independent clock evidence was supplied.
        assert!(finalizer.commit_bound_metadata(&mut registry).is_err());
        let db = rusqlite::Connection::open(&db_path).unwrap();
        assert_eq!(db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
        drop(db);
        drop(finalizer);
        assert!(std::fs::OpenOptions::new().write(true).open(&actual_wav).is_ok());
        engine.retire(id).unwrap();
    }

    #[cfg(windows)]
    fn synthetic_reserved_history(directory:&Path) -> (CpalCaptureWorker,
        crate::capture_registry_v2::CaptureRegistryV2, crate::capture_registry_v2::ReservationV2,
        PreparedReservedCapture, PreparedReservedHistory) {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        let db_path = directory.join("reserved-history.db");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT)").unwrap();
        drop(db);
        let manifest = CaptureManifest::new("history-run".into(), "history-audio".into(),
            directory.join("HISTORY1.WAV"), 1_000, vec![0], 4,
            LegacyMetadata { product_model:"test".into(), record_date:"2026-11-20".into(),
                barcode:None, analyse_config:None }, json!({}), json!({}), json!({})).unwrap();
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("reserved-history", &serde_json::to_vec(&manifest).unwrap()).unwrap()
            else { panic!("expected a new reservation"); };
        let reservation = permit.reservation().clone();
        let mut worker = synthetic_pretrigger_worker(128);
        let writer = PreparedReservedCapture::create(worker.reserved_capture_owner().unwrap(), permit).unwrap();
        worker.started = false;
        let prepared = worker.prepare_reserved_history(0.004, vec![0], &writer).unwrap();
        worker.started = true;
        (worker, registry, reservation, writer, prepared)
    }

    #[cfg(windows)]
    #[test]
    fn frozen_raw_batch_returns_same_bound_history_and_reserved_writer() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, _registry, reservation, writer, prepared) = synthetic_reserved_history(&directory);
        let wav = writer.actual_wav_path().to_owned();
        let observation = PretriggerObservation { trigger:crate::pretrigger_ring::GenerationTrigger {
            generation:7, qpc:crate::qpc_alignment::TriggerQpc::new(10_105_000, 10_000_000).unwrap() },
            observed_at:Instant::now(), assumed_errors:None, max_adjacent_error_ns:1_000 };
        let (bound, writer) = match worker.submit_reserved_history(prepared, observation, writer) {
            Err(ReservedHistoryError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound, prepared }) => (bound, prepared),
            _ => panic!("empty history must hold the original bound request"),
        };
        let slot_index = bound.bound.prepared.slot;
        let authority = Arc::clone(&bound.factory);
        let slot = &worker.pretrigger.as_ref().unwrap().prepared[slot_index];
        let before = (slot.status, slot.observation, slot.reservation);
        worker.input.synthetic_push(&[1.0,2.0], None);
        worker.inflight_input = worker.input.try_recv();
        worker.inflight_unknown = true;
        worker.source_stopped = true;
        worker.source_quiescent = Some(true);
        worker.pending_finalization = Some(SourceFinish::Partial);
        let generation = crate::stream_generation_registry::GenerationReservation {
            request_id:reservation.request_id.clone(), generation:std::num::NonZeroU64::new(7).unwrap(),
            reserved_at:"2026-11-21 00:00:00".into(),
        };
        let batch = worker.freeze_reserved_raw_recovery(&generation, reservation.fingerprint().unwrap(), &reservation.manifest).unwrap().unwrap();
        assert_eq!(batch.block(0).unwrap().engine_commit_state, InputCommitState::Unknown);
        let (returned, writer) = match worker.retry_reserved_history(bound, writer) {
            Err(ReservedHistoryError::NotSubmitted { reason:PretriggerError::SourceUnavailable, bound, prepared }) => (bound, prepared),
            _ => panic!("frozen raw retry must return the exact event and writer"),
        };
        assert!(Arc::ptr_eq(&returned.factory, &authority));
        assert!(Arc::ptr_eq(&writer.factory, &authority));
        assert_eq!(returned.bound.observation, observation);
        let slot = &worker.pretrigger.as_ref().unwrap().prepared[slot_index];
        assert_eq!((slot.status, slot.observation, slot.reservation), before);
        assert_eq!(writer.actual_wav_path(), wav);
        assert!(std::fs::OpenOptions::new().write(true).open(&wav).is_err());
        assert!(!worker.shutdown(Duration::ZERO).writers_settled);
    }

    #[cfg(windows)]
    #[test]
    fn reserved_history_waits_under_guard_then_uses_original_file_and_pinned_samples() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, mut registry, reservation, writer, prepared) = synthetic_reserved_history(&directory);
        let original_wav = writer.actual_wav_path().to_owned();
        let original_journal = writer.manifest_path().to_owned();
        let observation = PretriggerObservation { trigger:crate::pretrigger_ring::GenerationTrigger {
            generation:7, qpc:crate::qpc_alignment::TriggerQpc::new(10_105_000, 10_000_000).unwrap() },
            observed_at:Instant::now(), assumed_errors:None, max_adjacent_error_ns:1_000 };
        let (bound, writer) = match worker.submit_reserved_history(prepared, observation, writer) {
            Err(ReservedHistoryError::NotSubmitted { reason:PretriggerError::NeedMoreAudio, bound, prepared }) => (bound, prepared),
            other => panic!("empty history must retain original event and writer: {other:?}"),
        };
        let slot = &worker.pretrigger.as_ref().unwrap().prepared[0];
        assert!(matches!(slot.reservation.and_then(|id| worker.pretrigger.as_ref().unwrap().ring
            .retention_reservation_state(id).ok()), Some(RetentionReservationState::Guarded(_))));
        feed_pretrigger(&mut worker, 0, 64, Some(0.0));
        let id = worker.retry_reserved_history(bound, writer).unwrap();
        let session = &worker.engine.sessions[&id];
        assert!(session.reserved_handoff.is_some());
        assert_eq!(session.history_recovery.as_ref().unwrap().frames, 3);
        assert_eq!(worker.pretrigger.as_ref().unwrap().prepared[0].reservation, None);
        feed_pretrigger(&mut worker, 64, 72, Some(0.0));
        worker.stop_received_reserved_window();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finalizer = loop {
            let _ = worker.pump();
            if let Some(owner) = worker.take_reserved_finalizer(id).unwrap() { break owner; }
            assert!(Instant::now() < deadline, "reserved historical writer did not finish");
            thread::sleep(Duration::from_millis(1));
        };
        assert!(worker.shutdown(Duration::from_secs(1)).writers_settled);
        let report = finalizer.report();
        assert!(report.audio_complete);
        assert_eq!(report.wav.path, original_wav);
        assert_eq!(report.manifest_path, original_journal);
        assert_eq!(samples_in_wav(&original_wav), [61.0, 62.0, 63.0, 64.0]);
        let saved = ManifestStore::inspect_reserved(&reservation).unwrap();
        assert_eq!(saved.phase, ManifestPhase::AudioDurable);
        assert!(!saved.timing.unwrap().approved);
        assert!(finalizer.approve_timing().is_err());
        assert!(finalizer.commit_bound_metadata(&mut registry).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn reserved_history_ambiguity_preserves_raw_candidates_without_starting_writer() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, _registry, _reservation, writer, prepared) = synthetic_reserved_history(&directory);
        let path = writer.actual_wav_path().to_owned();
        let observation = PretriggerObservation { trigger:crate::pretrigger_ring::GenerationTrigger {
            generation:7, qpc:crate::qpc_alignment::TriggerQpc::new(10_105_000, 10_000_000).unwrap() },
            observed_at:Instant::now(), assumed_errors:Some(crate::qpc_alignment::AssumedErrorBounds {
                trigger_ns:1_000_000, capture_ns:0 }), max_adjacent_error_ns:1_000 };
        feed_pretrigger(&mut worker, 0, 32, Some(0.0));
        let (bound, writer, earliest, latest) = match worker.submit_reserved_history(prepared, observation, writer) {
            Err(ReservedHistoryError::NotSubmitted { reason:PretriggerError::Ambiguous { earliest, latest }, bound, prepared }) =>
                (bound, prepared, earliest, latest),
            other => panic!("ambiguous model must not choose a frame: {other:?}"),
        };
        assert!(earliest < latest);
        assert!(worker.engine.sessions.is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 58);
        let evidence = worker.prepared_timing_evidence("history-run").unwrap().unwrap();
        assert_eq!(evidence.outcome, CandidateEvidenceOutcome::Rejected);
        assert!(evidence.bounds.is_none() && evidence.plan.is_none());
        let recomputed = evidence.recompute().unwrap();
        assert_eq!((recomputed.earliest, recomputed.latest), (earliest, latest));
        let (bound, _writer) = match worker.retry_reserved_history(bound, writer) {
            Err(ReservedHistoryError::NotSubmitted { reason:PretriggerError::InvalidRequest(_), bound, prepared }) => (bound, prepared),
            other => panic!("ambiguity must not be retryable: {other:?}"),
        };
        worker.cancel_reserved_history(bound).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn reserved_history_refuses_other_owner_before_guard_or_writer_effects() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut worker, _registry, _reservation, writer, prepared) = synthetic_reserved_history(&directory);
        let old = worker.engine.request(1.0, 0.0, vec![0], directory.clone()).unwrap();
        let before = worker.engine.snapshot(old).unwrap();
        let observation = PretriggerObservation { trigger:crate::pretrigger_ring::GenerationTrigger {
            generation:7, qpc:crate::qpc_alignment::TriggerQpc::new(10_105_000, 10_000_000).unwrap() },
            observed_at:Instant::now(), assumed_errors:None, max_adjacent_error_ns:1_000 };
        let (bound, _writer) = match worker.submit_reserved_history(prepared, observation, writer) {
            Err(ReservedHistoryError::NotSubmitted { reason:PretriggerError::InvalidRequest(_), bound, prepared }) => (bound, prepared),
            other => panic!("existing capture must remain isolated: {other:?}"),
        };
        assert_eq!(worker.engine.snapshot(old).unwrap(), before);
        assert_eq!(worker.engine.sessions.len(), 1);
        assert!(worker.pretrigger.as_ref().unwrap().prepared[0].reservation.is_none());
        worker.cancel_reserved_history(bound).unwrap();
        worker.stop_partial();
        let _ = worker.shutdown(Duration::from_secs(1));
    }

    #[cfg(windows)]
    #[test]
    fn cpal_reserved_wrappers_keep_trigger_and_terminal_owner() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        let mut unbound = synthetic_pretrigger_worker(128);
        unbound.engine.stream_generation = None;
        assert!(unbound.reserved_capture_owner().is_err());
        drop(unbound);

        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        std::fs::create_dir(&directory).unwrap();
        let db_path = root.join("legacy.db");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT)").unwrap();
        drop(db);
        let manifest = CaptureManifest::new("run-cpal-reserved".into(), "cpal-reserved".into(),
            directory.join("CPAL0001.WAV"), 1_000, vec![0], 4,
            LegacyMetadata { product_model:"model".into(), record_date:"2026-11-16T19:00:00+08:00".into(),
                barcode:None, analyse_config:None }, json!({}), json!({}), json!({})).unwrap();
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("cpal-request", &serde_json::to_vec(&manifest).unwrap()).unwrap() else {
            panic!("expected fresh reservation");
        };
        let reservation = permit.reservation().clone();
        let mut worker = synthetic_pretrigger_worker(128);
        let owner = worker.reserved_capture_owner().unwrap();
        let prepared = PreparedReservedCapture::create(owner, permit).unwrap();
        let initial = std::fs::read(prepared.manifest_path()).unwrap();
        let prepared = match worker.request_prepared_reserved_at(0.004, vec![0],
            Instant::now() + Duration::from_secs(60), prepared) {
            Err(PreparedReservedRequestError::NotSubmitted { prepared, .. }) => prepared,
            other => panic!("future trigger must return the unchanged prepared writer: {other:?}"),
        };
        assert_eq!(std::fs::read(prepared.manifest_path()).unwrap(), initial);
        assert!(worker.engine.sessions.is_empty() && worker.engine.journal_identities.is_empty());
        let id = worker.request_prepared_reserved_at(0.004, vec![0], Instant::now(), prepared).unwrap();
        assert!(worker.take_reserved_finalizer(id).unwrap().is_none());
        let mut events = Vec::new();
        for packet_start in (0..64_u64).step_by(8) {
            let samples:Vec<f32> = (packet_start..packet_start + 8).map(|frame| frame as f32).collect();
            let capture = 1_000_000_000_u128 + u128::from(packet_start) * 1_000_000;
            worker.input.synthetic_push_with_qpc(&samples, Some(0.0), capture, capture + 10_000_000);
            events.extend(worker.pump());
        }
        assert!(worker.snapshot(id).unwrap().complete);
        worker.stop_inner(SourceFinish::Complete, Duration::from_secs(1), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finalizer = loop {
            events.extend(worker.pump());
            if let Some(finalizer) = worker.take_reserved_finalizer(id).unwrap() { break finalizer; }
            assert!(Instant::now() < deadline, "CPAL reserved writer did not hand off");
            thread::sleep(Duration::from_millis(1));
        };
        let shutdown = worker.shutdown(Duration::from_secs(1));
        assert!(shutdown.writers_settled);
        events.extend(shutdown.events);
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { id:current, .. } if *current == id)));
        let report = finalizer.report();
        assert!(report.audio_complete);
        assert_eq!(samples_in_wav(&report.wav.path), [58.0, 59.0, 60.0, 61.0]);
        assert!(finalizer.approve_timing().is_err());
        assert!(finalizer.commit_bound_metadata(&mut registry).is_err());
        assert_eq!(crate::capture_manifest::ManifestStore::inspect_reserved(&reservation).unwrap().phase, ManifestPhase::AudioDurable);
    }

    #[cfg(windows)]
    #[test]
    fn unknown_reserved_writer_stays_engine_owned_and_blocks_settlement() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        std::fs::create_dir(&directory).unwrap();
        let db_path = root.join("legacy.db");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT)").unwrap();
        drop(db);
        let mut manifest = journal_manifest(&directory, "unknown", 4);
        manifest.wav_path = directory.join("UNK00001.WAV");
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("unknown-request", &serde_json::to_vec(&manifest).unwrap()).unwrap() else {
            panic!("expected fresh reservation");
        };
        let reservation = permit.reservation().clone();
        let mut engine = CaptureEngine::new(20, 2, 8).unwrap();
        let prepared = PreparedReservedCapture::create(engine.reserved_capture_owner(), permit).unwrap();
        engine.set_stream_generation(7).unwrap();
        let prepared = match engine.request_prepared_reserved(0.2, 10.0, vec![1], prepared) {
            Err(PreparedReservedRequestError::NotSubmitted { reason, prepared }) => {
                assert!(reason.contains("stream generation"));
                prepared
            }
            other => panic!("a changed stream generation must reject the same writer: {other:?}"),
        };
        engine.retain_unknown_reserved(&prepared.factory, "injected unknown handoff");
        let returned = UnknownReservedCapture { factory:Arc::clone(&prepared.factory) };
        drop(prepared);
        drop(returned);
        engine.finish(false);
        assert!(!engine.settled());
        assert!(!engine.shutdown(Duration::ZERO).writers_settled);
        assert_eq!(crate::capture_manifest::ManifestStore::inspect_reserved(&reservation).unwrap().phase, ManifestPhase::Prepared);
    }

    #[cfg(windows)]
    #[test]
    fn partial_reserved_finalizer_retains_owner_but_cannot_commit() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        std::fs::create_dir(&directory).unwrap();
        let db_path = root.join("legacy.db");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT)").unwrap();
        drop(db);
        let mut manifest = journal_manifest(&directory, "partial-reserved", 4);
        manifest.wav_path = directory.join("PAR00001.WAV");
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("partial-request", &serde_json::to_vec(&manifest).unwrap()).unwrap() else {
            panic!("expected fresh reservation");
        };
        let mut engine = CaptureEngine::new(20, 2, 8).unwrap();
        let prepared = PreparedReservedCapture::create(engine.reserved_capture_owner(), permit).unwrap();
        let actual = prepared.actual_wav_path().to_owned();
        let id = engine.request_prepared_reserved(0.2, 10.0, vec![1], prepared).unwrap();
        engine.accept(block(0, &[0.0,100.0,1.0,101.0], 10.1, 0.1)).unwrap();
        engine.finish(false);
        let mut events = Vec::new();
        let mut finalizer = wait_for_reserved_finalizer(&mut engine, id, &mut events);
        wait_for_finish(&mut engine, &mut events);
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::JournaledPartial { id:current, .. } if *current == id)));
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { id:current, .. } if *current == id)));
        assert!(!finalizer.report().audio_complete);
        assert_eq!(finalizer.report().published_phase, ManifestPhase::Partial);
        assert!(!finalizer.is_audio_complete());
        finalizer.verify_preserved_audio().unwrap();
        assert!(std::fs::OpenOptions::new().write(true).open(&actual).is_err());
        assert!(finalizer.approve_timing().is_err());
        assert!(finalizer.commit_bound_metadata(&mut registry).is_err());
        drop(finalizer);
        engine.retire(id).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn reserved_sink_unwind_moves_unfinished_owner_without_closing_it() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        std::fs::create_dir(&directory).unwrap();
        let db_path = root.join("legacy.db");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT)").unwrap();
        drop(db);
        let mut manifest = journal_manifest(&directory, "unwind-reserved", 4);
        manifest.wav_path = directory.join("PNC00001.WAV");
        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry.reserve("unwind-request", &serde_json::to_vec(&manifest).unwrap()).unwrap() else {
            panic!("expected fresh reservation");
        };
        let engine = CaptureEngine::new(20, 2, 8).unwrap();
        let prepared = PreparedReservedCapture::create(engine.reserved_capture_owner(), permit).unwrap();
        let actual = prepared.actual_wav_path().to_owned();
        let handoff = Arc::clone(&prepared.factory.handoff);
        let sink = prepared.factory.create(&directory, prepared.factory.spec).unwrap();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _sink = sink;
            panic!("injected writer unwind");
        })).is_err());
        drop(prepared);
        assert!(std::fs::OpenOptions::new().write(true).open(&actual).is_err());
        let mut state = handoff.state.lock().unwrap();
        let ReservedHandoffState::Ready(finalizer) = &mut *state else { panic!("unwind lost the reserved owner"); };
        assert!(!finalizer.report().audio_complete);
        assert!(finalizer.approve_timing().is_err());
    }

    #[test]
    fn journaled_worker_publishes_manifest_before_samples_and_emits_distinct_durability() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let manifest = journal_manifest(&directory, "complete", 4);
        let mut engine = CaptureEngine::new(20, 2, 8).unwrap();
        let id = engine.request_journaled(0.2,10.0,vec![1],directory.clone(),manifest).unwrap();
        let journal_path = directory.join("complete.capture.json");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !journal_path.exists() {
            engine.poll_writers();
            assert!(engine.failure().is_none(), "writer failed before recording");
            assert!(Instant::now() < deadline, "manifest was not created");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(std::fs::metadata(directory.join("complete.wav")).unwrap().len(),58);
        let samples: Vec<f32> = (0..5).flat_map(|n| [n as f32, 100.0+n as f32]).collect();
        engine.accept(block(0,&samples,10.25,0.25)).unwrap();
        engine.finish(true);
        let mut events = Vec::new();
        wait_for_finish(&mut engine,&mut events);
        let report = events.iter().find_map(|event| match event {
            CaptureEvent::JournaledDurable { id: current, report, manifest_path, early:false }
                if *current == id && *manifest_path == journal_path => Some(report),
            _ => None,
        }).expect("journaled completion must have its own event");
        assert_eq!(report.durable_frames,4);
        assert_eq!(samples_in_wav(&report.path),vec![101.0,102.0,103.0,104.0]);
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::AudioDurable { .. })));
        let journal = ManifestStore::open(&journal_path).unwrap();
        assert_eq!(journal.snapshot().phase,ManifestPhase::AudioDurable);
        assert_eq!(journal.snapshot().durable_frames,4);
        let timing = journal.snapshot().timing.as_ref().expect("trigger timing must be durable");
        assert_eq!(timing.bounds,engine.snapshot(id).unwrap().bounds.unwrap());
        assert!(!timing.approved);
    }

    #[test]
    fn journaled_partial_preserves_source_fault_reason() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let manifest = journal_manifest(&directory, "partial", 20);
        let mut engine = CaptureEngine::new(20,2,8).unwrap();
        let id = engine.request_journaled(1.0,10.0,vec![1],directory.clone(),manifest).unwrap();
        engine.accept(block(0,&[1.0; 10],10.25,0.25)).unwrap();
        engine.fail_source("AUDCLNT_E_DEVICE_INVALIDATED".into());
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine,&mut events);
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::JournaledPartial { id: current, .. } if *current == id)));
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { .. })));
        let journal = ManifestStore::open(&directory.join("partial.capture.json")).unwrap();
        assert_eq!(journal.snapshot().phase,ManifestPhase::Partial);
        assert_eq!(journal.snapshot().failure.as_deref(),Some("AUDCLNT_E_DEVICE_INVALIDATED"));
        assert_eq!(journal.snapshot().durable_frames,4);
    }

    #[test]
    fn journal_conflict_fails_before_samples_and_preserves_existing_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let journal_path = directory.join("collision.capture.json");
        std::fs::write(&journal_path,b"do not overwrite").unwrap();
        let manifest = journal_manifest(&directory, "collision", 4);
        let mut engine = CaptureEngine::new(20,2,8).unwrap();
        engine.request_journaled(0.2,10.0,vec![1],directory.clone(),manifest).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.failure().is_none() {
            engine.poll_writers();
            assert!(Instant::now() < deadline, "writer failure was not reported");
            thread::sleep(Duration::from_millis(1));
        }
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine,&mut events);
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::StoreFailed { error, .. } if error.path.as_deref() == Some(directory.join("collision.wav").as_path()))));
        assert_eq!(std::fs::read(journal_path).unwrap(),b"do not overwrite");
        assert_eq!(std::fs::metadata(directory.join("collision.wav")).unwrap().len(),58);
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { .. })));
    }

    #[test]
    fn wav_sink_complete_with_any_reason_is_partial_but_normal_stop_is_not_storage_failure() {
        let temp = tempfile::tempdir().unwrap();
        let long_reason = format!("input fault: {}", "失".repeat(5000));
        for reason in ["device interrupted", "", "   ", long_reason.as_str()] {
            let mut writer = WavStore::create_unique(temp.path(), WavSpec {
                sample_rate:20, channels:1, expected_frames:4,
            }).unwrap();
            writer.append(&[1.0, 2.0, 3.0, 4.0]).unwrap();
            let report = <WavStore as Sink>::finish(&mut writer, FinishMode::Complete, Some(reason));
            assert_eq!(report.outcome, WavOutcome::Partial);
            assert_eq!((report.received_frames, report.written_frames, report.durable_frames), (4, 4, 4));
            let message = report.error.unwrap();
            assert!(!message.is_empty());
            assert!(message.len() <= MAX_SINK_ERROR_BYTES);
            assert!(if reason.trim().is_empty() { message.contains("empty or blank") }
                else { message.starts_with("device interrupted") || message.starts_with("input fault:") });
        }

        let mut writer = WavStore::create_unique(temp.path(), WavSpec {
            sample_rate:20, channels:1, expected_frames:4,
        }).unwrap();
        writer.append(&[1.0, 2.0, 3.0, 4.0]).unwrap();
        let stopped = <WavStore as Sink>::finish(&mut writer, FinishMode::Partial, Some("user stopped"));
        assert_eq!(stopped.outcome, WavOutcome::Partial);
        assert!(stopped.error.is_none());
    }

    #[test]
    fn journal_sink_keeps_both_bounded_utf8_failure_details() {
        let outer = format!("journal error: {}", "录".repeat(4000));
        let root = format!("disk error: {}", "错".repeat(4000));
        let wav = WavReport { path:"recoverable.wav".into(), expected_frames:4,
            received_frames:4, written_frames:4, durable_frames:4, header_durable:true,
            outcome:WavOutcome::Complete, error:Some(root) };
        let error = JournaledError { message:outer, wav_path:Some(wav.path.clone()),
            manifest_path:Some("recoverable.capture.json".into()),
            report:Some(crate::journaled_wav::JournaledReport { wav,
                manifest_path:"recoverable.capture.json".into(), published_phase:ManifestPhase::AudioDurable,
                audio_complete:true, envelope_durable:false, failure:None }) };
        let mapped = journal_finish_error(error, || panic!("existing error report must be preserved"));
        assert_eq!(mapped.outcome, WavOutcome::Partial);
        assert_eq!(mapped.durable_frames, 4);
        let message = mapped.error.unwrap();
        assert!(message.starts_with("journal error:"));
        assert!(message.contains("disk error:"));
        assert!(message.len() <= MAX_SINK_ERROR_BYTES);
        assert!(message.contains('…'));
    }

    #[test]
    fn sink_conflicting_finalize_is_partial_even_when_original_wav_completed() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let manifest = journal_manifest(&directory, "finished-conflict", 4);
        let journal_path = directory.join("finished-conflict.capture.json");
        let mut writer = JournaledWav::create_new(&directory, manifest.clone()).unwrap();
        JournaledWav::record_timing(&mut writer, history_bounds(2, 4)).unwrap();
        JournaledWav::append(&mut writer, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        let original = JournaledWav::finish(&mut writer, FinishMode::Complete, None).unwrap();
        assert_eq!(original.wav.outcome, WavOutcome::Complete);
        let wav_bytes = std::fs::read(&manifest.wav_path).unwrap();
        let journal_bytes = std::fs::read(&journal_path).unwrap();

        // The underlying error carries the prior complete WAV report. The
        // adapter must surface the conflict rather than reuse that outcome.
        let conflict = <JournaledWav as Sink>::finish(&mut writer, FinishMode::Partial, Some("source fault"));
        assert_eq!(conflict.outcome, WavOutcome::Partial);
        assert!(conflict.error.as_deref().is_some_and(|error| error.contains("conflicting finalization")));
        assert_eq!(conflict.path, original.wav.path);
        assert_eq!((conflict.expected_frames, conflict.received_frames, conflict.written_frames,
            conflict.durable_frames, conflict.header_durable),
            (original.wav.expected_frames, original.wav.received_frames, original.wav.written_frames,
                original.wav.durable_frames, original.wav.header_durable));
        assert_eq!(std::fs::read(&manifest.wav_path).unwrap(), wav_bytes);
        assert_eq!(std::fs::read(&journal_path).unwrap(), journal_bytes);
    }

    struct FailedFinalSink;
    impl Sink for FailedFinalSink {
        fn append(&mut self, _: &[f32]) -> Result<(), WavError> { Ok(()) }
        fn sync(&mut self) -> Result<WavReport, WavError> { Ok(self.report()) }
        fn finish(&mut self, _: FinishMode, _: Option<&str>) -> WavReport {
            let mut report = self.report();
            report.outcome = WavOutcome::Partial;
            report.error = Some("terminal manifest sync failed".into());
            report
        }
        fn report(&self) -> WavReport {
            WavReport { path:"recoverable.wav".into(), expected_frames:4, received_frames:4,
                written_frames:4, durable_frames:4, header_durable:true,
                outcome:WavOutcome::Recording, error:None }
        }
    }
    struct FailedFinalFactory;
    impl SinkFactory for FailedFinalFactory {
        fn create(&self, _: &Path, _: WavSpec) -> Result<Box<dyn Sink>, WavError> { Ok(Box::new(FailedFinalSink)) }
    }

    #[test]
    fn final_persistence_error_is_a_fault_not_only_a_partial_event() {
        let mut engine = CaptureEngine::with_factory(20,1,8,Arc::new(FailedFinalFactory)).unwrap();
        let id = engine.request(0.2,10.0,vec![0],".".into()).unwrap();
        engine.accept(block(0,&[1.0; 5],10.25,0.25)).unwrap();
        engine.finish(true);
        let mut events = Vec::new();
        persist_live_for_test(&mut engine, id, &mut events);
        wait_for_finish(&mut engine,&mut events);
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::StoreFailed { id: current, error } if *current == id && error.message.contains("terminal manifest sync failed"))));
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::Partial { id: current, .. } if *current == id)));
        assert!(engine.failure().is_some());
        assert!(!events.iter().any(|event| matches!(event, CaptureEvent::AudioDurable { .. })));
    }

    #[test]
    fn completed_window_retires_only_after_events_and_writer_exit_then_stream_can_continue() {
        let temp = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(20,1,8).unwrap();
        let first = engine.request(0.2,10.0,vec![0],temp.path().into()).unwrap();
        assert!(engine.retire(first).is_err());
        engine.accept(block(0,&[1.0; 5],10.25,0.25)).unwrap();
        engine.certify_wasapi_prefix(5);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            engine.poll_writers();
            let session = engine.sessions.get(&first).unwrap();
            if session.terminal && session.writer_thread.is_none() { break; }
            assert!(Instant::now() < deadline, "early writer did not exit");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(engine.retire(first).unwrap_err().contains("events"));
        let events = engine.take_events();
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::AudioDurableEarly { id, .. } if *id == first)));
        let snapshot = engine.retire(first).unwrap();
        assert!(snapshot.complete);
        assert_eq!(snapshot.retained_frames,4);
        assert!(engine.snapshot(first).is_err());
        let second = engine.request(0.2,10.25,vec![0],temp.path().into()).unwrap();
        assert_ne!(second,first);
        engine.accept(block(5,&[2.0; 5],10.5,0.25)).unwrap();
        engine.finish(true);
        let mut events = Vec::new();
        wait_for_finish(&mut engine,&mut events);
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::AudioDurable { id, .. } if *id == second)));
    }

    #[test]
    fn certified_session_stays_complete_when_later_shared_session_faults() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut engine = CaptureEngine::new(20, 2, 8).unwrap();
        let first = engine.request_journaled(0.2, 10.0, vec![1], directory.clone(),
            journal_manifest(&directory, "early-finished", 4)).unwrap();
        let second = engine.request_journaled(1.0, 10.0, vec![1], directory.clone(),
            journal_manifest(&directory, "later-fault", 20)).unwrap();
        engine.accept(block(0, &[1.0; 10], 10.25, 0.25)).unwrap();
        engine.certify_wasapi_prefix(5);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            engine.poll_writers();
            let session = &engine.sessions[&first];
            if session.terminal && session.writer_thread.is_none() { break; }
            assert!(Instant::now() < deadline, "certified writer did not exit");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(engine.retire(first).unwrap_err().contains("events"));
        engine.fail_source("injected later source fault".into());
        engine.finish(false);
        while !engine.settled() {
            assert!(Instant::now() < deadline, "partial writer did not exit");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(engine.retire(first).unwrap_err().contains("events"));
        assert!(engine.retire(second).unwrap_err().contains("events"));
        let events = engine.take_events();
        assert_eq!(events.iter().filter(|event| matches!(event,
            CaptureEvent::JournaledDurable { id, early: true, .. } if *id == first)).count(), 1);
        assert!(events.iter().any(|event| matches!(event,
            CaptureEvent::JournaledPartial { id, .. } if *id == second)));
        assert!(!events.iter().any(|event| matches!(event,
            CaptureEvent::JournaledDurable { id, .. } if *id == second)));
        assert!(events.iter().any(|event| matches!(event,
            CaptureEvent::SourceFailed { reason } if reason == "injected later source fault")));
        assert!(engine.retire(first).unwrap().complete);
        assert!(!engine.retire(second).unwrap().complete);
        let complete = ManifestStore::open(&directory.join("early-finished.capture.json")).unwrap();
        assert_eq!(complete.snapshot().phase, ManifestPhase::AudioDurable);
        let partial = ManifestStore::open(&directory.join("later-fault.capture.json")).unwrap();
        assert_eq!(partial.snapshot().phase, ManifestPhase::Partial);
        assert_eq!(partial.snapshot().failure.as_deref(), Some("injected later source fault"));
    }

    #[test]
    fn overlapping_sessions_receive_early_feedback_but_wait_for_shared_stop_and_disk() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(16, 2, 8).unwrap();
        let early = engine
            .request(0.5, 10.0, vec![1, 0], directory.path().into())
            .unwrap();
        let late = engine
            .request(0.75, 10.25, vec![0], directory.path().into())
            .unwrap();
        let data: Vec<f32> = (0..16)
            .flat_map(|frame| [frame as f32, 100.0 + frame as f32])
            .collect();
        let feedback_start = Instant::now();
        engine.accept(block(0, &data, 11.0, 1.0)).unwrap();
        let mut events = engine.take_events();
        assert!(events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioReceived { id, frames: 8 } if *id == early)));
        assert!(!events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioDurable { .. })));
        assert!(!engine.all_received());
        assert!(feedback_start.elapsed() < Duration::from_secs(1));

        let tail: Vec<f32> = (16..20)
            .flat_map(|frame| [frame as f32, 100.0 + frame as f32])
            .collect();
        engine.accept(block(16, &tail, 11.25, 0.25)).unwrap();
        events.extend(engine.take_events());
        assert!(events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioReceived { id, frames: 12 } if *id == late)));
        assert!(engine.all_received());
        engine.finish(true);
        wait_for_finish(&mut engine, &mut events);
        let early_report = events
            .iter()
            .find_map(|event| match event {
                CaptureEvent::AudioDurable { id, report } if *id == early => Some(report),
                _ => None,
            })
            .unwrap();
        let late_report = events
            .iter()
            .find_map(|event| match event {
                CaptureEvent::AudioDurable { id, report } if *id == late => Some(report),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (early_report.durable_frames, late_report.durable_frames),
            (8, 12)
        );
        let expected_early: Vec<f32> = (1..9).flat_map(|f| [100.0 + f as f32, f as f32]).collect();
        assert_eq!(samples_in_wav(&early_report.path), expected_early);
        assert_eq!(
            samples_in_wav(&late_report.path),
            (5..17).map(|f| f as f32).collect::<Vec<_>>()
        );
    }

    #[test]
    fn verified_wasapi_prefix_finalizes_short_window_while_long_one_continues() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(16, 1, 8).unwrap();
        let early = engine
            .request(0.5, 10.0, vec![0], directory.path().into())
            .unwrap();
        let late = engine
            .request(0.75, 10.25, vec![0], directory.path().into())
            .unwrap();
        let data: Vec<f32> = (0..16).map(|n| n as f32).collect();
        engine.accept(block(0, &data, 11.0, 1.0)).unwrap();
        engine.certify_wasapi_prefix(8); // early window ends at absolute sample 9
        assert!(!engine.sessions[&early].early_finalizing);
        engine.certify_wasapi_prefix(9);
        assert!(engine.sessions[&early].early_finalizing);
        assert!(!engine.sessions[&late].early_finalizing);
        assert!(!engine.all_received());
        let start = Instant::now();
        let deadline = start + Duration::from_secs(5);
        let mut events = Vec::new();
        loop {
            events.extend(engine.take_events());
            if events
                .iter()
                .any(|e| matches!(e, CaptureEvent::AudioDurableEarly { id, .. } if *id == early))
            {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        let report = events
            .iter()
            .find_map(|e| match e {
                CaptureEvent::AudioDurableEarly { id, report } if *id == early => Some(report),
                _ => None,
            })
            .unwrap();
        assert_eq!(report.durable_frames, 8);
        assert_eq!(
            samples_in_wav(&report.path),
            (1..9).map(|n| n as f32).collect::<Vec<_>>()
        );
        let tail: Vec<f32> = (16..20).map(|n| n as f32).collect();
        engine.accept(block(16, &tail, 11.25, 0.25)).unwrap();
        assert!(engine.all_received());
        engine.finish(true);
        wait_for_finish(&mut engine, &mut events);
        assert!(events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioDurable { id, .. } if *id == late)));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, CaptureEvent::AudioDurableEarly { id, .. } if *id == early))
                .count(),
            1
        );
    }

    struct FakeSink {
        report: WavReport,
        fail_append: bool,
        gate: Option<Arc<(Mutex<bool>, Condvar)>>,
        entered: Option<mpsc::Sender<()>>,
    }
    impl Sink for FakeSink {
        fn append(&mut self, data: &[f32]) -> Result<(), WavError> {
            if let Some(gate) = self.gate.take() {
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                }
                let (lock, condition) = &*gate;
                let mut ready = lock.lock().unwrap();
                while !*ready {
                    ready = condition.wait(ready).unwrap();
                }
            }
            self.report.received_frames += data.len() as u64;
            if self.fail_append {
                return Err(WavError {
                    path: Some(self.report.path.clone()),
                    message: "injected write failure".into(),
                });
            }
            self.report.written_frames += data.len() as u64;
            Ok(())
        }
        fn finish(&mut self, mode: FinishMode, _reason: Option<&str>) -> WavReport {
            self.report.outcome = if mode == FinishMode::Complete
                && self.report.written_frames == self.report.expected_frames
            {
                WavOutcome::Complete
            } else {
                WavOutcome::Partial
            };
            self.report.durable_frames = self.report.written_frames;
            self.report.clone()
        }
        fn report(&self) -> WavReport {
            self.report.clone()
        }
        fn sync(&mut self) -> Result<WavReport, WavError> {
            self.report.durable_frames = self.report.written_frames;
            Ok(self.report.clone())
        }
    }
    struct FakeFactory {
        fail_append: bool,
        gate: Option<Arc<(Mutex<bool>, Condvar)>>,
        entered: Mutex<Option<mpsc::Sender<()>>>,
    }
    impl SinkFactory for FakeFactory {
        fn create(&self, _: &Path, spec: WavSpec) -> Result<Box<dyn Sink>, WavError> {
            Ok(Box::new(FakeSink {
                report: WavReport {
                    path: "recoverable.wav".into(),
                    expected_frames: spec.expected_frames,
                    received_frames: 0,
                    written_frames: 0,
                    durable_frames: 0,
                    header_durable: true,
                    outcome: WavOutcome::Recording,
                    error: None,
                },
                fail_append: self.fail_append,
                gate: self.gate.clone(),
                entered: self.entered.lock().unwrap().take(),
            }))
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_writer_keeps_active_queue_and_sink_after_failure_or_panic() {
        struct PanicSink;
        impl Sink for PanicSink {
            fn append(&mut self, _: &[f32]) -> Result<(), WavError> { panic!("injected reserved writer panic") }
            fn finish(&mut self, _: FinishMode, _: Option<&str>) -> WavReport { self.report() }
            fn report(&self) -> WavReport { WavReport { path:"panic.wav".into(), expected_frames:4,
                received_frames:0, written_frames:0, durable_frames:0, header_durable:true,
                outcome:WavOutcome::Recording, error:None } }
            fn sync(&mut self) -> Result<WavReport, WavError> { Ok(self.report()) }
        }
        struct PanicFactory;
        impl SinkFactory for PanicFactory {
            fn create(&self, _: &Path, _: WavSpec) -> Result<Box<dyn Sink>, WavError> { Ok(Box::new(PanicSink)) }
        }
        for panic in [false, true] {
            let factory:Arc<dyn SinkFactory> = if panic { Arc::new(PanicFactory) } else {
                Arc::new(FakeFactory { fail_append:true, gate:None, entered:Mutex::new(None) })
            };
            let handoff = Arc::new(ReservedHandoff { state:Mutex::new(ReservedHandoffState::Running),
                custody:Mutex::new(None) });
            let budget = Arc::new(HistoryBudget { limit:64, used:AtomicUsize::new(0) });
            let payload = Arc::new(HistoryPayload { samples:vec![0.25].into_boxed_slice(),
                _lease:budget.reserve(4).unwrap() });
            let (sender, receiver) = mpsc::sync_channel(4);
            assert!(sender.try_send(WriterCommand::Data { start:0, frames:1, payload:Arc::clone(&payload) }).is_ok());
            assert!(sender.try_send(WriterCommand::Data { start:1, frames:1, payload:Arc::clone(&payload) }).is_ok());
            drop(sender);
            let (events, received) = mpsc::channel();
            run_reserved_writer(1, PathBuf::from("."), WavSpec { sample_rate:20, channels:1, expected_frames:4 },
                factory, receiver, events, Duration::from_secs(2), Arc::clone(&handoff));
            assert!(received.try_iter().any(|event| matches!(event, WriterEvent::Failed { .. })));
            let mut held = handoff.custody.lock().unwrap();
            let custody = held.as_mut().expect("failed writer custody must remain held");
            assert!(custody.sink.is_some());
            assert!(matches!(&custody.active, Some(WriterCommand::Data { payload:active, .. }) if Arc::ptr_eq(active, &payload)));
            assert!(matches!(custody.receiver.try_recv(), Ok(WriterCommand::Data { payload:queued, .. }) if Arc::ptr_eq(&queued, &payload)));
            drop(held);
            assert!(!reserved_writer_custody_clear(&handoff));
        }
    }

    #[cfg(windows)]
    #[test]
    fn reserved_diagnostic_marker_with_trailing_data_never_acknowledges() {
        let factory:Arc<dyn SinkFactory> = Arc::new(FakeFactory { fail_append:false, gate:None, entered:Mutex::new(None) });
        let handoff = Arc::new(ReservedHandoff { state:Mutex::new(ReservedHandoffState::Running), custody:Mutex::new(None) });
        let budget = Arc::new(HistoryBudget { limit:64, used:AtomicUsize::new(0) });
        let payload = Arc::new(HistoryPayload { samples:vec![0.25].into_boxed_slice(), _lease:budget.reserve(4).unwrap() });
        let (reply, acknowledgement) = mpsc::sync_channel(1);
        let (sender, receiver) = mpsc::sync_channel(4);
        assert!(sender.try_send(WriterCommand::DiagnosticPartial { authority:Arc::new(()), marker:Arc::new(()), reply,
            panic_after_ack:false }).is_ok());
        assert!(sender.try_send(WriterCommand::Data { start:0, frames:1, payload:Arc::clone(&payload) }).is_ok());
        drop(sender);
        let (events, _) = mpsc::channel();
        run_reserved_writer(1, PathBuf::from("."), WavSpec { sample_rate:20, channels:1, expected_frames:4 },
            factory, receiver, events, Duration::from_secs(2), Arc::clone(&handoff));
        let held = handoff.custody.lock().unwrap();
        let custody = held.as_ref().expect("trailing command must retain custody");
        assert!(matches!(&custody.active, Some(WriterCommand::DiagnosticPartial { .. })));
        assert!(matches!(&custody.trailing, Some(WriterCommand::Data { payload:held, .. }) if Arc::ptr_eq(held, &payload)));
        assert!(matches!(acknowledgement.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[cfg(windows)]
    #[test]
    fn reserved_writer_ack_then_unwind_retains_custody_even_when_join_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (worker, _, prepared, _registry) = synthetic_fresh_reserved_worker(
            &directory, crate::cpal_input::HostKind::Wasapi, MANUAL_TEST_REQUEST,
        );
        let handoff = Arc::clone(&prepared.factory.handoff);
        let factory:Arc<dyn SinkFactory> = prepared.factory.clone();
        let spec = prepared.factory.spec;
        let (reply, acknowledgement) = mpsc::sync_channel(1);
        let (sender, receiver) = mpsc::sync_channel(2);
        assert!(sender.try_send(WriterCommand::DiagnosticPartial {
            authority:Arc::new(()), marker:Arc::new(()), reply, panic_after_ack:true,
        }).is_ok());
        let (events, _) = mpsc::channel();
        let thread_handoff = Arc::clone(&handoff);
        let writer = thread::spawn(move || run_reserved_writer(1, directory, spec, factory, receiver,
            events, Duration::from_secs(2), thread_handoff));
        let acknowledgement = acknowledgement.recv_timeout(Duration::from_secs(5)).expect("explicit ack precedes injected unwind");
        assert!(writer.join().is_ok(), "the inner panic is caught before thread exit");
        {
            let state = handoff.state.lock().unwrap();
            let ReservedHandoffState::Ready(finalizer) = &*state else { panic!("the original finalizer must remain held") };
            assert_eq!(finalizer.report().wav, acknowledgement.report);
        }
        {
            let custody = handoff.custody.lock().unwrap();
            let custody = custody.as_ref().expect("post-ack panic must retain writer custody");
            assert!(matches!(&custody.active, Some(WriterCommand::DiagnosticPartial { .. })));
            assert!(custody.returned_failure.is_none(), "an unwind after ack is not a returned append/sync failure");
        }
        assert!(!reserved_writer_custody_clear(&handoff),
            "a successful join plus ack cannot override retained custody");
        drop((sender, handoff, prepared, worker));
    }

    #[cfg(windows)]
    #[test]
    fn known_writer_custody_only_drops_exact_live_duplicates_after_join() {
        for case in 0..5 {
            let mut engine = CaptureEngine::new(20, 1, 4).unwrap();
            let id = engine.coordinator.request(0.2, 0.0).unwrap();
            install_manual_recovery_session(&mut engine, id, 4, "retained.wav");
            let original = Arc::clone(&engine.sessions[&id].live_recovery[0].payload);
            let other = Arc::new(HistoryPayload { samples:vec![1.0,2.0,3.0,4.0].into_boxed_slice(),
                _lease:engine.history_budget.reserve(16).unwrap() });
            let mismatch = match case {
                0 => WriterCommand::Timing(history_bounds(0, 4)),
                1 => WriterCommand::Data { start:1, frames:4, payload:Arc::clone(&original) },
                2 => WriterCommand::Data { start:0, frames:4, payload:Arc::clone(&other) },
                3 => WriterCommand::Finish { mode:FinishMode::Partial, reason:Some("operator reason".into()), operator_prefix_frames:Some(4) },
                _ => WriterCommand::Data { start:0, frames:4, payload:Arc::clone(&original) },
            };
            let (sender, receiver) = mpsc::sync_channel(4);
            assert!(sender.try_send(WriterCommand::Data { start:0, frames:4, payload:Arc::clone(&original) }).is_ok());
            assert!(sender.try_send(mismatch).is_ok());
            assert!(sender.try_send(WriterCommand::Data { start:0, frames:4, payload:Arc::clone(&original) }).is_ok());
            let handoff = Arc::new(ReservedHandoff { state:Mutex::new(ReservedHandoffState::Running),
                custody:Mutex::new(Some(ReservedWriterCustody { receiver,
                    active:Some(WriterCommand::Data { start:0, frames:4, payload:Arc::clone(&original) }),
                    trailing:None, queued:VecDeque::new(), sink:None, returned_failure:None })) });
            {
                let session = engine.sessions.get_mut(&id).unwrap();
                session.reserved_handoff = Some(Arc::clone(&handoff));
                session.terminal = true;
                session.failed = true;
                session.writer_joined = true;
            }
            let session = &engine.sessions[&id];
            assert!(reconcile_reserved_writer_custody(session, false).is_err(), "producer must be closed");
            assert!(handoff.custody.lock().unwrap().as_ref().unwrap().active.is_some());
            let result = reconcile_reserved_writer_custody(session, true);
            assert!(Arc::ptr_eq(&session.live_recovery[0].payload, &original), "ledger must still own its original Arc");
            assert_eq!(&*session.live_recovery[0].payload.samples, &[1.0,2.0,3.0,4.0]);
            if case == 4 {
                assert!(result.is_ok());
                assert!(reserved_writer_custody_clear(&handoff));
            } else {
                assert!(result.is_err());
                let mut guard = handoff.custody.lock().unwrap();
                let custody = guard.as_mut().expect("the first nonmatching command must stay owned");
                assert!(custody.active.is_none(), "only the exact active duplicate was released");
                assert!(custody.trailing.is_some(), "the nonmatching command must be retained");
                let later = custody.receiver.try_recv().expect("later queued data must remain owned");
                assert!(matches!(&later, WriterCommand::Data { payload, .. } if Arc::ptr_eq(payload, &original)));
                custody.active = Some(later);
                drop(guard);
                assert!(reconcile_reserved_writer_custody(session, true).is_err());
                assert!(!reserved_writer_custody_clear(&handoff));
            }
            drop(sender);
        }
    }

    struct TimingGateSink {
        inner: FakeSink,
        gate: Arc<(Mutex<bool>, Condvar)>,
        entered: mpsc::Sender<()>,
        trace: Arc<Mutex<Vec<&'static str>>>,
        fail_timing: bool,
    }
    impl Sink for TimingGateSink {
        fn record_timing(&mut self, _: CaptureBounds) -> Result<(), WavError> {
            self.trace.lock().unwrap().push("timing-start");
            self.entered.send(()).unwrap();
            let (lock, wake) = &*self.gate;
            let mut ready = lock.lock().unwrap();
            while !*ready { ready = wake.wait(ready).unwrap(); }
            if self.fail_timing {
                self.trace.lock().unwrap().push("timing-failed");
                Err(WavError { path: Some(self.inner.report.path.clone()), message: "injected timing failure".into() })
            } else {
                self.trace.lock().unwrap().push("timing-durable");
                Ok(())
            }
        }
        fn append(&mut self, data: &[f32]) -> Result<(), WavError> {
            self.trace.lock().unwrap().push("append");
            self.inner.append(data)
        }
        fn finish(&mut self, mode: FinishMode, reason: Option<&str>) -> WavReport {
            self.trace.lock().unwrap().push(if mode == FinishMode::Complete { "finish-complete" } else { "finish-partial" });
            self.inner.finish(mode, reason)
        }
        fn report(&self) -> WavReport { self.inner.report() }
        fn sync(&mut self) -> Result<WavReport, WavError> { self.inner.sync() }
    }

    struct TimingGateFactory {
        gate: Arc<(Mutex<bool>, Condvar)>,
        entered: mpsc::Sender<()>,
        trace: Arc<Mutex<Vec<&'static str>>>,
        fail_timing: bool,
    }
    impl SinkFactory for TimingGateFactory {
        fn create(&self, _: &Path, spec: WavSpec) -> Result<Box<dyn Sink>, WavError> {
            Ok(Box::new(TimingGateSink {
                inner: FakeSink {
                    report: WavReport { path: "timing-test.wav".into(), expected_frames: spec.expected_frames,
                        received_frames: 0, written_frames: 0, durable_frames: 0, header_durable: true,
                        outcome: WavOutcome::Recording, error: None },
                    fail_append: false, gate: None, entered: None,
                },
                gate: self.gate.clone(), entered: self.entered.clone(), trace: self.trace.clone(),
                fail_timing: self.fail_timing,
            }))
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum SeedFailure { Factory, Timing, Append, Sync, Panic }
    struct SeedFailureFactory(SeedFailure);
    struct SeedFailureSink { stage: SeedFailure, report: WavReport }
    impl SinkFactory for SeedFailureFactory {
        fn create(&self, _: &Path, spec: WavSpec) -> Result<Box<dyn Sink>, WavError> {
            if matches!(self.0, SeedFailure::Factory) {
                return Err(WavError { path: None, message: "injected factory failure".into() });
            }
            Ok(Box::new(SeedFailureSink { stage: self.0, report: WavReport {
                path: "failed-seed.wav".into(), expected_frames: spec.expected_frames,
                received_frames: 0, written_frames: 0, durable_frames: 0,
                header_durable: false, outcome: WavOutcome::Recording, error: None,
            } }))
        }
    }
    impl Sink for SeedFailureSink {
        fn record_timing(&mut self, _: CaptureBounds) -> Result<(), WavError> {
            if matches!(self.stage, SeedFailure::Timing) {
                return Err(WavError { path: Some(self.report.path.clone()), message: "injected timing failure".into() });
            }
            Ok(())
        }
        fn append(&mut self, data: &[f32]) -> Result<(), WavError> {
            if matches!(self.stage, SeedFailure::Panic) { panic!("injected writer panic"); }
            if matches!(self.stage, SeedFailure::Append) {
                return Err(WavError { path: Some(self.report.path.clone()), message: "injected partial append failure".into() });
            }
            self.report.received_frames += data.len() as u64;
            self.report.written_frames += data.len() as u64;
            Ok(())
        }
        fn sync(&mut self) -> Result<WavReport, WavError> {
            Err(WavError { path: Some(self.report.path.clone()), message: "injected sync failure".into() })
        }
        fn finish(&mut self, _: FinishMode, _: Option<&str>) -> WavReport {
            self.report.outcome = WavOutcome::Partial;
            self.report.error = Some("injected unsynchronized writer".into());
            self.report.clone()
        }
        fn report(&self) -> WavReport { self.report.clone() }
    }

    #[test]
    fn failed_history_writers_retain_budgeted_recovery_until_explicit_persistence() {
        use std::io::Write;
        for stage in [SeedFailure::Factory, SeedFailure::Timing, SeedFailure::Append,
            SeedFailure::Sync, SeedFailure::Panic] {
            let directory = tempfile::tempdir().unwrap();
            let (mut engine, mut ring, _) = history_setup(1);
            engine.set_checkpoint_interval(Duration::from_millis(1)).unwrap();
            let pin = ring.pin(7, 4..10).unwrap();
            let id = engine.request_history_inner(history_bounds(3, 12), vec![0], directory.path().into(),
                Arc::new(SeedFailureFactory(stage)), None, &mut ring, 7, Some(pin),
                |sender, command| sender.try_send(command), acknowledge_history_pin).unwrap();
            let mut events = Vec::new();
            wait_history_writer_stopped(&mut engine, id, &mut events);
            assert!(events.iter().any(|event| matches!(event, CaptureEvent::StoreFailed { id: current, .. } if *current == id)), "stage {stage:?}");
            assert_eq!(engine.history_batch_bytes(), 24, "stage {stage:?}");
            assert!(engine.retire(id).unwrap_err().contains("recovery"));
            assert!(!engine.shutdown(Duration::ZERO).writers_settled);
            let recovery = engine.history_recovery(id).unwrap();
            assert_eq!(recovery.samples(), [4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
            assert_eq!((recovery.capture_id, recovery.frames, recovery.channels.as_slice()), (id, 6, &[0][..]));
            let path = directory.path().join("explicit-recovery.bin");
            let mut file = std::fs::File::create(&path).unwrap();
            for sample in recovery.samples() { file.write_all(&sample.to_le_bytes()).unwrap(); }
            file.sync_all().unwrap();
            engine.acknowledge_history_recovery_persisted(id).unwrap();
            assert_eq!(engine.history_batch_bytes(), 24); // recovery handle still owns it
            drop(recovery);
            assert_eq!(engine.history_batch_bytes(), 0);
            assert!(engine.shutdown(Duration::from_secs(2)).writers_settled);
        }
    }

    #[test]
    fn history_seed_waits_for_timing_and_obeys_byte_budget() {
        for fail_timing in [false, true] {
            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            let trace = Arc::new(Mutex::new(Vec::new()));
            let (entered, observed) = mpsc::channel();
            let factory: Arc<dyn SinkFactory> = Arc::new(TimingGateFactory {
                gate: gate.clone(), entered, trace: trace.clone(), fail_timing,
            });
            let (mut engine, mut ring, _) = history_setup(1);
            engine.set_history_batch_limit(16).unwrap();
            let first_pin = ring.pin(7, 3..7).unwrap();
            let held_pin = ring.pin(7, 3..7).unwrap();
            let id = engine.request_history_inner(history_bounds(2, 4), vec![0], ".".into(), factory,
                Some("timing-test.capture.json".into()), &mut ring, 7, Some(first_pin),
                |sender, command| sender.try_send(command), acknowledge_history_pin).unwrap();
            observed.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(*trace.lock().unwrap(), vec!["timing-start"]);
            assert_eq!(engine.history_batch_bytes(), 16);
            let blocked = engine.request_history(history_bounds(2, 4), vec![0], ".".into(),
                &mut ring, 7, Some(held_pin));
            assert!(blocked.unwrap_err().contains("budget"));
            assert_eq!(ring.pin_range(held_pin), Ok(3..7));
            engine.finish(true);
            {
                let (lock, wake) = &*gate;
                *lock.lock().unwrap() = true;
                wake.notify_all();
            }
            let mut events = Vec::new();
            if fail_timing {
                wait_history_writer_stopped(&mut engine, id, &mut events);
                assert!(!engine.settled());
                let recovery = engine.history_recovery(id).unwrap();
                assert_eq!(recovery.samples(), [3.0, 4.0, 5.0, 6.0]);
                engine.acknowledge_history_recovery_persisted(id).unwrap();
                drop(recovery);
            }
            wait_for_finish(&mut engine, &mut events);
            assert_eq!(engine.history_batch_bytes(), 0);
            if fail_timing {
                assert_eq!(*trace.lock().unwrap(), vec!["timing-start", "timing-failed", "finish-partial"]);
                assert!(!events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { id: current, .. } if *current == id)));
            } else {
                assert_eq!(*trace.lock().unwrap(), vec!["timing-start", "timing-durable", "append", "finish-complete"]);
                assert!(events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { id: current, .. } if *current == id)));
            }
        }
        let budget = Arc::new(HistoryBudget { limit: usize::MAX, used: AtomicUsize::new(0) });
        assert!(budget.reserve(MAX_PROCESS_HISTORY_BYTES + 1).is_err());
        assert_eq!(budget.used.load(Ordering::Acquire), 0);
    }

    #[test]
    fn history_copy_is_released_after_checkpoint_without_waiting_for_finish() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered, observed) = mpsc::channel();
        let factory: Arc<dyn SinkFactory> = Arc::new(FakeFactory {
            fail_append: false, gate: Some(gate.clone()), entered: Mutex::new(Some(entered)),
        });
        let (mut engine, mut ring, _) = history_setup(1);
        engine.set_checkpoint_interval(Duration::from_millis(1)).unwrap();
        let pin = ring.pin(7, 4..10).unwrap();
        let id = engine.request_history_inner(history_bounds(3, 12), vec![0], ".".into(), factory,
            None, &mut ring, 7, Some(pin), |sender, command| sender.try_send(command), acknowledge_history_pin).unwrap();
        observed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(engine.history_batch_bytes(), 24);
        {
            let (lock, wake) = &*gate;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        while engine.history_batch_bytes() != 0 {
            events.extend(engine.take_events());
            assert!(Instant::now() < deadline, "history checkpoint did not release its copy");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(events.iter().any(|event| matches!(event, CaptureEvent::DurableProgress { id: current, frames:6 } if *current == id)));
        assert!(engine.history_recovery(id).is_err()); // writer still active
        engine.finish(false);
        wait_for_finish(&mut engine, &mut events);
    }

    fn exercise_timing_gate(fail_timing: bool) {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (entered, observed) = mpsc::channel();
        let factory: Arc<dyn SinkFactory> = Arc::new(TimingGateFactory {
            gate: gate.clone(), entered, trace: trace.clone(), fail_timing,
        });
        let mut engine = CaptureEngine::new(20, 1, 8).unwrap();
        let id = engine.request_with_factory(0.2, CaptureStart::Trigger(10.0), vec![0], ".".into(), factory,
            Some("timing-test.capture.json".into())).unwrap();
        // Timing and the same block's samples are queued without blocking the
        // ingest thread; the writer remains held inside the timing barrier.
        engine.accept(block(0, &[1.0; 5], 10.25, 0.25)).unwrap();
        observed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(*trace.lock().unwrap(), vec!["timing-start"]);
        engine.finish(true);
        assert_eq!(*trace.lock().unwrap(), vec!["timing-start"]);
        {
            let (lock, wake) = &*gate;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
        let mut events = Vec::new();
        if fail_timing { persist_live_for_test(&mut engine, id, &mut events); }
        wait_for_finish(&mut engine, &mut events);
        if fail_timing {
            assert_eq!(*trace.lock().unwrap(), vec!["timing-start", "timing-failed", "finish-partial"]);
            assert!(events.iter().any(|event| matches!(event,
                CaptureEvent::StoreFailed { id: current, error } if *current == id && error.message.contains("timing"))));
            assert!(events.iter().any(|event| matches!(event,
                CaptureEvent::JournaledPartial { id: current, .. } if *current == id)));
            assert!(!events.iter().any(|event| matches!(event, CaptureEvent::JournaledDurable { .. })));
        } else {
            assert_eq!(*trace.lock().unwrap(), vec!["timing-start", "timing-durable", "append", "finish-complete"]);
            assert!(events.iter().any(|event| matches!(event,
                CaptureEvent::JournaledDurable { id: current, .. } if *current == id)));
        }
    }

    #[test]
    fn pending_samples_wait_until_timing_is_durable() { exercise_timing_gate(false); }

    #[test]
    fn timing_failure_stops_queued_samples_and_reports_partial() { exercise_timing_gate(true); }

    #[test]
    fn failed_write_returns_recovery_report_and_never_durable_success() {
        let factory = Arc::new(FakeFactory {
            fail_append: true,
            gate: None,
            entered: Mutex::new(None),
        });
        let mut engine = CaptureEngine::with_factory(20, 1, 8, factory).unwrap();
        let id = engine.request(1.0, 10.0, vec![0], ".".into()).unwrap();
        engine.accept(block(0, &[1.0; 5], 10.25, 0.25)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        while engine.failure().is_none() {
            events.extend(engine.take_events());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        engine.finish(false);
        persist_live_for_test(&mut engine, id, &mut events);
        wait_for_finish(&mut engine, &mut events);
        assert!(events
            .iter()
            .any(|e| matches!(e, CaptureEvent::StoreFailed { id: failed, .. } if *failed == id)));
        assert!(events.iter().any(|e| matches!(e, CaptureEvent::Partial { id: partial, report } if *partial == id && report.path == PathBuf::from("recoverable.wav"))));
        assert!(!events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioDurable { .. })));
    }

    #[test]
    fn slow_disk_never_blocks_ingest_and_full_queue_fails_explicitly() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let factory = Arc::new(FakeFactory {
            fail_append: false,
            gate: Some(gate.clone()),
            entered: Mutex::new(Some(entered_tx)),
        });
        let mut engine = CaptureEngine::with_factory(20, 1, 1, factory).unwrap();
        engine.request(1.0, 10.0, vec![0], ".".into()).unwrap();
        engine.accept(block(0, &[1.0; 5], 10.25, 0.25)).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        engine.accept(block(5, &[2.0; 5], 10.5, 0.25)).unwrap();
        let start = Instant::now();
        let failure = engine.accept(block(10, &[3.0; 5], 10.75, 0.25));
        assert!(failure.unwrap_err().contains("queue full"));
        assert!(start.elapsed() < Duration::from_secs(1));
        {
            let (lock, condition) = &*gate;
            *lock.lock().unwrap() = true;
            condition.notify_all();
        }
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        assert!(events
            .iter()
            .any(|e| matches!(e, CaptureEvent::Partial { .. })));
        assert!(!events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioDurable { .. })));
    }

    #[test]
    fn explicit_shutdown_waits_for_writer_and_reports_timeout_without_success() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let factory = Arc::new(FakeFactory {
            fail_append: false,
            gate: Some(gate.clone()),
            entered: Mutex::new(Some(entered_tx)),
        });
        let mut engine = CaptureEngine::with_factory(20, 1, 1, factory).unwrap();
        engine.request(1.0, 10.0, vec![0], ".".into()).unwrap();
        engine.accept(block(0, &[1.0; 5], 10.25, 0.25)).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let first = engine.shutdown(Duration::from_millis(10));
        assert!(!first.writers_settled);
        assert!(!first.events.iter().any(|event| matches!(
            event,
            CaptureEvent::AudioDurable { .. } | CaptureEvent::AudioDurableEarly { .. }
        )));
        {
            let (lock, condition) = &*gate;
            *lock.lock().unwrap() = true;
            condition.notify_all();
        }
        let finished = engine.shutdown(Duration::from_secs(2));
        assert!(finished.writers_settled);
        assert!(finished
            .events
            .iter()
            .any(|event| matches!(event, CaptureEvent::Partial { .. })));
    }

    #[test]
    fn shutdown_does_not_confirm_until_reported_writer_thread_has_exited() {
        let mut engine = CaptureEngine::new(20, 1, 1).unwrap();
        let id = engine.coordinator.request(0.5, 10.0).unwrap();
        let (command_tx, _command_rx) = mpsc::sync_channel(1);
        let (finish_tx, finish_rx) = mpsc::channel::<()>();
        let writer_thread = thread::spawn(move || {
            let _ = finish_rx.recv();
        });
        engine.sessions.insert(
            id,
            Session {
                channels: vec![0],
                expected_frames: 10,
                writer: command_tx,
                received_announced: false,
                pending_finish: None,
                finish_sent: None,
                terminal: false,
                path: None,
                manifest_path: None,
                timing_announced: false,
                recovery_report_pending: false,
                pending_data: VecDeque::new(),
                pending_samples: 0,
                failed: false,
                early_finalizing: false,
                writer_thread: Some(writer_thread),
                writer_joined: false,
                writer_join_failed: false,
                history_recovery: None,
                live_recovery: VecDeque::new(),
                live_recovery_samples: 0,
                durable_through: 0,
                stream_generation: None,
                recovery_identity: None,
                #[cfg(windows)] reserved_handoff: None,
            },
        );
        let report = WavReport {
            path: "completed.wav".into(),
            expected_frames: 10,
            received_frames: 10,
            written_frames: 10,
            durable_frames: 10,
            header_durable: true,
            outcome: WavOutcome::Complete,
            error: None,
        };
        engine
            .writer_events_tx
            .send(WriterEvent::Finished { id, report, envelope:None })
            .unwrap();
        engine.finishing = true;
        assert!(!engine.settled(), "a report alone does not join the writer");
        finish_tx.send(()).unwrap();
        let result = engine.shutdown(Duration::from_secs(2));
        assert!(result.writers_settled);
    }

    struct SignalingSink {
        inner: FakeSink,
        sent: mpsc::Sender<()>,
    }
    impl Sink for SignalingSink {
        fn append(&mut self, data: &[f32]) -> Result<(), WavError> {
            let result = self.inner.append(data);
            let _ = self.sent.send(());
            result
        }
        fn finish(&mut self, mode: FinishMode, reason: Option<&str>) -> WavReport {
            self.inner.finish(mode, reason)
        }
        fn report(&self) -> WavReport {
            self.inner.report()
        }
        fn sync(&mut self) -> Result<WavReport, WavError> {
            self.inner.sync()
        }
    }

    struct MixedFactory {
        gate: Arc<(Mutex<bool>, Condvar)>,
        slow_started: Mutex<Option<mpsc::Sender<()>>>,
        fast_written: mpsc::Sender<()>,
    }
    impl SinkFactory for MixedFactory {
        fn create(&self, path: &Path, spec: WavSpec) -> Result<Box<dyn Sink>, WavError> {
            let slow = path.ends_with("slow");
            let sink = FakeSink {
                report: WavReport {
                    path: path.join("recoverable.wav"),
                    expected_frames: spec.expected_frames,
                    received_frames: 0,
                    written_frames: 0,
                    durable_frames: 0,
                    header_durable: true,
                    outcome: WavOutcome::Recording,
                    error: None,
                },
                fail_append: false,
                gate: slow.then(|| self.gate.clone()),
                entered: if slow {
                    self.slow_started.lock().unwrap().take()
                } else {
                    None
                },
            };
            if slow {
                Ok(Box::new(sink))
            } else {
                Ok(Box::new(SignalingSink {
                    inner: sink,
                    sent: self.fast_written.clone(),
                }))
            }
        }
    }

    #[test]
    fn one_slow_writer_preserves_its_pending_block_and_other_session_prefix() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (slow_tx, slow_rx) = mpsc::channel();
        let (fast_tx, fast_rx) = mpsc::channel();
        let factory = Arc::new(MixedFactory {
            gate: gate.clone(),
            slow_started: Mutex::new(Some(slow_tx)),
            fast_written: fast_tx,
        });
        let mut engine = CaptureEngine::with_factory(20, 1, 1, factory).unwrap();
        let slow = engine.request(1.0, 10.0, vec![0], "slow".into()).unwrap();
        let fast = engine.request(1.0, 10.0, vec![0], "fast".into()).unwrap();
        engine.accept(block(0, &[1.0; 5], 10.25, 0.25)).unwrap();
        slow_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        fast_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        engine.accept(block(5, &[2.0; 5], 10.5, 0.25)).unwrap();
        fast_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(engine
            .accept(block(10, &[3.0; 5], 10.75, 0.25))
            .unwrap_err()
            .contains("queue full"));
        fast_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        engine
            .accept_partial(block(15, &[4.0; 5], 11.0, 0.25))
            .unwrap();
        fast_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        {
            let (lock, condition) = &*gate;
            *lock.lock().unwrap() = true;
            condition.notify_all();
        }
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        for id in [slow, fast] {
            let report = events
                .iter()
                .find_map(|e| match e {
                    CaptureEvent::Partial {
                        id: event_id,
                        report,
                    } if *event_id == id => Some(report),
                    _ => None,
                })
                .unwrap();
            assert_eq!(report.durable_frames, 19);
        }
        assert!(!events.iter().any(|e| matches!(
            e,
            CaptureEvent::AudioDurable { .. } | CaptureEvent::AudioDurableEarly { .. }
        )));
    }

    #[test]
    fn unclean_stop_preserves_partial_wav_instead_of_claiming_completion() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(20, 1, 8).unwrap();
        engine
            .request(0.5, 10.0, vec![0], directory.path().into())
            .unwrap();
        engine.accept(block(0, &[0.5; 5], 10.25, 0.25)).unwrap();
        engine.fail_source("device disconnected".into());
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        let report = events
            .iter()
            .find_map(|e| match e {
                CaptureEvent::Partial { report, .. } => Some(report),
                _ => None,
            })
            .unwrap();
        assert_eq!(report.durable_frames, 4);
        assert_eq!(samples_in_wav(&report.path), vec![0.5; 4]);
        assert!(!events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioDurable { .. })));
    }

    #[test]
    fn queued_blocks_after_device_fault_are_saved_only_as_unconfirmed_partial() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(20, 1, 8).unwrap();
        engine
            .request(0.5, 10.0, vec![0], directory.path().into())
            .unwrap();
        engine.accept(block(0, &[1.0; 5], 10.25, 0.25)).unwrap();
        engine.fail_source("device discontinuity".into());
        engine
            .accept_partial(block(5, &[2.0; 5], 10.5, 0.25))
            .unwrap();
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        let report = events
            .iter()
            .find_map(|e| match e {
                CaptureEvent::Partial { report, .. } => Some(report),
                _ => None,
            })
            .unwrap();
        assert_eq!(report.durable_frames, 9);
        assert_eq!(
            samples_in_wav(&report.path),
            [vec![1.0; 4], vec![2.0; 5]].concat()
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioDurable { .. })));
    }

    #[test]
    fn fault_after_last_frame_prevents_final_complete_result() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(20, 1, 8).unwrap();
        engine
            .request(0.2, 10.0, vec![0], directory.path().into())
            .unwrap();
        engine.accept(block(0, &[1.0; 5], 10.25, 0.25)).unwrap();
        assert!(engine.all_received());
        engine.fail_source("late backend discontinuity".into());
        engine.finish(true);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
        assert!(events
            .iter()
            .any(|e| matches!(e, CaptureEvent::Partial { .. })));
        assert!(!events
            .iter()
            .any(|e| matches!(e, CaptureEvent::AudioDurable { .. })));
    }

    #[test]
    fn periodic_checkpoint_persists_header_and_prefix_before_session_end() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = CaptureEngine::new(20, 1, 8).unwrap();
        engine
            .set_checkpoint_interval(Duration::from_millis(1))
            .unwrap();
        let id = engine
            .request(1.0, 10.0, vec![0], directory.path().into())
            .unwrap();
        thread::sleep(Duration::from_millis(3));
        engine.accept(block(0, &[0.25; 5], 10.25, 0.25)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut checkpoint = None;
        while checkpoint.is_none() {
            for event in engine.take_events() {
                if let CaptureEvent::DurableProgress {
                    id: event_id,
                    frames,
                } = event
                {
                    if event_id == id {
                        checkpoint = Some(frames);
                    }
                }
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(checkpoint, Some(4));
        let path = std::fs::read_dir(directory.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(samples_in_wav(&path), vec![0.25; 4]);
        engine.finish(false);
        let mut events = Vec::new();
        wait_for_finish(&mut engine, &mut events);
    }
}
