//! Read-only source resolution for develop run-scoped playback. Only the
//! exact run and audio row named by the caller can authorize a local read.

use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use jingchen_backend::{
    anchored_wav::AnchoredDirectory,
    audio_output::OutputRoute,
    wav_validation::{validate_wav, WavEncoding},
};
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use windows_sys::Win32::Storage::FileSystem::{
    FileStandardInfo, GetFileInformationByHandleEx, GetFileType, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_STANDARD_INFO, FILE_TYPE_DISK,
};

use crate::{
    develop_analysis_store::AnalysisStore,
    develop_capture_recovery_rpc::{open_analysis_capture, AnalysisCaptureInput},
    develop_run_history::{open_read_only, schema_version},
    develop_run_judgment::{develop_run_id, develop_uuid},
};

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;
const MAX_CHANNELS: usize = 256;
const MAX_SNAPSHOT_BYTES: i64 = 1024 * 1024;

pub(crate) struct RunPlaybackRequest {
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
    channels: Option<Vec<u16>>,
    range: Option<Range<u64>>,
    gain_db: Option<f64>,
}

impl RunPlaybackRequest {
    pub(crate) fn read(params: &Value) -> Result<Self> {
        let run_id = params["run_id"]
            .as_str()
            .filter(|id| develop_run_id(id))
            .ok_or_else(|| invalid("运行编号无效"))?
            .to_owned();
        let audio_id = params["audio_id"]
            .as_str()
            .filter(|id| develop_uuid(id))
            .ok_or_else(|| invalid("音频编号须为规范 UUIDv4"))?
            .to_owned();
        let channels = params
            .get("channel_indices")
            .map(|value| {
                read_channels(value).ok_or_else(|| invalid("请选择有效且不重复的回放通道"))
            })
            .transpose()?;
        let range = match (params.get("start_frame"), params.get("end_frame")) {
            (None, None) => None,
            (Some(start), Some(end)) => {
                let start = frame(start)?;
                let end = frame(end)?;
                if end <= start {
                    return Err(invalid("录音片段的结束帧必须晚于起始帧"));
                }
                Some(start..end)
            }
            _ => return Err(invalid("请选择录音片段的起始和结束帧")),
        };
        let gain_db = params
            .get("gain_db")
            .map(|value| valid_gain(value).ok_or_else(|| invalid("播放增益应在 -60 至 35 dB 之间")))
            .transpose()?;
        Ok(Self {
            run_id,
            audio_id,
            channels,
            range,
            gain_db,
        })
    }
}

fn frame(value: &Value) -> Result<u64> {
    value
        .as_str()
        .and_then(|text| {
            let frame: u64 = text.parse().ok()?;
            (frame.to_string() == text).then_some(frame)
        })
        .ok_or_else(|| invalid("录音帧号须为精确十进制整数字符串"))
}

fn read_channels(value: &Value) -> Option<Vec<u16>> {
    let list = value.as_array()?;
    if list.is_empty() || list.len() > MAX_CHANNELS {
        return None;
    }
    let mut seen = BTreeSet::new();
    list.iter()
        .map(|id| {
            let channel = u16::try_from(id.as_u64()?).ok()?;
            seen.insert(channel).then_some(channel)
        })
        .collect()
}

fn valid_gain(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|value| (-60.0..=35.0).contains(value))
}

#[derive(Debug, PartialEq, Eq)]
struct SavedAudio {
    state: String,
    ingress: String,
    source_kind: String,
    content_revision: i64,
    save_job_id: String,
    source_identity: String,
    causal_revision: i64,
    config: String,
    hardware: String,
    final_path: String,
    format: String,
    sample_rate: u32,
    channels: u16,
    frames: u64,
    duration_ms: u64,
    bytes: u64,
    closed_at: String,
    created_at: String,
}

