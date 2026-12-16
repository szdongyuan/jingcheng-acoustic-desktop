//! Frozen develop golden references for native capture.
//!
//! Freeze before capture and durably associate `evidence()` with that exact
//! run. A digest newly obtained after recording is not evidence of the
//! reference used at the trigger. Reopening requires that trusted evidence,
//! and retains read-only file/ancestor pins for the full analysis lifetime.
//! The caller supplies the trusted managed root, never one from a database row.

#![cfg(windows)]

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use serde::{
    de::{Error as _, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{
    anchored_wav::{AnchoredDirectory, AnchoredReadWav},
    golden_assets::MAX_GOLDEN_CLIP_FRAMES,
    limit_judgment::{parse_json_tables, GoldenMode},
    playback_wav::{Encoding, WavInfo, WavStream, MAX_CHANNELS},
    record_analysis::{self, AnalysisError},
};

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SCOPE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopGoldenEvidence {
    pub version: u32,
    pub scope_sha256: [u8; 32],
    pub sample_rate: u32,
    pub window_frames: u64,
    #[serde(deserialize_with = "bounded_channels")]
    pub source_channels: Vec<u16>,
    #[serde(deserialize_with = "bounded_references")]
    pub references: Vec<DevelopGoldenReference>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopGoldenReference {
    pub channel_index: u16,
    pub file_bytes: u64,
    pub file_sha256: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportGoldenEvidence {
    pub version: u32,
    pub scope_sha256: [u8; 32],
    pub configured_sample_rate: u32,
    #[serde(deserialize_with = "bounded_channels")]
    pub mapped_channels: Vec<u16>,
    #[serde(deserialize_with = "bounded_references")]
    pub references: Vec<DevelopGoldenReference>,
}

#[derive(Debug)]
pub struct ImportFrozenGoldens {
    pub goldens: Option<DevelopGoldens>,
    pub missing_required_channels: Vec<u16>,
    pub warnings: Vec<String>,
}

fn bounded_channels<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<u16>, D::Error> {
    bounded_vec(deserializer)
}

fn bounded_references<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<DevelopGoldenReference>, D::Error> {
    bounded_vec(deserializer)
}

fn bounded_vec<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<T>, D::Error> {
    struct Items<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Items<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX_CHANNELS} golden evidence entries")
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut items = Vec::new();
            while let Some(item) = seq.next_element()? {
                if items.len() == usize::from(MAX_CHANNELS) {
                    return Err(A::Error::custom("golden evidence too large"));
                }
                items.push(item);
            }
            Ok(items)
        }
    }
    deserializer.deserialize_seq(Items(std::marker::PhantomData))
}

struct PinnedReference {
    channel_index: u16,
    frames: usize,
    file: AnchoredReadWav,
}

pub struct DevelopGoldens {
    evidence: DevelopGoldenEvidence,
    import_evidence: Option<ImportGoldenEvidence>,
    references: Vec<PinnedReference>,
}

impl std::fmt::Debug for DevelopGoldens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevelopGoldens")
            .field("evidence", &self.evidence)
            .finish_non_exhaustive()
    }
}

