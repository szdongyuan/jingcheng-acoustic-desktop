//! Conservative, model-only trigger candidates across retained WASAPI packets.
//!
//! This helper neither proves physical timing nor approves a recording. A QPC
//! timestamp, even one that appears continuous, says nothing by itself about
//! ADC accuracy or delivery latency before the software trigger was observed.
//! Its caller must supply independently qualified error bounds before treating
//! the resulting range as covering real timing error. No production capture
//! uses this helper yet.

use crate::pretrigger_ring::{GenerationTrigger, PacketInfo, PretriggerRing, RingError};
use crate::qpc_alignment::{
    align_wasapi_packet, wasapi_qpc_100ns_from_nanos, AssumedErrorBounds, PacketRelation,
};
use std::ops::Range;

/// Versioned arithmetic contract for a complete retained WASAPI packet scan.
pub const RETAINED_CANDIDATE_MODEL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateError {
    Ring(RingError),
    MissingTimestamp { packet_start: u64 },
    InvalidTimestamp { packet_start: u64 },
    CallbackBeforeLastFrame { packet_start: u64 },
    NonMonotonicTimestamp { packet_start: u64 },
    DiscontinuousTimestamps { packet_start: u64 },
    UncoveredClockGap,
    HistoryUnavailable,
    NeedMoreAudio,
    ArithmeticOverflow,
    InvalidRetainedPackets,
}

/// Inclusive absolute sample boundaries. The range is conditional on the
/// given clock model; a unique range is not proof of hardware trigger accuracy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateRange {
    pub earliest: u64,
    pub latest: u64,
    /// Exact assumptions supplied for this calculation; None covers QPC
    /// quantization only, not physical device or trigger errors.
    pub assumed_errors: Option<AssumedErrorBounds>,
    /// Packet-to-packet consistency threshold, not an accuracy qualification.
    pub max_adjacent_error_ns: u64,
    pub trigger: GenerationTrigger,
    pub sample_rate: u32,
}

impl CandidateRange {
    pub fn unique_under_model(self) -> Option<u64> {
        (self.earliest == self.latest).then_some(self.earliest)
    }
}

/// Inspect every retained packet rather than stopping at the first apparent
/// match. `max_adjacent_error_ns` is a caller-chosen *consistency check*, not
/// an independently established accuracy bound: adjacent packet start times
/// must differ from their nominal frame duration by no more than this value.
/// The ring and the subsequent pin must be accessed on the same serialized
/// worker turn. Retention, queue acceptance and clock approval remain separate.
pub fn retained_candidates(
    ring: &PretriggerRing,
    trigger: GenerationTrigger,
    assumed_errors: Option<AssumedErrorBounds>,
    max_adjacent_error_ns: u64,
) -> Result<CandidateRange, CandidateError> {
    let mut scan = CandidateScan::new(
        ring.generation(),
        ring.sample_rate(),
        ring.retained_range(),
        ring.fault(),
        trigger,
        assumed_errors,
        max_adjacent_error_ns,
    )?;
    ring.visit_retained_packets(trigger.generation, |packet| scan.visit(packet))
        .map_err(CandidateError::Ring)?;
    scan.finish()
}

/// Recompute exactly the ring scanner's model from a frozen ordered packet
/// snapshot. Packet boundaries and available ranges must cover the retained
/// interval exactly; missing timestamps remain errors and are never invented.
/// This proves only deterministic software arithmetic under the saved model.
pub fn retained_candidates_from_packets(
    generation: u64,
    sample_rate: u32,
    retained: Option<Range<u64>>,
    fault: Option<crate::pretrigger_ring::RingFault>,
    trigger: GenerationTrigger,
    assumed_errors: Option<AssumedErrorBounds>,
    max_adjacent_error_ns: u64,
    packets: impl IntoIterator<Item = PacketInfo>,
) -> Result<CandidateRange, CandidateError> {
    let mut packets = packets.into_iter();
    if trigger.generation == generation
        && fault.is_none()
        && retained.is_none()
        && packets.next().is_some()
    {
        return Err(CandidateError::InvalidRetainedPackets);
    }
    let mut scan = CandidateScan::new(
        generation,
        sample_rate,
        retained,
        fault,
        trigger,
        assumed_errors,
        max_adjacent_error_ns,
    )?;
    for packet in packets {
        scan.visit(packet);
    }
    scan.finish()
}

