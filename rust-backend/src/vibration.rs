//! Bounded, offline primitives for part of the legacy vibration payload.
//!
//! Input is already calibrated, just as in `review_payloads.py`; these
//! functions do not apply microphone calibration. Call only from an analysis
//! worker, never an audio callback or the WAV writer. The caller must bound
//! concurrent analysis jobs and arbitrate memory/CPU against capture; FFT
//! planning itself uses rustfft's infallible internal allocations. The
//! separate [`crate::vibration_trend`] module provides the legacy frequency
//! trend, and [`crate::vibration_payload`] assembles the offline payload. None
//! of these functions is production judgment. Capture/storage arbitration
//! remains a caller duty.
//!
//! The old implementation silently removes non-finite samples, compressing
//! the time axis. This implementation rejects them instead. FFT results whose
//! dominant peak is numerically ambiguous also fail rather than guess; FFT
//! backend rounding can otherwise change `argmax` at a tie or on near-DC data.
//! These checks are conservative heuristics, not a proof that all rounding
//! ambiguities have been excluded on every FFT backend or platform.

use rustfft::{num_complex::Complex, FftPlanner};
use std::f64::consts::PI;
use std::fmt;

mod whole_fft;

pub const MAX_SAMPLES: usize = 1_048_576;
pub const MAX_FFT_POINTS: usize = 4_194_304;
pub const MAX_TREND_POINTS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VibrationError {
    InvalidChannel,
    InvalidSampleRate,
    NonFiniteSample,
    InputTooLong,
    TooManyTrendPoints,
    FftTooLarge,
    AllocationFailed,
    NumericalInstability,
    AmbiguousSpectrum,
    Cancelled,
    UnexpectedFrameCount,
    IncompleteInput,
    StreamInterrupted,
}

impl fmt::Display for VibrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidChannel => "vibration channel index exceeds the supported range",
            Self::InvalidSampleRate => "sample rate must be finite and positive",
            Self::NonFiniteSample => "vibration signal contains non-finite samples",
            Self::InputTooLong => "vibration signal exceeds the analysis limit",
            Self::TooManyTrendPoints => "vibration trend exceeds the analysis limit",
            Self::FftTooLarge => "vibration FFT exceeds the analysis limit",
            Self::AllocationFailed => "cannot allocate vibration analysis buffer",
            Self::NumericalInstability => "vibration calculation overflowed or became unstable",
            Self::AmbiguousSpectrum => "dominant vibration spectrum is numerically ambiguous",
            Self::Cancelled => "vibration analysis was cancelled",
            Self::UnexpectedFrameCount => "vibration input exceeds its declared frame count",
            Self::IncompleteInput => "vibration input ended before its declared frame count",
            Self::StreamInterrupted => {
                "vibration analysis was interrupted before the block completed"
            }
        })
    }
}

impl std::error::Error for VibrationError {}
type Result<T> = std::result::Result<T, VibrationError>;

#[derive(Debug, Clone, PartialEq)]
pub struct AmplitudeSummary {
    pub overall_rms: f64,
    pub overall_peak: f64,
    pub overall_crest_factor: f64,
    pub times_sec: Vec<f64>,
    pub rms_values: Vec<f64>,
    pub peak_values: Vec<f64>,
    pub crest_factors: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FrequencySummary {
    pub dominant_frequency_hz: Option<f64>,
    pub low_frequency_energy_share: f64,
}

/// The ring for a projected 100 ms window is bounded independently of the
/// total recording length. Its logical f64 samples occupy at most 8 MiB;
/// allocated capacity, VecDeque and allocator metadata can be larger. A
/// zero-point summary needs no ring.
pub const MAX_STREAM_WINDOW_SAMPLES: usize = 1_048_576;
const MAX_EXACT_FRAME_COUNT: u64 = 1_u64 << 53;
pub(crate) const CANCEL_CHECK_SAMPLES: usize = 1024;

/// Full-recording amplitude statistics and a bounded display projection.
/// `window_indices` are zero-based positions on the original 100 ms / 50%
/// hop grid, and `source_window_count` counts every complete legacy window.
/// Values for selected windows are calculated from all samples in those
/// windows; omitted windows are not represented or suitable for a limit test.
#[derive(Debug, Clone, PartialEq)]
pub struct AmplitudeProjection {
    pub summary: AmplitudeSummary,
    pub source_window_count: u64,
    pub window_indices: Vec<u64>,
}

impl AmplitudeProjection {
    pub fn is_projected(&self) -> bool {
        self.window_indices.len() as u64 != self.source_window_count
    }
}

#[derive(Clone, Copy, Default)]
struct StreamEnergy {
    sum: f64,
    correction: f64,
    peak: f64,
}

impl StreamEnergy {
    fn add(&mut self, sample: f64) -> Result<()> {
        let squared = sample * sample;
        if !squared.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        let y = squared - self.correction;
        let next = self.sum + y;
        self.correction = (next - self.sum) - y;
        self.sum = next;
        self.peak = self.peak.max(sample.abs());
        if !self.sum.is_finite() || !self.correction.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        Ok(())
    }

