//! Numerically compatible FFT, STFT and SPL primitives.
//!
//! These computations are deliberately separate from CPAL callbacks and WAV
//! persistence. Use one `DspEngine` per analysis worker so FFT plans are
//! cached; never run transforms or allocate analysis buffers in the audio
//! callback. The algorithms mirror `app/service/analysis/dsp.py`, including
//! its window normalization and per-block A/C weighting semantics.

use rustfft::{num_complex::Complex, Fft, FftPlanner};
use std::f64::consts::PI;
use std::fmt;
use std::sync::Arc;

pub(crate) const REF_PRESSURE: f64 = 20e-6;
const MAGNITUDE_FLOOR: f64 = 1e-30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DspError {
    Cancelled,
    EmptyInput,
    InputLengthMismatch,
    InvalidSampleRate,
    InvalidCutoff,
    InvalidChannelCount,
    InvalidChannelIndex,
    InvalidFftSize,
    InvalidOverlap,
    InvalidTimeConstant,
    InvalidChunkDuration,
    InvalidWeighting,
    InvalidSensitivity,
    NonFiniteSample,
    NumericalInstability,
    AllocationFailed,
}

impl fmt::Display for DspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "DSP analysis was cancelled",
            Self::EmptyInput => "audio input is empty",
            Self::InputLengthMismatch => "FFT input length does not match its declared window",
            Self::InvalidSampleRate => "sample rate must be finite and positive",
            Self::InvalidCutoff => "cutoff must be finite, positive and below Nyquist",
            Self::InvalidChannelCount => "channel count must be positive",
            Self::InvalidChannelIndex => "channel index is outside the filter bank",
            Self::InvalidFftSize => "FFT size must be positive",
            Self::InvalidOverlap => "overlap must be finite and in [0, 1)",
            Self::InvalidTimeConstant => "time constant must be finite and positive",
            Self::InvalidChunkDuration => "chunk duration must be finite and positive",
            Self::InvalidWeighting => "weighting must be A, C or Z",
            Self::InvalidSensitivity => "microphone sensitivity must be finite",
            Self::NonFiniteSample => "audio contains a non-finite sample",
            Self::NumericalInstability => "DSP calculation overflowed or became unstable",
            Self::AllocationFailed => "cannot allocate analysis buffer",
        })
    }
}
impl std::error::Error for DspError {}

#[derive(Debug, Clone, PartialEq)]
pub struct Spectrum {
    pub frequencies: Vec<f64>,
    pub levels_db: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stft {
    pub times: Vec<f64>,
    pub frequencies: Vec<f64>,
    /// Frequency-major: `levels_db[frequency_index][time_index]`.
    pub levels_db: Vec<Vec<f64>>,
}

fn valid_rate(rate: f64) -> Result<(), DspError> {
    if !rate.is_finite() || rate <= 0.0 {
        Err(DspError::InvalidSampleRate)
    } else {
        Ok(())
    }
}

fn valid_samples(samples: &[f64]) -> Result<(), DspError> {
    if samples.iter().any(|value| !value.is_finite()) {
        Err(DspError::NonFiniteSample)
    } else {
        Ok(())
    }
}

fn a_weight_linear(frequency: f64) -> f64 {
    let f2 = frequency * frequency;
    let numerator = 12194.0_f64.powi(2) * f2 * f2;
    let denominator = (f2 + 20.6_f64.powi(2))
        * ((f2 + 107.7_f64.powi(2)) * (f2 + 737.9_f64.powi(2))).sqrt()
        * (f2 + 12194.0_f64.powi(2));
    numerator / denominator
}

fn c_weight_linear(frequency: f64) -> f64 {
    let f2 = frequency * frequency;
    12194.0_f64.powi(2) * f2 / ((f2 + 20.6_f64.powi(2)) * (f2 + 12194.0_f64.powi(2)))
}

/// IEC A-weighting, normalized to 0 dB at 1 kHz as in the Python implementation.
pub fn a_weighting(frequency: f64) -> f64 {
    let value = a_weight_linear(frequency);
    if value.is_nan() {
        return f64::NEG_INFINITY;
    }
    let db = 20.0 * value.max(MAGNITUDE_FLOOR).log10() - 20.0 * a_weight_linear(1000.0).log10();
    if db.is_finite() {
        db
    } else {
        f64::NEG_INFINITY
    }
}

/// IEC C-weighting, normalized to 0 dB at 1 kHz.
pub fn c_weighting(frequency: f64) -> f64 {
    let value = c_weight_linear(frequency);
    if value.is_nan() {
        return f64::NEG_INFINITY;
    }
    let db = 20.0 * value.max(MAGNITUDE_FLOOR).log10() - 20.0 * c_weight_linear(1000.0).log10();
    if db.is_finite() {
        db
    } else {
        f64::NEG_INFINITY
    }
}

fn weight_db(frequency: f64, weighting: &str) -> f64 {
    match weighting {
        "A" => a_weighting(frequency),
        "C" => c_weighting(frequency),
        _ => 0.0,
    }
}

fn symmetric_hann(size: usize, index: usize) -> f64 {
    if size == 1 {
        1.0
    } else {
        0.5 - 0.5 * (2.0 * PI * index as f64 / (size - 1) as f64).cos()
    }
}

fn periodic_hann(size: usize, index: usize) -> f64 {
    if size == 1 {
        1.0
    } else {
        0.5 - 0.5 * (2.0 * PI * index as f64 / size as f64).cos()
    }
}

pub struct StftWindow {
    fft: Arc<dyn Fft<f64>>,
    weights: Vec<f64>,
    weight_sum: f64,
    buffer: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
}

impl StftWindow {
    /// Compute one complete window from already validated samples.
    pub fn levels(&mut self, samples: &[f64]) -> impl Iterator<Item = f64> + '_ {
        assert_eq!(samples.len(), self.weights.len());
        for ((bin, &sample), &weight) in self.buffer.iter_mut().zip(samples).zip(&self.weights) {
            *bin = Complex::new(sample * weight, 0.0);
        }
        self.fft
            .process_with_scratch(&mut self.buffer, &mut self.scratch);
        self.buffer[..self.weights.len() / 2 + 1]
            .iter()
            .map(|bin| 20.0 * (bin.norm() / self.weight_sum).max(MAGNITUDE_FLOOR).log10())
    }

    pub fn levels_into(&mut self, samples: &[f64], out: &mut Vec<f64>) {
        out.clear();
        out.extend(self.levels(samples));
    }
}

pub(crate) fn stft_hop(size: usize, overlap: f64) -> usize {
    (size - (size as f64 * overlap) as usize).max(1)
}

const FFT_INPUT_BLOCK: usize = 4096;

/// Number of transforms performed by the legacy spectrum for this geometry.
/// Use this to bound whole-window work without changing which bins are judged.
pub(crate) fn fft_window_count(frames: u64, nfft: usize) -> Result<u64, DspError> {
    let hop = fft_hop(frames, nfft)?;
    Ok(1 + frames.saturating_sub(nfft as u64).div_ceil(hop as u64))
}

fn fft_hop(frames: u64, nfft: usize) -> Result<usize, DspError> {
    if frames == 0 {
        return Err(DspError::EmptyInput);
    }
    if nfft == 0 {
        return Err(DspError::InvalidFftSize);
    }
    Ok((nfft / 2).max(1))
}

