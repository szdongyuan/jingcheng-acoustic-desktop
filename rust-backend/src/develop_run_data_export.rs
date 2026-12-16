//! Configurable develop run-data export (Excel summary, lossless multi-format
//! mono WAVs, filtered SQLite database copy, current CSV, and v2 manifests).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use jingchen_backend::anchored_wav::AnchoredDirectory;
use jingchen_backend::playback_wav::{Encoding, WavRawLayout, WavStream};
use jingchen_backend::wall_clock::timestamp_parts;
use jingchen_backend::wav_store::{WavContainer, WavSpec};
use rusqlite::types::Value as SqlValue;
use rusqlite::{limits::Limit, params_from_iter, Connection, OpenFlags, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileIdInfo, FileRenameInfo, FileStandardInfo,
    GetFileInformationByHandleEx, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

use crate::develop_excel_export::{build_excel_workbook, parse_utc_timestamp, validate_xlsx_bytes, ExcelRecordRow};
use crate::develop_run_audio_export::{
    build_export_base_slug, valid_two_level_audio_path, ExportSlugAllocator,
};
use crate::develop_run_history::schema_version;
use crate::develop_run_judgment::{develop_run_id, develop_uuid, read_saved_result};

type Result<T> = std::result::Result<T, (&'static str, String)>;

const ROOT_MANIFEST: &str = "export_manifest.json";
const EXCEL_MEMBER: &str = "检测记录.xlsx";
const DATABASE_MEMBER: &str = "copy_data.sqlite3";
const COPY_DB_APPLICATION_ID: i64 = 1_245_926_744;
const COPY_DB_USER_VERSION: i64 = 1;
pub(crate) const MAX_DATA_EXPORT_RUNS: usize = 10_000;
const SQLITE_CHUNK: usize = 500;
const AUDIO_FRAME_CHUNK: usize = 4096;
const STREAM_CHUNK: usize = 256 * 1024;
const MAX_RESULT_READ_BYTES: u64 = 12 * 1024 * 1024;
const SOURCE_TABLES: [&str; 3] = ["run", "audio", "analysis_attempt"];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunDataExportOptions {
    pub(crate) include_excel: bool,
    pub(crate) include_audio: bool,
    pub(crate) include_database: bool,
    pub(crate) include_current_csv: bool,
}

impl RunDataExportOptions {
    pub(crate) fn validate(&self) -> Result<()> {
        if !(self.include_excel
            || self.include_audio
            || self.include_database
            || self.include_current_csv)
        {
            return Err(invalid("请至少选择一项要导出的数据内容"));
        }
        Ok(())
    }

    pub(crate) fn output_kind(&self) -> &'static str {
        if self.include_excel
            && !self.include_audio
            && !self.include_database
            && !self.include_current_csv
        {
            "xlsx"
        } else {
            "zip"
        }
    }
}

pub(crate) fn validate_run_ids(run_ids: &[String]) -> Result<()> {
    if run_ids.is_empty() || run_ids.len() > MAX_DATA_EXPORT_RUNS {
        return Err(invalid(&format!(
            "请选择 1 至 {MAX_DATA_EXPORT_RUNS} 条不重复的运行记录"
        )));
    }
    let mut seen = HashSet::with_capacity(run_ids.len());
    for (index, run_id) in run_ids.iter().enumerate() {
        if !develop_run_id(run_id) {
            return Err(invalid(&format!("第 {} 条记录的运行编号无效", index + 1)));
        }
        if !seen.insert(run_id.as_str()) {
            return Err(invalid(&format!("第 {} 条运行记录重复选择", index + 1)));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct RunDataExportCounts {
    pub(crate) selected_runs: usize,
    pub(crate) exported_runs: usize,
    pub(crate) skipped_runs: usize,
    pub(crate) audio_runs_emitted: usize,
    pub(crate) audio_runs_skipped: usize,
    pub(crate) audio_files_emitted: usize,
    pub(crate) current_runs_emitted: usize,
    pub(crate) current_runs_skipped: usize,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct RunDataExportReceipt {
    pub(crate) path: PathBuf,
    pub(crate) output_kind: String,
    pub(crate) counts: RunDataExportCounts,
}

#[derive(Clone, Debug)]
struct PrimaryRow {
    run_id: String,
    selection_index: usize,
    accepted_at: String,
    sn: String,
    model: String,
    state: String,
    judgment: Option<String>,
    judgment_source: String,
    fault_type: Option<String>,
    config_snapshot_json: Option<String>,
    current_trace_json: Option<String>,
}

#[derive(Clone, Debug)]
struct AudioRow {
    run_id: String,
    audio_id: String,
    source_kind: Option<String>,
    final_path: Option<String>,
    container_format: Option<String>,
    sample_rate_hz: Option<i64>,
    channel_count: Option<i64>,
    frame_count: Option<i64>,
    duration_ms: Option<i64>,
    byte_size: Option<i64>,
    closed_verified_at: Option<String>,
    created_at: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct AiExportValue {
    score: Option<f64>,
    label: Option<String>,
}

#[derive(Clone, Debug)]
struct SkipEntry {
    run_id: String,
    component: &'static str,
    reason: String,
    selection_index: usize,
}

impl SkipEntry {
    fn component_order(&self) -> u8 {
        match self.component {
            "primary" => 0,
            "audio" => 1,
            "current" => 2,
            _ => 3,
        }
    }
}

#[derive(Clone, Debug)]
struct PackagedAudioChannel {
    position: usize,
    source_channel: u16,
    path: String,
}

#[derive(Clone, Debug)]
struct PackagedAudio {
    selected: bool,
    status: &'static str,
    reason: Option<String>,
    directory: Option<String>,
    sample_rate_hz: Option<u32>,
    frame_count: Option<u64>,
    channels: Vec<PackagedAudioChannel>,
}

#[derive(Clone, Debug)]
struct PackagedCurrent {
    selected: bool,
    status: &'static str,
    reason: Option<String>,
    path: Option<String>,
}

#[derive(Clone, Debug)]
struct PackagedRecord {
    sequence: usize,
    primary: PrimaryRow,
    ai: AiExportValue,
    directory: String,
    audio: PackagedAudio,
    current: PackagedCurrent,
}

enum MemberSource {
    Bytes(Vec<u8>),
    File(PathBuf),
    Audio { path: PathBuf, sha256: [u8; 32] },
}

struct ZipMember {
    name: String,
    source: MemberSource,
}

pub(crate) fn export_authorized<T>(
    db_path: &Path,
    run_ids: &[String],
    options: RunDataExportOptions,
    target_path: &Path,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
    authorize_publish: impl FnOnce() -> Result<T>,
) -> Result<(RunDataExportReceipt, T)> {
    validate_run_ids(run_ids)?;
    options.validate()?;
    check_cancel(&cancelled)?;

    let destination = Destination::open(target_path, options.output_kind())?;
    reject_db_alias(&destination, db_path)?;

    let (records, mut skips, audio_by_run, ai_by_run, copy_db_rows) =
        read_export_snapshot(db_path, run_ids, options, &cancelled)?;
    if records.is_empty() {
        return Err(("RUN_DATA_EXPORT_INVALID", "所选运行均缺少有效的导出主记录".into()));
    }
    check_target_audio_aliases(&destination, &audio_by_run)?;

    let staging = tempfile::Builder::new()
        .prefix(".develop-data-export-")
        .tempdir_in(destination.directory.resolved_guid_directory())
        .map_err(failure)?;

    let mut copy_db_file: Option<PathBuf> = None;
    if let Some(tables) = copy_db_rows {
        let path = staging.path().join("copy_data.sqlite3");
        write_copy_database(&path, &tables, &cancelled)?;
        copy_db_file = Some(path);
    }

    let mut packaged_records = Vec::with_capacity(records.len());
    let mut attachment_members: Vec<ZipMember> = Vec::new();
    let mut staged_audio_seq = 0usize;
    let mut slug_allocator = ExportSlugAllocator::new();

    for (idx, primary) in records.into_iter().enumerate() {
        check_cancel(&cancelled)?;
        let sequence = idx + 1;
        let directory = record_directory(sequence, &primary.sn)?;

        let audio = if options.include_audio {
            let rows = audio_by_run.get(&primary.run_id).map(Vec::as_slice).unwrap_or(&[]);
            match prepare_audio_channels(
                &primary,
                rows,
                &mut slug_allocator,
                staging.path(),
                &mut staged_audio_seq,
                &cancelled,
            ) {
                Ok((attached, members)) => {
                    attachment_members.extend(members);
                    attached
                }
                Err(CancelledOrError::Cancelled) => {
                    return Err(("RUN_DATA_EXPORT_CANCELLED", "数据导出已取消".into()));
                }
                Err(CancelledOrError::SoftSkip(reason)) => {
                    let clean_reason = bound_reason(&reason, "audio unavailable");
                    skips.push(SkipEntry {
                        run_id: primary.run_id.clone(),
                        component: "audio",
                        reason: clean_reason.clone(),
                        selection_index: primary.selection_index,
                    });
                    PackagedAudio {
                        selected: true,
                        status: "skipped",
                        reason: Some(clean_reason),
                        directory: None,
                        sample_rate_hz: None,
                        frame_count: None,
                        channels: Vec::new(),
                    }
                }
            }
        } else {
            PackagedAudio {
                selected: false,
                status: "not_selected",
                reason: None,
                directory: None,
                sample_rate_hz: None,
                frame_count: None,
                channels: Vec::new(),
            }
        };

        let current = if options.include_current_csv {
            match prepare_current_csv(&primary.run_id, primary.current_trace_json.as_deref(), &directory) {
                Ok((attached, member)) => {
                    attachment_members.push(member);
                    attached
                }
                Err(reason) => {
                    let clean_reason = bound_reason(&reason, "current unavailable");
                    skips.push(SkipEntry {
                        run_id: primary.run_id.clone(),
                        component: "current",
                        reason: clean_reason.clone(),
                        selection_index: primary.selection_index,
                    });
                    PackagedCurrent {
                        selected: true,
                        status: "skipped",
                        reason: Some(clean_reason),
                        path: None,
                    }
                }
            }
        } else {
            PackagedCurrent {
                selected: false,
                status: "not_selected",
                reason: None,
                path: None,
            }
        };

        let ai = ai_by_run.get(&primary.run_id).cloned().unwrap_or_default();
        packaged_records.push(PackagedRecord {
            sequence,
            primary,
            ai,
            directory,
            audio,
            current,
        });
    }

    let counts = compute_counts(run_ids.len(), &packaged_records, &skips);
    if !options.include_excel
        && !options.include_database
        && counts.audio_files_emitted + counts.current_runs_emitted == 0
    {
        return Err(("RUN_DATA_EXPORT_INVALID", "所选运行没有可导出的有效音频或电流文件".into()));
    }

    let excel_bytes = if options.include_excel {
        let mut path_lists: Vec<Vec<String>> = Vec::with_capacity(packaged_records.len());
        for rec in &packaged_records {
            path_lists.push(rec.audio.channels.iter().map(|ch| ch.path.clone()).collect());
        }
        let excel_rows: Vec<ExcelRecordRow<'_>> = packaged_records
            .iter()
            .zip(path_lists.iter())
            .map(|(rec, audio_paths)| ExcelRecordRow {
                sequence: rec.sequence,
                accepted_at_utc: &rec.primary.accepted_at,
                sn: &rec.primary.sn,
                model: &rec.primary.model,
                result_display: excel_result(&rec.primary.state, rec.primary.judgment.as_deref()),
                judgment_source_display: excel_judgment_source(&rec.primary.judgment_source),
                fault_type: rec.primary.fault_type.as_deref(),
                ai_score: rec.ai.score,
                ai_label: rec.ai.label.as_deref(),
                audio_paths: audio_paths.as_slice(),
            })
            .collect();
        Some(build_excel_workbook(&excel_rows, &cancelled)?)
    } else {
        None
    };

    let mut staged_file = destination.stage()?;
    if options.output_kind() == "xlsx" {
        let payload = excel_bytes.as_ref().expect("excel bytes present");
        staged_file.file.write_all(payload).map_err(failure)?;
        staged_file.file.sync_all().map_err(failure)?;
        staged_file.file.seek(SeekFrom::Start(0)).map_err(failure)?;
        let mut written_bytes = Vec::with_capacity(payload.len());
        staged_file.file.read_to_end(&mut written_bytes).map_err(failure)?;
        validate_xlsx_bytes(&written_bytes, packaged_records.len() + 1)?;
    } else {
        skips.sort_by_key(|skip| (skip.selection_index, skip.component_order()));
        let exported_at = utc_now_string(db_path)?;
        let mut record_manifests: HashMap<String, Vec<u8>> =
            HashMap::with_capacity(packaged_records.len());
        for record in &packaged_records {
            let path = format!("{}/manifest.json", record.directory);
            record_manifests.insert(path, build_record_manifest(record)?);
        }
        let root_manifest = build_export_manifest(
            options,
            &exported_at,
            &counts,
            &packaged_records,
            &skips,
        )?;

        let mut members: Vec<ZipMember> = Vec::new();
        members.push(ZipMember {
            name: ROOT_MANIFEST.into(),
            source: MemberSource::Bytes(root_manifest.clone()),
        });
        if let Some(excel) = excel_bytes {
            members.push(ZipMember {
                name: EXCEL_MEMBER.into(),
                source: MemberSource::Bytes(excel),
            });
        }
        if let Some(db_file) = copy_db_file {
            members.push(ZipMember {
                name: DATABASE_MEMBER.into(),
                source: MemberSource::File(db_file),
            });
        }
        let mut by_prefix: HashMap<String, Vec<ZipMember>> = HashMap::new();
        for member in attachment_members {
            let prefix = member.name.split('/').take(2).collect::<Vec<_>>().join("/");
            by_prefix.entry(prefix).or_default().push(member);
        }
        for record in &packaged_records {
            let manifest_path = format!("{}/manifest.json", record.directory);
            let manifest_bytes = record_manifests
                .get(&manifest_path)
                .expect("record manifest built")
                .clone();
            members.push(ZipMember {
                name: manifest_path,
                source: MemberSource::Bytes(manifest_bytes),
            });
            if let Some(children) = by_prefix.remove(&record.directory) {
                members.extend(children);
            }
            if let Some(audio_dir) = record.audio.directory.as_deref() {
                if let Some(children) = by_prefix.remove(audio_dir) {
                    members.extend(children);
                }
            }
        }
        if !by_prefix.is_empty() {
            return Err(("RUN_DATA_EXPORT_FAILED", "导出包存在未归属附件成员".into()));
        }

        let expected_names: BTreeSet<String> = members.iter().map(|m| m.name.clone()).collect();
        if expected_names.len() != members.len() {
            return Err(("RUN_DATA_EXPORT_FAILED", "导出包存在重复成员路径".into()));
        }
        verify_declared_closure(&root_manifest, &record_manifests, &expected_names)?;

        {
            let mut zip = ZipWriter::new(&mut staged_file.file);
            for member in &members {
                check_cancel(&cancelled)?;
                write_zip_member(&mut zip, member, &cancelled)?;
            }
            zip.finish().map_err(failure)?;
        }
        staged_file.file.sync_all().map_err(failure)?;
        let audio_hashes = members.iter().filter_map(|member| match &member.source {
            MemberSource::Audio { sha256, .. } => Some((member.name.as_str(), *sha256)),
            _ => None,
        }).collect();
        verify_written_zip(
            &mut staged_file.file,
            &expected_names,
            &root_manifest,
            &record_manifests,
            &audio_hashes,
            &cancelled,
        )?;
    }

    drop(staging);
    check_cancel(&cancelled)?;
    let permission = authorize_publish()?;
    check_cancel(&cancelled)?;
    reject_db_alias(&destination, db_path)?;
    check_target_audio_aliases(&destination, &audio_by_run)?;
    destination.publish(staged_file)?;

    Ok((
        RunDataExportReceipt {
            path: target_path.to_owned(),
            output_kind: options.output_kind().to_owned(),
            counts,
        },
        permission,
    ))
}

struct CopyTableData {
    table: &'static str,
    schema_sql: String,
    columns: Vec<String>,
    rows: Vec<Vec<SqlValue>>,
}

fn read_export_snapshot(
    db_path: &Path,
    run_ids: &[String],
    options: RunDataExportOptions,
    cancelled: &impl Fn() -> bool,
) -> Result<(
    Vec<PrimaryRow>,
    Vec<SkipEntry>,
    HashMap<String, Vec<AudioRow>>,
    HashMap<String, AiExportValue>,
    Option<Vec<CopyTableData>>,
)> {
    let mut conn = open_export_read_only(db_path)?;
    let tx = conn.transaction().map_err(failure)?;
    schema_version(&tx).map_err(|(_, msg)| ("RUN_DATA_EXPORT_FAILED", msg))?;

    let selection_index: HashMap<&str, usize> = run_ids
        .iter()
        .enumerate()
        .map(|(idx, id)| (id.as_str(), idx))
        .collect();

    let mut run_matches: HashMap<String, Vec<RawPrimaryRow>> = HashMap::with_capacity(run_ids.len());
    let mut audio_matches: HashMap<String, Vec<AudioRow>> = HashMap::with_capacity(run_ids.len());
    let mut attempt_by_run: HashMap<String, (String, Option<String>, Option<String>)> = HashMap::new();

    for chunk in run_ids.chunks(SQLITE_CHUNK) {
        check_cancel(cancelled)?;
        let placeholders = vec!["?"; chunk.len()].join(",");
        let params: Vec<SqlValue> = chunk.iter().map(|id| SqlValue::Text(id.clone())).collect();

        let sql = format!(
            "SELECT run_id, accepted_at, config_snapshot_json, current_trace_json, state,
                    judgment, judgment_source, fault_type, manual_judgment_revision,
                    judged_at, terminal_code, terminal_at
             FROM main.run WHERE run_id IN ({placeholders})"
        );
        let mut stmt = tx.prepare(&sql).map_err(failure)?;
        let rows = stmt
            .query_map(params_from_iter(&params), |row| {
                Ok(RawPrimaryRow {
                    run_id: row.get(0)?,
                    accepted_at: row.get(1)?,
                    config_snapshot_json: row.get(2)?,
                    current_trace_json: row.get(3)?,
                    state: row.get(4)?,
                    judgment: row.get(5)?,
                    judgment_source: row.get(6)?,
                    fault_type: row.get(7)?,
                    manual_judgment_revision: row.get(8)?,
                    judged_at: row.get(9)?,
                    terminal_code: row.get(10)?,
                    terminal_at: row.get(11)?,
                })
            })
            .map_err(failure)?;
        for row in rows {
            let row = row.map_err(failure)?;
            run_matches.entry(row.run_id.clone()).or_default().push(row);
        }

        let audio_sql = format!(
            "SELECT audio_id, run_id, final_path, container_format, sample_rate_hz,
                    channel_count, frame_count, duration_ms, byte_size,
                    closed_verified_at, created_at, source_kind
             FROM main.audio WHERE run_id IN ({placeholders})"
        );
        let mut audio_stmt = tx.prepare(&audio_sql).map_err(failure)?;
        let a_rows = audio_stmt
            .query_map(params_from_iter(&params), |row| {
                Ok(AudioRow {
                    audio_id: row.get(0)?,
                    run_id: row.get(1)?,
                    final_path: row.get(2)?,
                    container_format: row.get(3)?,
                    sample_rate_hz: row.get(4)?,
                    channel_count: row.get(5)?,
                    frame_count: row.get(6)?,
                    duration_ms: row.get(7)?,
                    byte_size: row.get(8)?,
                    closed_verified_at: row.get(9)?,
                    created_at: row.get(10)?,
                    source_kind: row.get(11)?,
                })
            })
            .map_err(failure)?;
        for row in a_rows {
            let row = row.map_err(failure)?;
            audio_matches.entry(row.run_id.clone()).or_default().push(row);
        }
    }

    if options.include_excel || options.output_kind() == "zip" {
        for chunk in run_ids.chunks(SQLITE_CHUNK) {
            check_cancel(cancelled)?;
            let placeholders = vec!["?"; chunk.len()].join(",");
            let params: Vec<SqlValue> = chunk.iter().map(|id| SqlValue::Text(id.clone())).collect();
            let attempt_sql = format!(
                "SELECT run_id, attempt_id, judgment, result_payload_json
                 FROM main.analysis_attempt
                 WHERE run_id IN ({placeholders}) AND state = 'SUCCEEDED'
                 ORDER BY terminal_at DESC, attempt_id DESC"
            );
            let mut stmt = tx.prepare(&attempt_sql).map_err(failure)?;
            let rows = stmt
                .query_map(params_from_iter(&params), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .map_err(failure)?;
            for row in rows {
                let (run_id, attempt_id, judgment, payload) = row.map_err(failure)?;
                attempt_by_run
                    .entry(run_id)
                    .or_insert((attempt_id, judgment, payload));
            }
        }
    }

    let mut records = Vec::new();
    let mut skips = Vec::new();
    for (idx, run_id) in run_ids.iter().enumerate() {
        check_cancel(cancelled)?;
        let matches = run_matches.remove(run_id).unwrap_or_default();
        if matches.len() != 1 {
            skips.push(SkipEntry {
                run_id: run_id.clone(),
                component: "primary",
                reason: format!("run {run_id} is missing or has duplicate primary facts"),
                selection_index: idx,
            });
            continue;
        }
        let raw = matches.into_iter().next().expect("single primary");
        match validate_primary(raw, idx) {
            Ok(primary) => records.push(primary),
            Err(reason) => skips.push(SkipEntry {
                run_id: run_id.clone(),
                component: "primary",
                reason: bound_reason(&format!("run {run_id} has malformed primary export facts: {reason}"), "primary facts invalid"),
                selection_index: idx,
            }),
        }
    }

    records.sort_by(|a, b| {
        b.accepted_at
            .cmp(&a.accepted_at)
            .then_with(|| b.run_id.cmp(&a.run_id))
    });

    let copy_db_rows = if options.include_database {
        Some(read_copy_tables(&tx, run_ids, &selection_index, cancelled)?)
    } else {
        None
    };

    tx.commit().map_err(failure)?;
    drop(conn);

    let mut ai_by_run = HashMap::new();
    for primary in &records {
        check_cancel(cancelled)?;
        if let Some((attempt_id, judgment, payload)) = attempt_by_run.get(&primary.run_id) {
            let value = resolve_ai_export_value(
                db_path,
                attempt_id,
                judgment.as_deref(),
                payload.as_deref(),
                cancelled,
            );
            ai_by_run.insert(primary.run_id.clone(), value);
        }
    }

    Ok((records, skips, audio_matches, ai_by_run, copy_db_rows))
}

#[derive(Clone, Debug)]
struct RawPrimaryRow {
    run_id: String,
    accepted_at: Option<String>,
    config_snapshot_json: Option<String>,
    current_trace_json: Option<String>,
    state: Option<String>,
    judgment: Option<String>,
    judgment_source: Option<String>,
    fault_type: Option<String>,
    manual_judgment_revision: Option<i64>,
    judged_at: Option<String>,
    terminal_code: Option<String>,
    terminal_at: Option<String>,
}

fn validate_primary(raw: RawPrimaryRow, selection_index: usize) -> std::result::Result<PrimaryRow, String> {
    if !develop_run_id(&raw.run_id) {
        return Err("run ID is invalid".into());
    }
    let accepted_at = raw.accepted_at.ok_or("accepted timestamp is missing")?;
    parse_utc_timestamp(&accepted_at).map_err(|(_, m)| m)?;
    let terminal_at = raw.terminal_at.ok_or("terminal timestamp is missing")?;
    parse_utc_timestamp(&terminal_at).map_err(|(_, m)| m)?;
    let state = raw.state.ok_or("run state is missing")?;
    if !matches!(
        state.as_str(),
        "SUCCEEDED" | "NO_RESULT" | "FAILED" | "CANCELED" | "INTERRUPTED"
    ) {
        return Err("run state is not exportable".into());
    }
    let terminal_code = raw
        .terminal_code
        .filter(|text| !text.is_empty())
        .ok_or("terminal code is invalid")?;
    let _ = terminal_code;
    let judgment_source = raw.judgment_source.ok_or("judgment source is missing")?;
    if !matches!(judgment_source.as_str(), "AUTOMATIC" | "MANUAL" | "NONE") {
        return Err("judgment source is invalid".into());
    }
    if let Some(j) = &raw.judgment {
        if !matches!(j.as_str(), "PASS" | "FAIL") {
            return Err("judgment is invalid".into());
        }
    }
    match judgment_source.as_str() {
        "NONE" => {
            if raw.judgment.is_some()
                || raw.judged_at.is_some()
                || raw.fault_type.is_some()
                || raw.manual_judgment_revision.is_some()
            {
                return Err("empty judgment facts are inconsistent".into());
            }
        }
        "AUTOMATIC" => {
            let judged_at = raw.judged_at.as_deref().ok_or("judgment facts are incomplete")?;
            parse_utc_timestamp(judged_at).map_err(|(_, m)| m)?;
            if raw.judgment.is_none()
                || state != "SUCCEEDED"
                || raw.fault_type.is_some()
                || raw.manual_judgment_revision.is_some()
            {
                return Err("automatic judgment facts are inconsistent".into());
            }
        }
        "MANUAL" => {
            let judged_at = raw.judged_at.as_deref().ok_or("judgment facts are incomplete")?;
            parse_utc_timestamp(judged_at).map_err(|(_, m)| m)?;
            if raw.judgment.is_none() || raw.manual_judgment_revision.is_none_or(|rev| rev <= 0) {
                return Err("manual judgment facts are invalid".into());
            }
            if let Some(fault) = &raw.fault_type {
                if raw.judgment.as_deref() != Some("FAIL") || fault.is_empty() {
                    return Err("fault type is valid only for a manual FAIL judgment".into());
                }
            }
        }
        _ => unreachable!(),
    }

    let (sn, model) = display_identity(raw.config_snapshot_json.as_deref());
    Ok(PrimaryRow {
        run_id: raw.run_id,
        selection_index,
        accepted_at: canonical_utc(&accepted_at)?,
        sn,
        model,
        state,
        judgment: raw.judgment,
        judgment_source,
        fault_type: raw.fault_type,
        config_snapshot_json: raw.config_snapshot_json,
        current_trace_json: raw.current_trace_json,
    })
}

fn canonical_utc(value: &str) -> std::result::Result<String, String> {
    let (year, month, day, hour, minute, second, micros) =
        parse_utc_timestamp(value).map_err(|(_, msg)| msg)?;
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{micros:06}Z"
    ))
}

fn display_identity(snapshot_json: Option<&str>) -> (String, String) {
    let Some(text) = snapshot_json else {
        return (String::new(), String::new());
    };
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return (String::new(), String::new());
    };
    let workorder = &root["workorder"];
    let pick = |keys: [&str; 2]| -> String {
        keys.into_iter()
            .filter_map(|k| workorder.get(k).and_then(Value::as_str))
            .map(|s| s.trim_matches(python_whitespace))
            .find(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned()
    };
    (pick(["sn", "sn_code"]), pick(["model", "product_model"]))
}

fn resolve_ai_export_value(
    db_path: &Path,
    attempt_id: &str,
    attempt_judgment: Option<&str>,
    payload: Option<&str>,
    cancelled: &impl Fn() -> bool,
) -> AiExportValue {
    let Some(payload) = payload else {
        return AiExportValue::default();
    };
    let Ok(parsed_payload) = serde_json::from_str::<Value>(payload) else {
        return AiExportValue::default();
    };
    let root: Value = if parsed_payload.get("schema").and_then(Value::as_str)
        == Some("analysis-result-artifact/v1")
    {
        let expected_judgment = attempt_judgment
            .or_else(|| parsed_payload.get("judgment").and_then(Value::as_str))
            .unwrap_or("");
        let Ok(verified) = read_saved_result::<Value>(
            db_path,
            payload,
            attempt_id,
            expected_judgment,
            MAX_RESULT_READ_BYTES,
            cancelled,
        ) else {
            return AiExportValue::default();
        };
        verified.result
    } else {
        match parsed_payload.get("result") {
            Some(inner) if inner.is_object() => inner.clone(),
            _ => return AiExportValue::default(),
        }
    };

    let Some(result) = root.as_object() else {
        return AiExportValue::default();
    };
    if let Some(review) = result.get("review").and_then(Value::as_object) {
        if let Some(ai_snapshot) = review.get("ai_result") {
            let Some(obj) = ai_snapshot.as_object() else {
                return AiExportValue::default();
            };
            if !matches!(
                obj.get("status").and_then(Value::as_str),
                Some("success" | "partial_fault" | "fault")
            ) {
                return AiExportValue::default();
            }
            return normalize_ai_export(
                obj.get("score").and_then(Value::as_f64),
                obj.get("ai_label").and_then(Value::as_str),
            );
        }
    }
    let score = result.get("ai_score").and_then(Value::as_f64);
    let label = read_legacy_ai_label(db_path, attempt_id);
    normalize_ai_export(score, label.as_deref())
}

fn normalize_ai_export(score: Option<f64>, label: Option<&str>) -> AiExportValue {
    AiExportValue {
        score: score.filter(|value| value.is_finite()),
        label: label
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned),
    }
}

fn read_legacy_ai_label(db_path: &Path, attempt_id: &str) -> Option<String> {
    if !develop_uuid(attempt_id) {
        return None;
    }
    let response_path = db_path.parent()?.join("ai_runs").join(attempt_id).join("response.json");
    let text = fs::read_to_string(response_path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("ai_result")?
        .get("ai_label")?
        .as_str()
        .map(str::to_owned)
}

enum CancelledOrError {
    Cancelled,
    SoftSkip(String),
}

fn prepare_audio_channels(
    primary: &PrimaryRow,
    audio_rows: &[AudioRow],
    slug_allocator: &mut ExportSlugAllocator,
    staging_dir: &Path,
    staged_seq: &mut usize,
    cancelled: &impl Fn() -> bool,
) -> std::result::Result<(PackagedAudio, Vec<ZipMember>), CancelledOrError> {
    let skip = |reason: String| {
        CancelledOrError::SoftSkip(format!(
            "run {} audio attachment is unavailable: {reason}",
            primary.run_id
        ))
    };
    if audio_rows.is_empty() {
        return Err(skip("committed audio is missing".into()));
    }
    if audio_rows.len() > 1 {
        return Err(skip("committed audio facts are duplicated".into()));
    }
    let audio = &audio_rows[0];
    if !develop_uuid(&audio.audio_id) || audio.run_id != primary.run_id {
        return Err(skip("audio identity is invalid".into()));
    }
    let source_path_str = audio
        .final_path
        .as_deref()
        .filter(|p| !p.is_empty() && Path::new(p).is_absolute())
        .ok_or_else(|| skip("audio source path is invalid".into()))?;
    let source_path = Path::new(source_path_str);
    let container_format = audio
        .container_format
        .as_deref()
        .filter(|fmt| matches!(*fmt, "WAV_PCM" | "WAV_IEEE_FLOAT"))
        .ok_or_else(|| skip("audio container is invalid".into()))?;
    let db_sample_rate = u32::try_from(audio.sample_rate_hz.unwrap_or(0))
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| skip("audio sample_rate_hz is invalid".into()))?;
    let db_channels = u16::try_from(audio.channel_count.unwrap_or(0))
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| skip("audio channel_count is invalid".into()))?;
    let db_frames = u64::try_from(audio.frame_count.unwrap_or(0))
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| skip("audio frame_count is invalid".into()))?;
    let source_bytes = audio.byte_size.and_then(|size| u64::try_from(size).ok())
        .filter(|size| *size > 0).ok_or_else(|| skip("audio byte size is invalid".into()))?;
    if audio.duration_ms.is_none_or(|v| v <= 0)
        || audio
            .closed_verified_at
            .as_deref()
            .is_none_or(|ts| parse_utc_timestamp(ts).is_err())
        || audio
            .created_at
            .as_deref()
            .is_none_or(|ts| parse_utc_timestamp(ts).is_err())
    {
        return Err(skip("audio metadata is incomplete".into()));
    }

    let channel_order = parse_channel_order(
        primary.config_snapshot_json.as_deref(),
        db_channels,
    )
    .map_err(skip)?;

    let source_meta = fs::symlink_metadata(source_path)
        .map_err(|_| skip("audio source file is unavailable".into()))?;
    if !source_meta.is_file() || source_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(skip("audio source file is unavailable".into()));
    }

    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(source_path)
        .map_err(|error| skip(format!("audio file open failed: {error}")))?;
    if file.metadata().map_err(|error| skip(error.to_string()))?.len() != source_bytes {
        return Err(skip("source WAV length does not match the registration".into()));
    }
    let (_stream, layout) =
        WavStream::open_raw_layout(&mut file).map_err(|error| skip(error.to_string()))?;
    let expected_encoding = if container_format == "WAV_PCM" {
        Encoding::Pcm
    } else {
        Encoding::Float
    };
    if layout.info.encoding != expected_encoding
        || layout.info.sample_rate != db_sample_rate
        || layout.info.channels != db_channels
        || layout.info.frames != db_frames
    {
        return Err(skip("source WAV sampling facts do not match".into()));
    }

    let captured = audio.source_kind.as_deref() == Some("CAPTURED_AUDIO");
    let header = if captured {
        let mono = WavSpec { sample_rate: db_sample_rate, channels: 1, expected_frames: db_frames };
        match (layout.info.encoding, layout.info.bits_per_sample) {
            (Encoding::Pcm, 16) if mono.pcm16_container().map_err(skip)? == WavContainer::Riff => mono.pcm16_finished_header(),
            (Encoding::Float, 32) => mono.float32_finished_header(),
            _ => return Err(skip("captured WAV must be PCM16 or IEEE Float32 RIFF".into())),
        }
    } else {
        build_mono_wav_header(&layout)
    }.map_err(skip)?;
    let width = usize::from(layout.info.bytes_per_sample);
    let channels_usize = usize::from(layout.info.channels);
    let frame_width = channels_usize * width;
    let base_slug = build_export_base_slug(
        &primary.run_id,
        &primary.sn,
        &primary.accepted_at,
        primary.judgment.as_deref(),
        primary.fault_type.as_deref(),
    )
    .map_err(skip)?;
    let export_slug = slug_allocator.allocate(base_slug);
    let audio_directory = format!("audio/{export_slug}");

    let mut staged_paths = Vec::with_capacity(channels_usize);
    let mut writers = Vec::with_capacity(channels_usize);
    let mut packaged_channels = Vec::with_capacity(channels_usize);
    for (pos_idx, &source_channel) in channel_order.iter().enumerate() {
        *staged_seq += 1;
        let temp_path = staging_dir.join(format!("audio-{:08}.wav", *staged_seq));
        let mut out = File::create(&temp_path).map_err(|e| skip(e.to_string()))?;
        out.write_all(&header)
            .map_err(|e| skip(format!("write mono header failed: {e}")))?;
        staged_paths.push(temp_path);
        writers.push(out);
        packaged_channels.push(PackagedAudioChannel {
            position: pos_idx + 1,
            source_channel,
            path: format!(
                "{audio_directory}/{export_slug}_CH{}.wav",
                u32::from(source_channel) + 1
            ),
        });
    }

    // Hash the held source independently, then rehash the exact bytes traversed
    // during the split (including every byte outside the data chunk).
    let hash_span = |file: &mut File, mut bytes: u64, digest: &mut Sha256| {
        let mut buffer = [0u8; 64 * 1024];
        while bytes > 0 {
            if cancelled() { return Err(CancelledOrError::Cancelled); }
            let n = bytes.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..n]).map_err(|error| skip(error.to_string()))?;
            digest.update(&buffer[..n]);
            bytes -= n as u64;
        }
        Ok(())
    };
    let mut original = Sha256::new();
    file.rewind().map_err(|error| skip(error.to_string()))?;
    hash_span(&mut file, source_bytes, &mut original)?;
    let mut traversed = Sha256::new();
    file.rewind().map_err(|error| skip(error.to_string()))?;
    hash_span(&mut file, layout.data_start, &mut traversed)?;
    let mut channel_hashes = vec![Sha256::new_with_prefix(&header); channels_usize];
    let mut remaining = layout.info.frames;
    let mut interleaved = vec![0u8; AUDIO_FRAME_CHUNK * frame_width];
    let mut mono_bufs: Vec<Vec<u8>> = (0..channels_usize)
        .map(|_| vec![0u8; AUDIO_FRAME_CHUNK * width])
        .collect();

    while remaining > 0 {
        if cancelled() {
            return Err(CancelledOrError::Cancelled);
        }
        let count = remaining.min(AUDIO_FRAME_CHUNK as u64) as usize;
        let payload = &mut interleaved[..count * frame_width];
        file.read_exact(payload)
            .map_err(|_| skip("source WAV sample payload is truncated".into()))?;
        traversed.update(&*payload);
        for (ch, writer) in writers.iter_mut().enumerate() {
            let mono = &mut mono_bufs[ch][..count * width];
            for frame in 0..count {
                let src = frame * frame_width + ch * width;
                let dst = frame * width;
                mono[dst..dst + width].copy_from_slice(&payload[src..src + width]);
            }
            writer
                .write_all(mono)
                .map_err(|e| skip(format!("write mono channel failed: {e}")))?;
            channel_hashes[ch].update(mono);
        }
        remaining -= count as u64;
    }

    let data_end = file.stream_position().map_err(|error| skip(error.to_string()))?;
    let tail = source_bytes.checked_sub(data_end).ok_or_else(|| skip("source WAV length changed".into()))?;
    hash_span(&mut file, tail, &mut traversed)?;
    if original.finalize() != traversed.finalize() || file.read(&mut [0]).map_err(|error| skip(error.to_string()))? != 0 {
        return Err(skip("source WAV changed while splitting the audio".into()));
    }
    let data_size = layout.info.frames * u64::from(layout.info.bytes_per_sample);
    if data_size % 2 != 0 {
        for (writer, digest) in writers.iter_mut().zip(&mut channel_hashes) {
            writer
                .write_all(&[0u8])
                .map_err(|e| skip(format!("write WAV padding failed: {e}")))?;
            digest.update([0u8]);
        }
    }
    for writer in &mut writers {
        writer
            .flush()
            .map_err(|e| skip(format!("flush mono WAV failed: {e}")))?;
    }
    drop(writers);

    let members = packaged_channels
        .iter()
        .zip(staged_paths.into_iter().zip(channel_hashes))
        .map(|(ch, (path, digest))| ZipMember {
            name: ch.path.clone(),
            source: MemberSource::Audio { path, sha256: digest.finalize().into() },
        })
        .collect();

    Ok((
        PackagedAudio {
            selected: true,
            status: "exported",
            reason: None,
            directory: Some(audio_directory),
            sample_rate_hz: Some(layout.info.sample_rate),
            frame_count: Some(layout.info.frames),
            channels: packaged_channels,
        },
        members,
    ))
}

