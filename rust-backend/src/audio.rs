//! Sample-exact capture windows over one shared, interleaved input stream.
//!
//! This module does not open a device, schedule callbacks, or persist audio.
//! Feed it ordered blocks from a capture worker. Serialize access to one
//! coordinator (for example with a mutex) when requests and blocks come from
//! different threads; each operation is then a single linearization point.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::candidate_coverage::{DevelopCandidateCoverage, DevelopCoverageKind};
use crate::legacy_config::{self, MAX_SELECTED_CHANNELS};
use crate::pretrigger_alignment::{retained_candidates, CandidateError};
use crate::pretrigger_ring::{PinId, PretriggerRing, RingError};

pub const SESSION_WARMUP_SECONDS: f64 = 0.05;
pub type CaptureId = u64;

/// One callback-owned block. Samples are interleaved frame by frame.
/// The producer must report device-reported input overflow rather than
/// assigning a continuous sequence number to samples after a hidden loss.
#[derive(Debug)]
pub struct AudioBlock<'a> {
    pub sample_start: u64,
    pub data: &'a [f32],
    pub callback_monotonic_seconds: f64,
    /// Capture-to-callback delay measured within the backend's clock domain.
    pub capture_delay_seconds: Option<f64>,
    /// True only after the backend-to-trigger clock mapping has a validated
    /// bounded error. A timestamp alone is not proof of that mapping.
    pub capture_clock_verified: bool,
    pub input_overflow: bool,
}

/// Describes how the retained window was aligned; even the capture clock is
/// an estimate and depends on the device and backend timestamp quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingQuality {
    EstimatedCaptureClock,
    UnverifiedCaptureClock,
    EstimatedLateStart,
    CallbackBoundary,
    /// The reported time is when the application read its published cursor,
    /// not the acquisition time of that frame or an external physical event.
    PublishedCursorObservation,
    /// The owner was installed before a new source started and retained from
    /// frame zero after warmup. The callback time is informational only.
    FreshSourceStart,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CaptureBounds {
    pub requested_monotonic_seconds: f64,
    pub attach_sample: u64,
    pub attach_monotonic_seconds: f64,
    pub timing_quality: TimingQuality,
    pub warmup_frames: u64,
    pub target_frames: u64,
    pub retained_start: u64,
    pub retained_end: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureSnapshot {
    pub id: CaptureId,
    pub bounds: Option<CaptureBounds>,
    pub retained_frames: u64,
    pub target_frames: u64,
    pub frozen: bool,
    pub complete: bool,
}

/// Immutable request fields retained even before the first block resolves a
/// window. A missing `bounds` must never be interpreted as an attach sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureRequestSpec {
    pub requested_monotonic_seconds: f64,
    pub warmup_frames: u64,
    pub target_frames: u64,
}

/// Frozen selection of physical channels and cutoff frequency for capture high-pass filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureFilterPolicy {
    pub highpass_20hz_enabled: bool,
    exempt_channels: [u16; MAX_SELECTED_CHANNELS],
    exempt_len: u8,
    /// Cutoff in milli-Hz (`0` canonically represents the default `20_000` mHz = `20.0` Hz).
    pub cutoff_milli_hz: u32,
}

impl CaptureFilterPolicy {
    pub const DEFAULT_CUTOFF_MILLI_HZ: u32 = 20_000;

    /// Build from trusted physical channel IDs, ignoring duplicate exemptions.
    /// Panics if more than `MAX_SELECTED_CHANNELS` distinct IDs are supplied;
    /// use [`Self::try_new`] for unvalidated IDs.
    pub fn new(highpass_20hz_enabled: bool, exempt: &[u16], cutoff_milli_hz: u32) -> Self {
        Self::try_new(highpass_20hz_enabled, exempt, cutoff_milli_hz)
            .expect("valid capture filter exemptions")
    }

    /// Build a policy or reject more distinct exemptions than it can hold.
    pub fn try_new(
        highpass_20hz_enabled: bool,
        exempt: &[u16],
        cutoff_milli_hz: u32,
    ) -> Result<Self, &'static str> {
        let mut policy = Self {
            highpass_20hz_enabled,
            cutoff_milli_hz,
            ..Self::default()
        };
        for &channel in exempt {
            if let Err(position) = policy.exempt_channels().binary_search(&channel) {
                let len = usize::from(policy.exempt_len);
                if len == MAX_SELECTED_CHANNELS {
                    return Err("too many capture filter exemptions");
                }
                policy
                    .exempt_channels
                    .copy_within(position..len, position + 1);
                policy.exempt_channels[position] = channel;
                policy.exempt_len += 1;
            }
        }
        Ok(policy)
    }

    pub fn exempt_channels(&self) -> &[u16] {
        &self.exempt_channels[..usize::from(self.exempt_len)]
    }

    /// Compatibility accessor for single-exemption callers, not the PLC primary.
    pub fn first_exempt_channel(&self) -> Option<u16> {
        self.exempt_channels().first().copied()
    }

    pub fn disabled() -> Self {
        Self::default()
    }

    /// Build from a configuration whose channel roles have been validated.
    /// Panics on invalid roles; use [`Self::try_from_config`] at input boundaries.
    pub fn from_config(config: &serde_json::Value) -> Self {
        Self::try_from_config(config).expect("validated channel roles")
    }

    /// Decode channel roles without panicking. The caller is still responsible
    /// for validating role membership against its selected channels.
    pub fn try_from_config(config: &serde_json::Value) -> Result<Self, &'static str> {
        let roles = legacy_config::parse_config_channel_roles(config)?;
        let cutoff_hz = legacy_config::capture_highpass_cutoff_hz(config);
        let milli = (cutoff_hz * 1000.0).round();
        let cutoff_milli_hz = if milli.is_finite() && milli > 0.0 && milli <= f64::from(u32::MAX) {
            let quantized = milli as u32;
            if quantized == Self::DEFAULT_CUTOFF_MILLI_HZ {
                0
            } else {
                quantized
            }
        } else {
            0
        };
        Self::try_new(
            legacy_config::capture_highpass_20hz_enabled(config),
            &roles.vibration_channels,
            cutoff_milli_hz,
        )
    }

    pub fn cutoff_hz(&self) -> f64 {
        if self.cutoff_milli_hz == 0 {
            legacy_config::DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ
        } else {
            f64::from(self.cutoff_milli_hz) / 1000.0
        }
    }

    pub fn uses_custom_cutoff(&self) -> bool {
        self.highpass_20hz_enabled
            && self.cutoff_milli_hz != 0
            && self.cutoff_milli_hz != Self::DEFAULT_CUTOFF_MILLI_HZ
    }

    pub fn filters_channel(&self, ch: u16) -> bool {
        self.highpass_20hz_enabled && !self.exempt_channels().contains(&ch)
    }
}

#[cfg(test)]
#[test]
fn capture_filter_policy_defaults_on_and_exempts_the_physical_vibration_channel() {
    let policy = CaptureFilterPolicy::from_config(&serde_json::json!({"vibration_view_channel_index": 1}));
    assert!(policy.filters_channel(0));
    assert!(!policy.filters_channel(1));
    assert_eq!(policy.cutoff_hz(), 20.0);
    assert!(!policy.uses_custom_cutoff());
    let custom = CaptureFilterPolicy::from_config(&serde_json::json!({
        "vibration_view_channel_index": 1,
        "capture_highpass_cutoff_hz": 120.5
    }));
    assert!(custom.filters_channel(0));
    assert!(!custom.filters_channel(1));
    assert_eq!(custom.cutoff_hz(), 120.5);
    assert!(custom.uses_custom_cutoff());
    assert!(!CaptureFilterPolicy::from_config(&serde_json::json!({"capture_highpass_20hz_enabled": false, "capture_highpass_cutoff_hz": 120.0})).filters_channel(0));
    assert!(!CaptureFilterPolicy::disabled().filters_channel(0));
}

#[cfg(test)]
#[test]
fn capture_filter_policy_exempts_every_physical_vibration_lane() {
    for vibration in [&[3, 2][..], &[3, 6, 2, 1, 0][..]] {
        let config = serde_json::json!({
            "selected_channels": [7, 3, 6, 2, 1, 0],
            "vibration_channel_indices": vibration,
            "vibration_view_channel_index": 2,
        });
        let policy = CaptureFilterPolicy::from_config(&config);
        for ch in 0..8 {
            assert_eq!(
                policy.filters_channel(ch),
                !vibration.contains(&ch),
                "channel {ch}"
            );
        }
        let mut sorted = vibration.to_vec();
        sorted.sort_unstable();
        assert_eq!(policy.exempt_channels(), sorted);
        assert_eq!(policy.first_exempt_channel(), sorted.first().copied());
    }
}

#[cfg(test)]
#[test]
fn capture_filter_policy_has_a_canonical_copyable_exemption_set() {
    let policy = CaptureFilterPolicy::new(true, &[7, 0, 7, 2, 6, 5, 3], 120_500);
    let copied = policy;
    assert_eq!(copied, policy);
    assert_eq!(policy.exempt_channels(), &[0, 2, 3, 5, 6, 7]);
    assert_eq!(policy.first_exempt_channel(), Some(0));
    assert_eq!(policy.cutoff_hz(), 120.5);
    assert!(policy.uses_custom_cutoff());
    assert_eq!(
        policy,
        CaptureFilterPolicy::new(true, &[0, 2, 3, 5, 6, 7], 120_500)
    );
    let disabled = CaptureFilterPolicy::new(false, &[7, 2], 120_500);
    assert_eq!(disabled.exempt_channels(), &[2, 7]);
    assert!(!disabled.filters_channel(0));
    assert!(!disabled.filters_channel(2));
    assert!(!disabled.uses_custom_cutoff());
    assert!(CaptureFilterPolicy::default().exempt_channels().is_empty());
    assert_eq!(CaptureFilterPolicy::default().first_exempt_channel(), None);
}