fn read_saved_audio(db_path: &Path, request: &RunPlaybackRequest) -> Result<SavedAudio> {
    let mut db = open_read_only(db_path)?.ok_or_else(|| unavailable("未找到独立运行数据库"))?;
    let tx = db.transaction().map_err(database_error)?;
    schema_version(&tx)?;
    let audio = tx.query_row(
        "SELECT r.state,r.ingress_kind,a.source_kind,a.content_revision,
                r.config_snapshot_json,r.hardware_snapshot_json,a.final_path,a.container_format,
                a.sample_rate_hz,a.channel_count,a.frame_count,a.duration_ms,a.byte_size,a.closed_verified_at,a.created_at,
                a.save_job_id,a.source_identity,r.causal_revision
         FROM main.run AS r JOIN main.audio AS a ON a.run_id=r.run_id
         WHERE r.run_id=?1 COLLATE BINARY AND a.audio_id=?2 COLLATE BINARY
           AND typeof(r.config_snapshot_json)='text' AND length(CAST(r.config_snapshot_json AS BLOB))<=?3
           AND typeof(r.hardware_snapshot_json)='text' AND length(CAST(r.hardware_snapshot_json AS BLOB))<=?3
           AND typeof(a.source_identity)='text' AND length(CAST(a.source_identity AS BLOB)) BETWEEN 1 AND 4096
           AND typeof(a.final_path)='text' AND length(CAST(a.final_path AS BLOB)) BETWEEN 1 AND 32768",
        params![request.run_id,request.audio_id,MAX_SNAPSHOT_BYTES],
        |row| Ok(SavedAudio {
            state:row.get(0)?, ingress:row.get(1)?, source_kind:row.get(2)?, content_revision:row.get(3)?,
            config:row.get(4)?, hardware:row.get(5)?, final_path:row.get(6)?, format:row.get(7)?,
            sample_rate:row.get(8)?, channels:row.get(9)?, frames:row.get(10)?, duration_ms:row.get(11)?,
            bytes:row.get(12)?, closed_at:row.get(13)?, created_at:row.get(14)?,
            save_job_id:row.get(15)?, source_identity:row.get(16)?, causal_revision:row.get(17)?,
        }),
    ).optional().map_err(database_error)?.ok_or_else(|| unavailable("指定运行没有对应且可读取的录音登记"))?;
    tx.commit().map_err(database_error)?;
    audio.check()?;
    Ok(audio)
}

impl SavedAudio {
    fn check(&self) -> Result<()> {
        if !matches!(
            self.state.as_str(),
            "SUCCEEDED" | "NO_RESULT" | "FAILED" | "CANCELED" | "INTERRUPTED"
        ) {
            return Err(unavailable("该运行尚未结束，录音不可回放"));
        }
        let kind = match (
            self.ingress.as_str(),
            self.source_kind.as_str(),
            self.format.as_str(),
        ) {
            ("CAPTURED", "CAPTURED_AUDIO", "WAV_PCM" | "WAV_IEEE_FLOAT") => true,
            ("IMPORTED", "IMPORTED_SOURCE", "WAV_PCM" | "WAV_IEEE_FLOAT") => true,
            _ => false,
        };
        if !kind
            || !develop_uuid(&self.save_job_id)
            || self.source_identity.contains('\0')
            || self.source_identity.trim().is_empty()
            || self.causal_revision < 0
            || self.content_revision <= 0
            || self.sample_rate == 0
            || self.channels == 0
            || usize::from(self.channels) > MAX_CHANNELS
            || self.frames == 0
            || self.bytes < 44
            || !utc_shape(&self.closed_at)
            || !utc_shape(&self.created_at)
            || u128::from(self.duration_ms)
                != (u128::from(self.frames) * 1000).div_ceil(u128::from(self.sample_rate))
        {
            return Err(unavailable("已登记的音频格式、帧数或其他凭据无效"));
        }
        Ok(())
    }
}

fn utc_shape(value: &str) -> bool {
    value.len() == 27
        && value.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            10 => byte == b'T',
            13 | 16 => byte == b':',
            19 => byte == b'.',
            26 => byte == b'Z',
            _ => byte.is_ascii_digit(),
        })
}