fn build_mono_wav_header(layout: &WavRawLayout) -> std::result::Result<Vec<u8>, String> {
    let mut fmt = layout.fmt_bytes.clone();
    if fmt.len() < 16 {
        return Err("source WAV fmt chunk is truncated".into());
    }
    let tag = u16::from_le_bytes([fmt[0], fmt[1]]);
    let width = u32::from(layout.info.bytes_per_sample);
    let byte_rate = layout
        .info
        .sample_rate
        .checked_mul(width)
        .ok_or("mono byte rate overflow")?;
    fmt[2..4].copy_from_slice(&1u16.to_le_bytes());
    fmt[8..12].copy_from_slice(&byte_rate.to_le_bytes());
    fmt[12..14].copy_from_slice(&(layout.info.bytes_per_sample).to_le_bytes());
    if tag == 0xfffe {
        if fmt.len() < 24 {
            return Err("source WAV extensible fmt chunk is truncated".into());
        }
        fmt[20..24].copy_from_slice(&0u32.to_le_bytes());
    }

    let mut fmt_chunk = Vec::with_capacity(8 + fmt.len() + 1);
    fmt_chunk.extend_from_slice(b"fmt ");
    fmt_chunk.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
    fmt_chunk.extend_from_slice(&fmt);
    if fmt.len() % 2 != 0 {
        fmt_chunk.push(0);
    }

    let fact_chunk = if layout.info.encoding == Encoding::Float {
        let frames_u32 = u32::try_from(layout.info.frames)
            .map_err(|_| "mono IEEE float frame count exceeds RIFF limit")?;
        let mut fact = Vec::with_capacity(12);
        fact.extend_from_slice(b"fact");
        fact.extend_from_slice(&4u32.to_le_bytes());
        fact.extend_from_slice(&frames_u32.to_le_bytes());
        fact
    } else {
        Vec::new()
    };

    let data_size_u64 = layout
        .info
        .frames
        .checked_mul(u64::from(width))
        .ok_or("mono WAV data size overflow")?;
    let data_size = u32::try_from(data_size_u64).map_err(|_| "mono WAV exceeds 4 GiB RIFF limit")?;
    let padded_data = data_size_u64 + (data_size_u64 % 2);
    let riff_size_u64 = 4u64
        + fmt_chunk.len() as u64
        + fact_chunk.len() as u64
        + 8u64
        + padded_data;
    let riff_size = u32::try_from(riff_size_u64).map_err(|_| "mono WAV exceeds 4 GiB RIFF limit")?;

    let mut header = Vec::with_capacity(12 + fmt_chunk.len() + fact_chunk.len() + 8);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&riff_size.to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(&fmt_chunk);
    header.extend_from_slice(&fact_chunk);
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_size.to_le_bytes());
    Ok(header)
}

