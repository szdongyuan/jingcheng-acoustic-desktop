//! Callback-side evidence for the standalone ASIO output clock.

use super::{capture_integrity, sys, InputSequence, StreamState};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

pub(super) const PRIME_TIMEOUT: Duration = Duration::from_secs(3);
const GENERATION_STEP: u64 = 1 << 32;
const PERIOD_MASK: u64 = GENERATION_STEP - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ClockObservation {
    generation: u64,
    periods: u64,
}

impl ClockObservation {
    pub(super) fn same_generation(self, other: Self) -> bool {
        self.generation == other.generation
    }
}

#[derive(Default)]
pub(super) struct OutputClock {
    // Publish the generation and its period count together. A late data
    // callback must never credit an old period to a new notification epoch.
    progress: AtomicU64,
    confirmed_generation: AtomicU64,
    confirmed_rate: AtomicU32,
}

impl OutputClock {
    pub(super) fn sample_rate(rate: f64) -> Option<u32> {
        ((8_000.0..=384_000.0).contains(&rate) && rate.fract() == 0.0).then(|| rate as u32)
    }

    pub(super) fn observation(&self) -> Option<ClockObservation> {
        let progress = self.progress.load(Ordering::SeqCst);
        (progress != u64::MAX).then_some(ClockObservation {
            generation: progress & !PERIOD_MASK,
            periods: progress & PERIOD_MASK,
        })
    }