pub(crate) struct PreparedRunPlayback {
    pub(crate) reader: HeldRunReader,
    pub(crate) columns: Vec<u16>,
    pub(crate) range: Range<u64>,
    pub(crate) gain_db: f64,
    pub(crate) route: OutputRoute,
}

pub(crate) fn open(
    db_path: &Path,
    request: &RunPlaybackRequest,
    stop: Arc<AtomicBool>,
) -> Result<PreparedRunPlayback> {
    check_stopped(&stop)?;
    let row = read_saved_audio(db_path, request)?;
    let frozen: Value =
        serde_json::from_str(&row.config).map_err(|_| unavailable("回放需要有效的冻结分析配置"))?;
    let hardware: Value =
        serde_json::from_str(&row.hardware).map_err(|_| unavailable("已登记录音的硬件证据无效"))?;
    if !hardware.is_object() {
        return Err(unavailable("已登记录音的硬件证据无效"));
    }
    let order = frozen_order(&row, &frozen)?;
    let columns = match &request.channels {
        Some(chosen) => chosen
            .iter()
            .map(|id| {
                order
                    .iter()
                    .position(|channel| channel == id)
                    .map(|index| index as u16)
                    .ok_or_else(|| unavailable("所选回放通道没有对应的已保存样本"))
            })
            .collect::<Result<Vec<_>>>()?,
        None => (0..row.channels).collect(),
    };
    let range = request.range.clone().unwrap_or(0..row.frames);
    if range.end > row.frames {
        return Err(invalid("所选回放片段超出已登记录音的帧数"));
    }
    let config = &frozen["config"];
    let gain_db = match request.gain_db {
        Some(value) => value,
        None if config["monitor_gain_db"].is_null() => 0.0,
        None => valid_gain(&config["monitor_gain_db"])
            .ok_or_else(|| unavailable("已冻结的监听增益无效"))?,
    };
    let route = OutputRoute::from_snapshot(None, config, None);
    if let OutputRoute::Unavailable(reason) = route {
        return Err(unavailable(reason));
    }

    let root = db_path
        .parent()
        .ok_or_else(|| invalid("运行数据库没有录音目录"))?
        .join("run_audio");
    let pinned = PinnedRunPath::open(&root, Path::new(&row.final_path))?;
    // A native identity claim must pass the native custody verifier. It
    // cannot fall through to the legacy header/size-only evidence.
    let mut reader = if let Some(identity) = hardware.get("capture_artifacts") {
        let physical = identity["wav_guid_path"].as_str().map(Path::new);
        if physical != Some(pinned.guid_file.as_path()) {
            return Err(unavailable("原生录音凭据的物理路径与受管录音位置不一致"));
        }
        let registered =
            AnalysisStore::new(db_path).registered_audio(&request.run_id, &request.audio_id)?;
        let (config_json, hardware_json, _) = registered.frozen_inputs();
        if registered.final_path != Path::new(&row.final_path)
            || config_json != row.config
            || hardware_json != row.hardware
        {
            return Err(unavailable("原始录音登记在回放核对期间已变化"));
        }
        let interrupted = Arc::clone(&stop);
        let native = open_analysis_capture(db_path, &registered, move || {
            interrupted.load(Ordering::Acquire)
        })?;
        HeldRunReader {
            file: PlaybackFile::Native(native, pinned),
            stop,
            stop_during_read: true,
        }
    } else {
        let file = pinned.open_legacy_file(row.bytes)?;
        let mut reader = HeldRunReader {
            file: PlaybackFile::Legacy(file, pinned),
            stop,
            stop_during_read: true,
        };
        let info = validate_wav(&mut reader, row.sample_rate)
            .map_err(|error| unavailable(format!("已登记的 WAV 无法验证：{error}")))?;
        let encoding_matches = match (row.format.as_str(), info.encoding) {
            ("WAV_PCM", WavEncoding::Pcm) => true,
            ("WAV_IEEE_FLOAT", WavEncoding::IeeeFloat) => true,
            _ => false,
        };
        if !encoding_matches
            || info.channels != row.channels
            || info.frames != row.frames
            || (row.ingress == "CAPTURED"
                && !matches!((info.encoding, info.bits_per_sample), (WavEncoding::Pcm, 16) | (WavEncoding::IeeeFloat, 32)))
        {
            return Err(unavailable("实际 WAV 格式、通道或帧数与登记不一致"));
        }
        reader
    };
    check_stopped(&reader.stop)?;
    if read_saved_audio(db_path, request)? != row {
        return Err(unavailable("录音登记在回放核对期间已变化"));
    }
    // Once verified, the playback worker owns cancellation and driver
    // teardown. A canceled decode need not masquerade as file corruption.
    check_stopped(&reader.stop)?;
    reader.stop_during_read = false;
    Ok(PreparedRunPlayback {
        reader,
        columns,
        range,
        gain_db,
        route,
    })
}

