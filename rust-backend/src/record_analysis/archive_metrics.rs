//! Scalar measurements for a report, without chart or golden-reference work.

use std::io::{Read, Seek};
use std::ops::Range;
#[cfg(windows)]
use std::path::Path;

use serde_json::Value;

use super::pressure::{Energy, SplBlocks};
use super::{
    acoustic_weighting, analysis_window_frames, check_cancelled, configured_channel,
    configured_role, finite, frozen_roles, long_window, loudness_input, mic_sensitivity, spl_time_constant,
    MAX_SELECTED_CHANNELS,
    weighted_leq, AnalysisError, ChannelContext, ChannelRole, SegmentSelection, SteadySpl,
    WavStream,
};
use crate::dsp::DspError;
use crate::offline_dsp::{self, Source as OfflineSource};
use crate::vibration;
#[cfg(test)]
use {
    super::{DspEngine, SPL_CHUNK_SECONDS},
    crate::dsp::REF_PRESSURE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveMetric {
    SplPeak,
    SplAverage,
    LoudnessPeak,
    LoudnessAverage,
    VibrationRms,
    VibrationPeak,
    VibrationPeakFactor,
    VibrationMainFrequency,
}

impl ArchiveMetric {
    pub const ALL: [Self; 8] = [
        Self::SplPeak,
        Self::SplAverage,
        Self::LoudnessPeak,
        Self::LoudnessAverage,
        Self::VibrationRms,
        Self::VibrationPeak,
        Self::VibrationPeakFactor,
        Self::VibrationMainFrequency,
    ];

    pub fn definition(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::SplPeak => ("spl_peak_db", "声压级峰值", "dB"),
            Self::SplAverage => ("spl_average_db", "平均声压级", "dB"),
            Self::LoudnessPeak => ("loudness_peak_sone", "响度峰值", "sone"),
            Self::LoudnessAverage => ("loudness_average_sone", "平均响度", "sone"),
            Self::VibrationRms => ("vibration_rms", "振动 RMS", ""),
            Self::VibrationPeak => ("vibration_peak", "振动峰值", ""),
            Self::VibrationPeakFactor => ("vibration_peak_factor", "振动峰值因子", ""),
            Self::VibrationMainFrequency => ("vibration_main_frequency_hz", "振动主频", "Hz"),
        }
    }
}

#[derive(Debug)]
pub struct ArchiveObservation {
    pub source_channel: u16,
    pub role: ChannelRole,
    pub metric: ArchiveMetric,
    pub value: f64,
}

