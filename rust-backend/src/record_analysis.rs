//! Read-only analysis and limit judgment of a saved recording's frozen window.
//!
//! Run this on a bounded background worker. This module does not access a
//! live audio stream or write judgment labels, files, or business records.

use std::borrow::Cow;
#[cfg(windows)]
use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Seek};
use std::ops::Range;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::capture_manifest::{CaptureManifest, ManifestPhase};
use crate::config_timing::window_fits_recorded_frames;
use crate::dsp::{apply_mic_calibration, DspEngine, DspError, OctaveFilterBank, Spectrum, Stft};
#[cfg(windows)]
use crate::legacy_channel::VALID_STFT_WIN_LENGTHS;
use crate::legacy_channel::{
    float_value, resolve_stft_win_hop, DEFAULT_SPL_TIME_CONSTANT, DEFAULT_STFT_WIN_LENGTH,
};
use crate::legacy_config::{
    parse_config_channel_roles, parse_raw_selected_channels, validate_frozen_channel_roles,
    ChannelRoles, MAX_SELECTED_CHANNELS,
};
use crate::limit_judgment::{self, GoldenMode, Metric};
use crate::loudness_units::LoudnessUnit;
use crate::offline_dsp::{Lane as OfflineLane, Source as OfflineSource};
use crate::playback_wav::{WavInfo, WavStream, WavStreamError};
use crate::steady_segment::{
    self, AggregationMode, DetectedWindow, SegmentLimitSet, SteadySegmentConfig,
    SteadySegmentDetection, SteadySegmentError, SteadySegmentMode,
};
use crate::vibration_payload::{build_vibration_payload, VibrationPayload};

pub mod archive_metrics;
pub(crate) mod golden;
pub mod imported;
mod judgment;
mod long_window;
mod loudness_input;
mod overview;
mod pressure;
#[cfg(any(windows, test))]
pub(crate) mod resample;
mod spectrum_csv;
mod stft_score;
pub(crate) mod weighted_leq;
mod window;
use golden::GoldenSamples;
use judgment::{evaluate_channel, ChannelMeasurements};
pub use judgment::{CheckStatus, JudgmentCheck, JudgmentMetric, JudgmentStatus, RecordJudgment};
pub use stft_score::ScoreTrace;
pub use window::{golden_frame_options, legacy_truncated_window_frames, GoldenFrameOptions};

const MAX_ANALYSIS_SAMPLES: usize = 2_000_000;
const MAX_FFT_SIZE: usize = 65_536;
const MAX_STFT_CELLS: usize = 1_000_000;
const WAVEFORM_POINTS: usize = 512;
const FFT_POINTS: usize = 1024;
const STFT_TIME_BINS: usize = 160;
const STFT_FREQUENCY_BINS: usize = 96;
const SPL_POINTS: usize = 512;
const SPL_CHUNK_SECONDS: f64 = 0.05;
const PRESSURE_REFERENCE: f64 = 20e-6;
const MAX_CONFIGURED_WINDOW_SECONDS: u64 = 3_600;

#[derive(Debug, Clone, Copy)]
pub struct AnalysisOptions {
    pub include_display_stft: bool,
}

impl Default for AnalysisOptions {
    fn default() -> Self {
        Self {
            include_display_stft: true,
        }
    }
}

#[derive(Debug)]
pub enum AnalysisError {
    Cancelled,
    Unavailable(&'static str),
    SteadySegmentConfig(String),
    Wav(WavStreamError),
    Dsp(DspError),
    #[cfg(windows)]
    Manifest(crate::capture_manifest::ManifestError),
}

impl fmt::Display for AnalysisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("分析已取消"),
            Self::Unavailable(reason) => f.write_str(reason),
            Self::SteadySegmentConfig(reason) => write!(f, "冻结的平稳段配置无效：{reason}"),
            Self::Wav(error) => write!(f, "无法读取分析所需的 WAV：{error}"),
            Self::Dsp(error) => write!(f, "无法计算高清时频图：{error}"),
            #[cfg(windows)]
            Self::Manifest(error) => write!(f, "无法核对分析所需的录音：{error}"),
        }
    }
}

impl std::error::Error for AnalysisError {}

impl From<WavStreamError> for AnalysisError {
    fn from(error: WavStreamError) -> Self {
        Self::Wav(error)
    }
}

impl From<DspError> for AnalysisError {
    fn from(error: DspError) -> Self {
        match error {
            DspError::Cancelled => Self::Cancelled,
            error => Self::Dsp(error),
        }
    }
}

/// Calculate the frame range used by legacy judgment and golden binding.
/// The coverage check uses the exact decimal endpoint. Preserve the legacy
/// conversion to integer frame indices for accepted windows.
pub fn analysis_window_frames(
    config: &Value,
    sample_rate: u32,
    recorded_frames: u64,
) -> Result<Range<u64>, AnalysisError> {
    let (start_sec, end_sec) = analysis_window_seconds(config, sample_rate, recorded_frames)?;
    let rate = f64::from(sample_rate);
    // Clamp only a floating-point round-off at the exact end of the input.
    let start_frame = (start_sec * rate) as u64;
    let end_frame = ((end_sec * rate) as u64).min(recorded_frames);
    Ok(start_frame..end_frame)
}

#[cfg(windows)]
pub(crate) fn corrected_window_frames(config: &Value, sample_rate: u32) -> Option<u64> {
    use crate::develop_analysis_inputs::seconds_to_frame;

    let (start_sec, end_sec) = analysis_window_seconds(config, sample_rate, u64::MAX).ok()?;
    Some(seconds_to_frame(end_sec, sample_rate) - seconds_to_frame(start_sec, sample_rate))
}

fn analysis_window_seconds(
    config: &Value,
    sample_rate: u32,
    recorded_frames: u64,
) -> Result<(f64, f64), AnalysisError> {
    if sample_rate == 0 {
        return Err(AnalysisError::Unavailable("分析采样率无效"));
    }
    let duration = value_number(config.get("analysis_duration"))
        .filter(|&duration| duration > 0.0)
        .ok_or(AnalysisError::Unavailable("冻结配置缺少有效的分析时长"))?;
    let offset_ms = match config.get("analysis_window_offset_ms") {
        None | Some(Value::Null) => 0.0,
        offset => value_number(offset)
            .filter(|&offset| offset >= 0.0)
            .ok_or(AnalysisError::Unavailable("冻结配置的分析偏移无效"))?,
    };
    if !window_fits_recorded_frames(recorded_frames, sample_rate, duration, offset_ms) {
        return Err(AnalysisError::Unavailable("录音未覆盖配置的分析窗口"));
    }
    let start_sec = offset_ms / 1000.0;
    Ok((start_sec, start_sec + duration))
}

#[derive(Debug, Serialize)]
pub struct RecordAnalysis {
    pub audio_data_id: String,
    pub sample_rate: u32,
    pub start_frame: u64,
    pub end_frame: u64,
    pub channels: Vec<ChannelAnalysis>,
    pub dashboard_layout: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dashboard_channels: Vec<DashboardChannelMeta>,
    pub judgment: RecordJudgment,
}

#[derive(Debug, Serialize)]
pub struct DashboardChannelMeta {
    pub source_channel: u16,
    pub kind: &'static str,
    pub primary_vibration: bool,
    /// Captured charts use the physical ID (omit this field). Imported charts
    /// use WAV columns; a null column reserves the slot without a chart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart_channel: Option<Option<u16>>,
}

