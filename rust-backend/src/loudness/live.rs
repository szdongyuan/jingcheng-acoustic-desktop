//! Short-window, free-field stationary Zwicker loudness for audio preview.
//!
//! The band layout and bandwidth follow the MoSQITo 1.2.1 frequency-domain
//! estimator. The response is evaluated at the actual non-DC FFT bins.

use std::f64::consts::PI;
use std::fmt;
use std::sync::{Arc, OnceLock};

use rustfft::{num_complex::Complex, Fft, FftPlanner};

use super::model::{critical_band_core, spread_on_bark, BANDS};
use super::{LoudnessError, LOUDNESS_SAMPLE_RATE, REF_PRESSURE};

const WINDOW_SAMPLES: usize = 8192;
// Every bandpass response is zero at DC and Nyquist.
const POWER_BINS: usize = WINDOW_SAMPLES / 2 - 1;
const MIN_SOURCE_RATE: u32 = 1_000;
const MAX_SOURCE_RATE: u32 = 384_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveLoudnessError {
    InvalidSampleRate,
    InvalidWindow,
    InvalidCalibration,
    NonFiniteInput,
    LowFrequencyLevelOutOfRange,
    NumericalOverflow,
}

impl fmt::Display for LiveLoudnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidSampleRate => "live loudness supports sample rates from 1 to 384 kHz",
            Self::InvalidWindow => "live loudness needs a complete native-rate window",
            Self::InvalidCalibration => "live loudness needs finite nonzero microphone calibration",
            Self::NonFiniteInput => "live loudness input contains a non-finite sample",
            Self::LowFrequencyLevelOutOfRange => {
                "loudness model supports levels up to 120 dB in its 25–250 Hz bands"
            }
            Self::NumericalOverflow => "live loudness calculation overflowed",
        })
    }
}

impl std::error::Error for LiveLoudnessError {}

/// A reusable stationary loudness estimator for complete, contiguous windows.
///
/// Prepare it on a preview worker. Each call is independent of previous
/// windows and reuses the same transforms, scratch, and weighting data.
pub struct LiveLoudness {
    native_frames: usize,
    basis: &'static StationaryBasis,
    resampler: Option<FourierResampler>,
    spectrum: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
    power: Vec<f64>,
}

impl LiveLoudness {
    /// Native frames covering 8192 samples at 48 kHz, rounded upward.
    pub fn window_frames(sample_rate: u32) -> Option<usize> {
        (MIN_SOURCE_RATE..=MAX_SOURCE_RATE)
            .contains(&sample_rate)
            .then(|| {
                (WINDOW_SAMPLES as u64 * u64::from(sample_rate))
                    .div_ceil(u64::from(LOUDNESS_SAMPLE_RATE)) as usize
            })
    }

    pub fn new(sample_rate: u32) -> Result<Self, LiveLoudnessError> {
        let native_frames =
            Self::window_frames(sample_rate).ok_or(LiveLoudnessError::InvalidSampleRate)?;
        // Match the legacy Fourier conversion and retain its last 8192
        // samples. Rounding the native length upward ensures a full window.
        let target_frames = (native_frames as f64 * f64::from(LOUDNESS_SAMPLE_RATE)
            / f64::from(sample_rate))
        .round_ties_even() as usize;
        let basis = StationaryBasis::shared();
        let resampler = (native_frames != target_frames)
            .then(|| FourierResampler::new(native_frames, target_frames));
        Ok(Self {
            native_frames,
            basis,
            resampler,
            spectrum: vec![Complex::default(); WINDOW_SAMPLES],
            scratch: vec![Complex::default(); basis.fft.get_inplace_scratch_len()],
            power: vec![0.0; POWER_BINS],
        })
    }

