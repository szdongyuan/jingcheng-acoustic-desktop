//! Model-conditional sample coverage when a trigger spans several candidates.
//!
//! This arithmetic does not validate the physical trigger or approve a result.
//! The union is complete only under the assumptions in `CandidateRange`. No
//! production writer or legacy database currently consumes this plan.

use std::ops::Range;

use crate::audio::{frames_for_duration, SESSION_WARMUP_SECONDS};
use crate::pretrigger_alignment::CandidateRange;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageError {
    InvalidCandidates,
    InvalidTarget,
    InvalidAvailableRange,
    CandidateOutsideRange,
    Overflow,
}

/// Half-open absolute source range containing every candidate business window.
/// The original target duration remains separate from the extra guard frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateCoverage {
    candidates: CandidateRange,
    warmup_frames: u64,
    target_frames: u64,
    saved_range: Range<u64>,
}

/// The develop zero-warmup contract has its own type so it cannot be passed
/// accidentally to the legacy 50 ms manifest or legacy retention resolver.
/// All candidate ranges remain model-conditional and do not prove the
/// physical trigger time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevelopCandidateCoverage {
    inner: CandidateCoverage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevelopCoverageKind {
    /// One start under the declared model, not physical timing approval.
    UniqueWindow,
    /// Every model candidate is retained as a diagnostic envelope. This is
    /// not a single business window and must never itself be judged.
    DiagnosticEnvelope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageAvailability {
    /// Present overlap in absolute source frames, if nonempty.
    pub present: Option<Range<u64>>,
    /// Required frames before/after the currently available interval. These
    /// counts alone do not distinguish expired history from future input.
    pub missing_before: u64,
    pub missing_after: u64,
}

impl CandidateCoverage {
    pub fn new(candidates: CandidateRange, target_frames: u64) -> Result<Self, CoverageError> {
        if candidates.earliest > candidates.latest
            || candidates.sample_rate == 0
            || candidates.trigger.generation == 0
        {
            return Err(CoverageError::InvalidCandidates);
        }
        if target_frames == 0 {
            return Err(CoverageError::InvalidTarget);
        }
        let warmup = frames_for_duration(candidates.sample_rate, SESSION_WARMUP_SECONDS)
            .map_err(|_| CoverageError::Overflow)?;
        Self::with_warmup(candidates, target_frames, warmup)
    }

    fn with_warmup(
        candidates: CandidateRange,
        target_frames: u64,
        warmup: u64,
    ) -> Result<Self, CoverageError> {
        if candidates.earliest > candidates.latest
            || candidates.sample_rate == 0
            || candidates.trigger.generation == 0
        {
            return Err(CoverageError::InvalidCandidates);
        }
        if target_frames == 0 {
            return Err(CoverageError::InvalidTarget);
        }
        let start = candidates
            .earliest
            .checked_add(warmup)
            .ok_or(CoverageError::Overflow)?;
        let end = candidates
            .latest
            .checked_add(warmup)
            .and_then(|value| value.checked_add(target_frames))
            .ok_or(CoverageError::Overflow)?;
        Ok(Self {
            candidates,
            warmup_frames: warmup,
            target_frames,
            saved_range: start..end,
        })
    }

    pub fn candidates(&self) -> CandidateRange {
        self.candidates
    }
    pub fn warmup_frames(&self) -> u64 {
        self.warmup_frames
    }
    pub fn target_frames(&self) -> u64 {
        self.target_frames
    }
    pub fn saved_range(&self) -> Range<u64> {
        self.saved_range.clone()
    }
    pub fn saved_frames(&self) -> u64 {
        self.saved_range.end - self.saved_range.start
    }

    /// Return offsets within the saved envelope for one hypothetical candidate.
    /// This is diagnostic arithmetic only: calling it does not establish that
    /// the selected candidate is correct or permit automatic metadata commit.
    pub fn offsets_for_candidate(&self, attach: u64) -> Result<Range<u64>, CoverageError> {
        if attach < self.candidates.earliest || attach > self.candidates.latest {
            return Err(CoverageError::CandidateOutsideRange);
        }
        let start = attach - self.candidates.earliest;
        let end = start
            .checked_add(self.target_frames)
            .ok_or(CoverageError::Overflow)?;
        if end > self.saved_frames() {
            return Err(CoverageError::Overflow);
        }
        Ok(start..end)
    }

    /// Compare with a single contiguous interval currently available to the
    /// capture worker; this never fills gaps or authorizes discarding samples.
    pub fn availability(
        &self,
        available: Range<u64>,
    ) -> Result<CoverageAvailability, CoverageError> {
        if available.start > available.end {
            return Err(CoverageError::InvalidAvailableRange);
        }
        let start = self.saved_range.start.max(available.start);
        let end = self.saved_range.end.min(available.end);
        let present = (start < end).then_some(start..end);
        let missing_before = available
            .start
            .min(self.saved_range.end)
            .saturating_sub(self.saved_range.start);
        let missing_after = self
            .saved_range
            .end
            .saturating_sub(available.end.max(self.saved_range.start));
        Ok(CoverageAvailability {
            present,
            missing_before,
            missing_after,
        })
    }
}

impl DevelopCandidateCoverage {
    /// Preserve [earliest, latest + target) without the legacy 50 ms skip.
    /// A non-unique result is a diagnostic union, not a normal recording.
    pub fn new(candidates: CandidateRange, target_frames: u64) -> Result<Self, CoverageError> {
        Ok(Self {
            inner: CandidateCoverage::with_warmup(candidates, target_frames, 0)?,
        })
    }

    pub fn candidates(&self) -> CandidateRange {
        self.inner.candidates()
    }
    pub fn target_frames(&self) -> u64 {
        self.inner.target_frames()
    }
    pub fn source_range(&self) -> Range<u64> {
        self.inner.saved_range()
    }
    pub fn source_frames(&self) -> u64 {
        self.inner.saved_frames()
    }
    pub fn kind(&self) -> DevelopCoverageKind {
        if self.inner.candidates.earliest == self.inner.candidates.latest {
            DevelopCoverageKind::UniqueWindow
        } else {
            DevelopCoverageKind::DiagnosticEnvelope
        }
    }
    /// Offsets are hypothetical until a separately justified trigger is known.
    pub fn offsets_for_candidate(&self, attach: u64) -> Result<Range<u64>, CoverageError> {
        self.inner.offsets_for_candidate(attach)
    }
    pub fn availability(
        &self,
        available: Range<u64>,
    ) -> Result<CoverageAvailability, CoverageError> {
        self.inner.availability(available)
    }
    pub(crate) fn inner(&self) -> &CandidateCoverage {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pretrigger_ring::GenerationTrigger;
    use crate::qpc_alignment::{AssumedErrorBounds, TriggerQpc};

    fn candidates(low: u64, high: u64) -> CandidateRange {
        CandidateRange {
            earliest: low,
            latest: high,
            sample_rate: 48_000,
            assumed_errors: Some(AssumedErrorBounds {
                trigger_ns: 20,
                capture_ns: 30,
            }),
            max_adjacent_error_ns: 500_000,
            trigger: GenerationTrigger {
                generation: 7,
                qpc: TriggerQpc::new(12, 10_000_000).unwrap(),
            },
        }
    }

    #[test]
    fn envelope_contains_every_candidate_without_changing_business_duration() {
        let plan = CandidateCoverage::new(candidates(100, 103), 48_000).unwrap();
        assert_eq!(plan.warmup_frames, 2_400);
        assert_eq!(plan.saved_range, 2_500..50_503);
        assert_eq!(plan.saved_frames(), 48_003);
        for candidate in 100..=103 {
            let offsets = plan.offsets_for_candidate(candidate).unwrap();
            assert_eq!(offsets.end - offsets.start, 48_000);
            assert_eq!(plan.saved_range.start + offsets.start, candidate + 2_400);
        }
        assert_eq!(
            plan.offsets_for_candidate(99),
            Err(CoverageError::CandidateOutsideRange)
        );
        assert_eq!(
            plan.offsets_for_candidate(104),
            Err(CoverageError::CandidateOutsideRange)
        );
        assert!(plan.candidates.assumed_errors.is_some());
    }

    #[test]
    fn unavailable_prefix_and_future_are_reported_without_padding() {
        let plan = CandidateCoverage::new(candidates(100, 103), 10).unwrap();
        assert_eq!(plan.saved_range, 2_500..2_513);
        assert_eq!(
            plan.availability(2_502..2_510).unwrap(),
            CoverageAvailability {
                present: Some(2_502..2_510),
                missing_before: 2,
                missing_after: 3,
            }
        );
        assert_eq!(
            plan.availability(2_000..2_100).unwrap(),
            CoverageAvailability {
                present: None,
                missing_before: 0,
                missing_after: 13,
            }
        );
        assert_eq!(
            plan.availability(3_000..3_100).unwrap(),
            CoverageAvailability {
                present: None,
                missing_before: 13,
                missing_after: 0,
            }
        );
        assert_eq!(
            plan.availability(2_505..2_505).unwrap(),
            CoverageAvailability {
                present: None,
                missing_before: 5,
                missing_after: 8,
            }
        );
        assert_eq!(
            plan.availability(9..8),
            Err(CoverageError::InvalidAvailableRange)
        );
    }

    #[test]
    fn invalid_and_overflowing_windows_fail_before_capture() {
        assert_eq!(
            CandidateCoverage::new(candidates(4, 3), 1),
            Err(CoverageError::InvalidCandidates)
        );
        assert_eq!(
            CandidateCoverage::new(candidates(1, 1), 0),
            Err(CoverageError::InvalidTarget)
        );
        assert_eq!(
            CandidateCoverage::new(candidates(u64::MAX - 1, u64::MAX), 1),
            Err(CoverageError::Overflow)
        );
        let mut invalid = candidates(1, 1);
        invalid.sample_rate = 0;
        assert_eq!(
            CandidateCoverage::new(invalid, 1),
            Err(CoverageError::InvalidCandidates)
        );
    }

    #[test]
    fn develop_windows_begin_at_the_candidate_without_legacy_warmup() {
        let plan = DevelopCandidateCoverage::new(candidates(100, 100), 4).unwrap();
        assert_eq!(plan.kind(), DevelopCoverageKind::UniqueWindow);
        assert_eq!(plan.source_range(), 100..104);
        assert_eq!(plan.source_frames(), 4);
        assert_eq!(plan.offsets_for_candidate(100), Ok(0..4));
        assert_eq!(
            CandidateCoverage::new(candidates(100, 100), 4)
                .unwrap()
                .saved_range(),
            2500..2504
        );
    }

    #[test]
    fn develop_ambiguous_candidates_form_only_a_diagnostic_envelope() {
        let plan = DevelopCandidateCoverage::new(candidates(100, 103), 4).unwrap();
        assert_eq!(plan.kind(), DevelopCoverageKind::DiagnosticEnvelope);
        assert_eq!(plan.source_range(), 100..107);
        assert_eq!(plan.source_frames(), 7);
        for start in 100..=103 {
            let offsets = plan.offsets_for_candidate(start).unwrap();
            assert_eq!(offsets.end - offsets.start, 4);
            assert_eq!(plan.source_range().start + offsets.start, start);
        }
        assert_eq!(
            plan.offsets_for_candidate(104),
            Err(CoverageError::CandidateOutsideRange)
        );
        assert_eq!(
            plan.availability(102..105).unwrap(),
            CoverageAvailability {
                present: Some(102..105),
                missing_before: 2,
                missing_after: 2,
            }
        );
    }

    #[test]
    fn develop_coverage_rejects_invalid_or_overflowing_requests() {
        assert_eq!(
            DevelopCandidateCoverage::new(candidates(4, 3), 1),
            Err(CoverageError::InvalidCandidates)
        );
        assert_eq!(
            DevelopCandidateCoverage::new(candidates(1, 1), 0),
            Err(CoverageError::InvalidTarget)
        );
        assert_eq!(
            DevelopCandidateCoverage::new(candidates(u64::MAX - 1, u64::MAX), 1),
            Err(CoverageError::Overflow)
        );
        let mut invalid = candidates(1, 1);
        invalid.sample_rate = 0;
        assert_eq!(
            DevelopCandidateCoverage::new(invalid, 1),
            Err(CoverageError::InvalidCandidates)
        );
    }
}
