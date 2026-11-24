//! Input integrity signals for the locally maintained Windows backends.
//!
//! This is an additive downstream extension to CPAL 0.18.2. The bits are
//! sticky for the lifetime of a stream. They do not prove that a driver can
//! report every physical loss. After taking a handle, drop the stream and wait
//! for `is_quiescent()` before making a final integrity decision.

use std::sync::{Arc, atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering}};

pub const OVERRUN: u32 = 1 << 0;
pub const RESET: u32 = 1 << 1;
pub const RESYNC: u32 = 1 << 2;
pub const CONFIG_CHANGED: u32 = 1 << 3;
pub const STREAM_ERROR: u32 = 1 << 4;
pub const TIMESTAMP_INVALID: u32 = 1 << 5;
/// A WASAPI packet could not be released; `STREAM_ERROR` is also set.
pub const RELEASE_FAILED: u32 = 1 << 6;
/// Warning only: raising the audio thread priority failed. This alone does not
/// indicate missing samples; monitor `faults()` for actual capture faults.
pub const REALTIME_PRIORITY_UNAVAILABLE: u32 = 1 << 0;

/// First sticky error stage. `hresult` is zero if no native code is available.
pub mod stage {
    pub const BAD_ACK: u32 = 1;
    pub const THREAD_PANIC: u32 = 2;
    pub const CONTROL: u32 = 3;
    pub const WAIT: u32 = 4;
    pub const NEXT_PACKET: u32 = 5;
    pub const GET_BUFFER: u32 = 6;
    pub const PACKET_FORMAT: u32 = 7;
    pub const CLOCK_POSITION: u32 = 8;
    pub const RELEASE_BUFFER: u32 = 9;
    pub const POSITION_OVERFLOW: u32 = 10;
    pub const CALLBACK_QPC: u32 = 11;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureDiagnostic {
    pub stage: u32,
    pub hresult: i32,
    pub context_a: u64,
    pub context_b: u64,
}

struct State {
    faults: AtomicU32,
    warnings: AtomicU32,
    callbacks_alive: AtomicU32,
    external: Option<ExternalMonitor>,
    clean_prefix: Option<AtomicU64>,
    accepted_prefix: AtomicU64,
    diagnostic_stage: AtomicU32,
    diagnostic_hresult: AtomicI32,
    diagnostic_a: AtomicU64,
    diagnostic_b: AtomicU64,
}

struct ExternalMonitor {
    generation: fn() -> u64,
    active: fn() -> usize,
    baseline: u64,
    reset_generation: Option<fn() -> u64>,
    reset_baseline: u64,
}

impl Default for State {
    fn default() -> Self {
        Self { faults: AtomicU32::new(0), warnings: AtomicU32::new(0),
            callbacks_alive: AtomicU32::new(0), external: None, clean_prefix: None,
            accepted_prefix: AtomicU64::new(0), diagnostic_stage: AtomicU32::new(0),
            diagnostic_hresult: AtomicI32::new(0), diagnostic_a: AtomicU64::new(0), diagnostic_b: AtomicU64::new(0) }
    }
}

/// Cloneable, lock-free view retained after the input stream has been dropped.
#[derive(Clone, Default)]
pub struct CaptureIntegrityHandle {
    state: Arc<State>,
}

impl CaptureIntegrityHandle {
    /// Latched faults; no operation clears them.
    pub fn faults(&self) -> u32 {
        if let Some(external) = &self.state.external {
            let generation = (external.generation)();
            if generation == u64::MAX || generation != external.baseline {
                self.latch(OVERRUN);
            }
            if let Some(reset) = external.reset_generation {
                let current = reset();
                if current == u64::MAX || current != external.reset_baseline {
                    self.latch(RESET);
                }
            }
        }
        self.state.faults.load(Ordering::Acquire)
    }

    /// Sticky performance warnings, kept separate from recording faults.
    pub fn warnings(&self) -> u32 { self.state.warnings.load(Ordering::Acquire) }

    /// First recorded diagnostic; read from the control/worker thread.
    pub fn diagnostic(&self) -> Option<CaptureDiagnostic> {
        let stage = self.state.diagnostic_stage.load(Ordering::Acquire);
        if stage == 0 || stage == u32::MAX { return None; }
        Some(CaptureDiagnostic { stage,
            hresult: self.state.diagnostic_hresult.load(Ordering::Relaxed),
            context_a: self.state.diagnostic_a.load(Ordering::Relaxed),
            context_b: self.state.diagnostic_b.load(Ordering::Relaxed) })
    }