#[derive(Debug)]
pub struct ArchiveMetricIssue {
    pub source_channel: u16,
    pub role: ChannelRole,
    pub metric: Option<ArchiveMetric>,
    pub skipped: bool,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct ArchiveMeasurements {
    pub observations: Vec<ArchiveObservation>,
    pub issues: Vec<ArchiveMetricIssue>,
}

#[cfg(windows)]
pub fn measure_native_archive(
    database_path: &Path,
    audio_data_id: &str,
    file_path: &str,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Option<ArchiveMeasurements>, AnalysisError> {
    use crate::capture_manifest::ManifestStore;

    check_cancelled(&cancelled)?;
    let opened = ManifestStore::open_archived_recording_audio(
        database_path,
        audio_data_id,
        file_path,
        cancelled.clone(),
    );
    check_cancelled(&cancelled)?;
    let Some((manifest, mut file)) = opened.map_err(AnalysisError::Manifest)? else {
        // The native ID namespace remains reserved even after relocation.
        let id = audio_data_id.as_bytes();
        if id.len() == 38
            && id[..6].eq_ignore_ascii_case(b"audio_")
            && id[6..].iter().all(u8::is_ascii_hexdigit)
        {
            return Err(AnalysisError::Unavailable("原生录音缺少可核对的入库凭证"));
        }
        return Ok(None);
    };
    super::verify_judgment_wav(&manifest, &mut file, &cancelled)?;
    let wav = WavStream::open(file)?;
    let offline = OfflineSource::for_pinned(wav.get_ref(), wav.info().frames);
    let result = measure_decoded_archive(
        wav,
        manifest.sample_rate,
        &manifest.source_channels,
        &manifest.config_snapshot,
        &manifest.calibration_snapshot,
        &offline,
        cancelled,
    )?;
    Ok(Some(result))
}

#[cfg(windows)]
pub fn measure_legacy_archive(
    path: &Path,
    sample_rate: u32,
    config: &Value,
    calibration: &Value,
    verify_record: impl FnOnce() -> Result<(), AnalysisError>,
    cancelled: impl Fn() -> bool,
) -> Result<ArchiveMeasurements, AnalysisError> {
    check_cancelled(&cancelled)?;
    let audio = crate::anchored_wav::AnchoredDirectory::open_selected_wav(path)
        .map_err(|_| AnalysisError::Unavailable("无法以稳定的只读句柄打开旧 WAV"))?;
    verify_record()?;
    let channels = configured_archive_channels(config)?;
    let wav = WavStream::open(audio)?;
    let offline = OfflineSource::for_pinned(wav.get_ref(), wav.info().frames);
    measure_decoded_archive(
        wav,
        sample_rate,
        &channels,
        config,
        calibration,
        &offline,
        cancelled,
    )
}

impl ArchiveMeasurements {
    pub fn used_calibration(&self, calibration: &Value) -> bool {
        self.observations
            .iter()
            .any(|item| mic_sensitivity(calibration, item.source_channel).is_some())
    }

    fn observe(&mut self, context: &ChannelContext<'_>, metric: ArchiveMetric, value: f64) {
        if let Some(value) = finite(value) {
            self.observations.push(ArchiveObservation {
                source_channel: context.index,
                role: context.role,
                metric,
                value,
            });
        }
    }

    fn issue(
        &mut self,
        context: &ChannelContext<'_>,
        metric: Option<ArchiveMetric>,
        skipped: bool,
        message: impl Into<String>,
    ) {
        self.issues.push(ArchiveMetricIssue {
            source_channel: context.index,
            role: context.role,
            metric,
            skipped,
            message: message.into(),
        });
    }
}

/// Match the physical-channel ordering stored by the legacy configuration.
/// The number of resulting channels is checked against the WAV header.
pub fn configured_archive_channels(config: &Value) -> Result<Vec<u16>, AnalysisError> {
    let mut channels = Vec::new();
    if let Some(selected) = config["selected_channels"].as_array() {
        for value in selected {
            let Some(index) = value.as_u64() else {
                continue;
            };
            let index = u16::try_from(index)
                .map_err(|_| AnalysisError::Unavailable("录音配置的物理通道超出范围"))?;
            if !channels.contains(&index) {
                channels.push(index);
            }
        }
    }
    if channels.is_empty() {
        return Err(AnalysisError::Unavailable("录音配置未包含有效通道"));
    }
    Ok(channels)
}

pub fn measure_archive(
    source: impl Read + Seek,
    sample_rate: u32,
    source_channels: &[u16],
    config: &Value,
    calibration: &Value,
    cancelled: impl Fn() -> bool,
) -> Result<ArchiveMeasurements, AnalysisError> {
    check_cancelled(&cancelled)?;
    measure_decoded_archive(
        WavStream::open(source)?,
        sample_rate,
        source_channels,
        config,
        calibration,
        &OfflineSource::default(),
        cancelled,
    )
}

fn measure_decoded_archive(
    mut wav: WavStream<impl Read + Seek>,
    sample_rate: u32,
    source_channels: &[u16],
    config: &Value,
    calibration: &Value,
    offline: &OfflineSource,
    cancelled: impl Fn() -> bool,
) -> Result<ArchiveMeasurements, AnalysisError> {
    check_cancelled(&cancelled)?;
    let info = wav.info();
    if !(1..=MAX_SELECTED_CHANNELS).contains(&source_channels.len())
        || usize::from(info.channels) != source_channels.len()
        || info.sample_rate != sample_rate
    {
        return Err(AnalysisError::Unavailable(
            "WAV 的采样率或通道数量与入库信息不一致",
        ));
    }
    let roles = frozen_roles(config, source_channels)?;
    let window = analysis_window_frames(config, sample_rate, info.frames)?;
    let frames = window
        .end
        .checked_sub(window.start)
        .filter(|&frames| frames != 0)
        .ok_or(AnalysisError::Unavailable("历史录音的分析窗口为空"))?;
    let offline = offline.for_window(frames);
    let cancelled = || cancelled() || offline.is_some_and(OfflineSource::interrupted);
    let mut loudness = loudness_input::ScanBudget::new();
    let mut result = ArchiveMeasurements::default();
    for (column, &index) in source_channels.iter().enumerate() {
        check_cancelled(&cancelled)?;
        let context = ChannelContext {
            index,
            sample_rate,
            role: configured_role(&roles, index),
            settings: configured_channel(config, index),
            sensitivity: mic_sensitivity(calibration, index),
            warn_missing_calibration: true,
            plot_reduction: 1,
        };
        if context.role == ChannelRole::Sound && context.sensitivity.is_none() {
            result.issue(&context, None, true, "缺少麦克风校准，无法计算声学指标");
            continue;
        }
        let selection = offline_dsp::Lane {
            info,
            frames: window.clone(),
            column: column as u16,
            source_channel: index,
            gain: context.sensitivity.unwrap_or(1.0),
        };
        let steady =
            long_window::detect(&mut wav, selection.column, &window, &context, &cancelled)?;
        if let SegmentSelection::Enabled(_, Err(reason), _) = &steady {
            result.issue(&context, None, false, reason.to_string());
        } else {
            let mut lane = LaneMeasurements::new(&context, frames, offline, &steady);
            if !lane.read(&mut wav, &selection, &cancelled)? {
                result.issue(&context, None, false, "校准后的样本包含非有限数值");
                continue;
            }
            if let Some(ranges) = steady.ranges() {
                let mut warnings = Vec::new();
                lane.steady_spl.leq = long_window::measure_steady_leq(
                    &mut wav,
                    &selection,
                    offline,
                    lane.weighting,
                    &ranges,
                    &mut warnings,
                    &cancelled,
                )?;
                for warning in warnings {
                    result.issue(&context, Some(ArchiveMetric::SplAverage), false, warning);
                }
            }
            lane.finish(&mut result, &context, &selection, &steady, &cancelled)?;
        }
        if context.role == ChannelRole::Sound {
            let measurement = loudness.read_archive_sone(
                &mut wav,
                column as u16,
                &context,
                window.clone(),
                &steady,
                &cancelled,
            );
            loudness_metrics(&mut result, &context, measurement)?;
        }
    }
    check_cancelled(&cancelled)?;
    Ok(result)
}

fn loudness_metrics(
    result: &mut ArchiveMeasurements,
    context: &ChannelContext<'_>,
    loudness: Result<Option<loudness_input::Measurement>, AnalysisError>,
) -> Result<(), AnalysisError> {
    match loudness {
        Ok(Some(measurement)) => {
            if let Some(statistics) = measurement.statistics {
                result.observe(context, ArchiveMetric::LoudnessPeak, statistics.max_sone);
                result.observe(
                    context,
                    ArchiveMetric::LoudnessAverage,
                    statistics.average_sone,
                );
            }
        }
        Err(AnalysisError::Cancelled) => return Err(AnalysisError::Cancelled),
        Err(error) => {
            let skipped = loudness_input::archive_scan_unavailable(&error);
            let message = format!("响度无法计算：{error}");
            for metric in [ArchiveMetric::LoudnessPeak, ArchiveMetric::LoudnessAverage] {
                result.issue(context, Some(metric), skipped, &message);
            }
        }
        Ok(None) => {}
    }
    Ok(())
}

#[derive(Debug)]
struct MetricProblem {
    skipped: bool,
    message: String,
}

impl MetricProblem {
    fn skip(message: impl Into<String>) -> Self {
        Self {
            skipped: true,
            message: message.into(),
        }
    }

    fn fail(message: impl Into<String>) -> Self {
        Self {
            skipped: false,
            message: message.into(),
        }
    }
}

enum WholeWindow<'a> {
    Buffered(Result<Vec<f64>, MetricProblem>),
    Isolated(&'a OfflineSource),
}

struct LaneMeasurements<'a> {
    weighting: &'static str,
    energy: Option<Energy>,
    spl_peak: Option<Result<SplPeak, MetricProblem>>,
    whole_window: Option<(ArchiveMetric, WholeWindow<'a>)>,
    ranges: Option<[Range<usize>; 2]>,
    steady_spl: SteadySpl,
}

impl<'a> LaneMeasurements<'a> {
    fn new(
        context: &ChannelContext<'_>,
        frames: u64,
        offline: Option<&'a OfflineSource>,
        selection: &SegmentSelection,
    ) -> Self {
        let sound = context.role == ChannelRole::Sound;
        let ranges = selection.ranges();
        let weighting = acoustic_weighting(
            context
                .settings
                .and_then(|settings| settings.get("spl_weighting")),
        );
        let whole_window = match (sound, weighting) {
            (true, "Z") => None,
            (true, _) if ranges.is_some() => None,
            (true, _) => Some((
                ArchiveMetric::SplAverage,
                weighted_leq::supported_frames(frames),
            )),
            (false, _) => Some((
                ArchiveMetric::VibrationMainFrequency,
                usize::try_from(frames)
                    .ok()
                    .filter(|&frames| frames <= vibration::MAX_SAMPLES),
            )),
        }
        .map(|(metric, capacity)| {
            let window = match offline {
                Some(source) => WholeWindow::Isolated(source),
                None => WholeWindow::Buffered(whole_window_buffer(capacity)),
            };
            (metric, window)
        });
        Self {
            weighting,
            energy: (!sound || (weighting == "Z" && ranges.is_none())).then(Energy::default),
            spl_peak: sound.then(|| SplPeak::new(context, weighting, frames)),
            ranges,
            steady_spl: SteadySpl::default(),
            whole_window,
        }
    }

    /// Return false for lane-specific calibration overflow. WAV integrity and
    /// cancellation still abort the record, and no partial metric is emitted.
    fn read(
        &mut self,
        wav: &mut WavStream<impl Read + Seek>,
        lane: &offline_dsp::Lane,
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool, AnalysisError> {
        const BLOCK: usize = 4096;
        let mut buffer = [0.0; BLOCK];
        wav.seek_frame(lane.frames.start)?;
        while wav.frames_read() < lane.frames.end {
            check_cancelled(cancelled)?;
            let wanted = (lane.frames.end - wav.frames_read()).min(BLOCK as u64) as usize;
            let read = wav.read_channel(lane.column, &mut buffer[..wanted])?;
            if read == 0 {
                return Err(AnalysisError::Unavailable("WAV 在录音分析窗口内提前结束"));
            }
            let samples = &mut buffer[..read];
            for sample in &mut *samples {
                *sample *= lane.gain;
                if !sample.is_finite() {
                    return Ok(false);
                }
            }
            if let Some(energy) = &mut self.energy {
                energy.extend(samples);
            }
            if let Some((_, WholeWindow::Buffered(Ok(retained)))) = &mut self.whole_window {
                retained.extend_from_slice(samples);
            }
            if let Some(peak) = &mut self.spl_peak {
                if let Ok(detector) = peak {
                    if let Err(error) = detector.extend(
                        samples,
                        |position, level| {
                            self.steady_spl.observe(&self.ranges, position, level);
                        },
                        cancelled,
                    ) {
                        if error == DspError::Cancelled {
                            return Err(AnalysisError::Cancelled);
                        }
                        *peak = Err(MetricProblem::fail(format!("声压级峰值未分析：{error}")));
                    }
                }
            }
        }
        Ok(true)
    }

    fn finish(
        self,
        result: &mut ArchiveMeasurements,
        context: &ChannelContext<'_>,
        lane: &offline_dsp::Lane,
        selection: &SegmentSelection,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), AnalysisError> {
        check_cancelled(cancelled)?;
        let frames = lane.frames.end - lane.frames.start;
        let (steady_average, steady_extrema) = self.steady_spl.headline(selection);
        if let Some(peak) = self.spl_peak {
            let value = peak.and_then(|peak| {
                let maximum = if self.ranges.is_some() {
                    steady_extrema.and_then(|bounds| finite(bounds[1]))
                } else {
                    peak.maximum
                };
                maximum.ok_or_else(|| MetricProblem::skip("没有有限的声压级峰值"))
            });
            publish_metric(result, context, ArchiveMetric::SplPeak, value);
        }
        if self.ranges.is_some() {
            publish_metric(
                result,
                context,
                ArchiveMetric::SplAverage,
                steady_average.ok_or_else(|| MetricProblem::skip("没有有限的平稳段等效声压级")),
            );
        }
        if let Some(energy) = self.energy {
            if context.role == ChannelRole::Sound {
                let leq = energy
                    .leq(frames)
                    .map_err(|error| MetricProblem::fail(error.to_string()))
                    .and_then(sound_level);
                publish_metric(result, context, ArchiveMetric::SplAverage, leq);
            } else {
                result.observe(context, ArchiveMetric::VibrationPeak, energy.peak);
                match energy
                    .mean_square(frames)
                    .map_err(|error| MetricProblem::fail(error.to_string()))
                {
                    Ok(mean) => {
                        let rms = mean.sqrt();
                        result.observe(context, ArchiveMetric::VibrationRms, rms);
                        let crest = if rms > 0.0 { energy.peak / rms } else { 0.0 };
                        publish_metric(
                            result,
                            context,
                            ArchiveMetric::VibrationPeakFactor,
                            finite_metric(crest),
                        );
                    }
                    Err(problem) => {
                        result.issue(
                            context,
                            Some(ArchiveMetric::VibrationRms),
                            problem.skipped,
                            &problem.message,
                        );
                        result.issue(
                            context,
                            Some(ArchiveMetric::VibrationPeakFactor),
                            problem.skipped,
                            problem.message,
                        );
                    }
                }
            }
        }
        if let Some((metric, retained)) = self.whole_window {
            check_cancelled(cancelled)?;
            let rate = f64::from(context.sample_rate);
            let value = match (metric, retained) {
                (_, WholeWindow::Isolated(source)) => {
                    let computed = if metric == ArchiveMetric::SplAverage {
                        source
                            .weighted_leq(lane, self.weighting, cancelled)
                            .map(sound_level)
                    } else {
                        source
                            .vibration_spectrum(lane, cancelled)
                            .map(|summary| main_frequency(summary.dominant_frequency_hz))
                    };
                    match computed {
                        Ok(value) => value,
                        Err(offline_dsp::Error::Cancelled) => return Err(AnalysisError::Cancelled),
                        Err(
                            error @ (offline_dsp::Error::Capacity
                            | offline_dsp::Error::Unavailable(_)),
                        ) => Err(MetricProblem::skip(error.to_string())),
                        Err(offline_dsp::Error::Failed(message)) => {
                            Err(MetricProblem::fail(message))
                        }
                    }
                }
                (_, WholeWindow::Buffered(Err(problem))) => Err(problem),
                (ArchiveMetric::SplAverage, WholeWindow::Buffered(Ok(samples))) => {
                    let computed = weighted_leq::compute(&samples, rate, self.weighting, cancelled);
                    if matches!(computed, Err(DspError::Cancelled)) {
                        return Err(AnalysisError::Cancelled);
                    }
                    computed
                        .map_err(|error| MetricProblem::fail(format!("平均声压级未分析：{error}")))
                        .and_then(sound_level)
                }
                (ArchiveMetric::VibrationMainFrequency, WholeWindow::Buffered(Ok(samples))) => {
                    vibration::frequency_summary(&samples, rate)
                        .map_err(|error| MetricProblem::fail(format!("振动主频未分析：{error}")))
                        .and_then(|summary| {
                            main_frequency(summary.and_then(|value| value.dominant_frequency_hz))
                        })
                }
                _ => unreachable!("only full-window metrics retain samples"),
            };
            check_cancelled(cancelled)?;
            publish_metric(result, context, metric, value);
        }
        Ok(())
    }
}

fn whole_window_buffer(capacity: Option<usize>) -> Result<Vec<f64>, MetricProblem> {
    let size = capacity.ok_or_else(|| MetricProblem::skip("分析窗口超过此指标的整窗计算容量"))?;
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(size)
        .map_err(|_| MetricProblem::fail("无法为整窗指标分配内存"))?;
    Ok(samples)
}

struct SplPeak {
    blocks: SplBlocks,
    maximum: Option<f64>,
}

impl SplPeak {
    fn new(
        context: &ChannelContext<'_>,
        weighting: &str,
        window_frames: u64,
    ) -> Result<Self, MetricProblem> {
        let rate = f64::from(context.sample_rate);
        let time_constant = spl_time_constant(context.settings)
            .ok_or_else(|| MetricProblem::fail("声压级时间常数无效"))?;
        let blocks =
            SplBlocks::new(window_frames, rate, weighting, time_constant).map_err(|error| {
                if error == DspError::InvalidFftSize {
                    MetricProblem::skip("采样率超出声压级单块计算容量")
                } else {
                    MetricProblem::fail(format!("声压级峰值未分析：{error}"))
                }
            })?;
        Ok(Self {
            blocks,
            maximum: None,
        })
    }

    fn extend(
        &mut self,
        samples: &[f64],
        mut observe: impl FnMut(u64, f64),
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), DspError> {
        let maximum = &mut self.maximum;
        self.blocks.extend(
            samples,
            |position, level| {
                observe(position, level);
                if level.is_finite() {
                    *maximum = Some(maximum.map_or(level, |peak| peak.max(level)));
                }
            },
            cancelled,
        )
    }
}

fn finite_metric(value: f64) -> Result<f64, MetricProblem> {
    finite(value).ok_or_else(|| MetricProblem::fail("指标计算产生非有限值"))
}

fn sound_level(value: f64) -> Result<f64, MetricProblem> {
    if value == f64::NEG_INFINITY {
        Err(MetricProblem::skip("静音窗口没有有限的等效声压级"))
    } else {
        finite_metric(value)
    }
}

fn main_frequency(value: Option<f64>) -> Result<f64, MetricProblem> {
    value.ok_or_else(|| MetricProblem::skip("没有可确定的振动主频"))
}

fn publish_metric(
    measurements: &mut ArchiveMeasurements,
    context: &ChannelContext<'_>,
    metric: ArchiveMetric,
    value: Result<f64, MetricProblem>,
) {
    match value {
        Ok(value) => measurements.observe(context, metric, value),
        Err(problem) => measurements.issue(context, Some(metric), problem.skipped, problem.message),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::f64::consts::TAU;
    use std::fs::File;

    use serde_json::json;

    use super::*;
    use crate::wav_store::{FinishMode, WavSpec, WavStore};

    fn wave(rate: u32, frames: u64, samples: &[f32]) -> (tempfile::TempDir, File) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("archive.wav");
        let mut wav = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: rate,
                channels: 1,
                expected_frames: frames,
            },
        )
        .unwrap();
        let mut remaining = frames;
        while remaining != 0 {
            let length = remaining.min(samples.len() as u64) as usize;
            wav.append(&samples[..length]).unwrap();
            remaining -= length as u64;
        }
        assert_eq!(wav.finish(FinishMode::Complete).durable_frames, frames);
        drop(wav);
        (directory, File::open(path).unwrap())
    }

    fn observation(measured: &ArchiveMeasurements, metric: ArchiveMetric) -> Option<f64> {
        measured
            .observations
            .iter()
            .find(|entry| entry.metric == metric)
            .map(|entry| entry.value)
    }

    #[test]
    fn task4_archive_measures_all_five_vibration_lanes_without_acoustic_calibration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("six.wav");
        let rate = 8000;
        let spec = WavSpec { sample_rate: rate, channels: 6, expected_frames: 2000 };
        let mut wav = WavStore::create_new(&path, spec).unwrap();
        let order = [7,3,6,2,1,0];
        let samples: Vec<_> = (0..spec.expected_frames).flat_map(|frame| {
            order.map(|id| f32::from(id + 1u8) * (TAU * frame as f64 / 32.0).sin() as f32 / 100.0)
        }).collect();
        wav.append(&samples).unwrap();
        assert_eq!(wav.finish(FinishMode::Complete).durable_frames, spec.expected_frames);
        drop(wav);
        let measured = measure_archive(File::open(path).unwrap(), rate, &[7,3,6,2,1,0],
            &json!({"selected_channels":order,"analysis_duration":0.25,
                "vibration_view_channel_index":3,"vibration_channel_indices":[3,6,2,1,0]}),
            &json!({"In8":{"deviation_value":1.0}}), || false).unwrap();
        assert_eq!(measured.observations.iter().filter(|row| row.metric == ArchiveMetric::VibrationRms)
            .map(|row| row.source_channel).collect::<Vec<_>>(), [3,6,2,1,0]);
        assert_eq!(measured.observations.iter().filter(|row| row.metric == ArchiveMetric::SplPeak)
            .map(|row| row.source_channel).collect::<Vec<_>>(), [7]);
    }

