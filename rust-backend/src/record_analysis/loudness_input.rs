//! Convert pinned WAV samples into the causal 48 kHz input of the loudness
//! detector. Only observations inside the selected frame interval are scored.

use std::f64::consts::PI;
use std::io::{Read, Seek};
use std::ops::Range;

use serde_json::Value;

use crate::loudness::{LoudnessMeter, LOUDNESS_SAMPLE_RATE, LOUDNESS_TRACE_RATE};
use crate::loudness_units::LoudnessUnit;
use crate::playback_wav::{WavInfo, WavStream};

use super::{
    check_cancelled, stft_score, AggregationMode, AnalysisError, ChannelContext, ChannelRole,
    LoudnessTrace, SegmentSelection,
};

const RATE: u64 = LOUDNESS_SAMPLE_RATE as u64;
const METER_HZ: u64 = LOUDNESS_TRACE_RATE as u64;
const DISPLAY_HZ: u64 = 25;
const PLOT_POINTS: usize = 512;
const BLOCK_FRAMES: u64 = 512;
const MIN_SOURCE_RATE: u64 = 1_000;
const MAX_SOURCE_RATE: u64 = 384_000;
// Match the existing one-hour recording limit for both selected lanes. A
// mono decoder still reads every source column's bytes, so allow two full
// passes over the largest supported two-channel, float32 native recording.
const MAX_PREFIX_SECONDS: u64 = 3_600;
const MAX_SCAN_FRAMES: u64 = 2 * MAX_PREFIX_SECONDS * RATE;
const MAX_SCAN_BYTES: u64 = 2 * MAX_PREFIX_SECONDS * MAX_SOURCE_RATE * 2 * 4;
const CAPACITY_REASON: &str = "响度所需的 WAV 前缀超过单通道 1 小时或本次扫描容量";
const UNSUPPORTED_RATE: &str = "当前 WAV 采样率无法计算响度";
const CAPACITY: AnalysisError = AnalysisError::Unavailable(CAPACITY_REASON);
const INVALID_STATISTICS: AnalysisError = AnalysisError::Unavailable("响度统计值无效");

#[derive(Clone, Copy)]
pub(super) struct LoudnessStatistics {
    pub min_sone: f64,
    pub max_sone: f64,
    pub average_sone: f64,
}

pub(super) struct Measurement {
    pub statistics: Option<LoudnessStatistics>,
    pub segments: [Option<LoudnessStatistics>; 2],
    pub trace: LoudnessTrace,
    pub score: Option<stft_score::ScoreTrace>,
    pub archive_score_issue: Option<&'static str>,
}

/// Distinguish planned archive capacity limits from invalid data and errors.
pub(super) fn archive_scan_unavailable(error: &AnalysisError) -> bool {
    matches!(error, AnalysisError::Unavailable(reason) if matches!(*reason, CAPACITY_REASON | UNSUPPORTED_RATE))
}

pub(super) fn configured_unit(settings: Option<&Value>) -> Option<LoudnessUnit> {
    match settings.and_then(|settings| settings.get("loudness_unit")) {
        None | Some(Value::Null) => Some(LoudnessUnit::Sone),
        Some(Value::String(unit)) => LoudnessUnit::parse(unit),
        Some(_) => None,
    }
}

pub(super) struct ScanBudget {
    frames: u64,
    bytes: u64,
}

struct Projection {
    unit: LoudnessUnit,
    plot_points: usize,
    score: ScoreProjection,
    scope: StatisticsScope,
}

enum StatisticsScope {
    FullWindow,
    Segments(AggregationMode, [Range<u64>; 2]),
    Failed,
}

impl StatisticsScope {
    fn new(selection: &SegmentSelection, start: u64) -> Self {
        match selection {
            SegmentSelection::Enabled(config, Ok(_)) => Self::Segments(
                config.aggregation_mode,
                selection
                    .ranges()
                    .expect("successful selection")
                    .map(|bounds| {
                        // Exact rate ratio; do not round either endpoint to an output frame.
                        (start + bounds.start as u64) * RATE..(start + bounds.end as u64) * RATE
                    }),
            ),
            SegmentSelection::Enabled(_, Err(_)) => Self::Failed,
            _ => Self::FullWindow,
        }
    }
}