    /// For a WASAPI or certified ASIO input only, the exclusive end frame of
    /// the last contiguous, flag-checked packet whose callback returned and
    /// whose buffer release / subsequent-period check succeeded and the
    /// application acknowledged that exact contiguous block as accepted. Other
    /// hosts/default endpoints return None. This is not proof that those
    /// frames were persisted or committed.
    pub fn clean_through_frames(&self) -> Option<u64> {
        self.state.clean_prefix.as_ref().map(|prefix| prefix.load(Ordering::Acquire))
    }

    /// Called from the input data callback only after the entire block has
    /// entered the application's lossless queue. Indices must start at zero and
    /// match the contiguous input timeline. None means the host has no prefix
    /// support; Some(false) latches a fault for an invalid acknowledgement.
    pub fn acknowledge_input_block(&self, start: u64, end: u64) -> Option<bool> {
        self.state.clean_prefix.as_ref()?;
        let valid = end > start && self.state.accepted_prefix
            .compare_exchange(start, end, Ordering::AcqRel, Ordering::Acquire).is_ok();
        if !valid { self.latch_diagnostic(STREAM_ERROR, stage::BAD_ACK, 0, start, end); }
        Some(valid)
    }

    /// True only after all tracked data/event callback closures have gone away.
    /// Do not treat `pause()` as a barrier: drop the stream first.
    pub fn is_quiescent(&self) -> bool {
        if self.state.callbacks_alive.load(Ordering::Acquire) != 0 { return false; }
        if self.state.external.as_ref().is_some_and(|external| (external.active)() != 0) { return false; }
        self.state.callbacks_alive.load(Ordering::Acquire) == 0
    }

    #[cfg(all(target_os = "windows", feature = "asio"))]
    pub(crate) fn with_external(generation: fn() -> u64, active: fn() -> usize) -> Self {
        let baseline = generation();
        Self { state: Arc::new(State { external: Some(ExternalMonitor { generation, active, baseline, reset_generation: None, reset_baseline: 0 }), ..State::default() }) }
    }

