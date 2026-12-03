//! General single and batch deletion for develop run_v2.db archives.
//!
//! Deletes rows in strict foreign-key order inside short immediate SQLite
//! transactions (`analysis_attempt` -> `audio` -> `run`), rejects ACTIVE runs
//! or active analysis attempts, aborts cleanly on uncertain commit outcomes,
//! and removes committed WAV, journal sidecar (.JCR/.import-*), and zlib
//! result artifacts from disk after commit without touching PLC audit tables.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use rusqlite::{limits::Limit, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

use crate::develop_run_history::schema_version;
use crate::develop_run_judgment::develop_run_id;

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

pub(crate) const MAX_DELETE_RUNS: usize = 1_000;
const ARTIFACT_SCHEMA: &str = "analysis-result-artifact/v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteRequest {
    run_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DeleteItemOutcome {
    pub(crate) run_id: String,
    pub(crate) status: String,
    pub(crate) database_committed: bool,
    pub(crate) message: String,
    pub(crate) residual_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DeleteBatchReport {
    pub(crate) deleted_run_ids: Vec<String>,
    pub(crate) partial_run_ids: Vec<String>,
    pub(crate) rejected_run_ids: Vec<String>,
    pub(crate) not_found_run_ids: Vec<String>,
    pub(crate) unattempted_run_ids: Vec<String>,
    pub(crate) restart_required: bool,
    pub(crate) items: Vec<DeleteItemOutcome>,
}

struct CleanupTargets {
    audio_final_path: Option<String>,
    jcr_path: Option<String>,
    import_witness_path: PathBuf,
    result_artifacts: Vec<String>,
}

pub(crate) fn parse_run_ids(params: &Value) -> Result<Vec<String>> {
    let request: DeleteRequest = serde_json::from_value(params.clone())
        .map_err(|_| invalid("请选择要删除的运行记录"))?;
    if request.run_ids.is_empty() || request.run_ids.len() > MAX_DELETE_RUNS {
        return Err(invalid(&format!(
            "一次最多删除 1 至 {MAX_DELETE_RUNS} 条不重复的运行记录"
        )));
    }
    let mut seen = HashSet::with_capacity(request.run_ids.len());
    for (index, run_id) in request.run_ids.iter().enumerate() {
        if !develop_run_id(run_id) {
            return Err(invalid(&format!("第 {} 条记录的运行编号无效", index + 1)));
        }
        if !seen.insert(run_id.as_str()) {
            return Err(invalid(&format!("第 {} 条运行记录重复", index + 1)));
        }
    }
    Ok(request.run_ids)
}

pub(crate) fn delete_runs(
    db_path: &Path,
    run_ids: &[String],
    cancelled: impl Fn() -> bool,
) -> Result<DeleteBatchReport> {
    if run_ids.is_empty() || run_ids.len() > MAX_DELETE_RUNS {
        return Err(invalid("请选择有效数量的运行记录"));
    }
    let mut conn = open_rw(db_path)?;
    let data_dir = db_path
        .parent()
        .ok_or_else(|| db_error("运行数据库目录无效"))?;
    let run_audio_dir = data_dir.join("run_audio");
    let run_results_dir = data_dir.join("run_results");

    let mut report = DeleteBatchReport {
        deleted_run_ids: Vec::new(),
        partial_run_ids: Vec::new(),
        rejected_run_ids: Vec::new(),
        not_found_run_ids: Vec::new(),
        unattempted_run_ids: Vec::new(),
        restart_required: false,
        items: Vec::with_capacity(run_ids.len()),
    };

    for (index, run_id) in run_ids.iter().enumerate() {
        if cancelled() {
            report.unattempted_run_ids.extend(run_ids[index..].iter().cloned());
            break;
        }
        match delete_one_in_db(&mut conn, &run_audio_dir, run_id) {
            Ok(SingleOutcome::NotFound) => {
                report.not_found_run_ids.push(run_id.clone());
                report.items.push(DeleteItemOutcome {
                    run_id: run_id.clone(),
                    status: "not_found".into(),
                    database_committed: false,
                    message: "运行记录不存在或已被删除".into(),
                    residual_paths: Vec::new(),
                });
            }
            Ok(SingleOutcome::RejectedActive) => {
                report.rejected_run_ids.push(run_id.clone());
                report.items.push(DeleteItemOutcome {
                    run_id: run_id.clone(),
                    status: "rejected_active".into(),
                    database_committed: false,
                    message: "进行中的运行记录不能删除".into(),
                    residual_paths: Vec::new(),
                });
            }
            Ok(SingleOutcome::RejectedAttempt) => {
                report.rejected_run_ids.push(run_id.clone());
                report.items.push(DeleteItemOutcome {
                    run_id: run_id.clone(),
                    status: "rejected_attempt".into(),
                    database_committed: false,
                    message: "仍有排队或执行中的分析任务，不能删除".into(),
                    residual_paths: Vec::new(),
                });
            }
            Ok(SingleOutcome::Committed(targets)) => {
                let residual = remove_committed_files(
                    &conn,
                    &run_audio_dir,
                    &run_results_dir,
                    db_path,
                    &targets,
                );
                if residual.is_empty() {
                    report.deleted_run_ids.push(run_id.clone());
                    report.items.push(DeleteItemOutcome {
                        run_id: run_id.clone(),
                        status: "deleted".into(),
                        database_committed: true,
                        message: "已删除运行记录及关联文件".into(),
                        residual_paths: Vec::new(),
                    });
                    #[cfg(test)]
                    if index == 0 {
                        crate::rpc_dispatch_tests::hold_after_first_archive_commit(db_path);
                    }
                } else {
                    report.partial_run_ids.push(run_id.clone());
                    report.items.push(DeleteItemOutcome {
                        run_id: run_id.clone(),
                        status: "partial_file_remains".into(),
                        database_committed: true,
                        message: "数据库记录已删除，但部分关联文件未能清理".into(),
                        residual_paths: residual,
                    });
                }
            }
            Err(CommitOutcome::DatabaseError(detail)) => {
                report.rejected_run_ids.push(run_id.clone());
                report.items.push(DeleteItemOutcome {
                    run_id: run_id.clone(),
                    status: "rejected_error".into(),
                    database_committed: false,
                    message: detail,
                    residual_paths: Vec::new(),
                });
            }
            Err(CommitOutcome::CommitUncertain(detail)) => {
                report.restart_required = true;
                report.items.push(DeleteItemOutcome {
                    run_id: run_id.clone(),
                    status: "commit_uncertain".into(),
                    database_committed: false,
                    message: detail,
                    residual_paths: Vec::new(),
                });
                report.unattempted_run_ids.extend(run_ids[index + 1..].iter().cloned());
                break;
            }
        }
    }

    Ok(report)
}

enum SingleOutcome {
    NotFound,
    RejectedActive,
    RejectedAttempt,
    Committed(CleanupTargets),
}

enum CommitOutcome {
    DatabaseError(String),
    CommitUncertain(String),
}

fn delete_one_in_db(
    conn: &mut Connection,
    run_audio_dir: &Path,
    run_id: &str,
) -> std::result::Result<SingleOutcome, CommitOutcome> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| CommitOutcome::DatabaseError(format!("无法开启删除事务：{e}")))?;
    schema_version(&tx).map_err(|(_, msg)| CommitOutcome::DatabaseError(msg))?;

    let row: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT state, hardware_snapshot_json FROM main.run WHERE run_id = ?1 COLLATE BINARY",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| CommitOutcome::DatabaseError(format!("读取运行状态失败：{e}")))?;

    let Some((state, hardware_snapshot_json)) = row else {
        return Ok(SingleOutcome::NotFound);
    };
    if state == "ACTIVE" {
        return Ok(SingleOutcome::RejectedActive);
    }

    let active_attempt: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM main.analysis_attempt
             WHERE run_id = ?1 COLLATE BINARY AND state IN ('QUEUED', 'RUNNING')
             LIMIT 1",
            [run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| CommitOutcome::DatabaseError(format!("核对分析任务失败：{e}")))?;
    if active_attempt.is_some() {
        return Ok(SingleOutcome::RejectedAttempt);
    }

    let audio_final_path: Option<String> = tx
        .query_row(
            "SELECT final_path FROM main.audio WHERE run_id = ?1 COLLATE BINARY",
            [run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| CommitOutcome::DatabaseError(format!("读取音频路径失败：{e}")))?;

    let mut payload_stmt = tx
        .prepare(
            "SELECT result_payload_json FROM main.analysis_attempt
             WHERE run_id = ?1 COLLATE BINARY AND result_payload_json IS NOT NULL",
        )
        .map_err(|e| CommitOutcome::DatabaseError(format!("读取分析产物记录失败：{e}")))?;
    let result_artifacts: Vec<String> = payload_stmt
        .query_map([run_id], |row| row.get::<_, String>(0))
        .map_err(|e| CommitOutcome::DatabaseError(format!("查询分析产物失败：{e}")))?
        .filter_map(|res| res.ok())
        .filter_map(|payload| extract_artifact_file(&payload))
        .collect();
    drop(payload_stmt);

    let jcr_path = hardware_snapshot_json
        .as_deref()
        .and_then(extract_jcr_path);

    tx.execute(
        "DELETE FROM main.analysis_attempt WHERE run_id = ?1 COLLATE BINARY",
        [run_id],
    )
    .map_err(|e| CommitOutcome::DatabaseError(format!("删除分析尝试记录失败：{e}")))?;
    tx.execute(
        "DELETE FROM main.audio WHERE run_id = ?1 COLLATE BINARY",
        [run_id],
    )
    .map_err(|e| CommitOutcome::DatabaseError(format!("删除音频凭据记录失败：{e}")))?;
    let deleted_runs = tx
        .execute("DELETE FROM main.run WHERE run_id = ?1 COLLATE BINARY", [run_id])
        .map_err(|e| CommitOutcome::DatabaseError(format!("删除运行记录失败：{e}")))?;
    if deleted_runs != 1 {
        return Err(CommitOutcome::DatabaseError(format!(
            "删除运行影响行数异常：{deleted_runs}"
        )));
    }

    tx.commit().map_err(|e| {
        CommitOutcome::CommitUncertain(format!("删除提交结果未确认，请重新核对数据库并重启软件：{e}"))
    })?;

    Ok(SingleOutcome::Committed(CleanupTargets {
        audio_final_path,
        jcr_path,
        import_witness_path: run_audio_dir.join(format!(".import-{run_id}.json")),
        result_artifacts,
    }))
}