impl DashboardChannelMeta {
    fn configured(channel: u16, roles: &ChannelRoles, chart_channel: Option<Option<u16>>) -> Self {
        Self {
            source_channel: channel,
            kind: match configured_role(roles, channel) {
                ChannelRole::Sound => "acoustic",
                ChannelRole::Vibration => "vibration",
            },
            primary_vibration: roles.primary_vibration == Some(channel),
            chart_channel,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ChannelAnalysis {
    pub source_channel: u16,
    pub role: ChannelRole,
    pub calibrated: bool,
    pub waveform: Vec<WaveformPoint>,
    pub fft: Option<FrequencySeries>,
    pub stft: Option<TimeFrequencySeries>,
    pub stft_score: Option<ScoreTrace>,
    pub octave: Option<FrequencySeries>,
    pub spl_leq_db: Option<f64>,
    pub spl_min_db: Option<f64>,
    pub spl_max_db: Option<f64>,
    pub spl_trace: Option<LevelTrace>,
    pub loudness: Option<LoudnessTrace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steady_segment: Option<ChannelSteadySegmentAnalysis>,
    pub vibration: Option<VibrationPayload>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelRole {
    Sound,
    Vibration,
}

#[derive(Debug, Serialize)]
pub struct LoudnessTrace {
    pub times_sec: Vec<f64>,
    pub values: Vec<f64>,
    pub unit: &'static str,
    pub max: Option<f64>,
    pub average: Option<f64>,
    pub max_sone: Option<f64>,
    pub average_sone: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SteadySegmentStatus {
    Ok,
    Failed,
    Disabled,
}

#[derive(Debug, Clone, serde::Deserialize, Serialize)]
pub struct ChannelSteadySegmentAnalysis {
    pub enabled: bool,
    pub aggregation_mode: AggregationMode,
    pub duration_sec: f64,
    pub start_offset_min_sec: f64,
    pub start_offset_max_sec: f64,
    pub status: SteadySegmentStatus,
    pub failure_reason: Option<String>,
    pub detected_segment_count: Option<usize>,
    pub segment3: Option<SegmentMeasurement>,
    pub segment4: Option<SegmentMeasurement>,
}

#[derive(Debug, Clone, serde::Deserialize, Serialize)]
pub struct SegmentMeasurement {
    pub start_sec: f64,
    pub end_sec: f64,
    pub offset_from_onset_sec: f64,
    pub spl_min_db: Option<f64>,
    pub spl_max_db: Option<f64>,
    pub spl_leq_db: Option<f64>,
    pub loudness_min: Option<f64>,
    pub loudness_max: Option<f64>,
    pub loudness_average: Option<f64>,
    pub loudness_min_sone: Option<f64>,
    pub loudness_max_sone: Option<f64>,
    pub loudness_average_sone: Option<f64>,
    pub loudness_unit: String,
    pub spl_pass: Option<bool>,
    pub spl_average_pass: Option<bool>,
    pub loudness_pass: Option<bool>,
    pub loudness_average_pass: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spl_lower_limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spl_upper_limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_lower_limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_upper_limit: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct WaveformPoint {
    pub time_sec: f64,
    pub min: f64,
    pub max: f64,
}

#[derive(Debug, Serialize)]
pub struct FrequencySeries {
    pub frequencies_hz: Vec<f64>,
    pub levels_db: Vec<Option<f64>>,
    pub weighting: &'static str,
    pub unit: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axis_scale: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub golden_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub golden_levels_db: Option<Vec<Option<f64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lower_limits_db: Option<Vec<Option<f64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upper_limits_db: Option<Vec<Option<f64>>>,
    /// Retained in the current analysis only. The ordinary IPC result still
    /// carries the chart projection, not the full transform.
    #[serde(skip)]
    export: Option<Box<spectrum_csv::SpectrumExport>>,
}

impl ChannelAnalysis {
    pub fn spectrum_csv(
        &self,
        metric: Metric,
        visible_hz: Option<[f64; 2]>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<String, AnalysisError> {
        let series = match metric {
            Metric::Fft => &self.fft,
            Metric::Octave => &self.octave,
        };
        series
            .as_ref()
            .and_then(|series| series.export.as_deref())
            .filter(|export| {
                export.source_channel == self.source_channel && export.metric == metric
            })
            .ok_or(AnalysisError::Unavailable("当前分析没有可导出的完整频谱"))?
            .render(visible_hz, cancelled)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TimeFrequencySeries {
    pub times_sec: Vec<f64>,
    pub frequencies_hz: Vec<f64>,
    /// Frequency-major, as in `dsp::Stft`.
    pub levels_db: Vec<Vec<Option<f64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_scale_db: Option<[f64; 2]>,
}

#[derive(Debug, Serialize)]
pub struct LevelTrace {
    pub times_sec: Vec<f64>,
    pub levels_db: Vec<Option<f64>>,
}

/// Load the frozen configuration and the exact bound file under the verified
/// commit witness. Release the database snapshot before decoding samples.
#[cfg(windows)]
pub fn analyze_reserved_recording(
    database_path: &std::path::Path,
    request_id: &str,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<RecordAnalysis, AnalysisError> {
    let (manifest, wav) = open_reserved_source(database_path, request_id, &is_cancelled)?;
    let offline = OfflineSource::for_pinned(&wav, manifest.durable_frames);
    analyze_with_golden(
        wav,
        &manifest,
        &mut GoldenSamples::new(None),
        &offline,
        AnalysisOptions::default(),
        is_cancelled,
    )
}

/// A definitive verdict is available for business writes while its original,
/// digest-verified read handle is still pinned. Consuming the preview releases
/// that handle. This type does not grant permission to write a record.
#[cfg(windows)]
#[must_use]
pub struct ReservedRecordAnalysis {
    result: RecordAnalysis,
    verified: Option<VerifiedCommittedRecording>,
    _golden_wavs: Vec<crate::anchored_wav::AnchoredReadWav>,
}

/// The original committed WAV, checked for its digest and kept pinned for
/// the lifetime of this proof. The configured window is independent of DSP.
#[cfg(windows)]
#[must_use]
pub struct VerifiedCommittedRecording {
    manifest: CaptureManifest,
    configured_frames: Range<u64>,
    _wav: crate::anchored_wav::AnchoredReadWav,
}

#[cfg(windows)]
impl VerifiedCommittedRecording {
    fn verify(
        manifest: CaptureManifest,
        mut wav: crate::anchored_wav::AnchoredReadWav,
        configured_frames: Range<u64>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AnalysisError> {
        verify_judgment_wav(&manifest, &mut wav, cancelled)?;
        Ok(Self {
            manifest,
            configured_frames,
            _wav: wav,
        })
    }

    pub fn manifest(&self) -> &CaptureManifest {
        &self.manifest
    }

    pub fn configured_frames(&self) -> Range<u64> {
        self.configured_frames.clone()
    }
}

#[cfg(windows)]
pub enum CommittedAnalysis {
    Complete(ReservedRecordAnalysis),
    /// A valid recording with a configured AI task whose acoustic window
    /// was too large for the current DSP path. Carries no verdict authority.
    AcousticCapacity(VerifiedCommittedRecording),
}

#[cfg(windows)]
impl ReservedRecordAnalysis {
    pub fn result(&self) -> &RecordAnalysis {
        &self.result
    }

    pub fn verified_status(&self) -> Option<JudgmentStatus> {
        self.verified.as_ref().map(|_| self.result.judgment.status)
    }

    /// A required AI task owns the original digest-verified WAV while a local
    /// process reads it. The frozen manifest supplies the only audio path.
    pub fn ai_recording(&self) -> Option<&VerifiedCommittedRecording> {
        self.verified
            .as_ref()
            .filter(|recording| recording.manifest().judgment_ai_required == Some(true))
    }

    pub fn ai_manifest(&self) -> Option<&CaptureManifest> {
        self.ai_recording()
            .map(VerifiedCommittedRecording::manifest)
    }

    pub fn apply_ai_check(&mut self, status: CheckStatus, detail: Option<String>) {
        if self.ai_recording().is_some() {
            self.result.judgment.apply_required_ai(status, detail);
        }
    }

    pub fn into_result(self) -> RecordAnalysis {
        self.result
    }
}

/// Analyze the frozen window and, for a definite result, verify the committed
/// WAV digest through the same exclusive-read handle before authorizing a
/// caller to publish the result. This never acquires the recording lease.
#[cfg(windows)]
pub fn analyze_reserved_recording_for_judgment(
    database_path: &std::path::Path,
    request_id: &str,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<ReservedRecordAnalysis, AnalysisError> {
    analyze_reserved_with_golden(database_path, request_id, None, is_cancelled)
}

/// Analyze using the installation's managed golden reference directory.
/// The caller passes a trusted root, never one read from recording metadata.
#[cfg(windows)]
pub fn analyze_reserved_recording_for_judgment_with_golden(
    database_path: &Path,
    request_id: &str,
    managed_golden_root: &Path,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<ReservedRecordAnalysis, AnalysisError> {
    analyze_reserved_with_golden(
        database_path,
        request_id,
        Some(managed_golden_root),
        is_cancelled,
    )
}

#[cfg(windows)]
fn analyze_reserved_with_golden(
    database_path: &Path,
    request_id: &str,
    managed_golden_root: Option<&Path>,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<ReservedRecordAnalysis, AnalysisError> {
    match analyze_committed_source(
        database_path,
        request_id,
        managed_golden_root,
        CapacityPolicy::Reject,
        AnalysisOptions::default(),
        is_cancelled,
    )? {
        CommittedAnalysis::Complete(analysis) => Ok(analysis),
        CommittedAnalysis::AcousticCapacity(_) => Err(acoustic_capacity_error()),
    }
}

#[derive(Debug, Serialize)]
pub struct QuantizedStftChannelPayload {
    pub unit: String,
    pub color_scale_db: Option<[f64; 2]>,
    pub tile: crate::dsp::QuantizedStftTile,
}

/// Reopen and verify the committed WAV, then encode complete channel grids for legacy status.
/// The budget includes the serialized map keyed by physical channel, not the RPC's outer fields.
#[cfg(windows)]
pub fn compute_committed_recording_hd_stft(
    database_path: &Path,
    request_id: &str,
    max_total_reply_bytes: usize,
    cancelled: impl Fn() -> bool + Send + Sync,
) -> Result<BTreeMap<u16, QuantizedStftChannelPayload>, AnalysisError> {
    check_cancelled(&cancelled)?;
    // The SQLite progress handler requires a 'static callback. This API also
    // accepts borrowed callbacks, so check around the bounded registry read.
    let opened = open_reserved_source(database_path, request_id, &|| false);
    check_cancelled(&cancelled)?;
    let (manifest, mut wav) = opened?;
    verify_judgment_wav(&manifest, &mut wav, &cancelled)?;
    let (mut wav, window) = open_acoustic_window(wav, &manifest, &cancelled)?;
    if !supports_configured_window(&window, manifest.sample_rate) {
        return Err(acoustic_capacity_error());
    }
    let frames =
        usize::try_from(window.end - window.start).map_err(|_| acoustic_capacity_error())?;
    let rate = f64::from(manifest.sample_rate);
    let config = &manifest.config_snapshot;
    let mut dsp = DspEngine::new();
    let mut channels = Vec::with_capacity(manifest.source_channels.len());
    for (column, &source_channel) in manifest.source_channels.iter().enumerate() {
        check_cancelled(&cancelled)?;
        let settings = configured_channel(config, source_channel);
        let (size, hop) = stft_parameters(settings);
        let size = size.min(frames);
        // The display can use a shortened frame only if its geometry is valid on the wire.
        if !VALID_STFT_WIN_LENGTHS.contains(&size) || hop > size {
            continue;
        }
        let gain = mic_sensitivity(&manifest.calibration_snapshot, source_channel).unwrap_or(1.0);
        wav.seek_frame(window.start)?;
        let grid = dsp.quantized_stft_from_frames(
            frames,
            rate,
            window.start as f64 / rate,
            size,
            hop,
            |offset, frame| -> Result<(), AnalysisError> {
                let start = window.start + offset as u64;
                let read_through = wav.frames_read();
                let mut filled = read_through.saturating_sub(start) as usize;
                if filled != 0 {
                    frame.copy_within(size - filled.., 0);
                } else if read_through != start {
                    wav.seek_frame(start)?;
                }
                while filled < size {
                    let count = wav.read_channel(column as u16, &mut frame[filled..])?;
                    if count == 0 {
                        return Err(AnalysisError::Unavailable("WAV 在配置的分析窗口内提前结束"));
                    }
                    for value in &mut frame[filled..filled + count] {
                        *value *= gain;
                        if !value.is_finite() {
                            return Err(DspError::NumericalInstability.into());
                        }
                    }
                    filled += count;
                }
                Ok(())
            },
            &cancelled,
        )?;
        channels.push((source_channel, stft_color_scale(settings), grid));
    }
    loop {
        let mut encoded = BTreeMap::new();
        for (source_channel, color_scale_db, grid) in &channels {
            check_cancelled(&cancelled)?;
            encoded.insert(
                *source_channel,
                QuantizedStftChannelPayload {
                    unit: "dB".into(),
                    color_scale_db: *color_scale_db,
                    tile: grid.encode_columns(0..grid.total_cols)?,
                },
            );
        }
        let bytes = serde_json::to_vec(&encoded)
            .map_err(|_| DspError::StftEncodingFailed)?
            .len();
        check_cancelled(&cancelled)?;
        if bytes <= max_total_reply_bytes {
            return Ok(encoded);
        }
        if channels.iter().all(|(_, _, grid)| grid.total_cols == 1) {
            return Err(DspError::StftReplyTooLarge.into());
        }
        for (_, _, grid) in &mut channels {
            check_cancelled(&cancelled)?;
            grid.pool_time_columns(grid.total_cols.div_ceil(2));
        }
    }
}

/// Prepare the configured production execution. Only the explicit raw DSP
/// sample budget may leave behind a verified recording for independent AI.
#[cfg(windows)]
pub fn analyze_reserved_recording_for_execution_with_golden(
    database_path: &Path,
    request_id: &str,
    managed_golden_root: &Path,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<CommittedAnalysis, AnalysisError> {
    analyze_reserved_recording_for_execution_with_golden_options(
        database_path,
        request_id,
        managed_golden_root,
        AnalysisOptions::default(),
        is_cancelled,
    )
}

#[cfg(windows)]
pub fn analyze_reserved_recording_for_execution_with_golden_options(
    database_path: &Path,
    request_id: &str,
    managed_golden_root: &Path,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<CommittedAnalysis, AnalysisError> {
    analyze_committed_source(
        database_path,
        request_id,
        Some(managed_golden_root),
        CapacityPolicy::KeepForAi,
        options,
        is_cancelled,
    )
}

#[cfg(windows)]
enum CapacityPolicy {
    Reject,
    KeepForAi,
}

#[cfg(windows)]
fn analyze_committed_source(
    database_path: &Path,
    request_id: &str,
    managed_golden_root: Option<&Path>,
    capacity_policy: CapacityPolicy,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<CommittedAnalysis, AnalysisError> {
    let (manifest, wav) = open_reserved_source(database_path, request_id, &is_cancelled)?;
    analyze_open_committed_source(
        manifest,
        wav,
        managed_golden_root,
        capacity_policy,
        options,
        is_cancelled,
    )
}

#[cfg(windows)]
fn analyze_open_committed_source(
    manifest: CaptureManifest,
    mut wav: crate::anchored_wav::AnchoredReadWav,
    managed_golden_root: Option<&Path>,
    capacity_policy: CapacityPolicy,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<CommittedAnalysis, AnalysisError> {
    let offline = OfflineSource::for_pinned(&wav, manifest.durable_frames);
    let mut golden = GoldenSamples::new(managed_golden_root);
    let needs_ai = manifest.judgment_ai_required == Some(true);
    let has_limits = manifest.judgment_ai_required == Some(false)
        && judgment::has_supported_limit_candidate(&manifest.config_snapshot);
    if !needs_ai && !has_limits {
        let result =
            analyze_with_golden(wav, &manifest, &mut golden, &offline, options, is_cancelled)?;
        debug_assert!(!matches!(
            result.judgment.status,
            JudgmentStatus::Ok | JudgmentStatus::Ng
        ));
        return Ok(CommittedAnalysis::Complete(ReservedRecordAnalysis {
            result,
            verified: None,
            _golden_wavs: Vec::new(),
        }));
    }

    let (decoded, window) = open_acoustic_window(&mut wav, &manifest, &is_cancelled)?;
    if !supports_configured_window(&window, manifest.sample_rate) {
        if needs_ai && matches!(capacity_policy, CapacityPolicy::KeepForAi) {
            drop(decoded);
            let verified =
                VerifiedCommittedRecording::verify(manifest, wav, window, &is_cancelled)?;
            return Ok(CommittedAnalysis::AcousticCapacity(verified));
        }
        return Err(acoustic_capacity_error());
    }
    let result = analyze_decoded_acoustic_window(
        decoded,
        &manifest,
        window.clone(),
        &mut golden,
        manifest.judgment_ai_required,
        &offline,
        options,
        &is_cancelled,
    )?;
    let (verified, golden_wavs) = if needs_ai
        || matches!(
            result.judgment.status,
            JudgmentStatus::Ok | JudgmentStatus::Ng
        ) {
        let verified = VerifiedCommittedRecording::verify(manifest, wav, window, &is_cancelled)?;
        (Some(verified), golden.pinned)
    } else {
        (None, Vec::new())
    };
    Ok(CommittedAnalysis::Complete(ReservedRecordAnalysis {
        result,
        verified,
        _golden_wavs: golden_wavs,
    }))
}

#[cfg(windows)]
fn open_reserved_source(
    database_path: &std::path::Path,
    request_id: &str,
    is_cancelled: &(impl Fn() -> bool + Clone + Send + 'static),
) -> Result<(CaptureManifest, crate::anchored_wav::AnchoredReadWav), AnalysisError> {
    check_cancelled(is_cancelled)?;
    // Capture preparation canonicalizes the same configured database path.
    let database_path = database_path
        .canonicalize()
        .map_err(|_| AnalysisError::Unavailable("无法定位录音数据库"))?;
    let opened = crate::capture_manifest::ManifestStore::open_committed_recording_audio(
        &database_path,
        request_id,
        (*is_cancelled).clone(),
    );
    check_cancelled(is_cancelled)?;
    opened.map_err(AnalysisError::Manifest)
}

#[cfg(windows)]
fn verify_judgment_wav(
    manifest: &CaptureManifest,
    source: &mut (impl Read + Seek),
    cancelled: &impl Fn() -> bool,
) -> Result<(), AnalysisError> {
    use crate::capture_manifest::{verify_recorded_wav_digest_reader_cancellable, ManifestError};

    verify_recorded_wav_digest_reader_cancellable(manifest, source, cancelled).map_err(|error| {
        match error {
            ManifestError::Cancelled => AnalysisError::Cancelled,
            error => AnalysisError::Manifest(error),
        }
    })
}

/// Analyze a preserved user-stopped prefix using the original frozen acoustic
/// settings. The proof is scoped to the terminal writer and its exact files.
/// Call only after releasing capture ownership.
#[cfg(windows)]
pub fn analyze_verified_partial_recording(
    database_path: &Path,
    proof: &crate::capture_manifest::VerifiedPartialRecording,
    managed_golden_root: &Path,
    is_cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<RecordAnalysis, AnalysisError> {
    check_cancelled(&is_cancelled)?;
    let manifest = proof.manifest();
    let window = partial_analysis_window(manifest)?;
    let mut wav = open_partial_source(database_path, proof, &is_cancelled)?;
    let offline = OfflineSource::for_pinned(&wav, window.end - window.start);
    verify_judgment_wav(manifest, &mut wav, &is_cancelled)?;
    analyze_acoustic_window(
        &mut wav,
        manifest,
        &mut GoldenSamples::new(Some(managed_golden_root)),
        Some(false),
        &offline,
        AnalysisOptions::default(),
        is_cancelled,
    )
}

#[cfg(windows)]
fn partial_analysis_window(manifest: &CaptureManifest) -> Result<Range<u64>, AnalysisError> {
    if manifest.config_snapshot["allow_incomplete_recording_analysis"].as_bool() != Some(true) {
        return Err(AnalysisError::Unavailable(
            "录音时的配置未允许分析不完整录音",
        ));
    }
    let window = analysis_window_frames(
        &manifest.config_snapshot,
        manifest.sample_rate,
        manifest.durable_frames,
    )?;
    if window.is_empty() {
        return Err(AnalysisError::Unavailable("部分录音的分析窗口没有完整帧"));
    }
    Ok(window)
}

#[cfg(windows)]
fn open_partial_source(
    database_path: &Path,
    proof: &crate::capture_manifest::VerifiedPartialRecording,
    is_cancelled: &(impl Fn() -> bool + Clone + Send + 'static),
) -> Result<crate::anchored_wav::AnchoredReadWav, AnalysisError> {
    check_cancelled(is_cancelled)?;
    let database_path = database_path
        .canonicalize()
        .map_err(|_| AnalysisError::Unavailable("无法定位录音数据库"))?;
    let opened = crate::capture_manifest::ManifestStore::open_verified_partial_recording_audio(
        &database_path,
        proof,
        (*is_cancelled).clone(),
    );
    check_cancelled(is_cancelled)?;
    opened.map_err(AnalysisError::Manifest)
}

/// Analyze an already opened committed recording. The caller must keep this
/// source paired with its manifest, and run this off the capture path.
pub fn analyze_recording(
    source: impl Read + Seek,
    manifest: &CaptureManifest,
    is_cancelled: impl Fn() -> bool,
) -> Result<RecordAnalysis, AnalysisError> {
    analyze_with_golden(
        source,
        manifest,
        &mut GoldenSamples::new(None),
        &OfflineSource::default(),
        AnalysisOptions::default(),
        is_cancelled,
    )
}

fn analyze_with_golden(
    source: impl Read + Seek,
    manifest: &CaptureManifest,
    golden: &mut GoldenSamples<'_>,
    offline: &OfflineSource,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool,
) -> Result<RecordAnalysis, AnalysisError> {
    check_cancelled(&is_cancelled)?;
    if manifest.phase != ManifestPhase::MetadataCommitted || !manifest.audio_complete {
        return Err(AnalysisError::Unavailable("录音尚未完整入库"));
    }
    analyze_acoustic_window(
        source,
        manifest,
        golden,
        manifest.judgment_ai_required,
        offline,
        options,
        is_cancelled,
    )
}

fn analyze_acoustic_window(
    source: impl Read + Seek,
    manifest: &CaptureManifest,
    golden: &mut GoldenSamples<'_>,
    ai_required: Option<bool>,
    offline: &OfflineSource,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool,
) -> Result<RecordAnalysis, AnalysisError> {
    let (wav, window) = open_acoustic_window(source, manifest, &is_cancelled)?;
    if !supports_configured_window(&window, manifest.sample_rate) {
        return Err(acoustic_capacity_error());
    }
    analyze_decoded_acoustic_window(
        wav,
        manifest,
        window,
        golden,
        ai_required,
        offline,
        options,
        is_cancelled,
    )
}

fn open_acoustic_window<R: Read + Seek>(
    source: R,
    manifest: &CaptureManifest,
    cancelled: &impl Fn() -> bool,
) -> Result<(WavStream<R>, Range<u64>), AnalysisError> {
    check_cancelled(cancelled)?;
    let sample_rate = manifest.sample_rate;
    let channel_count = manifest.source_channels.len();
    let wav = WavStream::open(source)?;
    let info = wav.info();
    if usize::from(info.channels) != channel_count
        || info.sample_rate != sample_rate
        || info.frames != manifest.durable_frames
    {
        return Err(AnalysisError::Unavailable(
            "WAV 与录音清单的帧数或通道不一致",
        ));
    }
    verify_manifest_channels(manifest)?;
    let window = analysis_window_frames(&manifest.config_snapshot, sample_rate, info.frames)?;
    if window.is_empty() {
        return Err(acoustic_capacity_error());
    }
    Ok((wav, window))
}

fn verify_manifest_channels(manifest: &CaptureManifest) -> Result<(), AnalysisError> {
    let channels = &manifest.source_channels;
    if !(1..=MAX_SELECTED_CHANNELS).contains(&channels.len())
        || !manifest.config_snapshot["selected_channels"].as_array().is_some_and(|selected| {
            selected.iter().map(Value::as_u64)
                .eq(channels.iter().map(|&index| Some(u64::from(index))))
        })
    {
        return Err(AnalysisError::Unavailable("冻结配置的物理通道与 WAV 列不一致"));
    }
    frozen_roles(&manifest.config_snapshot, channels)?;
    Ok(())
}

fn supports_configured_window(window: &Range<u64>, sample_rate: u32) -> bool {
    window.end - window.start <= u64::from(sample_rate) * MAX_CONFIGURED_WINDOW_SECONDS
}

fn acoustic_capacity_error() -> AnalysisError {
    AnalysisError::Unavailable("分析窗口为空或超出处理容量")
}

fn analyze_decoded_acoustic_window(
    wav: WavStream<impl Read + Seek>,
    manifest: &CaptureManifest,
    window: Range<u64>,
    golden: &mut GoldenSamples<'_>,
    ai_required: Option<bool>,
    offline: &OfflineSource,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool,
) -> Result<RecordAnalysis, AnalysisError> {
    analyze_acoustic_facts(
        wav,
        AcousticFacts {
            audio_id: &manifest.audio_data_id,
            sample_rate: manifest.sample_rate,
            source_channels: &manifest.source_channels,
            config: &manifest.config_snapshot,
            calibration: &manifest.calibration_snapshot,
        },
        window,
        golden,
        ai_required,
        offline,
        options,
        is_cancelled,
    )
}

/// Facts frozen independently of the storage system's recording identity.
pub struct AcousticFacts<'a> {
    pub audio_id: &'a str,
    pub sample_rate: u32,
    /// Physical channel IDs in WAV-column order.
    pub source_channels: &'a [u16],
    pub config: &'a Value,
    pub calibration: &'a Value,
}

pub(crate) fn analyze_develop_pcm(
    wav: WavStream<impl Read + Seek>,
    facts: AcousticFacts<'_>,
    window: Range<u64>,
    ai_required: bool,
    is_cancelled: impl Fn() -> bool + Sync,
) -> Result<RecordAnalysis, AnalysisError> {
    analyze_develop_pcm_options(
        wav,
        facts,
        window,
        ai_required,
        AnalysisOptions::default(),
        is_cancelled,
    )
}

pub fn analyze_develop_pcm_options(
    wav: WavStream<impl Read + Seek>,
    facts: AcousticFacts<'_>,
    window: Range<u64>,
    ai_required: bool,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool + Sync,
) -> Result<RecordAnalysis, AnalysisError> {
    validate_develop_window(wav.info(), &facts, &window)?;
    analyze_acoustic_facts_inner(
        wav,
        facts,
        window,
        &mut GoldenSamples::new(None),
        Some(ai_required),
        &OfflineSource::default(),
        options,
        &is_cancelled,
        Some(&is_cancelled),
    )
}

/// The pinned references must have been frozen before capture and bound to
/// this run's trustworthy evidence. Reopening current paths alone does not
/// prove they were the same at capture time.
#[cfg(windows)]
pub(crate) fn analyze_develop_pcm_with_goldens(
    wav: WavStream<impl Read + Seek>,
    facts: AcousticFacts<'_>,
    window: Range<u64>,
    ai_required: bool,
    goldens: &mut crate::develop_goldens::DevelopGoldens,
    is_cancelled: impl Fn() -> bool + Sync,
) -> Result<RecordAnalysis, AnalysisError> {
    analyze_develop_pcm_with_goldens_options(
        wav,
        facts,
        window,
        ai_required,
        goldens,
        AnalysisOptions::default(),
        is_cancelled,
    )
}

#[cfg(windows)]
pub fn analyze_develop_pcm_with_goldens_options(
    wav: WavStream<impl Read + Seek>,
    facts: AcousticFacts<'_>,
    window: Range<u64>,
    ai_required: bool,
    goldens: &mut crate::develop_goldens::DevelopGoldens,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool + Sync,
) -> Result<RecordAnalysis, AnalysisError> {
    validate_develop_window(wav.info(), &facts, &window)?;
    goldens.validate_context(
        facts.config,
        facts.source_channels,
        facts.sample_rate,
        window.end - window.start,
    )?;
    analyze_acoustic_facts_inner(
        wav,
        facts,
        window,
        &mut GoldenSamples::new_develop(goldens),
        Some(ai_required),
        &OfflineSource::default(),
        options,
        &is_cancelled,
        Some(&is_cancelled),
    )
}

fn validate_develop_window(
    info: WavInfo,
    facts: &AcousticFacts<'_>,
    window: &Range<u64>,
) -> Result<(), AnalysisError> {
    if usize::from(info.channels) != facts.source_channels.len()
        || info.sample_rate != facts.sample_rate
    {
        return Err(AnalysisError::Unavailable(
            "WAV 的采样率或通道与冻结配置不一致",
        ));
    }
    if window.is_empty()
        || window.end > info.frames
        || !supports_configured_window(window, facts.sample_rate)
    {
        return Err(acoustic_capacity_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn validate_develop_golden_binding<'a>(
    channel: &'a Value,
    config: &Value,
    sample_rate: u32,
    window_frames: u64,
) -> Result<(&'a Path, usize), AnalysisError> {
    let lengths = GoldenFrameOptions::for_window(config, sample_rate, window_frames)?;
    golden::verify_binding(
        channel,
        config.get("input_device_samplerate"),
        sample_rate,
        lengths,
    )
}

#[cfg(windows)]
pub(crate) fn develop_golden_mode(value: Option<&Value>) -> GoldenMode {
    golden::mode(value)
}

fn analyze_acoustic_facts(
    wav: WavStream<impl Read + Seek>,
    facts: AcousticFacts<'_>,
    window: Range<u64>,
    golden: &mut GoldenSamples<'_>,
    ai_required: Option<bool>,
    offline: &OfflineSource,
    options: AnalysisOptions,
    is_cancelled: impl Fn() -> bool,
) -> Result<RecordAnalysis, AnalysisError> {
    analyze_acoustic_facts_inner(
        wav,
        facts,
        window,
        golden,
        ai_required,
        offline,
        options,
        &is_cancelled,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn analyze_acoustic_facts_inner(
    mut wav: WavStream<impl Read + Seek>,
    facts: AcousticFacts<'_>,
    window: Range<u64>,
    golden: &mut GoldenSamples<'_>,
    ai_required: Option<bool>,
    offline: &OfflineSource,
    options: AnalysisOptions,
    is_cancelled: &impl Fn() -> bool,
    sync_cancelled: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<RecordAnalysis, AnalysisError> {
    let AcousticFacts {
        audio_id,
        sample_rate,
        source_channels,
        config,
        calibration,
    } = facts;
    let channel_count = source_channels.len();
    let invalid_selection = AnalysisError::Unavailable("冻结配置的物理通道与 WAV 列不一致");
    let selected = parse_raw_selected_channels(config.get("selected_channels"))
        .map_err(AnalysisError::Unavailable)?
        .ok_or(invalid_selection)?;
    if !(1..=MAX_SELECTED_CHANNELS).contains(&channel_count)
        || selected.len() != channel_count
        || !source_channels.iter().all(|channel| selected.contains(channel))
    {
        return Err(AnalysisError::Unavailable("冻结配置的物理通道与 WAV 列不一致"));
    }
    let roles = frozen_roles(config, source_channels)?;
    let frames = window.end - window.start;
    let offline = offline.for_window(frames);
    let is_cancelled = || is_cancelled() || offline.is_some_and(OfflineSource::interrupted);
    let buffered = frames <= (MAX_ANALYSIS_SAMPLES / channel_count) as u64;
    let plot_reduction = channel_count.div_ceil(16);
    let mut loudness_budget = loudness_input::ScanBudget::new();
    let shared_octave_bank = OctaveFilterBank::new(f64::from(sample_rate));
    let mut channels = Vec::with_capacity(channel_count);
    let mut checks = Vec::new();
    let can_parallel = buffered
        && offline.is_none()
        && sync_cancelled.is_some()
        && channel_count == usize::from(wav.info().channels)
        && window.end <= (MAX_ANALYSIS_SAMPLES / channel_count) as u64;
    if let (true, Some(sync_check)) = (can_parallel, sync_cancelled) {
        let prefixes = read_interleaved_prefix(&mut wav, channel_count, window.end, &is_cancelled)?;
        let wav_info = wav.info();
        let start_idx = window.start as usize;
        let end_idx = window.end as usize;
        let mut prepared = Vec::with_capacity(channel_count);
        for (column, &index) in source_channels.iter().enumerate() {
            check_cancelled(&is_cancelled)?;
            let context = ChannelContext {
                index,
                sample_rate,
                role: configured_role(&roles, index),
                settings: configured_channel(config, index),
                sensitivity: mic_sensitivity(calibration, index),
                warn_missing_calibration: true,
                plot_reduction,
            };
            let selection = SegmentSelection::buffered(
                &context,
                &prefixes[column][start_idx..end_idx],
                window.start,
                &is_cancelled,
            )?;
            let loudness_plan = loudness_budget.prepare_slice(
                wav_info,
                &context,
                window.clone(),
                &selection,
                &is_cancelled,
            );
            let preloaded_golden = if golden_requested(context.settings) {
                let settings = context.settings.unwrap();
                let count = usize::try_from(frames)
                    .map_err(|_| AnalysisError::Unavailable("黄金样本窗口长度超出范围"));
                Some(count.and_then(|count| {
                    golden.load(settings, config, sample_rate, count, &is_cancelled)
                }))
            } else {
                None
            };
            prepared.push((column, context, selection, loudness_plan, preloaded_golden));
        }
        let abort = std::sync::atomic::AtomicBool::new(false);
        let octave_ref = shared_octave_bank.as_ref();
        let results: Vec<Result<(ChannelAnalysis, Vec<JudgmentCheck>), AnalysisError>> =
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(prepared.len());
                for (column, context, selection, loudness_plan, preloaded_golden) in prepared {
                    let prefix = prefixes[column].as_slice();
                    let window_samples = &prefix[start_idx..end_idx];
                    let abort_ref = &abort;
                    handles.push(scope.spawn(move || {
                        crate::audio_output::lower_compute_thread_priority();
                        let check = || {
                            abort_ref.load(std::sync::atomic::Ordering::Relaxed) || sync_check()
                        };
                        let (measured_res, loudness_res) = std::thread::scope(|inner| {
                            let loudness_handle = inner.spawn(|| {
                                crate::audio_output::lower_compute_thread_priority();
                                match loudness_plan {
                                    Ok(Some(plan)) => plan.measure(prefix, &check).map(Some),
                                    Ok(None) => Ok(None),
                                    Err(error) => Err(error),
                                }
                            });
                            let mut dsp = DspEngine::new();
                            let measured = analyze_channel_dsp(
                                &mut dsp,
                                &context,
                                window_samples,
                                window.start,
                                selection,
                                None,
                                octave_ref,
                                options.include_display_stft,
                                &check,
                                Some(&check),
                            );
                            let loudness = loudness_handle.join().unwrap_or(Err(
                                AnalysisError::Unavailable("响度分析线程异常退出"),
                            ));
                            (measured.map(|m| (dsp, m)), loudness)
                        });
                        let result = (|| {
                            let (mut dsp, measured) = measured_res?;
                            let mut preloaded = preloaded_golden;
                            finish_channel(
                                &mut dsp,
                                context,
                                measured,
                                octave_ref.ok(),
                                loudness_res,
                                |_| {
                                    preloaded.take().unwrap_or(Err(AnalysisError::Unavailable(
                                        "黄金样本未预加载",
                                    )))
                                },
                                &check,
                            )
                        })();
                        if result.is_err() {
                            abort_ref.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        result
                    }));
                }
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or(Err(AnalysisError::Unavailable("声学分析线程异常退出")))
                    })
                    .collect()
            });
        for item in results {
            let (channel, channel_checks) = item?;
            channels.push(channel);
            checks.extend(channel_checks);
        }
    } else {
        let mut dsp = DspEngine::new();
        for (column, &index) in source_channels.iter().enumerate() {
            check_cancelled(&is_cancelled)?;
            let context = ChannelContext {
                index,
                sample_rate,
                role: configured_role(&roles, index),
                settings: configured_channel(config, index),
                sensitivity: mic_sensitivity(calibration, index),
                warn_missing_calibration: true,
                plot_reduction,
            };
            let column = column as u16;
            let load_reference = |settings: &Value| {
                let count = usize::try_from(frames)
                    .map_err(|_| AnalysisError::Unavailable("黄金样本窗口长度超出范围"))?;
                golden.load(settings, config, sample_rate, count, &is_cancelled)
            };
            let (channel, channel_checks) = if buffered {
                let samples = read_mono_window(&mut wav, column, window.clone(), &is_cancelled)?;
                let selection =
                    SegmentSelection::buffered(&context, &samples, window.start, &is_cancelled)?;
                let loudness = loudness_budget.read(
                    &mut wav,
                    column,
                    &context,
                    window.clone(),
                    &selection,
                    &is_cancelled,
                );
                analyze_channel_with_bank(
                    &mut dsp,
                    context,
                    &samples,
                    window.start,
                    selection,
                    offline.map(|source| (source, wav.info(), column)),
                    loudness,
                    load_reference,
                    shared_octave_bank.as_ref(),
                    options.include_display_stft,
                    &is_cancelled,
                    sync_cancelled,
                )?
            } else {
                long_window::analyze(
                    &mut wav,
                    &mut dsp,
                    (column, window.clone(), offline),
                    context,
                    &mut loudness_budget,
                    load_reference,
                    options.include_display_stft,
                    &is_cancelled,
                )?
            };
            channels.push(channel);
            checks.extend(channel_checks);
        }
    }
    check_cancelled(&is_cancelled)?;
    Ok(RecordAnalysis {
        audio_data_id: audio_id.to_owned(),
        sample_rate,
        start_frame: window.start,
        end_frame: window.end,
        channels,
        dashboard_layout: crate::dashboard_layout::layout_for_presentation(
            &config["result_dashboard_layout"],
        ),
        dashboard_channels: selected.into_iter()
            .map(|index| DashboardChannelMeta::configured(index, &roles, None))
            .collect(),
        judgment: RecordJudgment::finish(checks, ai_required),
    })
}

fn golden_requested(settings: Option<&Value>) -> bool {
    let Some(settings) = settings else {
        return false;
    };
    let fft_mode = golden::mode(settings.get("fft_golden_mode"));
    let octave_mode = golden::mode(settings.get("oct_golden_mode"));
    let fft_overlay = settings
        .get("fft_show_golden_overlay")
        .and_then(Value::as_bool)
        == Some(true);
    let octave_overlay = settings
        .get("oct_show_golden_overlay")
        .and_then(Value::as_bool)
        == Some(true);
    fft_mode != GoldenMode::Off || fft_overlay || octave_mode != GoldenMode::Off || octave_overlay
}

fn read_interleaved_prefix(
    wav: &mut WavStream<impl Read + Seek>,
    channel_count: usize,
    end_frame: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<Vec<f64>>, AnalysisError> {
    let total_frames = usize::try_from(end_frame)
        .map_err(|_| AnalysisError::Unavailable("无法为分析窗口分配内存"))?;
    let mut prefixes = Vec::with_capacity(channel_count);
    for _ in 0..channel_count {
        let mut lane = Vec::new();
        lane.try_reserve_exact(total_frames)
            .map_err(|_| AnalysisError::Unavailable("无法为分析窗口分配内存"))?;
        prefixes.push(lane);
    }
    let chunk_frames = 4096usize;
    let mut interleaved = vec![0.0f64; chunk_frames * channel_count];
    wav.seek_frame(0)?;
    let mut frames_read = 0usize;
    while frames_read < total_frames {
        check_cancelled(cancelled)?;
        let wanted = (total_frames - frames_read).min(chunk_frames);
        let got = wav.read_frames(&mut interleaved[..wanted * channel_count])?;
        if got == 0 {
            return Err(AnalysisError::Unavailable("WAV 在配置的分析窗口内提前结束"));
        }
        for frame in interleaved[..got * channel_count].chunks_exact(channel_count) {
            for (lane, &sample) in prefixes.iter_mut().zip(frame) {
                lane.push(sample);
            }
        }
        frames_read += got;
    }
    Ok(prefixes)
}

fn read_mono_window(
    wav: &mut WavStream<impl Read + Seek>,
    column: u16,
    window: Range<u64>,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<f64>, AnalysisError> {
    let frames = (window.end - window.start) as usize;
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(frames)
        .map_err(|_| AnalysisError::Unavailable("无法为分析窗口分配内存"))?;
    let mut buffer = [0.0; 4096];
    wav.seek_frame(window.start)?;
    while samples.len() < frames {
        check_cancelled(cancelled)?;
        let wanted = (frames - samples.len()).min(buffer.len());
        let read = wav.read_channel(column, &mut buffer[..wanted])?;
        if read == 0 {
            return Err(AnalysisError::Unavailable("WAV 在配置的分析窗口内提前结束"));
        }
        samples.extend_from_slice(&buffer[..read]);
    }
    Ok(samples)
}

fn check_cancelled(is_cancelled: &impl Fn() -> bool) -> Result<(), AnalysisError> {
    if is_cancelled() {
        Err(AnalysisError::Cancelled)
    } else {
        Ok(())
    }
}

pub(crate) fn value_number(value: Option<&Value>) -> Option<f64> {
    float_value(value?)
        .ok()
        .flatten()
        .filter(|value| value.is_finite())
}

fn fft_weighting(value: Option<&Value>) -> &'static str {
    let value = value.and_then(Value::as_str).unwrap_or_default();
    match value.trim().to_ascii_uppercase().as_str() {
        "A" => "A",
        "C" => "C",
        _ => "Z",
    }
}

fn acoustic_weighting(value: Option<&Value>) -> &'static str {
    match value.map(Value::as_str) {
        None | Some(Some("A")) => "A",
        Some(Some("C")) => "C",
        // The legacy SPL and octave implementations match A/C literally.
        _ => "Z",
    }
}

fn fft_size(config: Option<&Value>, key: &str, default: usize) -> Option<usize> {
    match config.and_then(|cfg| cfg.get(key)) {
        None | Some(Value::Null) => Some(default),
        Some(value) => usize::try_from(value.as_u64()?)
            .ok()
            .filter(|size| (1..=MAX_FFT_SIZE).contains(size)),
    }
}

fn stft_parameters(config: Option<&Value>) -> (usize, usize) {
    config
        .and_then(Value::as_object)
        .map(resolve_stft_win_hop)
        .unwrap_or((DEFAULT_STFT_WIN_LENGTH, DEFAULT_STFT_WIN_LENGTH / 2))
}

pub fn stft_color_scale(settings: Option<&Value>) -> Option<[f64; 2]> {
    let settings = settings?;
    if settings["stft_color_scale_enabled"].as_bool() != Some(true) {
        return None;
    }
    let low = value_number(settings.get("stft_color_scale_min_db"))?;
    let high = value_number(settings.get("stft_color_scale_max_db"))?;
    (low < high && (high - low).is_finite()).then_some([low, high])
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

struct ChannelContext<'a> {
    index: u16,
    sample_rate: u32,
    role: ChannelRole,
    settings: Option<&'a Value>,
    sensitivity: Option<f64>,
    warn_missing_calibration: bool,
    plot_reduction: usize,
}

#[derive(Default)]
enum SegmentSelection {
    #[default]
    Legacy,
    Disabled(SteadySegmentConfig, LoudnessUnit),
    Enabled(
        SteadySegmentConfig,
        Result<SteadySegmentDetection, SteadySegmentError>,
        LoudnessUnit,
    ),
}

impl SegmentSelection {
    fn detect(
        context: &ChannelContext<'_>,
        detect: impl FnOnce(
            &SteadySegmentConfig,
        )
            -> Result<Result<SteadySegmentDetection, SteadySegmentError>, AnalysisError>,
    ) -> Result<Self, AnalysisError> {
        if context.role != ChannelRole::Sound {
            return Ok(Self::Legacy);
        }
        match context
            .settings
            .map(steady_segment::resolve_config_and_unit)
            .transpose()
            .map_err(AnalysisError::SteadySegmentConfig)?
            .flatten()
        {
            Some((config, unit)) if !config.enabled => Ok(Self::Disabled(config, unit)),
            Some((config, unit)) if context.sensitivity.is_some() => {
                let detection = detect(&config)?;
                Ok(Self::Enabled(config, detection, unit))
            }
            _ => Ok(Self::Legacy),
        }
    }

    fn loudness_unit(&self, settings: Option<&Value>) -> Option<LoudnessUnit> {
        match self {
            Self::Disabled(_, unit) | Self::Enabled(_, _, unit) => Some(*unit),
            Self::Legacy => steady_segment::channel_loudness_unit(
                settings.and_then(|settings| settings.get("loudness_unit")),
            )
            .ok(),
        }
    }

    fn buffered(
        context: &ChannelContext<'_>,
        samples: &[f64],
        start: u64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AnalysisError> {
        Self::detect(context, |config| {
            check_cancelled(cancelled)?;
            let detection = steady_segment::detect_in_samples(samples, context.sample_rate, config)
                .map(|mut detection| {
                    let rate = f64::from(context.sample_rate);
                    for segment in [&mut detection.segment3, &mut detection.segment4] {
                        segment.start_sec =
                            (start + segment.start_frame_in_window as u64) as f64 / rate;
                        segment.end_sec =
                            (start + segment.end_frame_in_window as u64) as f64 / rate;
                    }
                    detection
                });
            check_cancelled(cancelled)?;
            Ok(detection)
        })
    }

    fn ranges(&self) -> Option<[Range<usize>; 2]> {
        let Self::Enabled(_, Ok(detection), _) = self else {
            return None;
        };
        Some(
            [&detection.segment3, &detection.segment4]
                .map(|segment| segment.start_frame_in_window..segment.end_frame_in_window),
        )
    }

    fn full_window(&self) -> bool {
        !matches!(self, Self::Enabled(..))
    }
}

/// Candidate only: this never grants verdict authority or bypasses WAV verification.
#[cfg(windows)]
pub fn has_steady_segment_candidate(config: &Value) -> bool {
    let Ok(roles) = parse_config_channel_roles(config) else { return false; };
    config["selected_channels"]
        .as_array()
        .is_some_and(|channels| {
            channels.iter().any(|value| {
                value
                    .as_u64()
                    .and_then(|index| u16::try_from(index).ok())
                    .is_some_and(|index| {
                        configured_role(&roles, index) == ChannelRole::Sound
                            && configured_channel(config, index).is_some_and(|settings| {
                                matches!(
                                    steady_segment::resolve_mode(settings),
                                    Ok(SteadySegmentMode::Enabled(_))
                                )
                            })
                    })
            })
        })
}

#[derive(Default)]
struct SteadySpl {
    leq: [Option<f64>; 2],
    extrema: [Option<[f64; 2]>; 2],
}

impl SteadySpl {
    fn observe(&mut self, ranges: &Option<[Range<usize>; 2]>, frame: u64, level: f64) {
        if let Some(ranges) = ranges {
            for (bounds, extrema) in ranges.iter().zip(&mut self.extrema) {
                if (bounds.start as u64..=bounds.end as u64).contains(&frame) {
                    *extrema = Some(
                        extrema.map_or([level; 2], |[low, high]| [low.min(level), high.max(level)]),
                    );
                }
            }
        }
    }

    fn headline(&self, selection: &SegmentSelection) -> (Option<f64>, Option<[f64; 2]>) {
        let SegmentSelection::Enabled(config, Ok(detection), _) = selection else {
            return (None, None);
        };
        let counts = [&detection.segment3, &detection.segment4]
            .map(|window| window.end_frame_in_window - window.start_frame_in_window);
        let leq = self.leq[0].zip(self.leq[1]).and_then(|(a, b)| {
            steady_segment::aggregate_leq(config.aggregation_mode, [a, b], counts)
        });
        let extrema = self.extrema[0]
            .zip(self.extrema[1])
            .map(|([a, b], [c, d])| [a.min(c), b.max(d)]);
        (leq, extrema)
    }
}

#[derive(Default)]
struct MeasuredChannel {
    waveform: Vec<WaveformPoint>,
    fft: Option<Spectrum>,
    stft: Option<TimeFrequencySeries>,
    octave: Option<Spectrum>,
    spl_average: Option<f64>,
    spl_trace: Option<MeasuredPressureTrace>,
    selection: SegmentSelection,
    steady_spl: SteadySpl,
    vibration: Option<VibrationPayload>,
    warnings: Vec<String>,
}

struct MeasuredPressureTrace {
    /// Judgment uses both extrema, including negative infinity for silence.
    extrema: [f64; 2],
    plot: LevelTrace,
}

fn frozen_roles(config: &Value, selected: &[u16]) -> Result<ChannelRoles, AnalysisError> {
    let roles = parse_config_channel_roles(config).map_err(AnalysisError::Unavailable)?;
    validate_frozen_channel_roles(selected, &roles).map_err(AnalysisError::Unavailable)?;
    Ok(roles)
}

fn configured_role(roles: &ChannelRoles, index: u16) -> ChannelRole {
    if roles.vibration_channels.contains(&index) {
        ChannelRole::Vibration
    } else {
        ChannelRole::Sound
    }
}

fn configured_channel(config: &Value, index: u16) -> Option<&Value> {
    config["channels"].as_array().and_then(|channels| {
        channels
            .iter()
            .find(|channel| channel["channel_index"].as_u64() == Some(u64::from(index)))
    })
}

fn mic_sensitivity(calibration: &Value, index: u16) -> Option<f64> {
    let calibration_key = format!("In{}", u32::from(index) + 1);
    value_number(
        calibration
            .get(calibration_key)
            .and_then(|entry| entry.get("deviation_value")),
    )
    .filter(|&value| value != 0.0)
}

fn analyze_channel(
    dsp: &mut DspEngine,
    context: ChannelContext<'_>,
    samples: &[f64],
    start_frame: u64,
    selection: SegmentSelection,
    offline: Option<(&OfflineSource, WavInfo, u16)>,
    loudness: Result<Option<loudness_input::Measurement>, AnalysisError>,
    load_reference: impl FnOnce(&Value) -> Result<Vec<f64>, AnalysisError>,
    include_display_stft: bool,
    is_cancelled: &impl Fn() -> bool,
) -> Result<(ChannelAnalysis, Vec<JudgmentCheck>), AnalysisError> {
    let octave_bank = OctaveFilterBank::new(f64::from(context.sample_rate));
    analyze_channel_with_bank(
        dsp,
        context,
        samples,
        start_frame,
        selection,
        offline,
        loudness,
        load_reference,
        octave_bank.as_ref(),
        include_display_stft,
        is_cancelled,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn analyze_channel_with_bank(
    dsp: &mut DspEngine,
    context: ChannelContext<'_>,
    samples: &[f64],
    start_frame: u64,
    selection: SegmentSelection,
    offline: Option<(&OfflineSource, WavInfo, u16)>,
    loudness: Result<Option<loudness_input::Measurement>, AnalysisError>,
    load_reference: impl FnOnce(&Value) -> Result<Vec<f64>, AnalysisError>,
    octave_bank: Result<&OctaveFilterBank, &DspError>,
    include_display_stft: bool,
    is_cancelled: &impl Fn() -> bool,
    sync_cancelled: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<(ChannelAnalysis, Vec<JudgmentCheck>), AnalysisError> {
    let measured = analyze_channel_dsp(
        dsp,
        &context,
        samples,
        start_frame,
        selection,
        offline,
        octave_bank,
        include_display_stft,
        is_cancelled,
        sync_cancelled,
    )?;
    finish_channel(
        dsp,
        context,
        measured,
        octave_bank.ok(),
        loudness,
        load_reference,
        is_cancelled,
    )
}

#[allow(clippy::too_many_arguments)]
fn analyze_channel_dsp(
    dsp: &mut DspEngine,
    context: &ChannelContext<'_>,
    samples: &[f64],
    start_frame: u64,
    selection: SegmentSelection,
    offline: Option<(&OfflineSource, WavInfo, u16)>,
    octave_bank: Result<&OctaveFilterBank, &DspError>,
    include_display_stft: bool,
    is_cancelled: &impl Fn() -> bool,
    sync_cancelled: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<MeasuredChannel, AnalysisError> {
    let config = context.settings;
    let sensitivity = context.sensitivity;
    let field = |key| config.and_then(|config| config.get(key));
    let calibrated = sensitivity.is_some();
    let rate = f64::from(context.sample_rate);
    let waveform = waveform(
        samples,
        rate,
        start_frame,
        WAVEFORM_POINTS / context.plot_reduction,
    );
    let converted = if calibrated {
        Some(
            apply_mic_calibration(samples, sensitivity)
                .map_err(|_| AnalysisError::Unavailable("校准后的样本无法计算"))?,
        )
    } else {
        None
    };
    let samples = converted.as_deref().unwrap_or(samples);
    let lane = offline.map(|(source, info, column)| {
        (
            source,
            OfflineLane {
                info,
                frames: start_frame..start_frame + samples.len() as u64,
                column,
                source_channel: context.index,
                gain: sensitivity.unwrap_or(1.0),
            },
        )
    });
    let lane = lane.as_ref().map(|(source, lane)| (*source, lane));
    let start_sec = start_frame as f64 / rate;
    let mut warnings = Vec::new();
    let fft_weighting = fft_weighting(field("fft_weighting"));
    let fft_nfft = fft_size(config, "fft_nfft", 4096);
    let fft = match fft_nfft {
        Some(size) => {
            match fft_cancellable(dsp, samples, rate, size, fft_weighting, is_cancelled) {
                Ok(spectrum) => Some(spectrum),
                Err(DspError::Cancelled) => return Err(AnalysisError::Cancelled),
                Err(error) => {
                    warnings.push(format!("频谱未分析：{error}"));
                    None
                }
            }
        }
        None => {
            warnings.push("FFT 点数无效或超过处理容量".into());
            None
        }
    };
    check_cancelled(is_cancelled)?;
    let stft = if include_display_stft {
        let (size, hop) = stft_parameters(config);
        // The legacy display still shows one shortened frame on brief clips.
        let size = size.min(samples.len());
        if stft_fits(samples.len(), size, hop) {
            match dsp.stft_with_hop_cancellable(samples, rate, size, hop, is_cancelled) {
                Ok(stft) => Some(time_frequency_series(
                    stft,
                    start_sec,
                    STFT_TIME_BINS / context.plot_reduction,
                    stft_color_scale(config),
                )),
                Err(DspError::Cancelled) => return Err(AnalysisError::Cancelled),
                Err(error) => {
                    warnings.push(format!("时频图未分析：{error}"));
                    None
                }
            }
        } else {
            warnings.push("时频图参数无效或超过处理容量".into());
            None
        }
    } else {
        None
    };
    check_cancelled(is_cancelled)?;
    let oct_weighting = acoustic_weighting(field("oct_weighting"));
    let octave = match octave_bank.map_err(Clone::clone).and_then(|bank| {
        if let Some(sync_check) = sync_cancelled {
            bank.compute_cancellable_sync(samples, oct_weighting, &sync_check)
        } else {
            bank.compute_cancellable(samples, oct_weighting, is_cancelled)
        }
    }) {
        Ok(spectrum) if !spectrum.frequencies.is_empty() => Some(spectrum),
        Ok(_) => {
            warnings.push("当前采样率无法计算倍频程".into());
            None
        }
        Err(DspError::Cancelled) => return Err(AnalysisError::Cancelled),
        Err(error) => {
            warnings.push(format!("倍频程未分析：{error}"));
            None
        }
    };
    let mut steady_spl = SteadySpl::default();
    let (spl_average, spl_trace) = if calibrated && context.role == ChannelRole::Sound {
        sound_pressure(
            samples,
            rate,
            config,
            lane,
            &selection,
            &mut steady_spl,
            &mut warnings,
            is_cancelled,
        )?
    } else {
        (None, None)
    };
    let spl_trace = spl_trace.and_then(|(times, levels)| {
        project_pressure_trace(
            times,
            levels,
            start_sec,
            SPL_POINTS / context.plot_reduction,
        )
    });
    let vibration = if context.role == ChannelRole::Vibration {
        if let Some(source) = lane {
            long_window::buffered_vibration(samples, context, source, &mut warnings, is_cancelled)?
        } else {
            match build_vibration_payload(i64::from(context.index), samples, rate, sensitivity) {
                Ok(Some(mut payload)) => {
                    offset_vibration_times(&mut payload, start_sec);
                    Some(payload)
                }
                Ok(None) => None,
                Err(error) => {
                    warnings.push(format!("振动未分析：{error}"));
                    None
                }
            }
        }
    } else {
        None
    };
    Ok(MeasuredChannel {
        waveform,
        fft,
        stft,
        octave,
        spl_average,
        spl_trace,
        selection,
        steady_spl,
        vibration,
        warnings,
    })
}

fn fft_cancellable(
    dsp: &mut DspEngine,
    samples: &[f64],
    rate: f64,
    size: usize,
    weighting: &str,
    cancelled: &impl Fn() -> bool,
) -> Result<Spectrum, DspError> {
    let mut fft = dsp.fft_accumulator(samples.len() as u64, rate, size, weighting)?;
    fft.extend(samples, cancelled)?;
    fft.finish(cancelled)
}

fn pressure_extrema(levels: &[f64]) -> Option<[f64; 2]> {
    let (&first, tail) = levels.split_first()?;
    if levels
        .iter()
        .any(|&level| !level.is_finite() && level != f64::NEG_INFINITY)
    {
        return Some([f64::NAN; 2]);
    }
    Some(tail.iter().fold([first; 2], |[low, high], &level| {
        [low.min(level), high.max(level)]
    }))
}

fn project_pressure_trace(
    mut times: Vec<f64>,
    levels: Vec<f64>,
    start_sec: f64,
    points: usize,
) -> Option<MeasuredPressureTrace> {
    let extrema = pressure_extrema(&levels)?;
    times.iter_mut().for_each(|time| *time += start_sec);
    let (times_sec, levels_db) = peak_buckets(&times, &levels, points, 0.0);
    Some(MeasuredPressureTrace {
        extrema,
        plot: LevelTrace {
            times_sec,
            levels_db,
        },
    })
}

fn offset_vibration_times(payload: &mut VibrationPayload, start_sec: f64) {
    for time in payload
        .times_sec
        .iter_mut()
        .chain(&mut payload.frequency_times_sec)
    {
        *time += start_sec;
    }
}

fn finish_channel(
    dsp: &mut DspEngine,
    context: ChannelContext<'_>,
    measured: MeasuredChannel,
    octave_bank: Option<&OctaveFilterBank>,
    loudness: Result<Option<loudness_input::Measurement>, AnalysisError>,
    load_reference: impl FnOnce(&Value) -> Result<Vec<f64>, AnalysisError>,
    is_cancelled: &impl Fn() -> bool,
) -> Result<(ChannelAnalysis, Vec<JudgmentCheck>), AnalysisError> {
    check_cancelled(is_cancelled)?;
    let ChannelContext {
        index,
        sample_rate,
        role,
        settings: config,
        sensitivity,
        warn_missing_calibration,
        plot_reduction,
    } = context;
    let MeasuredChannel {
        waveform,
        fft,
        stft,
        octave,
        spl_average,
        spl_trace,
        selection,
        steady_spl,
        vibration,
        mut warnings,
    } = measured;
    let field = |key| config.and_then(|config| config.get(key));
    let calibrated = sensitivity.is_some();
    let rate = f64::from(sample_rate);
    let loudness = match loudness {
        Ok(measurement) => measurement,
        Err(AnalysisError::Cancelled) => return Err(AnalysisError::Cancelled),
        Err(error) => {
            warnings.push(format!("响度未分析：{error}"));
            None
        }
    };
    if warn_missing_calibration && !calibrated && role == ChannelRole::Sound {
        warnings.push("缺少麦克风校准值，SPL 和响度未分析".into());
    }
    let fft_mode = golden::mode(field("fft_golden_mode"));
    let octave_mode = golden::mode(field("oct_golden_mode"));
    let fft_overlay = field("fft_show_golden_overlay").and_then(Value::as_bool) == Some(true);
    let octave_overlay = field("oct_show_golden_overlay").and_then(Value::as_bool) == Some(true);
    let fft_weighting = fft_weighting(field("fft_weighting"));
    let fft_nfft = fft_size(config, "fft_nfft", 4096);
    let oct_weighting = acoustic_weighting(field("oct_weighting"));
    // A channel's configured binding refers to an already extracted mono
    // window. Resolve it once even if both analyses need the reference.
    let fft_needed = fft.is_some() && (fft_mode != GoldenMode::Off || fft_overlay);
    let octave_needed = octave.is_some() && (octave_mode != GoldenMode::Off || octave_overlay);
    let mut fft_golden = None;
    let mut octave_golden = None;
    if let Some(config) = config.filter(|_| fft_needed || octave_needed) {
        let reference = load_reference(config).and_then(|mut reference| {
            if calibrated {
                let gain = sensitivity.unwrap_or(1.0);
                for batch in reference.chunks_mut(4096) {
                    check_cancelled(is_cancelled)?;
                    for value in batch {
                        *value *= gain;
                        if !value.is_finite() {
                            return Err(AnalysisError::Unavailable("黄金样本校准后的样本无法计算"));
                        }
                    }
                }
            }
            Ok(reference)
        });
        match reference {
            Ok(reference) => {
                if let (true, Some(measured), Some(size)) = (fft_needed, fft.as_ref(), fft_nfft) {
                    let reference_fft =
                        fft_cancellable(dsp, &reference, rate, size, fft_weighting, is_cancelled);
                    if matches!(reference_fft, Err(DspError::Cancelled)) {
                        return Err(AnalysisError::Cancelled);
                    }
                    fft_golden =
                        match_golden_spectrum(measured, reference_fft, "FFT", &mut warnings);
                }
                check_cancelled(is_cancelled)?;
                if let (true, Some(measured), Some(bank)) =
                    (octave_needed, octave.as_ref(), octave_bank)
                {
                    let reference_octave =
                        bank.compute_cancellable(&reference, oct_weighting, is_cancelled);
                    if matches!(reference_octave, Err(DspError::Cancelled)) {
                        return Err(AnalysisError::Cancelled);
                    }
                    octave_golden =
                        match_golden_spectrum(measured, reference_octave, "倍频程", &mut warnings);
                }
            }
            Err(AnalysisError::Cancelled) => return Err(AnalysisError::Cancelled),
            Err(error) => warnings.push(format!("黄金样本未分析：{error}")),
        }
    }
    check_cancelled(is_cancelled)?;
    let (spl_average, spl_extrema) = if selection.full_window() {
        (spl_average, spl_trace.as_ref().map(|trace| trace.extrema))
    } else {
        steady_spl.headline(&selection)
    };
    let checks = if role == ChannelRole::Sound {
        evaluate_channel(
            index,
            config,
            ChannelMeasurements {
                calibrated,
                spl_trace: spl_extrema.as_ref().map(|bounds| bounds.as_slice()),
                spl_average,
                fft: fft.as_ref(),
                octave: octave.as_ref(),
                fft_golden: fft_golden.as_ref(),
                octave_golden: octave_golden.as_ref(),
                loudness: loudness.as_ref(),
            },
            &selection,
            &steady_spl,
            20.0 * PRESSURE_REFERENCE.log10(),
        )
    } else {
        Vec::new()
    };
    check_cancelled(is_cancelled)?;
    let fft = fft.map(|measured| {
        let axis_scale = match field("fft_x_axis_scale").and_then(Value::as_str) {
            Some(scale) if scale.trim().eq_ignore_ascii_case("log") => "log",
            _ => "linear",
        };
        frequency_chart(
            spectrum_csv::SpectrumExport {
                metric: Metric::Fft,
                source_channel: index,
                role,
                calibrated,
                weighting: fft_weighting,
                mode: fft_mode,
                overlay: fft_overlay,
                measured,
                golden: fft_golden,
                limits: limit_judgment::parse_json_tables(field("fft_band_limits")).ok(),
            },
            Some(axis_scale),
            FFT_POINTS / plot_reduction,
        )
    });
    let octave = octave.map(|measured| {
        frequency_chart(
            spectrum_csv::SpectrumExport {
                metric: Metric::Octave,
                source_channel: index,
                role,
                calibrated,
                weighting: oct_weighting,
                mode: octave_mode,
                overlay: octave_overlay,
                measured,
                golden: octave_golden,
                limits: limit_judgment::parse_json_tables(field("oct_band_limits")).ok(),
            },
            None,
            FFT_POINTS / plot_reduction,
        )
    });
    check_cancelled(is_cancelled)?;
    let steady_segment = steady_segment_payload(selection, &steady_spl, loudness.as_ref(), &checks);
    let loudness = loudness.map(|measured| measured.trace);
    Ok((
        ChannelAnalysis {
            source_channel: index,
            role,
            calibrated,
            waveform,
            fft,
            stft,
            stft_score: None,
            octave,
            spl_leq_db: spl_average.and_then(finite),
            spl_min_db: spl_extrema.and_then(|bounds| finite(bounds[0])),
            spl_max_db: spl_extrema.and_then(|bounds| finite(bounds[1])),
            spl_trace: spl_trace.map(|trace| trace.plot),
            loudness,
            steady_segment,
            vibration,
            warnings,
        },
        checks,
    ))
}

fn steady_segment_payload(
    selection: SegmentSelection,
    spl: &SteadySpl,
    loudness: Option<&loudness_input::Measurement>,
    checks: &[JudgmentCheck],
) -> Option<ChannelSteadySegmentAnalysis> {
    use JudgmentMetric::*;
    let segment = |window: DetectedWindow,
                   i: usize,
                   unit: LoudnessUnit,
                   [peak, leq, loud, average]: [JudgmentMetric; 4],
                   limits: Option<&SegmentLimitSet>| {
        let passed = |metric| {
            checks
                .iter()
                .find(|check| check.metric == metric)
                .and_then(|check| match check.status {
                    CheckStatus::Ok => Some(true),
                    CheckStatus::Ng => Some(false),
                    CheckStatus::Unavailable => None,
                })
        };
        let stats = loudness.and_then(|measurement| measurement.segments[i]);
        SegmentMeasurement {
            start_sec: window.start_sec,
            end_sec: window.end_sec,
            offset_from_onset_sec: window.offset_from_onset_sec,
            spl_min_db: spl.extrema[i].and_then(|bounds| finite(bounds[0])),
            spl_max_db: spl.extrema[i].and_then(|bounds| finite(bounds[1])),
            spl_leq_db: spl.leq[i].and_then(finite),
            loudness_min: stats.and_then(|stats| unit.from_sone(stats.min_sone)),
            loudness_max: stats.and_then(|stats| unit.from_sone(stats.max_sone)),
            loudness_average: stats.and_then(|stats| unit.from_sone(stats.average_sone)),
            loudness_min_sone: stats.map(|stats| stats.min_sone),
            loudness_max_sone: stats.map(|stats| stats.max_sone),
            loudness_average_sone: stats.map(|stats| stats.average_sone),
            loudness_unit: unit.as_str().to_owned(),
            spl_pass: passed(peak),
            spl_average_pass: passed(leq),
            loudness_pass: passed(loud),
            loudness_average_pass: passed(average),
            spl_lower_limit: limits.and_then(|l| l.spl_lower_enabled.then_some(l.spl_lower_limit)),
            spl_upper_limit: limits.and_then(|l| l.spl_upper_enabled.then_some(l.spl_upper_limit)),
            loudness_lower_limit: limits
                .and_then(|l| l.loudness_lower_enabled.then_some(l.loudness_lower_limit)),
            loudness_upper_limit: limits
                .and_then(|l| l.loudness_upper_enabled.then_some(l.loudness_upper_limit)),
        }
    };
    let (config, status, failure_reason, detected_segment_count, segment3, segment4) =
        match selection {
            SegmentSelection::Legacy => return None,
            SegmentSelection::Disabled(config, _) => (
                config,
                SteadySegmentStatus::Disabled,
                None,
                None,
                None,
                None,
            ),
            SegmentSelection::Enabled(config, Err(reason), _) => (
                config,
                SteadySegmentStatus::Failed,
                Some(reason.to_string()),
                Some(reason.detected_segment_count()),
                None,
                None,
            ),
            SegmentSelection::Enabled(config, Ok(detected), unit) => {
                let separate =
                    config.enabled && config.aggregation_mode == AggregationMode::SeparateSegments;
                let segment3 = segment(
                    detected.segment3,
                    0,
                    unit,
                    [
                        SplSegment3,
                        SplAverageSegment3,
                        LoudnessSegment3,
                        LoudnessAverageSegment3,
                    ],
                    separate.then_some(&config.segment3_limits),
                );
                let segment4 = segment(
                    detected.segment4,
                    1,
                    unit,
                    [
                        SplSegment4,
                        SplAverageSegment4,
                        LoudnessSegment4,
                        LoudnessAverageSegment4,
                    ],
                    separate.then_some(&config.segment4_limits),
                );
                (
                    config,
                    SteadySegmentStatus::Ok,
                    None,
                    Some(detected.detected_segment_count),
                    Some(segment3),
                    Some(segment4),
                )
            }
        };
    Some(ChannelSteadySegmentAnalysis {
        enabled: config.enabled,
        aggregation_mode: config.aggregation_mode,
        duration_sec: config.duration_sec,
        start_offset_min_sec: config.start_offset_min_sec,
        start_offset_max_sec: config.start_offset_max_sec,
        status,
        failure_reason,
        detected_segment_count,
        segment3,
        segment4,
    })
}

fn match_golden_spectrum(
    measured: &Spectrum,
    reference: Result<Spectrum, crate::dsp::DspError>,
    metric: &str,
    warnings: &mut Vec<String>,
) -> Option<Spectrum> {
    match reference {
        Ok(reference)
            if reference.frequencies == measured.frequencies
                && reference.levels_db.len() == measured.levels_db.len()
                && reference.levels_db.iter().any(|value| value.is_finite()) =>
        {
            Some(reference)
        }
        Ok(_) => {
            warnings.push(format!("黄金样本{metric}频点不匹配或没有有效频点"));
            None
        }
        Err(error) => {
            warnings.push(format!("黄金样本{metric}未分析：{error}"));
            None
        }
    }
}

type SoundPressure = (Option<f64>, Option<(Vec<f64>, Vec<f64>)>);

fn steady_lane(lane: &OfflineLane, bounds: &Range<usize>) -> OfflineLane {
    OfflineLane {
        info: lane.info,
        frames: lane.frames.start + bounds.start as u64..lane.frames.start + bounds.end as u64,
        column: lane.column,
        source_channel: lane.source_channel,
        gain: lane.gain,
    }
}

fn slice_leq(
    samples: &[f64],
    rate: f64,
    weighting: &str,
    offline: Option<(&OfflineSource, &OfflineLane)>,
    warnings: &mut Vec<String>,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<f64>, AnalysisError> {
    if let Some((source, lane)) = offline.filter(|_| weighting != "Z") {
        long_window::offline_result(
            source.weighted_leq(lane, weighting, cancelled),
            "等效声压级",
            warnings,
        )
    } else {
        let leq = if weighting == "Z" {
            let mut energy = pressure::Energy::default();
            for block in samples.chunks(4096) {
                check_cancelled(cancelled)?;
                energy.extend(block);
            }
            energy.leq(samples.len() as u64)
        } else {
            weighted_leq::compute(samples, rate, weighting, cancelled)
        };
        long_window::dsp_result(leq, "等效声压级", warnings)
    }
}

#[allow(clippy::too_many_arguments)]
fn sound_pressure(
    samples: &[f64],
    rate: f64,
    config: Option<&Value>,
    offline: Option<(&OfflineSource, &OfflineLane)>,
    selection: &SegmentSelection,
    steady: &mut SteadySpl,
    warnings: &mut Vec<String>,
    cancelled: &impl Fn() -> bool,
) -> Result<SoundPressure, AnalysisError> {
    let weighting = acoustic_weighting(config.and_then(|config| config.get("spl_weighting")));
    let ranges = selection.ranges();
    let leq = if selection.full_window() {
        slice_leq(samples, rate, weighting, offline, warnings, cancelled)?
    } else {
        if let Some(ranges) = &ranges {
            for (bounds, leq) in ranges.iter().zip(&mut steady.leq) {
                let segment_lane =
                    offline.map(|(source, lane)| (source, steady_lane(lane, bounds)));
                *leq = slice_leq(
                    &samples[bounds.clone()],
                    rate,
                    weighting,
                    segment_lane.as_ref().map(|(source, lane)| (*source, lane)),
                    warnings,
                    cancelled,
                )?;
            }
        }
        None
    };
    let trace = match spl_time_constant(config) {
        Some(time_constant) => {
            let trace =
                pressure::SplBlocks::new(samples.len() as u64, rate, weighting, time_constant)
                    .and_then(|mut detector| {
                        let mut times = Vec::new();
                        let mut levels = Vec::new();
                        detector.extend(
                            samples,
                            |end, level| {
                                steady.observe(&ranges, end, level);
                                times.push(end as f64 / rate);
                                levels.push(level);
                            },
                            cancelled,
                        )?;
                        Ok((times, levels))
                    });
            match trace {
                Ok(trace) => Some(trace),
                Err(DspError::Cancelled) => return Err(AnalysisError::Cancelled),
                Err(error) => {
                    steady.extrema = [None; 2];
                    warnings.push(format!("声压级轨迹未分析：{error}"));
                    None
                }
            }
        }
        None => {
            warnings.push("声压级时间常数无效".into());
            None
        }
    };
    Ok((leq, trace))
}

fn spl_time_constant(config: Option<&Value>) -> Option<f64> {
    match config.and_then(|config| config.get("spl_time_constant")) {
        None => Some(DEFAULT_SPL_TIME_CONSTANT),
        value => value_number(value).filter(|&value| value > 0.0),
    }
}

fn waveform(
    samples: &[f64],
    rate: f64,
    start_frame: u64,
    plot_points: usize,
) -> Vec<WaveformPoint> {
    let group = samples.len().div_ceil(plot_points);
    samples
        .chunks(group)
        .enumerate()
        .map(|(index, samples)| {
            let (min, max) = samples.iter().fold(
                (f64::INFINITY, f64::NEG_INFINITY),
                |(low, high), &sample| (low.min(sample), high.max(sample)),
            );
            WaveformPoint {
                time_sec: (start_frame as f64
                    + (index * group) as f64
                    + (samples.len() - 1) as f64 * 0.5)
                    / rate,
                min,
                max,
            }
        })
        .collect()
}

fn frequency_chart(
    export: spectrum_csv::SpectrumExport,
    axis_scale: Option<&'static str>,
    plot_points: usize,
) -> FrequencySeries {
    let can_project_limits = export.role != ChannelRole::Sound || export.calibrated;
    let mut series = frequency_series_with_limits(
        &export.measured,
        export.weighting,
        export.calibrated && export.role == ChannelRole::Sound,
        axis_scale,
        export.golden.as_ref(),
        export.mode,
        export.overlay,
        can_project_limits
            .then_some(export.limits.as_deref())
            .flatten(),
        plot_points,
    );
    series.export = Some(Box::new(export));
    series
}

#[cfg(test)]
fn frequency_series(
    spectrum: &Spectrum,
    weighting: &'static str,
    absolute_decibels: bool,
    axis_scale: Option<&'static str>,
    golden: Option<&Spectrum>,
    mode: GoldenMode,
    overlay: bool,
    plot_points: usize,
) -> FrequencySeries {
    frequency_series_with_limits(
        spectrum,
        weighting,
        absolute_decibels,
        axis_scale,
        golden,
        mode,
        overlay,
        None,
        plot_points,
    )
}

fn frequency_series_with_limits(
    spectrum: &Spectrum,
    weighting: &'static str,
    absolute_decibels: bool,
    axis_scale: Option<&'static str>,
    golden: Option<&Spectrum>,
    mode: GoldenMode,
    overlay: bool,
    limits: Option<&[limit_judgment::LimitTable]>,
    plot_points: usize,
) -> FrequencySeries {
    let valid_golden = golden.filter(|golden| {
        golden.frequencies == spectrum.frequencies
            && golden.levels_db.len() == spectrum.frequencies.len()
            && golden.levels_db.iter().any(|value| value.is_finite())
    });
    let sound_reference_db = if absolute_decibels {
        20.0 * PRESSURE_REFERENCE.log10()
    } else {
        0.0
    };
    let delta = mode == GoldenMode::Delta && valid_golden.is_some();
    let absolute_decibels = absolute_decibels && !delta;
    let reference_db = if absolute_decibels {
        sound_reference_db
    } else {
        0.0
    };
    let (native_lowers, native_uppers) = match limits.filter(|tables| !tables.is_empty()) {
        Some(tables) => {
            let golden_for_limits = valid_golden.filter(|_| mode != GoldenMode::Off);
            let shifted_golden = golden_for_limits.map(|golden| {
                golden
                    .levels_db
                    .iter()
                    .map(|level| level - sound_reference_db)
                    .collect::<Vec<_>>()
            });
            let reference = golden_for_limits
                .zip(shifted_golden.as_deref())
                .map(|(golden, levels_db)| limit_judgment::ReferenceBins {
                    frequencies: &golden.frequencies,
                    levels_db,
                });
            limit_judgment::project_bounds(mode, &spectrum.frequencies, reference, tables)
                .unwrap_or((None, None))
        }
        None => (None, None),
    };
    let levels = if let Some(golden) = valid_golden.filter(|_| delta) {
        Cow::Owned(
            spectrum
                .levels_db
                .iter()
                .zip(&golden.levels_db)
                .map(|(measured, reference)| measured - reference)
                .collect::<Vec<_>>(),
        )
    } else {
        Cow::Borrowed(spectrum.levels_db.as_slice())
    };
    let overlay = valid_golden.filter(|_| overlay && !delta);
    let mut golden_levels_db = overlay.map(|_| Vec::new());
    let mut lower_limits_db = native_lowers.as_ref().map(|_| Vec::new());
    let mut upper_limits_db = native_uppers.as_ref().map(|_| Vec::new());
    let logarithmic = axis_scale == Some("log");
    let start = if logarithmic {
        spectrum
            .frequencies
            .partition_point(|&frequency| frequency <= 0.0)
    } else {
        0
    };
    let visible = &levels[start..];
    // Keep the positive domain's endpoints when reducing a log chart. The
    // DC bin cannot displace a positive bin, and the first positive bin
    // sets the low-frequency tick range even when another bin is louder.
    let keep_edges = logarithmic && visible.len() > plot_points;
    let edge = usize::from(keep_edges);
    let inner = &visible[edge..visible.len() - edge];
    let lower = keep_edges.then(|| (start, finite(visible[0])));
    let upper = keep_edges.then(|| {
        let index = levels.len() - 1;
        (index, finite(levels[index]))
    });
    let middle = peak_bins(inner, plot_points - edge * 2, delta)
        .map(|(index, level)| (start + edge + index, level));
    let (frequencies_hz, levels_db) = lower
        .into_iter()
        .chain(middle)
        .chain(upper)
        .map(|(index, level)| {
            if let (Some(golden), Some(projected_golden)) = (overlay, &mut golden_levels_db) {
                projected_golden.push(finite(golden.levels_db[index] - reference_db));
            }
            if let (Some(lowers), Some(projected_lowers)) = (&native_lowers, &mut lower_limits_db) {
                projected_lowers.push(lowers[index].and_then(finite));
            }
            if let (Some(uppers), Some(projected_uppers)) = (&native_uppers, &mut upper_limits_db) {
                projected_uppers.push(uppers[index].and_then(finite));
            }
            (
                spectrum.frequencies[index],
                level.and_then(|level| finite(level - reference_db)),
            )
        })
        .unzip();
    let lower_limits_db = lower_limits_db.filter(|values| values.iter().any(Option::is_some));
    let upper_limits_db = upper_limits_db.filter(|values| values.iter().any(Option::is_some));
    FrequencySeries {
        frequencies_hz,
        levels_db,
        weighting,
        unit: if absolute_decibels { "dB_SPL" } else { "dB" },
        axis_scale,
        golden_mode: match (mode, valid_golden.is_some()) {
            (GoldenMode::Absolute, true) => Some("absolute"),
            (GoldenMode::Delta, true) => Some("delta"),
            _ => None,
        },
        golden_levels_db,
        lower_limits_db,
        upper_limits_db,
        export: None,
    }
}

fn peak_buckets(
    positions: &[f64],
    levels: &[f64],
    limit: usize,
    reference: f64,
) -> (Vec<f64>, Vec<Option<f64>>) {
    peak_bins(levels, limit, false)
        .map(|(index, level)| {
            (
                positions[index],
                level.and_then(|level| finite(level - reference)),
            )
        })
        .unzip()
}

fn peak_bins(
    levels: &[f64],
    limit: usize,
    delta: bool,
) -> impl Iterator<Item = (usize, Option<f64>)> + '_ {
    let group = levels.len().div_ceil(limit).max(1);
    levels
        .chunks(group)
        .enumerate()
        .map(move |(bucket, levels)| {
            let peak = levels
                .iter()
                .enumerate()
                .filter(|(_, level)| level.is_finite())
                .max_by(|(_, a), (_, b)| {
                    if delta {
                        a.abs().total_cmp(&b.abs())
                    } else {
                        a.total_cmp(b)
                    }
                });
            match peak {
                Some((index, level)) => (bucket * group + index, Some(*level)),
                None => (bucket * group, None),
            }
        })
}

fn stft_fits(samples: usize, size: usize, hop: usize) -> bool {
    let transforms = 1 + (samples - size) / hop;
    transforms
        .checked_mul(size / 2 + 1)
        .is_some_and(|cells| cells <= MAX_STFT_CELLS)
}

fn time_frequency_series(
    stft: Stft,
    start_sec: f64,
    time_bins: usize,
    color_scale_db: Option<[f64; 2]>,
) -> TimeFrequencySeries {
    let time_group = stft.times.len().div_ceil(time_bins);
    let frequency_group = stft.frequencies.len().div_ceil(STFT_FREQUENCY_BINS);
    let center = |samples: &[f64]| (samples[0] + samples[samples.len() - 1]) * 0.5;
    let times_sec = stft
        .times
        .chunks(time_group)
        .map(|times| start_sec + center(times))
        .collect();
    let frequencies_hz = stft
        .frequencies
        .chunks(frequency_group)
        .map(center)
        .collect();
    let levels_db = stft
        .levels_db
        .chunks(frequency_group)
        .map(|rows| {
            (0..stft.times.len())
                .step_by(time_group)
                .map(|start| {
                    let end = (start + time_group).min(stft.times.len());
                    rows.iter()
                        .flat_map(|row| &row[start..end])
                        .copied()
                        .filter(|level| level.is_finite())
                        .max_by(f64::total_cmp)
                })
                .collect()
        })
        .collect();
    TimeFrequencySeries {
        times_sec,
        frequencies_hz,
        levels_db,
        color_scale_db,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::f64::consts::TAU;
    use std::fs::File;
    use std::path::Path;

    use serde_json::json;

    use super::*;
    use crate::capture_manifest::LegacyMetadata;
    use crate::wav_store::{FinishMode, WavSpec, WavStore};

    const RATE: u32 = 8_000;
    const FRAMES: u64 = 1_600;

    #[test]
    fn exact_decimal_window_uses_the_last_recorded_frame() {
        let config = json!({"analysis_window_offset_ms": 100, "analysis_duration": 0.2});
        assert_eq!(
            analysis_window_frames(&config, 48_000, 14_400).unwrap(),
            4_800..14_400
        );
        assert!(analysis_window_frames(&config, 48_000, 14_399).is_err());

        let longer = json!({"analysis_window_offset_ms": 100, "analysis_duration": 0.200_000_000_000_000_04});
        assert!(analysis_window_frames(&longer, 48_000, 14_400).is_err());
        assert_eq!(
            analysis_window_frames(&longer, 48_000, 14_401).unwrap(),
            4_800..14_400
        );
    }

    fn fixture(directory: &Path) -> CaptureManifest {
        let path = directory.join("analysis.wav");
        let mut writer = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: RATE,
                channels: 2,
                expected_frames: FRAMES,
            },
        )
        .unwrap();
        let samples: Vec<_> = (0..FRAMES)
            .flat_map(|frame| {
                let time = frame as f64 / f64::from(RATE);
                if !(200..1_000).contains(&frame) {
                    // Outside the analysis window entirely.
                    [100.0, -100.0]
                } else {
                    [
                        (0.25 * (TAU * 1_000.0 * time).sin()) as f32,
                        (0.5 * (TAU * 125.0 * time).sin()) as f32,
                    ]
                }
            })
            .collect();
        writer.append(&samples).unwrap();
        assert_eq!(writer.finish(FinishMode::Complete).durable_frames, FRAMES);
        let mut manifest = CaptureManifest::new(
            "run-analysis".into(), "analysis".into(), path, RATE, vec![5, 0], FRAMES,
            LegacyMetadata {
                product_model: "test".into(), record_date: "2026-11-20T00:00:00+08:00".into(),
                barcode: None, analyse_config: None,
            },
            json!({
                "selected_channels": [5, 0], "analysis_window_offset_ms": 25, "analysis_duration": 0.1,
                "vibration_view_channel_index": 0,
                "channels": [{ "channel_index": 5, "fft_nfft":64, "stft_nfft":64,
                    "stft_overlap":0.5, "spl_weighting":"Z", "oct_weighting":"Z",
                    "fft_golden_mode":"delta" }]
            }),
            json!({}), json!({"In6":{"deviation_value":"2.0"}, "In1":{"deviation_value":"0"}}),
        ).unwrap();
        manifest.phase = ManifestPhase::MetadataCommitted;
        manifest.audio_complete = true;
        manifest.header_durable = true;
        manifest.payload_digest = writer.durable_payload_digest();
        manifest.received_frames = FRAMES;
        manifest.written_frames = FRAMES;
        manifest.durable_frames = FRAMES;
        manifest
    }

    fn loudness_fixture(directory: &Path, rate: u32, frequency: f64, db: f64) -> CaptureManifest {
        let path = directory.join(format!("loudness-{rate}.wav"));
        let frames = u64::from(rate);
        let mut writer = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: rate,
                channels: 1,
                expected_frames: frames,
            },
        )
        .unwrap();
        let amplitude = PRESSURE_REFERENCE * 10.0_f64.powf(db / 20.0) * 2.0_f64.sqrt();
        let samples = (0..frames)
            .map(|index| {
                (amplitude * (TAU * frequency * index as f64 / f64::from(rate)).sin()) as f32
            })
            .collect::<Vec<_>>();
        writer.append(&samples).unwrap();
        assert_eq!(writer.finish(FinishMode::Complete).durable_frames, frames);
        let mut manifest = CaptureManifest::new(
            "run-loudness".into(),
            "loudness".into(),
            path,
            rate,
            vec![5],
            frames,
            LegacyMetadata {
                product_model: "test".into(),
                record_date: "2026-11-20T00:00:00+08:00".into(),
                barcode: None,
                analyse_config: None,
            },
            json!({
                "selected_channels":[5], "analysis_window_offset_ms":400, "analysis_duration":0.5,
                "channels":[{"channel_index":5, "fft_nfft":64, "stft_nfft":64,
                    "steady_segment_config":{"enabled":false}, "loudness_unit":"phon", "loudness_lower_enabled":true,
                    "loudness_lower_limit":55.0, "loudness_average_upper_enabled":true,
                    "loudness_average_upper_limit":68.0}]
            }),
            json!({}),
            json!({"In6":{"deviation_value":1.0}}),
        )
        .unwrap();
        manifest.phase = ManifestPhase::MetadataCommitted;
        manifest.audio_complete = true;
        manifest.header_durable = true;
        manifest.payload_digest = writer.durable_payload_digest();
        manifest.received_frames = frames;
        manifest.written_frames = frames;
        manifest.durable_frames = frames;
        manifest.judgment_ai_required = Some(false);
        manifest
    }

    #[test]
    fn analysis_resolves_stft_hop_and_spl_defaults_from_frozen_settings() {
        let modern = json!({"stft_win_length":4096,"stft_hop":64,"stft_nfft":512});
        let legacy = json!({"stft_nfft":2048,"stft_overlap":0.85});
        assert_eq!(stft_parameters(Some(&modern)), (4096, 64));
        assert_eq!(stft_parameters(Some(&legacy)), (2048, 307));
        assert_eq!(spl_time_constant(None), Some(0.035));
        assert_eq!(
            spl_time_constant(Some(&json!({"spl_time_constant": null}))),
            None
        );
        assert_eq!(
            spl_time_constant(Some(&json!({"spl_time_constant": 0.125}))),
            Some(0.125)
        );
    }

    #[test]
    fn buffered_develop_analysis_can_omit_display_stft_without_changing_scoring() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = loudness_fixture(dir.path(), 48_000, 1000.0, 65.0);
        manifest.config_snapshot["channels"][0]["stft_win_length"] = json!(256);
        manifest.config_snapshot["channels"][0]["stft_hop"] = json!(96);
        let run = |options| {
            let (wav, window) =
                open_acoustic_window(File::open(&manifest.wav_path).unwrap(), &manifest, &|| {
                    false
                })
                .unwrap();
            analyze_develop_pcm_options(
                wav,
                AcousticFacts {
                    audio_id: &manifest.audio_data_id,
                    sample_rate: manifest.sample_rate,
                    source_channels: &manifest.source_channels,
                    config: &manifest.config_snapshot,
                    calibration: &manifest.calibration_snapshot,
                },
                window,
                false,
                options,
                || false,
            )
            .unwrap()
        };
        let mut full = run(AnalysisOptions::default());
        assert!(full.channels[0].stft.take().is_some());
        assert!(full.channels[0].stft_score.is_none());
        let without = run(AnalysisOptions {
            include_display_stft: false,
        });
        assert!(without.channels[0].stft.is_none());
        assert_eq!(
            serde_json::to_value(full).unwrap(),
            serde_json::to_value(without).unwrap()
        );
    }

    #[test]
    fn long_window_can_omit_display_stft_without_changing_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = loudness_fixture(dir.path(), 48_000, 1000.0, 65.0);
        let run = |include_display_stft| {
            let (mut wav, window) =
                open_acoustic_window(File::open(&manifest.wav_path).unwrap(), &manifest, &|| {
                    false
                })
                .unwrap();
            long_window::analyze(
                &mut wav,
                &mut DspEngine::new(),
                (0, window, None),
                ChannelContext {
                    index: 5,
                    sample_rate: manifest.sample_rate,
                    role: ChannelRole::Sound,
                    settings: configured_channel(&manifest.config_snapshot, 5),
                    sensitivity: Some(1.0),
                    warn_missing_calibration: true,
                    plot_reduction: 1,
                },
                &mut loudness_input::ScanBudget::new(),
                |_| unreachable!("no configured golden"),
                include_display_stft,
                &|| false,
            )
            .unwrap()
        };
        let (mut full, checks) = run(true);
        assert!(full.stft.take().is_some());
        assert!(full.stft_score.is_none());
        let deferred = run(false);
        assert!(deferred.0.stft.is_none());
        assert_eq!(
            serde_json::to_value((full, checks)).unwrap(),
            serde_json::to_value(deferred).unwrap()
        );
    }

    #[cfg(windows)]
    fn committed_hd_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        committed_hd_fixture_with_window(8_000, 1.0, [5, 0], [256, 256])
    }

    #[cfg(windows)]
    fn committed_hd_fixture_with_window(
        rate: u32,
        duration: f64,
        [first, second]: [u16; 2],
        [first_size, second_size]: [usize; 2],
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        use crate::audio::{
            frames_for_duration, CaptureBounds, TimingQuality, SESSION_WARMUP_SECONDS,
        };
        use crate::capture_manifest::{
            ClockEvidence, ClockEvidenceSource, ManifestStore, MetadataCommit,
        };
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = root.join("legacy.db");
        rusqlite::Connection::open(&db).unwrap().execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE NOT NULL,
             product_model TEXT NOT NULL, sample_rate INTEGER NOT NULL, record_date TEXT NOT NULL,
             labels TEXT, label_source TEXT, barcode TEXT, analyse_config TEXT, config_content TEXT)"
        ).unwrap();
        let frames = u64::from(rate) * 2;
        let warmup = frames_for_duration(rate, SESSION_WARMUP_SECONDS).unwrap();
        let mut manifest = CaptureManifest::new(
            "hd-run".into(), "hd-audio".into(), root.join("HD.WAV"), rate, vec![first, second], frames,
            LegacyMetadata { product_model: "test".into(), record_date: "2026-11-20T00:00:00+08:00".into(), barcode: None, analyse_config: None },
            json!({"record_duration":2.0,"analysis_window_offset_ms":500,"analysis_duration":duration,
                   "selected_channels":[first,second],"vibration_view_channel_index":second,"channels":[
                     {"channel_index":first,"stft_win_length":first_size,"stft_hop":64,"spl_average_upper_enabled":true,"spl_average_upper_limit":200.0,
                      "stft_color_scale_enabled":true,"stft_color_scale_min_db":-60,"stft_color_scale_max_db":-20},
                     {"channel_index":second,"stft_win_length":second_size,"stft_hop":64}]}),
            json!({}), json!({(format!("In{}", first + 1)):{"deviation_value":2.0},
                              (format!("In{}", second + 1)):{"deviation_value":99.0}}),
        ).unwrap();
        manifest.judgment_ai_required = Some(false);
        let mut registry = CaptureRegistryV2::open(&db).unwrap();
        let ReserveV2Outcome::New(permit) = registry
            .reserve("hd-request", &serde_json::to_vec(&manifest).unwrap())
            .unwrap()
        else {
            panic!("expected a new reservation");
        };
        let (receipt, file, origin) = permit.create_empty_paired().unwrap().into_bound_parts();
        let mut writer = WavStore::from_anchored(
            file,
            WavSpec {
                sample_rate: rate,
                channels: 2,
                expected_frames: frames,
            },
        )
        .unwrap();
        let mut store =
            ManifestStore::create_bound(&receipt, origin, writer.anchored_file()).unwrap();
        store
            .record_timing_with_evidence(
                CaptureBounds {
                    requested_monotonic_seconds: 1.0,
                    attach_sample: 0,
                    attach_monotonic_seconds: 1.0 + 0.5 / f64::from(rate),
                    timing_quality: TimingQuality::EstimatedCaptureClock,
                    warmup_frames: warmup,
                    target_frames: frames,
                    retained_start: warmup,
                    retained_end: warmup + frames,
                },
                ClockEvidence {
                    version: 1,
                    source: ClockEvidenceSource::CalibratedWasapiQpc,
                    calibration_revision: 1,
                    max_error_seconds: 0.1 / f64::from(rate),
                },
            )
            .unwrap();
        let mut state = 0x87f6a2e9u32;
        let signal: Vec<_> = (0..frames)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                0.25 * (state as f32 / u32::MAX as f32 - 0.5)
            })
            .collect();
        let input: Vec<_> = signal.iter().flat_map(|&sample| [sample, sample]).collect();
        writer.append(&input).unwrap();
        let report = writer.finish(FinishMode::Complete);
        store
            .mark_audio_durable_with_digest(&report, writer.durable_payload_digest().unwrap())
            .unwrap();
        store.approve_timing().unwrap();
        assert_eq!(
            store
                .commit_bound_metadata(writer.anchored_file(), &mut registry)
                .unwrap(),
            MetadataCommit::Inserted
        );
        drop(writer);
        (dir, db)
    }

    #[cfg(windows)]
    #[test]
    fn committed_hd_stft_rejects_in_place_pcm_changes_after_primary_analysis() {
        use std::fs::OpenOptions;
        use std::io::{SeekFrom, Write};

        let (_dir, db) = committed_hd_fixture();
        let CommittedAnalysis::Complete(primary) =
            analyze_reserved_recording_for_execution_with_golden_options(
                &db,
                "hd-request",
                db.parent().unwrap(),
                AnalysisOptions {
                    include_display_stft: false,
                },
                || false,
            )
            .unwrap()
        else {
            panic!("expected the verified primary result");
        };
        assert_eq!(primary.verified_status(), Some(JudgmentStatus::Ok));
        drop(primary);

        // Change one sample outside the display window without replacing or resizing the WAV.
        let mut file = OpenOptions::new()
            .write(true)
            .open(db.with_file_name("HD.WAV"))
            .unwrap();
        file.seek(SeekFrom::End(-4)).unwrap();
        file.write_all(&0.5_f32.to_le_bytes()).unwrap();
        drop(file);

        let error = compute_committed_recording_hd_stft(&db, "hd-request", 1_000_000, || false)
            .map(|_| ())
            .expect_err("the background worker must reject changes to committed PCM");
        assert!(matches!(
            error,
            AnalysisError::Manifest(crate::capture_manifest::ManifestError::Invalid(detail))
                if detail == "complete WAV payload does not match the manifest"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn committed_hd_stft_preserves_sibling_grid_when_short_window_cannot_form_a_valid_grid() {
        let (_dir, db) = committed_hd_fixture_with_window(48_000, 0.05, [0, 1], [1024, 4096]);
        let channels = compute_committed_recording_hd_stft(&db, "hd-request", 1_000_000, || false)
            .unwrap();
        assert_eq!(channels.keys().copied().collect::<Vec<_>>(), [0]);
        let tile = &channels[&0].tile;
        assert_eq!(
            (tile.win_length, tile.rows, tile.total_cols),
            (1024, 513, 22)
        );
        assert_eq!(tile.next_col_offset, None);
    }

    #[cfg(windows)]
    #[test]
    fn committed_hd_stft_shortens_to_a_supported_window_size() {
        let (_dir, db) = committed_hd_fixture_with_window(8_000, 0.256, [0, 1], [1024, 4096]);
        let channels = compute_committed_recording_hd_stft(&db, "hd-request", 1_000_000, || false)
            .unwrap();
        assert_eq!(channels.keys().copied().collect::<Vec<_>>(), [0, 1]);
        let tile = &channels[&1].tile;
        assert_eq!(
            (tile.win_length, tile.rows, tile.total_cols),
            (2048, 1025, 1)
        );
        assert_eq!(tile.next_col_offset, None);
    }

    #[cfg(windows)]
    #[test]
    fn committed_hd_stft_uses_display_db_reference_on_calibrated_recording() {
        let (_dir, db) = committed_hd_fixture();
        let CommittedAnalysis::Complete(analysis) =
            analyze_reserved_recording_for_execution_with_golden(
                &db,
                "hd-request",
                db.parent().unwrap(),
                || false,
            )
            .unwrap()
        else {
            panic!("expected analysis of the verified record");
        };
        let channels = &analysis.result().channels;
        assert_eq!(channels[0].role, ChannelRole::Sound);
        assert_eq!(channels[1].role, ChannelRole::Vibration);
        let scale = [-60.0, -20.0];
        assert_eq!(
            channels[0].stft.as_ref().unwrap().color_scale_db,
            Some(scale)
        );
        let display_peaks: Vec<_> = channels
            .iter()
            .map(|channel| {
                assert!(channel.calibrated);
                let peak = channel
                    .stft
                    .as_ref()
                    .unwrap()
                    .levels_db
                    .iter()
                    .flatten()
                    .flatten()
                    .copied()
                    .reduce(f64::max)
                    .unwrap();
                (channel.source_channel, peak)
            })
            .collect();
        assert!((scale[0]..=scale[1]).contains(&display_peaks[0].1));
        drop(analysis);

        let full =
            compute_committed_recording_hd_stft(&db, "hd-request", 1_000_000, || false).unwrap();
        for (source_channel, display_peak) in display_peaks {
            let channel = &full[&source_channel];
            assert!(
                (channel.tile.data_max_db - display_peak).abs() < 1e-10,
                "channel {source_channel}: HD peak {} dB does not match display peak {display_peak} dB",
                channel.tile.data_max_db
            );
            assert_eq!(channel.unit, "dB");
        }
        assert_eq!(full[&5].color_scale_db, Some(scale));
        let expected_gain_db = 20.0 * (99.0_f64 / 2.0).log10();
        assert!(
            (full[&0].tile.data_max_db - full[&5].tile.data_max_db - expected_gain_db).abs() < 1e-10
        );
    }

    #[cfg(windows)]
    #[test]
    fn committed_hd_stft_reopens_frozen_audio_and_pools_only_for_aggregate_budget() {
        let (_dir, db) = committed_hd_fixture();
        let rate = 8_000;
        let analyze = |options| {
            let CommittedAnalysis::Complete(result) =
                analyze_reserved_recording_for_execution_with_golden_options(
                    &db,
                    "hd-request",
                    db.parent().unwrap(),
                    options,
                    || false,
                )
                .unwrap()
            else {
                panic!("expected analysis of the verified record");
            };
            assert_eq!(result.verified_status(), Some(JudgmentStatus::Ok));
            result.into_result()
        };
        let mut analysis = analyze(AnalysisOptions::default());
        for channel in &mut analysis.channels {
            assert!(channel.stft.take().is_some());
        }
        let deferred = analyze(AnalysisOptions {
            include_display_stft: false,
        });
        assert_eq!(
            serde_json::to_value(analysis).unwrap(),
            serde_json::to_value(deferred).unwrap()
        );

        let full =
            compute_committed_recording_hd_stft(&db, "hd-request", 1_000_000, || false).unwrap();
        let wire = serde_json::to_value(&full).unwrap();
        let keys: Vec<_> = wire
            .as_object()
            .expect("HD STFT uses a channel-keyed map")
            .keys()
            .collect();
        assert_eq!(keys, ["0", "5"]);
        for channel in full.values() {
            assert_eq!(channel.tile.time_start_sec, 0.5 + 128.0 / f64::from(rate));
            assert_eq!((channel.tile.total_cols, channel.tile.rows), (122, 129));
            assert_eq!(channel.tile.next_col_offset, None);
        }
        let full_len = serde_json::to_vec(&full).unwrap().len();
        let exactly =
            compute_committed_recording_hd_stft(&db, "hd-request", full_len, || false).unwrap();
        assert_eq!(serde_json::to_value(exactly).unwrap(), wire);
        let short =
            compute_committed_recording_hd_stft(&db, "hd-request", full_len - 1, || false).unwrap();
        assert!(serde_json::to_vec(&short).unwrap().len() < full_len);
        let budget = full_len * 3 / 4; // Each lane fits by itself; the pair doesn't.
        assert!(full
            .values()
            .all(|channel| serde_json::to_vec(channel).unwrap().len() < budget));
        let bounded =
            compute_committed_recording_hd_stft(&db, "hd-request", budget, || false).unwrap();
        assert!(
            bounded
                .values()
                .all(|channel| channel.tile.total_cols < 122
                    && channel.tile.next_col_offset.is_none())
        );
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= budget);
        assert!(compute_committed_recording_hd_stft(&db, "hd-request", 16, || false).is_err());
        assert!(matches!(
            compute_committed_recording_hd_stft(&db, "hd-request", budget, || true),
            Err(AnalysisError::Cancelled)
        ));
    }

    #[test]
    fn steady_segment_failed_tone_retains_curves_without_headline_scalars() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = loudness_fixture(temp.path(), 44_100, 1_000.0, 65.0);
        let config = &mut manifest.config_snapshot["channels"][0];
        config["steady_segment_config"] = json!({"enabled":true});
        config["loudness_lower_enabled"] = json!(false);
        config["loudness_average_upper_enabled"] = json!(false);
        let result =
            analyze_recording(File::open(&manifest.wav_path).unwrap(), &manifest, || false)
                .unwrap();
        assert_eq!(result.judgment.status, JudgmentStatus::Ng);
        let channel = serde_json::to_value(&result.channels[0]).unwrap();
        assert_eq!(channel["steady_segment"]["status"], "failed");
        for field in ["spl_leq_db", "spl_min_db", "spl_max_db"] {
            assert!(channel[field].is_null());
        }
        for field in ["max", "average", "max_sone", "average_sone"] {
            assert!(channel["loudness"][field].is_null());
        }
        assert!(!channel["loudness"]["values"].as_array().unwrap().is_empty());
        assert!(!channel["spl_trace"]["levels_db"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn steady_segment_verified_ng_without_limits_and_after_required_ai() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = loudness_fixture(dir.path(), 44_100, 1_000.0, 65.0);
        let channel = &mut manifest.config_snapshot["channels"][0];
        channel["steady_segment_config"] = json!({"enabled":true});
        channel["loudness_lower_enabled"] = json!(false);
        channel["loudness_average_upper_enabled"] = json!(false);
        let analyze = |manifest: &CaptureManifest| {
            let wav = crate::anchored_wav::AnchoredDirectory::open_selected_wav(&manifest.wav_path)
                .unwrap();
            let CommittedAnalysis::Complete(analysis) = analyze_open_committed_source(
                manifest.clone(),
                wav,
                None,
                CapacityPolicy::Reject,
                AnalysisOptions::default(),
                || false,
            )
            .unwrap() else {
                panic!("expected analysis of the verified record")
            };
            analysis
        };
        let result = analyze(&manifest);
        assert_eq!(result.verified_status(), Some(JudgmentStatus::Ng));
        assert_eq!(result.result().judgment.checks.len(), 1);
        drop(result);

        manifest.judgment_ai_required = Some(true);
        let channel = &mut manifest.config_snapshot["channels"][0];
        channel["fft_golden_mode"] = json!("delta");
        channel["fft_band_limits"] = json!([{"kind":"upper","points":[{"freq":100.0,"limit":6.0},{"freq":3000.0,"limit":6.0}]}]);
        let mut pending = analyze(&manifest);
        assert_eq!(pending.verified_status(), Some(JudgmentStatus::Unavailable));
        assert!(pending.result().judgment.has_steady_segment_failure());
        assert!(pending.result().judgment.has_unavailable_acoustic_checks());
        pending.apply_ai_check(CheckStatus::Ok, None);
        assert_eq!(pending.verified_status(), Some(JudgmentStatus::Ng));
        drop(pending);
        manifest.config_snapshot["channels"][0]["steady_segment_config"]["enabled"] = json!(false);
        let mut no_steady_failure = analyze(&manifest);
        no_steady_failure.apply_ai_check(CheckStatus::Ok, None);
        assert_eq!(
            no_steady_failure.verified_status(),
            Some(JudgmentStatus::Unavailable)
        );
        assert!(!no_steady_failure
            .result()
            .judgment
            .has_steady_segment_failure());
    }

    const STEADY_FIXTURE_RATE: u32 = 44_100;

    fn steady_segment_recording() -> (tempfile::TempDir, Range<u64>, Value) {
        let rate = STEADY_FIXTURE_RATE;
        let offset = u64::from(rate) / 4;
        let frames = offset + 9 * u64::from(rate);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("steady.wav");
        let mut wav = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: rate,
                channels: 1,
                expected_frames: frames,
            },
        )
        .unwrap();
        let samples = (0..frames)
            .map(|i| {
                let t = (i as f64 - offset as f64) / f64::from(rate);
                let gain = [
                    (0.05, 1.82, 0.016),
                    (2.05, 3.82, 0.019),
                    (4.05, 5.82, 0.023),
                    (6.05, 7.82, 0.028),
                    (8.10, 8.85, 0.25),
                ]
                .into_iter()
                .find_map(|(start, end, gain)| (start..end).contains(&t).then_some(gain))
                .unwrap_or(0.0);
                (gain * (TAU * 1_600.0 * t).sin()) as f32
            })
            .collect::<Vec<_>>();
        wav.append(&samples).unwrap();
        assert_eq!(wav.finish(FinishMode::Complete).durable_frames, frames);
        drop(wav);
        let config = json!({"analysis_duration":9.0,"analysis_window_offset_ms":250,"selected_channels":[0],
            "channels":[{"channel_index":0,"stft_score_enabled":false,"stft_nfft":512,"fft_nfft":512,
            "spl_weighting":"C","steady_segment_config":{"enabled":true}}]});
        (dir, offset..frames, config)
    }

    fn analyze_steady_fixture(path: &Path, config: &Value, window: Range<u64>) -> RecordAnalysis {
        analyze_acoustic_facts(
            WavStream::open(File::open(path).unwrap()).unwrap(),
            AcousticFacts {
                audio_id: "steady",
                sample_rate: STEADY_FIXTURE_RATE,
                source_channels: &[0],
                config,
                calibration: &json!({"In1":{"deviation_value":1.0}}),
            },
            window,
            &mut GoldenSamples::new(None),
            Some(false),
            &OfflineSource::default(),
            AnalysisOptions::default(),
            || false,
        )
        .unwrap()
    }

    #[test]
    fn steady_segment_tail_exclusion_and_44100_hz_path_parity() {
        let (dir, window, mut config) = steady_segment_recording();
        let path = dir.path().join("steady.wav");
        let rate = STEADY_FIXTURE_RATE;
        let (offset, frames) = (window.start, window.end);
        let calibration = json!({"In1":{"deviation_value":1.0}});
        let open = || File::open(&path).unwrap();
        let run = |config: &Value| analyze_steady_fixture(&path, config, window.clone());
        for mode in ["max_of_segments", "combined_average", "separate_segments"] {
            let settings = &mut config["channels"][0]["steady_segment_config"];
            settings["aggregation_mode"] = json!(mode);
            if mode == "separate_segments" {
                settings["segment3_limits"] =
                    json!({"spl_upper_enabled":true,"spl_upper_limit":70.0});
                settings["segment4_limits"] =
                    json!({"spl_upper_enabled":true,"spl_upper_limit":50.0});
            }
            let result = run(&config);
            let channel = &result.channels[0];
            let steady = channel.steady_segment.as_ref().unwrap();
            assert_eq!(steady.status, SteadySegmentStatus::Ok);
            assert_eq!(steady.detected_segment_count, Some(5));
            let (a, b) = (
                steady.segment3.as_ref().unwrap(),
                steady.segment4.as_ref().unwrap(),
            );
            assert!(a.start_sec > 4.5 && b.end_sec < 8.1);
            let extrema = channel
                .spl_trace
                .as_ref()
                .unwrap()
                .levels_db
                .iter()
                .flatten()
                .copied()
                .reduce(f64::max)
                .unwrap();
            assert!(extrema > channel.spl_max_db.unwrap() + 12.0);
            let trace = channel.loudness.as_ref().unwrap();
            assert!(
                trace.values.iter().copied().reduce(f64::max).unwrap() > trace.max.unwrap() * 2.0
            );
            assert_eq!(channel.spl_max_db, b.spl_max_db);
            assert_eq!(trace.max_sone, b.loudness_max_sone);
            let (a_db, b_db) = (a.spl_leq_db.unwrap(), b.spl_leq_db.unwrap());
            let (a_sone, b_sone) = (
                a.loudness_average_sone.unwrap(),
                b.loudness_average_sone.unwrap(),
            );
            if mode == "combined_average" {
                let expected = 10.0
                    * ((10.0_f64.powf(a_db / 10.0) + 10.0_f64.powf(b_db / 10.0)) / 2.0).log10();
                assert!((channel.spl_leq_db.unwrap() - expected).abs() < 1e-10);
                assert!((trace.average_sone.unwrap() - (a_sone + b_sone) / 2.0).abs() < 1e-10);
                let context = ChannelContext {
                    index: 0,
                    sample_rate: rate,
                    role: ChannelRole::Sound,
                    settings: Some(&config["channels"][0]),
                    sensitivity: Some(1.0),
                    warn_missing_calibration: true,
                    plot_reduction: 1,
                };
                let (streamed, _) = long_window::analyze(
                    &mut WavStream::open(open()).unwrap(),
                    &mut DspEngine::new(),
                    (0, offset..frames, None),
                    context,
                    &mut loudness_input::ScanBudget::new(),
                    |_| unreachable!("no configured golden"),
                    true,
                    &|| false,
                )
                .unwrap();
                let request = imported::ImportRequest {
                    start_seconds: 0.25,
                    duration_seconds: 9.0,
                    frame_range: Some(imported::ImportFrameRange {
                        start_frame: offset,
                        end_frame: frames,
                    }),
                    use_calibration: true,
                    assignments: vec![imported::ChannelAssignment::Config {
                        wav_channel: 0,
                        config_channel: 0,
                    }],
                };
                let imported =
                    imported::analyze_wav(open(), &config, &calibration, &request, None, || false)
                        .unwrap();
                let archived = archive_metrics::measure_archive(
                    open(),
                    rate,
                    &[0],
                    &config,
                    &calibration,
                    || false,
                )
                .unwrap();
                for other in [&streamed, &imported.channels[0]] {
                    assert_eq!(
                        serde_json::to_value(&other.steady_segment).unwrap(),
                        serde_json::to_value(steady).unwrap()
                    );
                    assert_eq!(other.spl_leq_db, channel.spl_leq_db);
                    assert_eq!(
                        serde_json::to_value(&other.loudness).unwrap(),
                        serde_json::to_value(trace).unwrap()
                    );
                }
                use archive_metrics::ArchiveMetric::*;
                for (metric, expected) in [
                    (SplPeak, channel.spl_max_db),
                    (SplAverage, channel.spl_leq_db),
                    (LoudnessPeak, trace.max_sone),
                    (LoudnessAverage, trace.average_sone),
                ] {
                    let actual = archived
                        .observations
                        .iter()
                        .find(|entry| entry.metric == metric)
                        .map(|entry| entry.value);
                    assert_eq!(actual, expected, "{metric:?}");
                }
            } else {
                assert_eq!(channel.spl_leq_db, Some(a_db.max(b_db)));
                assert_eq!(trace.average_sone, Some(a_sone.max(b_sone)));
            }
            if mode == "separate_segments" {
                assert_eq!((a.spl_pass, b.spl_pass), (Some(true), Some(false)));
                assert_eq!(result.judgment.status, JudgmentStatus::Ng);
            } else {
                assert_eq!(result.judgment.status, JudgmentStatus::Ok);
            }
        }
        config["channels"][0]["steady_segment_config"]["enabled"] = json!(false);
        let disabled = run(&config);
        assert_eq!(disabled.judgment.status, JudgmentStatus::NotConfigured);
        assert_eq!(
            disabled.channels[0].steady_segment.as_ref().unwrap().status,
            SteadySegmentStatus::Disabled
        );
        config["channels"][0]
            .as_object_mut()
            .unwrap()
            .remove("steady_segment_config");
        let legacy = run(&config);
        assert!(legacy.channels[0].steady_segment.is_none());
        assert_eq!(
            disabled.channels[0].spl_max_db,
            legacy.channels[0].spl_max_db
        );
        assert!(legacy.channels[0].spl_max_db.unwrap() > 70.0);
    }

    #[test]
    fn separate_steady_segment_results_serialize_enabled_bounds_on_all_pass() {
        let (dir, window, mut config) = steady_segment_recording();
        let path = dir.path().join("steady.wav");
        let run = |config: &Value| analyze_steady_fixture(&path, config, window.clone());
        config["channels"][0]["loudness_unit"] = json!("phon");
        let settings = &mut config["channels"][0]["steady_segment_config"];
        settings["aggregation_mode"] = json!("separate_segments");
        settings["segment3_limits"] = json!({"spl_lower_enabled":true,"spl_lower_limit":40.0,
            "spl_upper_enabled":true,"spl_upper_limit":90.0,"loudness_upper_enabled":true,"loudness_upper_limit":95.0});
        settings["segment4_limits"] = json!({"spl_upper_enabled":true,"spl_upper_limit":91.0,
            "loudness_lower_enabled":true,"loudness_lower_limit":20.0,"loudness_upper_enabled":true,"loudness_upper_limit":96.0});
        let passing = run(&config);
        assert_eq!(passing.judgment.status, JudgmentStatus::Ok);
        let steady = serde_json::to_value(&passing.channels[0].steady_segment).unwrap();
        let (a, b) = (&steady["segment3"], &steady["segment4"]);
        assert_eq!(a["spl_lower_limit"], 40.0);
        assert_eq!(a["spl_upper_limit"], 90.0);
        assert!(a.get("loudness_lower_limit").is_none());
        assert_eq!(a["loudness_upper_limit"], 95.0);
        assert!(b.get("spl_lower_limit").is_none());
        assert_eq!(b["spl_upper_limit"], 91.0);
        assert_eq!(b["loudness_lower_limit"], 20.0);
        assert_eq!(b["loudness_upper_limit"], 96.0);
        assert_eq!(b["loudness_unit"], "phon");
        config["channels"][0]["steady_segment_config"]["aggregation_mode"] =
            json!("max_of_segments");
        let max = run(&config);
        let steady = serde_json::to_value(&max.channels[0].steady_segment).unwrap();
        for segment in ["segment3", "segment4"] {
            for key in [
                "spl_lower_limit",
                "spl_upper_limit",
                "loudness_lower_limit",
                "loudness_upper_limit",
            ] {
                assert!(steady[segment].get(key).is_none());
            }
        }
        serde_json::from_value::<ChannelSteadySegmentAnalysis>(steady).unwrap();
    }

    #[test]
    fn loudness_only_limits_use_calibrated_prefix_and_compare_in_sones() {
        let temp = tempfile::tempdir().unwrap();
        let analyze = |manifest: &CaptureManifest| {
            analyze_recording(File::open(&manifest.wav_path).unwrap(), manifest, || false).unwrap()
        };
        let mut manifest = loudness_fixture(temp.path(), 44_100, 1_000.0, 60.0);
        #[cfg(windows)]
        assert!(judgment::has_supported_limit_candidate(
            &manifest.config_snapshot
        ));

        let result = analyze(&manifest);
        let loudness = result.channels[0].loudness.as_ref().unwrap();
        assert_eq!(result.judgment.status, JudgmentStatus::Ok);
        assert_eq!(result.judgment.checks.len(), 2);
        assert_eq!(loudness.unit, "phon");
        assert_eq!(loudness.times_sec[0], 0.4);
        assert!(loudness
            .times_sec
            .iter()
            .all(|&time| (0.4..0.9).contains(&time)));
        assert!((loudness.values[0] - 60.0648).abs() < 1.0);
        assert!((loudness.average_sone.unwrap() - 4.018).abs() < 0.25);
        assert_eq!(
            loudness.average,
            crate::loudness_units::LoudnessUnit::Phon.from_sone(loudness.average_sone.unwrap())
        );

        manifest.config_snapshot["channels"][0]["loudness_average_upper_limit"] = json!(58.0);
        let exceeded = analyze(&manifest);
        assert_eq!(exceeded.judgment.status, JudgmentStatus::Ng);
        assert_eq!(
            exceeded.judgment.checks[1].metric,
            JudgmentMetric::LoudnessAverage
        );
        assert_eq!(exceeded.judgment.checks[1].status, CheckStatus::Ng);

        // Pre-feature snapshots can carry the legacy invalid loudness setting.
        manifest.config_snapshot["channels"][0]
            .as_object_mut()
            .unwrap()
            .remove("steady_segment_config");
        manifest.config_snapshot["channels"][0]["loudness_unit"] = json!("invalid");
        let invalid = analyze(&manifest);
        assert!(invalid.channels[0].loudness.is_none());
        assert_eq!(invalid.judgment.status, JudgmentStatus::Unavailable);

        manifest.config_snapshot["channels"][0]["loudness_unit"] = json!("sone");
        manifest.calibration_snapshot["In6"]["deviation_value"] = json!("0");
        let uncalibrated = analyze(&manifest);
        assert!(uncalibrated.channels[0].loudness.is_none());
        assert_eq!(uncalibrated.judgment.status, JudgmentStatus::Unavailable);
    }

    #[test]
    fn high_band_loudness_agrees_across_44100_and_96000_hz_sources() {
        let temp = tempfile::tempdir().unwrap();
        for rate in [44_100, 96_000] {
            let manifest = loudness_fixture(temp.path(), rate, 10_000.0, 75.0);
            let result =
                analyze_recording(File::open(&manifest.wav_path).unwrap(), &manifest, || false)
                    .unwrap();
            let loudness = result.channels[0].loudness.as_ref().unwrap();
            assert!(
                (loudness.average_sone.unwrap() - 6.14847).abs() < 0.35,
                "{rate} Hz: {loudness:?}"
            );
        }
    }

    #[test]
    fn analysis_uses_frozen_channel_order_window_and_microphone_sensitivity() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = fixture(temp.path());
        let report =
            analyze_recording(File::open(&manifest.wav_path).unwrap(), &manifest, || false)
                .unwrap();
        assert_eq!((report.start_frame, report.end_frame), (200, 1_000));
        let sound = &report.channels[0];
        assert!(sound.calibrated);
        assert_eq!(sound.source_channel, 5);
        assert_eq!(sound.role, ChannelRole::Sound);
        assert!(sound
            .waveform
            .iter()
            .all(|point| point.min >= -0.25 && point.max <= 0.25));
        let expected_leq = 20.0 * (0.5 / 2.0_f64.sqrt() / PRESSURE_REFERENCE).log10();
        assert!((sound.spl_leq_db.unwrap() - expected_leq).abs() < 0.000001);
        assert_eq!(sound.spl_trace.as_ref().unwrap().times_sec.len(), 2);
        let spectrum = sound.fft.as_ref().unwrap();
        assert_eq!(spectrum.unit, "dB_SPL");
        let peak = spectrum
            .levels_db
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
            .unwrap()
            .0;
        assert_eq!(spectrum.frequencies_hz[peak], 1_000.0);
        assert!(sound.stft.as_ref().unwrap().times_sec[0] > 0.025);
        assert!(sound.octave.is_some());
        assert!(sound
            .warnings
            .iter()
            .any(|message| message.contains("黄金样本")));
        let vibration = &report.channels[1];
        assert_eq!(vibration.source_channel, 0);
        assert_eq!(vibration.role, ChannelRole::Vibration);
        assert!(vibration.spl_leq_db.is_none() && vibration.spl_trace.is_none());
        assert!(vibration.loudness.is_none());
        let vibration = vibration.vibration.as_ref().unwrap();
        assert!(vibration
            .frequency_times_sec
            .iter()
            .all(|&time| time >= 0.025));
        assert!(vibration
            .dominant_frequency_hz
            .is_some_and(|freq| (freq - 125.0).abs() < 5.0));
    }

    #[cfg(windows)]
    fn reference_fixture(root: &Path) -> std::path::PathBuf {
        std::fs::create_dir_all(root).unwrap();
        let path = root.join("channel_5_reference.wav");
        let mut writer = WavStore::create_new(
            &path,
            WavSpec {
                sample_rate: RATE,
                channels: 1,
                expected_frames: 800,
            },
        )
        .unwrap();
        let samples: Vec<_> = (0..800)
            .map(|frame| {
                (0.125 * (TAU * 1_000.0 * f64::from(frame) / f64::from(RATE)).sin()) as f32
            })
            .collect();
        writer.append(&samples).unwrap();
        assert_eq!(writer.finish(FinishMode::Complete).durable_frames, 800);
        path
    }

    #[cfg(windows)]
    #[test]
    fn mono_legacy_reference_supports_delta_and_absolute_limits_with_one_pinned_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("golden_samples");
        let reference = reference_fixture(&root.join("config_1"));
        let mut manifest = fixture(temp.path());
        manifest.judgment_ai_required = Some(false);
        manifest.config_snapshot["input_device_samplerate"] = json!(RATE);
        manifest.config_snapshot["channels"][0] = json!({
            "channel_index":5, "fft_nfft":64, "fft_weighting":"Z",
            "oct_weighting":"Z", "fft_golden_mode":"delta",
            "oct_golden_mode":"absolute", "oct_show_golden_overlay":true,
            "golden_sample_path": reference,
            "golden_sample_source_channel":7,
            "golden_sample_start_sample":512, "golden_sample_start_ms":64,
            "golden_sample_duration_ms":100, "golden_sample_num_samples":800,
            "golden_sample_sample_rate":8000.0,
            "fft_band_limits":[{"kind":"upper","points":[{"freq":950.0,"limit":5.9},{"freq":1050.0,"limit":5.9}]}],
            "oct_band_limits":[{"kind":"upper","points":[{"freq":950.0,"limit":6.1},{"freq":1050.0,"limit":6.1}]}],
        });
        let mut references = GoldenSamples::new(Some(&root));
        let report = analyze_with_golden(
            File::open(&manifest.wav_path).unwrap(),
            &manifest,
            &mut references,
            &OfflineSource::default(),
            AnalysisOptions::default(),
            || false,
        )
        .unwrap();
        // Measured and golden samples encode the same tone at a 2:1 ratio.
        let expected_difference = 20.0 * 2.0_f64.log10();
        let mut checks = report.judgment.checks.iter();
        assert_eq!(report.judgment.status, JudgmentStatus::Ng);
        assert_eq!(checks.next().unwrap().status, CheckStatus::Ng);
        assert_eq!(checks.next().unwrap().status, CheckStatus::Ok);
        assert_eq!(report.channels[0].source_channel, 5);
        let fft = report.channels[0].fft.as_ref().unwrap();
        let at_tone = |series: &FrequencySeries| {
            series
                .frequencies_hz
                .iter()
                .position(|&frequency| (frequency - 1000.).abs() < 0.001)
                .unwrap()
        };
        assert_eq!(fft.golden_mode, Some("delta"));
        assert_eq!(fft.unit, "dB");
        assert!(fft.golden_levels_db.is_none());
        assert!((fft.levels_db[at_tone(fft)].unwrap() - expected_difference).abs() < 0.00001);
        let octave = report.channels[0].octave.as_ref().unwrap();
        let golden = octave.golden_levels_db.as_ref().unwrap();
        assert_eq!(octave.golden_mode, Some("absolute"));
        assert_eq!(octave.unit, "dB_SPL");
        assert_eq!(golden.len(), octave.frequencies_hz.len());
        assert!(
            (octave.levels_db[at_tone(octave)].unwrap()
                - golden[at_tone(octave)].unwrap()
                - expected_difference)
                .abs()
                < 0.00001
        );
        // One reference is shared by both transforms and remains pinned.
        assert_eq!(references.pinned.len(), 1);
        assert!(File::options().write(true).open(&reference).is_err());
        drop(references);
        assert!(File::options().write(true).open(&reference).is_ok());

        let staged = reference_fixture(&root.join("staged"));
        let outside = reference_fixture(&temp.path().join("outside"));
        for path in [staged, outside] {
            manifest.config_snapshot["channels"][0]["golden_sample_path"] = json!(path);
            let unavailable = analyze_with_golden(
                File::open(&manifest.wav_path).unwrap(),
                &manifest,
                &mut GoldenSamples::new(Some(&root)),
                &OfflineSource::default(),
                AnalysisOptions::default(),
                || false,
            )
            .unwrap();
            assert_eq!(unavailable.judgment.status, JudgmentStatus::Unavailable);
            assert!(unavailable.channels[0]
                .fft
                .as_ref()
                .unwrap()
                .golden_mode
                .is_none());
            assert!(unavailable.channels[0]
                .octave
                .as_ref()
                .unwrap()
                .golden_levels_db
                .is_none());
        }
    }

    #[test]
    fn rejects_mismatched_or_missing_frozen_configuration_and_cancels_in_window() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = fixture(temp.path());
        let read = || File::open(&manifest.wav_path).unwrap();
        let checks = Cell::new(0);
        assert!(matches!(
            analyze_recording(read(), &manifest, || {
                checks.set(checks.get() + 1);
                checks.get() > 1
            }),
            Err(AnalysisError::Cancelled)
        ));
        manifest.config_snapshot["selected_channels"] = json!([0, 5]);
        assert!(matches!(
            analyze_recording(read(), &manifest, || false),
            Err(AnalysisError::Unavailable(
                "冻结配置的物理通道与 WAV 列不一致"
            ))
        ));
        manifest.config_snapshot["selected_channels"] = json!([5, 0]);
        manifest.config_snapshot["analysis_duration"] = Value::Null;
        assert!(matches!(
            analyze_recording(read(), &manifest, || false),
            Err(AnalysisError::Unavailable("冻结配置缺少有效的分析时长"))
        ));
    }

    #[test]
    fn automatic_limits_follow_the_calibrated_window_and_ignore_vibration_checks() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = fixture(temp.path());
        manifest.judgment_ai_required = Some(false);
        manifest.config_snapshot["channels"] = json!([
            {
                "channel_index":5, "spl_weighting":"Z", "oct_weighting":"Z", "fft_nfft":64,
                "spl_upper_enabled":true, "spl_upper_limit":90.0,
                "spl_lower_enabled":false, "spl_lower_limit":"ignored disabled value",
                "spl_average_lower_enabled":true, "spl_average_lower_limit":80.0,
                "fft_show_golden_overlay":true,
                "fft_band_limits":[{"kind":"upper","points":[{"freq":900.,"limit":100.},{"freq":1100.,"limit":100.}]}],
                "oct_band_limits":[{"freq":800.,"lower":-100.,"upper":110.},{"freq":1250.,"lower":-100.,"upper":110.}]
            },
            {"channel_index":0, "loudness_upper_enabled":true, "loudness_upper_limit":0.0}
        ]);
        let analyze = |manifest: &CaptureManifest| {
            analyze_recording(File::open(&manifest.wav_path).unwrap(), manifest, || false).unwrap()
        };
        let passing = analyze(&manifest);
        assert_eq!(passing.judgment.status, JudgmentStatus::Ok);
        assert_eq!(passing.judgment.checks.len(), 4);
        assert!(passing
            .judgment
            .checks
            .iter()
            .all(|check| check.source_channel == Some(5) && check.status == CheckStatus::Ok));

        manifest.config_snapshot["channels"][0]["spl_upper_limit"] = json!(70.0);
        let failing = analyze(&manifest);
        assert_eq!(failing.judgment.status, JudgmentStatus::Ng);
        assert!(failing
            .judgment
            .checks
            .iter()
            .any(|check| check.metric == JudgmentMetric::Spl && check.status == CheckStatus::Ng));
    }

    #[test]
    fn automatic_limits_use_fft_bins_that_chart_projection_omits() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = fixture(temp.path());
        manifest.judgment_ai_required = Some(false);
        let analyze = |manifest: &CaptureManifest| {
            analyze_recording(File::open(&manifest.wav_path).unwrap(), manifest, || false).unwrap()
        };
        manifest.config_snapshot["channels"][0]["fft_nfft"] = json!(8192);
        manifest.config_snapshot["channels"][0]["fft_golden_mode"] = json!("off");
        let baseline = analyze(&manifest);
        assert_eq!(baseline.judgment.status, JudgmentStatus::NotConfigured);
        let fft = baseline.channels[0].fft.as_ref().unwrap();
        assert_eq!(fft.axis_scale, Some("linear"));
        let plotting = &fft.frequencies_hz;
        let target = (1004..1044)
            .map(|bin| f64::from(bin) * f64::from(RATE) / 8192.0)
            .find(|frequency| !plotting.contains(frequency))
            .unwrap();
        manifest.config_snapshot["channels"][0]["fft_band_limits"] = json!([
            {"kind":"upper","points":[{"freq":target-0.2,"limit":-200.0},{"freq":target+0.2,"limit":-200.0}]}
        ]);
        for mode in ["linear", "log"] {
            manifest.config_snapshot["channels"][0]["fft_x_axis_scale"] = json!(mode);
            let report = analyze(&manifest);
            assert_eq!(
                report.channels[0].fft.as_ref().unwrap().axis_scale,
                Some(mode)
            );
            assert_eq!(report.judgment.status, JudgmentStatus::Ng);
            assert_eq!(report.judgment.checks[0].metric, JudgmentMetric::Fft);
            assert!(report.judgment.checks[0]
                .detail
                .as_ref()
                .unwrap()
                .contains(&format!("{target:.2} Hz")));
        }
    }

    #[test]
    fn logarithmic_fft_preserves_its_positive_domain_and_shared_reference_bins() {
        let frequencies: Vec<_> = (0..=FFT_POINTS * 2).map(|bin| bin as f64 / 8.0).collect();
        let mut intensity: Vec<_> = (0..frequencies.len()).map(|bin| bin as f64).collect();
        intensity[0] = 100_000.0;
        let measured = Spectrum {
            frequencies: frequencies.clone(),
            levels_db: intensity,
        };
        let reference = Spectrum {
            levels_db: (0..frequencies.len())
                .map(|bin| 200.0 + bin as f64)
                .collect(),
            frequencies,
        };
        let projected = frequency_series(
            &measured,
            "Z",
            false,
            Some("log"),
            Some(&reference),
            GoldenMode::Absolute,
            true,
            FFT_POINTS,
        );
        assert_eq!(projected.axis_scale, Some("log"));
        assert_eq!(projected.frequencies_hz.first(), Some(&0.125));
        assert_eq!(
            projected.frequencies_hz.last(),
            reference.frequencies.last()
        );
        assert!(projected.frequencies_hz.len() <= FFT_POINTS);
        let golden = projected.golden_levels_db.unwrap();
        assert_eq!(golden.len(), projected.frequencies_hz.len());
        for ((frequency, level), reference_level) in projected
            .frequencies_hz
            .iter()
            .zip(&projected.levels_db)
            .zip(golden)
        {
            assert!(*frequency > 0.0);
            let physical_bin = frequency * 8.0;
            assert_eq!(*level, Some(physical_bin));
            assert_eq!(reference_level, Some(200.0 + physical_bin));
        }
    }

    #[cfg(windows)]
    #[test]
    fn digest_gate_rejects_same_length_audio_changes_and_stops_when_cancelled() {
        use std::io::Cursor;

        let temp = tempfile::tempdir().unwrap();
        let manifest = fixture(temp.path());
        let bytes = std::fs::read(&manifest.wav_path).unwrap();
        let mut reader = Cursor::new(bytes.clone());
        verify_judgment_wav(&manifest, &mut reader, &|| false).unwrap();

        let mut changed = bytes;
        *changed.last_mut().unwrap() ^= 1;
        let mut reader = Cursor::new(changed);
        assert!(matches!(
            verify_judgment_wav(&manifest, &mut reader, &|| false),
            Err(AnalysisError::Manifest(_))
        ));

        let checks = Cell::new(0);
        assert!(matches!(
            verify_judgment_wav(&manifest, &mut reader, &|| {
                checks.set(checks.get() + 1);
                checks.get() == 7
            }),
            Err(AnalysisError::Cancelled)
        ));
    }

    #[test]
    fn unsupported_and_unavailable_criteria_do_not_become_automatic_passes() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = fixture(temp.path());
        let analyze = |manifest: &CaptureManifest| {
            analyze_recording(File::open(&manifest.wav_path).unwrap(), manifest, || false).unwrap()
        };
        manifest.config_snapshot["channels"][0]["spl_average_upper_enabled"] = json!(true);
        manifest.config_snapshot["channels"][0]["spl_average_upper_limit"] = json!(100.0);
        for ai_required in [None, Some(true)] {
            manifest.judgment_ai_required = ai_required;
            let result = analyze(&manifest);
            assert_eq!(result.judgment.status, JudgmentStatus::Unavailable);
            assert_eq!(result.judgment.checks[0].status, CheckStatus::Ok);
            assert_eq!(result.judgment.checks[1].metric, JudgmentMetric::Ai);
        }

        manifest.judgment_ai_required = Some(false);
        manifest.calibration_snapshot["In6"]["deviation_value"] = json!("0");
        let uncalibrated = analyze(&manifest);
        assert_eq!(uncalibrated.judgment.status, JudgmentStatus::Unavailable);
        assert!(uncalibrated.channels[0].spl_leq_db.is_none());
        manifest.calibration_snapshot["In6"]["deviation_value"] = json!("2.0");
        manifest.config_snapshot["channels"][0]["fft_golden_mode"] = json!(" ABSOLUTE ");
        manifest.config_snapshot["channels"][0]["fft_band_limits"] = json!([
            {"kind":"upper","points":[{"freq":900.,"limit":200.},{"freq":1100.,"limit":200.}]}
        ]);
        manifest.config_snapshot["channels"][0]["loudness_average_upper_enabled"] = json!(true);
        manifest.config_snapshot["channels"][0]["loudness_average_upper_limit"] = json!(-1.0);
        let result = analyze(&manifest);
        assert_eq!(result.judgment.status, JudgmentStatus::Unavailable);
        assert_eq!(result.judgment.checks.len(), 3);
        for metric in [JudgmentMetric::Fft, JudgmentMetric::LoudnessAverage] {
            assert!(result
                .judgment
                .checks
                .iter()
                .any(|check| check.metric == metric && check.status == CheckStatus::Unavailable));
        }

        manifest.config_snapshot["channels"][0]["fft_golden_mode"] = json!("off");
        manifest.config_snapshot["channels"][0]["loudness_average_upper_enabled"] = json!(false);
        manifest.config_snapshot["channels"][0]["fft_band_limits"] = json!([
            {"kind":"upper","points":[{"freq":8001.,"limit":200.},{"freq":8100.,"limit":200.}]}
        ]);
        let uncovered = analyze(&manifest);
        assert_eq!(uncovered.judgment.status, JudgmentStatus::Unavailable);
        assert_eq!(
            uncovered.judgment.checks[1].status,
            CheckStatus::Unavailable
        );
    }

    #[test]
    fn chart_projection_keeps_peaks_and_limits_stft_work() {
        assert!(!stft_fits(1_000_000, 1024, 64));
        let (positions, values) =
            peak_buckets(&[0.0, 1.0, 2.0, 3.0], &[-10.0, 1.0, 2.0, -100.0], 2, 0.0);
        assert_eq!(positions, [1.0, 2.0]);
        assert_eq!(values, [Some(1.0), Some(2.0)]);
        let phases = (0..500).map(|time| time as f64).collect::<Vec<_>>();
        let stft = Stft {
            times: phases,
            frequencies: (0..200).map(|freq| freq as f64).collect(),
            levels_db: vec![vec![f64::NEG_INFINITY; 500]; 200],
        };
        let plot = time_frequency_series(stft, 1.0, STFT_TIME_BINS, None);
        assert!(
            plot.times_sec.len() <= STFT_TIME_BINS
                && plot.frequencies_hz.len() <= STFT_FREQUENCY_BINS
        );
        assert!(plot.levels_db.iter().flatten().all(Option::is_none));
    }

    #[test]
    fn parallel_develop_analysis_matches_sequential_bit_for_bit() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = fixture(temp.path());
        manifest.judgment_ai_required = Some(false);
        let sequential = analyze_recording(
            File::open(&manifest.wav_path).unwrap(),
            &manifest,
            || false,
        )
        .unwrap();
        let wav = WavStream::open(File::open(&manifest.wav_path).unwrap()).unwrap();
        let window = analysis_window_frames(
            &manifest.config_snapshot,
            manifest.sample_rate,
            manifest.durable_frames,
        )
        .unwrap();
        let parallel = analyze_develop_pcm(
            wav,
            AcousticFacts {
                audio_id: &manifest.audio_data_id,
                sample_rate: manifest.sample_rate,
                source_channels: &manifest.source_channels,
                config: &manifest.config_snapshot,
                calibration: &manifest.calibration_snapshot,
            },
            window,
            false,
            || false,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&sequential).unwrap(),
            serde_json::to_value(&parallel).unwrap()
        );
    }

    #[test]
    fn develop_10s_2ch_48khz_analysis_parity_and_timing() {
        let rate = 48_000u32;
        let frames = 480_000usize;
        let channels = 2u16;
        let data_bytes = (frames * usize::from(channels) * 2) as u32;
        let mut wav_bytes = Vec::with_capacity(44 + data_bytes as usize);
        wav_bytes.extend_from_slice(b"RIFF");
        wav_bytes.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav_bytes.extend_from_slice(b"WAVEfmt ");
        wav_bytes.extend_from_slice(&16u32.to_le_bytes());
        wav_bytes.extend_from_slice(&1u16.to_le_bytes());
        wav_bytes.extend_from_slice(&channels.to_le_bytes());
        wav_bytes.extend_from_slice(&rate.to_le_bytes());
        wav_bytes.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        wav_bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        wav_bytes.extend_from_slice(&16u16.to_le_bytes());
        wav_bytes.extend_from_slice(b"data");
        wav_bytes.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let t = i as f64 / f64::from(rate);
            let s0 = (0.15 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin() * 32767.0) as i16;
            let s1 = (0.10 * (2.0 * std::f64::consts::PI * 400.0 * t).sin() * 32767.0) as i16;
            wav_bytes.extend_from_slice(&s0.to_le_bytes());
            wav_bytes.extend_from_slice(&s1.to_le_bytes());
        }
        let config = json!({
            "selected_channels": [0, 2],
            "analysis_duration": 9.5,
            "analysis_window_offset_ms": 100,
            "channels": [
                {"channel_index": 0, "stft_nfft": 1024, "fft_nfft": 4096, "stft_overlap": 0.5, "stft_score_enabled": true, "spl_weighting": "A", "spl_time_constant": 0.125, "spl_average_upper_enabled": true, "spl_average_upper_limit": 85.0, "fft_weighting": "Z", "oct_weighting": "A"},
                {"channel_index": 2, "stft_nfft": 1024, "fft_nfft": 4096, "stft_overlap": 0.5, "stft_score_enabled": true, "spl_weighting": "A", "spl_time_constant": 0.125, "fft_weighting": "Z", "oct_weighting": "A"}
            ],
            "result_dashboard_layout": {"version": 2, "columns": 3, "rows": 2, "panels": [
                {"id": "stft_acoustic", "type": "stft", "row": 0, "column": 0, "row_span": 1, "column_span": 1, "channel": "primary_acoustic"},
                {"id": "spectrum_acoustic", "type": "spectrum", "row": 0, "column": 1, "row_span": 1, "column_span": 1, "channel": "primary_acoustic"},
                {"id": "octave_acoustic", "type": "octave", "row": 0, "column": 2, "row_span": 1, "column_span": 1, "channel": "primary_acoustic"}
            ]}
        });
        let calibration = json!({
            "In1": {"deviation_value": 1.0},
            "In3": {"deviation_value": 1.0}
        });
        let facts = AcousticFacts {
            audio_id: "bench-10s",
            sample_rate: rate,
            source_channels: &[0, 2],
            config: &config,
            calibration: &calibration,
        };
        let window = 4_800u64..460_800u64;
        let t0 = std::time::Instant::now();
        let parallel = analyze_develop_pcm(
            WavStream::open(std::io::Cursor::new(&wav_bytes)).unwrap(),
            facts,
            window.clone(),
            false,
            || false,
        )
        .unwrap();
        let par_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("BENCH_10S_2CH_48KHZ_PARALLEL_MS={par_ms:.1}");
        assert_eq!(parallel.channels.len(), 2);
        assert!(parallel.channels[0].stft.is_some());
        assert!(parallel.channels[0].fft.is_some());
        assert!(parallel.channels[0].octave.is_some());
    }

    #[test]
    fn frequency_chart_projects_effective_limit_bounds_even_when_golden_overlay_is_off() {
        let ref_db = 20.0 * PRESSURE_REFERENCE.log10();
        let measured = Spectrum {
            frequencies: vec![100.0, 200.0, 400.0, 800.0],
            levels_db: vec![50.0 + ref_db, 55.0 + ref_db, 60.0 + ref_db, 52.0 + ref_db],
        };
        let golden = Spectrum {
            frequencies: vec![100.0, 200.0, 400.0, 800.0],
            levels_db: vec![48.0 + ref_db, 50.0 + ref_db, 54.0 + ref_db, 49.0 + ref_db],
        };
        let limits = limit_judgment::parse_json_tables(Some(&json!([
            {"kind": "lower", "points": [{"freq": 200.0, "limit": -4.0}, {"freq": 400.0, "limit": -6.0}]},
            {"kind": "upper", "points": [{"freq": 200.0, "limit": 6.0}, {"freq": 400.0, "limit": 8.0}]},
        ])))
        .unwrap();

        // Absolute Golden mode with overlay = false: golden_levels_db is None,
        // yet lower_limits_db and upper_limits_db include limit + golden_reference.
        let absolute_no_overlay = frequency_chart(
            spectrum_csv::SpectrumExport {
                metric: Metric::Octave,
                source_channel: 0,
                role: ChannelRole::Sound,
                calibrated: true,
                weighting: "A",
                mode: GoldenMode::Absolute,
                overlay: false,
                measured: measured.clone(),
                golden: Some(golden.clone()),
                limits: Some(limits.clone()),
            },
            None,
            FFT_POINTS,
        );
        assert!(absolute_no_overlay.golden_levels_db.is_none());
        assert_eq!(
            absolute_no_overlay.lower_limits_db,
            Some(vec![None, Some(46.0), Some(48.0), None])
        );
        assert_eq!(
            absolute_no_overlay.upper_limits_db,
            Some(vec![None, Some(56.0), Some(62.0), None])
        );

        // Delta mode: effective limits are the delta bounds directly.
        let delta = frequency_chart(
            spectrum_csv::SpectrumExport {
                metric: Metric::Octave,
                source_channel: 0,
                role: ChannelRole::Sound,
                calibrated: true,
                weighting: "A",
                mode: GoldenMode::Delta,
                overlay: false,
                measured: measured.clone(),
                golden: Some(golden),
                limits: Some(limits.clone()),
            },
            None,
            FFT_POINTS,
        );
        assert_eq!(
            delta.lower_limits_db,
            Some(vec![None, Some(-4.0), Some(-6.0), None])
        );
        assert_eq!(
            delta.upper_limits_db,
            Some(vec![None, Some(6.0), Some(8.0), None])
        );

        // Absolute mode WITHOUT golden spectrum: limits must be omitted, never raw relative offsets.
        let missing_golden = frequency_chart(
            spectrum_csv::SpectrumExport {
                metric: Metric::Octave,
                source_channel: 0,
                role: ChannelRole::Sound,
                calibrated: true,
                weighting: "A",
                mode: GoldenMode::Absolute,
                overlay: true,
                measured: measured.clone(),
                golden: None,
                limits: Some(limits),
            },
            None,
            FFT_POINTS,
        );
        assert!(missing_golden.lower_limits_db.is_none());
        assert!(missing_golden.upper_limits_db.is_none());

        // Standalone Off mode: standalone absolute bounds.
        let standalone_limits = limit_judgment::parse_json_tables(Some(&json!([
            {"kind": "upper", "points": [{"freq": 100.0, "limit": 70.0}, {"freq": 400.0, "limit": 76.0}]},
        ])))
        .unwrap();
        let standalone = frequency_chart(
            spectrum_csv::SpectrumExport {
                metric: Metric::Octave,
                source_channel: 0,
                role: ChannelRole::Sound,
                calibrated: true,
                weighting: "A",
                mode: GoldenMode::Off,
                overlay: false,
                measured,
                golden: None,
                limits: Some(standalone_limits),
            },
            None,
            FFT_POINTS,
        );
        assert!(standalone.lower_limits_db.is_none());
        assert_eq!(
            standalone.upper_limits_db,
            Some(vec![Some(70.0), Some(72.0), Some(76.0), None])
        );
    }
}