    #[test]
    fn streaming_spl_peak_matches_batch_detector_for_short_and_multiblock_windows() {
        let rate = 44_110;
        let samples: Vec<_> = (0..6_701)
            .map(|i| {
                0.04 * (TAU * 1_000.0 * f64::from(i) / f64::from(rate)).sin()
                    + 0.01 * (TAU * 140.0 * f64::from(i) / f64::from(rate)).sin()
            })
            .collect();
        let settings = json!({"spl_time_constant": 0.25});
        let context = ChannelContext {
            index: 0,
            sample_rate: rate,
            role: ChannelRole::Sound,
            settings: Some(&settings),
            sensitivity: Some(1.0),
            warn_missing_calibration: false,
            plot_reduction: 1,
        };
        for weighting in ["A", "C", "Z"] {
            for length in [2199, samples.len()] {
                let samples = &samples[..length];
                let expected = DspEngine::spl_trace(
                    samples,
                    f64::from(rate),
                    weighting,
                    0.25,
                    SPL_CHUNK_SECONDS,
                )
                .unwrap()
                .1
                .into_iter()
                .reduce(f64::max);
                let mut detector = SplPeak::new(&context, weighting, samples.len() as u64).unwrap();
                for decoded in samples.chunks(4096) {
                    detector.extend(decoded, |_, _| {}, &|| false).unwrap();
                }
                assert_eq!(detector.maximum, expected);
            }
        }
    }

