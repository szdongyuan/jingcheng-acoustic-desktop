//! Experimental, self-checking candidate evidence container.
//!
//! JCEV is distinct from JCRAW001/002 and from the v2 WAV manifest. A valid
//! file establishes only that its own declared bytes are intact: it does not
//! verify an input device, a worker snapshot, physical timing, or a recording.
//! No reader or receipt in this module authorizes replay, acknowledgement, or
//! release of worker-owned audio. Production capture and the actor do not use
//! this module.

#![cfg(windows)]

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::anchored_wav::{AnchoredRecovery, DirectoryIdentity};

const MAGIC: &[u8; 8] = b"JCEV0001";
const PAGE_MAGIC: &[u8; 4] = b"JCP1";
const END_MAGIC: &[u8; 8] = b"JCEEND01";
const HEADER_LEN: u64 = 24;
const PAGE_OVERHEAD: u64 = 48;
const FOOTER_LEN: u64 = 40;
const PREFERRED_SOURCE_SCRATCH_SAMPLES: usize = 4096;
pub const MAX_JCEV_SOURCE_SCRATCH_SAMPLES: usize = u16::MAX as usize;
pub const MAX_JCEV_METADATA_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_JCEV_EVENTS: usize = 16;
pub const MAX_JCEV_PACKETS_PER_EVENT: usize = 4096;
pub const MAX_JCEV_PAGES: usize = 8192;
pub const MAX_JCEV_OWNERS: usize = 128;
pub const MAX_JCEV_PAGE_SAMPLES: u64 = 1024 * 1024;
pub const MAX_JCEV_TOTAL_SAMPLES: u64 = 128 * 1024 * 1024;

fn canonical_decimal(text: &str, max_len: usize) -> bool {
    !text.is_empty()
        && text.len() <= max_len
        && !(text.len() > 1 && text.starts_with('0'))
        && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Exact integer stored as a canonical decimal JSON string, including when it
/// represents an f64 bit pattern. It is never converted through a JSON float.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExactU64(pub u64);
impl Serialize for ExactU64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}
impl<'de> Deserialize<'de> for ExactU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if !canonical_decimal(&text, 20) {
            return Err(serde::de::Error::custom("invalid exact u64"));
        }
        text.parse().map(Self).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExactU128(pub u128);
impl Serialize for ExactU128 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}
impl<'de> Deserialize<'de> for ExactU128 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if !canonical_decimal(&text, 39) {
            return Err(serde::de::Error::custom("invalid exact u128"));
        }
        text.parse().map(Self).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidencePresence {
    Included,
    Absent,
    Unknown,
    NotCaptured,
}

