//! Bounded PLC rising-edge tracking without network or device I/O.
//!
//! The PLC worker supplies a QPC stamp when a read completes. The PLC's actual
//! physical edge may have occurred earlier; polling/network latency is not
//! bounded here and must not be treated as calibrated audio timing. No output
//! bit is written by this module and it is not connected to production RPC.
//! Polling may miss short pulses even without a disconnect. A recorded gap
//! describes observations, not a bound on unobserved physical edges.
//! One PLC worker must serialize all observations and state transitions.

use std::num::NonZeroU64;

use crate::audio_generation::{BoundObservation, PlcLevelAndQpc};
use crate::pretrigger_ring::GenerationTrigger;
use crate::qpc_alignment::TriggerQpc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerId {
    pub generation: u64,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectedTrigger {
    pub id: TriggerId,
    /// Same-boot software observation time, not the physical PLC edge time.
    pub observed: TriggerQpc,
    /// Audio stream generation observed with this read. None means no stream
    /// was bound at observation; a later stream must never be substituted.
    pub audio_generation: Option<NonZeroU64>,
}

impl DetectedTrigger {
    /// The receiving capture owner must still verify that this generation is
    /// currently active before resolving or pinning any audio samples.
    pub fn audio_trigger(self) -> Option<GenerationTrigger> {
        self.audio_generation.map(|generation| GenerationTrigger {
            generation: generation.get(),
            qpc: self.observed,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerPhase {
    Detected,
    Submitted,
    OutcomeUnknown,
    Accepted,
    Rejected,
    ResetUnknown,
    ResetConfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingTrigger {
    pub event: DetectedTrigger,
    pub phase: TriggerPhase,
}

/// An observation interval with at least one disconnect. This remains in
/// memory until a caller has recorded it and explicitly acknowledges it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservationGap {
    pub last_before: Option<TriggerQpc>,
    pub first_after: Option<TriggerQpc>,
    /// First successful read after the most recent disconnect, not the most
    /// recent ordinary poll. This stays stable while a snapshot is persisted.
    pub last_after: Option<TriggerQpc>,
    pub intervals: u64,
    pub count_saturated: bool,
}

/// Raw read retained when clock validation fails; it is not a trigger ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultObservation {
    pub previous_level: Option<bool>,
    pub previous_stamp: Option<TriggerQpc>,
    pub level: bool,
    pub stamp: TriggerQpc,
    pub audio_generation: Option<NonZeroU64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observation {
    Baseline,
    /// No edge can be reconstructed for the disconnected interval. `level`
    /// is only the first observed value after reconnection.
    Reconnected {
        level: bool,
        released: Option<TriggerId>,
    },
    Unchanged,
    Detected(DetectedTrigger),
    Released(TriggerId),
}

/// `NotSubmitted` is valid only if the queue accepted none of the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submission {
    NotSubmitted,
    Submitted,
    OutcomeUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Accepted,
    Rejected,
    OutcomeUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetOutcome {
    Confirmed,
    OutcomeUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerError {
    InvalidGeneration,
    ClockChangedOrRegressed,
    PendingOverrun,
    SequenceExhausted,
    Faulted,
    WrongTrigger,
    InvalidTransition,
}

pub struct PlcTriggerTracker {
    generation: u64,
    next_sequence: u64,
    last_level: Option<bool>,
    last_stamp: Option<TriggerQpc>,
    disconnected_since_observation: bool,
    gap: Option<ObservationGap>,
    pending: Option<PendingTrigger>,
    overflow: Option<DetectedTrigger>,
    fault_observation: Option<FaultObservation>,
    fault: Option<TriggerError>,
}

impl PlcTriggerTracker {
    /// The caller assigns a never-reused generation whenever the PLC worker
    /// is recreated. A reconnect on the same worker keeps the pending event.
    pub fn new(generation: u64) -> Result<Self, TriggerError> {
        if generation == 0 {
            return Err(TriggerError::InvalidGeneration);
        }
        Ok(Self {
            generation,
            next_sequence: 1,
            last_level: None,
            last_stamp: None,
            disconnected_since_observation: false,
            gap: None,
            pending: None,
            overflow: None,
            fault_observation: None,
            fault: None,
        })
    }

    pub fn last_level(&self) -> Option<bool> {
        self.last_level
    }
    pub fn pending(&self) -> Option<PendingTrigger> {
        self.pending
    }
    /// A second observed edge, retained for reporting but never auto-submitted.
    pub fn overflow(&self) -> Option<DetectedTrigger> {
        self.overflow
    }
    pub fn observation_gap(&self) -> Option<ObservationGap> {
        self.gap
    }
    pub fn fault_observation(&self) -> Option<FaultObservation> {
        self.fault_observation
    }
    pub fn fault(&self) -> Option<TriggerError> {
        self.fault
    }

    /// A disconnect removes the edge baseline but never clears a pending
    /// request. The first successful read after reconnect is a new baseline.
    pub fn disconnected(&mut self) {
        if !self.disconnected_since_observation {
            match self.gap.as_mut() {
                Some(gap) => match gap.intervals.checked_add(1) {
                    Some(intervals) => gap.intervals = intervals,
                    None => gap.count_saturated = true,
                },
                None => {
                    self.gap = Some(ObservationGap {
                        last_before: self.last_stamp,
                        first_after: None,
                        last_after: None,
                        intervals: 1,
                        count_saturated: false,
                    })
                }
            }
        }
        self.disconnected_since_observation = true;
        self.last_level = None;
    }

    /// Clear exactly the snapshot the caller has durably recorded. An open
    /// interval or a gap changed since that snapshot cannot be cleared.
    pub fn acknowledge_observation_gap(
        &mut self,
        recorded: ObservationGap,
    ) -> Result<(), TriggerError> {
        if self.disconnected_since_observation
            || recorded.count_saturated
            || self.gap != Some(recorded)
        {
            return Err(TriggerError::InvalidTransition);
        }
        self.gap = None;
        Ok(())
    }

    /// Supply a timestamp made immediately after the PLC read by
    /// `ActiveAudioGeneration::stamp_plc_level`. If timestamp acquisition fails,
    /// the caller must record a disconnected observation interval instead.
    pub fn observe_bound(
        &mut self,
        bound: BoundObservation<PlcLevelAndQpc>,
    ) -> Result<Observation, TriggerError> {
        let (level_and_qpc, audio_generation) = bound.into_parts();
        let (level, stamp) = level_and_qpc.into_parts();
        self.observe(level, stamp, audio_generation)
    }

    // The raw form is kept private for model tests. Production callers cannot
    // bind a QPC sampled before the generation was read merely by passing it.
    fn observe(
        &mut self,
        level: bool,
        stamp: TriggerQpc,
        audio_generation: Option<NonZeroU64>,
    ) -> Result<Observation, TriggerError> {
        if self.fault.is_some() {
            return Err(TriggerError::Faulted);
        }
        if self.last_stamp.is_some_and(|last| {
            last.frequency_hz() != stamp.frequency_hz() || stamp.ticks() < last.ticks()
        }) {
            self.fault_observation = Some(FaultObservation {
                previous_level: self.last_level,
                previous_stamp: self.last_stamp,
                level,
                stamp,
                audio_generation,
            });
            self.fault = Some(TriggerError::ClockChangedOrRegressed);
            return Err(TriggerError::ClockChangedOrRegressed);
        }
        self.last_stamp = Some(stamp);
        let reconnected = std::mem::take(&mut self.disconnected_since_observation);
        if reconnected {
            if let Some(gap) = self.gap.as_mut() {
                if gap.first_after.is_none() {
                    gap.first_after = Some(stamp);
                }
                gap.last_after = Some(stamp);
            }
        }
        let previous = self.last_level.replace(level);
        if !level
            && self
                .pending
                .is_some_and(|pending| pending.phase == TriggerPhase::ResetConfirmed)
        {
            let id = self
                .pending
                .take()
                .expect("confirmed pending trigger")
                .event
                .id;
            if reconnected {
                return Ok(Observation::Reconnected {
                    level,
                    released: Some(id),
                });
            }
            return Ok(Observation::Released(id));
        }
        let Some(previous) = previous else {
            return Ok(if reconnected {
                Observation::Reconnected {
                    level,
                    released: None,
                }
            } else {
                Observation::Baseline
            });
        };
        if previous || !level {
            return Ok(Observation::Unchanged);
        }
        let sequence = self.next_sequence;
        let event = DetectedTrigger {
            id: TriggerId {
                generation: self.generation,
                sequence,
            },
            observed: stamp,
            audio_generation,
        };
        if self.pending.is_some() {
            self.overflow = Some(event);
            self.fault = Some(TriggerError::PendingOverrun);
            return Err(TriggerError::PendingOverrun);
        }
        self.next_sequence = match sequence.checked_add(1) {
            Some(next) => next,
            None => {
                self.overflow = Some(event);
                self.fault = Some(TriggerError::SequenceExhausted);
                return Err(TriggerError::SequenceExhausted);
            }
        };
        self.pending = Some(PendingTrigger {
            event,
            phase: TriggerPhase::Detected,
        });
        Ok(Observation::Detected(event))
    }

    /// Atomically record a nonblocking queue submission result. The callback
    /// may return NotSubmitted only when it is certain nothing was accepted.
    /// A panic is an unknown outcome and never allows automatic resubmission.
    pub fn submit(
        &mut self,
        id: TriggerId,
        send: impl FnOnce(DetectedTrigger) -> Submission,
    ) -> Result<Submission, TriggerError> {
        if self.fault.is_some() {
            return Err(TriggerError::Faulted);
        }
        let pending = self.pending.as_mut().ok_or(TriggerError::WrongTrigger)?;
        if pending.event.id != id {
            return Err(TriggerError::WrongTrigger);
        }
        if pending.phase != TriggerPhase::Detected {
            return Err(TriggerError::InvalidTransition);
        }
        // Set Unknown before calling external code, so an unwind cannot leave
        // the request eligible for an unsafe replay.
        pending.phase = TriggerPhase::OutcomeUnknown;
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| send(pending.event)))
                .unwrap_or(Submission::OutcomeUnknown);
        pending.phase = match outcome {
            Submission::NotSubmitted => TriggerPhase::Detected,
            Submission::Submitted => TriggerPhase::Submitted,
            Submission::OutcomeUnknown => TriggerPhase::OutcomeUnknown,
        };
        Ok(outcome)
    }

    /// A delayed status query may resolve an unknown submitted outcome. The
    /// caller may report Accepted only after the capture owner confirms this
    /// same run was accepted; queue admission by itself is not acceptance.
    /// A conflicting result is rejected rather than changing the original run.
    pub fn resolve(&mut self, id: TriggerId, result: Resolution) -> Result<(), TriggerError> {
        let pending = self.pending.as_mut().ok_or(TriggerError::WrongTrigger)?;
        if pending.event.id != id {
            return Err(TriggerError::WrongTrigger);
        }
        let next = match result {
            Resolution::Accepted => TriggerPhase::Accepted,
            Resolution::Rejected => TriggerPhase::Rejected,
            Resolution::OutcomeUnknown => TriggerPhase::OutcomeUnknown,
        };
        if pending.phase == next {
            return Ok(());
        }
        if !matches!(
            pending.phase,
            TriggerPhase::Submitted | TriggerPhase::OutcomeUnknown
        ) {
            return Err(TriggerError::InvalidTransition);
        }
        pending.phase = next;
        Ok(())
    }

    /// Mark the outcome unknown before issuing a PLC reset. A panic or an
    /// unknown write result is never eligible for an automatic retry.
    pub fn try_reset(
        &mut self,
        id: TriggerId,
        write: impl FnOnce() -> ResetOutcome,
    ) -> Result<ResetOutcome, TriggerError> {
        if self.fault.is_some() {
            return Err(TriggerError::Faulted);
        }
        let pending = self.pending.as_mut().ok_or(TriggerError::WrongTrigger)?;
        if pending.event.id != id {
            return Err(TriggerError::WrongTrigger);
        }
        if pending.phase != TriggerPhase::Accepted {
            return Err(TriggerError::InvalidTransition);
        }
        pending.phase = TriggerPhase::ResetUnknown;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(write))
            .unwrap_or(ResetOutcome::OutcomeUnknown);
        if result == ResetOutcome::Confirmed {
            pending.phase = TriggerPhase::ResetConfirmed;
        }
        Ok(result)
    }

    /// Use a low Start readback already confirmed by the reset protocol.
    /// Only the station owner can call this after verifying the exact reset.
    /// There was no new polled edge, so the latest poll timestamp is unchanged.
    pub fn confirm_reset_low(&mut self, id: TriggerId) -> Result<(), TriggerError> {
        if self.fault.is_some() {
            return Err(TriggerError::Faulted);
        }
        let pending = self.pending.ok_or(TriggerError::WrongTrigger)?;
        if pending.event.id != id {
            return Err(TriggerError::WrongTrigger);
        }
        if self.disconnected_since_observation || pending.phase != TriggerPhase::ResetConfirmed {
            return Err(TriggerError::InvalidTransition);
        }
        self.pending = None;
        self.last_level = Some(false);
        Ok(())
    }

    /// Explicit no-reset protocol: acceptance is followed by waiting for a
    /// low observation, with no output write performed by this transition.
    pub fn accept_without_reset(&mut self, id: TriggerId) -> Result<(), TriggerError> {
        if self.fault.is_some() {
            return Err(TriggerError::Faulted);
        }
        let pending = self.pending.as_mut().ok_or(TriggerError::WrongTrigger)?;
        if pending.event.id != id {
            return Err(TriggerError::WrongTrigger);
        }
        if pending.phase != TriggerPhase::Accepted {
            return Err(TriggerError::InvalidTransition);
        }
        pending.phase = TriggerPhase::ResetConfirmed;
        Ok(())
    }

    /// Explicitly reconcile a previously unknown reset after checking the PLC.
    /// This is not a request to issue another write.
    pub fn confirm_reset_after_inspection(&mut self, id: TriggerId) -> Result<(), TriggerError> {
        if self.fault.is_some() {
            return Err(TriggerError::Faulted);
        }
        let pending = self.pending.as_mut().ok_or(TriggerError::WrongTrigger)?;
        if pending.event.id != id {
            return Err(TriggerError::WrongTrigger);
        }
        if pending.phase != TriggerPhase::ResetUnknown {
            return Err(TriggerError::InvalidTransition);
        }
        pending.phase = TriggerPhase::ResetConfirmed;
        Ok(())
    }

    /// A rejected event may be cleared only after the PLC is observed low and
    /// the caller explicitly acknowledges the rejection.
    pub fn acknowledge_rejection(&mut self, id: TriggerId) -> Result<(), TriggerError> {
        if self.fault.is_some() {
            return Err(TriggerError::Faulted);
        }
        let pending = self.pending.ok_or(TriggerError::WrongTrigger)?;
        if pending.event.id != id {
            return Err(TriggerError::WrongTrigger);
        }
        if pending.phase != TriggerPhase::Rejected || self.last_level != Some(false) {
            return Err(TriggerError::InvalidTransition);
        }
        self.pending = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn qpc(ticks: i64) -> TriggerQpc {
        TriggerQpc::new(ticks, 10_000_000).unwrap()
    }
    fn audio_gen(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }
    fn rising(tracker: &mut PlcTriggerTracker) -> DetectedTrigger {
        assert_eq!(
            tracker
                .observe(false, qpc(10), Some(audio_gen(99)))
                .unwrap(),
            Observation::Baseline
        );
        match tracker.observe(true, qpc(20), Some(audio_gen(99))).unwrap() {
            Observation::Detected(event) => event,
            value => panic!("{value:?}"),
        }
    }

    #[test]
    fn a_confirmed_low_readback_allows_the_next_start_without_an_extra_poll() {
        let mut tracker = PlcTriggerTracker::new(1).unwrap();
        let first = rising(&mut tracker);
        assert_eq!(
            tracker.confirm_reset_low(first.id),
            Err(TriggerError::InvalidTransition)
        );
        tracker.submit(first.id, |_| Submission::Submitted).unwrap();
        tracker.resolve(first.id, Resolution::Accepted).unwrap();
        tracker.try_reset(first.id, || ResetOutcome::Confirmed).unwrap();
        tracker.confirm_reset_low(first.id).unwrap();
        let Observation::Detected(second) = tracker.observe(true, qpc(30), Some(audio_gen(99))).unwrap()
        else {
            panic!("the next high level must be recognized from the checked low");
        };
        assert_eq!(second.id.sequence, first.id.sequence + 1);
        assert_eq!(second.observed, qpc(30));
    }

    #[test]
    fn retries_only_a_known_unsubmitted_event_with_the_original_stamp() {
        let mut tracker = PlcTriggerTracker::new(1).unwrap();
        let event = rising(&mut tracker);
        assert_eq!(
            tracker
                .submit(event.id, |original| {
                    assert_eq!(original, event);
                    Submission::NotSubmitted
                })
                .unwrap(),
            Submission::NotSubmitted
        );
        assert_eq!(
            tracker
                .submit(event.id, |original| {
                    assert_eq!(original.observed, qpc(20));
                    Submission::Submitted
                })
                .unwrap(),
            Submission::Submitted
        );
        assert_eq!(
            tracker.submit(event.id, |_| Submission::Submitted),
            Err(TriggerError::InvalidTransition)
        );
        tracker.resolve(event.id, Resolution::Accepted).unwrap();
        tracker
            .try_reset(event.id, || ResetOutcome::Confirmed)
            .unwrap();
        assert_eq!(
            tracker.observe(true, qpc(30), Some(audio_gen(99))).unwrap(),
            Observation::Unchanged
        );
        assert_eq!(
            tracker
                .observe(false, qpc(40), Some(audio_gen(99)))
                .unwrap(),
            Observation::Released(event.id)
        );
        let next = match tracker.observe(true, qpc(50), Some(audio_gen(99))).unwrap() {
            Observation::Detected(value) => value,
            value => panic!("{value:?}"),
        };
        assert_ne!(event.id, next.id);
    }

    #[test]
    fn panic_or_timeout_never_allows_automatic_replay() {
        let mut tracker = PlcTriggerTracker::new(3).unwrap();
        let event = rising(&mut tracker);
        assert_eq!(
            tracker
                .submit(event.id, |_| panic!("queue result lost"))
                .unwrap(),
            Submission::OutcomeUnknown
        );
        assert_eq!(
            tracker.pending().unwrap().phase,
            TriggerPhase::OutcomeUnknown
        );
        assert_eq!(
            tracker.submit(event.id, |_| Submission::Submitted),
            Err(TriggerError::InvalidTransition)
        );
        tracker.resolve(event.id, Resolution::Accepted).unwrap();
        assert_eq!(
            tracker
                .try_reset(event.id, || panic!("reset result lost"))
                .unwrap(),
            ResetOutcome::OutcomeUnknown
        );
        assert_eq!(tracker.pending().unwrap().phase, TriggerPhase::ResetUnknown);
        assert_eq!(
            tracker.try_reset(event.id, || ResetOutcome::Confirmed),
            Err(TriggerError::InvalidTransition)
        );
        tracker.confirm_reset_after_inspection(event.id).unwrap();
        assert_eq!(
            tracker
                .observe(false, qpc(30), Some(audio_gen(99)))
                .unwrap(),
            Observation::Released(event.id)
        );
    }

    #[test]
    fn second_edge_before_resolution_is_a_sticky_overrun() {
        let mut tracker = PlcTriggerTracker::new(4).unwrap();
        let event = rising(&mut tracker);
        tracker.submit(event.id, |_| Submission::Submitted).unwrap();
        assert_eq!(
            tracker
                .observe(false, qpc(30), Some(audio_gen(99)))
                .unwrap(),
            Observation::Unchanged
        );
        assert_eq!(
            tracker.observe(true, qpc(40), Some(audio_gen(99))),
            Err(TriggerError::PendingOverrun)
        );
        assert_eq!(tracker.pending().unwrap().event, event);
        let overflow = tracker.overflow().unwrap();
        assert_ne!(overflow.id, event.id);
        assert_eq!(overflow.observed, qpc(40));
        tracker.resolve(event.id, Resolution::Accepted).unwrap();
        assert_eq!(tracker.pending().unwrap().phase, TriggerPhase::Accepted);
        assert_eq!(
            tracker.try_reset(event.id, || ResetOutcome::Confirmed),
            Err(TriggerError::Faulted)
        );
        assert_eq!(
            tracker.observe(false, qpc(50), Some(audio_gen(99))),
            Err(TriggerError::Faulted)
        );
    }

    #[test]
    fn reconnect_does_not_retrigger_high_or_discard_pending_event() {
        let mut tracker = PlcTriggerTracker::new(5).unwrap();
        let event = rising(&mut tracker);
        tracker.submit(event.id, |_| Submission::Submitted).unwrap();
        tracker.disconnected();
        assert_eq!(
            tracker.observe(true, qpc(30), Some(audio_gen(99))).unwrap(),
            Observation::Reconnected {
                level: true,
                released: None
            }
        );
        assert_eq!(
            tracker.observation_gap().unwrap().last_before,
            Some(qpc(20))
        );
        assert_eq!(
            tracker.observation_gap().unwrap().first_after,
            Some(qpc(30))
        );
        assert_eq!(tracker.pending().unwrap().event, event);
        tracker.resolve(event.id, Resolution::Rejected).unwrap();
        assert_eq!(
            tracker.acknowledge_rejection(event.id),
            Err(TriggerError::InvalidTransition)
        );
        tracker
            .observe(false, qpc(40), Some(audio_gen(99)))
            .unwrap();
        tracker.acknowledge_rejection(event.id).unwrap();
        assert!(tracker.pending().is_none());
    }

    #[test]
    fn stale_ids_and_clock_regression_cannot_change_a_pending_event() {
        let mut tracker = PlcTriggerTracker::new(6).unwrap();
        let event = rising(&mut tracker);
        let stale = TriggerId {
            generation: 5,
            sequence: event.id.sequence,
        };
        assert_eq!(
            tracker.submit(stale, |_| Submission::Submitted),
            Err(TriggerError::WrongTrigger)
        );
        tracker.submit(event.id, |_| Submission::Submitted).unwrap();
        assert_eq!(
            tracker.observe(true, qpc(19), Some(audio_gen(99))),
            Err(TriggerError::ClockChangedOrRegressed)
        );
        assert_eq!(
            tracker.fault_observation(),
            Some(FaultObservation {
                previous_level: Some(true),
                previous_stamp: Some(qpc(20)),
                level: true,
                stamp: qpc(19),
                audio_generation: Some(audio_gen(99)),
            })
        );
        assert_eq!(tracker.pending().unwrap().event, event);
        tracker.resolve(event.id, Resolution::Accepted).unwrap();
        assert_eq!(
            tracker.try_reset(event.id, || ResetOutcome::Confirmed),
            Err(TriggerError::Faulted)
        );
    }

    #[test]
    fn a_high_first_read_after_disconnect_reports_an_unobserved_interval() {
        let mut tracker = PlcTriggerTracker::new(7).unwrap();
        assert_eq!(
            tracker
                .observe(false, qpc(10), Some(audio_gen(99)))
                .unwrap(),
            Observation::Baseline
        );
        tracker.disconnected();
        assert_eq!(
            tracker.observe(true, qpc(20), Some(audio_gen(99))).unwrap(),
            Observation::Reconnected {
                level: true,
                released: None
            }
        );
        assert!(tracker.pending().is_none());
        assert_eq!(
            tracker.observe(true, qpc(30), Some(audio_gen(99))).unwrap(),
            Observation::Unchanged
        );
        assert_eq!(
            tracker.observation_gap(),
            Some(ObservationGap {
                last_before: Some(qpc(10)),
                first_after: Some(qpc(20)),
                last_after: Some(qpc(20)),
                intervals: 1,
                count_saturated: false,
            })
        );
    }

    #[test]
    fn gaps_remain_until_the_exact_closed_snapshot_is_acknowledged() {
        let mut tracker = PlcTriggerTracker::new(8).unwrap();
        tracker
            .observe(false, qpc(10), Some(audio_gen(99)))
            .unwrap();
        tracker.disconnected();
        tracker.disconnected();
        let open = tracker.observation_gap().unwrap();
        assert_eq!(open.intervals, 1);
        assert_eq!(
            tracker.acknowledge_observation_gap(open),
            Err(TriggerError::InvalidTransition)
        );
        tracker
            .observe(false, qpc(20), Some(audio_gen(99)))
            .unwrap();
        let stale = tracker.observation_gap().unwrap();
        tracker.disconnected();
        tracker
            .observe(false, qpc(30), Some(audio_gen(99)))
            .unwrap();
        assert_eq!(
            tracker.acknowledge_observation_gap(stale),
            Err(TriggerError::InvalidTransition)
        );
        let recorded = tracker.observation_gap().unwrap();
        assert_eq!(recorded.intervals, 2);
        assert_eq!(recorded.last_before, Some(qpc(10)));
        assert_eq!(recorded.first_after, Some(qpc(20)));
        assert_eq!(recorded.last_after, Some(qpc(30)));
        tracker.acknowledge_observation_gap(recorded).unwrap();
        assert_eq!(tracker.observation_gap(), None);
    }

    #[test]
    fn normal_polling_does_not_invalidate_a_gap_record_being_saved() {
        let mut tracker = PlcTriggerTracker::new(11).unwrap();
        tracker
            .observe(false, qpc(10), Some(audio_gen(99)))
            .unwrap();
        tracker.disconnected();
        tracker
            .observe(false, qpc(20), Some(audio_gen(99)))
            .unwrap();
        let recorded = tracker.observation_gap().unwrap();
        tracker
            .observe(false, qpc(30), Some(audio_gen(99)))
            .unwrap();
        tracker.acknowledge_observation_gap(recorded).unwrap();
        assert_eq!(tracker.observation_gap(), None);
    }

    #[test]
    fn saturated_gap_can_never_be_cleared_by_an_indistinguishable_snapshot() {
        let mut tracker = PlcTriggerTracker::new(12).unwrap();
        tracker
            .observe(false, qpc(10), Some(audio_gen(99)))
            .unwrap();
        tracker.disconnected();
        tracker.gap.as_mut().unwrap().intervals = u64::MAX;
        tracker
            .observe(false, qpc(20), Some(audio_gen(99)))
            .unwrap();
        tracker.disconnected();
        tracker
            .observe(false, qpc(20), Some(audio_gen(99)))
            .unwrap();
        let saturated = tracker.observation_gap().unwrap();
        assert!(saturated.count_saturated);
        assert_eq!(
            tracker.acknowledge_observation_gap(saturated),
            Err(TriggerError::InvalidTransition)
        );
    }

    #[test]
    fn no_reset_protocol_waits_for_low_without_a_write() {
        let mut tracker = PlcTriggerTracker::new(9).unwrap();
        let event = rising(&mut tracker);
        tracker.submit(event.id, |_| Submission::Submitted).unwrap();
        tracker.resolve(event.id, Resolution::Accepted).unwrap();
        tracker.accept_without_reset(event.id).unwrap();
        assert_eq!(
            tracker
                .observe(false, qpc(30), Some(audio_gen(99)))
                .unwrap(),
            Observation::Released(event.id)
        );
    }

    #[test]
    fn exhausted_sequence_retains_the_unsubmitted_edge() {
        let mut tracker = PlcTriggerTracker::new(10).unwrap();
        tracker.next_sequence = u64::MAX;
        tracker
            .observe(false, qpc(10), Some(audio_gen(99)))
            .unwrap();
        assert_eq!(
            tracker.observe(true, qpc(20), Some(audio_gen(99))),
            Err(TriggerError::SequenceExhausted)
        );
        assert_eq!(
            tracker.overflow().unwrap(),
            DetectedTrigger {
                id: TriggerId {
                    generation: 10,
                    sequence: u64::MAX
                },
                observed: qpc(20),
                audio_generation: Some(audio_gen(99)),
            }
        );
    }

    #[test]
    fn stream_generation_is_frozen_at_observation_even_if_the_stream_reopens() {
        let mut tracker = PlcTriggerTracker::new(13).unwrap();
        tracker
            .observe(false, qpc(10), Some(audio_gen(88)))
            .unwrap();
        let event = match tracker.observe(true, qpc(20), Some(audio_gen(88))).unwrap() {
            Observation::Detected(event) => event,
            value => panic!("{value:?}"),
        };
        let new_stream_generation = 89;
        assert_eq!(
            tracker
                .submit(event.id, |observed| {
                    let audio_trigger = observed.audio_trigger().unwrap();
                    assert_eq!(audio_trigger.generation, 88);
                    assert_ne!(audio_trigger.generation, new_stream_generation);
                    Submission::NotSubmitted
                })
                .unwrap(),
            Submission::NotSubmitted
        );
        assert_eq!(
            tracker.pending().unwrap().event.audio_generation,
            Some(audio_gen(88))
        );

        let mut unbound = PlcTriggerTracker::new(14).unwrap();
        unbound.observe(false, qpc(10), None).unwrap();
        let event = match unbound.observe(true, qpc(20), None).unwrap() {
            Observation::Detected(event) => event,
            value => panic!("{value:?}"),
        };
        assert_eq!(event.audio_trigger(), None);
    }

    #[cfg(windows)]
    #[test]
    fn public_observation_uses_a_fresh_qpc_bound_to_the_active_stream() {
        let marker = crate::audio_generation::ActiveAudioGeneration::new(0);
        marker.publish(audio_gen(21)).unwrap();
        let clock = crate::qpc_alignment::QpcClock::new().unwrap();
        let mut tracker = PlcTriggerTracker::new(15).unwrap();
        assert_eq!(
            tracker
                .observe_bound(marker.stamp_plc_level(false, &clock).unwrap())
                .unwrap(),
            Observation::Baseline
        );
        let event = match tracker
            .observe_bound(marker.stamp_plc_level(true, &clock).unwrap())
            .unwrap()
        {
            Observation::Detected(event) => event,
            value => panic!("{value:?}"),
        };
        assert_eq!(event.audio_trigger().unwrap().generation, 21);
        marker.revoke(audio_gen(21)).unwrap();
        marker.publish(audio_gen(22)).unwrap();
        assert_eq!(event.audio_trigger().unwrap().generation, 21);
    }
}