impl DevelopGoldens {
    /// Freeze only the reference facts and handles; no mutable configuration
    /// is reread. Optional overlays absent here remain absent after restart.
    /// Missing required references are returned as unavailable, not PASS.
    pub fn freeze(
        managed_root: &Path,
        config: &Value,
        source_channels: &[u16],
        sample_rate: u32,
        window_frames: u64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AnalysisError> {
        Self::prepare(
            managed_root,
            config,
            source_channels,
            sample_rate,
            window_frames,
            None,
            cancelled,
        )
    }

    /// Reopen against evidence stored by the original capture owner. Callers
    /// must establish the evidence's run association independently.
    pub fn reopen(
        managed_root: &Path,
        config: &Value,
        source_channels: &[u16],
        sample_rate: u32,
        window_frames: u64,
        expected: &DevelopGoldenEvidence,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AnalysisError> {
        Self::prepare(
            managed_root,
            config,
            source_channels,
            sample_rate,
            window_frames,
            Some(expected),
            cancelled,
        )
    }

    pub fn evidence(&self) -> &DevelopGoldenEvidence {
        &self.evidence
    }

    pub fn import_evidence(&self) -> Option<&ImportGoldenEvidence> {
        self.import_evidence.as_ref()
    }

    /// Freeze managed golden samples for mapped offline import channels.
    /// Allows sample-rate differences relative to imported WAV (resampled at
    /// analysis time). Missing required goldens are recorded as unverified so
    /// WAV import can proceed safely as NO_RESULT rather than failing save.
    pub fn freeze_for_import(
        managed_root: &Path,
        config: &Value,
        mapped_channels: &[u16],
        cancelled: &impl Fn() -> bool,
    ) -> Result<ImportFrozenGoldens, AnalysisError> {
        check_cancelled(cancelled)?;
        if mapped_channels.is_empty() {
            return Ok(ImportFrozenGoldens {
                goldens: None,
                missing_required_channels: Vec::new(),
                warnings: Vec::new(),
            });
        }
        let reqs = requests(config, mapped_channels, false)?;
        if reqs.is_empty() {
            return Ok(ImportFrozenGoldens {
                goldens: None,
                missing_required_channels: Vec::new(),
                warnings: Vec::new(),
            });
        }
        let configured_rate = record_analysis::value_number(config.get("input_device_samplerate"))
            .filter(|rate| (1.0..=f64::from(u32::MAX)).contains(rate) && rate.fract() == 0.0)
            .map(|rate| rate as u32);
        let lengths = configured_rate
            .map(|rate| record_analysis::golden_frame_options(config, rate))
            .transpose()?;
        let Some((configured_rate, lengths)) = configured_rate.zip(lengths) else {
            let mut missing = Vec::new();
            let mut warnings = Vec::new();
            for req in reqs {
                if req.required {
                    missing.push(req.index);
                    warnings.push(format!(
                        "通道 {} 的黄金样本配置采样率无效，当前导入分析不参与合格判定。",
                        u32::from(req.index) + 1
                    ));
                }
            }
            return Ok(ImportFrozenGoldens {
                goldens: None,
                missing_required_channels: missing,
                warnings,
            });
        };
        let scope_sha256 = import_scope(config, mapped_channels, configured_rate, &reqs)?;
        if !managed_root.is_absolute() {
            return Err(unavailable("黄金样本受管目录必须使用可信绝对路径"));
        }
        let mut import_evidence = ImportGoldenEvidence {
            version: 1,
            scope_sha256,
            configured_sample_rate: configured_rate,
            mapped_channels: mapped_channels.to_vec(),
            references: Vec::new(),
        };
        let mut references = Vec::new();
        let mut total_bytes = 0u64;
        let mut missing_required_channels = Vec::new();
        let mut warnings = Vec::new();
        for request in reqs {
            check_cancelled(cancelled)?;
            let opened = open_reference_for_import(
                managed_root,
                request.channel,
                config,
                configured_rate,
                lengths,
                MAX_TOTAL_BYTES - total_bytes,
                cancelled,
            );
            match opened {
                Ok((reference, item)) => {
                    match total_bytes
                        .checked_add(item.file_bytes)
                        .filter(|bytes| *bytes <= MAX_TOTAL_BYTES)
                    {
                        Some(next_total) => {
                            total_bytes = next_total;
                            references.push(reference);
                            import_evidence.references.push(item);
                        }
                        None if request.required => {
                            missing_required_channels.push(request.index);
                            warnings.push(format!(
                                "通道 {} 的黄金样本超出读取容量，当前导入分析不参与合格判定。",
                                u32::from(request.index) + 1
                            ));
                        }
                        None => {}
                    }
                }
                Err(AnalysisError::Cancelled) => return Err(AnalysisError::Cancelled),
                Err(error) if request.required => {
                    missing_required_channels.push(request.index);
                    warnings.push(format!(
                        "通道 {} 的黄金样本不可用（{error}），当前导入分析不参与合格判定。",
                        u32::from(request.index) + 1
                    ));
                }
                Err(_) => {}
            }
        }
        check_cancelled(cancelled)?;
        let goldens = (!references.is_empty() && missing_required_channels.is_empty()).then(|| Self {
            evidence: DevelopGoldenEvidence {
                version: 1,
                scope_sha256,
                sample_rate: configured_rate,
                window_frames: 0,
                source_channels: mapped_channels.to_vec(),
                references: import_evidence.references.clone(),
            },
            import_evidence: Some(import_evidence),
            references,
        });
        Ok(ImportFrozenGoldens {
            goldens,
            missing_required_channels,
            warnings,
        })
    }

    /// Reopen verified golden handles frozen at offline import time.
    pub fn reopen_for_import(
        managed_root: &Path,
        config: &Value,
        mapped_channels: &[u16],
        expected: &ImportGoldenEvidence,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AnalysisError> {
        check_cancelled(cancelled)?;
        let reqs = requests(config, mapped_channels, false)?;
        let configured_rate = record_analysis::value_number(config.get("input_device_samplerate"))
            .filter(|rate| (1.0..=f64::from(u32::MAX)).contains(rate) && rate.fract() == 0.0)
            .ok_or_else(|| unavailable("黄金样本绑定的配置采样率无效"))?
            as u32;
        let lengths = record_analysis::golden_frame_options(config, configured_rate)?;
        let scope_sha256 = import_scope(config, mapped_channels, configured_rate, &reqs)?;
        if expected.version != 1
            || expected.scope_sha256 != scope_sha256
            || expected.configured_sample_rate != configured_rate
            || expected.mapped_channels != mapped_channels
            || expected.references.len() > usize::from(MAX_CHANNELS)
        {
            return Err(unavailable("导入黄金样本凭据与冻结配置不一致"));
        }
        if !reqs.is_empty() && !managed_root.is_absolute() {
            return Err(unavailable("黄金样本受管目录必须使用可信绝对路径"));
        }
        let mut remaining = BTreeMap::new();
        for item in &expected.references {
            if item.file_bytes == 0
                || item.file_bytes > MAX_FILE_BYTES
                || remaining.insert(item.channel_index, item).is_some()
            {
                return Err(unavailable("导入黄金样本凭据重复或超限"));
            }
        }
        let mut references = Vec::new();
        let mut actual_items = Vec::new();
        let mut total_bytes = 0u64;
        for request in reqs {
            check_cancelled(cancelled)?;
            let Some(previous) = remaining.remove(&request.index) else {
                if request.required {
                    return Err(unavailable("本次离线导入缺少必要黄金样本的冻结凭据"));
                }
                continue;
            };
            let (reference, item) = open_reference_for_import(
                managed_root,
                request.channel,
                config,
                configured_rate,
                lengths,
                MAX_TOTAL_BYTES - total_bytes,
                cancelled,
            )?;
            if previous != &item {
                return Err(unavailable("黄金样本内容与离线导入冻结凭据不一致"));
            }
            total_bytes = total_bytes
                .checked_add(item.file_bytes)
                .filter(|bytes| *bytes <= MAX_TOTAL_BYTES)
                .ok_or_else(|| unavailable("黄金样本总读取量超出容量"))?;
            references.push(reference);
            actual_items.push(item);
        }
        if !remaining.is_empty() || actual_items != expected.references {
            return Err(unavailable("导入黄金样本凭据与原通道顺序不一致"));
        }
        check_cancelled(cancelled)?;
        Ok(Self {
            evidence: DevelopGoldenEvidence {
                version: 1,
                scope_sha256,
                sample_rate: configured_rate,
                window_frames: 0,
                source_channels: mapped_channels.to_vec(),
                references: expected.references.clone(),
            },
            import_evidence: Some(expected.clone()),
            references,
        })
    }

    pub(crate) fn load_imported_pinned(
        &mut self,
        channel: &Value,
        config: &Value,
        target_rate: u32,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(Vec<f64>, bool), AnalysisError> {
        check_cancelled(cancelled)?;
        let import_ev = self
            .import_evidence
            .as_ref()
            .ok_or_else(|| unavailable("黄金样本不是离线导入冻结凭据"))?;
        let configured_rate = import_ev.configured_sample_rate;
        let lengths = record_analysis::golden_frame_options(config, configured_rate)?;
        let index = channel["channel_index"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .ok_or_else(|| unavailable("黄金样本通道无效"))?;
        let (_, expected_frames) = record_analysis::golden::verify_binding(
            channel,
            config.get("input_device_samplerate"),
            configured_rate,
            lengths,
        )?;
        let reference = self
            .references
            .iter_mut()
            .find(|reference| reference.channel_index == index)
            .ok_or_else(|| unavailable("本次导入未冻结该黄金样本"))?;
        if reference.frames != expected_frames {
            return Err(unavailable("黄金样本帧数已变化"));
        }
        reference
            .file
            .seek(SeekFrom::Start(0))
            .map_err(|_| unavailable("无法重新读取黄金样本"))?;
        let mut wav = WavStream::open(&mut reference.file)?;
        validate_wav(wav.info(), configured_rate, expected_frames)?;
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(expected_frames)
            .map_err(|_| unavailable("无法为黄金样本分配内存"))?;
        samples.resize(expected_frames, 0.0);
        let mut offset = 0;
        while offset < expected_frames {
            check_cancelled(cancelled)?;
            let end = (offset + 4096).min(expected_frames);
            let got = wav.read_frames(&mut samples[offset..end])?;
            if got == 0 {
                return Err(unavailable("黄金样本提前结束"));
            }
            for &value in &samples[offset..offset + got] {
                if !value.is_finite() {
                    return Err(unavailable("黄金样本包含非有限数"));
                }
            }
            offset += got;
        }
        check_cancelled(cancelled)?;
        if configured_rate == target_rate {
            return Ok((samples, false));
        }
        let resampled = record_analysis::resample::resample_reference(
            &samples,
            configured_rate,
            target_rate,
            cancelled,
        )?;
        Ok((resampled, true))
    }

    fn prepare(
        managed_root: &Path,
        config: &Value,
        source_channels: &[u16],
        sample_rate: u32,
        window_frames: u64,
        expected: Option<&DevelopGoldenEvidence>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AnalysisError> {
        check_cancelled(cancelled)?;
        let (scope_sha256, requests) =
            scope(config, source_channels, sample_rate, window_frames, expected)?;
        if !requests.is_empty() && !managed_root.is_absolute() {
            return Err(unavailable("黄金样本受管目录必须使用可信绝对路径"));
        }
        let mut remaining = BTreeMap::new();
        if let Some(expected) = expected {
            if expected.references.len() > usize::from(MAX_CHANNELS) {
                return Err(unavailable("黄金样本凭据与冻结配置或窗口不一致"));
            }
            for item in &expected.references {
                if item.file_bytes == 0
                    || item.file_bytes > MAX_FILE_BYTES
                    || remaining.insert(item.channel_index, item).is_some()
                {
                    return Err(unavailable("黄金样本凭据重复或超限"));
                }
            }
        }
        let mut evidence = DevelopGoldenEvidence {
            version: 1,
            scope_sha256,
            sample_rate,
            window_frames: expected.map_or(window_frames, |evidence| evidence.window_frames),
            source_channels: source_channels.to_vec(),
            references: Vec::new(),
        };
        let mut references = Vec::new();
        let mut total_bytes = 0u64;
        for request in requests {
            check_cancelled(cancelled)?;
            let previous = remaining.remove(&request.index);
            if expected.is_some() && previous.is_none() {
                if request.required {
                    return Err(unavailable("本次运行没有必要黄金样本的冻结凭据"));
                }
                continue;
            }
            let opened = open_reference(
                managed_root,
                request.channel,
                config,
                sample_rate,
                window_frames,
                MAX_TOTAL_BYTES - total_bytes,
                cancelled,
            );
            let (reference, item) = match opened {
                Ok(value) => value,
                Err(AnalysisError::Cancelled) => return Err(AnalysisError::Cancelled),
                Err(_) if !request.required && expected.is_none() => continue,
                Err(error) => return Err(error),
            };
            if previous.is_some_and(|old| old != &item) {
                return Err(unavailable("黄金样本内容与本次录音前的凭据不一致"));
            }
            total_bytes = total_bytes
                .checked_add(item.file_bytes)
                .filter(|bytes| *bytes <= MAX_TOTAL_BYTES)
                .ok_or_else(|| unavailable("黄金样本总读取量超出容量"))?;
            references.push(reference);
            evidence.references.push(item);
        }
        if !remaining.is_empty()
            || expected.is_some_and(|expected| expected.references != evidence.references)
        {
            return Err(unavailable("黄金样本凭据与原通道顺序不一致"));
        }
        check_cancelled(cancelled)?;
        Ok(Self {
            evidence,
            import_evidence: None,
            references,
        })
    }

    pub(crate) fn validate_context(
        &self,
        config: &Value,
        source_channels: &[u16],
        sample_rate: u32,
        window_frames: u64,
    ) -> Result<(), AnalysisError> {
        scope(config, source_channels, sample_rate, window_frames, Some(&self.evidence))?;
        Ok(())
    }

    pub fn load(
        &mut self,
        channel: &Value,
        config: &Value,
        sample_rate: u32,
        window_frames: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Vec<f64>, AnalysisError> {
        check_cancelled(cancelled)?;
        let index = channel["channel_index"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .ok_or_else(|| unavailable("黄金样本通道无效"))?;
        let (_, frames) = record_analysis::validate_develop_golden_binding(
            channel,
            config,
            sample_rate,
            window_frames as u64,
        )?;
        let reference = self
            .references
            .iter_mut()
            .find(|reference| reference.channel_index == index)
            .ok_or_else(|| unavailable("本次运行未冻结该黄金样本"))?;
        if reference.frames != frames {
            return Err(unavailable("黄金样本帧数已变化"));
        }
        reference
            .file
            .seek(SeekFrom::Start(0))
            .map_err(|_| unavailable("无法重新读取黄金样本"))?;
        let mut wav = WavStream::open(&mut reference.file)?;
        let info = wav.info();
        validate_wav(info, sample_rate, frames)?;
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(frames)
            .map_err(|_| unavailable("无法为黄金样本分配内存"))?;
        samples.resize(frames, 0.0);
        let mut offset = 0;
        while offset < frames {
            check_cancelled(cancelled)?;
            let end = (offset + 4096).min(frames);
            let got = wav.read_frames(&mut samples[offset..end])?;
            if got == 0 {
                return Err(unavailable("黄金样本提前结束"));
            }
            for value in &mut samples[offset..offset + got] {
                *value = develop_normalized_sample(*value, info)?;
            }
            offset += got;
        }
        check_cancelled(cancelled)?;
        Ok(samples)
    }
}

struct Request<'a> {
    index: u16,
    channel: &'a Value,
    required: bool,
}

/// True only when an enabled golden mode actually participates in a configured
/// sound-channel spectral limit. Overlay-only references remain optional.
pub fn has_required_goldens(
    config: &Value,
    source_channels: &[u16],
) -> Result<bool, AnalysisError> {
    Ok(requests(config, source_channels, true)?
        .iter()
        .any(|request| request.required))
}

/// True for any recognized reference mode or requested display overlay.
/// This only inspects the frozen in-memory configuration, without file I/O.
pub fn has_requested_goldens(
    config: &Value,
    source_channels: &[u16],
) -> Result<bool, AnalysisError> {
    Ok(!requests(config, source_channels, true)?.is_empty())
}

fn requests<'a>(
    config: &'a Value,
    source_channels: &[u16],
    require_exact_selection: bool,
) -> Result<Vec<Request<'a>>, AnalysisError> {
    if source_channels.is_empty() || source_channels.len() > usize::from(MAX_CHANNELS) {
        return Err(unavailable("黄金样本通道数量无效"));
    }
    let mut unique = BTreeSet::new();
    if source_channels.iter().any(|index| !unique.insert(*index)) {
        return Err(unavailable("黄金样本通道重复"));
    }
    let selected = config["selected_channels"]
        .as_array()
        .ok_or_else(|| unavailable("冻结选中通道无效"))?;
    let selected_set = selected
        .iter()
        .map(|value| value.as_u64().and_then(|value| u16::try_from(value).ok()))
        .collect::<Option<BTreeSet<_>>>();
    let valid_selection = if require_exact_selection {
        selected.len() == source_channels.len() && selected_set.as_ref() == Some(&unique)
    } else {
        selected_set
            .as_ref()
            .is_some_and(|set| unique.is_subset(set))
    };
    if !valid_selection {
        return Err(unavailable("黄金样本通道与录音不一致"));
    }
    let rows = config["channels"]
        .as_array()
        .ok_or_else(|| unavailable("冻结通道配置无效"))?;
    let roles = crate::legacy_config::parse_config_channel_roles(config).map_err(unavailable)?;
    let mut output = Vec::new();
    for &index in source_channels {
        let mut matching = rows
            .iter()
            .filter(|row| row["channel_index"].as_u64() == Some(u64::from(index)));
        let channel = matching
            .next()
            .ok_or_else(|| unavailable("黄金样本通道配置缺失"))?;
        if matching.next().is_some() {
            return Err(unavailable("黄金样本通道配置重复"));
        }
        let mut requested = false;
        let mut required = false;
        for (mode_key, overlay_key, limits_key) in [
            (
                "fft_golden_mode",
                "fft_show_golden_overlay",
                "fft_band_limits",
            ),
            (
                "oct_golden_mode",
                "oct_show_golden_overlay",
                "oct_band_limits",
            ),
        ] {
            let mode = record_analysis::develop_golden_mode(channel.get(mode_key));
            let active = mode != GoldenMode::Off;
            requested |= active || channel[overlay_key].as_bool() == Some(true);
            if active && !roles.vibration_channels.contains(&index) {
                required |= !parse_json_tables(channel.get(limits_key))
                    .map_err(|_| unavailable("黄金样本频带限值无效"))?
                    .is_empty();
            }
        }
        if requested {
            output.push(Request {
                index,
                channel,
                required,
            });
        }
    }
    Ok(output)
}

fn golden_channel_rows(requests: &[Request<'_>]) -> Vec<Value> {
    let fields = [
        "golden_sample_path",
        "golden_sample_source_channel",
        "golden_sample_start_sample",
        "golden_sample_num_samples",
        "golden_sample_start_ms",
        "golden_sample_duration_ms",
        "golden_sample_sample_rate",
        "fft_golden_mode",
        "oct_golden_mode",
        "fft_show_golden_overlay",
        "oct_show_golden_overlay",
        "fft_band_limits",
        "oct_band_limits",
    ];
    requests
        .iter()
        .map(|request| {
            let mut row = serde_json::Map::new();
            row.insert("channel_index".into(), json!(request.index));
            row.insert("required".into(), json!(request.required));
            for field in fields {
                if let Some(value) = request.channel.get(field) {
                    row.insert(field.into(), value.clone());
                }
            }
            Value::Object(row)
        })
        .collect()
}

fn scope<'a>(
    config: &'a Value,
    source_channels: &[u16],
    sample_rate: u32,
    window_frames: u64,
    expected: Option<&DevelopGoldenEvidence>,
) -> Result<([u8; 32], Vec<Request<'a>>), AnalysisError> {
    if sample_rate == 0 || window_frames == 0 {
        return Err(unavailable("黄金样本分析窗口无效"));
    }
    let invalid = || unavailable("黄金样本凭据与冻结配置或窗口不一致");
    let window_frames = if let Some(expected) = expected {
        if expected.version != 1
            || expected.sample_rate != sample_rate
            || expected.source_channels != source_channels
            || (expected.window_frames != window_frames
                && (record_analysis::legacy_truncated_window_frames(config, sample_rate)
                    != Some(expected.window_frames)
                    || record_analysis::corrected_window_frames(config, sample_rate)
                        != Some(window_frames)))
        {
            return Err(invalid());
        }
        // Verify the original scope, not a new digest over the corrected window.
        expected.window_frames
    } else {
        window_frames
    };
    let requests = requests(config, source_channels, true)?;
    let channels = golden_channel_rows(&requests);
    let mut value = json!({"schema":"develop-golden-scope/v1","sample_rate":sample_rate,
        "window_frames":window_frames,"source_channels":source_channels,
        "selected_channels":config.get("selected_channels"),
        "analysis_duration":config.get("analysis_duration"),"input_device_samplerate":config.get("input_device_samplerate"),
        "vibration_view_channel_index":config.get("vibration_view_channel_index"),"channels":channels});
    bind_vibration_roles(&mut value, config);
    let bytes = serde_json::to_vec(&value).map_err(|_| unavailable("黄金样本配置无法编码"))?;
    if bytes.len() > MAX_SCOPE_BYTES {
        return Err(unavailable("黄金样本配置超出容量"));
    }
    let mut hash = Sha256::new();
    hash.update(b"jingchen/develop-golden-scope/v1\0");
    hash.update(bytes);
    let scope_sha256 = hash.finalize().into();
    if expected.is_some_and(|expected| expected.scope_sha256 != scope_sha256) {
        return Err(invalid());
    }
    Ok((scope_sha256, requests))
}

fn import_scope(
    config: &Value,
    mapped_channels: &[u16],
    configured_sample_rate: u32,
    requests: &[Request<'_>],
) -> Result<[u8; 32], AnalysisError> {
    if configured_sample_rate == 0 {
        return Err(unavailable("黄金样本配置采样率无效"));
    }
    let channels = golden_channel_rows(requests);
    let mut value = json!({"schema":"develop-import-golden-scope/v1","configured_sample_rate":configured_sample_rate,
        "mapped_channels":mapped_channels,"selected_channels":config.get("selected_channels"),
        "analysis_duration":config.get("analysis_duration"),"input_device_samplerate":config.get("input_device_samplerate"),
        "vibration_view_channel_index":config.get("vibration_view_channel_index"),"channels":channels});
    bind_vibration_roles(&mut value, config);
    let bytes = serde_json::to_vec(&value).map_err(|_| unavailable("黄金样本配置无法编码"))?;
    if bytes.len() > MAX_SCOPE_BYTES {
        return Err(unavailable("黄金样本配置超出容量"));
    }
    let mut hash = Sha256::new();
    hash.update(b"jingchen/develop-import-golden-scope/v1\0");
    hash.update(bytes);
    Ok(hash.finalize().into())
}

fn bind_vibration_roles(scope: &mut Value, config: &Value) {
    use crate::legacy_config::VIBRATION_CHANNEL_INDICES_COLUMN;
    // Omitting an absent key keeps the original v1 serialized scope intact.
    if let Some(vibration) = config.get(VIBRATION_CHANNEL_INDICES_COLUMN) {
        scope[VIBRATION_CHANNEL_INDICES_COLUMN] = vibration.clone();
    }
}

fn open_reference(
    root: &Path,
    channel: &Value,
    config: &Value,
    rate: u32,
    window_frames: u64,
    remaining_bytes: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<(PinnedReference, DevelopGoldenReference), AnalysisError> {
    let (path, frames) =
        record_analysis::validate_develop_golden_binding(channel, config, rate, window_frames)?;
    open_reference_entry(root, channel, path, rate, frames, remaining_bytes, cancelled)
}

fn open_reference_for_import(
    root: &Path,
    channel: &Value,
    config: &Value,
    configured_rate: u32,
    lengths: crate::record_analysis::GoldenFrameOptions,
    remaining_bytes: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<(PinnedReference, DevelopGoldenReference), AnalysisError> {
    let (path, frames) = record_analysis::golden::verify_binding(
        channel,
        config.get("input_device_samplerate"),
        configured_rate,
        lengths,
    )?;
    open_reference_entry(
        root,
        channel,
        path,
        configured_rate,
        frames,
        remaining_bytes,
        cancelled,
    )
}

fn open_reference_entry(
    root: &Path,
    channel: &Value,
    path: &Path,
    rate: u32,
    frames: usize,
    remaining_bytes: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<(PinnedReference, DevelopGoldenReference), AnalysisError> {
    let index = channel["channel_index"]
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .ok_or_else(|| unavailable("黄金样本通道无效"))?;
    let mut file = AnchoredDirectory::open_managed_golden_wav(root, path)
        .map_err(|_| unavailable("黄金样本缺失、正在写入或不在受管已提交目录"))?;
    let bytes = file
        .seek(SeekFrom::End(0))
        .map_err(|_| unavailable("无法读取黄金样本大小"))?;
    if bytes == 0
        || bytes > MAX_FILE_BYTES
        || bytes > remaining_bytes
        || frames as u64 > MAX_GOLDEN_CLIP_FRAMES
    {
        return Err(unavailable("黄金样本文件或帧数超出容量"));
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|_| unavailable("无法读取黄金样本"))?;
    let mut hash = Sha256::new();
    let mut read = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check_cancelled(cancelled)?;
        let count = file
            .read(&mut buffer)
            .map_err(|_| unavailable("无法读取黄金样本"))?;
        if count == 0 {
            break;
        }
        read = read
            .checked_add(count as u64)
            .filter(|total| *total <= bytes)
            .ok_or_else(|| unavailable("黄金样本长度变化"))?;
        hash.update(&buffer[..count]);
    }
    if read != bytes {
        return Err(unavailable("黄金样本长度变化"));
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|_| unavailable("无法检查黄金样本"))?;
    let wav = WavStream::open(&mut file)?;
    validate_wav(wav.info(), rate, frames)?;
    drop(wav);
    check_cancelled(cancelled)?;
    Ok((
        PinnedReference {
            channel_index: index,
            frames,
            file,
        },
        DevelopGoldenReference {
            channel_index: index,
            file_bytes: bytes,
            file_sha256: hash.finalize().into(),
        },
    ))
}

fn validate_wav(info: WavInfo, rate: u32, frames: usize) -> Result<(), AnalysisError> {
    if info.channels != 1
        || info.sample_rate != rate
        || info.frames != frames as u64
        || info.valid_bits_per_sample != info.bits_per_sample
        || !matches!(
            (info.encoding, info.bits_per_sample, info.bytes_per_sample),
            (Encoding::Pcm, 8, 1)
                | (Encoding::Pcm, 16, 2)
                | (Encoding::Pcm, 24, 3)
                | (Encoding::Pcm, 32, 4)
                | (Encoding::Float, 32, 4)
                | (Encoding::Float, 64, 8)
        )
    {
        return Err(unavailable("黄金样本 WAV 格式或冻结窗口不一致"));
    }
    Ok(())
}

// The native capture path is normalized, with positive PCM16 samples restored
// using 32767 rather than 32768. Apply the same convention to a PCM16 golden.
// This intentionally fixes legacy develop's raw-integer-vs-float mismatch;
// previously configured relative limits are not silently converted.
fn develop_normalized_sample(value: f64, info: WavInfo) -> Result<f64, AnalysisError> {
    let value = match (info.encoding, info.bits_per_sample) {
        (Encoding::Pcm, 16) if value > 0.0 => value * 32768.0 / 32767.0,
        (Encoding::Pcm, 8 | 16 | 24 | 32) | (Encoding::Float, 32 | 64) => value,
        _ => return Err(unavailable("黄金样本 PCM 采样格式不受支持")),
    };
    if value.is_finite() {
        Ok(value)
    } else {
        Err(unavailable("黄金样本包含非有限数"))
    }
}

fn unavailable(reason: &'static str) -> AnalysisError {
    AnalysisError::Unavailable(reason)
}
fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<(), AnalysisError> {
    if !matches!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(cancelled)),
        Ok(false)
    ) {
        Err(AnalysisError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav16(samples: &[i16]) -> Vec<u8> {
        wav16_at_rate(samples, 8_000)
    }

    fn wav16_at_rate(samples: &[i16], rate: u32) -> Vec<u8> {
        let bytes = (samples.len() * 2) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(36 + bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&bytes.to_le_bytes());
        for sample in samples {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        wav
    }

    fn config(path: &Path) -> Value {
        json!({"input_device_samplerate":8000,"analysis_duration":0.001,
            "record_duration":0.001,"selected_channels":[0],"vibration_view_channel_index":null,
            "channels":[{"channel_index":0,"golden_sample_path":path,
                "golden_sample_source_channel":3,"golden_sample_start_sample":0,
                "golden_sample_num_samples":8,"golden_sample_start_ms":0,
                "golden_sample_duration_ms":1,"golden_sample_sample_rate":8000,
                "fft_golden_mode":"delta","fft_show_golden_overlay":false,
                "fft_band_limits":[{"kind":"upper","points":[{"freq":100.0,"limit":3.0},{"freq":1000.0,"limit":3.0}]}],
                "oct_golden_mode":"off","oct_show_golden_overlay":false,"oct_band_limits":[]}]})
    }

    #[test]
    fn task4_golden_v1_digests_do_not_change_for_historical_config() {
        let legacy = json!({"selected_channels":[7,3],"channels":[{"channel_index":7},{"channel_index":3}],
            "analysis_duration":0.001,"input_device_samplerate":8000,"vibration_view_channel_index":3});
        let hex = |digest: [u8; 32]| digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        assert_eq!(hex(scope(&legacy, &[7,3], 8000, 8, None).unwrap().0),
            "bb6f45e936733271fb63a78c1d3d3bb143c9ca54be513904b484d1e7be343190");
        let imported = requests(&legacy, &[3], false).unwrap();
        assert_eq!(hex(import_scope(&legacy, &[3], 8000, &imported).unwrap()),
            "cd9dadb0a356edaeae92cfc23d9df209c4c4744de405f75bbed3948b0c9621eb");
        let mut explicit = legacy.clone();
        explicit["vibration_channel_indices"] = json!([3]);
        assert_ne!(scope(&legacy, &[7,3], 8000, 8, None).unwrap().0, scope(&explicit, &[7,3], 8000, 8, None).unwrap().0);
        assert_ne!(import_scope(&legacy, &[3], 8000, &imported).unwrap(), import_scope(&explicit, &[3], 8000, &imported).unwrap());
    }

    #[test]
    fn task4_golden_scope_binds_vibration_set_and_requires_only_acoustic_references() {
        let order = [7,3,6,2,1,0];
        let mut cfg = config(Path::new("REFERENCE.WAV"));
        let channel = cfg["channels"][0].clone();
        cfg["channels"] = json!(order.map(|id| {
            let mut row = channel.clone();
            row["channel_index"] = json!(id);
            row
        }));
        cfg["selected_channels"] = json!(order);
        cfg["vibration_channel_indices"] = json!([2,3]);
        cfg["vibration_view_channel_index"] = json!(3);
        let (hash, rows) = scope(&cfg, &order, 8000, 8, None).unwrap();
        assert_eq!(rows.iter().filter(|row| row.required).map(|row| row.index).collect::<Vec<_>>(), [7,6,1,0]);
        let imported = requests(&cfg, &[7,3], false).unwrap();
        let import_hash = import_scope(&cfg, &[7,3], 8000, &imported).unwrap();
        cfg["vibration_channel_indices"] = json!([6,3]);
        assert_ne!(hash, scope(&cfg, &order, 8000, 8, None).unwrap().0);
        // Even when changing a vibration lane outside the imported mapping.
        assert_ne!(import_hash, import_scope(&cfg, &[7,3], 8000, &requests(&cfg, &[7,3], false).unwrap()).unwrap());
        cfg["vibration_channel_indices"] = json!("bad");
        assert!(requests(&cfg, &order, true).is_err());
    }

    #[test]
    fn frozen_pcm16_matches_native_normalization_and_detects_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("REFERENCE.WAV");
        let original = wav16(&[0, 16384, -16384, 32767, -32768, 7, -9, 0]);
        std::fs::write(&path, &original).unwrap();
        let cfg = config(&path);
        assert!(has_required_goldens(&cfg, &[0]).unwrap());
        let mut set = DevelopGoldens::freeze(root.path(), &cfg, &[0], 8000, 8, &|| false).unwrap();
        let encoded = serde_json::to_vec(set.evidence()).unwrap();
        let evidence: DevelopGoldenEvidence = serde_json::from_slice(&encoded).unwrap();
        let mut too_many = serde_json::to_value(&evidence).unwrap();
        too_many["source_channels"] = json!(vec![0; usize::from(MAX_CHANNELS) + 1]);
        assert!(serde_json::from_value::<DevelopGoldenEvidence>(too_many).is_err());
        let samples = set
            .load(&cfg["channels"][0], &cfg, 8000, 8, &|| false)
            .unwrap();
        assert_eq!(
            samples,
            [
                0.0,
                16384.0 / 32767.0,
                -0.5,
                1.0,
                -1.0,
                7.0 / 32767.0,
                -9.0 / 32768.0,
                0.0
            ]
        );
        assert!(std::fs::write(&path, &original).is_err());
        drop(set);
        let mut tampered = original.clone();
        *tampered.last_mut().unwrap() ^= 1;
        std::fs::write(&path, tampered).unwrap();
        assert!(
            DevelopGoldens::reopen(root.path(), &cfg, &[0], 8000, 8, &evidence, &|| false).is_err()
        );
        std::fs::write(&path, original).unwrap();
        let mut compacted = cfg.clone();
        compacted["ai_binding"] = json!({"state":"unavailable"});
        assert!(
            DevelopGoldens::reopen(root.path(), &compacted, &[0], 8000, 8, &evidence, &|| false)
                .is_ok()
        );
        compacted["channels"][0]["golden_sample_start_ms"] = json!(1);
        assert!(
            DevelopGoldens::reopen(root.path(), &compacted, &[0], 8000, 8, &evidence, &|| false)
                .is_err()
        );
    }

    fn legacy_window_fixture(path: &Path, rate: u32, legacy: u64) -> Value {
        let mut cfg = config(path);
        cfg["input_device_samplerate"] = json!(rate);
        cfg["record_duration"] = json!(9.0);
        cfg["analysis_duration"] = json!(8.7);
        cfg["analysis_window_offset_ms"] = json!(100);
        cfg["channels"][0]["golden_sample_num_samples"] = json!(legacy);
        cfg["channels"][0]["golden_sample_duration_ms"] = json!(8700);
        cfg["channels"][0]["golden_sample_sample_rate"] = json!(rate);
        let wav = wav16_at_rate(&vec![16_384; legacy as usize], rate);
        std::fs::write(path, wav).unwrap();
        cfg
    }

    #[test]
    fn pending_legacy_window_evidence_reopens_for_corrected_measurements() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("REFERENCE.WAV");
        let rate = 48_000;
        let legacy = 417_599;
        let corrected = 417_600;
        let cfg = legacy_window_fixture(&path, rate, legacy);
        let frozen =
            DevelopGoldens::freeze(root.path(), &cfg, &[0], rate, legacy, &|| false).unwrap();
        let evidence = frozen.evidence().clone();
        assert_eq!(evidence.window_frames, legacy);
        frozen
            .validate_context(&cfg, &[0], rate, corrected)
            .unwrap();
        drop(frozen);

        let reopen = |evidence: &DevelopGoldenEvidence| {
            DevelopGoldens::reopen(root.path(), &cfg, &[0], rate, corrected, evidence, &|| false)
        };
        let mut reopened = reopen(&evidence).unwrap();
        assert_eq!(reopened.evidence(), &evidence);
        reopened
            .validate_context(&cfg, &[0], rate, corrected)
            .unwrap();
        let samples = reopened
            .load(&cfg["channels"][0], &cfg, rate, corrected as usize, &|| false)
            .unwrap();
        assert_eq!(samples.len() as u64, legacy);
        assert_eq!(samples[0], 16_384.0 / 32_767.0);
        drop(reopened);

        let mut invalid = evidence.clone();
        invalid.window_frames -= 1;
        assert!(reopen(&invalid).is_err());
        invalid = evidence.clone();
        invalid.scope_sha256[0] ^= 1;
        assert!(reopen(&invalid).is_err());
        let mut tampered = std::fs::read(&path).unwrap();
        *tampered.last_mut().unwrap() ^= 1;
        std::fs::write(&path, tampered).unwrap();
        assert!(reopen(&evidence).is_err());
    }

    #[test]
    fn pending_legacy_window_evidence_rejects_unrelated_measurements() {
        let root = tempfile::tempdir().unwrap();
        let rate = 48_000;
        let legacy = 417_599;
        let unrelated = 384_000;
        let cfg = legacy_window_fixture(&root.path().join("REFERENCE.WAV"), rate, legacy);
        let frozen =
            DevelopGoldens::freeze(root.path(), &cfg, &[0], rate, legacy, &|| false).unwrap();
        let evidence = frozen.evidence().clone();
        let context = frozen.validate_context(&cfg, &[0], rate, unrelated);
        drop(frozen);
        let reopened =
            DevelopGoldens::reopen(root.path(), &cfg, &[0], rate, unrelated, &evidence, &|| false);
        assert_eq!(
            (reopened.is_err(), context.is_err()),
            (true, true),
            "reopen and validate_context must both reject an unrelated window"
        );
    }

    #[test]
    fn optional_missing_overlay_never_turns_into_later_reference() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("LATER.WAV");
        let mut cfg = config(&path);
        cfg["channels"][0]["fft_golden_mode"] = json!("off");
        cfg["channels"][0]["fft_show_golden_overlay"] = json!(true);
        assert!(!has_required_goldens(&cfg, &[0]).unwrap());
        assert!(has_requested_goldens(&cfg, &[0]).unwrap());
        let mut no_reference = cfg.clone();
        no_reference["channels"][0]["fft_show_golden_overlay"] = json!(false);
        assert!(!has_requested_goldens(&no_reference, &[0]).unwrap());
        assert!(DevelopGoldens::freeze(
            Path::new("missing-not-accessed"),
            &no_reference,
            &[0],
            8000,
            8,
            &|| false
        )
        .is_ok());
        let evidence = DevelopGoldens::freeze(root.path(), &cfg, &[0], 8000, 8, &|| false)
            .unwrap()
            .evidence()
            .clone();
        assert!(evidence.references.is_empty());
        std::fs::write(&path, wav16(&[0; 8])).unwrap();
        let mut reopened =
            DevelopGoldens::reopen(root.path(), &cfg, &[0], 8000, 8, &evidence, &|| false).unwrap();
        assert!(reopened
            .load(&cfg["channels"][0], &cfg, 8000, 8, &|| false)
            .is_err());
    }

    #[test]
    fn unavailable_required_foreign_paths_and_cancellation_are_not_promoted() {
        let root = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let path = foreign.path().join("FOREIGN.WAV");
        std::fs::write(&path, wav16(&[0; 8])).unwrap();
        let cfg = config(&path);
        assert!(DevelopGoldens::freeze(root.path(), &cfg, &[0], 8000, 8, &|| false).is_err());
        assert!(matches!(
            DevelopGoldens::freeze(root.path(), &cfg, &[0], 8000, 8, &|| true),
            Err(AnalysisError::Cancelled)
        ));
        assert!(DevelopGoldens::freeze(root.path(), &cfg, &[1], 8000, 8, &|| false).is_err());
    }

    #[test]
    fn integer_and_float_scaling_matches_native_audio_units() {
        let info = WavInfo {
            container: crate::playback_wav::Container::Riff,
            encoding: Encoding::Pcm,
            sample_rate: 8000,
            channels: 1,
            bits_per_sample: 8,
            valid_bits_per_sample: 8,
            bytes_per_sample: 1,
            channel_mask: None,
            frames: 1,
        };
        assert_eq!(develop_normalized_sample(0.0, info).unwrap(), 0.0);
        assert_eq!(develop_normalized_sample(-1.0, info).unwrap(), -1.0);
        let info16 = WavInfo {
            bits_per_sample: 16,
            valid_bits_per_sample: 16,
            bytes_per_sample: 2,
            ..info
        };
        assert_eq!(
            develop_normalized_sample(0.5, info16).unwrap(),
            16384.0 / 32767.0
        );
        let info24 = WavInfo {
            bits_per_sample: 24,
            valid_bits_per_sample: 24,
            bytes_per_sample: 3,
            ..info
        };
        assert_eq!(develop_normalized_sample(0.5, info24).unwrap(), 0.5);
        let info32 = WavInfo {
            bits_per_sample: 32,
            valid_bits_per_sample: 32,
            bytes_per_sample: 4,
            ..info
        };
        assert_eq!(develop_normalized_sample(-0.5, info32).unwrap(), -0.5);
        let float = WavInfo {
            encoding: Encoding::Float,
            ..info32
        };
        assert_eq!(develop_normalized_sample(0.25, float).unwrap(), 0.25);
    }

    #[test]
    fn import_goldens_freeze_reopen_resample_and_report_missing_required() {
        let root = tempfile::tempdir().unwrap();
        let file_path = root.path().join("ref.wav");
        std::fs::write(&file_path, wav16(&[16384, -16384, 0, 8192, 16384, -16384, 0, 8192])).unwrap();
        let cfg = config(&file_path);
        let frozen = DevelopGoldens::freeze_for_import(root.path(), &cfg, &[0], &|| false).unwrap();
        assert!(frozen.missing_required_channels.is_empty());
        let mut goldens = frozen.goldens.unwrap();
        let ev = goldens.import_evidence().unwrap().clone();
        let (same_rate, resampled_same) = goldens
            .load_imported_pinned(&cfg["channels"][0], &cfg, 8000, &|| false)
            .unwrap();
        assert!(!resampled_same);
        assert_eq!(same_rate, [0.5, -0.5, 0.0, 0.25, 0.5, -0.5, 0.0, 0.25]);
        let (up_rate, resampled_diff) = goldens
            .load_imported_pinned(&cfg["channels"][0], &cfg, 16000, &|| false)
            .unwrap();
        assert!(resampled_diff);
        assert!(up_rate.len() >= 15);
        drop(goldens);

        let reopened = DevelopGoldens::reopen_for_import(root.path(), &cfg, &[0], &ev, &|| false).unwrap();
        assert_eq!(reopened.import_evidence(), Some(&ev));
        drop(reopened);

        std::fs::write(&file_path, wav16(&[0; 8])).unwrap();
        assert!(DevelopGoldens::reopen_for_import(root.path(), &cfg, &[0], &ev, &|| false).is_err());

        std::fs::remove_file(&file_path).unwrap();
        let missing = DevelopGoldens::freeze_for_import(root.path(), &cfg, &[0], &|| false).unwrap();
        assert!(missing.goldens.is_none());
        assert_eq!(missing.missing_required_channels, vec![0]);
        assert_eq!(missing.warnings.len(), 1);
    }
}