#[cfg(test)]
#[test]
fn fallible_capture_filter_policy_checks_distinct_exemption_capacity() {
    let exempt = [7, 0, 7, 2, 6, 5, 3];
    let policy = CaptureFilterPolicy::try_new(true, &exempt, 0).unwrap();
    assert_eq!(policy.exempt_channels(), &[0, 2, 3, 5, 6, 7]);
    assert!(CaptureFilterPolicy::try_new(true, &[7, 0, 1, 2, 6, 5, 3], 0).is_err());
}

#[cfg(test)]
#[test]
fn fallible_capture_filter_policy_reports_invalid_roles_without_panicking() {
    for list in [
        serde_json::json!("[0,"),
        serde_json::json!([0, 1, 2, 3, 4, 5]),
        serde_json::json!([0, 1, 2, 3, 4, 5, 6]),
    ] {
        let config = serde_json::json!({
            "vibration_channel_indices": list,
            "vibration_view_channel_index": 0,
        });
        assert!(CaptureFilterPolicy::try_from_config(&config).is_err(), "{config}");
    }
}

/// A view into the input block; the caller must copy or write it before the
/// callback-owned block is reused. Indices are relative to the session window.
#[derive(Debug, PartialEq)]
pub struct RetainedBlock<'a> {
    pub capture_id: CaptureId,
    pub sample_start: u64,
    pub sample_end: u64,
    pub data: &'a [f32],
    /// The same physical frames in the resident stream's alternate plane.
    pub filtered: Option<&'a [f32]>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CaptureError {
    InvalidSampleRate,
    InvalidChannelCount,
    InvalidDuration,
    InvalidTimestamp,
    TriggerTooLate {
        requested_at: f64,
        processed_through: f64,
    },
    SourceNotFresh,
    InvalidBlock,
    InvalidHistoryBounds,
    HistoryHandoffUncertain,
    ResourceExhausted,
    SampleIndexOverflow,
    InputOverflow,
    Gap {
        expected: u64,
        actual: u64,
    },
    NotAccepting,
    StreamFaulted,
    UnknownCapture(CaptureId),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSampleRate => write!(f, "sample rate must be positive"),
            Self::InvalidChannelCount => write!(f, "channel count must be positive"),
            Self::InvalidDuration => write!(f, "duration must be finite and non-negative"),
            Self::InvalidTimestamp => write!(f, "monotonic timestamp must be finite"),
            Self::TriggerTooLate { requested_at, processed_through } => write!(f, "capture trigger arrived too late: {requested_at:.9} is before processed audio {processed_through:.9}"),
            Self::SourceNotFresh => write!(f, "a source-start capture needs an unused audio source"),
            Self::InvalidBlock => write!(f, "input block is empty or not interleaved by frame"),
            Self::InvalidHistoryBounds => write!(f, "historical window bounds are invalid or not explicitly unverified"),
            Self::HistoryHandoffUncertain => write!(f, "historical queue handoff may have occurred but its result is unknown"),
            Self::ResourceExhausted => write!(f, "unable to allocate a bounded capture plan"),
            Self::SampleIndexOverflow => write!(f, "sample index overflow"),
            Self::InputOverflow => write!(f, "audio device reported input overflow"),
            Self::Gap { expected, actual } => {
                write!(f, "audio sample gap: expected {expected}, got {actual}")
            }
            Self::NotAccepting => write!(f, "capture coordinator is not accepting requests"),
            Self::StreamFaulted => write!(f, "capture stream has faulted"),
            Self::UnknownCapture(id) => write!(f, "unknown capture {id}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Return the smallest whole frame count covering the duration.
pub fn frames_for_duration(sample_rate: u32, seconds: f64) -> Result<u64, CaptureError> {
    if sample_rate == 0 {
        return Err(CaptureError::InvalidSampleRate);
    }
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(CaptureError::InvalidDuration);
    }
    let frames = (f64::from(sample_rate) * seconds).ceil();
    // u64::MAX as f64 rounds up to 2^64, which must not be accepted.
    if !frames.is_finite() || frames >= (u64::MAX as f64) {
        return Err(CaptureError::SampleIndexOverflow);
    }
    Ok(frames as u64)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum CaptureStart {
    Trigger(f64),
    FreshSource(f64),
    DevelopCursor {
        requested_at: f64,
        sample_start: u64,
    },
}

impl CaptureStart {
    pub(crate) fn requested_at(self) -> f64 {
        match self {
            Self::Trigger(at) | Self::FreshSource(at) => at,
            Self::DevelopCursor { requested_at, .. } => requested_at,
        }
    }
}

/// Software callback-frame boundaries selected by a resident source owner.
/// These are not a calibrated physical trigger or a sample timestamp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DevelopCursorWindow {
    pub capture_id: CaptureId,
    pub generation: u64,
    pub requested_monotonic_seconds: f64,
    pub source_start: u64,
    pub source_end: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DevelopCursorError {
    GenerationMismatch,
    InvalidTimestamp,
    InvalidTarget,
    CursorBeforeProcessed { cursor: u64, processed: u64 },
    Overflow,
    Coordinator(CaptureError),
}

#[derive(Debug)]
struct Owner {
    start: CaptureStart,
    warmup_frames: u64,
    target_frames: u64,
    bounds: Option<CaptureBounds>,
    retained_frames: u64,
    frozen: bool,
}

/// Fully checked plan for one owner's historical prefix. The source range is
/// absolute; the destination is the session-relative interval `0..len`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoryHandoffInfo {
    pub capture_id: CaptureId,
    pub bounds: CaptureBounds,
    pub history_start: u64,
    pub history_end: u64,
    pub cursor_at_prepare: u64,
}

impl HistoryHandoffInfo {
    pub fn history_range(self) -> Range<u64> {
        self.history_start..self.history_end
    }
    pub fn history_frames(self) -> u64 {
        self.history_end - self.history_start
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffState {
    Prepared,
    Transferring,
    Committed,
}

/// Holds exclusive access to the coordinator until the single atomic history
/// transfer succeeds or is explicitly abandoned. Do not block inside the
/// transfer closure: callback input must continue to be pumped promptly.
#[derive(Debug)]
#[must_use = "history handoff must be atomically accepted or deliberately abandoned"]
pub struct HistoryHandoff<'a> {
    coordinator: &'a mut CaptureCoordinator,
    info: HistoryHandoffInfo,
    state: HandoffState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DevelopHistoryError {
    Coordinator(CaptureError),
    GenerationBinding,
    SourceMismatch,
    AmbiguousCandidate,
    Candidate(CandidateError),
    CandidateMismatch,
    Pin(RingError),
    PinRangeMismatch,
    EmptyHistoryUnsupported,
    SeedNotUnique,
}

/// Both the exact source ring and the coordinator remain exclusively borrowed.
/// A pin must remain protected even when the handoff is abandoned. The
/// original event/generation and physical clock qualification remain the
/// caller's responsibility.
#[must_use = "retain or explicitly recover the pinned history"]
pub struct DevelopHistoryHandoff<'a> {
    history: HistoryHandoff<'a>,
    ring: &'a mut PretriggerRing,
    pin: PinId,
}

/// Owns one whole projected seed allocated and charged before entering this
/// interface. Queue refusal returns this same ticket and same allocation.
#[must_use = "retry or preserve the same prepared history ticket"]
pub struct DevelopHistoryReady<'a> {
    history: HistoryHandoff<'a>,
    ring: &'a mut PretriggerRing,
    pin: PinId,
    channels: Box<[usize]>,
    samples: Arc<[f32]>,
}

/// The queued seed remains owned here and the original ring pin remains held.
/// The caller must retain both until independently durable storage or a
/// confirmed recovery cache owns this entire exact seed.
#[must_use = "retain until durable or safely copied to recovery"]
pub struct AcceptedDevelopHistory {
    info: HistoryHandoffInfo,
    capture_id: CaptureId,
    pin: PinId,
    channels: Box<[usize]>,
    samples: Arc<[f32]>,
}

