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
    anchored_wav::AnchoredDirectory,
    legacy_channel::float_value,
    playback_wav::{Container, Encoding, WavInfo},
    record_analysis::{
        imported::{
            analyze_wav, ChannelAssignment, ImportAnalysis, ImportFrameRange, ImportRequest,
            ImportedSource,
        },
        JudgmentStatus,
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
use crate::develop_run_history::{open_read_only, schema_version};
use crate::develop_run_judgment::develop_uuid;

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
const SNAPSHOT_LIMIT: usize = 1024 * 1024;
const COPY_BUFFER: usize = 64 * 1024;
const MAX_RIFF_BYTES: u64 = u32::MAX as u64 + 8;

#[derive(Debug, PartialEq, Eq)]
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
    config: Value,
    calibration: Value,
    request: ImportRequest,
    source: ImportedSource,
    _directory: AnchoredDirectory,
}

pub(crate) struct ImportedAcousticResult<'a> {
    registration: &'a ImportedRegistration,
    pub(crate) analysis: ImportAnalysis,
    pub(crate) requires_ai: bool,
    pub(crate) unverified_golden_channels: Vec<u16>,
}

impl ImportedAcousticResult<'_> {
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
    pub(crate) fn require_initial_source(&self, audio: &RegisteredAudio) -> Result<()> {
        let source = &self.registration;
        if source.run_state != "ACTIVE" || source.causal_revision != 0
            || !source.matches_registered_audio(audio)
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn analyze_for_attempt(
        &mut self,
        running_revision: i64,
        canceled: &impl Fn() -> bool,
    ) -> Result<ImportedAcousticResult<'_>> {
        if self.registration.run_state != "ACTIVE"
            || self.registration.causal_revision.checked_add(1) != Some(running_revision)
        {
            return Err(changed());
        }
        // The shared attempt store has already committed the exact RUNNING
        // transition. The analysis still rechecks the whole registered source.
        self.registration.causal_revision = running_revision;
        self.analyze(canceled)
    }

    pub(crate) fn analyze(
        &mut self,
        canceled: &impl Fn() -> bool,
    ) -> Result<ImportedAcousticResult<'_>> {
        check_cancel(canceled)?;
        self.recheck()?;
        let analysis = self
            .source
            .with_original_wav(|_, reader| {
                reader.seek(SeekFrom::Start(0)).map_err(analysis_error)?;
                analyze_wav(
                    reader,
                    &self.config,
                    &self.calibration,
                    &self.request,
                    None,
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
            registration: &self.registration,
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
    check_cancel(canceled)?;
    if !develop_uuid(run_id) || !develop_uuid(audio_id) {
        return Err(invalid("请指定有效的离线导入运行及音频编号"));
    }
    let registration = read_registration(db_path, run_id, audio_id)?;
    let run_audio = db_path
        .parent()
        .ok_or_else(|| invalid("缺少运行库目录"))?
        .join("run_audio");
    let directory = AnchoredDirectory::open(&run_audio).map_err(source_error)?;
    let mut source = ImportedSource::open(&registration.final_path).map_err(source_error)?;
    let info = source.info();
    check_geometry(info, &registration)?;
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
        return Err(invalid("离线导入的冻结分析配置不一致"));
    }
    let config = envelope["config"].clone();
    let (assignments, mapped) =
        read_assignments(&envelope["channel_mapping"], &config, info.channels)?;
    let frame_range = read_window(&envelope["analysis"], info, proof.as_ref())?;
    let calibration = read_calibration(&registration.calibration_json, &mapped)?;
    let requires_ai =
        !mapped.is_empty() && crate::develop_analysis_store::requires_initial_ai(&envelope);
    let unverified_golden_channels = golden_channels(&config, &mapped);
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
    count: u16,
) -> Result<(Vec<ChannelAssignment>, BTreeSet<u16>)> {
    let mapping: ImportMapping = serde_json::from_value(mapping.clone()).map_err(source_error)?;
    if mapping.schema != "audio-import-map/v2"
        || mapping.source_channel_count != count
        || mapping.assignments.len() > usize::from(count)
    {
        return Err(invalid("离线导入的原 WAV 通道映射格式无效"));
    }
    let physical: Vec<u16> =
        serde_json::from_value(config["selected_channels"].clone()).map_err(source_error)?;
    let selected: BTreeSet<_> = physical.iter().copied().collect();
    if physical.len() != selected.len() {
        return Err(invalid("冻结的目标配置通道重复"));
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

fn golden_channels(config: &Value, mapped: &BTreeSet<u16>) -> Vec<u16> {
    mapped
        .iter()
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
    use rusqlite::Connection;
    use std::fs;

    const RUN: &str = "00000000-0000-4000-8000-000000002011";
    const AUDIO: &str = "00000000-0000-4000-8000-000000002012";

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

    struct Fixture {
        _temporary: tempfile::TempDir,
        db: PathBuf,
        hash: String,
    }

    fn fixture(version: i64, float: bool) -> Fixture {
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
        fs::write(&original_path, &wav).unwrap();
        let mut source = ImportedSource::open(&original_path).unwrap();
        let tx = config.unchecked_transaction().unwrap();
        let frozen = develop_import_audio::freeze(
            &tx,
            1,
            None,
            source.info(),
            &ImportRequest {
                start_seconds: 0.0,
                duration_seconds: 1.0,
                use_calibration: false,
                frame_range: Some(ImportFrameRange {
                    start_frame: 2,
                    end_frame: 4096,
                }),
                assignments: vec![
                    ChannelAssignment::Chart { wav_channel: 0 },
                    ChannelAssignment::Config {
                        wav_channel: 1,
                        config_channel: 7,
                    },
                ],
            },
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
}
