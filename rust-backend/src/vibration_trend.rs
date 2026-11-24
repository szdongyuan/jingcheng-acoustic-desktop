//! Bounded, offline implementation of the legacy vibration frequency trend.
//!
//! This must run in an analysis worker with capture-aware CPU/memory
//! arbitration. It is not connected to production judgment. Non-finite input,
//! numerically ambiguous peaks and resource exhaustion fail explicitly
//! instead of silently changing a recording or guessing a result.

use std::f64::consts::PI;

use rustfft::{num_complex::Complex, Fft, FftPlanner};
use std::sync::Arc;

use crate::vibration::{
    StreamingWindows, VibrationError, CANCEL_CHECK_SAMPLES, MAX_FFT_POINTS, MAX_SAMPLES,
    MAX_TREND_POINTS,
};

type Result<T> = std::result::Result<T, VibrationError>;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FrequencyTrend {
    pub times_sec: Vec<f64>,
    pub fundamental_frequency_values_hz: Vec<f64>,
    pub dominant_frequency_values_hz: Vec<f64>,
    pub spectral_centroid_values_hz: Vec<f64>,
    pub frequency_bandwidth_values_hz: Vec<f64>,
}

fn reserved<T>(capacity: usize) -> Result<Vec<T>> {
    let mut value = Vec::new();
    value
        .try_reserve_exact(capacity)
        .map_err(|_| VibrationError::AllocationFailed)?;
    Ok(value)
}

fn exact_binary_constant(value: f64, len: usize) -> bool {
    if value == 0.0 {
        return true;
    }
    let bits = value.abs().to_bits();
    let exponent = (bits >> 52) & 0x7ff;
    let fraction = bits & ((1_u64 << 52) - 1);
    let power = if exponent == 0 {
        fraction.is_power_of_two()
    } else {
        fraction == 0
    };
    power && (value * len as f64).is_finite()
}

/// Local maximum over the same inclusive frequency mask as the legacy NumPy
/// implementation. The padded integer range is filtered with the original
/// floating-point comparison, including boundary rounding.
fn local_peak(energy: &[f64], frequency_step: f64, target: f64, tolerance: f64) -> (f64, usize) {
    let from = ((target - tolerance) / frequency_step).floor().max(0.0) as usize;
    let to = ((target + tolerance) / frequency_step).ceil().max(0.0) as usize;
    let start = from.saturating_sub(2).min(energy.len());
    let end = to.saturating_add(3).min(energy.len());
    let mut peak = 0.0;
    let mut selected = usize::MAX;
    for (index, &value) in energy.iter().enumerate().take(end).skip(start) {
        if ((index as f64) * frequency_step - target).abs() <= tolerance
            && (selected == usize::MAX || value > peak)
        {
            peak = value;
            selected = index;
        }
    }
    (peak, selected)
}

#[derive(Clone, Copy)]
struct Candidate {
    frequency: f64,
    score: f64,
    bins: [usize; 6],
}

