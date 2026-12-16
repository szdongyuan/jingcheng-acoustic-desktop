//! Read-only analysis of an exact registered develop IMPORTED_SOURCE.
//!
//! This module does not register attempts, publish chart artifacts or mutate
//! a run. Measurements without AI or frozen golden authority live separately
//! from any eventual automatic outcome.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use jingchen_backend::{
    anchored_wav::{AnchoredDirectory, AnchoredWavStamp, AudioOpenError},
    dsp::QuantizedStftGrid,
    develop_goldens::{DevelopGoldens, ImportGoldenEvidence},
    legacy_channel::float_value,
    legacy_config::{parse_config_channel_roles, validate_channel_roles, validate_frozen_channel_roles, MAX_SELECTED_CHANNELS},
    playback_wav::{Container, Encoding, WavInfo},
    record_analysis::{
        imported::{
            analyze_wav_with_goldens_options, ChannelAssignment, ImportAnalysis, ImportFrameRange,
            ImportRequest, ImportedSource,
        },
        AnalysisOptions, JudgmentStatus,
    },
};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::os::windows::fs::MetadataExt;
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, FileStandardInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FILE_STANDARD_INFO,
};

use crate::develop_analysis_store::RegisteredAudio;
use crate::develop_capture_recovery_rpc::StftAudioOpenError;
use crate::develop_run_history::{open_read_only, schema_version};
use crate::develop_run_judgment::{develop_run_id, develop_uuid};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
const SNAPSHOT_LIMIT: usize = 1024 * 1024;
const COPY_BUFFER: usize = 64 * 1024;
const MAX_RIFF_BYTES: u64 = u32::MAX as u64 + 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImportedRegistration {
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
    pub(crate) save_job_id: String,
    pub(crate) config_id: i64,
    pub(crate) run_state: String,
    pub(crate) causal_revision: i64,
    pub(crate) final_path: PathBuf,
    pub(crate) full_wav_sha256: String,
    pub(crate) sample_rate_hz: u32,
    pub(crate) channel_count: u16,
    pub(crate) frame_count: u64,
    pub(crate) byte_size: u64,
    format: String,
    schema: i64,
    original_path: String,
    closed_at: String,
    created_at: String,
    config_json: String,
    hardware_json: String,
    calibration_json: String,
}

impl ImportedRegistration {
    pub(crate) fn container_format(&self) -> &str {
        &self.format
    }

    pub(crate) fn frozen_inputs(&self) -> (&str, &str, &str) {
        (
            &self.config_json,
            &self.hardware_json,
            &self.calibration_json,
        )
    }

    fn matches_registered_audio(&self, audio: &RegisteredAudio) -> bool {
        self.run_id == audio.run_id && self.audio_id == audio.audio_id
            && self.config_id == audio.config_id && self.save_job_id == audio.save_job_id
            && audio.content_revision == 1 && self.final_path == audio.final_path
            && self.sample_rate_hz == audio.sample_rate_hz && self.channel_count == audio.channel_count
            && self.frame_count == audio.frame_count && self.byte_size == audio.byte_size
            && self.container_format() == audio.container_format()
            && audio.source_identity.strip_prefix("sha256:") == Some(self.full_wav_sha256.as_str())
            && self.frozen_inputs() == audio.frozen_inputs()
    }
}

pub(crate) struct VerifiedImportInput {
    db_path: PathBuf,
    pub(crate) registration: ImportedRegistration,
    pub(crate) frame_range: ImportFrameRange,
    pub(crate) requires_ai: bool,
    pub(crate) unverified_golden_channels: Vec<u16>,
    mapped_channels: Vec<u16>,
    golden_references: Option<Value>,
    config: Value,
    calibration: Value,
    request: ImportRequest,
    source: ImportedSource,
    _directory: AnchoredDirectory,
}

pub(crate) struct ImportedAcousticResult {
    registration: ImportedRegistration,
    pub(crate) analysis: ImportAnalysis,
    pub(crate) requires_ai: bool,
    pub(crate) unverified_golden_channels: Vec<u16>,
}

impl ImportedAcousticResult {
    pub(crate) fn matches_registered_audio(&self, audio: &RegisteredAudio) -> bool {
        self.registration.matches_registered_audio(audio)
    }

    /// A candidate, never a committed or published business judgment.
    pub(crate) fn automatic_judgment(&self) -> Option<JudgmentStatus> {
        if self.requires_ai || !self.unverified_golden_channels.is_empty() {
            return None;
        }
        matches!(
            self.analysis.judgment.status,
            JudgmentStatus::Ok | JudgmentStatus::Ng
        )
        .then_some(self.analysis.judgment.status)
    }
}

impl VerifiedImportInput {
    pub(crate) fn golden_references(&self) -> Option<&Value> {
        self.golden_references.as_ref()
    }

    pub(crate) fn mapped_channels(&self) -> &[u16] {
        &self.mapped_channels
    }

    pub(crate) fn verified_wav_path(&mut self) -> Result<PathBuf> {
        self.source
            .with_original_wav(|path, _| path.to_owned())
            .map_err(source_error)
    }

    pub(crate) fn wav_stamp(&self) -> Result<(PathBuf, AnchoredWavStamp)> {
        self.source.wav_stamp().map_err(source_error)
    }

