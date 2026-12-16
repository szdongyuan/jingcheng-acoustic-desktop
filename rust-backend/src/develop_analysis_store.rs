//! SQLite lifecycle for an initial develop analysis. Source WAV ownership
//! and publication of the result artifact belong to their respective owners.

use std::{
    fmt, fs,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use jingchen_backend::wall_clock::timestamp_parts;
use rusqlite::{
    limits::Limit, params, Connection, OpenFlags, OptionalExtension, Row, Transaction,
    TransactionBehavior,
};
use serde_json::Value;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use crate::{
    config_scan::SCANNER_INGRESS_SCHEMA, develop_analysis_artifacts::PublishedAnalysisArtifact,
    develop_run_history::schema_version,
    develop_run_judgment::{develop_run_id, develop_uuid},
};

const BUSY_WINDOW: Duration = Duration::from_millis(25);
const MAX_SNAPSHOT_BYTES: i64 = 1024 * 1024;
pub(crate) const MANUAL_INGRESS_SCHEMA: &str = "develop-manual-ingress/v1";
pub(crate) const IMPORTED_INGRESS_SCHEMA: &str = "develop-import-ingress/v1";
type StoreError = (&'static str, String);
type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioSource {
    Captured,
    Imported,
}

/// Exact immutable audio row read from the authority. This reference does not
/// assert that a file path still resolves to the sealed WAV.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegisteredAudio {
    db_path: PathBuf,
    pub(crate) run_id: String,
    pub(crate) config_id: i64,
    pub(crate) audio_id: String,
    pub(crate) save_job_id: String,
    pub(crate) source_identity: String,
    pub(crate) content_revision: i64,
    pub(crate) final_path: PathBuf,
    pub(crate) sample_rate_hz: u32,
    pub(crate) channel_count: u16,
    pub(crate) frame_count: u64,
    pub(crate) duration_ms: u64,
    pub(crate) byte_size: u64,
    source: AudioSource,
    container_format: String,
    closed_verified_at: String,
    created_at: String,
    frozen: Arc<FrozenRunInputs>,
}

impl RegisteredAudio {
    pub(crate) fn container_format(&self) -> &str {
        &self.container_format
    }

    /// Config, hardware and calibration as saved in the audio registration's
    /// SQLite snapshot. Decode these bytes or reconcile them with the pinned
    /// capture journal before using them to drive analysis.
    pub(crate) fn frozen_inputs(&self) -> (&str, &str, &str) {
        (
            &self.frozen.config,
            &self.frozen.hardware,
            &self.frozen.calibration,
        )
    }

    // The analysis scheduler is only wired in production-audio builds.
    #[cfg_attr(not(any(feature = "production-audio", test)), allow(dead_code))]
    fn check_initial_input(&self) -> Result<bool> {
        let snapshot = serde_json::from_str(&self.frozen.config)
            .map_err(|_| conflict("本次分析的冻结配置 JSON 无效"))?;
        check_initial_analysis_input(&snapshot)
    }
}

pub(crate) fn requires_initial_ai(snapshot: &Value) -> bool {
    let analysis = &snapshot["analysis"];
    let binding = &snapshot["config"]["ai_binding"];
    !analysis["toolchain"].is_null()
        || analysis.get("ai_models").is_some()
        || analysis.get("ai_strategy").is_some()
        || analysis["algorithm_revision"].as_str()
            == Some(crate::develop_capture_plan::AI_UNAVAILABLE_REVISION)
        || (!binding.is_null()
            && binding["enabled"].as_bool() != Some(false)
            && binding["enabled"].as_i64() != Some(0))
}

pub(crate) fn check_initial_analysis_input(snapshot: &Value) -> Result<bool> {
    if !requires_initial_ai(snapshot) {
        return Ok(false);
    }
    #[cfg(feature = "production-audio")]
    if snapshot["analysis"]["algorithm_revision"].as_str() == Some("legacy-judgment/v1")
        && snapshot["analysis"]["toolchain"].is_object()
    {
        crate::develop_ai_analysis::validate_frozen_ai(snapshot)?;
        return Ok(true);
    }
    Err(ai_unavailable(snapshot))
}

fn ai_unavailable(snapshot: &Value) -> StoreError {
    let detail = snapshot["config"]["ai_binding"]["detail"]
        .as_str()
        .filter(|text| !text.is_empty() && text.len() <= 160 && !text.contains('\0'));
    (
        "ANALYSIS_AI_UNAVAILABLE",
        match detail {
            Some(detail) => format!("本次录音要求 AI 分析。{detail}。"),
            None => "本次录音要求 AI 分析，冻结的工具链当前不可用。".into(),
        },
    )
}

#[derive(PartialEq, Eq)]
struct FrozenRunInputs {
    config: String,
    hardware: String,
    calibration: String,
}

impl fmt::Debug for FrozenRunInputs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FrozenRunInputs")
            .field("config_bytes", &self.config.len())
            .field("hardware_bytes", &self.hardware.len())
            .field("calibration_bytes", &self.calibration.len())
            .finish()
    }
}

