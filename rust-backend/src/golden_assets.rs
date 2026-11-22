//! Bounded inspection and immutable publication of golden WAV clips.
//!
//! A selected WAV is held open for the editing session. Clipping is read-only
//! until the complete selected channel has been decoded. The caller keeps the
//! published file pinned through the binding transaction and coordinates it
//! with capture and configuration edits.

use std::fmt;
use std::fs;
use std::io::{self, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::anchored_wav::{
    AnchorError, AnchorErrorKind, AnchoredDirectory, AnchoredPackageWav, AnchoredReadWav,
    AnchoredWav, DirectoryIdentity,
};
use crate::playback_wav::{WavInfo, WavStream, WavStreamError, MAX_READ_BYTES};
use crate::wav_store::{FinishMode, WavError, WavOutcome, WavSpec, WavStore};

// 120 s at 48 kHz fits the usual production window and the 32 MiB
// per-asset package ceiling when stored as mono float32.
pub const MAX_GOLDEN_CLIP_FRAMES: u64 = 6_000_000;
pub const MAX_GOLDEN_WAVEFORM_POINTS: usize = 1024;
const MAX_CLIP_DECODED_SAMPLES: u64 = 16_000_000;
const MAX_PREVIEW_DECODED_SAMPLES: u64 = 1_048_576;
const MAX_SPARSE_PREVIEW_POINTS: usize = 256;
const MAX_LABEL_BYTES: usize = 1024;
const PACKAGE_WRITE_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub struct GoldenAssetError {
    pub code: &'static str,
    pub message: String,
    /// A failed exclusive creation or sync can leave an unbound artifact.
    /// Never remove it using the pathname alone.
    pub possible_path: Option<PathBuf>,
}

impl fmt::Display for GoldenAssetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(formatter)
    }
}
impl std::error::Error for GoldenAssetError {}

type Result<T> = std::result::Result<T, GoldenAssetError>;

fn failure(code: &'static str, message: impl Into<String>) -> GoldenAssetError {
    GoldenAssetError {
        code,
        message: message.into(),
        possible_path: None,
    }
}

fn asset_failure(error: AnchorError) -> GoldenAssetError {
    GoldenAssetError {
        code: "GOLDEN_ASSET_WRITE_ERROR",
        message: format!("无法保存受管黄金样本：{error}"),
        possible_path: error.possible_file,
    }
}

fn wav_failure(error: WavError) -> GoldenAssetError {
    GoldenAssetError {
        code: "GOLDEN_ASSET_WRITE_ERROR",
        message: format!("无法保存受管黄金样本：{error}"),
        possible_path: error.path,
    }
}

fn decode_failure(error: WavStreamError) -> GoldenAssetError {
    failure(
        "GOLDEN_SOURCE_ERROR",
        format!("无法读取黄金样本源 WAV：{error}"),
    )
}

fn decimal<S: Serializer>(value: &u64, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

#[derive(Clone, Debug, Serialize)]
pub struct GoldenSourceInfo {
    pub file_name: String,
    pub sample_rate: u32,
    pub channels: u16,
    #[serde(serialize_with = "decimal")]
    pub frames: u64,
}

#[derive(Debug, Serialize)]
pub struct GoldenWaveformPoint {
    #[serde(serialize_with = "decimal")]
    pub frame: u64,
    pub min: f64,
    pub max: f64,
}

#[derive(Debug, Serialize)]
pub struct GoldenWaveform {
    pub source_channel: usize,
    #[serde(serialize_with = "decimal")]
    pub start_frame: u64,
    #[serde(serialize_with = "decimal")]
    pub end_frame: u64,
    /// Very long overviews read a centered subset of each displayed bin. The
    /// exact crop always decodes every frame selected for the golden sample.
    pub decimated: bool,
    pub points: Vec<GoldenWaveformPoint>,
}

pub struct GoldenSource {
    file_name: String,
    wav: WavStream<AnchoredReadWav>,
}

impl fmt::Debug for GoldenSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.info().fmt(formatter)
    }
}

impl GoldenSource {
    /// The path must come from the trusted desktop file picker. Open one
    /// local regular WAV without granting another process write/delete access.
    pub fn open(path: &Path) -> Result<Self> {
        let file = AnchoredDirectory::open_selected_wav(path).map_err(|error| {
            failure("GOLDEN_SOURCE_ERROR", format!("无法打开所选 WAV：{error}"))
        })?;
        Self::from_anchored_input(path, file)
    }

    /// Inspect and pin an already bound asset within the same managed root
    /// and committed-file rules used by the analysis worker.
    pub fn open_managed(root: &Path, path: &Path) -> Result<Self> {
        let file = AnchoredDirectory::open_managed_golden_wav(root, path).map_err(|error| {
            failure(
                "GOLDEN_SOURCE_ERROR",
                format!("无法打开原黄金样本：{error}"),
            )
        })?;
        Self::from_anchored_input(path, file)
    }

