//! Stopped-worker, single-run diagnostic export to JCEV.
//!
//! Only the current ring and, when available, one frozen model scan are
//! described. Other events, queued input, owners and original recording-file
//! identity are not captured. No result in this module acknowledges or
//! releases audio, proves physical timing, or completes a business recording.

#![cfg(windows)]

use std::io::{self, Write};
use std::path::PathBuf;

use sha2::{Digest, Sha256};

use crate::anchored_wav::{AnchoredRecovery, DirectoryIdentity};
use crate::candidate_evidence_store::{
    persist_jcev_from_source, preflight_jcev, AdmissionState, CandidateEvent, CandidatePacket,
    CandidatePlan, CandidateScanError, CandidateScanState, CommitState, EvidencePresence,
    EvidencePresenceMap, EvidenceValue, ExactU128, ExactU64, FrameRange, JcevDescriptor,
    PacketClock, PageDescriptor, PageKind, PersistedJcev, QpcDiagnostic, QpcValidity, QpcValues,
    ScanRingFault, SourceEvidence, SourceInputFault, TimingAssumptions, MAX_JCEV_METADATA_BYTES,
    MAX_JCEV_PACKETS_PER_EVENT, MAX_JCEV_PAGES, MAX_JCEV_PAGE_SAMPLES,
};
use crate::capture_worker::{
    CandidateEvidenceOutcome, CandidatePacketEvidence, CandidateTimingEvidence, CpalCaptureWorker,
    PreparedEnvelopeRecovery, PreparedEnvelopeStatus, PretriggerObservation,
    PretriggerPacketRecovery, SourceRecoveryStatus,
};
use crate::cpal_input::{InputFault, WasapiQpcDiagnostic, WasapiQpcValidity};
use crate::pretrigger_alignment::CandidateError;
use crate::pretrigger_ring::{
    PacketInfo, RawPacketQpc, RingError, RingFault, RingRecoverySnapshot,
};

const MAX_TEMPLATE_BYTES: usize = 128 * 1024;

/// This in-memory plan is tied to one worker's current ring snapshot. It has
/// no file creation, persistence, confirmation, or audio-release authority.
pub struct DiagnosticRingPlan {
    descriptor: JcevDescriptor,
    snapshot: RingRecoverySnapshot,
    run_id: String,
    source_status: SourceRecoveryStatus,
    observation: Option<PretriggerObservation>,
    admission: PreparedEnvelopeStatus,
}
impl DiagnosticRingPlan {
    pub fn descriptor(&self) -> &JcevDescriptor {
        &self.descriptor
    }
}

/// A self-consistent held JCEV file, not proof that the source was complete.
pub struct DiagnosticRingArtifact {
    receipt: PersistedJcev,
}
impl DiagnosticRingArtifact {
    pub fn receipt(&self) -> &PersistedJcev {
        &self.receipt
    }
    pub fn receipt_mut(&mut self) -> &mut PersistedJcev {
        &mut self.receipt
    }
    pub fn into_receipt(self) -> PersistedJcev {
        self.receipt
    }
}

/// A created file is never removed or silently retried. If source status
/// changed after a successful file write, the receipt remains available for
/// inspection but does not establish a matching worker snapshot.
pub struct DiagnosticRingWriteFailure {
    pub possible_file: PathBuf,
    pub message: String,
    receipt: Option<PersistedJcev>,
}
impl DiagnosticRingWriteFailure {
    pub fn into_receipt(self) -> Option<PersistedJcev> {
        self.receipt
    }
}
impl std::fmt::Debug for DiagnosticRingWriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagnosticRingWriteFailure")
            .field("possible_file", &self.possible_file)
            .field("message", &self.message)
            .field("receipt_retained", &self.receipt.is_some())
            .finish()
    }
}
impl std::fmt::Display for DiagnosticRingWriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "diagnostic evidence {}: {}",
            self.possible_file.display(),
            self.message
        )
    }
}
impl std::error::Error for DiagnosticRingWriteFailure {}