fn parse_channel_order(
    snapshot_json: Option<&str>,
    channel_count: u16,
) -> std::result::Result<Vec<u16>, String> {
    let text = snapshot_json.ok_or("frozen config snapshot is missing")?;
    let root: Value =
        serde_json::from_str(text).map_err(|_| "frozen config snapshot is invalid JSON")?;
    let mapping = root
        .get("channel_mapping")
        .and_then(Value::as_object)
        .ok_or("channel_mapping is missing")?;
    let schema = mapping.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema == "audio-import-map/v2" {
        let count = mapping
            .get("source_channel_count")
            .and_then(Value::as_u64)
            .and_then(|c| u16::try_from(c).ok())
            .ok_or("import source_channel_count is invalid")?;
        if count != channel_count {
            return Err("audio channel count does not match durable channel order".into());
        }
        return Ok((0..count).collect());
    }
    if schema == "audio-channel-map/v1" {
        let order: Vec<u16> = mapping
            .get("channel_order")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .ok_or("channel_order is invalid")?;
        if order.len() != usize::from(channel_count)
            || order.iter().collect::<BTreeSet<_>>().len() != order.len()
        {
            return Err("audio channel count does not match durable channel order".into());
        }
        return Ok(order);
    }
    Err("unsupported channel_mapping schema".into())
}

