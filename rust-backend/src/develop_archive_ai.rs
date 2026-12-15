//! Read-only archive inputs, cropped AI specimens, and comparison reports.

use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jingchen_backend::anchored_wav::{AnchorErrorKind, AnchoredDirectory};
use jingchen_backend::develop_analysis_inputs::seconds_to_frame;
use jingchen_backend::playback_wav::{Encoding, WavStream};
use jingchen_backend::wav_store::WavSpec;
use rusqlite::{params_from_iter, Connection, OpenFlags, Row};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FileRenameInformation, NtSetInformationFile, FILE_RENAME_INFORMATION,
    },
    Win32::{
        Foundation::RtlNtStatusToDosError,
        Storage::FileSystem::{
            FileDispositionInfo, FileIdInfo, GetFileInformationByHandleEx,
            SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

use crate::ai_runtime::ExecutionMode;
use crate::develop_run_history::schema_version;
use crate::develop_run_judgment::{develop_run_id, read_saved_result};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
const SQLITE_CHUNK: usize = 500;
const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;
const MAX_RESULT_READ_BYTES: u64 = 12 * 1024 * 1024;
const MAX_CATALOG_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub(crate) struct ArchiveAiToolchainSummary {
    pub(crate) toolchain_id: String,
    pub(crate) display_name: String,
    pub(crate) version: String,
    pub(crate) execution_mode: ExecutionMode,
    pub(crate) default_timeout_ms: u64,
    pub(crate) enabled: bool,
    pub(crate) default_threshold: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum ArchiveJudgment {
    Pass,
    Fail,
}

#[derive(Debug)]
pub(crate) struct ArchiveAudio {
    pub(crate) audio_id: String,
    pub(crate) source_kind: String,
    pub(crate) final_path: PathBuf,
    pub(crate) container_format: String,
    pub(crate) sample_rate_hz: u32,
    pub(crate) channel_count: u16,
    pub(crate) frame_count: u64,
    pub(crate) duration_ms: u64,
    pub(crate) byte_size: u64,
}

#[derive(Debug, Default)]
pub(crate) struct ArchiveRunSnapshot {
    pub(crate) sequence: usize,
    pub(crate) run_id: String,
    pub(crate) ingress_kind: String,
    pub(crate) accepted_at: String,
    pub(crate) state: String,
    pub(crate) sn: String,
    pub(crate) model: String,
    pub(crate) original_judgment: Option<ArchiveJudgment>,
    pub(crate) original_ai_score: Option<f64>,
    pub(crate) audio: Option<ArchiveAudio>,
    // Keep the path available for export protection even if other audio facts are damaged.
    pub(crate) source_wav: Option<PathBuf>,
    pub(crate) load_error: Option<String>,
    frozen: FrozenArchiveInputs,
}

#[derive(Debug, Default)]
struct FrozenArchiveInputs {
    channels: ArchivedChannels,
    vibration: HashSet<u16>,
    seconds_window: Option<Range<f64>>,
    import_window: Option<Range<u64>>,
}

impl FrozenArchiveInputs {
    fn read(config: &Value, hardware: &Value, channel_count: u16) -> Self {
        let mapping = &config["channel_mapping"];
        let config_fields = &config["config"];
        let vibration = config_fields["vibration_channel_indices"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(std::iter::once(
                &config_fields["vibration_view_channel_index"],
            ))
            .filter_map(channel_index)
            .collect();
        let analysis = &config["analysis"];
        let seconds_window = analysis["window_start_seconds"]
            .as_f64()
            .zip(analysis["window_end_seconds"].as_f64())
            .map(|(start, end)| start..end);
        let mut import_window = None;
        if mapping["schema"].as_str() == Some("audio-import-map/v2") {
            // Persisted import witnesses store these integers as decimal strings.
            let range = &hardware["import_artifact"]["analysis_frame_range"];
            let frame = |key: &str| {
                range[key]
                    .as_u64()
                    .or_else(|| range[key].as_str()?.parse().ok())
            };
            import_window = frame("start_frame")
                .zip(frame("end_frame"))
                .map(|(start, end)| start..end);
        }
        Self {
            channels: archived_channels(mapping, channel_count).unwrap_or_default(),
            vibration,
            seconds_window,
            import_window,
        }
    }
}

fn channel_index(value: &Value) -> Option<u16> {
    u16::try_from(value.as_u64()?).ok()
}

#[derive(Debug, Default)]
struct ArchivedChannels {
    // Ordered pairs of (WAV column, physical configuration channel).
    configured: Vec<(u16, u16)>,
    first_chart: Option<u16>,
}

fn archived_channels(mapping: &Value, count: u16) -> Option<ArchivedChannels> {
    let mut physical = HashSet::new();
    match mapping["schema"].as_str()? {
        "audio-channel-map/v1" => {
            let order = mapping["channel_order"].as_array()?;
            if order.len() != usize::from(count) {
                return None;
            }
            let configured = (0..count)
                .zip(order)
                .map(|(column, index)| {
                    let index = channel_index(index).filter(|&index| physical.insert(index))?;
                    Some((column, index))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(ArchivedChannels {
                configured,
                first_chart: None,
            })
        }
        "audio-import-map/v2" => {
            if channel_index(&mapping["source_channel_count"]) != Some(count) {
                return None;
            }
            let assignments = mapping["assignments"].as_array()?;
            if assignments.len() > usize::from(count) {
                return None;
            }
            let mut columns = HashSet::new();
            let mut channels = ArchivedChannels::default();
            for assignment in assignments {
                let column = channel_index(&assignment["wav_channel_index"])
                    .filter(|&column| column < count && columns.insert(column))?;
                match assignment["mode"].as_str()? {
                    "config" => {
                        let index = channel_index(&assignment["channel_index"])
                            .filter(|&index| physical.insert(index))?;
                        channels.configured.push((column, index));
                    }
                    "chart" => {
                        channels.first_chart = Some(
                            channels
                                .first_chart
                                .map_or(column, |first| first.min(column)),
                        )
                    }
                    "ignore" => {}
                    _ => return None,
                }
            }
            channels
                .configured
                .sort_unstable_by_key(|&(column, _)| column);
            Some(channels)
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChannelMode {
    PrimaryAcoustic,
    ExplicitChannel(u8),
    OriginalConfig,
}

#[derive(Debug)]
pub(crate) struct ArchiveChannelPlan {
    pub(crate) used_channel_display: String,
    wav_columns: Vec<u16>,
    source_channels: Vec<u16>,
    window: Range<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SkipReason(pub(crate) String);

#[derive(Debug)]
pub(crate) struct PreparedArchiveSpecimen {
    pub(crate) path: PathBuf,
    pub(crate) sample_rate_hz: u32,
    pub(crate) channel_count: u16,
    pub(crate) source_channels: Vec<u16>,
    pub(crate) cropped_frames: u64,
    pub(crate) cropped_duration_ms: f64,
    pub(crate) original_window_start_frame: u64,
    pub(crate) original_window_end_frame_exclusive: u64,
    pub(crate) pcm16_sha256: String,
}

#[derive(Debug)]
pub(crate) struct ArchiveAiDecision {
    pub(crate) judgment: ArchiveJudgment,
    pub(crate) effective_threshold: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RowStatus {
    Pending,
    Ok,
    Skipped,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiffKind {
    Same,
    OkToNg,
    NgToOk,
    UnjudgedToDecided,
    Skipped,
    Failed,
    Cancelled,
    Pending,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ArchiveAiRow {
    pub(crate) sequence: usize,
    pub(crate) run_id: String,
    pub(crate) accepted_at: String,
    pub(crate) sn: String,
    pub(crate) model: String,
    pub(crate) used_channel_display: String,
    pub(crate) original_judgment: Option<ArchiveJudgment>,
    pub(crate) original_ai_score: Option<f64>,
    pub(crate) status: RowStatus,
    pub(crate) effective_threshold: Option<f64>,
    pub(crate) new_score: Option<f64>,
    pub(crate) new_judgment: Option<ArchiveJudgment>,
    pub(crate) new_label: Option<String>,
    pub(crate) diff_kind: DiffKind,
    pub(crate) duration_ms: u64,
    pub(crate) note: String,
}

pub(crate) struct ComparisonReport<'a> {
    pub(crate) model_name: &'a str,
    pub(crate) rows: &'a [ArchiveAiRow],
}

pub(crate) struct ProtectedExportPaths<'a> {
    pub(crate) run_db: &'a Path,
    pub(crate) config_db: &'a Path,
    pub(crate) source_wavs: &'a [PathBuf],
}

// Count the actual encoded bytes, including escaping, without constructing a
// second copy of the catalog or serializing any non-whitelisted fields.
struct CatalogBudget(usize);

impl Write for CatalogBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("AI 工具链查询结果过大（上限 4 MiB）"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn list_archive_ai_toolchains(
    config_db: &Path,
) -> Result<Vec<ArchiveAiToolchainSummary>> {
    let db = crate::database::open_configuration(config_db, true).map_err(db_error)?;
    let mut statement = db.prepare("SELECT toolchain_id, display_name, version, execution_mode,
        default_timeout_ms, enabled, params_json FROM main.ai_toolchain_table ORDER BY toolchain_id")
        .map_err(db_error)?;
    let mut rows = statement.query([]).map_err(db_error)?;
    let mut budget = CatalogBudget(MAX_CATALOG_RESPONSE_BYTES - br#"{"toolchains":[]}"#.len());
    let mut catalog = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        let execution_mode = match row.get_ref(3).map_err(db_error)?.as_str() {
            Ok("resident_process") => ExecutionMode::Resident,
            Ok("oneshot_process") => ExecutionMode::Oneshot,
            _ => return Err(db_error("AI 工具链执行方式无效")),
        };
        let enabled = match row.get::<_, i64>(5).map_err(db_error)? {
            0 => false,
            1 => true,
            _ => return Err(db_error("AI 工具链启用状态无效")),
        };
        let default_threshold = row
            .get_ref(6)
            .map_err(db_error)?
            .as_str()
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .and_then(|params| params["decision_threshold"].as_f64())
            .filter(|&value| is_probability(value));
        let item = ArchiveAiToolchainSummary {
            toolchain_id: row.get(0).map_err(db_error)?,
            display_name: row.get(1).map_err(db_error)?,
            version: row.get(2).map_err(db_error)?,
            execution_mode,
            default_timeout_ms: row.get(4).map_err(db_error)?,
            enabled,
            default_threshold,
        };
        if !catalog.is_empty() {
            budget.write_all(b",").map_err(db_error)?;
        }
        serde_json::to_writer(&mut budget, &item).map_err(db_error)?;
        catalog.push(item);
    }
    Ok(catalog)
}

pub(crate) fn validate_archive_run_ids(run_ids: &[String]) -> Result<()> {
    if !(1..=10_000).contains(&run_ids.len()) {
        return Err(invalid("请选择 1 到 10,000 条运行记录"));
    }
    let mut seen = HashSet::with_capacity(run_ids.len());
    if run_ids
        .iter()
        .any(|id| !develop_run_id(id) || !seen.insert(id))
    {
        return Err(invalid("运行编号无效或重复"));
    }
    Ok(())
}

pub(crate) fn load_archive_run_snapshots(
    run_db: &Path,
    run_ids: &[String],
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<ArchiveRunSnapshot>> {
    validate_archive_run_ids(run_ids)?;
    check_cancelled(cancelled)?;
    let conn = Connection::open_with_flags(
        run_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(db_error)?;
    conn.busy_timeout(Duration::from_millis(50))
        .map_err(db_error)?;
    let snapshot = conn.unchecked_transaction().map_err(db_error)?;
    schema_version(&snapshot)?;
    let mut output = run_ids
        .iter()
        .enumerate()
        .map(|(index, id)| ArchiveRunSnapshot {
            sequence: index + 1,
            run_id: id.clone(),
            load_error: Some("运行记录不存在或已删除".into()),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    for (chunk, output_chunk) in run_ids
        .chunks(SQLITE_CHUNK)
        .zip(output.chunks_mut(SQLITE_CHUNK))
    {
        check_cancelled(cancelled)?;
        let positions: HashMap<_, _> = chunk.iter().map(String::as_str).zip(0..).collect();
        let ids = (1..=chunk.len())
            .map(|n| format!("?{n}"))
            .collect::<Vec<_>>()
            .join(",");
        // Rank narrow attempt keys first, so old result payloads are never materialized.
        let sql = format!(
            "WITH ranked AS (
            SELECT run_id, attempt_id, row_number() OVER (
                PARTITION BY run_id ORDER BY terminal_at DESC, attempt_id DESC) AS rank
            FROM main.analysis_attempt WHERE state='SUCCEEDED' AND run_id COLLATE BINARY IN ({ids})
        )
        SELECT r.run_id, r.ingress_kind, r.accepted_at, r.state, r.judgment,
            CASE WHEN length(CAST(r.config_snapshot_json AS BLOB)) <= {MAX_SNAPSHOT_BYTES}
                THEN r.config_snapshot_json END AS config_json,
            CASE WHEN length(CAST(r.hardware_snapshot_json AS BLOB)) <= {MAX_SNAPSHOT_BYTES}
                THEN r.hardware_snapshot_json END AS hardware_json,
            a.audio_id, a.source_kind, a.final_path, a.container_format, a.sample_rate_hz,
            a.channel_count, a.frame_count, a.duration_ms, a.byte_size,
            t.attempt_id, t.judgment AS attempt_judgment,
            CASE WHEN length(CAST(t.result_payload_json AS BLOB)) <= {MAX_RESULT_READ_BYTES}
                THEN t.result_payload_json END AS result_json
        FROM main.run r
        LEFT JOIN main.audio a ON a.run_id=r.run_id
        LEFT JOIN ranked ON ranked.run_id=r.run_id AND ranked.rank=1
        LEFT JOIN main.analysis_attempt t ON t.attempt_id=ranked.attempt_id
        WHERE r.run_id COLLATE BINARY IN ({ids})"
        );
        let mut statement = snapshot.prepare(&sql).map_err(db_error)?;
        let mut rows = statement.query(params_from_iter(chunk)).map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let id: String = row.get(0).map_err(db_error)?;
            let run = &mut output_chunk[positions[id.as_str()]];
            run.load_error = None;
            if let Err((code, detail)) = read_archive_row(run_db, row, run, cancelled) {
                if code == "ARCHIVE_AI_CANCELLED" {
                    return Err((code, detail));
                }
                run.load_error
                    .get_or_insert_with(|| detail.chars().take(500).collect());
            }
        }
    }
    check_cancelled(cancelled)?;
    snapshot.commit().map_err(db_error)?;
    Ok(output)
}

fn read_archive_row(
    run_db: &Path,
    row: &Row<'_>,
    run: &mut ArchiveRunSnapshot,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    run.source_wav = row
        .get::<_, Option<String>>("final_path")
        .map_err(bad_record)?
        .map(PathBuf::from);
    run.ingress_kind = row.get("ingress_kind").map_err(bad_record)?;
    run.accepted_at = row.get("accepted_at").map_err(bad_record)?;
    run.state = row.get("state").map_err(bad_record)?;
    run.original_judgment = match row
        .get::<_, Option<String>>("judgment")
        .map_err(bad_record)?
        .as_deref()
    {
        Some("PASS") => Some(ArchiveJudgment::Pass),
        Some("FAIL") => Some(ArchiveJudgment::Fail),
        None => None,
        _ => return Err(bad_record("原存档判定无效")),
    };
    let config: Option<String> = row.get("config_json").map_err(bad_record)?;
    let hardware: Option<String> = row.get("hardware_json").map_err(bad_record)?;
    // Missing or malformed optional frozen metadata uses the specified channel/window fallback.
    let frozen_json = |text: Option<String>| {
        text.and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null)
    };
    let config = frozen_json(config);
    let hardware = frozen_json(hardware);
    let identity = |keys: [&str; 2]| {
        keys.into_iter()
            .filter_map(|key| config["workorder"][key].as_str())
            .map(str::trim)
            .find(|value| !value.is_empty())
            .unwrap_or_default()
            .to_owned()
    };
    run.sn = identity(["sn", "sn_code"]);
    run.model = identity(["model", "product_model"]);
    match read_archive_audio(row, run.source_wav.as_deref()) {
        Ok(audio) => {
            run.frozen = FrozenArchiveInputs::read(&config, &hardware, audio.channel_count);
            run.audio = Some(audio);
        }
        Err((_, detail)) => run.load_error = Some(detail),
    }
    run.original_ai_score = original_ai_score(run_db, row, cancelled)?;
    Ok(())
}

fn read_archive_audio(row: &Row<'_>, path: Option<&Path>) -> Result<ArchiveAudio> {
    let path = path.ok_or_else(|| bad_record("没有已登记的原录音"))?;
    let audio = ArchiveAudio {
        audio_id: row.get("audio_id").map_err(bad_record)?,
        source_kind: row.get("source_kind").map_err(bad_record)?,
        final_path: path.to_owned(),
        container_format: row.get("container_format").map_err(bad_record)?,
        sample_rate_hz: row.get("sample_rate_hz").map_err(bad_record)?,
        channel_count: row.get("channel_count").map_err(bad_record)?,
        frame_count: row.get("frame_count").map_err(bad_record)?,
        duration_ms: row.get("duration_ms").map_err(bad_record)?,
        byte_size: row.get("byte_size").map_err(bad_record)?,
    };
    if safe_file_leaf(path).is_none()
        || !matches!(
            audio.container_format.as_str(),
            "WAV_PCM" | "WAV_IEEE_FLOAT"
        )
        || audio.sample_rate_hz == 0
        || audio.channel_count == 0
        || audio.frame_count == 0
        || audio.duration_ms == 0
        || audio.byte_size == 0
    {
        return Err(bad_record("原录音登记信息无效"));
    }
    Ok(audio)
}

fn original_ai_score(
    run_db: &Path,
    row: &Row<'_>,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<f64>> {
    let Some(attempt_id): Option<String> = row.get("attempt_id").map_err(bad_record)? else {
        return Ok(None);
    };
    check_cancelled(cancelled)?;
    let payload = row
        .get::<_, Option<String>>("result_json")
        .map_err(bad_record)?
        .ok_or_else(|| bad_record("已保存分析结果缺失或过大"))?;
    let mut root: Value = serde_json::from_str(&payload).map_err(bad_record)?;
    let result = if root["schema"].as_str() == Some("analysis-result-artifact/v1") {
        let judgment: Option<String> = row.get("attempt_judgment").map_err(bad_record)?;
        let expected = judgment
            .as_deref()
            .or_else(|| root["judgment"].as_str())
            .unwrap_or("");
        let verified = read_saved_result::<Value>(
            run_db,
            &payload,
            &attempt_id,
            expected,
            MAX_RESULT_READ_BYTES,
            cancelled,
        );
        check_cancelled(cancelled)?;
        verified?.result
    } else {
        root.as_object_mut()
            .and_then(|object| object.remove("result"))
            .unwrap_or(Value::Null)
    };
    if !result.is_object() {
        return Err(bad_record("已保存分析结果结构无效"));
    }
    // A modern review snapshot is authoritative, including a non-success outcome.
    let score = match result["review"].get("ai_result") {
        Some(ai) if ai["status"].as_str() == Some("success") => ai["score"].as_f64(),
        Some(_) => None,
        None => result["ai_score"].as_f64(),
    };
    Ok(score.filter(|score| score.is_finite()))
}

pub(crate) fn resolve_archive_channel_plan(
    run: &ArchiveRunSnapshot,
    mode: ChannelMode,
) -> std::result::Result<ArchiveChannelPlan, SkipReason> {
    if let Some(reason) = &run.load_error {
        return Err(SkipReason(reason.clone()));
    }
    let audio = run
        .audio
        .as_ref()
        .ok_or_else(|| SkipReason("没有已登记的原录音".into()))?;
    let frozen = &run.frozen;
    let display = |physical| format!("CH{}", u32::from(physical) + 1);
    let configured = &frozen.channels.configured;
    let (channels, used_channel_display) = match mode {
        ChannelMode::PrimaryAcoustic => {
            if let Some(&(column, physical)) = configured.iter().find(|(_, physical)| {
                run.ingress_kind != "CAPTURED" || !frozen.vibration.contains(physical)
            }) {
                (
                    vec![(column, physical)],
                    format!("{} (主声学)", display(physical)),
                )
            } else if let Some(column) = frozen.channels.first_chart {
                // A chart-only lane has no physical channel; its source index is the WAV column.
                (
                    vec![(column, column)],
                    format!("WAV通道 {} (主声学)", u32::from(column) + 1),
                )
            } else {
                return Err(SkipReason("原记录没有可用的声学通道".into()));
            }
        }
        ChannelMode::ExplicitChannel(ch @ 1..=8) => {
            let &pair = configured
                .iter()
                .find(|&&(_, physical)| physical == u16::from(ch - 1))
                .ok_or_else(|| SkipReason(format!("原记录未包含物理通道 CH{ch}")))?;
            (vec![pair], format!("CH{ch}"))
        }
        ChannelMode::ExplicitChannel(_) => {
            return Err(SkipReason("物理通道须为 CH1 到 CH8".into()))
        }
        ChannelMode::OriginalConfig if configured.is_empty() => {
            (vec![(0, 0)], "CH1 (默认回退)".into())
        }
        ChannelMode::OriginalConfig => {
            let labels = configured
                .iter()
                .map(|&(_, physical)| display(physical))
                .collect::<Vec<_>>();
            (configured.clone(), labels.join(" / "))
        }
    };
    let (wav_columns, source_channels) = channels.into_iter().unzip();
    let valid_window =
        |range: &Range<u64>| range.start < range.end && range.end <= audio.frame_count;
    let window = frozen
        .import_window
        .clone()
        .filter(valid_window)
        .or_else(|| {
            let seconds = frozen.seconds_window.as_ref()?;
            let to_frame = |seconds: f64| {
                seconds_to_frame(seconds.max(0.0), audio.sample_rate_hz).min(audio.frame_count)
            };
            Some(to_frame(seconds.start)..to_frame(seconds.end)).filter(valid_window)
        })
        .unwrap_or(0..audio.frame_count);
    Ok(ArchiveChannelPlan {
        used_channel_display,
        wav_columns,
        source_channels,
        window,
    })
}

pub(crate) fn prepare_archive_specimen_wav(
    audio: &ArchiveAudio,
    plan: &ArchiveChannelPlan,
    out_path: &Path,
    cancelled: &impl Fn() -> bool,
) -> Result<PreparedArchiveSpecimen> {
    check_cancelled(cancelled)?;
    let source_leaf =
        safe_file_leaf(&audio.final_path).ok_or_else(|| audio_error("原录音路径无效"))?;
    let source_parent =
        AnchoredDirectory::open(audio.final_path.parent().unwrap()).map_err(audio_error)?;
    let mut source = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(source_parent.resolved_guid_directory().join(source_leaf))
        .map_err(audio_error)?;
    let metadata = source.metadata().map_err(audio_error)?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || metadata.len() != audio.byte_size
    {
        return Err(audio_error("原录音文件不是普通文件或长度与存档不符"));
    }
    let (_, layout) = WavStream::open_raw_layout(&mut source).map_err(audio_error)?;
    let info = layout.info;
    let format_matches = matches!(
        (
            audio.container_format.as_str(),
            info.encoding,
            info.bits_per_sample,
            info.bytes_per_sample
        ),
        ("WAV_PCM", Encoding::Pcm, 16, 2)
            | ("WAV_PCM", Encoding::Pcm, 24, 3)
            | ("WAV_PCM", Encoding::Pcm, 32, 4)
            | ("WAV_IEEE_FLOAT", Encoding::Float, 32, 4)
    );
    if !format_matches
        || info.sample_rate != audio.sample_rate_hz
        || info.channels != audio.channel_count
        || info.frames != audio.frame_count
    {
        return Err(audio_error("WAV 格式或采样信息与存档不符"));
    }
    let window = &plan.window;
    if window.start >= window.end
        || window.end > info.frames
        || plan
            .wav_columns
            .iter()
            .any(|&column| column >= info.channels)
    {
        return Err(audio_error("原录音分析区间或通道超出 WAV 数据范围"));
    }
    let cropped_frames = window.end - window.start;
    let cropped_duration_ms = cropped_frames as f64 * 1000.0 / f64::from(info.sample_rate);
    let spec = WavSpec {
        sample_rate: info.sample_rate,
        channels: plan.wav_columns.len() as u16,
        expected_frames: cropped_frames,
    };
    let header = spec.pcm16_finished_header().map_err(audio_error)?;
    let target_leaf =
        safe_file_leaf(out_path).ok_or_else(|| audio_error("试样 WAV 目标路径无效"))?;
    let target_parent = AnchoredDirectory::open(out_path.parent().unwrap()).map_err(audio_error)?;
    let target_dir = target_parent.resolved_guid_directory();
    let mut staged = tempfile::Builder::new()
        .prefix(".specimen-")
        .suffix(".part")
        .tempfile_in(target_dir)
        .map_err(audio_error)?;
    staged.write_all(&header).map_err(audio_error)?;
    let width = usize::from(info.bytes_per_sample);
    let stride = width * usize::from(info.channels);
    let frames_per_chunk = 4096.min(64 * 1024 / stride);
    let mut raw = vec![0; stride * frames_per_chunk];
    let mut pcm = Vec::with_capacity(frames_per_chunk * usize::from(spec.channels) * 2);
    let mut digest = Sha256::new();
    let mut remaining = cropped_frames;
    source
        .seek(SeekFrom::Start(
            layout.data_start + window.start * stride as u64,
        ))
        .map_err(audio_error)?;
    while remaining > 0 {
        check_cancelled(cancelled)?;
        let n = remaining.min(frames_per_chunk as u64) as usize;
        let data = &mut raw[..n * stride];
        source.read_exact(data).map_err(audio_error)?;
        pcm.clear();
        for frame in data.chunks_exact(stride) {
            for &column in &plan.wav_columns {
                let offset = usize::from(column) * width;
                let sample = pcm16_sample(&frame[offset..offset + width], info.encoding)?;
                pcm.extend_from_slice(&sample.to_le_bytes());
            }
        }
        staged.write_all(&pcm).map_err(audio_error)?;
        digest.update(&pcm);
        remaining -= n as u64;
    }
    staged.as_file().sync_all().map_err(audio_error)?;
    check_cancelled(cancelled)?;
    staged
        .persist_noclobber(target_dir.join(target_leaf))
        .map_err(|err| audio_error(err.error))?;
    Ok(PreparedArchiveSpecimen {
        path: out_path.to_owned(),
        sample_rate_hz: info.sample_rate,
        channel_count: spec.channels,
        source_channels: plan.source_channels.clone(),
        cropped_frames,
        cropped_duration_ms,
        original_window_start_frame: window.start,
        original_window_end_frame_exclusive: window.end,
        pcm16_sha256: format!("{:x}", digest.finalize()),
    })
}

fn pcm16_sample(bytes: &[u8], encoding: Encoding) -> Result<i16> {
    let scaled = match (encoding, bytes) {
        (Encoding::Pcm, &[lo, hi]) => return Ok(i16::from_le_bytes([lo, hi])),
        (Encoding::Pcm, &[a, b, c]) => f64::from(i32::from_le_bytes([0, a, b, c])) / 65536.0,
        (Encoding::Pcm, &[a, b, c, d]) => f64::from(i32::from_le_bytes([a, b, c, d])) / 65536.0,
        (Encoding::Float, &[a, b, c, d]) => f64::from(f32::from_le_bytes([a, b, c, d])) * 32768.0,
        _ => unreachable!("verified WAV sample format"),
    };
    if !scaled.is_finite() {
        return Err(audio_error("WAV 包含非有限音频采样值"));
    }
    Ok(scaled.round().clamp(-32768.0, 32767.0) as i16)
}

pub(crate) fn evaluate_archive_ai_decision(
    score: Option<f64>,
    label: Option<&str>,
    threshold_override: Option<f64>,
    toolchain_default_threshold: Option<f64>,
    response_extra_threshold: Option<f64>,
) -> Result<ArchiveAiDecision> {
    let configured = threshold_override.or(toolchain_default_threshold);
    let effective_threshold = configured.or(response_extra_threshold).unwrap_or(0.5);
    if !is_probability(effective_threshold) {
        return Err(invalid("AI 判定阈值须为 0 到 1 之间的有限数字"));
    }
    let response_error = |message: &str| ("ARCHIVE_AI_INVALID_RESPONSE", message.into());
    let passed = match score {
        Some(score) if is_probability(score) => score >= effective_threshold,
        Some(_) => return Err(response_error("AI 评分须为 0 到 1 之间的有限数字")),
        None if configured.is_some() => {
            return Err(response_error("AI 返回缺少评分，无法按阈值判定"))
        }
        None => {
            let label = label.unwrap_or_default().trim();
            if label.eq_ignore_ascii_case("OK") {
                true
            } else if label.eq_ignore_ascii_case("NG") {
                false
            } else {
                crate::ai_inference::legacy_decision(label, None, effective_threshold)
                    .ok_or_else(|| response_error("AI 返回缺少可用评分或判定标签"))?
            }
        }
    };
    let judgment = if passed {
        ArchiveJudgment::Pass
    } else {
        ArchiveJudgment::Fail
    };
    Ok(ArchiveAiDecision {
        judgment,
        effective_threshold,
    })
}

pub(crate) fn classify_diff(
    status: RowStatus,
    original: Option<ArchiveJudgment>,
    new: Option<ArchiveJudgment>,
) -> DiffKind {
    use ArchiveJudgment::{Fail, Pass};
    match status {
        RowStatus::Pending => DiffKind::Pending,
        RowStatus::Skipped => DiffKind::Skipped,
        RowStatus::Failed => DiffKind::Failed,
        RowStatus::Cancelled => DiffKind::Cancelled,
        RowStatus::Ok => match (original, new.expect("successful row has a judgment")) {
            (Some(Pass), Fail) => DiffKind::OkToNg,
            (Some(Fail), Pass) => DiffKind::NgToOk,
            (None, _) => DiffKind::UnjudgedToDecided,
            _ => DiffKind::Same,
        },
    }
}

fn is_probability(value: f64) -> bool {
    (0.0..=1.0).contains(&value)
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        Err(("ARCHIVE_AI_CANCELLED", "操作已取消".into()))
    } else {
        Ok(())
    }
}

fn db_error(error: impl Display) -> Error {
    ("DATABASE_ERROR", format!("无法读取档案 AI 数据：{error}"))
}

fn bad_record(error: impl Display) -> Error {
    (
        "ARCHIVE_AI_INVALID_RECORD",
        format!("档案记录不可用：{error}"),
    )
}

fn audio_error(error: impl Display) -> Error {
    (
        "ARCHIVE_AI_AUDIO_UNAVAILABLE",
        format!("无法准备档案录音试样：{error}"),
    )
}

fn invalid(message: &str) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

const COMPARISON_HEADERS: [&str; 16] = [
    "序号",
    "运行编号",
    "接收时间",
    "SN",
    "产品型号",
    "使用通道",
    "原存档判定",
    "原AI评分",
    "新AI模型",
    "本次阈值",
    "新AI评分",
    "新AI判定",
    "新AI标签",
    "对比变化",
    "状态",
    "说明",
];

#[derive(Clone, Copy)]
enum ReportCell<'a> {
    Text(&'a str),
    Count(usize),
    Number(Option<f64>),
}

fn comparison_fields<'a>(row: &'a ArchiveAiRow, model_name: &'a str) -> [ReportCell<'a>; 16] {
    use ReportCell::{Count, Number, Text};
    let judgment = |judgment| match judgment {
        Some(ArchiveJudgment::Pass) => "OK",
        Some(ArchiveJudgment::Fail) => "NG",
        None => "",
    };
    let status = match row.status {
        RowStatus::Pending => "待执行",
        RowStatus::Ok => "已完成",
        RowStatus::Skipped => "跳过",
        RowStatus::Failed => "失败",
        RowStatus::Cancelled => "已取消",
    };
    let diff = match row.diff_kind {
        DiffKind::Same => "判定一致",
        DiffKind::OkToNg => "原 OK → 新 NG",
        DiffKind::NgToOk => "原 NG → 新 OK",
        DiffKind::UnjudgedToDecided if row.new_judgment == Some(ArchiveJudgment::Pass) => {
            "原未判定 → 新 OK"
        }
        DiffKind::UnjudgedToDecided => "原未判定 → 新 NG",
        _ => status,
    };
    [
        Count(row.sequence),
        Text(&row.run_id),
        Text(&row.accepted_at),
        Text(&row.sn),
        Text(&row.model),
        Text(&row.used_channel_display),
        Text(judgment(row.original_judgment)),
        Number(row.original_ai_score),
        Text(model_name),
        Number(row.effective_threshold),
        Number(row.new_score),
        Text(judgment(row.new_judgment)),
        Text(row.new_label.as_deref().unwrap_or_default()),
        Text(diff),
        Text(status),
        Text(&row.note),
    ]
}

pub(crate) fn write_comparison_csv_atomic(
    target: &Path,
    report: &ComparisonReport<'_>,
    protected: &ProtectedExportPaths<'_>,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    write_export_atomic(target, "csv", protected, cancelled, |file| {
        let mut output = BufWriter::new(file);
        write!(output, "\u{feff}{}\r\n", COMPARISON_HEADERS.join(",")).map_err(export_io)?;
        for row in report.rows {
            check_cancelled(cancelled)?;
            for (index, cell) in comparison_fields(row, report.model_name)
                .into_iter()
                .enumerate()
            {
                if index != 0 {
                    output.write_all(b",").map_err(export_io)?;
                }
                match cell {
                    ReportCell::Text(text) => {
                        output.write_all(crate::csv_text::quoted_field(text).as_bytes())
                    }
                    ReportCell::Count(count) => write!(output, "{count}"),
                    ReportCell::Number(Some(number)) => write!(output, "{number}"),
                    ReportCell::Number(None) => Ok(()),
                }
                .map_err(export_io)?;
            }
            output.write_all(b"\r\n").map_err(export_io)?;
        }
        output.flush().map_err(export_io)
    })
}

pub(crate) fn write_comparison_xlsx_atomic(
    target: &Path,
    report: &ComparisonReport<'_>,
    protected: &ProtectedExportPaths<'_>,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    write_export_atomic(target, "xlsx", protected, cancelled, |file| {
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let mut zip = ZipWriter::new(&mut *file);
        for (name, xml) in WORKBOOK_PARTS {
            check_cancelled(cancelled)?;
            zip.start_file(name, options).map_err(export_io)?;
            zip.write_all(xml.as_bytes()).map_err(export_io)?;
        }
        zip.start_file(DETAIL_PART, options).map_err(export_io)?;
        zip.write_all(SHEET_START.as_bytes()).map_err(export_io)?;
        zip.write_all(br#"<sheetViews><sheetView workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/></sheetView></sheetViews><cols>"#).map_err(export_io)?;
        for (index, width) in [
            8, 30, 26, 20, 20, 18, 14, 12, 24, 12, 12, 12, 20, 22, 12, 36,
        ]
        .into_iter()
        .enumerate()
        {
            let col = index + 1;
            write!(
                zip,
                r#"<col min="{col}" max="{col}" width="{width}" customWidth="1"/>"#
            )
            .map_err(export_io)?;
        }
        zip.write_all(b"</cols><sheetData>").map_err(export_io)?;
        let mut xml = String::new();
        write_sheet_row(
            &mut zip,
            &mut xml,
            1,
            &COMPARISON_HEADERS.map(ReportCell::Text),
            |_| 1,
        )?;
        for (index, row) in report.rows.iter().enumerate() {
            check_cancelled(cancelled)?;
            let fields = comparison_fields(row, report.model_name);
            write_sheet_row(&mut zip, &mut xml, index + 2, &fields, |col| match col {
                6 => judgment_fill(row.original_judgment),
                11 => judgment_fill(row.new_judgment),
                13 => match row.diff_kind {
                    DiffKind::OkToNg => 3,
                    DiffKind::NgToOk => 2,
                    DiffKind::UnjudgedToDecided => 4,
                    _ => 0,
                },
                14 if row.status == RowStatus::Failed => 3,
                14 if matches!(row.status, RowStatus::Skipped | RowStatus::Cancelled) => 4,
                _ => 0,
            })?;
        }
        let detail_end = format!(
            r#"</sheetData><autoFilter ref="A1:P{}"/></worksheet>"#,
            report.rows.len() + 1
        );
        zip.write_all(detail_end.as_bytes()).map_err(export_io)?;

        zip.start_file(SUMMARY_PART, options).map_err(export_io)?;
        zip.write_all(SHEET_START.as_bytes()).map_err(export_io)?;
        zip.write_all(br#"<cols><col min="1" max="1" width="25" customWidth="1"/><col min="2" max="2" width="38" customWidth="1"/></cols><sheetData>"#).map_err(export_io)?;
        write_sheet_row(
            &mut zip,
            &mut xml,
            1,
            &[ReportCell::Text("项目"), ReportCell::Text("值")],
            |_| 1,
        )?;
        for (index, (key, value)) in comparison_summary(report, cancelled)?
            .into_iter()
            .enumerate()
        {
            write_sheet_row(
                &mut zip,
                &mut xml,
                index + 2,
                &[ReportCell::Text(key), value],
                |_| 0,
            )?;
        }
        zip.write_all(SUMMARY_END.as_bytes()).map_err(export_io)?;
        zip.finish().map_err(export_io)?;
        validate_workbook(file, &detail_end, cancelled)
    })
}

fn comparison_summary<'a>(
    report: &ComparisonReport<'a>,
    cancelled: &impl Fn() -> bool,
) -> Result<[(&'static str, ReportCell<'a>); 8]> {
    use ReportCell::{Count, Number, Text};
    let (mut ok, mut ng, mut ok_to_ng, mut ng_to_ok, mut errors) = (0, 0, 0, 0, 0);
    let mut threshold = None;
    let mut varies = false;
    for row in report.rows {
        check_cancelled(cancelled)?;
        ok += usize::from(row.new_judgment == Some(ArchiveJudgment::Pass));
        ng += usize::from(row.new_judgment == Some(ArchiveJudgment::Fail));
        ok_to_ng += usize::from(row.diff_kind == DiffKind::OkToNg);
        ng_to_ok += usize::from(row.diff_kind == DiffKind::NgToOk);
        errors += usize::from(matches!(
            row.status,
            RowStatus::Skipped | RowStatus::Failed | RowStatus::Cancelled
        ));
        if let Some(value) = row.effective_threshold {
            varies |= *threshold.get_or_insert(value) != value;
        }
    }
    Ok([
        ("推理模型", Text(report.model_name)),
        (
            "本次阈值",
            if varies {
                Text("按模型返回（每条独立）")
            } else {
                Number(threshold)
            },
        ),
        ("参与运行总数", Count(report.rows.len())),
        ("新模型判 OK", Count(ok)),
        ("新模型判 NG", Count(ng)),
        ("原 OK → 新 NG", Count(ok_to_ng)),
        ("原 NG → 新 OK", Count(ng_to_ok)),
        ("跳过 / 失败", Count(errors)),
    ])
}

fn judgment_fill(judgment: Option<ArchiveJudgment>) -> u8 {
    match judgment {
        Some(ArchiveJudgment::Pass) => 2,
        Some(ArchiveJudgment::Fail) => 3,
        None => 0,
    }
}

fn write_sheet_row(
    output: &mut impl Write,
    xml: &mut String,
    row: usize,
    cells: &[ReportCell<'_>],
    style: impl Fn(usize) -> u8,
) -> Result<()> {
    xml.clear();
    write!(xml, r#"<row r="{row}">"#).unwrap();
    for (index, &cell) in cells.iter().enumerate() {
        if matches!(cell, ReportCell::Number(None)) {
            continue;
        }
        let col = char::from(b'A' + index as u8);
        write!(xml, r#"<c r="{col}{row}""#).unwrap();
        let style = style(index);
        if style != 0 {
            write!(xml, r#" s="{style}""#).unwrap();
        }
        match cell {
            ReportCell::Text(text) => {
                xml.push_str(r#" t="inlineStr"><is><t xml:space="preserve">"#);
                for c in text.chars() {
                    match c {
                        '&' => xml.push_str("&amp;"),
                        '<' => xml.push_str("&lt;"),
                        '>' => xml.push_str("&gt;"),
                        '\r' => xml.push_str("&#13;"),
                        '\t' | '\n' | '\u{20}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}' => {
                            xml.push(c)
                        }
                        _ => xml.push('\u{fffd}'),
                    }
                }
                xml.push_str("</t></is></c>");
            }
            ReportCell::Count(value) => write!(xml, "><v>{value}</v></c>").unwrap(),
            ReportCell::Number(Some(value)) => write!(xml, "><v>{value}</v></c>").unwrap(),
            ReportCell::Number(None) => unreachable!(),
        }
    }
    xml.push_str("</row>");
    output.write_all(xml.as_bytes()).map_err(export_io)
}

const DETAIL_PART: &str = "xl/worksheets/sheet1.xml";
const SUMMARY_PART: &str = "xl/worksheets/sheet2.xml";
const SHEET_START: &str =
    r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#;
const SUMMARY_END: &str = "</sheetData></worksheet>";
const WORKBOOK_PARTS: [(&str, &str); 5] = [
    (
        "[Content_Types].xml",
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>"#,
    ),
    (
        "_rels/.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
    ),
    (
        "xl/workbook.xml",
        r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <bookViews><workbookView/></bookViews><sheets>
    <sheet name="对比明细" sheetId="1" r:id="rId1"/>
    <sheet name="汇总统计" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#,
    ),
    (
        "xl/_rels/workbook.xml.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#,
    ),
    (
        "xl/styles.xml",
        r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="2"><font><sz val="11"/><name val="Calibri"/></font><font><b/><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="5">
    <fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFC6EFCE"/><bgColor indexed="64"/></patternFill></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFFFC7CE"/><bgColor indexed="64"/></patternFill></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFFFEB9C"/><bgColor indexed="64"/></patternFill></fill>
  </fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="5">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="0" fontId="1" fillId="0" borderId="0" xfId="0" applyFont="1"/>
    <xf numFmtId="0" fontId="0" fillId="2" borderId="0" xfId="0" applyFill="1"/>
    <xf numFmtId="0" fontId="0" fillId="3" borderId="0" xfId="0" applyFill="1"/>
    <xf numFmtId="0" fontId="0" fillId="4" borderId="0" xfId="0" applyFill="1"/>
  </cellXfs>
  <cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles>
</styleSheet>"#,
    ),
];

fn validate_workbook(
    file: &mut File,
    detail_end: &str,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    let mut archive = ZipArchive::new(file).map_err(export_io)?;
    let invalid_workbook = || export_io("Excel 工作簿校验失败");
    if archive.len() != WORKBOOK_PARTS.len() + 2 {
        return Err(invalid_workbook());
    }
    for (part, expected) in WORKBOOK_PARTS {
        check_cancelled(cancelled)?;
        let mut entry = archive.by_name(part).map_err(export_io)?;
        if entry.size() != expected.len() as u64 {
            return Err(invalid_workbook());
        }
        let mut data = Vec::with_capacity(expected.len());
        entry.read_to_end(&mut data).map_err(export_io)?;
        if data != expected.as_bytes() {
            return Err(invalid_workbook());
        }
    }
    // Read the complete sheet entries for CRC validation without retaining a second workbook.
    let mut buffer = [0u8; 64 * 1024];
    for (part, end) in [(DETAIL_PART, detail_end), (SUMMARY_PART, SUMMARY_END)] {
        let mut entry = archive.by_name(part).map_err(export_io)?;
        let mut remaining = entry
            .size()
            .checked_sub((SHEET_START.len() + end.len()) as u64)
            .ok_or_else(invalid_workbook)?;
        entry
            .read_exact(&mut buffer[..SHEET_START.len()])
            .map_err(export_io)?;
        if buffer[..SHEET_START.len()] != *SHEET_START.as_bytes() {
            return Err(invalid_workbook());
        }
        while remaining > 0 {
            check_cancelled(cancelled)?;
            let count = remaining.min(buffer.len() as u64) as usize;
            entry.read_exact(&mut buffer[..count]).map_err(export_io)?;
            remaining -= count as u64;
        }
        entry
            .read_exact(&mut buffer[..end.len()])
            .map_err(export_io)?;
        if buffer[..end.len()] != *end.as_bytes()
            || entry.read(&mut buffer[..1]).map_err(export_io)? != 0
        {
            return Err(invalid_workbook());
        }
    }
    Ok(())
}

fn write_export_atomic(
    target: &Path,
    extension: &str,
    protected: &ProtectedExportPaths<'_>,
    cancelled: &impl Fn() -> bool,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let leaf =
        safe_file_leaf(target).ok_or_else(|| invalid("导出需要绝对路径和有效的 Windows 文件名"))?;
    let parent = LockedExportDirectory::open(target.parent().unwrap())?;
    let run_parent = protected
        .run_db
        .parent()
        .ok_or_else(|| export_io("运行库缺少父目录"))?;
    let run_root = AnchoredDirectory::open(run_parent).map_err(export_io)?;
    let output_dir = parent.anchor.resolved_guid_directory();
    if output_dir.starts_with(run_root.resolved_guid_directory()) {
        return Err(export_conflict("导出目标不能位于原运行存档目录内"));
    }
    let destination = output_dir.join(leaf);
    check_export_aliases(target, &destination, protected, cancelled)?;
    if !target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
    {
        return Err(invalid(&format!("导出需要 .{extension} 文件名")));
    }
    let mut staged = StagedReport::create(output_dir).map_err(export_io)?;
    write(&mut staged.file)?;
    staged.file.sync_all().map_err(export_io)?;
    // Recheck a preexisting/replaced leaf under the same write-denying pin.
    check_cancelled(cancelled)?;
    check_export_aliases(target, &destination, protected, cancelled)?;
    staged.publish(parent, leaf)
}

struct LockedExportDirectory {
    anchor: AnchoredDirectory,
    write_pin: File,
}

impl LockedExportDirectory {
    fn open(path: &Path) -> Result<Self> {
        let anchor = AnchoredDirectory::open(path).map_err(|error| match error.kind {
            AnchorErrorKind::InvalidPath | AnchorErrorKind::DirectoryChanged => {
                export_conflict(error)
            }
            _ => export_io(error),
        })?;
        // The ancestor anchors deny deletion, but do not stop an empty leaf
        // directory from being converted to a junction in place.
        let write_pin = verified_directory_handle(&anchor, FILE_SHARE_READ)?;
        Ok(Self { anchor, write_pin })
    }
}

fn verified_directory_handle(anchor: &AnchoredDirectory, share_mode: u32) -> Result<File> {
    let directory = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
        .share_mode(share_mode)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(anchor.resolved_guid_directory())
        .map_err(export_io)?;
    let meta = directory.metadata().map_err(export_io)?;
    let expected = anchor.identity();
    if !meta.is_dir()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || file_identity(&directory).map_err(export_io)?
            != (expected.volume_serial(), *expected.file_id())
    {
        return Err(export_conflict("导出目录已更改或为重解析点"));
    }
    Ok(directory)
}

fn safe_file_leaf(path: &Path) -> Option<&str> {
    let leaf = path.to_str()?.rsplit(['/', '\\']).next()?;
    if !path.is_absolute()
        || path.file_name()?.to_str()? != leaf
        || leaf.encode_utf16().count() > 255
        || leaf.ends_with([' ', '.'])
        || leaf
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
    {
        return None;
    }
    let stem = leaf.split('.').next()?.trim_end().to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        }));
    (!reserved).then_some(leaf)
}

fn check_export_aliases(
    logical: &Path,
    physical: &Path,
    protected: &ProtectedExportPaths<'_>,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    let target_id = export_target_identity(physical)?;
    let sidecar = |suffix| {
        let mut name = protected.run_db.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let (wal, shm) = (sidecar("-wal"), sidecar("-shm"));
    let candidate_paths = [protected.run_db, &wal, &shm, protected.config_db]
        .into_iter()
        .chain(protected.source_wavs.iter().map(PathBuf::as_path));
    for candidate in candidate_paths.filter(|path| path.is_absolute()) {
        check_cancelled(cancelled)?;
        let name = candidate.as_os_str();
        if logical.as_os_str().eq_ignore_ascii_case(name)
            || physical.as_os_str().eq_ignore_ascii_case(name)
        {
            return Err(export_conflict("导出目标不能覆盖数据库或原录音文件"));
        }
        if let Some(target_id) = target_id {
            if let Some(file) = open_attributes(candidate, 0).map_err(export_io)? {
                if target_id == file_identity(&file).map_err(export_io)? {
                    return Err(export_conflict("导出目标与数据库或原录音文件指向同一文件"));
                }
            }
        }
    }
    // A replacement while checking source identities invalidates the check,
    // including a leaf created in place of a previously absent destination.
    if export_target_identity(physical)? != target_id {
        return Err(export_conflict("导出目标在校验期间已更改"));
    }
    Ok(())
}

fn export_target_identity(path: &Path) -> Result<Option<(u64, [u8; 16])>> {
    let Some(file) = open_attributes(path, FILE_FLAG_OPEN_REPARSE_POINT).map_err(export_io)? else {
        return Ok(None);
    };
    let metadata = file.metadata().map_err(export_io)?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(export_conflict("导出目标指向目录或重解析点"));
    }
    file_identity(&file).map(Some).map_err(export_io)
}

fn open_attributes(path: &Path, flags: u32) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | flags)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn file_identity(file: &File) -> io::Result<(u64, [u8; 16])> {
    let mut info = FILE_ID_INFO::default();
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

struct StagedReport {
    file: File,
    published: bool,
}

impl StagedReport {
    fn create(directory: &Path) -> io::Result<Self> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
        let path = directory.join(format!(
            ".archive-ai-{:032x}.part",
            u128::from_le_bytes(random)
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        Ok(Self {
            file,
            published: false,
        })
    }

    fn publish(mut self, parent: LockedExportDirectory, leaf: &str) -> Result<()> {
        let name = leaf.encode_utf16().collect::<Vec<_>>();
        let size = std::mem::size_of::<FILE_RENAME_INFORMATION>() + name.len() * 2;
        let mut storage = vec![0u64; size.div_ceil(8)];
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        let mut io_status = IO_STATUS_BLOCK::default();
        let directory =
            verified_directory_handle(&parent.anchor, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
        // Windows needs write sharing for file addition during rename. The
        // held staged file keeps the directory nonempty, and the anchor still
        // denies replacement. Rename relative to the verified directory handle.
        drop(parent.write_pin);
        let status = unsafe {
            (*info).Anonymous.ReplaceIfExists = true;
            (*info).RootDirectory = directory.as_raw_handle();
            (*info).FileNameLength = (name.len() * 2) as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
                name.len(),
            );
            let status = NtSetInformationFile(
                self.file.as_raw_handle(),
                &mut io_status,
                info.cast(),
                size as u32,
                FileRenameInformation,
            );
            if status == 0 {
                io_status.Anonymous.Status
            } else {
                status
            }
        };
        if status != 0 {
            return Err(export_io(io::Error::from_raw_os_error(unsafe {
                RtlNtStatusToDosError(status)
            }
                as i32)));
        }
        self.published = true;
        Ok(())
    }
}

impl Drop for StagedReport {
    fn drop(&mut self) {
        if !self.published {
            let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
            // This handle was opened with DELETE and exclusive write/delete sharing.
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&delete as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&delete) as u32,
                );
            }
        }
    }
}

fn export_io(error: impl Display) -> Error {
    ("EXPORT_IO_FAILED", format!("无法写入对比报告：{error}"))
}

fn export_conflict(reason: impl Display) -> Error {
    ("EXPORT_DESTINATION_CONFLICT", reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs::{self, OpenOptions};
    use std::io::Read;
    use std::os::windows::fs::{symlink_file, OpenOptionsExt};
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    use jingchen_backend::playback_wav::{Encoding, WavStream};
    use jingchen_backend::wav_store::WavSpec;
    use rusqlite::{params, Connection};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    use zip::ZipArchive;

    use ArchiveJudgment::{Fail, Pass};
    use ChannelMode::{ExplicitChannel, OriginalConfig, PrimaryAcoustic};

    fn never_cancel() -> bool {
        false
    }

    fn create_toolchain_db(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE managed_audio_input_table(x);
            CREATE TABLE test_config_table(config_id,config_name);
            CREATE TABLE channel_config_table(channel_config_id,config_id,channel_index);
            CREATE TABLE test_config_ai_binding_table(config_id);
            CREATE TABLE users_table(user_name,access_level,password);
            CREATE TABLE ai_toolchain_table(toolchain_id TEXT, display_name TEXT, version TEXT,
                execution_mode TEXT, default_timeout_ms INTEGER, enabled INTEGER,
                params_json TEXT, entrypoint TEXT, package_dir TEXT);",
        )
        .unwrap();
        db
    }

    #[test]
    fn toolchains_are_sorted_and_only_whitelisted_metadata_is_serialized() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.db");
        let db = create_toolchain_db(&path);
        for (id, mode, enabled, params) in [
            ("g", "oneshot_process", 1, "not-json"),
            ("f", "oneshot_process", 1, r#"{"decision_threshold":1.01}"#),
            ("e", "oneshot_process", 1, r#"{"decision_threshold":-0.01}"#),
            (
                "d",
                "oneshot_process",
                1,
                r#"{"decision_threshold":"0.60"}"#,
            ),
            ("c", "resident_process", 0, r#"{"decision_threshold":1}"#),
            ("b", "oneshot_process", 1, r#"{"decision_threshold":0}"#),
            (
                "a",
                "resident_process",
                1,
                r#"{"decision_threshold":0.6,"token":"hidden-token","database":"hidden-path"}"#,
            ),
        ] {
            db.execute("INSERT INTO ai_toolchain_table VALUES(?1, '模型', '2.1', ?2, 1234, ?3, ?4, 'hidden-executable', 'hidden-dir')", params![id, mode, enabled, params]).unwrap();
        }
        drop(db);
        let before = fs::read(&path).unwrap();
        let items = list_archive_ai_toolchains(&path).unwrap();
        assert_eq!(
            serde_json::to_value(&items[0]).unwrap(),
            json!({"toolchain_id":"a", "display_name":"模型", "version":"2.1", "execution_mode":"resident_process", "default_timeout_ms":1234, "enabled":true, "default_threshold":0.6})
        );
        assert_eq!(
            items
                .iter()
                .map(|item| item.toolchain_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c", "d", "e", "f", "g"]
        );
        assert_eq!(
            items
                .iter()
                .map(|item| item.default_threshold)
                .collect::<Vec<_>>(),
            [Some(0.6), Some(0.0), Some(1.0), None, None, None, None]
        );
        assert!(!items[2].enabled);
        assert!(!serde_json::to_string(&items).unwrap().contains("hidden-"));
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn toolchain_catalog_budget_counts_serialized_bytes_across_rows() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.db");
        let db = create_toolchain_db(&path);
        // Each control character takes six bytes in JSON, but only one in SQLite.
        // Three rows fit the wire budget; four do not. No individual row is too large.
        let display_name = "\u{1}".repeat(180_000);
        for id in 0..4 {
            db.execute("INSERT INTO ai_toolchain_table VALUES(?1, ?2, 'v1', 'oneshot_process', 100, 1, '{}', '', '')",
                params![id.to_string(), display_name]).unwrap();
            if id == 2 {
                assert_eq!(list_archive_ai_toolchains(&path).unwrap().len(), 3);
            }
        }
        drop(db);
        let checksum = Sha256::digest(fs::read(&path).unwrap());
        let (code, detail) = list_archive_ai_toolchains(&path).unwrap_err();
        assert_eq!(code, "DATABASE_ERROR");
        assert!(detail.contains("AI 工具链查询结果过大"), "{detail}");
        assert_eq!(Sha256::digest(fs::read(&path).unwrap()), checksum);
    }

    fn run_id(n: usize) -> String {
        format!("SN_20261215_091204_{n:06}")
    }

    fn seed_run(db: &Connection, n: usize) {
        let id = run_id(n);
        let config = json!({"workorder":{"sn_code":" SN-A ","product_model":"M1"},
            "channel_mapping":{"schema":"audio-import-map/v2","source_channel_count":2,"assignments":[
                {"mode":"config","channel_index":3,"wav_channel_index":0}]},
            "analysis":{"window_start_seconds":0,"window_end_seconds":0.1}});
        db.execute("INSERT INTO run(run_id,ingress_kind,trigger_source,config_id,imported_source_identity,imported_source_path,
            imported_expected_frame_count,causal_revision,config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json,
            state,judgment,judgment_source,manual_judgment_revision,judged_at,accepted_at,terminal_at,terminal_code,updated_at)
            VALUES(?1,'IMPORTED','IMPORT',1,'original','path',600,1,?2,?3,'{}','SUCCEEDED','FAIL','MANUAL',1,'judged','accepted','done','OK','updated')",
            params![id, config.to_string(), r#"{"import_artifact":{"analysis_frame_range":{"start_frame":"211","end_frame":"299"}}}"#]).unwrap();
        db.execute("INSERT INTO audio VALUES(?1,?1,?2,'IMPORTED_SOURCE','original',1,?3,'WAV_PCM',1000,2,600,600,2444,'closed','created')",
            params![format!("audio-{n}"), id, format!(r"C:\archive\{n}.wav")]).unwrap();
    }

    fn seed_attempt(db: &Connection, id: &str, n: usize, terminal_at: &str, payload: &str) {
        db.execute("INSERT INTO analysis_attempt VALUES(?1,?2,?3,'REANALYSIS','SUCCEEDED','PASS',?4,NULL,NULL,'queued','started',?5,'updated')",
            params![id, run_id(n), format!("audio-{n}"), payload, terminal_at]).unwrap();
    }

    #[test]
    fn snapshots_preserve_order_and_judgment_and_isolate_bad_records_without_writes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(include_str!("develop_run_schema_v3.sql"))
            .unwrap();
        for n in 1..=7 {
            seed_run(&db, n);
        }
        let result = json!({"displayed_config_id":1,"analysis_window":[0.0,0.1],"chart_payload":{},
            "summary_payload":{"overall_status":"pass"}, "ai_score":0.1,
            "review":{"ai_result":{"status":"success","score":0.78}}});
        let attempt_id = "00000000-0000-4000-8000-000000000002";
        let artifact = crate::develop_analysis_artifacts::publish(
            &path,
            attempt_id,
            "PASS",
            &result,
            &never_cancel,
        )
        .unwrap();
        seed_attempt(&db, attempt_id, 1, "2026-12-15", artifact.reference_json());
        seed_attempt(
            &db,
            "00000000-0000-4000-8000-000000000001",
            1,
            "2026-12-15",
            r#"{"result":{"ai_score":0.99}}"#,
        );
        seed_attempt(
            &db,
            "00000000-0000-4000-8000-000000000003",
            1,
            "2026-12-14",
            r#"{"result":{"ai_score":0.98}}"#,
        );
        db.execute("INSERT INTO analysis_attempt VALUES('newest-failed',?1,'audio-1','REANALYSIS','FAILED',NULL,NULL,'ERROR',NULL,'queued','started','2026-12-16','updated')", [run_id(1)]).unwrap();
        seed_attempt(
            &db,
            "inline-legacy",
            2,
            "2026-12-15",
            r#"{"result":{"ai_score":0.32}}"#,
        );
        seed_attempt(
            &db,
            "bad-artifact",
            3,
            "2026-12-15",
            artifact.reference_json(),
        );
        seed_attempt(
            &db,
            "inline-review",
            5,
            "2026-12-15",
            r#"{"result":{"ai_score":0.1,"review":{"ai_result":{"status":"success","score":0.85}}}}"#,
        );
        seed_attempt(
            &db,
            "inline-unsuccessful-review",
            6,
            "2026-12-15",
            r#"{"result":{"ai_score":0.1,"review":{"ai_result":{"status":"failed","score":0.85}}}}"#,
        );
        db.execute(
            "UPDATE audio SET channel_count='corrupt' WHERE run_id=?1",
            [run_id(4)],
        )
        .unwrap();
        db.execute("DELETE FROM audio WHERE run_id=?1", [run_id(7)])
            .unwrap();
        drop(db);
        let checksum = Sha256::digest(fs::read(&path).unwrap());
        let ids = [2, 8, 1, 4, 5, 3, 6, 7].map(run_id);
        let rows = load_archive_run_snapshots(&path, &ids, &never_cancel).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.run_id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(
            rows.iter().map(|row| row.sequence).collect::<Vec<_>>(),
            (1..=8).collect::<Vec<_>>()
        );
        assert_eq!(rows[0].original_ai_score, Some(0.32));
        assert_eq!(rows[2].original_ai_score, Some(0.78));
        assert_eq!(rows[2].original_judgment, Some(Fail));
        assert_eq!(
            (&*rows[2].sn, &*rows[2].model, &*rows[2].accepted_at),
            ("SN-A", "M1", "accepted")
        );
        assert_eq!(rows[2].audio.as_ref().unwrap().audio_id, "audio-1");
        let plan = resolve_archive_channel_plan(&rows[2], ExplicitChannel(4)).unwrap();
        assert_eq!(plan.window, 211..299);
        assert_eq!(rows[4].original_ai_score, Some(0.85));
        assert_eq!(rows[6].original_ai_score, None);
        for index in [1, 3, 5, 7] {
            assert!(rows[index].load_error.is_some(), "row {index}");
        }
        for index in [0, 2, 4, 6] {
            assert!(rows[index].load_error.is_none(), "row {index}");
        }
        assert_eq!(Sha256::digest(fs::read(&path).unwrap()), checksum);

        // Cancellation during a real artifact verification must not turn into a row error.
        let checks = Cell::new(0);
        let cancel = || {
            checks.set(checks.get() + 1);
            checks.get() >= 5
        };
        assert_eq!(
            load_archive_run_snapshots(&path, &[run_id(1)], &cancel)
                .unwrap_err()
                .0,
            "ARCHIVE_AI_CANCELLED"
        );
    }

    #[test]
    fn snapshot_admission_validates_ids_and_schema_and_cancels_between_chunks() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let db = Connection::open(&path).unwrap();
        for ids in [
            vec![],
            vec!["../invalid".into()],
            vec![run_id(1), run_id(1)],
            (0..10_001).map(run_id).collect(),
        ] {
            assert_eq!(
                load_archive_run_snapshots(&path, &ids, &never_cancel)
                    .unwrap_err()
                    .0,
                "INVALID_ARGUMENT"
            );
        }
        assert_eq!(
            load_archive_run_snapshots(&path, &[run_id(1)], &never_cancel)
                .unwrap_err()
                .0,
            "RUN_HISTORY_SCHEMA"
        );
        db.execute_batch(include_str!("develop_run_schema_v3.sql"))
            .unwrap();
        drop(db);
        let ids = (0..501).map(run_id).collect::<Vec<_>>();
        let rows = load_archive_run_snapshots(&path, &ids, &never_cancel).unwrap();
        assert_eq!(rows.len(), 501);
        assert_eq!(rows[500].run_id, ids[500]);
        let checks = Cell::new(0);
        let cancel = || {
            checks.set(checks.get() + 1);
            checks.get() >= 3
        };
        assert_eq!(
            load_archive_run_snapshots(&path, &ids, &cancel)
                .unwrap_err()
                .0,
            "ARCHIVE_AI_CANCELLED"
        );
    }

    fn frozen_run(
        ingress: &str,
        channels: u16,
        config: Value,
        hardware: Value,
    ) -> ArchiveRunSnapshot {
        ArchiveRunSnapshot {
            ingress_kind: ingress.into(),
            audio: Some(ArchiveAudio {
                audio_id: "audio".into(),
                source_kind: "IMPORTED_SOURCE".into(),
                final_path: PathBuf::new(),
                container_format: "WAV_PCM".into(),
                sample_rate_hz: 1000,
                channel_count: channels,
                frame_count: 600,
                duration_ms: 600,
                byte_size: 2444,
            }),
            frozen: FrozenArchiveInputs::read(&config, &hardware, channels),
            ..Default::default()
        }
    }

    #[test]
    fn channel_plans_use_physical_indices_and_valid_frozen_windows() {
        let captured = |vibration| {
            frozen_run(
                "CAPTURED",
                3,
                json!({"channel_mapping":{"schema":"audio-channel-map/v1","channel_order":[2,0,5]},
            "config":vibration,"analysis":{"window_start_seconds":0.123,"window_end_seconds":12}}),
                Value::Null,
            )
        };
        let both =
            captured(json!({"vibration_view_channel_index":2,"vibration_channel_indices":[0]}));
        let primary = resolve_archive_channel_plan(&both, PrimaryAcoustic).unwrap();
        assert_eq!(
            (
                primary.wav_columns,
                primary.source_channels,
                primary.used_channel_display.as_str()
            ),
            (vec![2], vec![5], "CH6 (主声学)")
        );
        assert_eq!(primary.window, 123..600);
        for config in [
            json!({"vibration_view_channel_index":2}),
            json!({"vibration_channel_indices":[2]}),
        ] {
            let run = captured(config);
            assert_eq!(
                resolve_archive_channel_plan(&run, PrimaryAcoustic)
                    .unwrap()
                    .wav_columns,
                [1]
            );
        }
        let only_vibration =
            captured(json!({"vibration_view_channel_index":2,"vibration_channel_indices":[0,5]}));
        assert_eq!(
            resolve_archive_channel_plan(&only_vibration, PrimaryAcoustic)
                .unwrap_err()
                .0,
            "原记录没有可用的声学通道"
        );
        let explicit = resolve_archive_channel_plan(&both, ExplicitChannel(1)).unwrap();
        assert_eq!(explicit.wav_columns, [1]);
        assert_eq!(explicit.used_channel_display, "CH1");
        assert_eq!(
            resolve_archive_channel_plan(&both, ExplicitChannel(8))
                .unwrap_err()
                .0,
            "原记录未包含物理通道 CH8"
        );
        assert!(resolve_archive_channel_plan(&both, ExplicitChannel(0)).is_err());
        let orig = resolve_archive_channel_plan(&both, OriginalConfig).unwrap();
        assert_eq!(orig.wav_columns, [0, 1, 2]);
        assert_eq!(orig.source_channels, [2, 0, 5]);

        let import = |hardware| {
            frozen_run(
                "IMPORTED",
                3,
                json!({"config":{"vibration_channel_indices":[3]},
            "channel_mapping":{"schema":"audio-import-map/v2","source_channel_count":3,"assignments":[
                {"mode":"config","wav_channel_index":2,"channel_index":1},
                {"mode":"chart","wav_channel_index":1,"channel_index":null},
                {"mode":"config","wav_channel_index":0,"channel_index":3}]},
            "analysis":{"window_start_seconds":-0.123,"window_end_seconds":0.4}}),
                hardware,
            )
        };
        let imported = import(
            json!({"import_artifact":{"analysis_frame_range":{"start_frame":51,"end_frame":321}}}),
        );
        assert_eq!(
            resolve_archive_channel_plan(&imported, ExplicitChannel(1))
                .unwrap_err()
                .0,
            "原记录未包含物理通道 CH1"
        );
        assert_eq!(
            resolve_archive_channel_plan(&imported, ExplicitChannel(4))
                .unwrap()
                .wav_columns,
            [0]
        );
        assert_eq!(
            resolve_archive_channel_plan(&imported, PrimaryAcoustic)
                .unwrap()
                .used_channel_display,
            "CH4 (主声学)"
        );
        let orig = resolve_archive_channel_plan(&imported, OriginalConfig).unwrap();
        assert_eq!(orig.wav_columns, [0, 2]);
        assert_eq!(orig.source_channels, [3, 1]);
        assert_eq!(orig.window, 51..321);
        let bad_range = import(
            json!({"import_artifact":{"analysis_frame_range":{"start_frame":500,"end_frame":601}}}),
        );
        assert_eq!(
            resolve_archive_channel_plan(&bad_range, OriginalConfig)
                .unwrap()
                .window,
            0..400
        );
        for malformed in [
            Value::Null,
            json!({"schema":"audio-channel-map/v1","channel_order":[1,1]}),
            json!({"schema":"audio-import-map/v2","source_channel_count":2,"assignments":[{"mode":"config","wav_channel_index":2,"channel_index":0}]}),
        ] {
            let run = frozen_run(
                "IMPORTED",
                2,
                json!({"channel_mapping":malformed,"analysis":{"window_start_seconds":2,"window_end_seconds":1}}),
                Value::Null,
            );
            let fallback = resolve_archive_channel_plan(&run, OriginalConfig).unwrap();
            assert_eq!(fallback.wav_columns, [0]);
            assert_eq!(fallback.used_channel_display, "CH1 (默认回退)");
            assert_eq!(fallback.window, 0..600);
            assert!(resolve_archive_channel_plan(&run, ExplicitChannel(1)).is_err());
            assert!(resolve_archive_channel_plan(&run, PrimaryAcoustic).is_err());
        }
    }

    #[test]
    fn chart_only_import_uses_a_wav_lane_but_does_not_invent_a_physical_channel() {
        let archive = |assignments| {
            frozen_run(
                "IMPORTED",
                3,
                json!({"channel_mapping":{
                    "schema":"audio-import-map/v2", "source_channel_count":3, "assignments":assignments,
                }}),
                Value::Null,
            )
        };
        let chart_only = archive(json!([
            {"mode":"chart","wav_channel_index":2,"channel_index":null},
            {"mode":"ignore","wav_channel_index":0,"channel_index":null},
            {"mode":"chart","wav_channel_index":1,"channel_index":null}
        ]));
        let primary = resolve_archive_channel_plan(&chart_only, PrimaryAcoustic).unwrap();
        assert_eq!(primary.wav_columns, [1]);
        assert_eq!(primary.source_channels, [1]);
        assert_eq!(primary.used_channel_display, "WAV通道 2 (主声学)");
        assert_eq!(
            resolve_archive_channel_plan(&chart_only, ExplicitChannel(2)).unwrap_err(),
            SkipReason("原记录未包含物理通道 CH2".into())
        );
        let original = resolve_archive_channel_plan(&chart_only, OriginalConfig).unwrap();
        assert_eq!(original.wav_columns, [0]);
        assert_eq!(original.used_channel_display, "CH1 (默认回退)");

        let mixed = archive(json!([
            {"mode":"chart","wav_channel_index":0,"channel_index":null},
            {"mode":"config","wav_channel_index":2,"channel_index":3}
        ]));
        let primary = resolve_archive_channel_plan(&mixed, PrimaryAcoustic).unwrap();
        assert_eq!(primary.wav_columns, [2]);
        assert_eq!(primary.source_channels, [3]);
        assert_eq!(primary.used_channel_display, "CH4 (主声学)");
    }

    fn source_wav(path: &Path, tag: u16, width: usize, samples: &[i16]) -> ArchiveAudio {
        let frame_count = samples.len() as u64 / 2;
        let spec = WavSpec {
            sample_rate: 1000,
            channels: 2,
            expected_frames: frame_count,
        };
        let mut bytes = spec.pcm16_finished_header().unwrap();
        let data_size = (samples.len() * width) as u32;
        bytes[4..8].copy_from_slice(&(36 + data_size).to_le_bytes());
        bytes[20..22].copy_from_slice(&tag.to_le_bytes());
        bytes[28..32].copy_from_slice(&(2000 * width as u32).to_le_bytes());
        bytes[32..34].copy_from_slice(&(2 * width as u16).to_le_bytes());
        bytes[34..36].copy_from_slice(&(8 * width as u16).to_le_bytes());
        bytes[40..44].copy_from_slice(&data_size.to_le_bytes());
        for &sample in samples {
            if tag == 3 {
                bytes.extend_from_slice(&(f32::from(sample) / 32768.0).to_le_bytes());
            } else {
                let full = (i32::from(sample) << 16).to_le_bytes();
                bytes.extend_from_slice(&full[4 - width..]);
            }
        }
        fs::write(path, &bytes).unwrap();
        ArchiveAudio {
            audio_id: "audio".into(),
            source_kind: "IMPORTED_SOURCE".into(),
            final_path: path.to_owned(),
            container_format: if tag == 3 {
                "WAV_IEEE_FLOAT"
            } else {
                "WAV_PCM"
            }
            .into(),
            sample_rate_hz: 1000,
            channel_count: 2,
            frame_count,
            duration_ms: frame_count,
            byte_size: bytes.len() as u64,
        }
    }

    #[test]
    fn crops_pcm_and_float_with_exact_interleaving_and_payload_hash() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("archive.wav");
        let target = root.path().join("specimen.wav");
        let plan = ArchiveChannelPlan {
            used_channel_display: String::new(),
            wav_columns: vec![1, 0],
            source_channels: vec![3, 7],
            window: 1..3,
        };
        let expected = [i16::MIN, 32767, -5678, 1234];
        let bytes = expected
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>();
        for (tag, width) in [(1, 2), (1, 3), (1, 4), (3, 4)] {
            let audio = source_wav(
                &source,
                tag,
                width,
                &[11, 22, 32767, i16::MIN, 1234, -5678, 33, 44],
            );
            let before = fs::read(&source).unwrap();
            let specimen =
                prepare_archive_specimen_wav(&audio, &plan, &target, &never_cancel).unwrap();
            assert_eq!(
                (
                    specimen.path,
                    specimen.channel_count,
                    specimen.sample_rate_hz
                ),
                (target.clone(), 2, 1000)
            );
            assert_eq!(specimen.source_channels, [3, 7]);
            assert_eq!(
                (
                    specimen.cropped_frames,
                    specimen.cropped_duration_ms,
                    specimen.original_window_start_frame,
                    specimen.original_window_end_frame_exclusive
                ),
                (2, 2.0, 1, 3)
            );
            assert_eq!(
                specimen.pcm16_sha256,
                format!("{:x}", Sha256::digest(&bytes))
            );
            let mut wav = WavStream::open(fs::File::open(&target).unwrap()).unwrap();
            assert_eq!(
                (
                    wav.info().encoding,
                    wav.info().bits_per_sample,
                    wav.info().frames
                ),
                (Encoding::Pcm, 16, 2)
            );
            let mut decoded = [0.0; 4];
            assert_eq!(wav.read_frames(&mut decoded).unwrap(), 2);
            assert_eq!(decoded.map(|v| (v * 32768.0) as i16), expected);
            drop(wav);
            assert_eq!(fs::read(&source).unwrap(), before);
            fs::remove_file(&target).unwrap();
        }
    }

    #[test]
    fn specimen_reports_fractional_and_sub_millisecond_duration() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("archive.wav");
        let source = WavSpec {
            sample_rate: 48_000,
            channels: 1,
            expected_frames: 48_048,
        };
        let mut bytes = source.pcm16_finished_header().unwrap();
        bytes.resize(bytes.len() + source.expected_frames as usize * 2, 0);
        fs::write(&path, &bytes).unwrap();
        let audio = ArchiveAudio {
            audio_id: "audio".into(),
            source_kind: "IMPORTED_SOURCE".into(),
            final_path: path,
            container_format: "WAV_PCM".into(),
            sample_rate_hz: source.sample_rate,
            channel_count: 1,
            frame_count: source.expected_frames,
            duration_ms: 1001,
            byte_size: bytes.len() as u64,
        };
        for (frames, expected_ms) in [(48_047, 1000.9791666666666), (1, 0.020833333333333332)] {
            let plan = ArchiveChannelPlan {
                used_channel_display: "CH1".into(),
                wav_columns: vec![0],
                source_channels: vec![0],
                window: 1..1 + frames,
            };
            let output = root.path().join(format!("{frames}.wav"));
            let specimen =
                prepare_archive_specimen_wav(&audio, &plan, &output, &never_cancel).unwrap();
            assert_eq!(specimen.cropped_frames, frames);
            assert_eq!(
                WavStream::open(fs::File::open(output).unwrap())
                    .unwrap()
                    .info()
                    .frames,
                frames
            );
            assert_eq!(specimen.cropped_duration_ms, expected_ms, "{frames} frames");
        }
    }

    fn make_junction(link: &Path, target: &Path) {
        let output = Command::new("cmd.exe")
            .args(["/d", "/c"])
            .raw_arg(format!(
                "mklink /J \"{}\" \"{}\"",
                link.display(),
                target.display()
            ))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn specimen_rejects_bad_metadata_and_reparse_points_and_cleans_up_on_cancel() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("archive");
        fs::create_dir(&dir).unwrap();
        let source = dir.join("archive.wav");
        let target = root.path().join("specimen.wav");
        let mut audio = source_wav(&source, 1, 2, &vec![1; 40_000]);
        let plan = ArchiveChannelPlan {
            used_channel_display: String::new(),
            wav_columns: vec![0],
            source_channels: vec![3],
            window: 1..20_000,
        };
        audio.byte_size += 1;
        assert!(prepare_archive_specimen_wav(&audio, &plan, &target, &never_cancel).is_err());
        audio.byte_size -= 1;
        audio.sample_rate_hz += 1;
        assert!(prepare_archive_specimen_wav(&audio, &plan, &target, &never_cancel).is_err());
        audio.sample_rate_hz -= 1;
        let checks = Cell::new(0);
        let cancel = || {
            checks.set(checks.get() + 1);
            checks.get() >= 4
        };
        assert_eq!(
            prepare_archive_specimen_wav(&audio, &plan, &target, &cancel)
                .unwrap_err()
                .0,
            "ARCHIVE_AI_CANCELLED"
        );
        assert!(!target.exists());
        let link = root.path().join("alias.wav");
        if symlink_file(&source, &link).is_ok() {
            audio.final_path = link;
            assert!(prepare_archive_specimen_wav(&audio, &plan, &target, &never_cancel).is_err());
        }
        let alias = root.path().join("junction");
        make_junction(&alias, &dir);
        audio.final_path = alias.join("archive.wav");
        assert!(prepare_archive_specimen_wav(&audio, &plan, &target, &never_cancel).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn score_first_uses_real_v1_resident_and_oneshot_replies() {
        use crate::ai_runtime::{command_line, CommandSpec, Supervisor};
        use std::{env, time::Duration};

        let python = env::var_os("JINGCHEN_AI_TEST_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                env::split_paths(&env::var_os("PATH").unwrap_or_default())
                    .map(|dir| dir.join("python.exe"))
                    .find(|path| path.is_file())
                    .expect("Python required for the V1 mode test")
            });
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("mock.py"), r#"
import json, pathlib, sys

def reply(req):
    return dict(protocol_version=1, request_id=req['request_id'], ai_result=dict(score=0.74, ai_label='NG', extra=dict(decision_threshold=0.8)))

if '--response' in sys.argv:
    args = dict(zip(sys.argv[1::2], sys.argv[2::2]))
    req = json.loads(pathlib.Path(args['--request']).read_text(encoding='utf-8'))
    pathlib.Path(args['--response']).write_text(json.dumps(reply(req)), encoding='utf-8')
else:
    for line in sys.stdin:
        msg = json.loads(line)
        print(json.dumps(dict(message_type='result', request_id=msg['request_id'], response=reply(msg['request']))), flush=True)
"#).unwrap();
        let mut supervisor = Supervisor::default();
        let entrypoint =
            command_line(&[python.into_os_string(), "-I".into(), "mock.py".into()]).unwrap();
        let entrypoint = String::from_utf16(&entrypoint[..entrypoint.len() - 1]).unwrap();
        for mode in [ExecutionMode::Resident, ExecutionMode::Oneshot] {
            let work = root.path().join(format!("{mode:?}"));
            fs::create_dir(&work).unwrap();
            let spec = CommandSpec {
                entrypoint: entrypoint.clone(),
                package_dir: root.path().into(),
                mode,
                identity: "test".into(),
            };
            let request = json!({"protocol_version":1, "request_id":"row"});
            let reply = supervisor
                .run(&spec, &work, &request, Duration::from_secs(5), never_cancel)
                .response
                .unwrap();
            let output =
                crate::ai_inference::parse_v1_response_fields(&reply, "row", &work).unwrap();
            let threshold = reply["ai_result"]["extra"]["decision_threshold"].as_f64();
            let decision = evaluate_archive_ai_decision(
                output.score,
                Some(&output.label),
                Some(0.6),
                Some(0.99),
                threshold,
            )
            .unwrap();
            assert_eq!(
                (
                    decision.judgment,
                    decision.effective_threshold,
                    output.label.as_str()
                ),
                (Pass, 0.6, "NG"),
                "{mode:?}"
            );
        }
        assert!(supervisor.shutdown());
    }

    #[test]
    fn decision_validates_scores_and_implements_threshold_precedence_and_label_fallback() {
        let decide = evaluate_archive_ai_decision;
        assert_eq!(
            decide(Some(0.6), Some("NG"), None, Some(0.6), Some(0.8))
                .unwrap()
                .judgment,
            Pass
        );
        assert_eq!(
            decide(Some(0.49), Some("OK"), None, None, None)
                .unwrap()
                .judgment,
            Fail
        );
        for (threshold, expected) in [(0.6, Pass), (0.8, Fail)] {
            let decision = decide(Some(0.74), Some("NG"), None, None, Some(threshold)).unwrap();
            assert_eq!(
                (decision.judgment, decision.effective_threshold),
                (expected, threshold)
            );
        }
        for (overridden, configured) in [(Some(0.6), None), (None, Some(0.6))] {
            assert_eq!(
                decide(None, Some("OK"), overridden, configured, None)
                    .unwrap_err()
                    .1,
                "AI 返回缺少评分，无法按阈值判定"
            );
        }
        for (label, expected) in [(" pass ", Pass), ("OK", Pass), ("FAIL", Fail), ("ng", Fail)] {
            assert_eq!(
                decide(None, Some(label), None, None, Some(0.8))
                    .unwrap()
                    .judgment,
                expected
            );
        }
        assert!(decide(None, Some("unknown"), None, None, None).is_err());
        for score in [-0.01, 1.01, f64::NAN, f64::INFINITY] {
            assert!(decide(Some(score), Some("OK"), None, None, None).is_err());
        }
        assert!(decide(Some(0.5), None, Some(f64::NAN), None, None).is_err());
    }

    #[test]
    fn differences_distinguish_transitions_and_non_decisions() {
        for (status, old, new, diff) in [
            (RowStatus::Ok, Some(Pass), Some(Fail), DiffKind::OkToNg),
            (RowStatus::Ok, Some(Fail), Some(Pass), DiffKind::NgToOk),
            (RowStatus::Ok, Some(Pass), Some(Pass), DiffKind::Same),
            (RowStatus::Ok, None, Some(Fail), DiffKind::UnjudgedToDecided),
            (RowStatus::Skipped, Some(Pass), None, DiffKind::Skipped),
            (RowStatus::Failed, None, None, DiffKind::Failed),
            (RowStatus::Cancelled, None, None, DiffKind::Cancelled),
            (RowStatus::Pending, None, None, DiffKind::Pending),
        ] {
            assert_eq!(classify_diff(status, old, new), diff);
        }
    }

    struct ExportFixture {
        root: tempfile::TempDir,
        run_db: PathBuf,
        config_db: PathBuf,
        sources: Vec<PathBuf>,
        rows: Vec<ArchiveAiRow>,
    }

    impl ExportFixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let data = root.path().join("run-data");
            fs::create_dir_all(data.join("run_results")).unwrap();
            let run_db = data.join("run_v2.db");
            let config_db = root.path().join("config.db");
            let wav = root.path().join("source.wav");
            for (path, text) in [(&run_db, "run"), (&config_db, "config"), (&wav, "audio")] {
                fs::write(path, text).unwrap();
            }
            let first = ArchiveAiRow {
                sequence: 1,
                run_id: run_id(1),
                accepted_at: "2026-12-15T01:12:04Z".into(),
                sn: "音,\"一\"\n线".into(),
                model: "=UNSAFE".into(),
                used_channel_display: "CH4".into(),
                original_judgment: Some(Pass),
                original_ai_score: Some(0.72),
                status: RowStatus::Ok,
                effective_threshold: Some(0.6),
                new_score: Some(0.31),
                new_judgment: Some(Fail),
                new_label: Some("<异音&>".into()),
                diff_kind: DiffKind::OkToNg,
                duration_ms: 1,
                note: "完成".into(),
            };
            let second = ArchiveAiRow {
                sequence: 2,
                effective_threshold: Some(0.8),
                ..first.clone()
            };
            let cancelled = ArchiveAiRow {
                sequence: 3,
                status: RowStatus::Cancelled,
                diff_kind: DiffKind::Cancelled,
                effective_threshold: None,
                new_score: None,
                new_judgment: None,
                new_label: None,
                ..first.clone()
            };
            Self {
                root,
                run_db,
                config_db,
                sources: vec![wav],
                rows: vec![first, second, cancelled],
            }
        }

        fn protected(&self) -> ProtectedExportPaths<'_> {
            ProtectedExportPaths {
                run_db: &self.run_db,
                config_db: &self.config_db,
                source_wavs: &self.sources,
            }
        }

        fn report(&self) -> ComparisonReport<'_> {
            ComparisonReport {
                model_name: "模型&",
                rows: &self.rows,
            }
        }
    }

    #[test]
    fn csv_and_xlsx_export_unicode_row_thresholds_and_summary_atomically() {
        let fixture = ExportFixture::new();
        let csv = fixture.root.path().join("对比.csv");
        let xlsx = fixture.root.path().join("对比.xlsx");
        for path in [&csv, &xlsx] {
            fs::write(path, "old").unwrap();
        }
        write_comparison_csv_atomic(&csv, &fixture.report(), &fixture.protected(), &never_cancel)
            .unwrap();
        write_comparison_xlsx_atomic(
            &xlsx,
            &fixture.report(),
            &fixture.protected(),
            &never_cancel,
        )
        .unwrap();
        let csv = fs::read_to_string(csv).unwrap();
        let (header, body) = csv.split_once("\r\n").unwrap();
        let columns = header
            .strip_prefix('\u{feff}')
            .unwrap()
            .split(',')
            .map(|v| v.trim_matches('"'))
            .collect::<Vec<_>>();
        assert_eq!(
            columns,
            [
                "序号",
                "运行编号",
                "接收时间",
                "SN",
                "产品型号",
                "使用通道",
                "原存档判定",
                "原AI评分",
                "新AI模型",
                "本次阈值",
                "新AI评分",
                "新AI判定",
                "新AI标签",
                "对比变化",
                "状态",
                "说明"
            ]
        );
        assert!(body.contains("\"音,\"\"一\"\"\n线\",\"'=UNSAFE\""));
        assert!(body.contains("\"模型&\",0.6,0.31"));
        assert!(body.contains("\"模型&\",0.8,0.31"));
        assert!(body.ends_with("\r\n"));
        let mut zip = ZipArchive::new(fs::File::open(xlsx).unwrap()).unwrap();
        let mut part = |name: &str| {
            let mut xml = String::new();
            zip.by_name(name).unwrap().read_to_string(&mut xml).unwrap();
            xml
        };
        let book = part("xl/workbook.xml");
        assert_eq!(book.matches("<sheet ").count(), 2);
        assert!(book.contains("对比明细") && book.contains("汇总统计"));
        let detail = part("xl/worksheets/sheet1.xml");
        assert!(
            detail.contains(r#"<autoFilter ref="A1:P4""#) && detail.contains(r#"state="frozen""#)
        );
        assert!(detail.contains(r#"r="J2"><v>0.6</v>"#) && detail.contains(r#"r="J3"><v>0.8</v>"#));
        assert!(detail.contains("&lt;异音&amp;&gt;") && !detail.contains("<f>"));
        assert!(detail.contains(r#"r="N2" s="3""#));
        let styles = part("xl/styles.xml");
        assert!(styles.contains("applyFill=\"1\""));
        let summary = part("xl/worksheets/sheet2.xml");
        assert!(summary.contains("参与运行总数") && summary.contains("跳过 / 失败"));
        assert!(summary.contains("按模型返回（每条独立）"));
    }

    #[test]
    fn export_refuses_protected_paths_aliases_and_invalid_names_and_preserves_bytes() {
        let fixture = ExportFixture::new();
        let root = fixture.root.path();
        let protected = fixture.protected();
        let report = fixture.report();
        let artifact = fixture
            .run_db
            .parent()
            .unwrap()
            .join("run_results/result.csv");
        fs::write(&artifact, "artifact").unwrap();
        let directory = root.join("dir.csv");
        fs::create_dir(&directory).unwrap();
        let alias_dir = root.join("linked");
        make_junction(&alias_dir, fixture.run_db.parent().unwrap());
        for target in [
            &artifact,
            &directory,
            &alias_dir.join("result.csv"),
            &fixture.run_db.parent().unwrap().join("new.csv"),
        ] {
            assert_eq!(
                write_comparison_csv_atomic(target, &report, &protected, &never_cancel)
                    .unwrap_err()
                    .0,
                "EXPORT_DESTINATION_CONFLICT",
                "{target:?}"
            );
        }
        // Hardlinks use a valid output extension, so path-string comparisons alone cannot pass.
        for (n, candidate) in [&fixture.run_db, &fixture.config_db, &fixture.sources[0]]
            .into_iter()
            .enumerate()
        {
            let original = fs::read(candidate).unwrap();
            for ext in ["csv", "xlsx"] {
                let alias = root.join(format!("alias-{n}.{ext}"));
                fs::hard_link(candidate, &alias).unwrap();
                let export = if ext == "csv" {
                    write_comparison_csv_atomic(&alias, &report, &protected, &never_cancel)
                } else {
                    write_comparison_xlsx_atomic(&alias, &report, &protected, &never_cancel)
                };
                assert_eq!(export.unwrap_err().0, "EXPORT_DESTINATION_CONFLICT");
                assert_eq!(fs::read(candidate).unwrap(), original);
                assert_eq!(fs::read(alias).unwrap(), original);
            }
        }
        for name in [
            "wrong.txt",
            "COM1.csv",
            "LPT¹.csv",
            "NUL.backup.csv",
            "trailing.csv.",
            "trailing.csv ",
            "valid.csv:stream",
            "data.csv\\",
        ] {
            assert_eq!(
                write_comparison_csv_atomic(&root.join(name), &report, &protected, &never_cancel)
                    .unwrap_err()
                    .0,
                "INVALID_ARGUMENT",
                "{name}"
            );
        }
        assert_eq!(
            write_comparison_csv_atomic(
                Path::new("relative.csv"),
                &report,
                &protected,
                &never_cancel
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            write_comparison_xlsx_atomic(
                &root.join("wrong.csv"),
                &report,
                &protected,
                &never_cancel
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(fs::read(artifact).unwrap(), b"artifact");
    }

    fn junction_data(junction: &Path) -> Vec<u8> {
        // FSCTL_GET_REPARSE_POINT: read a real junction for the in-place conversion regression.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(junction)
            .unwrap();
        let mut data = vec![0u8; 16 * 1024];
        let mut read = 0;
        let success = unsafe {
            windows_sys::Win32::System::IO::DeviceIoControl(
                file.as_raw_handle(),
                0x0009_00a8,
                std::ptr::null(),
                0,
                data.as_mut_ptr().cast(),
                data.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(success, 0, "{}", io::Error::last_os_error());
        data.truncate(read as usize);
        data
    }

    fn set_test_junction(directory: &Path, data: &[u8]) -> io::Result<()> {
        // FSCTL_SET_REPARSE_POINT: convert an existing empty directory without renaming it.
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(directory)?;
        let mut returned = 0;
        let success = unsafe {
            windows_sys::Win32::System::IO::DeviceIoControl(
                file.as_raw_handle(),
                0x0009_00a4,
                data.as_ptr().cast(),
                data.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[test]
    fn export_blocks_in_place_junction_conversion_before_staging() {
        let fixture = ExportFixture::new();
        let root = fixture.root.path();
        let artifacts = fixture.run_db.parent().unwrap().join("run_results");
        let original = artifacts.join("result.csv");
        fs::write(&original, "original artifact").unwrap();
        let template = root.join("template");
        make_junction(&template, &artifacts);
        let reparse_data = junction_data(&template);
        let control = root.join("control");
        fs::create_dir(&control).unwrap();
        set_test_junction(&control, &reparse_data).unwrap();
        assert_eq!(
            fs::read(control.join("result.csv")).unwrap(),
            b"original artifact"
        );
        fs::remove_dir(control).unwrap();

        let output = root.join("output");
        fs::create_dir(&output).unwrap();
        let checks = Cell::new(0);
        let blocked = Cell::new(false);
        let cancel = || {
            checks.set(checks.get() + 1);
            if checks.get() == 2 {
                // Protection must already hold here, while the validated directory is still empty.
                assert_eq!(fs::read_dir(&output).unwrap().count(), 0);
                let replacement_blocked = fs::rename(&output, root.join("displaced")).is_err();
                let in_place_blocked = set_test_junction(&output, &reparse_data).is_err();
                blocked.set(replacement_blocked && in_place_blocked);
            }
            false
        };
        let target = output.join("result.csv");
        let result =
            write_comparison_csv_atomic(&target, &fixture.report(), &fixture.protected(), &cancel);
        assert_eq!(fs::read(&original).unwrap(), b"original artifact");
        assert_eq!(fs::read_dir(artifacts).unwrap().count(), 1);
        assert!(
            blocked.get(),
            "validated directory could be moved or converted in place"
        );
        result.unwrap();
        assert!(fs::read(target).unwrap().starts_with(b"\xef\xbb\xbf"));
    }

    #[test]
    fn export_failure_and_cancellation_leave_original_and_no_temp_files() {
        let fixture = ExportFixture::new();
        let root = fixture.root.path();
        let path = root.join("locked.xlsx");
        fs::write(&path, "original").unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();
        let count = fs::read_dir(root).unwrap().count();
        assert_eq!(
            write_comparison_xlsx_atomic(
                &path,
                &fixture.report(),
                &fixture.protected(),
                &never_cancel
            )
            .unwrap_err()
            .0,
            "EXPORT_IO_FAILED"
        );
        assert_eq!(fs::read(&path).unwrap(), b"original");
        drop(lock);
        let cancel = || fs::read_dir(root).unwrap().count() > count;
        assert_eq!(
            write_comparison_xlsx_atomic(&path, &fixture.report(), &fixture.protected(), &cancel)
                .unwrap_err()
                .0,
            "ARCHIVE_AI_CANCELLED"
        );
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(root).unwrap().count(), count);
    }
}
