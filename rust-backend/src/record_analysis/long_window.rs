//! Exact measurements of a frozen WAV interval using bounded lane workspaces.
//! Scalar results and full frequency bins are independent of chart projection.

use std::io::{Read, Seek};
use std::ops::Range;

use crate::dsp::{fft_window_count, DspError, OctaveFilterBank};
use crate::offline_dsp::{self, Source as OfflineSource};
use crate::vibration::{self, StreamingAmplitude, VibrationError};
use crate::vibration_trend::StreamingFrequencyTrend;

use super::overview::{self, OverviewLane};
use super::pressure::{Energy, SplBlocks};
use super::{
    acoustic_weighting, check_cancelled, fft_size, fft_weighting, finish_channel, loudness_input,
    project_pressure_trace, spl_time_constant, stft_color_scale, stft_parameters, weighted_leq,
    AnalysisError, ChannelAnalysis, ChannelContext, ChannelRole, DspEngine, JudgmentCheck,
    MeasuredChannel, SegmentSelection, VibrationPayload, WavStream, WaveformPoint, SPL_POINTS,
    STFT_TIME_BINS, WAVEFORM_POINTS,
};

// One octave calculation retains the lane plus a reflected FFT-independent
// filter workspace. Two float64 vectors at this limit take under 96 MiB.
const OCTAVE_FRAMES: u64 = 6_000_000;
const FFT_WORK: u64 = 512 * 1024 * 1024;
const VIBRATION_PLOT_POINTS: usize = 4096;
const VIBRATION_FREQUENCY_POINTS: usize = 1024;
const DECODE_BLOCK: usize = 4096;

/// The same calibrated lane feeds both trend calculators. Their errors are
/// independent: an unavailable trend does not discard valid overall values.
struct VibrationStreams {
    amplitude: Option<StreamingAmplitude>,
    frequency_trend: Option<StreamingFrequencyTrend>,
}

impl VibrationStreams {
    fn new(
        frames: u64,
        rate: f64,
        amplitude_points: usize,
        frequency_points: usize,
        warnings: &mut Vec<String>,
    ) -> Result<Self, AnalysisError> {
        Ok(Self {
            amplitude: vibration_result(
                StreamingAmplitude::new(frames, rate, amplitude_points),
                "振动幅值",
                warnings,
            )?,
            frequency_trend: vibration_result(
                StreamingFrequencyTrend::new(frames, rate, frequency_points),
                "振动频率趋势",
                warnings,
            )?,
        })
    }

    fn extend(
        &mut self,
        calibrated: &[f64],
        warnings: &mut Vec<String>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), AnalysisError> {
        if let Some(amplitude) = &mut self.amplitude {
            if let Err(error) = amplitude.extend(calibrated, cancelled) {
                vibration_result::<()>(Err(error), "振动幅值", warnings)?;
                self.amplitude = None;
            }
        }
        if let Some(trend) = &mut self.frequency_trend {
            if let Err(error) = trend.extend(calibrated, cancelled) {
                vibration_result::<()>(Err(error), "振动频率趋势", warnings)?;
                self.frequency_trend = None;
            }
        }
        Ok(())
    }

