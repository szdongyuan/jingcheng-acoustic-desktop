//! Load an existing legacy reference without reading the capture source or
//! trusting a path outside the configured golden sample directory.

use std::path::Path;

use serde_json::Value;

use crate::limit_judgment::GoldenMode;

use super::AnalysisError;
#[cfg(windows)]
use super::{check_cancelled, golden_frame_options, value_number, GoldenFrameOptions};
#[cfg(windows)]
use crate::golden_assets::MAX_GOLDEN_CLIP_FRAMES;

pub(super) fn mode(value: Option<&Value>) -> GoldenMode {
    let value = value.and_then(Value::as_str).unwrap_or_default().trim();
    if value.eq_ignore_ascii_case("absolute") {
        GoldenMode::Absolute
    } else if value.eq_ignore_ascii_case("delta") {
        GoldenMode::Delta
    } else {
        GoldenMode::Off
    }
}

pub(super) struct GoldenSamples<'a> {
    root: Option<&'a Path>,
    #[cfg(windows)]
    pub(super) pinned: Vec<crate::anchored_wav::AnchoredReadWav>,
    #[cfg(windows)]
    develop: Option<&'a mut crate::develop_goldens::DevelopGoldens>,
}

impl<'a> GoldenSamples<'a> {
    pub(super) fn new(root: Option<&'a Path>) -> Self {
        Self {
            root,
            #[cfg(windows)]
            pinned: Vec::new(),
            #[cfg(windows)]
            develop: None,
        }
    }

    #[cfg(windows)]
    pub(super) fn new_develop(goldens: &'a mut crate::develop_goldens::DevelopGoldens) -> Self {
        Self {
            root: None,
            pinned: Vec::new(),
            develop: Some(goldens),
        }
    }

