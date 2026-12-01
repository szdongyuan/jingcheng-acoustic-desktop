//! Lock-free output telemetry for backends that report render diagnostics.

use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc,
};

/// Cloneable view of render diagnostics, retained even after the stream is dropped.
#[derive(Clone)]
pub struct OutputDiagnosticsHandle(Arc<Inner>);

struct Inner {
    granted_buffer_frames: u32,
    period_frames: u32,
    mix_sample_rate: u32,
    client_sample_rate: u32,
    autoconvert_used: bool,
    callbacks: AtomicU64,
    render_glitches: AtomicU64,
    max_frames_requested: AtomicU32,
    priority_fallback_warned: AtomicBool,
}

/// Stream configuration and cumulative render counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputDiagnosticsSnapshot {
    pub granted_buffer_frames: u32,
    pub period_frames: u32,
    pub mix_sample_rate: u32,
    pub client_sample_rate: u32,
    pub autoconvert_used: bool,
    pub callbacks: u64,
    pub render_glitches: u64,
    pub max_frames_requested: u32,
    pub priority_fallback_warned: bool,
}

impl OutputDiagnosticsHandle {
    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn new(
        granted_buffer_frames: u32,
        period_frames: u32,
        mix_sample_rate: u32,
        client_sample_rate: u32,
        autoconvert_used: bool,
    ) -> Self {
        Self(Arc::new(Inner {
            granted_buffer_frames,
            period_frames,
            mix_sample_rate,
            client_sample_rate,
            autoconvert_used,
            callbacks: AtomicU64::new(0),
            render_glitches: AtomicU64::new(0),
            max_frames_requested: AtomicU32::new(0),
            priority_fallback_warned: AtomicBool::new(false),
        }))
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn record_render_request(&self, frames_available: u32) {
        let inner = &self.0;
        let prior_callbacks = inner.callbacks.fetch_add(1, Ordering::Relaxed);
        inner
            .max_frames_requested
            .fetch_max(frames_available, Ordering::Relaxed);
        if prior_callbacks > 0 && frames_available >= inner.granted_buffer_frames {
            inner.render_glitches.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(any(test, all(target_os = "windows", feature = "realtime")))]
    pub(crate) fn mark_priority_fallback(&self) {
        self.0.priority_fallback_warned.store(true, Ordering::Relaxed);
    }

    /// Read the latest telemetry. Counters are sampled independently, so a concurrent
    /// render request may be reflected in some counters before others.
    pub fn snapshot(&self) -> OutputDiagnosticsSnapshot {
        let inner = &self.0;
        OutputDiagnosticsSnapshot {
            granted_buffer_frames: inner.granted_buffer_frames,
            period_frames: inner.period_frames,
            mix_sample_rate: inner.mix_sample_rate,
            client_sample_rate: inner.client_sample_rate,
            autoconvert_used: inner.autoconvert_used,
            callbacks: inner.callbacks.load(Ordering::Relaxed),
            render_glitches: inner.render_glitches.load(Ordering::Relaxed),
            max_frames_requested: inner.max_frames_requested.load(Ordering::Relaxed),
            priority_fallback_warned: inner.priority_fallback_warned.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_reports_negotiated_configuration_before_playback() {
        assert_eq!(
            OutputDiagnosticsHandle::new(3840, 480, 48_000, 51_200, true).snapshot(),
            OutputDiagnosticsSnapshot {
                granted_buffer_frames: 3840,
                period_frames: 480,
                mix_sample_rate: 48_000,
                client_sample_rate: 51_200,
                autoconvert_used: true,
                callbacks: 0,
                render_glitches: 0,
                max_frames_requested: 0,
                priority_fallback_warned: false,
            }
        );
    }

    #[test]
    fn counts_full_drains_only_after_the_first_request_and_shares_updates() {
        let handle = OutputDiagnosticsHandle::new(3840, 480, 48_000, 48_000, false);
        let observer = handle.clone();
        for (i, (frames, glitches, max)) in [
            (3840, 0, 3840),
            (480, 0, 3840),
            (3840, 1, 3840),
            (4096, 2, 4096),
            (480, 2, 4096),
        ]
        .into_iter()
        .enumerate()
        {
            handle.record_render_request(frames);
            let snapshot = observer.snapshot();
            assert_eq!(snapshot.callbacks, (i + 1) as u64);
            assert_eq!(snapshot.render_glitches, glitches);
            assert_eq!(snapshot.max_frames_requested, max);
            assert!(!snapshot.priority_fallback_warned);
        }
        handle.mark_priority_fallback();
        drop(handle);
        assert!(observer.snapshot().priority_fallback_warned);
    }
}
