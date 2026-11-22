//! Experimental validation of one whole, stopped CPAL input block against a
//! locked recovery file. This module is not wired into the actor or RPC.
//!
//! Validation only borrows the current worker; it never enables raw diversion,
//! acknowledges input, or releases samples. A successful guard holds the
//! exclusive worker borrow and the locked receipt together, so its result is
//! not a transferable authorization for any other block. Dropping the guard
//! releases the borrow but does not acknowledge anything. JCR v1 does not
//! store whether a block was already committed to the engine: this status
//! remains unknown and the result must never authorize release. All v1 raw
//! owner metadata is diagnostic only: a panic may have left it partially
//! updated, even when its serialized values match a later in-memory snapshot.
//!
//! Future integration must make confirmation and timeout/cancellation one
//! actor-owned transaction, and must not allow callers to bypass it through
//! the worker's existing standalone acknowledgement API. Source generations
//! must be uniquely assigned across restarts by a trusted owner. The worker
//! currently exposes parsed manifests, not the exact original JSON bytes; this
//! verifier compares their deterministic, bit-preserving serialization, not
//! byte-for-byte reservation input. The worker's current metadata method clones
//! its owner list before this module can enforce the serialized-size limit;
//! production needs a bounded, frozen owner snapshot API. It makes no
//! physical-timing claim.

#![cfg(windows)]

use std::fmt;
use std::io::{self, Write};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::capture_worker::{CpalCaptureWorker, InputCommitState, RawInputRecovery, RecoveryMetadata, SourceRecoveryStatus};
use crate::cpal_input::{InputFault, WasapiQpcDiagnostic, WasapiQpcValidity, MAX_PREALLOCATED_CALLBACK_BYTES};
use crate::recovery_spool::{
    sample_digest, PersistedRecovery, RawCommitState, RawObservation, RecoveryDescriptor, RecoveryKind,
    MAX_RECOVERY_METADATA_BYTES,
};

const MAX_OWNERS: usize = 128;
const MAX_SNAPSHOT_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyIssue {
    SourceNotQuiescent,
    SourceUnavailable(String),
    NoHeldBlock,
    CommittedInputPending,
    InvalidBlock,
    IncompleteOwnerMetadata,
    MetadataTooLargeOrInvalid,
    PartialOrDifferentBlock,
    CommitStateMismatch,
    MetadataMismatch,
    PayloadMismatch,
    SourceChanged,
}

/// On every error the caller receives the same still-open recovery receipt.
/// The original source block remains in the worker and is not acknowledged.
#[must_use = "retain the returned recovery receipt and source block"]
pub struct VerificationFailure {
    pub issue: VerifyIssue,
    receipt: PersistedRecovery,
}

impl VerificationFailure {
    pub fn into_receipt(self) -> PersistedRecovery { self.receipt }
}

impl fmt::Debug for VerificationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerificationFailure")
            .field("issue", &self.issue)
            .field("receipt_path", &self.receipt.resolved_guid_path())
            .finish()
    }
}

/// This proof cannot be cloned and holds the exact worker exclusively for its
/// lifetime. It deliberately has no confirmation/acknowledgement method yet.
///
/// ```compile_fail
/// use jingchen_backend::raw_recovery_verify::VerifiedRawRecovery;
/// fn duplicate<'a>(proof: &VerifiedRawRecovery<'a>) -> VerifiedRawRecovery<'a> {
///     proof.clone()
/// }
/// ```
#[must_use = "dropping this guard does not acknowledge the source block"]
pub struct VerifiedRawRecovery<'a> {
    _worker: &'a mut CpalCaptureWorker,
    receipt: PersistedRecovery,
    origin: ReceiptOrigin,
    slot: RawSlot,
}

impl VerifiedRawRecovery<'_> {
    pub fn receipt(&self) -> &PersistedRecovery { &self.receipt }

    /// v1 is Unknown. v2's declared state was compared with this worker's
    /// actual held slot; it is not a guarantee of physical timing or capture.
    pub fn origin(&self) -> ReceiptOrigin { self.origin }

    /// This is an observational quality label, not an authorization. v1 and
    /// Unknown-slot owners must never be interpreted as a coherent commit.
    pub fn owner_snapshot_quality(&self) -> OwnerSnapshotQuality {
        snapshot_quality(self.slot, self.origin)
    }

    /// Cancel verification without releasing the source. The returned receipt
    /// is no longer accompanied by any verification authority.
    pub fn cancel(self) -> PersistedRecovery { self.receipt }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptOrigin { Unknown, Committed, NotCommitted }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerSnapshotQuality { DiagnosticOnly, MatchedWorkerSnapshot }

fn snapshot_quality(slot: RawSlot, origin: ReceiptOrigin) -> OwnerSnapshotQuality {
    if slot == RawSlot::Unknown || origin == ReceiptOrigin::Unknown {
        OwnerSnapshotQuality::DiagnosticOnly
    } else {
        OwnerSnapshotQuality::MatchedWorkerSnapshot
    }
}

/// Selects one held source slot. A committed block is recovery-only; an
/// Unknown block may already have been committed and must never be replayed.
/// No variant authorizes acknowledgement or release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawSlot { Committed, NotCommitted, Unknown }

