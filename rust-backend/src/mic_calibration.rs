//! Measure one input channel against the nominal 94 or 114 dB calibrator.
//! The CPAL callback and its queue are shared with capture. All measurement
//! work runs on the caller's worker, outside that callback.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::AudioBlock;
use crate::cpal_input::{InputConfig, InputStream};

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
    /// AC RMS of the selected, normalized PCM, before applying calibration.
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

/// Frame accumulator for a finite five-second capture. A resident input
/// worker can feed an already projected physical channel as one-channel PCM.
pub struct Window {
    channels: usize,
    physical_index: usize,
    target_frames: u64,
    received_frames: u64,
    start_frame: u64,
    end_frame: u64,
    samples: u64,
    mean: f64,
    squared_deviation: f64,
}

impl Window {
    fn new(config: &InputConfig, physical_index: u16) -> Result<Self, MeasureError> {
        Self::with_channels(config.sample_rate, config.channels, physical_index)
    }

    pub fn mono(sample_rate: u32) -> Result<Self, MeasureError> {
        Self::with_channels(sample_rate, 1, 0)
    }

    /// 1-second settling prefix followed by `duration_seconds` (2..=30) active measurement window.
    pub fn mono_with_duration(
        sample_rate: u32,
        duration_seconds: u8,
    ) -> Result<Self, MeasureError> {
        if sample_rate == 0 || !(2..=30).contains(&duration_seconds) {
            return Err(MeasureError::Capture("校准采样率或有效录制时长无效".into()));
        }
        let rate = u64::from(sample_rate);
        let start_frame = rate;
        let end_frame = (1 + u64::from(duration_seconds)) * rate;
        Ok(Self {
            channels: 1,
            physical_index: 0,
            target_frames: end_frame,
            received_frames: 0,
            start_frame,
            end_frame,
            samples: 0,
            mean: 0.0,
            squared_deviation: 0.0,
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
            mean: 0.0,
            squared_deviation: 0.0,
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
        self.push_samples(sample_start, data, -1.0, f64::from(positive_full_scale))
    }

    /// Accumulate physical volts against a symmetric voltage clip threshold.
    pub fn push_volts(
        &mut self,
        sample_start: u64,
        data: &[f32],
        clip_threshold_v: f64,
    ) -> Result<(), MeasureError> {
        // Capture rounds the sample to f32 volts, so the rails must use the
        // same precision as the sample before comparison in the accumulator.
        let rail = f64::from(clip_threshold_v as f32);
        self.push_samples(sample_start, data, -rail, rail)
    }

    fn push_samples(
        &mut self,
        sample_start: u64,
        data: &[f32],
        min: f64,
        max: f64,
    ) -> Result<(), MeasureError> {
        if sample_start != self.received_frames {
            return Err(MeasureError::Capture("校准录音帧不连续或输入溢出".into()));
        }
        if data.is_empty() || data.len() % self.channels != 0 {
            return Err(MeasureError::Capture("校准录音的通道数据不完整".into()));
        }
        let start = sample_start;
        let end = start
            .checked_add((data.len() / self.channels) as u64)
            .ok_or_else(|| MeasureError::Capture("校准录音帧序号溢出".into()))?
            .min(self.target_frames);
        let selected = data[self.physical_index..]
            .iter()
            .step_by(self.channels)
            .take((end - start) as usize);
        if selected.clone().any(|sample| !sample.is_finite()) {
            return Err(MeasureError::Signal("校准通道含无效采样值".into()));
        }
        let window_start = self.start_frame.max(start);
        let window_end = self.end_frame.min(end);
        let central = selected
            .skip((window_start - start) as usize)
            .take(window_end.saturating_sub(window_start) as usize);
        for &sample in central {
            let sample = f64::from(sample);
            if sample <= min || sample >= max {
                return Err(MeasureError::Signal(
                    "校准信号达到满刻度，请降低输入增益后重试".into(),
                ));
            }
            // Accumulate variance directly. A sum of squares minus the square
            // of a large DC offset would lose precision for quiet AC signals.
            self.samples += 1;
            let delta = sample - self.mean;
            self.mean += delta / self.samples as f64;
            self.squared_deviation += delta * (sample - self.mean);
        }
        self.received_frames = end;
        Ok(())
    }

    pub fn finish(self, reference: Reference) -> Result<Measurement, MeasureError> {
        if self.received_frames != self.target_frames
            || self.samples != self.end_frame - self.start_frame
        {
            return Err(MeasureError::Capture("校准录音未收到完整帧范围".into()));
        }
        let rms = (self.squared_deviation / self.samples as f64).sqrt();
        if !rms.is_finite() || rms <= 0.0 {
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
    use std::sync::mpsc;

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