fn extract_jcr_path(hardware_snapshot_json: &str) -> Option<String> {
    let root: Value = serde_json::from_str(hardware_snapshot_json).ok()?;
    root.get("capture_artifacts")?
        .get("journal_guid_path")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_artifact_file(payload: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(payload).ok()?;
    if parsed.get("schema").and_then(Value::as_str) != Some(ARTIFACT_SCHEMA) {
        return None;
    }
    let file = parsed.get("artifact_file")?.as_str()?;
    let mut comps = Path::new(file).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) if !file.contains(['/', '\\']) => Some(file.to_owned()),
        _ => None,
    }
}

fn remove_committed_files(
    conn: &Connection,
    run_audio_dir: &Path,
    run_results_dir: &Path,
    db_path: &Path,
    targets: &CleanupTargets,
) -> Vec<String> {
    let mut residual = Vec::new();
    let mut seen = BTreeSet::new();

    if let Some(final_path) = targets.audio_final_path.as_deref() {
        let still_referenced: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.audio WHERE final_path = ?1 COLLATE NOCASE)",
                [final_path],
                |row| row.get(0),
            )
            .unwrap_or(true);
        if !still_referenced {
            let path = PathBuf::from(final_path);
            if path.is_absolute() && !is_database_path(&path, db_path) {
                if let Err(err) = remove_regular_file(&path) {
                    if seen.insert(path.display().to_string()) {
                        residual.push(format!("{} ({err})", path.display()));
                    }
                }
            }
        }
    }

    if let Some(jcr) = targets.jcr_path.as_deref() {
        let path = PathBuf::from(jcr);
        if path.is_absolute() && is_inside_dir(&path, run_audio_dir) {
            if let Err(err) = remove_regular_file(&path) {
                if seen.insert(path.display().to_string()) {
                    residual.push(format!("{} ({err})", path.display()));
                }
            }
        }
    }

    if let Err(err) = remove_regular_file(&targets.import_witness_path) {
        if seen.insert(targets.import_witness_path.display().to_string()) {
            residual.push(format!("{} ({err})", targets.import_witness_path.display()));
        }
    }

    for file_name in &targets.result_artifacts {
        let path = run_results_dir.join(file_name);
        if let Err(err) = remove_regular_file(&path) {
            if seen.insert(path.display().to_string()) {
                residual.push(format!("{} ({err})", path.display()));
            }
        }
    }

    residual
}