/// Check a whole input block while exclusively borrowing its stopped worker.
/// A partial RecoveryPage/fragment is never sufficient, even if its own spool
/// file is valid. Failure retains both the receipt and the source block.
pub fn verify_raw_recovery<'a>(
    worker: &'a mut CpalCaptureWorker,
    slot: RawSlot,
    receipt: PersistedRecovery,
) -> Result<VerifiedRawRecovery<'a>, VerificationFailure> {
    match verify_current(worker, slot, &receipt) {
        Ok(origin) => Ok(VerifiedRawRecovery { _worker: worker, receipt, origin, slot }),
        Err(issue) => Err(VerificationFailure { issue, receipt }),
    }
}

// A private source seam makes fault paths testable without constructing a live
// CPAL device. No public caller can supply a fake quiescence flag.
trait Source {
    fn ready(&self) -> bool;
    fn committed_input_pending(&self) -> Result<bool, String>;
    fn status(&self) -> SourceRecoveryStatus;
    fn peek(&mut self, slot: RawSlot) -> Result<Option<RawInputRecovery<'_>>, String>;
    fn owners(&self, slot: RawSlot) -> Result<Vec<(u64, RecoveryMetadata)>, String>;
}

impl Source for CpalCaptureWorker {
    fn ready(&self) -> bool { self.source_recovery_ready() }
    fn committed_input_pending(&self) -> Result<bool, String> {
        self.committed_input_recovery().map(|block| block.is_some())
    }
    fn status(&self) -> SourceRecoveryStatus { self.source_recovery_status() }
    fn peek(&mut self, slot: RawSlot) -> Result<Option<RawInputRecovery<'_>>, String> {
        match slot { RawSlot::Committed => self.committed_input_recovery(),
            RawSlot::NotCommitted => self.raw_input_peek(),
            RawSlot::Unknown => self.unknown_input_recovery() }
    }
    fn owners(&self, slot: RawSlot) -> Result<Vec<(u64, RecoveryMetadata)>, String> {
        match slot { RawSlot::Committed => self.committed_input_recovery_metadata(),
            RawSlot::NotCommitted => self.raw_input_peek_metadata(),
            RawSlot::Unknown => self.unknown_input_recovery_metadata() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockInfo {
    start: u64,
    frames: u64,
    sample_rate: u32,
    generation: Option<u64>,
    commit_state: InputCommitState,
    channels: usize,
    samples: usize,
    callback_bits: u64,
    capture_delay_bits: Option<u64>,
    capture_clock_verified: bool,
    qpc: Option<WasapiQpcDiagnostic>,
}

impl BlockInfo {
    fn from_raw(raw: &RawInputRecovery<'_>) -> Self {
        Self { start: raw.sample_start, frames: raw.frames, sample_rate: raw.sample_rate,
            generation: raw.stream_generation, commit_state: raw.engine_commit_state,
            channels: raw.channels, samples: raw.samples.len(),
            callback_bits: raw.callback_monotonic_seconds.to_bits(),
            capture_delay_bits: raw.capture_delay_seconds.map(f64::to_bits),
            capture_clock_verified: raw.capture_clock_verified, qpc: raw.wasapi_qpc }
    }

    fn valid(&self) -> bool {
        self.generation.is_some_and(|generation| generation != 0)
            && self.sample_rate != 0 && self.frames != 0 && self.channels != 0
            && self.channels <= u16::MAX as usize
            && self.start.checked_add(self.frames).is_some()
            && usize::try_from(self.frames).ok().and_then(|frames| frames.checked_mul(self.channels)) == Some(self.samples)
            && self.samples.checked_mul(std::mem::size_of::<f32>())
                .is_some_and(|bytes| bytes <= MAX_PREALLOCATED_CALLBACK_BYTES)
    }
}

pub(crate) fn input_fault_name(fault: InputFault) -> &'static str {
    match fault { InputFault::Xrun => "xrun", InputFault::DeviceError => "device_error",
        InputFault::QueueFull => "queue_full", InputFault::InvalidCallback => "invalid_callback",
        InputFault::CallbackTooLarge => "callback_too_large", InputFault::SampleIndexOverflow => "sample_index_overflow",
        InputFault::InputTimeout => "input_timeout", InputFault::ConcurrentCallback => "concurrent_callback" }
}

pub(crate) fn qpc_validity_name(value: WasapiQpcValidity) -> &'static str {
    match value { WasapiQpcValidity::Valid => "valid", WasapiQpcValidity::CaptureZero => "capture_zero",
        WasapiQpcValidity::CaptureAfterCallback => "capture_after_callback",
        WasapiQpcValidity::CaptureNotOn100nsGrid => "capture_not_on_100ns_grid",
        WasapiQpcValidity::CaptureOutOfRange => "capture_out_of_range",
        WasapiQpcValidity::CallbackNotOn100nsGrid => "callback_not_on_100ns_grid",
        WasapiQpcValidity::CallbackOutOfRange => "callback_out_of_range" }
}

// These borrowed views serialize identically to RecoveryDescriptor/SavedOwner
// without making a second copy of possibly large manifest snapshots.
#[derive(Serialize)]
struct OwnerRef<'a> {
    capture_id: u64,
    run_id: &'a Option<String>,
    audio_data_id: &'a Option<String>,
    planned_wav_path: &'a Option<std::path::PathBuf>,
    actual_wav_path: &'a Option<std::path::PathBuf>,
    channels: &'a Vec<usize>,
    bounds: &'a Option<crate::audio::CaptureBounds>,
    requested_seconds_bits: Option<u64>,
    warmup_frames: Option<u64>,
    target_frames: Option<u64>,
    durable_frames: u64,
    original_manifest: &'a Option<crate::capture_manifest::CaptureManifest>,
}