    fn from_anchored_input(path: &Path, file: AnchoredReadWav) -> Result<Self> {
        let wav = WavStream::open(file).map_err(decode_failure)?;
        if wav.info().frames == 0 {
            return Err(failure("GOLDEN_SOURCE_ERROR", "所选 WAV 没有音频帧"));
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("anchored file name was validated")
            .to_owned();
        Ok(Self { file_name, wav })
    }

    pub fn info(&self) -> GoldenSourceInfo {
        let info = self.wav.info();
        GoldenSourceInfo {
            file_name: self.file_name.clone(),
            sample_rate: info.sample_rate,
            channels: info.channels,
            frames: info.frames,
        }
    }

    /// Compute peak envelopes over a half-open frame range. Long-file
    /// overviews are deliberately sampled. Zooming into a shorter window
    /// exposes exact extrema without loading the full source into memory.
    pub fn preview(
        &mut self,
        source_channel: usize,
        start_frame: u64,
        end_frame: u64,
        points: usize,
    ) -> Result<GoldenWaveform> {
        let info = self.wav.info();
        let range_frames = end_frame
            .checked_sub(start_frame)
            .filter(|&frames| frames > 0)
            .ok_or_else(|| failure("INVALID_GOLDEN_WINDOW", "波形预览范围为空或无效"))?;
        validate_window(info, source_channel, start_frame, range_frames)?;
        if !(1..=MAX_GOLDEN_WAVEFORM_POINTS).contains(&points) {
            return Err(failure("INVALID_GOLDEN_WINDOW", "波形预览点数超出范围"));
        }
        let channels = u64::from(info.channels);
        let exact = range_frames <= MAX_PREVIEW_DECODED_SAMPLES / channels;
        // Bound the number of disk seeks as well as decoded samples on long
        // recordings. Zoomed windows can use every requested point.
        let points = if exact {
            points
        } else {
            points.min(MAX_SPARSE_PREVIEW_POINTS)
        };
        let point_count = range_frames.min(points as u64);
        let frames_per_point = MAX_PREVIEW_DECODED_SAMPLES / channels / point_count;
        let mut buffer = decode_buffer(info)?;
        let mut result = Vec::with_capacity(point_count as usize);
        let mut decimated = false;

        for point in 0..point_count {
            let start = start_frame + scale_frame(range_frames, point, point_count);
            let width = scale_frame(range_frames, point + 1, point_count) - (start - start_frame);
            let read_frames = if exact {
                width
            } else {
                width.min(frames_per_point)
            };
            decimated |= read_frames != width;
            let first_read = start + (width - read_frames) / 2;
            if self.wav.frames_read() != first_read {
                self.wav.seek_frame(first_read).map_err(decode_failure)?;
            }
            let mut minimum = f64::INFINITY;
            let mut maximum = f64::NEG_INFINITY;
            for_each_sample(
                &mut self.wav,
                &mut buffer,
                source_channel,
                read_frames,
                &|| false,
                |sample| {
                    minimum = minimum.min(sample);
                    maximum = maximum.max(sample);
                    Ok(())
                },
            )?;
            result.push(GoldenWaveformPoint {
                frame: start + width / 2,
                min: minimum,
                max: maximum,
            });
        }
        Ok(GoldenWaveform {
            source_channel,
            start_frame,
            end_frame,
            decimated,
            points: result,
        })
    }

    /// Decode an exact source channel and frame range without mutating files.
    /// PCM is normalized by the shared WAV decoder. Float samples are kept
    /// without clipping and must be representable in the managed f32 format.
    pub fn extract(
        &mut self,
        source_channel: usize,
        start_frame: u64,
        frame_count: u64,
        expected_sample_rate: u32,
        label: Option<&str>,
    ) -> Result<GoldenClip> {
        let info = self.wav.info();
        validate_window(info, source_channel, start_frame, frame_count)?;
        if info.sample_rate != expected_sample_rate {
            return Err(failure(
                "GOLDEN_SAMPLE_RATE_MISMATCH",
                "黄金样本采样率与当前输入采样率不一致",
            ));
        }
        if frame_count > MAX_GOLDEN_CLIP_FRAMES
            || frame_count > MAX_CLIP_DECODED_SAMPLES / u64::from(info.channels)
        {
            return Err(failure("INVALID_GOLDEN_WINDOW", "黄金样本片段超出处理容量"));
        }
        let label = normalized_label(label, &self.file_name)?;
        let start_ms = milliseconds(start_frame, info.sample_rate)?;
        let duration_ms = milliseconds(frame_count, info.sample_rate)?;
        let samples = decode_clip(
            &mut self.wav,
            source_channel,
            start_frame,
            frame_count,
            &|| false,
        )?;
        Ok(GoldenClip {
            samples,
            provenance: GoldenProvenance {
                source_channel,
                start_frame,
                start_ms,
                duration_ms,
                sample_rate: info.sample_rate,
                label,
            },
        })
    }
}

fn scale_frame(frames: u64, point: u64, count: u64) -> u64 {
    (u128::from(frames) * u128::from(point) / u128::from(count)) as u64
}

fn validate_window(info: WavInfo, channel: usize, start: u64, frames: u64) -> Result<()> {
    if channel >= usize::from(info.channels) {
        return Err(failure("INVALID_GOLDEN_CHANNEL", "黄金样本源通道无效"));
    }
    if frames == 0
        || start
            .checked_add(frames)
            .is_none_or(|end| end > info.frames)
    {
        return Err(failure("INVALID_GOLDEN_WINDOW", "黄金样本窗口超出音频长度"));
    }
    Ok(())
}

fn decode_buffer(info: WavInfo) -> Result<Vec<f64>> {
    let channels = usize::from(info.channels);
    let bytes_per_frame = channels * usize::from(info.bytes_per_sample);
    let samples = (MAX_READ_BYTES / bytes_per_frame).min(4096) * channels;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(samples)
        .map_err(|_| failure("GOLDEN_SOURCE_ERROR", "无法为 WAV 读取分配内存"))?;
    buffer.resize(samples, 0.0);
    Ok(buffer)
}

fn for_each_sample<R: Read + Seek>(
    wav: &mut WavStream<R>,
    buffer: &mut [f64],
    channel: usize,
    mut frames: u64,
    cancelled: &dyn Fn() -> bool,
    mut consume: impl FnMut(f64) -> Result<()>,
) -> Result<()> {
    let channels = usize::from(wav.info().channels);
    while frames > 0 {
        check_decode_cancelled(cancelled)?;
        let request = frames.min((buffer.len() / channels) as u64) as usize;
        let read = wav
            .read_frames(&mut buffer[..request * channels])
            .map_err(decode_failure)?;
        if read == 0 {
            return Err(failure("GOLDEN_SOURCE_ERROR", "黄金样本源 WAV 提前结束"));
        }
        for frame in buffer[..read * channels].chunks_exact(channels) {
            consume(frame[channel])?;
        }
        frames -= read as u64;
    }
    Ok(())
}

fn check_decode_cancelled(cancelled: &dyn Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(failure("GOLDEN_DECODE_CANCELLED", "黄金样本解码已取消"));
    }
    Ok(())
}