    fn finish(
        self,
        context: &ChannelContext<'_>,
        start_frame: u64,
        offline: Option<(&OfflineSource, &offline_dsp::Lane)>,
        in_process_samples: Option<&[f64]>,
        warnings: &mut Vec<String>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<VibrationPayload>, AnalysisError> {
        check_cancelled(cancelled)?;
        let Some(amplitude) = self.amplitude else {
            return Ok(None);
        };
        let Some(amplitude) =
            vibration_result(amplitude.finish(cancelled), "振动幅值", warnings)?.flatten()
        else {
            return Ok(None);
        };
        if amplitude.is_projected() {
            warnings.push("振动幅值趋势按完整原始窗抽样".into());
        }
        let rate = f64::from(context.sample_rate);
        let full_frequency = if let Some((offline, lane)) = offline {
            offline_result(
                offline.vibration_spectrum(lane, cancelled),
                "振动主频与低频能量占比",
                warnings,
            )?
        } else if let Some(samples) = in_process_samples {
            check_cancelled(cancelled)?;
            let result = vibration_result(
                vibration::frequency_summary(samples, rate),
                "振动主频",
                warnings,
            )?
            .flatten();
            check_cancelled(cancelled)?;
            result
        } else {
            None
        };
        let trend = if let Some(trend) = self.frequency_trend {
            vibration_result(trend.finish(cancelled), "振动频率趋势", warnings)?.flatten()
        } else {
            None
        };
        if trend.as_ref().is_some_and(|trend| trend.is_projected()) {
            warnings.push("振动频率趋势按完整原始窗抽样".into());
        }
        let mut payload = VibrationPayload::from_measurements(
            i64::from(context.index),
            rate,
            context.sensitivity,
            amplitude.summary,
            full_frequency,
            trend.map(|projection| projection.trend),
        );
        super::offset_vibration_times(&mut payload, start_frame as f64 / rate);
        Ok(Some(payload))
    }
}

/// `samples` is the exact already-calibrated mono analysis interval; the
/// isolated worker re-reads the pinned WAV with the same frozen channel/gain.
/// The caller must hold the source pin and verify its digest before judgment.
pub(super) fn buffered_vibration(
    samples: &[f64],
    context: &ChannelContext<'_>,
    source: (&OfflineSource, &offline_dsp::Lane),
    warnings: &mut Vec<String>,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<VibrationPayload>, AnalysisError> {
    check_cancelled(cancelled)?;
    let lane = source.1;
    let frames =
        u64::try_from(samples.len()).map_err(|_| AnalysisError::Unavailable("振动分析窗口过长"))?;
    let mut streams = VibrationStreams::new(
        frames,
        f64::from(context.sample_rate),
        vibration::MAX_TREND_POINTS,
        vibration::MAX_TREND_POINTS,
        warnings,
    )?;
    for block in samples.chunks(DECODE_BLOCK) {
        streams.extend(block, warnings, cancelled)?;
    }
    streams.finish(
        context,
        lane.frames.start,
        Some(source),
        None,
        warnings,
        cancelled,
    )
}

pub(super) fn analyze(
    wav: &mut WavStream<impl Read + Seek>,
    dsp: &mut DspEngine,
    input: (u16, Range<u64>, Option<&OfflineSource>),
    context: ChannelContext<'_>,
    loudness_budget: &mut loudness_input::ScanBudget,
    load_reference: impl FnOnce(&serde_json::Value) -> Result<Vec<f64>, AnalysisError>,
    include_display_stft: bool,
    cancelled: &impl Fn() -> bool,
) -> Result<(ChannelAnalysis, Vec<JudgmentCheck>), AnalysisError> {
    let bank = OctaveFilterBank::new(f64::from(context.sample_rate)).ok();
    let (column, window, _) = &input;
    let selection = detect(wav, *column, window, &context, cancelled)?;
    let loudness = loudness_budget.read(
        wav,
        *column,
        &context,
        window.clone(),
        &selection,
        cancelled,
    );
    let mut measurements = measure(
        wav,
        input,
        &context,
        &selection,
        dsp,
        bank.as_ref(),
        include_display_stft,
        cancelled,
    )?;
    measurements.selection = selection;
    finish_channel(
        dsp,
        context,
        measurements,
        bank.as_ref(),
        loudness,
        load_reference,
        cancelled,
    )
}

pub(super) fn detect(
    wav: &mut WavStream<impl Read + Seek>,
    column: u16,
    window: &Range<u64>,
    context: &ChannelContext<'_>,
    cancelled: &impl Fn() -> bool,
) -> Result<SegmentSelection, AnalysisError> {
    SegmentSelection::detect(context, |config| {
        let mut extractor =
            match crate::steady_segment::FrameFeatureExtractor::new(context.sample_rate) {
                Ok(extractor) => extractor,
                Err(error) => return Ok(Err(error)),
            };
        wav.seek_frame(window.start)?;
        let mut buffer = [0.0; DECODE_BLOCK];
        while wav.frames_read() < window.end {
            check_cancelled(cancelled)?;
            let wanted = (window.end - wav.frames_read()).min(DECODE_BLOCK as u64) as usize;
            let count = wav.read_channel(column, &mut buffer[..wanted])?;
            if count == 0 {
                return Err(AnalysisError::Unavailable("WAV 在配置的分析窗口内提前结束"));
            }
            if let Err(error) = extractor.push(&buffer[..count]) {
                return Ok(Err(error));
            }
        }
        let start = usize::try_from(window.start)
            .map_err(|_| AnalysisError::Unavailable("分析偏移超出范围"))?;
        let selection = extractor.finish(config, start);
        check_cancelled(cancelled)?;
        Ok(selection)
    })
}

pub(super) fn measure_steady_leq(
    wav: &mut WavStream<impl Read + Seek>,
    lane: &offline_dsp::Lane,
    offline: Option<&OfflineSource>,
    weighting: &str,
    ranges: &[Range<usize>; 2],
    warnings: &mut Vec<String>,
    cancelled: &impl Fn() -> bool,
) -> Result<[Option<f64>; 2], AnalysisError> {
    let mut result = [None; 2];
    for (bounds, leq) in ranges.iter().zip(&mut result) {
        let slice = super::steady_lane(lane, bounds);
        let rate = f64::from(slice.info.sample_rate);
        if weighting == "Z" {
            let mut energy = Energy::default();
            let mut buffer = [0.0; DECODE_BLOCK];
            wav.seek_frame(slice.frames.start)?;
            while wav.frames_read() < slice.frames.end {
                check_cancelled(cancelled)?;
                let wanted =
                    (slice.frames.end - wav.frames_read()).min(DECODE_BLOCK as u64) as usize;
                let count = wav.read_channel(slice.column, &mut buffer[..wanted])?;
                if count == 0 {
                    return Err(AnalysisError::Unavailable("WAV 在配置的分析窗口内提前结束"));
                }
                let samples = &mut buffer[..count];
                for sample in &mut *samples {
                    *sample *= slice.gain;
                }
                energy.extend(samples);
            }
            *leq = dsp_result(
                energy.leq(slice.frames.end - slice.frames.start),
                "等效声压级",
                warnings,
            )?;
        } else if let Some(source) = offline {
            *leq = offline_result(
                source.weighted_leq(&slice, weighting, cancelled),
                "等效声压级",
                warnings,
            )?;
        } else if weighted_leq::supported_frames(slice.frames.end - slice.frames.start).is_some() {
            let mut samples = super::read_mono_window(wav, slice.column, slice.frames, cancelled)?;
            for sample in &mut samples {
                *sample *= slice.gain;
                if !sample.is_finite() {
                    return Err(AnalysisError::Unavailable("校准后的样本无法计算"));
                }
            }
            *leq = super::slice_leq(&samples, rate, weighting, None, warnings, cancelled)?;
        } else {
            warnings.push(format!("{weighting} 计权等效声压级超出平稳段频域计算容量"));
        }
    }
    Ok(result)
}

fn measure(
    wav: &mut WavStream<impl Read + Seek>,
    (column, window, offline): (u16, Range<u64>, Option<&OfflineSource>),
    context: &ChannelContext<'_>,
    selection: &SegmentSelection,
    dsp: &mut DspEngine,
    octave_bank: Option<&OctaveFilterBank>,
    include_display_stft: bool,
    cancelled: &impl Fn() -> bool,
) -> Result<MeasuredChannel, AnalysisError> {
    let mut measured = MeasuredChannel::default();
    let frames = window.end - window.start;
    let rate = f64::from(context.sample_rate);
    let field = |key| context.settings.and_then(|settings| settings.get(key));
    let gain = context.sensitivity.unwrap_or(1.0);
    let sound = context.role == ChannelRole::Sound && context.sensitivity.is_some();
    let vibration = context.role == ChannelRole::Vibration;
    let weighting = acoustic_weighting(field("spl_weighting"));
    let start_seconds = window.start as f64 / rate;
    let warnings = &mut measured.warnings;

    let mut waveform = Waveform::new(frames, WAVEFORM_POINTS / context.plot_reduction);
    let mut fft = match fft_size(context.settings, "fft_nfft", 4096) {
        Some(size) if within_fft_budget(frames, size) => dsp_result(
            dsp.fft_accumulator(frames, rate, size, fft_weighting(field("fft_weighting"))),
            "频谱",
            warnings,
        )?,
        _ => {
            warnings.push("FFT 参数无效或超过全选区计算容量".into());
            None
        }
    };
    let mut spl = if sound {
        let setup = spl_time_constant(context.settings)
            .ok_or(DspError::InvalidTimeConstant)
            .and_then(|time| SplBlocks::new(frames, rate, weighting, time));
        dsp_result(setup, "声压级轨迹", warnings)?
    } else {
        None
    };
    let mut spl_times = Vec::new();
    let mut spl_levels = Vec::new();
    let ranges = selection.ranges();
    let mut energy = (sound && selection.full_window() && weighting == "Z").then(Energy::default);
    let mut vibration_streams = if vibration {
        Some(VibrationStreams::new(
            frames,
            rate,
            VIBRATION_PLOT_POINTS / context.plot_reduction,
            VIBRATION_FREQUENCY_POINTS / context.plot_reduction,
            warnings,
        )?)
    } else {
        None
    };

    let octave = octave_bank.is_some() && frames <= OCTAVE_FRAMES;
    if !octave {
        warnings.push("倍频程整窗滤波超出计算容量或采样率无效".into());
    }
    let weighted_average = sound && selection.full_window() && weighting != "Z";
    let weighted_in_process =
        offline.is_none() && weighted_average && weighted_leq::supported_frames(frames).is_some();
    if offline.is_none() && weighted_average && !weighted_in_process {
        warnings.push(format!("{weighting} 计权等效声压级超出整窗频域计算容量"));
    }
    let vibration_in_process =
        offline.is_none() && vibration && frames <= vibration::MAX_SAMPLES as u64;
    if offline.is_none() && vibration && !vibration_in_process {
        warnings.push("振动主频和低频能量占比超出整窗频域计算容量".into());
    }
    let mut full_window = if octave || weighted_in_process || vibration_in_process {
        // DSP jobs run independently of the audio writer. If optional full
        // transform storage cannot be reserved, keep the bounded metrics.
        let mut samples = Vec::new();
        match usize::try_from(frames)
            .ok()
            .and_then(|size| samples.try_reserve_exact(size).ok())
        {
            Some(()) => Some(samples),
            None => {
                warnings.push("无法分配整窗频域或倍频程工作区".into());
                None
            }
        }
    } else {
        None
    };

    let mut buffer = [0.0; DECODE_BLOCK];
    wav.seek_frame(window.start)?;
    while wav.frames_read() < window.end {
        check_cancelled(cancelled)?;
        let wanted = (window.end - wav.frames_read()).min(DECODE_BLOCK as u64) as usize;
        let count = wav.read_channel(column, &mut buffer[..wanted])?;
        if count == 0 {
            return Err(AnalysisError::Unavailable("WAV 在配置的分析窗口内提前结束"));
        }
        let block = &mut buffer[..count];
        waveform.extend(block);
        for value in &mut *block {
            *value *= gain;
            if !value.is_finite() {
                return Err(AnalysisError::Unavailable("校准后的样本无法计算"));
            }
        }
        if let Some(values) = &mut full_window {
            values.extend_from_slice(block);
        }
        if let Some(energy) = &mut energy {
            energy.extend(block);
        }
        if let Some(accumulator) = &mut fft {
            if let Err(error) = accumulator.extend(block, cancelled) {
                dsp_result::<()>(Err(error), "频谱", warnings)?;
                fft = None;
            }
        }
        if let Some(detector) = &mut spl {
            let result = detector.extend(
                block,
                |position, level| {
                    measured.steady_spl.observe(&ranges, position, level);
                    spl_times.push(position as f64 / rate);
                    spl_levels.push(level);
                },
                cancelled,
            );
            if let Err(error) = result {
                dsp_result::<()>(Err(error), "声压级轨迹", warnings)?;
                spl = None;
                spl_times.clear();
                spl_levels.clear();
                measured.steady_spl.extrema = [None; 2];
            }
        }
        if let Some(streams) = &mut vibration_streams {
            streams.extend(block, warnings, cancelled)?;
        }
    }
    check_cancelled(cancelled)?;
    measured.waveform = waveform.finish(window.start, rate);
    if let Some(fft) = fft {
        measured.fft = dsp_result(fft.finish(cancelled), "频谱", warnings)?;
    }
    measured.spl_trace = project_pressure_trace(
        spl_times,
        spl_levels,
        start_seconds,
        SPL_POINTS / context.plot_reduction,
    );
    if let (Some(samples), Some(bank)) = (full_window.as_deref().filter(|_| octave), octave_bank) {
        let result = bank.compute_cancellable(
            samples,
            acoustic_weighting(field("oct_weighting")),
            cancelled,
        );
        measured.octave = dsp_result(result, "倍频程", warnings)?
            .filter(|spectrum| !spectrum.frequencies.is_empty());
    }
    if offline.is_some() {
        drop(full_window.take());
    }
    let lane = offline_dsp::Lane {
        info: wav.info(),
        frames: window.clone(),
        column,
        source_channel: context.index,
        gain,
    };
    if let Some(ranges) = &ranges {
        measured.steady_spl.leq =
            measure_steady_leq(wav, &lane, offline, weighting, ranges, warnings, cancelled)?;
    }
    measured.spl_average = if let Some(energy) = energy {
        dsp_result(energy.leq(frames), "等效声压级", warnings)?
    } else if let Some(offline) = offline.filter(|_| weighted_average) {
        offline_result(
            offline.weighted_leq(&lane, weighting, cancelled),
            "等效声压级",
            warnings,
        )?
    } else if let Some(samples) = full_window.as_deref().filter(|_| weighted_in_process) {
        dsp_result(
            weighted_leq::compute(samples, rate, weighting, cancelled),
            "等效声压级",
            warnings,
        )?
    } else {
        None
    };
    if let Some(streams) = vibration_streams {
        measured.vibration = streams.finish(
            context,
            window.start,
            offline.map(|source| (source, &lane)),
            full_window.as_deref().filter(|_| vibration_in_process),
            warnings,
            cancelled,
        )?;
    }
    drop(full_window);
    if include_display_stft {
        measured.stft = stft(wav, column, window, context, gain, warnings, cancelled)?;
    }
    check_cancelled(cancelled)?;
    Ok(measured)
}

pub(super) fn offline_result<T>(
    result: Result<T, offline_dsp::Error>,
    metric: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<T>, AnalysisError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(offline_dsp::Error::Cancelled) => Err(AnalysisError::Cancelled),
        Err(error) => {
            warnings.push(format!("{metric}未分析：{error}"));
            Ok(None)
        }
    }
}

fn within_fft_budget(frames: u64, size: usize) -> bool {
    fft_window_count(frames, size).is_ok_and(|windows| {
        windows
            .saturating_mul(size as u64)
            .saturating_mul(u64::from(size.ilog2() + 1))
            <= FFT_WORK
    })
}

fn stft(
    wav: &mut WavStream<impl Read + Seek>,
    column: u16,
    window: Range<u64>,
    context: &ChannelContext<'_>,
    gain: f64,
    warnings: &mut Vec<String>,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<super::TimeFrequencySeries>, AnalysisError> {
    let (size, hop) = stft_parameters(context.settings);
    let lane = OverviewLane {
        wav_channel: column,
        size,
        hop,
        gain,
        color_scale_db: stft_color_scale(context.settings),
    };
    match overview::compute_in_window(
        wav,
        window,
        &[lane],
        STFT_TIME_BINS / context.plot_reduction,
        cancelled,
    ) {
        Ok(mut charts) => Ok(charts.pop().map(|view| {
            if view.sampled {
                warnings.push("时频图按原始窗口抽样展示".into());
            }
            view.stft
        })),
        Err(AnalysisError::Cancelled) => Err(AnalysisError::Cancelled),
        Err(error) => {
            warnings.push(format!("时频图未分析：{error}"));
            Ok(None)
        }
    }
}

pub(super) fn dsp_result<T>(
    result: Result<T, DspError>,
    metric: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<T>, AnalysisError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(DspError::Cancelled) => Err(AnalysisError::Cancelled),
        Err(error) => {
            warnings.push(format!("{metric}未分析：{error}"));
            Ok(None)
        }
    }
}

fn vibration_result<T>(
    result: Result<T, VibrationError>,
    metric: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<T>, AnalysisError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(VibrationError::Cancelled) => Err(AnalysisError::Cancelled),
        Err(error) => {
            warnings.push(format!("{metric}未分析：{error}"));
            Ok(None)
        }
    }
}