    pub(super) fn change(&self) {
        let _ = self
            .progress
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |progress| {
                Some((progress & !PERIOD_MASK).saturating_add(GENERATION_STEP))
            });
    }

    fn record_period(&self, seen: ClockObservation) {
        if seen.periods < PERIOD_MASK {
            let expected = seen.generation | seen.periods;
            let _ = self.progress.compare_exchange(
                expected,
                expected + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
    }

    pub(super) fn confirm(&self, rate: u32, observed: ClockObservation) {
        self.confirmed_generation
            .store(observed.generation, Ordering::Relaxed);
        self.confirmed_rate.store(rate, Ordering::Release);
    }

    pub(super) fn confirmed_rate(&self) -> Option<u32> {
        let rate = self.confirmed_rate.load(Ordering::Acquire);
        let generation = self.confirmed_generation.load(Ordering::Relaxed);
        (rate != 0
            && self
                .observation()
                .is_some_and(|seen| seen.generation == generation))
        .then_some(rate)
    }

    /// Driver rate notifications during silence establish a new epoch. Once
    /// the owner has returned a rate, later divergence invalidates the job.
    pub(super) fn rate_changed(&self, phase: StreamState, rate: f64) -> u32 {
        match phase {
            StreamState::Starting | StreamState::PrimingOutput => {
                self.change();
                0
            }
            _ if Self::sample_rate(rate)
                .is_some_and(|rate| self.confirmed_rate() == Some(rate)) =>
            {
                0
            }
            _ => {
                self.change();
                capture_integrity::CONFIG_CHANGED
            }
        }
    }
}

#[derive(Default)]
pub(super) struct OutputPeriods {
    generation: u64,
    sequence: InputSequence,
}

impl OutputPeriods {
    pub(super) fn inspect(
        &mut self,
        phase: StreamState,
        info: &sys::CallbackInfo,
        frames: i32,
        clock: &OutputClock,
    ) -> Result<bool, u32> {
        let priming = phase == StreamState::PrimingOutput;
        if priming && info.configuration_changed {
            clock.change();
            return Ok(false);
        }
        let seen = clock
            .observation()
            .ok_or(capture_integrity::CONFIG_CHANGED)?;
        let generation = seen.generation;
        if generation != self.generation {
            if !priming {
                return Err(capture_integrity::CONFIG_CHANGED);
            }
            self.generation = generation;
            self.sequence = InputSequence::default();
        }
        let distinct = self.sequence.inspect(info, frames)?;
        if distinct && priming {
            clock.record_period(seen);
        }
        Ok(distinct)
    }
}

#[derive(Default)]
pub(super) struct StartupClockProof {
    first: Option<(u32, ClockObservation)>,
}

impl StartupClockProof {
    /// Two additional, contiguous callbacks must bracket two owner-side
    /// rate observations within a single notification generation.
    pub(super) fn observe(&mut self, rate: Option<u32>, seen: ClockObservation) -> bool {
        if let Some((first_rate, first)) = self.first {
            if rate == Some(first_rate) && seen.generation == first.generation {
                return seen.periods.saturating_sub(first.periods) >= 2;
            }
        }
        self.first = rate.map(|rate| (rate, seen));
        false
    }
}

pub(super) fn check_prime_wait(
    elapsed: Duration,
    cancelled: bool,
    faults: u32,
) -> Result<(), String> {
    if cancelled {
        return Err("ASIO output clock startup cancelled".into());
    }
    if faults != 0 {
        return Err(format!(
            "ASIO output clock startup fault (driver flags {faults})"
        ));
    }
    if elapsed >= PRIME_TIMEOUT {
        return Err(
            "ASIO output did not establish a stable clock and two contiguous periods".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn period(position: Option<u64>, buffer_index: i32) -> sys::CallbackInfo {
        sys::CallbackInfo {
            buffer_index,
            system_time: 100,
            sample_position: position,
            system_time_valid: true,
            sample_rate: None,
            configuration_changed: false,
            callback_flag: 0,
        }
    }

    #[test]
    fn silent_rate_transition_needs_two_distinct_contiguous_periods() {
        let clock = OutputClock::default();
        let mut periods = OutputPeriods::default();
        let mut proof = StartupClockProof::default();
        let priming = StreamState::PrimingOutput;
        assert!(!proof.observe(Some(48_000), clock.observation().unwrap()));
        assert_eq!(clock.rate_changed(priming, 44_100.0), 0);
        assert!(!proof.observe(Some(44_100), clock.observation().unwrap()));
        assert_eq!(
            periods.inspect(priming, &period(Some(0), 0), 256, &clock),
            Ok(true)
        );
        assert_eq!(
            periods.inspect(priming, &period(Some(0), 0), 256, &clock),
            Ok(false)
        );
        assert!(!proof.observe(Some(44_100), clock.observation().unwrap()));
        assert_eq!(
            periods.inspect(priming, &period(Some(256), 1), 256, &clock),
            Ok(true)
        );
        let verified = clock.observation().unwrap();
        assert!(proof.observe(Some(44_100), verified));
        clock.confirm(44_100, verified);
        assert_eq!(clock.rate_changed(StreamState::PrimedOutput, 44_100.0), 0);
        assert_eq!(clock.confirmed_rate(), Some(44_100));
        assert_eq!(
            clock.rate_changed(StreamState::Playing, 48_000.0),
            capture_integrity::CONFIG_CHANGED
        );
        assert_eq!(clock.confirmed_rate(), None);
    }

    #[test]
    fn a_late_period_cannot_cross_a_notification_epoch() {
        let clock = OutputClock::default();
        let before = clock.observation().unwrap();
        clock.change();
        clock.record_period(before);
        let after = clock.observation().unwrap();
        assert!(!after.same_generation(before));
        assert_eq!(after.periods, 0);
    }

    #[test]
    fn a_gap_or_invalid_position_during_silence_never_primes() {
        let clock = OutputClock::default();
        let mut periods = OutputPeriods::default();
        let priming = StreamState::PrimingOutput;
        assert_eq!(
            periods.inspect(priming, &period(None, 0), 64, &clock),
            Err(capture_integrity::TIMESTAMP_INVALID)
        );
        assert_eq!(
            periods.inspect(priming, &period(Some(0), 0), 64, &clock),
            Ok(true)
        );
        assert_eq!(
            periods.inspect(priming, &period(Some(128), 1), 64, &clock),
            Err(capture_integrity::OVERRUN)
        );
        assert_eq!(clock.observation().unwrap().periods, 1);
    }

    #[test]
    fn timeout_cancellation_and_reset_fail_at_the_startup_gate() {
        assert!(check_prime_wait(Duration::ZERO, false, 0).is_ok());
        assert!(check_prime_wait(Duration::ZERO, true, 0)
            .unwrap_err()
            .contains("cancelled"));
        assert!(check_prime_wait(PRIME_TIMEOUT, false, 0)
            .unwrap_err()
            .contains("contiguous"));
        assert!(
            check_prime_wait(Duration::ZERO, false, capture_integrity::RESET)
                .unwrap_err()
                .contains("flags 2")
        );
        assert_eq!(OutputClock::sample_rate(44_100.0), Some(44_100));
        for invalid in [0.0, f64::NAN, 44_100.5, 768_000.0] {
            assert_eq!(OutputClock::sample_rate(invalid), None);
        }
    }
}
