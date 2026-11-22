//! Integer-only alignment of a Windows trigger timestamp with one WASAPI block.
//!
//! This module is deliberately independent of the capture worker and ASIO.
//! WASAPI's reported packet timestamp and Windows QPC share a clock domain;
//! this avoids estimating that relationship using a later callback `Instant`.
//! It does not prove when an external PLC, microphone, or ADC physically acted.
//! In particular, driver timing error and trigger-delivery latency are unknown
//! unless independently measured. Never treat this calculation as an automatic
//! authorization to declare hardware trigger accuracy or recording success.

use std::fmt;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const NANOS_PER_WASAPI_UNIT: i128 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlignmentError {
    InvalidFrequency,
    InvalidTrigger,
    InvalidSampleRate,
    InvalidPacketTimestamp,
    EmptyPacket,
    ArithmeticOverflow,
    System(String),
}

impl fmt::Display for AlignmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFrequency => write!(f, "QPC frequency must be positive"),
            Self::InvalidTrigger => write!(f, "QPC trigger tick must be non-negative"),
            Self::InvalidSampleRate => write!(f, "sample rate must be positive"),
            Self::InvalidPacketTimestamp => {
                write!(f, "WASAPI packet timestamp is not on the 100 ns grid")
            }
            Self::EmptyPacket => write!(f, "audio packet must contain at least one frame"),
            Self::ArithmeticOverflow => write!(f, "QPC/sample conversion overflow"),
            Self::System(message) => write!(f, "QPC system error: {message}"),
        }
    }
}
impl std::error::Error for AlignmentError {}

/// Raw QPC counter and the fixed QPC frequency of the same Windows boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerQpc {
    ticks: i64,
    frequency_hz: i64,
}

impl TriggerQpc {
    pub fn new(ticks: i64, frequency_hz: i64) -> Result<Self, AlignmentError> {
        if frequency_hz <= 0 {
            return Err(AlignmentError::InvalidFrequency);
        }
        if ticks < 0 {
            return Err(AlignmentError::InvalidTrigger);
        }
        Ok(Self {
            ticks,
            frequency_hz,
        })
    }
    pub fn ticks(self) -> i64 {
        self.ticks
    }
    pub fn frequency_hz(self) -> i64 {
        self.frequency_hz
    }
}

/// Additional *assumed*, independently established maximum timing errors.
/// This is caller-supplied evidence, not a guarantee supplied by QPC or CPAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssumedErrorBounds {
    /// Timing error between the physical trigger and the software QPC read.
    pub trigger_ns: u64,
    /// Timing error between the physical audio sample and reported packet time.
    pub capture_ns: u64,
}

/// Whether the trigger interval is wholly outside the packet or may intersect
/// it. `AfterPacket` includes a trigger at the exclusive packet end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketRelation {
    BeforePacket,
    MayIntersect,
    AfterPacket,
}

/// Inclusive candidate offsets for the first frame at or after the trigger.
/// Offset `frame_count` denotes the next packet boundary. A clamped offset at
/// either boundary is not evidence that earlier/later audio can be discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBoundaryRange {
    pub earliest_offset: u64,
    pub latest_offset: u64,
    pub may_precede_packet: bool,
    pub may_reach_next_packet: bool,
    pub relation: PacketRelation,
}