struct Waveform {
    points: Vec<WaveformPoint>,
    bucket_frames: u64,
    read: u64,
    bucket: u64,
    low: f64,
    high: f64,
}

impl Waveform {
    fn new(frames: u64, points: usize) -> Self {
        Self {
            points: Vec::with_capacity(points),
            bucket_frames: frames.div_ceil(points as u64),
            read: 0,
            bucket: 0,
            low: f64::INFINITY,
            high: f64::NEG_INFINITY,
        }
    }

    fn extend(&mut self, samples: &[f64]) {
        for &sample in samples {
            self.low = self.low.min(sample);
            self.high = self.high.max(sample);
            self.bucket += 1;
            self.read += 1;
            if self.bucket == self.bucket_frames {
                self.emit();
            }
        }
    }

    fn emit(&mut self) {
        let center = (self.read - self.bucket) as f64 + (self.bucket - 1) as f64 * 0.5;
        self.points.push(WaveformPoint {
            time_sec: center,
            min: self.low,
            max: self.high,
        });
        self.bucket = 0;
        self.low = f64::INFINITY;
        self.high = f64::NEG_INFINITY;
    }

    fn finish(mut self, start: u64, rate: f64) -> Vec<WaveformPoint> {
        if self.bucket != 0 {
            self.emit();
        }
        for point in &mut self.points {
            point.time_sec = (start as f64 + point.time_sec) / rate;
        }
        self.points
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback_wav::{Container, Encoding, WavInfo};
    use crate::vibration_payload::build_vibration_payload;

    fn context() -> ChannelContext<'static> {
        ChannelContext {
            index: 7,
            sample_rate: 1000,
            role: ChannelRole::Vibration,
            settings: None,
            sensitivity: Some(2.0),
            warn_missing_calibration: true,
            plot_reduction: 2,
        }
    }

