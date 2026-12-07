//! Causal acoustic preview on the display worker. One detector consumes one
//! contiguous PCM channel, independently of the source's packet boundaries.

use std::f64::consts::TAU;

use crate::dsp::{a_weighting, c_weighting, DspError, REF_PRESSURE};

const REFERENCE_HZ: f64 = 1000.0;
pub(crate) const MIN_WEIGHTED_RATE: u32 = 3000;
const A_CORNERS_HZ: [f64; 6] = [20.6, 20.6, 107.7, 737.9, 12_194.0, 12_194.0];
const C_CORNERS_HZ: [f64; 4] = [20.6, 20.6, 12_194.0, 12_194.0];

/// Exponentially time-weighted sound pressure in dB re 20 µPa.
///
/// A/C weighting requires at least 3 kHz to resolve the normalization and
/// upper-band fit frequencies. Z weighting accepts any positive rate. A
/// finite nonzero calibration is required. Its sign expresses polarity.
/// The first 50 ms of weighted PCM seed the power average.
#[derive(Debug)]
pub struct LiveSpl {
    filter: WeightingFilter,
    calibration_db: f64,
    decay: f64,
    mix: f64,
    mean_square: f64,
    observation_frames: u32,
    valid_frames: u32,
}

impl LiveSpl {
    pub fn new(
        sample_rate: u32,
        weighting: &str,
        time_constant: f64,
        sensitivity_pa_per_v: f64,
    ) -> Result<Self, DspError> {
        if sample_rate == 0 {
            return Err(DspError::InvalidSampleRate);
        }
        if !time_constant.is_finite() || time_constant <= 0.0 {
            return Err(DspError::InvalidTimeConstant);
        }
        if !sensitivity_pa_per_v.is_finite() || sensitivity_pa_per_v == 0.0 {
            return Err(DspError::InvalidSensitivity);
        }
        let filter = WeightingFilter::for_weighting(sample_rate, weighting)?;
        let step = (-1.0 / f64::from(sample_rate)) / time_constant;
        Ok(Self {
            filter,
            // The linear filter and squaring commute with a constant gain.
            // Apply the calibration in dB to keep the power calculation bounded.
            calibration_db: 20.0 * (sensitivity_pa_per_v.abs().log10() - REF_PRESSURE.log10()),
            decay: step.exp(),
            mix: -step.exp_m1(),
            mean_square: 0.0,
            observation_frames: sample_rate.div_ceil(20),
            valid_frames: 0,
        })
    }

    /// Advance by one sample. A non-finite value breaks continuity.
    pub fn push(&mut self, pcm: f32) {
        if !pcm.is_finite() {
            self.reset();
            return;
        }
        let pressure = self.filter.push(f64::from(pcm));
        let square = pressure * pressure;
        if !self.has_observation() {
            self.valid_frames += 1;
            self.mean_square += (square - self.mean_square) / f64::from(self.valid_frames);
            return;
        }
        let power = self.decay * self.mean_square + self.mix * square;
        // A subnormal decay tail can round to the same value indefinitely.
        self.mean_square = if square == 0.0 && power.is_subnormal() {
            0.0
        } else {
            power
        };
    }

    /// At least 50 ms of contiguous valid PCM has arrived since the last gap.
    pub fn has_observation(&self) -> bool {
        self.valid_frames == self.observation_frames
    }

    /// A finite reading after the minimum observation, or `None` for silence.
    pub fn level_db(&self) -> Option<f64> {
        (self.has_observation() && self.mean_square > 0.0)
            .then(|| 10.0 * self.mean_square.log10() + self.calibration_db)
            .filter(|level| level.is_finite())
    }

    /// Discard all filter and detector history at a discontinuity.
    pub fn reset(&mut self) {
        for section in &mut self.filter.sections[..self.filter.len] {
            section.delay = 0.0;
        }
        self.mean_square = 0.0;
        self.valid_frames = 0;
    }
}

#[derive(Debug, Default)]
pub(crate) struct WeightingFilter {
    sections: [FirstOrder; 6],
    len: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct FirstOrder {
    pole: f64,
    b0: f64,
    b1: f64,
    delay: f64,
}

impl WeightingFilter {
    pub(crate) fn for_weighting(sample_rate: u32, weighting: &str) -> Result<Self, DspError> {
        match weighting {
            "A" => Self::matched_z(sample_rate, &A_CORNERS_HZ, a_weighting),
            "C" => Self::matched_z(sample_rate, &C_CORNERS_HZ, c_weighting),
            "Z" if sample_rate > 0 => Ok(Self::default()),
            "Z" => Err(DspError::InvalidSampleRate),
            _ => Err(DspError::InvalidWeighting),
        }
    }