fn fundamental(energy: &[f64], frequency_step: f64, total: f64) -> Result<Option<f64>> {
    let nyquist = (energy.len() - 1) as f64 * frequency_step;
    let upper = 150.0_f64.min(nyquist);
    if upper < 50.0 {
        return Ok(None);
    }
    let step = (frequency_step / 2.0).max(0.5);
    let tolerance = (frequency_step * 1.5).max(1.0);
    if !step.is_finite() || !tolerance.is_finite() {
        return Err(VibrationError::NumericalInstability);
    }
    // np.arange computes the effective increment in its output dtype.
    let increment = (50.0 + step) - 50.0;
    let count = ((upper + step * 0.5 - 50.0) / step).ceil();
    if !count.is_finite() || count < 0.0 || count > 202.0 || increment <= 0.0 {
        return Err(VibrationError::NumericalInstability);
    }
    let hit_threshold = total * 0.005;
    let required = total * 0.01;
    let mut candidates = reserved(count as usize)?;
    for index in 0..count as usize {
        let candidate = 50.0 + index as f64 * increment;
        let harmonics = ((nyquist / candidate).floor() as usize).min(6);
        let mut weighted = 0.0;
        let mut hits = 0usize;
        let mut first = 0.0;
        let mut bins = [usize::MAX; 6];
        for harmonic in 1..=harmonics {
            let (peak, bin) = local_peak(
                energy,
                frequency_step,
                candidate * harmonic as f64,
                tolerance,
            );
            bins[harmonic - 1] = bin;
            if harmonic == 1 {
                first = peak;
            }
            if peak >= hit_threshold {
                hits += 1;
            }
            // Rounding near a threshold can change the support multiplier.
            if peak > 0.0 && (peak - hit_threshold).abs() <= total * (64.0 * f64::EPSILON) {
                return Err(VibrationError::AmbiguousSpectrum);
            }
            weighted += peak / (harmonic as f64).sqrt();
        }
        if weighted <= 0.0 {
            continue;
        }
        let mut support = 1.0 + 0.45 * hits.saturating_sub(1) as f64;
        if first >= hit_threshold {
            support += 0.20;
        }
        let score = weighted * support;
        if !score.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        candidates.push(Candidate {
            frequency: candidate,
            score,
            bins,
        });
    }
    let mut best: Option<Candidate> = None;
    for &candidate in &candidates {
        if best.is_none_or(|previous| candidate.score > previous.score) {
            best = Some(candidate);
        }
    }
    let Some(best) = best else {
        return Ok(None);
    };
    if (best.score - required).abs() <= total * (64.0 * f64::EPSILON) {
        return Err(VibrationError::AmbiguousSpectrum);
    }
    if best.score < required {
        return Ok(None);
    }
    // Adjacent candidates often select exactly the same bins, a deterministic
    // plateau for which the legacy code selects the first. Different bin sets
    // with nearly identical scores could change under a different FFT backend.
    if candidates.iter().any(|candidate| {
        candidate.bins != best.bins
            && (best.score - candidate.score).abs() <= best.score * (64.0 * f64::EPSILON)
    }) {
        return Err(VibrationError::AmbiguousSpectrum);
    }
    Ok(Some(best.frequency))
}

#[derive(Debug, Clone, Copy)]
struct FrequencyFeatures {
    fundamental: f64,
    dominant: f64,
    centroid: f64,
    bandwidth: f64,
}

/// Reused for every selected 100 ms segment; no full-recording FFT is hidden
/// here. rustfft's planner and a single transform are not preemptible, so
/// cancellation is checked immediately before/after them as well as in loops.
struct FrequencyKernel {
    window: usize,
    spectrum: Vec<Complex<f64>>,
    energy: Vec<f64>,
    weights: Vec<f64>,
    fft: Arc<dyn Fft<f64>>,
    scratch: Vec<Complex<f64>>,
    frequency_step: f64,
}

impl FrequencyKernel {
    fn new(window: usize, sample_rate: f64, cancelled: &impl Fn() -> bool) -> Result<Self> {
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        let nfft = window
            .checked_mul(4)
            .and_then(usize::checked_next_power_of_two)
            .filter(|&n| n <= MAX_FFT_POINTS)
            .ok_or(VibrationError::FftTooLarge)?;
        let mut spectrum = reserved(nfft)?;
        spectrum.resize(nfft, Complex::new(0.0_f64, 0.0));
        let mut energy = reserved(nfft / 2 + 1)?;
        energy.resize(nfft / 2 + 1, 0.0_f64);
        let mut weights = reserved(window)?;
        for index in 0..window {
            if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            let weight = if window > 2 {
                0.5 + 0.5
                    * (PI * ((1.0 - window as f64 + 2.0 * index as f64) / (window - 1) as f64))
                        .cos()
            } else {
                1.0
            };
            weights.push(weight);
        }
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        // Planner allocation is internal and infallible, as in the original
        // implementation; the caller must arbitrate jobs against capture.
        let mut planner = FftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(nfft);
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        let mut scratch = reserved(fft.get_inplace_scratch_len())?;
        scratch.resize(fft.get_inplace_scratch_len(), Complex::new(0.0, 0.0));
        let frequency_step = 1.0 / (nfft as f64 * (1.0 / sample_rate));
        if !frequency_step.is_finite() || frequency_step <= 0.0 {
            return Err(VibrationError::NumericalInstability);
        }
        Ok(Self {
            window,
            spectrum,
            energy,
            weights,
            fft,
            scratch,
            frequency_step,
        })
    }