    pub(super) fn load(
        &mut self,
        channel: &Value,
        config: &Value,
        sample_rate: u32,
        window_frames: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Vec<f64>, AnalysisError> {
        #[cfg(windows)]
        if let Some(goldens) = self.develop.as_deref_mut() {
            return goldens.load(channel, config, sample_rate, window_frames, cancelled);
        }
        let root = self.managed_root()?;
        #[cfg(windows)]
        {
            check_cancelled(cancelled)?;
            let lengths =
                GoldenFrameOptions::for_window(config, sample_rate, window_frames as u64)?;
            self.read_verified(
                root,
                channel,
                config.get("input_device_samplerate"),
                sample_rate,
                lengths,
                cancelled,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (root, channel, config, sample_rate, window_frames, cancelled);
            Err(AnalysisError::Unavailable("当前平台无法锁定原黄金样本"))
        }
    }

    /// Validate against the immutable configuration that bound the reference.
    /// A temporary review window can have its own interval and sample rate.
    pub(super) fn load_imported(
        &mut self,
        channel: &Value,
        config: &Value,
        target_rate: u32,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(Vec<f64>, bool), AnalysisError> {
        #[cfg(windows)]
        if let Some(goldens) = self.develop.as_deref_mut() {
            return goldens.load_imported_pinned(channel, config, target_rate, cancelled);
        }
        let root = self.managed_root()?;
        #[cfg(windows)]
        {
            check_cancelled(cancelled)?;
            let configured_rate = config.get("input_device_samplerate");
            let source_rate = value_number(configured_rate)
                .filter(|rate| (1.0..=f64::from(u32::MAX)).contains(rate) && rate.fract() == 0.0)
                .ok_or(AnalysisError::Unavailable("黄金样本绑定的配置采样率无效"))?
                as u32;
            let lengths = golden_frame_options(config, source_rate)?;
            let samples = self.read_verified(
                root,
                channel,
                configured_rate,
                source_rate,
                lengths,
                cancelled,
            )?;
            if source_rate == target_rate {
                return Ok((samples, false));
            }
            let resampled =
                super::resample::resample_reference(&samples, source_rate, target_rate, cancelled)?;
            Ok((resampled, true))
        }
        #[cfg(not(windows))]
        {
            let _ = (root, channel, config, target_rate, cancelled);
            Err(AnalysisError::Unavailable("当前平台无法锁定原黄金样本"))
        }
    }

    fn managed_root(&self) -> Result<&'a Path, AnalysisError> {
        self.root
            .ok_or(AnalysisError::Unavailable("未配置黄金样本受管目录"))
    }

    #[cfg(windows)]
    fn read_verified(
        &mut self,
        root: &Path,
        channel: &Value,
        configured_rate: Option<&Value>,
        sample_rate: u32,
        lengths: GoldenFrameOptions,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Vec<f64>, AnalysisError> {
        use crate::anchored_wav::AnchoredDirectory;
        use crate::playback_wav::WavStream;

        let (path, frames) = verify_binding(channel, configured_rate, sample_rate, lengths)?;
        let mut reference =
            AnchoredDirectory::open_managed_golden_wav(root, path).map_err(|_| {
                AnalysisError::Unavailable("黄金样本缺失、正在写入或不在受管已提交目录")
            })?;
        check_cancelled(cancelled)?;
        let mut wav = WavStream::open(&mut reference)?;
        let info = wav.info();
        if info.channels != 1 {
            return Err(AnalysisError::Unavailable("黄金样本必须是单声道 WAV"));
        }
        if info.sample_rate != sample_rate || info.frames != frames as u64 {
            return Err(AnalysisError::Unavailable(
                "黄金样本 WAV 与配置采样率或分析帧数不一致",
            ));
        }
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(frames)
            .map_err(|_| AnalysisError::Unavailable("无法为黄金样本分配内存"))?;
        samples.resize(frames, 0.0);
        let mut read = 0;
        while read < samples.len() {
            check_cancelled(cancelled)?;
            let end = (read + 4096).min(samples.len());
            let got = wav.read_frames(&mut samples[read..end])?;
            if got == 0 {
                return Err(AnalysisError::Unavailable("黄金样本 WAV 提前结束"));
            }
            read += got;
        }
        check_cancelled(cancelled)?;
        self.pinned.push(reference);
        Ok(samples)
    }
}

#[cfg(windows)]
pub(crate) fn verify_binding<'a>(
    channel: &'a Value,
    configured_rate: Option<&Value>,
    sample_rate: u32,
    lengths: GoldenFrameOptions,
) -> Result<(&'a Path, usize), AnalysisError> {
    let rate = f64::from(sample_rate);
    if sample_rate == 0
        || value_number(configured_rate) != Some(rate)
        || value_number(channel.get("golden_sample_sample_rate")) != Some(rate)
    {
        return Err(AnalysisError::Unavailable(
            "黄金样本采样率与当前配置或录音不一致",
        ));
    }
    let integer = |field| channel[field].as_u64();
    let start = integer("golden_sample_start_sample")
        .ok_or(AnalysisError::Unavailable("黄金样本源起点无效"))?;
    if integer("golden_sample_source_channel").is_none() {
        return Err(AnalysisError::Unavailable("黄金样本源通道无效"));
    }
    let frames = integer("golden_sample_num_samples")
        .filter(|&frames| lengths.accepts(frames))
        .ok_or(AnalysisError::Unavailable(
            "黄金样本与实际分析窗口的帧数不一致",
        ))?;
    if frames > MAX_GOLDEN_CLIP_FRAMES {
        return Err(AnalysisError::Unavailable("黄金样本超出参考计算容量"));
    }
    let rounded_ms = |frames: u64| {
        let ms = (frames as f64 * 1000.0 / rate).round_ties_even();
        (ms < u64::MAX as f64).then_some(ms as u64)
    };
    let start_ms = rounded_ms(start);
    if start_ms.is_none()
        || start_ms != integer("golden_sample_start_ms")
        || rounded_ms(frames) != integer("golden_sample_duration_ms")
    {
        return Err(AnalysisError::Unavailable("黄金样本起点或时长元数据不一致"));
    }
    channel["golden_sample_path"]
        .as_str()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(Path::new)
        .map(|path| (path, frames as usize))
        .ok_or(AnalysisError::Unavailable("未绑定黄金样本文件"))
}

#[cfg(all(test, windows))]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn signed_pcm_reference_is_scaled_to_the_same_voltage_units_as_capture() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy-mono.wav");
        let samples = [16_384_i16, -16_384, 0, 8_192, 16_384, -16_384, 0, 8_192];
        let bytes = (samples.len() * 2) as u32;
        let rate = 8_000_u32;
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(36 + bytes).to_le_bytes());
        file.extend_from_slice(b"WAVEfmt ");
        file.extend_from_slice(&16_u32.to_le_bytes());
        file.extend_from_slice(&1_u16.to_le_bytes()); // signed PCM
        file.extend_from_slice(&1_u16.to_le_bytes()); // mono
        file.extend_from_slice(&rate.to_le_bytes());
        file.extend_from_slice(&(rate * 2).to_le_bytes());
        file.extend_from_slice(&2_u16.to_le_bytes());
        file.extend_from_slice(&16_u16.to_le_bytes());
        file.extend_from_slice(b"data");
        file.extend_from_slice(&bytes.to_le_bytes());
        for sample in samples {
            file.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(&path, file).unwrap();
        let config = json!({
            "golden_sample_path":path, "golden_sample_sample_rate":rate,
            "golden_sample_start_sample":0, "golden_sample_start_ms":0,
            "golden_sample_num_samples":samples.len(), "golden_sample_duration_ms":1,
            "golden_sample_source_channel":3
        });
        let setup = json!({ "input_device_samplerate": rate, "analysis_duration": 0.001 });
        let mut store = GoldenSamples::new(Some(directory.path()));
        let decoded = store
            .load(&config, &setup, rate, samples.len(), &|| false)
            .unwrap();
        assert_eq!(decoded, [0.5, -0.5, 0.0, 0.25, 0.5, -0.5, 0.0, 0.25]);
        let legacy_reference = store
            .load(&config, &setup, rate, samples.len() - 1, &|| false)
            .unwrap();
        assert_eq!(legacy_reference, decoded);
        let mut wrong_frames = config.clone();
        wrong_frames["golden_sample_num_samples"] = json!(samples.len() - 2);
        assert!(matches!(
            store.load(&wrong_frames, &setup, rate, samples.len() - 1, &|| false),
            Err(AnalysisError::Unavailable(
                "黄金样本与实际分析窗口的帧数不一致"
            ))
        ));
        assert!(matches!(
            store.load(
                &config,
                &json!({ "input_device_samplerate": rate * 2, "analysis_duration": 0.001 }),
                rate,
                samples.len(),
                &|| false
            ),
            Err(AnalysisError::Unavailable(
                "黄金样本采样率与当前配置或录音不一致"
            ))
        ));
        assert!(matches!(
            store.load(&config, &setup, rate, samples.len(), &|| true),
            Err(AnalysisError::Cancelled)
        ));
    }
}