/// A complete interval's spectrum, fed once in increasing frame order.
/// Memory depends on `nfft`, not the number of frames. Any rejected block
/// invalidates this interval, so its prefix cannot be used for judgment.
pub(crate) struct FftAccumulator {
    fft: Arc<dyn Fft<f64>>,
    rate: f64,
    weighting: String,
    hop: usize,
    remaining: u64,
    windows: u64,
    filled: usize,
    input: Vec<f64>,
    weights: Vec<f64>,
    buffer: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
    sums: Vec<f64>,
    failure: Option<DspError>,
}

impl FftAccumulator {
    pub(crate) fn extend(
        &mut self,
        samples: &[f64],
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), DspError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let result = self.extend_inner(samples, cancelled);
        if let Err(error) = &result {
            self.failure = Some(error.clone());
        }
        result
    }

    fn extend_inner(
        &mut self,
        mut samples: &[f64],
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), DspError> {
        if samples.len() as u64 > self.remaining {
            return Err(DspError::InputLengthMismatch);
        }
        while !samples.is_empty() {
            if cancelled() {
                return Err(DspError::Cancelled);
            }
            let count = samples
                .len()
                .min(self.input.len() - self.filled)
                .min(FFT_INPUT_BLOCK);
            let (block, rest) = samples.split_at(count);
            valid_samples(block)?;
            self.input[self.filled..self.filled + count].copy_from_slice(block);
            self.filled += count;
            self.remaining -= count as u64;
            samples = rest;
            if self.filled == self.input.len() {
                if cancelled() {
                    return Err(DspError::Cancelled);
                }
                self.transform()?;
                if self.remaining != 0 {
                    // Normally advance by half a window. A shorter final
                    // advance reaches the legacy tail window at end - nfft.
                    let shift = (self.hop as u64).min(self.remaining) as usize;
                    self.input.copy_within(shift.., 0);
                    self.filled -= shift;
                }
            }
        }
        Ok(())
    }

    fn transform(&mut self) -> Result<(), DspError> {
        let nfft = self.buffer.len();
        for (i, (bin, &weight)) in self.buffer.iter_mut().zip(&self.weights).enumerate() {
            *bin = Complex::new(self.input.get(i).copied().unwrap_or(0.0) * weight, 0.0);
        }
        self.fft
            .process_with_scratch(&mut self.buffer, &mut self.scratch);
        for (sum, bin) in self.sums.iter_mut().zip(&self.buffer) {
            *sum += bin.norm() * 2.0 / nfft as f64;
            if !sum.is_finite() {
                return Err(DspError::NumericalInstability);
            }
        }
        self.windows += 1;
        Ok(())
    }

    pub(crate) fn finish(self, cancelled: &impl Fn() -> bool) -> Result<Spectrum, DspError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if cancelled() {
            return Err(DspError::Cancelled);
        }
        if self.remaining != 0 || self.windows == 0 {
            return Err(DspError::InputLengthMismatch);
        }
        let mut frequencies = reserved_fft_vec(self.sums.len())?;
        let mut levels_db = reserved_fft_vec(self.sums.len())?;
        for (index, &sum) in self.sums.iter().enumerate() {
            if index % FFT_INPUT_BLOCK == 0 && cancelled() {
                return Err(DspError::Cancelled);
            }
            let frequency = index as f64 * self.rate / self.buffer.len() as f64;
            frequencies.push(frequency);
            levels_db.push(
                20.0 * (sum / self.windows as f64).max(MAGNITUDE_FLOOR).log10()
                    + weight_db(frequency, &self.weighting),
            );
        }
        Ok(Spectrum {
            frequencies,
            levels_db,
        })
    }
}

fn reserved_fft_vec<T>(length: usize) -> Result<Vec<T>, DspError> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(length)
        .map_err(|_| DspError::AllocationFailed)?;
    Ok(values)
}

#[cfg(test)]
#[test]
fn block_fed_fft_averages_regular_windows_and_the_end_anchored_tail() {
    let samples = [1.0, 7.0, 2.0, 9.0, 4.0, 11.0, 3.0, 5.0, 14.0, 8.0, 6.0];
    let rate = 48000.0;
    let nfft = 4;
    let starts = [0, 2, 4, 6, 7];
    let mut engine = DspEngine::new();
    let mut average_magnitudes = [0.0; 3];
    for start in starts {
        let window = engine
            .fft_spectrum(&samples[start..start + nfft], rate, nfft, "Z")
            .unwrap();
        for (sum, level) in average_magnitudes.iter_mut().zip(window.levels_db) {
            *sum += 10.0_f64.powf(level / 20.0);
        }
    }
    assert_eq!(
        fft_window_count(samples.len() as u64, nfft),
        Ok(starts.len() as u64)
    );
    let mut analysis = engine
        .fft_accumulator(samples.len() as u64, rate, nfft, "C")
        .unwrap();
    for block in samples.chunks(3) {
        analysis.extend(block, &|| false).unwrap();
    }
    let spectrum = analysis.finish(&|| false).unwrap();
    assert_eq!(spectrum.frequencies, [0.0, 12000.0, 24000.0]);
    for ((sum, level), frequency) in average_magnitudes
        .into_iter()
        .zip(spectrum.levels_db)
        .zip(spectrum.frequencies)
    {
        let expected = 20.0 * (sum / starts.len() as f64).log10() + c_weighting(frequency);
        assert!((expected - level).abs() < 1e-12);
    }
}

#[cfg(test)]
#[test]
fn block_fed_fft_rejects_partial_invalid_and_cancelled_intervals() {
    let mut engine = DspEngine::new();
    let mut incomplete = engine.fft_accumulator(5, 48000.0, 4, "Z").unwrap();
    incomplete.extend(&[1.0; 4], &|| false).unwrap();
    assert_eq!(
        incomplete.finish(&|| false),
        Err(DspError::InputLengthMismatch)
    );

    let mut oversized = engine.fft_accumulator(4, 48000.0, 4, "Z").unwrap();
    assert_eq!(
        oversized.extend(&[1.0; 5], &|| false),
        Err(DspError::InputLengthMismatch)
    );
    assert_eq!(
        oversized.finish(&|| false),
        Err(DspError::InputLengthMismatch)
    );

    let mut invalid = engine.fft_accumulator(5, 48000.0, 4, "Z").unwrap();
    invalid.extend(&[1.0; 4], &|| false).unwrap();
    assert_eq!(
        invalid.extend(&[f64::NAN], &|| false),
        Err(DspError::NonFiniteSample)
    );
    assert_eq!(invalid.finish(&|| false), Err(DspError::NonFiniteSample));

    let frames = FFT_INPUT_BLOCK + 1;
    let mut cancelled = engine
        .fft_accumulator(frames as u64, 48000.0, frames, "Z")
        .unwrap();
    let calls = std::cell::Cell::new(0);
    let stop_after_one_block = || {
        calls.set(calls.get() + 1);
        calls.get() > 1
    };
    assert_eq!(
        cancelled.extend(&vec![1.0; frames], &stop_after_one_block),
        Err(DspError::Cancelled)
    );
    assert_eq!(cancelled.filled, FFT_INPUT_BLOCK);
    assert_eq!(cancelled.finish(&|| false), Err(DspError::Cancelled));
}