fn prepare_current_csv(
    run_id: &str,
    current_trace_json: Option<&str>,
    directory: &str,
) -> std::result::Result<(PackagedCurrent, ZipMember), String> {
    let skip = |reason: &str| format!("run {run_id} current attachment is unavailable: {reason}");
    let raw = current_trace_json.ok_or_else(|| skip("missing"))?;
    let parsed: Value =
        serde_json::from_str(raw).map_err(|_| skip("current trace JSON is invalid"))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| skip("current trace must be an object"))?;
    if obj.len() != 3
        || obj.get("schema").and_then(Value::as_str) != Some("run-current-trace/v1")
        || obj.get("unit").and_then(Value::as_str) != Some("A")
    {
        return Err(skip("current trace schema or unit is invalid"));
    }
    let samples = obj
        .get("samples")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| skip("current samples must be a nonempty array"))?;
    let mut csv = String::from("time_sec,current_a\n");
    let mut previous_time: Option<f64> = None;
    for item in samples {
        let pair = item
            .as_array()
            .filter(|pair| pair.len() == 2)
            .ok_or_else(|| skip("current sample must contain two values"))?;
        let t = pair[0]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| skip("current time_sec is invalid"))?;
        let current = pair[1]
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(|| skip("current_a is invalid"))?;
        if previous_time.is_some_and(|prev| t <= prev) {
            return Err(skip("current samples must be strictly increasing"));
        }
        previous_time = Some(t);
        csv.push_str(&format!("{t},{current}\n"));
    }
    let path = format!("{directory}/current.csv");
    Ok((
        PackagedCurrent {
            selected: true,
            status: "exported",
            reason: None,
            path: Some(path.clone()),
        },
        ZipMember {
            name: path,
            source: MemberSource::Bytes(csv.into_bytes()),
        },
    ))
}