impl FrameBoundaryRange {
    /// A unique offset under the assumptions used for this range only. This
    /// does not certify real-world timing or permit an automatic pass decision.
    pub fn unique_in_packet(self, frame_count: u64) -> Option<u64> {
        if !self.may_precede_packet
            && !self.may_reach_next_packet
            && self.earliest_offset == self.latest_offset
            && self.earliest_offset < frame_count
        {
            Some(self.earliest_offset)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketAlignment {
    /// Includes ±100 ns packet conversion and ±1 QPC tick for cross-thread
    /// ordering. Excludes every unknown source/driver/physical timing error.
    pub qpc_quantization_only: FrameBoundaryRange,
    /// None if physical/driver and trigger-delivery errors were not bounded.
    /// Some is conditional on the caller's supplied bounds being valid.
    pub with_assumed_errors: Option<FrameBoundaryRange>,
}

/// Convert CPAL's WASAPI `timestamp().capture.as_nanos()` back to GetBuffer's
/// 100 ns units, without truncation. The caller must separately verify that
/// the timestamp actually came from the WASAPI backend, not another host.
pub fn wasapi_qpc_100ns_from_nanos(nanos: u128) -> Result<u64, AlignmentError> {
    if nanos % NANOS_PER_WASAPI_UNIT as u128 != 0 {
        return Err(AlignmentError::InvalidPacketTimestamp);
    }
    u64::try_from(nanos / NANOS_PER_WASAPI_UNIT as u128)
        .map_err(|_| AlignmentError::ArithmeticOverflow)
}

/// Align a software trigger to the reported first-frame time of a WASAPI
/// packet. `packet_qpc_100ns` is GetBuffer's `pu64QPCPosition`, not raw QPC
/// ticks; `frame_count` is interleaved frames, not individual channel samples.
///
/// The first range reflects only the timestamp conversion granularity and
/// cross-thread QPC ordering ambiguity. Callers must preserve the whole
/// candidate range and separately handle a trigger that may precede/follow the
/// packet. If additional error bounds are unknown, physical alignment remains
/// unbounded and `with_assumed_errors` is None.
pub fn align_wasapi_packet(
    trigger: TriggerQpc,
    packet_qpc_100ns: u64,
    frame_count: u64,
    sample_rate: u32,
    assumed_errors: Option<AssumedErrorBounds>,
) -> Result<PacketAlignment, AlignmentError> {
    if trigger.frequency_hz <= 0 {
        return Err(AlignmentError::InvalidFrequency);
    }
    if trigger.ticks < 0 {
        return Err(AlignmentError::InvalidTrigger);
    }
    if sample_rate == 0 {
        return Err(AlignmentError::InvalidSampleRate);
    }
    if frame_count == 0 {
        return Err(AlignmentError::EmptyPacket);
    }
    let frequency = i128::from(trigger.frequency_hz);
    let denominator = frequency
        .checked_mul(NANOS_PER_SECOND)
        .ok_or(AlignmentError::ArithmeticOverflow)?;
    let trigger_time = i128::from(trigger.ticks)
        .checked_mul(NANOS_PER_SECOND)
        .ok_or(AlignmentError::ArithmeticOverflow)?;
    let capture_time = i128::from(packet_qpc_100ns)
        .checked_mul(NANOS_PER_WASAPI_UNIT)
        .and_then(|value| value.checked_mul(frequency))
        .ok_or(AlignmentError::ArithmeticOverflow)?;
    let difference = trigger_time
        .checked_sub(capture_time)
        .ok_or(AlignmentError::ArithmeticOverflow)?;
    // Conservative conversion allowance: one 100 ns packet unit and one QPC
    // tick for ordering comparisons made across different threads.
    let basic_uncertainty = frequency
        .checked_mul(NANOS_PER_WASAPI_UNIT)
        .and_then(|value| value.checked_add(NANOS_PER_SECOND))
        .ok_or(AlignmentError::ArithmeticOverflow)?;
    let qpc_quantization_only = boundary_range(
        difference,
        basic_uncertainty,
        denominator,
        frame_count,
        sample_rate,
    )?;
    let with_assumed_errors = match assumed_errors {
        None => None,
        Some(bounds) => {
            let extra_ns = u128::from(bounds.trigger_ns) + u128::from(bounds.capture_ns);
            let extra_ns =
                i128::try_from(extra_ns).map_err(|_| AlignmentError::ArithmeticOverflow)?;
            let uncertainty = extra_ns
                .checked_mul(frequency)
                .and_then(|value| value.checked_add(basic_uncertainty))
                .ok_or(AlignmentError::ArithmeticOverflow)?;
            Some(boundary_range(
                difference,
                uncertainty,
                denominator,
                frame_count,
                sample_rate,
            )?)
        }
    };
    Ok(PacketAlignment {
        qpc_quantization_only,
        with_assumed_errors,
    })
}

fn boundary_range(
    difference: i128,
    uncertainty: i128,
    denominator: i128,
    frames: u64,
    sample_rate: u32,
) -> Result<FrameBoundaryRange, AlignmentError> {
    let low = difference
        .checked_sub(uncertainty)
        .and_then(|v| v.checked_mul(i128::from(sample_rate)))
        .ok_or(AlignmentError::ArithmeticOverflow)?;
    let high = difference
        .checked_add(uncertainty)
        .and_then(|v| v.checked_mul(i128::from(sample_rate)))
        .ok_or(AlignmentError::ArithmeticOverflow)?;
    let packet_end = i128::from(frames)
        .checked_mul(denominator)
        .ok_or(AlignmentError::ArithmeticOverflow)?;
    let relation = if high < 0 {
        PacketRelation::BeforePacket
    } else if low >= packet_end {
        PacketRelation::AfterPacket
    } else {
        PacketRelation::MayIntersect
    };
    let earliest_offset = clamped_ceiling(low, denominator, packet_end, frames)?;
    let latest_offset = clamped_ceiling(high, denominator, packet_end, frames)?;
    Ok(FrameBoundaryRange {
        earliest_offset,
        latest_offset,
        may_precede_packet: low < 0,
        // The first frame at or after the trigger may be the next packet even
        // when the trigger precedes the exclusive packet-end time: it suffices
        // to fall after this packet's last sample.
        may_reach_next_packet: latest_offset == frames,
        relation,
    })
}

fn clamped_ceiling(
    value: i128,
    denominator: i128,
    packet_end: i128,
    frames: u64,
) -> Result<u64, AlignmentError> {
    if value <= 0 {
        return Ok(0);
    }
    if value >= packet_end {
        return Ok(frames);
    }
    // ceil(value / denominator), without an overflowing value+denominator.
    let result = 1 + (value - 1) / denominator;
    u64::try_from(result).map_err(|_| AlignmentError::ArithmeticOverflow)
}

/// Same-boot QPC source for a trigger handler. Take the stamp where the event
/// enters the process, before queueing work; this does not bound delay before
/// the handler itself was scheduled.
#[cfg(windows)]
pub struct QpcClock {
    frequency_hz: i64,
}

#[cfg(windows)]
impl QpcClock {
    pub fn new() -> Result<Self, AlignmentError> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryPerformanceFrequency(value: *mut i64) -> i32;
        }
        let mut frequency = 0_i64;
        // SAFETY: the pointer addresses a valid i64 for the duration of the call.
        if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 {
            return Err(AlignmentError::System(
                std::io::Error::last_os_error().to_string(),
            ));
        }
        if frequency <= 0 {
            return Err(AlignmentError::InvalidFrequency);
        }
        Ok(Self {
            frequency_hz: frequency,
        })
    }

    pub fn frequency_hz(&self) -> i64 {
        self.frequency_hz
    }

    pub fn stamp(&self) -> Result<TriggerQpc, AlignmentError> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryPerformanceCounter(value: *mut i64) -> i32;
        }
        let mut ticks = 0_i64;
        // SAFETY: the pointer addresses a valid i64 for the duration of the call.
        if unsafe { QueryPerformanceCounter(&mut ticks) } == 0 {
            return Err(AlignmentError::System(
                std::io::Error::last_os_error().to_string(),
            ));
        }
        TriggerQpc::new(ticks, self.frequency_hz)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQUENCY: i64 = 10_000_000;
    const PACKET: u64 = 10_000_000;
    const RATE: u32 = 50_000;