    pub(crate) fn compute_hd_stft(
        &mut self,
        source_channel: u16,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(QuantizedStftGrid, Option<[f64; 2]>)> {
        self.source.compute_hd_stft(
            &self.config, &self.calibration, &self.request, source_channel, cancelled,
        ).map_err(analysis_error)
    }

    pub(crate) fn require_initial_source(&self, audio: &RegisteredAudio) -> Result<()> {
        let source = &self.registration;
        if source.run_state != "ACTIVE" || source.causal_revision != 0
            || !source.matches_registered_audio(audio)
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn analyze_for_attempt_with_goldens(
        &mut self,
        running_revision: i64,
        goldens: Option<&mut DevelopGoldens>,
        uses_ai: bool,
        options: AnalysisOptions,
        canceled: &impl Fn() -> bool,
    ) -> Result<ImportedAcousticResult> {
        if self.registration.run_state != "ACTIVE"
            || self.registration.causal_revision.checked_add(1) != Some(running_revision)
        {
            return Err(changed());
        }
        // The shared attempt store has already committed the exact RUNNING
        // transition. The analysis still rechecks the whole registered source.
        self.registration.causal_revision = running_revision;
        self.analyze_with_goldens(goldens, uses_ai, options, canceled)
    }

    pub(crate) fn analyze(
        &mut self,
        canceled: &impl Fn() -> bool,
    ) -> Result<ImportedAcousticResult> {
        self.analyze_with_goldens(None, false, AnalysisOptions::default(), canceled)
    }

    fn analyze_with_goldens(
        &mut self,
        goldens: Option<&mut DevelopGoldens>,
        uses_ai: bool,
        options: AnalysisOptions,
        canceled: &impl Fn() -> bool,
    ) -> Result<ImportedAcousticResult> {
        check_cancel(canceled)?;
        self.recheck()?;
        let analysis = self
            .source
            .with_original_wav(|_, reader| {
                reader.seek(SeekFrom::Start(0)).map_err(analysis_error)?;
                analyze_wav_with_goldens_options(
                    reader,
                    &self.config,
                    &self.calibration,
                    &self.request,
                    goldens,
                    Some(uses_ai),
                    options,
                    canceled,
                )
                .map_err(|error| {
                    if canceled() {
                        cancelled()
                    } else {
                        analysis_error(error)
                    }
                })
            })
            .map_err(analysis_error)??;
        check_cancel(canceled)?;
        if [analysis.start_frame, analysis.end_frame]
            != [self.frame_range.start_frame, self.frame_range.end_frame]
            || analysis.sample_rate != self.registration.sample_rate_hz
        {
            return Err(invalid("计算所用的原始采样率或帧范围与冻结输入不一致"));
        }
        self.recheck()?;
        Ok(ImportedAcousticResult {
            registration: self.registration.clone(),
            analysis,
            requires_ai: self.requires_ai,
            unverified_golden_channels: self.unverified_golden_channels.clone(),
        })
    }

    pub(crate) fn recheck(&self) -> Result<()> {
        let current = read_registration(
            &self.db_path,
            &self.registration.run_id,
            &self.registration.audio_id,
        )?;
        if current != self.registration {
            return Err(changed());
        }
        Ok(())
    }
}

pub(crate) fn open(
    db_path: &Path,
    run_id: &str,
    audio_id: &str,
    canceled: &impl Fn() -> bool,
) -> Result<VerifiedImportInput> {
    open_for_stft(db_path, run_id, audio_id, canceled).map_err(AudioOpenError::into_inner)
}

fn pin_registered_wav(
    db_path: &Path,
    run_id: &str,
    audio_id: &str,
    canceled: &impl Fn() -> bool,
) -> std::result::Result<(ImportedRegistration, AnchoredDirectory, ImportedSource), StftAudioOpenError> {
    check_cancel(canceled)?;
    if !develop_run_id(run_id) || !develop_uuid(audio_id) {
        return Err(invalid("请指定有效的离线导入运行及音频编号").into());
    }
    let registration = read_registration(db_path, run_id, audio_id)?;
    let run_audio = db_path
        .parent()
        .ok_or_else(|| invalid("缺少运行库目录"))?
        .join("run_audio");
    let directory = AnchoredDirectory::open(&run_audio).map_err(source_error)?;
    let source = ImportedSource::open_typed(&registration.final_path).map_err(|error| {
        match error.map(source_error) {
            AudioOpenError::AudioMissing(error) => {
                // A missing leaf is meaningful only at the verified managed
                // directory, not on an unrelated persisted path.
                let parent = registration.final_path.parent();
                if parent == Some(run_audio.as_path())
                    || parent == Some(directory.resolved_guid_directory())
                    || parent.and_then(|p| std::fs::canonicalize(p).ok())
                        .zip(std::fs::canonicalize(&run_audio).ok())
                        .is_some_and(|(actual, expected)| actual == expected)
                {
                    AudioOpenError::AudioMissing(error)
                } else {
                    AudioOpenError::Other(error)
                }
            }
            other => other,
        }
    })?;
    check_geometry(source.info(), &registration)?;
    Ok((registration, directory, source))
}

/// Check the managed leaf is readable without hashing audio when there is
/// no prior cache identity to affirm.
pub(crate) fn probe_for_stft(
    db_path: &Path,
    run_id: &str,
    audio_id: &str,
    canceled: &impl Fn() -> bool,
) -> std::result::Result<(), StftAudioOpenError> {
    let (_, directory, mut source) = pin_registered_wav(db_path, run_id, audio_id, canceled)?;
    source.with_original_wav(|path, _| {
        if path.parent() != Some(directory.resolved_guid_directory()) {
            return Err(invalid("已登记导入文件不在受管录音目录中"));
        }
        fixed_file_id(path).map(drop)
    }).map_err(source_error)??;
    Ok(())
}

pub(crate) fn open_for_stft(
    db_path: &Path,
    run_id: &str,
    audio_id: &str,
    canceled: &impl Fn() -> bool,
) -> std::result::Result<VerifiedImportInput, StftAudioOpenError> {
    let (registration, directory, mut source) = pin_registered_wav(db_path, run_id, audio_id, canceled)?;
    let info = source.info();
    let hardware = parse_object(&registration.hardware_json)?;
    let proof = hardware
        .get("import_artifact")
        .map(|value| serde_json::from_value::<NativeProof>(value.clone()).map_err(source_error))
        .transpose()?;
    source
        .with_original_wav(|path, reader| {
            if path.parent() != Some(directory.resolved_guid_directory()) {
                return Err(invalid("已登记导入文件不在受管录音目录中"));
            }
            // The original read handle already denies write/delete sharing. The
            // attribute-only handle confirms link count and native file identity
            // without opening a second data reader or resolving a mutable path.
            let file = fixed_file_id(path)?;
            if file.volume_serial != directory.identity().volume_serial() {
                return Err(invalid("原 WAV 与受管目录的卷标识不一致"));
            }
            if proof.as_ref().is_some_and(|proof| {
                proof.schema != "develop-import-ingress/v1"
                    || proof.audio_id != registration.audio_id
                    || proof.save_job_id != registration.save_job_id
                    || proof.full_wav_sha256 != registration.full_wav_sha256
                    || proof.file_id != file
                    || proof.directory_file_id != *directory.identity().file_id()
            }) {
                return Err(invalid("原生导入文件与已登记的身份凭据不一致"));
            }
            verify_wav_bytes(reader, &registration, canceled)
        })
        .map_err(source_error)??;

    let envelope = parse_object(&registration.config_json)?;
    if envelope["schema"] != "analysis-input/v1"
        || envelope["config"]["config_id"].as_i64() != Some(registration.config_id)
        || !envelope["analysis"].is_object()
    {
        return Err(invalid("离线导入的冻结分析配置不一致").into());
    }
    let config = envelope["config"].clone();
    let physical: Vec<u16> = serde_json::from_value(config["selected_channels"].clone()).map_err(source_error)?;
    if physical.len() > MAX_SELECTED_CHANNELS {
        return Err(invalid("冻结的目标配置通道数量无效").into());
    }
    let roles = parse_config_channel_roles(&config).map_err(invalid)?;
    if physical.is_empty() {
        // An unbound config can be used for chart-only imports.
        validate_channel_roles(&physical, &roles.vibration_channels, roles.primary_vibration, None)
    } else {
        validate_frozen_channel_roles(&physical, &roles)
    }
    .map_err(invalid)?;
    let (assignments, mapped) =
        read_assignments(&envelope["channel_mapping"], &config, &physical, info.channels)?;
    let frame_range = read_window(&envelope["analysis"], info, proof.as_ref())?;
    let calibration = read_calibration(&registration.calibration_json, &mapped)?;
    let requires_ai =
        !mapped.is_empty() && crate::develop_analysis_store::requires_initial_ai(&envelope);
    let mapped_channels: Vec<u16> = mapped.iter().copied().collect();
    let golden_references = hardware.get("golden_references").cloned();
    let golden_verified = golden_references.as_ref().is_some_and(|refs| {
        refs["state"].as_str() == Some("frozen")
            && serde_json::from_value::<ImportGoldenEvidence>(refs["evidence"].clone())
                .is_ok_and(|ev| ev.mapped_channels == mapped_channels)
    });
    let unverified_golden_channels = if golden_verified {
        Vec::new()
    } else {
        golden_channels(&config, &mapped, &roles.vibration_channels)
    };
    let request = ImportRequest {
        start_seconds: frame_range.start_frame as f64 / f64::from(info.sample_rate),
        duration_seconds: (frame_range.end_frame - frame_range.start_frame) as f64
            / f64::from(info.sample_rate),
        frame_range: Some(frame_range),
        use_calibration: calibration.as_object().is_some_and(|cal| !cal.is_empty()),
        assignments,
    };
    let verified = VerifiedImportInput {
        db_path: db_path.to_owned(),
        registration,
        frame_range,
        requires_ai,
        unverified_golden_channels,
        mapped_channels,
        golden_references,
        config,
        calibration,
        request,
        source,
        _directory: directory,
    };
    check_cancel(canceled)?;
    verified.recheck()?;
    Ok(verified)
}

fn read_registration(db_path: &Path, run_id: &str, audio_id: &str) -> Result<ImportedRegistration> {
    let mut conn = open_read_only(db_path)?.ok_or_else(|| invalid("没有独立运行数据库"))?;
    let tx = conn.transaction().map_err(source_error)?;
    let schema = schema_version(&tx)?;
    let row = tx.query_row(
        "SELECT r.config_id,r.state,r.causal_revision,a.save_job_id,a.final_path,r.imported_source_path,
            a.source_identity,a.container_format,a.sample_rate_hz,a.channel_count,a.frame_count,a.duration_ms,
            a.byte_size,a.closed_verified_at,a.created_at,r.config_snapshot_json,r.hardware_snapshot_json,r.calibration_snapshot_json
         FROM main.run r JOIN main.audio a ON a.run_id=r.run_id
         WHERE r.run_id=?1 COLLATE BINARY AND a.audio_id=?2 COLLATE BINARY
           AND r.ingress_kind='IMPORTED' AND r.trigger_source='IMPORT' AND r.hardware_id IS NULL
           AND a.source_kind='IMPORTED_SOURCE' AND a.content_revision=1 AND r.imported_expected_frame_count=a.frame_count
           AND r.imported_source_identity=a.source_identity COLLATE BINARY
           AND length(CAST(r.config_snapshot_json AS BLOB)) BETWEEN 1 AND ?3
           AND length(CAST(r.hardware_snapshot_json AS BLOB)) BETWEEN 1 AND ?3
           AND length(CAST(r.calibration_snapshot_json AS BLOB)) BETWEEN 1 AND ?3
           AND length(CAST(r.imported_source_path AS BLOB)) BETWEEN 1 AND 32768
           AND length(CAST(a.final_path AS BLOB)) BETWEEN 1 AND 32768
           AND length(a.source_identity)=71",
        params![run_id,audio_id,SNAPSHOT_LIMIT],
        |row| Ok((
            ImportedRegistration {
                run_id:run_id.into(),audio_id:audio_id.into(),config_id:row.get(0)?,
                run_state:row.get(1)?,causal_revision:row.get(2)?,save_job_id:row.get(3)?,
                final_path:PathBuf::from(row.get::<_,String>(4)?),original_path:row.get(5)?,
                full_wav_sha256:row.get(6)?,format:row.get(7)?,sample_rate_hz:row.get(8)?,
                channel_count:row.get(9)?,frame_count:row.get(10)?,byte_size:row.get(12)?,
                closed_at:row.get(13)?,created_at:row.get(14)?,schema,
                config_json:row.get(15)?,hardware_json:row.get(16)?,calibration_json:row.get(17)?,
            },
            row.get::<_,u64>(11)?,
        )),
    ).optional().map_err(source_error)?.ok_or_else(|| invalid("没有与所选运行一致的离线音频登记及源摘要"))?;
    tx.commit().map_err(source_error)?;
    let (mut row, duration_ms) = row;
    let original = Path::new(&row.original_path);
    let expected_name = format!("{run_id}.wav");
    if row.config_id <= 0
        || row.causal_revision < 0
        || !matches!(
            row.run_state.as_str(),
            "ACTIVE" | "SUCCEEDED" | "NO_RESULT" | "FAILED" | "CANCELED" | "INTERRUPTED"
        )
        || !develop_uuid(&row.save_job_id)
        || !original.is_absolute()
        || row.original_path.contains('\0')
        || original == row.final_path
        || row
            .final_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| !name.eq_ignore_ascii_case(&expected_name))
        || !row.final_path.is_absolute()
        || row.sample_rate_hz == 0
        || row.channel_count == 0
        || row.frame_count == 0
        || !(44..=MAX_RIFF_BYTES).contains(&row.byte_size)
        || !utc(&row.created_at)
        || !utc(&row.closed_at)
        || !matches!(row.format.as_str(), "WAV_PCM" | "WAV_IEEE_FLOAT")
        || (row.schema == 2 && row.format != "WAV_PCM")
        || u128::from(duration_ms)
            != (u128::from(row.frame_count) * 1000).div_ceil(u128::from(row.sample_rate_hz))
    {
        return Err(invalid("离线导入的登记事实、路径或 WAV 规格无效"));
    }
    let hash = row
        .full_wav_sha256
        .strip_prefix("sha256:")
        .filter(|hash| hex(hash))
        .ok_or_else(|| invalid("离线音频没有可独立核对的整文件 SHA-256"))?;
    row.full_wav_sha256 = hash.to_owned();
    Ok(row)
}

fn check_geometry(info: WavInfo, row: &ImportedRegistration) -> Result<()> {
    let format = match (info.encoding, info.bits_per_sample) {
        (Encoding::Pcm, 8 | 16 | 24 | 32 | 64) => "WAV_PCM",
        (Encoding::Float, 32 | 64) => "WAV_IEEE_FLOAT",
        _ => return Err(invalid("导入音频不是受支持的 PCM 或 IEEE 浮点")),
    };
    if info.container != Container::Riff
        || info.bits_per_sample != info.bytes_per_sample * 8
        || format != row.format
        || info.sample_rate != row.sample_rate_hz
        || info.channels != row.channel_count
        || info.frames != row.frame_count
    {
        return Err(invalid(
            "原 WAV 的格式、采样率、通道或帧数与离线导入登记不符",
        ));
    }
    Ok(())
}

fn verify_wav_bytes(
    read: &mut (impl Read + Seek + ?Sized),
    row: &ImportedRegistration,
    canceled: &impl Fn() -> bool,
) -> Result<()> {
    if read.seek(SeekFrom::End(0)).map_err(source_error)? != row.byte_size {
        return Err(invalid("原 WAV 的长度与离线导入登记不符"));
    }
    read.seek(SeekFrom::Start(0)).map_err(source_error)?;
    let mut digest = Sha256::new();
    let mut rest = row.byte_size;
    let mut buffer = vec![0_u8; COPY_BUFFER];
    while rest > 0 {
        check_cancel(canceled)?;
        let size = rest.min(COPY_BUFFER as u64) as usize;
        read.read_exact(&mut buffer[..size]).map_err(source_error)?;
        digest.update(&buffer[..size]);
        rest -= size as u64;
    }
    check_cancel(canceled)?;
    if read.read(&mut [0]).map_err(source_error)? != 0
        || format!("{:x}", digest.finalize()) != row.full_wav_sha256
    {
        return Err(invalid("原 WAV 的完整 SHA-256 与离线导入登记不符"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeProof {
    schema: String,
    audio_id: String,
    save_job_id: String,
    full_wav_sha256: String,
    file_id: FileId,
    directory_file_id: [u8; 16],
    analysis_frame_range: ImportFrameRange,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FileId {
    volume_serial: u64,
    identifier: [u8; 16],
}

fn fixed_file_id(path: &Path) -> Result<FileId> {
    let file: File = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(source_error)?;
    let metadata = file.metadata().map_err(source_error)?;
    let mut id = FILE_ID_INFO::default();
    let mut standard = FILE_STANDARD_INFO::default();
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&id) as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                (&mut standard as *mut FILE_STANDARD_INFO).cast(),
                std::mem::size_of_val(&standard) as u32,
            ) != 0
    };
    if !read
        || !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || standard.Directory
        || standard.DeletePending
        || standard.NumberOfLinks != 1
    {
        return Err(invalid("离线导入 WAV 不是单一链接的有效普通文件"));
    }
    Ok(FileId {
        volume_serial: id.VolumeSerialNumber,
        identifier: id.FileId.Identifier,
    })
}

fn read_window(
    analysis: &Value,
    info: WavInfo,
    proof: Option<&NativeProof>,
) -> Result<ImportFrameRange> {
    let start = analysis["window_start_seconds"]
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| invalid("冻结分析起始时间无效"))?;
    let end = analysis["window_end_seconds"]
        .as_f64()
        .filter(|n| n.is_finite() && *n > start)
        .ok_or_else(|| invalid("冻结分析结束时间无效"))?;
    let rate = f64::from(info.sample_rate);
    if end > info.frames as f64 / rate {
        return Err(invalid("冻结分析范围超出原 WAV"));
    }
    let range = if let Some(proof) = proof {
        let range = proof.analysis_frame_range;
        if start != range.start_frame as f64 / rate || end != range.end_frame as f64 / rate {
            return Err(invalid("冻结分析秒数与原生导入的精确帧范围不一致"));
        }
        range
    } else {
        // Python's develop imported executor uses int(seconds * source rate)
        // after clamping to the selected WAV, not nearest-frame rounding.
        ImportFrameRange {
            start_frame: (start * rate) as u64,
            end_frame: ((end * rate) as u64).min(info.frames),
        }
    };
    if range.start_frame >= range.end_frame || range.end_frame > info.frames {
        return Err(invalid("冻结分析区间没有有效的原始采样帧"));
    }
    Ok(range)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportMapping {
    schema: String,
    source_channel_count: u16,
    assignments: Vec<Assignment>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    wav_channel_index: u16,
    mode: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    channel_index: Option<u16>,
}

fn read_assignments(
    mapping: &Value,
    config: &Value,
    selected: &[u16],
    count: u16,
) -> Result<(Vec<ChannelAssignment>, BTreeSet<u16>)> {
    let mapping: ImportMapping = serde_json::from_value(mapping.clone()).map_err(source_error)?;
    if mapping.schema != "audio-import-map/v2"
        || mapping.source_channel_count != count
        || mapping.assignments.len() > usize::from(count)
    {
        return Err(invalid("离线导入的原 WAV 通道映射格式无效"));
    }
    let configured = config["channels"]
        .as_array()
        .ok_or_else(|| invalid("冻结的物理通道配置无效"))?;
    let mut source = BTreeSet::new();
    let mut mapped = BTreeSet::new();
    let mut assignments = Vec::with_capacity(mapping.assignments.len());
    let mut active = false;
    for row in mapping.assignments {
        let column = row.wav_channel_index;
        if column >= count || !source.insert(column) {
            return Err(invalid("冻结的原始 WAV 通道重复或超出范围"));
        }
        let assignment = match (row.mode.as_str(), row.channel_index) {
            ("config", Some(target))
                if selected.contains(&target)
                    && mapped.insert(target)
                    && configured
                        .iter()
                        .filter(|channel| {
                            channel["channel_index"].as_u64() == Some(u64::from(target))
                        })
                        .count()
                        == 1 =>
            {
                ChannelAssignment::Config {
                    wav_channel: column,
                    config_channel: target,
                }
            }
            ("chart", None) => ChannelAssignment::Chart {
                wav_channel: column,
            },
            ("ignore", None) => ChannelAssignment::Ignore {
                wav_channel: column,
            },
            _ => return Err(invalid("冻结的目标通道缺少唯一配置或映射无效")),
        };
        active |= !matches!(assignment, ChannelAssignment::Ignore { .. });
        assignments.push(assignment);
    }
    if !active {
        return Err(invalid("冻结导入没有可分析的原始通道"));
    }
    Ok((assignments, mapped))
}

fn read_calibration(text: &str, mapped: &BTreeSet<u16>) -> Result<Value> {
    let raw = parse_object(text)?;
    let mut calibration = Map::new();
    for &channel in mapped {
        let key = format!("In{}", u32::from(channel) + 1);
        let Some(entry) = raw.get(&key) else {
            continue;
        };
        let entry = entry
            .as_object()
            .ok_or_else(|| invalid("导入通道的冻结校准不是对象"))?;
        if matches!(entry.get("is_selected"), Some(Value::Bool(false)))
            || entry.get("is_selected").and_then(Value::as_i64) == Some(0)
        {
            continue;
        }
        if let Some(gain) = entry
            .get("deviation_value")
            .map(float_value)
            .transpose()
            .map_err(invalid)?
            .flatten()
            .filter(|gain| gain.is_finite() && *gain != 0.0)
        {
            calibration.insert(key, json!({"deviation_value":gain}));
        }
    }
    Ok(Value::Object(calibration))
}

fn golden_channels(config: &Value, mapped: &BTreeSet<u16>, vibration: &[u16]) -> Vec<u16> {
    mapped
        .iter()
        .filter(|channel| !vibration.contains(channel))
        .copied()
        .filter(|&channel| {
            config["channels"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["channel_index"].as_u64() == Some(u64::from(channel)))
                .is_some_and(|row| {
                    ["fft_golden_mode", "oct_golden_mode"].iter().any(|key| {
                        row[*key].as_str().is_some_and(|mode| {
                            !mode.trim().eq_ignore_ascii_case("off") && !mode.trim().is_empty()
                        })
                    })
                })
        })
        .collect()
}

fn parse_object(text: &str) -> Result<Value> {
    let parsed: Value = serde_json::from_str(text).map_err(source_error)?;
    if parsed.is_object() {
        Ok(parsed)
    } else {
        Err(invalid("离线导入快照不是 JSON 对象"))
    }
}

fn utc(text: &str) -> bool {
    text.len() == 27
        && text.bytes().enumerate().all(|(index, value)| match index {
            4 | 7 => value == b'-',
            10 => value == b'T',
            13 | 16 => value == b':',
            19 => value == b'.',
            26 => value == b'Z',
            _ => value.is_ascii_digit(),
        })
}

fn hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte,b'0'..=b'9'|b'a'..=b'f'))
}

