//! Temporary window analysis for a selected WAV or a verified recording.
//! Neither review path writes a recording or changes its stored label.

use std::collections::BTreeSet;
use std::io::{Read, Seek};
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::config_timing::decimal_audio_window_frames;
use crate::dsp::DspEngine;
#[cfg(windows)]
use crate::{
    anchored_wav::{AnchoredWavStamp, AudioOpenError},
    dsp::QuantizedStftGrid,
};
use crate::legacy_config::{
    parse_config_channel_roles, parse_raw_selected_channels, validate_channel_roles,
    validate_frozen_channel_roles, MAX_SELECTED_CHANNELS,
};
use crate::limit_judgment::{parse_json_tables, validate_tables, LimitKind};
use crate::offline_dsp::Source as OfflineSource;
use crate::playback_wav::{WavInfo, WavStream};

use super::golden::GoldenSamples;
use super::long_window;
use super::loudness_input::ScanBudget;
pub use super::overview::ImportedOverview;
use super::overview::{self, OverviewLane};
use super::{
    analyze_channel, check_cancelled, configured_channel, configured_role, mic_sensitivity,
    stft_color_scale, stft_parameters, supports_configured_window, value_number, AnalysisError,
    AnalysisOptions, ChannelAnalysis, ChannelContext, ChannelRole, CheckStatus, DashboardChannelMeta,
    JudgmentCheck, JudgmentMetric, RecordJudgment, SegmentSelection, MAX_ANALYSIS_SAMPLES,
};

#[cfg(windows)]
mod recorded;
#[cfg(windows)]
pub use recorded::{RecordedReview, RecordedReviewParts};

const READ_SAMPLES: usize = 8192;
const MAX_INTERLEAVED_WINDOW_SAMPLES: usize = 64 * 1024 * 1024;
// Allow six active lanes to each scan an eight-column one-hour WAV at
// 384 kHz. Wider or chart-only sources share the same aggregate budget.
const MAX_IMPORTED_LANE_SCAN_SAMPLES: u128 = 384_000 * 3_600 * 8 * 6;
// Each channel normally projects a heatmap, a waveform and two spectra. A
// shared budget keeps a many-channel WAV within the native response limit.
const FULL_DETAIL_CHANNELS: usize = 16;
const SHORT_CLAMPED_WINDOW_SECONDS: f64 = 0.25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChannelAssignment {
    Config {
        wav_channel: u16,
        config_channel: u16,
    },
    Chart {
        wav_channel: u16,
    },
    Ignore {
        wav_channel: u16,
    },
}

impl ChannelAssignment {
    pub fn wav_channel(self) -> u16 {
        match self {
            Self::Config { wav_channel, .. }
            | Self::Chart { wav_channel }
            | Self::Ignore { wav_channel } => wav_channel,
        }
    }