    fn finish(self, frames: u64) -> Result<(f64, f64, f64)> {
        if frames == 0 {
            return Err(VibrationError::IncompleteInput);
        }
        let rms = (self.sum / frames as f64).sqrt();
        let crest = if rms > 0.0 { self.peak / rms } else { 0.0 };
        if !rms.is_finite() || !crest.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        Ok((rms, self.peak, crest))
    }
}

/// Shared streaming grid for amplitude and frequency trend. It invokes the
/// window callback only for explicitly projected source windows. The caller
/// must pass already calibrated, gap-free samples in original order.
pub(crate) struct StreamingWindows {
    pub(crate) expected_frames: u64,
    pub(crate) sample_rate: f64,
    pub(crate) window: usize,
    pub(crate) hop: u64,
    pub(crate) source_window_count: u64,
    pub(crate) selected_count: usize,
    received: u64,
    selected_done: usize,
    next_end: u64,
    ring: std::collections::VecDeque<f64>,
    failed: Option<VibrationError>,
}

impl StreamingWindows {
    pub(crate) fn new(expected_frames: u64, sample_rate: f64, max_points: usize) -> Result<Self> {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(VibrationError::InvalidSampleRate);
        }
        if expected_frames > MAX_EXACT_FRAME_COUNT {
            return Err(VibrationError::InputTooLong);
        }
        if max_points > MAX_TREND_POINTS {
            return Err(VibrationError::TooManyTrendPoints);
        }
        let requested = (sample_rate * 0.1).round_ties_even();
        if !requested.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        let window_frames = if expected_frames == 0 {
            0
        } else if requested >= expected_frames as f64 {
            expected_frames
        } else {
            (requested as u64).max(1)
        };
        let hop = (window_frames / 2).max(1);
        let source_window_count = if expected_frames == 0 {
            0
        } else {
            1 + (expected_frames - window_frames) / hop
        };
        let selected_count = source_window_count.min(max_points as u64) as usize;
        // No ring is needed if the caller requests only the exact overall
        // statistics; still retain the true window count for metadata.
        let window = usize::try_from(window_frames).map_err(|_| VibrationError::InputTooLong)?;
        if selected_count != 0 && window > MAX_STREAM_WINDOW_SAMPLES {
            return Err(VibrationError::InputTooLong);
        }
        let mut ring = std::collections::VecDeque::new();
        if selected_count != 0 {
            ring.try_reserve_exact(window)
                .map_err(|_| VibrationError::AllocationFailed)?;
        }
        Ok(Self {
            expected_frames,
            sample_rate,
            window,
            hop,
            source_window_count,
            selected_count,
            received: 0,
            selected_done: 0,
            next_end: if selected_count == 0 {
                u64::MAX
            } else {
                window_frames
            },
            ring,
            failed: None,
        })
    }

    fn selected_index(&self, index: usize) -> u64 {
        if self.selected_count <= 1 {
            return 0;
        }
        // Both factors are bounded (<=2^53 and <=4096), but use u128 so the
        // integer division remains exact on 32- and 64-bit hosts.
        ((index as u128 * u128::from(self.source_window_count - 1))
            / (self.selected_count - 1) as u128) as u64
    }

    pub(crate) fn extend<S, W>(
        &mut self,
        samples: &[f64],
        cancelled: &impl Fn() -> bool,
        mut on_sample: S,
        mut on_window: W,
    ) -> Result<()>
    where
        S: FnMut(f64) -> Result<()>,
        W: FnMut(u64, u64, &[f64], &[f64]) -> Result<()>,
    {
        if let Some(error) = self.failed {
            return Err(error);
        }
        // If a caller-supplied cancellation hook or frequency kernel unwinds,
        // a catcher must not resume from a partially processed block.
        self.failed = Some(VibrationError::StreamInterrupted);
        let result = self.extend_inner(samples, cancelled, &mut on_sample, &mut on_window);
        self.failed = result.as_ref().err().copied();
        result
    }

    fn extend_inner<S, W>(
        &mut self,
        samples: &[f64],
        cancelled: &impl Fn() -> bool,
        on_sample: &mut S,
        on_window: &mut W,
    ) -> Result<()>
    where
        S: FnMut(f64) -> Result<()>,
        W: FnMut(u64, u64, &[f64], &[f64]) -> Result<()>,
    {
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        let count =
            u64::try_from(samples.len()).map_err(|_| VibrationError::UnexpectedFrameCount)?;
        if self
            .received
            .checked_add(count)
            .is_none_or(|end| end > self.expected_frames)
        {
            return Err(VibrationError::UnexpectedFrameCount);
        }
        for (offset, &sample) in samples.iter().enumerate() {
            if offset % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                return Err(VibrationError::Cancelled);
            }
            if !sample.is_finite() {
                return Err(VibrationError::NonFiniteSample);
            }
            on_sample(sample)?;
            if self.selected_count != 0 {
                if self.ring.len() == self.window {
                    self.ring.pop_front();
                }
                self.ring.push_back(sample);
            }
            self.received += 1;
            if self.received == self.next_end {
                let point = self.selected_index(self.selected_done);
                let start = point
                    .checked_mul(self.hop)
                    .ok_or(VibrationError::NumericalInstability)?;
                let (first, second) = self.ring.as_slices();
                on_window(point, start, first, second)?;
                self.selected_done += 1;
                self.next_end = if self.selected_done == self.selected_count {
                    u64::MAX
                } else {
                    self.selected_index(self.selected_done)
                        .checked_mul(self.hop)
                        .and_then(|start| start.checked_add(self.window as u64))
                        .ok_or(VibrationError::NumericalInstability)?
                };
            }
        }
        Ok(())
    }

    pub(crate) fn finish(&self, cancelled: &impl Fn() -> bool) -> Result<()> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        if cancelled() {
            return Err(VibrationError::Cancelled);
        }
        if self.received != self.expected_frames || self.selected_done != self.selected_count {
            return Err(VibrationError::IncompleteInput);
        }
        Ok(())
    }
}