fn read_copy_tables(
    tx: &Transaction<'_>,
    run_ids: &[String],
    selection_index: &HashMap<&str, usize>,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<CopyTableData>> {
    let mut tables = Vec::with_capacity(SOURCE_TABLES.len());
    for table in SOURCE_TABLES {
        check_cancel(cancelled)?;
        let schema_sql: String = tx
            .query_row(
                "SELECT sql FROM main.sqlite_schema WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )
            .optional()
            .map_err(failure)?
            .filter(|sql: &String| !sql.trim().is_empty())
            .ok_or_else(|| ("RUN_DATA_EXPORT_FAILED", format!("缺少源表定义：{table}")))?;
        let mut pragma = tx
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .map_err(failure)?;
        let columns: Vec<String> = pragma
            .query_map([], |row| row.get(1))
            .map_err(failure)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(failure)?;
        let run_col = columns
            .iter()
            .position(|c| c == "run_id")
            .ok_or_else(|| ("RUN_DATA_EXPORT_FAILED", format!("表 {table} 缺少 run_id 列")))?;
        let quoted_cols = columns
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");
        let mut rows: Vec<Vec<SqlValue>> = Vec::new();
        for chunk in run_ids.chunks(SQLITE_CHUNK) {
            check_cancel(cancelled)?;
            let placeholders = vec!["?"; chunk.len()].join(",");
            let params: Vec<SqlValue> = chunk.iter().map(|id| SqlValue::Text(id.clone())).collect();
            let sql = format!("SELECT {quoted_cols} FROM \"{table}\" WHERE run_id IN ({placeholders})");
            let mut stmt = tx.prepare(&sql).map_err(failure)?;
            let mut query_rows = stmt.query(params_from_iter(&params)).map_err(failure)?;
            while let Some(row) = query_rows.next().map_err(failure)? {
                let mut vals = Vec::with_capacity(columns.len());
                for idx in 0..columns.len() {
                    vals.push(row.get::<_, SqlValue>(idx).map_err(failure)?);
                }
                rows.push(vals);
            }
        }
        rows.sort_by(|a, b| {
            let idx_a = match &a[run_col] {
                SqlValue::Text(id) => selection_index.get(id.as_str()).copied().unwrap_or(usize::MAX),
                _ => usize::MAX,
            };
            let idx_b = match &b[run_col] {
                SqlValue::Text(id) => selection_index.get(id.as_str()).copied().unwrap_or(usize::MAX),
                _ => usize::MAX,
            };
            idx_a.cmp(&idx_b).then_with(|| sql_row_sort_key(a).cmp(&sql_row_sort_key(b)))
        });
        tables.push(CopyTableData {
            table,
            schema_sql,
            columns,
            rows,
        });
    }
    Ok(tables)
}

fn sql_row_sort_key(row: &[SqlValue]) -> Vec<String> {
    row.iter()
        .map(|val| match val {
            SqlValue::Null => "None".into(),
            SqlValue::Integer(v) => v.to_string(),
            SqlValue::Real(v) => v.to_string(),
            SqlValue::Text(v) => v.clone(),
            SqlValue::Blob(v) => format!("{v:?}"),
        })
        .collect()
}

fn write_copy_database(
    target_path: &Path,
    tables: &[CopyTableData],
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    let mut conn = Connection::open(target_path).map_err(failure)?;
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys = OFF;
         PRAGMA application_id = {COPY_DB_APPLICATION_ID};
         PRAGMA user_version = {COPY_DB_USER_VERSION};"
    ))
    .map_err(failure)?;
    let tx = conn.transaction().map_err(failure)?;
    for table in tables {
        check_cancel(cancelled)?;
        tx.execute_batch(&table.schema_sql).map_err(failure)?;
        let cols = table
            .columns
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");
        let placeholders = vec!["?"; table.columns.len()].join(", ");
        let insert_sql = format!(
            "INSERT INTO \"{}\" ({cols}) VALUES ({placeholders})",
            table.table
        );
        let mut stmt = tx.prepare(&insert_sql).map_err(failure)?;
        for (idx, row) in table.rows.iter().enumerate() {
            if idx % 200 == 0 {
                check_cancel(cancelled)?;
            }
            stmt.execute(params_from_iter(row.iter())).map_err(failure)?;
        }
    }
    tx.commit().map_err(failure)?;
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(failure)?;
    if integrity != "ok" {
        return Err(("RUN_DATA_EXPORT_FAILED", "数据库副本完整性校验未通过".into()));
    }
    conn.close().map_err(|(_, err)| failure(err))?;
    Ok(())
}

fn compute_counts(
    selected_runs: usize,
    records: &[PackagedRecord],
    skips: &[SkipEntry],
) -> RunDataExportCounts {
    let skipped_runs = skips.iter().filter(|s| s.component == "primary").count();
    RunDataExportCounts {
        selected_runs,
        exported_runs: records.len(),
        skipped_runs,
        audio_runs_emitted: records.iter().filter(|r| r.audio.status == "exported").count(),
        audio_runs_skipped: records.iter().filter(|r| r.audio.status == "skipped").count(),
        audio_files_emitted: records.iter().map(|r| r.audio.channels.len()).sum(),
        current_runs_emitted: records.iter().filter(|r| r.current.status == "exported").count(),
        current_runs_skipped: records.iter().filter(|r| r.current.status == "skipped").count(),
    }
}

fn build_record_manifest(record: &PackagedRecord) -> Result<Vec<u8>> {
    let channels: Vec<Value> = record
        .audio
        .channels
        .iter()
        .map(|ch| {
            json!({
                "position": ch.position,
                "source_channel": ch.source_channel,
                "path": ch.path,
            })
        })
        .collect();
    let doc = json!({
        "schema": "jingcheng-run-export-record/v2",
        "sequence": record.sequence,
        "run": {
            "run_id": record.primary.run_id,
            "accepted_at": record.primary.accepted_at,
            "sn": record.primary.sn,
            "model": record.primary.model,
        },
        "outcome": {
            "result": manifest_result(&record.primary.state, record.primary.judgment.as_deref()),
            "judgment": record.primary.judgment,
            "judgment_source": record.primary.judgment_source,
            "fault_type": record.primary.fault_type,
        },
        "ai": {
            "score": record.ai.score,
            "label": record.ai.label,
        },
        "audio": {
            "selected": record.audio.selected,
            "status": record.audio.status,
            "reason": record.audio.reason,
            "sample_rate_hz": record.audio.sample_rate_hz,
            "frame_count": record.audio.frame_count,
            "channels": channels,
        },
        "current": {
            "selected": record.current.selected,
            "status": record.current.status,
            "reason": record.current.reason,
            "path": record.current.path,
        },
    });
    serde_json::to_vec(&doc).map_err(failure)
}

fn build_export_manifest(
    options: RunDataExportOptions,
    exported_at: &str,
    counts: &RunDataExportCounts,
    records: &[PackagedRecord],
    skips: &[SkipEntry],
) -> Result<Vec<u8>> {
    let record_entries: Vec<Value> = records
        .iter()
        .map(|rec| {
            json!({
                "sequence": rec.sequence,
                "run_id": rec.primary.run_id,
                "directory": rec.directory,
                "manifest": format!("{}/manifest.json", rec.directory),
            })
        })
        .collect();
    let skip_entries: Vec<Value> = skips
        .iter()
        .map(|skip| {
            json!({
                "run_id": skip.run_id,
                "component": skip.component,
                "reason": skip.reason,
            })
        })
        .collect();
    let doc = json!({
        "schema": "jingcheng-run-export-package/v2",
        "exported_at": exported_at,
        "options": {
            "excel": options.include_excel,
            "audio": options.include_audio,
            "database": options.include_database,
            "current_csv": options.include_current_csv,
        },
        "counts": counts,
        "artifacts": {
            "excel": if options.include_excel { Some(EXCEL_MEMBER) } else { None },
            "database": if options.include_database { Some(DATABASE_MEMBER) } else { None },
        },
        "records": record_entries,
        "skips": skip_entries,
    });
    serde_json::to_vec(&doc).map_err(failure)
}

pub(crate) fn verify_declared_closure(
    root_manifest_bytes: &[u8],
    record_manifests: &HashMap<String, Vec<u8>>,
    actual_members: &BTreeSet<String>,
) -> Result<()> {
    let root: Value = serde_json::from_slice(root_manifest_bytes).map_err(failure)?;
    let obj = root
        .as_object()
        .ok_or_else(|| ("RUN_DATA_EXPORT_FAILED", "根清单必须是对象".into()))?;
    if obj.get("schema").and_then(Value::as_str) != Some("jingcheng-run-export-package/v2") {
        return Err(("RUN_DATA_EXPORT_FAILED", "根清单 schema 无效".into()));
    }
    let mut declared = BTreeSet::new();
    declared.insert(ROOT_MANIFEST.to_owned());
    if let Some(artifacts) = obj.get("artifacts").and_then(Value::as_object) {
        for key in ["excel", "database"] {
            if let Some(path) = artifacts.get(key).and_then(Value::as_str) {
                if !declared.insert(path.to_owned()) {
                    return Err(("RUN_DATA_EXPORT_FAILED", "根清单存在重复工件路径".into()));
                }
            }
        }
    }
    let records = obj
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| ("RUN_DATA_EXPORT_FAILED", "根清单缺少 records".into()))?;
    for entry in records {
        let manifest_path = entry["manifest"]
            .as_str()
            .ok_or_else(|| ("RUN_DATA_EXPORT_FAILED", "记录索引缺少 manifest 路径".into()))?;
        let payload = record_manifests
            .get(manifest_path)
            .ok_or_else(|| ("RUN_DATA_EXPORT_FAILED", "缺少记录清单载荷".into()))?;
        if !declared.insert(manifest_path.to_owned()) {
            return Err(("RUN_DATA_EXPORT_FAILED", "记录清单路径重复".into()));
        }
        let rec: Value = serde_json::from_slice(payload).map_err(failure)?;
        if rec["schema"].as_str() != Some("jingcheng-run-export-record/v2")
            || rec["run"]["run_id"] != entry["run_id"]
        {
            return Err(("RUN_DATA_EXPORT_FAILED", "记录清单内容与索引不一致".into()));
        }
        if let Some(channels) = rec["audio"]["channels"].as_array() {
            for ch in channels {
                let p = ch["path"]
                    .as_str()
                    .ok_or_else(|| ("RUN_DATA_EXPORT_FAILED", "音频通道路径无效".into()))?;
                if !valid_two_level_audio_path(p) {
                    return Err(("RUN_DATA_EXPORT_FAILED", "音频通道层级路径无效".into()));
                }
                if !declared.insert(p.to_owned()) {
                    return Err(("RUN_DATA_EXPORT_FAILED", "音频通道路径重复".into()));
                }
            }
        }
        if let Some(curr) = rec["current"]["path"].as_str() {
            if !declared.insert(curr.to_owned()) {
                return Err(("RUN_DATA_EXPORT_FAILED", "电流 CSV 路径重复".into()));
            }
        }
    }
    if &declared != actual_members {
        return Err((
            "RUN_DATA_EXPORT_FAILED",
            "导出 ZIP 成员集合与清单声明不一致".into(),
        ));
    }
    let upper_members: BTreeSet<String> = actual_members.iter().map(|m| m.to_uppercase()).collect();
    if upper_members.len() != actual_members.len() {
        return Err((
            "RUN_DATA_EXPORT_FAILED",
            "导出 ZIP 存在大小写冲突成员路径".into(),
        ));
    }
    Ok(())
}