struct CandidateScan {
    retained: Range<u64>,
    sample_rate: u32,
    trigger: GenerationTrigger,
    assumed_errors: Option<AssumedErrorBounds>,
    max_adjacent_error_ns: u64,
    next_available: u64,
    previous: Option<(PacketInfo, u128, u128)>,
    first_relation: Option<PacketRelation>,
    last_relation: Option<PacketRelation>,
    candidates: Option<(u64, u64)>,
    missing_prior: bool,
    failure: Option<CandidateError>,
}

impl CandidateScan {
    fn new(
        generation: u64,
        sample_rate: u32,
        retained: Option<Range<u64>>,
        fault: Option<crate::pretrigger_ring::RingFault>,
        trigger: GenerationTrigger,
        assumed_errors: Option<AssumedErrorBounds>,
        max_adjacent_error_ns: u64,
    ) -> Result<Self, CandidateError> {
        if trigger.generation != generation {
            return Err(CandidateError::Ring(RingError::GenerationMismatch));
        }
        if let Some(fault) = fault {
            return Err(CandidateError::Ring(RingError::Faulted(fault)));
        }
        let retained = retained.ok_or(CandidateError::NeedMoreAudio)?;
        if sample_rate == 0 || retained.start >= retained.end {
            return Err(CandidateError::InvalidRetainedPackets);
        }
        let next_available = retained.start;
        Ok(Self {
            retained,
            sample_rate,
            trigger,
            assumed_errors,
            max_adjacent_error_ns,
            next_available,
            previous: None,
            first_relation: None,
            last_relation: None,
            candidates: None,
            missing_prior: false,
            failure: None,
        })
    }