    pub fn config_channel(self) -> Option<u16> {
        match self {
            Self::Config { config_channel, .. } => Some(config_channel),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRequest {
    pub start_seconds: f64,
    pub duration_seconds: f64,
    pub frame_range: Option<ImportFrameRange>,
    pub use_calibration: bool,
    pub assignments: Vec<ChannelAssignment>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportFrameRange {
    #[serde(deserialize_with = "deserialize_frame")]
    pub start_frame: u64,
    #[serde(deserialize_with = "deserialize_frame")]
    pub end_frame: u64,
}

fn deserialize_frame<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let text = String::deserialize(deserializer)?;
    if text.is_empty() || text.len() > 20 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(serde::de::Error::custom("WAV 帧号必须为十进制整数字符串"));
    }
    text.parse().map_err(serde::de::Error::custom)
}

#[derive(Debug, Serialize)]
pub struct ImportAnalysis {
    pub sample_rate: u32,
    pub start_frame: u64,
    pub end_frame: u64,
    pub channels: Vec<ChannelAnalysis>,
    pub dashboard_layout: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dashboard_channels: Vec<DashboardChannelMeta>,
    pub overview: Vec<ImportedOverview>,
    pub judgment: RecordJudgment,
    pub warnings: Vec<ImportWarning>,
    pub assignments: Vec<ChannelAssignment>,
    pub ai_run: bool,
}

#[derive(Debug, Serialize)]
pub struct ImportWarning {
    pub code: &'static str,
    pub message: String,
}

fn warn(warnings: &mut Vec<ImportWarning>, code: &'static str, message: impl Into<String>) {
    warnings.push(ImportWarning {
        code,
        message: message.into(),
    });
}

/// Return the saved configuration's eligible physical channels in their
/// original order. Repeated indices do not create additional destinations.
pub fn selected_channels(config: &Value) -> Vec<u16> {
    let mut seen = BTreeSet::new();
    config["selected_channels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|index| u16::try_from(index.as_u64()?).ok())
        .filter(|index| seen.insert(*index))
        .collect()
}

pub fn default_window(config: &Value) -> (f64, f64) {
    let start = value_number(config.get("analysis_window_offset_ms"))
        .filter(|&value| value >= 0.0)
        .unwrap_or(0.0)
        / 1000.0;
    let duration = value_number(config.get("analysis_duration"))
        .filter(|&value| value > 0.0)
        .unwrap_or(0.0);
    (start, duration)
}

/// Resolve an import window with the same original-frame arithmetic used by
/// the offline reader. Freezing the request does not decode or resample it.
pub fn resolve_import_window(
    info: WavInfo,
    request: &ImportRequest,
) -> Result<(ImportFrameRange, Vec<ImportWarning>), AnalysisError> {
    let mut warnings = Vec::new();
    let (start_frame, end_frame) = window_frames(info, request, &mut warnings)?;
    Ok((ImportFrameRange { start_frame, end_frame }, warnings))
}

/// A picked local file retains its validated read handle between changes to
/// the review window. The renderer receives metadata and a session token.
#[cfg(windows)]
pub struct ImportedSource {
    wav: WavStream<crate::anchored_wav::AnchoredReadWav>,
    overview: Option<(Vec<OverviewLane>, Vec<ImportedOverview>)>,
    recorded: Option<recorded::FrozenReview>,
}

#[cfg(windows)]
pub trait OriginalWavReader: Read + Seek {}
#[cfg(windows)]
impl<R: Read + Seek> OriginalWavReader for R {}

#[cfg(windows)]
impl ImportedSource {
    pub fn open(path: &Path) -> Result<Self, AnalysisError> {
        Self::open_typed(path).map_err(AudioOpenError::into_inner)
    }

    pub fn open_typed(path: &Path) -> Result<Self, AudioOpenError<AnalysisError>> {
        if !path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("wav"))
        {
            return Err(AnalysisError::Unavailable("请选择 WAV 文件").into());
        }
        let file = crate::anchored_wav::AnchoredDirectory::open_selected_wav(path).map_err(|error| {
            error.into_audio_open_error(|_| {
                AnalysisError::Unavailable("无法打开所选 WAV 文件，请确认本机文件可读且未被占用")
            })
        })?;
        Ok(Self::from_anchored(file)?)
    }

    fn from_anchored(file: crate::anchored_wav::AnchoredReadWav) -> Result<Self, AnalysisError> {
        let wav = WavStream::open(file)?;
        if wav.info().frames == 0 {
            return Err(AnalysisError::Unavailable("WAV 文件没有音频样本"));
        }
        Ok(Self {
            wav,
            overview: None,
            recorded: None,
        })
    }

    pub fn info(&self) -> WavInfo {
        self.wav.info()
    }

    /// Read unmodified source bytes via the original selected and pinned
    /// handle. This entry point is only for a picked import, not for
    /// bypassing a recorded review's separately scoped custody.
    pub fn with_original_wav<T>(
        &mut self,
        action: impl FnOnce(&Path, &mut dyn OriginalWavReader) -> T,
    ) -> Result<T, AnalysisError> {
        if self.recorded.is_some() {
            return Err(AnalysisError::Unavailable("需要单独选择要导入的原始 WAV"));
        }
        let original = self.wav.get_ref().resolved_guid_path().to_owned();
        self.wav
            .with_raw_source(|source| action(&original, source))
            .map_err(AnalysisError::from)
    }

    pub fn wav_stamp(&self) -> Result<(std::path::PathBuf, AnchoredWavStamp), AnalysisError> {
        if self.recorded.is_some() {
            return Err(AnalysisError::Unavailable("需要单独选择要导入的原始 WAV"));
        }
        self.wav.get_ref().wav_stamp().map_err(|_| {
            AnalysisError::Unavailable("无法取得原 WAV 的固定文件身份")
        })
    }

    pub fn compute_hd_stft(
        &mut self,
        config: &Value,
        calibration: &Value,
        request: &ImportRequest,
        source_channel: u16,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(QuantizedStftGrid, Option<[f64; 2]>), AnalysisError> {
        if self.recorded.is_some() {
            return Err(AnalysisError::Unavailable("需要单独选择要导入的原始 WAV"));
        }
        let info = self.wav.info();
        let assignment = active_assignments(request, info.channels, &selected_channels(config))?
            .into_iter()
            .find(|assignment| assignment.wav_channel() == source_channel)
            .ok_or(AnalysisError::Unavailable("原 WAV 没有所选分析通道"))?;
        let (start, end) = window_frames(info, request, &mut Vec::new())?;
        compute_wav_channel_hd_stft(
            &mut self.wav, start..end, source_channel, assignment.config_channel(), config,
            if request.use_calibration { calibration } else { &Value::Null }, cancelled,
        )
    }

    pub(crate) fn wav_for_clip(&self) -> &WavStream<crate::anchored_wav::AnchoredReadWav> {
        &self.wav
    }

    pub fn analyze(
        &mut self,
        config: &Value,
        calibration: &Value,
        request: &ImportRequest,
        golden_root: Option<&Path>,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<ImportAnalysis, AnalysisError> {
        let ai_required = match &self.recorded {
            Some(recorded) => recorded.ai_requirement(config, calibration, request)?,
            None => Some(false),
        };
        let offline = OfflineSource::for_pinned(self.wav.get_ref(), self.wav.info().frames);
        let mut golden = GoldenSamples::new(golden_root);
        let mut analysis = analyze_stream(
            &mut self.wav,
            config,
            calibration,
            request,
            &mut golden,
            ai_required,
            &offline,
            true,
            &is_cancelled,
        )?;
        let lanes = overview_lanes(self.wav.info(), &analysis, config, calibration, request);
        check_cancelled(&is_cancelled)?;
        if let Some((_, cached)) = self
            .overview
            .as_ref()
            .filter(|(cached, _)| *cached == lanes)
        {
            analysis.overview = cached.clone();
            return Ok(analysis);
        }
        if !lanes.is_empty() {
            // Keep selected-window decoding independent of the overview. A
            // bad sample outside the review interval cannot poison its cursor.
            let result = if self.recorded.is_some() {
                self.wav
                    .with_prefix_cursor(|wav| overview::compute(wav, &lanes, &is_cancelled))
                    .map_err(AnalysisError::from)
                    .and_then(|result| result)
            } else {
                self.wav
                    .get_ref()
                    .reopen()
                    .map_err(|_| AnalysisError::Unavailable("无法重新打开原 WAV 供概览使用"))
                    .and_then(|file| Ok(WavStream::open(file)?))
                    .and_then(|mut wav| overview::compute(&mut wav, &lanes, &is_cancelled))
            };
            if let Ok(overview) = &result {
                self.overview = Some((lanes, overview.clone()));
            }
            apply_overview(&mut analysis, result)?;
        }
        Ok(analysis)
    }
}

/// Analyze a portable reader without entering the committed recording path.
pub fn analyze_wav(
    source: impl Read + Seek,
    config: &Value,
    calibration: &Value,
    request: &ImportRequest,
    golden_root: Option<&Path>,
    is_cancelled: impl Fn() -> bool,
) -> Result<ImportAnalysis, AnalysisError> {
    let mut golden = GoldenSamples::new(golden_root);
    analyze_wav_inner(
        source,
        config,
        calibration,
        request,
        &mut golden,
        Some(false),
        AnalysisOptions::default(),
        &is_cancelled,
    )
}

/// Analyze a portable reader using pre-pinned develop golden references and explicit AI requirement.
#[cfg(windows)]
pub fn analyze_wav_with_goldens(
    source: impl Read + Seek,
    config: &Value,
    calibration: &Value,
    request: &ImportRequest,
    goldens: Option<&mut crate::develop_goldens::DevelopGoldens>,
    ai_required: Option<bool>,
    is_cancelled: impl Fn() -> bool,
) -> Result<ImportAnalysis, AnalysisError> {
    analyze_wav_with_goldens_options(
        source,
        config,
        calibration,
        request,
        goldens,
        ai_required,
        AnalysisOptions::default(),
        is_cancelled,
    )
}

#[cfg(windows)]
pub fn analyze_wav_with_goldens_options(
    source: impl Read + Seek,
    config: &Value,
    calibration: &Value,
    request: &ImportRequest,
    goldens: Option<&mut crate::develop_goldens::DevelopGoldens>,
    ai_required: Option<bool>,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool,
) -> Result<ImportAnalysis, AnalysisError> {
    let mut golden = match goldens {
        Some(goldens) => GoldenSamples::new_develop(goldens),
        None => GoldenSamples::new(None),
    };
    analyze_wav_inner(
        source,
        config,
        calibration,
        request,
        &mut golden,
        ai_required,
        options,
        &is_cancelled,
    )
}

fn analyze_wav_inner(
    source: impl Read + Seek,
    config: &Value,
    calibration: &Value,
    request: &ImportRequest,
    golden: &mut GoldenSamples<'_>,
    ai_required: Option<bool>,
    options: AnalysisOptions,
    is_cancelled: &impl Fn() -> bool,
) -> Result<ImportAnalysis, AnalysisError> {
    check_cancelled(is_cancelled)?;
    let mut wav = WavStream::open(source)?;
    let mut analysis = analyze_stream(
        &mut wav,
        config,
        calibration,
        request,
        golden,
        ai_required,
        &OfflineSource::default(),
        options.include_display_stft,
        is_cancelled,
    )?;
    if options.include_display_stft {
        let lanes = overview_lanes(wav.info(), &analysis, config, calibration, request);
        let result = overview::compute(&mut wav, &lanes, is_cancelled);
        apply_overview(&mut analysis, result)?;
    }
    Ok(analysis)
}

fn imported_sensitivity(
    calibration: &Value,
    use_calibration: bool,
    mapped: Option<u16>,
) -> Option<f64> {
    if use_calibration {
        mapped.and_then(|index| mic_sensitivity(calibration, index))
    } else {
        None
    }
}

/// Shared by the two Develop custody paths after they resolve the WAV column
/// and apply the same frozen calibration as primary analysis.
#[cfg(windows)]
pub(crate) fn compute_wav_channel_hd_stft(
    wav: &mut WavStream<impl Read + Seek>,
    window: std::ops::Range<u64>,
    column: u16,
    config_channel: Option<u16>,
    config: &Value,
    calibration: &Value,
    cancelled: &impl Fn() -> bool,
) -> Result<(QuantizedStftGrid, Option<[f64; 2]>), AnalysisError> {
    use crate::dsp::DspError;

    check_cancelled(cancelled)?;
    let rate = wav.info().sample_rate;
    if window.is_empty() || window.end > wav.info().frames || !supports_configured_window(&window, rate) {
        return Err(AnalysisError::Unavailable("原 WAV 分析帧范围无效或超出容量"));
    }
    let frames = usize::try_from(window.end - window.start)
        .map_err(|_| AnalysisError::Unavailable("原 WAV 分析帧范围超出容量"))?;
    let rate = f64::from(rate);
    let origin = window.start as f64 / rate;
    let settings = config_channel.and_then(|index| configured_channel(config, index));
    let (size, hop) = stft_parameters(settings);
    let gain = config_channel.and_then(|index| mic_sensitivity(calibration, index)).unwrap_or(1.0);
    let read = |wav: &mut WavStream<_>, output: &mut [f64]| -> Result<(), AnalysisError> {
        let mut filled = 0;
        while filled < output.len() {
            check_cancelled(cancelled)?;
            let n = wav.read_channel(column, &mut output[filled..])?;
            if n == 0 {
                return Err(AnalysisError::Unavailable("WAV 在配置的分析窗口内提前结束"));
            }
            for value in &mut output[filled..filled + n] {
                *value *= gain;
                if !value.is_finite() {
                    return Err(DspError::NumericalInstability.into());
                }
            }
            filled += n;
        }
        Ok(())
    };
    wav.seek_frame(window.start)?;
    let mut dsp = DspEngine::new();
    let grid = if frames <= MAX_ANALYSIS_SAMPLES {
        let mut samples = Vec::new();
        samples.try_reserve_exact(frames).map_err(|_| DspError::AllocationFailed)?;
        samples.resize(frames, 0.0);
        read(wav, &mut samples)?;
        dsp.compute_quantized_stft_grid_cancellable(&samples, rate, origin, size, hop, cancelled)?
    } else {
        // Very long windows use the same grid algorithm without buffering the
        // entire lane; retain only the preceding frame's overlap.
        dsp.quantized_stft_from_frames(
            frames, rate, origin, size, hop,
            |start, frame| {
                let start = window.start + start as u64;
                let overlap = wav.frames_read().saturating_sub(start) as usize;
                frame.copy_within(size - overlap.., 0);
                read(wav, &mut frame[overlap..])
            },
            cancelled,
        )?
    };
    Ok((grid, stft_color_scale(settings)))
}

fn overview_lanes(
    info: WavInfo,
    analysis: &ImportAnalysis,
    config: &Value,
    calibration: &Value,
    request: &ImportRequest,
) -> Vec<OverviewLane> {
    analysis
        .assignments
        .iter()
        .map(|assignment| {
            let mapped = assignment.config_channel();
            let settings = mapped.and_then(|index| configured_channel(config, index));
            let (size, hop) = stft_parameters(settings);
            let size = size.min(usize::try_from(info.frames).unwrap_or(usize::MAX));
            let gain =
                imported_sensitivity(calibration, request.use_calibration, mapped).unwrap_or(1.0);
            OverviewLane {
                wav_channel: assignment.wav_channel(),
                size,
                hop: hop.min(size),
                gain,
                color_scale_db: stft_color_scale(settings),
            }
        })
        .collect()
}

fn apply_overview(
    analysis: &mut ImportAnalysis,
    result: Result<Vec<ImportedOverview>, AnalysisError>,
) -> Result<(), AnalysisError> {
    match result {
        Ok(overview) => analysis.overview = overview,
        Err(AnalysisError::Cancelled) => return Err(AnalysisError::Cancelled),
        Err(error) => warn(
            &mut analysis.warnings,
            "overview_unavailable",
            format!("全文件时频概览不可用（{error}）"),
        ),
    }
    Ok(())
}

fn analyze_stream(
    wav: &mut WavStream<impl Read + Seek>,
    config: &Value,
    calibration: &Value,
    request: &ImportRequest,
    golden: &mut GoldenSamples<'_>,
    ai_required: Option<bool>,
    offline: &OfflineSource,
    include_display_stft: bool,
    is_cancelled: &impl Fn() -> bool,
) -> Result<ImportAnalysis, AnalysisError> {
    check_cancelled(is_cancelled)?;
    let info = wav.info();
    let empty_config = Value::Object(Default::default());
    let config = if config.is_null() { &empty_config } else { config };
    let selected = parse_raw_selected_channels(config.get("selected_channels"))
        .map_err(AnalysisError::Unavailable)?
        .unwrap_or_default();
    let roles = parse_config_channel_roles(config).map_err(AnalysisError::Unavailable)?;
    if selected.is_empty() {
        // A chart-only import can have no configured lanes at all.
        validate_channel_roles(&selected, &roles.vibration_channels, roles.primary_vibration, None)
    } else if selected.len() > MAX_SELECTED_CHANNELS {
        Err("请选择 1 至 6 个不重复的输入通道")
    } else {
        validate_frozen_channel_roles(&selected, &roles)
    }
    .map_err(AnalysisError::Unavailable)?;
    let assignments = active_assignments(request, info.channels, &selected)?;
    let plot_reduction = assignments.len().div_ceil(FULL_DETAIL_CHANNELS);
    let mut warnings = Vec::new();
    let (start_frame, end_frame) = window_frames(info, request, &mut warnings)?;
    let window = start_frame..end_frame;
    let frames = end_frame - start_frame;
    let offline = offline.for_window(frames);
    let is_cancelled = &|| is_cancelled() || offline.is_some_and(OfflineSource::interrupted);
    let source_samples = u128::from(frames) * u128::from(info.channels);
    let buffered = frames <= (MAX_ANALYSIS_SAMPLES / assignments.len()) as u64
        && source_samples <= MAX_INTERLEAVED_WINDOW_SAMPLES as u128;
    let mut lanes = if buffered {
        Some(read_window(wav, &assignments, start_frame, end_frame, is_cancelled)?.into_iter())
    } else {
        if !supports_configured_window(&window, info.sample_rate)
            || source_samples * assignments.len() as u128 > MAX_IMPORTED_LANE_SCAN_SAMPLES
        {
            return Err(AnalysisError::Unavailable(
                "导入分析窗口超出扫描容量，请缩短时长或减少分析通道",
            ));
        }
        None
    };
    if !request.use_calibration {
        warn(
            &mut warnings,
            "calibration_disabled",
            "导入分析已关闭麦克风校准",
        );
    }

    let mut loudness_budget = ScanBudget::for_import();
    let mut dsp = DspEngine::new();
    let mut channels = Vec::with_capacity(assignments.len());
    let mut checks = Vec::new();
    for &assignment in &assignments {
        check_cancelled(is_cancelled)?;
        let wav_channel = assignment.wav_channel();
        let mapped = assignment.config_channel();
        let original_settings = mapped.and_then(|index| configured_channel(config, index));
        let role = mapped.map_or(ChannelRole::Sound, |index| configured_role(&roles, index));
        let sensitivity = imported_sensitivity(calibration, request.use_calibration, mapped);
        let mut filtered_settings = original_settings.cloned();
        let mut unavailable = Vec::new();
        if let Some(settings) = filtered_settings.as_mut() {
            for (field, metric, name, code) in [
                (
                    "fft_band_limits",
                    JudgmentMetric::Fft,
                    "FFT",
                    "nyquist_no_evaluable_fft",
                ),
                (
                    "oct_band_limits",
                    JudgmentMetric::Octave,
                    "倍频程",
                    "nyquist_no_evaluable_octave",
                ),
            ] {
                check_cancelled(is_cancelled)?;
                if filter_limits(
                    settings,
                    field,
                    f64::from(info.sample_rate) / 2.0,
                    wav_channel,
                    name,
                    &mut warnings,
                ) {
                    let detail = format!(
                        "WAV 通道 {} 的 {name} 约束在当前采样率下没有足够可评估频点",
                        u32::from(wav_channel) + 1
                    );
                    warn(&mut warnings, code, &detail);
                    if role == ChannelRole::Sound {
                        unavailable.push(JudgmentCheck {
                            source_channel: Some(wav_channel),
                            metric,
                            status: CheckStatus::Unavailable,
                            detail: Some(detail),
                        });
                    }
                }
            }
        }
        let context = ChannelContext {
            index: wav_channel,
            sample_rate: info.sample_rate,
            role,
            settings: filtered_settings.as_ref(),
            sensitivity,
            warn_missing_calibration: mapped.is_some() && request.use_calibration,
            plot_reduction,
        };
        let load_reference = |settings: &Value| match golden.load_imported(
            settings,
            config,
            info.sample_rate,
            is_cancelled,
        ) {
            Ok((reference, resampled)) => {
                if resampled {
                    warn(
                        &mut warnings,
                        "golden_resampled",
                        format!(
                            "WAV 通道 {} 的黄金样本已临时转换到导入采样率",
                            u32::from(wav_channel) + 1
                        ),
                    );
                }
                Ok(reference)
            }
            Err(AnalysisError::Cancelled) => Err(AnalysisError::Cancelled),
            Err(error) => {
                warn(
                    &mut warnings,
                    "golden_unavailable",
                    format!(
                        "WAV 通道 {} 的黄金样本无法用于分析（{error}）",
                        u32::from(wav_channel) + 1
                    ),
                );
                Err(error)
            }
        };
        let (channel, channel_checks) = if let Some(lanes) = &mut lanes {
            let samples = lanes
                .next()
                .expect("buffered analysis has one lane per assignment");
            let selection =
                SegmentSelection::buffered(&context, &samples, start_frame, is_cancelled)?;
            let loudness = loudness_budget.read(
                wav,
                wav_channel,
                &context,
                window.clone(),
                &selection,
                is_cancelled,
            );
            analyze_channel(
                &mut dsp,
                context,
                &samples,
                start_frame,
                selection,
                offline.map(|source| (source, info, wav_channel)),
                loudness,
                load_reference,
                include_display_stft,
                is_cancelled,
            )?
        } else {
            long_window::analyze(
                wav,
                &mut dsp,
                (wav_channel, window.clone(), offline),
                context,
                &mut loudness_budget,
                load_reference,
                include_display_stft,
                is_cancelled,
            )?
        };
        channels.push(channel);
        checks.extend(channel_checks);
        checks.extend(unavailable);
    }
    check_cancelled(is_cancelled)?;
    // Slots use physical IDs; chart-only columns stay in assignments and channels.
    let dashboard_channels = selected
        .into_iter()
        .map(|index| {
            let column = assignments.iter().find_map(|&assignment| {
                (assignment.config_channel() == Some(index)).then(|| assignment.wav_channel())
            });
            DashboardChannelMeta::configured(index, &roles, Some(column))
        })
        .collect();
    Ok(ImportAnalysis {
        sample_rate: info.sample_rate,
        start_frame,
        end_frame,
        channels,
        dashboard_layout: crate::dashboard_layout::layout_for_presentation(
            &config["result_dashboard_layout"],
        ),
        dashboard_channels,
        overview: Vec::new(),
        judgment: RecordJudgment::finish(checks, ai_required),
        warnings,
        assignments,
        ai_run: false,
    })
}

fn active_assignments(
    request: &ImportRequest,
    channel_count: u16,
    selected: &[u16],
) -> Result<Vec<ChannelAssignment>, AnalysisError> {
    let mut wav_channels = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    let mut active = Vec::new();
    for &assignment in &request.assignments {
        let index = assignment.wav_channel();
        if index >= channel_count || !wav_channels.insert(index) {
            return Err(AnalysisError::Unavailable("WAV 通道映射重复或超出范围"));
        }
        match assignment {
            ChannelAssignment::Config { config_channel, .. } => {
                if !selected.contains(&config_channel) || !destinations.insert(config_channel) {
                    return Err(AnalysisError::Unavailable(
                        "配置通道映射重复或未在配置中选中",
                    ));
                }
                active.push(assignment);
            }
            ChannelAssignment::Chart { .. } => active.push(assignment),
            ChannelAssignment::Ignore { .. } => {}
        }
    }
    if active.is_empty() {
        return Err(AnalysisError::Unavailable(
            "请至少选择一个 WAV 通道用于分析",
        ));
    }
    active.sort_unstable_by_key(|assignment| assignment.wav_channel());
    Ok(active)
}

fn window_frames(
    info: WavInfo,
    request: &ImportRequest,
    warnings: &mut Vec<ImportWarning>,
) -> Result<(u64, u64), AnalysisError> {
    if let Some(range) = request.frame_range {
        if range.start_frame >= range.end_frame || range.end_frame > info.frames {
            return Err(AnalysisError::Unavailable("选区帧范围超出 WAV 或为空"));
        }
        return Ok((range.start_frame, range.end_frame));
    }
    let rate = f64::from(info.sample_rate);
    if !request.start_seconds.is_finite() || request.start_seconds < 0.0 {
        return Err(AnalysisError::Unavailable("分析起始时间超出 WAV 范围"));
    }
    if !request.duration_seconds.is_finite() || request.duration_seconds <= 0.0 {
        return Err(AnalysisError::Unavailable("分析时长必须大于零"));
    }
    let (start, end, clamped) = decimal_audio_window_frames(
        request.start_seconds,
        request.duration_seconds,
        info.sample_rate,
        info.frames,
    )
    .ok_or(AnalysisError::Unavailable("分析起始时间超出 WAV 范围"))?;
    if start >= info.frames {
        return Err(AnalysisError::Unavailable("分析起始时间超出 WAV 范围"));
    }
    if end <= start {
        return Err(AnalysisError::Unavailable("导入分析窗口没有完整的 WAV 帧"));
    }
    if clamped {
        warn(
            warnings,
            "analysis_window_clamped",
            "分析窗口已裁剪到 WAV 文件末尾",
        );
        if (end - start) as f64 / rate < SHORT_CLAMPED_WINDOW_SECONDS {
            warn(
                warnings,
                "analysis_window_short_after_clamp",
                "裁剪后的分析窗口过短，分析结果可能不稳定",
            );
        }
    }
    Ok((start, end))
}

fn read_window(
    wav: &mut WavStream<impl Read + Seek>,
    assignments: &[ChannelAssignment],
    start: u64,
    end: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<Vec<f64>>, AnalysisError> {
    let frames = usize::try_from(end - start)
        .ok()
        .filter(|&frames| frames <= MAX_ANALYSIS_SAMPLES / assignments.len())
        .ok_or(AnalysisError::Unavailable(
            "导入分析窗口超出处理容量，请缩短时长或减少分析通道",
        ))?;
    let wav_channels = usize::from(wav.info().channels);
    if frames > MAX_INTERLEAVED_WINDOW_SAMPLES / wav_channels {
        return Err(AnalysisError::Unavailable(
            "导入窗口的 WAV 总采样数超出处理容量，请缩短分析时长",
        ));
    }
    let mut channels = vec![Vec::new(); assignments.len()];
    for values in &mut channels {
        values
            .try_reserve_exact(frames)
            .map_err(|_| AnalysisError::Unavailable("无法为导入分析窗口分配内存"))?;
    }
    let chunk_frames = (READ_SAMPLES / wav_channels).max(1);
    let mut buffer = vec![0.0; chunk_frames * wav_channels];
    check_cancelled(cancelled)?;
    wav.seek_frame(start)?;
    let mut remaining = frames;
    while remaining > 0 {
        check_cancelled(cancelled)?;
        let wanted = remaining.min(chunk_frames);
        let got = wav.read_frames(&mut buffer[..wanted * wav_channels])?;
        if got == 0 {
            return Err(AnalysisError::Unavailable("WAV 在导入分析窗口内提前结束"));
        }
        for frame in buffer[..got * wav_channels].chunks_exact(wav_channels) {
            for (values, assignment) in channels.iter_mut().zip(assignments) {
                values.push(frame[usize::from(assignment.wav_channel())]);
            }
        }
        remaining -= got;
    }
    Ok(channels)
}

/// A malformed original curve is still a validation error. Only valid
/// curves are trimmed to the lower Nyquist frequency of the review file.
fn filter_limits(
    settings: &mut Value,
    field: &str,
    nyquist: f64,
    wav_channel: u16,
    name: &str,
    warnings: &mut Vec<ImportWarning>,
) -> bool {
    let Ok(mut tables) = parse_json_tables(settings.get(field)) else {
        return false;
    };
    if !tables
        .iter()
        .any(|table| table.points.iter().any(|point| point.frequency > nyquist))
        || validate_tables(&tables).is_err()
    {
        return false;
    }
    warn(
        warnings,
        "nyquist_skipped",
        format!(
            "WAV 通道 {} 的 {name} 已跳过超过奈奎斯特频率的约束",
            u32::from(wav_channel) + 1
        ),
    );
    for table in &mut tables {
        table.points.retain(|point| point.frequency <= nyquist);
    }
    tables.retain(|table| {
        table.points.first().is_some_and(|first| {
            table
                .points
                .iter()
                .any(|point| point.frequency != first.frequency)
        })
    });
    let empty = tables.is_empty();
    settings[field] = Value::Array(
        tables
            .into_iter()
            .map(|table| {
                let kind = match table.kind {
                    LimitKind::Lower => "lower",
                    LimitKind::Upper => "upper",
                };
                let points: Vec<_> = table
                    .points
                    .into_iter()
                    .map(|point| json!({"freq":point.frequency,"limit":point.limit}))
                    .collect();
                json!({"kind":kind,"points":points})
            })
            .collect(),
    );
    empty
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Cursor;

    use super::*;
    use crate::record_analysis::JudgmentStatus;

    fn pcm_wav(rate: u32, frames: usize, tones: &[f64]) -> Vec<u8> {
        let channels = tones.len() as u16;
        let payload = (frames * tones.len() * 2) as u32;
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(36 + payload).to_le_bytes());
        file.extend_from_slice(b"WAVEfmt ");
        file.extend_from_slice(&16u32.to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&channels.to_le_bytes());
        file.extend_from_slice(&rate.to_le_bytes());
        file.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        file.extend_from_slice(&(channels * 2).to_le_bytes());
        file.extend_from_slice(&16u16.to_le_bytes());
        file.extend_from_slice(b"data");
        file.extend_from_slice(&payload.to_le_bytes());
        for frame in 0..frames {
            for &tone in tones {
                let radians = std::f64::consts::TAU * tone * frame as f64 / f64::from(rate);
                file.extend_from_slice(&((8192.0 * radians.sin()).round() as i16).to_le_bytes());
            }
        }
        file
    }

    fn mapping_request() -> ImportRequest {
        ImportRequest {
            start_seconds: 0.8,
            duration_seconds: 0.4,
            frame_range: None,
            use_calibration: true,
            assignments: vec![
                ChannelAssignment::Ignore { wav_channel: 2 },
                ChannelAssignment::Chart { wav_channel: 1 },
                ChannelAssignment::Config {
                    wav_channel: 0,
                    config_channel: 5,
                },
            ],
        }
    }

    #[test]
    fn review_round1_import_keeps_frozen_slots_without_chart_only_id_collisions() {
        let order = [7, 3, 6, 2, 1, 0];
        let config = json!({"selected_channels":order,"vibration_channel_indices":[6,2],
            "vibration_view_channel_index":2,"channels":order.map(|id| json!({"channel_index":id,
                "fft_nfft":64,"stft_nfft":128,"spl_average_lower_enabled":true,"spl_average_lower_limit":0.0}))});
        let mut request = mapping_request();
        request.start_seconds = 0.0;
        request.duration_seconds = 0.25;
        request.assignments = vec![
            ChannelAssignment::Config { wav_channel: 7, config_channel: 0 },
            ChannelAssignment::Config { wav_channel: 5, config_channel: 6 },
            ChannelAssignment::Config { wav_channel: 2, config_channel: 2 },
            ChannelAssignment::Config { wav_channel: 0, config_channel: 3 },
            ChannelAssignment::Chart { wav_channel: 6 },
        ];
        let wav = pcm_wav(8000, 2000, &[1500.0; 8]);
        let analyze = |request: &ImportRequest| analyze_wav(Cursor::new(&wav), &config,
            &json!({"In4":{"deviation_value":1.0},"In1":{"deviation_value":1.0}}), request, None, || false).unwrap();
        let result = analyze(&request);
        assert!(result.assignments.contains(&ChannelAssignment::Chart { wav_channel: 6 }));
        assert!(result.channels.iter().any(|lane| lane.source_channel == 6 && lane.role == ChannelRole::Sound));
        let wire = serde_json::to_value(&result).unwrap();
        let slots = wire["dashboard_channels"].as_array().unwrap();
        let ids: BTreeSet<_> = slots.iter().map(|slot| slot["source_channel"].as_u64().unwrap()).collect();
        assert_eq!(ids.len(), slots.len(), "physical channel and chart-only WAV column 6 must not collide");
        let meta = json!([
            {"source_channel":7,"kind":"acoustic","primary_vibration":false,"chart_channel":null},
            {"source_channel":3,"kind":"acoustic","primary_vibration":false,"chart_channel":0},
            {"source_channel":6,"kind":"vibration","primary_vibration":false,"chart_channel":5},
            {"source_channel":2,"kind":"vibration","primary_vibration":true,"chart_channel":2},
            {"source_channel":1,"kind":"acoustic","primary_vibration":false,"chart_channel":null},
            {"source_channel":0,"kind":"acoustic","primary_vibration":false,"chart_channel":7}
        ]);
        assert_eq!(wire["dashboard_channels"], meta);
        assert_eq!(result.judgment.checks.iter().filter_map(|check| check.source_channel).collect::<Vec<_>>(), [0,7]);
        for lane in &result.channels {
            if [2,5].contains(&lane.source_channel) {
                assert_eq!(lane.role, ChannelRole::Vibration);
                assert!(lane.vibration.as_ref().unwrap().overall_rms > 0.0);
            }
        }
        request.assignments.retain(|assignment| assignment.wav_channel() != 2);
        let omitted = serde_json::to_value(analyze(&request)).unwrap();
        assert_eq!(omitted["dashboard_channels"][3]["primary_vibration"], true);
        assert!(omitted["dashboard_channels"][3].get("chart_channel").unwrap().is_null());
    }

    #[test]
    fn task4_import_scan_budget_covers_eight_wav_columns_and_six_lanes() {
        let maximum = 384_000u128 * 3_600;
        assert!(125_000_000u128 * 8 * 6 <= MAX_IMPORTED_LANE_SCAN_SAMPLES);
        assert_eq!(MAX_IMPORTED_LANE_SCAN_SAMPLES / (8 * 6), maximum);
    }

    #[test]
    fn review_round1_enabled_import_uses_sones_for_an_empty_legacy_unit() {
        let rate = 8_000;
        let frames = 8 * rate as usize;
        let mut wav = pcm_wav(rate, frames, &[1_500.0]);
        for second in [1, 3, 5, 7] {
            let end = second * rate as usize + 6_400;
            let next = (second + 1) * rate as usize;
            wav[44 + 2 * end..44 + 2 * next].fill(0);
        }
        let config = json!({"selected_channels":[5], "channels":[{"channel_index":5,
            "loudness_unit":"", "steady_segment_config":{"enabled":true}}]});
        let request = ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 8.0,
            frame_range: None,
            use_calibration: true,
            assignments: vec![ChannelAssignment::Config {
                wav_channel: 0,
                config_channel: 5,
            }],
        };
        let imported = analyze_wav(
            Cursor::new(wav),
            &config,
            &json!({"In6":{"deviation_value":0.1}}),
            &request,
            None,
            || false,
        )
        .unwrap();
        let channel = &imported.channels[0];
        let steady = channel.steady_segment.as_ref().unwrap();
        assert_eq!(steady.status, super::super::SteadySegmentStatus::Ok);
        assert_eq!(steady.segment3.as_ref().unwrap().loudness_unit, "sone");
        assert_eq!(channel.loudness.as_ref().unwrap().unit, "sone");
        assert!(channel.loudness.as_ref().unwrap().max_sone.is_some());
    }

    #[test]
    fn loudness_uses_only_mapped_calibrated_sound_and_ignores_tail_after_exact_end() {
        let rate = 8_000;
        let end = 6_421;
        let clean = pcm_wav(rate, rate as usize, &[2_000.0, 1_000.0, 250.0]);
        let mut changed = clean.clone();
        changed[44 + end as usize * 6..].fill(0x7F);
        let config = json!({
            "selected_channels":[5, 7], "vibration_view_channel_index":7,
            "channels":[{"channel_index":5, "fft_nfft":64, "stft_nfft":64,
                "loudness_unit":"sone", "loudness_average_upper_enabled":true,
                "loudness_average_upper_limit":4.5}]
        });
        let calibration =
            json!({"In6":{"deviation_value":0.11313708499}, "In8":{"deviation_value":2.0}});
        let mut request = mapping_request();
        request.frame_range = Some(ImportFrameRange {
            start_frame: 3_213,
            end_frame: end,
        });
        request.assignments = vec![
            ChannelAssignment::Chart { wav_channel: 0 },
            ChannelAssignment::Config {
                wav_channel: 1,
                config_channel: 5,
            },
            ChannelAssignment::Config {
                wav_channel: 2,
                config_channel: 7,
            },
        ];
        let analyze = |bytes, request: &ImportRequest| {
            analyze_wav(
                Cursor::new(bytes),
                &config,
                &calibration,
                request,
                None,
                || false,
            )
            .unwrap()
        };
        let original = analyze(clean, &request);
        assert!(original.channels[0].loudness.is_none());
        assert!(original.channels[2].loudness.is_none());
        assert!(original.channels.iter().all(|channel| channel.stft_score.is_none()));
        let measured = original.channels[1].loudness.as_ref().unwrap();
        assert!((measured.average_sone.unwrap() - 4.018).abs() < 0.3);
        assert!(measured
            .times_sec
            .iter()
            .all(|&time| (3_213.0 / 8_000.0..6_421.0 / 8_000.0).contains(&time)));
        assert_eq!(original.judgment.status, JudgmentStatus::Ok);
        assert_eq!(original.judgment.checks[0].source_channel, Some(1));

        let modified = analyze(changed.clone(), &request);
        let remeasured = modified.channels[1].loudness.as_ref().unwrap();
        assert_eq!(remeasured.values, measured.values);
        assert_eq!(remeasured.average_sone, measured.average_sone);
        assert_eq!(remeasured.max_sone, measured.max_sone);
        assert!(modified.channels[1].stft_score.is_none());

        request.use_calibration = false;
        let disabled = analyze(changed, &request);
        assert!(disabled.channels[1].loudness.is_none());
        assert!(disabled.channels[1].stft_score.is_none());
        assert_eq!(disabled.judgment.status, JudgmentStatus::Unavailable);
    }

    #[test]
    fn exact_decimal_endpoints_at_eof_do_not_report_clipping() {
        let source = pcm_wav(1000, 300, &[100.0]);
        let info = WavStream::open(Cursor::new(source)).unwrap().info();
        let mut request = mapping_request();
        request.start_seconds = 0.1;
        request.duration_seconds = 0.2;
        let mut warnings = Vec::new();
        assert_eq!(
            window_frames(info, &request, &mut warnings).unwrap(),
            (100, 300)
        );
        assert!(warnings.is_empty());
        request.duration_seconds = 0.200001;
        assert_eq!(
            window_frames(info, &request, &mut warnings).unwrap(),
            (100, 300)
        );
        assert_eq!(warnings[0].code, "analysis_window_clamped");
    }

    fn overview_level(overview: &ImportedOverview, frequency: f64, column: usize) -> f64 {
        let bin = overview
            .stft
            .frequencies_hz
            .iter()
            .position(|&hz| hz == frequency)
            .unwrap();
        overview.stft.levels_db[bin][column].unwrap()
    }

    #[test]
    fn overview_keeps_energy_beyond_the_chosen_window_and_rerun_keeps_exact_frames() {
        let config = json!({
            "selected_channels":[5],
            "channels":[{"channel_index":5,"stft_win_length":256,"stft_hop":64}]
        });
        let request: ImportRequest = serde_json::from_value(json!({
            "start_seconds":9, "duration_seconds":1, "use_calibration":true,
            "assignments":[{"wav_channel":0,"kind":"config","config_channel":5},
                           {"wav_channel":1,"kind":"ignore"}],
            "frame_range":{"start_frame":"234","end_frame":"4034"}
        }))
        .unwrap();
        // Choose tones on singleton bins of the projected 256-point grid.
        let mut source = pcm_wav(16000, 16000, &[562.5, 250.0]);
        let tail = pcm_wav(16000, 8000, &[1562.5, 250.0]);
        source[44 + 8000 * 4..].copy_from_slice(&tail[44..]);
        let calibration = json!({"In6":{"deviation_value":2.0}});
        let result = analyze_wav(
            Cursor::new(&source),
            &config,
            &calibration,
            &request,
            None,
            || false,
        )
        .unwrap();
        assert_eq!((result.start_frame, result.end_frame), (234, 4034));
        assert_eq!(result.overview.len(), 1);
        let overview = &result.overview[0];
        assert_eq!(overview.wav_channel, 0);
        assert!(!overview.sampled);
        let final_column = overview.stft.times_sec.len() - 1;
        assert!(overview_level(overview, 562.5, 0) > -15.0);
        assert!(overview_level(overview, 1562.5, 0) < -45.0);
        assert!(overview_level(overview, 1562.5, final_column) > -15.0);
        assert!(overview.stft.times_sec[final_column] > 0.99);
        assert!(
            result.channels[0]
                .stft
                .as_ref()
                .unwrap()
                .times_sec
                .last()
                .unwrap()
                < &0.26
        );

        let mut rerun = request.clone();
        rerun.frame_range = Some(ImportFrameRange {
            start_frame: 10722,
            end_frame: 12254,
        });
        let next = analyze_wav(
            Cursor::new(&source),
            &config,
            &calibration,
            &rerun,
            None,
            || false,
        )
        .unwrap();
        assert_eq!((next.start_frame, next.end_frame), (10722, 12254));
        assert_eq!(
            serde_json::to_value(next.overview).unwrap(),
            serde_json::to_value(&result.overview).unwrap()
        );
        rerun.frame_range = Some(ImportFrameRange {
            start_frame: 10722,
            end_frame: 16001,
        });
        assert!(analyze_wav(
            Cursor::new(&source),
            &config,
            &calibration,
            &rerun,
            None,
            || false
        )
        .is_err());
    }

    #[cfg(windows)]
    #[test]
    fn imported_options_skip_selected_and_overview_stft() {
        let rate = 48_000;
        let source = pcm_wav(rate, 24_000, &[1000.0]);
        let settings = json!({"channel_index":0,"stft_win_length":256,"stft_hop":64});
        let config = json!({"selected_channels":[0],"channels":[settings]});
        let request = ImportRequest {
            start_seconds: 0.1,
            duration_seconds: 0.3,
            frame_range: None,
            use_calibration: true,
            assignments: vec![ChannelAssignment::Config {
                wav_channel: 0,
                config_channel: 0,
            }],
        };
        let calibration = json!({"In1":{"deviation_value":1.0}});
        let run = |options| {
            analyze_wav_with_goldens_options(
                Cursor::new(&source),
                &config,
                &calibration,
                &request,
                None,
                Some(false),
                options,
                || false,
            )
            .unwrap()
        };
        let mut full = run(AnalysisOptions::default());
        assert!(full.channels[0].stft.take().is_some());
        assert!(full.channels[0].stft_score.is_none());
        assert!(!full.overview.is_empty());
        full.overview.clear();
        let deferred = run(AnalysisOptions {
            include_display_stft: false,
        });
        assert!(deferred.channels[0].stft.is_none());
        assert!(deferred.overview.is_empty());
        assert_eq!(
            serde_json::to_value(full).unwrap(),
            serde_json::to_value(deferred).unwrap()
        );
    }

    #[test]
    fn oversized_stft_plot_preserves_loudness_and_overview_while_omitting_legacy_score() {
        let rate = 48_000;
        let window = 3_451..42_010;
        let mut source = pcm_wav(rate, 44_000, &[1000.0]);
        for (index, bytes) in source[44..].chunks_exact_mut(2).enumerate() {
            let mut sample = i16::from_le_bytes((&*bytes).try_into().unwrap());
            if !(7_000..14_000).contains(&index) {
                sample /= 25;
            }
            bytes.copy_from_slice(&sample.to_le_bytes());
        }
        let settings = json!({
            "channel_index":5, "fft_nfft":128, "stft_win_length":4096,
            "stft_hop":64, "loudness_unit":"phon",
            "stft_score_enabled":true, "stft_score_summary_mode":"mean",
            "stft_score_loudness_reference_sone":40.0,
            "stft_color_scale_enabled":true, "stft_color_scale_min_db":-90,
            "stft_color_scale_max_db":-6
        });
        let config = json!({"selected_channels":[5], "channels":[settings]});
        let calibration = json!({"In6":{"deviation_value":1.0}});
        let request = ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 1.0,
            frame_range: Some(ImportFrameRange {
                start_frame: window.start,
                end_frame: window.end,
            }),
            use_calibration: true,
            assignments: vec![ChannelAssignment::Config {
                wav_channel: 0,
                config_channel: 5,
            }],
        };
        let mut wav = WavStream::open(Cursor::new(source)).unwrap();
        let mut no_goldens = GoldenSamples::new(None);
        let result = analyze_stream(
            &mut wav,
            &config,
            &calibration,
            &request,
            &mut no_goldens,
            Some(false),
            &OfflineSource::default(),
            true,
            &|| false,
        )
        .unwrap();
        let channel = &result.channels[0];
        assert!(channel.stft.is_none());
        assert!(channel.stft_score.is_none());
        assert_eq!(channel.loudness.as_ref().unwrap().unit, "phon");
        assert_eq!(result.judgment.status, JudgmentStatus::NotConfigured);
        let lanes = overview_lanes(wav.info(), &result, &config, &calibration, &request);
        assert_eq!(lanes[0].color_scale_db, Some([-90.0, -6.0]));
    }

    #[test]
    fn long_overview_samples_real_windows_including_the_unaligned_eof_tail() {
        let frames = 128_001;
        let mut source = pcm_wav(8000, frames, &[500.0]);
        let tail = pcm_wav(8000, 64, &[1500.0]);
        source[44 + (frames - 64) * 2..].copy_from_slice(&tail[44..]);
        let mut wav = WavStream::open(Cursor::new(source)).unwrap();
        let lanes = [OverviewLane {
            wav_channel: 0,
            size: 64,
            hop: 16,
            gain: 1.0,
            color_scale_db: Some([-90.0, -6.0]),
        }];
        let overview = overview::compute(&mut wav, &lanes, &|| false)
            .unwrap()
            .pop()
            .unwrap();
        assert!(overview.sampled);
        assert_eq!(overview.stft.color_scale_db, Some([-90.0, -6.0]));
        let final_column = overview.stft.times_sec.len() - 1;
        assert!(overview.stft.times_sec[0] < 0.1);
        assert!(overview.stft.times_sec[final_column] > 15.9);
        assert!(overview_level(&overview, 1500.0, 0) < -50.0);
        assert!(overview_level(&overview, 1500.0, final_column) > -20.0);

        let calls = Cell::new(0);
        assert!(matches!(
            overview::compute(&mut wav, &lanes, &|| {
                calls.set(calls.get() + 1);
                calls.get() >= 10
            }),
            Err(AnalysisError::Cancelled)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn bad_overview_samples_outside_analysis_leave_the_pinned_source_readable() {
        let rest = tempfile::tempdir().unwrap();
        let path = rest.path().join("damaged-overview-tail.wav");
        let frames = 8000u32;
        let payload = frames * 4;
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(36 + payload).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&3u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&payload.to_le_bytes());
        for index in 0..frames {
            let value = if index == frames - 1 { f32::NAN } else { 0.25 };
            wav.extend_from_slice(&value.to_le_bytes());
        }
        std::fs::write(&path, wav).unwrap();

        let mut source = ImportedSource::open(&path).unwrap();
        let mut request = mapping_request();
        request.assignments = vec![ChannelAssignment::Chart { wav_channel: 0 }];
        for (start, end) in [(0, 2500), (2201, 3001)] {
            request.frame_range = Some(ImportFrameRange {
                start_frame: start,
                end_frame: end,
            });
            let result = source
                .analyze(&Value::Null, &Value::Null, &request, None, || false)
                .unwrap();
            assert_eq!((result.start_frame, result.end_frame), (start, end));
            assert!(result.overview.is_empty());
            assert_eq!(result.channels.len(), 1);
            assert!(result
                .warnings
                .iter()
                .any(|warning| warning.code == "overview_unavailable"));
        }
    }

    #[test]
    fn temporary_review_maps_columns_and_clamps_to_the_exact_last_frame() {
        let config = json!({
            "selected_channels": [5], "analysis_window_offset_ms":800, "analysis_duration":0.4,
            "channels":[{
                "channel_index":5, "fft_nfft":1024, "spl_weighting":"Z",
                "spl_average_upper_enabled":true, "spl_average_upper_limit":120.0,
                "fft_band_limits":[{"kind":"upper","points":[{"freq":900,"limit":120.0},{"freq":1100,"limit":120.0},{"freq":6000,"limit":120.0}]}],
                "oct_band_limits":[{"freq":5000,"lower":20.0,"upper":120.0},{"freq":6000,"lower":20.0,"upper":120.0}]
            }]
        });
        let source = Cursor::new(pcm_wav(8000, 8000, &[1000.0, 500.0, 250.0]));
        let request = mapping_request();
        assert_eq!(selected_channels(&config), vec![5]);
        assert_eq!(default_window(&config), (0.8, 0.4));
        let result = analyze_wav(
            source,
            &config,
            &json!({"In6": {"deviation_value":"1"}}),
            &request,
            None,
            || false,
        )
        .unwrap();
        assert_eq!(
            (result.sample_rate, result.start_frame, result.end_frame),
            (8000, 6400, 8000)
        );
        assert_eq!(
            result.assignments,
            [request.assignments[2], request.assignments[1]]
        );
        assert_eq!(
            result
                .channels
                .iter()
                .map(|channel| channel.source_channel)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(result.channels[0].calibrated);
        assert!(result.channels[0].spl_leq_db.is_some());
        assert!(!result.channels[1].calibrated);
        assert!(result.channels[1].spl_leq_db.is_none());
        assert!(result.channels[1].fft.is_some());
        assert_eq!(result.judgment.status, JudgmentStatus::Unavailable);
        assert!(result
            .judgment
            .checks
            .iter()
            .all(|check| check.source_channel == Some(0)));
        assert!(result
            .judgment
            .checks
            .iter()
            .any(|check| check.metric == JudgmentMetric::Fft && check.status == CheckStatus::Ok));
        assert!(result
            .judgment
            .checks
            .iter()
            .any(|check| check.metric == JudgmentMetric::Octave
                && check.status == CheckStatus::Unavailable));
        for code in [
            "analysis_window_clamped",
            "analysis_window_short_after_clamp",
            "nyquist_skipped",
            "nyquist_no_evaluable_octave",
        ] {
            assert!(result.warnings.iter().any(|warning| warning.code == code));
        }
        assert!(!result.ai_run);
        assert!(serde_json::to_value(result)
            .unwrap()
            .get("audio_data_id")
            .is_none());
    }

    #[test]
    fn mapping_validation_rejects_ambiguous_destinations_and_no_active_columns() {
        let selected = [5];
        let mut request = mapping_request();
        request.assignments.push(ChannelAssignment::Config {
            wav_channel: 3,
            config_channel: 5,
        });
        assert!(active_assignments(&request, 4, &selected).is_err());
        request.assignments = vec![ChannelAssignment::Config {
            wav_channel: 0,
            config_channel: 6,
        }];
        assert!(active_assignments(&request, 3, &selected).is_err());
        request.assignments = vec![ChannelAssignment::Ignore { wav_channel: 1 }];
        assert!(active_assignments(&request, 3, &selected).is_err());
        request.assignments = vec![
            ChannelAssignment::Chart { wav_channel: 1 },
            ChannelAssignment::Ignore { wav_channel: 1 },
        ];
        assert!(active_assignments(&request, 3, &selected).is_err());
        assert!(serde_json::from_value::<ChannelAssignment>(
            json!({"kind":"chart","wav_channel":1,"config_channel":5})
        )
        .is_err());
    }

    #[test]
    fn large_selected_windows_and_cancelled_reads_do_not_enter_analysis() {
        let wav_bytes = pcm_wav(8000, 8000, &[1000.0, 500.0, 250.0]);
        let mut wav = WavStream::open(Cursor::new(wav_bytes.as_slice())).unwrap();
        let mapping = [ChannelAssignment::Chart { wav_channel: 0 }];
        assert!(matches!(
            read_window(
                &mut wav,
                &mapping,
                0,
                MAX_ANALYSIS_SAMPLES as u64 + 1,
                &|| false
            ),
            Err(AnalysisError::Unavailable(_))
        ));
        let calls = Cell::new(0);
        let result = analyze_wav(
            Cursor::new(wav_bytes),
            &json!({"selected_channels":[5]}),
            &Value::Null,
            &mapping_request(),
            None,
            || {
                calls.set(calls.get() + 1);
                calls.get() >= 4
            },
        );
        assert!(matches!(result, Err(AnalysisError::Cancelled)));
        let mut wide = WavStream::open(Cursor::new(pcm_wav(8000, 1, &[1000.0; 256]))).unwrap();
        assert!(
            matches!(read_window(&mut wide, &mapping, 0, 300_000, &|| false), Err(AnalysisError::Unavailable(message)) if message.contains("总采样数"))
        );
    }

    #[test]
    fn many_chart_channels_share_the_plot_budget_without_losing_channels() {
        let source = pcm_wav(8000, 960, &[1000.0; 32]);
        let request = ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 0.12,
            frame_range: None,
            use_calibration: false,
            assignments: (0..32)
                .map(|wav_channel| ChannelAssignment::Chart { wav_channel })
                .collect(),
        };
        let result = analyze_wav(
            Cursor::new(source),
            &Value::Null,
            &Value::Null,
            &request,
            None,
            || false,
        )
        .unwrap();
        assert_eq!(result.channels.len(), 32);
        assert!(result
            .channels
            .iter()
            .all(|channel| channel.waveform.len() <= 256));
        assert!(result.channels.iter().all(|channel| channel
            .fft
            .as_ref()
            .is_some_and(|fft| fft.frequencies_hz.len() <= 512)));
    }

    #[cfg(windows)]
    #[test]
    fn checks_original_golden_length_then_resamples_only_a_valid_reference() {
        let root = tempfile::tempdir().unwrap();
        let reference = root.path().join("GOLDEN.WAV");
        std::fs::write(&reference, pcm_wav(16000, 8000, &[1000.0])).unwrap();
        let mut config = json!({
            "selected_channels":[5], "record_duration":0.5, "analysis_duration":0.5,
            "input_device_samplerate":16000,
            "channels":[{
                "channel_index":5, "fft_nfft":1024, "fft_golden_mode":"delta",
                "fft_band_limits":[{"freq":995.0,"lower":-4.0,"upper":4.0},{"freq":1005.0,"lower":-4.0,"upper":4.0}],
                "golden_sample_path":reference,
                "golden_sample_source_channel":0,
                "golden_sample_start_sample":0,
                "golden_sample_start_ms":0,
                "golden_sample_num_samples":8000,
                "golden_sample_duration_ms":500,
                "golden_sample_sample_rate":16000
            }]
        });
        let request = ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 0.25,
            frame_range: None,
            use_calibration: true,
            assignments: vec![ChannelAssignment::Config {
                wav_channel: 0,
                config_channel: 5,
            }],
        };
        let calibration = json!({"In6":{"deviation_value":1.0}});
        let source = pcm_wav(8000, 8000, &[1000.0]);
        let measured = analyze_wav(
            Cursor::new(source.as_slice()),
            &config,
            &calibration,
            &request,
            Some(root.path()),
            || false,
        )
        .unwrap();
        assert_eq!(measured.judgment.status, JudgmentStatus::Ok);
        assert_eq!(
            measured.channels[0].fft.as_ref().unwrap().golden_mode,
            Some("delta")
        );
        assert!(measured
            .warnings
            .iter()
            .any(|warning| warning.code == "golden_resampled"));
        config["channels"][0]["golden_sample_num_samples"] = json!(7999);
        let invalid = analyze_wav(
            Cursor::new(source),
            &config,
            &calibration,
            &request,
            Some(root.path()),
            || false,
        )
        .unwrap();
        assert_eq!(invalid.judgment.status, JudgmentStatus::Unavailable);
        assert!(invalid
            .warnings
            .iter()
            .any(|warning| warning.code == "golden_unavailable"));
        assert!(!invalid
            .warnings
            .iter()
            .any(|warning| warning.code == "golden_resampled"));
    }
}