/// Create once per scheduler submission and reuse the same facts on retry.
#[derive(Clone, Debug)]
pub(crate) struct InitialAttempt {
    pub(crate) attempt_id: String,
    pub(crate) audio: RegisteredAudio,
    pub(crate) queued_at: SystemTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnalysisPhase {
    Queued,
    Running,
}

impl AnalysisPhase {
    fn as_text(self) -> &'static str {
        match self {
            Self::Queued => "QUEUED",
            Self::Running => "RUNNING",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnalysisFailure {
    NoResult,
    Failed,
    Canceled,
    Interrupted,
}

impl AnalysisFailure {
    fn as_text(self) -> &'static str {
        match self {
            Self::NoResult => "NO_RESULT",
            Self::Failed => "FAILED",
            Self::Canceled => "CANCELED",
            Self::Interrupted => "INTERRUPTED",
        }
    }
}

pub(crate) enum AnalysisTerminal<'artifact> {
    Succeeded {
        artifact: &'artifact PublishedAnalysisArtifact,
        summary: Option<String>,
    },
    Unsuccessful {
        state: AnalysisFailure,
        code: String,
        summary: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Disposition {
    Applied,
    AlreadyApplied,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AnalysisReceipt {
    pub(crate) disposition: Disposition,
    pub(crate) attempt_state: String,
    pub(crate) run_state: String,
    pub(crate) causal_revision: i64,
}

struct StoredRun {
    state: String,
    revision: i64,
    judgment_source: String,
    judgment: Option<String>,
    judged_at: Option<String>,
    manual_judgment_revision: Option<i64>,
    fault_type: Option<String>,
    terminal_code: Option<String>,
    terminal_summary: Option<String>,
    terminal_at: Option<String>,
}

impl StoredRun {
    fn require_active(&self, revision: i64) -> Result<()> {
        if self.state != "ACTIVE"
            || self.revision != revision
            || self.judgment_source != "NONE"
            || self.judgment.is_some()
            || self.judged_at.is_some()
            || self.manual_judgment_revision.is_some()
            || self.fault_type.is_some()
            || self.terminal_code.is_some()
            || self.terminal_summary.is_some()
            || self.terminal_at.is_some()
        {
            return Err(conflict("分析所属运行已变化或已有终态"));
        }
        Ok(())
    }

    fn receipt(self, attempt_state: String, disposition: Disposition) -> AnalysisReceipt {
        AnalysisReceipt {
            disposition,
            attempt_state,
            run_state: self.state,
            causal_revision: self.revision,
        }
    }
}

struct StoredAttempt {
    attempt_id: String,
    run_id: String,
    audio_id: String,
    kind: String,
    state: String,
    queued_at: String,
    started_at: Option<String>,
    terminal_at: Option<String>,
    judgment: Option<String>,
    result_reference: Option<String>,
    error_code: Option<String>,
    error_summary: Option<String>,
}

impl StoredAttempt {
    fn require_open(&self, phase: AnalysisPhase) -> Result<()> {
        if self.state != phase.as_text()
            || (self.started_at.is_some() != (phase == AnalysisPhase::Running))
            || self.terminal_at.is_some()
            || self.judgment.is_some()
            || self.result_reference.is_some()
            || self.error_code.is_some()
            || self.error_summary.is_some()
        {
            return Err(conflict("分析尝试阶段已变化或已有终态"));
        }
        Ok(())
    }
}

struct TerminalFacts<'a> {
    state: &'static str,
    status_code: &'a str,
    summary: Option<&'a str>,
    judgment: Option<&'a str>,
    result_reference: Option<&'a str>,
    time: &'a str,
}

impl<'a> TerminalFacts<'a> {
    fn new(
        store: &AnalysisStore<'_>,
        attempt: &InitialAttempt,
        from: AnalysisPhase,
        outcome: &'a AnalysisTerminal<'_>,
        time: &'a str,
    ) -> Result<Self> {
        let facts = match outcome {
            AnalysisTerminal::Succeeded { artifact, summary } => {
                let requires_ai = attempt.audio.check_initial_input()?;
                if from != AnalysisPhase::Running
                    || artifact.attempt_id() != attempt.attempt_id
                    || artifact.database_path() != store.db_path
                    || artifact.config_id() != attempt.audio.config_id
                    || !matches!(artifact.judgment(), "PASS" | "FAIL")
                {
                    return Err(conflict("已保存分析结果不属于本次正在运行的尝试"));
                }
                #[cfg(feature = "production-audio")]
                if requires_ai && !artifact.has_verified_ai(attempt) {
                    return Err(conflict("已保存分析结果缺少本次录音和分析尝试的 AI 凭据"));
                }
                #[cfg(not(feature = "production-audio"))]
                debug_assert!(!requires_ai);
                Self {
                    state: "SUCCEEDED",
                    status_code: "ANALYSIS_SUCCEEDED",
                    summary: summary.as_deref(),
                    judgment: Some(artifact.judgment()),
                    result_reference: Some(artifact.reference_json()),
                    time,
                }
            }
            AnalysisTerminal::Unsuccessful {
                state,
                code,
                summary,
            } => {
                if from == AnalysisPhase::Queued && *state == AnalysisFailure::NoResult {
                    return Err(invalid("未开始的分析不能认定为无结果"));
                }
                Self {
                    state: state.as_text(),
                    status_code: code,
                    summary: summary.as_deref(),
                    judgment: None,
                    result_reference: None,
                    time,
                }
            }
        };
        if !valid_text(facts.status_code, 256)
            || facts
                .summary
                .is_some_and(|summary| summary.len() > 4096 || summary.contains('\0'))
        {
            return Err(invalid("分析终态原因或说明无效"));
        }
        Ok(facts)
    }

    fn attempt_error_code(&self) -> Option<&str> {
        self.judgment.is_none().then_some(self.status_code)
    }

    fn source(&self) -> &str {
        if self.judgment.is_some() {
            "AUTOMATIC"
        } else {
            "NONE"
        }
    }

    fn judged_at(&self) -> Option<&str> {
        self.judgment.map(|_| self.time)
    }

    fn matches(&self, run: &StoredRun, attempt: &StoredAttempt, new_revision: i64) -> bool {
        attempt.state == self.state
            && attempt.terminal_at.as_deref() == Some(self.time)
            && attempt.judgment.as_deref() == self.judgment
            && attempt.result_reference.as_deref() == self.result_reference
            && attempt.error_code.as_deref() == self.attempt_error_code()
            && attempt.error_summary.as_deref() == self.summary
            && run.state == self.state
            && run.revision == new_revision
            && run.judgment_source == self.source()
            && run.judgment.as_deref() == self.judgment
            && run.judged_at.as_deref() == self.judged_at()
            && run.manual_judgment_revision.is_none()
            && run.fault_type.is_none()
            && run.terminal_code.as_deref() == Some(self.status_code)
            && run.terminal_summary.as_deref() == self.summary
            && run.terminal_at.as_deref() == Some(self.time)
    }
}

pub(crate) struct AnalysisStore<'path> {
    db_path: &'path Path,
}

/// A durable indication to *consider* an initial attempt. It is not a
/// validated WAV, an authorization, or an analysis-attempt reservation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AutomaticInitialAnalysis {
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
    pub(crate) accepted_at: String,
    pub(crate) imported: bool,
}

/// Return at most one candidate from a read-only SQLite snapshot. This scan
/// belongs on a background worker: the time limit covers SQLite VM work, not
/// an indefinitely stalled filesystem call. The caller must reconcile an
/// existing attempt and revalidate the pinned WAV before starting analysis.
pub(crate) fn next_automatic_initial_analysis(
    path: &Path,
    after: Option<(&str, &str)>,
) -> Result<Option<AutomaticInitialAnalysis>> {
    if let Some((accepted_at, run_id)) = after {
        if accepted_at.is_empty() || accepted_at.len() > 64 || accepted_at.contains('\0')
            || !develop_run_id(run_id)
        {
            return Err(invalid("自动分析候选游标无效"));
        }
    }
    let mut conn = AnalysisStore::new(path).open(false)?;
    let deadline = Instant::now() + Duration::from_millis(250);
    conn.progress_handler(500, Some(move || Instant::now() >= deadline));
    let tx = conn.transaction().map_err(db_error)?;
    let schema = schema_version(&tx)?;
    let (after_time, after_run) = after.map_or((None, None), |(time, run)| (Some(time), Some(run)));
    let result = tx.query_row(
        "SELECT r.run_id, a.audio_id, r.accepted_at, r.ingress_kind='IMPORTED' COLLATE BINARY
           FROM main.run AS r JOIN main.audio AS a ON a.run_id=r.run_id COLLATE BINARY
          WHERE r.state='ACTIVE' AND r.causal_revision=0
            AND ((r.ingress_kind='CAPTURED' COLLATE BINARY AND r.trigger_source IN ('SCANNER','MANUAL')
                   AND a.source_kind='CAPTURED_AUDIO' COLLATE BINARY
                   AND (a.container_format='WAV_PCM' COLLATE BINARY
                        OR (?7=3 AND a.container_format='WAV_IEEE_FLOAT' COLLATE BINARY)))
                 OR (r.ingress_kind='IMPORTED' COLLATE BINARY AND r.trigger_source='IMPORT' COLLATE BINARY
                   AND a.source_kind='IMPORTED_SOURCE' COLLATE BINARY
                   AND (a.container_format='WAV_PCM' COLLATE BINARY
                        OR (?7=3 AND a.container_format='WAV_IEEE_FLOAT' COLLATE BINARY))))
            AND typeof(r.run_id)='text' AND length(CAST(r.run_id AS BLOB)) BETWEEN 1 AND 128
            AND typeof(a.audio_id)='text' AND length(CAST(a.audio_id AS BLOB)) BETWEEN 1 AND 64
            AND typeof(r.accepted_at)='text' AND length(CAST(r.accepted_at AS BLOB)) BETWEEN 1 AND 64
            AND CASE WHEN typeof(r.config_snapshot_json)='text'
                 AND length(CAST(r.config_snapshot_json AS BLOB)) BETWEEN 1 AND ?3
                 AND json_valid(r.config_snapshot_json)
                 THEN CASE r.trigger_source
                    WHEN 'SCANNER' THEN json_type(r.config_snapshot_json,'$.workorder.scanner_ingress.schema')='text'
                      AND json_extract(r.config_snapshot_json,'$.workorder.scanner_ingress.schema')=?4 COLLATE BINARY
                    WHEN 'MANUAL' THEN json_type(r.config_snapshot_json,'$.workorder.manual_ingress.schema')='text'
                      AND json_extract(r.config_snapshot_json,'$.workorder.manual_ingress.schema')=?5 COLLATE BINARY
                    WHEN 'IMPORT' THEN json_type(r.config_snapshot_json,'$.workorder.import_ingress.schema')='text'
                      AND json_extract(r.config_snapshot_json,'$.workorder.import_ingress.schema')=?6 COLLATE BINARY
                    ELSE 0 END
                 ELSE 0 END
            AND NOT EXISTS(SELECT 1 FROM main.analysis_attempt AS t WHERE t.run_id=r.run_id COLLATE BINARY)
            AND (?1 IS NULL OR r.accepted_at COLLATE BINARY > ?1 COLLATE BINARY
                 OR (r.accepted_at COLLATE BINARY = ?1 COLLATE BINARY AND r.run_id COLLATE BINARY > ?2 COLLATE BINARY))
          ORDER BY r.accepted_at COLLATE BINARY, r.run_id COLLATE BINARY LIMIT 1",
        params![after_time, after_run, MAX_SNAPSHOT_BYTES, SCANNER_INGRESS_SCHEMA, MANUAL_INGRESS_SCHEMA, IMPORTED_INGRESS_SCHEMA, schema],
        |row| Ok(AutomaticInitialAnalysis { run_id:row.get(0)?, audio_id:row.get(1)?, accepted_at:row.get(2)?, imported:row.get(3)? }),
    ).optional().map_err(db_error)?;
    if result.as_ref().is_some_and(|candidate| {
        !develop_run_id(&candidate.run_id) || !develop_uuid(&candidate.audio_id)
            || candidate.accepted_at.contains('\0')
    }) {
        return Err(conflict("自动分析候选的运行或音频身份无效"));
    }
    tx.commit().map_err(db_error)?;
    Ok(result)
}

impl<'path> AnalysisStore<'path> {
    pub(crate) fn new(db_path: &'path Path) -> Self {
        Self { db_path }
    }