fn ring_fault(fault: RingFault) -> ScanRingFault {
    match fault {
        RingFault::InvalidBlock => ScanRingFault::InvalidBlock,
        RingFault::FrameOverflow => ScanRingFault::FrameOverflow,
        RingFault::BlockTooLarge => ScanRingFault::BlockTooLarge,
        RingFault::NonContiguous => ScanRingFault::NonContiguous,
        RingFault::ProtectedHistory => ScanRingFault::ProtectedHistory,
    }
}
fn observed_ring_fault(fault: Option<RingFault>) -> EvidenceValue<ScanRingFault> {
    fault.map_or(EvidenceValue::Absent, |fault| {
        EvidenceValue::Included(ring_fault(fault))
    })
}
fn input_fault(fault: InputFault) -> SourceInputFault {
    match fault {
        InputFault::Xrun => SourceInputFault::Xrun,
        InputFault::DeviceError => SourceInputFault::DeviceError,
        InputFault::QueueFull => SourceInputFault::QueueFull,
        InputFault::InvalidCallback => SourceInputFault::InvalidCallback,
        InputFault::CallbackTooLarge => SourceInputFault::CallbackTooLarge,
        InputFault::SampleIndexOverflow => SourceInputFault::SampleIndexOverflow,
        InputFault::InputTimeout => SourceInputFault::InputTimeout,
        InputFault::ConcurrentCallback => SourceInputFault::ConcurrentCallback,
    }
}
fn source_evidence(
    status: SourceRecoveryStatus,
    inflight_unknown: EvidenceValue<bool>,
) -> SourceEvidence {
    SourceEvidence {
        source_stopped: EvidenceValue::Included(true),
        callbacks_quiescent: status
            .source_quiescent
            .map_or(EvidenceValue::Unknown, EvidenceValue::Included),
        inflight_unknown,
        accepted_through: EvidenceValue::NotCaptured,
        coordinator_cursor: EvidenceValue::NotCaptured,
        queued_block_count: EvidenceValue::NotCaptured,
        first_unprojected_sample: status
            .first_unprojected_sample
            .map_or(EvidenceValue::Unknown, |value| {
                EvidenceValue::Included(ExactU64(value))
            }),
        first_software_rejected_sample: status
            .first_software_rejected_sample
            .map_or(EvidenceValue::Unknown, |value| {
                EvidenceValue::Included(ExactU64(value))
            }),
        backend_faults: EvidenceValue::Included(status.backend_faults),
        input_fault: status.input_fault.map_or(EvidenceValue::Absent, |value| {
            EvidenceValue::Included(input_fault(value))
        }),
    }
}
fn admission(status: PreparedEnvelopeStatus) -> (AdmissionState, Option<ExactU64>) {
    match status {
        PreparedEnvelopeStatus::Ready => (AdmissionState::Ready, None),
        PreparedEnvelopeStatus::Bound => (AdmissionState::Bound, None),
        PreparedEnvelopeStatus::Accepted(id) => (AdmissionState::Accepted, Some(ExactU64(id))),
        PreparedEnvelopeStatus::OutcomeUnknown => (AdmissionState::Unknown, None),
        PreparedEnvelopeStatus::Cancelled => (AdmissionState::Cancelled, None),
    }
}
fn scan_state(outcome: CandidateEvidenceOutcome) -> CandidateScanState {
    match outcome {
        CandidateEvidenceOutcome::Scanning => CandidateScanState::Scanning,
        CandidateEvidenceOutcome::NeedMoreAudio => CandidateScanState::NeedMoreAudio,
        CandidateEvidenceOutcome::HistoryUnavailable => CandidateScanState::HistoryUnavailable,
        CandidateEvidenceOutcome::UnusableTimestamp => CandidateScanState::UnusableTimestamp,
        CandidateEvidenceOutcome::Rejected => CandidateScanState::Rejected,
        CandidateEvidenceOutcome::Resolved => CandidateScanState::Resolved,
        CandidateEvidenceOutcome::Panicked => CandidateScanState::Panicked,
    }
}
fn scan_error(error: &CandidateError) -> Result<CandidateScanError, String> {
    Ok(match error {
        CandidateError::Ring(RingError::GenerationMismatch) => {
            CandidateScanError::GenerationMismatch
        }
        CandidateError::Ring(RingError::Faulted(fault)) => CandidateScanError::RingFault {
            fault: ring_fault(*fault),
        },
        CandidateError::Ring(_) => return Err("candidate ring error is not representable".into()),
        CandidateError::MissingTimestamp { packet_start } => CandidateScanError::MissingTimestamp {
            packet_start: ExactU64(*packet_start),
        },
        CandidateError::InvalidTimestamp { packet_start } => CandidateScanError::InvalidTimestamp {
            packet_start: ExactU64(*packet_start),
        },
        CandidateError::CallbackBeforeLastFrame { packet_start } => {
            CandidateScanError::CallbackBeforeLastFrame {
                packet_start: ExactU64(*packet_start),
            }
        }
        CandidateError::NonMonotonicTimestamp { packet_start } => {
            CandidateScanError::NonMonotonicTimestamp {
                packet_start: ExactU64(*packet_start),
            }
        }
        CandidateError::DiscontinuousTimestamps { packet_start } => {
            CandidateScanError::DiscontinuousTimestamps {
                packet_start: ExactU64(*packet_start),
            }
        }
        CandidateError::UncoveredClockGap => CandidateScanError::UncoveredClockGap,
        CandidateError::HistoryUnavailable => CandidateScanError::HistoryUnavailable,
        CandidateError::NeedMoreAudio => CandidateScanError::NeedMoreAudio,
        CandidateError::ArithmeticOverflow => CandidateScanError::ArithmeticOverflow,
        CandidateError::InvalidRetainedPackets => CandidateScanError::InvalidRetainedPackets,
    })
}
fn qpc_values(qpc: RawPacketQpc) -> QpcValues {
    QpcValues {
        capture_nanos: ExactU128(qpc.capture_nanos),
        callback_nanos: ExactU128(qpc.callback_nanos),
    }
}
fn raw_qpc(qpc: WasapiQpcDiagnostic) -> QpcDiagnostic {
    let validity = match qpc.validity {
        WasapiQpcValidity::Valid => QpcValidity::Valid,
        WasapiQpcValidity::CaptureZero => QpcValidity::CaptureZero,
        WasapiQpcValidity::CaptureAfterCallback => QpcValidity::CaptureAfterCallback,
        WasapiQpcValidity::CaptureNotOn100nsGrid => QpcValidity::CaptureNotOn100nsGrid,
        WasapiQpcValidity::CaptureOutOfRange => QpcValidity::CaptureOutOfRange,
        WasapiQpcValidity::CallbackNotOn100nsGrid => QpcValidity::CallbackNotOn100nsGrid,
        WasapiQpcValidity::CallbackOutOfRange => QpcValidity::CallbackOutOfRange,
    };
    QpcDiagnostic {
        values: QpcValues {
            capture_nanos: ExactU128(qpc.capture_nanos),
            callback_nanos: ExactU128(qpc.callback_nanos),
        },
        validity,
    }
}
fn frame_range(range: std::ops::Range<u64>) -> FrameRange {
    FrameRange {
        start: ExactU64(range.start),
        end: ExactU64(range.end),
    }
}
fn packet_evidence(packet: CandidatePacketEvidence) -> CandidatePacket {
    CandidatePacket {
        original: frame_range(packet.packet.packet_start..packet.packet.packet_end),
        available: frame_range(packet.packet.available_start..packet.packet.available_end),
        model_qpc: packet.packet.wasapi_qpc.map(qpc_values),
        original_clock: packet.original_clock.map(|clock| PacketClock {
            callback_seconds_bits: ExactU64(clock.callback_monotonic_seconds_bits),
            capture_delay_seconds_bits: clock.capture_delay_seconds_bits.map(ExactU64),
            capture_start_seconds_bits: clock.capture_start_seconds_bits.map(ExactU64),
            capture_clock_verified: clock.capture_clock_verified,
            raw_qpc: clock.wasapi_qpc.map(raw_qpc),
        }),
    }
}

// A missing diagnostic is not the same as a captured invalid QPC. The latter
// is consistent only when the scan correctly omitted the invalid model input.
fn qpc_evidence_matches(model: Option<RawPacketQpc>, raw: Option<WasapiQpcDiagnostic>) -> bool {
    match raw {
        None => false,
        Some(raw) if raw.validity == WasapiQpcValidity::Valid => {
            model
                == Some(RawPacketQpc {
                    capture_nanos: raw.capture_nanos,
                    callback_nanos: raw.callback_nanos,
                })
        }
        Some(_) => model.is_none(),
    }
}

fn frozen_packets_presence(packets: &[CandidatePacketEvidence]) -> EvidencePresence {
    if packets.iter().all(|packet| {
        packet
            .original_clock
            .is_some_and(|clock| qpc_evidence_matches(packet.packet.wasapi_qpc, clock.wasapi_qpc))
    }) {
        EvidencePresence::Included
    } else {
        EvidencePresence::Unknown
    }
}