fn remove_regular_file(path: &Path) -> std::result::Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("目标并非普通文件，已跳过删除".into());
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

fn is_database_path(candidate: &Path, db_path: &Path) -> bool {
    let norm = |p: &Path| {
        fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_ascii_lowercase()
    };
    let cand = norm(candidate);
    let db = norm(db_path);
    cand == db || cand == format!("{db}-wal") || cand == format!("{db}-shm")
}

fn is_inside_dir(candidate: &Path, dir: &Path) -> bool {
    let Some(parent) = candidate.parent() else {
        return false;
    };
    if let (Ok(base), Ok(cand_parent)) = (fs::canonicalize(dir), fs::canonicalize(parent)) {
        if cand_parent.starts_with(base) {
            return true;
        }
    }
    if let Ok(anchored) = jingchen_backend::anchored_wav::AnchoredDirectory::open(dir) {
        let guid_dir = anchored.resolved_guid_directory();
        let norm_parent = parent.to_string_lossy().to_ascii_lowercase();
        let norm_guid = guid_dir.to_string_lossy().to_ascii_lowercase();
        if norm_parent == norm_guid || norm_parent.starts_with(&format!("{norm_guid}\\")) {
            return true;
        }
    }
    false
}

fn open_rw(db_path: &Path) -> Result<Connection> {
    if !db_path.is_absolute() {
        return Err(invalid("需要绝对数据库路径"));
    }
    let meta = match fs::symlink_metadata(db_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(("RUN_DELETE_MISSING_DB", "未找到运行数据库".into()));
        }
        Err(err) => return Err(db_error(err)),
    };
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(db_error("运行数据库路径并非普通文件"));
    }
    let _probe = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(db_path)
        .map_err(db_error)?;
    drop(_probe);

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(db_error)?;
    conn.busy_timeout(Duration::from_millis(50))
        .map_err(db_error)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 16 * 1024 * 1024);
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")
        .map_err(db_error)?;
    schema_version(&conn)?;
    Ok(conn)
}