fn write_zip_member(
    zip: &mut ZipWriter<&mut File>,
    member: &ZipMember,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .large_file(match &member.source {
            MemberSource::Bytes(b) => b.len() as u64 >= u64::from(u32::MAX),
            MemberSource::File(path) | MemberSource::Audio { path, .. } =>
                fs::metadata(path).map_err(failure)?.len() >= u64::from(u32::MAX),
        });
    zip.start_file(&member.name, options).map_err(failure)?;
    match &member.source {
        MemberSource::Bytes(bytes) => {
            for chunk in bytes.chunks(STREAM_CHUNK) {
                check_cancel(cancelled)?;
                zip.write_all(chunk).map_err(failure)?;
            }
        }
        MemberSource::File(path) | MemberSource::Audio { path, .. } => {
            let mut src = File::open(path).map_err(failure)?;
            let mut buf = vec![0u8; STREAM_CHUNK];
            loop {
                check_cancel(cancelled)?;
                let n = src.read(&mut buf).map_err(failure)?;
                if n == 0 {
                    break;
                }
                zip.write_all(&buf[..n]).map_err(failure)?;
            }
        }
    }
    Ok(())
}

fn verify_written_zip(
    file: &mut File,
    expected_names: &BTreeSet<String>,
    root_manifest: &[u8],
    record_manifests: &HashMap<String, Vec<u8>>,
    audio_hashes: &HashMap<&str, [u8; 32]>,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    file.seek(SeekFrom::Start(0)).map_err(failure)?;
    let mut archive = ZipArchive::new(file).map_err(failure)?;
    let mut actual_names = BTreeSet::new();
    let mut actual_upper = HashSet::with_capacity(expected_names.len());
    let mut buf = vec![0u8; STREAM_CHUNK];
    for idx in 0..archive.len() {
        check_cancel(cancelled)?;
        let mut entry = archive.by_index(idx).map_err(failure)?;
        let name = entry.name().to_owned();
        if !actual_names.insert(name.clone()) || !actual_upper.insert(name.to_uppercase()) {
            return Err(("RUN_DATA_EXPORT_FAILED", format!("ZIP 包含重复成员：{name}")));
        }
        if name == ROOT_MANIFEST {
            let mut actual = Vec::new();
            entry.read_to_end(&mut actual).map_err(failure)?;
            if actual != root_manifest {
                return Err(("RUN_DATA_EXPORT_FAILED", "回读的根清单内容不一致".into()));
            }
        } else if let Some(expected) = record_manifests.get(&name) {
            let mut actual = Vec::new();
            entry.read_to_end(&mut actual).map_err(failure)?;
            if &actual != expected {
                return Err(("RUN_DATA_EXPORT_FAILED", "回读的记录清单内容不一致".into()));
            }
        } else {
            let expected = audio_hashes.get(name.as_str());
            let mut digest = expected.map(|_| Sha256::new());
            loop {
                check_cancel(cancelled)?;
                let n = entry.read(&mut buf).map_err(failure)?;
                if n == 0 {
                    break;
                }
                if let Some(digest) = &mut digest { digest.update(&buf[..n]); }
            }
            if let Some((expected, digest)) = expected.zip(digest) {
                if <[u8; 32]>::from(digest.finalize()) != *expected {
                    return Err(failure(format!("ZIP 音频摘要不一致：{name}")));
                }
            }
        }
    }
    if &actual_names != expected_names {
        return Err(("RUN_DATA_EXPORT_FAILED", "ZIP 回读成员集与声明不符".into()));
    }
    Ok(())
}

fn excel_result(state: &str, judgment: Option<&str>) -> &'static str {
    match judgment {
        Some("PASS") => "OK",
        Some("FAIL") => "NG",
        None if state == "NO_RESULT" => "无结果",
        _ => "错误",
    }
}

fn manifest_result(state: &str, judgment: Option<&str>) -> &'static str {
    match judgment {
        Some("PASS") => "OK",
        Some("FAIL") => "NG",
        None if state == "NO_RESULT" => "NO_RESULT",
        _ => "ERROR",
    }
}

fn excel_judgment_source(source: &str) -> &'static str {
    match source {
        "AUTOMATIC" => "自动",
        "MANUAL" => "人工",
        _ => "",
    }
}

fn python_whitespace(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\x1c'..='\x1f')
}

fn sn_segment(sn: &str) -> String {
    let mut segment = String::new();
    for mut character in sn.trim_matches(python_whitespace).chars() {
        if character.is_control() || "<>:\"/\\|?*".contains(character) {
            character = '_';
        }
        if character != '_' || !segment.ends_with('_') {
            segment.push(character);
        }
    }
    let mut segment = segment.trim_end_matches([' ', '.']).to_owned();
    if reserved_windows(segment.split('.').next().unwrap_or("")) {
        segment.insert(0, '_');
    }
    let segment: String = segment.chars().take(48).collect();
    let segment = segment.trim_end_matches([' ', '.']);
    if segment.is_empty() {
        "无SN".into()
    } else {
        segment.into()
    }
}

fn reserved_windows(stem: &str) -> bool {
    let upper = stem.to_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper
                .strip_prefix(prefix)
                .is_some_and(|tail| matches!(tail.as_bytes(), [b'1'..=b'9']))
        })
}

fn record_directory(sequence: usize, sn: &str) -> Result<String> {
    if !(1..=999_999).contains(&sequence) {
        return Err(invalid("导出记录序号超出支持范围"));
    }
    Ok(format!("records/{sequence:06}_{}", sn_segment(sn)))
}

fn bound_reason(text: &str, fallback: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        fallback.into()
    } else {
        trimmed.chars().take(500).collect()
    }
}

fn open_export_read_only(path: &Path) -> Result<Connection> {
    if !path.is_absolute() {
        return Err(invalid("需要绝对数据库路径"));
    }
    let meta = fs::symlink_metadata(path).map_err(failure)?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(invalid("运行数据库路径不是普通文件"));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(failure)?;
    conn.busy_timeout(std::time::Duration::from_millis(50))
        .map_err(failure)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 32 * 1024 * 1024);
    conn.pragma_update(Some(rusqlite::DatabaseName::Main), "query_only", true)
        .map_err(failure)?;
    Ok(conn)
}

fn utc_now_string(db_path: &Path) -> Result<String> {
    let conn = open_export_read_only(db_path)?;
    let (date, micros) = timestamp_parts(&conn, SystemTime::now(), 0).map_err(failure)?;
    Ok(format!("{date}.{micros:06}Z"))
}

fn reject_db_alias(dest: &Destination, db_path: &Path) -> Result<()> {
    let mut blocked = vec![db_path.to_path_buf()];
    if let Some(name) = db_path.file_name().and_then(OsStr::to_str) {
        if let Some(parent) = db_path.parent() {
            blocked.push(parent.join(format!("{name}-wal")));
            blocked.push(parent.join(format!("{name}-shm")));
        }
    }
    for candidate in blocked {
        if paths_alias(dest, &candidate)? {
            return Err(invalid("导出目标不能覆盖运行数据库文件"));
        }
    }
    Ok(())
}

fn check_target_audio_aliases(
    dest: &Destination,
    audio_by_run: &HashMap<String, Vec<AudioRow>>,
) -> Result<()> {
    for rows in audio_by_run.values() {
        for row in rows {
            if let Some(src) = row.final_path.as_deref() {
                if paths_alias(dest, Path::new(src))? {
                    return Err(invalid("导出目标不能覆盖所选源 WAV 文件"));
                }
            }
        }
    }
    Ok(())
}

fn paths_alias(dest: &Destination, candidate: &Path) -> Result<bool> {
    if dest
        .logical
        .to_string_lossy()
        .eq_ignore_ascii_case(&candidate.to_string_lossy())
        || dest
            .physical
            .to_string_lossy()
            .eq_ignore_ascii_case(&candidate.to_string_lossy())
    {
        return Ok(true);
    }
    if let (Ok(target_file), Ok(cand_file)) = (
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&dest.physical),
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(candidate),
    ) {
        if let (Ok(id_a), Ok(id_b)) = (file_identity(&target_file), file_identity(&cand_file)) {
            return Ok(id_a == id_b);
        }
    }
    Ok(false)
}

struct Destination {
    directory: AnchoredDirectory,
    logical: PathBuf,
    physical: PathBuf,
}

impl Destination {
    fn open(path: &Path, expected_ext: &str) -> Result<Self> {
        let leaf = path
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|leaf| {
                leaf.encode_utf16().count() <= 255
                    && !leaf
                        .chars()
                        .any(|ch| ch.is_control() || "<>:\"/\\|?*".contains(ch))
                    && !reserved_windows(leaf.split('.').next().unwrap_or("").trim_end())
            })
            .ok_or_else(|| invalid("导出文件名无效"))?;
        if !path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(expected_ext))
        {
            return Err(invalid(&format!("导出位置需要 .{expected_ext} 文件名")));
        }
        let parent = path.parent().ok_or_else(|| invalid("导出文件缺少父目录"))?;
        let directory = AnchoredDirectory::open(parent).map_err(failure)?;
        let physical = directory.resolved_guid_directory().join(leaf);
        match fs::symlink_metadata(&physical) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(failure(error)),
            Ok(meta) => {
                if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(invalid("导出目标不是可覆盖的普通文件"));
                }
            }
        }
        Ok(Self {
            directory,
            logical: path.to_owned(),
            physical,
        })
    }

    fn stage(&self) -> Result<StagedExport> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(failure)?;
        let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let path = self
            .directory
            .resolved_guid_directory()
            .join(format!(".develop-data-export-{hex}.part"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .map_err(failure)?;
        Ok(StagedExport {
            file,
            published: false,
        })
    }

    fn publish(&self, mut staged: StagedExport) -> Result<()> {
        let identity = file_identity(&staged.file)?;
        let name: Vec<_> = self.physical.as_os_str().encode_wide().collect();
        let size = std::mem::size_of::<FILE_RENAME_INFO>() + name.len() * 2;
        let mut storage = vec![0u64; size.div_ceil(8)];
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        let renamed = unsafe {
            (*info).Anonymous.ReplaceIfExists = true;
            (*info).FileNameLength = (name.len() * 2) as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
                name.len(),
            );
            SetFileInformationByHandle(
                staged.file.as_raw_handle(),
                FileRenameInfo,
                info.cast(),
                size as u32,
            )
        };
        if renamed == 0 {
            return Err(failure(io::Error::last_os_error()));
        }
        staged.published = true;
        let verify = || -> Result<()> {
            let probe = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.logical)
                .map_err(failure)?;
            if file_identity(&probe)? != identity || file_identity(&staged.file)? != identity {
                return Err(invalid("导出位置与已验证文件身份不符"));
            }
            staged.file.sync_all().map_err(failure)
        };
        verify().map_err(|(_, detail)| ("RUN_DATA_EXPORT_UNCERTAIN", detail))
    }
}

struct StagedExport {
    file: File,
    published: bool,
}

impl Drop for StagedExport {
    fn drop(&mut self) {
        if !self.published {
            let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&delete as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                );
            }
        }
    }
}

fn file_identity(file: &File) -> Result<(u64, [u8; 16])> {
    let meta = file.metadata().map_err(failure)?;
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
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !read
        || standard.Directory
        || standard.DeletePending
        || standard.NumberOfLinks != 1
    {
        return Err(invalid("导出文件不是可验证的独立普通文件"));
    }
    Ok((id.VolumeSerialNumber, id.FileId.Identifier))
}

fn check_cancel(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        Err(("RUN_DATA_EXPORT_CANCELLED", "数据导出已取消".into()))
    } else {
        Ok(())
    }
}

fn invalid(message: &str) -> (&'static str, String) {
    ("RUN_DATA_EXPORT_INVALID", message.into())
}