    fn alignment(delta_ticks: i64) -> PacketAlignment {
        align_wasapi_packet(
            TriggerQpc::new(PACKET as i64 + delta_ticks, FREQUENCY).unwrap(),
            PACKET,
            10,
            RATE,
            None,
        )
        .unwrap()
    }

    #[test]
    fn half_frame_inside_packet_is_unambiguous_in_qpc_model_only() {
        let result = alignment(100); // 10 us, half a 20 us frame.
        assert_eq!(result.qpc_quantization_only.unique_in_packet(10), Some(1));
        assert_eq!(result.with_assumed_errors, None);
    }

    #[test]
    fn exact_sample_boundary_returns_both_possible_offsets() {
        let result = alignment(200); // exactly one 20 us sample period.
        assert_eq!(
            (
                result.qpc_quantization_only.earliest_offset,
                result.qpc_quantization_only.latest_offset
            ),
            (1, 2)
        );
        assert_eq!(result.qpc_quantization_only.unique_in_packet(10), None);
    }

    #[test]
    fn start_and_end_uncertainty_exposes_adjacent_packet_requirements() {
        let start = alignment(0).qpc_quantization_only;
        assert!(start.may_precede_packet);
        assert_eq!((start.earliest_offset, start.latest_offset), (0, 1));
        let end = alignment(2000).qpc_quantization_only;
        assert!(end.may_reach_next_packet);
        assert_eq!((end.earliest_offset, end.latest_offset), (10, 10));
        assert_eq!(end.unique_in_packet(10), None);
    }