/// Each source fact has an independent state. In particular Absent and
/// NotCaptured must not be interpreted as a zero fault mask or a clean stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum EvidenceValue<T> {
    Included(T),
    Absent,
    Unknown,
    NotCaptured,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceInputFault {
    Xrun,
    DeviceError,
    QueueFull,
    InvalidCallback,
    CallbackTooLarge,
    SampleIndexOverflow,
    InputTimeout,
    ConcurrentCallback,
    Other { code: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEvidence {
    pub source_stopped: EvidenceValue<bool>,
    pub callbacks_quiescent: EvidenceValue<bool>,
    /// Whether an input block is held with an unknown dispatch outcome.
    /// Unknown/NotCaptured is distinct from an observed false value; neither
    /// a cursor nor an empty queue proves that no in-flight block exists.
    pub inflight_unknown: EvidenceValue<bool>,
    pub accepted_through: EvidenceValue<ExactU64>,
    pub coordinator_cursor: EvidenceValue<ExactU64>,
    pub queued_block_count: EvidenceValue<ExactU64>,
    pub first_unprojected_sample: EvidenceValue<ExactU64>,
    pub first_software_rejected_sample: EvidenceValue<ExactU64>,
    pub backend_faults: EvidenceValue<u32>,
    pub input_fault: EvidenceValue<SourceInputFault>,
}

/// A declaration, not proof that a producer observed the entire source.
/// All three fields are required; omitted queue/owner data cannot silently
/// default to Absent or Included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidencePresenceMap {
    pub ring: EvidencePresence,
    pub events: EvidencePresence,
    pub queued_input: EvidencePresence,
    /// Producer-declared inventory only; each listed owner's details have a
    /// separate status and the codec cannot prove the inventory is complete.
    pub owners: EvidencePresence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameRange {
    pub start: ExactU64,
    pub end: ExactU64,
}
impl FrameRange {
    fn valid(self) -> bool {
        self.start.0 <= self.end.0
    }
    fn nonempty(self) -> bool {
        self.start.0 < self.end.0
    }
    fn contains(self, other: Self) -> bool {
        self.valid() && other.valid() && self.start.0 <= other.start.0 && other.end.0 <= self.end.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QpcValidity {
    Valid,
    CaptureZero,
    CaptureAfterCallback,
    CaptureNotOn100nsGrid,
    CaptureOutOfRange,
    CallbackNotOn100nsGrid,
    CallbackOutOfRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QpcValues {
    pub capture_nanos: ExactU128,
    pub callback_nanos: ExactU128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QpcDiagnostic {
    pub values: QpcValues,
    pub validity: QpcValidity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PacketClock {
    pub callback_seconds_bits: ExactU64,
    pub capture_delay_seconds_bits: Option<ExactU64>,
    pub capture_start_seconds_bits: Option<ExactU64>,
    pub capture_clock_verified: bool,
    pub raw_qpc: Option<QpcDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidatePacket {
    pub original: FrameRange,
    pub available: FrameRange,
    /// The exact optional QPC pair used by the model, separately from the raw
    /// source diagnostic. Missing/invalid observations are not filled in.
    pub model_qpc: Option<QpcValues>,
    pub original_clock: Option<PacketClock>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimingAssumptions {
    pub trigger_ns: ExactU64,
    pub capture_ns: ExactU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateScanState {
    Scanning,
    NeedMoreAudio,
    HistoryUnavailable,
    UnusableTimestamp,
    Rejected,
    Resolved,
    Panicked,
}

/// The source-side model error, if available. None remains missing and is not
/// inferred from the separate scan state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CandidateScanError {
    GenerationMismatch,
    RingFault { fault: ScanRingFault },
    MissingTimestamp { packet_start: ExactU64 },
    InvalidTimestamp { packet_start: ExactU64 },
    CallbackBeforeLastFrame { packet_start: ExactU64 },
    NonMonotonicTimestamp { packet_start: ExactU64 },
    DiscontinuousTimestamps { packet_start: ExactU64 },
    UncoveredClockGap,
    HistoryUnavailable,
    NeedMoreAudio,
    ArithmeticOverflow,
    InvalidRetainedPackets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanRingFault {
    InvalidBlock,
    FrameOverflow,
    BlockTooLarge,
    NonContiguous,
    ProtectedHistory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionState {
    Ready,
    Bound,
    Accepted,
    Unknown,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidatePlan {
    pub earliest: ExactU64,
    pub latest: ExactU64,
    pub saved: FrameRange,
    pub saved_frames: ExactU64,
}

/// An event is caller-supplied evidence. `observed_elapsed_ns` may be None:
/// the original process-local Instant cannot be reconstructed from a float.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateEvent {
    pub event_id: String,
    pub run_id: String,
    pub audio_data_id: String,
    /// Original selected source channel order when it was captured.
    pub source_channels: EvidenceValue<Vec<u16>>,
    pub stream_generation: ExactU64,
    pub model_version: u32,
    pub trigger_qpc_ticks: ExactU64,
    pub trigger_qpc_frequency_hz: ExactU64,
    pub observed_elapsed_ns: Option<ExactU128>,
    pub monotonic_origin_id: Option<String>,
    pub requested_monotonic_seconds_bits: Option<ExactU64>,
    /// Actual attach mapping when it was available, never a reconstructed Instant.
    pub attach_monotonic_seconds_bits: Option<ExactU64>,
    pub assumed_errors: Option<TimingAssumptions>,
    pub max_adjacent_error_ns: ExactU64,
    pub target_frames: ExactU64,
    pub warmup_frames: ExactU64,
    pub scan_state: CandidateScanState,
    pub scan_error: Option<CandidateScanError>,
    pub admission_state: AdmissionState,
    pub capture_id: Option<ExactU64>,
    /// Absolute next source frame at this scan, independently captured even
    /// when no ring samples were available. Missing is never inferred.
    pub scan_cursor: EvidenceValue<ExactU64>,
    pub retained: Option<FrameRange>,
    pub packets_presence: EvidencePresence,
    pub ring_fault: EvidenceValue<ScanRingFault>,
    pub plan: Option<CandidatePlan>,
    /// Internal worker-template serialization if available, not the original
    /// external JSON text. None is not an empty manifest.
    pub static_manifest_json: Option<String>,
    pub static_manifest_sha256: Option<[u8; 32]>,
    pub packets: Vec<CandidatePacket>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageKind {
    Ring,
    CommittedInput,
    PendingInput,
    UnknownInput,
    QueuedInput,
    OwnerHistory,
    OwnerLive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitState {
    NotApplicable,
    Committed,
    NotCommitted,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerState {
    Active,
    Complete,
    Partial,
    Failed,
    Unknown,
}

/// Owner observations remain declarations. In particular Unknown does not
/// establish whether a block was delivered or a writer accepted its seed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerEvidence {
    pub capture_id: ExactU64,
    pub run_id: Option<String>,
    pub audio_data_id: Option<String>,
    pub state: OwnerState,
    /// This version does not encode complete paths, bounds and manifest;
    /// only Unknown or NotCaptured is accepted.
    pub details: EvidencePresence,
    pub expected_frames: Option<ExactU64>,
    pub received_frames: Option<ExactU64>,
    pub durable_frames: Option<ExactU64>,
}

/// Pages belonging to one object are consecutive and cover `whole` exactly.
/// Ring and input ranges are absolute source frames; owner ranges are relative
/// to their session. Different objects may overlap; this does not establish
/// whether either was committed to an owner. Input pages retain every channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageDescriptor {
    pub ordinal: u32,
    pub object_id: u32,
    pub part_index: u32,
    pub part_count: u32,
    pub kind: PageKind,
    pub owner_capture_id: Option<ExactU64>,
    pub commit_state: CommitState,
    /// Whole source callback block when known. `whole` may be a captured
    /// subrange only when the enclosing scope is explicitly Unknown.
    pub original_block: Option<FrameRange>,
    pub whole: FrameRange,
    pub range: FrameRange,
    pub channels: Vec<u16>,
    pub original_qpc: Option<QpcDiagnostic>,
    pub callback_seconds_bits: Option<ExactU64>,
    pub capture_delay_seconds_bits: Option<ExactU64>,
    pub capture_clock_verified: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JcevDescriptor {
    pub version: u32,
    pub snapshot_id: String,
    /// Caller-selected diagnostic label only; it does not prove that an event
    /// was captured or that the event inventory is complete.
    pub selected_run_id: EvidenceValue<String>,
    /// Independently observed selected-run state; it does not imply an event
    /// scan, owner admission, or completion unless separately evidenced.
    pub selected_run_admission: EvidenceValue<AdmissionState>,
    /// Identity of the directory containing this JCEV recovery file, not the
    /// original recording directory. Original WAV/manifest identity is not
    /// encoded or verified by this field.
    pub directory_identity: DirectoryIdentity,
    pub stream_generation: ExactU64,
    pub sample_rate: u32,
    pub input_channels: u16,
    pub source: SourceEvidence,
    pub presence: EvidencePresenceMap,
    /// Current ring fault when this recovery snapshot was observed. Historical
    /// scans have their own independently recorded event-level ring fault.
    pub ring_fault: EvidenceValue<ScanRingFault>,
    /// Some(start..start) is an explicitly observed empty ring; None means no
    /// ring extent was captured. This remains a producer declaration.
    pub ring_range: Option<FrameRange>,
    /// Packet observations for the current stopped ring, distinct from every
    /// event's earlier frozen scan. Unknown preserves any available subset.
    pub ring_packets_presence: EvidencePresence,
    pub ring_packets: Vec<CandidatePacket>,
    pub events: Vec<CandidateEvent>,
    pub owners: Vec<OwnerEvidence>,
    pub pages: Vec<PageDescriptor>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn safe_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn validate_packet_sequence(
    retained: Option<FrameRange>,
    presence: EvidencePresence,
    packets: &[CandidatePacket],
) -> io::Result<()> {
    if packets.len() > MAX_JCEV_PACKETS_PER_EVENT || retained.is_some_and(|range| !range.valid()) {
        return Err(invalid("invalid packet range or count"));
    }
    if matches!(
        presence,
        EvidencePresence::Absent | EvidencePresence::NotCaptured
    ) && !packets.is_empty()
    {
        return Err(invalid(
            "packet data contradicts uncaptured or absent state",
        ));
    }
    let mut next = if presence == EvidencePresence::Included {
        retained.map(|range| range.start.0)
    } else {
        None
    };
    for packet in packets {
        if !packet.original.nonempty()
            || !packet.available.nonempty()
            || !packet.original.contains(packet.available)
            || retained.is_some_and(|range| {
                packet.available.start.0 != packet.original.start.0.max(range.start.0)
                    || packet.available.end.0 != packet.original.end.0.min(range.end.0)
            })
            || (presence == EvidencePresence::Included && next != Some(packet.available.start.0))
            || (presence != EvidencePresence::Included
                && next.is_some_and(|end| packet.available.start.0 < end))
        {
            return Err(invalid("packet coverage is incomplete or unordered"));
        }
        next = Some(packet.available.end.0);
    }
    if presence == EvidencePresence::Included && next != retained.map(|range| range.end.0) {
        return Err(invalid("packet coverage does not reach retained end"));
    }
    Ok(())
}

impl JcevDescriptor {
    /// Validate lengths, ordering and arithmetic, not physical truth or source
    /// ownership. Exact page coverage is required for every declared object.
    pub fn validate(&self) -> io::Result<u64> {
        if self.version != 1
            || !safe_id(&self.snapshot_id)
            || self.stream_generation.0 == 0
            || self.sample_rate == 0
            || self.input_channels == 0
            || self.events.len() > MAX_JCEV_EVENTS
            || self.pages.len() > MAX_JCEV_PAGES
            || self.owners.len() > MAX_JCEV_OWNERS
        {
            return Err(invalid("invalid JCEV header or limits"));
        }
        if let EvidenceValue::Included(run_id) = &self.selected_run_id {
            if !safe_id(run_id) {
                return Err(invalid("invalid selected run label"));
            }
        }
        match (self.presence.ring, self.ring_range) {
            (EvidencePresence::Included, Some(range)) if range.valid() => {}
            (EvidencePresence::Unknown, Some(range)) if range.valid() => {}
            (
                EvidencePresence::Unknown
                | EvidencePresence::Absent
                | EvidencePresence::NotCaptured,
                None,
            ) => {}
            _ => return Err(invalid("ring extent and presence differ")),
        }
        if (self.presence.ring == EvidencePresence::Included
            || self.ring_packets_presence == EvidencePresence::Included)
            && self.source.inflight_unknown != EvidenceValue::Included(false)
        {
            return Err(invalid("included ring requires no unknown in-flight input"));
        }
        if self.ring_packets_presence == EvidencePresence::Included && self.ring_range.is_none() {
            return Err(invalid(
                "included ring packets require a captured ring extent",
            ));
        }
        validate_packet_sequence(
            self.ring_range,
            self.ring_packets_presence,
            &self.ring_packets,
        )?;
        if matches!(
            self.presence.events,
            EvidencePresence::Absent | EvidencePresence::NotCaptured
        ) && !self.events.is_empty()
        {
            return Err(invalid("events contradict uncaptured or absent scope"));
        }
        for (index, event) in self.events.iter().enumerate() {
            if !safe_id(&event.event_id)
                || !safe_id(&event.run_id)
                || !safe_id(&event.audio_data_id)
                || event.run_id.eq_ignore_ascii_case(&event.audio_data_id)
                || self.events[..index].iter().any(|old| {
                    old.event_id.eq_ignore_ascii_case(&event.event_id)
                        || old.run_id.eq_ignore_ascii_case(&event.run_id)
                        || old.run_id.eq_ignore_ascii_case(&event.audio_data_id)
                        || old.audio_data_id.eq_ignore_ascii_case(&event.run_id)
                        || old.audio_data_id.eq_ignore_ascii_case(&event.audio_data_id)
                })
                || event.stream_generation != self.stream_generation
                || event.model_version == 0
                || event.trigger_qpc_ticks.0 > i64::MAX as u64
                || event.trigger_qpc_frequency_hz.0 == 0
                || event.trigger_qpc_frequency_hz.0 > i64::MAX as u64
                || event.target_frames.0 == 0
                || event.warmup_frames.0 == 0
                || event.packets.len() > MAX_JCEV_PACKETS_PER_EVENT
                || event.capture_id.is_some_and(|id| id.0 == 0)
                || (event.admission_state == AdmissionState::Accepted && event.capture_id.is_none())
                || (matches!(
                    event.admission_state,
                    AdmissionState::Ready | AdmissionState::Bound | AdmissionState::Cancelled
                ) && event.capture_id.is_some())
                || event
                    .monotonic_origin_id
                    .as_ref()
                    .is_some_and(|id| !safe_id(id))
            {
                return Err(invalid("invalid JCEV event"));
            }
            if let EvidenceValue::Included(channels) = &event.source_channels {
                if channels.is_empty() || channels.len() > usize::from(self.input_channels) {
                    return Err(invalid("invalid event channel selection"));
                }
                let mut marks = [0_u8; 8192];
                for &channel in channels {
                    if channel >= self.input_channels {
                        return Err(invalid("event channel is outside input"));
                    }
                    let index = usize::from(channel);
                    let mask = 1_u8 << (index % 8);
                    if marks[index / 8] & mask != 0 {
                        return Err(invalid("duplicate event channel"));
                    }
                    marks[index / 8] |= mask;
                }
            }
            match (&event.static_manifest_json, &event.static_manifest_sha256) {
                (None, None) => {}
                (None, Some(_)) => {}
                (Some(json), None) if json.len() <= 128 * 1024 => {}
                (Some(json), Some(expected))
                    if json.len() <= 128 * 1024
                        && <[u8; 32]>::from(Sha256::digest(json.as_bytes())) == *expected => {}
                _ => return Err(invalid("manifest bytes and digest differ")),
            }
            match (event.scan_state, event.plan) {
                (CandidateScanState::Resolved, Some(plan)) => {
                    if event.model_version != 1 {
                        return Err(invalid("unsupported resolved candidate model"));
                    }
                    let start = plan.earliest.0.checked_add(event.warmup_frames.0);
                    let end = plan
                        .latest
                        .0
                        .checked_add(event.warmup_frames.0)
                        .and_then(|value| value.checked_add(event.target_frames.0));
                    if plan.earliest.0 > plan.latest.0
                        || start != Some(plan.saved.start.0)
                        || end != Some(plan.saved.end.0)
                        || plan.saved.end.0.checked_sub(plan.saved.start.0)
                            != Some(plan.saved_frames.0)
                        || event.retained.is_some_and(|range| {
                            plan.earliest.0 < range.start.0 || plan.latest.0 >= range.end.0
                        })
                        || (event.retained.is_none()
                            && event.packets_presence == EvidencePresence::Included)
                    {
                        return Err(invalid("invalid candidate envelope arithmetic"));
                    }
                }
                (CandidateScanState::Resolved, None) | (_, Some(_)) => {
                    return Err(invalid("candidate plan and state differ"))
                }
                _ => {}
            }
            if let (Some(retained), EvidenceValue::Included(cursor)) =
                (event.retained, &event.scan_cursor)
            {
                if retained.end != *cursor {
                    return Err(invalid("scan cursor and retained end differ"));
                }
            }
            if event.retained.is_some_and(|range| !range.nonempty()) {
                return Err(invalid("invalid scanned range"));
            }
            validate_packet_sequence(event.retained, event.packets_presence, &event.packets)?;
        }
        if matches!(
            self.presence.owners,
            EvidencePresence::Absent | EvidencePresence::NotCaptured
        ) && !self.owners.is_empty()
        {
            return Err(invalid(
                "owner records contradict uncaptured or absent scope",
            ));
        }
        for (index, owner) in self.owners.iter().enumerate() {
            if !matches!(
                owner.details,
                EvidencePresence::Unknown | EvidencePresence::NotCaptured
            ) {
                return Err(invalid(
                    "owner details must be unknown or not captured in JCEV v1",
                ));
            }
            if owner.capture_id.0 == 0
                || self.owners[..index]
                    .iter()
                    .any(|other| other.capture_id == owner.capture_id)
                || owner.run_id.as_ref().is_some_and(|id| !safe_id(id))
                || owner.audio_data_id.as_ref().is_some_and(|id| !safe_id(id))
            {
                return Err(invalid("invalid owner identity"));
            }
        }
        let mut total = 0_u64;
        let mut group: Option<&PageDescriptor> = None;
        let mut next_frame = 0_u64;
        let mut next_part = 0_u32;
        for (index, page) in self.pages.iter().enumerate() {
            if page.ordinal as usize != index
                || page.part_count == 0
                || page.part_index >= page.part_count
                || !page.whole.nonempty()
                || !page.range.nonempty()
                || !page.whole.contains(page.range)
                || page.channels.is_empty()
                || page.channels.len() > usize::from(self.input_channels)
            {
                return Err(invalid("invalid JCEV page"));
            }
            let scope = match page.kind {
                PageKind::Ring => self.presence.ring,
                PageKind::CommittedInput
                | PageKind::PendingInput
                | PageKind::UnknownInput
                | PageKind::QueuedInput => self.presence.queued_input,
                PageKind::OwnerHistory | PageKind::OwnerLive => self.presence.owners,
            };
            if matches!(
                scope,
                EvidencePresence::Absent | EvidencePresence::NotCaptured
            ) {
                return Err(invalid("page contradicts uncaptured or absent scope"));
            }
            if scope == EvidencePresence::Included
                && matches!(
                    page.kind,
                    PageKind::CommittedInput
                        | PageKind::PendingInput
                        | PageKind::UnknownInput
                        | PageKind::QueuedInput
                )
                && page.original_block.is_none()
            {
                return Err(invalid("included input page lacks original block bounds"));
            }
            if let Some(original) = page.original_block {
                if !original.nonempty()
                    || !original.contains(page.whole)
                    || (scope == EvidencePresence::Included && original != page.whole)
                {
                    return Err(invalid("captured page differs from declared source block"));
                }
            }
            if matches!(page.kind, PageKind::OwnerHistory | PageKind::OwnerLive) {
                if page
                    .owner_capture_id
                    .is_none_or(|id| !self.owners.iter().any(|owner| owner.capture_id == id))
                {
                    return Err(invalid("owner page has no matching owner"));
                }
            } else if page.owner_capture_id.is_some() {
                return Err(invalid("raw page cannot declare an owner"));
            }
            let state_valid = matches!(
                (page.kind, page.commit_state),
                (
                    PageKind::Ring | PageKind::OwnerHistory | PageKind::OwnerLive,
                    CommitState::NotApplicable
                ) | (PageKind::CommittedInput, CommitState::Committed)
                    | (
                        PageKind::PendingInput | PageKind::QueuedInput,
                        CommitState::NotCommitted
                    )
                    | (PageKind::UnknownInput, CommitState::Unknown)
            );
            if !state_valid {
                return Err(invalid("page commitment state differs"));
            }
            if !matches!(page.kind, PageKind::OwnerHistory | PageKind::OwnerLive)
                && page.channels.iter().copied().ne(0..self.input_channels)
            {
                return Err(invalid("raw page must preserve every input channel"));
            }
            let mut marks = [0_u8; 8192];
            for &channel in &page.channels {
                if channel >= self.input_channels {
                    return Err(invalid("page channel is outside input"));
                }
                let index = usize::from(channel);
                let mask = 1_u8 << (index % 8);
                if marks[index / 8] & mask != 0 {
                    return Err(invalid("duplicate page channel"));
                }
                marks[index / 8] |= mask;
            }
            if group.is_none_or(|previous| previous.object_id != page.object_id) {
                if let Some(previous) = group {
                    if next_part != previous.part_count
                        || next_frame != previous.whole.end.0
                        || page.object_id <= previous.object_id
                    {
                        return Err(invalid("object pages are incomplete or unordered"));
                    }
                }
                if page.part_index != 0 || page.range.start != page.whole.start {
                    return Err(invalid("object pages do not begin at the original start"));
                }
                next_frame = page.whole.start.0;
                next_part = 0;
                group = Some(page);
            }
            let first = group.expect("page group was installed");
            if page.object_id != first.object_id
                || page.kind != first.kind
                || page.owner_capture_id != first.owner_capture_id
                || page.commit_state != first.commit_state
                || page.whole != first.whole
                || page.part_count != first.part_count
                || page.channels != first.channels
                || page.original_block != first.original_block
                || page.original_qpc != first.original_qpc
                || page.callback_seconds_bits != first.callback_seconds_bits
                || page.capture_delay_seconds_bits != first.capture_delay_seconds_bits
                || page.capture_clock_verified != first.capture_clock_verified
                || page.part_index != next_part
                || page.range.start.0 != next_frame
            {
                return Err(invalid("object pages disagree or have a gap"));
            }
            let samples = (page.range.end.0 - page.range.start.0)
                .checked_mul(page.channels.len() as u64)
                .filter(|value| *value <= MAX_JCEV_PAGE_SAMPLES)
                .ok_or_else(|| invalid("page sample count exceeds limit"))?;
            total = total
                .checked_add(samples)
                .filter(|value| *value <= MAX_JCEV_TOTAL_SAMPLES)
                .ok_or_else(|| invalid("JCEV total sample count exceeds limit"))?;
            next_frame = page.range.end.0;
            next_part = next_part
                .checked_add(1)
                .ok_or_else(|| invalid("page count overflow"))?;
        }
        if let Some(last) = group {
            if next_part != last.part_count || next_frame != last.whole.end.0 {
                return Err(invalid("last object is incomplete"));
            }
        }
        if self.presence.ring == EvidencePresence::Included {
            let ring = self.ring_range.expect("validated included range");
            let mut ring_pages = self.pages.iter().filter(|page| page.kind == PageKind::Ring);
            match (ring.nonempty(), ring_pages.next()) {
                (false, None) => {}
                (true, Some(first))
                    if first.whole == ring
                        && ring_pages.all(|page| page.object_id == first.object_id) => {}
                _ => return Err(invalid("included ring pages differ from ring range")),
            }
        }
        Ok(total)
    }
}

/// Unforgeable in-process receipt: it retains the same anchored file handle.
/// It cannot be converted into a JCR raw receipt and has no acknowledgement.
pub struct PersistedJcev {
    file: AnchoredRecovery,
    inspection: JcevInspection,
}
impl PersistedJcev {
    pub fn inspection(&self) -> &JcevInspection {
        &self.inspection
    }
    pub fn resolved_guid_path(&self) -> &Path {
        self.file.resolved_guid_path()
    }
    pub fn directory_identity(&self) -> &DirectoryIdentity {
        self.file.directory_identity()
    }

    /// Stream page payloads from this same held file. The callback receives
    /// original little-endian f32 bytes and a sample offset within the page;
    /// a chunk need not contain whole interleaved frames. Callback output is
    /// uncommitted staging until this method returns Ok after checking every
    /// page digest, the complete file digest, length, metadata and footer.
    ///
    /// On I/O error, cancellation or callback panic the receipt remains held.
    /// No returned value authorizes an audio acknowledgement, file overwrite,
    /// replay, physical-timing assertion or business completion.
    pub fn visit_pages<F>(&mut self, mut visitor: F) -> io::Result<JcevReadVerified>
    where
        F: FnMut(&PageDescriptor, u64, &[u8]) -> io::Result<()>,
    {
        if self.file.directory_identity() != &self.inspection.descriptor.directory_identity {
            return Err(invalid("JCEV held directory identity differs"));
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            inspect_jcev_with(&mut self.file, Some(&self.inspection), &mut visitor)
        }));
        let inspection = match result {
            Ok(result) => result?,
            Err(_) => {
                return Err(io::Error::other(
                    "JCEV visitor panicked; staged output is uncommitted",
                ))
            }
        };
        Ok(JcevReadVerified {
            digest: inspection.digest,
            sample_count: inspection.sample_count,
            page_count: inspection.descriptor.pages.len(),
        })
    }
}

/// Evidence that one held-handle read matched the original JCEV receipt. This
/// is not a source-worker verification or a transferable release authority.
#[must_use = "a completed read does not authorize release of source audio"]
#[derive(Debug, PartialEq, Eq)]
pub struct JcevReadVerified {
    digest: [u8; 32],
    sample_count: u64,
    page_count: usize,
}
impl JcevReadVerified {
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
    pub fn sample_count(&self) -> u64 {
        self.sample_count
    }
    pub fn page_count(&self) -> usize {
        self.page_count
    }
}

#[derive(Debug)]
pub struct JcevWriteFailure {
    pub possible_file: PathBuf,
    pub message: String,
}
impl std::fmt::Display for JcevWriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "candidate evidence file {}: {}",
            self.possible_file.display(),
            self.message
        )
    }
}
impl std::error::Error for JcevWriteFailure {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JcevInspection {
    pub descriptor: JcevDescriptor,
    pub sample_count: u64,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JcevPreflight {
    pub metadata_bytes: usize,
    pub sample_count: u64,
    pub page_count: usize,
}

struct CountingWriter {
    used: usize,
}
impl Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.used = self
            .used
            .checked_add(bytes.len())
            .filter(|used| *used <= MAX_JCEV_METADATA_BYTES)
            .ok_or_else(|| invalid("JCEV metadata exceeds limit"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Validate the complete descriptor and encoded metadata bound before a
/// caller exclusively creates any recovery file. No audio or I/O is touched.
pub fn preflight_jcev(descriptor: &JcevDescriptor) -> io::Result<JcevPreflight> {
    let sample_count = descriptor.validate()?;
    let mut counter = CountingWriter { used: 0 };
    serde_json::to_writer(&mut counter, descriptor)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(JcevPreflight {
        metadata_bytes: counter.used,
        sample_count,
        page_count: descriptor.pages.len(),
    })
}

struct LimitedBuffer(Vec<u8>);
impl Write for LimitedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_JCEV_METADATA_BYTES.saturating_sub(self.0.len()) {
            return Err(invalid("JCEV metadata exceeds limit"));
        }
        self.0
            .try_reserve_exact(bytes.len())
            .map_err(|_| io::Error::other("cannot allocate JCEV metadata"))?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

trait DurableJcevFile: Read + Write + Seek {
    fn sync_jcev(&mut self) -> io::Result<()>;
}
impl DurableJcevFile for AnchoredRecovery {
    fn sync_jcev(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

fn write_hashed(file: &mut impl Write, total: &mut Sha256, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    total.update(bytes);
    Ok(())
}

fn write_verified(
    file: &mut impl DurableJcevFile,
    descriptor: &JcevDescriptor,
    pages: &[&[f32]],
) -> io::Result<JcevInspection> {
    let samples = descriptor.validate()?;
    if pages.len() != descriptor.pages.len() {
        return Err(invalid("page count differs"));
    }
    for (page, data) in descriptor.pages.iter().zip(pages) {
        let count = (page.range.end.0 - page.range.start.0)
            .checked_mul(page.channels.len() as u64)
            .ok_or_else(|| invalid("page size overflow"))?;
        if u64::try_from(data.len()).ok() != Some(count) {
            return Err(invalid("page payload size differs"));
        }
    }
    let mut source = |page: &PageDescriptor,
                      range: std::ops::Range<u64>,
                      output: &mut [f32]|
     -> io::Result<usize> {
        let data = pages
            .get(page.ordinal as usize)
            .ok_or_else(|| invalid("missing source page"))?;
        let frame_offset = range
            .start
            .checked_sub(page.range.start.0)
            .ok_or_else(|| invalid("source offset underflow"))?;
        let offset = usize::try_from(frame_offset)
            .ok()
            .and_then(|value| value.checked_mul(page.channels.len()))
            .ok_or_else(|| invalid("source offset overflow"))?;
        let end = offset
            .checked_add(output.len())
            .ok_or_else(|| invalid("source length overflow"))?;
        let slice = data
            .get(offset..end)
            .ok_or_else(|| invalid("source page is too short"))?;
        output.copy_from_slice(slice);
        Ok(output.len())
    };
    write_verified_from_validated_source(file, descriptor, samples, &mut source)
}

fn write_verified_from_source<F>(
    file: &mut impl DurableJcevFile,
    descriptor: &JcevDescriptor,
    source: &mut F,
) -> io::Result<JcevInspection>
where
    F: FnMut(&PageDescriptor, std::ops::Range<u64>, &mut [f32]) -> io::Result<usize>,
{
    let samples = descriptor.validate()?;
    write_verified_from_validated_source(file, descriptor, samples, source)
}

fn write_verified_from_validated_source<F>(
    file: &mut impl DurableJcevFile,
    descriptor: &JcevDescriptor,
    samples: u64,
    source: &mut F,
) -> io::Result<JcevInspection>
where
    F: FnMut(&PageDescriptor, std::ops::Range<u64>, &mut [f32]) -> io::Result<usize>,
{
    let mut metadata = LimitedBuffer(Vec::new());
    serde_json::to_writer(&mut metadata, descriptor)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let metadata_len =
        u32::try_from(metadata.0.len()).map_err(|_| invalid("metadata length overflow"))?;
    // One frame must fit even when it is wider than the preferred chunk.
    // Allocation is bounded and performed before the first file byte is written.
    let scratch_samples = descriptor
        .pages
        .iter()
        .map(|page| page.channels.len())
        .max()
        .map_or(0, |channels| channels.max(PREFERRED_SOURCE_SCRATCH_SAMPLES));
    if scratch_samples > MAX_JCEV_SOURCE_SCRATCH_SAMPLES {
        return Err(invalid("source frame exceeds scratch limit"));
    }
    let mut scratch = Vec::new();
    scratch
        .try_reserve_exact(scratch_samples)
        .map_err(|_| io::Error::other("cannot allocate JCEV source scratch"))?;
    if scratch.capacity() > MAX_JCEV_SOURCE_SCRATCH_SAMPLES {
        return Err(invalid("source scratch allocation exceeds limit"));
    }
    scratch.resize(scratch_samples, 0.0_f32);
    let mut scratch = scratch.into_boxed_slice();
    if file.seek(SeekFrom::End(0))? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "JCEV handle is not empty",
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0_u8; HEADER_LEN as usize];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&metadata_len.to_le_bytes());
    header[12..16].copy_from_slice(&(descriptor.pages.len() as u32).to_le_bytes());
    header[16..24].copy_from_slice(&samples.to_le_bytes());
    let mut total = Sha256::new();
    write_hashed(file, &mut total, &header)?;
    write_hashed(file, &mut total, &metadata.0)?;
    let mut bytes = [0_u8; 16 * 1024];
    for (index, page) in descriptor.pages.iter().enumerate() {
        let channels = page.channels.len();
        let page_frames = page.range.end.0 - page.range.start.0;
        let page_samples = page_frames
            .checked_mul(channels as u64)
            .ok_or_else(|| invalid("page sample count overflow"))?;
        let mut prefix = [0_u8; 16];
        prefix[..4].copy_from_slice(PAGE_MAGIC);
        prefix[4..8].copy_from_slice(&(index as u32).to_le_bytes());
        prefix[8..16].copy_from_slice(&page_samples.to_le_bytes());
        let mut page_digest = Sha256::new();
        page_digest.update(prefix);
        write_hashed(file, &mut total, &prefix)?;
        let frames_per_chunk = scratch.len() / channels;
        if frames_per_chunk == 0 {
            return Err(invalid("source frame exceeds scratch"));
        }
        let mut cursor = page.range.start.0;
        while cursor < page.range.end.0 {
            let frames = (page.range.end.0 - cursor).min(frames_per_chunk as u64);
            let next = cursor
                .checked_add(frames)
                .ok_or_else(|| invalid("source frame range overflow"))?;
            let count = usize::try_from(frames)
                .ok()
                .and_then(|value| value.checked_mul(channels))
                .ok_or_else(|| invalid("source sample count overflow"))?;
            // A source's full-count response is a declaration, not proof that
            // it actually copied a particular worker's samples.
            scratch[..count].fill(f32::from_bits(0x7fc0_0000));
            if source(page, cursor..next, &mut scratch[..count])? != count {
                return Err(invalid("source returned a partial sample chunk"));
            }
            for chunk in scratch[..count].chunks(bytes.len() / 4) {
                for (value, target) in chunk.iter().zip(bytes.chunks_exact_mut(4)) {
                    target.copy_from_slice(&value.to_bits().to_le_bytes());
                }
                let block = &bytes[..chunk.len() * 4];
                page_digest.update(block);
                write_hashed(file, &mut total, block)?;
            }
            cursor = next;
        }
        let digest: [u8; 32] = page_digest.finalize().into();
        write_hashed(file, &mut total, &digest)?;
    }
    let digest: [u8; 32] = total.finalize().into();
    file.write_all(&digest)?;
    file.write_all(END_MAGIC)?;
    file.flush()?;
    file.sync_jcev()?;
    let inspected = inspect_jcev(file)?;
    if inspected.digest != digest
        || inspected.descriptor != *descriptor
        || inspected.sample_count != samples
    {
        return Err(invalid("JCEV readback differs from its input"));
    }
    Ok(inspected)
}

/// Persist only into a newly and exclusively created anchored handle. Failure
/// or panic leaves the possible file in place; do not overwrite or retry with
/// a different name until the original operation has been inspected.
pub fn persist_jcev(
    mut file: AnchoredRecovery,
    descriptor: JcevDescriptor,
    pages: &[&[f32]],
) -> Result<PersistedJcev, JcevWriteFailure> {
    let possible_file = file.resolved_guid_path().to_owned();
    if file.directory_identity() != &descriptor.directory_identity {
        return Err(JcevWriteFailure {
            possible_file,
            message: "directory identity differs".into(),
        });
    }
    match attempt_write(&mut file, &descriptor, pages) {
        Ok(inspection) => Ok(PersistedJcev { file, inspection }),
        Err(message) => Err(JcevWriteFailure {
            possible_file,
            message,
        }),
    }
}

/// Persist from bounded, whole-frame source chunks without requiring a copy of
/// the entire recording. `range` is absolute for ring/input pages and
/// session-relative for owner pages; `output` contains exactly the declared
/// channel order. The callback must fill the entire slice and return its exact
/// sample count. A short count, error or panic leaves a possible partial file.
///
/// The caller must keep its source frozen and alive throughout this operation.
/// Callback output is still a caller declaration: a valid JCEV receipt does not
/// verify a worker snapshot or authorize release of any original audio.
pub fn persist_jcev_from_source<F>(
    mut file: AnchoredRecovery,
    descriptor: JcevDescriptor,
    mut source: F,
) -> Result<PersistedJcev, JcevWriteFailure>
where
    F: FnMut(&PageDescriptor, std::ops::Range<u64>, &mut [f32]) -> io::Result<usize>,
{
    let possible_file = file.resolved_guid_path().to_owned();
    if file.directory_identity() != &descriptor.directory_identity {
        return Err(JcevWriteFailure {
            possible_file,
            message: "directory identity differs".into(),
        });
    }
    match attempt_write_source(&mut file, &descriptor, &mut source) {
        Ok(inspection) => Ok(PersistedJcev { file, inspection }),
        Err(message) => Err(JcevWriteFailure {
            possible_file,
            message,
        }),
    }
}

fn attempt_write(
    file: &mut impl DurableJcevFile,
    descriptor: &JcevDescriptor,
    pages: &[&[f32]],
) -> Result<JcevInspection, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        write_verified(file, descriptor, pages)
    })) {
        Ok(Ok(inspection)) => Ok(inspection),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("write outcome is unknown after panic".into()),
    }
}

fn attempt_write_source<F>(
    file: &mut impl DurableJcevFile,
    descriptor: &JcevDescriptor,
    source: &mut F,
) -> Result<JcevInspection, String>
where
    F: FnMut(&PageDescriptor, std::ops::Range<u64>, &mut [f32]) -> io::Result<usize>,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        write_verified_from_source(file, descriptor, source)
    })) {
        Ok(Ok(inspection)) => Ok(inspection),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("write outcome is unknown after panic".into()),
    }
}

/// Verify one self-contained file, without authorizing any worker operation.
/// A complete footer and exact length are required; partial files remain
/// inspectable separately but are never promoted to a valid receipt here.
pub fn inspect_jcev(file: &mut (impl Read + Seek)) -> io::Result<JcevInspection> {
    inspect_jcev_with(file, None, &mut |_, _, _| Ok(()))
}

fn inspect_jcev_with<F>(
    file: &mut (impl Read + Seek),
    expected_receipt: Option<&JcevInspection>,
    visitor: &mut F,
) -> io::Result<JcevInspection>
where
    F: FnMut(&PageDescriptor, u64, &[u8]) -> io::Result<()>,
{
    let length = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0_u8; HEADER_LEN as usize];
    file.read_exact(&mut header)?;
    if &header[..8] != MAGIC {
        return Err(invalid("unknown JCEV format"));
    }
    let metadata_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let page_count = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
    let sample_count = u64::from_le_bytes(header[16..24].try_into().unwrap());
    if metadata_len > MAX_JCEV_METADATA_BYTES
        || page_count > MAX_JCEV_PAGES
        || sample_count > MAX_JCEV_TOTAL_SAMPLES
    {
        return Err(invalid("JCEV file exceeds limits"));
    }
    let expected = HEADER_LEN
        .checked_add(metadata_len as u64)
        .and_then(|value| {
            sample_count
                .checked_mul(4)
                .and_then(|bytes| value.checked_add(bytes))
        })
        .and_then(|value| {
            (page_count as u64)
                .checked_mul(PAGE_OVERHEAD)
                .and_then(|bytes| value.checked_add(bytes))
        })
        .and_then(|value| value.checked_add(FOOTER_LEN))
        .ok_or_else(|| invalid("JCEV length overflow"))?;
    if length != expected {
        return Err(invalid("incomplete or extended JCEV file"));
    }
    let mut metadata = Vec::new();
    metadata
        .try_reserve_exact(metadata_len)
        .map_err(|_| io::Error::other("cannot allocate JCEV metadata"))?;
    metadata.resize(metadata_len, 0);
    file.read_exact(&mut metadata)?;
    let descriptor: JcevDescriptor = serde_json::from_slice(&metadata)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if descriptor.pages.len() != page_count || descriptor.validate()? != sample_count {
        return Err(invalid("JCEV descriptor and header differ"));
    }
    if expected_receipt.is_some_and(|expected| {
        expected.descriptor != descriptor || expected.sample_count != sample_count
    }) {
        return Err(invalid("JCEV descriptor differs from held receipt"));
    }
    let mut total = Sha256::new();
    total.update(header);
    total.update(&metadata);
    let mut bytes = [0_u8; 16 * 1024];
    for (index, page) in descriptor.pages.iter().enumerate() {
        let mut prefix = [0_u8; 16];
        file.read_exact(&mut prefix)?;
        let count = u64::from_le_bytes(prefix[8..16].try_into().unwrap());
        let expected_count = (page.range.end.0 - page.range.start.0)
            .checked_mul(page.channels.len() as u64)
            .ok_or_else(|| invalid("page count overflow"))?;
        if &prefix[..4] != PAGE_MAGIC
            || u32::from_le_bytes(prefix[4..8].try_into().unwrap()) as usize != index
            || count != expected_count
        {
            return Err(invalid("JCEV page header differs"));
        }
        let mut page_digest = Sha256::new();
        page_digest.update(prefix);
        total.update(prefix);
        let mut remaining = count
            .checked_mul(4)
            .ok_or_else(|| invalid("page bytes overflow"))?;
        let mut sample_offset = 0_u64;
        while remaining != 0 {
            let count = remaining.min(bytes.len() as u64) as usize;
            file.read_exact(&mut bytes[..count])?;
            page_digest.update(&bytes[..count]);
            total.update(&bytes[..count]);
            visitor(page, sample_offset, &bytes[..count])?;
            sample_offset = sample_offset
                .checked_add((count / 4) as u64)
                .ok_or_else(|| invalid("JCEV sample offset overflow"))?;
            remaining -= count as u64;
        }
        let mut saved = [0_u8; 32];
        file.read_exact(&mut saved)?;
        let expected: [u8; 32] = page_digest.finalize().into();
        if saved != expected {
            return Err(invalid("JCEV page digest differs"));
        }
        total.update(saved);
    }
    let digest: [u8; 32] = total.finalize().into();
    let mut saved = [0_u8; 32];
    let mut end = [0_u8; 8];
    file.read_exact(&mut saved)?;
    file.read_exact(&mut end)?;
    if saved != digest || &end != END_MAGIC {
        return Err(invalid("JCEV footer or digest differs"));
    }
    if expected_receipt.is_some_and(|expected| expected.digest != digest) {
        return Err(invalid("JCEV digest differs from held receipt"));
    }
    Ok(JcevInspection {
        descriptor,
        sample_count,
        digest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anchored_wav::AnchoredDirectory;
    use std::io::Cursor;

    struct FaultyFile {
        cursor: Cursor<Vec<u8>>,
        written: usize,
        fail_after: Option<usize>,
        panic_after: Option<usize>,
        fail_sync: bool,
        corrupt_on_sync: bool,
    }
    impl FaultyFile {
        fn new() -> Self {
            Self {
                cursor: Cursor::new(Vec::new()),
                written: 0,
                fail_after: None,
                panic_after: None,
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
            if self.panic_after.is_some_and(|limit| self.written >= limit) {
                panic!("injected JCEV write panic");
            }
            let count = self.fail_after.map_or(bytes.len(), |limit| {
                bytes.len().min(limit.saturating_sub(self.written))
            });
            if count == 0 {
                return Err(io::Error::other("injected JCEV short write"));
            }
            let written = self.cursor.write(&bytes[..count])?;
            self.written += written;
            Ok(written)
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
    impl DurableJcevFile for FaultyFile {
        fn sync_jcev(&mut self) -> io::Result<()> {
            if self.fail_sync {
                return Err(io::Error::other("injected JCEV sync failure"));
            }
            if self.corrupt_on_sync {
                let data = self.cursor.get_mut();
                let position = data.len() - FOOTER_LEN as usize - 1;
                data[position] ^= 1;
            }
            Ok(())
        }
    }

    fn range(start: u64, end: u64) -> FrameRange {
        FrameRange {
            start: ExactU64(start),
            end: ExactU64(end),
        }
    }
    fn diagnostic() -> QpcDiagnostic {
        QpcDiagnostic {
            values: QpcValues {
                capture_nanos: ExactU128(0),
                callback_nanos: ExactU128(u128::MAX),
            },
            validity: QpcValidity::CaptureZero,
        }
    }
    fn event(id: &str) -> CandidateEvent {
        let json = "{\"gain\":-0.0}".to_owned();
        CandidateEvent {
            event_id: format!("event-{id}"),
            run_id: format!("run-{id}"),
            audio_data_id: format!("audio-{id}"),
            source_channels: EvidenceValue::Included(vec![0, 1]),
            stream_generation: ExactU64(7),
            model_version: 1,
            trigger_qpc_ticks: ExactU64(123),
            trigger_qpc_frequency_hz: ExactU64(10_000_000),
            observed_elapsed_ns: None,
            monotonic_origin_id: None,
            requested_monotonic_seconds_bits: Some(ExactU64((-0.0_f64).to_bits())),
            attach_monotonic_seconds_bits: None,
            assumed_errors: Some(TimingAssumptions {
                trigger_ns: ExactU64(10_000_000),
                capture_ns: ExactU64(0),
            }),
            max_adjacent_error_ns: ExactU64(500_000),
            target_frames: ExactU64(4),
            warmup_frames: ExactU64(50),
            scan_state: CandidateScanState::UnusableTimestamp,
            scan_error: Some(CandidateScanError::MissingTimestamp {
                packet_start: ExactU64(98),
            }),
            admission_state: AdmissionState::Bound,
            capture_id: None,
            scan_cursor: EvidenceValue::Included(ExactU64(102)),
            retained: Some(range(100, 102)),
            packets_presence: EvidencePresence::Included,
            ring_fault: EvidenceValue::Absent,
            plan: None,
            static_manifest_sha256: Some(Sha256::digest(json.as_bytes()).into()),
            static_manifest_json: Some(json),
            packets: vec![CandidatePacket {
                original: range(98, 102),
                available: range(100, 102),
                model_qpc: None,
                original_clock: Some(PacketClock {
                    callback_seconds_bits: ExactU64(0x7ff8_0000_0000_0042),
                    capture_delay_seconds_bits: Some(ExactU64((-0.0_f64).to_bits())),
                    capture_start_seconds_bits: None,
                    capture_clock_verified: false,
                    raw_qpc: Some(diagnostic()),
                }),
            }],
        }
    }
    fn fixture() -> (tempfile::TempDir, PathBuf, JcevDescriptor) {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        drop(anchor);
        let page = PageDescriptor {
            ordinal: 0,
            object_id: 1,
            part_index: 0,
            part_count: 2,
            kind: PageKind::Ring,
            owner_capture_id: None,
            commit_state: CommitState::NotApplicable,
            original_block: None,
            whole: range(100, 102),
            range: range(100, 101),
            channels: vec![0, 1],
            original_qpc: None,
            callback_seconds_bits: None,
            capture_delay_seconds_bits: None,
            capture_clock_verified: None,
        };
        let mut second = page.clone();
        second.ordinal = 1;
        second.part_index = 1;
        second.range = range(101, 102);
        let descriptor = JcevDescriptor {
            version: 1,
            snapshot_id: "snapshot-1".into(),
            selected_run_id: EvidenceValue::NotCaptured,
            selected_run_admission: EvidenceValue::NotCaptured,
            directory_identity: identity,
            stream_generation: ExactU64(7),
            sample_rate: 1_000,
            input_channels: 2,
            source: SourceEvidence {
                source_stopped: EvidenceValue::Included(true),
                callbacks_quiescent: EvidenceValue::Included(true),
                inflight_unknown: EvidenceValue::Included(false),
                accepted_through: EvidenceValue::Included(ExactU64(102)),
                coordinator_cursor: EvidenceValue::Included(ExactU64(102)),
                queued_block_count: EvidenceValue::NotCaptured,
                first_unprojected_sample: EvidenceValue::Unknown,
                first_software_rejected_sample: EvidenceValue::NotCaptured,
                backend_faults: EvidenceValue::Included(5),
                input_fault: EvidenceValue::Included(SourceInputFault::QueueFull),
            },
            presence: EvidencePresenceMap {
                ring: EvidencePresence::Included,
                events: EvidencePresence::Included,
                queued_input: EvidencePresence::NotCaptured,
                owners: EvidencePresence::NotCaptured,
            },
            ring_fault: EvidenceValue::Absent,
            ring_range: Some(range(100, 102)),
            ring_packets_presence: EvidencePresence::NotCaptured,
            ring_packets: Vec::new(),
            events: vec![event("one"), event("two")],
            owners: vec![],
            pages: vec![page, second],
        };
        (temp, directory, descriptor)
    }

    fn samples() -> ([f32; 2], [f32; 2]) {
        (
            [f32::from_bits(0x8000_0000), f32::from_bits(0x7fc0_1234)],
            [f32::from_bits(0x7fa0_0001), f32::from_bits(0x3f80_0000)],
        )
    }

    #[test]
    fn anchored_roundtrip_preserves_page_bits_raw_diagnostics_and_multiple_events() {
        let (_temp, directory, descriptor) = fixture();
        let (first, second) = samples();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let file = anchor
            .create_recovery("EVID0001.JCR", &descriptor.directory_identity)
            .unwrap();
        let receipt = persist_jcev(file, descriptor.clone(), &[&first, &second]).unwrap();
        assert_eq!(receipt.inspection().descriptor, descriptor);
        assert_eq!(receipt.inspection().sample_count, 4);
        assert_eq!(
            receipt.inspection().descriptor.source.inflight_unknown,
            EvidenceValue::Included(false)
        );
        assert_eq!(receipt.directory_identity(), &descriptor.directory_identity);
        assert_eq!(
            receipt.inspection().descriptor.source.backend_faults,
            EvidenceValue::Included(5)
        );
        assert_eq!(
            receipt
                .inspection()
                .descriptor
                .source
                .first_unprojected_sample,
            EvidenceValue::Unknown
        );
        assert_eq!(
            receipt
                .inspection()
                .descriptor
                .source
                .first_software_rejected_sample,
            EvidenceValue::NotCaptured
        );
        assert_eq!(
            receipt.inspection().descriptor.source.input_fault,
            EvidenceValue::Included(SourceInputFault::QueueFull)
        );
        let path = receipt.resolved_guid_path().to_owned();
        let mut data = std::fs::read(&path).unwrap();
        let metadata_len = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let offset = HEADER_LEN as usize + metadata_len + 16;
        assert_eq!(&data[offset..offset + 4], &0x8000_0000_u32.to_le_bytes());
        assert_eq!(
            &data[offset + 4..offset + 8],
            &0x7fc0_1234_u32.to_le_bytes()
        );
        assert!(crate::recovery_spool::inspect_recovery(&mut Cursor::new(data.clone())).is_err());
        for old_magic in [b"JCRAW001", b"JCRAW002"] {
            data[..8].copy_from_slice(old_magic);
            assert!(inspect_jcev(&mut Cursor::new(data.clone())).is_err());
        }
        drop(receipt);
        assert!(path.exists());
    }

    #[test]
    fn source_writer_matches_slice_format_without_copying_entire_pages() {
        let (_temp, directory, descriptor) = fixture();
        let (first, second) = samples();
        let pages: &[&[f32]] = &[&first, &second];
        let mut expected = FaultyFile::new();
        let expected_inspection = write_verified(&mut expected, &descriptor, pages).unwrap();
        let mut actual = FaultyFile::new();
        let mut calls = Vec::new();
        let mut source = |page: &PageDescriptor,
                          frames: std::ops::Range<u64>,
                          output: &mut [f32]| {
            calls.push((page.ordinal, frames.clone(), output.len()));
            let offset = ((frames.start - page.range.start.0) as usize) * page.channels.len();
            output.copy_from_slice(&pages[page.ordinal as usize][offset..offset + output.len()]);
            Ok(output.len())
        };
        let actual_inspection =
            write_verified_from_source(&mut actual, &descriptor, &mut source).unwrap();
        assert_eq!(calls, vec![(0, 100..101, 2), (1, 101..102, 2)]);
        assert_eq!(actual_inspection, expected_inspection);
        assert_eq!(actual.cursor.get_ref(), expected.cursor.get_ref());
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let file = anchor
            .create_recovery("EVID0006.JCR", &descriptor.directory_identity)
            .unwrap();
        let mut receipt = persist_jcev_from_source(file, descriptor, |page, frames, output| {
            let offset = ((frames.start - page.range.start.0) as usize) * page.channels.len();
            output.copy_from_slice(&pages[page.ordinal as usize][offset..offset + output.len()]);
            Ok(output.len())
        })
        .unwrap();
        let mut copied = Vec::new();
        let verified = receipt
            .visit_pages(|_, _, bytes| {
                copied.extend_from_slice(bytes);
                Ok(())
            })
            .unwrap();
        assert_eq!(verified.sample_count(), 4);
        let bits: Vec<u32> = copied
            .chunks_exact(4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        assert_eq!(
            bits,
            vec![0x8000_0000, 0x7fc0_1234, 0x7fa0_0001, 0x3f80_0000]
        );
    }

    #[test]
    fn source_writer_uses_whole_frames_for_three_and_wide_channel_inputs() {
        let (_temp, _directory, mut descriptor) = fixture();
        descriptor.input_channels = 3;
        descriptor.ring_range = Some(range(100, 3_101));
        let mut page = descriptor.pages[0].clone();
        page.part_count = 1;
        page.whole = range(100, 3_101);
        page.range = page.whole;
        page.channels = vec![0, 1, 2];
        descriptor.pages = vec![page];
        let mut samples: Vec<f32> = (0..9_003)
            .map(|index| f32::from_bits(index as u32))
            .collect();
        samples[4_094] = f32::from_bits(0x8000_0000);
        samples[4_095] = f32::from_bits(0x7fc0_1234);
        samples[8_190] = f32::from_bits(0x7fa0_0001);
        let mut ranges = Vec::new();
        let mut source = |_: &PageDescriptor, frames: std::ops::Range<u64>, output: &mut [f32]| {
            assert_eq!(output.len() % 3, 0);
            ranges.push(frames.clone());
            let offset = ((frames.start - 100) as usize) * 3;
            output.copy_from_slice(&samples[offset..offset + output.len()]);
            Ok(output.len())
        };
        let mut file = FaultyFile::new();
        write_verified_from_source(&mut file, &descriptor, &mut source).unwrap();
        assert_eq!(ranges, vec![100..1_465, 1_465..2_830, 2_830..3_101]);
        let mut bytes = Vec::new();
        inspect_jcev_with(&mut file, None, &mut |_, _, chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        let expected: Vec<u8> = samples
            .iter()
            .flat_map(|value| value.to_bits().to_le_bytes())
            .collect();
        assert_eq!(bytes, expected);

        descriptor.input_channels = 4_097;
        descriptor.ring_range = Some(range(0, 1));
        descriptor.presence.events = EvidencePresence::Absent;
        descriptor.events.clear();
        descriptor.pages[0].whole = range(0, 1);
        descriptor.pages[0].range = range(0, 1);
        descriptor.pages[0].channels = (0..4_097).collect();
        let mut wide = FaultyFile::new();
        let mut called = 0;
        let mut source = |_: &PageDescriptor, frames: std::ops::Range<u64>, output: &mut [f32]| {
            called += 1;
            assert_eq!(frames, 0..1);
            assert_eq!(output.len(), 4_097);
            output.fill(f32::from_bits(0x8000_0000));
            Ok(output.len())
        };
        assert_eq!(
            write_verified_from_source(&mut wide, &descriptor, &mut source)
                .unwrap()
                .sample_count,
            4_097
        );
        assert_eq!(called, 1);
    }

    #[test]
    fn source_short_error_or_panic_leaves_partial_file_and_original_samples() {
        let (_temp, _directory, descriptor) = fixture();
        let (first, second) = samples();
        let original = [first.map(f32::to_bits), second.map(f32::to_bits)];
        for mode in 0..3 {
            let mut file = FaultyFile::new();
            let mut source = |_: &PageDescriptor,
                              _: std::ops::Range<u64>,
                              output: &mut [f32]|
             -> io::Result<usize> {
                output[0] = first[0];
                match mode {
                    0 => Ok(output.len() - 1),
                    1 => Err(io::Error::other("injected source error")),
                    _ => panic!("injected source panic"),
                }
            };
            assert!(attempt_write_source(&mut file, &descriptor, &mut source).is_err());
            assert!(!file.cursor.get_ref().is_empty());
            assert!(inspect_jcev(&mut file).is_err());
            assert_eq!(
                [first.map(f32::to_bits), second.map(f32::to_bits)],
                original
            );
        }
        let mut invalid_descriptor = descriptor;
        invalid_descriptor.pages[0].range.end = ExactU64(u64::MAX);
        let mut file = FaultyFile::new();
        let mut called = false;
        let mut source = |_: &PageDescriptor, _: std::ops::Range<u64>, _: &mut [f32]| {
            called = true;
            Ok(0)
        };
        assert!(attempt_write_source(&mut file, &invalid_descriptor, &mut source).is_err());
        assert!(!called);
        assert!(file.cursor.get_ref().is_empty());
    }

    #[test]
    fn held_reader_streams_exact_bits_across_chunks_and_rechecks_on_repeat() {
        let (_temp, directory, mut descriptor) = fixture();
        descriptor.ring_range = Some(range(100, 5_101));
        let mut page = descriptor.pages[0].clone();
        page.part_count = 1;
        page.whole = range(100, 5_101);
        page.range = page.whole;
        descriptor.pages = vec![page];
        let mut samples: Vec<f32> = (0..10_002)
            .map(|index| f32::from_bits(index as u32))
            .collect();
        samples[0] = f32::from_bits(0x8000_0000);
        samples[4_095] = f32::from_bits(0x7fc0_1234);
        samples[4_096] = f32::from_bits(0x7fa0_0001);
        let expected: Vec<u8> = samples
            .iter()
            .flat_map(|value| value.to_bits().to_le_bytes())
            .collect();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let file = anchor
            .create_recovery("EVID0002.JCR", &descriptor.directory_identity)
            .unwrap();
        let mut receipt = persist_jcev(file, descriptor, &[&samples]).unwrap();
        for _ in 0..2 {
            let mut output = Vec::new();
            let mut offsets = Vec::new();
            let verified = receipt
                .visit_pages(|page, offset, bytes| {
                    assert_eq!(page.ordinal, 0);
                    assert_eq!(bytes.len() % 4, 0);
                    assert!(bytes.len() <= 16 * 1024);
                    offsets.push(offset);
                    output.extend_from_slice(bytes);
                    Ok(())
                })
                .unwrap();
            assert_eq!(offsets, vec![0, 4_096, 8_192]);
            assert_eq!(output, expected);
            assert_eq!(verified.sample_count(), 10_002);
            assert_eq!(verified.page_count(), 1);
            assert_eq!(verified.digest(), receipt.inspection().digest);
        }
    }

    #[test]
    fn cancelled_or_panicking_visitor_keeps_the_receipt_for_explicit_reread() {
        let (_temp, directory, descriptor) = fixture();
        let (first, second) = samples();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let file = anchor
            .create_recovery("EVID0003.JCR", &descriptor.directory_identity)
            .unwrap();
        let mut receipt = persist_jcev(file, descriptor, &[&first, &second]).unwrap();
        let error = receipt
            .visit_pages(|_, _, _| Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        let error = receipt
            .visit_pages(|_, _, _| panic!("injected visitor panic"))
            .unwrap_err();
        assert!(error.to_string().contains("uncommitted"));
        let mut offsets = Vec::new();
        let verified = receipt
            .visit_pages(|page, offset, _| {
                offsets.push((page.ordinal, offset));
                Ok(())
            })
            .unwrap();
        assert_eq!(offsets, vec![(0, 0), (1, 0)]);
        assert_eq!(verified.page_count(), 2);
        assert_eq!(verified.sample_count(), 4);
    }

    #[test]
    fn held_reader_accepts_explicitly_empty_ring_without_inventing_a_page() {
        let (_temp, directory, mut descriptor) = fixture();
        descriptor.ring_range = Some(range(55, 55));
        descriptor.pages.clear();
        for event in &mut descriptor.events {
            event.retained = None;
            event.scan_cursor = EvidenceValue::Included(ExactU64(55));
            event.packets.clear();
            event.scan_state = CandidateScanState::NeedMoreAudio;
            event.scan_error = None;
        }
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let file = anchor
            .create_recovery("EVID0005.JCR", &descriptor.directory_identity)
            .unwrap();
        let mut receipt = persist_jcev(file, descriptor, &[]).unwrap();
        let mut callbacks = 0;
        let verified = receipt
            .visit_pages(|_, _, _| {
                callbacks += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(callbacks, 0);
        assert_eq!(verified.page_count(), 0);
        assert_eq!(verified.sample_count(), 0);
    }

    #[test]
    fn held_reader_rejects_late_footer_tampering_after_exposing_only_staged_bytes() {
        let (_temp, directory, descriptor) = fixture();
        let (first, second) = samples();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let file = anchor
            .create_recovery("EVID0004.JCR", &descriptor.directory_identity)
            .unwrap();
        let mut receipt = persist_jcev(file, descriptor, &[&first, &second]).unwrap();
        receipt.file.seek(SeekFrom::End(-1)).unwrap();
        let mut original = [0_u8; 1];
        receipt.file.read_exact(&mut original).unwrap();
        receipt.file.seek(SeekFrom::End(-1)).unwrap();
        receipt.file.write_all(&[original[0] ^ 1]).unwrap();
        receipt.file.sync_all().unwrap();
        let mut staged = Vec::new();
        assert!(receipt
            .visit_pages(|_, _, bytes| {
                staged.extend_from_slice(bytes);
                Ok(())
            })
            .is_err());
        assert_eq!(staged.len(), 16); // bytes were only staging; no verified result exists
        receipt.file.seek(SeekFrom::End(-1)).unwrap();
        receipt.file.write_all(&original).unwrap();
        receipt.file.sync_all().unwrap();
        assert!(receipt.visit_pages(|_, _, _| Ok(())).is_ok()); // explicit reread after inspection
    }

    #[test]
    fn metadata_only_empty_ring_and_explicit_missing_scopes_roundtrip() {
        let (_temp, _directory, mut descriptor) = fixture();
        descriptor.ring_range = Some(range(55, 55));
        descriptor.pages.clear();
        for event in &mut descriptor.events {
            event.retained = None;
            event.scan_cursor = EvidenceValue::Included(ExactU64(55));
            event.packets.clear();
            event.scan_state = CandidateScanState::NeedMoreAudio;
            event.scan_error = None;
        }
        let mut file = FaultyFile::new();
        let inspection = write_verified(&mut file, &descriptor, &[]).unwrap();
        assert_eq!(inspection.sample_count, 0);
        assert_eq!(inspection.descriptor.events.len(), 2);
        assert_eq!(
            inspection.descriptor.events[0].scan_cursor,
            EvidenceValue::Included(ExactU64(55))
        );
        let mut source_file = FaultyFile::new();
        let mut source = |_: &PageDescriptor,
                          _: std::ops::Range<u64>,
                          _: &mut [f32]|
         -> io::Result<usize> { panic!("empty input must not be read") };
        assert_eq!(
            write_verified_from_source(&mut source_file, &descriptor, &mut source)
                .unwrap()
                .sample_count,
            0
        );
        assert_eq!(file.cursor.get_ref(), source_file.cursor.get_ref());
        assert_eq!(
            inspection.descriptor.presence.queued_input,
            EvidencePresence::NotCaptured
        );
        assert_eq!(
            inspection.descriptor.presence.owners,
            EvidencePresence::NotCaptured
        );
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json["presence"]
            .as_object_mut()
            .unwrap()
            .remove("queued_input");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json.as_object_mut().unwrap().remove("source");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json["source"]
            .as_object_mut()
            .unwrap()
            .remove("queued_block_count");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json["source"]
            .as_object_mut()
            .unwrap()
            .remove("inflight_unknown");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
    }

    #[test]
    fn missing_origin_offset_manifest_and_digest_remain_independent() {
        let (_temp, _directory, mut descriptor) = fixture();
        descriptor.events[0].observed_elapsed_ns = Some(ExactU128(u128::MAX));
        descriptor.events[0].monotonic_origin_id = None;
        descriptor.events[0].static_manifest_sha256 = None;
        descriptor.events[1].observed_elapsed_ns = None;
        descriptor.events[1].monotonic_origin_id = Some("origin-2".into());
        descriptor.events[1].static_manifest_json = None;
        let (first, second) = samples();
        let mut file = FaultyFile::new();
        let inspected = write_verified(&mut file, &descriptor, &[&first, &second]).unwrap();
        assert_eq!(
            inspected.descriptor.events[0].observed_elapsed_ns,
            Some(ExactU128(u128::MAX))
        );
        assert!(inspected.descriptor.events[0].monotonic_origin_id.is_none());
        assert!(inspected.descriptor.events[0]
            .static_manifest_json
            .is_some());
        assert!(inspected.descriptor.events[0]
            .static_manifest_sha256
            .is_none());
        assert!(inspected.descriptor.events[1].observed_elapsed_ns.is_none());
        assert_eq!(
            inspected.descriptor.events[1]
                .monotonic_origin_id
                .as_deref(),
            Some("origin-2")
        );
        assert!(inspected.descriptor.events[1]
            .static_manifest_json
            .is_none());
        assert!(inspected.descriptor.events[1]
            .static_manifest_sha256
            .is_some());
    }

    #[test]
    fn event_and_packet_presence_distinguish_unknown_gaps_from_uncaptured() {
        let (_temp, _directory, mut descriptor) = fixture();
        descriptor.presence.events = EvidencePresence::Unknown;
        descriptor.events[0].packets_presence = EvidencePresence::NotCaptured;
        descriptor.events[0].packets.clear();
        descriptor.events[0].ring_fault = EvidenceValue::NotCaptured;
        descriptor.events[1].packets_presence = EvidencePresence::Unknown;
        descriptor.events[1].retained = None;
        descriptor.events[1].ring_fault = EvidenceValue::Unknown;
        let (first, second) = samples();
        let mut file = FaultyFile::new();
        let inspected = write_verified(&mut file, &descriptor, &[&first, &second]).unwrap();
        assert_eq!(
            inspected.descriptor.presence.events,
            EvidencePresence::Unknown
        );
        assert_eq!(
            inspected.descriptor.events[0].packets_presence,
            EvidencePresence::NotCaptured
        );
        assert_eq!(
            inspected.descriptor.events[0].ring_fault,
            EvidenceValue::NotCaptured
        );
        assert_eq!(
            inspected.descriptor.events[1].packets_presence,
            EvidencePresence::Unknown
        );
        assert_eq!(inspected.descriptor.events[1].retained, None);
        assert_eq!(inspected.descriptor.events[1].packets.len(), 1);
        let mut gaps = descriptor.clone();
        gaps.events[1].retained = Some(range(100, 104));
        gaps.events[1].scan_cursor = EvidenceValue::Included(ExactU64(104));
        let first_packet = CandidatePacket {
            original: range(100, 101),
            available: range(100, 101),
            model_qpc: None,
            original_clock: None,
        };
        let second_packet = CandidatePacket {
            original: range(103, 104),
            available: range(103, 104),
            model_qpc: None,
            original_clock: None,
        };
        gaps.events[1].packets = vec![first_packet, second_packet];
        assert!(gaps.validate().is_ok());
        gaps.events[1].packets_presence = EvidencePresence::Included;
        assert!(gaps.validate().is_err());
        let mut absent = descriptor.clone();
        absent.presence.events = EvidencePresence::NotCaptured;
        assert!(absent.validate().is_err());
        absent.events.clear();
        assert!(absent.validate().is_ok());
        let mut cursor = descriptor.clone();
        cursor.events[0].scan_cursor = EvidenceValue::Unknown;
        assert!(cursor.validate().is_ok());
        cursor.events[0].scan_cursor = EvidenceValue::NotCaptured;
        assert!(cursor.validate().is_ok());
        cursor.events[0].scan_cursor = EvidenceValue::Included(ExactU64(101));
        assert!(cursor.validate().is_err());
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json["events"][0]
            .as_object_mut()
            .unwrap()
            .remove("packets_presence");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json["presence"].as_object_mut().unwrap().remove("events");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json["events"][0]
            .as_object_mut()
            .unwrap()
            .remove("scan_cursor");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
    }

    #[test]
    fn current_ring_packets_are_separate_and_require_explicit_coverage() {
        let (_temp, _directory, mut descriptor) = fixture();
        descriptor.ring_packets_presence = EvidencePresence::Included;
        descriptor.ring_packets = descriptor.events[0].packets.clone();
        assert!(descriptor.validate().is_ok());
        let mut partial = descriptor.clone();
        partial.ring_packets_presence = EvidencePresence::Unknown;
        partial.ring_packets[0].original.end = ExactU64(101);
        partial.ring_packets[0].available.end = ExactU64(101);
        assert!(partial.validate().is_ok());
        partial.ring_packets_presence = EvidencePresence::Included;
        assert!(partial.validate().is_err());
        let mut uncaptured = descriptor.clone();
        uncaptured.ring_packets_presence = EvidencePresence::NotCaptured;
        assert!(uncaptured.validate().is_err());
        uncaptured.ring_packets.clear();
        assert!(uncaptured.validate().is_ok());
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("ring_packets_presence");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
    }

    #[test]
    fn included_ring_requires_affirmative_no_unknown_input() {
        let (_temp, _directory, mut descriptor) = fixture();
        for status in [
            EvidenceValue::Included(true),
            EvidenceValue::Unknown,
            EvidenceValue::NotCaptured,
            EvidenceValue::Absent,
        ] {
            descriptor.source.inflight_unknown = status.clone();
            assert!(descriptor.validate().is_err());
            descriptor.presence.ring = EvidencePresence::Unknown;
            descriptor.ring_packets_presence = EvidencePresence::Included;
            descriptor.ring_packets = descriptor.events[0].packets.clone();
            assert!(descriptor.validate().is_err());
            descriptor.ring_packets_presence = EvidencePresence::Unknown;
            assert!(descriptor.validate().is_ok());
            descriptor.presence.ring = EvidencePresence::Included;
        }
        descriptor.source.inflight_unknown = EvidenceValue::Included(false);
        assert!(descriptor.validate().is_ok());
    }

    #[test]
    fn unknown_owner_and_partial_source_block_remain_explicit() {
        let (_temp, _directory, mut descriptor) = fixture();
        descriptor.presence.queued_input = EvidencePresence::Unknown;
        descriptor.presence.owners = EvidencePresence::Unknown;
        descriptor.owners.push(OwnerEvidence {
            capture_id: ExactU64(9),
            run_id: None,
            audio_data_id: None,
            state: OwnerState::Unknown,
            details: EvidencePresence::Unknown,
            expected_frames: None,
            received_frames: None,
            durable_frames: None,
        });
        let raw = PageDescriptor {
            ordinal: 2,
            object_id: 2,
            part_index: 0,
            part_count: 1,
            kind: PageKind::UnknownInput,
            owner_capture_id: None,
            commit_state: CommitState::Unknown,
            original_block: Some(range(100, 104)),
            whole: range(102, 104),
            range: range(102, 104),
            channels: vec![0, 1],
            original_qpc: Some(diagnostic()),
            callback_seconds_bits: Some(ExactU64(0x7ff8_0000_0000_0042)),
            capture_delay_seconds_bits: None,
            capture_clock_verified: Some(false),
        };
        let owner = PageDescriptor {
            ordinal: 3,
            object_id: 3,
            part_index: 0,
            part_count: 1,
            kind: PageKind::OwnerHistory,
            owner_capture_id: Some(ExactU64(9)),
            commit_state: CommitState::NotApplicable,
            original_block: None,
            whole: range(0, 2),
            range: range(0, 2),
            channels: vec![1],
            original_qpc: None,
            callback_seconds_bits: None,
            capture_delay_seconds_bits: None,
            capture_clock_verified: None,
        };
        descriptor.pages.extend([raw, owner]);
        let (first, second) = samples();
        let raw = [1.0, 2.0, 3.0, 4.0];
        let owner = [3.0, 4.0];
        let mut file = FaultyFile::new();
        let inspected =
            write_verified(&mut file, &descriptor, &[&first, &second, &raw, &owner]).unwrap();
        assert_eq!(inspected.sample_count, 10);
        assert_eq!(
            inspected.descriptor.presence.queued_input,
            EvidencePresence::Unknown
        );
        assert_eq!(inspected.descriptor.owners[0].state, OwnerState::Unknown);
        assert_eq!(
            inspected.descriptor.owners[0].details,
            EvidencePresence::Unknown
        );
        assert_eq!(
            inspected.descriptor.pages[2].commit_state,
            CommitState::Unknown
        );
        assert_eq!(
            inspected.descriptor.pages[2].original_block,
            Some(range(100, 104))
        );
        let mut unsupported_details = descriptor.clone();
        unsupported_details.owners[0].details = EvidencePresence::Included;
        assert!(unsupported_details.validate().is_err());
        unsupported_details.owners[0].details = EvidencePresence::Absent;
        assert!(unsupported_details.validate().is_err());
        unsupported_details.owners[0].details = EvidencePresence::NotCaptured;
        assert!(unsupported_details.validate().is_ok());
        let mut owner_inventory = descriptor.clone();
        owner_inventory.presence.owners = EvidencePresence::Included;
        assert!(owner_inventory.validate().is_ok());
        let mut json = serde_json::to_value(&descriptor).unwrap();
        json["owners"][0].as_object_mut().unwrap().remove("details");
        assert!(serde_json::from_value::<JcevDescriptor>(json).is_err());
        let mut missing_original = descriptor.clone();
        missing_original.presence.queued_input = EvidencePresence::Included;
        missing_original.pages[2].original_block = None;
        assert!(missing_original.validate().is_err());
        let mut falsely_complete = descriptor;
        falsely_complete.presence.queued_input = EvidencePresence::Included;
        assert!(falsely_complete.validate().is_err());
    }

    #[test]
    fn short_write_panic_sync_failure_and_corruption_never_return_a_receipt() {
        let (_temp, _directory, descriptor) = fixture();
        let (first, second) = samples();
        let mut short = FaultyFile::new();
        short.fail_after = Some(40);
        assert!(attempt_write(&mut short, &descriptor, &[&first, &second]).is_err());
        assert!(!short.cursor.get_ref().is_empty());
        assert!(inspect_jcev(&mut short).is_err());
        let mut panic = FaultyFile::new();
        panic.panic_after = Some(24);
        assert!(attempt_write(&mut panic, &descriptor, &[&first, &second])
            .unwrap_err()
            .contains("unknown"));
        assert!(!panic.cursor.get_ref().is_empty());
        let mut unsynced = FaultyFile::new();
        unsynced.fail_sync = true;
        assert!(attempt_write(&mut unsynced, &descriptor, &[&first, &second]).is_err());
        // Complete-looking bytes cannot establish that sync succeeded.
        assert!(inspect_jcev(&mut unsynced).is_ok());
        let mut corrupted = FaultyFile::new();
        corrupted.corrupt_on_sync = true;
        assert!(attempt_write(&mut corrupted, &descriptor, &[&first, &second]).is_err());
    }

    #[test]
    fn damaged_or_truncated_pages_and_footer_are_rejected() {
        let (_temp, _directory, descriptor) = fixture();
        let (first, second) = samples();
        let mut file = FaultyFile::new();
        write_verified(&mut file, &descriptor, &[&first, &second]).unwrap();
        let original = file.cursor.into_inner();
        for length in [0, 7, 24, original.len() - 1] {
            assert!(inspect_jcev(&mut Cursor::new(original[..length].to_vec())).is_err());
        }
        let metadata_len = u32::from_le_bytes(original[8..12].try_into().unwrap()) as usize;
        for position in [
            HEADER_LEN as usize + metadata_len + 16,
            original.len() - 9,
            original.len() - 1,
        ] {
            let mut damaged = original.clone();
            damaged[position] ^= 1;
            assert!(inspect_jcev(&mut Cursor::new(damaged)).is_err());
        }
        let mut extra = original.clone();
        extra.push(0);
        assert!(inspect_jcev(&mut Cursor::new(extra)).is_err());
    }

    #[test]
    fn descriptor_rejects_missing_pages_scope_conflicts_and_overflow() {
        let (_temp, _directory, descriptor) = fixture();
        assert_eq!(descriptor.validate().unwrap(), 4);
        let mut bad = descriptor.clone();
        bad.pages.pop();
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.pages[1].range.start = ExactU64(100);
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.presence.ring = EvidencePresence::NotCaptured;
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.events[0].admission_state = AdmissionState::Accepted;
        bad.events[0].capture_id = Some(ExactU64(0));
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.events[0].audio_data_id = bad.events[0].run_id.to_ascii_uppercase();
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.events[1].run_id = bad.events[0].audio_data_id.to_ascii_uppercase();
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.events[1].audio_data_id = bad.events[0].run_id.to_ascii_uppercase();
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.events[0].scan_state = CandidateScanState::Resolved;
        bad.events[0].plan = Some(CandidatePlan {
            earliest: ExactU64(u64::MAX),
            latest: ExactU64(u64::MAX),
            saved: range(0, 1),
            saved_frames: ExactU64(1),
        });
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.pages[0].whole = range(0, u64::MAX);
        bad.pages[0].range = range(0, u64::MAX);
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.pages[0].channels = vec![0, 0];
        assert!(bad.validate().is_err());
        let mut bad = descriptor.clone();
        bad.events[0]
            .static_manifest_json
            .as_mut()
            .unwrap()
            .push(' ');
        assert!(bad.validate().is_err());
        assert!(serde_json::from_str::<ExactU64>("\"01\"").is_err());
        assert!(
            serde_json::from_str::<ExactU128>("\"340282366920938463463374607431768211456\"")
                .is_err()
        );
    }
}