    pub(crate) fn registered_audio(&self, run_id: &str, audio_id: &str) -> Result<RegisteredAudio> {
        self.read_registered_audio(run_id, audio_id, AudioSource::Captured)
    }

    pub(crate) fn registered_imported_audio(&self, run_id: &str, audio_id: &str) -> Result<RegisteredAudio> {
        self.read_registered_audio(run_id, audio_id, AudioSource::Imported)
    }

    fn read_registered_audio(&self, run_id: &str, audio_id: &str, source: AudioSource) -> Result<RegisteredAudio> {
        if !develop_run_id(run_id) || !develop_uuid(audio_id) {
            return Err(invalid("分析需要有效的运行和音频编号"));
        }
        let mut conn = self.open(false)?;
        let tx = conn.transaction().map_err(db_error)?;
        let schema = schema_version(&tx)?;
        let frozen = tx.query_row(
            "SELECT config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json
             FROM main.run WHERE run_id=?1 COLLATE BINARY
               AND typeof(config_snapshot_json)='text' AND length(CAST(config_snapshot_json AS BLOB)) BETWEEN 1 AND ?2
               AND typeof(hardware_snapshot_json)='text' AND length(CAST(hardware_snapshot_json AS BLOB)) BETWEEN 1 AND ?2
               AND typeof(calibration_snapshot_json)='text' AND length(CAST(calibration_snapshot_json AS BLOB)) BETWEEN 1 AND ?2",
            params![run_id,MAX_SNAPSHOT_BYTES],
            |row| Ok(FrozenRunInputs { config:row.get(0)?,hardware:row.get(1)?,calibration:row.get(2)? }),
        ).optional().map_err(db_error)?.ok_or_else(|| conflict("本次分析缺少有效的冻结运行快照"))?;
        let audio = self.read_audio(&tx, run_id, audio_id, Arc::new(frozen), source, schema)?;
        tx.commit().map_err(db_error)?;
        Ok(audio)
    }

    /// An existing exact queue fact is acknowledgment only. Scheduler
    /// dispatch must inspect its returned stage before attempting to start.
    pub(crate) fn queue(
        &self,
        attempt: &InitialAttempt,
        expected_revision: i64,
    ) -> Result<AnalysisReceipt> {
        self.validate_attempt(attempt, expected_revision)?;
        attempt.audio.check_initial_input()?;
        let mut conn = self.open(true)?;
        let queued = utc(&conn, attempt.queued_at)?;
        let tx = immediate(&mut conn)?;
        let schema = schema_version(&tx)?;
        let run = self.read_exact_run(&tx, attempt, schema)?;
        if let Some(stored) = read_attempt(&tx, attempt, &queued)? {
            return Ok(run.receipt(stored.state, Disposition::AlreadyApplied));
        }
        run.require_active(expected_revision)?;
        let inserted = tx
            .execute(
                "INSERT INTO main.analysis_attempt
              (attempt_id,run_id,audio_id,attempt_kind,state,queued_at,updated_at)
             VALUES (?1,?2,?3,'INITIAL','QUEUED',?4,?4)",
                params![
                    attempt.attempt_id,
                    attempt.audio.run_id,
                    attempt.audio.audio_id,
                    queued
                ],
            )
            .map_err(db_error)?;
        if inserted != 1 {
            return Err(conflict("分析尝试入队事实不一致"));
        }
        require_attempt(&tx, attempt, &queued)?.require_open(AnalysisPhase::Queued)?;
        let run = self.read_exact_run(&tx, attempt, schema)?;
        run.require_active(expected_revision)?;
        commit(tx)?;
        Ok(run.receipt("QUEUED".into(), Disposition::Applied))
    }

    /// The exact QUEUED→RUNNING transition and active-run revision advance
    /// commit together, before the caller is allowed to begin DSP.
    pub(crate) fn start(
        &self,
        attempt: &InitialAttempt,
        expected_revision: i64,
        started_at: SystemTime,
    ) -> Result<AnalysisReceipt> {
        self.validate_attempt(attempt, expected_revision)?;
        attempt.audio.check_initial_input()?;
        let next = next_revision(expected_revision)?;
        let mut conn = self.open(true)?;
        let queued = utc(&conn, attempt.queued_at)?;
        let started = utc(&conn, started_at)?;
        let tx = immediate(&mut conn)?;
        let schema = schema_version(&tx)?;
        let run = self.read_exact_run(&tx, attempt, schema)?;
        let stored = require_attempt(&tx, attempt, &queued)?;
        if stored.state == "RUNNING" && stored.started_at.as_deref() == Some(&started) {
            stored.require_open(AnalysisPhase::Running)?;
            run.require_active(next)?;
            return Ok(run.receipt(stored.state, Disposition::AlreadyApplied));
        }
        run.require_active(expected_revision)?;
        stored.require_open(AnalysisPhase::Queued)?;
        let changed = tx
            .execute(
                "UPDATE main.analysis_attempt SET state='RUNNING',started_at=?2,updated_at=?2
             WHERE attempt_id=?1 AND state='QUEUED' AND started_at IS NULL",
                params![attempt.attempt_id, started],
            )
            .map_err(db_error)?;
        let advanced = tx.execute(
            "UPDATE main.run SET causal_revision=?3 WHERE run_id=?1 AND causal_revision=?2 AND state='ACTIVE'",
            params![attempt.audio.run_id,expected_revision,next],
        ).map_err(db_error)?;
        if changed != 1 || advanced != 1 {
            return Err(conflict("分析尝试未通过开始版本核对"));
        }
        let run = self.read_exact_run(&tx, attempt, schema)?;
        let stored = require_attempt(&tx, attempt, &queued)?;
        run.require_active(next)?;
        stored.require_open(AnalysisPhase::Running)?;
        if stored.started_at.as_deref() != Some(&started) {
            return Err(conflict("分析尝试开始事实不一致"));
        }
        commit(tx)?;
        Ok(run.receipt(stored.state, Disposition::Applied))
    }