    fn visit(&mut self, packet: PacketInfo) {
        if self.failure.is_some() {
            return;
        }
        let result = (|| {
            if packet.packet_start >= packet.packet_end
                || packet.available_start != packet.packet_start.max(self.retained.start)
                || packet.available_end != packet.packet_end.min(self.retained.end)
                || packet.available_start >= packet.available_end
                || packet.available_start != self.next_available
            {
                return Err(CandidateError::InvalidRetainedPackets);
            }
            self.next_available = packet.available_end;
            let qpc = packet.wasapi_qpc.ok_or(CandidateError::MissingTimestamp {
                packet_start: packet.packet_start,
            })?;
            let capture = wasapi_qpc_100ns_from_nanos(qpc.capture_nanos).map_err(|_| {
                CandidateError::InvalidTimestamp {
                    packet_start: packet.packet_start,
                }
            })?;
            wasapi_qpc_100ns_from_nanos(qpc.callback_nanos).map_err(|_| {
                CandidateError::InvalidTimestamp {
                    packet_start: packet.packet_start,
                }
            })?;
            if capture == 0 || qpc.capture_nanos > qpc.callback_nanos {
                return Err(CandidateError::InvalidTimestamp {
                    packet_start: packet.packet_start,
                });
            }
            // A callback cannot consume the final frame before it was sampled.
            // Allow timestamp conversion quantization and the caller's assumed
            // capture error; an unbounded real error is still unverified.
            let count = packet.packet_end - packet.packet_start;
            let tick_ns = 1_000_000_000_u128.div_ceil(self.trigger.qpc.frequency_hz() as u128);
            let allowance = 200_u128
                .checked_add(tick_ns)
                .and_then(|value| {
                    value.checked_add(u128::from(
                        self.assumed_errors.map_or(0, |bounds| bounds.capture_ns),
                    ))
                })
                .ok_or(CandidateError::ArithmeticOverflow)?;
            let available = (qpc.callback_nanos - qpc.capture_nanos)
                .checked_add(allowance)
                .and_then(|value| value.checked_mul(u128::from(self.sample_rate)))
                .ok_or(CandidateError::ArithmeticOverflow)?;
            let last_frame = u128::from(count - 1)
                .checked_mul(1_000_000_000)
                .ok_or(CandidateError::ArithmeticOverflow)?;
            if available < last_frame {
                return Err(CandidateError::CallbackBeforeLastFrame {
                    packet_start: packet.packet_start,
                });
            }
            if let Some((prior, prior_ns, prior_callback_ns)) = self.previous {
                if packet.packet_start != prior.packet_end
                    || qpc.capture_nanos <= prior_ns
                    || qpc.callback_nanos < prior_callback_ns
                {
                    return Err(CandidateError::NonMonotonicTimestamp {
                        packet_start: packet.packet_start,
                    });
                }
                // Compare in ns*Hz, avoiding a rounded sample period. Both
                // values are bounded by the validated u64 100-ns QPC value.
                let observed = (qpc.capture_nanos - prior_ns)
                    .checked_mul(u128::from(self.sample_rate))
                    .ok_or(CandidateError::ArithmeticOverflow)?;
                let nominal = u128::from(prior.packet_end - prior.packet_start)
                    .checked_mul(1_000_000_000)
                    .ok_or(CandidateError::ArithmeticOverflow)?;
                let tolerance = u128::from(self.max_adjacent_error_ns)
                    .checked_mul(u128::from(self.sample_rate))
                    .ok_or(CandidateError::ArithmeticOverflow)?;
                if observed.abs_diff(nominal) > tolerance {
                    return Err(CandidateError::DiscontinuousTimestamps {
                        packet_start: packet.packet_start,
                    });
                }
            }
            let alignment = align_wasapi_packet(
                self.trigger.qpc,
                capture,
                count,
                self.sample_rate,
                self.assumed_errors,
            )
            .map_err(|_| CandidateError::InvalidTimestamp {
                packet_start: packet.packet_start,
            })?;
            let range = alignment
                .with_assumed_errors
                .unwrap_or(alignment.qpc_quantization_only);
            self.first_relation.get_or_insert(range.relation);
            self.last_relation = Some(range.relation);
            if range.relation == PacketRelation::MayIntersect {
                let earliest = packet
                    .packet_start
                    .checked_add(range.earliest_offset)
                    .ok_or(CandidateError::ArithmeticOverflow)?;
                let latest = packet
                    .packet_start
                    .checked_add(range.latest_offset)
                    .ok_or(CandidateError::ArithmeticOverflow)?;
                if self.previous.is_none() && range.may_precede_packet {
                    self.missing_prior = true;
                }
                self.candidates = Some(match self.candidates {
                    Some((low, high)) => (low.min(earliest), high.max(latest)),
                    None => (earliest, latest),
                });
            }
            self.previous = Some((packet, qpc.capture_nanos, qpc.callback_nanos));
            Ok(())
        })();
        if let Err(error) = result {
            self.failure = Some(error);
        }
    }

