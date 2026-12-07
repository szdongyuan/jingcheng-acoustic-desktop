//! Measure one input channel against the nominal 94 or 114 dB calibrator.
//! The CPAL callback and its queue are shared with capture. All measurement
//! work runs on the caller's worker, outside that callback.

use std::f64::consts::{PI, TAU};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::AudioBlock;
use crate::cpal_input::{InputConfig, InputStream};
use crate::dsp::{CaptureHighPassFilter, CAPTURE_HIGHPASS_CUTOFF_HZ};
use crate::live_spl::{WeightingFilter, MIN_WEIGHTED_RATE};
use rustfft::num_complex::Complex;

const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(8);
const IDLE_POLL: Duration = Duration::from_millis(1);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const STOP_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reference {
    Db94,
    Db114,
}

impl Reference {
    fn pressure_pa(self) -> f64 {
        match self {
            Self::Db94 => 1.0,
            Self::Db114 => 10.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Opening,
    Capturing,
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    pub received_frames: u64,
    pub target_frames: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measurement {
    /// RMS in the input units (normalized PCM or physical volts), before
    /// applying calibration.
    pub rms: f64,
    pub deviation_pa_per_v: f64,
    pub received_frames: u64,
    pub target_frames: u64,
    pub window_start_frame: u64,
    pub window_end_frame: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeasureError {
    Cancelled,
    Capture(String),
    Signal(String),
}

impl fmt::Display for MeasureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("校准录音已取消"),
            Self::Capture(detail) | Self::Signal(detail) => formatter.write_str(detail),
        }
    }
}

impl std::error::Error for MeasureError {}

/// Run on a worker holding the controller's capture lease. Leave that lease
/// with the worker until this call returns, including after cancellation
/// while the native open, play, or close is still pending.
pub fn measure(
    config: &InputConfig,
    physical_index: u16,
    reference: Reference,
    stopping: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> Result<Measurement, MeasureError> {
    check_cancelled(stopping)?;
    let window = Window::new(config, physical_index)?;
    config.validate_buffers().map_err(MeasureError::Capture)?;
    progress(window.progress(Phase::Opening));
    check_cancelled(stopping)?;
    let input = InputStream::open(config)
        .map_err(|error| MeasureError::Capture(format!("无法打开校准输入：{error}")))?;
    measure_stream(
        input,
        InputStream::start,
        window,
        reference,
        stopping,
        progress,
    )
}

fn measure_stream(
    mut input: InputStream,
    start: impl FnOnce(&mut InputStream) -> Result<(), String>,
    mut window: Window,
    reference: Reference,
    stopping: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> Result<Measurement, MeasureError> {
    let acquire = check_cancelled(stopping)
        .and_then(|()| {
            start(&mut input)
                .map_err(|error| MeasureError::Capture(format!("无法启动校准录音：{error}")))
        })
        .and_then(|()| collect(&input, &mut window, stopping, &mut progress));

    progress(window.progress(Phase::Closing));
    let closed = loop {
        let attempt = Instant::now();
        let report = input.stop(STOP_POLL);
        if !input.stop_waiting() {
            break report;
        }
        // A timeout does not replace the receiver. Let this same stream/lease
        // await the native receipt, also when acquisition already failed.
        thread::sleep(STOP_POLL.saturating_sub(attempt.elapsed()));
    };
    if !closed.clean() {
        let detail = closed.pause_error.unwrap_or_else(|| {
            format!(
                "采集故障 {:?}，驱动状态 {}",
                closed.fault, closed.backend_faults
            )
        });
        return Err(MeasureError::Capture(format!(
            "无法确认校准录音完整结束：{detail}"
        )));
    }
    acquire?;
    check_cancelled(stopping)?;
    if input.accepted_through() < window.target_frames
        || (input.supports_clean_prefix()
            && input
                .clean_through_frames()
                .is_none_or(|end| end < window.target_frames))
    {
        return Err(MeasureError::Capture("驱动未确认完整的校准帧范围".into()));
    }
    window.finish(reference)
}

fn collect(
    input: &InputStream,
    window: &mut Window,
    stopping: &AtomicBool,
    progress: &mut impl FnMut(Progress),
) -> Result<(), MeasureError> {
    let started = Instant::now();
    let mut last_progress = started;
    progress(window.progress(Phase::Capturing));
    while window.received_frames < window.target_frames {
        check_cancelled(stopping)?;
        let fault = input.check_timeout(FRAME_TIMEOUT);
        let backend_faults = input.backend_faults();
        if fault.is_some() || backend_faults != 0 {
            return Err(MeasureError::Capture(format!(
                "校准采集异常：{fault:?}，驱动状态 {backend_faults}"
            )));
        }
        if started.elapsed() >= CAPTURE_TIMEOUT {
            return Err(MeasureError::Capture("校准录音未及时采满 5 秒".into()));
        }
        if let Some(chunk) = input.try_recv() {
            window.push(chunk.as_audio_block(), input.positive_full_scale())?;
            if last_progress.elapsed() >= PROGRESS_INTERVAL {
                progress(window.progress(Phase::Capturing));
                last_progress = Instant::now();
            }
        } else {
            thread::sleep(IDLE_POLL);
        }
    }
    Ok(())
}

fn check_cancelled(stopping: &AtomicBool) -> Result<(), MeasureError> {
    if stopping.load(Ordering::Acquire) {
        return Err(MeasureError::Cancelled);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationWeighting {
    A,
    C,
    Z,
}

impl CalibrationWeighting {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::C => "C",
            Self::Z => "Z",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConditioningMode {
    Raw,
    CalibrationTone { center_hz: f64 },
    TestLevel { weighting: CalibrationWeighting },
}

struct BandpassFilter {
    denominators: [[f64; 2]; 3],
    gain: f64,
    delays: [[f64; 2]; 3],
}

impl BandpassFilter {
    fn new(center_hz: f64, rate: f64, highpass: &CaptureHighPassFilter) -> Self {
        // Pre-warp the digital center and lower edge. Reflect the edge in
        // the analog bandpass transform, not around the digital center.
        let warp = |hz: f64| 2.0 * (PI * hz / rate).tan();
        let center = warp(center_hz);
        let bandwidth = 2.0 * (center - warp(center_hz * 2.0_f64.powf(-0.25)));
        let roots = |pole: Complex<f64>| {
            let half = pole * (bandwidth / 2.0);
            let discriminant = (half * half - center * center).sqrt();
            [half + discriminant, half - discriminant].map(|s| (s + 2.0) / (-s + 2.0))
        };
        // The real prototype pole yields a real second-order denominator.
        // Each root from the positive-imaginary prototype pole is paired
        // with its conjugate from the negative-imaginary prototype pole.
        let [z0, z1] = roots(Complex::new(-1.0, 0.0));
        let [z2, z3] = roots(Complex::new(-0.5, 3.0_f64.sqrt() / 2.0));
        let denominators = [
            [-(z0 + z1).re, (z0 * z1).re],
            [-2.0 * z2.re, z2.norm_sqr()],
            [-2.0 * z3.re, z3.norm_sqr()],
        ];
        let z_inv = Complex::from_polar(1.0, -TAU * center_hz / rate);
        let z_inv_sq = z_inv * z_inv;
        let magnitude = denominators.iter().fold(
            highpass.magnitude_at(center_hz, rate),
            |combined, &[a1, a2]| {
                combined * ((-z_inv_sq + 1.0) / (z_inv * a1 + z_inv_sq * a2 + 1.0)).norm()
            },
        );
        Self {
            denominators,
            gain: magnitude.cbrt().recip(),
            delays: [[0.0; 2]; 3],
        }
    }

    fn push(&mut self, mut sample: f64) -> f64 {
        for (&[a1, a2], delays) in self.denominators.iter().zip(&mut self.delays) {
            // Direct form II transposed; zeros at DC and Nyquist.
            let feed = self.gain * sample;
            let output = feed + delays[0];
            *delays = [delays[1] - a1 * output, -feed - a2 * output]
                .map(|delay| if delay.is_subnormal() { 0.0 } else { delay });
            sample = output;
        }
        sample
    }
}

enum Conditioner {
    Tone(BandpassFilter),
    Level(WeightingFilter),
}

enum Accumulator {
    Raw {
        mean: f64,
        squared_deviation: f64,
    },
    Conditioned {
        highpass: CaptureHighPassFilter,
        filter: Conditioner,
        square_sum: f64,
        compensation: f64,
        raw_active_first: Option<f32>,
        raw_active_varied: bool,
    },
}

impl Accumulator {
    fn raw() -> Self {
        Self::Raw {
            mean: 0.0,
            squared_deviation: 0.0,
        }
    }

    /// Return the high-passed volts (or unfiltered PCM in legacy mode), even
    /// during settling. Only frames in the active window carry a sample count.
    fn push(&mut self, raw: f32, active_count: Option<u64>) -> f32 {
        match self {
            Self::Raw {
                mean,
                squared_deviation,
            } => {
                if let Some(count) = active_count {
                    // Welford AC variance avoids cancellation for quiet AC
                    // signals superimposed on a large DC offset.
                    let sample = f64::from(raw);
                    let delta = sample - *mean;
                    *mean += delta / count as f64;
                    *squared_deviation += delta * (sample - *mean);
                }
                raw
            }
            Self::Conditioned {
                highpass,
                filter,
                square_sum,
                compensation,
                raw_active_first,
                raw_active_varied,
            } => {
                let hpf = highpass.process_sample(raw);
                let volts = f64::from(hpf);
                let sample = match filter {
                    Conditioner::Tone(bandpass) => bandpass.push(volts),
                    Conditioner::Level(weighting) => weighting.push(volts),
                };
                if active_count.is_some() {
                    if !*raw_active_varied {
                        *raw_active_varied = raw != *raw_active_first.get_or_insert(raw);
                    }
                    let increment = sample * sample - *compensation;
                    let next = *square_sum + increment;
                    *compensation = (next - *square_sum) - increment;
                    *square_sum = next;
                }
                hpf
            }
        }
    }
}

/// Accumulate a finite capture. A resident input can feed an already
/// projected physical channel as one-channel PCM in volts.
pub struct Window {
    channels: usize,
    physical_index: usize,
    target_frames: u64,
    received_frames: u64,
    start_frame: u64,
    end_frame: u64,
    samples: u64,
    min_live_frames: u64,
    accumulator: Accumulator,
}

impl Window {
    fn new(config: &InputConfig, physical_index: u16) -> Result<Self, MeasureError> {
        Self::with_channels(config.sample_rate, config.channels, physical_index)
    }

    pub fn mono(sample_rate: u32) -> Result<Self, MeasureError> {
        Self::with_channels(sample_rate, 1, 0)
    }

    /// Raw mono capture with a one-second settling prefix and 2..=30 active seconds.
    pub fn mono_with_duration(sample_rate: u32, duration_seconds: u8) -> Result<Self, MeasureError> {
        Self::mono_conditioned(sample_rate, duration_seconds, ConditioningMode::Raw)
    }

    /// One second of settling followed by `duration_seconds` (2..=30) active seconds.
    pub fn mono_conditioned(
        sample_rate: u32,
        duration_seconds: u8,
        mode: ConditioningMode,
    ) -> Result<Self, MeasureError> {
        let rate_hz = f64::from(sample_rate);
        if mode != ConditioningMode::Raw && rate_hz <= 2.0 * CAPTURE_HIGHPASS_CUTOFF_HZ {
            return Err(MeasureError::Signal(
                "校准采样率过低，无法启用 20 Hz 高通滤波".into(),
            ));
        }
        match mode {
            ConditioningMode::TestLevel {
                weighting: CalibrationWeighting::A | CalibrationWeighting::C,
            } if sample_rate < MIN_WEIGHTED_RATE => {
                return Err(MeasureError::Signal(
                    "当前采样率过低，不支持 A/C 计权（需不低于 3000 Hz）".into(),
                ));
            }
            ConditioningMode::CalibrationTone { center_hz } if center_hz >= 0.4 * rate_hz => {
                return Err(MeasureError::Signal("校准频率须小于采样率的 0.4 倍".into()));
            }
            ConditioningMode::CalibrationTone { center_hz }
                if !(100.0..=10_000.0).contains(&center_hz) =>
            {
                return Err(MeasureError::Signal("校准频率须在 100 至 10000 Hz 内".into()));
            }
            _ => {}
        }
        if sample_rate == 0 || !(2..=30).contains(&duration_seconds) {
            return Err(MeasureError::Capture("校准采样率或有效录制时长无效".into()));
        }
        let accumulator = if mode == ConditioningMode::Raw {
            Accumulator::raw()
        } else {
            let highpass = CaptureHighPassFilter::new(CAPTURE_HIGHPASS_CUTOFF_HZ, rate_hz)
                .expect("validated high-pass sample rate");
            let filter = match mode {
                ConditioningMode::CalibrationTone { center_hz } => {
                    Conditioner::Tone(BandpassFilter::new(center_hz, rate_hz, &highpass))
                }
                ConditioningMode::TestLevel { weighting } => Conditioner::Level(
                    WeightingFilter::for_weighting(sample_rate, weighting.as_str())
                        .map_err(|error| MeasureError::Signal(format!("无法启用校准计权滤波：{error}")))?,
                ),
                ConditioningMode::Raw => unreachable!("raw mode does not use filters"),
            };
            Accumulator::Conditioned {
                highpass,
                filter,
                square_sum: 0.0,
                compensation: 0.0,
                raw_active_first: None,
                raw_active_varied: false,
            }
        };
        let rate = u64::from(sample_rate);
        let end_frame = (1 + u64::from(duration_seconds)) * rate;
        Ok(Self {
            channels: 1,
            physical_index: 0,
            target_frames: end_frame,
            received_frames: 0,
            start_frame: rate,
            end_frame,
            samples: 0,
            min_live_frames: rate.div_ceil(20),
            accumulator,
        })
    }

    fn with_channels(
        sample_rate: u32,
        channels: u16,
        physical_index: u16,
    ) -> Result<Self, MeasureError> {
        if sample_rate == 0 || physical_index >= channels {
            return Err(MeasureError::Capture("校准采样率或物理通道无效".into()));
        }
        let rate = u64::from(sample_rate);
        // The legacy recorder discards the first second of a five-second
        // capture. Center on the remaining four seconds, with exactly one
        // second of frames even at odd rates.
        let start_frame = 2 * rate + rate / 2;
        Ok(Self {
            channels: usize::from(channels),
            physical_index: usize::from(physical_index),
            target_frames: 5 * rate,
            received_frames: 0,
            start_frame,
            end_frame: start_frame + rate,
            samples: 0,
            min_live_frames: rate.div_ceil(20),
            accumulator: Accumulator::raw(),
        })
    }

    pub fn progress(&self, phase: Phase) -> Progress {
        Progress {
            phase,
            received_frames: self.received_frames,
            target_frames: self.target_frames,
        }
    }

    fn push(
        &mut self,
        block: AudioBlock<'_>,
        positive_full_scale: f32,
    ) -> Result<(), MeasureError> {
        if block.input_overflow {
            return Err(MeasureError::Capture("校准录音帧不连续或输入溢出".into()));
        }
        self.push_pcm(block.sample_start, block.data, positive_full_scale)
    }

    pub fn push_pcm(
        &mut self,
        sample_start: u64,
        data: &[f32],
        positive_full_scale: f32,
    ) -> Result<(), MeasureError> {
        self.push_samples(sample_start, data, -1.0, f64::from(positive_full_scale), |_, _| {})
    }

    /// Accumulate physical volts against a symmetric voltage clip threshold.
    pub fn push_volts(
        &mut self,
        sample_start: u64,
        data: &[f32],
        clip_threshold_v: f64,
    ) -> Result<(), MeasureError> {
        self.push_volts_with_hpf(sample_start, data, clip_threshold_v, |_, _| {})
    }

    /// As `push_volts`, emitting the HPF-only volts for each consumed frame.
    pub fn push_volts_with_hpf(
        &mut self,
        sample_start: u64,
        data: &[f32],
        clip_threshold_v: f64,
        on_hpf: impl FnMut(u64, f32),
    ) -> Result<(), MeasureError> {
        // Capture rounds the sample to f32 volts, so compare at the same precision.
        let rail = f64::from(clip_threshold_v as f32);
        if !rail.is_finite() || rail <= 0.0 {
            return Err(MeasureError::Capture("校准满刻度阈值无效".into()));
        }
        self.push_samples(sample_start, data, -rail, rail, on_hpf)
    }

    fn push_samples(
        &mut self,
        sample_start: u64,
        data: &[f32],
        min: f64,
        max: f64,
        mut on_hpf: impl FnMut(u64, f32),
    ) -> Result<(), MeasureError> {
        if sample_start != self.received_frames {
            return Err(MeasureError::Capture("校准录音帧不连续或输入溢出".into()));
        }
        if data.is_empty() || data.len() % self.channels != 0 {
            return Err(MeasureError::Capture("校准录音的通道数据不完整".into()));
        }
        let frames = data.len() / self.channels;
        let end = sample_start
            .checked_add(frames as u64)
            .ok_or_else(|| MeasureError::Capture("校准录音帧序号溢出".into()))?
            .min(self.target_frames);
        let consumed = (end - sample_start) as usize;
        let selected = data[self.physical_index..].iter().step_by(self.channels);
        let checked_frames = match self.accumulator {
            Accumulator::Raw { .. } => consumed, // Legacy may overshoot the capture in its last packet.
            Accumulator::Conditioned { .. } => frames,
        };
        if selected
            .clone()
            .take(checked_frames)
            .any(|raw| !raw.is_finite())
        {
            return Err(MeasureError::Signal("校准通道含无效采样值".into()));
        }
        for (index, &raw) in selected.take(consumed).enumerate() {
            let frame = sample_start + index as u64;
            let active_count = if (self.start_frame..self.end_frame).contains(&frame) {
                let volts = f64::from(raw);
                if volts <= min || volts >= max {
                    return Err(MeasureError::Signal(
                        "校准信号达到满刻度，请降低输入增益后重试".into(),
                    ));
                }
                self.samples += 1;
                Some(self.samples)
            } else {
                None
            };
            on_hpf(frame, self.accumulator.push(raw, active_count));
        }
        self.received_frames = end;
        Ok(())
    }

    /// Cumulative active-window RMS after at least 50 ms of usable samples.
    pub fn live_rms(&self) -> Option<f64> {
        (self.samples >= self.min_live_frames)
            .then(|| self.rms())
            .filter(|rms| rms.is_finite() && *rms >= 0.0)
    }

    fn rms(&self) -> f64 {
        let energy = match self.accumulator {
            Accumulator::Raw { squared_deviation, .. } => squared_deviation,
            Accumulator::Conditioned { square_sum, .. } => square_sum,
        };
        (energy / self.samples as f64).sqrt()
    }

    pub fn finish(self, reference: Reference) -> Result<Measurement, MeasureError> {
        if self.received_frames != self.target_frames
            || self.samples != self.end_frame - self.start_frame
        {
            return Err(MeasureError::Capture("校准录音未收到完整帧范围".into()));
        }
        // Ringing from the settling prefix can contribute energy even when
        // the raw input is constant throughout the active window.
        let conditioned_dc = matches!(
            self.accumulator,
            Accumulator::Conditioned { raw_active_varied: false, .. }
        );
        let rms = self.rms();
        if conditioned_dc || !rms.is_finite() || rms <= 0.0 {
            return Err(MeasureError::Signal(
                "校准窗内无有效交流信号，请检查校准声源".into(),
            ));
        }
        let deviation_pa_per_v = reference.pressure_pa() / rms;
        if !deviation_pa_per_v.is_finite() || deviation_pa_per_v <= 0.0 {
            return Err(MeasureError::Signal("无法计算有限的校准值".into()));
        }
        Ok(Measurement {
            rms,
            deviation_pa_per_v,
            received_frames: self.received_frames,
            target_frames: self.target_frames,
            window_start_frame: self.start_frame,
            window_end_frame: self.end_frame,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpal_input::HostKind;
    use crate::dsp::REF_PRESSURE;
    use crate::live_spl::LiveSpl;
    use std::f64::consts::SQRT_2;
    use std::sync::mpsc;

    const TONE_RMS_V: f64 = 0.05;

    fn sine(t: f64, hz: f64, rms: f64) -> f64 {
        rms * SQRT_2 * (TAU * hz * t).sin()
    }

    fn tone_rms(rate: u32, mode: ConditioningMode, hz: f64) -> f64 {
        let mut window = Window::mono_conditioned(rate, 2, mode).unwrap();
        let samples: Vec<_> = (0..3 * rate)
            .map(|i| sine(f64::from(i) / f64::from(rate), hz, TONE_RMS_V) as f32)
            .collect();
        window.push_volts(0, &samples, 1.0).unwrap();
        window.finish(Reference::Db94).unwrap().rms
    }

    #[test]
    fn digitally_centered_calibration_tone_preserves_frequency_tolerance() {
        for (rate, center_hz) in [
            (48_000, 100.0),
            (48_000, 250.0),
            (48_000, 1000.0),
            (48_000, 4000.0),
            (25_000, 9750.0),
            (4000, 1560.0),
            (3000, 1000.0),
            (25_001, 10_000.0),
        ] {
            let mode = ConditioningMode::CalibrationTone { center_hz };
            for (ratio, tolerance_db) in [(1.0, 0.001), (0.98, 0.005), (1.02, 0.005)] {
                let hz = center_hz * ratio;
                let gain_db = 20.0 * (tone_rms(rate, mode, hz) / TONE_RMS_V).log10();
                assert!(
                    gain_db.abs() < tolerance_db,
                    "{hz} Hz (center {center_hz}, rate {rate}): {gain_db} dB"
                );
            }
        }
    }

    #[test]
    fn calibration_tone_rejects_100_hz_stopband_even_at_low_rates() {
        for (rate, center_hz) in [
            (48_000, 1000.0), (25_000, 9750.0), (4000, 1560.0), (3000, 1000.0),
        ] {
            let mode = ConditioningMode::CalibrationTone { center_hz };
            let gain_db = 20.0 * (tone_rms(rate, mode, 100.0) / TONE_RMS_V).log10();
            assert!(
                gain_db < -50.0,
                "100 Hz (center {center_hz}, rate {rate}): {gain_db} dB"
            );
        }
    }

    #[test]
    fn test_level_matches_live_spl_on_high_passed_tones() {
        let rate = 48_000;
        let nominal_spl = 20.0 * (1.0 / REF_PRESSURE).log10();
        for weighting in [
            CalibrationWeighting::A,
            CalibrationWeighting::C,
            CalibrationWeighting::Z,
        ] {
            for (hz, tolerance_db) in [(50.0, 0.3), (100.0, 0.3), (1000.0, 0.05)] {
                let rms = tone_rms(rate, ConditioningMode::TestLevel { weighting }, hz);
                let spl = 20.0 * (rms / TONE_RMS_V / REF_PRESSURE).log10();
                let mut preview =
                    LiveSpl::new(rate, weighting.as_str(), 0.125, 1.0 / TONE_RMS_V).unwrap();
                let mut hpf =
                    CaptureHighPassFilter::new(CAPTURE_HIGHPASS_CUTOFF_HZ, f64::from(rate)).unwrap();
                let mut power = 0.0;
                for i in 0..3 * rate {
                    let raw = sine(f64::from(i) / f64::from(rate), hz, TONE_RMS_V) as f32;
                    preview.push(hpf.process_sample(raw));
                    if i >= rate {
                        power += 10.0_f64.powf(preview.level_db().unwrap() / 10.0);
                    }
                }
                let preview_spl = 10.0 * (power / f64::from(2 * rate)).log10();
                assert!(
                    (spl - preview_spl).abs() < tolerance_db,
                    "{weighting:?} at {hz} Hz: {spl} vs {preview_spl} dB"
                );
                let expected_gain = match (weighting, hz) {
                    (_, 1000.0) => Some(0.0),
                    (CalibrationWeighting::A, 50.0) => Some(-30.2),
                    (CalibrationWeighting::A, 100.0) => Some(-19.1),
                    _ => None,
                };
                if let Some(gain) = expected_gain {
                    assert!(
                        (spl - nominal_spl - gain).abs() < tolerance_db,
                        "{weighting:?} at {hz} Hz: {spl} dB"
                    );
                }
            }
        }
    }

    #[test]
    fn conditioned_window_emits_continuous_hpf_and_uses_cumulative_active_power() {
        let rate = 4001_u32;
        let active = rate as usize;
        let first_live = active + rate.div_ceil(20) as usize;
        let raw: Vec<_> = (0..3 * rate)
            .map(|i| {
                let t = f64::from(i) / f64::from(rate);
                let rms = if i < rate + 350 { 0.05 } else { 0.0001 };
                (0.4 * (-3.0 * t).exp() + sine(t, 123.0, rms)) as f32
            })
            .collect();
        let mut hpf =
            CaptureHighPassFilter::new(CAPTURE_HIGHPASS_CUTOFF_HZ, f64::from(rate)).unwrap();
        let expected_hpf: Vec<_> = raw.iter().map(|&v| hpf.process_sample(v)).collect();
        let rms_at = |end| {
            let (mut sum, mut correction) = (0.0, 0.0);
            for &volts in &expected_hpf[active..end] {
                let square = f64::from(volts).powi(2) - correction;
                let updated = sum + square;
                correction = (updated - sum) - square;
                sum = updated;
            }
            (sum / (end - active) as f64).sqrt()
        };
        let mode = ConditioningMode::TestLevel {
            weighting: CalibrationWeighting::Z,
        };
        let mut window = Window::mono_conditioned(rate, 2, mode).unwrap();
        assert_eq!(window.live_rms(), None);
        let mut start = 0;
        for end in [active, first_live - 1, first_live, active + 500, raw.len()] {
            let mut observed = 0;
            window
                .push_volts_with_hpf(start as u64, &raw[start..end], 1.0, |frame, volts| {
                    assert_eq!(frame as usize, start + observed);
                    assert_eq!(volts.to_bits(), expected_hpf[frame as usize].to_bits());
                    observed += 1;
                })
                .unwrap();
            assert_eq!(observed, end - start);
            assert_eq!(window.live_rms(), (end >= first_live).then(|| rms_at(end)));
            start = end;
        }
        let final_live = window.live_rms().unwrap();
        assert_eq!(
            final_live.to_bits(),
            window.finish(Reference::Db94).unwrap().rms.to_bits()
        );
    }

    #[test]
    fn conditioned_window_rejects_dc_active_samples_despite_settling_ringing() {
        let rate = 48_000;
        let mut settling = vec![0.0; rate as usize];
        settling[47_520..].fill(0.25); // Step at 0.990 s, before the active window.
        let active_block = vec![0.25; rate as usize];
        for mode in [
            ConditioningMode::CalibrationTone { center_hz: 1000.0 },
            ConditioningMode::TestLevel {
                weighting: CalibrationWeighting::Z,
            },
        ] {
            let mut window = Window::mono_conditioned(rate, 2, mode).unwrap();
            window.push_volts(0, &settling, 1.0).unwrap();
            for offset in [u64::from(rate), 2 * u64::from(rate)] {
                window.push_volts(offset, &active_block, 1.0).unwrap();
            }
            assert_eq!(
                window.finish(Reference::Db94),
                Err(MeasureError::Signal("校准窗内无有效交流信号，请检查校准声源".into())),
                "{mode:?}",
            );
        }
    }

    #[test]
    fn conditioned_window_accepts_raw_variation_between_active_blocks() {
        let mode = ConditioningMode::TestLevel {
            weighting: CalibrationWeighting::Z,
        };
        let mut window = Window::mono_conditioned(4000, 2, mode).unwrap();
        window.push_volts(0, &[0.0; 8000], 1.0).unwrap();
        window.push_volts(8000, &[0.25; 4000], 1.0).unwrap();
        let live = window.live_rms().unwrap();
        let measured = window.finish(Reference::Db94).unwrap();
        assert!(live > 0.0);
        assert_eq!(measured.rms.to_bits(), live.to_bits());
    }

    #[test]
    fn conditioned_window_validates_raw_signal_before_filters() {
        let rate = 4000;
        let mode = ConditioningMode::CalibrationTone { center_hz: 1000.0 };
        for polarity in [-1.0, 1.0] {
            let rail = 0.5;
            let mut raw: Vec<_> = (0..=rate)
                .map(|i| {
                    let phase = TAU * 10.0 * f64::from(i) / f64::from(rate);
                    polarity * (0.48 + 0.02 * phase.cos()) as f32
                })
                .collect();
            let mut window = Window::mono_conditioned(rate, 2, mode).unwrap();
            let mut hpf =
                CaptureHighPassFilter::new(CAPTURE_HIGHPASS_CUTOFF_HZ, f64::from(rate)).unwrap();
            let filtered = raw.iter().map(|&v| hpf.process_sample(v)).last().unwrap();
            assert!(filtered.abs() < 0.1 * rail as f32);
            // Rail hit at frame zero must not fail the settling prefix.
            window.push_volts(0, &raw[..rate as usize], rail).unwrap();
            assert_eq!(
                window.push_volts(u64::from(rate), &raw[rate as usize..], rail),
                Err(MeasureError::Signal("校准信号达到满刻度，请降低输入增益后重试".into())),
            );
            raw[0] = f32::NAN;
            let mut window = Window::mono_conditioned(rate, 2, mode).unwrap();
            assert_eq!(
                window.push_volts(0, &raw[..rate as usize], rail),
                Err(MeasureError::Signal("校准通道含无效采样值".into())),
            );
        }
    }

    #[test]
    fn conditioned_window_checks_rate_and_tone_bounds() {
        let tone = |center_hz| ConditioningMode::CalibrationTone { center_hz };
        let error = |rate, mode| Window::mono_conditioned(rate, 2, mode).err().unwrap().to_string();
        let highpass_error = "校准采样率过低，无法启用 20 Hz 高通滤波";
        assert_eq!(error(40, tone(1000.0)), highpass_error);
        for weighting in [CalibrationWeighting::A, CalibrationWeighting::C] {
            let mode = ConditioningMode::TestLevel { weighting };
            assert_eq!(error(40, mode), highpass_error);
            assert_eq!(
                error(2999, mode),
                "当前采样率过低，不支持 A/C 计权（需不低于 3000 Hz）"
            );
            assert!(Window::mono_conditioned(3000, 2, mode).is_ok());
        }
        let flat = ConditioningMode::TestLevel {
            weighting: CalibrationWeighting::Z,
        };
        assert!(Window::mono_conditioned(41, 2, flat).is_ok());
        assert!(Window::mono_conditioned(8, 2, ConditioningMode::Raw).is_ok());
        assert_eq!(error(2500, tone(1000.0)), "校准频率须小于采样率的 0.4 倍");
        for hz in [f64::NAN, 99.0, 10_001.0, -1.0] {
            assert_eq!(error(48_000, tone(hz)), "校准频率须在 100 至 10000 Hz 内");
        }
        for duration in [1, 31] {
            assert!(matches!(
                Window::mono_conditioned(48_000, duration, flat),
                Err(MeasureError::Capture(_))
            ));
        }
    }

    #[test]
    fn voltage_push_rejects_invalid_rounded_rails_before_consuming_samples() {
        let mode = ConditioningMode::CalibrationTone { center_hz: 1000.0 };
        let mut window = Window::mono_conditioned(4000, 2, mode).unwrap();
        window.push_volts(0, &[0.25], 1.0).unwrap();
        let expected = Err(MeasureError::Capture("校准满刻度阈值无效".into()));
        for rail in [f64::NAN, 0.0, -1.0, f64::INFINITY, f64::MAX, f64::MIN_POSITIVE] {
            let mut emitted = 0;
            let result = window.push_volts_with_hpf(1, &[0.125], rail, |_, _| emitted += 1);
            assert_eq!(result, expected, "rail {rail:?}");
            assert_eq!(emitted, 0);
            assert_eq!(window.progress(Phase::Capturing).received_frames, 1);
            assert_eq!(
                window.push_volts(1, &[0.125], rail), expected, "rail {rail:?}"
            );
            assert_eq!(window.progress(Phase::Capturing).received_frames, 1);
        }
        window.push_volts(1, &[0.125], 1.0).unwrap();
        assert_eq!(window.progress(Phase::Capturing).received_frames, 2);
    }

    #[test]
    fn mic_calibration_window_clips_at_the_rounded_float32_rails() {
        for range in [2.6_f64, 10.0] {
            let rail = range as f32;
            let below = f32::from_bits(rail.to_bits() - 1);
            for polarity in [-1.0_f32, 1.0] {
                let mut window = Window::mono_with_duration(8, 2).unwrap();
                let mut samples = [0.0_f32; 24];
                samples[8] = polarity * below;
                window.push_volts(0, &samples, range).unwrap();
                let mut window = Window::mono_with_duration(8, 2).unwrap();
                samples[8] = polarity * rail;
                assert!(matches!(window.push_volts(0, &samples, range), Err(MeasureError::Signal(_))),
                    "voltage rail not detected: range {range}, sample {}", samples[8]);
            }
        }
    }

    #[test]
    fn mic_calibration_window_measures_volts_above_one_and_clips_at_range() {
        let mut window = Window::mono_with_duration(8, 2).unwrap();
        let mut samples: Vec<f32> = (0..24).map(|i| if i % 2 == 0 { 2.5 } else { -2.5 }).collect();
        assert!(window.push_volts(0, &samples, 10.0).is_ok());
        assert_eq!(window.finish(Reference::Db94).unwrap().rms, 2.5);
        let mut window = Window::mono_with_duration(8, 2).unwrap();
        samples[9] = -10.0;
        assert!(matches!(window.push_volts(0, &samples, 10.0), Err(MeasureError::Signal(_))));
    }

    fn config(sample_rate: u32) -> InputConfig {
        InputConfig {
            dyblue: None,
            host: HostKind::Asio,
            device_id: "synthetic".into(),
            sample_rate,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 64,
            queue_capacity: 8,
        }
    }

    fn block(sample_start: u64, data: &[f32]) -> AudioBlock<'_> {
        AudioBlock {
            sample_start,
            data,
            callback_monotonic_seconds: 0.0,
            capture_delay_seconds: None,
            capture_clock_verified: false,
            input_overflow: false,
        }
    }

    fn tone_window(reference: Reference, packet_sizes: &[u64]) -> Measurement {
        let mut window = Window::new(&config(48_000), 1).unwrap();
        let mut start = 0;
        let mut blocks = packet_sizes.iter().cycle();
        while start < 240_000 {
            let end = start + blocks.next().unwrap();
            let samples: Vec<_> = (start..end)
                .flat_map(|frame| {
                    let tone = if frame % 2 == 0 { 0.375 } else { -0.375 };
                    let selected = if (120_000..168_000).contains(&frame) {
                        0.25 + tone
                    } else {
                        0.75
                    };
                    [0.0625 - tone * 0.5, selected]
                })
                .collect();
            window.push(block(start, &samples), 1.0).unwrap();
            start = end;
        }
        window.finish(reference).unwrap()
    }

    #[test]
    fn exact_central_lane_excludes_dc_and_packet_boundary_changes() {
        let irregular = tone_window(Reference::Db94, &[509, 17, 2_041]);
        let regular = tone_window(Reference::Db94, &[4_096]);
        let higher = tone_window(Reference::Db114, &[983]);
        assert_eq!(regular, irregular);
        assert_eq!(irregular.window_start_frame, 120_000);
        assert_eq!(irregular.window_end_frame, 168_000);
        assert_eq!(irregular.received_frames, 240_000);
        assert_eq!(irregular.target_frames, 240_000);
        assert!((irregular.rms - 0.375).abs() < 1e-12);
        assert!((irregular.deviation_pa_per_v - 8.0 / 3.0).abs() < 1e-12);
        // The legacy code rounded the 94 dB result to 2.7 before scaling.
        assert!((higher.deviation_pa_per_v - 80.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn odd_rate_measures_a_full_second_and_waits_for_the_tail() {
        let mut window = Window::new(&config(11), 0).unwrap();
        let samples: Vec<_> = (0..55)
            .flat_map(|frame| {
                let sample = match frame {
                    27..37 if frame % 2 == 1 => 0.375,
                    27..37 => 0.125,
                    37 => 0.25,
                    _ => 0.75,
                };
                [sample, 0.0]
            })
            .collect();
        let mut short = Window::new(&config(11), 0).unwrap();
        short.push(block(0, &samples[..76]), 1.0).unwrap();
        assert!(matches!(
            short.finish(Reference::Db94),
            Err(MeasureError::Capture(_))
        ));
        window.push(block(0, &samples[..58]), 1.0).unwrap();
        window.push(block(29, &samples[58..]), 1.0).unwrap();
        let measurement = window.finish(Reference::Db94).unwrap();
        assert_eq!(
            (measurement.window_start_frame, measurement.window_end_frame),
            (27, 38)
        );
        assert!((measurement.rms - 0.125 * (10.0_f64 / 11.0).sqrt()).abs() < 1e-12);
    }

    #[test]
    fn gaps_and_invalid_signal_have_distinct_errors() {
        let mut window = Window::new(&config(8), 0).unwrap();
        window.push(block(0, &[0.25, 0.0]), 1.0).unwrap();
        assert!(matches!(
            window.push(block(2, &[0.25, 0.0]), 1.0),
            Err(MeasureError::Capture(_))
        ));
        for value in [0.0, 0.25] {
            let mut window = Window::new(&config(8), 0).unwrap();
            window.push(block(0, &[value; 80]), 1.0).unwrap();
            assert!(matches!(
                window.finish(Reference::Db94),
                Err(MeasureError::Signal(_))
            ));
        }
        let integer_max = f32::from(i16::MAX) / 32_768.0;
        for (value, positive_full_scale) in [
            (f32::NAN, 1.0),
            (-1.0, 1.0),
            (1.0, 1.0),
            (integer_max, integer_max),
        ] {
            let mut window = Window::new(&config(8), 0).unwrap();
            let mut samples = [0.25; 80];
            samples[40] = value;
            assert!(matches!(
                window.push(block(0, &samples), positive_full_scale),
                Err(MeasureError::Signal(_))
            ));
        }
    }

    #[test]
    fn synthetic_capture_cannot_return_success_after_asio_refuses_close() {
        let config = config(8);
        let mut input = InputStream::synthetic_unstarted(&config).unwrap();
        let close = input.synthetic_defer_asio_teardown();
        close.send(Err("synthetic close refusal".into())).unwrap();
        let samples: Vec<_> = (0..40)
            .flat_map(|frame| [if frame % 2 == 0 { 0.25 } else { -0.25 }, 0.0])
            .collect();
        let mut progress = Vec::new();
        let result = measure_stream(
            input,
            |input| input.synthetic_start(&[&samples], Ok(())),
            Window::new(&config, 0).unwrap(),
            Reference::Db94,
            &AtomicBool::new(false),
            |status| progress.push(status),
        );
        assert!(
            matches!(result, Err(MeasureError::Capture(detail)) if detail.contains("synthetic close refusal"))
        );
        assert_eq!(
            progress.last(),
            Some(&Progress {
                phase: Phase::Closing,
                received_frames: 40,
                target_frames: 40
            })
        );
    }

    #[test]
    fn cancellation_waits_on_the_original_delayed_close() {
        let (close_tx, close_rx) = mpsc::sync_channel(1);
        let (closing_tx, closing_rx) = mpsc::sync_channel(1);
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let config = config(8);
            let mut input = InputStream::synthetic_unstarted(&config).unwrap();
            close_tx
                .send(input.synthetic_defer_asio_teardown())
                .unwrap();
            let stopping = AtomicBool::new(false);
            let result = measure_stream(
                input,
                |input| input.synthetic_start(&[], Ok(())),
                Window::new(&config, 0).unwrap(),
                Reference::Db94,
                &stopping,
                |status| match status.phase {
                    Phase::Capturing => stopping.store(true, Ordering::Release),
                    Phase::Closing => closing_tx.send(status.received_frames).unwrap(),
                    Phase::Opening => {}
                },
            );
            result_tx.send(result).unwrap();
        });
        let close = close_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(closing_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
        assert_eq!(
            result_rx.recv_timeout(STOP_POLL * 2),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        close.send(Ok(())).unwrap();
        assert_eq!(
            result_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            Err(MeasureError::Cancelled)
        );
        worker.join().unwrap();
    }
}