pub struct DspEngine {
    planner: FftPlanner<f64>,
}

impl Default for DspEngine {
    fn default() -> Self {
        Self {
            planner: FftPlanner::new(),
        }
    }
}

impl DspEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stft_window(&mut self, size: usize) -> StftWindow {
        let fft = self.planner.plan_fft_forward(size);
        let scratch = vec![Complex::new(0.0, 0.0); fft.get_inplace_scratch_len()];
        let weights: Vec<f64> = (0..size).map(|i| periodic_hann(size, i)).collect();
        let weight_sum = weights.iter().sum();
        StftWindow {
            fft,
            weights,
            weight_sum,
            buffer: vec![Complex::new(0.0, 0.0); size],
            scratch,
        }
    }

    /// Legacy one-sided FFT: symmetric Hann, 50% hop, and a final tail window.
    /// Window magnitudes are averaged before conversion to dB.
    pub fn fft_spectrum(
        &mut self,
        samples: &[f64],
        rate: f64,
        nfft: usize,
        weighting: &str,
    ) -> Result<Spectrum, DspError> {
        let mut analysis = self.fft_accumulator(samples.len() as u64, rate, nfft, weighting)?;
        analysis.extend(samples, &|| false)?;
        analysis.finish(&|| false)
    }

    pub(crate) fn fft_accumulator(
        &mut self,
        frames: u64,
        rate: f64,
        nfft: usize,
        weighting: &str,
    ) -> Result<FftAccumulator, DspError> {
        if frames == 0 {
            return Err(DspError::EmptyInput);
        }
        valid_rate(rate)?;
        let hop = fft_hop(frames, nfft)?;
        let input_size = nfft.min(usize::try_from(frames).unwrap_or(usize::MAX));
        let mut input = reserved_fft_vec(input_size)?;
        let mut weights = reserved_fft_vec(nfft)?;
        let mut buffer = reserved_fft_vec(nfft)?;
        let mut sums = reserved_fft_vec(nfft / 2 + 1)?;
        let fft = self.planner.plan_fft_forward(nfft);
        let mut scratch = reserved_fft_vec(fft.get_inplace_scratch_len())?;
        input.resize(input_size, 0.0);
        weights.extend((0..nfft).map(|i| symmetric_hann(nfft, i)));
        buffer.resize(nfft, Complex::new(0.0, 0.0));
        scratch.resize(fft.get_inplace_scratch_len(), Complex::new(0.0, 0.0));
        sums.resize(nfft / 2 + 1, 0.0);
        Ok(FftAccumulator {
            fft,
            rate,
            weighting: weighting.trim().to_ascii_uppercase(),
            hop,
            remaining: frames,
            windows: 0,
            filled: 0,
            input,
            weights,
            buffer,
            scratch,
            sums,
            failure: None,
        })
    }

    /// SciPy-compatible periodic Hann STFT, no boundary extension or padding.
    pub fn stft(
        &mut self,
        samples: &[f64],
        rate: f64,
        nfft: usize,
        overlap: f64,
    ) -> Result<Stft, DspError> {
        self.stft_cancellable(samples, rate, nfft, overlap, &|| false)
    }

    pub(crate) fn stft_cancellable(
        &mut self,
        samples: &[f64],
        rate: f64,
        nfft: usize,
        overlap: f64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Stft, DspError> {
        if cancelled() {
            return Err(DspError::Cancelled);
        }
        if samples.is_empty() {
            return Err(DspError::EmptyInput);
        }
        valid_rate(rate)?;
        if nfft == 0 {
            return Err(DspError::InvalidFftSize);
        }
        if !overlap.is_finite() || !(0.0..1.0).contains(&overlap) {
            return Err(DspError::InvalidOverlap);
        }
        valid_samples(samples)?;
        let size = nfft.min(samples.len());
        let hop = stft_hop(size, overlap);
        let mut window = self.stft_window(size);
        let bins = size / 2 + 1;
        let frequencies = (0..bins).map(|i| i as f64 * rate / size as f64).collect();
        let mut times = Vec::new();
        let mut levels_db = vec![Vec::new(); bins];
        let mut start: usize = 0;
        while start <= samples.len() - size {
            if cancelled() {
                return Err(DspError::Cancelled);
            }
            times.push((start as f64 + size as f64 / 2.0) / rate);
            for (row, level) in levels_db
                .iter_mut()
                .zip(window.levels(&samples[start..start + size]))
            {
                row.push(level);
            }
            let Some(next) = start.checked_add(hop) else {
                break;
            };
            start = next;
        }
        if cancelled() {
            return Err(DspError::Cancelled);
        }
        Ok(Stft {
            times,
            frequencies,
            levels_db,
        })
    }

    fn frequency_weighted(&mut self, samples: &[f64], rate: f64, weighting: &str) -> Vec<f64> {
        if samples.is_empty() || !matches!(weighting, "A" | "C") {
            return samples.to_vec();
        }
        let size = samples.len();
        let forward = self.planner.plan_fft_forward(size);
        let inverse = self.planner.plan_fft_inverse(size);
        let mut buffer: Vec<Complex<f64>> = samples
            .iter()
            .map(|&sample| Complex::new(sample, 0.0))
            .collect();
        forward.process(&mut buffer);
        for (i, bin) in buffer.iter_mut().enumerate() {
            let frequency = i.min(size - i) as f64 * rate / size as f64;
            *bin *= 10.0_f64.powf(weight_db(frequency, weighting) / 20.0);
        }
        inverse.process(&mut buffer);
        buffer.iter().map(|value| value.re / size as f64).collect()
    }

    /// Equivalent continuous SPL over the complete signal, in dB re 20 µPa.
    pub fn spl_leq(
        &mut self,
        samples: &[f64],
        rate: f64,
        weighting: &str,
    ) -> Result<f64, DspError> {
        if samples.is_empty() {
            return Ok(f64::NEG_INFINITY);
        }
        valid_rate(rate)?;
        valid_samples(samples)?;
        let weighted = self.frequency_weighted(samples, rate, weighting);
        let mean_square =
            weighted.iter().map(|value| value * value).sum::<f64>() / weighted.len() as f64;
        Ok(if mean_square <= 0.0 {
            f64::NEG_INFINITY
        } else {
            10.0 * (mean_square / REF_PRESSURE.powi(2)).log10()
        })
    }

    /// Full chunks only, matching the legacy display trace (a shorter input
    /// is emitted as one chunk; a final partial chunk is omitted).
    pub fn spl_trace(
        samples: &[f64],
        rate: f64,
        weighting: &str,
        time_constant: f64,
        chunk_duration: f64,
    ) -> Result<(Vec<f64>, Vec<f64>), DspError> {
        if samples.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let chunk = spl_chunk_frames(rate, chunk_duration)?;
        let mut detector = SplDetector::new(rate, weighting, time_constant)?;
        let mut times = Vec::new();
        let mut levels = Vec::new();
        if samples.len() < chunk {
            times.push(samples.len() as f64 / rate);
            levels.push(detector.process(samples)?);
        } else {
            for (index, values) in samples.chunks_exact(chunk).enumerate() {
                times.push(((index + 1) * chunk) as f64 / rate);
                levels.push(detector.process(values)?);
            }
        }
        Ok((times, levels))
    }
}