impl AcceptedDevelopHistory {
    pub fn info(&self) -> HistoryHandoffInfo {
        self.info
    }
    pub fn capture_id(&self) -> CaptureId {
        self.capture_id
    }
    pub fn pin(&self) -> PinId {
        self.pin
    }
    pub fn channels(&self) -> &[usize] {
        &self.channels
    }
    pub fn samples(&self) -> &Arc<[f32]> {
        &self.samples
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use crate::candidate_coverage::DevelopCandidateCoverage;
    use crate::pretrigger_ring::{
        GenerationTrigger, RawPacketQpc, RetentionRequest, RetentionResolution,
        TransferAcknowledgement,
    };
    use crate::qpc_alignment::TriggerQpc;

    fn stereo(start: u64, end: u64) -> Vec<f32> {
        (start..end)
            .flat_map(|frame| [frame as f32, frame as f32 + 0.5])
            .collect()
    }

    fn feed_source(
        coordinator: &mut CaptureCoordinator,
        ring: &mut PretriggerRing,
        start: u64,
        end: u64,
    ) -> Vec<(CaptureId, u64, u64, Vec<f32>)> {
        let samples = stereo(start, end);
        let retained = coordinator
            .push_block(AudioBlock {
                sample_start: start,
                data: &samples,
                callback_monotonic_seconds: 1.0 + end as f64 / 1000.0,
                capture_delay_seconds: Some((end - start) as f64 / 1000.0),
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap()
            .into_iter()
            .map(|block| {
                (
                    block.capture_id,
                    block.sample_start,
                    block.sample_end,
                    block.data.to_vec(),
                )
            })
            .collect();
        let capture = 1_000_000_000 + u128::from(start) * 1_000_000;
        ring.push(
            11,
            start,
            &samples,
            Some(RawPacketQpc {
                capture_nanos: capture,
                callback_nanos: capture + 10_000_000,
            }),
        )
        .unwrap();
        retained
    }

    fn dev_pin(
        ring: &mut PretriggerRing,
        ns: u64,
        frames: u64,
    ) -> (DevelopCandidateCoverage, PinId) {
        let request = RetentionRequest {
            trigger: GenerationTrigger {
                generation: 11,
                qpc: TriggerQpc::new((ns / 100) as i64, 10_000_000).unwrap(),
            },
            assumed_errors: None,
            max_adjacent_error_ns: 1_000,
            business_frames: frames,
        };
        let cursor = ring.retained_range().unwrap().end;
        let mut reservation = None;
        ring.reserve_develop_retention(request, cursor, &mut reservation)
            .unwrap();
        let guard = ring
            .install_reserved_retention(reservation.unwrap())
            .unwrap();
        let candidates = retained_candidates(ring, request.trigger, None, 1_000).unwrap();
        let coverage = DevelopCandidateCoverage::new(candidates, frames).unwrap();
        let pin = match ring.resolve_develop_retention(guard, &coverage).unwrap() {
            RetentionResolution::Pinned(pin) => pin,
            _ => panic!("historical prefix should be pinned"),
        };
        (coverage, pin)
    }

    fn dev_bounds(plan: &DevelopCandidateCoverage) -> CaptureBounds {
        let range = plan.source_range();
        CaptureBounds {
            requested_monotonic_seconds: 1.0,
            attach_sample: range.start,
            attach_monotonic_seconds: 1.0,
            timing_quality: TimingQuality::UnverifiedCaptureClock,
            warmup_frames: 0,
            target_frames: plan.target_frames(),
            retained_start: range.start,
            retained_end: range.end,
        }
    }

    #[test]
    fn develop_cursor_waits_for_published_backlog_and_keeps_other_owner_progress() {
        let mut coordinator = CaptureCoordinator::new(1_000, 2).unwrap();
        coordinator.bind_develop_generation(11).unwrap();
        let first = coordinator
            .request_develop_at_cursor(11, 0.0, 0, 6)
            .unwrap();
        assert_eq!((first.source_start, first.source_end), (0, 6));
        let samples = stereo(0, 2);
        let first_block = coordinator
            .push_block(AudioBlock {
                sample_start: 0,
                data: &samples,
                callback_monotonic_seconds: 0.01,
                capture_delay_seconds: None,
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap();
        assert_eq!(
            (first_block[0].sample_start, first_block[0].sample_end),
            (0, 2)
        );
        let next = coordinator
            .request_develop_at_cursor(11, 0.01, 4, 4)
            .unwrap();
        assert_eq!((next.source_start, next.source_end), (4, 8));
        assert!(coordinator
            .snapshot(next.capture_id)
            .unwrap()
            .bounds
            .is_none());
        let samples = stereo(2, 4);
        let backlog = coordinator
            .push_block(AudioBlock {
                sample_start: 2,
                data: &samples,
                callback_monotonic_seconds: 0.02,
                capture_delay_seconds: None,
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap();
        assert_eq!(backlog.len(), 1);
        assert_eq!(
            (
                backlog[0].capture_id,
                backlog[0].sample_start,
                backlog[0].sample_end
            ),
            (first.capture_id, 2, 4)
        );
        assert_eq!(
            coordinator
                .snapshot(next.capture_id)
                .unwrap()
                .retained_frames,
            0
        );
        let samples = stereo(4, 6);
        let live = coordinator
            .push_block(AudioBlock {
                sample_start: 4,
                data: &samples,
                callback_monotonic_seconds: 0.03,
                capture_delay_seconds: None,
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap();
        assert_eq!(live.len(), 2);
        assert_eq!(
            (
                live[1].capture_id,
                live[1].sample_start,
                live[1].sample_end,
                live[1].data
            ),
            (next.capture_id, 0, 2, samples.as_slice())
        );
        let bounds = coordinator
            .snapshot(next.capture_id)
            .unwrap()
            .bounds
            .unwrap();
        assert_eq!(
            (
                bounds.attach_sample,
                bounds.warmup_frames,
                bounds.retained_start,
                bounds.retained_end
            ),
            (4, 0, 4, 8)
        );
        assert_eq!(bounds.timing_quality, TimingQuality::CallbackBoundary);
    }

    #[test]
    fn develop_cursor_rejects_stale_source_invalid_time_and_overflow_without_owners() {
        let mut coordinator = CaptureCoordinator::new(1_000, 1).unwrap();
        assert_eq!(
            coordinator.request_develop_at_cursor(11, 0.0, 0, 1),
            Err(DevelopCursorError::GenerationMismatch)
        );
        coordinator.bind_develop_generation(11).unwrap();
        assert_eq!(
            coordinator.request_develop_at_cursor(12, 0.0, 0, 1),
            Err(DevelopCursorError::GenerationMismatch)
        );
        assert_eq!(
            coordinator.request_develop_at_cursor(11, f64::NAN, 0, 1),
            Err(DevelopCursorError::InvalidTimestamp)
        );
        assert_eq!(
            coordinator.request_develop_at_cursor(11, 0.0, 0, 0),
            Err(DevelopCursorError::InvalidTarget)
        );
        assert_eq!(
            coordinator.request_develop_at_cursor(11, 0.0, u64::MAX, 1),
            Err(DevelopCursorError::Overflow)
        );
        let samples = [1.0, 2.0];
        coordinator
            .push_block(AudioBlock {
                sample_start: 0,
                data: &samples,
                callback_monotonic_seconds: 0.01,
                capture_delay_seconds: None,
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap();
        assert_eq!(
            coordinator.request_develop_at_cursor(11, 0.0, 1, 1),
            Err(DevelopCursorError::CursorBeforeProcessed {
                cursor: 1,
                processed: 2
            })
        );
        assert_eq!(coordinator.owner_count(), 0);
        assert_eq!(coordinator.next_sample(), 2);
    }

    #[test]
    fn develop_overlapping_owners_retry_the_same_seed_and_continue_at_the_seam() {
        let mut coordinator = CaptureCoordinator::new(1_000, 2).unwrap();
        coordinator.bind_develop_generation(11).unwrap();
        let mut ring = PretriggerRing::new(11, 1_000, 2, 64, 16, 4, 1_000_000).unwrap();
        assert!(feed_source(&mut coordinator, &mut ring, 0, 8).is_empty());
        assert!(feed_source(&mut coordinator, &mut ring, 8, 16).is_empty());
        let (first_plan, first_pin) = dev_pin(&mut ring, 1_004_500_000, 20);
        assert_eq!(first_plan.source_range(), 5..25);
        let first = coordinator
            .prepare_develop_history(&mut ring, &first_plan, first_pin, dev_bounds(&first_plan))
            .ok()
            .unwrap();
        assert_eq!(first.info().history_range(), 5..16);
        let first = first
            .prepare_seed(vec![1, 0].into_boxed_slice(), Arc::from(vec![0.0; 22]))
            .ok()
            .unwrap();
        let retained_allocation = Arc::clone(first.samples());
        let (first, reason) = match first.try_handoff(|_, _, _| Err::<(), _>("full")) {
            Err(value) => value,
            Ok(_) => panic!("full queue cannot commit the owner"),
        };
        assert_eq!(reason, "full");
        assert!(Arc::ptr_eq(first.samples(), &retained_allocation));
        let first = first
            .try_handoff(|info, channels, samples| {
                assert_eq!(info.history_range(), 5..16);
                assert_eq!(channels, [1, 0]);
                assert!(Arc::ptr_eq(samples, &retained_allocation));
                Ok::<_, ()>(())
            })
            .ok()
            .unwrap();
        let first_id = first.capture_id();
        assert_eq!(coordinator.snapshot(first_id).unwrap().retained_frames, 11);
        assert_eq!(coordinator.next_sample(), 16);
        assert_eq!(ring.pin_range(first_pin), Ok(5..16));

        let first_live = feed_source(&mut coordinator, &mut ring, 16, 20);
        assert_eq!(first_live.len(), 1);
        assert_eq!(
            (first_live[0].0, first_live[0].1, first_live[0].2),
            (first_id, 11, 15)
        );
        assert_eq!(first_live[0].3, stereo(16, 20));
        let (second_plan, second_pin) = dev_pin(&mut ring, 1_011_500_000, 16);
        assert_eq!(second_plan.source_range(), 12..28);
        let second = coordinator
            .prepare_develop_history(
                &mut ring,
                &second_plan,
                second_pin,
                dev_bounds(&second_plan),
            )
            .ok()
            .unwrap();
        assert_eq!(second.info().history_range(), 12..20);
        let second = second
            .prepare_seed(vec![0].into_boxed_slice(), Arc::from(vec![0.0; 8]))
            .ok()
            .unwrap();
        let second = second.try_handoff(|_, _, _| Ok::<_, ()>(())).ok().unwrap();
        let second_id = second.capture_id();
        assert_eq!(coordinator.snapshot(first_id).unwrap().retained_frames, 15);
        assert_eq!(coordinator.snapshot(second_id).unwrap().retained_frames, 8);
        let live = feed_source(&mut coordinator, &mut ring, 20, 28);
        assert_eq!(live.len(), 2);
        assert_eq!((live[0].0, live[0].1, live[0].2), (first_id, 15, 20));
        assert_eq!(live[0].3, stereo(20, 25));
        assert_eq!((live[1].0, live[1].1, live[1].2), (second_id, 8, 16));
        assert_eq!(live[1].3, stereo(20, 28));
        assert!(coordinator.snapshot(first_id).unwrap().complete);
        assert!(coordinator.snapshot(second_id).unwrap().complete);
        let mut first_projected = first.samples().to_vec();
        for raw in [&first_live[0].3, &live[0].3] {
            for frame in raw.chunks_exact(2) {
                first_projected.extend_from_slice(&[frame[1], frame[0]]);
            }
        }
        let expected_first: Vec<f32> = (5..25)
            .flat_map(|frame| [frame as f32 + 0.5, frame as f32])
            .collect();
        assert_eq!(first_projected, expected_first);
        let mut second_projected = second.samples().to_vec();
        second_projected.extend(live[1].3.chunks_exact(2).map(|frame| frame[0]));
        assert_eq!(
            second_projected,
            (12..28).map(|frame| frame as f32).collect::<Vec<_>>()
        );

        // Accepted seeds still own both the Arc and original pin. They may be
        // released only after this explicit recovery-cache acknowledgement.
        assert_eq!(ring.pin_range(first_pin), Ok(5..16));
        assert_eq!(ring.pin_range(second_pin), Ok(12..20));
        let first_recovery = Arc::clone(first.samples());
        let second_recovery = Arc::clone(second.samples());
        assert_eq!(
            ring.acknowledge_transfer(first_pin, TransferAcknowledgement::RecoveryCacheAccepted),
            Ok(true)
        );
        assert_eq!(
            ring.acknowledge_transfer(second_pin, TransferAcknowledgement::RecoveryCacheAccepted),
            Ok(true)
        );
        assert_eq!(first_recovery[0..2], [5.5, 5.0]);
        assert_eq!(second_recovery[0], 12.0);
    }

    #[test]
    fn develop_rejects_unbound_wrong_pin_and_ambiguous_candidates_without_mutation() {
        let mut coordinator = CaptureCoordinator::new(1_000, 2).unwrap();
        let mut ring = PretriggerRing::new(11, 1_000, 2, 32, 8, 4, 1_000_000).unwrap();
        feed_source(&mut coordinator, &mut ring, 0, 8);
        feed_source(&mut coordinator, &mut ring, 8, 16);
        let (plan, pin) = dev_pin(&mut ring, 1_004_500_000, 4);
        assert_eq!(
            coordinator
                .prepare_develop_history(&mut ring, &plan, pin, dev_bounds(&plan))
                .err(),
            Some(DevelopHistoryError::GenerationBinding)
        );
        // The source must be bound before any source data, not retroactively.
        assert_eq!(
            coordinator.bind_develop_generation(11),
            Err(DevelopHistoryError::GenerationBinding)
        );
        assert_eq!(ring.pin_range(pin), Ok(5..9));

        let mut wrong_source = CaptureCoordinator::new(1_000, 2).unwrap();
        wrong_source.bind_develop_generation(12).unwrap();
        let mut other_ring = PretriggerRing::new(11, 1_000, 2, 32, 8, 2, 1_000_000).unwrap();
        feed_source(&mut wrong_source, &mut other_ring, 0, 8);
        feed_source(&mut wrong_source, &mut other_ring, 8, 16);
        let (other_plan, other_pin) = dev_pin(&mut other_ring, 1_004_500_000, 4);
        assert_eq!(
            wrong_source
                .prepare_develop_history(
                    &mut other_ring,
                    &other_plan,
                    other_pin,
                    dev_bounds(&other_plan)
                )
                .err(),
            Some(DevelopHistoryError::SourceMismatch)
        );
        assert_eq!(wrong_source.owner_count(), 0);
        assert_eq!(other_ring.pin_range(other_pin), Ok(5..9));

        let mut coordinator = CaptureCoordinator::new(1_000, 2).unwrap();
        coordinator.bind_develop_generation(11).unwrap();
        let mut ring = PretriggerRing::new(11, 1_000, 2, 32, 8, 4, 1_000_000).unwrap();
        feed_source(&mut coordinator, &mut ring, 0, 8);
        feed_source(&mut coordinator, &mut ring, 8, 16);
        let (plan, pin) = dev_pin(&mut ring, 1_004_500_000, 4);
        let wrong = ring.pin(11, 6..9).unwrap();
        assert_eq!(
            coordinator
                .prepare_develop_history(&mut ring, &plan, wrong, dev_bounds(&plan))
                .err(),
            Some(DevelopHistoryError::PinRangeMismatch)
        );
        let (ambiguous, ambiguous_pin) = dev_pin(&mut ring, 1_004_000_000, 4);
        assert_eq!(
            coordinator
                .prepare_develop_history(
                    &mut ring,
                    &ambiguous,
                    ambiguous_pin,
                    dev_bounds(&ambiguous)
                )
                .err(),
            Some(DevelopHistoryError::AmbiguousCandidate)
        );
        assert_eq!(coordinator.owner_count(), 0);
        assert_eq!(coordinator.next_sample(), 16);
        assert_eq!(ring.pin_range(pin), Ok(5..9));
    }

    #[test]
    fn develop_seed_rejects_shared_allocation_and_admission_panic_faults_source() {
        let mut coordinator = CaptureCoordinator::new(1_000, 2).unwrap();
        coordinator.bind_develop_generation(11).unwrap();
        let mut ring = PretriggerRing::new(11, 1_000, 2, 32, 8, 2, 1_000_000).unwrap();
        feed_source(&mut coordinator, &mut ring, 0, 8);
        feed_source(&mut coordinator, &mut ring, 8, 16);
        let (plan, pin) = dev_pin(&mut ring, 1_004_500_000, 20);
        let handoff = coordinator
            .prepare_develop_history(&mut ring, &plan, pin, dev_bounds(&plan))
            .ok()
            .unwrap();
        let seed: Arc<[f32]> = Arc::from(vec![0.0; 11]);
        let alias = Arc::clone(&seed);
        let (handoff, channels, seed, reason) =
            match handoff.prepare_seed(vec![0].into_boxed_slice(), seed) {
                Err(value) => value,
                Ok(_) => panic!("shared allocation must not be changed"),
            };
        assert_eq!(reason, DevelopHistoryError::SeedNotUnique);
        drop(alias);
        let original_ptr = seed.as_ptr();
        let (handoff, _, seed, reason) =
            match handoff.prepare_seed(vec![2].into_boxed_slice(), seed) {
                Err(value) => value,
                Ok(_) => panic!("invalid source channel must be rejected"),
            };
        assert_eq!(reason, DevelopHistoryError::Pin(RingError::InvalidOutput));
        assert_eq!(seed.as_ptr(), original_ptr);
        assert!(seed.iter().all(|sample| *sample == 0.0));
        let ready = handoff.prepare_seed(channels, seed).ok().unwrap();
        let maybe_accepted = std::cell::RefCell::new(None);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = ready.try_handoff::<()>(|_, _, samples| {
                *maybe_accepted.borrow_mut() = Some(Arc::clone(samples));
                panic!("injected after possible queue acceptance");
            });
        }));
        assert!(outcome.is_err());
        assert_eq!(
            coordinator.fault(),
            Some(&CaptureError::HistoryHandoffUncertain)
        );
        assert_eq!(ring.pin_range(pin), Ok(5..16));
        assert_eq!(maybe_accepted.borrow().as_ref().unwrap()[0], 5.0);
    }

    #[test]
    fn fresh_source_rejects_existing_owners_and_fails_on_a_missing_first_frame() {
        let mut coordinator = CaptureCoordinator::new(1_000, 1).unwrap();
        let existing = coordinator.request(0.004, 0.0).unwrap();
        assert_eq!(
            coordinator.request_with_start(0.004, CaptureStart::FreshSource(0.0)),
            Err(CaptureError::SourceNotFresh),
        );
        coordinator.release(existing).unwrap();
        let id = coordinator
            .request_with_start(0.004, CaptureStart::FreshSource(0.0))
            .unwrap();
        let block = AudioBlock {
            sample_start: 1,
            data: &[0.0; 64],
            callback_monotonic_seconds: 0.1,
            capture_delay_seconds: None,
            capture_clock_verified: false,
            input_overflow: false,
        };
        assert_eq!(
            coordinator.push_block(block),
            Err(CaptureError::Gap {
                expected: 0,
                actual: 1
            })
        );
        let snapshot = coordinator.snapshot(id).unwrap();
        assert!(snapshot.bounds.is_none());
        assert!(!snapshot.complete);
        assert_eq!(snapshot.retained_frames, 0);
    }

    #[test]
    fn fresh_source_kind_comes_from_original_owner_even_before_bounds() {
        let mut fresh = CaptureCoordinator::new(1_000, 1).unwrap();
        let id = fresh
            .request_with_start(0.1, CaptureStart::FreshSource(0.0))
            .unwrap();
        assert!(fresh.snapshot(id).unwrap().bounds.is_none());
        assert_eq!(fresh.is_fresh_source_request(id), Ok(true));
        fresh
            .push_block(AudioBlock {
                sample_start: 0,
                data: &[0.0; 8],
                callback_monotonic_seconds: 0.1,
                capture_delay_seconds: None,
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap();
        assert_eq!(fresh.is_fresh_source_request(id), Ok(true));
        assert_eq!(
            fresh.is_fresh_source_request(id + 1),
            Err(CaptureError::UnknownCapture(id + 1))
        );

        let mut trigger = CaptureCoordinator::new(1_000, 1).unwrap();
        let triggered = trigger.request(0.1, 0.0).unwrap();
        assert!(trigger.snapshot(triggered).unwrap().bounds.is_none());
        assert_eq!(trigger.is_fresh_source_request(triggered), Ok(false));
    }

    fn bounds(attach: u64, warmup: u64, target: u64) -> CaptureBounds {
        CaptureBounds {
            requested_monotonic_seconds: 0.1,
            attach_sample: attach,
            attach_monotonic_seconds: 0.1,
            timing_quality: TimingQuality::UnverifiedCaptureClock,
            warmup_frames: warmup,
            target_frames: target,
            retained_start: attach + warmup,
            retained_end: attach + warmup + target,
        }
    }

    fn push<'a>(
        coordinator: &mut CaptureCoordinator,
        start: u64,
        data: &'a [f32],
        callback: f64,
    ) -> Vec<RetainedBlock<'a>> {
        coordinator
            .push_block(AudioBlock {
                sample_start: start,
                data,
                callback_monotonic_seconds: callback,
                capture_delay_seconds: Some(data.len() as f64 / 20.0),
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap()
    }

    #[test]
    fn rejected_atomic_handoff_retries_without_replaying_existing_owner() {
        let mut coordinator = CaptureCoordinator::new(20, 1).unwrap();
        let old = coordinator.request(2.0, 0.0).unwrap();
        let initial: Vec<f32> = (0..10).map(|n| n as f32).collect();
        let first = push(&mut coordinator, 0, &initial, 0.5);
        assert_eq!(
            (
                first[0].capture_id,
                first[0].sample_start,
                first[0].sample_end
            ),
            (old, 0, 9)
        );

        let handoff = coordinator
            .prepare_history_window(bounds(3, 1, 12))
            .unwrap();
        let info = handoff.info();
        assert_eq!((info.history_range(), info.cursor_at_prepare), (4..10, 10));
        let new_id = info.capture_id;
        let (handoff, error) = handoff
            .try_handoff(|plan| {
                assert_eq!(plan, info);
                Err::<(), _>("writer queue full; nothing accepted")
            })
            .unwrap_err();
        assert_eq!(error, "writer queue full; nothing accepted");
        let accepted = handoff
            .try_handoff(|plan| {
                assert_eq!(plan.history_frames(), 6);
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(accepted, new_id);
        assert_eq!(coordinator.next_sample(), 10);
        assert_eq!(coordinator.snapshot(old).unwrap().retained_frames, 9);
        assert_eq!(coordinator.snapshot(new_id).unwrap().retained_frames, 6);

        let next: Vec<f32> = (10..16).map(|n| n as f32).collect();
        let live = push(&mut coordinator, 10, &next, 0.8);
        assert_eq!(live.len(), 2);
        let old_slice = live.iter().find(|slice| slice.capture_id == old).unwrap();
        let new_slice = live
            .iter()
            .find(|slice| slice.capture_id == new_id)
            .unwrap();
        assert_eq!((old_slice.sample_start, old_slice.sample_end), (9, 15));
        assert_eq!((new_slice.sample_start, new_slice.sample_end), (6, 12));
        assert_eq!(new_slice.data, next.as_slice());
        assert!(coordinator.snapshot(new_id).unwrap().complete);
        assert!(!coordinator.snapshot(old).unwrap().complete);
    }

    #[test]
    fn abandoned_handoff_removes_only_reserved_owner() {
        let mut coordinator = CaptureCoordinator::new(20, 1).unwrap();
        let old = coordinator.request(1.0, 0.0).unwrap();
        push(&mut coordinator, 0, &[0.0; 10], 0.5);
        let handoff = coordinator
            .prepare_history_window(bounds(3, 1, 12))
            .unwrap();
        let new_id = handoff.info().capture_id;
        let (handoff, _) = handoff
            .try_handoff(|_| Err::<(), _>("not accepted"))
            .unwrap_err();
        drop(handoff);
        assert_eq!(coordinator.owner_count(), 1);
        assert_eq!(
            coordinator.snapshot(new_id),
            Err(CaptureError::UnknownCapture(new_id))
        );
        assert_eq!(coordinator.next_sample(), 10);
        let live = push(&mut coordinator, 10, &[1.0; 4], 0.7);
        assert_eq!(live.len(), 1);
        assert_eq!(
            (live[0].capture_id, live[0].sample_start, live[0].sample_end),
            (old, 9, 13)
        );
    }

    #[test]
    fn panic_during_handoff_faults_stream_when_admission_is_unknown() {
        let mut coordinator = CaptureCoordinator::new(20, 1).unwrap();
        push(&mut coordinator, 0, &[0.0; 10], 0.5);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let handoff = coordinator
                .prepare_history_window(bounds(3, 1, 12))
                .unwrap();
            let _ = handoff.try_handoff::<()>(|_| panic!("admission outcome unknown"));
        }));
        assert!(result.is_err());
        assert_eq!(
            coordinator.fault(),
            Some(&CaptureError::HistoryHandoffUncertain)
        );
        assert_eq!(coordinator.next_sample(), 10);
        assert_eq!(coordinator.owner_count(), 1);
        assert_eq!(
            coordinator.push_block(AudioBlock {
                sample_start: 10,
                data: &[1.0],
                callback_monotonic_seconds: 0.6,
                capture_delay_seconds: None,
                capture_clock_verified: false,
                input_overflow: false
            }),
            Err(CaptureError::StreamFaulted)
        );
    }

    #[test]
    fn all_history_or_unfinished_warmup_keep_exact_absolute_boundaries() {
        let mut complete = CaptureCoordinator::new(20, 1).unwrap();
        push(&mut complete, 0, &[0.0; 20], 1.0);
        let handoff = complete.prepare_history_window(bounds(2, 1, 4)).unwrap();
        assert_eq!(handoff.info().history_range(), 3..7);
        let id = handoff.try_handoff(|_| Ok::<_, ()>(())).unwrap();
        assert!(complete.snapshot(id).unwrap().complete);
        assert_eq!(complete.next_sample(), 20);

        let mut warmup = CaptureCoordinator::new(100, 1).unwrap();
        warmup
            .push_block(AudioBlock {
                sample_start: 0,
                data: &[0.0; 10],
                callback_monotonic_seconds: 0.1,
                capture_delay_seconds: Some(0.1),
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap();
        let handoff = warmup.prepare_history_window(bounds(9, 5, 4)).unwrap();
        assert_eq!(handoff.info().history_range(), 14..14);
        let id = handoff.try_handoff(|_| Ok::<_, ()>(())).unwrap();
        assert_eq!(warmup.snapshot(id).unwrap().retained_frames, 0);
        let data = [10.0, 11.0, 12.0, 13.0, 14.0, 15.0];
        let next = warmup
            .push_block(AudioBlock {
                sample_start: 10,
                data: &data,
                callback_monotonic_seconds: 0.16,
                capture_delay_seconds: Some(0.06),
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap();
        assert_eq!(
            (next[0].sample_start, next[0].sample_end, next[0].data),
            (0, 2, &data[4..])
        );
    }

    #[test]
    fn invalid_historical_bounds_are_rejected_before_reserving_owner() {
        let mut coordinator = CaptureCoordinator::new(20, 1).unwrap();
        push(&mut coordinator, 0, &[0.0; 10], 0.5);
        let base = bounds(3, 1, 12);
        let mut variants = vec![base; 7];
        variants[0].timing_quality = TimingQuality::EstimatedCaptureClock;
        variants[1].attach_sample = 11;
        variants[2].warmup_frames = 0;
        variants[3].retained_start += 1;
        variants[4].retained_end += 1;
        variants[5].target_frames = 0;
        variants[6].requested_monotonic_seconds = f64::NAN;
        for invalid in variants {
            assert!(matches!(
                coordinator.prepare_history_window(invalid),
                Err(CaptureError::InvalidHistoryBounds)
            ));
            assert_eq!(coordinator.owner_count(), 0);
            assert_eq!(coordinator.next_sample(), 10);
        }
    }

    #[test]
    fn live_plan_does_not_advance_any_owner_until_every_slice_is_retained() {
        let mut coordinator = CaptureCoordinator::new(20, 1).unwrap();
        let first = coordinator.request(1.0, 0.0).unwrap();
        let second = coordinator.request(1.0, 0.0).unwrap();
        let data = [0.0, 1.0, 2.0, 3.0, 4.0];
        let input = || AudioBlock {
            sample_start: 0,
            data: &data,
            callback_monotonic_seconds: 0.25,
            capture_delay_seconds: Some(0.25),
            capture_clock_verified: false,
            input_overflow: false,
        };
        {
            let plan = coordinator.prepare_block(input()).unwrap();
            assert_eq!(plan.retained().len(), 2);
            assert!(plan.bounds(first).is_some());
            assert!(plan.bounds(second).is_some());
            // An injected budget/queue failure drops an entirely uncommitted
            // plan: no owner slice was sent to any external writer.
        }
        assert_eq!(coordinator.next_sample(), 0);
        assert_eq!(coordinator.snapshot(first).unwrap().retained_frames, 0);
        assert_eq!(coordinator.snapshot(second).unwrap().retained_frames, 0);
        let plan = coordinator.prepare_block(input()).unwrap();
        let committed = plan.commit();
        assert_eq!(committed.len(), 2);
        assert_eq!(coordinator.next_sample(), 5);
        assert_eq!(coordinator.snapshot(first).unwrap().retained_frames, 4);
        assert_eq!(coordinator.snapshot(second).unwrap().retained_frames, 4);
    }
}

impl<'a> HistoryHandoff<'a> {
    pub fn info(&self) -> HistoryHandoffInfo {
        self.info
    }

    /// The closure must atomically admit the entire prefix to a bounded writer
    /// queue or recovery cache. `Err` must mean nothing was accepted; in that
    /// case the guard and error return to the caller for retry or abandonment.
    /// Once `Ok` is returned, the already-reserved owner is committed without
    /// allocating or executing fallible caller code in between. If the closure
    /// panics, admission is unknown and Drop faults the entire coordinator.
    pub fn try_handoff<E>(
        mut self,
        admit: impl FnOnce(HistoryHandoffInfo) -> Result<(), E>,
    ) -> Result<CaptureId, (Self, E)> {
        self.state = HandoffState::Transferring;
        if let Err(error) = admit(self.info) {
            self.state = HandoffState::Prepared;
            return Err((self, error));
        }
        let owner = self
            .coordinator
            .owners
            .get_mut(&self.info.capture_id)
            .expect("history owner is reserved for the lifetime of the guard");
        owner.retained_frames = self.info.history_frames();
        self.state = HandoffState::Committed;
        Ok(self.info.capture_id)
    }
}

impl Drop for HistoryHandoff<'_> {
    fn drop(&mut self) {
        match self.state {
            HandoffState::Prepared => {
                self.coordinator.owners.remove(&self.info.capture_id);
            }
            HandoffState::Transferring => {
                // A panic can occur after an external queue accepted data but
                // before it returned. Never continue or report a clean stream.
                self.coordinator.accepting = false;
                self.coordinator
                    .fault
                    .get_or_insert(CaptureError::HistoryHandoffUncertain);
            }
            HandoffState::Committed => {}
        }
    }
}

impl<'a> DevelopHistoryHandoff<'a> {
    pub fn info(&self) -> HistoryHandoffInfo {
        self.history.info()
    }

    pub fn prepare_seed(
        self,
        channels: Box<[usize]>,
        samples: Arc<[f32]>,
    ) -> Result<DevelopHistoryReady<'a>, (Self, Box<[usize]>, Arc<[f32]>, DevelopHistoryError)> {
        self.prepare_seed_with_policy(channels, CaptureFilterPolicy::disabled(), samples)
    }

    /// Project the complete pinned interval into a caller-preallocated unique
    /// Arc. The caller must charge that allocation to its global byte budget
    /// before calling; this function allocates no seed storage. Invalid channel
    /// maps and lengths leave the pin and output unchanged. A panic while
    /// copying faults the coordinator and keeps the original pin protected.
    pub fn prepare_seed_with_policy(
        mut self,
        channels: Box<[usize]>,
        policy: CaptureFilterPolicy,
        mut samples: Arc<[f32]>,
    ) -> Result<DevelopHistoryReady<'a>, (Self, Box<[usize]>, Arc<[f32]>, DevelopHistoryError)>
    {
        let Some(output) = Arc::get_mut(&mut samples) else {
            return Err((self, channels, samples, DevelopHistoryError::SeedNotUnique));
        };
        self.history.state = HandoffState::Transferring;
        let copied = self.ring.copy_projected_with_policy(self.pin, &channels, policy, output);
        self.history.state = HandoffState::Prepared;
        if let Err(error) = copied {
            return Err((self, channels, samples, DevelopHistoryError::Pin(error)));
        }
        Ok(DevelopHistoryReady {
            history: self.history,
            ring: self.ring,
            pin: self.pin,
            channels,
            samples,
        })
    }
}

impl<'a> DevelopHistoryReady<'a> {
    pub fn info(&self) -> HistoryHandoffInfo {
        self.history.info()
    }
    pub fn pin(&self) -> PinId {
        self.pin
    }
    pub fn channels(&self) -> &[usize] {
        &self.channels
    }
    pub fn samples(&self) -> &Arc<[f32]> {
        &self.samples
    }
    pub fn filter_unique_samples(&mut self, filter: impl FnOnce(&mut [f32])) -> bool {
        let Some(samples) = Arc::get_mut(&mut self.samples) else {
            return false;
        };
        filter(samples);
        true
    }

    /// The closure must atomically admit this whole exact Arc and channel
    /// order; Err means absolutely nothing was accepted. A retry receives the
    /// identical ticket and allocation and must not recopy/replay a prior
    /// acceptance. Panic leaves the pin protected and faults the coordinator.
    /// After success, the returned custody and ring pin remain held; queue
    /// admission by itself is not a durability or completion certificate.
    pub fn try_handoff<E>(
        self,
        admit: impl FnOnce(HistoryHandoffInfo, &[usize], &Arc<[f32]>) -> Result<(), E>,
    ) -> Result<AcceptedDevelopHistory, (Self, E)> {
        let Self {
            history,
            ring,
            pin,
            channels,
            samples,
        } = self;
        let info = history.info();
        match history.try_handoff(|info| admit(info, &channels, &samples)) {
            Ok(capture_id) => Ok(AcceptedDevelopHistory {
                info,
                capture_id,
                pin,
                channels,
                samples,
            }),
            Err((history, error)) => Err((
                Self {
                    history,
                    ring,
                    pin,
                    channels,
                    samples,
                },
                error,
            )),
        }
    }
}

impl Owner {
    fn snapshot(&self, id: CaptureId) -> CaptureSnapshot {
        CaptureSnapshot {
            id,
            bounds: self.bounds,
            retained_frames: self.retained_frames,
            target_frames: self.target_frames,
            frozen: self.frozen,
            complete: self.retained_frames >= self.target_frames,
        }
    }
}

/// Ownership, sequence validation, and session clipping for a shared stream.
#[derive(Debug)]
pub struct CaptureCoordinator {
    sample_rate: u32,
    channels: usize,
    develop_generation: Option<u64>,
    next_sample: u64,
    next_id: CaptureId,
    /// Conservative time through which input has already been consumed. Data
    /// before this watermark is no longer available for a newly added window.
    processed_through: Option<f64>,
    last_callback_time: Option<f64>,
    accepting: bool,
    fault: Option<CaptureError>,
    owners: BTreeMap<CaptureId, Owner>,
}

/// An uncommitted plan for all owners on one input block. Dropping it leaves
/// the cursor and owners unchanged. The caller must retain every projected
/// slice in bounded storage before committing; the exclusive borrow prevents
/// another block or new owner from interleaving with that decision.
#[must_use = "an input plan must be committed only after all owner slices are retained"]
pub struct PreparedBlock<'coordinator, 'data> {
    coordinator: &'coordinator mut CaptureCoordinator,
    updates: Vec<(CaptureId, CaptureBounds, u64)>,
    ranges: Vec<RetainedBlock<'data>>,
    sample_end: u64,
    callback_time: f64,
    processed_through: f64,
}

impl<'data> PreparedBlock<'_, 'data> {
    pub fn retained(&self) -> &[RetainedBlock<'data>] {
        &self.ranges
    }

    pub fn bounds(&self, id: CaptureId) -> Option<CaptureBounds> {
        self.updates
            .iter()
            .find(|(current, _, _)| *current == id)
            .map(|(_, bounds, _)| *bounds)
    }

    /// Infallible after preparation: no allocation or external callback is
    /// performed. Caller has already taken ownership of every retained slice.
    pub fn commit(self) -> Vec<RetainedBlock<'data>> {
        for (id, bounds, retained) in self.updates {
            let owner = self
                .coordinator
                .owners
                .get_mut(&id)
                .expect("planned owner is exclusively borrowed");
            owner.bounds = Some(bounds);
            owner.retained_frames = retained;
        }
        self.coordinator.next_sample = self.sample_end;
        self.coordinator.last_callback_time = Some(self.callback_time);
        self.coordinator.processed_through = Some(
            self.coordinator
                .processed_through
                .map_or(self.processed_through, |previous| {
                    previous.max(self.processed_through)
                }),
        );
        self.ranges
    }
}

impl CaptureCoordinator {
    pub fn new(sample_rate: u32, channels: usize) -> Result<Self, CaptureError> {
        if sample_rate == 0 {
            return Err(CaptureError::InvalidSampleRate);
        }
        if channels == 0 {
            return Err(CaptureError::InvalidChannelCount);
        }
        Ok(Self {
            sample_rate,
            channels,
            develop_generation: None,
            next_sample: 0,
            next_id: 1,
            processed_through: None,
            last_callback_time: None,
            accepting: true,
            fault: None,
            owners: BTreeMap::new(),
        })
    }

    /// Prepare one new absolute-frame window without replaying input to other
    /// owners or changing the shared cursor. The caller must first establish
    /// that every required historical frame is retained and pinned, belongs to
    /// this exact stream generation, and that the trigger candidate is valid.
    /// This method cannot verify source age, ownership or physical accuracy.
    ///
    /// Only `UnverifiedCaptureClock` is accepted here; numerical QPC mapping is
    /// not independent evidence that a physical trigger was accurately timed.
    pub fn prepare_history_window(
        &mut self,
        bounds: CaptureBounds,
    ) -> Result<HistoryHandoff<'_>, CaptureError> {
        let warmup = frames_for_duration(self.sample_rate, SESSION_WARMUP_SECONDS)?;
        self.prepare_history_with_warmup(bounds, warmup, TimingQuality::UnverifiedCaptureClock)
    }

    fn prepare_history_with_warmup(
        &mut self,
        bounds: CaptureBounds,
        warmup: u64,
        required_quality: TimingQuality,
    ) -> Result<HistoryHandoff<'_>, CaptureError> {
        if self.fault.is_some() {
            return Err(CaptureError::StreamFaulted);
        }
        if !self.accepting {
            return Err(CaptureError::NotAccepting);
        }
        if !bounds.requested_monotonic_seconds.is_finite()
            || !bounds.attach_monotonic_seconds.is_finite()
            || bounds.requested_monotonic_seconds < 0.0
            || bounds.attach_monotonic_seconds < 0.0
            || bounds.timing_quality != required_quality
            || bounds.target_frames == 0
            || bounds.warmup_frames != warmup
            || bounds.attach_sample > self.next_sample
            || bounds.attach_sample.checked_add(warmup) != Some(bounds.retained_start)
            || bounds.retained_start.checked_add(bounds.target_frames) != Some(bounds.retained_end)
        {
            return Err(CaptureError::InvalidHistoryBounds);
        }
        let history_end = bounds
            .retained_end
            .min(self.next_sample)
            .max(bounds.retained_start);
        let id = self.next_id;
        let next_id = id.checked_add(1).ok_or(CaptureError::SampleIndexOverflow)?;
        self.owners.insert(
            id,
            Owner {
                start: CaptureStart::Trigger(bounds.requested_monotonic_seconds),
                warmup_frames: bounds.warmup_frames,
                target_frames: bounds.target_frames,
                bounds: Some(bounds),
                retained_frames: 0,
                frozen: false,
            },
        );
        self.next_id = next_id;
        let info = HistoryHandoffInfo {
            capture_id: id,
            bounds,
            history_start: bounds.retained_start,
            history_end,
            cursor_at_prepare: self.next_sample,
        };
        Ok(HistoryHandoff {
            coordinator: self,
            info,
            state: HandoffState::Prepared,
        })
    }

    /// Bind a freshly created coordinator to exactly one physical stream
    /// generation before any input or owner. The caller must obtain a
    /// non-reused generation from its durable source owner across restarts.
    pub fn bind_develop_generation(&mut self, generation: u64) -> Result<(), DevelopHistoryError> {
        if generation == 0
            || self.develop_generation.is_some()
            || self.next_sample != 0
            || self.processed_through.is_some()
            || !self.owners.is_empty()
            || !self.accepting
            || self.fault.is_some()
        {
            return Err(DevelopHistoryError::GenerationBinding);
        }
        self.develop_generation = Some(generation);
        Ok(())
    }

    /// Register a zero-warmup live window at an exact source-frame boundary.
    /// The source owner must provide a boundary actually published by this
    /// generation's input queue and serialize the request with block planning.
    /// A future boundary is allowed while already-published packets wait in
    /// that queue; those earlier frames do not belong to the new window.
    ///
    /// This returns frame geometry only. CaptureSnapshot.bounds stays None
    /// until the first block containing source_start supplies a real callback
    /// observation. The requested time is not treated as physical precision.
    pub fn request_develop_at_cursor(
        &mut self,
        generation: u64,
        requested_monotonic_seconds: f64,
        source_start: u64,
        target_frames: u64,
    ) -> Result<DevelopCursorWindow, DevelopCursorError> {
        if self.fault.is_some() {
            return Err(DevelopCursorError::Coordinator(CaptureError::StreamFaulted));
        }
        if !self.accepting {
            return Err(DevelopCursorError::Coordinator(CaptureError::NotAccepting));
        }
        if generation == 0 || self.develop_generation != Some(generation) {
            return Err(DevelopCursorError::GenerationMismatch);
        }
        if !requested_monotonic_seconds.is_finite() || requested_monotonic_seconds < 0.0 {
            return Err(DevelopCursorError::InvalidTimestamp);
        }
        if target_frames == 0 {
            return Err(DevelopCursorError::InvalidTarget);
        }
        if source_start < self.next_sample {
            return Err(DevelopCursorError::CursorBeforeProcessed {
                cursor: source_start,
                processed: self.next_sample,
            });
        }
        let source_end = source_start
            .checked_add(target_frames)
            .ok_or(DevelopCursorError::Overflow)?;
        let capture_id = self.next_id;
        let next_id = capture_id
            .checked_add(1)
            .ok_or(DevelopCursorError::Overflow)?;
        self.owners.insert(
            capture_id,
            Owner {
                start: CaptureStart::DevelopCursor {
                    requested_at: requested_monotonic_seconds,
                    sample_start: source_start,
                },
                warmup_frames: 0,
                target_frames,
                bounds: None,
                retained_frames: 0,
                frozen: false,
            },
        );
        self.next_id = next_id;
        Ok(DevelopCursorWindow {
            capture_id,
            generation,
            requested_monotonic_seconds,
            source_start,
            source_end,
        })
    }

    /// Validate a develop zero-warmup historical seed against the same
    /// generation-bound ring and current absolute source cursor. The owner
    /// must feed both objects the same original source blocks: equal counters
    /// alone do not prove their sample contents match. The ring and coordinator
    /// remain exclusively borrowed through admission, so no live input can
    /// cross the history seam while the atomic transfer is pending.
    ///
    /// Only a unique candidate under the caller's stated model is accepted.
    /// No physical trigger accuracy is established. Empty-history/future
    /// fences require a separate API and are deliberately rejected here.
    pub fn prepare_develop_history<'a>(
        &'a mut self,
        ring: &'a mut PretriggerRing,
        coverage: &DevelopCandidateCoverage,
        pin: PinId,
        bounds: CaptureBounds,
    ) -> Result<DevelopHistoryHandoff<'a>, DevelopHistoryError> {
        if self.fault.is_some() {
            return Err(DevelopHistoryError::Coordinator(
                CaptureError::StreamFaulted,
            ));
        }
        if !self.accepting {
            return Err(DevelopHistoryError::Coordinator(CaptureError::NotAccepting));
        }
        let Some(generation) = self.develop_generation else {
            return Err(DevelopHistoryError::GenerationBinding);
        };
        let candidates = coverage.candidates();
        if ring.generation() != generation
            || candidates.trigger.generation != generation
            || ring.sample_rate() != self.sample_rate
            || ring.channels() != self.channels
            || ring
                .retained_range()
                .is_none_or(|range| range.end != self.next_sample)
        {
            return Err(DevelopHistoryError::SourceMismatch);
        }
        if coverage.kind() != DevelopCoverageKind::UniqueWindow {
            return Err(DevelopHistoryError::AmbiguousCandidate);
        }
        let actual = retained_candidates(
            ring,
            candidates.trigger,
            candidates.assumed_errors,
            candidates.max_adjacent_error_ns,
        )
        .map_err(DevelopHistoryError::Candidate)?;
        if actual != candidates {
            return Err(DevelopHistoryError::CandidateMismatch);
        }
        let range = coverage.source_range();
        if bounds.warmup_frames != 0
            || bounds.attach_sample != range.start
            || bounds.retained_start != range.start
            || bounds.retained_end != range.end
            || bounds.target_frames != coverage.target_frames()
        {
            return Err(DevelopHistoryError::Coordinator(
                CaptureError::InvalidHistoryBounds,
            ));
        }
        let history_end = range.end.min(self.next_sample);
        if range.start >= history_end {
            return Err(DevelopHistoryError::EmptyHistoryUnsupported);
        }
        let pinned = ring.pin_range(pin).map_err(DevelopHistoryError::Pin)?;
        if pinned != (range.start..history_end) {
            return Err(DevelopHistoryError::PinRangeMismatch);
        }
        let history = self
            .prepare_history_with_warmup(bounds, 0, TimingQuality::UnverifiedCaptureClock)
            .map_err(DevelopHistoryError::Coordinator)?;
        Ok(DevelopHistoryHandoff { history, ring, pin })
    }

    /// Bind an already-published software cursor to a complete pinned history
    /// prefix and subsequent live frames. The caller must authenticate the
    /// original non-reused source instance and observer ticket before calling.
    /// The supplied seconds describe host observation only, not sample time.
    pub fn prepare_develop_cursor_history<'a>(
        &'a mut self,
        ring: &'a mut PretriggerRing,
        generation: u64,
        observed_monotonic_seconds: f64,
        source_start: u64,
        target_frames: u64,
        pin: PinId,
    ) -> Result<DevelopHistoryHandoff<'a>, DevelopHistoryError> {
        if self.fault.is_some() {
            return Err(DevelopHistoryError::Coordinator(
                CaptureError::StreamFaulted,
            ));
        }
        if !self.accepting {
            return Err(DevelopHistoryError::Coordinator(CaptureError::NotAccepting));
        }
        if generation == 0
            || self.develop_generation != Some(generation)
            || ring.generation() != generation
            || ring.sample_rate() != self.sample_rate
            || ring.channels() != self.channels
            || ring
                .retained_range()
                .is_none_or(|range| range.end != self.next_sample)
        {
            return Err(DevelopHistoryError::SourceMismatch);
        }
        if let Some(fault) = ring.fault() {
            return Err(DevelopHistoryError::Pin(RingError::Faulted(fault)));
        }
        if source_start >= self.next_sample {
            return Err(DevelopHistoryError::EmptyHistoryUnsupported);
        }
        let source_end =
            source_start
                .checked_add(target_frames)
                .ok_or(DevelopHistoryError::Coordinator(
                    CaptureError::SampleIndexOverflow,
                ))?;
        let history_end = source_end.min(self.next_sample);
        let pinned = ring.pin_range(pin).map_err(DevelopHistoryError::Pin)?;
        if pinned != (source_start..history_end) {
            return Err(DevelopHistoryError::PinRangeMismatch);
        }
        let bounds = CaptureBounds {
            requested_monotonic_seconds: observed_monotonic_seconds,
            attach_sample: source_start,
            // Explicitly a host observation, not the sample's capture time.
            attach_monotonic_seconds: observed_monotonic_seconds,
            timing_quality: TimingQuality::PublishedCursorObservation,
            warmup_frames: 0,
            target_frames,
            retained_start: source_start,
            retained_end: source_end,
        };
        let history = self
            .prepare_history_with_warmup(bounds, 0, TimingQuality::PublishedCursorObservation)
            .map_err(DevelopHistoryError::Coordinator)?;
        Ok(DevelopHistoryHandoff { history, ring, pin })
    }

    /// Register a session at the supplied monotonic timestamp. Timestamp and
    /// callback times must come from the same monotonic clock.
    pub fn request(
        &mut self,
        duration_seconds: f64,
        requested_at: f64,
    ) -> Result<CaptureId, CaptureError> {
        self.request_with_start(duration_seconds, CaptureStart::Trigger(requested_at))
    }

    pub(crate) fn request_with_start(
        &mut self,
        duration_seconds: f64,
        start: CaptureStart,
    ) -> Result<CaptureId, CaptureError> {
        if self.fault.is_some() {
            return Err(CaptureError::StreamFaulted);
        }
        if !self.accepting {
            return Err(CaptureError::NotAccepting);
        }
        let requested_at = start.requested_at();
        if !requested_at.is_finite() {
            return Err(CaptureError::InvalidTimestamp);
        }
        if matches!(start, CaptureStart::FreshSource(_)) {
            if self.next_sample != 0 || self.processed_through.is_some() || !self.owners.is_empty()
            {
                return Err(CaptureError::SourceNotFresh);
            }
        } else if let Some(processed_through) = self.processed_through {
            if requested_at < processed_through {
                return Err(CaptureError::TriggerTooLate {
                    requested_at,
                    processed_through,
                });
            }
        }
        let target_frames = frames_for_duration(self.sample_rate, duration_seconds)?;
        let warmup_frames = frames_for_duration(self.sample_rate, SESSION_WARMUP_SECONDS)?;
        if matches!(start, CaptureStart::FreshSource(_))
            && warmup_frames.checked_add(target_frames).is_none()
        {
            return Err(CaptureError::SampleIndexOverflow);
        }
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or(CaptureError::SampleIndexOverflow)?;
        self.owners.insert(
            id,
            Owner {
                start,
                warmup_frames,
                target_frames,
                bounds: None,
                retained_frames: 0,
                frozen: false,
            },
        );
        Ok(id)
    }

    /// Process one contiguous input block. Overflow or malformed/missing blocks
    /// fault the stream, and no later data can be mistaken for a complete run.
    pub fn push_block<'a>(
        &mut self,
        block: AudioBlock<'a>,
    ) -> Result<Vec<RetainedBlock<'a>>, CaptureError> {
        Ok(self.prepare_block(block)?.commit())
    }

    /// Validate and plan an input block without advancing any owner or the
    /// shared cursor. Dropping a successful plan is safe only when no slices
    /// were externally accepted. Source-invalid blocks still latch a fault.
    pub fn prepare_block<'coordinator, 'data>(
        &'coordinator mut self,
        block: AudioBlock<'data>,
    ) -> Result<PreparedBlock<'coordinator, 'data>, CaptureError> {
        self.prepare_block_with_filtered(block, None)
    }

    pub(crate) fn prepare_block_with_filtered<'coordinator, 'data>(
        &'coordinator mut self,
        block: AudioBlock<'data>,
        filtered: Option<&'data [f32]>,
    ) -> Result<PreparedBlock<'coordinator, 'data>, CaptureError> {
        if self.fault.is_some() {
            return Err(CaptureError::StreamFaulted);
        }
        if block.input_overflow {
            return self.fail(CaptureError::InputOverflow);
        }
        if !block.callback_monotonic_seconds.is_finite() {
            return self.fail(CaptureError::InvalidTimestamp);
        }
        if self
            .last_callback_time
            .is_some_and(|last| block.callback_monotonic_seconds < last)
        {
            return self.fail(CaptureError::InvalidTimestamp);
        }
        if block.data.is_empty() || block.data.len() % self.channels != 0 {
            return self.fail(CaptureError::InvalidBlock);
        }
        if block.sample_start != self.next_sample {
            return self.fail(CaptureError::Gap {
                expected: self.next_sample,
                actual: block.sample_start,
            });
        }
        let frame_count = (block.data.len() / self.channels) as u64;
        let Some(sample_end) = block.sample_start.checked_add(frame_count) else {
            return self.fail(CaptureError::SampleIndexOverflow);
        };
        let span = self.monotonic_span(&block, frame_count);
        // Plan every update first, so an error cannot deliver data to some
        // sessions while leaving the shared input cursor uncommitted.
        let mut updates = Vec::new();
        let mut ranges = Vec::new();
        updates
            .try_reserve_exact(self.owners.len())
            .map_err(|_| CaptureError::ResourceExhausted)?;
        ranges
            .try_reserve_exact(self.owners.len())
            .map_err(|_| CaptureError::ResourceExhausted)?;
        for (&id, owner) in &self.owners {
            if owner.frozen
                || (owner.bounds.is_some() && owner.retained_frames >= owner.target_frames)
            {
                continue;
            }
            let bounds = match owner.bounds {
                Some(bounds) => Some(bounds),
                None => match self.resolve(owner, &block, sample_end, span) {
                    Ok(bounds) => bounds,
                    Err(error) => return self.fail(error),
                },
            };
            let Some(bounds) = bounds else { continue };
            let Some(expected) = bounds.retained_start.checked_add(owner.retained_frames) else {
                return self.fail(CaptureError::SampleIndexOverflow);
            };
            if sample_end <= expected {
                updates.push((id, bounds, owner.retained_frames));
                continue;
            }
            if block.sample_start > expected {
                return self.fail(CaptureError::Gap {
                    expected,
                    actual: block.sample_start,
                });
            }
            let accepted_end = sample_end.min(bounds.retained_end);
            if accepted_end <= expected {
                updates.push((id, bounds, owner.retained_frames));
                continue;
            }
            let new_retained = accepted_end - bounds.retained_start;
            let start = (expected - block.sample_start) as usize * self.channels;
            let end = (accepted_end - block.sample_start) as usize * self.channels;
            ranges.push(RetainedBlock {
                capture_id: id,
                sample_start: owner.retained_frames,
                sample_end: new_retained,
                data: &block.data[start..end],
                filtered: filtered.map(|samples| &samples[start..end]),
            });
            updates.push((id, bounds, new_retained));
        }
        // When a capture timestamp is unavailable, the callback time is the
        // safe boundary. An ADC end later than that is also treated as already
        // consumed; rejecting a request is safer than shifting its trigger.
        let through = span.map_or(block.callback_monotonic_seconds, |(_, end)| {
            end.max(block.callback_monotonic_seconds)
        });
        Ok(PreparedBlock {
            coordinator: self,
            updates,
            ranges,
            sample_end,
            callback_time: block.callback_monotonic_seconds,
            processed_through: through,
        })
    }

    fn monotonic_span(&self, block: &AudioBlock<'_>, frames: u64) -> Option<(f64, f64)> {
        let delay = block.capture_delay_seconds?;
        if !delay.is_finite() || delay < 0.0 {
            return None;
        }
        let start = block.callback_monotonic_seconds - delay;
        let end = start + (frames as f64 / f64::from(self.sample_rate));
        // A block cannot have been delivered materially before its final
        // sample was captured. Permit one frame of rounding; otherwise use the
        // explicitly degraded callback-boundary mode rather than trusting it.
        if start.is_finite()
            && end.is_finite()
            && end <= block.callback_monotonic_seconds + 1.0 / f64::from(self.sample_rate)
        {
            Some((start, end))
        } else {
            None
        }
    }

    fn resolve(
        &self,
        owner: &Owner,
        block: &AudioBlock<'_>,
        sample_end: u64,
        span: Option<(f64, f64)>,
    ) -> Result<Option<CaptureBounds>, CaptureError> {
        let requested_at = owner.start.requested_at();
        let (attach_sample, attach_time, timing_quality) = if let CaptureStart::DevelopCursor {
            sample_start,
            ..
        } = owner.start
        {
            if sample_end <= sample_start {
                return Ok(None);
            }
            if block.sample_start > sample_start {
                return Err(CaptureError::Gap {
                    expected: sample_start,
                    actual: block.sample_start,
                });
            }
            if block.callback_monotonic_seconds < 0.0 {
                return Err(CaptureError::InvalidTimestamp);
            }
            let inferred = span
                .map(|(start, _)| {
                    start + (sample_start - block.sample_start) as f64 / f64::from(self.sample_rate)
                })
                .filter(|value| value.is_finite() && *value >= 0.0);
            match inferred {
                Some(time) => (sample_start, time, TimingQuality::UnverifiedCaptureClock),
                None => (
                    sample_start,
                    block.callback_monotonic_seconds,
                    TimingQuality::CallbackBoundary,
                ),
            }
        } else if matches!(owner.start, CaptureStart::FreshSource(_)) {
            // Registration fixed the sample window before the source started.
            // The first callback contributes only the observed delivery time.
            debug_assert_eq!(block.sample_start, 0);
            (
                0,
                block.callback_monotonic_seconds,
                TimingQuality::FreshSourceStart,
            )
        } else if let Some((start, end)) = span {
            if requested_at > end {
                return Ok(None);
            }
            let offset = ((requested_at - start) * f64::from(self.sample_rate))
                .ceil()
                .max(0.0)
                .min((sample_end - block.sample_start) as f64) as u64;
            (
                block.sample_start + offset,
                start + offset as f64 / f64::from(self.sample_rate),
                if requested_at < start {
                    TimingQuality::EstimatedLateStart
                } else if block.capture_clock_verified {
                    TimingQuality::EstimatedCaptureClock
                } else {
                    TimingQuality::UnverifiedCaptureClock
                },
            )
        } else {
            // Without an ADC span the callback may precede registration: only
            // use a subsequent full block boundary as a safe attach point.
            if requested_at >= block.callback_monotonic_seconds {
                return Ok(None);
            }
            (
                sample_end,
                block.callback_monotonic_seconds,
                TimingQuality::CallbackBoundary,
            )
        };
        let retained_start = attach_sample
            .checked_add(owner.warmup_frames)
            .ok_or(CaptureError::SampleIndexOverflow)?;
        let retained_end = retained_start
            .checked_add(owner.target_frames)
            .ok_or(CaptureError::SampleIndexOverflow)?;
        Ok(Some(CaptureBounds {
            requested_monotonic_seconds: requested_at,
            attach_sample,
            attach_monotonic_seconds: attach_time,
            timing_quality,
            warmup_frames: owner.warmup_frames,
            target_frames: owner.target_frames,
            retained_start,
            retained_end,
        }))
    }

    fn fail<T>(&mut self, error: CaptureError) -> Result<T, CaptureError> {
        self.accepting = false;
        self.fault = Some(error.clone());
        Err(error)
    }

    pub fn snapshot(&self, id: CaptureId) -> Result<CaptureSnapshot, CaptureError> {
        self.owners
            .get(&id)
            .map(|owner| owner.snapshot(id))
            .ok_or(CaptureError::UnknownCapture(id))
    }

    pub fn request_spec(&self, id: CaptureId) -> Result<CaptureRequestSpec, CaptureError> {
        self.owners
            .get(&id)
            .map(|owner| CaptureRequestSpec {
                requested_monotonic_seconds: owner.start.requested_at(),
                warmup_frames: owner.warmup_frames,
                target_frames: owner.target_frames,
            })
            .ok_or(CaptureError::UnknownCapture(id))
    }

    /// Inspect the original registration kind, including before the first
    /// source block has resolved any bounds. This does not create timing or
    /// certify physical trigger accuracy.
    #[cfg(any(windows, test))]
    pub(crate) fn is_fresh_source_request(&self, id: CaptureId) -> Result<bool, CaptureError> {
        self.owners
            .get(&id)
            .map(|owner| matches!(owner.start, CaptureStart::FreshSource(_)))
            .ok_or(CaptureError::UnknownCapture(id))
    }

    /// Freeze and return the exact prefix acknowledged to the consumer.
    pub fn freeze(&mut self, id: CaptureId) -> Result<CaptureSnapshot, CaptureError> {
        let owner = self
            .owners
            .get_mut(&id)
            .ok_or(CaptureError::UnknownCapture(id))?;
        owner.frozen = true;
        Ok(owner.snapshot(id))
    }

    pub fn release(&mut self, id: CaptureId) -> Result<CaptureSnapshot, CaptureError> {
        self.owners
            .remove(&id)
            .map(|owner| owner.snapshot(id))
            .ok_or(CaptureError::UnknownCapture(id))
    }

    pub fn close_requests(&mut self) {
        self.accepting = false;
    }
    pub fn owner_count(&self) -> usize {
        self.owners.len()
    }
    pub fn next_sample(&self) -> u64 {
        self.next_sample
    }
    pub fn fault(&self) -> Option<&CaptureError> {
        self.fault.as_ref()
    }
}
