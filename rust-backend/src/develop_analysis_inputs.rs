//! Translate a frozen develop run and its registered PCM16 geometry into the
//! existing acoustic analyzer, independently of attempt scheduling and storage.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek};
use std::ops::Range;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::legacy_config::{parse_config_channel_roles, validate_frozen_channel_roles, MAX_SELECTED_CHANNELS};
use crate::playback_wav::{Container, Encoding, WavStream};
use crate::record_analysis::{self, AcousticFacts, AnalysisError, RecordAnalysis};

const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
// Same aggregate lane scan allowance used for multichannel WAV review.
const MAX_LANE_SCAN_SAMPLES: u128 = 384_000 * 3_600 * 6 * 6;

/// Facts about one captured WAV from the associated, verified run/audio rows.
#[derive(Clone, Copy, Debug)]
pub struct RegisteredPcmFacts<'a> {
    pub audio_id: &'a str,
    pub config_id: i64,
    pub hardware_id: u64,
    pub sample_rate: u32,
    pub channel_count: u16,
    pub frame_count: u64,
}

#[derive(Debug)]
pub struct FrozenDevelopAnalysis {
    audio_id: String,
    sample_rate: u32,
    frame_count: u64,
    source_channels: Vec<u16>,
    frame_range: Range<u64>,
    config: Value,
    calibration: Value,
    ai_required: bool,
    execution_timeout_seconds: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenEnvelope {
    schema: String,
    config: Value,
    #[serde(rename = "workorder")]
    _workorder: Map<String, Value>,
    channel_mapping: CapturedChannelMap,
    analysis: FrozenExecution,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedChannelMap {
    schema: String,
    channel_order: Vec<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenExecution {
    window_start_seconds: f64,
    window_end_seconds: f64,
    algorithm_revision: String,
    execution_timeout_seconds: f64,
    queue_timeout_seconds: Value,
    toolchain: Value,
    #[serde(default)]
    ai_models: Option<Value>,
    #[serde(default)]
    ai_strategy: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CalibrationEnvelope {
    Managed(ManagedCalibration),
    Missing(MissingCalibration),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedCalibration {
    hardware_id: u64,
    #[serde(rename = "calibration_revision")]
    _calibration_revision: u64,
    #[serde(default)]
    calibration_version: Option<u8>,
    channels: Vec<(u16, bool, u64, Option<f64>)>,
    #[serde(default)]
    channel_standard_spls: Option<Vec<(u16, f64)>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MissingCalibration {
    #[serde(rename = "kind")]
    _kind: MissingKind,
}

#[derive(Deserialize)]
enum MissingKind {
    #[serde(rename = "NONE")]
    None,
}

impl FrozenDevelopAnalysis {
    /// Decode the captured-audio envelope, preserving the physical channel
    /// order and deriving the frame range from the frozen endpoints.
    pub fn decode(
        facts: RegisteredPcmFacts<'_>,
        config_envelope_json: &str,
        calibration_json: &str,
    ) -> Result<Self, AnalysisError> {
        if facts.audio_id.is_empty()
            || facts.config_id <= 0
            || facts.hardware_id == 0
            || facts.sample_rate == 0
            || !(1..=MAX_SELECTED_CHANNELS).contains(&usize::from(facts.channel_count))
            || facts.frame_count == 0
        {
            return Err(AnalysisError::Unavailable("已登记录音的分析几何或身份无效"));
        }
        let envelope: FrozenEnvelope = decode_snapshot(config_envelope_json, "冻结分析配置无效")?;
        let FrozenEnvelope {
            schema,
            config,
            channel_mapping,
            analysis,
            ..
        } = envelope;
        if schema != "analysis-input/v1"
            || config["config_id"].as_i64() != Some(facts.config_id)
            || config["input_hardware_device_id"].as_u64() != Some(facts.hardware_id)
            || config["input_device_samplerate"].as_f64() != Some(f64::from(facts.sample_rate))
            || analysis.algorithm_revision != "legacy-judgment/v1"
            || !positive(analysis.execution_timeout_seconds)
            || !(analysis.queue_timeout_seconds.is_null()
                || analysis
                    .queue_timeout_seconds
                    .as_f64()
                    .is_some_and(positive))
            || !(analysis.toolchain.is_null() || analysis.toolchain.is_object())
            || analysis.ai_models.is_some() != analysis.ai_strategy.is_some()
            || analysis.ai_models.is_some() && analysis.toolchain.is_null()
        {
            return Err(AnalysisError::Unavailable(
                "冻结分析配置与录音身份或算法版本不一致",
            ));
        }
        let source_channels = captured_channels(channel_mapping, &config, facts.channel_count)?;
        let roles = parse_config_channel_roles(&config).map_err(AnalysisError::Unavailable)?;
        validate_frozen_channel_roles(&source_channels, &roles).map_err(AnalysisError::Unavailable)?;
        let frame_range = frame_range(
            analysis.window_start_seconds,
            analysis.window_end_seconds,
            facts.sample_rate,
            facts.frame_count,
        )?;
        let channels = u128::from(facts.channel_count);
        if u128::from(frame_range.end - frame_range.start) * channels * channels
            > MAX_LANE_SCAN_SAMPLES
        {
            return Err(AnalysisError::Unavailable("录音分析区间超出多通道扫描容量"));
        }
        let calibration = decode_calibration(calibration_json, facts.hardware_id)?;
        Ok(Self {
            audio_id: facts.audio_id.to_owned(),
            sample_rate: facts.sample_rate,
            frame_count: facts.frame_count,
            source_channels,
            frame_range,
            config,
            calibration,
            ai_required: !analysis.toolchain.is_null(),
            execution_timeout_seconds: analysis.execution_timeout_seconds,
        })
    }

    pub fn frame_range(&self) -> Range<u64> {
        self.frame_range.clone()
    }

    /// Exact normalized length of the already validated native run window.
    pub fn golden_window_frames(&self) -> u64 {
        self.frame_range.end - self.frame_range.start
    }

    /// Whether a sound-channel limit actually requires a golden reference;
    /// a chart-only overlay alone is not a required business comparison.
    #[cfg(windows)]
    pub fn has_required_goldens(&self) -> Result<bool, AnalysisError> {
        crate::develop_goldens::has_required_goldens(&self.config, &self.source_channels)
    }

    /// Includes optional overlays; this performs no file I/O.
    #[cfg(windows)]
    pub fn has_requested_goldens(&self) -> Result<bool, AnalysisError> {
        crate::develop_goldens::has_requested_goldens(&self.config, &self.source_channels)
    }

    /// Freeze before capture, then bind the returned evidence to the run.
    #[cfg(windows)]
    pub fn freeze_goldens(
        &self,
        managed_root: &std::path::Path,
        cancelled: &impl Fn() -> bool,
    ) -> Result<crate::develop_goldens::DevelopGoldens, AnalysisError> {
        crate::develop_goldens::DevelopGoldens::freeze(
            managed_root,
            &self.config,
            &self.source_channels,
            self.sample_rate,
            self.golden_window_frames(),
            cancelled,
        )
    }

    /// The evidence must come from this exact run's original capture owner.
    #[cfg(windows)]
    pub fn reopen_goldens(
        &self,
        managed_root: &std::path::Path,
        evidence: &crate::develop_goldens::DevelopGoldenEvidence,
        cancelled: &impl Fn() -> bool,
    ) -> Result<crate::develop_goldens::DevelopGoldens, AnalysisError> {
        crate::develop_goldens::DevelopGoldens::reopen(
            managed_root,
            &self.config,
            &self.source_channels,
            self.sample_rate,
            self.golden_window_frames(),
            evidence,
            cancelled,
        )
    }

    pub fn execution_timeout_seconds(&self) -> f64 {
        self.execution_timeout_seconds
    }

    /// The caller must hold the original registered WAV against writes or
    /// replacement and verify any available durable capture seal before
    /// calling. This method revalidates the exact geometry and runs the pure
    /// acoustic checks. It cannot publish an attempt, run AI or provide
    /// independent frozen golden references.
    pub fn analyze_verified_pcm(
        &self,
        source: impl Read + Seek,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<RecordAnalysis, AnalysisError> {
        if cancelled() {
            return Err(AnalysisError::Cancelled);
        }
        record_analysis::analyze_develop_pcm(
            self.open_verified_pcm(source)?,
            self.acoustic_facts(),
            self.frame_range.clone(),
            self.ai_required,
            cancelled,
        )
    }

    pub fn analyze_verified_pcm_options(
        &self,
        source: impl Read + Seek,
        options: record_analysis::AnalysisOptions,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<RecordAnalysis, AnalysisError> {
        if cancelled() {
            return Err(AnalysisError::Cancelled);
        }
        record_analysis::analyze_develop_pcm_options(
            self.open_verified_pcm(source)?, self.acoustic_facts(), self.frame_range(),
            self.ai_required, options, cancelled,
        )
    }

    #[cfg(windows)]
    pub fn compute_verified_pcm_hd_stft(
        &self,
        source: impl Read + Seek,
        source_channel: u16,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(crate::dsp::QuantizedStftGrid, Option<[f64; 2]>), AnalysisError> {
        if cancelled() {
            return Err(AnalysisError::Cancelled);
        }
        let column = self.source_channels.iter().position(|&id| id == source_channel)
            .ok_or(AnalysisError::Unavailable("已登记录音没有所选分析通道"))?;
        let mut wav = self.open_verified_pcm(source)?;
        record_analysis::imported::compute_wav_channel_hd_stft(
            &mut wav, self.frame_range(), column as u16, Some(source_channel),
            &self.config, &self.calibration, cancelled,
        )
    }

    fn acoustic_facts(&self) -> AcousticFacts<'_> {
        AcousticFacts {
            audio_id: &self.audio_id,
            sample_rate: self.sample_rate,
            source_channels: &self.source_channels,
            config: &self.config,
            calibration: &self.calibration,
        }
    }

    /// As above, with references previously frozen and retained for this run.
    /// This does not create a business outcome or validate PLC timing.
    #[cfg(windows)]
    pub fn analyze_verified_pcm_with_goldens(
        &self,
        source: impl Read + Seek,
        goldens: &mut crate::develop_goldens::DevelopGoldens,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<RecordAnalysis, AnalysisError> {
        if cancelled() {
            return Err(AnalysisError::Cancelled);
        }
        record_analysis::analyze_develop_pcm_with_goldens(
            self.open_verified_pcm(source)?, self.acoustic_facts(), self.frame_range(),
            self.ai_required, goldens, cancelled,
        )
    }

    #[cfg(windows)]
    pub fn analyze_verified_pcm_with_goldens_options(
        &self,
        source: impl Read + Seek,
        goldens: &mut crate::develop_goldens::DevelopGoldens,
        options: record_analysis::AnalysisOptions,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<RecordAnalysis, AnalysisError> {
        if cancelled() {
            return Err(AnalysisError::Cancelled);
        }
        record_analysis::analyze_develop_pcm_with_goldens_options(
            self.open_verified_pcm(source)?, self.acoustic_facts(), self.frame_range(),
            self.ai_required, goldens, options, cancelled,
        )
    }

    fn open_verified_pcm<R: Read + Seek>(&self, source: R) -> Result<WavStream<R>, AnalysisError> {
        let mut wav = WavStream::open(source)?;
        let info = wav.info();
        if info.container != Container::Riff
            || info.sample_rate != self.sample_rate
            || usize::from(info.channels) != self.source_channels.len()
            || info.frames != self.frame_count
        {
            return Err(AnalysisError::Unavailable(
                "已登记录音与分析所需的 WAV 几何不一致",
            ));
        }
        match (info.encoding, info.bits_per_sample) {
            (Encoding::Pcm, 16) => wav.restore_develop_pcm16_scale()?,
            (Encoding::Float, 32) => {},
            _ => return Err(AnalysisError::Unavailable("已登记录音需要 PCM16 或 IEEE Float32 WAV")),
        }
        Ok(wav)
    }
}

fn decode_snapshot<T: serde::de::DeserializeOwned>(
    text: &str,
    error: &'static str,
) -> Result<T, AnalysisError> {
    if text.len() > MAX_SNAPSHOT_BYTES {
        return Err(AnalysisError::Unavailable(error));
    }
    serde_json::from_str(text).map_err(|_| AnalysisError::Unavailable(error))
}

fn captured_channels(
    mapping: CapturedChannelMap,
    config: &Value,
    wav_channels: u16,
) -> Result<Vec<u16>, AnalysisError> {
    let invalid = || AnalysisError::Unavailable("冻结物理通道与已登记 WAV 列不一致");
    if mapping.schema != "audio-channel-map/v1"
        || mapping.channel_order.len() != usize::from(wav_channels)
    {
        return Err(invalid());
    }
    let selected = mapping
        .channel_order
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    if selected.len() != mapping.channel_order.len() {
        return Err(invalid());
    }
    let configured_selection = config["selected_channels"].as_array().ok_or_else(invalid)?;
    if configured_selection.len() != selected.len()
        || configured_selection
            .iter()
            .map(|channel| channel.as_u64().and_then(|value| u16::try_from(value).ok()))
            .collect::<Option<BTreeSet<_>>>()
            .as_ref()
            != Some(&selected)
    {
        return Err(invalid());
    }
    let mut configured = BTreeSet::new();
    for channel in config["channels"].as_array().ok_or_else(invalid)? {
        let index = channel["channel_index"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .ok_or_else(invalid)?;
        if selected.contains(&index) && !configured.insert(index) {
            return Err(invalid());
        }
    }
    if configured != selected {
        return Err(invalid());
    }
    Ok(mapping.channel_order)
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

/// Convert validated, nonnegative seconds to frames. An undershoot of at most
/// `1e-11 * max(|nearest_frame|, 1)` frames snaps to the integer boundary;
/// other fractional frames truncate. This relative tolerance absorbs floating-
/// point drift as frame indices grow, at the cost of also snapping genuine
/// fractional endpoints inside the tolerance.
pub fn seconds_to_frame(seconds: f64, rate: u32) -> u64 {
    let product = seconds * f64::from(rate);
    let nearest = product.round_ties_even();
    let tolerance = 1e-11 * nearest.abs().max(1.0);
    if nearest > product && (nearest - product) <= tolerance {
        nearest as u64
    } else {
        product as u64
    }
}

fn frame_range(start: f64, end: f64, rate: u32, frames: u64) -> Result<Range<u64>, AnalysisError> {
    if !start.is_finite() || start < 0.0 || !end.is_finite() || end <= start {
        return Err(AnalysisError::Unavailable("冻结分析区间无效"));
    }
    if end > frames as f64 / f64::from(rate) {
        return Err(AnalysisError::Unavailable("已登记录音未覆盖冻结分析区间"));
    }
    let start_frame = seconds_to_frame(start, rate);
    let end_frame = seconds_to_frame(end, rate).min(frames);
    if start_frame >= end_frame {
        return Err(AnalysisError::Unavailable("冻结分析区间不含完整样本帧"));
    }
    Ok(start_frame..end_frame)
}

/// Linear gain of a legacy (full-scale referenced) managed calibration.
pub fn managed_correction_pa_per_v(correction_db: f64) -> Option<f64> {
    correction_gain(correction_db, 400.0)
}

/// Linear Pa/V gain of a physical-voltage calibration, including migrated values.
pub fn voltage_correction_pa_per_v(correction_db: f64) -> Option<f64> {
    correction_gain(correction_db, 520.0)
}

fn correction_gain(correction_db: f64, limit: f64) -> Option<f64> {
    (-limit..=limit)
        .contains(&correction_db)
        .then(|| crate::dsp::REF_PRESSURE * 10.0_f64.powf(correction_db / 20.0))
}

#[cfg(test)]
#[test]
fn develop_analysis_inputs_decodes_versioned_calibration_bounds() {
    for (version, db, available) in [(1, 520.0, false), (2, 520.0, true), (2, -520.0, true)] {
        let snapshot = serde_json::json!({"hardware_id":1,"calibration_revision":1,
            "channels":[[0,true,1,db]],"calibration_version":version});
        let channels = frozen_channel_calibrations(&snapshot).unwrap();
        assert_eq!(channels[&0].v2pa_factor.is_some(), available);
    }
    let snapshot = serde_json::json!({"hardware_id":1,"calibration_revision":1,
        "channels":[[0,true,1,0.0]],"calibration_version":3});
    assert!(matches!(frozen_channel_calibrations(&snapshot), Err(AnalysisError::Unavailable(_))));
}

const INVALID_CALIBRATION: &str = "冻结麦克风校准无效或与录音硬件不一致";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrozenChannelCalibration {
    pub trusted: bool,
    pub correction_db: Option<f64>,
    pub v2pa_factor: Option<f64>,
    pub standard_spl: Option<f64>,
}

/// Decode an already-frozen capture snapshot, keyed by physical input channel.
/// A missing calibration snapshot (`kind: NONE`) has no channel entries.
pub fn frozen_channel_calibrations(
    snapshot: &Value,
) -> Result<BTreeMap<u16, FrozenChannelCalibration>, AnalysisError> {
    let calibration = CalibrationEnvelope::deserialize(snapshot)
        .map_err(|_| AnalysisError::Unavailable(INVALID_CALIBRATION))?;
    Ok(calibration.into_channels(None)?.into_iter().collect())
}

impl CalibrationEnvelope {
    fn into_channels(
        self,
        hardware_id: Option<u64>,
    ) -> Result<Vec<(u16, FrozenChannelCalibration)>, AnalysisError> {
        let invalid = || AnalysisError::Unavailable(INVALID_CALIBRATION);
        let Self::Managed(calibration) = self else {
            return Ok(Vec::new());
        };
        let gain = match calibration.calibration_version {
            None | Some(1) => managed_correction_pa_per_v,
            Some(2) => voltage_correction_pa_per_v,
            _ => return Err(invalid()),
        };
        if hardware_id.is_some_and(|id| id != calibration.hardware_id) {
            return Err(invalid());
        }
        let mut standard_spls = BTreeMap::new();
        for (channel, spl) in calibration.channel_standard_spls.into_iter().flatten() {
            if !spl.is_finite() || standard_spls.insert(channel, spl).is_some() {
                return Err(invalid());
            }
        }
        let mut seen = BTreeSet::new();
        calibration
            .channels
            .into_iter()
            .map(|(channel, trusted, _, correction_db)| {
                if !seen.insert(channel) {
                    return Err(invalid());
                }
                Ok((
                    channel,
                    FrozenChannelCalibration {
                        trusted,
                        correction_db,
                        v2pa_factor: correction_db
                            .filter(|_| trusted)
                            .and_then(gain),
                        standard_spl: standard_spls.get(&channel).copied(),
                    },
                ))
            })
            .collect()
    }
}

fn decode_calibration(text: &str, hardware_id: u64) -> Result<Value, AnalysisError> {
    let calibration: CalibrationEnvelope = decode_snapshot(text, INVALID_CALIBRATION)?;
    let mut gains = Map::new();
    for (channel, calibration) in calibration.into_channels(Some(hardware_id))? {
        if let Some(gain) = calibration.v2pa_factor {
            gains.insert(
                format!("In{}", u32::from(channel) + 1),
                json!({ "deviation_value": gain }),
            );
        }
    }
    Ok(Value::Object(gains))
}

#[cfg(test)]
mod tests {
    #[test]
    fn managed_calibration_gives_the_standard_pressure_from_measured_dbfs() {
        let rms = 0.1_f64;
        let correction_db = 94.0 - 20.0 * rms.log10();
        let pressure = managed_correction_pa_per_v(correction_db).unwrap() * rms;
        assert!((20.0 * (pressure / crate::dsp::REF_PRESSURE).log10() - 94.0).abs() < 1e-10);
        assert_eq!(
            managed_correction_pa_per_v(0.0),
            Some(crate::dsp::REF_PRESSURE)
        );
        assert!(managed_correction_pa_per_v(f64::NAN).is_none());
    }

    use super::*;
    use crate::record_analysis::JudgmentStatus;
    use std::io::Cursor;

    fn facts() -> RegisteredPcmFacts<'static> {
        RegisteredPcmFacts {
            audio_id: "c00d1400-7c99-42d6-8cf3-7ee579d9377e",
            config_id: 12,
            hardware_id: 7,
            sample_rate: 1000,
            channel_count: 3,
            frame_count: 6,
        }
    }

    fn envelope() -> Value {
        json!({
            "schema": "analysis-input/v1",
            "config": {
                "config_id": 12, "input_hardware_device_id": 7,
                "input_device_samplerate": 1000, "selected_channels": [0, 2, 4],
                "analysis_window_offset_ms": 0, "analysis_duration": 0.006,
                "channels": [
                    {"channel_index": 0, "fft_nfft": 8, "stft_nfft": 4},
                    {"channel_index": 2, "fft_nfft": 8, "stft_nfft": 4},
                    {
                        "channel_index": 4, "fft_nfft": 8, "stft_nfft": 4,
                        "spl_weighting": "Z",
                        "spl_average_lower_enabled": true, "spl_average_lower_limit": -10.0
                    }
                ]
            },
            "workorder": {},
            "channel_mapping": {"schema": "audio-channel-map/v1", "channel_order": [4, 0, 2]},
            "analysis": {
                "window_start_seconds": 0.001, "window_end_seconds": 0.005,
                "algorithm_revision": "legacy-judgment/v1", "execution_timeout_seconds": 30.0,
                "queue_timeout_seconds": null, "toolchain": null
            }
        })
    }

    const CALIBRATION: &str = r#"{
        "hardware_id":7,"calibration_revision":3,
        "channels":[[0,false,1,2.5],[2,true,1,0.0],[4,true,3,-2.0]]
    }"#;

    fn pcm16() -> Cursor<Vec<u8>> {
        let samples = [
            5i16, 10, 500, 32767, 100, 50, 0, -100, 50, -32768, 200, 50, 0, -200, 50, 3, 333, 500,
        ];
        let bytes = (samples.len() * 2) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(3_u16.to_le_bytes());
        wav.extend(1000_u32.to_le_bytes());
        wav.extend(6000_u32.to_le_bytes());
        wav.extend(6_u16.to_le_bytes());
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        for sample in samples {
            wav.extend(sample.to_le_bytes());
        }
        Cursor::new(wav)
    }

    #[test]
    fn task4_captured_decode_validates_frozen_roles_and_six_lane_budget() {
        let mut snapshot = envelope();
        let order = [7, 3, 6, 2, 1, 0];
        snapshot["config"]["selected_channels"] = json!(order);
        snapshot["channel_mapping"]["channel_order"] = json!(order);
        snapshot["config"]["channels"] = json!(order.map(|index| json!({"channel_index":index})));
        snapshot["config"]["input_device_samplerate"] = json!(384_000);
        snapshot["analysis"]["window_start_seconds"] = json!(0.0);
        snapshot["analysis"]["window_end_seconds"] = json!(3_600.0);
        let wide = RegisteredPcmFacts { channel_count: 6, frame_count: 384_000 * 3_600 + 1, sample_rate: 384_000, ..facts() };
        let decode = |input, snapshot: &Value| FrozenDevelopAnalysis::decode(input, &snapshot.to_string(), CALIBRATION);
        assert_eq!(decode(wide, &snapshot).unwrap().frame_range(), 0..384_000 * 3_600);
        snapshot["analysis"]["window_end_seconds"] = json!(wide.frame_count as f64 / 384_000.0);
        assert!(matches!(decode(wide, &snapshot), Err(AnalysisError::Unavailable("录音分析区间超出多通道扫描容量"))));
    }

    #[test]
    fn task4_captured_decode_rejects_invalid_frozen_roles() {
        let mut snapshot = envelope();
        snapshot["config"]["selected_channels"] = json!([0, 1]);
        snapshot["config"]["channels"] = json!([{"channel_index":0},{"channel_index":1}]);
        snapshot["channel_mapping"]["channel_order"] = json!([0, 1]);
        for (list, primary) in [(json!("bad"), 0), (json!([]), 0), (json!([7]), 7), (json!([0,1]), 0)] {
            snapshot["config"]["vibration_channel_indices"] = list;
            snapshot["config"]["vibration_view_channel_index"] = json!(primary);
            assert!(FrozenDevelopAnalysis::decode(RegisteredPcmFacts { channel_count: 2, ..facts() }, &snapshot.to_string(), CALIBRATION).is_err(), "{snapshot}");
        }
    }

    #[test]
    fn captured_window_and_calibration_drive_real_dsp_on_physical_columns() {
        let frozen =
            FrozenDevelopAnalysis::decode(facts(), &envelope().to_string(), CALIBRATION).unwrap();
        assert_eq!(frozen.frame_range(), 1..5);
        assert_eq!(frozen.execution_timeout_seconds(), 30.0);
        let measured = frozen.analyze_verified_pcm(pcm16(), || false).unwrap();
        assert_eq!(measured.audio_data_id, facts().audio_id);
        assert_eq!((measured.start_frame, measured.end_frame), (1, 5));
        let channels = &measured.channels;
        assert_eq!(
            channels
                .iter()
                .map(|ch| ch.source_channel)
                .collect::<Vec<_>>(),
            [4, 0, 2]
        );
        assert!(channels[0].calibrated);
        assert!(!channels[1].calibrated);
        assert!(channels[2].calibrated);
        assert_eq!(channels[0].waveform[0].max, 1.0);
        assert_eq!(channels[0].waveform[2].min, -1.0);
        assert_eq!(channels[1].waveform[0].max, 100.0 / 32767.0);
        let expected_leq = 10.0 * 0.5_f64.log10() - 2.0;
        assert!((channels[0].spl_leq_db.unwrap() - expected_leq).abs() < 1e-12);
        assert!(channels[1].spl_leq_db.is_none());
        assert!(channels[2].spl_leq_db.is_none());
        assert_eq!(measured.judgment.status, JudgmentStatus::Ok);
    }

    #[test]
    fn captured_float_preserves_submillivolt_spl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("VOLTAGE.WAV");
        let spec = crate::wav_store::WavSpec { sample_rate: 48_000, channels: 3, expected_frames: 4800 };
        let mut store = crate::wav_store::WavStore::create_new(&path, spec).unwrap();
        let samples: Vec<_> = (0..spec.expected_frames).flat_map(|frame| {
            let phase = std::f64::consts::TAU * (frame % 48) as f64 / 48.0;
            [(0.0001 * std::f64::consts::SQRT_2 * phase.sin()) as f32, 0.0, 0.0]
        }).collect();
        store.append(&samples).unwrap();
        assert_eq!(store.finish(crate::wav_store::FinishMode::Complete).outcome, crate::wav_store::WavOutcome::Complete);
        drop(store);
        let mut config = envelope();
        config["config"]["input_device_samplerate"] = json!(48_000);
        config["analysis"]["window_start_seconds"] = json!(0.0);
        config["analysis"]["window_end_seconds"] = json!(0.1);
        let calibration = json!({"hardware_id":7,"calibration_revision":3,"calibration_version":2,
            "channels":[[4,true,1,120.0],[2,true,1,94.0]]});
        let frozen = FrozenDevelopAnalysis::decode(
            RegisteredPcmFacts {sample_rate: spec.sample_rate, frame_count: spec.expected_frames, ..facts()},
            &config.to_string(), &calibration.to_string(),
        ).unwrap();
        let measured = frozen.analyze_verified_pcm(std::fs::File::open(path).unwrap(), || false).unwrap();
        assert!((measured.channels[0].spl_leq_db.unwrap() - 40.0).abs() < 0.005);
    }

    const WINDOW_CASES: [(f64, f64, u32, u64, Range<u64>); 3] = [
        (0.1, 0.1 + 8.85, 48_000, 432_000, 4800..429_600),
        (0.05, 0.05 + 2.0, 48_000, 144_000, 2400..98_400),
        (0.02005, 0.22995, 1000, 1000, 20..229),
    ];

    #[test]
    fn seconds_to_frame_corrects_drift_but_truncates_fractional_frames() {
        for (start, end, rate, _, expected) in WINDOW_CASES {
            assert_eq!(
                seconds_to_frame(start, rate)..seconds_to_frame(end, rate),
                expected
            );
        }
    }

    #[test]
    fn seconds_to_frame_snaps_only_inside_the_relative_tolerance() {
        let rate = 48_000;
        let boundary = 480_000.0;
        let tolerance = 1e-11 * boundary;
        let just_below = |factor| (boundary - factor * tolerance) / f64::from(rate);
        assert_eq!(seconds_to_frame(just_below(0.99), rate), 480_000);
        assert_eq!(seconds_to_frame(just_below(1.01), rate), 479_999);
    }

    #[test]
    fn frozen_window_preserves_exact_and_fractional_frame_boundaries() {
        for (start, end, sample_rate, frame_count, expected) in WINDOW_CASES {
            let mut config = envelope();
            config["config"]["input_device_samplerate"] = json!(sample_rate);
            config["analysis"]["window_start_seconds"] = json!(start);
            config["analysis"]["window_end_seconds"] = json!(end);
            let frozen = FrozenDevelopAnalysis::decode(
                RegisteredPcmFacts {
                    sample_rate,
                    frame_count,
                    ..facts()
                },
                &config.to_string(),
                CALIBRATION,
            )
            .unwrap();
            assert_eq!(frozen.frame_range(), expected);
        }
    }

    #[test]
    fn frozen_analysis_reads_optional_reference_levels_without_changing_gains() {
        let mut snapshot: Value = serde_json::from_str(CALIBRATION).unwrap();
        let legacy = decode_calibration(CALIBRATION, 7).unwrap();
        snapshot["channel_standard_spls"] = json!([[2, 114.0], [4, 94.0]]);
        assert_eq!(decode_calibration(&snapshot.to_string(), 7).unwrap(), legacy);
        for malformed in [
            json!([[2, 94.0], [2, 114.0]]),
            json!([[2, "NaN"]]),
            json!([[2, true]]),
        ] {
            snapshot["channel_standard_spls"] = malformed;
            assert!(decode_calibration(&snapshot.to_string(), 7).is_err());
        }
        let overflow = r#"{"hardware_id":7,"calibration_revision":3,
            "channels":[[2,true,1,0.0]],"channel_standard_spls":[[2,1e999]]}"#;
        assert!(decode_calibration(overflow, 7).is_err());
    }

    #[test]
    fn develop_pcm16_scale_isolated_from_ordinary_decoders_and_kept_in_prefixes() {
        let mut wav = WavStream::open(pcm16()).unwrap();
        let mut sample = [0.0; 1];
        wav.seek_frame(1).unwrap();
        wav.read_channel(0, &mut sample).unwrap();
        assert_eq!(sample[0], 32767.0 / 32768.0);
        wav.restore_develop_pcm16_scale().unwrap();
        wav.with_prefix_cursor(|prefix| {
            prefix.seek_frame(1).unwrap();
            prefix.read_channel(0, &mut sample).unwrap();
        })
        .unwrap();
        assert_eq!(sample[0], 1.0);
        assert_eq!(wav.frames_read(), 2);
    }

    #[test]
    fn multi_ai_decodes_paired_fields_without_relaxing_revision_or_unknown_keys() {
        let mut snapshot = envelope();
        let decode =
            |value: &Value| FrozenDevelopAnalysis::decode(facts(), &value.to_string(), CALIBRATION);
        snapshot["analysis"]["toolchain"] = json!({"toolchain_id":"first"});
        snapshot["analysis"]["ai_models"] = json!([{"order":0,"toolchain_id":"first"}]);
        snapshot["analysis"]["ai_strategy"] = json!({"strategy":"all_pass","min_pass_count":null});
        decode(&snapshot).unwrap();
        let mut unknown = snapshot.clone();
        unknown["analysis"]["unexpected"] = Value::Null;
        assert!(decode(&unknown).is_err());
        snapshot["analysis"]["algorithm_revision"] = json!("ai-unavailable");
        assert!(decode(&snapshot).is_err());
    }

    #[test]
    fn frozen_ai_and_missing_calibration_block_automatic_authority() {
        let mut config = envelope();
        // Decode needs only the presence of the frozen toolchain here. It
        // has no authority to execute it or to certify a combined verdict.
        config["analysis"]["toolchain"] = json!({"toolchain_id": "frozen-toolchain"});
        let frozen =
            FrozenDevelopAnalysis::decode(facts(), &config.to_string(), CALIBRATION).unwrap();
        assert_eq!(
            frozen
                .analyze_verified_pcm(pcm16(), || false)
                .unwrap()
                .judgment
                .status,
            JudgmentStatus::Unavailable
        );
        let frozen =
            FrozenDevelopAnalysis::decode(facts(), &envelope().to_string(), r#"{"kind":"NONE"}"#)
                .unwrap();
        let result = frozen.analyze_verified_pcm(pcm16(), || false).unwrap();
        assert!(result.channels[0].spl_leq_db.is_none());
        assert_eq!(result.judgment.status, JudgmentStatus::Unavailable);
    }

    #[test]
    fn invalid_or_different_capture_facts_fail_before_calculation() {
        let mut snapshot = envelope();
        snapshot["analysis"]["window_end_seconds"] = json!(0.009);
        assert!(
            FrozenDevelopAnalysis::decode(facts(), &snapshot.to_string(), CALIBRATION).is_err()
        );
        snapshot = envelope();
        snapshot["channel_mapping"]["channel_order"] = json!([4, 0, 0]);
        assert!(
            FrozenDevelopAnalysis::decode(facts(), &snapshot.to_string(), CALIBRATION).is_err()
        );

        let frozen =
            FrozenDevelopAnalysis::decode(facts(), &envelope().to_string(), CALIBRATION).unwrap();
        let mut wrong_wav = pcm16();
        wrong_wav.get_mut()[24..28].copy_from_slice(&2000_u32.to_le_bytes());
        wrong_wav.get_mut()[28..32].copy_from_slice(&12000_u32.to_le_bytes());
        assert!(frozen.analyze_verified_pcm(wrong_wav, || false).is_err());
        assert!(matches!(
            frozen.analyze_verified_pcm(pcm16(), || true),
            Err(AnalysisError::Cancelled)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn frozen_pcm16_golden_matches_live_pcm_without_legacy_ninety_db_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("REFERENCE.WAV");
        let samples = [32767i16, 0, -32768, 0];
        let bytes = (samples.len() * 2) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(1000u32.to_le_bytes());
        wav.extend(2000u32.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        for sample in samples {
            wav.extend(sample.to_le_bytes());
        }
        std::fs::write(&path, wav).unwrap();
        let mut snapshot = envelope();
        let channel = &mut snapshot["config"]["channels"][2];
        channel["golden_sample_path"] = json!(path);
        channel["golden_sample_source_channel"] = json!(0);
        channel["golden_sample_start_sample"] = json!(0);
        channel["golden_sample_num_samples"] = json!(4);
        channel["golden_sample_start_ms"] = json!(0);
        channel["golden_sample_duration_ms"] = json!(4);
        channel["golden_sample_sample_rate"] = json!(1000);
        channel["fft_golden_mode"] = json!("delta");
        channel["fft_band_limits"] = json!([{"kind":"upper","points":[
            {"freq":125.0,"limit":0.1},{"freq":500.0,"limit":0.1}]}]);
        let frozen =
            FrozenDevelopAnalysis::decode(facts(), &snapshot.to_string(), CALIBRATION).unwrap();
        assert_eq!(frozen.golden_window_frames(), 4);
        assert!(frozen.has_required_goldens().unwrap());
        assert_eq!(
            frozen
                .analyze_verified_pcm(pcm16(), || false)
                .unwrap()
                .judgment
                .status,
            JudgmentStatus::Unavailable
        );
        let mut goldens = frozen.freeze_goldens(dir.path(), &|| false).unwrap();
        let actual = frozen
            .analyze_verified_pcm_with_goldens(pcm16(), &mut goldens, || false)
            .unwrap();
        assert_eq!(actual.judgment.status, JudgmentStatus::Ok);
        let fft = actual.channels[0].fft.as_ref().unwrap();
        assert_eq!(fft.golden_mode, Some("delta"));
        let deltas: Vec<_> = fft.levels_db.iter().flatten().copied().collect();
        assert!(!deltas.is_empty());
        assert!(deltas.iter().all(|value| value.abs() < 1e-10), "{deltas:?}");
    }
}