/// Incremental exact overall amplitude with bounded trend visualization.
/// Samples must already be calibrated and contiguous; the decoder owns the
/// physical channel mapping and window's absolute start coordinate. Every
/// sample contributes to the overall statistics. Only real source windows
/// selected on the legacy grid are included in the display projection.
pub struct StreamingAmplitude {
    windows: StreamingWindows,
    overall: StreamEnergy,
    summary: AmplitudeSummary,
    window_indices: Vec<u64>,
}

impl StreamingAmplitude {
    pub fn new(expected_frames: u64, sample_rate: f64, max_points: usize) -> Result<Self> {
        let windows = StreamingWindows::new(expected_frames, sample_rate, max_points)?;
        let count = windows.selected_count;
        Ok(Self {
            windows,
            overall: StreamEnergy::default(),
            summary: AmplitudeSummary {
                overall_rms: 0.0,
                overall_peak: 0.0,
                overall_crest_factor: 0.0,
                times_sec: reserved_vec(count)?,
                rms_values: reserved_vec(count)?,
                peak_values: reserved_vec(count)?,
                crest_factors: reserved_vec(count)?,
            },
            window_indices: reserved_vec(count)?,
        })
    }

    pub fn extend(&mut self, samples: &[f64], cancelled: &impl Fn() -> bool) -> Result<()> {
        let overall = &mut self.overall;
        let summary = &mut self.summary;
        let indices = &mut self.window_indices;
        let sample_rate = self.windows.sample_rate;
        let window = self.windows.window;
        self.windows.extend(
            samples,
            cancelled,
            |sample| overall.add(sample),
            |point, start, first, second| {
                let mut energy = StreamEnergy::default();
                for (index, &sample) in first.iter().chain(second).enumerate() {
                    if index % CANCEL_CHECK_SAMPLES == 0 && cancelled() {
                        return Err(VibrationError::Cancelled);
                    }
                    energy.add(sample)?;
                }
                let (rms, peak, crest) = energy.finish(window as u64)?;
                let time = (start as f64 + window as f64 / 2.0) / sample_rate;
                if !time.is_finite() {
                    return Err(VibrationError::NumericalInstability);
                }
                indices.push(point);
                summary.times_sec.push(time);
                summary.rms_values.push(rms);
                summary.peak_values.push(peak);
                summary.crest_factors.push(crest);
                Ok(())
            },
        )
    }

    pub fn finish(mut self, cancelled: &impl Fn() -> bool) -> Result<Option<AmplitudeProjection>> {
        self.windows.finish(cancelled)?;
        if self.windows.expected_frames == 0 {
            return Ok(None);
        }
        let (rms, peak, crest) = self.overall.finish(self.windows.expected_frames)?;
        self.summary.overall_rms = rms;
        self.summary.overall_peak = peak;
        self.summary.overall_crest_factor = crest;
        Ok(Some(AmplitudeProjection {
            summary: self.summary,
            source_window_count: self.windows.source_window_count,
            window_indices: self.window_indices,
        }))
    }
}

fn validate(samples: &[f64], sample_rate: f64) -> Result<()> {
    if !sample_rate.is_finite() || sample_rate <= 0.0 {
        return Err(VibrationError::InvalidSampleRate);
    }
    if samples.len() > MAX_SAMPLES {
        return Err(VibrationError::InputTooLong);
    }
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err(VibrationError::NonFiniteSample);
    }
    Ok(())
}

fn reserved_vec<T>(capacity: usize) -> Result<Vec<T>> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(capacity)
        .map_err(|_| VibrationError::AllocationFailed)?;
    Ok(result)
}

// Kahan accumulation keeps long input sequences close to NumPy's pairwise
// reduction while refusing overflows instead of emitting a non-finite value.
fn rms_peak(samples: &[f64]) -> Result<(f64, f64, f64)> {
    let (mut sum, mut compensation, mut peak) = (0.0, 0.0, 0.0_f64);
    for &sample in samples {
        let squared = sample * sample;
        if !squared.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        let y = squared - compensation;
        let next = sum + y;
        compensation = (next - sum) - y;
        sum = next;
        peak = peak.max(sample.abs());
        if !sum.is_finite() || !compensation.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
    }
    let rms = (sum / samples.len() as f64).sqrt();
    let crest = if rms > 0.0 { peak / rms } else { 0.0 };
    if !rms.is_finite() || !crest.is_finite() {
        return Err(VibrationError::NumericalInstability);
    }
    Ok((rms, peak, crest))
}