fn frozen_order(row: &SavedAudio, frozen: &Value) -> Result<Vec<u16>> {
    if frozen["schema"].as_str() != Some("analysis-input/v1") || !frozen["config"].is_object() {
        return Err(unavailable("已登记录音的冻结通道映射无效"));
    }
    let config_order = read_channels(&frozen["config"]["selected_channels"]);
    let mapping = &frozen["channel_mapping"];
    match mapping["schema"].as_str() {
        Some("audio-channel-map/v1") => {
            let order = read_channels(&mapping["channel_order"])
                .filter(|order| {
                    order.len() == usize::from(row.channels) && Some(order) == config_order.as_ref()
                })
                .ok_or_else(|| unavailable("冻结配置与已登记录音通道不一致"))?;
            Ok(order)
        }
        Some("audio-import-map/v2") if row.ingress == "IMPORTED" => {
            if !valid_import_mapping(
                mapping,
                row.channels,
                config_order.as_deref().unwrap_or_default(),
            ) {
                return Err(unavailable("导入录音的原始文件通道映射无效"));
            }
            Ok((0..row.channels).collect())
        }
        _ => Err(unavailable("已登记录音的冻结通道映射不可用")),
    }
}

fn valid_import_mapping(mapping: &Value, count: u16, selected: &[u16]) -> bool {
    let Some(assignments) = mapping["assignments"].as_array() else {
        return false;
    };
    if mapping.as_object().is_none_or(|map| map.len() != 3)
        || mapping["source_channel_count"].as_u64() != Some(u64::from(count))
        || assignments.len() > usize::from(count)
    {
        return false;
    }
    let mut columns = BTreeSet::new();
    let mut targets = BTreeSet::new();
    let mut active = false;
    for assignment in assignments {
        if assignment.as_object().is_none_or(|map| map.len() != 3)
            || !assignment["wav_channel_index"]
                .as_u64()
                .is_some_and(|column| column < u64::from(count) && columns.insert(column))
        {
            return false;
        }
        match assignment["mode"].as_str() {
            Some("config") => {
                let target = assignment["channel_index"]
                    .as_u64()
                    .and_then(|id| u16::try_from(id).ok());
                if !target.is_some_and(|id| selected.contains(&id) && targets.insert(id)) {
                    return false;
                }
                active = true;
            }
            Some("chart" | "ignore")
                if assignment.get("channel_index").is_some_and(Value::is_null) =>
            {
                active |= assignment["mode"].as_str() == Some("chart");
            }
            _ => return false,
        }
    }
    active
}

struct PinnedRunPath {
    _root: AnchoredDirectory,
    _parent: AnchoredDirectory,
    guid_file: PathBuf,
}

