//! Versioned metadata for retaining every declared trigger candidate.
//!
//! This describes a wider WAV envelope, not an approved business recording.
//! The QPC value is meaningful only in its original boot/clock domain; this
//! object contains no boot identity and must never be compared across restarts.
//! The declared range and caller-provided assumptions are not independently
//! verified here; neither physical trigger nor ADC timing is established.

use serde::{Deserialize, Serialize};

use crate::candidate_coverage::CandidateCoverage;
use crate::qpc_alignment::TriggerQpc;

// JSON strings preserve exact integers even if a future client uses a
// JavaScript JSON parser. Accept only canonical bounded decimal text.
mod exact_u64 {
    use serde::{de, Deserializer, Serializer};
    use std::fmt;
    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        struct Decimal;
        impl<'de> de::Visitor<'de> for Decimal {
            type Value = u64;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a canonical unsigned 64-bit decimal string")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<u64, E> {
                if value.is_empty()
                    || value.len() > 20
                    || (value.len() > 1 && value.starts_with('0'))
                    || !value.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err(E::custom("invalid exact integer"));
                }
                value
                    .parse()
                    .map_err(|_| E::custom("exact integer overflow"))
            }
        }
        deserializer.deserialize_str(Decimal)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TriggerOrigin {
    Manual {
        request_id: String,
    },
    Plc {
        /// PLC-worker generation, distinct from the audio stream generation.
        #[serde(with = "exact_u64")]
        worker_generation: u64,
        #[serde(with = "exact_u64")]
        sequence: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredTimingAssumptions {
    #[serde(with = "exact_u64")]
    pub trigger_ns: u64,
    #[serde(with = "exact_u64")]
    pub capture_ns: u64,
}

/// The WAV has `business_target_frames + latest - earliest` frames. The
/// business duration is never replaced by the guard frames or an arbitrary
/// choice of candidate. Values describe software observations only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredCandidateCoverage {
    #[serde(with = "exact_u64")]
    pub stream_generation: u64,
    #[serde(with = "exact_u64")]
    pub trigger_qpc_ticks: u64,
    #[serde(with = "exact_u64")]
    pub trigger_qpc_frequency_hz: u64,
    /// Caller-supplied identity only; the journal cannot prove it belongs to
    /// this QPC. Future capture wiring must bind both to the same event.
    pub trigger_origin: Option<TriggerOrigin>,
    #[serde(with = "exact_u64")]
    pub earliest_attach: u64,
    #[serde(with = "exact_u64")]
    pub latest_attach: u64,
    #[serde(with = "exact_u64")]
    pub warmup_frames: u64,
    #[serde(with = "exact_u64")]
    pub business_target_frames: u64,
    #[serde(with = "exact_u64")]
    pub saved_start: u64,
    #[serde(with = "exact_u64")]
    pub saved_end: u64,
    pub assumed_errors: Option<StoredTimingAssumptions>,
    /// Packet-to-packet consistency tolerance, not an accuracy bound.
    #[serde(with = "exact_u64")]
    pub max_adjacent_error_ns: u64,
}

impl StoredCandidateCoverage {
    pub fn from_plan(plan: &CandidateCoverage, origin: Option<TriggerOrigin>) -> Self {
        let candidates = plan.candidates();
        let saved = plan.saved_range();
        Self {
            stream_generation: candidates.trigger.generation,
            trigger_qpc_ticks: candidates.trigger.qpc.ticks() as u64,
            trigger_qpc_frequency_hz: candidates.trigger.qpc.frequency_hz() as u64,
            trigger_origin: origin,
            earliest_attach: candidates.earliest,
            latest_attach: candidates.latest,
            warmup_frames: plan.warmup_frames(),
            business_target_frames: plan.target_frames(),
            saved_start: saved.start,
            saved_end: saved.end,
            assumed_errors: candidates
                .assumed_errors
                .map(|value| StoredTimingAssumptions {
                    trigger_ns: value.trigger_ns,
                    capture_ns: value.capture_ns,
                }),
            max_adjacent_error_ns: candidates.max_adjacent_error_ns,
        }
    }

    /// Check all arithmetic and identities, not whether the clock model or
    /// trigger source is true. This does not authorize completion or recovery.
    pub fn validate(&self, sample_rate: u32, expected_frames: u64) -> Result<(), String> {
        match &self.trigger_origin {
            Some(TriggerOrigin::Manual { request_id }) => {
                if request_id.is_empty()
                    || request_id.len() > 128
                    || !request_id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
                {
                    return Err("invalid manual trigger request ID".into());
                }
            }
            Some(TriggerOrigin::Plc {
                worker_generation,
                sequence,
            }) if *worker_generation == 0 || *sequence == 0 => {
                return Err("invalid PLC trigger identity".into());
            }
            _ => {}
        }
        let ticks = i64::try_from(self.trigger_qpc_ticks).map_err(|_| "QPC tick overflow")?;
        let frequency =
            i64::try_from(self.trigger_qpc_frequency_hz).map_err(|_| "QPC frequency overflow")?;
        TriggerQpc::new(ticks, frequency).map_err(|error| error.to_string())?;
        if sample_rate == 0
            || self.stream_generation == 0
            || self.business_target_frames == 0
            || self.earliest_attach > self.latest_attach
        {
            return Err("invalid candidate generation, sample rate or range".into());
        }
        // Freeze v2's 50 ms warmup rule in integer arithmetic. A future
        // implementation changing its live warmup must use a new schema;
        // it must not reinterpret or reject existing v2 journals.
        let warmup = (u64::from(sample_rate) + 19) / 20;
        let start = self
            .earliest_attach
            .checked_add(warmup)
            .ok_or("candidate start overflow")?;
        let end = self
            .latest_attach
            .checked_add(warmup)
            .and_then(|value| value.checked_add(self.business_target_frames))
            .ok_or("candidate end overflow")?;
        let frames = self
            .business_target_frames
            .checked_add(self.latest_attach - self.earliest_attach)
            .ok_or("candidate length overflow")?;
        if self.warmup_frames != warmup
            || self.saved_start != start
            || self.saved_end != end
            || frames != expected_frames
        {
            return Err("candidate coverage does not match saved WAV frames".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pretrigger_alignment::CandidateRange;
    use crate::pretrigger_ring::GenerationTrigger;
    use crate::qpc_alignment::AssumedErrorBounds;

    fn plan(low: u64, high: u64, target: u64) -> CandidateCoverage {
        CandidateCoverage::new(
            CandidateRange {
                earliest: low,
                latest: high,
                sample_rate: 1_000,
                assumed_errors: Some(AssumedErrorBounds {
                    trigger_ns: 1,
                    capture_ns: 2,
                }),
                max_adjacent_error_ns: 10,
                trigger: GenerationTrigger {
                    generation: 9,
                    qpc: TriggerQpc::new(9_007_199_254_740_993, 10_000_000).unwrap(),
                },
            },
            target,
        )
        .unwrap()
    }

    #[test]
    fn exact_strings_roundtrip_and_every_candidate_window_fits() {
        let plan = plan(100, 102, 4);
        let saved = StoredCandidateCoverage::from_plan(
            &plan,
            Some(TriggerOrigin::Plc {
                worker_generation: 20,
                sequence: 3,
            }),
        );
        saved.validate(1_000, 6).unwrap();
        let json = serde_json::to_value(&saved).unwrap();
        assert_eq!(json["trigger_qpc_ticks"], "9007199254740993");
        assert_eq!(json["stream_generation"], "9");
        assert_eq!(
            serde_json::from_value::<StoredCandidateCoverage>(json.clone()).unwrap(),
            saved
        );
        for candidate in saved.earliest_attach..=saved.latest_attach {
            let offset = plan.offsets_for_candidate(candidate).unwrap();
            assert_eq!(offset.end - offset.start, saved.business_target_frames);
            assert_eq!(
                saved.saved_start + offset.start,
                candidate + saved.warmup_frames
            );
        }
        let mut invalid = json.clone();
        invalid["trigger_qpc_ticks"] = serde_json::json!(9007199254740993_u64);
        assert!(serde_json::from_value::<StoredCandidateCoverage>(invalid).is_err());
        let mut invalid = json;
        invalid["trigger_qpc_ticks"] = serde_json::json!("09007199254740993");
        assert!(serde_json::from_value::<StoredCandidateCoverage>(invalid).is_err());
        let mut invalid = serde_json::to_value(&saved).unwrap();
        invalid["trigger_qpc_ticks"] = serde_json::json!("-1");
        assert!(serde_json::from_value::<StoredCandidateCoverage>(invalid).is_err());
    }

    #[test]
    fn tampering_and_overflow_fail_closed_including_a_unique_candidate() {
        let unique = StoredCandidateCoverage::from_plan(&plan(5, 5, 4), None);
        assert!(unique.validate(1_000, 4).is_ok());
        let mut bad = unique.clone();
        bad.warmup_frames += 1;
        assert!(bad.validate(1_000, 4).is_err());
        bad = unique.clone();
        bad.earliest_attach = u64::MAX;
        bad.latest_attach = u64::MAX;
        assert!(bad.validate(1_000, 4).is_err());
        bad = unique.clone();
        bad.stream_generation = 0;
        assert!(bad.validate(1_000, 4).is_err());
        bad = unique.clone();
        bad.trigger_qpc_frequency_hz = 0;
        assert!(bad.validate(1_000, 4).is_err());
        bad = unique.clone();
        bad.trigger_qpc_ticks = u64::MAX;
        assert!(bad.validate(1_000, 4).is_err());
        bad = unique.clone();
        bad.earliest_attach = 6;
        assert!(bad.validate(1_000, 4).is_err());
        bad = unique.clone();
        bad.business_target_frames = 0;
        assert!(bad.validate(1_000, 4).is_err());
        bad = unique.clone();
        bad.business_target_frames = u64::MAX;
        assert!(bad.validate(1_000, 4).is_err());
        bad = unique;
        bad.trigger_origin = Some(TriggerOrigin::Plc {
            worker_generation: 0,
            sequence: 1,
        });
        assert!(bad.validate(1_000, 4).is_err());
    }

    #[test]
    fn frozen_fifty_millisecond_warmup_matches_supported_rate_boundaries() {
        for sample_rate in [1, 19, 20, 21, 44_100, 48_000, 192_000, u32::MAX] {
            let candidate = CandidateRange {
                earliest: 10, latest: 10, sample_rate, assumed_errors: None, max_adjacent_error_ns: 0,
                trigger: GenerationTrigger { generation: 1, qpc: TriggerQpc::new(1, 10_000_000).unwrap() },
            };
            let plan = CandidateCoverage::new(candidate, 1).unwrap();
            let stored = StoredCandidateCoverage::from_plan(&plan, None);
            assert_eq!(stored.warmup_frames, (u64::from(sample_rate) + 19) / 20);
            stored.validate(sample_rate, 1).unwrap();
        }
    }
}