fn normalized_label(label: Option<&str>, fallback: &str) -> Result<String> {
    let label = label
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback);
    if label.len() > MAX_LABEL_BYTES || label.contains('\0') {
        return Err(failure("INVALID_ARGUMENT", "黄金样本标签无效"));
    }
    Ok(label.to_owned())
}

fn decode_clip<R: Read + Seek>(
    wav: &mut WavStream<R>,
    channel: usize,
    start: u64,
    frames: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<f32>> {
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(frames as usize)
        .map_err(|_| failure("GOLDEN_SOURCE_ERROR", "无法为黄金样本片段分配内存"))?;
    let mut buffer = decode_buffer(wav.info())?;
    wav.seek_frame(start).map_err(decode_failure)?;
    for_each_sample(wav, &mut buffer, channel, frames, cancelled, |sample| {
        let stored = sample as f32;
        if !stored.is_finite() {
            return Err(failure(
                "GOLDEN_SOURCE_ERROR",
                "源 WAV 样本超出黄金样本浮点格式范围",
            ));
        }
        samples.push(stored);
        Ok(())
    })?;
    Ok(samples)
}

fn milliseconds(frames: u64, rate: u32) -> Result<u64> {
    // Use the same ties-to-even rounding as the legacy binding validator.
    let value = (frames as f64 * 1000.0 / f64::from(rate)).round_ties_even();
    if value >= i64::MAX as f64 {
        return Err(failure(
            "INVALID_GOLDEN_WINDOW",
            "黄金样本时间超出数据库范围",
        ));
    }
    Ok(value as u64)
}

pub struct GoldenClip {
    samples: Vec<f32>,
    provenance: GoldenProvenance,
}

/// The original bytes of a validated, already cropped mono WAV from a
/// configuration package. Sharing the archive buffer avoids another full copy.
pub struct PackagedGolden {
    bytes: Arc<Vec<u8>>,
    frames: u64,
    provenance: GoldenProvenance,
}

struct GoldenProvenance {
    source_channel: usize,
    start_frame: u64,
    start_ms: u64,
    duration_ms: u64,
    sample_rate: u32,
    label: String,
}

impl GoldenProvenance {
    fn binding(self, path: PathBuf, frames: u64) -> GoldenBinding {
        GoldenBinding {
            golden_sample_path: path,
            golden_sample_label: self.label,
            golden_sample_source_channel: self.source_channel,
            golden_sample_start_sample: self.start_frame,
            golden_sample_num_samples: frames,
            golden_sample_start_ms: self.start_ms,
            golden_sample_duration_ms: self.duration_ms,
            golden_sample_sample_rate: self.sample_rate,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct GoldenBinding {
    pub golden_sample_path: PathBuf,
    pub golden_sample_label: String,
    pub golden_sample_source_channel: usize,
    pub golden_sample_start_sample: u64,
    pub golden_sample_num_samples: u64,
    pub golden_sample_start_ms: u64,
    pub golden_sample_duration_ms: u64,
    pub golden_sample_sample_rate: u32,
}

/// The fully synced mono WAV remains pinned while the caller commits its
/// catalog binding. On an uncertain database outcome, retain the file.
#[must_use]
pub struct PublishedGolden {
    binding: GoldenBinding,
    _file: WavStore<AnchoredWav>,
}

impl fmt::Debug for PublishedGolden {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublishedGolden")
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

impl PublishedGolden {
    pub fn binding(&self) -> &GoldenBinding {
        &self.binding
    }
}

/// A new package WAV held through its catalog transaction. Dropping an asset
/// releases the pin and keeps its bytes, including after an uncertain commit.
#[must_use]
pub struct PublishedPackagedGolden {
    binding: GoldenBinding,
    file: AnchoredPackageWav,
}

impl PublishedPackagedGolden {
    pub fn binding(&self) -> &GoldenBinding {
        &self.binding
    }

    /// Recheck the saved pathname through read-attributes handles before
    /// binding this still-pinned asset. No waveform bytes are read or synced.
    pub fn verify_location(&self) -> Result<()> {
        verify_published_wav(self.file.wav())
    }

    /// Discard after the caller confirms that no catalog reference was committed.
    pub fn discard_unbound(self) -> Result<()> {
        discard_package_wav(self.file)
    }
}

impl PackagedGolden {
    /// A packaged WAV is already cropped to mono. Preserve its original
    /// source channel and frame offset as provenance, without seeking to that
    /// offset a second time in the asset.
    pub fn new(
        bytes: Arc<Vec<u8>>,
        metadata: &Value,
        expected_rate: u32,
        expected_frames: u64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self> {
        check_decode_cancelled(cancelled)?;
        let mismatch = || {
            failure(
                "INVALID_GOLDEN_BINDING",
                "配置包的黄金样本元数据与分析窗口不符",
            )
        };
        if expected_frames == 0 || expected_rate == 0 {
            return Err(mismatch());
        }
        let integer = |name| metadata[name].as_u64().ok_or_else(mismatch);
        let source_channel =
            u16::try_from(integer("golden_sample_source_channel")?).map_err(|_| mismatch())?;
        let start_frame = integer("golden_sample_start_sample")?;
        if start_frame
            .checked_add(expected_frames)
            .is_none_or(|end| end > 9_007_199_254_740_991)
        {
            return Err(mismatch());
        }
        let start_ms = milliseconds(start_frame, expected_rate)?;
        let duration_ms = milliseconds(expected_frames, expected_rate)?;
        if integer("golden_sample_num_samples")? != expected_frames
            || integer("golden_sample_start_ms")? != start_ms
            || integer("golden_sample_duration_ms")? != duration_ms
            || metadata["golden_sample_sample_rate"].as_f64() != Some(f64::from(expected_rate))
        {
            return Err(mismatch());
        }
        let label = match metadata.get("golden_sample_label") {
            None | Some(Value::Null) => normalized_label(None, "黄金样本")?,
            Some(Value::String(label)) => normalized_label(Some(label), "黄金样本")?,
            _ => return Err(mismatch()),
        };
        let mut wav = WavStream::open(Cursor::new(bytes.as_slice())).map_err(decode_failure)?;
        let info = wav.info();
        if info.channels != 1 || info.sample_rate != expected_rate || info.frames != expected_frames
        {
            return Err(failure(
                "INVALID_GOLDEN_BINDING",
                "配置包的黄金 WAV 需要与分析帧数和采样率匹配的单声道样本",
            ));
        }
        let mut buffer = decode_buffer(info)?;
        for_each_sample(&mut wav, &mut buffer, 0, expected_frames, cancelled, |_| {
            Ok(())
        })?;
        check_decode_cancelled(cancelled)?;
        Ok(Self {
            bytes,
            frames: expected_frames,
            provenance: GoldenProvenance {
                source_channel: usize::from(source_channel),
                start_frame,
                start_ms,
                duration_ms,
                sample_rate: expected_rate,
                label,
            },
        })
    }

    pub fn publish(
        self,
        managed_root: &Path,
        config_id: i64,
        channel_index: usize,
    ) -> Result<PublishedPackagedGolden> {
        self.stage(managed_root, Some(config_id), channel_index, &|| false)
    }

    /// Write and sync exactly the archived bytes before starting the binding
    /// transaction. A new configuration may still lack a saved ID. In that
    /// case the final managed pathname is under the shared imported directory.
    pub fn stage(
        self,
        managed_root: &Path,
        config_id: Option<i64>,
        channel_index: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<PublishedPackagedGolden> {
        let check_cancelled = || {
            if cancelled() {
                Err(failure("GOLDEN_STAGE_CANCELLED", "黄金样本暂存已取消"))
            } else {
                Ok(())
            }
        };
        check_cancelled()?;
        let mut file = create_golden_wav(
            managed_root,
            config_id,
            channel_index,
            AnchoredDirectory::create_package_wav,
        )?;
        let write_failed = |error| {
            failure(
                "GOLDEN_ASSET_WRITE_ERROR",
                format!("无法完整同步配置包的黄金 WAV：{error}"),
            )
        };
        let saved = (|| {
            for bytes in self.bytes.chunks(PACKAGE_WRITE_CHUNK_BYTES) {
                check_cancelled()?;
                file.write_chunk(bytes).map_err(write_failed)?;
            }
            check_cancelled()?;
            file.sync_all().map_err(write_failed)?;
            check_cancelled()?;
            verify_published_wav(file.wav())?;
            check_cancelled()
        })();
        if let Err(mut error) = saved {
            match discard_package_wav(file) {
                Ok(()) => error.possible_path = None,
                Err(cleanup) => {
                    error.message = format!("{}。{}", error.message, cleanup.message);
                    error.possible_path = cleanup.possible_path;
                }
            }
            return Err(error);
        }
        Ok(PublishedPackagedGolden {
            binding: self
                .provenance
                .binding(file.wav().path().to_owned(), self.frames),
            file,
        })
    }
}

impl GoldenClip {
    pub fn publish(
        self,
        managed_root: &Path,
        config_id: i64,
        channel_index: usize,
    ) -> Result<PublishedGolden> {
        let file = create_golden_wav(
            managed_root,
            Some(config_id),
            channel_index,
            AnchoredDirectory::create_wav,
        )?;
        let path = file.path().to_owned();
        let expected_frames = self.samples.len() as u64;
        let spec = WavSpec {
            sample_rate: self.provenance.sample_rate,
            channels: 1,
            expected_frames,
        };
        let mut wav = WavStore::from_anchored(file, spec).map_err(wav_failure)?;
        wav.append(&self.samples).map_err(wav_failure)?;
        let result = wav.finish(FinishMode::Complete);
        if result.outcome != WavOutcome::Complete {
            return Err(GoldenAssetError {
                code: "GOLDEN_ASSET_WRITE_ERROR",
                message: format!(
                    "黄金样本未能完整同步：{}",
                    result.error.as_deref().unwrap_or("帧数不一致")
                ),
                possible_path: Some(result.path),
            });
        }
        verify_published_wav(wav.anchored_file())?;
        Ok(PublishedGolden {
            binding: self.provenance.binding(path, expected_frames),
            _file: wav,
        })
    }
}

fn create_golden_wav<T>(
    managed_root: &Path,
    config_id: Option<i64>,
    channel_index: usize,
    create: impl Fn(AnchoredDirectory, &str, &DirectoryIdentity) -> std::result::Result<T, AnchorError>,
) -> Result<T> {
    if config_id.is_some_and(|id| id <= 0) || channel_index > i64::MAX as usize {
        return Err(failure("INVALID_ARGUMENT", "黄金样本目标配置或通道无效"));
    }
    let managed_root = std::path::absolute(managed_root).map_err(|error| {
        failure(
            "GOLDEN_ASSET_WRITE_ERROR",
            format!("无法定位黄金样本受管目录：{error}"),
        )
    })?;
    let directory = match config_id {
        Some(id) => managed_root.join(format!("config_{id}")),
        None => managed_root.join("imported"),
    };
    const SYMBOLS: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    for _ in 0..8 {
        let mut random = [0_u8; 5];
        getrandom::fill(&mut random).map_err(|error| {
            failure(
                "GOLDEN_ASSET_WRITE_ERROR",
                format!("无法为黄金样本生成文件名：{error}"),
            )
        })?;
        let number = random
            .iter()
            .fold(0_u64, |number, &byte| (number << 8) | u64::from(byte));
        let name: String = (0..8)
            .rev()
            .map(|position| char::from(SYMBOLS[((number >> (position * 5)) & 31) as usize]))
            .chain(".WAV".chars())
            .collect();
        let anchor = open_or_create_directory(&directory)?;
        let identity = anchor.identity().clone();
        match create(anchor, &name, &identity) {
            Ok(wav) => return Ok(wav),
            Err(error) if error.kind == AnchorErrorKind::AlreadyExists => continue,
            Err(error) => return Err(asset_failure(error)),
        }
    }
    Err(failure(
        "GOLDEN_ASSET_WRITE_ERROR",
        "无法为黄金样本保留唯一文件名",
    ))
}

fn verify_published_wav(file: &AnchoredWav) -> Result<()> {
    // Legacy configurations store a drive path. Verify that this name still
    // resolves to the held WAV immediately before binding.
    file.verify_logical_location()
        .map_err(|error| GoldenAssetError {
            code: "GOLDEN_ASSET_WRITE_ERROR",
            message: format!("已同步的黄金样本路径无法核对：{error}"),
            possible_path: Some(file.resolved_guid_path().to_owned()),
        })
}

fn discard_package_wav(file: AnchoredPackageWav) -> Result<()> {
    let path = file.wav().resolved_guid_path().to_owned();
    file.discard_unbound().map_err(|error| GoldenAssetError {
        code: "GOLDEN_ASSET_CLEANUP_ERROR",
        message: format!("无法删除未绑定的黄金样本 {}：{error}", path.display()),
        possible_path: Some(path),
    })
}

fn open_or_create_directory(directory: &Path) -> Result<AnchoredDirectory> {
    let mut missing = Vec::new();
    let mut current = directory;
    let mut parent = loop {
        match AnchoredDirectory::open(current) {
            Ok(anchor) => break anchor,
            Err(error)
                if error.kind == AnchorErrorKind::Unavailable
                    && fs::symlink_metadata(current)
                        .is_err_and(|io| io.kind() == io::ErrorKind::NotFound) =>
            {
                missing.push(current);
                current = current.parent().ok_or_else(|| asset_failure(error))?;
            }
            Err(error) => return Err(asset_failure(error)),
        }
    };
    for child in missing.into_iter().rev() {
        let name = child
            .file_name()
            .ok_or_else(|| failure("GOLDEN_ASSET_WRITE_ERROR", "黄金样本目录无效"))?;
        // The already pinned parent excludes reparse points and rename. Use
        // its volume path while creating and reopen each child under that
        // verified parent before moving deeper into the hierarchy.
        match fs::create_dir(parent.resolved_guid_directory().join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(failure(
                    "GOLDEN_ASSET_WRITE_ERROR",
                    format!("无法创建黄金样本目录：{error}"),
                ))
            }
        }
        let opened = AnchoredDirectory::open(child).map_err(asset_failure)?;
        if opened.resolved_guid_directory().parent() != Some(parent.resolved_guid_directory()) {
            return Err(failure(
                "GOLDEN_ASSET_WRITE_ERROR",
                "黄金样本目录在打开期间发生变化",
            ));
        }
        parent = opened;
    }
    Ok(parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_wav(path: &Path, sample_rate: u32, channels: u16, samples: &[f32]) {
        let mut writer = WavStore::create_new(
            path,
            WavSpec {
                sample_rate,
                channels,
                expected_frames: (samples.len() / usize::from(channels)) as u64,
            },
        )
        .unwrap();
        writer.append(samples).unwrap();
        assert_eq!(
            writer.finish(FinishMode::Complete).outcome,
            WavOutcome::Complete
        );
    }

    fn packaged_float64(samples: &[f64]) -> Arc<Vec<u8>> {
        let data_len = u32::try_from(samples.len() * 8).unwrap();
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(48 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt \x10\0\0\0\x03\0\x01\0");
        bytes.extend_from_slice(&1000u32.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(b"\x08\0\x40\0JUNK\x04\0\0\0keepdata");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        Arc::new(bytes)
    }

    fn packaged_metadata(frames: u64) -> Value {
        serde_json::json!({
            "golden_sample_label": "  原始采样.wav  ",
            "golden_sample_source_channel": 7,
            "golden_sample_start_sample": 100,
            "golden_sample_num_samples": frames,
            "golden_sample_start_ms": 100,
            "golden_sample_duration_ms": frames,
            "golden_sample_sample_rate": 1000.0,
        })
    }

    #[test]
    fn validates_packaged_audio_in_blocks_beyond_the_interactive_crop_limit() {
        let frames = MAX_GOLDEN_CLIP_FRAMES + 1;
        let bytes = packaged_float64(&vec![0.0; frames as usize]);
        assert!(
            PackagedGolden::new(bytes, &packaged_metadata(frames), 1000, frames, &|| false).is_ok()
        );
    }

    #[test]
    fn package_publication_preserves_float64_wav_bytes_and_source_coordinates() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data").join("golden_samples");
        let bytes =
            packaged_float64(&[std::f64::consts::PI, -0.0, f64::from(f32::MAX) * 2.0, -0.75]);
        let mut metadata = packaged_metadata(4);
        let asset = PackagedGolden::new(Arc::clone(&bytes), &metadata, 1000, 4, &|| false).unwrap();
        let published = asset.publish(&root, 9, 2).unwrap();
        let binding = published.binding();
        assert!(binding
            .golden_sample_path
            .starts_with(root.join("config_9")));
        assert_eq!(binding.golden_sample_source_channel, 7);
        assert_eq!(binding.golden_sample_start_sample, 100);
        assert_eq!(binding.golden_sample_start_ms, 100);
        assert_eq!(binding.golden_sample_num_samples, 4);
        assert_eq!(binding.golden_sample_duration_ms, 4);
        assert_eq!(binding.golden_sample_sample_rate, 1000);
        assert_eq!(binding.golden_sample_label, "原始采样.wav");
        assert!(fs::OpenOptions::new()
            .write(true)
            .open(&binding.golden_sample_path)
            .is_err());
        let path = binding.golden_sample_path.clone();
        drop(published);
        assert_eq!(fs::read(path).unwrap().as_slice(), bytes.as_slice());

        metadata["golden_sample_start_ms"] = serde_json::json!(101);
        assert!(matches!(
            PackagedGolden::new(bytes, &metadata, 1000, 4, &|| false),
            Err(error) if error.code == "INVALID_GOLDEN_BINDING"
        ));
    }

    #[test]
    fn package_validation_checks_later_blocks_and_can_cancel_between_them() {
        let frames = 5000;
        let mut samples = vec![0.125; frames];
        samples[frames - 1] = f64::NAN;
        let bytes = packaged_float64(&samples);
        let metadata = packaged_metadata(frames as u64);
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            let previous = checks.get();
            checks.set(previous + 1);
            previous >= 2
        };
        assert!(matches!(
            PackagedGolden::new(Arc::clone(&bytes), &metadata, 1000, frames as u64, &cancelled),
            Err(error) if error.code == "GOLDEN_DECODE_CANCELLED"
        ));
        assert!(matches!(
            PackagedGolden::new(bytes, &metadata, 1000, frames as u64, &|| false),
            Err(error) if error.code == "GOLDEN_SOURCE_ERROR"
        ));
    }

    #[test]
    fn package_staging_without_config_preserves_provenance_and_removes_cancelled_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("golden_samples");
        let imported = root.join("imported");
        let frames = 9000_u64;
        let bytes = packaged_float64(&vec![0.125; frames as usize]);
        let metadata = packaged_metadata(frames);
        let asset =
            || PackagedGolden::new(Arc::clone(&bytes), &metadata, 1000, frames, &|| false).unwrap();
        let staged = asset().stage(&root, None, 2, &|| false).unwrap();
        let binding = staged.binding();
        assert_eq!(
            binding.golden_sample_path.parent(),
            Some(imported.as_path())
        );
        assert_eq!(binding.golden_sample_source_channel, 7);
        assert_eq!(binding.golden_sample_start_sample, 100);
        assert_eq!(binding.golden_sample_num_samples, frames);
        let path = binding.golden_sample_path.clone();
        staged.verify_location().unwrap();
        drop(staged);
        let mut reopened = AnchoredDirectory::open_managed_golden_wav(&root, &path).unwrap();
        let mut read_back = Vec::new();
        reopened.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back.as_slice(), bytes.as_slice());

        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            let previous = checks.get();
            checks.set(previous + 1);
            previous >= 2 // Allow the first chunk but stop before the second.
        };
        let error = match asset().stage(&root, None, 3, &cancelled) {
            Err(error) => error,
            Ok(_) => panic!("cancelled package WAV was kept"),
        };
        assert_eq!(error.code, "GOLDEN_STAGE_CANCELLED");
        assert!(error.possible_path.is_none());
        let remaining = fs::read_dir(imported)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(remaining, vec![path]);
    }

    #[test]
    fn discards_only_the_new_package_asset_through_its_held_handle() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("config_9");
        fs::create_dir(&directory).unwrap();
        let existing = directory.join("saved.wav");
        example_wav(&existing, 1000, 1, &[-0.25, 0.0, 0.125, 0.75]);
        let original = fs::read(&existing).unwrap();

        let metadata = packaged_metadata(4);
        let bytes = packaged_float64(&[-0.5, 0.125, 0.25, 0.5]);
        let imported = PackagedGolden::new(bytes, &metadata, 1000, 4, &|| false)
            .unwrap()
            .publish(temp.path(), 9, 2)
            .unwrap();
        let path = imported.binding().golden_sample_path.clone();
        assert_ne!(path, existing);
        assert!(path.exists());
        imported.discard_unbound().unwrap();
        assert_eq!(
            fs::symlink_metadata(path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(fs::read(existing).unwrap(), original);
    }

    #[test]
    fn reads_exact_stereo_clip_and_publishes_a_pinned_mono_reference() {
        fn assert_send<T: Send>() {}
        assert_send::<GoldenSource>();
        assert_send::<PackagedGolden>();
        assert_send::<PublishedGolden>();
        assert_send::<PublishedPackagedGolden>();
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("音频 stereo.WAV");
        let channel = [
            -2.0_f32, 0.0, 4.0, 1.0, -3.0, -0.0, 0.25, -0.75, 1.5, 0.125, 0.5, -1.25,
        ];
        let samples = channel
            .into_iter()
            .flat_map(|sample| [0.0, sample])
            .collect::<Vec<_>>();
        example_wav(&original, 2000, 2, &samples);
        let mut source = GoldenSource::open(&original).unwrap();
        assert_eq!(source.info().file_name, "音频 stereo.WAV");
        assert_eq!(serde_json::to_value(source.info()).unwrap()["frames"], "12");
        assert!(fs::OpenOptions::new().write(true).open(&original).is_err());
        let preview = source.preview(1, 2, 8, 3).unwrap();
        assert!(!preview.decimated);
        assert_eq!(
            preview
                .points
                .iter()
                .map(|p| (p.frame, p.min, p.max))
                .collect::<Vec<_>>(),
            [(3, 1.0, 4.0), (5, -3.0, -0.0), (7, -0.75, 0.25)]
        );
        let clip = source.extract(1, 5, 7, 2000, Some("  黄金 A  ")).unwrap();
        let root = temp.path().join("data").join("golden_samples");
        assert!(!root.exists());
        let first = clip.publish(&root, 8, 0).unwrap();
        let binding = first.binding().clone();
        assert!(binding
            .golden_sample_path
            .starts_with(root.join("config_8")));
        assert_eq!(binding.golden_sample_label, "黄金 A");
        assert_eq!(binding.golden_sample_source_channel, 1);
        assert_eq!(binding.golden_sample_start_sample, 5);
        assert_eq!(binding.golden_sample_num_samples, 7);
        assert_eq!(binding.golden_sample_start_ms, 2);
        assert_eq!(binding.golden_sample_duration_ms, 4);
        assert!(fs::OpenOptions::new()
            .write(true)
            .open(&binding.golden_sample_path)
            .is_err());
        let second = source
            .extract(1, 5, 7, 2000, None)
            .unwrap()
            .publish(&root, 8, 0)
            .unwrap();
        assert_ne!(
            second.binding().golden_sample_path,
            binding.golden_sample_path
        );
        drop(first);
        let mut published = GoldenSource::open_managed(&root, &binding.golden_sample_path).unwrap();
        assert_eq!(published.info().channels, 1);
        assert_eq!(published.info().sample_rate, 2000);
        let reopened = published.extract(0, 0, 7, 2000, None).unwrap();
        assert_eq!(
            reopened
                .samples
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            channel[5..]
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        );
        assert!(GoldenSource::open_managed(&root, &original).is_err());
    }

    #[test]
    fn invalid_windows_and_unrepresentable_samples_never_publish() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source.wav");
        example_wav(&path, 48000, 1, &[1.0, 2.0, 3.0]);
        let mut source = GoldenSource::open(&path).unwrap();
        assert_eq!(
            source.extract(1, 0, 1, 48000, None).err().unwrap().code,
            "INVALID_GOLDEN_CHANNEL"
        );
        assert_eq!(
            source.extract(0, 2, 2, 48000, None).err().unwrap().code,
            "INVALID_GOLDEN_WINDOW"
        );
        assert_eq!(
            source.extract(0, 0, 1, 44100, None).err().unwrap().code,
            "GOLDEN_SAMPLE_RATE_MISMATCH"
        );
        assert_eq!(
            source
                .preview(0, 0, 3, MAX_GOLDEN_WAVEFORM_POINTS + 1)
                .unwrap_err()
                .code,
            "INVALID_GOLDEN_WINDOW"
        );
        assert_eq!(
            source.extract(0, 0, 2, 48000, None).unwrap().samples,
            [1.0, 2.0]
        );

        let float64_path = temp.path().join("float64.wav");
        let mut header = b"RIFF\x2c\0\0\0WAVEfmt \x10\0\0\0\x03\0\x01\0".to_vec();
        header.extend_from_slice(&48000_u32.to_le_bytes());
        header.extend_from_slice(&(48000_u32 * 8).to_le_bytes());
        header.extend_from_slice(b"\x08\0\x40\0data\x08\0\0\0");
        header.extend_from_slice(&f64::MAX.to_le_bytes());
        fs::write(&float64_path, header).unwrap();
        let mut large = GoldenSource::open(&float64_path).unwrap();
        assert_eq!(
            large.extract(0, 0, 1, 48000, None).err().unwrap().code,
            "GOLDEN_SOURCE_ERROR"
        );
        assert!(!temp.path().join("golden_samples").exists());
    }

    #[test]
    fn a_long_overview_is_bounded_and_zoom_reads_all_samples() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("long.wav");
        let mut samples = vec![0.0; MAX_PREVIEW_DECODED_SAMPLES as usize + 300];
        samples[5] = -0.75;
        samples[7] = 0.875;
        example_wav(&path, 48000, 1, &samples);
        let mut source = GoldenSource::open(&path).unwrap();
        let overview = source
            .preview(0, 0, samples.len() as u64, MAX_GOLDEN_WAVEFORM_POINTS)
            .unwrap();
        assert!(overview.decimated);
        assert_eq!(overview.points.len(), MAX_SPARSE_PREVIEW_POINTS);
        let zoom = source.preview(0, 4, 8, 1).unwrap();
        assert!(!zoom.decimated);
        assert_eq!(zoom.points[0].min, -0.75);
        assert_eq!(zoom.points[0].max, 0.875);
    }
}