impl PinnedRunPath {
    fn open(root: &Path, file: &Path) -> Result<Self> {
        let leaf = file
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|leaf| {
                leaf.len() <= 1020
                    && !leaf.chars().any(|ch| {
                        ch.is_control()
                            || matches!(ch, ':' | '/' | '\\' | '<' | '>' | '"' | '|' | '?' | '*')
                    })
            })
            .filter(|leaf| {
                Path::new(leaf)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
            })
            .ok_or_else(|| unavailable("已登记的录音路径不是普通 WAV 文件"))?;
        let parent = file
            .parent()
            .ok_or_else(|| unavailable("已登记录音缺少本机目录"))?;
        let root =
            AnchoredDirectory::open(root).map_err(|_| unavailable("本机受管录音目录不可用"))?;
        let parent = AnchoredDirectory::open(parent)
            .map_err(|_| unavailable("已登记录音所在目录不可验证"))?;
        if !parent
            .resolved_guid_directory()
            .starts_with(root.resolved_guid_directory())
            || parent.identity().volume_guid() != root.identity().volume_guid()
            || parent.identity().volume_serial() != root.identity().volume_serial()
        {
            return Err(unavailable("已登记录音不在本机受管目录内"));
        }
        let guid_file = parent.resolved_guid_directory().join(leaf);
        Ok(Self {
            _root: root,
            _parent: parent,
            guid_file,
        })
    }

    fn open_legacy_file(&self, expected_bytes: u64) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.guid_file)
            .map_err(|_| unavailable("已登记的录音缺失或当前无法固定"))?;
        let metadata = file.metadata().map_err(database_error)?;
        let mut info = FILE_STANDARD_INFO::default();
        let ordinary = unsafe {
            GetFileType(file.as_raw_handle()) == FILE_TYPE_DISK
                && GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileStandardInfo,
                    (&mut info as *mut FILE_STANDARD_INFO).cast(),
                    std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
                ) != 0
        };
        if !ordinary
            || !metadata.is_file()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || info.NumberOfLinks != 1
            || info.DeletePending
            || info.Directory
            || metadata.len() != expected_bytes
        {
            return Err(unavailable(
                "已登记录音的文件类型、链接或长度与持久化凭据不符",
            ));
        }
        Ok(file)
    }
}

enum PlaybackFile {
    Native(AnalysisCaptureInput, PinnedRunPath),
    Legacy(File, PinnedRunPath),
}

/// Keep all originally verified handles alive in the playback worker.
pub(crate) struct HeldRunReader {
    file: PlaybackFile,
    stop: Arc<AtomicBool>,
    stop_during_read: bool,
}

impl Read for HeldRunReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.stop_during_read && self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("playback stopped"));
        }
        match &mut self.file {
            PlaybackFile::Native(input, _pin) => input
                .with_verified_pcm(
                    &|| self.stop_during_read && self.stop.load(Ordering::Acquire),
                    |reader| reader.read(output),
                )
                .map_err(|(_, detail)| io::Error::other(detail))?,
            PlaybackFile::Legacy(file, _pin) => file.read(output),
        }
    }
}

impl Seek for HeldRunReader {
    fn seek(&mut self, destination: SeekFrom) -> io::Result<u64> {
        if self.stop_during_read && self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("playback stopped"));
        }
        match &mut self.file {
            PlaybackFile::Native(input, _pin) => input
                .with_verified_pcm(
                    &|| self.stop_during_read && self.stop.load(Ordering::Acquire),
                    |reader| reader.seek(destination),
                )
                .map_err(|(_, detail)| io::Error::other(detail))?,
            PlaybackFile::Legacy(file, _pin) => file.seek(destination),
        }
    }
}

fn check_stopped(stop: &AtomicBool) -> Result<()> {
    if stop.load(Ordering::Acquire) {
        return Err(("CANCELLED", "已停止核对回放录音".into()));
    }
    Ok(())
}

fn invalid(message: &str) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}

fn unavailable(message: impl Into<String>) -> RpcError {
    ("DEVELOP_PLAYBACK_UNAVAILABLE", message.into())
}