    /// Measure calibrated loudness in sones. The input samples represent
    /// voltage, and a signed calibration value can encode microphone polarity.
    pub fn measure(
        &mut self,
        samples: &[f32],
        sensitivity_pa_per_v: f64,
    ) -> Result<f64, LiveLoudnessError> {
        if samples.len() != self.native_frames {
            return Err(LiveLoudnessError::InvalidWindow);
        }
        let sensitivity = sensitivity_pa_per_v.abs();
        if !sensitivity.is_finite() || sensitivity == 0.0 {
            return Err(LiveLoudnessError::InvalidCalibration);
        }
        let mut peak = 0.0_f32;
        for &sample in samples {
            if !sample.is_finite() {
                return Err(LiveLoudnessError::NonFiniteInput);
            }
            peak = peak.max(sample.abs());
        }
        if peak == 0.0 {
            return Ok(0.0);
        }
        if !(f64::from(peak) * sensitivity).is_finite() {
            return Err(LiveLoudnessError::NumericalOverflow);
        }

        if let Some(resampler) = &mut self.resampler {
            let resampled = resampler.resample(samples);
            let start = resampled.len() - WINDOW_SAMPLES;
            self.basis.window_signal(
                &mut self.spectrum,
                resampled[start..].iter().map(|sample| sample.re),
            );
        } else {
            let start = samples.len() - WINDOW_SAMPLES;
            self.basis.window_signal(
                &mut self.spectrum,
                samples[start..].iter().copied().map(f64::from),
            );
        }
        self.basis
            .fft
            .process_with_scratch(&mut self.spectrum, &mut self.scratch);
        let rms_power_scale = 2.0 / (WINDOW_SAMPLES as f64).powi(2);
        for (power, bin) in self.power.iter_mut().zip(&self.spectrum[1..=POWER_BINS]) {
            *power = bin.norm_sqr() * rms_power_scale;
        }

        // Apply calibration in the log domain after measuring voltage power.
        // This is the same linear gain on every bin and avoids squaring a
        // very large or very small Pa/V value.
        let reference_db = 20.0 * (sensitivity.log10() - self.basis.reference_log10);
        let levels = self.basis.weights.each_ref().map(|weights| {
            let band_power = self
                .power
                .iter()
                .zip(weights)
                .map(|(power, weight)| power * weight)
                .sum::<f64>();
            10.0 * band_power.log10() + reference_db
        });
        let core = critical_band_core(&levels).map_err(|error| match error {
            LoudnessError::LowFrequencyLevelOutOfRange => {
                LiveLoudnessError::LowFrequencyLevelOutOfRange
            }
            _ => LiveLoudnessError::NumericalOverflow,
        })?;
        let sones = spread_on_bark(&core);
        if sones.is_finite() {
            Ok(sones)
        } else {
            Err(LiveLoudnessError::NumericalOverflow)
        }
    }
}

struct StationaryBasis {
    fft: Arc<dyn Fft<f64>>,
    window: Vec<f64>,
    weights: [Vec<f64>; BANDS],
    reference_log10: f64,
}

impl StationaryBasis {
    fn shared() -> &'static Self {
        static BASIS: OnceLock<StationaryBasis> = OnceLock::new();
        BASIS.get_or_init(|| {
            let mut window: Vec<f64> = (0..WINDOW_SAMPLES)
                .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / (WINDOW_SAMPLES - 1) as f64).cos())
                .collect();
            let window_rms =
                (window.iter().map(|x| x * x).sum::<f64>() / WINDOW_SAMPLES as f64).sqrt();
            for weight in &mut window {
                *weight /= window_rms;
            }
            let warped_bins: Vec<f64> = (1..=POWER_BINS)
                .map(|i| (PI * i as f64 / WINDOW_SAMPLES as f64).tan())
                .collect();

            // MoSQITo's order-3 design uses base-10 third-octave centers and
            // the bandwidth quotient correction for a third-order prototype.
            let edge_ratio = 2.0_f64.powf(1.0 / 6.0);
            let order_factor = PI / 6.0;
            let q = (order_factor / order_factor.sin()) / (edge_ratio - 1.0 / edge_ratio);
            let alpha = (1.0 + (1.0 + 4.0 * q * q).sqrt()) / (2.0 * q);
            let scale = PI / f64::from(LOUDNESS_SAMPLE_RATE);
            let weights = std::array::from_fn(|band| {
                let center_hz = 1000.0 * 10.0_f64.powf((band as f64 - 16.0) / 10.0);
                let low = (scale * center_hz / alpha).tan();
                let high = (scale * center_hz * alpha).tan();
                let center_square = low * high;
                let bandwidth = high - low;
                warped_bins
                    .iter()
                    .map(|&bin| {
                        // Evaluate the bilinear-transform Butterworth response
                        // directly, avoiding SOS construction and bin shifts.
                        let prototype = (bin * bin - center_square) / (bandwidth * bin);
                        1.0 / (1.0 + prototype.powi(6))
                    })
                    .collect()
            });