    fn measure(
        &mut self,
        segment: &[f64],
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<FrequencyFeatures>> {
        if segment.len() != self.window {
            return Err(VibrationError::UnexpectedFrameCount);
        }
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        let first = segment[0];
        let mut constant = true;
        for (index, &sample) in segment.iter().enumerate() {
            if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            if sample != first {
                constant = false;
                break;
            }
        }
        if constant {
            return if exact_binary_constant(first, self.window) {
                Ok(None)
            } else {
                Err(VibrationError::AmbiguousSpectrum)
            };
        }
        let (mut sum, mut correction, mut max_abs) = (0.0, 0.0, 0.0_f64);
        for (index, &sample) in segment.iter().enumerate() {
            if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            let y = sample - correction;
            let next = sum + y;
            correction = (next - sum) - y;
            sum = next;
            max_abs = max_abs.max(sample.abs());
            if !sum.is_finite() || !correction.is_finite() {
                return Err(VibrationError::NumericalInstability);
            }
        }
        let mean = sum / self.window as f64;
        let mut max_delta = 0.0_f64;
        for (index, &sample) in segment.iter().enumerate() {
            if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            max_delta = max_delta.max((sample - mean).abs());
        }
        if !max_delta.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        if max_delta <= max_abs * 0.001 {
            return Err(VibrationError::AmbiguousSpectrum);
        }
        self.spectrum.fill(Complex::new(0.0, 0.0));
        let mut nonzero = false;
        for (index, ((slot, &sample), &weight)) in self
            .spectrum
            .iter_mut()
            .zip(segment)
            .zip(&self.weights)
            .enumerate()
        {
            if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            let value = (sample - mean) * weight;
            if !value.is_finite() {
                return Err(VibrationError::NumericalInstability);
            }
            nonzero |= value != 0.0;
            slot.re = value;
        }
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        self.fft
            .process_with_scratch(&mut self.spectrum, &mut self.scratch);
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        let (mut total, mut best, mut second, mut best_index) = (0.0, 0.0, 0.0, 0usize);
        self.energy[0] = 0.0;
        for index in 1..self.energy.len() {
            if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            let re = self.spectrum[index].re;
            let im = self.spectrum[index].im;
            let mut value = re * re + im * im;
            if !value.is_finite() {
                let magnitude = re.hypot(im);
                value = magnitude * magnitude;
            }
            total += value;
            if !value.is_finite() || !total.is_finite() {
                return Err(VibrationError::NumericalInstability);
            }
            self.energy[index] = value;
            if value > best {
                second = best;
                best = value;
                best_index = index;
            } else if value > second {
                second = value;
            }
        }
        if total <= 0.0 {
            return if nonzero {
                Err(VibrationError::AmbiguousSpectrum)
            } else {
                Ok(None)
            };
        }
        if best < f64::MIN_POSITIVE || (best - second).abs() <= best * (64.0 * f64::EPSILON) {
            return Err(VibrationError::AmbiguousSpectrum);
        }
        let Some(fundamental) = fundamental(&self.energy, self.frequency_step, total)? else {
            return Ok(None);
        };
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        let mut weighted_frequency = 0.0;
        for (index, &value) in self.energy.iter().enumerate() {
            if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            weighted_frequency += index as f64 * self.frequency_step * value;
        }
        let centroid = weighted_frequency / total;
        let mut weighted_variance = 0.0;
        for (index, &value) in self.energy.iter().enumerate() {
            if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            let difference = index as f64 * self.frequency_step - centroid;
            weighted_variance += difference * difference * value;
        }
        let bandwidth = (weighted_variance / total).sqrt();
        if !centroid.is_finite() || !bandwidth.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        Ok(Some(FrequencyFeatures {
            fundamental,
            dominant: best_index as f64 * self.frequency_step,
            centroid,
            bandwidth,
        }))
    }
}

/// Bounded display-only selection from legacy frequency windows. Silent or
/// otherwise unusable selected windows are omitted, as in the old trend.
/// Unselected windows are not analyzed; no result here represents the
/// whole-window dominant frequency or certifies all omitted windows.
#[derive(Debug, Clone, PartialEq)]
pub struct FrequencyProjection {
    pub trend: FrequencyTrend,
    pub source_window_count: u64,
    pub selected_window_count: usize,
    pub window_indices: Vec<u64>,
}

impl FrequencyProjection {
    pub fn is_projected(&self) -> bool {
        self.selected_window_count as u64 != self.source_window_count
    }
}

pub struct StreamingFrequencyTrend {
    windows: StreamingWindows,
    kernel: Option<FrequencyKernel>,
    segment: Vec<f64>,
    trend: FrequencyTrend,
    window_indices: Vec<u64>,
}

impl StreamingFrequencyTrend {
    pub fn new(expected_frames: u64, sample_rate: f64, max_points: usize) -> Result<Self> {
        let windows = StreamingWindows::new(expected_frames, sample_rate, max_points)?;
        let count = windows.selected_count;
        let mut segment = reserved(if count == 0 { 0 } else { windows.window })?;
        segment.resize(if count == 0 { 0 } else { windows.window }, 0.0);
        Ok(Self {
            windows,
            kernel: None,
            segment,
            trend: FrequencyTrend {
                times_sec: reserved(count)?,
                fundamental_frequency_values_hz: reserved(count)?,
                dominant_frequency_values_hz: reserved(count)?,
                spectral_centroid_values_hz: reserved(count)?,
                frequency_bandwidth_values_hz: reserved(count)?,
            },
            window_indices: reserved(count)?,
        })
    }