pub(crate) fn spl_chunk_frames(rate: f64, chunk_duration: f64) -> Result<usize, DspError> {
    valid_rate(rate)?;
    if !chunk_duration.is_finite() || chunk_duration <= 0.0 {
        return Err(DspError::InvalidChunkDuration);
    }
    let rounded = (rate * chunk_duration).round_ties_even().max(1.0);
    if !rounded.is_finite() || rounded > usize::MAX as f64 {
        return Err(DspError::InvalidChunkDuration);
    }
    Ok(rounded as usize)
}

/// Apply stored microphone sensitivity in Pa/V; zero or absent means unchanged.
pub fn apply_mic_calibration(
    samples: &[f64],
    sensitivity: Option<f64>,
) -> Result<Vec<f64>, DspError> {
    valid_samples(samples)?;
    if sensitivity.is_some_and(|value| !value.is_finite()) {
        return Err(DspError::InvalidSensitivity);
    }
    let gain = sensitivity.filter(|&value| value != 0.0).unwrap_or(1.0);
    let mut output = Vec::new();
    output
        .try_reserve_exact(samples.len())
        .map_err(|_| DspError::AllocationFailed)?;
    for value in samples {
        let calibrated = value * gain;
        if !calibrated.is_finite() {
            return Err(DspError::NumericalInstability);
        }
        output.push(calibrated);
    }
    Ok(output)
}

/// Nominal centers and Nyquist selection match the legacy Python filter bank.
pub const OCTAVE_CENTER_FREQS: [f64; 30] = [
    25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0,
    630.0, 800.0, 1000.0, 1250.0, 1600.0, 2000.0, 2500.0, 3150.0, 4000.0, 5000.0, 6300.0, 8000.0,
    10000.0, 12500.0, 16000.0, 20000.0,
];

#[derive(Debug, Clone, Copy)]
struct SosSection {
    b: [f64; 3],
    a: [f64; 2],
    zi: [f64; 2],
}

pub const CAPTURE_HIGHPASS_CUTOFF_HZ: f64 = 20.0;

fn butterworth_highpass(cutoff_hz: f64, rate: f64) -> Result<[SosSection; 2], DspError> {
    valid_rate(rate)?;
    if !(cutoff_hz.is_finite() && cutoff_hz > 0.0 && cutoff_hz < rate * 0.5) {
        return Err(DspError::InvalidCutoff);
    }
    // Pre-warp for the bilinear transform; cascade the lower-Q pole pair first.
    let t = (PI * (cutoff_hz / rate)).tan();
    let t2 = t * t;
    Ok([PI / 8.0, 3.0 * PI / 8.0].map(|pole_angle| {
        let damping = 2.0 * pole_angle.cos() * t;
        let k = 1.0 / (1.0 + damping + t2);
        SosSection {
            b: [k, -2.0 * k, k],
            a: [2.0 * (t2 - 1.0) * k, (1.0 - damping + t2) * k],
            zi: [-k, k],
        }
    }))
}

/// Streaming fourth-order Butterworth high-pass filter for one capture channel.
#[derive(Debug)]
pub struct CaptureHighPassFilter {
    sections: [SosSection; 2],
    states: Option<[SosState; 2]>,
}

impl CaptureHighPassFilter {
    pub fn new(cutoff_hz: f64, rate: f64) -> Result<Self, DspError> {
        Ok(Self {
            sections: butterworth_highpass(cutoff_hz, rate)?,
            states: None,
        })
    }

    /// Replace non-finite samples with silence without advancing the filter.
    pub fn process_sample(&mut self, x: f32) -> f32 {
        if !x.is_finite() {
            return 0.0;
        }
        let x = f64::from(x);
        let [first, second] = self.states.get_or_insert_with(|| {
            // The first section's exact DC delays cancel b0*x. Its output
            // is zero, so the second section must start at rest, not at x.
            [
                SosState::new(self.sections[0], x),
                SosState::with_delays(self.sections[1], [0.0; 2]),
            ]
        });
        second.push(first.push(x)) as f32
    }
}

/// Independent filter state for each physical channel of interleaved input.
#[derive(Debug)]
pub struct ChannelHighPassBank {
    channels: usize,
    filters: Vec<CaptureHighPassFilter>,
}

impl ChannelHighPassBank {
    pub fn new(channels: usize, cutoff_hz: f64, rate: f64) -> Result<Self, DspError> {
        if channels == 0 {
            return Err(DspError::InvalidChannelCount);
        }
        let sections = butterworth_highpass(cutoff_hz, rate)?;
        let mut filters = Vec::new();
        filters
            .try_reserve_exact(channels)
            .map_err(|_| DspError::AllocationFailed)?;
        filters.resize_with(channels, || CaptureHighPassFilter {
            sections,
            states: None,
        });
        Ok(Self { channels, filters })
    }

    pub fn process_interleaved_into(
        &mut self,
        raw: &[f32],
        filtered: &mut [f32],
    ) -> Result<(), DspError> {
        self.process_interleaved_masked_into(raw, filtered, None)
    }