    #[test]
    fn steady_segment_archive_failure_omits_acoustic_scalars_and_ignores_legacy_stft_score() {
        let rate = 8_000;
        let samples: Vec<_> = (0..rate)
            .map(|i| (0.04 * (TAU * 1000.0 * f64::from(i) / f64::from(rate)).sin()) as f32)
            .collect();
        let (_directory, wav) = wave(rate, u64::from(rate), &samples);
        let mut config = json!({"analysis_duration":1.0,"channels":[{"channel_index":0,"stft_score_enabled":true}]});
        let calibration = json!({"In1":{"deviation_value":1.0}});
        let legacy = measure_archive(
            wav.try_clone().unwrap(),
            rate,
            &[0],
            &config,
            &calibration,
            || false,
        )
        .unwrap();
        config["channels"][0]["steady_segment_config"] = json!({"enabled":true});
        let failed = measure_archive(wav, rate, &[0], &config, &calibration, || false).unwrap();
        for metric in [
            ArchiveMetric::SplPeak,
            ArchiveMetric::SplAverage,
            ArchiveMetric::LoudnessPeak,
            ArchiveMetric::LoudnessAverage,
        ] {
            assert!(observation(&legacy, metric).is_some());
            assert!(observation(&failed, metric).is_none(), "{metric:?}");
        }
        assert!(legacy.issues.is_empty());
        assert!(failed
            .issues
            .iter()
            .any(|issue| issue.message.contains("段间停顿")));
    }