enum ScoreProjection {
    Configured(Option<stft_score::Plan>),
    Archive(Result<Option<stft_score::ArchiveMinimum>, &'static str>),
}

pub(super) struct SlicePlan {
    source_rate: u64,
    sensitivity: f64,
    window: Range<u64>,
    projection: Projection,
}

impl SlicePlan {
    pub(super) fn measure(
        self,
        raw_prefix: &[f64],
        cancelled: &impl Fn() -> bool,
    ) -> Result<Measurement, AnalysisError> {
        measure_raw_slice(
            self.source_rate,
            raw_prefix,
            self.sensitivity,
            self.window,
            self.projection,
            cancelled,
        )
    }
}

impl ScanBudget {
    pub(super) fn new() -> Self {
        Self {
            frames: MAX_SCAN_FRAMES,
            bytes: MAX_SCAN_BYTES,
        }
    }

    pub(super) fn prepare_slice(
        &mut self,
        info: WavInfo,
        context: &ChannelContext<'_>,
        window: Range<u64>,
        selection: &SegmentSelection,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<SlicePlan>, AnalysisError> {
        check_cancelled(cancelled)?;
        let Some(sensitivity) = context
            .sensitivity
            .filter(|_| context.role == ChannelRole::Sound)
        else {
            return Ok(None);
        };
        let unit =
            configured_unit(context.settings).ok_or(AnalysisError::Unavailable("响度单位无效"))?;
        self.reserve(info, window.end)?;
        let projection = Projection {
            unit,
            plot_points: (PLOT_POINTS / context.plot_reduction).max(1),
            score: ScoreProjection::Configured(stft_score::Plan::new(
                context,
                window.clone(),
                stft_score::SummaryPolicy::Configured,
            )),
            scope: StatisticsScope::new(selection, window.start),
        };
        Ok(Some(SlicePlan {
            source_rate: u64::from(info.sample_rate),
            sensitivity,
            window,
            projection,
        }))
    }

    fn reserve(&mut self, info: WavInfo, end: u64) -> Result<(), AnalysisError> {
        let rate = u64::from(info.sample_rate);
        if !(MIN_SOURCE_RATE..=MAX_SOURCE_RATE).contains(&rate) {
            return Err(AnalysisError::Unavailable(UNSUPPORTED_RATE));
        }
        if end > MAX_PREFIX_SECONDS * rate {
            return Err(CAPACITY);
        }
        let frames = (end * RATE).div_ceil(rate);
        let bytes = end * u64::from(info.channels) * u64::from(info.bytes_per_sample);
        if frames > self.frames || bytes > self.bytes {
            return Err(CAPACITY);
        }
        self.frames -= frames;
        self.bytes -= bytes;
        Ok(())
    }

    pub(super) fn read(
        &mut self,
        wav: &mut WavStream<impl Read + Seek>,
        column: u16,
        context: &ChannelContext<'_>,
        window: Range<u64>,
        selection: &SegmentSelection,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<Measurement>, AnalysisError> {
        let Some(plan) = self.prepare_slice(wav.info(), context, window, selection, cancelled)?
        else {
            return Ok(None);
        };
        wav.with_prefix_cursor(|prefix| {
            read_prefix(
                prefix,
                column,
                plan.sensitivity,
                plan.window,
                plan.projection,
                cancelled,
            )
        })?
        .map(Some)
    }

    /// Archive measurements always use canonical sones. The time-local score
    /// requires every observation, independently of chart decimation.
    pub(super) fn read_archive_sone(
        &mut self,
        wav: &mut WavStream<impl Read + Seek>,
        column: u16,
        context: &ChannelContext<'_>,
        window: Range<u64>,
        selection: &SegmentSelection,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<Measurement>, AnalysisError> {
        check_cancelled(cancelled)?;
        let Some(sensitivity) = context.sensitivity else {
            return Ok(None);
        };
        let projection = Projection {
            unit: LoudnessUnit::Sone,
            plot_points: PLOT_POINTS,
            score: ScoreProjection::Archive(stft_score::ArchiveMinimum::new(
                context,
                window.clone(),
            )),
            scope: StatisticsScope::new(selection, window.start),
        };
        self.measure(wav, column, sensitivity, window, projection, cancelled)
            .map(Some)
    }

    fn measure(
        &mut self,
        wav: &mut WavStream<impl Read + Seek>,
        column: u16,
        sensitivity: f64,
        window: Range<u64>,
        projection: Projection,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Measurement, AnalysisError> {
        self.reserve(wav.info(), window.end)?;
        wav.with_prefix_cursor(|prefix| {
            read_prefix(prefix, column, sensitivity, window, projection, cancelled)
        })?
    }
}

fn read_prefix(
    wav: &mut WavStream<impl Read + Seek>,
    column: u16,
    sensitivity: f64,
    window: Range<u64>,
    projection: Projection,
    cancelled: &impl Fn() -> bool,
) -> Result<Measurement, AnalysisError> {
    let source_rate = u64::from(wav.info().sample_rate);
    let output_end = window.end;
    let mut score = projection.score;
    let mut accumulator = Accumulator::new(
        window,
        source_rate,
        projection.plot_points,
        matches!(&score, ScoreProjection::Configured(Some(_))),
        projection.scope,
    );
    let mut meter = LoudnessMeter::new();
    let mut converter = if source_rate != RATE {
        Some(SincConverter::new(source_rate, cancelled)?)
    } else {
        None
    };
    let read_frames = (BLOCK_FRAMES * source_rate / RATE).clamp(1, BLOCK_FRAMES);
    let mut samples = [0.0; BLOCK_FRAMES as usize];
    let mut converted = Vec::with_capacity(BLOCK_FRAMES as usize + 1);
    while wav.frames_read() < output_end {
        check_cancelled(cancelled)?;
        let wanted = (output_end - wav.frames_read()).min(read_frames) as usize;
        let got = wav.read_channel(column, &mut samples[..wanted])?;
        if got == 0 {
            return Err(AnalysisError::Unavailable("WAV 在响度分析范围内提前结束"));
        }
        let samples = &mut samples[..got];
        for sample in &mut *samples {
            *sample *= sensitivity;
            if !sample.is_finite() {
                return Err(AnalysisError::Unavailable("响度的校准声压无效"));
            }
        }
        let pressure: &[f64] = if let Some(converter) = &mut converter {
            converted.clear();
            converter.push(samples, &mut converted);
            &converted
        } else {
            samples
        };
        if pressure.is_empty() {
            continue;
        }
        let mut score_status = Ok(());
        let meter_status = meter.push(pressure, |frame, sone| {
            if score_status.is_ok() && accumulator.observe(frame, sone) {
                if let ScoreProjection::Archive(Ok(Some(score))) = &mut score {
                    score_status = score.observe(frame as f64 / RATE as f64, sone, cancelled);
                }
            }
        });
        score_status?;
        meter_status.map_err(|_| AnalysisError::Unavailable("标准响度模型无法计算当前声压"))?;
    }
    check_cancelled(cancelled)?;
    let (score, archive_score_issue) = match (score, accumulator.score_samples.take()) {
        (ScoreProjection::Configured(Some(plan)), Some(canonical)) => {
            (plan.compute(&canonical, cancelled)?, None)
        }
        (ScoreProjection::Archive(Ok(Some(score))), _) => score.finish(cancelled)?,
        (ScoreProjection::Archive(Err(issue)), _) => (None, Some(issue)),
        _ => (None, None),
    };
    let mut measurement = accumulator.finish(projection.unit)?;
    measurement.score = score;
    measurement.archive_score_issue = archive_score_issue;
    Ok(measurement)
}

fn measure_raw_slice(
    source_rate: u64,
    raw_prefix: &[f64],
    sensitivity: f64,
    window: Range<u64>,
    projection: Projection,
    cancelled: &impl Fn() -> bool,
) -> Result<Measurement, AnalysisError> {
    let output_end = usize::try_from(window.end)
        .map_err(|_| AnalysisError::Unavailable("响度分析窗口超出范围"))?;
    if raw_prefix.len() < output_end {
        return Err(AnalysisError::Unavailable("WAV 在响度分析范围内提前结束"));
    }
    let mut score = projection.score;
    let mut accumulator = Accumulator::new(
        window,
        source_rate,
        projection.plot_points,
        matches!(&score, ScoreProjection::Configured(Some(_))),
        projection.scope,
    );
    let mut meter = LoudnessMeter::new();
    let mut converter = if source_rate != RATE {
        Some(SincConverter::new(source_rate, cancelled)?)
    } else {
        None
    };
    let read_frames = (BLOCK_FRAMES * source_rate / RATE).clamp(1, BLOCK_FRAMES) as usize;
    let mut samples = [0.0; BLOCK_FRAMES as usize];
    let mut converted = Vec::with_capacity(BLOCK_FRAMES as usize + 1);
    for chunk in raw_prefix[..output_end].chunks(read_frames) {
        check_cancelled(cancelled)?;
        let got = chunk.len();
        let samples = &mut samples[..got];
        for (dst, &src) in samples.iter_mut().zip(chunk) {
            let scaled = src * sensitivity;
            if !scaled.is_finite() {
                return Err(AnalysisError::Unavailable("响度的校准声压无效"));
            }
            *dst = scaled;
        }
        let pressure: &[f64] = if let Some(converter) = &mut converter {
            converted.clear();
            converter.push(samples, &mut converted);
            &converted
        } else {
            samples
        };
        if pressure.is_empty() {
            continue;
        }
        let mut score_status = Ok(());
        let meter_status = meter.push(pressure, |frame, sone| {
            if score_status.is_ok() && accumulator.observe(frame, sone) {
                if let ScoreProjection::Archive(Ok(Some(score))) = &mut score {
                    score_status = score.observe(frame as f64 / RATE as f64, sone, cancelled);
                }
            }
        });
        score_status?;
        meter_status.map_err(|_| AnalysisError::Unavailable("标准响度模型无法计算当前声压"))?;
    }
    check_cancelled(cancelled)?;
    let (score, archive_score_issue) = match (score, accumulator.score_samples.take()) {
        (ScoreProjection::Configured(Some(plan)), Some(canonical)) => {
            (plan.compute(&canonical, cancelled)?, None)
        }
        (ScoreProjection::Archive(Ok(Some(score))), _) => score.finish(cancelled)?,
        (ScoreProjection::Archive(Err(issue)), _) => (None, Some(issue)),
        _ => (None, None),
    };
    let mut measurement = accumulator.finish(projection.unit)?;
    measurement.score = score;
    measurement.archive_score_issue = archive_score_issue;
    Ok(measurement)
}

struct Accumulator {
    source_rate: u64,
    bounds: Range<u64>,
    stride: u64,
    observations: u64,
    scope: StatisticsScope,
    full: Statistics,
    segments: [Statistics; 2],
    points: Vec<(u64, f64)>,
    score_samples: Option<Vec<(f64, f64)>>,
}

struct Statistics {
    count: usize,
    min: f64,
    max: f64,
    sum: f64,
}

impl Default for Statistics {
    fn default() -> Self {
        Self {
            count: 0,
            min: f64::INFINITY,
            max: 0.0,
            sum: 0.0,
        }
    }
}

impl Statistics {
    fn observe(&mut self, sone: f64) {
        self.count += 1;
        self.min = self.min.min(sone);
        self.max = self.max.max(sone);
        self.sum += sone;
    }

    fn summary(&self) -> Option<LoudnessStatistics> {
        (self.count > 0).then(|| LoudnessStatistics {
            min_sone: self.min,
            max_sone: self.max,
            average_sone: self.sum / self.count as f64,
        })
    }
}

impl Accumulator {
    fn new(
        window: Range<u64>,
        source_rate: u64,
        plot_points: usize,
        retain_score: bool,
        scope: StatisticsScope,
    ) -> Self {
        let candidates = ((window.end - window.start) * METER_HZ).div_ceil(source_rate);
        let normal_stride = METER_HZ / DISPLAY_HZ;
        let stride = normal_stride
            * candidates
                .div_ceil(normal_stride * plot_points as u64)
                .max(1);
        Self {
            source_rate,
            bounds: window.start * RATE..window.end * RATE,
            stride,
            observations: 0,
            scope,
            full: Statistics::default(),
            segments: Default::default(),
            points: Vec::with_capacity(plot_points),
            score_samples: retain_score.then(|| Vec::with_capacity(candidates as usize)),
        }
    }

    fn observe(&mut self, frame: u64, sone: f64) -> bool {
        let source_position = frame * self.source_rate;
        if !self.bounds.contains(&source_position) {
            return false;
        }
        if self.observations % self.stride == 0 {
            self.points.push((frame, sone));
        }
        if let Some(points) = &mut self.score_samples {
            points.push((frame as f64 / RATE as f64, sone));
        }
        self.observations += 1;
        match &self.scope {
            StatisticsScope::FullWindow => self.full.observe(sone),
            StatisticsScope::Segments(_, ranges) => {
                for (range, stats) in ranges.iter().zip(&mut self.segments) {
                    if range.contains(&source_position) {
                        stats.observe(sone);
                    }
                }
            }
            StatisticsScope::Failed => {}
        }
        true
    }

    fn finish(self, unit: LoudnessUnit) -> Result<Measurement, AnalysisError> {
        if self.observations == 0 {
            return Err(AnalysisError::Unavailable("分析窗口内没有可评估的响度值"));
        }
        let segments = self.segments.each_ref().map(Statistics::summary);
        let statistics = match self.scope {
            StatisticsScope::FullWindow => self.full.summary(),
            StatisticsScope::Segments(mode, _) => {
                segments[0].zip(segments[1]).and_then(|(a, b)| {
                    crate::steady_segment::aggregate_loudness_average(
                        mode,
                        [a.average_sone, b.average_sone],
                        self.segments.map(|stats| stats.count),
                    )
                    .map(|average_sone| LoudnessStatistics {
                        min_sone: a.min_sone.min(b.min_sone),
                        max_sone: a.max_sone.max(b.max_sone),
                        average_sone,
                    })
                })
            }
            StatisticsScope::Failed => None,
        };
        let display = |sone: Option<f64>| {
            sone.map(|sone| unit.from_sone(sone).ok_or(INVALID_STATISTICS))
                .transpose()
        };
        let max_sone = statistics.map(|stats| stats.max_sone);
        let average_sone = statistics.map(|stats| stats.average_sone);
        let mut times_sec = Vec::with_capacity(self.points.len());
        let mut values = Vec::with_capacity(self.points.len());
        for (frame, sone) in self.points {
            times_sec.push(frame as f64 / RATE as f64);
            values.push(unit.from_sone(sone).ok_or(INVALID_STATISTICS)?);
        }
        Ok(Measurement {
            score: None,
            archive_score_issue: None,
            statistics,
            segments,
            trace: LoudnessTrace {
                times_sec,
                values,
                unit: unit.as_str(),
                max: display(max_sone)?,
                average: display(average_sone)?,
                max_sone,
                average_sone,
            },
        })
    }
}

fn tap_count(source_rate: u64) -> u64 {
    2 * (18 * source_rate).div_ceil(RATE).max(18) + 1
}

struct SincConverter {
    source_rate: u64,
    next_sample: u64,
    source_time: u64,
    kernels: Vec<Vec<f64>>,
    history: Vec<f64>,
    head: usize,
}

impl SincConverter {
    fn new(source_rate: u64, cancelled: &impl Fn() -> bool) -> Result<Self, AnalysisError> {
        let taps = tap_count(source_rate) as usize;
        let delay = (taps / 2) as f64;
        let cutoff = 0.90 * (RATE as f64 / source_rate as f64).min(1.0);
        let phase_count = (RATE / gcd(RATE, source_rate)).min(256) as usize;
        let mut kernels = Vec::with_capacity(phase_count);
        for phase in 0..phase_count {
            check_cancelled(cancelled)?;
            let fraction = phase as f64 / phase_count as f64;
            let mut kernel = (0..taps)
                .map(|tap| {
                    let position = (delay - fraction - tap as f64).abs();
                    if position >= delay {
                        return 0.0;
                    }
                    let angle = PI * cutoff * position;
                    let sinc = if angle == 0.0 {
                        1.0
                    } else {
                        angle.sin() / angle
                    };
                    let hann = 0.5 + 0.5 * (PI * position / delay).cos();
                    sinc * hann
                })
                .collect::<Vec<_>>();
            let sum: f64 = kernel.iter().sum();
            for coefficient in &mut kernel {
                *coefficient /= sum;
            }
            kernels.push(kernel);
        }
        Ok(Self {
            source_rate,
            next_sample: 0,
            source_time: 0,
            kernels,
            history: vec![0.0; 2 * taps],
            head: 0,
        })
    }

    fn push(&mut self, samples: &[f64], output: &mut Vec<f64>) {
        let taps = self.history.len() / 2;
        let phases = self.kernels.len() as u64;
        for &sample in samples {
            // Mirroring the ring keeps each FIR dot product contiguous.
            self.head = if self.head == 0 {
                taps - 1
            } else {
                self.head - 1
            };
            self.history[self.head] = sample;
            self.history[self.head + taps] = sample;
            let next_source_time = self.source_time + RATE;
            while self.next_sample < next_source_time {
                let phase = ((self.next_sample - self.source_time) * phases / RATE) as usize;
                let history = &self.history[self.head..self.head + taps];
                output.push(
                    history
                        .iter()
                        .zip(&self.kernels[phase])
                        .map(|(x, k)| x * k)
                        .sum(),
                );
                self.next_sample += self.source_rate;
            }
            self.source_time = next_source_time;
        }
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback_wav::{Container, Encoding};

    fn wav_info(sample_rate: u32, channels: u16, frames: u64, container: Container) -> WavInfo {
        WavInfo {
            container,
            encoding: Encoding::Float,
            sample_rate,
            channels,
            bits_per_sample: 32,
            valid_bits_per_sample: 32,
            bytes_per_sample: 4,
            channel_mask: None,
            frames,
        }
    }

    #[test]
    fn two_lane_native_prefix_budget_covers_a_late_window_up_to_one_hour() {
        for sample_rate in [44_100, 48_000, 384_000] {
            for seconds in [62, 3_600] {
                let end = u64::from(sample_rate) * seconds;
                let file = wav_info(sample_rate, 2, end, Container::Rf64);
                let mut budget = ScanBudget::new();
                budget.reserve(file, end).unwrap();
                budget.reserve(file, end).unwrap();
                if seconds == 3_600 {
                    assert!(matches!(
                        budget.reserve(file, 1),
                        Err(AnalysisError::Unavailable(_))
                    ));
                }
            }
        }
    }

    #[test]
    fn near_maximum_riff_has_two_read_passes_and_beyond_capacity_stays_unavailable() {
        let frames = (u64::from(u32::MAX) - 128) / (16 * 4);
        let file = wav_info(44_100, 16, frames, Container::Riff);
        let mut budget = ScanBudget::new();
        budget.reserve(file, frames).unwrap();
        budget.reserve(file, frames).unwrap();

        let rate = 384_000;
        let long_frames = u64::from(rate) * 3_600 + 1;
        let long = wav_info(rate, 2, long_frames, Container::Rf64);
        let very_wide = wav_info(rate, 256, long_frames - 1, Container::Rf64);
        let mut budget = ScanBudget::new();
        assert!(matches!(
            budget.reserve(long, long.frames),
            Err(AnalysisError::Unavailable(_))
        ));
        assert!(matches!(
            budget.reserve(very_wide, very_wide.frames),
            Err(AnalysisError::Unavailable(_))
        ));
        budget.reserve(long, long.frames - 1).unwrap();
        budget.reserve(long, long.frames - 1).unwrap();
    }

    #[test]
    fn judgment_statistics_use_every_in_window_observation() {
        let mut result = Accumulator::new(1..7_040, 48_000, 2, false, StatisticsScope::FullWindow);
        result.observe(0, 1_000.0);
        for index in 1..22 {
            result.observe(index * 320, if index == 2 { 43.0 } else { 1.0 });
        }
        result.observe(7_040, 2_000.0);
        let measured = result.finish(LoudnessUnit::Phon).unwrap();
        assert_eq!(measured.statistics.unwrap().min_sone, 1.0);
        assert_eq!(measured.statistics.unwrap().max_sone, 43.0);
        assert_eq!(measured.statistics.unwrap().average_sone, 3.0);
        assert_eq!(measured.trace.max, LoudnessUnit::Phon.from_sone(43.0));
        assert_eq!(measured.trace.average, LoudnessUnit::Phon.from_sone(3.0));
        assert_eq!(measured.trace.values, [40.0, 40.0]);
        assert!(measured
            .trace
            .times_sec
            .iter()
            .all(|&t| t > 0.0 && t < 7_040.0 / 48_000.0));
    }

    #[test]
    fn steady_segment_loudness_uses_exact_half_open_source_bounds_and_all_observations() {
        let mut accumulator = Accumulator::new(
            100..1400,
            44_100,
            1,
            false,
            StatisticsScope::Segments(
                AggregationMode::CombinedAverage,
                [294 * RATE..588 * RATE, 588 * RATE..883 * RATE],
            ),
        );
        for (frame, value) in [
            (0, 1000.0),
            (320, 5.0),
            (640, 10.0),
            (960, 16.0),
            (1280, 2000.0),
        ] {
            accumulator.observe(frame, value);
        }
        let measured = accumulator.finish(LoudnessUnit::Sone).unwrap();
        assert_eq!(measured.segments[0].unwrap().average_sone, 5.0);
        assert_eq!(measured.segments[1].unwrap().average_sone, 13.0);
        assert_eq!(measured.trace.max_sone, Some(16.0));
        assert!((measured.trace.average_sone.unwrap() - 31.0 / 3.0).abs() < 1e-12);
        assert_eq!(measured.trace.values, [5.0]);
    }

    #[test]
    fn rate_conversion_preserves_high_bands_and_never_requires_future_samples() {
        for source_rate in [44_100, 96_000] {
            for frequency in [1_000.0, 10_000.0, 12_500.0] {
                let mut converter = SincConverter::new(source_rate, &|| false).unwrap();
                let samples = (0..source_rate / 10)
                    .map(|frame| (2.0 * PI * frequency * frame as f64 / source_rate as f64).sin())
                    .collect::<Vec<_>>();
                let mut output = Vec::new();
                let mut consumed = 0;
                for block in samples.chunks(113) {
                    converter.push(block, &mut output);
                    consumed += block.len() as u64;
                    assert_eq!(output.len() as u64, (consumed * RATE).div_ceil(source_rate));
                }
                let steady = &output[960..];
                let mean_square =
                    steady.iter().map(|value| value * value).sum::<f64>() / steady.len() as f64;
                assert!(
                    (10.0 * (mean_square / 0.5).log10()).abs() < 0.08,
                    "{source_rate} Hz / {frequency} Hz"
                );
            }
        }

        // An unlimited 36 kHz input could alias into the audible 12 kHz band.
        let source_rate = 96_000u32;
        let samples = (0..source_rate / 10)
            .map(|frame| (2.0 * PI * 36_000.0 * f64::from(frame) / f64::from(source_rate)).sin())
            .collect::<Vec<_>>();
        let mut converter = SincConverter::new(u64::from(source_rate), &|| false).unwrap();
        let mut output = Vec::new();
        converter.push(&samples, &mut output);
        assert!(output[960..].iter().all(|x| x.abs() < 0.002));
    }
}