    /// A rejection never alters the original audio reference or its file.
    /// Failed, canceled and interrupted outcomes have no stored judgment.
    pub(crate) fn finish(
        &self,
        attempt: &InitialAttempt,
        expected_revision: i64,
        from: AnalysisPhase,
        terminal: &AnalysisTerminal<'_>,
        terminal_at: SystemTime,
    ) -> Result<AnalysisReceipt> {
        self.validate_attempt(attempt, expected_revision)?;
        let next = next_revision(expected_revision)?;
        let mut conn = self.open(true)?;
        let queued = utc(&conn, attempt.queued_at)?;
        let at = utc(&conn, terminal_at)?;
        let terminal = TerminalFacts::new(self, attempt, from, terminal, &at)?;
        let tx = immediate(&mut conn)?;
        let schema = schema_version(&tx)?;
        let run = self.read_exact_run(&tx, attempt, schema)?;
        let stored = require_attempt(&tx, attempt, &queued)?;
        if terminal.matches(&run, &stored, next)
            && stored.started_at.is_some() == (from == AnalysisPhase::Running)
        {
            return Ok(run.receipt(stored.state, Disposition::AlreadyApplied));
        }
        run.require_active(expected_revision)?;
        stored.require_open(from)?;
        let finished = tx
            .execute(
                "UPDATE main.analysis_attempt
             SET state=?3,judgment=?4,result_payload_json=?5,error_code=?6,error_summary=?7,
                 terminal_at=?8,updated_at=?8
             WHERE attempt_id=?1 AND state=?2",
                params![
                    attempt.attempt_id,
                    from.as_text(),
                    terminal.state,
                    terminal.judgment,
                    terminal.result_reference,
                    terminal.attempt_error_code(),
                    terminal.summary,
                    terminal.time,
                ],
            )
            .map_err(db_error)?;
        let projected = tx
            .execute(
                "UPDATE main.run SET causal_revision=?3,state=?4,judgment=?5,judgment_source=?6,
                 judged_at=?7,terminal_code=?8,terminal_summary=?9,terminal_at=?10,updated_at=?10
             WHERE run_id=?1 AND causal_revision=?2 AND state='ACTIVE'",
                params![
                    attempt.audio.run_id,
                    expected_revision,
                    next,
                    terminal.state,
                    terminal.judgment,
                    terminal.source(),
                    terminal.judged_at(),
                    terminal.status_code,
                    terminal.summary,
                    terminal.time,
                ],
            )
            .map_err(db_error)?;
        if finished != 1 || projected != 1 {
            return Err(conflict("分析终态未通过运行或尝试版本核对"));
        }
        let run = self.read_exact_run(&tx, attempt, schema)?;
        let stored = require_attempt(&tx, attempt, &queued)?;
        if !terminal.matches(&run, &stored, next) {
            return Err(conflict("分析终态写入后与保存事实不一致"));
        }
        commit(tx)?;
        Ok(run.receipt(stored.state, Disposition::Applied))
    }

    fn read_audio(
        &self,
        db: &Connection,
        run_id: &str,
        audio_id: &str,
        frozen: Arc<FrozenRunInputs>,
        source: AudioSource,
        schema: i64,
    ) -> Result<RegisteredAudio> {
        let (ingress_kind, source_kind, missing) = match source {
            AudioSource::Captured => ("CAPTURED", "CAPTURED_AUDIO", "本次运行没有对应的已登记 PCM 录音"),
            AudioSource::Imported => ("IMPORTED", "IMPORTED_SOURCE", "本次运行没有对应的已登记导入音频"),
        };
        let audio = db.query_row(
            "SELECT r.config_id,a.save_job_id,a.source_identity,a.content_revision,a.final_path,
                    a.sample_rate_hz,a.channel_count,a.frame_count,a.duration_ms,a.byte_size,
                    a.closed_verified_at,a.created_at,a.container_format
             FROM main.audio AS a JOIN main.run AS r ON r.run_id=a.run_id
             WHERE a.run_id=?1 COLLATE BINARY AND a.audio_id=?2 COLLATE BINARY
               AND r.ingress_kind=?3 COLLATE BINARY AND a.source_kind=?4 COLLATE BINARY
               AND (a.container_format='WAV_PCM' COLLATE BINARY
                    OR (?5=3 AND a.container_format='WAV_IEEE_FLOAT' COLLATE BINARY))",
            params![run_id,audio_id,ingress_kind,source_kind,schema],
            |row| Ok(RegisteredAudio {
                db_path:self.db_path.to_owned(),run_id:run_id.into(),audio_id:audio_id.into(),
                config_id:row.get(0)?,save_job_id:row.get(1)?,source_identity:row.get(2)?,
                content_revision:row.get(3)?,final_path:PathBuf::from(row.get::<_,String>(4)?),
                sample_rate_hz:row.get(5)?,channel_count:row.get(6)?,frame_count:row.get(7)?,
                duration_ms:row.get(8)?,byte_size:row.get(9)?,closed_verified_at:row.get(10)?,
                created_at:row.get(11)?, source, container_format:row.get(12)?, frozen: Arc::clone(&frozen),
            }),
        ).optional().map_err(db_error)?.ok_or_else(|| conflict(missing))?;
        if source == AudioSource::Imported && !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.run WHERE run_id=?1 COLLATE BINARY AND trigger_source='IMPORT' COLLATE BINARY)",
            [run_id],
            |row| row.get::<_,bool>(0),
        ).map_err(db_error)? {
            return Err(conflict(missing));
        }
        if audio.config_id <= 0
            || !develop_uuid(&audio.save_job_id)
            || !valid_text(&audio.source_identity, 4096)
            || audio.content_revision <= 0
            || !audio.final_path.is_absolute()
            || !audio
                .final_path
                .to_str()
                .is_some_and(|path| valid_text(path, 4096))
            || audio.sample_rate_hz == 0
            || audio.channel_count == 0
            || audio.frame_count == 0
            || audio.byte_size == 0
            || u128::from(audio.duration_ms)
                != (u128::from(audio.frame_count) * 1000).div_ceil(u128::from(audio.sample_rate_hz))
        {
            return Err(conflict("本次运行的已登记音频事实无效"));
        }
        Ok(audio)
    }

    fn read_exact_run(&self, db: &Connection, attempt: &InitialAttempt, schema: i64) -> Result<StoredRun> {
        let audio = self.read_audio(
            db,
            &attempt.audio.run_id,
            &attempt.audio.audio_id,
            Arc::clone(&attempt.audio.frozen),
            attempt.audio.source,
            schema,
        )?;
        if audio != attempt.audio {
            return Err(conflict("本次分析的原音频引用已变化"));
        }
        let (config, hardware, calibration) = attempt.audio.frozen_inputs();
        db.query_row(
            "SELECT state,causal_revision,judgment_source,judgment,judged_at,
                    manual_judgment_revision,fault_type,terminal_code,terminal_summary,terminal_at
             FROM main.run WHERE run_id=?1 COLLATE BINARY
               AND config_snapshot_json COLLATE BINARY IS ?2
               AND hardware_snapshot_json COLLATE BINARY IS ?3
               AND calibration_snapshot_json COLLATE BINARY IS ?4",
            params![audio.run_id, config, hardware, calibration],
            |row| {
                Ok(StoredRun {
                    state: row.get(0)?,
                    revision: row.get(1)?,
                    judgment_source: row.get(2)?,
                    judgment: row.get(3)?,
                    judged_at: row.get(4)?,
                    manual_judgment_revision: row.get(5)?,
                    fault_type: row.get(6)?,
                    terminal_code: row.get(7)?,
                    terminal_summary: row.get(8)?,
                    terminal_at: row.get(9)?,
                })
            },
        )
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| conflict("本次分析的冻结运行快照已变化"))
    }

    fn validate_attempt(&self, attempt: &InitialAttempt, revision: i64) -> Result<()> {
        if !develop_uuid(&attempt.attempt_id)
            || attempt.audio.db_path != self.db_path
            || revision < 0
        {
            return Err(invalid("分析尝试编号、运行库或版本无效"));
        }
        Ok(())
    }

    fn open(&self, writable: bool) -> Result<Connection> {
        if !self.db_path.is_absolute() {
            return Err(invalid("分析运行库需要绝对路径"));
        }
        let metadata = fs::symlink_metadata(self.db_path).map_err(db_error)?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid("分析运行库必须是普通文件"));
        }
        let access = if writable {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let conn = Connection::open_with_flags(
            self.db_path,
            access | OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_error)?;
        conn.busy_timeout(BUSY_WINDOW).map_err(db_error)?;
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 4 * 1024 * 1024);
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(db_error)?;
        if writable {
            conn.pragma_update(None, "synchronous", "FULL")
                .map_err(db_error)?;
        }
        Ok(conn)
    }
}

fn read_attempt(
    db: &Connection,
    target: &InitialAttempt,
    queued: &str,
) -> Result<Option<StoredAttempt>> {
    let mut query = db
        .prepare(
            "SELECT attempt_id,run_id,audio_id,attempt_kind,state,queued_at,started_at,terminal_at,
                judgment,result_payload_json,error_code,error_summary
         FROM main.analysis_attempt
         WHERE attempt_id=?1 COLLATE BINARY OR (run_id=?2 COLLATE BINARY AND attempt_kind='INITIAL')
         LIMIT 2",
        )
        .map_err(db_error)?;
    let mut rows = query
        .query(params![target.attempt_id, target.audio.run_id])
        .map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(None);
    };
    let stored = read_attempt_row(row).map_err(db_error)?;
    if stored.attempt_id != target.attempt_id
        || stored.run_id != target.audio.run_id
        || stored.audio_id != target.audio.audio_id
        || stored.kind != "INITIAL"
        || stored.queued_at != queued
        || rows.next().map_err(db_error)?.is_some()
    {
        return Err(conflict("初次分析已绑定其他尝试或其他音频事实"));
    }
    Ok(Some(stored))
}