    #[test]
    fn weighted_leq_budget_is_independent_of_the_peak_buffer() {
        let settings = json!({"spl_weighting": "A"});
        let context = ChannelContext {
            index: 0,
            sample_rate: 48_000,
            role: ChannelRole::Sound,
            settings: Some(&settings),
            sensitivity: Some(1.0),
            warn_missing_calibration: false,
            plot_reduction: 1,
        };
        let lane = LaneMeasurements::new(&context, 2_000_003, None, &SegmentSelection::Legacy);
        let (metric, buffer) = lane.whole_window.unwrap();
        assert_eq!(metric, ArchiveMetric::SplAverage);
        assert!(matches!(buffer, WholeWindow::Buffered(Err(problem)) if problem.skipped));
        let mut peak = lane.spl_peak.unwrap().unwrap();
        peak.extend(&[0.0; 2399], |_, _| {}, &|| false).unwrap();
        assert!(peak.maximum.is_none());
        peak.extend(&[0.5], |_, _| {}, &|| false).unwrap();
        assert!(peak.maximum.is_some_and(f64::is_finite));
        assert!(lane.energy.is_none());
    }

    #[test]
    fn silent_trace_does_not_fall_back_to_the_finite_level_of_an_excluded_tail() {
        let mut samples = [0.0; 51];
        samples[50] = 1.0;
        let (_directory, wav) = wave(1_000, 51, &samples);
        let config = json!({"analysis_duration": 0.051, "channels": [{"channel_index":4, "spl_weighting":"Z"}]});
        let measured = measure_archive(
            wav,
            1_000,
            &[4],
            &config,
            &json!({"In5": {"deviation_value": "2"}}),
            || false,
        )
        .unwrap();
        assert!(observation(&measured, ArchiveMetric::SplPeak).is_none());
        let peak_issue = measured
            .issues
            .iter()
            .find(|issue| issue.metric == Some(ArchiveMetric::SplPeak))
            .unwrap();
        assert!(peak_issue.skipped);
        let expected = 10.0 * ((4.0 / 51.0) / REF_PRESSURE.powi(2)).log10();
        assert_eq!(
            observation(&measured, ArchiveMetric::SplAverage),
            Some(expected)
        );
    }