fn database_error(error: impl std::fmt::Display) -> RpcError {
    (
        "DEVELOP_PLAYBACK_DATABASE",
        format!("无法读取回放登记：{error}"),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jingchen_backend::playback_wav::WavStream;
    use rusqlite::Connection;
    use serde_json::json;
    use std::fs;

    pub(crate) const RUN: &str = "12345678-1234-4321-8234-123456781001";
    pub(crate) const AUDIO: &str = "12345678-1234-4321-8234-123456782001";
    const SAVE: &str = "12345678-1234-4321-8234-123456783001";

    pub(crate) fn fixture() -> (tempfile::TempDir, PathBuf, Connection, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let audio_root = root.join("run_audio");
        fs::create_dir(&audio_root).unwrap();
        let wav_path = audio_root.join("旧记录 A.wav");
        let pcm = [16_384_i16, -16_384, 0, 8_192, 0, -8_192];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&48_u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&48_000_u32.to_le_bytes());
        wav.extend_from_slice(&192_000_u32.to_le_bytes());
        wav.extend_from_slice(&4_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&12_u32.to_le_bytes());
        wav.extend(pcm.into_iter().flat_map(i16::to_le_bytes));
        fs::write(&wav_path, &wav).unwrap();

        let db_path = root.join("run_v2.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=2;
             CREATE TABLE run (run_id TEXT PRIMARY KEY,state TEXT,ingress_kind TEXT,config_snapshot_json TEXT,
                hardware_snapshot_json TEXT,causal_revision INTEGER);
             CREATE TABLE audio (run_id TEXT UNIQUE,audio_id TEXT PRIMARY KEY,source_kind TEXT,content_revision INTEGER,
                final_path TEXT,container_format TEXT,sample_rate_hz INTEGER,channel_count INTEGER,frame_count INTEGER,
                duration_ms INTEGER,byte_size INTEGER,closed_verified_at TEXT,created_at TEXT,save_job_id TEXT,source_identity TEXT);
             CREATE TABLE analysis_attempt (run_id TEXT);"
        ).unwrap();
        let frozen = json!({
            "schema":"analysis-input/v1",
            "config":{"selected_channels":[4,1],"monitor_gain_db":-6.0},
            "channel_mapping":{"schema":"audio-channel-map/v1","channel_order":[4,1]},
        })
        .to_string();
        conn.execute(
            "INSERT INTO run VALUES (?1,'SUCCEEDED','CAPTURED',?2,'{}',2)",
            params![RUN, frozen],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO audio VALUES (?1,?2,'CAPTURED_AUDIO',1,?3,'WAV_PCM',48000,2,3,1,?4,
                '2026-01-01T00:00:01.000000Z','2026-01-01T00:00:01.000000Z',?5,'binding')",
            params![RUN, AUDIO, wav_path.to_str().unwrap(), wav.len(), SAVE],
        )
        .unwrap();
        (dir, db_path, conn, wav_path)
    }

    #[test]
    fn resolves_exact_legacy_audio_and_maps_display_channels_to_original_columns() {
        let (_root, db, _conn, _) = fixture();
        let request = RunPlaybackRequest::read(&json!({
            "run_id":RUN,"audio_id":AUDIO,"channel_indices":[1,4],"start_frame":"1","end_frame":"3",
        }))
        .unwrap();
        let prepared = open(&db, &request, Arc::default()).unwrap();
        assert_eq!(prepared.columns, [1, 0]);
        assert_eq!(prepared.range, 1..3);
        assert_eq!(prepared.gain_db, -6.0);
        assert!(matches!(prepared.route, OutputRoute::DefaultWasapi));
        let mut wav = WavStream::open(prepared.reader).unwrap();
        assert_eq!(wav.info().frames, 3);
        let mut samples = [0.0; 4];
        assert_eq!(wav.read_frames(&mut samples).unwrap(), 2);
        assert_eq!(samples, [0.5, -0.5, 0.0, 0.25]);
    }

    #[test]
    fn captured_float_playback_accepts_32_bit_volts_and_clamps_at_output() {
        let (_root, db, conn, path) = fixture();
        let spec = jingchen_backend::wav_store::WavSpec {sample_rate:48_000, channels:2, expected_frames:3};
        fs::remove_file(&path).unwrap();
        let mut store = jingchen_backend::wav_store::WavStore::create_new(&path, spec).unwrap();
        store.append(&[3.0, 0.0, -3.0, 0.0, 0.125, 0.0]).unwrap();
        store.finish(jingchen_backend::wav_store::FinishMode::Complete);
        drop(store);
        conn.execute_batch("UPDATE audio SET container_format='WAV_IEEE_FLOAT',byte_size=82;
            UPDATE run SET config_snapshot_json=json_set(config_snapshot_json,'$.config.monitor_gain_db',0.0);").unwrap();
        let request = RunPlaybackRequest::read(&json!({"run_id":RUN,"audio_id":AUDIO,"channel_indices":[4]})).unwrap();
        let prepared = open(&db, &request, Arc::default()).unwrap();
        let rendered = jingchen_backend::playback_output::render_clip_to_vec(
            prepared.reader, prepared.columns, prepared.range, prepared.gain_db,
        ).unwrap();
        assert_eq!(rendered, [1.0, -1.0, 0.125]);
    }

    #[test]
    fn no_legacy_fallback_for_wrong_run_link_or_native_identity() {
        let (_root, db, conn, _) = fixture();
        let wrong_audio = RunPlaybackRequest::read(&json!({"run_id":RUN,"audio_id":SAVE})).unwrap();
        assert!(open(&db, &wrong_audio, Arc::default()).is_err());
        let request = RunPlaybackRequest::read(&json!({"run_id":RUN,"audio_id":AUDIO})).unwrap();
        conn.execute(
            "UPDATE run SET hardware_snapshot_json='{\"capture_artifacts\":{}}'",
            [],
        )
        .unwrap();
        assert!(open(&db, &request, Arc::default()).is_err());
        conn.execute(
            "UPDATE run SET hardware_snapshot_json='{}',state='ACTIVE'",
            [],
        )
        .unwrap();
        assert!(open(&db, &request, Arc::default()).is_err());
    }

    #[test]
    fn rejects_external_recordings_and_inconsistent_file_geometry() {
        let (_root, db, conn, wav) = fixture();
        let request = RunPlaybackRequest::read(&json!({"run_id":RUN,"audio_id":AUDIO})).unwrap();
        let unrelated = db.parent().unwrap().join("other.wav");
        fs::copy(&wav, &unrelated).unwrap();
        conn.execute(
            "UPDATE audio SET final_path=?1",
            [unrelated.to_str().unwrap()],
        )
        .unwrap();
        assert!(open(&db, &request, Arc::default()).is_err());
        conn.execute(
            "UPDATE audio SET final_path=?1,frame_count=4",
            [wav.to_str().unwrap()],
        )
        .unwrap();
        assert!(open(&db, &request, Arc::default()).is_err());
        assert!(RunPlaybackRequest::read(
            &json!({"run_id":RUN,"audio_id":AUDIO,"start_frame":"01","end_frame":"3"})
        )
        .is_err());
    }

    #[test]
    fn explicit_import_mapping_preserves_original_file_columns() {
        let (_root, db, conn, _) = fixture();
        let frozen = json!({
            "schema":"analysis-input/v1","config":{"selected_channels":[4]},
            "channel_mapping":{"schema":"audio-import-map/v2","source_channel_count":2,"assignments":[
                {"mode":"config","wav_channel_index":1,"channel_index":4},
                {"mode":"chart","wav_channel_index":0,"channel_index":null}
            ]},
        }).to_string();
        conn.execute(
            "UPDATE run SET ingress_kind='IMPORTED',config_snapshot_json=?1",
            [frozen],
        )
        .unwrap();
        conn.execute("UPDATE audio SET source_kind='IMPORTED_SOURCE'", [])
            .unwrap();
        let request =
            RunPlaybackRequest::read(&json!({"run_id":RUN,"audio_id":AUDIO,"channel_indices":[0]}))
                .unwrap();
        assert_eq!(open(&db, &request, Arc::default()).unwrap().columns, [0]);
    }
}