fn read_attempt_row(row: &Row<'_>) -> rusqlite::Result<StoredAttempt> {
    Ok(StoredAttempt {
        attempt_id: row.get(0)?,
        run_id: row.get(1)?,
        audio_id: row.get(2)?,
        kind: row.get(3)?,
        state: row.get(4)?,
        queued_at: row.get(5)?,
        started_at: row.get(6)?,
        terminal_at: row.get(7)?,
        judgment: row.get(8)?,
        result_reference: row.get(9)?,
        error_code: row.get(10)?,
        error_summary: row.get(11)?,
    })
}

fn require_attempt(
    db: &Connection,
    target: &InitialAttempt,
    queued: &str,
) -> Result<StoredAttempt> {
    read_attempt(db, target, queued)?.ok_or_else(|| conflict("初次分析尚未入队"))
}

fn immediate(conn: &mut Connection) -> Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)
}

fn commit(tx: Transaction<'_>) -> Result<()> {
    tx.commit().map_err(|error| (
        "ANALYSIS_STORE_COMMIT_UNCERTAIN",
        format!("分析事务提交结果待核对，请保留原录音和结果，使用同一尝试编号及原始事实核对：{error}"),
    ))
}

fn next_revision(revision: i64) -> Result<i64> {
    revision
        .checked_add(1)
        .ok_or_else(|| invalid("分析运行版本超过上限"))
}

fn utc(conn: &Connection, time: SystemTime) -> Result<String> {
    let (date, micros) = timestamp_parts(conn, time, 0).map_err(|message| invalid(&message))?;
    if date.len() != 19 {
        return Err(invalid("分析 UTC 时间超出运行库范围"));
    }
    Ok(format!("{date}.{micros:06}Z"))
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max && !text.contains('\0')
}

fn invalid(message: &str) -> StoreError {
    ("ANALYSIS_STORE_ARGUMENT", message.into())
}