    fn finish(self) -> Result<CandidateRange, CandidateError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.next_available != self.retained.end {
            return Err(CandidateError::InvalidRetainedPackets);
        }
        let (earliest, latest) = match self.candidates {
            Some(range) => range,
            None if self.first_relation == Some(PacketRelation::BeforePacket) => {
                return Err(CandidateError::HistoryUnavailable)
            }
            None if self.last_relation == Some(PacketRelation::AfterPacket) => {
                return Err(CandidateError::NeedMoreAudio)
            }
            None => return Err(CandidateError::UncoveredClockGap),
        };
        if self.missing_prior || earliest < self.retained.start {
            return Err(CandidateError::HistoryUnavailable);
        }
        if latest >= self.retained.end {
            return Err(CandidateError::NeedMoreAudio);
        }
        Ok(CandidateRange {
            earliest,
            latest,
            assumed_errors: self.assumed_errors,
            max_adjacent_error_ns: self.max_adjacent_error_ns,
            trigger: self.trigger,
            sample_rate: self.sample_rate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pretrigger_ring::RawPacketQpc;
    use crate::qpc_alignment::TriggerQpc;

    const RATE: u32 = 1_000;
    const BASE_NS: u128 = 1_000_000_000;
    fn trigger(ns: u64) -> GenerationTrigger {
        GenerationTrigger {
            generation: 1,
            qpc: TriggerQpc::new((ns / 100) as i64, 10_000_000).unwrap(),
        }
    }
    fn ring(capacity: usize) -> PretriggerRing {
        PretriggerRing::new(1, RATE, 1, capacity, 8, 2, 100_000).unwrap()
    }
    fn packet(ring: &mut PretriggerRing, start: u64, frames: usize, time: u128) {
        ring.push(
            1,
            start,
            &vec![0.0; frames],
            Some(RawPacketQpc {
                capture_nanos: time,
                callback_nanos: time + 10_000_000,
            }),
        )
        .unwrap();
    }

    #[test]
    fn scans_all_packets_and_returns_unique_or_ambiguous_model_range() {
        let mut ring = ring(12);
        packet(&mut ring, 0, 4, BASE_NS);
        packet(&mut ring, 4, 4, BASE_NS + 4_000_000);
        packet(&mut ring, 8, 4, BASE_NS + 8_000_000);
        let unique = retained_candidates(&ring, trigger(1_005_500_000), None, 1_000).unwrap();
        assert_eq!(unique.unique_under_model(), Some(6));
        assert!(unique.assumed_errors.is_none());
        let crossing = retained_candidates(&ring, trigger(1_004_000_000), None, 1_000).unwrap();
        assert_eq!((crossing.earliest, crossing.latest), (4, 5));
        assert_eq!(crossing.unique_under_model(), None);
        let widened = retained_candidates(
            &ring,
            trigger(1_005_500_000),
            Some(AssumedErrorBounds {
                trigger_ns: 600_000,
                capture_ns: 0,
            }),
            1_000,
        )
        .unwrap();
        assert_eq!((widened.earliest, widened.latest), (5, 7));
        assert!(widened.assumed_errors.is_some());
    }

    #[test]
    fn frozen_packets_recompute_independent_boundary_and_reject_truncated_evidence() {
        let mut ring = ring(12);
        packet(&mut ring, 0, 4, BASE_NS);
        packet(&mut ring, 4, 4, BASE_NS + 4_000_000);
        packet(&mut ring, 8, 4, BASE_NS + 8_000_000);
        let mut packets = Vec::new();
        ring.visit_retained_packets(1, |packet| packets.push(packet))
            .unwrap();
        let event = trigger(1_004_000_000);
        let recompute = |items: Vec<PacketInfo>| {
            retained_candidates_from_packets(1, RATE, Some(0..12), None, event, None, 1_000, items)
        };
        let result = recompute(packets.clone()).unwrap();
        // Independent boundary expectation: 4 ms at 1 kHz is frame 4;
        // QPC quantization also leaves boundary 5 as a candidate.
        assert_eq!((result.earliest, result.latest), (4, 5));
        assert_eq!(
            recompute(packets[..2].to_vec()),
            Err(CandidateError::InvalidRetainedPackets)
        );
        let mut missing = packets.clone();
        missing[0].wasapi_qpc = None;
        missing[1].available_start += 1;
        assert_eq!(
            recompute(missing),
            Err(CandidateError::MissingTimestamp { packet_start: 0 })
        );
        let mut clipped = packets.clone();
        clipped[1].available_start += 1;
        assert_eq!(
            recompute(clipped),
            Err(CandidateError::InvalidRetainedPackets)
        );
        assert_eq!(
            retained_candidates_from_packets(
                2,
                RATE,
                None,
                Some(crate::pretrigger_ring::RingFault::InvalidBlock),
                event,
                None,
                1_000,
                []
            ),
            Err(CandidateError::Ring(RingError::GenerationMismatch))
        );
        assert_eq!(
            retained_candidates_from_packets(
                1,
                RATE,
                None,
                Some(crate::pretrigger_ring::RingFault::InvalidBlock),
                event,
                None,
                1_000,
                []
            ),
            Err(CandidateError::Ring(RingError::Faulted(
                crate::pretrigger_ring::RingFault::InvalidBlock
            )))
        );
        assert_eq!(
            retained_candidates_from_packets(1, RATE, None, None, event, None, 1_000, []),
            Err(CandidateError::NeedMoreAudio)
        );
    }

    #[test]
    fn rejects_old_future_and_evicted_candidate_boundaries() {
        let mut ring = ring(6);
        packet(&mut ring, 0, 4, BASE_NS);
        packet(&mut ring, 4, 4, BASE_NS + 4_000_000);
        assert_eq!(ring.retained_range(), Some(2..8));
        assert_eq!(
            retained_candidates(&ring, trigger(1_000_500_000), None, 1_000),
            Err(CandidateError::HistoryUnavailable)
        );
        assert_eq!(
            retained_candidates(&ring, trigger(1_001_500_000), None, 1_000)
                .unwrap()
                .unique_under_model(),
            Some(2)
        );
        assert_eq!(
            retained_candidates(&ring, trigger(999_000_000), None, 1_000),
            Err(CandidateError::HistoryUnavailable)
        );
        assert_eq!(
            retained_candidates(&ring, trigger(1_008_500_000), None, 1_000),
            Err(CandidateError::NeedMoreAudio)
        );
        assert_eq!(
            retained_candidates(&ring, trigger(1_007_500_000), None, 1_000),
            Err(CandidateError::NeedMoreAudio)
        );
    }

    #[test]
    fn rejects_missing_regressing_or_discontinuous_packet_timestamps() {
        let mut missing = ring(12);
        packet(&mut missing, 0, 4, BASE_NS);
        missing.push(1, 4, &[0.0; 4], None).unwrap();
        assert_eq!(
            retained_candidates(&missing, trigger(1_001_500_000), None, 1_000),
            Err(CandidateError::MissingTimestamp { packet_start: 4 })
        );

        let mut backwards = ring(12);
        packet(&mut backwards, 0, 4, BASE_NS);
        packet(&mut backwards, 4, 4, BASE_NS - 100);
        assert_eq!(
            retained_candidates(&backwards, trigger(1_001_500_000), None, 1_000),
            Err(CandidateError::NonMonotonicTimestamp { packet_start: 4 })
        );

        let mut callback_backwards = ring(12);
        packet(&mut callback_backwards, 0, 4, BASE_NS);
        callback_backwards
            .push(
                1,
                4,
                &[0.0; 4],
                Some(RawPacketQpc {
                    capture_nanos: BASE_NS + 4_000_000,
                    callback_nanos: BASE_NS + 9_000_000,
                }),
            )
            .unwrap();
        assert_eq!(
            retained_candidates(&callback_backwards, trigger(1_005_500_000), None, 1_000),
            Err(CandidateError::NonMonotonicTimestamp { packet_start: 4 })
        );

        let mut too_early = ring(12);
        too_early
            .push(
                1,
                0,
                &[0.0; 4],
                Some(RawPacketQpc {
                    capture_nanos: BASE_NS,
                    callback_nanos: BASE_NS + 1_000_000,
                }),
            )
            .unwrap();
        assert_eq!(
            retained_candidates(&too_early, trigger(1_001_500_000), None, 1_000),
            Err(CandidateError::CallbackBeforeLastFrame { packet_start: 0 })
        );

        let mut gap = ring(12);
        packet(&mut gap, 0, 4, BASE_NS);
        packet(&mut gap, 4, 4, BASE_NS + 9_000_000);
        assert_eq!(
            retained_candidates(&gap, trigger(1_001_500_000), None, 1_000),
            Err(CandidateError::DiscontinuousTimestamps { packet_start: 4 })
        );
        assert_eq!(
            retained_candidates(&gap, trigger(1_006_000_000), None, 6_000_000),
            Err(CandidateError::UncoveredClockGap)
        );
    }

    #[test]
    fn refuses_stale_generation_and_uncertainty_that_reaches_unretained_history() {
        let mut ring = ring(8);
        packet(&mut ring, 0, 4, BASE_NS);
        packet(&mut ring, 4, 4, BASE_NS + 4_000_000);
        let stale = GenerationTrigger {
            generation: 2,
            ..trigger(1_001_500_000)
        };
        assert_eq!(
            retained_candidates(&ring, stale, None, 1_000),
            Err(CandidateError::Ring(RingError::GenerationMismatch))
        );
        let error = Some(AssumedErrorBounds {
            trigger_ns: 2_000_000,
            capture_ns: 0,
        });
        assert_eq!(
            retained_candidates(&ring, trigger(1_001_500_000), error, 1_000),
            Err(CandidateError::HistoryUnavailable)
        );
    }
}