    #[test]
    fn trigger_after_final_sample_but_before_packet_end_requires_next_packet() {
        let range = alignment(1900).qpc_quantization_only;
        assert_eq!(range.relation, PacketRelation::MayIntersect);
        assert_eq!((range.earliest_offset, range.latest_offset), (10, 10));
        assert!(range.may_reach_next_packet);
        assert_eq!(range.unique_in_packet(10), None);
    }

    #[test]
    fn events_entirely_before_or_after_are_never_mistaken_for_in_packet() {
        let before = alignment(-10).qpc_quantization_only;
        assert_eq!(before.relation, PacketRelation::BeforePacket);
        assert!(before.may_precede_packet);
        let after = alignment(2010).qpc_quantization_only;
        assert_eq!(after.relation, PacketRelation::AfterPacket);
        assert!(after.may_reach_next_packet);
    }

    #[test]
    fn user_supplied_error_bounds_expand_the_range_but_are_not_self_authenticating() {
        let trigger = TriggerQpc::new(PACKET as i64 + 100, FREQUENCY).unwrap();
        let result = align_wasapi_packet(
            trigger,
            PACKET,
            10,
            RATE,
            Some(AssumedErrorBounds {
                trigger_ns: 15_000,
                capture_ns: 10_000,
            }),
        )
        .unwrap();
        let bounded = result.with_assumed_errors.unwrap();
        assert!(bounded.earliest_offset <= result.qpc_quantization_only.earliest_offset);
        assert!(bounded.latest_offset >= result.qpc_quantization_only.latest_offset);
        assert!(bounded.may_precede_packet);
        assert!(bounded.latest_offset > bounded.earliest_offset);
    }

    #[test]
    fn non_decimal_qpc_frequency_does_not_require_float_conversion() {
        let frequency = 3_000_001_i64;
        let trigger = TriggerQpc::new(frequency + 30, frequency).unwrap();
        let result = align_wasapi_packet(trigger, 10_000_000, 10, RATE, None).unwrap();
        assert_eq!(result.qpc_quantization_only.unique_in_packet(10), Some(1));
    }