fn conflict(message: &str) -> StoreError {
    ("ANALYSIS_STORE_CONFLICT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> StoreError {
    (
        "ANALYSIS_STORE_DATABASE",
        format!("读写分析运行数据库失败：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_analysis_artifacts::publish;
    use serde_json::{json, Value};
    use std::time::UNIX_EPOCH;

    const RUN: &str = "12345678-1234-4321-8234-123456781001";
    const AUDIO: &str = "12345678-1234-4321-8234-123456782001";
    const SAVE: &str = "12345678-1234-4321-8234-123456783001";
    const ATTEMPT: &str = "12345678-1234-4321-8234-123456784001";
    const OTHER_ATTEMPT: &str = "12345678-1234-4321-8234-123456784002";
    const CONFIG_ID: i64 = 7;
    const SUBMITTED: &str = "2026-01-01T00:00:00.000000Z";
    const CONFIG_JSON: &str = r#"{"config_id":7,"name":"配置"}"#;
    const HARDWARE_JSON: &str = r#"{"hardware_revision":4}"#;
    const CALIBRATION_JSON: &str = r#"{"correction_db":0.5}"#;

    fn time(second: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_767_225_600 + second)
    }

    fn decision() -> Value {
        json!({
            "displayed_config_id": CONFIG_ID,
            "analysis_window":[0.0,0.5],
            "summary_payload":{"overall_status":"pass","overall_label":"PASS","rows":[]},
            "chart_payload":{},
        })
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, Connection) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=3;
             PRAGMA foreign_keys=ON;
             CREATE TABLE run (
                run_id TEXT NOT NULL PRIMARY KEY, config_id INTEGER NOT NULL, ingress_kind TEXT NOT NULL,
                trigger_source TEXT NOT NULL DEFAULT 'MANUAL',
                accepted_at TEXT NOT NULL DEFAULT '2026-01-01T00:00:00.000000Z',
                state TEXT NOT NULL, causal_revision INTEGER NOT NULL CHECK(causal_revision>=0),
                judgment_source TEXT NOT NULL, judgment TEXT, judged_at TEXT, manual_judgment_revision INTEGER,
                fault_type TEXT, terminal_code TEXT, terminal_summary TEXT, terminal_at TEXT, updated_at TEXT NOT NULL,
                config_snapshot_json TEXT NOT NULL CHECK(json_type(config_snapshot_json)='object'),
                hardware_snapshot_json TEXT NOT NULL CHECK(json_type(hardware_snapshot_json)='object'),
                calibration_snapshot_json TEXT NOT NULL CHECK(json_type(calibration_snapshot_json)='object')
             );
             CREATE TABLE audio (
                audio_id TEXT NOT NULL PRIMARY KEY, run_id TEXT NOT NULL UNIQUE REFERENCES run(run_id),
                save_job_id TEXT NOT NULL UNIQUE, source_kind TEXT NOT NULL, source_identity TEXT NOT NULL,
                content_revision INTEGER NOT NULL, container_format TEXT NOT NULL, final_path TEXT NOT NULL COLLATE NOCASE UNIQUE,
                sample_rate_hz INTEGER NOT NULL, channel_count INTEGER NOT NULL, frame_count INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL, byte_size INTEGER NOT NULL, closed_verified_at TEXT NOT NULL,
                created_at TEXT NOT NULL, UNIQUE(audio_id,run_id)
             );
             CREATE TABLE analysis_attempt (
                attempt_id TEXT NOT NULL PRIMARY KEY, run_id TEXT NOT NULL REFERENCES run(run_id), audio_id TEXT NOT NULL,
                attempt_kind TEXT NOT NULL, state TEXT NOT NULL, queued_at TEXT NOT NULL, started_at TEXT, terminal_at TEXT,
                judgment TEXT, result_payload_json TEXT CHECK(result_payload_json IS NULL OR json_valid(result_payload_json)),
                error_code TEXT, error_summary TEXT, updated_at TEXT NOT NULL,
                FOREIGN KEY(audio_id,run_id) REFERENCES audio(audio_id,run_id) ON DELETE RESTRICT
             );
             CREATE UNIQUE INDEX uq_attempt_initial_per_run ON analysis_attempt(run_id) WHERE attempt_kind='INITIAL';"
        ).unwrap();
        conn.execute(
            "INSERT INTO run (run_id,config_id,ingress_kind,state,causal_revision,judgment_source,updated_at,
                 config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json)
                VALUES (?1,?2,'CAPTURED','ACTIVE',0,'NONE',?3,?4,?5,?6)",
            params![RUN,CONFIG_ID,SUBMITTED,CONFIG_JSON,HARDWARE_JSON,CALIBRATION_JSON],
        ).unwrap();
        let wav = root.path().join("original.wav");
        fs::write(&wav, b"separate native recording owner fixture").unwrap();
        conn.execute(
            "INSERT INTO audio VALUES (?1,?2,?3,'CAPTURED_AUDIO','binding',1,'WAV_PCM',?4,48000,1,24000,500,48044,?5,?5)",
            params![AUDIO,RUN,SAVE,wav.to_str().unwrap(),SUBMITTED],
        ).unwrap();
        (root, path, conn)
    }

    fn initial(store: &AnalysisStore<'_>, attempt_id: &str) -> InitialAttempt {
        InitialAttempt {
            attempt_id: attempt_id.into(),
            audio: store.registered_audio(RUN, AUDIO).unwrap(),
            queued_at: time(1),
        }
    }

    fn state(conn: &Connection) -> (String, i64, String) {
        conn.query_row("SELECT r.state,r.causal_revision,a.state FROM run AS r JOIN analysis_attempt AS a USING(run_id)",
            [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap()
    }

    #[test]
    fn automatic_candidates_require_scanner_declaration_complete_audio_and_no_attempt() {
        let (_root, path, conn) = fixture();
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), None);
        conn.execute("UPDATE run SET trigger_source='SCANNER'", []).unwrap();
        for marker in [json!(false), json!(1), json!("true"), Value::Null, json!("develop-scanner-ingress/V1")] {
            let snapshot = json!({"workorder":{"scanner_ingress":{"schema":marker}}});
            conn.execute("UPDATE run SET config_snapshot_json=?1", [snapshot.to_string()]).unwrap();
            assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), None, "{marker}");
        }
        let snapshot = json!({"workorder":{"scanner_ingress":{"schema":SCANNER_INGRESS_SCHEMA}}});
        conn.execute("UPDATE run SET config_snapshot_json=?1", [snapshot.to_string()]).unwrap();
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), Some(AutomaticInitialAnalysis {
            run_id:RUN.into(), audio_id:AUDIO.into(), accepted_at:SUBMITTED.into(), imported:false,
        }));
        for sql in [
            "UPDATE run SET trigger_source='MANUAL'",
            "UPDATE run SET trigger_source='PLC'",
            "UPDATE run SET trigger_source='IMPORT'",
            "UPDATE run SET state='FAILED'",
            "UPDATE run SET causal_revision=1",
            "UPDATE run SET ingress_kind='IMPORTED'",
            "UPDATE audio SET source_kind='IMPORTED_AUDIO'",
            "UPDATE audio SET container_format='FLAC'",
        ] {
            conn.execute_batch(sql).unwrap();
            assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), None, "{sql}");
            conn.execute_batch("UPDATE run SET trigger_source='SCANNER',state='ACTIVE',causal_revision=0,ingress_kind='CAPTURED'; UPDATE audio SET source_kind='CAPTURED_AUDIO',container_format='WAV_PCM';").unwrap();
        }
        assert!(next_automatic_initial_analysis(&path, None).unwrap().is_some());
        conn.execute("INSERT INTO analysis_attempt (attempt_id,run_id,audio_id,attempt_kind,state,queued_at,updated_at) VALUES (?1,?2,?3,'REANALYSIS','QUEUED',?4,?4)", params![ATTEMPT,RUN,AUDIO,SUBMITTED]).unwrap();
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), None);
    }

    #[test]
    fn v3_captured_float_is_a_registered_and_automatic_candidate() {
        let (_root, path, conn) = fixture();
        let snapshot = json!({"workorder":{"scanner_ingress":{"schema":SCANNER_INGRESS_SCHEMA}}});
        conn.execute("UPDATE run SET trigger_source='SCANNER',config_snapshot_json=?1", [snapshot.to_string()]).unwrap();
        conn.execute_batch("PRAGMA user_version=3; UPDATE audio SET container_format='WAV_IEEE_FLOAT';").unwrap();
        let registered = AnalysisStore::new(&path).registered_audio(RUN, AUDIO).unwrap();
        assert_eq!(registered.container_format(), "WAV_IEEE_FLOAT");
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), Some(AutomaticInitialAnalysis {
            run_id:RUN.into(), audio_id:AUDIO.into(), accepted_at:SUBMITTED.into(), imported:false,
        }));
    }

    #[test]
    fn automatic_candidate_cursor_is_stable_and_does_not_create_a_missing_store() {
        let (root, path, conn) = fixture();
        let snapshot = json!({"workorder":{"scanner_ingress":{"schema":SCANNER_INGRESS_SCHEMA}}});
        conn.execute("UPDATE run SET config_snapshot_json=?1,trigger_source='SCANNER'", [snapshot.to_string()]).unwrap();
        let next_run = "12345678-1234-4321-8234-123456781002";
        let next_audio = "12345678-1234-4321-8234-123456782002";
        let next_save = "12345678-1234-4321-8234-123456783002";
        let manual_snapshot = json!({"workorder":{"manual_ingress":{"schema":MANUAL_INGRESS_SCHEMA}}});
        conn.execute("INSERT INTO run (run_id,config_id,ingress_kind,trigger_source,accepted_at,state,causal_revision,judgment_source,updated_at,config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json) SELECT ?1,config_id,ingress_kind,'MANUAL',accepted_at,state,causal_revision,judgment_source,updated_at,?3,hardware_snapshot_json,calibration_snapshot_json FROM run WHERE run_id=?2", params![next_run,RUN,manual_snapshot.to_string()]).unwrap();
        let next_path = root.path().join("second.wav");
        conn.execute("INSERT INTO audio SELECT ?1,?2,?3,source_kind,source_identity,content_revision,container_format,?4,sample_rate_hz,channel_count,frame_count,duration_ms,byte_size,closed_verified_at,created_at FROM audio WHERE audio_id=?5", params![next_audio,next_run,next_save,next_path.to_str().unwrap(),AUDIO]).unwrap();
        let first = next_automatic_initial_analysis(&path, None).unwrap().unwrap();
        assert_eq!(first.run_id, RUN);
        let second = next_automatic_initial_analysis(&path, Some((&first.accepted_at,&first.run_id))).unwrap().unwrap();
        assert_eq!((second.run_id.as_str(),second.audio_id.as_str()), (next_run,next_audio));
        assert_eq!(next_automatic_initial_analysis(&path, Some((&second.accepted_at,&second.run_id))).unwrap(), None);
        assert!(next_automatic_initial_analysis(&path, Some(("bad\0time",RUN))).is_err());
        let missing = root.path().join("missing.db");
        assert!(next_automatic_initial_analysis(&missing, None).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn imported_audio_requires_matching_kind_and_preserves_format_through_attempt_cas() {
        let (_root, path, conn) = fixture();
        let store = AnalysisStore::new(&path);
        let captured = store.registered_audio(RUN, AUDIO).unwrap();
        assert_eq!(captured.container_format(), "WAV_PCM");
        assert!(store.registered_imported_audio(RUN, AUDIO).is_err());

        conn.execute_batch("UPDATE run SET ingress_kind='IMPORTED',trigger_source='IMPORT';
            UPDATE audio SET source_kind='IMPORTED_SOURCE'; PRAGMA user_version=2;").unwrap();
        assert!(store.registered_audio(RUN, AUDIO).is_err());
        assert_eq!(store.registered_imported_audio(RUN,AUDIO).unwrap().container_format(), "WAV_PCM");
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), None);
        let declaration = json!({"workorder":{"import_ingress":{"schema":IMPORTED_INGRESS_SCHEMA}}});
        conn.execute("UPDATE run SET config_snapshot_json=?1", [declaration.to_string()]).unwrap();
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), Some(AutomaticInitialAnalysis {
            run_id:RUN.into(), audio_id:AUDIO.into(), accepted_at:SUBMITTED.into(), imported:true,
        }));
        conn.execute_batch("UPDATE run SET trigger_source='SCANNER'").unwrap();
        assert!(store.registered_imported_audio(RUN, AUDIO).is_err());
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), None);
        conn.execute_batch("UPDATE run SET trigger_source='IMPORT'; UPDATE audio SET container_format='WAV_IEEE_FLOAT'").unwrap();
        assert!(store.registered_imported_audio(RUN, AUDIO).is_err());
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), None);
        conn.execute_batch("PRAGMA user_version=3").unwrap();

        let audio = store.registered_imported_audio(RUN, AUDIO).unwrap();
        assert_eq!(audio.container_format(), "WAV_IEEE_FLOAT");
        assert!(next_automatic_initial_analysis(&path, None).unwrap().unwrap().imported);
        let attempt = InitialAttempt { attempt_id: ATTEMPT.into(), audio, queued_at: time(1) };
        store.queue(&attempt, 0).unwrap();
        assert_eq!(next_automatic_initial_analysis(&path, None).unwrap(), None);
        conn.execute_batch("UPDATE audio SET container_format='WAV_PCM'").unwrap();
        assert!(store.start(&attempt, 0, time(2)).is_err());
        assert_eq!(state(&conn), ("ACTIVE".into(), 0, "QUEUED".into()));
        conn.execute_batch("UPDATE audio SET container_format='WAV_IEEE_FLOAT'").unwrap();
        store.start(&attempt, 0, time(2)).unwrap();

        let no_result = AnalysisTerminal::Unsuccessful {
            state: AnalysisFailure::NoResult, code: "NO_RESULT".into(), summary:None,
        };
        conn.execute_batch("UPDATE audio SET source_kind='CAPTURED_AUDIO'").unwrap();
        assert!(store.finish(&attempt, 1, AnalysisPhase::Running, &no_result, time(3)).is_err());
        conn.execute_batch("UPDATE audio SET source_kind='IMPORTED_SOURCE'; PRAGMA user_version=2").unwrap();
        assert!(store.finish(&attempt, 1, AnalysisPhase::Running, &no_result, time(3)).is_err());
        assert_eq!(state(&conn), ("ACTIVE".into(), 1, "RUNNING".into()));
        conn.execute_batch("PRAGMA user_version=3").unwrap();
        assert_eq!(store.finish(&attempt, 1, AnalysisPhase::Running, &no_result, time(3)).unwrap().run_state, "NO_RESULT");
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn multi_ai_admission_requires_every_frozen_model_and_never_skips_broken_mirrors() {
        use crate::develop_capture_plan::tests::{install_multi, multi_plan};
        assert!(requires_initial_ai(&json!({"analysis":{"ai_models":[{}]}})));
        assert!(check_initial_analysis_input(&json!({"analysis":{"ai_models":null}})).is_err());
        let db = rusqlite::Connection::open_in_memory().unwrap();
        install_multi(&db);
        let mut snapshot = multi_plan(&db).config_snapshot;
        assert!(check_initial_analysis_input(&snapshot).unwrap());
        snapshot["analysis"]["ai_models"][0]["recipe"]["execution_mode"] = json!("bad");
        assert_eq!(
            check_initial_analysis_input(&snapshot).unwrap_err().0,
            "ANALYSIS_AI_CONFIG"
        );
        db.execute("UPDATE ai_toolchain_table SET enabled=0", [])
            .unwrap();
        let unavailable = multi_plan(&db).config_snapshot;
        assert_eq!(
            check_initial_analysis_input(&unavailable).unwrap_err().0,
            "ANALYSIS_AI_UNAVAILABLE"
        );
    }

    #[test]
    fn imported_initial_analysis_with_ai_requires_valid_toolchain_or_rejects_unavailable() {
        let (_root, path, conn) = fixture();
        let store = AnalysisStore::new(&path);
        conn.execute(
            "UPDATE run SET ingress_kind='IMPORTED',trigger_source='IMPORT',config_snapshot_json=?1",
            [json!({"config":{"ai_binding":{"enabled":true}},"analysis":{"toolchain":null}}).to_string()],
        ).unwrap();
        conn.execute_batch("UPDATE audio SET source_kind='IMPORTED_SOURCE'").unwrap();
        let attempt = InitialAttempt {
            attempt_id: ATTEMPT.into(), audio: store.registered_imported_audio(RUN, AUDIO).unwrap(), queued_at: time(1),
        };
        assert_eq!(store.queue(&attempt, 0).unwrap_err().0, "ANALYSIS_AI_UNAVAILABLE");
        assert_eq!(store.start(&attempt, 0, time(2)).unwrap_err().0, "ANALYSIS_AI_UNAVAILABLE");

        conn.execute(
            "UPDATE run SET config_snapshot_json=?1",
            [json!({"analysis":{"toolchain":{"toolchain_id":1},"algorithm_revision":"legacy-judgment/v1"}}).to_string()],
        ).unwrap();
        let attempt = InitialAttempt {
            attempt_id: ATTEMPT.into(), audio: store.registered_imported_audio(RUN, AUDIO).unwrap(), queued_at: time(1),
        };
        assert_eq!(store.queue(&attempt, 0).unwrap_err().0, "ANALYSIS_AI_CONFIG");
        assert_eq!(conn.query_row("SELECT count(*) FROM analysis_attempt", [], |row| row.get::<_,u32>(0)).unwrap(), 0);
    }

    #[test]
    fn initial_queue_and_start_require_exact_audio_identity_and_revision() {
        let (_root, path, conn) = fixture();
        let store = AnalysisStore::new(&path);
        let attempt = initial(&store, ATTEMPT);
        assert!(store.registered_audio(RUN, OTHER_ATTEMPT).is_err());
        assert_eq!(
            store.queue(&attempt, 1).unwrap_err().0,
            "ANALYSIS_STORE_CONFLICT"
        );
        assert_eq!(
            store.queue(&attempt, 0).unwrap().disposition,
            Disposition::Applied
        );
        assert_eq!(
            store.queue(&attempt, 0).unwrap().disposition,
            Disposition::AlreadyApplied
        );
        assert_eq!(
            store
                .queue(&initial(&store, OTHER_ATTEMPT), 0)
                .unwrap_err()
                .0,
            "ANALYSIS_STORE_CONFLICT"
        );
        assert_eq!(state(&conn), ("ACTIVE".into(), 0, "QUEUED".into()));

        conn.execute("UPDATE audio SET byte_size=48046", [])
            .unwrap();
        assert_eq!(
            store.start(&attempt, 0, time(2)).unwrap_err().0,
            "ANALYSIS_STORE_CONFLICT"
        );
        conn.execute("UPDATE audio SET byte_size=48044", [])
            .unwrap();
        assert_eq!(
            store.start(&attempt, 1, time(2)).unwrap_err().0,
            "ANALYSIS_STORE_CONFLICT"
        );
        let started = store.start(&attempt, 0, time(2)).unwrap();
        assert_eq!(
            (started.disposition, started.causal_revision),
            (Disposition::Applied, 1)
        );
        assert_eq!(
            store.start(&attempt, 0, time(2)).unwrap().disposition,
            Disposition::AlreadyApplied
        );
        assert_eq!(
            store.start(&attempt, 0, time(3)).unwrap_err().0,
            "ANALYSIS_STORE_CONFLICT"
        );
        assert_eq!(store.queue(&attempt, 0).unwrap().attempt_state, "RUNNING");
        assert_eq!(state(&conn), ("ACTIVE".into(), 1, "RUNNING".into()));
    }

    #[test]
    fn required_ai_neither_claims_initial_slot_nor_hides_registered_audio() {
        let (_root, path, conn) = fixture();
        let store = AnalysisStore::new(&path);
        for snapshot in [
            json!({"config":{},"analysis":{"toolchain":{"toolchain_id":"old-tool"}}}),
            json!({"config":{"ai_binding":{"enabled":true,"toolchain_id":"missing-tool"}},"analysis":{"toolchain":null}}),
            json!({"config":{"ai_binding":{"enabled":null}},"analysis":{"toolchain":null}}),
            json!({"config":{},"analysis":{"toolchain":null,"algorithm_revision":crate::develop_capture_plan::AI_UNAVAILABLE_REVISION}}),
        ] {
            conn.execute(
                "UPDATE run SET config_snapshot_json=?1",
                [snapshot.to_string()],
            )
            .unwrap();
            let attempt = initial(&store, ATTEMPT);
            assert_eq!(attempt.audio.frame_count, 24000);
            assert_eq!(
                store.queue(&attempt, 0).unwrap_err().0,
                "ANALYSIS_AI_UNAVAILABLE"
            );
            assert_eq!(
                store.start(&attempt, 0, time(2)).unwrap_err().0,
                "ANALYSIS_AI_UNAVAILABLE"
            );
        }
        assert_eq!(
            conn.query_row("SELECT count(*) FROM analysis_attempt", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        let snapshot =
            json!({"config":{"ai_binding":{"enabled":false}},"analysis":{"toolchain":null}});
        conn.execute(
            "UPDATE run SET config_snapshot_json=?1",
            [snapshot.to_string()],
        )
        .unwrap();
        assert_eq!(
            store
                .queue(&initial(&store, ATTEMPT), 0)
                .unwrap()
                .attempt_state,
            "QUEUED"
        );
    }

    #[test]
    fn successfully_projects_only_the_exact_pinned_artifact_and_preserves_audio() {
        let (_root, path, conn) = fixture();
        let store = AnalysisStore::new(&path);
        let attempt = initial(&store, ATTEMPT);
        store.queue(&attempt, 0).unwrap();
        let artifact = publish(&path, ATTEMPT, "PASS", &decision(), &|| false).unwrap();
        let outcome = AnalysisTerminal::Succeeded {
            artifact: &artifact,
            summary: None,
        };
        assert_eq!(
            store
                .finish(&attempt, 0, AnalysisPhase::Queued, &outcome, time(3))
                .unwrap_err()
                .0,
            "ANALYSIS_STORE_CONFLICT"
        );
        store.start(&attempt, 0, time(2)).unwrap();
        let wrong = publish(&path, OTHER_ATTEMPT, "PASS", &decision(), &|| false).unwrap();
        let wrong_outcome = AnalysisTerminal::Succeeded {
            artifact: &wrong,
            summary: None,
        };
        assert_eq!(
            store
                .finish(&attempt, 1, AnalysisPhase::Running, &wrong_outcome, time(3))
                .unwrap_err()
                .0,
            "ANALYSIS_STORE_CONFLICT"
        );

        let mut wrong_config = decision();
        wrong_config["displayed_config_id"] = json!(CONFIG_ID + 1);
        let wrong_config = publish(&path, ATTEMPT, "PASS", &wrong_config, &|| false).unwrap();
        let wrong_outcome = AnalysisTerminal::Succeeded {
            artifact: &wrong_config,
            summary: None,
        };
        assert_eq!(
            store
                .finish(&attempt, 1, AnalysisPhase::Running, &wrong_outcome, time(3))
                .unwrap_err()
                .0,
            "ANALYSIS_STORE_CONFLICT"
        );

        let finished = store
            .finish(&attempt, 1, AnalysisPhase::Running, &outcome, time(3))
            .unwrap();
        assert_eq!(
            (finished.disposition, finished.causal_revision),
            (Disposition::Applied, 2)
        );
        assert_eq!(
            store
                .finish(&attempt, 1, AnalysisPhase::Running, &outcome, time(3))
                .unwrap()
                .disposition,
            Disposition::AlreadyApplied
        );
        assert_eq!(state(&conn), ("SUCCEEDED".into(), 2, "SUCCEEDED".into()));
        let facts: (String,String,String,String,String,String) = conn.query_row(
            "SELECT r.judgment,r.judgment_source,r.terminal_code,r.judged_at,a.judgment,a.result_payload_json
                FROM run AS r JOIN analysis_attempt AS a USING(run_id)",[],|row|Ok((
                    row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,
                )),
        ).unwrap();
        assert_eq!(facts.0, "PASS");
        assert_eq!(facts.1, "AUTOMATIC");
        assert_eq!(facts.2, "ANALYSIS_SUCCEEDED");
        assert_eq!(facts.3, "2026-01-01T00:00:03.000000Z");
        assert_eq!(facts.4, "PASS");
        assert_eq!(facts.5, artifact.reference_json());
        assert_eq!(attempt.audio, store.registered_audio(RUN, AUDIO).unwrap());
        assert_eq!(
            fs::read(&attempt.audio.final_path).unwrap(),
            b"separate native recording owner fixture"
        );
    }

    #[test]
    fn queued_cancellation_rolls_back_if_run_projection_fails() {
        let (_root, path, conn) = fixture();
        let store = AnalysisStore::new(&path);
        let attempt = initial(&store, ATTEMPT);
        store.queue(&attempt, 0).unwrap();
        let no_result = AnalysisTerminal::Unsuccessful {
            state: AnalysisFailure::NoResult,
            code: "NO_SIGNAL".into(),
            summary: None,
        };
        assert_eq!(
            store
                .finish(&attempt, 0, AnalysisPhase::Queued, &no_result, time(2))
                .unwrap_err()
                .0,
            "ANALYSIS_STORE_ARGUMENT"
        );
        let canceled = AnalysisTerminal::Unsuccessful {
            state: AnalysisFailure::Canceled,
            code: "CANCELED".into(),
            summary: Some("操作员取消".into()),
        };
        // Simulate an attempt update followed by rejection of the run
        // projection. The transaction must leave the prior queue intact.
        conn.execute_batch("CREATE TRIGGER reject_terminal BEFORE UPDATE OF state ON run BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        assert_eq!(
            store
                .finish(&attempt, 0, AnalysisPhase::Queued, &canceled, time(2))
                .unwrap_err()
                .0,
            "ANALYSIS_STORE_CONFLICT"
        );
        assert_eq!(state(&conn), ("ACTIVE".into(), 0, "QUEUED".into()));
        conn.execute_batch("DROP TRIGGER reject_terminal").unwrap();

        let receipt = store
            .finish(&attempt, 0, AnalysisPhase::Queued, &canceled, time(2))
            .unwrap();
        assert_eq!(receipt.causal_revision, 1);
        assert_eq!(
            store
                .finish(&attempt, 0, AnalysisPhase::Queued, &canceled, time(2))
                .unwrap()
                .disposition,
            Disposition::AlreadyApplied
        );
        assert!(store.start(&attempt, 0, time(2)).is_err());
        let outcome: (Option<String>,Option<String>,Option<String>,String) = conn.query_row(
            "SELECT r.judgment,a.result_payload_json,a.started_at,r.terminal_code FROM run AS r JOIN analysis_attempt AS a USING(run_id)",
            [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        ).unwrap();
        assert_eq!(outcome, (None, None, None, "CANCELED".into()));
    }

    #[test]
    fn all_stages_refuse_changed_frozen_snapshot_bytes_without_a_revision_change() {
        let (_root, path, conn) = fixture();
        let store = AnalysisStore::new(&path);
        let attempt = initial(&store, ATTEMPT);
        assert_eq!(
            attempt.audio.frozen_inputs(),
            (CONFIG_JSON, HARDWARE_JSON, CALIBRATION_JSON)
        );
        conn.execute(
            "UPDATE run SET config_snapshot_json=?1",
            [format!("{CONFIG_JSON} ")],
        )
        .unwrap();
        assert_eq!(
            store.queue(&attempt, 0).unwrap_err().0,
            "ANALYSIS_STORE_CONFLICT"
        );
        let count: i64 = conn
            .query_row("SELECT count(*) FROM analysis_attempt", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        conn.execute("UPDATE run SET config_snapshot_json=?1", [CONFIG_JSON])
            .unwrap();

        store.queue(&attempt, 0).unwrap();
        conn.execute(
            "UPDATE run SET hardware_snapshot_json=?1",
            [r#"{"hardware_revision":5}"#],
        )
        .unwrap();
        assert_eq!(
            store.start(&attempt, 0, time(2)).unwrap_err().0,
            "ANALYSIS_STORE_CONFLICT"
        );
        assert_eq!(state(&conn), ("ACTIVE".into(), 0, "QUEUED".into()));
        conn.execute("UPDATE run SET hardware_snapshot_json=?1", [HARDWARE_JSON])
            .unwrap();

        store.start(&attempt, 0, time(2)).unwrap();
        let artifact = publish(&path, ATTEMPT, "PASS", &decision(), &|| false).unwrap();
        let outcome = AnalysisTerminal::Succeeded {
            artifact: &artifact,
            summary: None,
        };
        conn.execute(
            "UPDATE run SET calibration_snapshot_json=?1",
            [r#"{"correction_db":0.7}"#],
        )
        .unwrap();
        assert_eq!(
            store
                .finish(&attempt, 1, AnalysisPhase::Running, &outcome, time(3))
                .unwrap_err()
                .0,
            "ANALYSIS_STORE_CONFLICT"
        );
        assert_eq!(state(&conn), ("ACTIVE".into(), 1, "RUNNING".into()));
        let stored: Option<String> = conn
            .query_row(
                "SELECT result_payload_json FROM analysis_attempt",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.is_none());
        conn.execute(
            "UPDATE run SET calibration_snapshot_json=?1",
            [CALIBRATION_JSON],
        )
        .unwrap();
        assert_eq!(
            store
                .finish(&attempt, 1, AnalysisPhase::Running, &outcome, time(3))
                .unwrap()
                .disposition,
            Disposition::Applied
        );
    }

    #[test]
    fn sqlite_commit_uncertainty_can_retry_the_exact_transition() {
        let (_root, path, conn) = fixture();
        let store = AnalysisStore::new(&path);
        let attempt = initial(&store, ATTEMPT);
        store.queue(&attempt, 0).unwrap();
        conn.execute_batch("BEGIN").unwrap();
        assert_eq!(state(&conn), ("ACTIVE".into(), 0, "QUEUED".into()));
        assert_eq!(
            store.start(&attempt, 0, time(2)).unwrap_err().0,
            "ANALYSIS_STORE_COMMIT_UNCERTAIN"
        );
        conn.execute_batch("ROLLBACK").unwrap();
        assert_eq!(state(&conn), ("ACTIVE".into(), 0, "QUEUED".into()));
        assert_eq!(
            store.start(&attempt, 0, time(2)).unwrap().disposition,
            Disposition::Applied
        );
    }
}