    #[cfg(all(target_os = "windows", feature = "asio"))]
    pub(crate) fn with_external_prefix(
        generation: fn() -> u64,
        active: fn() -> usize,
        reset_generation: fn() -> u64,
    ) -> Self {
        let baseline = generation();
        let reset_baseline = reset_generation();
        Self {
            state: Arc::new(State {
                external: Some(ExternalMonitor {
                    generation,
                    active,
                    baseline,
                    reset_generation: Some(reset_generation),
                    reset_baseline,
                }),
                clean_prefix: Some(AtomicU64::new(0)),
                ..State::default()
            }),
        }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn with_wasapi_prefix() -> Self {
        Self { state: Arc::new(State { clean_prefix: Some(AtomicU64::new(0)), ..State::default() }) }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn publish_clean_through(&self, start: u64, end: u64) {
        if let Some(prefix) = &self.state.clean_prefix {
            // Once any callback is not acknowledged, the coordinate systems
            // may differ; never resume publishing a later prefix.
            if prefix.load(Ordering::Acquire) == start
                && self.state.accepted_prefix.load(Ordering::Acquire) == end {
                prefix.store(end, Ordering::Release);
            }
        }
    }

    pub(crate) fn latch(&self, bits: u32) {
        self.state.faults.fetch_or(bits, Ordering::AcqRel);
    }

    pub(crate) fn latch_diagnostic(&self, bits: u32, stage: u32, hresult: i32, a: u64, b: u64) {
        if self.state.diagnostic_stage.compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            self.state.diagnostic_hresult.store(hresult, Ordering::Relaxed);
            self.state.diagnostic_a.store(a, Ordering::Relaxed);
            self.state.diagnostic_b.store(b, Ordering::Relaxed);
            self.state.diagnostic_stage.store(stage, Ordering::Release);
        }
        self.latch(bits);
    }

    #[cfg(any(feature = "realtime", test))]
    pub(crate) fn warn(&self, bits: u32) {
        self.state.warnings.fetch_or(bits, Ordering::AcqRel);
    }

    pub(crate) fn callback_guard(&self) -> CallbackGuard {
        self.state.callbacks_alive.fetch_add(1, Ordering::AcqRel);
        CallbackGuard { state: Arc::clone(&self.state) }
    }
}

/// Held by callback closures, including ASIO event callbacks that may have been
/// cloned by asio-sys before deregistration. This ensures the final consumer
/// can distinguish removal from completion of in-flight notifications.
pub(crate) struct CallbackGuard { state: Arc<State> }
impl Drop for CallbackGuard {
    fn drop(&mut self) { self.state.callbacks_alive.fetch_sub(1, Ordering::AcqRel); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn faults_latch_and_quiescence_waits_for_all_callback_owners() {
        let handle = CaptureIntegrityHandle::default();
        let first = handle.callback_guard();
        let second = handle.callback_guard();
        assert!(!handle.is_quiescent());
        let worker = handle.clone();
        std::thread::spawn(move || worker.latch(OVERRUN | RESET)).join().unwrap();
        handle.latch(RESYNC);
        handle.warn(REALTIME_PRIORITY_UNAVAILABLE);
        assert_eq!(handle.faults(), OVERRUN | RESET | RESYNC);
        assert_eq!(handle.warnings(), REALTIME_PRIORITY_UNAVAILABLE);
        drop(first);
        assert!(!handle.is_quiescent());
        drop(second);
        assert!(handle.is_quiescent());
    }

    #[test]
    fn late_cloned_callback_stays_nonquiescent_and_latches_after_last_data() {
        let handle = CaptureIntegrityHandle::default();
        let guard = handle.callback_guard();
        let callback_handle = handle.clone();
        let callback = std::sync::Arc::new(move || {
            let _keep_alive = &guard;
            callback_handle.latch(OVERRUN);
        });
        let dispatched_before_removal = callback.clone();
        drop(callback); // unregisters, but dispatcher still owns a clone
        assert!(!handle.is_quiescent());
        assert_eq!(handle.faults(), 0);
        dispatched_before_removal();
        drop(dispatched_before_removal);
        assert!(handle.is_quiescent());
        assert_eq!(handle.faults(), OVERRUN);
    }

    #[test]
    fn diagnostic_is_published_atomically_and_preserves_first_failure() {
        let handle = CaptureIntegrityHandle::default();
        let writer = handle.clone();
        std::thread::spawn(move || writer.latch_diagnostic(STREAM_ERROR, stage::GET_BUFFER,
            -42, 17, 29)).join().unwrap();
        handle.latch_diagnostic(STREAM_ERROR, stage::RELEASE_BUFFER, -99, 1, 2);
        assert_eq!(handle.diagnostic(), Some(CaptureDiagnostic { stage: stage::GET_BUFFER,
            hresult: -42, context_a: 17, context_b: 29 }));
        assert_ne!(handle.faults() & STREAM_ERROR, 0);
    }

    #[cfg(all(target_os = "windows", feature = "asio"))]
    #[test]
    fn late_dispatch_loss_is_visible_after_inflight_barrier() {
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        static GENERATION: AtomicU64 = AtomicU64::new(7);
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        fn generation() -> u64 { GENERATION.load(Ordering::Acquire) }
        fn active() -> usize { ACTIVE.load(Ordering::Acquire) }
        let handle = CaptureIntegrityHandle::with_external(generation, active);
        let callback = handle.callback_guard();
        ACTIVE.store(1, Ordering::Release);
        drop(callback); // final data callback unregistered while event dispatch is in flight
        assert!(!handle.is_quiescent());
        GENERATION.fetch_add(1, Ordering::AcqRel);
        ACTIVE.store(0, Ordering::Release);
        assert!(handle.is_quiescent());
        assert_eq!(handle.faults(), OVERRUN);
    }

    #[cfg(all(target_os = "windows", feature = "asio"))]
    #[test]
    fn external_prefix_certifies_sequential_blocks_and_latches_reset() {
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        static GEN: AtomicU64 = AtomicU64::new(1);
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        static RESET_GEN: AtomicU64 = AtomicU64::new(3);
        fn gen() -> u64 { GEN.load(Ordering::Acquire) }
        fn active() -> usize { ACTIVE.load(Ordering::Acquire) }
        fn reset() -> u64 { RESET_GEN.load(Ordering::Acquire) }

        let handle = CaptureIntegrityHandle::with_external_prefix(gen, active, reset);
        assert_eq!(handle.clean_through_frames(), Some(0));
        assert_eq!(handle.faults(), 0);

        // Publish is gated on application acknowledgement.
        handle.publish_clean_through(0, 64);
        assert_eq!(handle.clean_through_frames(), Some(0));

        assert_eq!(handle.acknowledge_input_block(0, 64), Some(true));
        handle.publish_clean_through(0, 64);
        assert_eq!(handle.clean_through_frames(), Some(64));

        // Mismatched range does not advance.
        handle.publish_clean_through(32, 64);
        assert_eq!(handle.clean_through_frames(), Some(64));

        RESET_GEN.fetch_add(1, Ordering::AcqRel);
        assert_ne!(handle.faults() & RESET, 0);
    }
}