    #[test]
    fn vibration_amplitude_survives_window_lengths_above_the_fft_and_report_limits() {
        let rate = 1_000;
        let (_directory, wav) = wave(rate, 2_000_500, &[-0.75; 4096]);
        let config = json!({"analysis_duration":2_000.5, "vibration_view_channel_index":7});
        let measured = measure_archive(
            wav,
            rate,
            &[7],
            &config,
            &json!({"In8":{"deviation_value": "2"}}),
            || false,
        )
        .unwrap();
        for (metric, expected) in [
            (ArchiveMetric::VibrationRms, 1.5),
            (ArchiveMetric::VibrationPeak, 1.5),
            (ArchiveMetric::VibrationPeakFactor, 1.0),
        ] {
            assert_eq!(observation(&measured, metric), Some(expected));
        }
        assert!(observation(&measured, ArchiveMetric::VibrationMainFrequency).is_none());
        assert_eq!(measured.issues.len(), 1);
        assert_eq!(
            measured.issues[0].metric,
            Some(ArchiveMetric::VibrationMainFrequency)
        );
        assert!(measured.issues[0].skipped);
    }

    #[test]
    fn cancellation_aborts_the_scan_before_any_partial_window_is_returned() {
        let (_directory, wav) = wave(1_000, 20_000, &[0.75; 4096]);
        let checks = Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() >= 5
        };
        let result = measure_archive(
            wav,
            1_000,
            &[0],
            &json!({"analysis_duration": 20, "vibration_view_channel_index": 0}),
            &json!({}),
            cancelled,
        );
        assert!(matches!(result, Err(AnalysisError::Cancelled)));
    }
}