    pub fn extend(&mut self, samples: &[f64], cancelled: &impl Fn() -> bool) -> Result<()> {
        let rate = self.windows.sample_rate;
        let window = self.windows.window;
        let kernel = &mut self.kernel;
        let segment = &mut self.segment;
        let trend = &mut self.trend;
        let indices = &mut self.window_indices;
        self.windows.extend(
            samples,
            cancelled,
            |_| Ok(()),
            |point, start, first, second| {
                if window < 2 || rate / 2.0 < 50.0 {
                    return Ok(());
                }
                segment[..first.len()].copy_from_slice(first);
                segment[first.len()..].copy_from_slice(second);
                if cancelled() {
                    return Err(VibrationError::Cancelled);
                }
                if kernel.is_none() {
                    *kernel = Some(FrequencyKernel::new(window, rate, cancelled)?);
                }
                if let Some(features) = kernel
                    .as_mut()
                    .expect("kernel initialized")
                    .measure(segment, cancelled)?
                {
                    let time = (start as f64 + window as f64 / 2.0) / rate;
                    if !time.is_finite() {
                        return Err(VibrationError::NumericalInstability);
                    }
                    indices.push(point);
                    trend.times_sec.push(time);
                    trend
                        .fundamental_frequency_values_hz
                        .push(features.fundamental);
                    trend.dominant_frequency_values_hz.push(features.dominant);
                    trend.spectral_centroid_values_hz.push(features.centroid);
                    trend.frequency_bandwidth_values_hz.push(features.bandwidth);
                }
                Ok(())
            },
        )
    }