fn check_cancel(canceled: &impl Fn() -> bool) -> Result<()> {
    if canceled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

fn cancelled() -> Error {
    ("IMPORT_ANALYSIS_CANCELLED", "离线导入分析已取消".into())
}
fn changed() -> Error {
    (
        "IMPORT_ANALYSIS_CHANGED",
        "离线音频登记或冻结配置已变化".into(),
    )
}
fn invalid(message: impl Into<String>) -> Error {
    ("IMPORT_ANALYSIS_INVALID", message.into())
}
fn source_error(error: impl std::fmt::Display) -> Error {
    ("IMPORT_ANALYSIS_SOURCE", error.to_string())
}
fn analysis_error(error: impl std::fmt::Display) -> Error {
    ("IMPORT_ANALYSIS_FAILED", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_import_audio::{self, ImportIds};
    use crate::develop_import_rpc::tests::install_stereo_calibration;
    use crate::import_audio_rpc::tests::append_calibration_comment;
    use jingchen_backend::wav_calibration_metadata;
    use rusqlite::Connection;
    use std::fs;

    const RUN: &str = "00000000-0000-4000-8000-000000002011";
    const AUDIO: &str = "00000000-0000-4000-8000-000000002012";

    #[test]
    fn task4_import_rejects_invalid_frozen_roles_against_full_selection() {
        let fixture = fixture(3, false);
        let conn = Connection::open(&fixture.db).unwrap();
        let original: String = conn.query_row("SELECT config_snapshot_json FROM run", [], |row| row.get(0)).unwrap();
        let mut snapshot: Value = serde_json::from_str(&original).unwrap();
        snapshot["config"]["selected_channels"] = json!([0, 1]);
        snapshot["config"]["channels"] = json!([{"channel_index":0},{"channel_index":1}]);
        for row in snapshot["channel_mapping"]["assignments"].as_array_mut().unwrap() {
            if row["mode"] == "config" { row["channel_index"] = json!(1); }
        }
        let save = |snapshot: &Value| conn.execute("UPDATE run SET config_snapshot_json=?1", [snapshot.to_string()]).unwrap();
        save(&snapshot);
        assert!(open(&fixture.db, RUN, AUDIO, &|| false).is_ok());
        for (list, primary) in [(json!("bad"),0), (json!([]),0), (json!([7]),7), (json!([0,1]),0)] {
            snapshot["config"]["vibration_channel_indices"] = list;
            snapshot["config"]["vibration_view_channel_index"] = json!(primary);
            save(&snapshot);
            assert!(matches!(open(&fixture.db, RUN, AUDIO, &|| false), Err(("IMPORT_ANALYSIS_INVALID", _))), "{snapshot}");
        }
        // The primary may be unassigned in the WAV but must still belong to the frozen selection.
        snapshot["config"]["vibration_channel_indices"] = json!([0]);
        snapshot["config"]["vibration_view_channel_index"] = json!(0);
        save(&snapshot);
        assert!(open(&fixture.db, RUN, AUDIO, &|| false).is_ok());
    }

    #[test]
    fn native_import_uses_exact_frames_and_never_grants_a_golden_verdict() {
        let fixture = fixture(3, false);
        let mut input = open(&fixture.db, RUN, AUDIO, &|| false).unwrap();
        assert_eq!(input.frame_range.start_frame, 2);
        assert_eq!(input.frame_range.end_frame, 4096);
        assert_eq!(input.unverified_golden_channels, [7]);
        assert_eq!(input.registration.full_wav_sha256, fixture.hash);
        let measured = input.analyze(&|| false).unwrap();
        assert_eq!(
            [measured.analysis.start_frame, measured.analysis.end_frame],
            [2, 4096]
        );
        assert_eq!(measured.analysis.channels.len(), 2);
        assert_eq!(measured.unverified_golden_channels, [7]);
        assert_eq!(measured.automatic_judgment(), None);
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("UPDATE run SET causal_revision=1", [])
            .unwrap();
        assert_eq!(input.recheck().unwrap_err().0, "IMPORT_ANALYSIS_CHANGED");
        let attempts: i64 = conn
            .query_row("SELECT count(*) FROM analysis_attempt", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(attempts, 0);
    }

    #[test]
    fn v2_sha_only_import_remains_readable_but_changed_bytes_and_witness_never_downgrade() {
        let fixture = fixture(2, false);
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("UPDATE run SET hardware_snapshot_json=json_set(hardware_snapshot_json,'$.import_artifact.file_id.identifier',json('[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]'))",[]).unwrap();
        assert!(matches!(
            open(&fixture.db, RUN, AUDIO, &|| false),
            Err(("IMPORT_ANALYSIS_INVALID", _))
        ));
        conn.execute("UPDATE run SET hardware_snapshot_json='{}', calibration_snapshot_json=?1",
            [r#"{"In8":{"deviation_value":"1.5","is_selected":true},"In99":{"deviation_value":99}}"#]).unwrap();
        let input = open(&fixture.db, RUN, AUDIO, &|| false).unwrap();
        assert_eq!(input.calibration, json!({"In8":{"deviation_value":1.5}}));
        assert_eq!(input.frame_range.end_frame, 4096);
        assert_eq!(input.registration.full_wav_sha256, fixture.hash);
        let path = input.registration.final_path.clone();
        drop(input);
        let mut changed = fs::read(&path).unwrap();
        *changed.last_mut().unwrap() ^= 1;
        fs::write(&path, changed).unwrap();
        assert!(matches!(
            open(&fixture.db, RUN, AUDIO, &|| false),
            Err(("IMPORT_ANALYSIS_INVALID", _))
        ));
    }

    #[test]
    fn v3_original_float_wav_keeps_its_rate_columns_and_exact_digest() {
        let fixture = fixture(3, true);
        let mut input = open(&fixture.db, RUN, AUDIO, &|| false).unwrap();
        assert_eq!(input.registration.container_format(), "WAV_IEEE_FLOAT");
        assert_eq!(input.registration.full_wav_sha256, fixture.hash);
        let measured = input.analyze(&|| false).unwrap();
        assert_eq!(measured.analysis.sample_rate, 8000);
        assert_eq!(measured.analysis.channels.len(), 2);
        assert_eq!(measured.automatic_judgment(), None);
    }

    #[test]
    fn imported_spl_uses_the_wav_factor_frozen_and_registered_with_the_original() {
        let factor = 2.5;
        let fixture = fixture_with_calibration(3, false, Some(factor));
        let mut input = open(&fixture.db, RUN, AUDIO, &|| false).unwrap();
        assert_eq!(input.calibration, json!({"In2":{"deviation_value":factor}}));
        let measured = input.analyze(&|| false).unwrap();
        let [chart, mapped] = measured.analysis.channels.as_slice() else {
            panic!("expected the original two WAV channels");
        };
        assert_eq!(chart.source_channel, 0);
        assert!(chart.spl_leq_db.is_none());
        assert_eq!(mapped.source_channel, 1);
        assert!(mapped.calibrated);
        let rms = ((2..4096)
            .map(|frame| {
                let pcm = ((frame as f64 * 0.2).sin() * 12000.0) as i16 / 2;
                (f64::from(pcm) / 32768.0).powi(2)
            })
            .sum::<f64>()
            / 4094.0)
            .sqrt();
        let expected = 20.0 * (rms * factor / 20e-6).log10();
        let actual = mapped.spl_leq_db.unwrap();
        assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
    }

    struct Fixture {
        _temporary: tempfile::TempDir,
        db: PathBuf,
        hash: String,
    }

    fn fixture(version: i64, float: bool) -> Fixture {
        fixture_with_calibration(version, float, None)
    }

    fn fixture_with_calibration(version: i64, float: bool, wav_factor: Option<f64>) -> Fixture {
        let temporary = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(temporary.path()).unwrap();
        let db = dir.join("run_v2.db");
        let run = Connection::open(&db).unwrap();
        run.execute_batch(
            "PRAGMA application_id=1245924688;
             CREATE TABLE run(run_id TEXT PRIMARY KEY, ingress_kind TEXT, trigger_source TEXT, config_id INTEGER,
              hardware_id INTEGER, imported_source_identity TEXT, imported_source_path TEXT,
              imported_expected_frame_count INTEGER, causal_revision INTEGER, config_snapshot_json TEXT,
              hardware_snapshot_json TEXT, calibration_snapshot_json TEXT,state TEXT,judgment_source TEXT,
              accepted_at TEXT,updated_at TEXT);
             CREATE TABLE audio(audio_id TEXT PRIMARY KEY,save_job_id TEXT UNIQUE,run_id TEXT UNIQUE,
              source_kind TEXT,source_identity TEXT,content_revision INTEGER,final_path TEXT COLLATE NOCASE UNIQUE,
              container_format TEXT,sample_rate_hz INTEGER,channel_count INTEGER,frame_count INTEGER,duration_ms INTEGER,
              byte_size INTEGER,closed_verified_at TEXT,created_at TEXT);
             CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY);"
        ).unwrap();
        run.pragma_update(None, "user_version", version).unwrap();
        let config = Connection::open(dir.join("settings.db")).unwrap();
        config.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,config_name TEXT,selected_channels TEXT,
              input_hardware_device_id INTEGER,input_device_samplerate REAL,analysis_duration REAL,
              analysis_window_offset_ms INTEGER,record_duration REAL,fault_types_json TEXT,manual_judgment_buttons_visible INTEGER);
             INSERT INTO test_config_table VALUES(1,'offline','[7]',NULL,8000.0,0.5,0,0.6,'[]',0);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER,fft_golden_mode TEXT);
             INSERT INTO channel_config_table VALUES(1,1,7,'delta');
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER,enabled INTEGER);"
        ).unwrap();
        let original_path = dir.join("source.wav");
        let (tag, bits) = if float { (3_u16, 32_u16) } else { (1, 16) };
        let alignment = 2 * (bits / 8);
        let data_bytes = 4096 * u32::from(alignment);
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + data_bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(tag.to_le_bytes());
        wav.extend(2_u16.to_le_bytes());
        wav.extend(8000_u32.to_le_bytes());
        wav.extend((8000 * u32::from(alignment)).to_le_bytes());
        wav.extend(alignment.to_le_bytes());
        wav.extend(bits.to_le_bytes());
        wav.extend(b"data");
        wav.extend(data_bytes.to_le_bytes());
        for frame in 0..4096 {
            let sample = ((frame as f64 * 0.2).sin() * 12000.0) as i16;
            if float {
                let normalized = f32::from(sample) / 32768.0;
                wav.extend(normalized.to_le_bytes());
                wav.extend((normalized / 2.0).to_le_bytes());
            } else {
                wav.extend(sample.to_le_bytes());
                wav.extend((sample / 2).to_le_bytes());
            }
        }
        let config_channel = if let Some(factor) = wav_factor {
            install_stereo_calibration(&config);
            config
                .execute_batch(
                    "UPDATE test_config_table SET selected_channels='[1]',input_hardware_device_id=1;
                     UPDATE channel_config_table SET channel_index=1;
                     ALTER TABLE channel_config_table ADD COLUMN spl_weighting TEXT DEFAULT 'Z';
                     ALTER TABLE channel_config_table ADD COLUMN steady_segment_config_json TEXT;
                     UPDATE channel_config_table SET steady_segment_config_json='{\"enabled\":false}';",
                )
                .unwrap();
            let comment = json!({"recorded_channels":[{
                "wav_channel_index":1,"v2pa_factor":factor,"standard_spl":94.0,"calibrated":true
            }]});
            append_calibration_comment(&mut wav, &comment.to_string());
            1
        } else {
            7
        };
        fs::write(&original_path, &wav).unwrap();
        let mut source = ImportedSource::open(&original_path).unwrap();
        let wav_calibration = source
            .with_original_wav(|_, reader| wav_calibration_metadata::read_from_reader(reader))
            .unwrap();
        let tx = config.unchecked_transaction().unwrap();
        let frozen = develop_import_audio::freeze(
            &tx,
            &dir,
            1,
            None,
            source.info(),
            &ImportRequest {
                start_seconds: 0.0,
                duration_seconds: 1.0,
                use_calibration: wav_factor.is_some(),
                frame_range: Some(ImportFrameRange {
                    start_frame: 2,
                    end_frame: 4096,
                }),
                assignments: vec![
                    ChannelAssignment::Chart { wav_channel: 0 },
                    ChannelAssignment::Config {
                        wav_channel: 1,
                        config_channel,
                    },
                ],
            },
            &wav_calibration,
            &|| false,
        )
        .unwrap();
        tx.commit().unwrap();
        let ids = ImportIds {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
            save_job_id: "00000000-0000-4000-8000-000000002013".into(),
        };
        let prepared =
            develop_import_audio::prepare(&db, ids, &mut source, frozen, &|| false).unwrap();
        prepared.commit(&|| false, || Ok(())).unwrap();
        Fixture {
            _temporary: temporary,
            db,
            hash: format!("{:x}", Sha256::digest(wav)),
        }
    }

    fn write_wav_header(buf: &mut Vec<u8>, tag: u16, channels: u16, rate: u32, bits: u16, frames: u32) {
        let block = channels * (bits / 8);
        let data_bytes = frames * u32::from(block);
        buf.extend_from_slice(b"RIFF");
        buf.extend((36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend(16_u32.to_le_bytes());
        buf.extend(tag.to_le_bytes());
        buf.extend(channels.to_le_bytes());
        buf.extend(rate.to_le_bytes());
        buf.extend((rate * u32::from(block)).to_le_bytes());
        buf.extend(block.to_le_bytes());
        buf.extend(bits.to_le_bytes());
        buf.extend(b"data");
        buf.extend(data_bytes.to_le_bytes());
    }

    fn create_full_run_v2_db(db: &Path) {
        let run_conn = Connection::open(db).unwrap();
        run_conn.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=3;
             CREATE TABLE run(run_id TEXT PRIMARY KEY, ingress_kind TEXT NOT NULL, trigger_source TEXT NOT NULL,
              config_id INTEGER NOT NULL, hardware_id INTEGER, imported_source_identity TEXT, imported_source_path TEXT,
              imported_expected_frame_count INTEGER, causal_revision INTEGER NOT NULL, config_snapshot_json TEXT NOT NULL,
              hardware_snapshot_json TEXT NOT NULL, calibration_snapshot_json TEXT NOT NULL, state TEXT NOT NULL,
              judgment TEXT, judgment_source TEXT NOT NULL, fault_type TEXT, manual_judgment_revision INTEGER,
              judged_at TEXT, terminal_code TEXT, terminal_summary TEXT, accepted_at TEXT NOT NULL,
              terminal_at TEXT, updated_at TEXT NOT NULL,
              CHECK(ingress_kind='IMPORTED' AND trigger_source='IMPORT' AND imported_expected_frame_count>0));
             CREATE TABLE audio(audio_id TEXT PRIMARY KEY, save_job_id TEXT UNIQUE, run_id TEXT UNIQUE REFERENCES run(run_id),
              source_kind TEXT, source_identity TEXT, content_revision INTEGER, final_path TEXT COLLATE NOCASE UNIQUE,
              container_format TEXT, sample_rate_hz INTEGER, channel_count INTEGER, frame_count INTEGER, duration_ms INTEGER,
              byte_size INTEGER, closed_verified_at TEXT, created_at TEXT,
              CHECK(source_kind='IMPORTED_SOURCE' AND content_revision=1),
              UNIQUE(audio_id, run_id));
             CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES run(run_id),
              audio_id TEXT NOT NULL, attempt_kind TEXT NOT NULL, state TEXT NOT NULL, queued_at TEXT NOT NULL,
              started_at TEXT, terminal_at TEXT, judgment TEXT, result_payload_json TEXT, error_code TEXT,
              error_summary TEXT, updated_at TEXT NOT NULL,
              FOREIGN KEY(audio_id, run_id) REFERENCES audio(audio_id, run_id) ON DELETE RESTRICT);",
        ).unwrap();
    }

    #[test]
    fn imported_pcm24_with_resampled_golden_produces_verdict() {
        let temporary = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(temporary.path()).unwrap();
        let goldens_dir = dir.join("golden_samples");
        fs::create_dir_all(&goldens_dir).unwrap();
        let golden_frames = 4000u32;
        let mut gwav = Vec::new();
        write_wav_header(&mut gwav, 1, 1, 8000, 16, golden_frames);
        for i in 0..golden_frames {
            let s = ((i as f64 * 0.25).sin() * 8000.0) as i16;
            gwav.extend_from_slice(&s.to_le_bytes());
        }
        let golden_path = goldens_dir.join("ref.wav");
        fs::write(&golden_path, &gwav).unwrap();

        let db = dir.join("run_v2.db");
        create_full_run_v2_db(&db);

        let limits = r#"[{"kind":"upper","points":[{"freq":100.0,"limit":80.0},{"freq":3000.0,"limit":80.0}]}]"#;
        let cal_channels: Vec<String> = (0..8)
            .map(|i| {
                format!(
                    r#"{{"channel_index":{i},"trusted":true,"channel_calibration_revision":1,"correction_db":0.0}}"#
                )
            })
            .collect();
        let cal_json = format!(r#"{{"version":1,"channels":[{}]}}"#, cal_channels.join(","));
        let cfg = Connection::open(dir.join("settings.db")).unwrap();
        cfg.execute_batch(
            "CREATE TABLE managed_audio_input_table(
               hardware_id INTEGER PRIMARY KEY AUTOINCREMENT, alias TEXT NOT NULL UNIQUE,
               hardware_revision INTEGER NOT NULL, stable_backend_uid TEXT UNIQUE,
               descriptor_device_name TEXT NOT NULL, descriptor_hostapi_name TEXT NOT NULL,
               descriptor_sample_rate_hz REAL NOT NULL, descriptor_input_channels INTEGER NOT NULL,
               calibration_revision INTEGER NOT NULL, calibration_json TEXT NOT NULL,
               created_time TEXT NOT NULL, updated_time TEXT NOT NULL);
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT, selected_channels TEXT,
               input_hardware_device_id INTEGER, input_device_samplerate REAL, analysis_duration REAL,
               analysis_window_offset_ms INTEGER, record_duration REAL, fault_types_json TEXT, manual_judgment_buttons_visible INTEGER);
             INSERT INTO test_config_table VALUES(1,'resampled','[7]',1,8000.0,0.5,0,0.5,'[]',0);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER,
               fft_golden_mode TEXT, fft_show_golden_overlay INTEGER, fft_band_limits TEXT,
               golden_sample_path TEXT, golden_sample_source_channel INTEGER, golden_sample_start_sample INTEGER,
               golden_sample_num_samples INTEGER, golden_sample_start_ms INTEGER, golden_sample_duration_ms INTEGER,
               golden_sample_sample_rate REAL, steady_segment_config_json TEXT);
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER, enabled INTEGER);"
        ).unwrap();
        cfg.execute(
            "INSERT INTO managed_audio_input_table VALUES(1,'resamp-in',1,'uid-1','Mock In','Windows WASAPI',16000.0,8,1,?1,'now','now')",
            [&cal_json],
        ).unwrap();
        cfg.execute(
            "INSERT INTO channel_config_table VALUES(1,1,7,'delta',0,?1,?2,0,0,4000,0,500,8000.0,?3)",
            [limits, golden_path.to_string_lossy().as_ref(), r#"{"enabled":false}"#],
        ).unwrap();

        // 16 kHz 24-bit PCM stereo WAV (different rate from 8 kHz golden).
        let frames = 8000u32;
        let orig = dir.join("pcm24_16k.wav");
        let mut pwav = Vec::new();
        write_wav_header(&mut pwav, 1, 2, 16000, 24, frames);
        for i in 0..frames {
            let s = ((i as f64 * 0.125).sin() * 8000.0 * 256.0) as i32;
            let bytes = s.to_le_bytes();
            pwav.extend_from_slice(&bytes[0..3]);
            pwav.extend_from_slice(&bytes[0..3]);
        }
        fs::write(&orig, &pwav).unwrap();

        let mut source = ImportedSource::open(&orig).unwrap();
        let tx = cfg.unchecked_transaction().unwrap();
        let frozen = develop_import_audio::freeze(
            &tx,
            &dir,
            1,
            None,
            source.info(),
            &ImportRequest {
                start_seconds: 0.0,
                duration_seconds: 0.5,
                use_calibration: true,
                frame_range: None,
                assignments: vec![
                    ChannelAssignment::Chart { wav_channel: 0 },
                    ChannelAssignment::Config {
                        wav_channel: 1,
                        config_channel: 7,
                    },
                ],
            },
            &Ok(None),
            &|| false,
        )
        .unwrap();
        tx.commit().unwrap();
        let ids = ImportIds {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
            save_job_id: "00000000-0000-4000-8000-000000002014".into(),
        };
        develop_import_audio::prepare(&db, ids, &mut source, frozen, &|| false)
            .unwrap()
            .commit(&|| false, || Ok(()))
            .unwrap();

        let mut input = open(&db, RUN, AUDIO, &|| false).unwrap();
        assert!(input.unverified_golden_channels.is_empty());
        let refs = input.golden_references().unwrap();
        assert_eq!(refs["state"], "frozen");
        let ev: ImportGoldenEvidence = serde_json::from_value(refs["evidence"].clone()).unwrap();
        let mut goldens = DevelopGoldens::reopen_for_import(
            &goldens_dir,
            &input.config,
            input.mapped_channels(),
            &ev,
            &|| false,
        )
        .unwrap();

        let store = crate::develop_analysis_store::AnalysisStore::new(&db);
        let registered = store.registered_imported_audio(RUN, AUDIO).unwrap();
        let envelope: Value = serde_json::from_str(registered.frozen_inputs().0).unwrap();
        let attempt = crate::develop_analysis_store::InitialAttempt {
            attempt_id: "00000000-0000-4000-8000-000000002015".into(),
            audio: registered,
            queued_at: std::time::SystemTime::now(),
        };
        let queued = store.queue(&attempt, 0).unwrap();
        let running = store.start(&attempt, queued.causal_revision, std::time::SystemTime::now()).unwrap();

        let measured = input
            .analyze_for_attempt_with_goldens(running.causal_revision, Some(&mut goldens), false, AnalysisOptions::default(), &|| false)
            .unwrap();
        assert!(measured.analysis.warnings.iter().any(|w| w.code == "golden_resampled"));
        assert!(measured.automatic_judgment().is_some());

        let projected =
            crate::develop_analysis_result::project_imported_with_ai(measured, &attempt, &envelope, None)
                .unwrap()
                .unwrap();
        assert!(matches!(projected.judgment, "PASS" | "FAIL"));
    }

    #[test]
    fn imported_float32_with_ai_executes_end_to_end_and_rejects_broken_binding() {
        import_with_ai_projects_verified_range(false);
    }

    #[test]
    fn sha_only_import_projects_and_verifies_ai_using_legacy_truncated_frames() {
        import_with_ai_projects_verified_range(true);
    }

    fn import_with_ai_projects_verified_range(sha_only: bool) {
        let Some(python_exe) = std::env::var_os("JINGCHEN_AI_TEST_PYTHON")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("PATH").and_then(|paths| {
                    std::env::split_paths(&paths)
                        .map(|dir| dir.join("python.exe"))
                        .find(|candidate| candidate.is_file())
                })
            })
        else {
            return;
        };

        let temporary = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(temporary.path()).unwrap();
        let pkg = dir.join("ai_pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("mock.py"),
            "import argparse, json\nfrom pathlib import Path\n\
             p = argparse.ArgumentParser()\n\
             p.add_argument('--request', required=True)\n\
             p.add_argument('--response', required=True)\n\
             p.add_argument('--artifacts-dir', required=True)\n\
             args = p.parse_args()\n\
             req = json.loads(Path(args.request).read_text(encoding='utf-8'))\n\
             seg = req['segments'][0]\n\
             assert seg['channels'] == [1] and seg['source_channels'] == [7], seg\n\
             Path(args.response).write_text(json.dumps({\n\
               'protocol_version': 1,\n\
               'request_id': req['request_id'],\n\
               'test_run_id': req['test_run_id'],\n\
               'audio_id': seg['segment_id'],\n\
               'toolchain_id': req['toolchain_id'],\n\
               'ai_result': {'ai_label': 'OK', 'score': 0.88, 'extra': {'channel_index': 1}}\n\
             }), encoding='utf-8')\n",
        )
        .unwrap();
        let entry = crate::ai_runtime::command_line(&[
            python_exe.into_os_string(),
            "-I".into(),
            "mock.py".into(),
        ])
        .unwrap();
        let entrypoint = String::from_utf16(&entry[..entry.len() - 1]).unwrap();

        let cfg_db = dir.join("settings.db");
        let cfg = Connection::open(&cfg_db).unwrap();
        cfg.execute_batch(
            "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT, selected_channels TEXT,
               input_hardware_device_id INTEGER, input_device_samplerate REAL, analysis_duration REAL,
               analysis_window_offset_ms INTEGER, record_duration REAL, fault_types_json TEXT, manual_judgment_buttons_visible INTEGER);
             INSERT INTO test_config_table VALUES(1,'ai_import','[7]',NULL,8000.0,0.2,0,0.2,'[]',0);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER);
             INSERT INTO channel_config_table VALUES(1,1,7);
             CREATE TABLE ai_toolchain_table(toolchain_id TEXT PRIMARY KEY, enabled INTEGER, entrypoint TEXT, package_dir TEXT,
               execution_mode TEXT, protocol_version INTEGER, default_timeout_ms INTEGER, params_json TEXT, version TEXT, updated_time TEXT);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER PRIMARY KEY, config_id INTEGER, enabled INTEGER, toolchain_id TEXT, timeout_ms INTEGER);",
        ).unwrap();
        cfg.execute(
            "INSERT INTO ai_toolchain_table VALUES('tool-1',1,?1,?2,'oneshot_process',1,5000,'{\"decision_threshold\":0.5}','1','now')",
            params![entrypoint, pkg.to_str().unwrap()],
        ).unwrap();
        cfg.execute(
            "INSERT INTO test_config_ai_binding_table VALUES(10,1,1,'tool-1',5000)",
            [],
        ).unwrap();

        let db = dir.join("run_v2.db");
        create_full_run_v2_db(&db);

        let orig = dir.join("source.wav");
        let (start_frame, end_frame, expected_end_frame) = if sha_only {
            let frames = 432_000;
            let mut wav = Vec::new();
            write_wav_header(&mut wav, 1, 2, 48_000, 16, frames);
            wav.resize(wav.len() + frames as usize * 4, 0);
            fs::write(&orig, wav).unwrap();
            (4800, 429_600, 429_599)
        } else {
            let frames = 2000u32;
            let mut wav = Vec::new();
            write_wav_header(&mut wav, 3, 2, 8000, 32, frames);
            for i in 0..frames {
                let v = ((i as f64 * 0.1).sin() * 0.2) as f32;
                wav.extend_from_slice(&v.to_le_bytes());
                wav.extend_from_slice(&(v * 0.5).to_le_bytes());
            }
            fs::write(&orig, wav).unwrap();
            (0, 1600, 1600)
        };

        let mut source = ImportedSource::open(&orig).unwrap();
        let req = ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 0.2,
            use_calibration: false,
            frame_range: Some(ImportFrameRange {
                start_frame,
                end_frame,
            }),
            assignments: vec![
                ChannelAssignment::Chart { wav_channel: 0 },
                ChannelAssignment::Config {
                    wav_channel: 1,
                    config_channel: 7,
                },
            ],
        };
        let tx = cfg.unchecked_transaction().unwrap();
        let frozen = develop_import_audio::freeze(
            &tx, &dir, 1, None, source.info(), &req, &Ok(None), &|| false,
        )
        .unwrap();
        tx.commit().unwrap();
        let ids = ImportIds {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
            save_job_id: "00000000-0000-4000-8000-000000002016".into(),
        };
        develop_import_audio::prepare(&db, ids, &mut source, frozen, &|| false)
            .unwrap()
            .commit(&|| false, || Ok(()))
            .unwrap();

        if sha_only {
            // Model a v2 registration whose original WAV was bound only by SHA.
            let conn = Connection::open(&db).unwrap();
            conn.pragma_update(None, "user_version", 2).unwrap();
            conn.execute("UPDATE run SET hardware_snapshot_json='{}'", []).unwrap();
        }
        let mut input = open(&db, RUN, AUDIO, &|| false).unwrap();
        assert!(input.requires_ai);
        let store = crate::develop_analysis_store::AnalysisStore::new(&db);
        let registered = store.registered_imported_audio(RUN, AUDIO).unwrap();
        let attempt = crate::develop_analysis_store::InitialAttempt {
            attempt_id: "00000000-0000-4000-8000-000000002017".into(),
            audio: registered,
            queued_at: std::time::SystemTime::now(),
        };
        let queued = store.queue(&attempt, 0).unwrap();
        let running = store.start(&attempt, queued.causal_revision, std::time::SystemTime::now()).unwrap();

        let measured = input
            .analyze_for_attempt_with_goldens(running.causal_revision, None, true, AnalysisOptions::default(), &|| false)
            .unwrap();
        assert_eq!(
            (measured.analysis.start_frame, measured.analysis.end_frame),
            (start_frame, expected_end_frame)
        );
        let runner = crate::develop_ai_analysis::DevelopAiRunner::default();
        let runs_root = dir.join("ai_runs");
        let ai = runner
            .execute_imported(&cfg_db, &runs_root, &mut input, &attempt, std::time::Duration::from_secs(15), || false)
            .unwrap();
        assert!(runner.shutdown());
        assert_eq!(ai.channel_index, Some(7));
        assert_eq!(ai.score, Some(0.88));
        assert_eq!(ai.decision, Some(crate::develop_ai_analysis::AiDecision::Pass));

        let envelope: Value = serde_json::from_str(attempt.audio.frozen_inputs().0).unwrap();
        let projected =
            crate::develop_analysis_result::project_imported_with_ai(measured, &attempt, &envelope, Some(&ai))
                .unwrap()
                .unwrap();
        assert_eq!(projected.judgment, "PASS");
        let payload = ai.result_payload();
        assert_eq!(payload["evidence"]["window_start_frame"], start_frame);
        assert_eq!(payload["evidence"]["window_end_frame_exclusive"], expected_end_frame);
        crate::develop_analysis_result::verify_published_ai(&projected.result, &attempt, projected.judgment).unwrap();

        // Fail closed if an enabled AI binding has an unregistered toolchain.
        cfg.execute("DELETE FROM ai_toolchain_table", []).unwrap();
        let tx = cfg.unchecked_transaction().unwrap();
        let broken = develop_import_audio::freeze(
            &tx, &dir, 1, None, source.info(), &req, &Ok(None), &|| false,
        );
        assert!(matches!(broken, Err(("ANALYSIS_AI_CONFIG", _))));
    }
}
