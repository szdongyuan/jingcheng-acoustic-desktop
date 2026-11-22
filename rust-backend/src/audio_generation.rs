//! Linearize a software trigger observation against audio stream replacement.
//!
//! This marker is a library primitive, not a production device arbiter. The
//! stream owner must publish only after the stream has started, revoke before
//! stopping it, and use generations that are never reused across restarts.
//! The receiving capture worker must still check its own active generation.
//! A bound software timestamp does not establish a physical trigger time.

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationError {
    AlreadyActive,
    NotActive,
    ReusedOrRegressed,
    OwnerStatePoisoned,
}

pub struct ActiveAudioGeneration {
    active: AtomicU64,
    last_published: Mutex<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BoundObservation<T> {
    observed: T,
    /// None means no stable stream surrounded the observation.
    audio_generation: Option<NonZeroU64>,
}
impl<T> BoundObservation<T> {
    pub fn into_parts(self) -> (T, Option<NonZeroU64>) {
        (self.observed, self.audio_generation)
    }
}

/// One PLC level paired with the QPC sampled for that read. A bound token is
/// consumed once and cannot be cloned into a second synthetic observation.
#[derive(Debug, PartialEq, Eq)]
pub struct PlcLevelAndQpc {
    level: bool,
    qpc: crate::qpc_alignment::TriggerQpc,
}
impl PlcLevelAndQpc {
    pub(crate) fn into_parts(self) -> (bool, crate::qpc_alignment::TriggerQpc) {
        (self.level, self.qpc)
    }
}

impl ActiveAudioGeneration {
    /// Highest generation previously published by this owner, excluding its
    /// newly reserved next generation. Cross-restart uniqueness still depends
    /// on a durable source and a single owner, not on this in-memory marker.
    pub fn new(last_published: u64) -> Self {
        Self {
            active: AtomicU64::new(0),
            last_published: Mutex::new(last_published),
        }
    }

    /// The owner serializes publication with actual device lifecycle changes.
    /// This method does not start the stream or establish that it is healthy.
    pub fn publish(&self, generation: NonZeroU64) -> Result<(), GenerationError> {
        let mut last = self
            .last_published
            .lock()
            .map_err(|_| GenerationError::OwnerStatePoisoned)?;
        if self.active.load(Ordering::SeqCst) != 0 {
            return Err(GenerationError::AlreadyActive);
        }
        if generation.get() <= *last {
            return Err(GenerationError::ReusedOrRegressed);
        }
        *last = generation.get();
        self.active.store(generation.get(), Ordering::SeqCst);
        Ok(())
    }

    /// Revoke before beginning source teardown. This does not itself stop the
    /// source or invalidate already queued commands; the owner checks those.
    pub fn revoke(&self, generation: NonZeroU64) -> Result<(), GenerationError> {
        let _last = self
            .last_published
            .lock()
            .map_err(|_| GenerationError::OwnerStatePoisoned)?;
        if self.active.load(Ordering::SeqCst) != generation.get() {
            return Err(GenerationError::NotActive);
        }
        self.active.store(0, Ordering::SeqCst);
        Ok(())
    }

    /// Take the PLC read-completion QPC inside the two generation reads. A
    /// caller cannot accidentally supply a previously sampled timestamp.
    #[cfg(windows)]
    pub fn stamp_plc_level(
        &self,
        level: bool,
        clock: &crate::qpc_alignment::QpcClock,
    ) -> Result<BoundObservation<PlcLevelAndQpc>, crate::qpc_alignment::AlignmentError> {
        let bound = self.bind_inner(|| clock.stamp());
        Ok(BoundObservation {
            observed: PlcLevelAndQpc {
                level,
                qpc: bound.observed?,
            },
            audio_generation: bound.audio_generation,
        })
    }

    fn bind_inner<T>(&self, observe: impl FnOnce() -> T) -> BoundObservation<T> {
        let before = self.active.load(Ordering::SeqCst);
        let observed = observe();
        let after = self.active.load(Ordering::SeqCst);
        let audio_generation = if before == after {
            NonZeroU64::new(before)
        } else {
            None
        };
        BoundObservation {
            observed,
            audio_generation,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn generation(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    #[test]
    fn binds_only_a_stream_active_throughout_the_observation() {
        let marker = ActiveAudioGeneration::new(5);
        assert_eq!(marker.bind_inner(|| 10).audio_generation, None);
        marker.publish(generation(6)).unwrap();
        assert_eq!(
            marker.bind_inner(|| 20).audio_generation,
            Some(generation(6))
        );
        let changed = marker.bind_inner(|| {
            marker.revoke(generation(6)).unwrap();
            marker.publish(generation(7)).unwrap();
            30
        });
        assert_eq!(changed.observed, 30);
        assert_eq!(changed.audio_generation, None);
        assert_eq!(
            marker.bind_inner(|| 40).audio_generation,
            Some(generation(7))
        );
    }

    #[test]
    fn cannot_reuse_or_revoke_a_different_generation() {
        let marker = ActiveAudioGeneration::new(10);
        assert_eq!(
            marker.publish(generation(10)),
            Err(GenerationError::ReusedOrRegressed)
        );
        marker.publish(generation(11)).unwrap();
        assert_eq!(
            marker.publish(generation(12)),
            Err(GenerationError::AlreadyActive)
        );
        assert_eq!(
            marker.revoke(generation(12)),
            Err(GenerationError::NotActive)
        );
        marker.revoke(generation(11)).unwrap();
        assert_eq!(
            marker.publish(generation(11)),
            Err(GenerationError::ReusedOrRegressed)
        );
        marker.publish(generation(12)).unwrap();
    }
}