fn pair_current_ring_packets(
    retained: Option<&std::ops::Range<u64>>,
    clocks: &[PretriggerPacketRecovery],
    packets: &[PacketInfo],
) -> Result<(EvidencePresence, Vec<CandidatePacket>), String> {
    if packets.len() > MAX_JCEV_PACKETS_PER_EVENT {
        return Err("current ring packet count exceeds limit".into());
    }
    let mut result = Vec::new();
    result
        .try_reserve_exact(packets.len())
        .map_err(|_| "cannot allocate current ring packets")?;
    let mut clock_iter = clocks.iter().peekable();
    let mut next = retained.map(|range| range.start);
    let mut complete = retained.is_some();
    for packet in packets {
        while clock_iter
            .peek()
            .is_some_and(|clock| clock.end <= packet.packet_start)
        {
            clock_iter.next();
        }
        let clock = clock_iter
            .peek()
            .filter(|clock| clock.start == packet.packet_start && clock.end == packet.packet_end)
            .copied();
        if next != Some(packet.available_start) {
            complete = false;
        }
        next = Some(packet.available_end);
        let original_clock = clock.map(|clock| {
            if !qpc_evidence_matches(packet.wasapi_qpc, clock.wasapi_qpc) {
                complete = false;
            }
            PacketClock {
                callback_seconds_bits: ExactU64(clock.callback_monotonic_seconds.to_bits()),
                capture_delay_seconds_bits: clock
                    .capture_delay_seconds
                    .map(|value| ExactU64(value.to_bits())),
                capture_start_seconds_bits: clock
                    .capture_start_seconds
                    .map(|value| ExactU64(value.to_bits())),
                capture_clock_verified: clock.capture_clock_verified,
                raw_qpc: clock.wasapi_qpc.map(raw_qpc),
            }
        });
        if original_clock.is_none() {
            complete = false;
        }
        result.push(CandidatePacket {
            original: frame_range(packet.packet_start..packet.packet_end),
            available: frame_range(packet.available_start..packet.available_end),
            model_qpc: packet.wasapi_qpc.map(qpc_values),
            original_clock,
        });
    }
    if next != retained.map(|range| range.end) {
        complete = false;
    }
    Ok((
        if complete {
            EvidencePresence::Included
        } else {
            EvidencePresence::Unknown
        },
        result,
    ))
}

struct TemplateBuffer(Vec<u8>);
impl Write for TemplateBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_TEMPLATE_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::other("template exceeds diagnostic limit"));
        }
        self.0
            .try_reserve_exact(bytes.len())
            .map_err(|_| io::Error::other("cannot allocate template copy"))?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// This is the worker's internal template serialization, not the original