    pub fn finish(self, cancelled: &impl Fn() -> bool) -> Result<Option<FrequencyProjection>> {
        self.windows.finish(cancelled)?;
        if self.windows.expected_frames == 0 {
            return Ok(None);
        }
        Ok(Some(FrequencyProjection {
            trend: self.trend,
            source_window_count: self.windows.source_window_count,
            selected_window_count: self.windows.selected_count,
            window_indices: self.window_indices,
        }))
    }
}

/// 100-ms windows and 50% hop, with the legacy 50–150 Hz harmonic search.
/// Empty input returns `None`; silent/unusable windows do not produce points.
pub fn frequency_trend(samples: &[f64], sample_rate: f64) -> Result<Option<FrequencyTrend>> {
    if !sample_rate.is_finite() || sample_rate <= 0.0 {
        return Err(VibrationError::InvalidSampleRate);
    }
    if samples.len() > MAX_SAMPLES {
        return Err(VibrationError::InputTooLong);
    }
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err(VibrationError::NonFiniteSample);
    }
    if samples.is_empty() {
        return Ok(None);
    }
    let requested = (sample_rate * 0.1).round_ties_even().max(1.0);
    let (window, hop) = if requested >= samples.len() as f64 {
        (samples.len(), samples.len())
    } else {
        let window = requested as usize;
        (window, (window / 2).max(1))
    };
    let points = 1 + (samples.len() - window) / hop;
    if points > MAX_TREND_POINTS {
        return Err(VibrationError::TooManyTrendPoints);
    }
    let mut trend = FrequencyTrend {
        times_sec: reserved(points)?,
        fundamental_frequency_values_hz: reserved(points)?,
        dominant_frequency_values_hz: reserved(points)?,
        spectral_centroid_values_hz: reserved(points)?,
        frequency_bandwidth_values_hz: reserved(points)?,
    };
    if window < 2 || sample_rate / 2.0 < 50.0 {
        return Ok(Some(trend));
    }
    let mut kernel = FrequencyKernel::new(window, sample_rate, &|| false)?;
    for point in 0..points {
        let start = point * hop;
        if let Some(features) = kernel.measure(&samples[start..start + window], &|| false)? {
            let time = (start as f64 + window as f64 / 2.0) / sample_rate;
            if !time.is_finite() {
                return Err(VibrationError::NumericalInstability);
            }
            trend.times_sec.push(time);
            trend
                .fundamental_frequency_values_hz
                .push(features.fundamental);
            trend.dominant_frequency_values_hz.push(features.dominant);
            trend.spectral_centroid_values_hz.push(features.centroid);
            trend.frequency_bandwidth_values_hz.push(features.bandwidth);
        }
    }
    Ok(Some(trend))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn streaming_frequency_matches_the_existing_short_trend() {
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/vibration_trend_reference.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let rate = case["sample_rate"].as_f64().unwrap();
            let samples: Vec<f64> = case["samples"]
                .as_array()
                .unwrap()
                .iter()
                .map(|sample| sample.as_f64().unwrap())
                .collect();
            let expected = frequency_trend(&samples, rate).unwrap().unwrap();
            let mut stream =
                StreamingFrequencyTrend::new(samples.len() as u64, rate, MAX_TREND_POINTS).unwrap();
            for chunk in samples.chunks(73) {
                stream.extend(chunk, &|| false).unwrap();
            }
            let result = stream.finish(&|| false).unwrap().unwrap();
            assert_eq!(result.trend, expected, "{name}");
            assert!(!result.is_projected(), "{name}");
            assert_eq!(result.trend.times_sec.len(), result.window_indices.len());
        }
    }

    #[test]
    fn frequency_projection_uses_real_historical_windows_and_omits_silence() {
        let rate = 1000.0;
        let samples: Vec<f64> = (0..537)
            .map(|frame| {
                let t = frame as f64 / rate;
                if frame < 100 {
                    0.0
                } else {
                    (2.0 * PI * 60.0 * t).sin() + 0.25 * (2.0 * PI * 120.0 * t).sin()
                }
            })
            .collect();
        let mut stream = StreamingFrequencyTrend::new(samples.len() as u64, rate, 5).unwrap();
        for chunk in samples.chunks(37) {
            stream.extend(chunk, &|| false).unwrap();
        }
        let projected = stream.finish(&|| false).unwrap().unwrap();
        assert_eq!(projected.source_window_count, 9);
        assert_eq!(projected.selected_window_count, 5);
        assert!(projected.is_projected());
        assert_eq!(projected.window_indices, [2, 4, 6, 8]);
        for (output, &index) in projected.window_indices.iter().enumerate() {
            let start = index as usize * 50;
            let expected = frequency_trend(&samples[start..start + 100], rate)
                .unwrap()
                .unwrap();
            assert_eq!(expected.times_sec.len(), 1);
            assert_eq!(
                projected.trend.times_sec[output],
                (start as f64 + 50.0) / rate
            );
            assert_eq!(
                projected.trend.fundamental_frequency_values_hz[output],
                expected.fundamental_frequency_values_hz[0]
            );
            assert_eq!(
                projected.trend.dominant_frequency_values_hz[output],
                expected.dominant_frequency_values_hz[0]
            );
            assert_eq!(
                projected.trend.spectral_centroid_values_hz[output],
                expected.spectral_centroid_values_hz[0]
            );
            assert_eq!(
                projected.trend.frequency_bandwidth_values_hz[output],
                expected.frequency_bandwidth_values_hz[0]
            );
        }
    }

    #[test]
    fn long_frequency_trend_is_bounded_and_does_not_claim_whole_window_spectrum() {
        let count = MAX_SAMPLES + 12_345;
        let case: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/vibration_trend_reference.json"
        ))
        .unwrap();
        let reference = case
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == "sixty_hz")
            .unwrap();
        let samples: Vec<f64> = reference["samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|sample| sample.as_f64().unwrap())
            .collect();
        let mut stream = StreamingFrequencyTrend::new(count as u64, 1000.0, 9).unwrap();
        let mut remaining = count;
        while remaining > 0 {
            let next = remaining.min(samples.len());
            stream.extend(&samples[..next], &|| false).unwrap();
            remaining -= next;
        }
        let result = stream.finish(&|| false).unwrap().unwrap();
        assert!(result.is_projected());
        assert_eq!(result.source_window_count, (1 + (count - 100) / 50) as u64);
        assert_eq!(result.selected_window_count, 9);
        assert_eq!(result.window_indices.len(), result.trend.times_sec.len());
        assert!(result.trend.times_sec.len() <= 9);
        assert_eq!(
            crate::vibration::frequency_summary(&vec![0.0; count], 1000.0),
            Err(VibrationError::InputTooLong)
        );
    }

    #[test]
    fn streaming_frequency_checks_cancellation_and_poisoned_or_incomplete_input() {
        let mut short = StreamingFrequencyTrend::new(3, 1000.0, 1).unwrap();
        short.extend(&[1.0, 2.0], &|| false).unwrap();
        assert_eq!(
            short.finish(&|| false),
            Err(VibrationError::IncompleteInput)
        );
        let mut corrupt = StreamingFrequencyTrend::new(3, 1000.0, 1).unwrap();
        assert_eq!(
            corrupt.extend(&[1.0, f64::NAN, 2.0], &|| false),
            Err(VibrationError::NonFiniteSample)
        );
        assert_eq!(
            corrupt.finish(&|| false),
            Err(VibrationError::NonFiniteSample)
        );
        let count = std::cell::Cell::new(0usize);
        let cancel = || {
            let next = count.get() + 1;
            count.set(next);
            next >= 3
        };
        let mut stream = StreamingFrequencyTrend::new(5000, 1000.0, 2).unwrap();
        assert_eq!(
            stream.extend(&[0.0; 5000], &cancel),
            Err(VibrationError::Cancelled)
        );
        assert_eq!(stream.finish(&|| false), Err(VibrationError::Cancelled));
    }

    #[test]
    fn frequency_trends_match_legacy_numpy_for_representative_windows() {
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/vibration_trend_reference.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let samples: Vec<f64> = case["samples"]
                .as_array()
                .unwrap()
                .iter()
                .map(|sample| sample.as_f64().unwrap())
                .collect();
            let trend = frequency_trend(&samples, case["sample_rate"].as_f64().unwrap())
                .unwrap_or_else(|error| panic!("{name}: {error:?}"))
                .unwrap();
            for (field, actual) in [
                ("times_sec", &trend.times_sec),
                (
                    "fundamental_frequency_values_hz",
                    &trend.fundamental_frequency_values_hz,
                ),
                (
                    "dominant_frequency_values_hz",
                    &trend.dominant_frequency_values_hz,
                ),
                (
                    "spectral_centroid_values_hz",
                    &trend.spectral_centroid_values_hz,
                ),
                (
                    "frequency_bandwidth_values_hz",
                    &trend.frequency_bandwidth_values_hz,
                ),
            ] {
                let expected = case[field].as_array().unwrap();
                assert_eq!(actual.len(), expected.len(), "{name}.{field}");
                for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                    let expected = expected.as_f64().unwrap();
                    let tolerance = 2e-10 * actual.abs().max(expected.abs()).max(1.0);
                    assert!(
                        (actual - expected).abs() <= tolerance,
                        "{name}.{field}[{index}] {actual} != {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn invalid_or_ambiguous_inputs_fail_without_compressing_time() {
        assert_eq!(frequency_trend(&[], 1000.0).unwrap(), None);
        assert_eq!(
            frequency_trend(&[1.0], 1000.0).unwrap(),
            Some(FrequencyTrend::default())
        );
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                frequency_trend(&[1.0], rate),
                Err(VibrationError::InvalidSampleRate)
            );
        }
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                frequency_trend(&[1.0, value], 1000.0),
                Err(VibrationError::NonFiniteSample)
            );
        }
        assert_eq!(
            frequency_trend(&vec![0.0; MAX_SAMPLES + 1], 48000.0),
            Err(VibrationError::InputTooLong)
        );
        assert_eq!(
            frequency_trend(&vec![0.0; MAX_TREND_POINTS + 1], 10.0),
            Err(VibrationError::TooManyTrendPoints)
        );
        assert_eq!(
            frequency_trend(&[0.1; 7], 1000.0),
            Err(VibrationError::AmbiguousSpectrum)
        );
        assert_eq!(
            frequency_trend(&[f64::MAX, -f64::MAX], 1000.0),
            Err(VibrationError::NumericalInstability)
        );
    }
}