    fn matched_z(
        sample_rate: u32,
        corners_hz: &[f64],
        analog_db: fn(f64) -> f64,
    ) -> Result<Self, DspError> {
        if sample_rate < MIN_WEIGHTED_RATE {
            return Err(DspError::InvalidSampleRate);
        }
        let rate = f64::from(sample_rate);
        let sin_squared = |frequency: f64| (0.5 * TAU * frequency / rate).sin().powi(2);
        let reference = sin_squared(REFERENCE_HZ);
        // Fit inside Nyquist for low rates and near the top of the acoustic
        // band for higher rates. The 19 kHz anchor balances residual error
        // through 20 kHz at 44.1 and 48 kHz.
        let fit_hz = (0.46 * rate).min(19_000.0);
        let fit = sin_squared(fit_hz);
        let dc_zeros = corners_hz.len() - 2;
        let mut filter = Self {
            len: corners_hz.len(),
            ..Self::default()
        };
        let mut uncorrected_fit = 1.0;
        for (index, (&corner, section)) in corners_hz.iter().zip(&mut filter.sections).enumerate() {
            // An analog pole at −2πf maps to exp(−2πf/fs). The zeros at
            // analog DC map to z=1. A zero at z=0 has a flat unit magnitude.
            section.pole = (-TAU * corner / rate).exp();
            let zero = if index < dc_zeros { 1.0 } else { 0.0 };
            uncorrected_fit *= response_squared(zero, fit)
                * response_squared(section.pole, reference)
                / (response_squared(zero, reference) * response_squared(section.pole, fit));
        }
        // Two equal real FIR zeros provide the upper-band correction without
        // adding sections. For zero r, their combined magnitude normalized
        // at 1 kHz is (1 − q sin²(w/2)) / (1 − q sin²(w_ref/2)), with
        // q = −4r / (1 − r)². Solve for the correction at the fit frequency.
        let ratio = 10.0_f64.powf(analog_db(fit_hz) / 20.0) / uncorrected_fit.sqrt();
        let q = (1.0 - ratio) / (fit - ratio * reference);
        if !q.is_finite() || q >= 1.0 {
            return Err(DspError::NumericalInstability);
        }
        let root = (1.0 - q).sqrt();
        let correction_zero = (root - 1.0) / (root + 1.0);
        for (index, section) in filter.sections[..filter.len].iter_mut().enumerate() {
            let zero = if index < dc_zeros {
                1.0
            } else {
                correction_zero
            };
            section.b0 = (response_squared(section.pole, reference)
                / response_squared(zero, reference))
            .sqrt();
            section.b1 = -zero * section.b0;
        }
        Ok(filter)
    }

    pub(crate) fn push(&mut self, mut sample: f64) -> f64 {
        for section in &mut self.sections[..self.len] {
            let output = section.b0 * sample + section.delay;
            let delay = section.b1 * sample + section.pole * output;
            section.delay = if delay.is_subnormal() { 0.0 } else { delay };
            sample = output;
        }
        sample
    }
}

fn response_squared(root: f64, sin_squared: f64) -> f64 {
    // |1 − r exp(−jw)|², evaluated without cancellation near DC.
    (1.0 - root).powi(2) + 4.0 * root * sin_squared
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_near(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "expected {expected:.8} dB, got {actual:.8} dB (tolerance {tolerance})"
        );
    }

    #[test]
    fn shared_weighting_constructor_validates_rates_and_names() {
        for (rate, weighting) in [(0, "Z"), (2999, "A"), (2999, "C")] {
            assert_eq!(
                WeightingFilter::for_weighting(rate, weighting).unwrap_err(),
                DspError::InvalidSampleRate
            );
        }
        assert_eq!(
            WeightingFilter::for_weighting(48_000, "a").unwrap_err(),
            DspError::InvalidWeighting
        );
        assert!(WeightingFilter::for_weighting(3000, "A").is_ok());
        assert!(WeightingFilter::for_weighting(3000, "C").is_ok());
        assert_eq!(
            WeightingFilter::for_weighting(41, "Z").unwrap().push(-0.25),
            -0.25
        );
    }

    #[test]
    fn z_weighting_tracks_exponential_power_and_signed_calibration() {
        let mut detector = LiveSpl::new(8001, "Z", 0.125, -2.0).unwrap();
        let level_for_power =
            |power: f64| 20.0 * (2.0 / REF_PRESSURE).log10() + 10.0 * power.log10();
        for _ in 0..400 {
            detector.push(0.25);
        }
        assert!(!detector.has_observation());
        assert_eq!(detector.level_db(), None);
        detector.push(0.25);
        assert!(detector.has_observation());
        let steady_power = 0.25_f64.powi(2);
        assert_near(
            detector.level_db().unwrap(),
            level_for_power(steady_power),
            1e-10,
        );
        for _ in 0..1024 {
            detector.push(0.0);
        }
        let decayed = steady_power * (-1024.0_f64 / (8001.0 * 0.125)).exp();
        assert_near(
            detector.level_db().unwrap(),
            level_for_power(decayed),
            1e-10,
        );
        for _ in 0..512 {
            detector.push(0.5);
        }
        let target = 0.5_f64.powi(2);
        let rising = target + (decayed - target) * (-512.0_f64 / (8001.0 * 0.125)).exp();
        assert_near(detector.level_db().unwrap(), level_for_power(rising), 1e-10);
    }