#[derive(Serialize)]
struct DescriptorRef<'a> {
    version: u32,
    kind: RecoveryKind,
    stream_generation: Option<u64>,
    sample_rate: u32,
    source_channels: &'a [usize],
    start_frame: u64,
    frames: u64,
    raw_observation: Option<&'a RawObservation>,
    owners: &'a [OwnerRef<'a>],
}

struct LimitedHash { size: usize, hash: Sha256 }
impl Write for LimitedHash {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.size = self.size.checked_add(bytes.len())
            .filter(|count| *count <= MAX_RECOVERY_METADATA_BYTES)
            .ok_or_else(|| io::Error::other("recovery metadata exceeds its limit"))?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}
fn metadata_digest(value: &impl Serialize) -> Result<(usize, [u8; 32]), VerifyIssue> {
    let mut output = LimitedHash { size: 0, hash: Sha256::new() };
    serde_json::to_writer(&mut output, value).map_err(|_| VerifyIssue::MetadataTooLargeOrInvalid)?;
    Ok((output.size, output.hash.finalize().into()))
}

fn owner_valid(id: u64, metadata: &RecoveryMetadata, block: BlockInfo) -> bool {
    let Some(manifest) = &metadata.manifest_snapshot else { return false; };
    id != 0
        && metadata.stream_generation == block.generation
        && metadata.sample_rate == block.sample_rate
        && manifest.sample_rate == block.sample_rate
        && metadata.run_id.as_deref() == Some(manifest.run_id.as_str())
        && metadata.audio_data_id.as_deref() == Some(manifest.audio_data_id.as_str())
        && metadata.planned_wav_path.as_ref() == Some(&manifest.wav_path)
        && !metadata.channels.is_empty()
        && metadata.channels.iter().all(|channel| *channel < block.channels)
        && metadata.channels.iter().copied().eq(manifest.source_channels.iter().copied().map(usize::from))
        && metadata.requested_monotonic_seconds.is_some()
        && metadata.warmup_frames.is_some()
        && metadata.target_frames == Some(manifest.expected_frames)
        && metadata.durable_frames <= manifest.expected_frames
}

// Prevent unbounded serde_json recursion even if a programmatic caller built
// deeply nested Values without going through the actor's request validator.
fn snapshot_shape(value: &serde_json::Value, depth: usize, nodes: &mut usize) -> bool {
    if depth > MAX_SNAPSHOT_DEPTH || *nodes >= MAX_RECOVERY_METADATA_BYTES { return false; }
    *nodes += 1;
    match value {
        serde_json::Value::Array(values) => values.iter().all(|child| snapshot_shape(child, depth + 1, nodes)),
        serde_json::Value::Object(values) => values.values().all(|child| snapshot_shape(child, depth + 1, nodes)),
        _ => true,
    }
}

fn manifest_shape(manifest: &crate::capture_manifest::CaptureManifest, nodes: &mut usize) -> bool {
    [&manifest.config_snapshot, &manifest.workorder_snapshot, &manifest.calibration_snapshot]
        .into_iter().all(|value| snapshot_shape(value, 0, nodes))
}