fn invalid(message: &str) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> RpcError {
    ("RUN_DELETE_DATABASE", format!("删除运行记录失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_analysis_artifacts;
    use rusqlite::params;
    use serde_json::json;

    const RUN_OK: &str = "12345678-1234-4321-8234-123456785101";
    const RUN_ACTIVE: &str = "12345678-1234-4321-8234-123456785102";
    const RUN_QUEUED: &str = "12345678-1234-4321-8234-123456785103";
    const RUN_MISSING: &str = "12345678-1234-4321-8234-123456785104";
    const AUDIO_OK: &str = "12345678-1234-4321-8234-123456785201";
    const ATT_OK: &str = "12345678-1234-4321-8234-123456785301";
    const ATT_QUEUED: &str = "12345678-1234-4321-8234-123456785303";

    fn fixture(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id = 1245924688;
             PRAGMA user_version = 3;
             PRAGMA foreign_keys = ON;
             CREATE TABLE run (
                 run_id TEXT NOT NULL PRIMARY KEY,
                 ingress_kind TEXT NOT NULL,
                 trigger_source TEXT NOT NULL,
                 config_id INTEGER NOT NULL,
                 hardware_id INTEGER,
                 config_snapshot_json TEXT NOT NULL,
                 hardware_snapshot_json TEXT NOT NULL,
                 calibration_snapshot_json TEXT NOT NULL,
                 current_trace_json TEXT,
                 state TEXT NOT NULL,
                 judgment TEXT,
                 judgment_source TEXT NOT NULL,
                 fault_type TEXT,
                 manual_judgment_revision INTEGER,
                 judged_at TEXT,
                 terminal_code TEXT,
                 terminal_summary TEXT,
                 accepted_at TEXT NOT NULL,
                 terminal_at TEXT,
                 updated_at TEXT NOT NULL
             );
             CREATE TABLE audio (
                 audio_id TEXT NOT NULL PRIMARY KEY,
                 save_job_id TEXT NOT NULL UNIQUE,
                 run_id TEXT NOT NULL UNIQUE REFERENCES run(run_id) ON DELETE RESTRICT,
                 source_kind TEXT NOT NULL,
                 source_identity TEXT NOT NULL,
                 content_revision INTEGER NOT NULL,
                 final_path TEXT NOT NULL COLLATE NOCASE UNIQUE,
                 container_format TEXT NOT NULL,
                 sample_rate_hz INTEGER NOT NULL,
                 channel_count INTEGER NOT NULL,
                 frame_count INTEGER NOT NULL,
                 duration_ms INTEGER NOT NULL,
                 byte_size INTEGER NOT NULL,
                 closed_verified_at TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 UNIQUE(audio_id, run_id)
             );
             CREATE TABLE analysis_attempt (
                 attempt_id TEXT NOT NULL PRIMARY KEY,
                 run_id TEXT NOT NULL REFERENCES run(run_id),
                 audio_id TEXT NOT NULL,
                 attempt_kind TEXT NOT NULL,
                 state TEXT NOT NULL,
                 judgment TEXT,
                 result_payload_json TEXT,
                 error_code TEXT,
                 error_summary TEXT,
                 queued_at TEXT NOT NULL,
                 started_at TEXT,
                 terminal_at TEXT,
                 updated_at TEXT NOT NULL,
                 FOREIGN KEY(audio_id, run_id) REFERENCES audio(audio_id, run_id)
             );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn deletes_completed_runs_with_artifacts_while_protecting_active_and_queued_runs() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let audio_dir = data_dir.join("run_audio");
        fs::create_dir_all(&audio_dir).unwrap();
        let db_path = data_dir.join("run_v2.db");
        let conn = fixture(&db_path);

        let wav_path = audio_dir.join("test1.wav");
        let jcr_path = audio_dir.join("test1.JCR");
        let witness_path = audio_dir.join(format!(".import-{RUN_OK}.json"));
        fs::write(&wav_path, b"wav-bytes").unwrap();
        fs::write(&jcr_path, b"jcr-bytes").unwrap();
        fs::write(&witness_path, b"{}").unwrap();

        let content = json!({
            "displayed_config_id": 1,
            "analysis_window": [0.0, 1.0],
            "summary_payload": {"overall_status": "pass"},
            "chart_payload": {"0": {"spl": {"values_db": [40.0]}}}
        });
        let artifact = develop_analysis_artifacts::publish(&db_path, ATT_OK, "PASS", &content, &|| false).unwrap();
        let ref_json = artifact.reference_json().to_owned();
        let artifact_file = serde_json::from_str::<Value>(&ref_json).unwrap()["artifact_file"]
            .as_str()
            .unwrap()
            .to_owned();
        let artifact_path = data_dir.join("run_results").join(&artifact_file);
        drop(artifact);
        assert!(artifact_path.exists());

        let hw = json!({"capture_artifacts": {"journal_guid_path": jcr_path.to_string_lossy()}});
        conn.execute(
            "INSERT INTO run VALUES (?1,'CAPTURED','MANUAL',1,1,'{}',?2,'{}',NULL,'SUCCEEDED','PASS','AUTOMATIC',NULL,NULL,'2026-11-22T01:00:05.000000Z','COMPLETED',NULL,'2026-11-22T01:00:00.000000Z','2026-11-22T01:00:05.000000Z','2026-11-22T01:00:05.000000Z')",
            params![RUN_OK, hw.to_string()],
        ).unwrap();
        conn.execute(
            "INSERT INTO audio VALUES (?1,'save-1',?2,'CAPTURED_AUDIO','src',1,?3,'WAV_PCM',48000,1,48000,1000,96044,'2026-11-22T01:00:02.000000Z','2026-11-22T01:00:02.000000Z')",
            params![AUDIO_OK, RUN_OK, wav_path.to_string_lossy().as_ref()],
        ).unwrap();
        conn.execute(
            "INSERT INTO analysis_attempt VALUES (?1,?2,?3,'INITIAL','SUCCEEDED','PASS',?4,NULL,NULL,'2026-11-22T01:00:02.000000Z','2026-11-22T01:00:03.000000Z','2026-11-22T01:00:04.000000Z','2026-11-22T01:00:04.000000Z')",
            params![ATT_OK, RUN_OK, AUDIO_OK, ref_json],
        ).unwrap();

        conn.execute(
            "INSERT INTO run VALUES (?1,'CAPTURED','MANUAL',1,1,'{}','{}','{}',NULL,'ACTIVE',NULL,'NONE',NULL,NULL,NULL,NULL,NULL,'2026-11-22T01:01:00.000000Z',NULL,'2026-11-22T01:01:00.000000Z')",
            params![RUN_ACTIVE],
        ).unwrap();

        conn.execute(
            "INSERT INTO run VALUES (?1,'CAPTURED','MANUAL',1,1,'{}','{}','{}',NULL,'FAILED',NULL,'NONE',NULL,NULL,NULL,'FAIL','err','2026-11-22T01:02:00.000000Z','2026-11-22T01:02:01.000000Z','2026-11-22T01:02:01.000000Z')",
            params![RUN_QUEUED],
        ).unwrap();
        let wav2 = audio_dir.join("test2.wav");
        fs::write(&wav2, b"keep-me").unwrap();
        conn.execute(
            "INSERT INTO audio VALUES ('12345678-1234-4321-8234-123456785203','save-2',?1,'CAPTURED_AUDIO','src',1,?2,'WAV_PCM',48000,1,48000,1000,96044,'2026-11-22T01:02:00.000000Z','2026-11-22T01:02:00.000000Z')",
            params![RUN_QUEUED, wav2.to_string_lossy().as_ref()],
        ).unwrap();
        conn.execute(
            "INSERT INTO analysis_attempt VALUES (?1,?2,'12345678-1234-4321-8234-123456785203','REANALYSIS','QUEUED',NULL,NULL,NULL,NULL,'2026-11-22T01:02:02.000000Z',NULL,NULL,'2026-11-22T01:02:02.000000Z')",
            params![ATT_QUEUED, RUN_QUEUED],
        ).unwrap();
        drop(conn);

        let report = delete_runs(
            &db_path,
            &[
                RUN_OK.into(),
                RUN_ACTIVE.into(),
                RUN_QUEUED.into(),
                RUN_MISSING.into(),
            ],
            || false,
        )
        .unwrap();

        assert_eq!(report.deleted_run_ids, vec![RUN_OK]);
        assert_eq!(report.rejected_run_ids, vec![RUN_ACTIVE, RUN_QUEUED]);
        assert_eq!(report.not_found_run_ids, vec![RUN_MISSING]);
        assert!(!report.restart_required);
        assert!(!wav_path.exists());
        assert!(!jcr_path.exists());
        assert!(!witness_path.exists());
        assert!(!artifact_path.exists());
        assert!(wav2.exists());
    }
}