    #[test]
    fn weighted_tones_follow_the_analog_curves_at_practical_rates() {
        let rms_spl = 20.0 * (0.25 / (2.0_f64.sqrt() * REF_PRESSURE)).log10();
        let curves: [(&str, fn(f64) -> f64); 2] = [("A", a_weighting), ("C", c_weighting)];
        for (weighting, reference) in curves {
            for rate in [3000, 8000, 16_000, 32_000, 44_100, 48_000, 96_000, 192_000] {
                for tone in [40, 125, 1000, 3000, 8000, 10_000, 12_500, 16_000, 20_000] {
                    if tone * 2 >= rate {
                        continue;
                    }
                    let mut detector = LiveSpl::new(rate, weighting, 0.0125, 1.0).unwrap();
                    let mut sum_power = 0.0;
                    for frame in 0..rate / 4 {
                        let angle = TAU * f64::from(tone) * f64::from(frame) / f64::from(rate);
                        detector.push((0.25 * angle.sin()) as f32);
                        if frame >= rate * 3 / 20 {
                            sum_power += detector.mean_square;
                        }
                    }
                    let power = sum_power / f64::from(rate / 4 - rate * 3 / 20);
                    let measured = 10.0 * power.log10() + detector.calibration_db;
                    let tolerance = match (rate, tone) {
                        (_, 1000) => 0.002,
                        (44_100, _) => 0.72,
                        (48_000, _) => 0.49,
                        _ => 0.9,
                    };
                    let expected = rms_spl + reference(f64::from(tone));
                    assert!(
                        (measured - expected).abs() <= tolerance,
                        "{weighting} at {tone} Hz, fs {rate} Hz: {measured:.5} vs {expected:.5} dB"
                    );
                }
            }
        }
    }

    #[test]
    fn splits_leave_the_same_state_and_gaps_discard_both_histories() {
        let samples: Vec<_> = (0..6000)
            .map(|index| (TAU * 45.0 * f64::from(index) / 48_000.0).sin() as f32)
            .collect();
        for weighting in ["A", "C", "Z"] {
            let new_detector = || LiveSpl::new(48_000, weighting, 1.0, 0.03).unwrap();
            let mut continuous = new_detector();
            let mut chunked = new_detector();
            for &sample in &samples {
                continuous.push(sample);
            }
            for chunk in samples.chunks(257) {
                for &sample in chunk {
                    chunked.push(sample);
                }
            }
            assert_eq!(chunked.level_db().unwrap(), continuous.level_db().unwrap());

            continuous.reset();
            chunked.push(f32::NAN);
            assert!(!chunked.has_observation() && !continuous.has_observation());
            assert_eq!(chunked.level_db(), None);
            for _ in 0..2400 {
                continuous.push(0.0);
                chunked.push(0.0);
            }
            assert!(chunked.has_observation() && continuous.has_observation());
            assert_eq!(chunked.level_db(), None);
            assert_eq!(continuous.level_db(), None);
            chunked.push(f32::INFINITY);
            assert!(!chunked.has_observation());
            assert_eq!(chunked.level_db(), None);
        }
    }

    #[test]
    fn invalid_settings_are_rejected_and_quiet_input_stays_finite() {
        let new =
            |rate, weighting, tau, gain| LiveSpl::new(rate, weighting, tau, gain).unwrap_err();
        assert_eq!(new(0, "Z", 1.0, 1.0), DspError::InvalidSampleRate);
        assert_eq!(new(2999, "C", 1.0, 1.0), DspError::InvalidSampleRate);
        assert_eq!(new(48_000, "a", 1.0, 1.0), DspError::InvalidWeighting);
        for time in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(new(8000, "A", time, 1.0), DspError::InvalidTimeConstant);
        }
        for gain in [0.0, -0.0, f64::NAN, f64::INFINITY] {
            assert_eq!(new(8000, "A", 1.0, gain), DspError::InvalidSensitivity);
        }
        let mut detector = LiveSpl::new(1000, "Z", 1.0, 1e-280).unwrap();
        for _ in 0..50 {
            detector.push(f32::from_bits(1));
        }
        assert!(detector.level_db().unwrap().is_finite());

        let mut quiet = LiveSpl::new(1000, "Z", 0.01, f64::MAX).unwrap();
        for _ in 0..50 {
            quiet.push(f32::MAX);
        }
        assert!(quiet.level_db().unwrap().is_finite());
        for _ in 0..10_000 {
            quiet.push(0.0);
        }
        assert!(quiet.has_observation());
        assert_eq!(quiet.level_db(), None);
    }
}
