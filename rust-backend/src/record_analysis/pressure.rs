//! Shared pressure measurements for windowed WAV analysis.

use crate::dsp::{spl_chunk_frames, DspError, SplDetector, REF_PRESSURE};

use super::{MAX_FFT_SIZE, SPL_CHUNK_SECONDS};

/// A short window contributes one complete observation. For a longer window
/// the final incomplete block contributes to Leq, but has no SPL endpoint.
pub(super) struct SplBlocks {
    detector: SplDetector,
    block: Vec<f64>,
    block_frames: usize,
    completed: u64,
}

impl SplBlocks {
    pub(super) fn new(
        frames: u64,
        rate: f64,
        weighting: &str,
        time_constant: f64,
    ) -> Result<Self, DspError> {
        let detector = SplDetector::new(rate, weighting, time_constant)?;
        let block_frames = (spl_chunk_frames(rate, SPL_CHUNK_SECONDS)? as u64).min(frames) as usize;
        if !(1..=MAX_FFT_SIZE).contains(&block_frames) {
            return Err(DspError::InvalidFftSize);
        }
        let mut block = Vec::new();
        block
            .try_reserve_exact(block_frames)
            .map_err(|_| DspError::AllocationFailed)?;
        Ok(Self {
            detector,
            block,
            block_frames,
            completed: 0,
        })
    }

    pub(super) fn extend(
        &mut self,
        mut samples: &[f64],
        mut observe: impl FnMut(u64, f64),
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), DspError> {
        while !samples.is_empty() {
            let count = samples.len().min(self.block_frames - self.block.len());
            self.block.extend_from_slice(&samples[..count]);
            samples = &samples[count..];
            if self.block.len() == self.block_frames {
                if cancelled() {
                    return Err(DspError::Cancelled);
                }
                let level = self.detector.process(&self.block)?;
                if !level.is_finite() && level != f64::NEG_INFINITY {
                    return Err(DspError::NumericalInstability);
                }
                self.completed += self.block_frames as u64;
                self.block.clear();
                observe(self.completed, level);
            }
        }
        Ok(())
    }
}

/// Compensated squared sum, with the peak of the same calibrated samples.
#[derive(Default)]
pub(super) struct Energy {
    square_sum: f64,
    correction: f64,
    pub(super) peak: f64,
}

impl Energy {
    pub(super) fn extend(&mut self, samples: &[f64]) {
        for &sample in samples {
            self.peak = self.peak.max(sample.abs());
            let increment = sample * sample - self.correction;
            let next = self.square_sum + increment;
            self.correction = (next - self.square_sum) - increment;
            self.square_sum = next;
        }
    }

    pub(super) fn mean_square(&self, frames: u64) -> Result<f64, DspError> {
        let mean = self.square_sum / frames as f64;
        if mean.is_finite() {
            Ok(mean)
        } else {
            Err(DspError::NumericalInstability)
        }
    }

    pub(super) fn leq(&self, frames: u64) -> Result<f64, DspError> {
        let mean = self.mean_square(frames)?;
        Ok(10.0 * (mean / REF_PRESSURE.powi(2)).log10())
    }
}