fn verify_current(source: &mut impl Source, slot: RawSlot, receipt: &PersistedRecovery) -> Result<ReceiptOrigin, VerifyIssue> {
    if !source.ready() { return Err(VerifyIssue::SourceNotQuiescent); }
    // Until a versioned receipt records the exact admission state, never
    // inspect a later pending block while an earlier committed one is held.
    let committed_pending = if slot == RawSlot::Unknown { None } else {
        Some(source.committed_input_pending().map_err(VerifyIssue::SourceUnavailable)?)
    };
    match (slot, committed_pending) {
        (RawSlot::NotCommitted, Some(true)) => return Err(VerifyIssue::CommittedInputPending),
        (RawSlot::Committed, Some(false)) => return Err(VerifyIssue::NoHeldBlock),
        _ => {}
    }
    let first = {
        let raw = source.peek(slot).map_err(VerifyIssue::SourceUnavailable)?.ok_or(VerifyIssue::NoHeldBlock)?;
        BlockInfo::from_raw(&raw)
    };
    if !first.valid() { return Err(VerifyIssue::InvalidBlock); }
    let expected_state = match slot { RawSlot::Committed => InputCommitState::Committed,
        RawSlot::NotCommitted => InputCommitState::NotCommitted, RawSlot::Unknown => InputCommitState::Unknown };
    if first.commit_state != expected_state { return Err(VerifyIssue::CommitStateMismatch); }
    let status = source.status();
    if status.source_quiescent != Some(true)
        || (slot == RawSlot::NotCommitted && status.pending_start != Some(first.start)) {
        return Err(VerifyIssue::SourceNotQuiescent);
    }
    let descriptor: &RecoveryDescriptor = receipt.descriptor();
    let raw = descriptor.raw_observation.as_ref().ok_or(VerifyIssue::PartialOrDifferentBlock)?;
    if descriptor.kind != RecoveryKind::RawInput
        || descriptor.start_frame != first.start || descriptor.frames != first.frames
        || raw.block_start != first.start || raw.block_frames != first.frames {
        return Err(VerifyIssue::PartialOrDifferentBlock);
    }
    let origin = match (descriptor.version, raw.engine_commit_state, slot) {
        (1, None, _) => ReceiptOrigin::Unknown,
        (2, Some(RawCommitState::Committed), RawSlot::Committed) => ReceiptOrigin::Committed,
        (2, Some(RawCommitState::NotCommitted), RawSlot::NotCommitted) => ReceiptOrigin::NotCommitted,
        (2, Some(_), _) => return Err(VerifyIssue::CommitStateMismatch),
        _ => return Err(VerifyIssue::MetadataMismatch),
    };
    let owners = source.owners(slot).map_err(VerifyIssue::SourceUnavailable)?;
    if owners.len() > MAX_OWNERS || owners.windows(2).any(|pair| pair[0].0 >= pair[1].0)
        || owners.iter().any(|(id, metadata)| if slot == RawSlot::Unknown {
            // SavedOwner does not encode its own rate/generation separately;
            // mismatches would silently omit part of the diagnostic snapshot.
            metadata.sample_rate != first.sample_rate || metadata.stream_generation != first.generation
        } else { !owner_valid(*id, metadata, first) }) {
        return Err(VerifyIssue::IncompleteOwnerMetadata);
    }
    let mut expected_nodes = 0;
    if owners.iter().any(|(_, metadata)| metadata.manifest_snapshot.as_ref()
        .is_some_and(|manifest| !manifest_shape(manifest, &mut expected_nodes))) {
        return Err(VerifyIssue::MetadataTooLargeOrInvalid);
    }
    let mut receipt_nodes = 0;
    if descriptor.owners.iter().any(|owner| owner.original_manifest.as_ref()
        .is_some_and(|manifest| !manifest_shape(manifest, &mut receipt_nodes))) {
        return Err(VerifyIssue::MetadataTooLargeOrInvalid);
    }
    let mut channels = Vec::new();
    channels.try_reserve_exact(first.channels).map_err(|_| VerifyIssue::MetadataTooLargeOrInvalid)?;
    channels.extend(0..first.channels);
    let mut owner_refs = Vec::new();
    owner_refs.try_reserve_exact(owners.len()).map_err(|_| VerifyIssue::MetadataTooLargeOrInvalid)?;
    for (id, metadata) in &owners {
        owner_refs.push(OwnerRef { capture_id: *id, run_id: &metadata.run_id,
            audio_data_id: &metadata.audio_data_id, planned_wav_path: &metadata.planned_wav_path,
            actual_wav_path: &metadata.actual_wav_path, channels: &metadata.channels, bounds: &metadata.bounds,
            requested_seconds_bits: metadata.requested_monotonic_seconds.map(f64::to_bits),
            warmup_frames: metadata.warmup_frames, target_frames: metadata.target_frames,
            durable_frames: metadata.durable_frames, original_manifest: &metadata.manifest_snapshot });
    }
    let observation = RawObservation {
        block_start: first.start, block_frames: first.frames, engine_commit_state: raw.engine_commit_state,
        callback_seconds_bits: first.callback_bits,
        capture_delay_seconds_bits: first.capture_delay_bits, capture_clock_verified: first.capture_clock_verified,
        wasapi_capture_nanos: first.qpc.map(|value| value.capture_nanos.to_string()),
        wasapi_callback_nanos: first.qpc.map(|value| value.callback_nanos.to_string()),
        wasapi_validity: first.qpc.map(|value| qpc_validity_name(value.validity).to_owned()),
        first_unprojected_sample: if slot == RawSlot::NotCommitted {
            status.first_unprojected_sample.or(Some(first.start))
        } else { status.first_unprojected_sample },
        first_software_rejected_sample: status.first_software_rejected_sample,
        backend_faults: status.backend_faults, input_fault: status.input_fault.map(|fault| input_fault_name(fault).to_owned()),
    };
    let expected = DescriptorRef { version: descriptor.version, kind: RecoveryKind::RawInput,
        stream_generation: first.generation, sample_rate: first.sample_rate, source_channels: &channels,
        start_frame: first.start, frames: first.frames, raw_observation: Some(&observation), owners: &owner_refs };
    if metadata_digest(&expected)? != metadata_digest(descriptor)? { return Err(VerifyIssue::MetadataMismatch); }
    let payload = {
        let raw = source.peek(slot).map_err(VerifyIssue::SourceUnavailable)?.ok_or(VerifyIssue::SourceChanged)?;
        if BlockInfo::from_raw(&raw) != first { return Err(VerifyIssue::SourceChanged); }
        sample_digest(raw.samples)
    };
    if !source.ready() || source.status() != status {
        return Err(VerifyIssue::SourceChanged);
    }
    if let Some(previous) = committed_pending {
        if source.committed_input_pending().map_err(VerifyIssue::SourceUnavailable)? != previous {
            return Err(VerifyIssue::SourceChanged);
        }
    }
    if payload != receipt.payload_digest() { return Err(VerifyIssue::PayloadMismatch); }
    Ok(origin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anchored_wav::AnchoredDirectory;
    use crate::audio::{CaptureBounds, TimingQuality};
    use crate::capture_manifest::{CaptureManifest, LegacyMetadata};
    use crate::recovery_spool::{persist_recovery, SavedOwner};
    use serde_json::json;
    use std::path::Path;

    struct FakeSource {
        ready: bool,
        committed: bool,
        info: BlockInfo,
        samples: Vec<f32>,
        status: SourceRecoveryStatus,
        owners: Vec<(u64, RecoveryMetadata)>,
        peeks: usize,
        change_on_second_peek: bool,
        fail_peek_at: Option<usize>,
        fail_owners: bool,
        commit_on_second_peek: bool,
    }
    impl Source for FakeSource {
        fn ready(&self) -> bool { self.ready }
        fn committed_input_pending(&self) -> Result<bool, String> { Ok(self.committed) }
        fn status(&self) -> SourceRecoveryStatus { self.status }
        fn owners(&self, _slot: RawSlot) -> Result<Vec<(u64, RecoveryMetadata)>, String> {
            if self.fail_owners { Err("injected owner lookup failure".into()) } else { Ok(self.owners.clone()) }
        }
        fn peek(&mut self, slot: RawSlot) -> Result<Option<RawInputRecovery<'_>>, String> {
            self.peeks += 1;
            if self.fail_peek_at == Some(self.peeks) { return Err("injected peek failure".into()); }
            if self.commit_on_second_peek && self.peeks == 2 { self.committed = true; }
            if slot == RawSlot::Unknown && self.committed { return Err("mixed held source slots".into()); }
            if slot == RawSlot::Unknown && self.info.commit_state != InputCommitState::Unknown { return Ok(None); }
            if slot == RawSlot::Committed && !self.committed { return Ok(None); }
            let start = self.info.start + if self.change_on_second_peek && self.peeks == 2 { 1 } else { 0 };
            Ok(Some(RawInputRecovery { sample_start: start, frames: self.info.frames,
                sample_rate: self.info.sample_rate, stream_generation: self.info.generation,
                engine_commit_state: self.info.commit_state,
                channels: self.info.channels, callback_monotonic_seconds: f64::from_bits(self.info.callback_bits),
                capture_delay_seconds: self.info.capture_delay_bits.map(f64::from_bits),
                capture_clock_verified: self.info.capture_clock_verified, wasapi_qpc: self.info.qpc,
                samples: &self.samples }))
        }
    }

    fn fixture(directory: &Path) -> (FakeSource, RecoveryDescriptor) {
        let bounds = CaptureBounds { requested_monotonic_seconds: -0.0, attach_monotonic_seconds: 0.1,
            attach_sample: 100, timing_quality: TimingQuality::UnverifiedCaptureClock,
            warmup_frames: 2_400, target_frames: 2, retained_start: 2_500, retained_end: 2_502 };
        let manifest = CaptureManifest::new("run-a".into(), "audio-a".into(), directory.join("RECORD01.WAV"),
            48_000, vec![0, 1], 2, LegacyMetadata { product_model: "model".into(),
                record_date: "2026-01-01T00:00:00+08:00".into(), barcode: None, analyse_config: None },
            json!({"zero": -0.0}), json!({"order": "A"}), json!({})).unwrap();
        let metadata = RecoveryMetadata { sample_rate: 48_000, stream_generation: Some(7),
            run_id: Some(manifest.run_id.clone()), audio_data_id: Some(manifest.audio_data_id.clone()),
            planned_wav_path: Some(manifest.wav_path.clone()), actual_wav_path: None, channels: vec![0, 1],
            bounds: Some(bounds), requested_monotonic_seconds: Some(-0.0), warmup_frames: Some(2_400),
            target_frames: Some(2), durable_frames: 0, manifest_snapshot: Some(manifest.clone()) };
        let info = BlockInfo { start:100, frames:2, sample_rate:48_000, generation:Some(7), channels:2,
            commit_state:InputCommitState::NotCommitted, samples:4,
            callback_bits:1.5_f64.to_bits(), capture_delay_bits:Some(0.01_f64.to_bits()),
            capture_clock_verified:false, qpc:Some(WasapiQpcDiagnostic { capture_nanos:123_400,
                callback_nanos:124_000, validity:WasapiQpcValidity::Valid }) };
        let status = SourceRecoveryStatus { source_quiescent: Some(true), pending_start:Some(100),
            first_unprojected_sample:None, first_software_rejected_sample:None,
            backend_faults:0, input_fault:None };
        let descriptor = RecoveryDescriptor { version:1, kind:RecoveryKind::RawInput,
            stream_generation:Some(7), sample_rate:48_000, source_channels:vec![0,1],
            start_frame:100, frames:2,
            raw_observation:Some(RawObservation { block_start:100, block_frames:2,
                engine_commit_state:None,
                callback_seconds_bits:info.callback_bits, capture_delay_seconds_bits:info.capture_delay_bits,
                capture_clock_verified:false, wasapi_capture_nanos:Some("123400".into()),
                wasapi_callback_nanos:Some("124000".into()), wasapi_validity:Some("valid".into()),
                first_unprojected_sample:Some(100), first_software_rejected_sample:None,
                backend_faults:0, input_fault:None }),
            owners:vec![SavedOwner { capture_id:1, run_id:metadata.run_id.clone(),
                audio_data_id:metadata.audio_data_id.clone(), planned_wav_path:metadata.planned_wav_path.clone(),
                actual_wav_path:None, channels:metadata.channels.clone(), bounds:Some(bounds),
                requested_seconds_bits:Some((-0.0_f64).to_bits()), warmup_frames:Some(2_400),
                target_frames:Some(2), durable_frames:0, original_manifest:Some(manifest) }] };
        let source = FakeSource { ready:true, committed:false, info,
            samples:vec![0.0, -0.0, f32::from_bits(0x7fc0_1234), 0.75], status,
            owners:vec![(1, metadata)], peeks:0, change_on_second_peek:false,
            fail_peek_at:None, fail_owners:false, commit_on_second_peek:false };
        (source, descriptor)
    }

    fn persist(directory: &Path, name: &str, descriptor: RecoveryDescriptor, samples: &[f32]) -> PersistedRecovery {
        let anchor = AnchoredDirectory::open(directory).unwrap();
        let identity = anchor.identity().clone();
        let file = anchor.create_recovery(name, &identity).unwrap();
        persist_recovery(file, descriptor, samples).unwrap()
    }

    // The real entry point wraps this same private comparison and keeps the
    // worker borrowed in its guard. This seam exercises owned receipt errors.
    fn check(source: &mut FakeSource, receipt: PersistedRecovery) -> Result<PersistedRecovery, VerificationFailure> {
        check_slot(source, RawSlot::NotCommitted, receipt)
    }

    fn check_slot(source: &mut FakeSource, slot: RawSlot, receipt: PersistedRecovery) -> Result<PersistedRecovery, VerificationFailure> {
        match verify_current(source, slot, &receipt) {
            Ok(_) => Ok(receipt),
            Err(issue) => Err(VerificationFailure { issue, receipt }),
        }
    }

    fn failure(result: Result<PersistedRecovery, VerificationFailure>) -> VerificationFailure {
        match result {
            Ok(_) => panic!("verification unexpectedly succeeded"),
            Err(error) => error,
        }
    }

    #[test]
    fn whole_block_matches_raw_bits_and_does_not_release_source_or_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, descriptor) = fixture(&directory);
        let samples = source.samples.clone();
        let receipt = persist(&directory, "WHOLE001.JCR", descriptor, &samples);
        let returned = check(&mut source, receipt).unwrap();
        assert_eq!(source.peeks, 2);
        assert_eq!(source.samples.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            samples.iter().map(|v| v.to_bits()).collect::<Vec<_>>());
        assert!(returned.resolved_guid_path().is_file());
        assert_eq!(returned.descriptor().frames, 2);
    }

    #[test]
    fn running_source_and_held_committed_block_reject_before_peeking() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, descriptor) = fixture(&directory);
        let receipt = persist(&directory, "STOP0001.JCR", descriptor, &source.samples);
        source.ready = false;
        let error = failure(check(&mut source, receipt));
        assert_eq!(error.issue, VerifyIssue::SourceNotQuiescent);
        assert_eq!(source.peeks, 0);
        let receipt = error.into_receipt();
        source.ready = true;
        source.committed = true;
        let error = failure(check(&mut source, receipt));
        assert_eq!(error.issue, VerifyIssue::CommittedInputPending);
        assert_eq!(source.peeks, 0);
        assert!(error.into_receipt().resolved_guid_path().is_file());
        assert_eq!(source.samples.len(), 4);
    }

    #[test]
    fn valid_partial_page_cannot_stand_in_for_a_whole_block() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, mut descriptor) = fixture(&directory);
        descriptor.start_frame = 101;
        descriptor.frames = 1;
        let receipt = persist(&directory, "PAGE0001.JCR", descriptor, &source.samples[2..]);
        let error = failure(check(&mut source, receipt));
        assert_eq!(error.issue, VerifyIssue::PartialOrDifferentBlock);
        assert_eq!(source.samples.len(), 4);
        assert!(error.into_receipt().resolved_guid_path().is_file());
    }

    #[test]
    fn v2_commit_state_must_match_the_exact_held_slot() {
        for slot in [RawSlot::NotCommitted, RawSlot::Committed] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut source, mut descriptor) = fixture(&directory);
            descriptor.version = 2;
            let state = match slot {
                RawSlot::Committed => RawCommitState::Committed,
                RawSlot::NotCommitted => RawCommitState::NotCommitted,
                RawSlot::Unknown => unreachable!("only known slots are tested here"),
            };
            descriptor.raw_observation.as_mut().unwrap().engine_commit_state = Some(state);
            if slot == RawSlot::Committed {
                source.committed = true;
                source.info.commit_state = InputCommitState::Committed;
                source.status.pending_start = None;
                // An already committed frame is not an unprojected boundary.
                descriptor.raw_observation.as_mut().unwrap().first_unprojected_sample = None;
            }
            let receipt = persist(&directory, "STATE001.JCR", descriptor.clone(), &source.samples);
            let expected = if slot == RawSlot::Committed { ReceiptOrigin::Committed } else { ReceiptOrigin::NotCommitted };
            assert_eq!(verify_current(&mut source, slot, &receipt), Ok(expected));
            let legacy = {
                let mut value = descriptor.clone();
                value.version = 1;
                value.raw_observation.as_mut().unwrap().engine_commit_state = None;
                value
            };
            let old = persist(&directory, "STATE002.JCR", legacy, &source.samples);
            assert_eq!(verify_current(&mut source, slot, &old), Ok(ReceiptOrigin::Unknown));
            descriptor.raw_observation.as_mut().unwrap().engine_commit_state = Some(
                if state == RawCommitState::Committed { RawCommitState::NotCommitted } else { RawCommitState::Committed }
            );
            let wrong = persist(&directory, "STATE003.JCR", descriptor, &source.samples);
            assert_eq!(verify_current(&mut source, slot, &wrong), Err(VerifyIssue::CommitStateMismatch));
            assert!(wrong.resolved_guid_path().is_file());
            assert_eq!(source.samples.len(), 4);
        }
    }

    #[test]
    fn committed_slot_never_infers_unprojected_boundary_from_its_start() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, mut descriptor) = fixture(&directory);
        source.committed = true;
        source.info.commit_state = InputCommitState::Committed;
        source.status.pending_start = None;
        descriptor.version = 2;
        descriptor.raw_observation.as_mut().unwrap().engine_commit_state = Some(RawCommitState::Committed);
        // The fixture's Some(100) is correct only for the uncommitted slot.
        let receipt = persist(&directory, "STATE004.JCR", descriptor, &source.samples);
        assert_eq!(verify_current(&mut source, RawSlot::Committed, &receipt), Err(VerifyIssue::MetadataMismatch));
        assert!(receipt.resolved_guid_path().is_file());
    }

    #[test]
    fn callback_reentry_fault_is_preserved_and_compared_in_raw_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, mut descriptor) = fixture(&directory);
        source.status.input_fault = Some(InputFault::ConcurrentCallback);
        descriptor.version = 2;
        let observation = descriptor.raw_observation.as_mut().unwrap();
        observation.engine_commit_state = Some(RawCommitState::NotCommitted);
        observation.input_fault = Some("concurrent_callback".into());
        let receipt = persist(&directory, "REENTRY1.JCR", descriptor.clone(), &source.samples);
        assert_eq!(verify_current(&mut source, RawSlot::NotCommitted, &receipt), Ok(ReceiptOrigin::NotCommitted));
        descriptor.raw_observation.as_mut().unwrap().input_fault = Some("queue_full".into());
        let wrong = persist(&directory, "REENTRY2.JCR", descriptor, &source.samples);
        assert_eq!(verify_current(&mut source, RawSlot::NotCommitted, &wrong), Err(VerifyIssue::MetadataMismatch));
        assert!(wrong.resolved_guid_path().is_file());
        assert_eq!(source.samples.len(), 4);
    }

    #[test]
    fn unknown_slot_matches_only_v1_and_incomplete_owners_are_diagnostic() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, mut descriptor) = fixture(&directory);
        source.info.commit_state = InputCommitState::Unknown;
        source.status.pending_start = None;
        descriptor.raw_observation.as_mut().unwrap().first_unprojected_sample = None;
        // An unwind may have interrupted owner updates. Preserve missing and
        // inconsistent business fields verbatim; never infer their validity.
        let metadata = &mut source.owners[0].1;
        metadata.run_id = None;
        metadata.audio_data_id = None;
        metadata.planned_wav_path = None;
        metadata.bounds = None;
        metadata.requested_monotonic_seconds = None;
        metadata.warmup_frames = None;
        metadata.target_frames = None;
        metadata.manifest_snapshot = None;
        metadata.channels.clear();
        metadata.durable_frames = 9;
        let owner = &mut descriptor.owners[0];
        owner.run_id = None;
        owner.audio_data_id = None;
        owner.planned_wav_path = None;
        owner.bounds = None;
        owner.requested_seconds_bits = None;
        owner.warmup_frames = None;
        owner.target_frames = None;
        owner.original_manifest = None;
        owner.channels.clear();
        owner.durable_frames = 9;
        let receipt = persist(&directory, "UNKNOWN1.JCR", descriptor.clone(), &source.samples);
        assert_eq!(verify_current(&mut source, RawSlot::Unknown, &receipt), Ok(ReceiptOrigin::Unknown));
        assert_eq!(snapshot_quality(RawSlot::Unknown, ReceiptOrigin::Unknown), OwnerSnapshotQuality::DiagnosticOnly);
        assert_eq!(snapshot_quality(RawSlot::NotCommitted, ReceiptOrigin::Unknown), OwnerSnapshotQuality::DiagnosticOnly);
        assert_eq!(source.samples.len(), 4);
        assert!(receipt.resolved_guid_path().is_file());

        descriptor.version = 2;
        descriptor.raw_observation.as_mut().unwrap().engine_commit_state = Some(RawCommitState::NotCommitted);
        let known = persist(&directory, "UNKNOWN2.JCR", descriptor, &source.samples);
        assert_eq!(verify_current(&mut source, RawSlot::Unknown, &known), Err(VerifyIssue::CommitStateMismatch));
        assert!(known.resolved_guid_path().is_file());
    }

    #[test]
    fn unknown_slot_rejects_running_partial_changed_and_mixed_sources() {
        for scenario in 0..5 {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut source, mut descriptor) = fixture(&directory);
            source.info.commit_state = InputCommitState::Unknown;
            source.status.pending_start = None;
            descriptor.raw_observation.as_mut().unwrap().first_unprojected_sample = None;
            let mut samples = source.samples.clone();
            if scenario == 1 { descriptor.start_frame = 101; descriptor.frames = 1; samples = samples[2..].to_vec(); }
            let receipt = persist(&directory, "UNKNOWN3.JCR", descriptor, &samples);
            match scenario {
                0 => source.ready = false,
                2 => source.samples[1] = 0.0, // previously negative zero
                3 => source.commit_on_second_peek = true,
                4 => source.owners[0].1.stream_generation = None,
                _ => {}
            }
            let error = failure(check_slot(&mut source, RawSlot::Unknown, receipt));
            match scenario {
                0 => assert_eq!(error.issue, VerifyIssue::SourceNotQuiescent),
                1 => assert_eq!(error.issue, VerifyIssue::PartialOrDifferentBlock),
                2 => assert_eq!(error.issue, VerifyIssue::PayloadMismatch),
                3 => assert!(matches!(&error.issue, VerifyIssue::SourceUnavailable(_))),
                4 => assert_eq!(error.issue, VerifyIssue::IncompleteOwnerMetadata),
                _ => unreachable!(),
            }
            assert!(error.into_receipt().resolved_guid_path().is_file());
            assert_eq!(source.samples.len(), 4);
        }
    }

    #[test]
    fn mismatched_generation_channels_metadata_or_sample_bits_retain_evidence() {
        for scenario in 0..6 {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut source, mut descriptor) = fixture(&directory);
            let mut samples = source.samples.clone();
            match scenario {
                0 => descriptor.stream_generation = Some(8),
                1 => { descriptor.source_channels = vec![0]; samples = vec![0.0, f32::from_bits(0x7fc0_1234)]; }
                2 => descriptor.owners[0].original_manifest.as_mut().unwrap().config_snapshot = json!({"zero":0.0}),
                3 => descriptor.owners[0].bounds.as_mut().unwrap().requested_monotonic_seconds = 0.0,
                4 => samples[1] = 0.0, // -0.0 and +0.0 compare equal as floats but not as raw bytes.
                5 => samples[2] = f32::from_bits(0x7fc0_1235),
                _ => unreachable!(),
            }
            let receipt = persist(&directory, "MISMAT01.JCR", descriptor, &samples);
            let error = failure(check(&mut source, receipt));
            assert_eq!(error.issue, if scenario >= 4 { VerifyIssue::PayloadMismatch } else { VerifyIssue::MetadataMismatch });
            assert_eq!(source.samples.len(), 4);
            assert!(error.into_receipt().resolved_guid_path().is_file());
        }
    }

    #[test]
    fn changing_block_or_missing_original_owner_manifest_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, descriptor) = fixture(&directory);
        let receipt = persist(&directory, "CHANGE01.JCR", descriptor, &source.samples);
        source.change_on_second_peek = true;
        let error = failure(check(&mut source, receipt));
        assert_eq!(error.issue, VerifyIssue::SourceChanged);
        let receipt = error.into_receipt();
        source.change_on_second_peek = false;
        source.owners[0].1.manifest_snapshot = None;
        let error = failure(check(&mut source, receipt));
        assert_eq!(error.issue, VerifyIssue::IncompleteOwnerMetadata);
        assert!(error.into_receipt().resolved_guid_path().is_file());
    }

    #[test]
    fn injected_peek_and_metadata_errors_return_the_original_receipt() {
        for scenario in 0..3 {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let (mut source, descriptor) = fixture(&directory);
            let receipt = persist(&directory, "INJECT01.JCR", descriptor, &source.samples);
            let digest = receipt.digest();
            if scenario == 1 { source.fail_owners = true; }
            else { source.fail_peek_at = Some(if scenario == 0 { 1 } else { 2 }); }
            let error = failure(check(&mut source, receipt));
            assert!(matches!(&error.issue, VerifyIssue::SourceUnavailable(_)));
            let returned = error.into_receipt();
            assert_eq!(returned.digest(), digest);
            assert!(returned.resolved_guid_path().is_file());
            assert_eq!(source.samples.len(), 4);
        }
    }

    #[test]
    fn unknown_source_state_and_deep_metadata_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, descriptor) = fixture(&directory);
        let receipt = persist(&directory, "SHAPE001.JCR", descriptor, &source.samples);
        source.info.commit_state = InputCommitState::Unknown;
        let error = failure(check(&mut source, receipt));
        assert_eq!(error.issue, VerifyIssue::CommitStateMismatch);
        let receipt = error.into_receipt();
        source.info.commit_state = InputCommitState::NotCommitted;
        let mut nested = json!(null);
        for _ in 0..=MAX_SNAPSHOT_DEPTH { nested = serde_json::Value::Array(vec![nested]); }
        source.owners[0].1.manifest_snapshot.as_mut().unwrap().config_snapshot = nested;
        let error = failure(check(&mut source, receipt));
        assert_eq!(error.issue, VerifyIssue::MetadataTooLargeOrInvalid);
        assert!(error.into_receipt().resolved_guid_path().is_file());
        assert_eq!(source.samples.len(), 4);
    }

    #[test]
    fn maximum_whole_input_block_is_allowed_but_larger_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let (mut source, mut descriptor) = fixture(&directory);
        let samples = MAX_PREALLOCATED_CALLBACK_BYTES / std::mem::size_of::<f32>();
        source.samples = vec![0.125; samples];
        source.info.samples = samples;
        source.info.frames = (samples / source.info.channels) as u64;
        source.owners.clear();
        descriptor.frames = source.info.frames;
        descriptor.raw_observation.as_mut().unwrap().block_frames = source.info.frames;
        descriptor.owners.clear();
        let receipt = persist(&directory, "MAXIMUM1.JCR", descriptor, &source.samples);
        assert_eq!(verify_current(&mut source, RawSlot::NotCommitted, &receipt), Ok(ReceiptOrigin::Unknown));
        source.samples.extend_from_slice(&[0.0, 0.0]);
        source.info.samples += 2;
        source.info.frames += 1;
        assert_eq!(verify_current(&mut source, RawSlot::NotCommitted, &receipt), Err(VerifyIssue::InvalidBlock));
        assert!(receipt.resolved_guid_path().is_file());
    }
}