    fn samples() -> Vec<f64> {
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/vibration_trend_reference.json"
        ))
        .unwrap();
        cases
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == "sixty_hz")
            .unwrap()["samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_f64().unwrap() * 2.0)
            .collect()
    }

    #[test]
    fn shared_vibration_streams_preserve_short_payload_and_offset() {
        let context = context();
        let samples = samples();
        let mut expected = build_vibration_payload(7, &samples, 1000.0, Some(2.0))
            .unwrap()
            .unwrap();
        super::super::offset_vibration_times(&mut expected, 0.123);
        let mut warnings = Vec::new();
        let mut streams = VibrationStreams::new(
            samples.len() as u64,
            1000.0,
            vibration::MAX_TREND_POINTS,
            vibration::MAX_TREND_POINTS,
            &mut warnings,
        )
        .unwrap();
        for block in samples.chunks(37) {
            streams.extend(block, &mut warnings, &|| false).unwrap();
        }
        let result = streams
            .finish(&context, 123, None, Some(&samples), &mut warnings, &|| {
                false
            })
            .unwrap()
            .unwrap();
        assert_eq!(result, expected);
        assert!(warnings.is_empty());
    }

    #[test]
    fn buffered_vibration_keeps_amplitude_when_offline_spectrum_is_unavailable() {
        let context = context();
        let samples = samples();
        let source = OfflineSource::default();
        let lane = offline_dsp::Lane {
            info: WavInfo {
                container: Container::Riff,
                encoding: Encoding::Float,
                sample_rate: 1000,
                channels: 2,
                bits_per_sample: 32,
                valid_bits_per_sample: 32,
                bytes_per_sample: 4,
                channel_mask: None,
                frames: 1000,
            },
            frames: 123..423,
            column: 1,
            source_channel: 7,
            gain: 2.0,
        };
        let mut warnings = Vec::new();
        let result =
            buffered_vibration(&samples, &context, (&source, &lane), &mut warnings, &|| {
                false
            })
            .unwrap()
            .unwrap();
        let mut expected = build_vibration_payload(7, &samples, 1000.0, Some(2.0))
            .unwrap()
            .unwrap();
        super::super::offset_vibration_times(&mut expected, 0.123);
        assert_eq!(result.overall_rms, expected.overall_rms);
        assert_eq!(result.overall_peak, expected.overall_peak);
        assert_eq!(result.overall_crest_factor, expected.overall_crest_factor);
        assert_eq!(result.times_sec, expected.times_sec);
        assert_eq!(result.frequency_times_sec, expected.frequency_times_sec);
        assert_eq!(
            result.fundamental_frequency_values_hz,
            expected.fundamental_frequency_values_hz
        );
        assert_eq!(result.dominant_frequency_hz, None);
        assert_eq!(result.low_frequency_energy_share, None);
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("振动主频与低频能量占比未分析")));
        assert!(matches!(
            buffered_vibration(
                &samples,
                &context,
                (&source, &lane),
                &mut Vec::new(),
                &|| true
            ),
            Err(AnalysisError::Cancelled)
        ));
    }
}
