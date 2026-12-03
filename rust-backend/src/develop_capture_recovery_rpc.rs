//! Read-only inspection of a native develop recording's confirmed PCM prefix.
//!
//! A run row is the authority for the expected original file identities. This
//! module never opens a path found only in a journal, mutates the DB or WAV,
//! replays a commit, or treats a checkpoint as a completed business result.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jingchen_backend::anchored_wav::AudioOpenError;
use jingchen_backend::develop_analysis_inputs::RegisteredPcmFacts;
use jingchen_backend::develop_capture_audio::{
    DevelopArtifactIdentity, DevelopRecovery, DevelopRecoverySnapshot, HeldAudioReader,
    RecoveryJournalTail,
};
use jingchen_backend::wav_store::DurablePayloadDigest;
use rusqlite::{
    limits::Limit, params, Connection, OpenFlags, OptionalExtension, TransactionBehavior,
};
use serde_json::{json, Value};

use crate::develop_analysis_store::{AnalysisStore, RegisteredAudio};
use crate::develop_capture_store::{encoding_text, PlcObservedCursor};
use crate::develop_run_history::schema_version;
use crate::develop_run_judgment::{develop_run_id, develop_uuid};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
pub(crate) type StftAudioOpenError = AudioOpenError<Error>;
const MAX_SNAPSHOT_BYTES: i64 = 1024 * 1024;
const SQL_WINDOW: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioStatus {
    Absent,
    MatchingMetadata,
    Conflict,
}

struct DbSnapshot {
    schema_version: i64,
    run_state: String,
    causal_revision: i64,
    trigger_source: String,
    plc_observation: Option<PlcObservedCursor>,
    config_id: i64,
    hardware_id: u64,
    identity: DevelopArtifactIdentity,
    config_json: String,
    hardware_json: String,
    calibration_json: String,
    config: Value,
    hardware: Value,
    calibration: Value,
    current_trace_json: Option<String>,
    audio: AudioStatus,
    audio_for_run_exists: bool,
    audio_verified_at: Option<String>,
}

fn db_error(error: impl std::fmt::Display) -> (&'static str, String) {
    (
        "CAPTURE_RECOVERY_DB",
        format!("读取运行数据库失败：{error}"),
    )
}
fn invalid(message: impl Into<String>) -> (&'static str, String) {
    ("CAPTURE_RECOVERY_INVALID", message.into())
}
fn cancelled() -> (&'static str, String) {
    ("CANCELLED", "录音恢复核验已取消".into())
}
fn was_cancelled<F: Fn() -> bool + ?Sized>(f: &F) -> bool {
    !matches!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)),
        Ok(false)
    )
}
fn cancellation_requested<F: Fn() -> bool>(f: &Mutex<F>) -> bool {
    match f.lock() {
        Ok(callback) => was_cancelled(&*callback),
        Err(_) => true,
    }
}

fn snapshot_value(text: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(text).map_err(|_| invalid("运行快照不是有效 JSON"))?;
    if !value.is_object() {
        return Err(invalid("运行快照不是 JSON 对象"));
    }
    Ok(value)
}