    /// Copy a skipped channel verbatim without advancing its state. On invalid
    /// geometry neither the output nor the filter bank is modified.
    pub fn process_interleaved_masked_into(
        &mut self,
        raw: &[f32],
        filtered: &mut [f32],
        skip_channel: Option<usize>,
    ) -> Result<(), DspError> {
        if raw.len() != filtered.len() || raw.len() % self.channels != 0 {
            return Err(DspError::InputLengthMismatch);
        }
        if skip_channel.is_some_and(|index| index >= self.channels) {
            return Err(DspError::InvalidChannelIndex);
        }
        for (input, output) in raw
            .chunks_exact(self.channels)
            .zip(filtered.chunks_exact_mut(self.channels))
        {
            for (index, ((&sample, target), filter)) in
                input.iter().zip(output).zip(&mut self.filters).enumerate()
            {
                *target = if skip_channel == Some(index) {
                    sample
                } else {
                    filter.process_sample(sample)
                };
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct OctaveBand {
    center: f64,
    sections: [SosSection; 4],
}

/// Reusable fourth-order Butterworth band-pass bank. Construct and call this
/// only on an analysis worker: filter design and signal buffers allocate and
/// execute work proportional to the number of samples and available bands.
pub struct OctaveFilterBank {
    bands: Vec<OctaveBand>,
}

impl OctaveFilterBank {
    pub fn new(sample_rate: f64) -> Result<Self, DspError> {
        valid_rate(sample_rate)?;
        let factor = 2.0_f64.powf(1.0 / 6.0);
        let mut bands = Vec::new();
        bands
            .try_reserve_exact(OCTAVE_CENTER_FREQS.len())
            .map_err(|_| DspError::AllocationFailed)?;
        for center in OCTAVE_CENTER_FREQS {
            if center * factor < sample_rate / 2.0 {
                bands.push(OctaveBand {
                    center,
                    sections: butterworth_bandpass(center / factor, center * factor, sample_rate)?,
                });
            }
        }
        Ok(Self { bands })
    }

    /// Per-band 20*log10(RMS) followed by A/C center-frequency correction;
    /// these are not dB re 20 µPa. An empty signal yields empty arrays and
    /// exact silence is -∞, matching the legacy `compute_octave_bands`.
    pub fn compute(&self, samples: &[f64], weighting: &str) -> Result<Spectrum, DspError> {
        self.compute_cancellable(samples, weighting, &|| false)
    }

    pub(crate) fn compute_cancellable(
        &self,
        samples: &[f64],
        weighting: &str,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Spectrum, DspError> {
        if cancelled() {
            return Err(DspError::Cancelled);
        }
        if !matches!(weighting, "A" | "C" | "Z") {
            return Err(DspError::InvalidWeighting);
        }
        for block in samples.chunks(4096) {
            if cancelled() {
                return Err(DspError::Cancelled);
            }
            valid_samples(block)?;
        }
        if samples.is_empty() || self.bands.is_empty() {
            return Ok(Spectrum {
                frequencies: Vec::new(),
                levels_db: Vec::new(),
            });
        }
        let pad = 27usize.min(samples.len() - 1);
        let size = samples
            .len()
            .checked_add(pad * 2)
            .ok_or(DspError::AllocationFailed)?;
        let mut source_extended = Vec::new();
        source_extended
            .try_reserve_exact(size)
            .map_err(|_| DspError::AllocationFailed)?;
        for index in (1..=pad).rev() {
            source_extended.push(2.0 * samples[0] - samples[index]);
        }
        source_extended.extend_from_slice(samples);
        let last = samples.len() - 1;
        for index in 0..pad {
            source_extended.push(2.0 * samples[last] - samples[last - 1 - index]);
        }
        if source_extended[..pad]
            .iter()
            .chain(&source_extended[size - pad..])
            .any(|x| !x.is_finite())
        {
            return Err(DspError::NumericalInstability);
        }
        let first = source_extended[0];
        let mut work = Vec::new();
        work.try_reserve_exact(size)
            .map_err(|_| DspError::AllocationFailed)?;
        work.resize(size, 0.0);
        let mut frequencies = Vec::new();
        let mut levels_db = Vec::new();
        frequencies
            .try_reserve_exact(self.bands.len())
            .map_err(|_| DspError::AllocationFailed)?;
        levels_db
            .try_reserve_exact(self.bands.len())
            .map_err(|_| DspError::AllocationFailed)?;
        for band in &self.bands {
            let level = evaluate_octave_band(
                band,
                &source_extended,
                &mut work,
                first,
                pad,
                samples.len(),
                weighting,
                cancelled,
            )?;
            frequencies.push(band.center);
            levels_db.push(level);
        }
        Ok(Spectrum {
            frequencies,
            levels_db,
        })
    }

    /// Parallel counterpart of `compute_cancellable` for `Sync` cancellation
    /// callbacks. Produces bit-for-bit identical output in original band order.
    pub(crate) fn compute_cancellable_sync(
        &self,
        samples: &[f64],
        weighting: &str,
        cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<Spectrum, DspError> {
        if self.bands.len() < 4 || samples.len() < 16_384 {
            return self.compute_cancellable(samples, weighting, cancelled);
        }
        let workers = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
            .clamp(1, 8)
            .min(self.bands.len());
        if workers <= 1 {
            return self.compute_cancellable(samples, weighting, cancelled);
        }
        if cancelled() {
            return Err(DspError::Cancelled);
        }
        if !matches!(weighting, "A" | "C" | "Z") {
            return Err(DspError::InvalidWeighting);
        }
        for block in samples.chunks(4096) {
            if cancelled() {
                return Err(DspError::Cancelled);
            }
            valid_samples(block)?;
        }
        let pad = 27usize.min(samples.len() - 1);
        let size = samples
            .len()
            .checked_add(pad * 2)
            .ok_or(DspError::AllocationFailed)?;
        let mut source_extended = Vec::new();
        source_extended
            .try_reserve_exact(size)
            .map_err(|_| DspError::AllocationFailed)?;
        for index in (1..=pad).rev() {
            source_extended.push(2.0 * samples[0] - samples[index]);
        }
        source_extended.extend_from_slice(samples);
        let last = samples.len() - 1;
        for index in 0..pad {
            source_extended.push(2.0 * samples[last] - samples[last - 1 - index]);
        }
        if source_extended[..pad]
            .iter()
            .chain(&source_extended[size - pad..])
            .any(|x| !x.is_finite())
        {
            return Err(DspError::NumericalInstability);
        }
        let first = source_extended[0];
        let sample_len = samples.len();
        let abort = std::sync::atomic::AtomicBool::new(false);
        let chunk_size = self.bands.len().div_ceil(workers);
        let chunk_results: Vec<Result<Vec<(f64, f64)>, DspError>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for bands_chunk in self.bands.chunks(chunk_size) {
                let source_ref = &source_extended;
                let abort_ref = &abort;
                handles.push(scope.spawn(move || {
                    crate::audio_output::lower_compute_thread_priority();
                    let mut work = Vec::new();
                    work.try_reserve_exact(size)
                        .map_err(|_| DspError::AllocationFailed)?;
                    work.resize(size, 0.0);
                    let mut out = Vec::with_capacity(bands_chunk.len());
                    let check = || abort_ref.load(std::sync::atomic::Ordering::Relaxed) || cancelled();
                    for band in bands_chunk {
                        match evaluate_octave_band(
                            band,
                            source_ref,
                            &mut work,
                            first,
                            pad,
                            sample_len,
                            weighting,
                            &check,
                        ) {
                            Ok(level) => out.push((band.center, level)),
                            Err(err) => {
                                abort_ref.store(true, std::sync::atomic::Ordering::Relaxed);
                                return Err(err);
                            }
                        }
                    }
                    Ok(out)
                }));
            }
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or(Err(DspError::NumericalInstability))
                })
                .collect()
        });
        let mut frequencies = Vec::new();
        let mut levels_db = Vec::new();
        frequencies
            .try_reserve_exact(self.bands.len())
            .map_err(|_| DspError::AllocationFailed)?;
        levels_db
            .try_reserve_exact(self.bands.len())
            .map_err(|_| DspError::AllocationFailed)?;
        for chunk in chunk_results {
            for (center, level) in chunk? {
                frequencies.push(center);
                levels_db.push(level);
            }
        }
        Ok(Spectrum {
            frequencies,
            levels_db,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_octave_band(
    band: &OctaveBand,
    source_extended: &[f64],
    work: &mut [f64],
    first: f64,
    pad: usize,
    sample_len: usize,
    weighting: &str,
    cancelled: &impl Fn() -> bool,
) -> Result<f64, DspError> {
    work.copy_from_slice(source_extended);
    filter_sos(work, &band.sections, first, cancelled)?;
    let final_value = *work.last().unwrap();
    filter_sos_blocks(
        work.rchunks_mut(4096).map(|block| block.iter_mut().rev()),
        &band.sections,
        final_value,
        cancelled,
    )?;
    let mut sum = 0.0;
    for block in work[pad..pad + sample_len].chunks(4096) {
        if cancelled() {
            return Err(DspError::Cancelled);
        }
        for &value in block {
            sum += value * value;
        }
    }
    if !sum.is_finite() {
        return Err(DspError::NumericalInstability);
    }
    let rms = (sum / sample_len as f64).sqrt();
    let level = if rms <= 0.0 {
        f64::NEG_INFINITY
    } else {
        20.0 * rms.log10() + weight_db(band.center, weighting)
    };
    if level.is_nan() || level == f64::INFINITY {
        return Err(DspError::NumericalInstability);
    }
    Ok(level)
}

/// SciPy's butter(4, [low, high], fs=rate, output="sos"):
/// analog Butterworth poles, bandpass frequency transform, bilinear transform,
/// and nearest-pole/zero SOS pairing with the largest-gain section first.
fn butterworth_bandpass(low: f64, high: f64, rate: f64) -> Result<[SosSection; 4], DspError> {
    let warped_low = 4.0 * (PI * (low / (rate / 2.0)) / 2.0).tan();
    let warped_high = 4.0 * (PI * (high / (rate / 2.0)) / 2.0).tan();
    let bandwidth = warped_high - warped_low;
    let center = (warped_low * warped_high).sqrt();
    if !bandwidth.is_finite() || bandwidth <= 0.0 || !center.is_finite() || center <= 0.0 {
        return Err(DspError::NumericalInstability);
    }
    let mut plus = Vec::with_capacity(4);
    let mut minus = Vec::with_capacity(4);
    for order in [-3.0, -1.0, 1.0, 3.0] {
        let angle = PI * order / 8.0;
        let pole = -Complex::new(angle.cos(), angle.sin()) * (bandwidth / 2.0);
        let root = (pole * pole - Complex::new(center * center, 0.0)).sqrt();
        plus.push(pole + root);
        minus.push(pole - root);
    }
    plus.extend(minus);
    let mut denominator = Complex::new(1.0, 0.0);
    let mut poles = Vec::with_capacity(4);
    for analog in plus {
        denominator *= Complex::new(4.0, 0.0) - analog;
        let digital = (Complex::new(4.0, 0.0) + analog) / (Complex::new(4.0, 0.0) - analog);
        if !digital.re.is_finite() || !digital.im.is_finite() || digital.norm_sqr() >= 1.0 {
            return Err(DspError::NumericalInstability);
        }
        if digital.im > 0.0 {
            poles.push(digital);
        }
    }
    if poles.len() != 4 {
        return Err(DspError::NumericalInstability);
    }
    poles.sort_by(|a, b| {
        a.re.total_cmp(&b.re)
            .then_with(|| a.im.abs().total_cmp(&b.im.abs()))
    });
    let gain = bandwidth.powi(4) * (Complex::new(4.0_f64.powi(4), 0.0) / denominator).re;
    if !gain.is_finite() || gain <= 0.0 {
        return Err(DspError::NumericalInstability);
    }
    let mut zeros = vec![-1.0_f64; 4];
    zeros.extend([1.0_f64; 4]);
    let mut sections = [SosSection {
        b: [0.0; 3],
        a: [0.0; 2],
        zi: [0.0; 2],
    }; 4];
    for section in (0..4).rev() {
        let index = poles
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| (1.0 - a.norm()).abs().total_cmp(&(1.0 - b.norm()).abs()))
            .map(|(i, _)| i)
            .unwrap();
        let pole = poles.remove(index);
        let mut choose_zero = || {
            let index = zeros
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (pole - Complex::new(**a, 0.0))
                        .norm()
                        .total_cmp(&(pole - Complex::new(**b, 0.0)).norm())
                })
                .map(|(i, _)| i)
                .unwrap();
            zeros.remove(index)
        };
        let z1 = choose_zero();
        let z2 = choose_zero();
        sections[section] = SosSection {
            b: [1.0, -(z1 + z2), z1 * z2],
            a: [-2.0 * pole.re, pole.norm_sqr()],
            zi: [0.0; 2],
        };
    }
    for value in &mut sections[0].b {
        *value *= gain;
    }
    let mut scale = 1.0;
    for section in &mut sections {
        let a1 = section.a[0];
        let a2 = section.a[1];
        let [b0, b1, b2] = section.b;
        let rhs = [b1 - a1 * b0, b2 - a2 * b0];
        let solution = solve_two_by_two([[1.0 + a1, -1.0], [a2, 1.0]], rhs)?;
        section.zi = [scale * solution[0], scale * solution[1]];
        let denominator = 1.0 + a1 + a2;
        if denominator == 0.0 {
            return Err(DspError::NumericalInstability);
        }
        scale *= (b0 + b1 + b2) / denominator;
        if !scale.is_finite() || section.zi.iter().any(|value| !value.is_finite()) {
            return Err(DspError::NumericalInstability);
        }
    }
    Ok(sections)
}

fn solve_two_by_two(mut a: [[f64; 2]; 2], mut b: [f64; 2]) -> Result<[f64; 2], DspError> {
    if a[1][0].abs() > a[0][0].abs() {
        a.swap(0, 1);
        b.swap(0, 1);
    }
    if a[0][0] == 0.0 {
        return Err(DspError::NumericalInstability);
    }
    let ratio = a[1][0] / a[0][0];
    a[1][1] -= ratio * a[0][1];
    b[1] -= ratio * b[0];
    if a[1][1] == 0.0 {
        return Err(DspError::NumericalInstability);
    }
    let y = b[1] / a[1][1];
    let x = (b[0] - a[0][1] * y) / a[0][0];
    if !x.is_finite() || !y.is_finite() {
        return Err(DspError::NumericalInstability);
    }
    Ok([x, y])
}

#[derive(Debug)]
struct SosState {
    b: [f64; 3],
    a: [f64; 2],
    delay1: f64,
    delay2: f64,
}

impl SosState {
    fn new(section: SosSection, initial: f64) -> Self {
        Self::with_delays(section, section.zi.map(|zi| zi * initial))
    }

    fn with_delays(section: SosSection, [delay1, delay2]: [f64; 2]) -> Self {
        Self {
            b: section.b,
            a: section.a,
            delay1,
            delay2,
        }
    }

    #[inline(always)]
    fn push(&mut self, input: f64) -> f64 {
        let [b0, b1, b2] = self.b;
        let [a1, a2] = self.a;
        let output = b0 * input + self.delay1;
        self.delay1 = b1 * input - a1 * output + self.delay2;
        self.delay2 = b2 * input - a2 * output;
        output
    }

    fn is_finite(&self) -> bool {
        self.delay1.is_finite() && self.delay2.is_finite()
    }
}

fn filter_sos(
    samples: &mut [f64],
    sections: &[SosSection; 4],
    initial: f64,
    cancelled: &impl Fn() -> bool,
) -> Result<(), DspError> {
    filter_sos_blocks(
        samples.chunks_mut(4096).map(|block| block.iter_mut()),
        sections,
        initial,
        cancelled,
    )
}

fn filter_sos_blocks<'a, I: Iterator<Item = &'a mut f64>>(
    blocks: impl Iterator<Item = I>,
    sections: &[SosSection; 4],
    initial: f64,
    cancelled: &impl Fn() -> bool,
) -> Result<(), DspError> {
    let [mut first, mut second, mut third, mut fourth] =
        sections.map(|section| SosState::new(section, initial));
    for block in blocks {
        if cancelled() {
            return Err(DspError::Cancelled);
        }
        for sample in block {
            let filtered = first.push(*sample);
            let filtered = second.push(filtered);
            let filtered = third.push(filtered);
            *sample = fourth.push(filtered);
            if !sample.is_finite() {
                return Err(DspError::NumericalInstability);
            }
        }
        // Non-finite output propagates through the cascade. A non-finite
        // delay cannot recover on a later sample. Check delays at the end
        // of each block to catch overflow while output is still finite.
        if !first.is_finite() || !second.is_finite() || !third.is_finite() || !fourth.is_finite() {
            return Err(DspError::NumericalInstability);
        }
    }
    Ok(())
}

#[cfg(test)]
mod capture_highpass_tests {
    use super::*;

    const RATES: [f64; 4] = [48_000.0, 51_200.0, 96_000.0, 192_000.0];
    const CUTOFF: f64 = CAPTURE_HIGHPASS_CUTOFF_HZ;

    #[test]
    fn constant_dc_starts_and_stays_at_bit_exact_positive_zero() {
        for rate in RATES {
            for dc in [-f32::MAX, -0.37, -0.0, 0.73, f32::MAX] {
                let mut filter = CaptureHighPassFilter::new(CUTOFF, rate).unwrap();
                for _ in 0..4096 {
                    assert_eq!(filter.process_sample(dc).to_bits(), 0);
                }
            }
        }
    }

    #[test]
    fn butterworth_response_at_all_capture_rates() {
        for rate in RATES {
            for (hz, min_db, max_db) in [
                (0.0, f64::NEG_INFINITY, -60.0),
                (5.0, -50.0, -40.0),
                (10.0, -26.0, -20.0),
                (20.0, -3.5, -2.5),
                (100.0, -0.1, 0.1),
                (1000.0, -0.1, 0.1),
            ] {
                let mut filter = CaptureHighPassFilter::new(CUTOFF, rate).unwrap();
                let frames = rate as usize;
                let (mut input_power, mut output_power) = (0.0, 0.0);
                for i in 0..2 * frames {
                    let x = (2.0 * PI * hz * i as f64 / rate).cos() as f32;
                    let y = filter.process_sample(x);
                    if i >= frames {
                        input_power += f64::from(x).powi(2);
                        output_power += f64::from(y).powi(2);
                    }
                }
                let db = 10.0 * (output_power / input_power).log10();
                assert!(
                    (min_db..=max_db).contains(&db),
                    "{rate} Hz @ {hz} Hz: {db} dB"
                );
            }
        }
    }

    #[test]
    fn interleaved_chunks_match_single_pass_and_masked_channel_stays_raw() {
        for rate in RATES {
            let raw: Vec<_> = (0..9001)
                .flat_map(|i| {
                    let phase = 2.0 * PI * i as f64 / rate;
                    [
                        0.5 + ((5.0 * phase).sin() + (100.0 * phase).sin() + (1000.0 * phase).sin())
                            as f32,
                        -(10.0 * phase).cos() as f32,
                    ]
                })
                .collect();
            let mut single_pass = vec![0.0; raw.len()];
            ChannelHighPassBank::new(2, CUTOFF, rate)
                .unwrap()
                .process_interleaved_into(&raw, &mut single_pass)
                .unwrap();
            let mut reference = [(); 2].map(|()| CaptureHighPassFilter::new(CUTOFF, rate).unwrap());
            for (input, output) in raw.chunks_exact(2).zip(single_pass.chunks_exact(2)) {
                for (channel, filter) in reference.iter_mut().enumerate() {
                    assert_eq!(
                        output[channel].to_bits(),
                        filter.process_sample(input[channel]).to_bits()
                    );
                }
            }
            for skip in [None, Some(1)] {
                let mut bank = ChannelHighPassBank::new(2, CUTOFF, rate).unwrap();
                let mut split = vec![0.0; raw.len()];
                let mut start = 0;
                for frames in [1, 7, 256, 3, 2048, 6686] {
                    let end = start + 2 * frames;
                    bank.process_interleaved_masked_into(
                        &raw[start..end],
                        &mut split[start..end],
                        skip,
                    )
                    .unwrap();
                    start = end;
                }
                assert_eq!(start, raw.len());
                for (i, y) in split.iter().enumerate() {
                    let expected = if skip == Some(i % 2) {
                        raw[i]
                    } else {
                        single_pass[i]
                    };
                    assert_eq!(y.to_bits(), expected.to_bits());
                }
            }
        }
    }

    #[test]
    fn non_finite_samples_do_not_initialize_or_advance_the_filter() {
        let rate = RATES[0];
        let bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        let mut actual = CaptureHighPassFilter::new(CUTOFF, rate).unwrap();
        let mut expected = CaptureHighPassFilter::new(CUTOFF, rate).unwrap();
        for x in bad {
            assert_eq!(actual.process_sample(x).to_bits(), 0);
        }
        assert_eq!(actual.process_sample(0.5).to_bits(), 0);
        expected.process_sample(0.5);
        for x in [-0.8, 1.0, 0.3, 0.0] {
            let y = actual.process_sample(x);
            assert!(y.is_finite());
            assert_eq!(y.to_bits(), expected.process_sample(x).to_bits());
            for bad_x in bad {
                assert_eq!(actual.process_sample(bad_x).to_bits(), 0);
            }
        }
    }

    #[test]
    fn rejects_invalid_filter_and_buffer_geometry() {
        for rate in [
            0.0,
            -48_000.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            39.0,
            40.0,
        ] {
            assert!(CaptureHighPassFilter::new(CUTOFF, rate).is_err(), "{rate}");
        }
        for cutoff in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            24_000.0,
            24_001.0,
        ] {
            assert!(
                CaptureHighPassFilter::new(cutoff, 48_000.0).is_err(),
                "{cutoff}"
            );
        }
        assert!(ChannelHighPassBank::new(0, CUTOFF, RATES[0]).is_err());
        let mut bank = ChannelHighPassBank::new(2, CUTOFF, RATES[0]).unwrap();
        assert!(bank
            .process_interleaved_into(&[1.0; 3], &mut [0.0; 3])
            .is_err());
        assert!(bank
            .process_interleaved_into(&[1.0; 4], &mut [0.0; 2])
            .is_err());
        assert!(bank
            .process_interleaved_masked_into(&[1.0; 4], &mut [0.0; 4], Some(2))
            .is_err());
        let mut output = [1.0; 2];
        bank.process_interleaved_into(&[0.25, 0.75], &mut output)
            .unwrap();
        assert_eq!(output.map(f32::to_bits), [0; 2]);
    }
}

#[cfg(test)]
#[test]
fn stft_processing_cancels_between_fft_windows() {
    use std::cell::Cell;

    let mut dsp = DspEngine::new();
    let samples = [0.25; 512];
    let checks = Cell::new(0);
    let result = dsp.stft_cancellable(&samples, 48_000.0, 64, 0.5, &|| {
        checks.set(checks.get() + 1);
        checks.get() == 4
    });
    assert_eq!(result, Err(DspError::Cancelled));
    assert_eq!(checks.get(), 4);

    let expected = dsp.stft(&samples, 48_000.0, 64, 0.5).unwrap();
    assert_eq!(expected.times.len(), 15);
    assert_eq!(
        dsp.stft_cancellable(&samples, 48_000.0, 64, 0.5, &|| false),
        Ok(expected)
    );
}

#[cfg(test)]
#[test]
fn octave_processing_can_cancel_between_filter_blocks() {
    use std::cell::Cell;

    let bank = OctaveFilterBank::new(48_000.0).unwrap();
    let samples = vec![0.25; 12_288];
    let checks = Cell::new(0);
    let result = bank.compute_cancellable(&samples, "Z", &|| {
        checks.set(checks.get() + 1);
        checks.get() == 3
    });

    assert_eq!(result, Err(DspError::Cancelled));
    assert_eq!(checks.get(), 3);
}

#[cfg(test)]
#[test]
fn octave_parallel_matches_sequential_bit_for_bit() {
    let bank = OctaveFilterBank::new(48_000.0).unwrap();
    let samples: Vec<f64> = (0..48_000)
        .map(|i| {
            let t = i as f64 / 48_000.0;
            0.3 * (2.0 * PI * 1000.0 * t).sin() + 0.15 * (2.0 * PI * 250.0 * t).cos()
        })
        .collect();
    let seq = bank.compute_cancellable(&samples, "A", &|| false).unwrap();
    let par = bank
        .compute_cancellable_sync(&samples, "A", &|| false)
        .unwrap();
    assert_eq!(seq.frequencies, par.frequencies);
    assert_eq!(seq.levels_db.len(), par.levels_db.len());
    for (a, b) in seq.levels_db.iter().zip(&par.levels_db) {
        assert_eq!(a.to_bits(), b.to_bits());
    }
    assert_eq!(
        bank.compute_cancellable_sync(&samples, "A", &|| true),
        Err(DspError::Cancelled)
    );
}

#[cfg(test)]
#[test]
fn octave_processing_rejects_overflow_in_the_last_samples_filter_state() {
    let identity = SosSection {
        b: [1.0, 0.0, 0.0],
        a: [0.0, 0.0],
        zi: [0.0, 0.0],
    };
    let mut sections = [identity; 4];
    sections[0].b[2] = f64::MAX;
    let mut samples = [2.0];

    assert_eq!(
        filter_sos(&mut samples, &sections, 0.0, &|| false),
        Err(DspError::NumericalInstability)
    );
}

struct WeightedPlanCache {
    len: usize,
    forward: Arc<dyn Fft<f64>>,
    inverse: Arc<dyn Fft<f64>>,
    gains: Vec<f64>,
    buffer: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
}

/// Stateful exponential pressure-squared detector. A/C weighting is applied
/// to each individual block as in the current Python implementation.
pub struct SplDetector {
    engine: DspEngine,
    rate: f64,
    weighting: String,
    alpha: f64,
    state: Option<f64>,
    weighted_cache: Option<WeightedPlanCache>,
}

impl SplDetector {
    pub fn new(rate: f64, weighting: &str, time_constant: f64) -> Result<Self, DspError> {
        valid_rate(rate)?;
        if !time_constant.is_finite() || time_constant <= 0.0 {
            return Err(DspError::InvalidTimeConstant);
        }
        Ok(Self {
            engine: DspEngine::new(),
            rate,
            weighting: weighting.to_owned(),
            alpha: 1.0 - (-1.0 / (rate * time_constant)).exp(),
            state: None,
            weighted_cache: None,
        })
    }

    pub fn process(&mut self, samples: &[f64]) -> Result<f64, DspError> {
        if samples.is_empty() {
            return Ok(f64::NEG_INFINITY);
        }
        valid_samples(samples)?;
        let size = samples.len();
        let mut state = if matches!(self.weighting.as_str(), "A" | "C") {
            let need_rebuild = self
                .weighted_cache
                .as_ref()
                .is_none_or(|cache| cache.len != size);
            if need_rebuild {
                let forward = self.engine.planner.plan_fft_forward(size);
                let inverse = self.engine.planner.plan_fft_inverse(size);
                let scratch_len = forward
                    .get_inplace_scratch_len()
                    .max(inverse.get_inplace_scratch_len());
                let mut gains = Vec::with_capacity(size);
                for i in 0..size {
                    let frequency = i.min(size - i) as f64 * self.rate / size as f64;
                    gains.push(10.0_f64.powf(weight_db(frequency, &self.weighting) / 20.0));
                }
                self.weighted_cache = Some(WeightedPlanCache {
                    len: size,
                    forward,
                    inverse,
                    gains,
                    buffer: vec![Complex::new(0.0, 0.0); size],
                    scratch: vec![Complex::new(0.0, 0.0); scratch_len],
                });
            }
            let cache = self.weighted_cache.as_mut().expect("initialized above");
            for (slot, &sample) in cache.buffer.iter_mut().zip(samples) {
                *slot = Complex::new(sample, 0.0);
            }
            cache
                .forward
                .process_with_scratch(&mut cache.buffer, &mut cache.scratch);
            for (bin, &gain) in cache.buffer.iter_mut().zip(&cache.gains) {
                *bin *= gain;
            }
            cache
                .inverse
                .process_with_scratch(&mut cache.buffer, &mut cache.scratch);
            let denom = size as f64;
            let initial_sum = cache
                .buffer
                .iter()
                .map(|c| {
                    let v = c.re / denom;
                    v * v
                })
                .sum::<f64>();
            let mut next_state = self.state.unwrap_or(initial_sum / denom);
            for c in &cache.buffer {
                let value = c.re / denom;
                next_state = self.alpha * value * value + (1.0 - self.alpha) * next_state;
            }
            next_state
        } else {
            let denom = size as f64;
            let mut next_state = self.state.unwrap_or_else(|| {
                samples.iter().map(|&value| value * value).sum::<f64>() / denom
            });
            for &value in samples {
                next_state = self.alpha * value * value + (1.0 - self.alpha) * next_state;
            }
            next_state
        };
        if state < 0.0 && state > -1e-24 {
            state = 0.0;
        }
        self.state = Some(state);
        Ok(if state <= 0.0 {
            f64::NEG_INFINITY
        } else {
            10.0 * (state / REF_PRESSURE.powi(2)).log10()
        })
    }

    pub fn reset(&mut self) {
        self.state = None;
    }
}

#[cfg(test)]
#[test]
fn cached_spl_detector_matches_direct_frequency_weighted_across_chunks_and_resizes() {
    for weighting in ["A", "C", "Z"] {
        let mut detector = SplDetector::new(48_000.0, weighting, 0.125).unwrap();
        let mut engine = DspEngine::new();
        let alpha = 1.0 - (-1.0_f64 / (48_000.0 * 0.125)).exp();
        let mut ref_state: Option<f64> = None;
        for chunk_len in [2400usize, 2400, 1200, 2400] {
            let samples: Vec<f64> = (0..chunk_len)
                .map(|i| 0.25 * (2.0 * PI * 1000.0 * i as f64 / 48_000.0).sin())
                .collect();
            let got = detector.process(&samples).unwrap();
            let weighted = engine.frequency_weighted(&samples, 48_000.0, weighting);
            let mut s = ref_state.unwrap_or_else(|| {
                weighted.iter().map(|v| v * v).sum::<f64>() / weighted.len() as f64
            });
            for v in weighted {
                s = alpha * v * v + (1.0 - alpha) * s;
            }
            ref_state = Some(s);
            let expected = 10.0 * (s / REF_PRESSURE.powi(2)).log10();
            assert!((got - expected).abs() < 1e-12, "{weighting} {chunk_len}: {got} vs {expected}");
        }
    }
}