fn failure(error: impl std::fmt::Display) -> (&'static str, String) {
    ("RUN_DATA_EXPORT_FAILED", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    const RUN1: &str = "12345678-1234-4321-8234-123456784101";
    const RUN2: &str = "12345678-1234-4321-8234-123456784102";
    const RUN3: &str = "12345678-1234-4321-8234-123456784103";
    const AUDIO1: &str = "12345678-1234-4321-8234-123456784201";
    const AUDIO2: &str = "12345678-1234-4321-8234-123456784202";
    const ATT1: &str = "12345678-1234-4321-8234-123456784301";
    const ATT2: &str = "12345678-1234-4321-8234-123456784302";

    fn create_run_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688;
             PRAGMA user_version=3;
             CREATE TABLE run (
                 run_id TEXT PRIMARY KEY,
                 ingress_kind TEXT,
                 trigger_source TEXT,
                 config_id INTEGER,
                 hardware_id INTEGER,
                 config_snapshot_json TEXT,
                 current_trace_json TEXT,
                 state TEXT,
                 judgment TEXT,
                 judgment_source TEXT,
                 fault_type TEXT,
                 causal_revision INTEGER,
                 manual_judgment_revision INTEGER,
                 judged_at TEXT,
                 terminal_code TEXT,
                 terminal_summary TEXT,
                 accepted_at TEXT,
                 terminal_at TEXT,
                 updated_at TEXT
             );
             CREATE TABLE audio (
                 audio_id TEXT PRIMARY KEY,
                 run_id TEXT UNIQUE,
                 source_kind TEXT,
                 container_format TEXT,
                 sample_rate_hz INTEGER,
                 channel_count INTEGER,
                 frame_count INTEGER,
                 duration_ms INTEGER,
                 byte_size INTEGER,
                 closed_verified_at TEXT,
                 final_path TEXT,
                 created_at TEXT
             );
             CREATE TABLE analysis_attempt (
                 attempt_id TEXT PRIMARY KEY,
                 run_id TEXT,
                 audio_id TEXT,
                 attempt_kind TEXT,
                 state TEXT,
                 judgment TEXT,
                 error_code TEXT,
                 queued_at TEXT,
                 started_at TEXT,
                 terminal_at TEXT,
                 result_payload_json TEXT
             );",
        )
        .unwrap();
        conn
    }

    fn write_pcm24_stereo_wav(path: &Path, rate: u32, frames: u32) {
        let channels: u16 = 2;
        let bytes_per_sample: u16 = 3;
        let block_align = channels * bytes_per_sample;
        let byte_rate = rate * u32::from(block_align);
        let data_size = frames * u32::from(block_align);
        let riff_size = 36 + data_size;
        let mut bytes = Vec::with_capacity(44 + data_size as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&riff_size.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&byte_rate.to_le_bytes());
        bytes.extend_from_slice(&block_align.to_le_bytes());
        bytes.extend_from_slice(&24u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_size.to_le_bytes());
        for i in 0..frames {
            bytes.extend_from_slice(&[(i & 0xff) as u8, 0x11, 0x22]);
            bytes.extend_from_slice(&[((i + 1) & 0xff) as u8, 0x33, 0x44]);
        }
        fs::write(path, bytes).unwrap();
    }

    fn write_float32_stereo_wav(path: &Path, rate: u32, frames: u32) {
        let channels: u16 = 2;
        let bytes_per_sample: u16 = 4;
        let block_align = channels * bytes_per_sample;
        let byte_rate = rate * u32::from(block_align);
        let data_size = frames * u32::from(block_align);
        let riff_size = 36 + data_size;
        let mut bytes = Vec::with_capacity(44 + data_size as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&riff_size.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&3u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&byte_rate.to_le_bytes());
        bytes.extend_from_slice(&block_align.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_size.to_le_bytes());
        for i in 0..frames {
            bytes.extend_from_slice(&(i as f32 * 0.01).to_le_bytes());
            bytes.extend_from_slice(&(-(i as f32) * 0.02).to_le_bytes());
        }
        fs::write(path, bytes).unwrap();
    }

    fn setup_mixed_export_fixture(root: &Path) -> PathBuf {
        let data_dir = root.join("data");
        fs::create_dir_all(data_dir.join("run_audio")).unwrap();
        fs::create_dir_all(data_dir.join("ai_runs").join(ATT2)).unwrap();
        let db_path = data_dir.join("run_v2.db");
        let conn = create_run_db(&db_path);

        let wav1 = data_dir.join("run_audio").join("imported_24.wav");
        write_pcm24_stereo_wav(&wav1, 48000, 128);
        let wav2 = data_dir.join("run_audio").join("captured_f32.wav");
        write_float32_stereo_wav(&wav2, 48000, 64);

        let snap1 = json!({
            "schema": "analysis-input/v1",
            "workorder": {"sn": "SN-IMPORT-1", "model": "M-24"},
            "channel_mapping": {
                "schema": "audio-import-map/v2",
                "source_channel_count": 2,
                "assignments": [
                    {"wav_channel_index": 0, "mode": "config", "channel_index": 0},
                    {"wav_channel_index": 1, "mode": "chart", "channel_index": null}
                ]
            }
        });
        let snap2 = json!({
            "schema": "analysis-input/v1",
            "workorder": {"sn_code": "SN-CAP-2", "product_model": "M-CAP"},
            "channel_mapping": {
                "schema": "audio-channel-map/v1",
                "channel_order": [2, 0]
            }
        });
        let trace2 = json!({"schema":"run-current-trace/v1","unit":"A","samples":[[0.0,1.25],[0.5,1.75]]});

        conn.execute(
            "INSERT INTO run VALUES (?1,'IMPORTED','IMPORT',1,NULL,?2,NULL,'SUCCEEDED','PASS','AUTOMATIC',NULL,1,NULL,'2026-11-22T01:00:05.000000Z','COMPLETED',NULL,'2026-11-22T01:00:01.000000Z','2026-11-22T01:00:05.000000Z','2026-11-22T01:00:05.000000Z')",
            params![RUN1, snap1.to_string()],
        ).unwrap();
        conn.execute(
            "INSERT INTO run VALUES (?1,'CAPTURED','PLC',2,9,?2,?3,'SUCCEEDED','FAIL','MANUAL','轴承异响',1,2,'2026-11-22T02:00:05.000000Z','COMPLETED',NULL,'2026-11-22T02:00:01.000000Z','2026-11-22T02:00:05.000000Z','2026-11-22T02:00:05.000000Z')",
            params![RUN2, snap2.to_string(), trace2.to_string()],
        ).unwrap();
        conn.execute(
            "INSERT INTO audio VALUES (?1,?2,'IMPORTED_SOURCE','WAV_PCM',48000,2,128,3,?3,'2026-11-22T01:00:02.000000Z',?4,'2026-11-22T01:00:02.000000Z')",
            params![AUDIO1, RUN1, fs::metadata(&wav1).unwrap().len() as i64, wav1.to_string_lossy().as_ref()],
        ).unwrap();
        conn.execute(
            "INSERT INTO audio VALUES (?1,?2,'CAPTURED_AUDIO','WAV_IEEE_FLOAT',48000,2,64,2,?3,'2026-11-22T02:00:02.000000Z',?4,'2026-11-22T02:00:02.000000Z')",
            params![AUDIO2, RUN2, fs::metadata(&wav2).unwrap().len() as i64, wav2.to_string_lossy().as_ref()],
        ).unwrap();

        let att1_payload = json!({
            "judgment": "PASS",
            "result": {
                "review": {
                    "ai_result": {"status": "success", "score": 0.92, "ai_label": "正常电机"}
                }
            }
        });
        let att2_payload = json!({
            "judgment": "FAIL",
            "result": { "ai_score": 0.15 }
        });
        conn.execute(
            "INSERT INTO analysis_attempt VALUES (?1,?2,?3,'INITIAL','SUCCEEDED','PASS',NULL,'2026-11-22T01:00:02.000000Z','2026-11-22T01:00:03.000000Z','2026-11-22T01:00:04.000000Z',?4)",
            params![ATT1, RUN1, AUDIO1, att1_payload.to_string()],
        ).unwrap();
        conn.execute(
            "INSERT INTO analysis_attempt VALUES (?1,?2,?3,'INITIAL','SUCCEEDED','FAIL',NULL,'2026-11-22T02:00:02.000000Z','2026-11-22T02:00:03.000000Z','2026-11-22T02:00:04.000000Z',?4)",
            params![ATT2, RUN2, AUDIO2, att2_payload.to_string()],
        ).unwrap();
        fs::write(
            data_dir.join("ai_runs").join(ATT2).join("response.json"),
            r#"{"ai_result":{"ai_label":"异响标签"}}"#,
        ).unwrap();
        db_path
    }

    #[test]
    fn multi_ai_excel_exports_only_the_headline_and_aggregate_label() {
        let dir = tempfile::tempdir().unwrap();
        let db = setup_mixed_export_fixture(dir.path());
        let conn = Connection::open(&db).unwrap();
        for (status, score, label, exported) in [
            ("success", Some(0.48), "PASS", true),
            ("partial_fault", Some(0.862), "FAIL", true),
            ("fault", None, "FAIL", true),
            ("skipped", Some(0.99), "PASS", false),
            ("unknown", Some(0.99), "PASS", false),
        ] {
            let payload = json!({"judgment":"FAIL","result":{"review":{"ai_result":{
                "status":status, "score":score, "ai_label":label,
                "models":[{"score":0.31,"ai_label":"advisory"}]
            }}}});
            conn.execute(
                "UPDATE analysis_attempt SET result_payload_json=?1 WHERE attempt_id=?2",
                params![payload.to_string(), ATT2],
            )
            .unwrap();
            let target = dir.path().join(format!("{status}.xlsx"));
            export_authorized(
                &db,
                &[RUN2.into()],
                RunDataExportOptions {
                    include_excel: true,
                    include_audio: false,
                    include_database: false,
                    include_current_csv: false,
                },
                &target,
                || false,
                || Ok(()),
            )
            .unwrap();
            let mut zip = ZipArchive::new(File::open(target).unwrap()).unwrap();
            let mut sheet = String::new();
            zip.by_name("xl/worksheets/sheet1.xml")
                .unwrap()
                .read_to_string(&mut sheet)
                .unwrap();
            let expected_score = match score.filter(|_| exported) {
                Some(score) => format!(r#"<c r="H2" s="2"><v>{score}</v></c>"#),
                None => r#"<c r="H2" s="2"/>"#.to_owned(),
            };
            let expected_label = if exported {
                format!(r#"<c r="I2" t="inlineStr" s="2"><is><t>{label}</t></is></c>"#)
            } else {
                r#"<c r="I2" s="2"/>"#.to_owned()
            };
            assert!(
                sheet.contains(&expected_score),
                "{status}: expected {expected_score}"
            );
            assert!(
                sheet.contains(&expected_label),
                "{status}: expected {expected_label}"
            );
        }
    }

    #[test]
    fn archive_preserves_captured_float_payload_with_a_canonical_mono_header() {
        let dir = tempfile::tempdir().unwrap();
        let db = setup_mixed_export_fixture(dir.path());
        let output = dir.path().join("float.zip");
        export_authorized(&db, &[RUN2.into()], RunDataExportOptions {
            include_excel:false, include_audio:true, include_database:false, include_current_csv:false,
        }, &output, || false, || Ok(())).unwrap();
        let mut zip = ZipArchive::new(File::open(output).unwrap()).unwrap();
        let slug = "SN-CAP-2_20261122_100001_784102_轴承异响";
        let path = format!("audio/{slug}/{slug}_CH3.wav");
        let mut wav = Vec::new();
        zip.by_name(&path).unwrap().read_to_end(&mut wav).unwrap();
        assert_eq!(&wav[38..42], b"fact");
        assert_eq!(&wav[46..50], &64u32.to_le_bytes());
        let expected: Vec<_> = (0..64).flat_map(|i| (i as f32 * 0.01).to_le_bytes()).collect();
        assert_eq!(&wav[58..], expected);
    }

    #[test]
    fn exports_mixed_zip_with_excel_db_current_ai_and_soft_skips_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = setup_mixed_export_fixture(dir.path());

        let target_zip = dir.path().join("out.zip");
        // Pre-create file to verify user-confirmed overwrite works.
        fs::write(&target_zip, b"old placeholder").unwrap();

        let opts = RunDataExportOptions {
            include_excel: true,
            include_audio: true,
            include_database: true,
            include_current_csv: true,
        };
        let (receipt, ()) = export_authorized(
            &db_path,
            &[RUN1.into(), RUN2.into(), RUN3.into()],
            opts,
            &target_zip,
            || false,
            || Ok(()),
        )
        .unwrap();

        assert_eq!(receipt.output_kind, "zip");
        assert_eq!(receipt.counts.selected_runs, 3);
        assert_eq!(receipt.counts.exported_runs, 2);
        assert_eq!(receipt.counts.skipped_runs, 1);
        assert_eq!(receipt.counts.audio_runs_emitted, 2);
        assert_eq!(receipt.counts.audio_files_emitted, 4);
        assert_eq!(receipt.counts.current_runs_emitted, 1);
        assert_eq!(receipt.counts.current_runs_skipped, 1);

        let mut zip = ZipArchive::new(File::open(&target_zip).unwrap()).unwrap();
        let mut manifest_str = String::new();
        zip.by_name("export_manifest.json").unwrap().read_to_string(&mut manifest_str).unwrap();
        let manifest: Value = serde_json::from_str(&manifest_str).unwrap();
        // Sorted descending by accepted_at: RUN2 first (seq 1), RUN1 second (seq 2)
        assert_eq!(manifest["records"][0]["run_id"], RUN2);
        assert_eq!(manifest["records"][1]["run_id"], RUN1);
        assert_eq!(manifest["artifacts"]["excel"], "检测记录.xlsx");
        assert_eq!(manifest["artifacts"]["database"], "copy_data.sqlite3");

        let slug2 = "SN-CAP-2_20261122_100001_784102_轴承异响";
        let slug1 = "SN-IMPORT-1_20261122_090001_784101_OK";
        let mut rec1_str = String::new();
        zip.by_name("records/000001_SN-CAP-2/manifest.json").unwrap().read_to_string(&mut rec1_str).unwrap();
        let rec1: Value = serde_json::from_str(&rec1_str).unwrap();
        assert_eq!(rec1["ai"]["score"], 0.15);
        assert_eq!(rec1["ai"]["label"], "异响标签");
        assert_eq!(rec1["audio"]["channels"][0]["path"], format!("audio/{slug2}/{slug2}_CH3.wav"));
        assert_eq!(rec1["audio"]["channels"][1]["path"], format!("audio/{slug2}/{slug2}_CH1.wav"));

        let mut rec2_str = String::new();
        zip.by_name("records/000002_SN-IMPORT-1/manifest.json").unwrap().read_to_string(&mut rec2_str).unwrap();
        let rec2: Value = serde_json::from_str(&rec2_str).unwrap();
        assert_eq!(rec2["audio"]["channels"][0]["path"], format!("audio/{slug1}/{slug1}_CH1.wav"));
        assert_eq!(rec2["audio"]["channels"][1]["path"], format!("audio/{slug1}/{slug1}_CH2.wav"));

        let mut curr_str = String::new();
        zip.by_name("records/000001_SN-CAP-2/current.csv").unwrap().read_to_string(&mut curr_str).unwrap();
        assert_eq!(curr_str, "time_sec,current_a\n0,1.25\n0.5,1.75\n");

        // Verify Excel-only mode
        let target_xlsx = dir.path().join("summary.xlsx");
        let (xlsx_receipt, ()) = export_authorized(
            &db_path,
            &[RUN1.into(), RUN2.into()],
            RunDataExportOptions {
                include_excel: true,
                include_audio: false,
                include_database: false,
                include_current_csv: false,
            },
            &target_xlsx,
            || false,
            || Ok(()),
        ).unwrap();
        assert_eq!(xlsx_receipt.output_kind, "xlsx");
        validate_xlsx_bytes(&fs::read(&target_xlsx).unwrap(), 3).unwrap();
    }

    #[test]
    fn data_export_handles_readable_ids_reserved_names_and_case_insensitive_slug_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        fs::create_dir_all(data_dir.join("run_audio")).unwrap();
        let db_path = data_dir.join("run_v2.db");
        let conn = create_run_db(&db_path);

        let wav = data_dir.join("run_audio").join("stereo.wav");
        write_float32_stereo_wav(&wav, 48000, 32);
        let wav_len = fs::metadata(&wav).unwrap().len() as i64;
        let wav_path_str = wav.to_string_lossy().into_owned();

        let cases = [
            (
                "sn-dup_20261203_083015_A3F9K2",
                "12345678-1234-4321-8234-123456785001",
                "sn-dup",
                "2026-12-03T00:30:17.000000Z",
                "PASS",
                "AUTOMATIC",
                None::<&str>,
                None::<i64>,
            ),
            (
                "SN-DUP_20261203_083015_A3F9K2",
                "12345678-1234-4321-8234-123456785002",
                "SN-DUP",
                "2026-12-03T00:30:16.000000Z",
                "PASS",
                "AUTOMATIC",
                None,
                None,
            ),
            (
                "NOSN_20261203_083015_B4G8M1",
                "12345678-1234-4321-8234-123456785003",
                "CON",
                "2026-12-03T00:30:15.000000Z",
                "FAIL",
                "MANUAL",
                Some("轴伤音"),
                Some(1),
            ),
        ];

        let mut run_ids = Vec::new();
        for (run_id, audio_id, sn, accepted_at, judgment, source, fault, rev) in cases {
            let snap = json!({
                "schema": "analysis-input/v1",
                "workorder": {"sn": sn, "model": "M-1"},
                "channel_mapping": {"schema": "audio-channel-map/v1", "channel_order": [0, 1]}
            });
            conn.execute(
                "INSERT INTO run VALUES (?1,'CAPTURED','MANUAL',1,1,?2,NULL,'SUCCEEDED',?3,?4,?5,1,?6,?7,'COMPLETED',NULL,?7,?7,?7)",
                params![run_id, snap.to_string(), judgment, source, fault, rev, accepted_at],
            ).unwrap();
            conn.execute(
                "INSERT INTO audio VALUES (?1,?2,'CAPTURED_AUDIO','WAV_IEEE_FLOAT',48000,2,32,1,?3,?4,?5,?4)",
                params![audio_id, run_id, wav_len, accepted_at, wav_path_str],
            ).unwrap();
            run_ids.push(run_id.to_owned());
        }
        drop(conn);

        let target_zip = dir.path().join("dedup-data.zip");
        let (receipt, ()) = export_authorized(
            &db_path,
            &run_ids,
            RunDataExportOptions {
                include_excel: true,
                include_audio: true,
                include_database: false,
                include_current_csv: false,
            },
            &target_zip,
            || false,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(receipt.counts.audio_files_emitted, 6);

        let mut zip = ZipArchive::new(File::open(&target_zip).unwrap()).unwrap();
        let expected_slugs = [
            "sn-dup_20261203_083015_A3F9K2_OK",
            "SN-DUP_20261203_083015_A3F9K2_OK_2",
            "DEV_CON_20261203_083015_B4G8M1_轴伤音",
        ];
        for slug in expected_slugs {
            for ch in [1, 2] {
                let member = format!("audio/{slug}/{slug}_CH{ch}.wav");
                assert!(zip.by_name(&member).is_ok(), "missing {member}");
            }
        }
    }

    #[test]
    fn verify_declared_closure_rejects_legacy_audio_paths_and_case_collisions() {
        let root = serde_json::to_vec(&json!({
            "schema": "jingcheng-run-export-package/v2",
            "artifacts": {"excel": null, "database": null},
            "records": [
                {"sequence": 1, "run_id": RUN1, "directory": "records/000001_a", "manifest": "records/000001_a/manifest.json"},
                {"sequence": 2, "run_id": RUN2, "directory": "records/000002_b", "manifest": "records/000002_b/manifest.json"}
            ]
        })).unwrap();

        let legacy_rec1 = serde_json::to_vec(&json!({
            "schema": "jingcheng-run-export-record/v2",
            "run": {"run_id": RUN1},
            "audio": {"channels": [{"position": 1, "source_channel": 0, "path": "records/000001_a/audio/CH1.wav"}]},
            "current": {"path": null}
        })).unwrap();
        let rec2_ok = serde_json::to_vec(&json!({
            "schema": "jingcheng-run-export-record/v2",
            "run": {"run_id": RUN2},
            "audio": {"channels": [{"position": 1, "source_channel": 0, "path": "audio/slug2_OK/slug2_OK_CH1.wav"}]},
            "current": {"path": null}
        })).unwrap();
        let mut manifests = HashMap::from([
            ("records/000001_a/manifest.json".to_owned(), legacy_rec1),
            ("records/000002_b/manifest.json".to_owned(), rec2_ok),
        ]);
        let members = BTreeSet::from([
            "export_manifest.json".to_owned(),
            "records/000001_a/manifest.json".to_owned(),
            "records/000002_b/manifest.json".to_owned(),
            "records/000001_a/audio/CH1.wav".to_owned(),
            "audio/slug2_OK/slug2_OK_CH1.wav".to_owned(),
        ]);
        assert!(verify_declared_closure(&root, &manifests, &members).is_err());

        let case_a = serde_json::to_vec(&json!({
            "schema": "jingcheng-run-export-record/v2",
            "run": {"run_id": RUN1},
            "audio": {"channels": [{"position": 1, "source_channel": 0, "path": "audio/slug_ok/slug_ok_CH1.wav"}]},
            "current": {"path": null}
        })).unwrap();
        let case_b = serde_json::to_vec(&json!({
            "schema": "jingcheng-run-export-record/v2",
            "run": {"run_id": RUN2},
            "audio": {"channels": [{"position": 1, "source_channel": 0, "path": "audio/SLUG_OK/SLUG_OK_CH1.wav"}]},
            "current": {"path": null}
        })).unwrap();
        manifests.insert("records/000001_a/manifest.json".to_owned(), case_a);
        manifests.insert("records/000002_b/manifest.json".to_owned(), case_b);
        let case_members = BTreeSet::from([
            "export_manifest.json".to_owned(),
            "records/000001_a/manifest.json".to_owned(),
            "records/000002_b/manifest.json".to_owned(),
            "audio/slug_ok/slug_ok_CH1.wav".to_owned(),
            "audio/SLUG_OK/SLUG_OK_CH1.wav".to_owned(),
        ]);
        assert!(verify_declared_closure(&root, &manifests, &case_members).is_err());
    }
}