// Binary JSON encodings preserve signed zero and insertion order. Equality of
// serde_json::Value alone would treat -0.0 and +0.0 as equal.
fn same_snapshot(left: &Value, right: &Value) -> bool {
    match (serde_json::to_vec(left), serde_json::to_vec(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn bounded_state(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
}

fn read_snapshot<F>(db_path: &Path, run_id: &str, cancellation: Arc<Mutex<F>>) -> Result<DbSnapshot>
where
    F: Fn() -> bool + Send + 'static,
{
    if cancellation_requested(&cancellation) {
        return Err(cancelled());
    }
    if !db_path.is_absolute() {
        return Err(invalid("运行数据库需要绝对路径"));
    }
    let metadata = std::fs::symlink_metadata(db_path).map_err(db_error)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(invalid("运行数据库不是普通文件"));
    }
    let mut db = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(db_error)?;
    db.busy_timeout(Duration::from_millis(25))
        .map_err(db_error)?;
    db.set_limit(Limit::SQLITE_LIMIT_LENGTH, 4 * MAX_SNAPSHOT_BYTES as i32);
    db.execute_batch("PRAGMA query_only=ON").map_err(db_error)?;
    let deadline = Instant::now() + SQL_WINDOW;
    let interrupt = Arc::clone(&cancellation);
    db.progress_handler(
        1000,
        Some(move || cancellation_requested(&interrupt) || Instant::now() >= deadline),
    );
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(db_error)?;
    let schema_version =
        schema_version(&tx).map_err(|(_, detail)| ("CAPTURE_RECOVERY_SCHEMA", detail))?;
    let trace_projection = if crate::develop_capture_store::has_run_current_trace(&tx).map_err(db_error)? {
        "CASE WHEN typeof(current_trace_json)='text' AND octet_length(current_trace_json)<=?2 THEN current_trace_json END"
    } else {
        "NULL"
    };
    // SQL inspects the type and byte length before copying large fields
    // into Rust. No path or WAV is opened while this transaction is held.
    let row = tx.query_row(
        &format!("SELECT
          CASE WHEN typeof(ingress_kind)='text' AND length(CAST(ingress_kind AS BLOB))<=32 THEN ingress_kind END,
          CASE WHEN typeof(trigger_source)='text' AND length(CAST(trigger_source AS BLOB))<=32 THEN trigger_source END,
          CASE WHEN typeof(state)='text' AND length(CAST(state AS BLOB))<=64 THEN state END,
          causal_revision, config_id, hardware_id,
          CASE WHEN typeof(config_snapshot_json)='text' AND length(CAST(config_snapshot_json AS BLOB))<=?2
               THEN config_snapshot_json END,
          CASE WHEN typeof(hardware_snapshot_json)='text' AND length(CAST(hardware_snapshot_json AS BLOB))<=?2
               THEN hardware_snapshot_json END,
          CASE WHEN typeof(calibration_snapshot_json)='text' AND length(CAST(calibration_snapshot_json AS BLOB))<=?2
               THEN calibration_snapshot_json END,
          {trace_projection}
         FROM main.run WHERE run_id=?1 COLLATE BINARY"),
        params![run_id, MAX_SNAPSHOT_BYTES],
        |row| {
            let current_trace_json = match row.get_ref(9)? {
                rusqlite::types::ValueRef::Text(bytes) if bytes.len() <= MAX_SNAPSHOT_BYTES as usize => {
                    std::str::from_utf8(bytes).ok().map(str::to_owned)
                }
                _ => None,
            };
            Ok((
                row.get::<_,Option<String>>(0)?, row.get::<_,Option<String>>(1)?, row.get::<_,Option<String>>(2)?,
                row.get::<_,i64>(3)?, row.get::<_,i64>(4)?, row.get::<_,Option<i64>>(5)?,
                row.get::<_,Option<String>>(6)?, row.get::<_,Option<String>>(7)?, row.get::<_,Option<String>>(8)?,
                current_trace_json,
            ))
        },
    ).optional().map_err(db_error)?;
    let (ingress, trigger, state, revision, config_id, hardware_id, config, hardware, calibration, current_trace_json) =
        row.ok_or(("CAPTURE_RECOVERY_NOT_FOUND", "未找到指定运行".into()))?;
    let ingress = ingress.ok_or_else(|| invalid("运行入口字段无效"))?;
    let trigger = trigger.ok_or_else(|| invalid("运行触发字段无效"))?;
    let state = state.ok_or_else(|| invalid("运行状态字段无效"))?;
    if ingress != "CAPTURED" || !matches!(trigger.as_str(), "MANUAL" | "PLC" | "SCANNER") {
        return Err((
            "CAPTURE_RECOVERY_NOT_NATIVE",
            "该运行不是由受支持的原生录音入口创建".into(),
        ));
    }
    if !bounded_state(&state)
        || revision < 0
        || config_id <= 0
        || hardware_id.is_none_or(|id| id <= 0)
    {
        return Err(invalid("运行状态或配置身份无效"));
    }
    let config_json = config.ok_or_else(|| invalid("运行配置快照缺失、类型异常或超限"))?;
    let hardware_json = hardware.ok_or_else(|| invalid("运行硬件快照缺失、类型异常或超限"))?;
    let calibration_json =
        calibration.ok_or_else(|| invalid("运行校准快照缺失、类型异常或超限"))?;
    let config = snapshot_value(&config_json)?;
    let hardware = snapshot_value(&hardware_json)?;
    let calibration = snapshot_value(&calibration_json)?;
    let identity_value = hardware.get("capture_artifacts").cloned().ok_or((
        "CAPTURE_RECOVERY_NOT_NATIVE",
        "运行没有原生录音文件身份".into(),
    ))?;
    let identity: DevelopArtifactIdentity =
        serde_json::from_value(identity_value).map_err(|_| invalid("原生录音文件身份格式无效"))?;
    let encoding = identity.encoding().map_err(invalid)?;
    if identity.run_id != run_id
        || !develop_uuid(&identity.audio_id)
        || !develop_uuid(&identity.save_job_id)
        || identity.container != "RIFF"
        || identity.sample_rate == 0
        || identity.channels == 0
        || identity.expected_frames == 0
        || identity.source_generation == 0
        || identity.source_channels.len() != usize::from(identity.channels)
        || config["schema"].as_str() != Some("analysis-input/v1")
        || config["config"]["config_id"].as_i64() != Some(config_id)
        || config["channel_mapping"]["schema"].as_str() != Some("audio-channel-map/v1")
        || config["channel_mapping"]["channel_order"] != json!(identity.source_channels)
    {
        return Err(invalid("运行身份与原生录音配置不一致"));
    }
    if trigger == "SCANNER" && !crate::config_scan::valid_scanner_evidence(config_id, &config) {
        return Err(invalid("扫码录音的配置、工单或请求声明无效"));
    }
    let plc_observation = if trigger == "PLC" {
        Some(
            hardware
                .get("plc_observation")
                .and_then(PlcObservedCursor::read)
                .filter(|cursor| {
                    cursor.matches_run(
                        &config,
                        identity.source_generation,
                        identity.expected_frames,
                    )
                })
                .ok_or_else(|| invalid("原生 PLC 工位、观测游标或音频源代次不一致"))?,
        )
    } else {
        if hardware.get("plc_observation").is_some() {
            return Err(invalid("手动录音携带了不应存在的 PLC 观测"));
        }
        None
    };
    let binding = &hardware["native_binding"];
    let hardware_id = hardware_id.expect("validated");
    let hardware_text = hardware_id.to_string();
    let binding_revision = binding["binding_revision"]
        .as_str()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid("原生设备绑定版本无效"))?;
    let input_channels = binding["channel_count"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid("原生设备输入通道无效"))?;
    if binding["hardware_id"].as_str() != Some(hardware_text.as_str())
        || binding["sample_rate_hz"].as_u64() != Some(u64::from(identity.sample_rate))
        || identity
            .source_channels
            .iter()
            .any(|column| u64::from(*column) >= input_channels)
        || identity.source_identity
            != crate::develop_capture_plan::capture_source_identity(
                hardware_id as u64,
                binding_revision,
                run_id,
            )
        || !hardware["managed_input"].is_object()
        || !binding.is_object()
    {
        return Err(invalid("原生设备绑定与音频身份不一致"));
    }
    let path = identity
        .logical_wav_path
        .to_str()
        .ok_or_else(|| invalid("录音路径不是 UTF-8"))?;
    let frame_count =
        i64::try_from(identity.expected_frames).map_err(|_| invalid("目标帧数超出范围"))?;
    let byte_size = completed_wav_bytes(&identity)
        .and_then(|v| i64::try_from(v).ok())
        .ok_or_else(|| invalid("WAV 目标长度超出范围"))?;
    let duration_ms = i64::try_from(
        (u128::from(identity.expected_frames) * 1000).div_ceil(u128::from(identity.sample_rate)),
    )
    .map_err(|_| invalid("目标时长超出范围"))?;
    let mut stmt = tx.prepare(
        "SELECT COALESCE(run_id=?1 COLLATE BINARY,0),
             COALESCE(audio_id=?2 COLLATE BINARY AND save_job_id=?3 COLLATE BINARY
              AND run_id=?1 COLLATE BINARY AND source_kind='CAPTURED_AUDIO'
              AND source_identity=?4 COLLATE BINARY AND content_revision=1
              AND final_path=?5 COLLATE BINARY AND container_format=?11 COLLATE BINARY
              AND sample_rate_hz=?6 AND channel_count=?7 AND frame_count=?8
              AND duration_ms=?9 AND byte_size=?10
              AND typeof(closed_verified_at)='text' AND length(CAST(closed_verified_at AS BLOB)) BETWEEN 1 AND 64
              AND closed_verified_at=created_at COLLATE BINARY,0),
             CASE WHEN typeof(closed_verified_at)='text' AND length(CAST(closed_verified_at AS BLOB)) BETWEEN 1 AND 64
                  THEN closed_verified_at END
         FROM main.audio
         WHERE run_id=?1 OR audio_id=?2 OR save_job_id=?3 OR final_path=?5 COLLATE NOCASE
         LIMIT 2"
    ).map_err(db_error)?;
    let mut rows = stmt
        .query(params![
            run_id,
            identity.audio_id,
            identity.save_job_id,
            identity.source_identity,
            path,
            identity.sample_rate,
            identity.channels,
            frame_count,
            duration_ms,
            byte_size,
            encoding_text(encoding),
        ])
        .map_err(db_error)?;
    let mut audio_for_run_exists = false;
    let mut count = 0usize;
    let mut exact = false;
    let mut audio_verified_at = None;
    while let Some(row) = rows.next().map_err(db_error)? {
        count += 1;
        audio_for_run_exists |= row.get::<_, bool>(0).map_err(db_error)?;
        if row.get::<_, bool>(1).map_err(db_error)? {
            exact = true;
            audio_verified_at = row.get::<_, Option<String>>(2).map_err(db_error)?;
        }
    }
    let audio = if count == 0 {
        AudioStatus::Absent
    } else if count == 1 && exact {
        AudioStatus::MatchingMetadata
    } else {
        AudioStatus::Conflict
    };
    drop(rows);
    drop(stmt);
    // Read transaction ends here, before file identity checks or SHA reads.
    drop(tx);
    if cancellation_requested(&cancellation) {
        return Err(cancelled());
    }
    Ok(DbSnapshot {
        schema_version,
        run_state: state,
        causal_revision: revision,
        trigger_source: trigger,
        plc_observation,
        config_id,
        hardware_id: hardware_id as u64,
        identity,
        config_json,
        hardware_json,
        calibration_json,
        config,
        hardware,
        calibration,
        current_trace_json,
        audio,
        audio_for_run_exists,
        audio_verified_at,
    })
}

fn check_original_context(db: &DbSnapshot, journal: &DevelopRecoverySnapshot) -> Result<()> {
    use crate::develop_capture_plan::GOLDEN_REFERENCES;
    let context = &journal.context;
    let origin = context["frame_origin"].as_str();
    let valid_origin = match (db.trigger_source.as_str(), db.plc_observation) {
        ("PLC", Some(cursor)) => {
            origin == Some("plc_observed_cursor")
                && PlcObservedCursor::read(&context["plc_observation"]) == Some(cursor)
                && match (journal.first_source_frame, journal.trigger.as_ref()) {
                    (None, None) => true,
                    (Some(frame), Some(trigger)) => {
                        frame == cursor.first_source_frame()
                            && trigger["mode"].as_str() == origin
                            && trigger["trigger_clock_verified"].as_bool() == Some(false)
                            && PlcObservedCursor::read(&trigger["plc_observation"]) == Some(cursor)
                    }
                    _ => false,
                }
        }
        ("MANUAL" | "SCANNER", None) => {
            let allowed_origin = match db.trigger_source.as_str() {
                "MANUAL" => matches!(origin, Some("fresh_stream" | "resident_cursor")),
                "SCANNER" => origin == Some("scanner_resident_cursor")
                    && crate::config_scan::valid_scanner_evidence(db.config_id, &db.config),
                _ => false,
            };
            allowed_origin
                && context.get("plc_observation").is_none()
                && match (journal.first_source_frame, journal.trigger.as_ref()) {
                    (None, None) => true,
                    (Some(frame), Some(trigger)) => {
                        (origin != Some("fresh_stream") || frame == 0)
                            && trigger["mode"].as_str() == origin
                            && trigger["trigger_clock_verified"].as_bool() == Some(false)
                            && trigger.get("plc_observation").is_none()
                    }
                    _ => false,
                }
        }
        _ => false,
    };
    if !same_snapshot(&context["config"], &db.config)
        || !same_snapshot(&context["hardware"], &db.hardware["managed_input"])
        || !same_snapshot(&context["binding"], &db.hardware["native_binding"])
        || !same_snapshot(&context["calibration"], &db.calibration)
        || !same_snapshot(&context[GOLDEN_REFERENCES], &db.hardware[GOLDEN_REFERENCES])
        || !valid_origin
    {
        return Err(invalid("运行快照与持锁录音日志不一致"));
    }
    Ok(())
}

/// A registered native source and its original, read-only pinned WAV/JCR. The
/// file was fully verified when this object was created, and the registered
/// row plus all frozen snapshots were re-read afterwards. This does not grant
/// an analysis-attempt or business-judgment commit.
pub(crate) struct AnalysisCaptureInput {
    registered: RegisteredAudio,
    hardware_id: u64,
    pub(crate) run_state: String,
    pub(crate) causal_revision: i64,
    config_json: String,
    calibration_json: String,
    recovery: DevelopRecovery,
    current_trace_json: Option<String>,
}

impl AnalysisCaptureInput {
    pub(crate) fn registered_audio(&self) -> &RegisteredAudio {
        &self.registered
    }

    /// Exact volume path of the already verified WAV. The recovery reader
    /// continues to hold the file and its ancestors against replacement.
    pub(crate) fn verified_wav_path(&self) -> &Path {
        &self.recovery.snapshot().identity.wav_guid_path
    }

    #[cfg(feature = "production-audio")]
    pub(crate) fn wav_stamp(&self) -> Result<(std::path::PathBuf, jingchen_backend::anchored_wav::AnchoredWavStamp)> {
        self.recovery.wav_stamp().map_err(|detail| ("CAPTURE_ANALYSIS_SOURCE", detail))
    }

    #[cfg(feature = "production-audio")]
    pub(crate) fn journal_stamp(&self) -> jingchen_backend::anchored_wav::AnchoredJournalStamp {
        self.recovery.journal_stamp()
    }

    pub(crate) fn pcm_facts(&self) -> RegisteredPcmFacts<'_> {
        RegisteredPcmFacts {
            audio_id: &self.registered.audio_id,
            config_id: self.registered.config_id,
            hardware_id: self.hardware_id,
            sample_rate: self.registered.sample_rate_hz,
            channel_count: self.registered.channel_count,
            frame_count: self.registered.frame_count,
        }
    }

    pub(crate) fn config_json(&self) -> &str {
        &self.config_json
    }

    pub(crate) fn calibration_json(&self) -> &str {
        &self.calibration_json
    }

    pub(crate) fn current_trace_json(&self) -> Option<&str> {
        self.current_trace_json.as_deref()
    }

    pub(crate) fn golden_references(&self) -> Option<&Value> {
        self.recovery
            .snapshot()
            .context
            .get(crate::develop_capture_plan::GOLDEN_REFERENCES)
    }

    pub(crate) fn verified_pcm_digest(
        &mut self,
        cancelled: &impl Fn() -> bool,
    ) -> Result<DurablePayloadDigest> {
        self.recovery
            .with_verified_complete_wav(cancelled, |_, digest| digest)
            .map_err(|detail| {
                if was_cancelled(cancelled) {
                    cancelled_error()
                } else {
                    ("CAPTURE_ANALYSIS_SOURCE", detail)
                }
            })
    }

    /// Retains the same pinned read-only file while the caller decodes and
    /// analyzes it. AnalysisStore must independently compare its RegisteredAudio
    /// and run revision before changing an attempt or publishing a result.
    pub(crate) fn with_verified_pcm<T>(
        &mut self,
        cancelled: &impl Fn() -> bool,
        consume: impl FnOnce(&mut dyn HeldAudioReader) -> T,
    ) -> Result<T> {
        self.recovery
            .with_verified_complete_wav(cancelled, |reader, _digest| consume(reader))
            .map_err(|detail| {
                if was_cancelled(cancelled) {
                    cancelled_error()
                } else {
                    ("CAPTURE_ANALYSIS_SOURCE", detail)
                }
            })
    }
}

fn cancelled_error() -> (&'static str, String) {
    cancelled()
}

fn completed_wav_bytes(identity: &DevelopArtifactIdentity) -> Option<u64> {
    identity.payload_bytes(identity.expected_frames).ok()?
        .checked_add(identity.header_bytes)?
        .checked_add(identity.trailer_bytes)
}

fn registered_matches_snapshot(db: &DbSnapshot, registered: &RegisteredAudio) -> bool {
    let identity = &db.identity;
    let expected_bytes = completed_wav_bytes(identity);
    let expected_duration =
        (u128::from(identity.expected_frames) * 1000).div_ceil(u128::from(identity.sample_rate));
    db.audio == AudioStatus::MatchingMetadata
        && db.audio_for_run_exists
        && db.audio_verified_at.is_some()
        && registered.run_id == identity.run_id
        && registered.audio_id == identity.audio_id
        && registered.save_job_id == identity.save_job_id
        && registered.config_id == db.config_id
        && registered.source_identity == identity.source_identity
        && registered.content_revision == 1
        && registered.final_path == identity.logical_wav_path
        && registered.sample_rate_hz == identity.sample_rate
        && registered.channel_count == identity.channels
        && registered.frame_count == identity.expected_frames
        && identity.encoding().is_ok_and(|encoding| encoding_text(encoding) == registered.container_format())
        && Some(registered.byte_size) == expected_bytes
        && u128::from(registered.duration_ms) == expected_duration
}

fn same_db_snapshot(before: &DbSnapshot, after: &DbSnapshot) -> bool {
    before.schema_version == after.schema_version
        && before.run_state == after.run_state
        && before.causal_revision == after.causal_revision
        && before.trigger_source == after.trigger_source
        && before.plc_observation == after.plc_observation
        && before.config_id == after.config_id
        && before.hardware_id == after.hardware_id
        && before.identity == after.identity
        && before.config_json == after.config_json
        && before.hardware_json == after.hardware_json
        && before.calibration_json == after.calibration_json
        && before.audio == after.audio
        && before.audio_for_run_exists == after.audio_for_run_exists
        && before.audio_verified_at == after.audio_verified_at
}

/// Open an explicitly registered native CAPTURED WAV recording.
/// Recoverable partial prefixes, journal publication notes and legacy Python
/// files are not audio-registration or analysis authority.
pub(crate) fn open_analysis_capture(
    db_path: &Path,
    registered: &RegisteredAudio,
    cancellation: impl Fn() -> bool + Send + 'static,
) -> Result<AnalysisCaptureInput> {
    open_analysis_capture_typed(db_path, registered, cancellation).map_err(AudioOpenError::into_inner)
}

#[cfg(feature = "production-audio")]
pub(crate) fn probe_analysis_capture(
    db_path: &Path,
    registered: &RegisteredAudio,
    cancellation: impl Fn() -> bool + Send + 'static,
) -> std::result::Result<(), StftAudioOpenError> {
    let snapshot = read_snapshot(db_path, &registered.run_id, Arc::new(Mutex::new(cancellation)))?;
    if !registered_matches_snapshot(&snapshot, registered) {
        return Err(("CAPTURE_ANALYSIS_CHANGED", "原生运行和已登记音频不一致".into()).into());
    }
    DevelopRecovery::probe_files(&snapshot.identity)
        .map_err(|error| error.map(|detail| ("CAPTURE_ANALYSIS_SOURCE", detail)))
}

pub(crate) fn open_analysis_capture_typed(
    db_path: &Path,
    registered: &RegisteredAudio,
    cancellation: impl Fn() -> bool + Send + 'static,
) -> std::result::Result<AnalysisCaptureInput, StftAudioOpenError> {
    if !develop_run_id(&registered.run_id) || !develop_uuid(&registered.audio_id) {
        return Err(invalid("分析需要有效的运行和音频编号").into());
    }
    let cancellation = Arc::new(Mutex::new(cancellation));
    let before =
        read_snapshot(db_path, &registered.run_id, Arc::clone(&cancellation)).map_err(|error| {
            if cancellation_requested(&cancellation) {
                cancelled()
            } else {
                error
            }
        })?;
    if registered.frozen_inputs()
        != (
            before.config_json.as_str(),
            before.hardware_json.as_str(),
            before.calibration_json.as_str(),
        )
        || !registered_matches_snapshot(&before, registered)
        || AnalysisStore::new(db_path).registered_audio(&registered.run_id, &registered.audio_id)?
            != *registered
    {
        return Err((
            "CAPTURE_ANALYSIS_CHANGED",
            "原生运行和已登记音频不一致".into(),
        ).into());
    }
    let check = || cancellation_requested(&cancellation);
    let mut recovery = DevelopRecovery::open_typed(&before.identity, &check).map_err(|error| {
        if check() {
            cancelled().into()
        } else {
            error.map(|detail| ("CAPTURE_ANALYSIS_SOURCE", format!("无法固定原录音和日志：{detail}")))
        }
    })?;
    check_original_context(&before, recovery.snapshot())?;
    recovery.verify_complete_wav(&check).map_err(|detail| {
        if check() {
            cancelled()
        } else {
            (
                "CAPTURE_ANALYSIS_SOURCE",
                format!("完整 WAV 录音核验失败：{detail}"),
            )
        }
    })?;
    let after = read_snapshot(db_path, &registered.run_id, Arc::clone(&cancellation))
        .map_err(|error| if check() { cancelled() } else { error })?;
    if !same_db_snapshot(&before, &after)
        || !registered_matches_snapshot(&after, registered)
        || AnalysisStore::new(db_path).registered_audio(&registered.run_id, &registered.audio_id)?
            != *registered
    {
        return Err((
            "CAPTURE_ANALYSIS_CHANGED",
            "核验期间运行或音频登记发生变化".into(),
        ).into());
    }
    if check() {
        return Err(cancelled().into());
    }
    Ok(AnalysisCaptureInput {
        registered: registered.clone(),
        hardware_id: before.hardware_id,
        run_state: before.run_state,
        causal_revision: before.causal_revision,
        config_json: before.config_json,
        calibration_json: before.calibration_json,
        recovery,
        // Telemetry is not PCM identity or judgment evidence.
        current_trace_json: after.current_trace_json,
    })
}

/// Validate one run's saved identity in a short read-only SQLite transaction,
/// then pin the original WAV/JCR and hash the last synced PCM prefix. The
/// response is diagnostic only and reports DB audio registration as observed
/// in that transaction; it is not a source-fidelity or completed-test claim.
pub(crate) fn inspect_confirmed_prefix(
    db_path: &Path,
    run_id: &str,
    cancellation: impl Fn() -> bool + Send + 'static,
) -> Result<Value> {
    if !develop_run_id(run_id) {
        return Err(invalid("运行编号无效"));
    }
    let cancellation = Arc::new(Mutex::new(cancellation));
    let db = read_snapshot(db_path, run_id, Arc::clone(&cancellation)).map_err(|error| {
        if cancellation_requested(&cancellation) {
            cancelled()
        } else {
            error
        }
    })?;
    let check = || cancellation_requested(&cancellation);
    let mut recovery = DevelopRecovery::open(&db.identity, &check).map_err(|detail| {
        if check() {
            cancelled()
        } else {
            (
                "CAPTURE_RECOVERY_FILES",
                format!("无法固定原录音与日志：{detail}"),
            )
        }
    })?;
    check_original_context(&db, recovery.snapshot())?;
    let snapshot = recovery.snapshot();
    let phase = if snapshot.partial_reason.is_some() {
        "partial"
    } else if snapshot.sealed {
        "sealed"
    } else if snapshot.first_source_frame.is_some() {
        "capturing"
    } else {
        "prepared"
    };
    let tail = match snapshot.tail {
        RecoveryJournalTail::Clean => "clean",
        RecoveryJournalTail::Truncated => "truncated",
        RecoveryJournalTail::Corrupt => "corrupt",
    };
    let audio = match db.audio {
        AudioStatus::Absent => "absent",
        AudioStatus::MatchingMetadata => "matching_metadata",
        AudioStatus::Conflict => "conflict",
    };
    let sealed = snapshot.sealed;
    let prefix = if snapshot.checkpoint.is_some_and(|digest| digest.frames > 0) {
        let prefix = recovery.verify_confirmed_prefix(&check).map_err(|detail| {
            if check() {
                cancelled()
            } else {
                (
                    "CAPTURE_RECOVERY_CORRUPT",
                    format!("已同步前缀核验失败：{detail}"),
                )
            }
        })?;
        let sha256 = prefix
            .digest
            .sha256
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Some(json!({
            "start_frame": prefix.source_start.to_string(),
            "end_frame_exclusive": prefix.source_end.to_string(),
            "frames": prefix.digest.frames.to_string(),
            "pcm16_sha256": sha256,
        }))
    } else {
        None
    };
    if check() {
        return Err(cancelled());
    }
    Ok(json!({
        "run_id": run_id, "run_state": db.run_state,
        "trigger_source": db.trigger_source,
        "plc_observation": db.plc_observation.map(PlcObservedCursor::wire),
        "causal_revision": db.causal_revision.to_string(),
        "audio_id": db.identity.audio_id, "audio_for_run_exists": db.audio_for_run_exists,
        "audio_registration": audio, "phase": phase, "journal_tail": tail,
        "recording_sealed": sealed, "source_generation": db.identity.source_generation.to_string(),
        "sample_rate": db.identity.sample_rate, "channels": db.identity.channels,
        "source_channels": db.identity.source_channels,
        "expected_frames": db.identity.expected_frames.to_string(), "verified_prefix": prefix,
        "database_observation": "snapshot_before_file_verification",
        "clock_verified": false, "wav_header_verified": false,
        "business_completion_proved": false,
    }))
}

/// Export the exact independently synced prefix without opening the original
/// files for writing or changing the SQLite run. The caller supplies the
/// application's run_audio directory, never a renderer-selected destination.
pub(crate) fn copy_confirmed_prefix(
    db_path: &Path,
    run_audio_dir: &Path,
    run_id: &str,
    cancellation: impl Fn() -> bool + Send + 'static,
) -> Result<Value> {
    if !develop_run_id(run_id) {
        return Err(invalid("运行编号无效"));
    }
    let cancellation = Arc::new(Mutex::new(cancellation));
    let check = || cancellation_requested(&cancellation);
    let db = read_snapshot(db_path, run_id, Arc::clone(&cancellation)).map_err(|error| {
        if check() {
            cancelled()
        } else {
            error
        }
    })?;
    let mut recovery = DevelopRecovery::open(&db.identity, &check).map_err(|detail| {
        if check() {
            cancelled()
        } else {
            (
                "CAPTURE_RECOVERY_FILES",
                format!("无法固定原录音与日志：{detail}"),
            )
        }
    })?;
    check_original_context(&db, recovery.snapshot())?;
    let copy = recovery
        .export_confirmed_prefix(run_audio_dir, &check, || {
            let current = read_snapshot(db_path, run_id, Arc::clone(&cancellation))
                .map_err(|(_, message)| message)?;
            if !same_db_snapshot(&db, &current) {
                return Err("复制期间原录音的运行或登记事实已变化".into());
            }
            Ok(())
        })
        .map_err(|detail| {
            if check() {
                ("CANCELLED", format!("录音恢复复制已取消：{detail}"))
            } else {
                (
                    "CAPTURE_RECOVERY_COPY",
                    format!("未确认录音恢复副本：{detail}"),
                )
            }
        })?;
    let digest = copy
        .prefix
        .digest
        .sha256
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(json!({
        "run_id": run_id, "audio_id": db.identity.audio_id,
        "path": copy.path, "transcript_path": copy.transcript_path,
        "frames": copy.prefix.digest.frames.to_string(),
        "sample_rate": db.identity.sample_rate, "channels": db.identity.channels,
        "start_frame": copy.prefix.source_start.to_string(),
        "end_frame_exclusive": copy.prefix.source_end.to_string(),
        "pcm16_sha256": digest, "journal_tail": copy.prefix.journal_tail,
        "business_completion_proved": false,
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jingchen_backend::develop_capture_audio::DevelopAudioSpec;
    use jingchen_backend::wav_store::WavSpec;
    use sha2::{Digest, Sha256};
    use std::io::{Seek, SeekFrom, Write};

    const RUN: &str = "12345678-1234-4321-8234-123456781001";
    const AUDIO: &str = "12345678-1234-4321-8234-123456782001";
    const SAVE: &str = "12345678-1234-4321-8234-123456783001";

    struct Fixture {
        _temp: tempfile::TempDir,
        path: std::path::PathBuf,
        db: Connection,
        identity: DevelopArtifactIdentity,
    }

    fn fixture(with_checkpoint: bool) -> Fixture {
        fixture_with_origin(
            with_checkpoint,
            "fresh_stream",
            0,
            json!({"mode":"fresh_stream","trigger_clock_verified":false}),
        )
    }

    fn fixture_with_origin(
        with_checkpoint: bool,
        origin: &str,
        first: u64,
        trigger: Value,
    ) -> Fixture {
        fixture_with_plc(with_checkpoint, origin, first, trigger, None)
    }

    fn fixture_with_plc(
        with_checkpoint: bool,
        origin: &str,
        first: u64,
        trigger: Value,
        plc: Option<Value>,
    ) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("run_v2.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=2;
             CREATE TABLE run (
                run_id TEXT PRIMARY KEY, ingress_kind TEXT NOT NULL, trigger_source TEXT NOT NULL,
                state TEXT NOT NULL, causal_revision INTEGER NOT NULL, config_id INTEGER NOT NULL,
                hardware_id INTEGER, config_snapshot_json TEXT NOT NULL,
                hardware_snapshot_json TEXT NOT NULL, calibration_snapshot_json TEXT NOT NULL
             );
             CREATE TABLE audio (
                audio_id TEXT UNIQUE NOT NULL, save_job_id TEXT UNIQUE NOT NULL,
                run_id TEXT UNIQUE NOT NULL, source_kind TEXT NOT NULL, source_identity TEXT NOT NULL,
                content_revision INTEGER NOT NULL, final_path TEXT UNIQUE NOT NULL,
                container_format TEXT NOT NULL, sample_rate_hz INTEGER NOT NULL,
                channel_count INTEGER NOT NULL, frame_count INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL, byte_size INTEGER NOT NULL,
                closed_verified_at TEXT NOT NULL, created_at TEXT NOT NULL
             );
             CREATE TABLE analysis_attempt (attempt_id TEXT PRIMARY KEY);"
        ).unwrap();
        let mut config = json!({
            "schema":"analysis-input/v1",
            "config":{"config_id":32,"config_name":"test"},
            "channel_mapping":{"schema":"audio-channel-map/v1","channel_order":[1]},
            "workorder":{}, "analysis":{"window_start_seconds":0.0,"window_end_seconds":1.0}
        });
        if plc.is_some() {
            config["config"]["plc_id"] = json!(11);
        }
        if origin == "scanner_resident_cursor" {
            config["workorder"]["sn"] = json!("SN-01");
            config["workorder"]["scanner_ingress"] = json!({
                "schema":"develop-scanner-ingress/v1", "scan_id":"scan-1", "config_id":"32",
                "config_generation":null, "position":"resident_cursor_after_configuration_snapshot",
                "trigger_clock_verified":false,
            });
        }
        let managed = json!({"hardware_id":"42","alias":"device"});
        let binding = json!({
            "hardware_id":"42","binding_revision":"7","sample_rate_hz":48000,"channel_count":2
        });
        let calibration = json!({"hardware_id":42,"channels":[]});
        let mut context = json!({
            "config":config,"hardware":managed,"binding":binding,"calibration":calibration,
            "frame_origin":origin
        });
        if let Some(observation) = &plc {
            context["plc_observation"] = observation.clone();
        }
        let spec = DevelopAudioSpec {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
            save_job_id: SAVE.into(),
            source_identity: format!("cpal:42:7:{RUN}"),
            source_generation: 42,
            wav: WavSpec {
                sample_rate: 48_000,
                channels: 1,
                expected_frames: 6,
            },
            source_channels: vec![1],
            calibration_trailer: Vec::new(),
            context,
        };
        let samples: &[f32] = if with_checkpoint { &[0.5, -0.5] } else { &[] };
        let identity = legacy_pcm_capture(&root, "RECOV001.WAV", spec, first, trigger, samples);
        let mut hardware = json!({"managed_input":managed, "native_binding":binding,
            "capture_artifacts":identity});
        let trigger_source = if let Some(observation) = plc {
            hardware["plc_observation"] = observation;
            "PLC"
        } else if origin == "scanner_resident_cursor" {
            "SCANNER"
        } else {
            "MANUAL"
        };
        db.execute(
            "INSERT INTO run VALUES (?1,'CAPTURED',?5,'ACTIVE',0,32,42,?2,?3,?4)",
            params![
                RUN,
                config.to_string(),
                hardware.to_string(),
                calibration.to_string(),
                trigger_source
            ],
        )
        .unwrap();
        Fixture {
            _temp: temp,
            path,
            db,
            identity,
        }
    }

    /// Build the historical on-disk journal independently of the new capture writer.
    pub(crate) fn legacy_pcm_capture(
        root: &Path, leaf: &str, spec: DevelopAudioSpec, first: u64, trigger: Value, samples: &[f32],
    ) -> DevelopArtifactIdentity {
        use jingchen_backend::{anchored_wav::AnchoredDirectory, wav_store::{FinishMode, WavStore}};
        use std::io::Write;

        let anchor = AnchoredDirectory::open(root).unwrap();
        let directory_identity = anchor.identity().clone();
        let wav = anchor.create_wav(leaf, &directory_identity).unwrap();
        let journal_leaf = format!("{}.JCR", leaf.strip_suffix(".WAV").unwrap());
        let mut journal = AnchoredDirectory::open(root).unwrap().create_recovery(&journal_leaf, &directory_identity).unwrap();
        let identity = DevelopArtifactIdentity {
            run_id: spec.run_id, audio_id: spec.audio_id, save_job_id: spec.save_job_id,
            source_identity: spec.source_identity, source_generation: spec.source_generation,
            logical_wav_path: wav.path().to_owned(), wav_guid_path: wav.resolved_guid_path().to_owned(),
            journal_guid_path: journal.resolved_guid_path().to_owned(), directory_identity,
            wav_file_identity: wav.file_identity().clone(), journal_file_identity: journal.file_identity().clone(),
            sample_rate: spec.wav.sample_rate, channels: spec.wav.channels, source_channels: spec.source_channels,
            expected_frames: spec.wav.expected_frames, header_bytes: 44, trailer_bytes: spec.calibration_trailer.len() as u64,
            container: "RIFF".into(), sample_format: "PCM_S16LE".into(),
            context_sha256: Sha256::digest(serde_json::to_vec(&spec.context).unwrap()).into(),
        };
        let mut wav = WavStore::from_anchored_pcm16_with_trailer(wav, spec.wav, spec.calibration_trailer).unwrap();
        let mut records = vec![json!({"kind":"prepared","identity":identity,"context":spec.context}),
            json!({"kind":"bound","first_source_frame":first,"trigger":trigger})];
        if !samples.is_empty() {
            wav.append(samples).unwrap();
            let complete = samples.len() as u64 == spec.wav.expected_frames * u64::from(spec.wav.channels);
            if complete {
                assert_eq!(wav.finish(FinishMode::Complete).outcome, jingchen_backend::wav_store::WavOutcome::Complete);
            } else {
                wav.sync().unwrap();
            }
            let digest = wav.durable_payload_digest().unwrap();
            records.push(json!({"kind":"checkpoint","frames":digest.frames,"sha256":digest.sha256}));
            if complete {
                records.push(json!({"kind":"sealed","frames":digest.frames,"sha256":digest.sha256}));
            }
        }
        journal.write_all(b"JCDV0001").unwrap();
        let mut hash = [0u8; 32];
        for (index, record) in records.into_iter().enumerate() {
            let data = serde_json::to_vec(&record).unwrap();
            let mut frame = (data.len() as u32).to_le_bytes().to_vec();
            frame.extend_from_slice(&(index as u64).to_le_bytes());
            frame.extend_from_slice(&hash);
            frame.extend_from_slice(&data);
            hash = Sha256::digest(&frame).into();
            frame.extend_from_slice(&hash);
            journal.write_all(&frame).unwrap();
        }
        journal.sync_all().unwrap();
        identity
    }

    fn register_audio(fixture: &Fixture) -> RegisteredAudio {
        register_audio_with_size(fixture, 56)
    }

    fn register_audio_with_size(fixture: &Fixture, size: u64) -> RegisteredAudio {
        fixture.db.execute(
            "INSERT INTO audio VALUES (?1,?2,?3,'CAPTURED_AUDIO',?4,1,?5,'WAV_PCM',48000,1,6,1,?6,'2026-01-01','2026-01-01')",
            params![AUDIO, SAVE, RUN, fixture.identity.source_identity,
                fixture.identity.logical_wav_path.to_str().unwrap(), size]
        ).unwrap();
        AnalysisStore::new(&fixture.path)
            .registered_audio(RUN, AUDIO)
            .unwrap()
    }

    fn sealed_fixture() -> (Fixture, RegisteredAudio) {
        sealed_fixture_with_origin("fresh_stream")
    }

    fn sealed_fixture_with_origin(origin: &str) -> (Fixture, RegisteredAudio) {
        sealed_fixture_with_trailer(origin, false)
    }

    fn sealed_fixture_with_trailer(origin: &str, calibrated: bool) -> (Fixture, RegisteredAudio) {
        use jingchen_backend::wav_calibration_metadata::build_capture_metadata;
        let first = if origin == "fresh_stream" { 0 } else { 8192 };
        let mut fixture = fixture_with_origin(false, origin, first,
            json!({"mode":origin,"trigger_clock_verified":false}));
        let (config_json, hardware_json, calibration_json): (String, String, String) = fixture.db.query_row(
            "SELECT config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json FROM run WHERE run_id=?1",
            [RUN], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).unwrap();
        let config: Value = serde_json::from_str(&config_json).unwrap();
        let mut hardware: Value = serde_json::from_str(&hardware_json).unwrap();
        let mut calibration: Value = serde_json::from_str(&calibration_json).unwrap();
        let calibration_trailer = if calibrated {
            calibration = json!({"hardware_id":42,"calibration_revision":1,
                "channels":[[1,true,1,94.0]],"channel_standard_spls":[[1,114.0]]});
            build_capture_metadata(&[1], &calibration)
                .unwrap()
                .encode_info_list_chunk()
                .unwrap()
        } else {
            Vec::new()
        };
        let completed_size = 56 + calibration_trailer.len() as u64;
        let context = json!({"config":config,"hardware":hardware["managed_input"],
            "binding":hardware["native_binding"],"calibration":calibration,
            "frame_origin":origin});
        let spec = DevelopAudioSpec {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
            save_job_id: SAVE.into(),
            source_identity: fixture.identity.source_identity.clone(),
            source_generation: 42,
            wav: WavSpec {
                sample_rate: 48_000,
                channels: 1,
                expected_frames: 6,
            },
            source_channels: vec![1],
            calibration_trailer,
            context,
        };
        let root = fixture.path.parent().unwrap();
        fixture.identity = legacy_pcm_capture(root, "RECOV002.WAV", spec, first,
            json!({"mode":origin,"trigger_clock_verified":false}), &[0.5, -0.5, 0.0, 0.25, -0.25, 1.0]);
        hardware["capture_artifacts"] = serde_json::to_value(&fixture.identity).unwrap();
        fixture
            .db
            .execute(
                "UPDATE run SET hardware_snapshot_json=?1, calibration_snapshot_json=?2 WHERE run_id=?3",
                params![hardware.to_string(), calibration.to_string(), RUN],
            )
            .unwrap();
        let registered = register_audio_with_size(&fixture, completed_size);
        (fixture, registered)
    }

    #[test]
    fn registered_native_wav_accounts_for_the_trailer_in_both_snapshot_checks() {
        let (fixture, registered) = sealed_fixture_with_trailer("fresh_stream", true);
        let read = || read_snapshot(&fixture.path, RUN, Arc::new(Mutex::new(|| false))).unwrap();
        let snapshot = read();
        assert!(snapshot.audio == AudioStatus::MatchingMetadata);
        assert!(registered_matches_snapshot(&snapshot, &registered));
        let mut wrong_size = registered.clone();
        wrong_size.byte_size = 56;
        assert!(!registered_matches_snapshot(&snapshot, &wrong_size));
        assert!(open_analysis_capture(&fixture.path, &registered, || false).is_ok());
        fixture
            .db
            .execute("UPDATE audio SET byte_size=56 WHERE run_id=?1", [RUN])
            .unwrap();
        assert!(read().audio == AudioStatus::Conflict);
    }

    #[test]
    fn synced_prefix_is_readonly_and_bound_to_the_original_run() {
        let fixture = fixture(true);
        let before_db = std::fs::read(&fixture.path).unwrap();
        let before_wav = std::fs::read(&fixture.identity.logical_wav_path).unwrap();
        let before_journal = std::fs::read(&fixture.identity.journal_guid_path).unwrap();
        let result = inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap();
        assert_eq!(result["phase"], "capturing");
        assert_eq!(result["run_state"], "ACTIVE");
        assert_eq!(result["audio_registration"], "absent");
        assert_eq!(result["verified_prefix"]["start_frame"], "0");
        assert_eq!(result["verified_prefix"]["end_frame_exclusive"], "2");
        assert_eq!(result["verified_prefix"]["frames"], "2");
        let hash: [u8; 32] = Sha256::digest([0x00, 0x40, 0x00, 0xc0]).into();
        let expected = hash
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(result["verified_prefix"]["pcm16_sha256"], expected);
        assert_eq!(result["business_completion_proved"], false);
        assert_eq!(std::fs::read(&fixture.path).unwrap(), before_db);
        assert_eq!(
            std::fs::read(&fixture.identity.logical_wav_path).unwrap(),
            before_wav
        );
        assert_eq!(
            std::fs::read(&fixture.identity.journal_guid_path).unwrap(),
            before_journal
        );
    }

    fn plc_observation() -> Value {
        json!({
            "plc_id":"11","trigger_generation":"9007199254740993","trigger_sequence":"9007199254740995",
            "qpc_ticks":"9007199254740997","qpc_frequency_hz":"10000000","audio_generation":"42",
            "source_start_frame":"8192","trigger_clock_verified":false,
        })
    }

    fn plc_fixture(stored: Value, bound: Value, first: u64) -> Fixture {
        fixture_with_plc(
            true,
            "plc_observed_cursor",
            first,
            json!({"mode":"plc_observed_cursor","trigger_clock_verified":false,"plc_observation":bound}),
            Some(stored),
        )
    }

    #[test]
    fn plc_recovery_requires_consistent_db_context_and_bound_observation() {
        let observation = plc_observation();
        let fixture = plc_fixture(observation.clone(), observation.clone(), 8192);
        let result = inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap();
        assert_eq!(result["trigger_source"], "PLC");
        assert_eq!(result["plc_observation"], observation);
        assert_eq!(result["verified_prefix"]["start_frame"], "8192");
        assert_eq!(result["verified_prefix"]["end_frame_exclusive"], "8194");
        assert_eq!(result["clock_verified"], false);

        fixture.db.execute(
            "UPDATE run SET hardware_snapshot_json=json_set(hardware_snapshot_json,'$.plc_observation.qpc_ticks','9007199254740998')",
            [],
        ).unwrap();
        assert_eq!(
            inspect_confirmed_prefix(&fixture.path, RUN, || false)
                .unwrap_err()
                .0,
            "CAPTURE_RECOVERY_INVALID"
        );
        fixture
            .db
            .execute("UPDATE run SET hardware_snapshot_json='{}'", [])
            .unwrap();
        assert_eq!(
            inspect_confirmed_prefix(&fixture.path, RUN, || false)
                .unwrap_err()
                .0,
            "CAPTURE_RECOVERY_NOT_NATIVE"
        );
    }

    #[test]
    fn plc_recovery_rejects_other_stations_declarations_clocks_and_absolute_cursors() {
        let observation = plc_observation();
        for (key, value) in [
            ("plc_id", json!("12")),
            ("audio_generation", json!("43")),
            ("source_start_frame", json!("8193")),
            ("trigger_clock_verified", json!(true)),
            ("trigger_sequence", json!(9_007_199_254_740_995_u64)),
        ] {
            let mut bound = observation.clone();
            bound[key] = value;
            let fixture = plc_fixture(observation.clone(), bound, 8192);
            assert_eq!(
                inspect_confirmed_prefix(&fixture.path, RUN, || false)
                    .unwrap_err()
                    .0,
                "CAPTURE_RECOVERY_INVALID",
                "{key}"
            );
        }
        let fixture = plc_fixture(observation.clone(), observation.clone(), 8193);
        assert_eq!(
            inspect_confirmed_prefix(&fixture.path, RUN, || false)
                .unwrap_err()
                .0,
            "CAPTURE_RECOVERY_INVALID"
        );
        let fixture = plc_fixture(observation.clone(), observation.clone(), 8192);
        fixture.db.execute("UPDATE run SET config_snapshot_json=json_set(config_snapshot_json,'$.config.plc_id',12)",[]).unwrap();
        assert_eq!(
            inspect_confirmed_prefix(&fixture.path, RUN, || false)
                .unwrap_err()
                .0,
            "CAPTURE_RECOVERY_INVALID"
        );
    }

    #[test]
    fn resident_recovery_preserves_its_nonzero_source_window() {
        let fixture = fixture_with_origin(
            true,
            "resident_cursor",
            8_192,
            json!({"mode":"resident_cursor","trigger_clock_verified":false}),
        );
        let result = inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap();
        assert_eq!(result["verified_prefix"]["start_frame"], "8192");
        assert_eq!(result["verified_prefix"]["end_frame_exclusive"], "8194");
        assert_eq!(result["verified_prefix"]["frames"], "2");
        assert_eq!(result["clock_verified"], false);
        let directory = fixture.identity.logical_wav_path.parent().unwrap();
        let copy = copy_confirmed_prefix(&fixture.path, directory, RUN, || false).unwrap();
        assert_eq!(copy["start_frame"], "8192");
        assert_eq!(copy["end_frame_exclusive"], "8194");
        assert_eq!(
            copy["pcm16_sha256"],
            result["verified_prefix"]["pcm16_sha256"]
        );
    }

    #[test]
    fn rejects_inconsistent_origin_absolute_cursor_or_unproved_trigger_claim() {
        for (origin, first, mode, verified) in [
            ("fresh_stream", 8_192, "fresh_stream", false),
            ("resident_cursor", 8_192, "fresh_stream", false),
            ("resident_cursor", 8_192, "resident_cursor", true),
            ("unknown_origin", 8_192, "unknown_origin", false),
        ] {
            let fixture = fixture_with_origin(
                true,
                origin,
                first,
                json!({"mode":mode,"trigger_clock_verified":verified}),
            );
            let error = inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap_err();
            assert_eq!(
                error.0, "CAPTURE_RECOVERY_INVALID",
                "{origin} {first} {mode} {verified}"
            );
        }
    }

    #[test]
    fn copy_preserves_unregistered_confirmed_pcm_and_does_not_modify_originals() {
        let fixture = fixture(true);
        let wav = &fixture.identity.logical_wav_path;
        let run_audio = wav.parent().unwrap();
        let before_db = std::fs::read(&fixture.path).unwrap();
        let before_wav = std::fs::read(wav).unwrap();
        let before_journal = std::fs::read(&fixture.identity.journal_guid_path).unwrap();
        let result = copy_confirmed_prefix(&fixture.path, run_audio, RUN, || false).unwrap();
        assert_eq!(result["frames"], "2");
        assert_eq!(result["start_frame"], "0");
        assert_eq!(result["end_frame_exclusive"], "2");
        assert_eq!(result["sample_rate"], 48000);
        assert_eq!(result["channels"], 1);
        assert_eq!(result["business_completion_proved"], false);
        let copy = Path::new(result["path"].as_str().unwrap());
        assert!(copy.is_absolute());
        assert_eq!(copy.parent().unwrap().file_name().unwrap(), "recovered");
        assert_ne!(copy, wav);
        let bytes = std::fs::read(copy).unwrap();
        assert_eq!(&bytes[44..], &[0x00, 0x40, 0x00, 0xc0]);
        assert_eq!(std::fs::read(&fixture.path).unwrap(), before_db);
        assert_eq!(std::fs::read(wav).unwrap(), before_wav);
        assert_eq!(
            std::fs::read(&fixture.identity.journal_guid_path).unwrap(),
            before_journal
        );
    }

    #[test]
    fn missing_prefix_and_registered_audio_are_described_without_claiming_success() {
        let fixture = fixture(false);
        let initial = inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap();
        assert!(initial["verified_prefix"].is_null());
        fixture.db.execute(
            "INSERT INTO audio VALUES (?1,?2,?3,'CAPTURED_AUDIO',?4,1,?5,'WAV_PCM',48000,1,6,1,56,'2026-01-01','2026-01-01')",
            params![AUDIO, SAVE, RUN, fixture.identity.source_identity,
                fixture.identity.logical_wav_path.to_str().unwrap()]
        ).unwrap();
        let result = inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap();
        assert_eq!(result["audio_registration"], "matching_metadata");
        assert_eq!(result["audio_for_run_exists"], true);
        assert_eq!(result["recording_sealed"], false);
        assert_eq!(result["business_completion_proved"], false);
    }

    #[test]
    fn rejects_original_python_row_and_mismatched_frozen_snapshot() {
        let fixture = fixture(true);
        fixture.db.execute("UPDATE run SET config_snapshot_json=json_set(config_snapshot_json,'$.config.config_name','changed')", []).unwrap();
        assert_eq!(
            inspect_confirmed_prefix(&fixture.path, RUN, || false)
                .unwrap_err()
                .0,
            "CAPTURE_RECOVERY_INVALID"
        );
        fixture
            .db
            .execute("UPDATE run SET hardware_snapshot_json='{}'", [])
            .unwrap();
        assert_eq!(
            inspect_confirmed_prefix(&fixture.path, RUN, || false)
                .unwrap_err()
                .0,
            "CAPTURE_RECOVERY_NOT_NATIVE"
        );
    }

    #[test]
    fn damaged_payload_and_cancellation_fail_closed() {
        let fixture = fixture(true);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&fixture.identity.logical_wav_path)
            .unwrap();
        file.seek(SeekFrom::Start(fixture.identity.header_bytes))
            .unwrap();
        file.write_all(&[0x7f]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(
            inspect_confirmed_prefix(&fixture.path, RUN, || false)
                .unwrap_err()
                .0,
            "CAPTURE_RECOVERY_CORRUPT"
        );
        assert_eq!(
            inspect_confirmed_prefix(&fixture.path, RUN, || true)
                .unwrap_err()
                .0,
            "CANCELLED"
        );
    }

    #[test]
    fn analysis_input_isolates_optional_current_trace_and_supports_v2() {
        let (fixture, audio) = sealed_fixture();
        let read = || open_analysis_capture(&fixture.path, &audio, || false).unwrap();
        assert!(read().current_trace_json().is_none());
        let db = &fixture.db;
        db.execute_batch("ALTER TABLE run ADD COLUMN current_trace_json TEXT").unwrap();
        let trace = r#"{"schema":"run-current-trace/v1","unit":"A","samples":[[0,1]]}"#;
        db.execute("UPDATE run SET current_trace_json=?1", [trace]).unwrap();
        assert_eq!(read().current_trace_json(), Some(trace));
        for sql in ["CAST(X'FF' AS TEXT)", "X'7B7D'", "'{}' || printf('%4194304s','')"] {
            db.execute_batch(&format!("UPDATE run SET current_trace_json={sql}")).unwrap();
            assert!(read().current_trace_json().is_none(), "{sql}");
        }
    }

    #[test]
    fn analysis_input_verifies_full_file_then_borrows_the_same_pin() {
        let (fixture, registered) = sealed_fixture();
        let mut input = open_analysis_capture(&fixture.path, &registered, || false).unwrap();
        assert_eq!(input.registered_audio(), &registered);
        assert_eq!(input.pcm_facts().hardware_id, 42);
        assert_eq!(input.pcm_facts().audio_id, AUDIO);
        let original_config: String = fixture
            .db
            .query_row(
                "SELECT config_snapshot_json FROM run WHERE run_id=?1",
                [RUN],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(input.config_json(), original_config);
        assert!(std::fs::OpenOptions::new()
            .write(true)
            .open(&fixture.identity.logical_wav_path)
            .is_err());
        input
            .with_verified_pcm(&|| false, |reader| {
                reader.seek(SeekFrom::Start(44)).unwrap();
                let mut bytes = [0u8; 4];
                reader.read_exact(&mut bytes).unwrap();
                assert_eq!(bytes, [0x00, 0x40, 0x00, 0xc0]);
            })
            .unwrap();
    }

    #[test]
    fn scanner_origin_can_reopen_original_pcm_but_never_impersonates_manual() {
        let (fixture, registered) = sealed_fixture_with_origin("scanner_resident_cursor");
        let mut input = open_analysis_capture(&fixture.path, &registered, || false).unwrap();
        input.with_verified_pcm(&|| false, |reader| {
            reader.seek(SeekFrom::Start(44)).unwrap();
            let mut samples = [0u8; 4];
            reader.read_exact(&mut samples).unwrap();
            assert_eq!(samples, [0x00, 0x40, 0x00, 0xc0]);
        }).unwrap();
        drop(input);
        let result = inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap();
        assert_eq!(result["trigger_source"], "SCANNER");
        assert_eq!(result["verified_prefix"]["start_frame"], "8192");
        assert_eq!(result["clock_verified"], false);

        fixture.db.execute("UPDATE run SET trigger_source='MANUAL' WHERE run_id=?1", [RUN]).unwrap();
        assert_eq!(inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap_err().0, "CAPTURE_RECOVERY_INVALID");
        fixture.db.execute("UPDATE run SET trigger_source='SCANNER', config_snapshot_json=json_set(config_snapshot_json,'$.workorder.scanner_ingress.config_id','33') WHERE run_id=?1", [RUN]).unwrap();
        assert_eq!(inspect_confirmed_prefix(&fixture.path, RUN, || false).unwrap_err().0, "CAPTURE_RECOVERY_INVALID");
    }

    #[test]
    fn analysis_refuses_partial_unregistered_and_mismatched_audio() {
        let fixture = fixture(true);
        let registered = register_audio(&fixture);
        assert_eq!(
            open_analysis_capture(&fixture.path, &registered, || false)
                .err()
                .unwrap()
                .0,
            "CAPTURE_ANALYSIS_SOURCE"
        );
        fixture
            .db
            .execute("DELETE FROM audio WHERE audio_id=?1", [AUDIO])
            .unwrap();
        assert!(open_analysis_capture(&fixture.path, &registered, || false).is_err());
        let (complete, registered) = sealed_fixture();
        complete
            .db
            .execute("UPDATE audio SET frame_count=5 WHERE audio_id=?1", [AUDIO])
            .unwrap();
        assert!(open_analysis_capture(&complete.path, &registered, || false).is_err());
    }

    #[test]
    fn analysis_rejects_changed_file_header_and_payload() {
        for offset in [0u64, 44] {
            let (fixture, registered) = sealed_fixture();
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&fixture.identity.logical_wav_path)
                .unwrap();
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(&[0x7f]).unwrap();
            file.sync_all().unwrap();
            drop(file);
            assert_eq!(
                open_analysis_capture(&fixture.path, &registered, || false)
                    .err()
                    .unwrap()
                    .0,
                "CAPTURE_ANALYSIS_SOURCE"
            );
        }
    }
}