            StationaryBasis {
                fft: FftPlanner::new().plan_fft_forward(WINDOW_SAMPLES),
                window,
                weights,
                reference_log10: REF_PRESSURE.log10(),
            }
        })
    }

    fn window_signal(&self, spectrum: &mut [Complex<f64>], samples: impl Iterator<Item = f64>) {
        for ((bin, weight), sample) in spectrum.iter_mut().zip(&self.window).zip(samples) {
            *bin = Complex::new(sample * weight, 0.0);
        }
    }
}

/// Real-valued Fourier resampling with the shorter transform's Nyquist bin
/// split or merged as appropriate. The buffers belong to one preview worker.
struct FourierResampler {
    forward: Arc<dyn Fft<f64>>,
    inverse: Arc<dyn Fft<f64>>,
    input: Vec<Complex<f64>>,
    output: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
}

impl FourierResampler {
    fn new(input_frames: usize, output_frames: usize) -> Self {
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(input_frames);
        let inverse = planner.plan_fft_inverse(output_frames);
        let scratch_len = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());
        Self {
            forward,
            inverse,
            input: vec![Complex::default(); input_frames],
            output: vec![Complex::default(); output_frames],
            scratch: vec![Complex::default(); scratch_len],
        }
    }

    fn resample(&mut self, samples: &[f32]) -> &[Complex<f64>] {
        for (slot, &sample) in self.input.iter_mut().zip(samples) {
            *slot = Complex::new(f64::from(sample), 0.0);
        }
        self.forward
            .process_with_scratch(&mut self.input, &mut self.scratch);

        let source_frames = self.input.len();
        let target_frames = self.output.len();
        let shared_frames = source_frames.min(target_frames);
        let paired_bins = (shared_frames - 1) / 2;
        self.output.fill(Complex::default());
        self.output[..=paired_bins].copy_from_slice(&self.input[..=paired_bins]);
        self.output[target_frames - paired_bins..]
            .copy_from_slice(&self.input[source_frames - paired_bins..]);
        if shared_frames % 2 == 0 {
            let nyquist = shared_frames / 2;
            if target_frames < source_frames {
                self.output[nyquist] = Complex::new(2.0 * self.input[nyquist].re, 0.0);
            } else {
                let half = Complex::new(0.5 * self.input[nyquist].re, 0.0);
                self.output[nyquist] = half;
                self.output[target_frames - nyquist] = half;
            }
        }
        self.inverse
            .process_with_scratch(&mut self.output, &mut self.scratch);
        let scale = 1.0 / source_frames as f64;
        for sample in &mut self.output {
            sample.re *= scale;
        }
        &self.output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::{FRAC_PI_2, SQRT_2, TAU};

    fn tone(rate: u32, hz: f64, db: f64, phase: f64) -> Vec<f32> {
        let peak = SQRT_2 * REF_PRESSURE * 10.0_f64.powf(db / 20.0);
        (0..LiveLoudness::window_frames(rate).unwrap())
            .map(|i| (peak * (TAU * hz * i as f64 / f64::from(rate) + phase).sin()) as f32)
            .collect()
    }

    #[test]
    fn corrected_stationary_reference_covers_low_bands_and_native_rates() {
        // Generated independently with SciPy 1.16.3 resample, butter(3)
        // and sosfreqz at the real FFT bins, and MoSQITo 1.2.1 core/slopes.
        // At 31.5 Hz the shifted legacy response gave about 5.08 sones.
        // Measuring the actual bin yields about 7.160.
        let cases = [
            (48_000, 31.5, 94.0, 0.0, 7.160),
            (48_000, 50.0, 94.0, 0.0, 16.090),
            (48_000, 1000.0, 94.0, 0.0, 43.410),
            (48_000, 12_500.0, 75.0, 0.0, 3.094),
            (44_100, 31.5, 94.0, 0.0, 7.160),
            (44_100, 12_500.0, 75.0, 0.0, 3.094),
            (8_000, 4000.0, 72.0, FRAC_PI_2, 14.067),
            (1_000, 31.5, 94.0, 0.0, 7.927),
            (384_000, 8000.0, 75.0, 0.0, 9.305),
            (383_909, 8000.0, 75.0, 0.0, 9.305),
        ];
        for (rate, hz, level, phase, expected) in cases {
            let mut meter = LiveLoudness::new(rate).unwrap();
            let sones = meter.measure(&tone(rate, hz, level, phase), 1.0).unwrap();
            assert!(
                (sones - expected).abs() < 0.006,
                "{rate} Hz input, {hz} Hz at {level} dB: {sones} != {expected}"
            );
        }
    }

    #[test]
    fn downsampling_rejects_tones_that_would_alias_into_audible_bands() {
        let rate = 96_000;
        // Exactly periodic in the native window. Dropping alternate inputs
        // would turn this ultrasonic tone into a strong audible component.
        let input = tone(rate, 41_015.625, 94.0, 0.0);
        let mut meter = LiveLoudness::new(rate).unwrap();
        assert_eq!(meter.measure(&input, 1.0), Ok(0.0));
    }

    #[test]
    fn rounded_equal_length_conversion_keeps_the_last_8192_samples() {
        let mut native = LiveLoudness::new(48_000).unwrap();
        let mut nearby_rate = LiveLoudness::new(48_001).unwrap();
        let mut input = vec![0.0; 8193];
        input[1] = 1e6;
        // The first retained sample is exactly on the zero-valued Hann edge.
        assert!(native.measure(&input[..8192], 1.0).unwrap() > 0.0);
        assert_eq!(nearby_rate.measure(&input, 1.0), Ok(0.0));
    }

    #[test]
    fn voltage_calibration_is_signed_and_each_measurement_is_independent() {
        let rate = 44_100;
        let input = tone(rate, 1000.0, 74.0, 0.0);
        let mut meter = LiveLoudness::new(rate).unwrap();
        let measured = meter.measure(&input, 10.0).unwrap();
        assert!((measured - 43.410).abs() < 0.006);
        assert_eq!(meter.measure(&input, -10.0), Ok(measured));
        assert_eq!(meter.measure(&vec![-0.0; input.len()], 10.0), Ok(0.0));
        assert_eq!(meter.measure(&input, 10.0), Ok(measured));
        assert_eq!(meter.measure(&input, f64::MIN_POSITIVE), Ok(0.0));
    }

    #[test]
    fn rejects_invalid_windows_calibration_and_overflows() {
        assert_eq!(LiveLoudness::window_frames(1_000), Some(171));
        assert_eq!(LiveLoudness::window_frames(44_100), Some(7527));
        assert_eq!(LiveLoudness::window_frames(48_000), Some(8192));
        assert_eq!(LiveLoudness::window_frames(384_000), Some(65_536));
        for rate in [0, 999, 384_001, u32::MAX] {
            assert_eq!(LiveLoudness::window_frames(rate), None);
            assert!(matches!(
                LiveLoudness::new(rate),
                Err(LiveLoudnessError::InvalidSampleRate)
            ));
        }
        let mut meter = LiveLoudness::new(48_000).unwrap();
        let mut input = vec![0.0; WINDOW_SAMPLES];
        assert_eq!(
            meter.measure(&input[..WINDOW_SAMPLES - 1], 1.0),
            Err(LiveLoudnessError::InvalidWindow)
        );
        for gain in [0.0, -0.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                meter.measure(&input, gain),
                Err(LiveLoudnessError::InvalidCalibration)
            );
        }
        input[WINDOW_SAMPLES - 1] = f32::NAN;
        assert_eq!(
            meter.measure(&input, 1.0),
            Err(LiveLoudnessError::NonFiniteInput)
        );
        input[WINDOW_SAMPLES - 1] = f32::MAX;
        assert_eq!(
            meter.measure(&input, f64::MAX),
            Err(LiveLoudnessError::NumericalOverflow)
        );
        assert_eq!(
            meter.measure(&tone(48_000, 125.0, 130.0, 0.0), 1.0),
            Err(LiveLoudnessError::LowFrequencyLevelOutOfRange)
        );
    }
}