// external JSON text. A mismatch never produces a fabricated matched copy.
fn matched_template(recovery: &PreparedEnvelopeRecovery<'_>) -> (Option<String>, Option<[u8; 32]>) {
    let mut template = TemplateBuffer(Vec::new());
    if serde_json::to_writer(&mut template, &recovery.request.manifest).is_ok()
        && <[u8; 32]>::from(Sha256::digest(&template.0)) == recovery.manifest_digest
    {
        match String::from_utf8(template.0) {
            Ok(json) => (Some(json), Some(recovery.manifest_digest)),
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    }
}

fn event_from_timing(
    recovery: &PreparedEnvelopeRecovery<'_>,
    timing: CandidateTimingEvidence<'_>,
    input_channels: usize,
) -> Result<CandidateEvent, String> {
    if recovery.observation != Some(timing.observation) {
        return Err("frozen timing and original event differ".into());
    }
    let observation = timing.observation;
    let packets_presence = frozen_packets_presence(timing.packets);
    let mut packets = Vec::new();
    packets
        .try_reserve_exact(timing.packets.len())
        .map_err(|_| "cannot allocate packet evidence")?;
    let packet_bytes = packets
        .capacity()
        .checked_mul(std::mem::size_of::<CandidatePacket>())
        .filter(|bytes| *bytes <= MAX_JCEV_METADATA_BYTES)
        .ok_or("packet evidence exceeds diagnostic budget")?;
    let _ = packet_bytes;
    packets.extend(timing.packets.iter().copied().map(packet_evidence));
    let mut channels = Vec::new();
    channels
        .try_reserve_exact(recovery.request.channels.len())
        .map_err(|_| "cannot allocate channel evidence")?;
    let mut channel_valid = !recovery.request.channels.is_empty();
    let mut marks = [0_u8; 8192];
    for &channel in &recovery.request.channels {
        match u16::try_from(channel) {
            Ok(channel) if usize::from(channel) < input_channels => {
                let index = usize::from(channel);
                let mask = 1_u8 << (index % 8);
                if marks[index / 8] & mask != 0 {
                    channel_valid = false;
                } else {
                    marks[index / 8] |= mask;
                    channels.push(channel);
                }
            }
            _ => channel_valid = false,
        }
    }
    let source_channels = if channel_valid {
        EvidenceValue::Included(channels)
    } else {
        EvidenceValue::Unknown
    };
    let (static_manifest_json, static_manifest_sha256) = matched_template(recovery);
    let (admission_state, capture_id) = admission(recovery.status);
    let plan = timing.plan.map(|plan| {
        let candidates = plan.candidates();
        CandidatePlan {
            earliest: ExactU64(candidates.earliest),
            latest: ExactU64(candidates.latest),
            saved: frame_range(plan.saved_range()),
            saved_frames: ExactU64(plan.saved_frames()),
        }
    });
    Ok(CandidateEvent {
        event_id: recovery.request.manifest.run_id.clone(),
        run_id: recovery.request.manifest.run_id.clone(),
        audio_data_id: recovery.request.manifest.audio_data_id.clone(),
        source_channels,
        stream_generation: ExactU64(timing.stream_generation),
        model_version: timing.model_version,
        trigger_qpc_ticks: ExactU64(
            u64::try_from(observation.trigger.qpc.ticks()).map_err(|_| "negative QPC ticks")?,
        ),
        trigger_qpc_frequency_hz: ExactU64(
            u64::try_from(observation.trigger.qpc.frequency_hz())
                .map_err(|_| "invalid QPC frequency")?,
        ),
        observed_elapsed_ns: None,
        monotonic_origin_id: None,
        requested_monotonic_seconds_bits: timing.requested_monotonic_seconds_bits.map(ExactU64),
        attach_monotonic_seconds_bits: timing
            .bounds
            .map(|bounds| ExactU64(bounds.attach_monotonic_seconds.to_bits())),
        assumed_errors: observation.assumed_errors.map(|value| TimingAssumptions {
            trigger_ns: ExactU64(value.trigger_ns),
            capture_ns: ExactU64(value.capture_ns),
        }),
        max_adjacent_error_ns: ExactU64(observation.max_adjacent_error_ns),
        target_frames: ExactU64(timing.target_frames),
        warmup_frames: ExactU64(timing.warmup_frames),
        scan_state: scan_state(timing.outcome),
        scan_error: timing.candidate_error.map(scan_error).transpose()?,
        admission_state,
        capture_id,
        scan_cursor: EvidenceValue::Included(ExactU64(timing.scan_cursor)),
        retained: timing.retained.map(frame_range),
        packets_presence,
        ring_fault: observed_ring_fault(timing.ring_fault),
        plan,
        static_manifest_json,
        static_manifest_sha256,
        packets,
    })
}

fn make_descriptor(
    run_id: &str,
    snapshot_id: &str,
    directory_identity: DirectoryIdentity,
    recovery: &PreparedEnvelopeRecovery<'_>,
    timing: Option<CandidateTimingEvidence<'_>>,
    source_status: SourceRecoveryStatus,
    inflight_unknown: EvidenceValue<bool>,
    current_packets: Option<(EvidencePresence, Vec<CandidatePacket>)>,
) -> Result<JcevDescriptor, String> {
    if source_status.source_quiescent != Some(true) {
        return Err("source callbacks are not quiescent".into());
    }
    let snapshot = &recovery.ring_snapshot;
    let channels =
        u16::try_from(snapshot.channels).map_err(|_| "input channel count exceeds JCEV")?;
    if channels == 0 {
        return Err("input channel count is zero".into());
    }
    let event = timing
        .map(|timing| event_from_timing(recovery, timing, snapshot.channels))
        .transpose()?;
    let no_unknown_inflight = inflight_unknown == EvidenceValue::Included(false);
    let (mut ring_packets_presence, ring_packets) =
        current_packets.unwrap_or((EvidencePresence::NotCaptured, Vec::new()));
    if !no_unknown_inflight && ring_packets_presence == EvidencePresence::Included {
        ring_packets_presence = EvidencePresence::Unknown;
    }
    let ring_packet_bytes = ring_packets
        .capacity()
        .checked_mul(std::mem::size_of::<CandidatePacket>())
        .filter(|bytes| *bytes <= MAX_JCEV_METADATA_BYTES)
        .ok_or("current ring packet evidence exceeds budget")?;
    let event_bytes = if let Some(event) = &event {
        let channel_bytes = match &event.source_channels {
            EvidenceValue::Included(channels) => channels
                .capacity()
                .checked_mul(std::mem::size_of::<u16>())
                .ok_or("event channel size overflow")?,
            _ => 0,
        };
        event
            .packets
            .capacity()
            .checked_mul(std::mem::size_of::<CandidatePacket>())
            .and_then(|value| value.checked_add(channel_bytes))
            .and_then(|value| value.checked_add(event.event_id.capacity()))
            .and_then(|value| value.checked_add(event.run_id.capacity()))
            .and_then(|value| value.checked_add(event.audio_data_id.capacity()))
            .and_then(|value| {
                value.checked_add(
                    event
                        .static_manifest_json
                        .as_ref()
                        .map_or(0, String::capacity),
                )
            })
            .filter(|value| *value <= MAX_JCEV_METADATA_BYTES)
            .ok_or("event evidence exceeds diagnostic budget")?
    } else {
        0
    };
    let event_bytes = event_bytes
        .checked_add(ring_packet_bytes)
        .filter(|bytes| *bytes <= MAX_JCEV_METADATA_BYTES)
        .ok_or("packet evidence exceeds diagnostic budget")?;
    let mut pages = Vec::new();
    if let Some(range) = &snapshot.retained {
        let frames = range
            .end
            .checked_sub(range.start)
            .filter(|value| *value != 0)
            .ok_or("invalid ring range")?;
        let frames_per_page = MAX_JCEV_PAGE_SAMPLES / u64::from(channels);
        if frames_per_page == 0 {
            return Err("input frame exceeds JCEV page limit".into());
        }
        let page_count =
            usize::try_from(frames.div_ceil(frames_per_page)).map_err(|_| "page count overflow")?;
        if page_count > MAX_JCEV_PAGES {
            return Err("ring exceeds JCEV page limit".into());
        }
        let minimum = page_count
            .checked_mul(std::mem::size_of::<PageDescriptor>())
            .and_then(|value| {
                page_count
                    .checked_mul(snapshot.channels)
                    .and_then(|n| n.checked_mul(std::mem::size_of::<u16>()))
                    .and_then(|bytes| value.checked_add(bytes))
            })
            .and_then(|value| value.checked_add(event_bytes))
            .filter(|bytes| *bytes <= MAX_JCEV_METADATA_BYTES)
            .ok_or("ring page plan exceeds budget")?;
        pages
            .try_reserve_exact(page_count)
            .map_err(|_| "cannot allocate ring page plan")?;
        let mut accounted = pages
            .capacity()
            .checked_mul(std::mem::size_of::<PageDescriptor>())
            .and_then(|value| value.checked_add(event_bytes))
            .ok_or("ring page plan overflow")?;
        let mut start = range.start;
        for index in 0..page_count {
            let end = start
                .checked_add((range.end - start).min(frames_per_page))
                .ok_or("ring page end overflow")?;
            let mut channel_order = Vec::new();
            channel_order
                .try_reserve_exact(snapshot.channels)
                .map_err(|_| "cannot allocate ring channel map")?;
            accounted = channel_order
                .capacity()
                .checked_mul(std::mem::size_of::<u16>())
                .and_then(|bytes| accounted.checked_add(bytes))
                .filter(|bytes| *bytes <= MAX_JCEV_METADATA_BYTES)
                .ok_or("ring page plan exceeds budget")?;
            channel_order.extend(0..channels);
            pages.push(PageDescriptor {
                ordinal: u32::try_from(index).map_err(|_| "page index overflow")?,
                object_id: 1,
                part_index: u32::try_from(index).map_err(|_| "page index overflow")?,
                part_count: u32::try_from(page_count).map_err(|_| "page count overflow")?,
                kind: PageKind::Ring,
                owner_capture_id: None,
                commit_state: CommitState::NotApplicable,
                original_block: None,
                whole: frame_range(range.clone()),
                range: frame_range(start..end),
                channels: channel_order,
                original_qpc: None,
                callback_seconds_bits: None,
                capture_delay_seconds_bits: None,
                capture_clock_verified: None,
            });
            start = end;
        }
        if accounted < minimum || start != range.end {
            return Err("ring page plan accounting differs".into());
        }
    }
    let (selected_admission, _) = admission(recovery.status);
    let mut events = Vec::new();
    if let Some(event) = event {
        events
            .try_reserve_exact(1)
            .map_err(|_| "cannot allocate selected event")?;
        events.push(event);
    }
    let descriptor = JcevDescriptor {
        version: 1,
        snapshot_id: snapshot_id.to_owned(),
        selected_run_id: EvidenceValue::Included(run_id.to_owned()),
        selected_run_admission: EvidenceValue::Included(selected_admission),
        directory_identity,
        stream_generation: ExactU64(snapshot.generation),
        sample_rate: snapshot.sample_rate,
        input_channels: channels,
        source: source_evidence(source_status, inflight_unknown),
        presence: EvidencePresenceMap {
            ring: if snapshot.retained.is_some() && no_unknown_inflight {
                EvidencePresence::Included
            } else {
                EvidencePresence::Unknown
            },
            events: EvidencePresence::Unknown,
            queued_input: EvidencePresence::NotCaptured,
            owners: EvidencePresence::NotCaptured,
        },
        ring_fault: observed_ring_fault(snapshot.fault),
        ring_range: snapshot.retained.clone().map(frame_range),
        ring_packets_presence,
        ring_packets,
        events,
        owners: Vec::new(),
        pages,
    };
    preflight_jcev(&descriptor)
        .map_err(|error| format!("invalid diagnostic JCEV plan: {error}"))?;
    Ok(descriptor)
}

/// Build and validate before the caller creates a recovery file. A missing
/// frozen scan yields events=Unknown and no fabricated event record.
fn current_ring_packets(
    worker: &CpalCaptureWorker,
    run_id: &str,
    recovery: &PreparedEnvelopeRecovery<'_>,
) -> Result<(EvidencePresence, Vec<CandidatePacket>), String> {
    let mut count = 0_usize;
    worker.visit_prepared_ring_recovery_packets(run_id, &recovery.ring_snapshot, |_| {
        count = count.saturating_add(1);
    })?;
    if count > MAX_JCEV_PACKETS_PER_EVENT {
        return Err("current ring packet count exceeds limit".into());
    }
    let mut packets = Vec::new();
    packets
        .try_reserve_exact(count)
        .map_err(|_| "cannot allocate current ring descriptors")?;
    let mut overflow = false;
    worker.visit_prepared_ring_recovery_packets(run_id, &recovery.ring_snapshot, |packet| {
        if packets.len() >= count {
            overflow = true;
        } else {
            packets.push(packet);
        }
    })?;
    if overflow || packets.len() != count {
        return Err("current ring packets changed during inspection".into());
    }
    pair_current_ring_packets(
        recovery.ring_snapshot.retained.as_ref(),
        &recovery.packets,
        &packets,
    )
}

pub fn plan_diagnostic_ring(
    worker: &CpalCaptureWorker,
    run_id: &str,
    snapshot_id: &str,
    directory_identity: DirectoryIdentity,
) -> Result<DiagnosticRingPlan, String> {
    if !worker.source_recovery_ready() {
        return Err("source must be stopped and callbacks quiescent".into());
    }
    let source_status = worker.source_recovery_status();
    let inflight_unknown = worker
        .input_inflight_unknown()
        .map_or(EvidenceValue::Unknown, EvidenceValue::Included);
    let recovery = worker
        .prepared_envelope_recovery(run_id)?
        .ok_or("prepared run not found")?;
    let timing = worker.prepared_timing_evidence(run_id)?;
    let current_packets = current_ring_packets(worker, run_id, &recovery)?;
    let descriptor = make_descriptor(
        run_id,
        snapshot_id,
        directory_identity,
        &recovery,
        timing,
        source_status,
        inflight_unknown,
        Some(current_packets),
    )?;
    Ok(DiagnosticRingPlan {
        descriptor,
        snapshot: recovery.ring_snapshot.clone(),
        run_id: run_id.to_owned(),
        source_status,
        observation: recovery.observation,
        admission: recovery.status,
    })
}

/// Consume a preflighted plan and the caller's already exclusively created
/// recovery file. Source checks and all I/O are synchronous on this stopped
/// diagnostic path; callers must not run this on an audio callback.
pub fn persist_diagnostic_ring(
    worker: &CpalCaptureWorker,
    plan: DiagnosticRingPlan,
    file: AnchoredRecovery,
) -> Result<DiagnosticRingArtifact, DiagnosticRingWriteFailure> {
    let path = file.resolved_guid_path().to_owned();
    let fail = |message: String| DiagnosticRingWriteFailure {
        possible_file: path.clone(),
        message,
        receipt: None,
    };
    let refreshed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        plan_diagnostic_ring(
            worker,
            &plan.run_id,
            &plan.descriptor.snapshot_id,
            plan.descriptor.directory_identity.clone(),
        )
    }))
    .map_err(|_| fail("diagnostic preflight outcome is unknown after panic".into()))?
    .map_err(&fail)?;
    if refreshed.descriptor != plan.descriptor
        || refreshed.snapshot != plan.snapshot
        || refreshed.source_status != plan.source_status
        || refreshed.observation != plan.observation
        || refreshed.admission != plan.admission
    {
        return Err(fail("diagnostic source changed after preflight".into()));
    }
    let source_status = plan.source_status;
    let inflight_unknown = plan.descriptor.source.inflight_unknown.clone();
    let snapshot = plan.snapshot;
    let run_id = plan.run_id;
    let receipt = persist_jcev_from_source(file, plan.descriptor, |page, range, output| {
        if page.kind != PageKind::Ring {
            return Err(io::Error::other(
                "diagnostic source only supports ring pages",
            ));
        }
        worker
            .copy_prepared_ring_recovery_range(&run_id, &snapshot, range, output)
            .map_err(io::Error::other)?;
        Ok(output.len())
    })
    .map_err(|error| DiagnosticRingWriteFailure {
        possible_file: error.possible_file,
        message: error.message,
        receipt: None,
    })?;
    let unchanged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        worker.source_recovery_ready()
            && worker.source_recovery_status() == source_status
            && worker
                .input_inflight_unknown()
                .map_or(EvidenceValue::Unknown, EvidenceValue::Included)
                == inflight_unknown
            && worker
                .prepared_envelope_recovery(&run_id)
                .ok()
                .flatten()
                .is_some_and(|recovery| {
                    recovery.ring_snapshot == snapshot
                        && recovery.observation == plan.observation
                        && recovery.status == plan.admission
                })
    }))
    .unwrap_or(false);
    if !unchanged {
        return Err(DiagnosticRingWriteFailure {
            possible_file: path,
            message: "source state changed after file write; file is diagnostic only".into(),
            receipt: Some(receipt),
        });
    }
    Ok(DiagnosticRingArtifact { receipt })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anchored_wav::AnchoredDirectory;
    use crate::audio::{CaptureBounds, TimingQuality};
    use crate::candidate_coverage::CandidateCoverage;
    use crate::capture_manifest::{CaptureManifest, LegacyMetadata};
    use crate::capture_worker::{CandidatePacketClockEvidence, StaticEnvelopeRequest};
    use crate::pretrigger_alignment::CandidateRange;
    use crate::pretrigger_ring::{GenerationTrigger, PacketInfo, PretriggerRing};
    use crate::qpc_alignment::TriggerQpc;
    use std::time::Instant;

    fn fixture(
        channels: u16,
        frames: usize,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        PretriggerRing,
        StaticEnvelopeRequest,
        SourceRecoveryStatus,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let order: Vec<usize> = if channels >= 2 { vec![1, 0] } else { vec![0] };
        let manifest = CaptureManifest::new(
            "run-one".into(),
            "audio-one".into(),
            directory.join("audio-one.wav"),
            1_000,
            order.iter().map(|&channel| channel as u16).collect(),
            4,
            LegacyMetadata {
                product_model: "test".into(),
                record_date: "2026-11-16".into(),
                barcode: None,
                analyse_config: None,
            },
            serde_json::json!({}),
            serde_json::json!({}),
            serde_json::json!({}),
        )
        .unwrap();
        let request = StaticEnvelopeRequest {
            duration_seconds: 0.004,
            channels: order,
            directory: directory.clone(),
            manifest,
        };
        let ring = PretriggerRing::new(7, 1_000, channels, frames, 4, 2, 16 * 1024 * 1024).unwrap();
        let source = SourceRecoveryStatus {
            source_quiescent: Some(true),
            pending_start: None,
            first_unprojected_sample: None,
            first_software_rejected_sample: None,
            backend_faults: 0,
            input_fault: None,
        };
        (temp, directory, ring, request, source)
    }

    fn recovery<'a>(
        request: &'a StaticEnvelopeRequest,
        ring: &PretriggerRing,
        observation: Option<PretriggerObservation>,
        status: PreparedEnvelopeStatus,
    ) -> PreparedEnvelopeRecovery<'a> {
        let digest = Sha256::digest(serde_json::to_vec(&request.manifest).unwrap()).into();
        PreparedEnvelopeRecovery {
            request,
            manifest_digest: digest,
            observation,
            envelope_manifest: None,
            status,
            reservation_state: None,
            ring_snapshot: ring.recovery_snapshot(),
            packets: Vec::new(),
        }
    }

    #[test]
    fn empty_ring_and_missing_timing_remain_unknown_without_a_fake_event() {
        let (_temp, directory, ring, request, source) = fixture(2, 8);
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let mut recovery = recovery(&request, &ring, None, PreparedEnvelopeStatus::Ready);
        let descriptor = make_descriptor(
            "run-one",
            "snapshot-empty",
            anchor.identity().clone(),
            &recovery,
            None,
            source,
            EvidenceValue::Included(false),
            None,
        )
        .unwrap();
        assert_eq!(
            descriptor.selected_run_id,
            EvidenceValue::Included("run-one".into())
        );
        assert_eq!(
            descriptor.selected_run_admission,
            EvidenceValue::Included(AdmissionState::Ready)
        );
        assert_eq!(descriptor.presence.ring, EvidencePresence::Unknown);
        assert_eq!(descriptor.ring_range, None);
        assert_eq!(descriptor.presence.events, EvidencePresence::Unknown);
        assert!(descriptor.events.is_empty() && descriptor.pages.is_empty());
        assert_eq!(
            descriptor.presence.queued_input,
            EvidencePresence::NotCaptured
        );
        assert_eq!(descriptor.presence.owners, EvidencePresence::NotCaptured);
        assert_eq!(
            descriptor.source.accepted_through,
            EvidenceValue::NotCaptured
        );
        assert_eq!(
            descriptor.source.coordinator_cursor,
            EvidenceValue::NotCaptured
        );
        assert_eq!(
            descriptor.source.queued_block_count,
            EvidenceValue::NotCaptured
        );
        assert_eq!(
            descriptor.source.first_software_rejected_sample,
            EvidenceValue::Unknown
        );
        assert_eq!(descriptor.ring_fault, EvidenceValue::Absent);
        assert!(matched_template(&recovery).0.is_some());
        recovery.manifest_digest = [0; 32];
        assert_eq!(matched_template(&recovery), (None, None));
        let mut not_quiescent = source;
        not_quiescent.source_quiescent = Some(false);
        assert!(make_descriptor(
            "run-one",
            "snapshot-empty",
            anchor.identity().clone(),
            &recovery,
            None,
            not_quiescent,
            EvidenceValue::Unknown,
            None
        )
        .is_err());
    }

    #[test]
    fn current_ring_packets_keep_raw_validity_and_incomplete_pairing_unknown() {
        let valid = WasapiQpcDiagnostic {
            capture_nanos: 1_000_000_000,
            callback_nanos: 1_010_000_000,
            validity: WasapiQpcValidity::Valid,
        };
        let invalid = WasapiQpcDiagnostic {
            capture_nanos: 0,
            callback_nanos: 1_014_000_000,
            validity: WasapiQpcValidity::CaptureZero,
        };
        let packets = [
            PacketInfo {
                packet_start: 0,
                packet_end: 4,
                available_start: 0,
                available_end: 4,
                wasapi_qpc: Some(RawPacketQpc {
                    capture_nanos: valid.capture_nanos,
                    callback_nanos: valid.callback_nanos,
                }),
            },
            PacketInfo {
                packet_start: 4,
                packet_end: 8,
                available_start: 4,
                available_end: 8,
                wasapi_qpc: None,
            },
        ];
        let clocks = [
            PretriggerPacketRecovery {
                start: 0,
                end: 4,
                callback_monotonic_seconds: f64::from_bits(0x7ff8_0000_0000_0042),
                capture_delay_seconds: Some(-0.0),
                capture_start_seconds: None,
                capture_clock_verified: false,
                wasapi_qpc: Some(valid),
            },
            PretriggerPacketRecovery {
                start: 4,
                end: 8,
                callback_monotonic_seconds: 1.0,
                capture_delay_seconds: None,
                capture_start_seconds: None,
                capture_clock_verified: false,
                wasapi_qpc: Some(invalid),
            },
        ];
        let (presence, paired) =
            pair_current_ring_packets(Some(&(0..8)), &clocks, &packets).unwrap();
        assert_eq!(presence, EvidencePresence::Included);
        assert_eq!(paired.len(), 2);
        assert_eq!(
            paired[0].original_clock.unwrap().callback_seconds_bits,
            ExactU64(0x7ff8_0000_0000_0042)
        );
        assert_eq!(
            paired[0].original_clock.unwrap().capture_delay_seconds_bits,
            Some(ExactU64((-0.0_f64).to_bits()))
        );
        assert_eq!(
            paired[1].original_clock.unwrap().raw_qpc.unwrap().validity,
            QpcValidity::CaptureZero
        );
        assert_eq!(paired[1].model_qpc, None);
        let (presence, missing) =
            pair_current_ring_packets(Some(&(0..8)), &clocks[..1], &packets).unwrap();
        assert_eq!(presence, EvidencePresence::Unknown);
        assert_eq!(missing.len(), 2);
        assert!(missing[1].original_clock.is_none());
        let mut conflicting = packets;
        conflicting[1].wasapi_qpc = Some(RawPacketQpc {
            capture_nanos: 123,
            callback_nanos: 456,
        });
        let (presence, saved) =
            pair_current_ring_packets(Some(&(0..8)), &clocks, &conflicting).unwrap();
        assert_eq!(presence, EvidencePresence::Unknown);
        assert!(saved[1].model_qpc.is_some() && saved[1].original_clock.unwrap().raw_qpc.is_some());
    }

    #[test]
    fn frozen_packet_presence_requires_original_clock_and_matching_qpc() {
        let valid = WasapiQpcDiagnostic {
            capture_nanos: 1_000_000_000,
            callback_nanos: 1_010_000_000,
            validity: WasapiQpcValidity::Valid,
        };
        let invalid = WasapiQpcDiagnostic {
            capture_nanos: 0,
            callback_nanos: 1_014_000_000,
            validity: WasapiQpcValidity::CaptureZero,
        };
        let clock = |qpc| CandidatePacketClockEvidence {
            callback_monotonic_seconds_bits: 0x7ff8_0000_0000_0042,
            capture_delay_seconds_bits: Some((-0.0_f64).to_bits()),
            capture_start_seconds_bits: None,
            capture_clock_verified: false,
            wasapi_qpc: qpc,
        };
        let mut packets = [
            CandidatePacketEvidence {
                packet: PacketInfo {
                    packet_start: 0,
                    packet_end: 4,
                    available_start: 0,
                    available_end: 4,
                    wasapi_qpc: Some(RawPacketQpc {
                        capture_nanos: valid.capture_nanos,
                        callback_nanos: valid.callback_nanos,
                    }),
                },
                original_clock: Some(clock(Some(valid))),
            },
            CandidatePacketEvidence {
                packet: PacketInfo {
                    packet_start: 4,
                    packet_end: 8,
                    available_start: 4,
                    available_end: 8,
                    wasapi_qpc: None,
                },
                original_clock: Some(clock(Some(invalid))),
            },
        ];
        assert_eq!(frozen_packets_presence(&[]), EvidencePresence::Included);
        assert_eq!(
            frozen_packets_presence(&packets),
            EvidencePresence::Included
        );
        let preserved = packet_evidence(packets[1]);
        assert_eq!(preserved.model_qpc, None);
        assert_eq!(
            preserved.original_clock.unwrap().raw_qpc.unwrap().validity,
            QpcValidity::CaptureZero
        );
        packets[1].original_clock = None;
        assert_eq!(frozen_packets_presence(&packets), EvidencePresence::Unknown);
        packets[1].original_clock = Some(clock(None));
        assert_eq!(frozen_packets_presence(&packets), EvidencePresence::Unknown);
        packets[1].original_clock = Some(clock(Some(invalid)));
        packets[1].packet.wasapi_qpc = Some(RawPacketQpc {
            capture_nanos: 0,
            callback_nanos: invalid.callback_nanos,
        });
        assert_eq!(frozen_packets_presence(&packets), EvidencePresence::Unknown);
        let preserved = packet_evidence(packets[1]);
        assert!(
            preserved.model_qpc.is_some() && preserved.original_clock.unwrap().raw_qpc.is_some()
        );
        packets[1].packet.wasapi_qpc = None;
        packets[0].packet.wasapi_qpc = Some(RawPacketQpc {
            capture_nanos: valid.capture_nanos + 1,
            callback_nanos: valid.callback_nanos,
        });
        assert_eq!(frozen_packets_presence(&packets), EvidencePresence::Unknown);
    }

    #[test]
    fn unknown_inflight_downgrades_ring_without_discarding_samples_or_packets() {
        let (_temp, directory, mut ring, request, source) = fixture(2, 8);
        let raw = RawPacketQpc {
            capture_nanos: 1_000_000_000,
            callback_nanos: 1_010_000_000,
        };
        ring.push(7, 0, &[0.0; 16], Some(raw)).unwrap();
        let recovery = recovery(&request, &ring, None, PreparedEnvelopeStatus::Bound);
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let packet = PacketInfo {
            packet_start: 0,
            packet_end: 8,
            available_start: 0,
            available_end: 8,
            wasapi_qpc: Some(raw),
        };
        let clock = PretriggerPacketRecovery {
            start: 0,
            end: 8,
            capture_start_seconds: None,
            callback_monotonic_seconds: 1.0,
            capture_delay_seconds: Some(-0.0),
            capture_clock_verified: false,
            wasapi_qpc: Some(WasapiQpcDiagnostic {
                capture_nanos: raw.capture_nanos,
                callback_nanos: raw.callback_nanos,
                validity: WasapiQpcValidity::Valid,
            }),
        };
        let (presence, packets) =
            pair_current_ring_packets(Some(&(0..8)), &[clock], &[packet]).unwrap();
        assert_eq!(presence, EvidencePresence::Included);
        for (status, expected) in [
            (EvidenceValue::Included(false), EvidencePresence::Included),
            (EvidenceValue::Included(true), EvidencePresence::Unknown),
            (EvidenceValue::Unknown, EvidencePresence::Unknown),
        ] {
            let descriptor = make_descriptor(
                "run-one",
                "snapshot-inflight",
                anchor.identity().clone(),
                &recovery,
                None,
                source,
                status.clone(),
                Some((presence, packets.clone())),
            )
            .unwrap();
            assert_eq!(descriptor.source.inflight_unknown, status);
            assert_eq!(descriptor.presence.ring, expected);
            assert_eq!(descriptor.ring_packets_presence, expected);
            assert_eq!(descriptor.ring_range, Some(frame_range(0..8)));
            assert_eq!(descriptor.pages.len(), 1);
            assert_eq!(descriptor.ring_packets, packets);
            assert_eq!(
                descriptor.presence.queued_input,
                EvidencePresence::NotCaptured
            );
        }
    }

    #[test]
    fn frozen_event_preserves_channel_order_template_digest_and_separate_ring_faults() {
        let (_temp, directory, mut ring, request, mut source) = fixture(2, 8);
        let samples = [0.0; 16];
        ring.push(
            7,
            0,
            &samples[..8],
            Some(RawPacketQpc {
                capture_nanos: 1_000_000_000,
                callback_nanos: 1_010_000_000,
            }),
        )
        .unwrap();
        ring.push(
            7,
            4,
            &samples[8..],
            Some(RawPacketQpc {
                capture_nanos: 1_004_000_000,
                callback_nanos: 1_014_000_000,
            }),
        )
        .unwrap();
        let pin = ring.pin(7, 0..1).unwrap();
        assert!(ring.push(7, 8, &[1.0, 2.0], None).is_err());
        assert_eq!(ring.pin_range(pin), Ok(0..1));
        let observation = PretriggerObservation {
            trigger: GenerationTrigger {
                generation: 7,
                qpc: TriggerQpc::new(10_001_000, 10_000_000).unwrap(),
            },
            observed_at: Instant::now(),
            assumed_errors: None,
            max_adjacent_error_ns: 1_000,
        };
        let recovery = recovery(
            &request,
            &ring,
            Some(observation),
            PreparedEnvelopeStatus::Bound,
        );
        let candidates = CandidateRange {
            earliest: 1,
            latest: 1,
            assumed_errors: None,
            max_adjacent_error_ns: 1_000,
            trigger: observation.trigger,
            sample_rate: 1_000,
        };
        let plan = CandidateCoverage::new(candidates, 4).unwrap();
        let packet = CandidatePacketEvidence {
            packet: PacketInfo {
                packet_start: 0,
                packet_end: 4,
                available_start: 0,
                available_end: 4,
                wasapi_qpc: Some(RawPacketQpc {
                    capture_nanos: 1_000_000_000,
                    callback_nanos: 1_010_000_000,
                }),
            },
            original_clock: Some(CandidatePacketClockEvidence {
                callback_monotonic_seconds_bits: 0x7ff8_0000_0000_0042,
                capture_delay_seconds_bits: Some((-0.0_f64).to_bits()),
                capture_start_seconds_bits: None,
                capture_clock_verified: false,
                wasapi_qpc: None,
            }),
        };
        let second = CandidatePacketEvidence {
            packet: PacketInfo {
                packet_start: 4,
                packet_end: 8,
                available_start: 4,
                available_end: 8,
                wasapi_qpc: Some(RawPacketQpc {
                    capture_nanos: 1_004_000_000,
                    callback_nanos: 1_014_000_000,
                }),
            },
            original_clock: None,
        };
        let packets = [packet, second];
        let bounds = CaptureBounds {
            requested_monotonic_seconds: -0.0,
            attach_sample: 1,
            attach_monotonic_seconds: 1.5,
            timing_quality: TimingQuality::UnverifiedCaptureClock,
            warmup_frames: 50,
            target_frames: 4,
            retained_start: 51,
            retained_end: 55,
        };
        let timing = CandidateTimingEvidence {
            model_version: 1,
            observation,
            stream_generation: 7,
            scan_cursor: 8,
            retained: Some(0..8),
            ring_fault: None,
            sample_rate: 1_000,
            target_frames: 4,
            warmup_frames: 50,
            requested_monotonic_seconds_bits: Some((-0.0_f64).to_bits()),
            outcome: CandidateEvidenceOutcome::Resolved,
            candidate_error: None,
            bounds: Some(bounds),
            plan: Some(&plan),
            packets: &packets,
        };
        source.input_fault = Some(InputFault::QueueFull);
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let descriptor = make_descriptor(
            "run-one",
            "snapshot-fault",
            anchor.identity().clone(),
            &recovery,
            Some(timing),
            source,
            EvidenceValue::Included(false),
            None,
        )
        .unwrap();
        assert_eq!(
            descriptor.ring_fault,
            EvidenceValue::Included(ScanRingFault::ProtectedHistory)
        );
        let event = &descriptor.events[0];
        assert_eq!(event.packets_presence, EvidencePresence::Unknown);
        assert_eq!(event.ring_fault, EvidenceValue::Absent);
        assert_eq!(event.source_channels, EvidenceValue::Included(vec![1, 0]));
        assert_eq!(event.scan_cursor, EvidenceValue::Included(ExactU64(8)));
        assert_eq!(
            event.requested_monotonic_seconds_bits,
            Some(ExactU64((-0.0_f64).to_bits()))
        );
        assert_eq!(
            event.attach_monotonic_seconds_bits,
            Some(ExactU64(1.5_f64.to_bits()))
        );
        assert!(event.static_manifest_json.is_some() && event.static_manifest_sha256.is_some());
        assert_eq!(
            event.packets[0]
                .original_clock
                .unwrap()
                .callback_seconds_bits,
            ExactU64(0x7ff8_0000_0000_0042)
        );
        assert_eq!(event.packets.len(), 2);
        assert!(event.packets[1].original_clock.is_none());
        assert_eq!(descriptor.presence.events, EvidencePresence::Unknown);
        assert_eq!(
            descriptor.presence.queued_input,
            EvidencePresence::NotCaptured
        );
    }

    #[test]
    fn paged_ring_source_preserves_cross_page_bits_and_does_not_acknowledge() {
        let (_temp, directory, mut ring, request, source) = fixture(2, 524_289);
        let mut samples = vec![0.0_f32; 1_048_578];
        samples[0] = f32::from_bits(0x8000_0000);
        samples[1_048_575] = f32::from_bits(0x7fc0_1234);
        samples[1_048_576] = f32::from_bits(0x7fa0_0001);
        ring.push(7, 0, &samples, None).unwrap();
        let snapshot = ring.recovery_snapshot();
        let recovery = recovery(&request, &ring, None, PreparedEnvelopeStatus::Bound);
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let descriptor = make_descriptor(
            "run-one",
            "snapshot-pages",
            anchor.identity().clone(),
            &recovery,
            None,
            source,
            EvidenceValue::Included(false),
            None,
        )
        .unwrap();
        assert_eq!(descriptor.pages.len(), 2);
        let file = anchor
            .create_recovery("EVID1001.JCR", &descriptor.directory_identity)
            .unwrap();
        let mut receipt = persist_jcev_from_source(file, descriptor, |_, range, output| {
            ring.copy_recovery_range(&snapshot, range, output)
                .map_err(|error| io::Error::other(format!("{error:?}")))?;
            Ok(output.len())
        })
        .unwrap();
        let mut seen = 0_usize;
        let verified = receipt
            .visit_pages(|_, _, bytes| {
                for word in bytes.chunks_exact(4) {
                    assert_eq!(
                        u32::from_le_bytes(word.try_into().unwrap()),
                        samples[seen].to_bits()
                    );
                    seen += 1;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, samples.len());
        assert_eq!(verified.page_count(), 2);
        assert_eq!(ring.recovery_snapshot(), snapshot);
    }

    #[test]
    fn mismatched_destination_or_source_failure_keeps_file_and_ring() {
        let (_temp, directory, mut ring, request, source) = fixture(2, 8);
        ring.push(7, 0, &[0.0; 16], None).unwrap();
        let snapshot = ring.recovery_snapshot();
        let recovery = recovery(&request, &ring, None, PreparedEnvelopeStatus::Bound);
        let original_anchor = AnchoredDirectory::open(&directory).unwrap();
        let descriptor = make_descriptor(
            "run-one",
            "snapshot-error",
            original_anchor.identity().clone(),
            &recovery,
            None,
            source,
            EvidenceValue::Included(false),
            None,
        )
        .unwrap();
        let other = tempfile::tempdir().unwrap();
        let other_dir = std::fs::canonicalize(other.path()).unwrap();
        let other_anchor = AnchoredDirectory::open(&other_dir).unwrap();
        let other_identity = other_anchor.identity().clone();
        let file = other_anchor
            .create_recovery("EVID1002.JCR", &other_identity)
            .unwrap();
        let failure =
            match persist_jcev_from_source(
                file,
                descriptor.clone(),
                |_, _, output| Ok(output.len()),
            ) {
                Ok(_) => panic!("directory mismatch must fail"),
                Err(error) => error,
            };
        assert!(failure.possible_file.exists());
        assert_eq!(ring.recovery_snapshot(), snapshot);
        let file = original_anchor
            .create_recovery("EVID1003.JCR", &descriptor.directory_identity)
            .unwrap();
        let failure = match persist_jcev_from_source(file, descriptor, |_, _, _| {
            Err(io::Error::other("injected source failure"))
        }) {
            Ok(_) => panic!("source failure must not produce receipt"),
            Err(error) => error,
        };
        assert!(failure.possible_file.exists());
        assert_eq!(ring.recovery_snapshot(), snapshot);
        let retry_anchor = AnchoredDirectory::open(&directory).unwrap();
        let retry_identity = retry_anchor.identity().clone();
        assert!(retry_anchor
            .create_recovery("EVID1003.JCR", &retry_identity)
            .is_err());
        assert_eq!(ring.recovery_snapshot(), snapshot);
    }
}