    #[test]
    fn invalid_inputs_and_arithmetic_overflow_fail_closed() {
        assert_eq!(TriggerQpc::new(0, 0), Err(AlignmentError::InvalidFrequency));
        assert_eq!(TriggerQpc::new(-1, 10), Err(AlignmentError::InvalidTrigger));
        let trigger = TriggerQpc::new(1, 10).unwrap();
        assert_eq!(
            align_wasapi_packet(trigger, 0, 1, 0, None),
            Err(AlignmentError::InvalidSampleRate)
        );
        assert_eq!(
            align_wasapi_packet(trigger, 0, 0, 1, None),
            Err(AlignmentError::EmptyPacket)
        );
        let huge = TriggerQpc::new(i64::MAX, i64::MAX).unwrap();
        assert_eq!(
            align_wasapi_packet(huge, u64::MAX, u64::MAX, u32::MAX, None),
            Err(AlignmentError::ArithmeticOverflow)
        );
        assert_eq!(
            wasapi_qpc_100ns_from_nanos(101),
            Err(AlignmentError::InvalidPacketTimestamp)
        );
        assert_eq!(
            wasapi_qpc_100ns_from_nanos((u64::MAX as u128 + 1) * 100),
            Err(AlignmentError::ArithmeticOverflow)
        );
        assert_eq!(wasapi_qpc_100ns_from_nanos(123_400), Ok(1234));
    }

    #[test]
    fn later_processing_delay_does_not_change_an_already_captured_trigger() {
        let trigger = TriggerQpc::new(PACKET as i64 + 100, FREQUENCY).unwrap();
        let before = align_wasapi_packet(trigger, PACKET, 10, RATE, None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let after = align_wasapi_packet(trigger, PACKET, 10, RATE, None).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn candidate_ranges_match_brute_force_integer_inequalities() {
        // Independent reference: ceil(x)=j exactly when (j-1)<x<=j.
        // The sentinel `frames` collects every boundary at/after the next
        // packet, and index zero collects every boundary before the packet.
        for frequency in [3_i64, 1000, 3_000_001, 10_000_000, 12_345_679] {
            for rate in [1_u32, 44_100, 48_000, 192_000] {
                for frames in [1_u64, 2, 3, 15] {
                    for delta in [-1000_i64, -1, 0, 1, 10, 100, 1000] {
                        let ticks = (frequency + delta).max(0);
                        let trigger = TriggerQpc::new(ticks, frequency).unwrap();
                        let actual = align_wasapi_packet(trigger, 10_000_000, frames, rate, None)
                            .unwrap()
                            .qpc_quantization_only;
                        let f = i128::from(frequency);
                        let denominator = f * 1_000_000_000;
                        let nominal = i128::from(ticks) * 1_000_000_000 - 10_000_000_i128 * 100 * f;
                        let uncertainty = 100 * f + 1_000_000_000;
                        let low = (nominal - uncertainty) * i128::from(rate);
                        let high = (nominal + uncertainty) * i128::from(rate);
                        let mut candidates = Vec::new();
                        for offset in 0..=frames {
                            let possible = if offset == 0 {
                                low <= 0
                            } else if offset == frames {
                                high > i128::from(frames - 1) * denominator
                            } else {
                                high > i128::from(offset - 1) * denominator
                                    && low <= i128::from(offset) * denominator
                            };
                            if possible {
                                candidates.push(offset);
                            }
                        }
                        assert!(!candidates.is_empty());
                        assert_eq!(
                            actual.earliest_offset, candidates[0],
                            "f={frequency} r={rate} n={frames} delta={delta}"
                        );
                        assert_eq!(
                            actual.latest_offset,
                            *candidates.last().unwrap(),
                            "f={frequency} r={rate} n={frames} delta={delta}"
                        );
                        assert_eq!(actual.may_precede_packet, low < 0);
                        assert_eq!(actual.may_reach_next_packet, candidates.contains(&frames));
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn local_qpc_clock_has_a_stable_positive_frequency_and_nondecreasing_ticks() {
        let clock = QpcClock::new().unwrap();
        let first = clock.stamp().unwrap();
        let second = clock.stamp().unwrap();
        assert!(clock.frequency_hz() > 0);
        assert_eq!(first.frequency_hz(), second.frequency_hz());
        assert!(second.ticks() >= first.ticks());
    }
}