/// Legacy overall RMS/peak/crest and 100-ms, 50%-hop amplitude trends.
/// `Ok(None)` denotes an empty signal; invalid data and limits are errors.
pub fn amplitude_summary(samples: &[f64], sample_rate: f64) -> Result<Option<AmplitudeSummary>> {
    validate(samples, sample_rate)?;
    if samples.is_empty() {
        return Ok(None);
    }
    let requested = (sample_rate * 0.1).round_ties_even();
    if !requested.is_finite() {
        return Err(VibrationError::NumericalInstability);
    }
    // If the requested window exceeds the data, Python emits one window; no
    // enormous floating-point-to-usize cast or artificial hop is needed.
    let (window, hop) = if requested >= samples.len() as f64 {
        (samples.len(), samples.len())
    } else {
        let window = (requested as usize).max(1);
        (window, (window / 2).max(1))
    };
    let points = 1 + (samples.len() - window) / hop;
    if points > MAX_TREND_POINTS {
        return Err(VibrationError::TooManyTrendPoints);
    }
    let (overall_rms, overall_peak, overall_crest_factor) = rms_peak(samples)?;
    let mut times_sec = reserved_vec(points)?;
    let mut rms_values = reserved_vec(points)?;
    let mut peak_values = reserved_vec(points)?;
    let mut crest_factors = reserved_vec(points)?;
    for index in 0..points {
        let start = index * hop;
        let segment = &samples[start..start + window];
        let time = (start as f64 + window as f64 / 2.0) / sample_rate;
        if !time.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        let (rms, peak, crest) = rms_peak(segment)?;
        times_sec.push(time);
        rms_values.push(rms);
        peak_values.push(peak);
        crest_factors.push(crest);
    }
    Ok(Some(AmplitudeSummary {
        overall_rms,
        overall_peak,
        overall_crest_factor,
        times_sec,
        rms_values,
        peak_values,
        crest_factors,
    }))
}

/// Legacy overall dominant frequency and <=200 Hz energy share, not a
/// frequency-trend or a fundamental-frequency estimate. Some nonzero DC-only
/// signals and numerical ties are rejected when rounding could change the
/// legacy `argmax`.
pub fn frequency_summary(samples: &[f64], sample_rate: f64) -> Result<Option<FrequencySummary>> {
    summarize_frequency(samples, sample_rate, false, &|| false)
}

/// Numerical working-set estimate for the child process, including the exact
/// calibrated f64 input. Runtime, WAV decoding and process overhead are extra.
pub(crate) fn isolated_frequency_workspace_bytes(frames: u64) -> Option<u64> {
    whole_fft::workspace_bytes(frames)
}

/// Whole-window vibration spectrum for a memory-bounded child analysis worker.
/// This uses the same preprocessing and reduction as the ordinary short path.
pub(crate) fn frequency_summary_isolated(
    samples: &[f64],
    sample_rate: f64,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<FrequencySummary>> {
    summarize_frequency(samples, sample_rate, true, cancelled)
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(VibrationError::Cancelled);
    }
    Ok(())
}

fn summarize_frequency(
    samples: &[f64],
    sample_rate: f64,
    isolated: bool,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<FrequencySummary>> {
    check_cancelled(cancelled)?;
    if !sample_rate.is_finite() || sample_rate <= 0.0 {
        return Err(VibrationError::InvalidSampleRate);
    }
    let limit = if isolated {
        whole_fft::MAX_FRAMES
    } else {
        MAX_SAMPLES
    };
    if samples.len() > limit {
        return Err(VibrationError::InputTooLong);
    }
    if samples.is_empty() {
        return Ok(None);
    }
    let empty = || {
        Some(FrequencySummary {
            dominant_frequency_hz: None,
            low_frequency_energy_share: 0.0,
        })
    };
    let first = samples[0];
    let mut constant = true;
    for block in samples.chunks(CANCEL_CHECK_SAMPLES) {
        check_cancelled(cancelled)?;
        if block.iter().any(|sample| !sample.is_finite()) {
            return Err(VibrationError::NonFiniteSample);
        }
        constant &= block.iter().all(|&value| value == first);
    }
    if samples.len() < 2 || (constant && first == 0.0) {
        return Ok(empty());
    }
    let bits = first.abs().to_bits();
    let exponent = (bits >> 52) & 0x7ff;
    let fraction = bits & ((1_u64 << 52) - 1);
    let exact_power_of_two = if exponent == 0 {
        fraction.is_power_of_two()
    } else {
        fraction == 0
    };
    // For a constant binary power and at most 2^23 elements, every partial
    // sum and its mean are exact provided the total is finite. This includes
    // ordinary DC signals such as [1.0; 8], without guessing for e.g. 0.1.
    if constant && exact_power_of_two && (first * samples.len() as f64).is_finite() {
        return Ok(empty());
    }
    let mut sum = 0.0;
    let mut correction = 0.0;
    let mut max_abs = 0.0_f64;
    for block in samples.chunks(CANCEL_CHECK_SAMPLES) {
        check_cancelled(cancelled)?;
        for &sample in block {
            let y = sample - correction;
            let next = sum + y;
            correction = (next - sum) - y;
            sum = next;
            max_abs = max_abs.max(sample.abs());
            if !sum.is_finite() || !correction.is_finite() {
                return Err(VibrationError::NumericalInstability);
            }
        }
    }
    let mean = sum / samples.len() as f64;
    let mut max_delta = 0.0_f64;
    for block in samples.chunks(CANCEL_CHECK_SAMPLES) {
        check_cancelled(cancelled)?;
        for &sample in block {
            max_delta = max_delta.max((sample - mean).abs());
        }
    }
    if !max_delta.is_finite() {
        return Err(VibrationError::NumericalInstability);
    }
    // With large DC offsets, slightly different mean-reduction orders can
    // move appreciable energy between bins. This conservative 60 dB bound
    // rejects such cases; it is not a proof for arbitrary input/backends.
    if max_delta <= max_abs * 0.001 {
        return Err(VibrationError::AmbiguousSpectrum);
    }
    let nfft = (samples.len() * 4).next_power_of_two();
    if !isolated && nfft > MAX_FFT_POINTS {
        return Err(VibrationError::FftTooLarge);
    }
    let mut spectrum = if isolated {
        FrequencyGrid::Packed(whole_fft::PackedRealFft::zeroed(nfft, cancelled)?)
    } else {
        let mut values = reserved_vec(nfft)?;
        values.resize(nfft, Complex::new(0.0, 0.0));
        FrequencyGrid::Direct(values)
    };
    let mut nonzero_windowed_sample = false;
    for (index, &sample) in samples.iter().enumerate() {
        if index % CANCEL_CHECK_SAMPLES == 0 {
            check_cancelled(cancelled)?;
        }
        let window = if samples.len() > 2 {
            // np.hanning: 0.5 + 0.5*cos(pi*(1-n+2*i)/(n-1)).
            let position =
                (1.0 - samples.len() as f64 + 2.0 * index as f64) / (samples.len() - 1) as f64;
            0.5 + 0.5 * (PI * position).cos()
        } else {
            1.0
        };
        let value = (sample - mean) * window;
        if !value.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
        nonzero_windowed_sample |= value != 0.0;
        spectrum.set_sample(index, value);
    }
    spectrum.transform(cancelled)?;
    let dc = spectrum.bin(0);
    if !dc.re.is_finite() || !dc.im.is_finite() {
        return Err(VibrationError::NumericalInstability);
    }
    // Match np.fft.rfftfreq(nfft, d=1/sample_rate), including its rounding.
    let frequency_step = 1.0 / (nfft as f64 * (1.0 / sample_rate));
    if !frequency_step.is_finite() || frequency_step <= 0.0 {
        return Err(VibrationError::NumericalInstability);
    }
    let cutoff = 200.0_f64.min(sample_rate / 2.0);
    let (mut total, mut low, mut best, mut second, mut peak_index) = (0.0, 0.0, 0.0, 0.0, 0usize);
    for index in 1..=nfft / 2 {
        if index % CANCEL_CHECK_SAMPLES == 0 {
            check_cancelled(cancelled)?;
        }
        let value = spectrum.bin(index);
        let magnitude = value.re.hypot(value.im);
        let energy = magnitude * magnitude;
        total += energy;
        if index as f64 * frequency_step <= cutoff {
            low += energy;
        }
        if energy > best {
            second = best;
            best = energy;
            peak_index = index;
        } else if energy > second {
            second = energy;
        }
        if !total.is_finite() || !low.is_finite() || !energy.is_finite() {
            return Err(VibrationError::NumericalInstability);
        }
    }
    if total <= 0.0 {
        if nonzero_windowed_sample {
            return Err(VibrationError::AmbiguousSpectrum);
        }
        // Windowing can eliminate all energy, e.g. a 3-point signal whose
        // centered middle value is zero. No peak is then present.
        return Ok(empty());
    }
    if best < f64::MIN_POSITIVE || (best - second).abs() <= best * (64.0 * f64::EPSILON) {
        return Err(VibrationError::AmbiguousSpectrum);
    }
    let dominant = peak_index as f64 * frequency_step;
    let share = (low / total).clamp(0.0, 1.0);
    if !dominant.is_finite() || !share.is_finite() {
        return Err(VibrationError::NumericalInstability);
    }
    check_cancelled(cancelled)?;
    Ok(Some(FrequencySummary {
        dominant_frequency_hz: Some(dominant),
        low_frequency_energy_share: share,
    }))
}

enum FrequencyGrid {
    Direct(Vec<Complex<f64>>),
    Packed(whole_fft::PackedRealFft),
}

impl FrequencyGrid {
    fn set_sample(&mut self, index: usize, value: f64) {
        match self {
            Self::Direct(values) => values[index].re = value,
            Self::Packed(grid) => grid.set_sample(index, value),
        }
    }

    fn transform(&mut self, cancelled: &impl Fn() -> bool) -> Result<()> {
        match self {
            Self::Direct(values) => {
                let mut planner = FftPlanner::<f64>::new();
                let fft = planner.plan_fft_forward(values.len());
                let mut scratch = reserved_vec(fft.get_inplace_scratch_len())?;
                scratch.resize(fft.get_inplace_scratch_len(), Complex::new(0.0, 0.0));
                fft.process_with_scratch(values, &mut scratch);
                Ok(())
            }
            Self::Packed(grid) => grid.transform(cancelled),
        }
    }

    fn bin(&self, index: usize) -> Complex<f64> {
        match self {
            Self::Direct(values) => values[index],
            Self::Packed(grid) => grid.bin(index),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn close(actual: f64, expected: f64, relative: f64, absolute: f64, context: &str) {
        let difference = (actual - expected).abs();
        let bound = absolute.max(relative * expected.abs().max(actual.abs()));
        assert!(difference <= bound, "{context}: actual={actual:?}, expected={expected:?}, difference={difference:?}, bound={bound:?}");
    }

    fn compare_array(actual: &[f64], reference: &Value, context: &str) {
        let expected = reference.as_array().unwrap();
        assert_eq!(actual.len(), expected.len(), "{context}");
        for (index, (&actual, expected)) in actual.iter().zip(expected).enumerate() {
            close(
                actual,
                expected.as_f64().unwrap(),
                2e-11,
                1e-300,
                &format!("{context}[{index}]"),
            );
        }
    }

    #[test]
    fn streaming_amplitude_matches_every_legacy_short_window_at_chunk_boundaries() {
        let cases: Value =
            serde_json::from_str(include_str!("../tests/fixtures/vibration_reference.json"))
                .unwrap();
        for case in cases.as_array().unwrap() {
            let rate = case["sample_rate"].as_f64().unwrap();
            let samples: Vec<f64> = case["samples"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_f64().unwrap())
                .collect();
            let expected = amplitude_summary(&samples, rate).unwrap().unwrap();
            let mut streaming =
                StreamingAmplitude::new(samples.len() as u64, rate, MAX_TREND_POINTS).unwrap();
            for chunk in samples.chunks(7) {
                streaming.extend(chunk, &|| false).unwrap();
            }
            let actual = streaming.finish(&|| false).unwrap().unwrap();
            assert_eq!(actual.summary, expected, "{}", case["name"]);
            assert_eq!(actual.source_window_count, expected.times_sec.len() as u64);
            assert_eq!(
                actual.window_indices,
                (0..actual.source_window_count).collect::<Vec<_>>()
            );
            assert!(!actual.is_projected());
        }
    }

    #[test]
    fn projected_windows_use_legacy_stride_tail_and_real_values() {
        let samples: Vec<f64> = (0..29).map(|n| (n as f64 - 13.0) * 0.25).collect();
        // Python round(2.5) gives an even two-sample window and hop one.
        let expected = amplitude_summary(&samples, 25.0).unwrap().unwrap();
        let mut streaming = StreamingAmplitude::new(samples.len() as u64, 25.0, 5).unwrap();
        for chunk in samples.chunks(3) {
            streaming.extend(chunk, &|| false).unwrap();
        }
        let projected = streaming.finish(&|| false).unwrap().unwrap();
        assert_eq!(projected.source_window_count, 28);
        assert_eq!(projected.window_indices, [0, 6, 13, 20, 27]);
        assert!(projected.is_projected());
        assert_eq!(projected.summary.overall_rms, expected.overall_rms);
        assert_eq!(projected.summary.overall_peak, expected.overall_peak);
        assert_eq!(
            projected.summary.overall_crest_factor,
            expected.overall_crest_factor
        );
        for (selected, &index) in projected.window_indices.iter().enumerate() {
            let index = index as usize;
            assert_eq!(
                projected.summary.times_sec[selected],
                expected.times_sec[index]
            );
            assert_eq!(
                projected.summary.rms_values[selected],
                expected.rms_values[index]
            );
            assert_eq!(
                projected.summary.peak_values[selected],
                expected.peak_values[index]
            );
            assert_eq!(
                projected.summary.crest_factors[selected],
                expected.crest_factors[index]
            );
        }
        // 100 Hz: 10-frame windows, 5-frame hop. The final three frames
        // contribute to the overall peak, but are not padded into a trend.
        let mut samples = vec![1.0; 23];
        samples[22] = 100.0;
        let mut streaming = StreamingAmplitude::new(23, 100.0, 100).unwrap();
        streaming.extend(&samples, &|| false).unwrap();
        let projected = streaming.finish(&|| false).unwrap().unwrap();
        assert_eq!(projected.source_window_count, 3);
        assert_eq!(projected.window_indices, [0, 1, 2]);
        assert_eq!(projected.summary.times_sec, [0.05, 0.1, 0.15]);
        assert_eq!(projected.summary.peak_values, [1.0, 1.0, 1.0]);
        assert_eq!(projected.summary.overall_peak, 100.0);
    }

    #[test]
    fn long_stream_projects_real_windows_and_never_truncates_overall_statistics() {
        let count = MAX_SAMPLES + 12_345;
        let mut values = vec![0.25; count];
        values[count - 1] = -12.0;
        let mut streaming = StreamingAmplitude::new(count as u64, 1000.0, 17).unwrap();
        for chunk in values.chunks(4093) {
            streaming.extend(chunk, &|| false).unwrap();
        }
        let projected = streaming.finish(&|| false).unwrap().unwrap();
        let expected_windows = 1 + (count - 100) / 50;
        assert_eq!(projected.source_window_count, expected_windows as u64);
        assert_eq!(projected.window_indices.len(), 17);
        assert_eq!(projected.window_indices[0], 0);
        assert_eq!(
            *projected.window_indices.last().unwrap(),
            expected_windows as u64 - 1
        );
        assert!(projected.is_projected());
        assert_eq!(projected.summary.overall_peak, 12.0);
        let expected = rms_peak(&values).unwrap();
        assert_eq!(
            (
                projected.summary.overall_rms,
                projected.summary.overall_peak,
                projected.summary.overall_crest_factor
            ),
            expected
        );
        for (slot, &index) in projected.window_indices.iter().enumerate() {
            let start = index as usize * 50;
            let (rms, peak, crest) = rms_peak(&values[start..start + 100]).unwrap();
            assert_eq!(
                (
                    projected.summary.rms_values[slot],
                    projected.summary.peak_values[slot],
                    projected.summary.crest_factors[slot]
                ),
                (rms, peak, crest)
            );
            assert_eq!(
                projected.summary.times_sec[slot],
                (start as f64 + 50.0) / 1000.0
            );
        }
    }

    #[test]
    fn streaming_amplitude_accepts_already_calibrated_values_without_reapplying_gain() {
        let raw = [0.5, -1.0, 2.0, -3.0, 1.5];
        for gain in [1.0, 2.0, -0.5] {
            let calibrated: Vec<f64> = raw.iter().map(|sample| sample * gain).collect();
            let expected = amplitude_summary(&calibrated, 20.0).unwrap().unwrap();
            let mut streaming = StreamingAmplitude::new(calibrated.len() as u64, 20.0, 99).unwrap();
            streaming.extend(&calibrated[..2], &|| false).unwrap();
            streaming.extend(&calibrated[2..], &|| false).unwrap();
            assert_eq!(
                streaming.finish(&|| false).unwrap().unwrap().summary,
                expected
            );
        }
    }

    #[test]
    fn streaming_rejects_incomplete_cancelled_overlong_or_corrupt_input() {
        assert!(StreamingAmplitude::new(0, 1.0, 0)
            .unwrap()
            .finish(&|| false)
            .unwrap()
            .is_none());
        assert!(matches!(
            StreamingAmplitude::new(1, 0.0, 1),
            Err(VibrationError::InvalidSampleRate)
        ));
        assert!(matches!(
            StreamingAmplitude::new(MAX_EXACT_FRAME_COUNT + 1, 48_000.0, 1),
            Err(VibrationError::InputTooLong)
        ));
        assert!(matches!(
            StreamingAmplitude::new(1, 100.0, MAX_TREND_POINTS + 1),
            Err(VibrationError::TooManyTrendPoints)
        ));
        let mut incomplete = StreamingAmplitude::new(3, 10.0, 2).unwrap();
        incomplete.extend(&[1.0, 2.0], &|| false).unwrap();
        assert_eq!(
            incomplete.finish(&|| false),
            Err(VibrationError::IncompleteInput)
        );
        let mut long = StreamingAmplitude::new(2, 10.0, 2).unwrap();
        assert_eq!(
            long.extend(&[1.0, 2.0, 3.0], &|| false),
            Err(VibrationError::UnexpectedFrameCount)
        );
        assert_eq!(
            long.finish(&|| false),
            Err(VibrationError::UnexpectedFrameCount)
        );
        let mut corrupt = StreamingAmplitude::new(3, 10.0, 2).unwrap();
        assert_eq!(
            corrupt.extend(&[1.0, f64::NAN, 3.0], &|| false),
            Err(VibrationError::NonFiniteSample)
        );
        assert_eq!(
            corrupt.finish(&|| false),
            Err(VibrationError::NonFiniteSample)
        );
        let calls = std::cell::Cell::new(0);
        let cancelled = || {
            let next = calls.get() + 1;
            calls.set(next);
            next >= 3
        };
        let mut stopped = StreamingAmplitude::new(10_000, 1000.0, 10).unwrap();
        assert_eq!(
            stopped.extend(&[1.0; 10_000], &cancelled),
            Err(VibrationError::Cancelled)
        );
        assert_eq!(stopped.finish(&|| false), Err(VibrationError::Cancelled));
        let mut overflow = StreamingAmplitude::new(1, 10.0, 0).unwrap();
        assert_eq!(
            overflow.extend(&[f64::MAX], &|| false),
            Err(VibrationError::NumericalInstability)
        );
        assert_eq!(
            overflow.finish(&|| false),
            Err(VibrationError::NumericalInstability)
        );
    }

    #[test]
    fn caught_cancellation_hook_panic_never_publishes_a_partially_processed_stream() {
        let mut stream = StreamingAmplitude::new(20, 20.0, 10).unwrap();
        let calls = std::cell::Cell::new(0);
        let panicking = || {
            let next = calls.get() + 1;
            calls.set(next);
            if next == 3 {
                panic!("injected cancellation hook failure");
            }
            false
        };
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = stream.extend(&[1.0; 20], &panicking);
        }));
        assert!(unwind.is_err());
        assert_eq!(
            stream.extend(&[2.0], &|| false),
            Err(VibrationError::StreamInterrupted)
        );
        assert_eq!(
            stream.finish(&|| false),
            Err(VibrationError::StreamInterrupted)
        );
    }

    #[test]
    fn summary_only_avoids_window_allocation_and_one_point_keeps_the_first_window() {
        // A 2,000,000-sample window exceeds the explicit ring cap. A caller
        // requesting only whole-recording stats can still scan it safely.
        assert!(matches!(
            StreamingAmplitude::new(3_000_000, 20_000_000.0, 1),
            Err(VibrationError::InputTooLong)
        ));
        let mut summary = StreamingAmplitude::new(3_000_000, 20_000_000.0, 0).unwrap();
        assert_eq!(summary.windows.ring.capacity(), 0);
        for _ in 0..3000 {
            summary.extend(&[1.0; 1000], &|| false).unwrap();
        }
        let summary = summary.finish(&|| false).unwrap().unwrap();
        assert_eq!(
            (
                summary.summary.overall_rms,
                summary.summary.overall_peak,
                summary.summary.overall_crest_factor
            ),
            (1.0, 1.0, 1.0)
        );
        assert!(summary.is_projected());
        assert!(summary.window_indices.is_empty());
        let mut one = StreamingAmplitude::new(25, 100.0, 1).unwrap();
        one.extend(&(0..25).map(f64::from).collect::<Vec<_>>(), &|| false)
            .unwrap();
        let one = one.finish(&|| false).unwrap().unwrap();
        assert_eq!(one.window_indices, [0]);
        assert_eq!(one.summary.times_sec, [0.05]);
        assert_eq!(one.summary.peak_values, [9.0]);
    }

    #[test]
    fn amplitude_and_overall_spectrum_match_legacy_numpy_reference() {
        let reference: Value =
            serde_json::from_str(include_str!("../tests/fixtures/vibration_reference.json"))
                .unwrap();
        for case in reference.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let rate = case["sample_rate"].as_f64().unwrap();
            let samples: Vec<f64> = case["samples"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_f64().unwrap())
                .collect();
            let amp = amplitude_summary(&samples, rate).unwrap().unwrap();
            for (actual, field) in [
                (amp.overall_rms, "overall_rms"),
                (amp.overall_peak, "overall_peak"),
                (amp.overall_crest_factor, "overall_crest_factor"),
            ] {
                close(
                    actual,
                    case[field].as_f64().unwrap(),
                    2e-11,
                    1e-300,
                    &format!("{name}.{field}"),
                );
            }
            for (actual, field) in [
                (&amp.times_sec, "times_sec"),
                (&amp.rms_values, "rms_values"),
                (&amp.peak_values, "peak_values"),
                (&amp.crest_factors, "crest_factors"),
            ] {
                compare_array(actual, &case[field], &format!("{name}.{field}"));
            }
            if case["expect_ambiguous_spectrum"].as_bool().unwrap() {
                // Equal spectral bins or a large DC offset can make the
                // selected peak or share dependent on reduction order.
                assert_eq!(
                    frequency_summary(&samples, rate).unwrap_err(),
                    VibrationError::AmbiguousSpectrum
                );
                assert_eq!(
                    frequency_summary_isolated(&samples, rate, &|| false).unwrap_err(),
                    VibrationError::AmbiguousSpectrum
                );
                continue;
            }
            let frequency = frequency_summary(&samples, rate).unwrap().unwrap();
            let isolated = frequency_summary_isolated(&samples, rate, &|| false)
                .unwrap()
                .unwrap();
            assert_eq!(
                isolated.dominant_frequency_hz,
                frequency.dominant_frequency_hz
            );
            close(
                isolated.low_frequency_energy_share,
                frequency.low_frequency_energy_share,
                2e-10,
                1e-12,
                &format!("{name}.isolated_low_frequency_share"),
            );
            match (
                frequency.dominant_frequency_hz,
                case["dominant_frequency_hz"].as_f64(),
            ) {
                (Some(actual), Some(expected)) => {
                    close(actual, expected, 1e-12, 1e-12, &format!("{name}.dominant"))
                }
                (None, None) => {}
                (actual, expected) => panic!("{name}: actual {actual:?} != expected {expected:?}"),
            }
            close(
                frequency.low_frequency_energy_share,
                case["low_frequency_energy_share"].as_f64().unwrap(),
                2e-10,
                1e-12,
                &format!("{name}.low_frequency_share"),
            );
        }
    }

    #[test]
    fn isolated_workspace_accepts_exact_120_seconds_at_48khz() {
        let target_frames = 48_000 * 120;
        let packed_bytes = (1_u64 << 24) * 16;
        let workspace = isolated_frequency_workspace_bytes(target_frames).unwrap();
        assert!(workspace >= target_frames * 8 + packed_bytes);
        assert!(workspace <= 304 * 1024 * 1024);
        assert!(isolated_frequency_workspace_bytes(1 << 23).is_some());
        assert!(isolated_frequency_workspace_bytes((1 << 23) + 1).is_none());

        let silence = vec![0.0; MAX_SAMPLES + 1];
        assert_eq!(
            frequency_summary_isolated(&silence, 48_000.0, &|| false),
            Ok(Some(FrequencySummary {
                dominant_frequency_hz: None,
                low_frequency_energy_share: 0.0
            }))
        );
        assert_eq!(
            frequency_summary_isolated(&silence, 48_000.0, &|| true),
            Err(VibrationError::Cancelled)
        );
    }

    #[test]
    fn rejects_invalid_inputs_and_bounds_without_fabricating_values() {
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                amplitude_summary(&[1.0], rate).unwrap_err(),
                VibrationError::InvalidSampleRate
            );
            assert_eq!(
                frequency_summary(&[1.0], rate).unwrap_err(),
                VibrationError::InvalidSampleRate
            );
        }
        assert_eq!(amplitude_summary(&[], 1000.0).unwrap(), None);
        assert_eq!(frequency_summary(&[], 1000.0).unwrap(), None);
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                amplitude_summary(&[0.0, value], 1000.0).unwrap_err(),
                VibrationError::NonFiniteSample
            );
            assert_eq!(
                frequency_summary(&[0.0, value], 1000.0).unwrap_err(),
                VibrationError::NonFiniteSample
            );
        }
        assert_eq!(
            amplitude_summary(&vec![0.0; MAX_SAMPLES + 1], 48000.0).unwrap_err(),
            VibrationError::InputTooLong
        );
        assert_eq!(
            frequency_summary(&vec![0.0; MAX_SAMPLES + 1], 48000.0).unwrap_err(),
            VibrationError::InputTooLong
        );
        assert_eq!(
            amplitude_summary(&vec![0.0; MAX_TREND_POINTS + 1], 10.0).unwrap_err(),
            VibrationError::TooManyTrendPoints
        );
        assert_eq!(
            amplitude_summary(&[f64::MAX, f64::MAX], 48000.0).unwrap_err(),
            VibrationError::NumericalInstability
        );
        assert_eq!(
            frequency_summary(&[f64::MAX, f64::MAX], 48000.0).unwrap_err(),
            VibrationError::NumericalInstability
        );
        assert_eq!(
            frequency_summary(&[0.1; 7], 1000.0).unwrap_err(),
            VibrationError::AmbiguousSpectrum
        );
        assert_eq!(
            frequency_summary(&[1e-300, -1e-300], 1000.0).unwrap_err(),
            VibrationError::AmbiguousSpectrum
        );
        assert!(amplitude_summary(&[0.1; 7], 1000.0).unwrap().is_some());
    }
}
