//! Develop capture writes to the authority used by run history and analysis.
//!
//! The native capture owner keeps the WAV and its recovery evidence. This
//! module only writes SQLite. It neither recaptures samples nor transitions a
//! run to an analysis result when audio becomes available.

use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Seek},
    marker::PhantomData,
    num::NonZeroU64,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use jingchen_backend::{
    develop_capture_audio::verify_capture_wav_trailer,
    plc_trigger::{DetectedTrigger, TriggerId},
    qpc_alignment::TriggerQpc,
    wall_clock::timestamp_parts,
    wav_validation::{validate_wav_and_hash, WavContainer, WavEncoding},
};
use rusqlite::{
    limits::Limit, params, Connection, OpenFlags, OptionalExtension, Transaction,
    TransactionBehavior,
};
use serde_json::{json, Value};

use crate::{
    develop_run_history::schema_version,
    develop_run_judgment::{develop_run_id, develop_uuid},
};

const RUN_SCHEMA_V3: &str = include_str!("develop_run_schema_v3.sql");
const APPLICATION_ID: i64 = 1_245_924_688;
const BUSY_WINDOW: Duration = Duration::from_millis(150);
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
const MAX_TEXT_BYTES: usize = 4096;
type StoreError = (&'static str, String);
type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Copy, Debug)]
pub(crate) enum CaptureTrigger {
    Manual,
    Plc,
    Scanner,
}

impl CaptureTrigger {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Manual => "MANUAL",
            Self::Plc => "PLC",
            Self::Scanner => "SCANNER",
        }
    }
}

/// A source cursor chosen from a PLC read observed by this host. The cursor
/// is already resolved by the source owner. No physical PLC-edge accuracy
/// or ADC timing claim follows from storing this observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlcObservedCursor {
    plc_id: i64,
    event: DetectedTrigger,
    audio_generation: NonZeroU64,
    first_source_frame: u64,
}

impl PlcObservedCursor {
    pub(crate) fn new(
        plc_id: i64,
        event: DetectedTrigger,
        first_source_frame: u64,
    ) -> std::result::Result<Self, String> {
        if plc_id <= 0 || event.id.generation == 0 || event.id.sequence == 0 {
            return Err("PLC 工位、触发代次或序号无效".into());
        }
        let audio_generation = event
            .audio_generation
            .ok_or_else(|| "PLC 触发时未绑定音频源代次".to_string())?;
        Ok(Self {
            plc_id,
            event,
            audio_generation,
            first_source_frame,
        })
    }

    pub(crate) fn matches_run(self, config: &Value, generation: u64, target_frames: u64) -> bool {
        config["config"]["plc_id"].as_i64() == Some(self.plc_id)
            && self.audio_generation.get() == generation
            && self.first_source_frame.checked_add(target_frames).is_some()
    }

    pub(crate) fn matches(self, plc_id: i64, event: DetectedTrigger) -> bool {
        self.plc_id == plc_id && self.event == event
    }

    pub(crate) fn first_source_frame(self) -> u64 {
        self.first_source_frame
    }

    pub(crate) fn wire(self) -> Value {
        json!({
            "plc_id":self.plc_id.to_string(),
            "trigger_generation":self.event.id.generation.to_string(),
            "trigger_sequence":self.event.id.sequence.to_string(),
            "qpc_ticks":self.event.observed.ticks().to_string(),
            "qpc_frequency_hz":self.event.observed.frequency_hz().to_string(),
            "audio_generation":self.audio_generation.to_string(),
            "source_start_frame":self.first_source_frame.to_string(),
            "trigger_clock_verified":false,
        })
    }

    /// Recover stored observations only. This never authorizes the source
    /// owner to treat persisted fields as a new PLC trigger.
    pub(crate) fn read(value: &Value) -> Option<Self> {
        let fields = value.as_object().filter(|fields| fields.len() == 8)?;
        if fields.get("trigger_clock_verified")?.as_bool()? {
            return None;
        }
        let event = DetectedTrigger {
            id: TriggerId {
                generation: wire_decimal(fields.get("trigger_generation")?)?,
                sequence: wire_decimal(fields.get("trigger_sequence")?)?,
            },
            observed: TriggerQpc::new(
                wire_decimal(fields.get("qpc_ticks")?)?,
                wire_decimal(fields.get("qpc_frequency_hz")?)?,
            )
            .ok()?,
            audio_generation: NonZeroU64::new(wire_decimal(fields.get("audio_generation")?)?),
        };
        Self::new(
            wire_decimal(fields.get("plc_id")?)?,
            event,
            wire_decimal(fields.get("source_start_frame")?)?,
        )
        .ok()
    }
}

fn wire_decimal<T: std::str::FromStr + ToString>(value: &Value) -> Option<T> {
    let text = value.as_str()?;
    let number: T = text.parse().ok()?;
    (number.to_string() == text).then_some(number)
}

/// Freeze these facts once at acceptance. Retries must reuse the original
/// identifier, snapshots, and clock reading.
#[derive(Clone, Debug)]
pub(crate) struct AcceptedCapture {
    pub run_id: String,
    pub trigger: CaptureTrigger,
    pub config_id: i64,
    pub hardware_id: i64,
    pub config_snapshot: Value,
    pub hardware_snapshot: Value,
    pub calibration_snapshot: Value,
    pub accepted_at: SystemTime,
    pub wav_encoding: WavEncoding,
}

/// Only a native writer may supply this seal. Capture completion, sample
/// coverage, the anchored destination and SHA-256 come from its own evidence.
pub(crate) struct CaptureWavSeal {
    pub run_id: String,
    pub audio_id: String,
    pub save_job_id: String,
    pub source_identity: String,
    pub final_path: PathBuf,
    pub sample_rate_hz: u32,
    pub channel_count: u16,
    pub frame_count: u64,
    pub encoding: WavEncoding,
    pub payload_sha256: [u8; 32],
    pub artifact_identity: Value,
    pub verified_at: SystemTime,
}

pub(crate) struct VerifiedCaptureAudio<'held> {
    seal: CaptureWavSeal,
    final_path: String,
    frame_count: i64,
    duration_ms: i64,
    byte_size: i64,
    // Retain the borrow of the original file over database publication.
    reader: PhantomData<&'held mut ()>,
}

impl<'held> VerifiedCaptureAudio<'held> {
    /// Verify outside SQLite and away from a capture callback. The owner must
    /// supply its original independently sealed handle, still pinned against
    /// mutation/rename, and keep that ownership through acknowledgement.
    pub(crate) fn verify_held(
        reader: &'held mut (impl Read + Seek),
        seal: CaptureWavSeal,
        expected_trailer: &[u8],
    ) -> Result<Self> {
        if !develop_run_id(&seal.run_id)
            || !develop_uuid(&seal.audio_id)
            || !develop_uuid(&seal.save_job_id)
            || !bounded_text(&seal.source_identity)
            || seal.frame_count == 0
        {
            return Err(invalid("录音发布标识或目标帧数无效"));
        }
        let final_path = seal
            .final_path
            .to_str()
            .filter(|text| is_absolute_file_path(&seal.final_path) && bounded_text(text))
            .ok_or_else(|| invalid("录音发布需要原持有 WAV 的绝对路径"))?
            .to_owned();
        let identity = &seal.artifact_identity;
        if identity["run_id"].as_str() != Some(&seal.run_id)
            || identity["audio_id"].as_str() != Some(&seal.audio_id)
            || identity["save_job_id"].as_str() != Some(&seal.save_job_id)
            || identity["source_identity"].as_str() != Some(&seal.source_identity)
            || identity["logical_wav_path"].as_str() != Some(&final_path)
            || identity["sample_rate"].as_u64() != Some(u64::from(seal.sample_rate_hz))
            || identity["channels"].as_u64() != Some(u64::from(seal.channel_count))
            || identity["expected_frames"].as_u64() != Some(seal.frame_count)
            || identity["container"].as_str() != Some("RIFF")
        {
            return Err(evidence_error("原 WAV 与持久化预备文件身份不一致"));
        }
        let (info, digest) = validate_wav_and_hash(reader, seal.sample_rate_hz)
            .map_err(|error| evidence_error(error.to_string()))?;
        if info.container != WavContainer::Riff {
            return Err(evidence_error("develop 运行音频需要 RIFF WAV"));
        }
        if info.encoding == WavEncoding::Pcm && info.bits_per_sample != 16 {
            return Err(evidence_error("develop 普通录音需要 PCM16 WAV"));
        }
        if info.channels != seal.channel_count
            || info.frames != seal.frame_count
            || info.encoding != seal.encoding
            || digest != seal.payload_sha256
        {
            return Err(evidence_error("WAV 与原录音终态证据不一致"));
        }
        let header_bytes = identity["header_bytes"]
            .as_u64()
            .ok_or_else(|| evidence_error("已保存的 WAV 文件头长度无效"))?;
        let trailer_bytes = match identity.get("trailer_bytes") {
            None => 0,
            Some(bytes) => bytes
                .as_u64()
                .ok_or_else(|| evidence_error("已保存的 WAV 尾块长度无效"))?,
        };
        if trailer_bytes != expected_trailer.len() as u64 || trailer_bytes % 2 != 0 {
            return Err(evidence_error("WAV 尾块长度与冻结校准证据不一致"));
        }
        let length =
            verify_capture_wav_trailer(reader, header_bytes, info.data_bytes, expected_trailer)
                .map_err(evidence_error)?;
        let byte_size = i64::try_from(length)
            .ok()
            .filter(|size| *size > 0)
            .ok_or_else(|| evidence_error("WAV 字节长度超出范围"))?;
        let frame_count =
            i64::try_from(info.frames).map_err(|_| evidence_error("WAV 帧数超出范围"))?;
        let duration = (u128::from(info.frames) * 1000).div_ceil(u128::from(info.sample_rate));
        let duration_ms =
            i64::try_from(duration).map_err(|_| evidence_error("WAV 时长超出范围"))?;
        Ok(Self {
            seal,
            final_path,
            frame_count,
            duration_ms,
            byte_size,
            reader: PhantomData,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NonAnalysisTerminalState {
    Failed,
    Canceled,
    Interrupted,
}

impl NonAnalysisTerminalState {
    fn text(self) -> &'static str {
        match self {
            Self::Failed => "FAILED",
            Self::Canceled => "CANCELED",
            Self::Interrupted => "INTERRUPTED",
        }
    }
}

pub(crate) struct CaptureTerminal {
    pub state: NonAnalysisTerminalState,
    pub code: String,
    pub summary: Option<String>,
    pub terminal_at: SystemTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Disposition {
    Applied,
    AlreadyApplied,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MutationReceipt {
    pub disposition: Disposition,
    pub state: String,
    pub causal_revision: i64,
}

struct StoredRun {
    state: String,
    causal_revision: i64,
    same_acceptance: bool,
}

impl StoredRun {
    fn receipt(self, disposition: Disposition) -> MutationReceipt {
        MutationReceipt {
            disposition,
            state: self.state,
            causal_revision: self.causal_revision,
        }
    }

    fn require_active(&self, expected_revision: i64) -> Result<()> {
        if self.state != "ACTIVE" || self.causal_revision != expected_revision {
            return Err(conflict("录音运行已变化，请核对原运行和原 WAV"));
        }
        Ok(())
    }
}

struct EncodedAcceptance<'a> {
    run: &'a AcceptedCapture,
    accepted_at: String,
    config: String,
    hardware: String,
    calibration: String,
}

impl<'a> EncodedAcceptance<'a> {
    fn new(conn: &Connection, run: &'a AcceptedCapture) -> Result<Self> {
        if !develop_run_id(&run.run_id) || run.config_id <= 0 || run.hardware_id <= 0 {
            return Err(invalid("录音运行、配置或硬件标识无效"));
        }
        validate_capture_envelope(&run.config_snapshot)?;
        validate_artifact_identity(run)?;
        Ok(Self {
            run,
            accepted_at: utc(conn, run.accepted_at)?,
            config: snapshot(&run.config_snapshot)?,
            hardware: snapshot(&run.hardware_snapshot)?,
            calibration: snapshot(&run.calibration_snapshot)?,
        })
    }

    fn lookup(&self, db: &Connection) -> Result<Option<StoredRun>> {
        db.query_row(
            "SELECT state, causal_revision,
                ingress_kind='CAPTURED' AND trigger_source=?2
                AND config_id=?3 AND hardware_id IS ?4
                AND config_snapshot_json=?5 COLLATE BINARY
                AND hardware_snapshot_json=?6 COLLATE BINARY
                AND calibration_snapshot_json=?7 COLLATE BINARY
                AND accepted_at=?8 COLLATE BINARY
                AND imported_source_identity IS NULL
                AND imported_source_path IS NULL
                AND imported_expected_frame_count IS NULL
             FROM main.run WHERE run_id=?1 COLLATE BINARY",
            params![
                self.run.run_id,
                self.run.trigger.text(),
                self.run.config_id,
                self.run.hardware_id,
                self.config,
                self.hardware,
                self.calibration,
                self.accepted_at,
            ],
            |row| {
                Ok(StoredRun {
                    state: row.get(0)?,
                    causal_revision: row.get(1)?,
                    same_acceptance: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(db_error)?
        .map(|run| {
            if !run.same_acceptance {
                return Err(conflict("运行编号已绑定其他接受事实"));
            }
            Ok(run)
        })
        .transpose()
    }

    fn require(&self, db: &Connection) -> Result<StoredRun> {
        self.lookup(db)?
            .ok_or_else(|| conflict("尚无该录音的接受记录"))
    }
}

/// Bootstrap a missing run database or upgrade a recognized v2 database in place.
/// Never follow links or replace an existing regular file.
pub(crate) fn ensure_initialized(db_path: &Path) -> Result<()> {
    use std::io::ErrorKind;

    if !is_absolute_file_path(db_path) {
        return Err(invalid("运行数据库需要绝对路径"));
    }
    let parent = db_path.parent().ok_or_else(|| invalid("运行数据库需要绝对路径"))?;
    check_database_ancestors(parent)?;
    if database_file_exists(db_path)? {
        return upgrade_v2_if_present(db_path);
    }
    fs::create_dir_all(parent).map_err(db_error)?;

    let staging = tempfile::Builder::new()
        .prefix("run_v2.db.")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(db_error)?;
    let conn = Connection::open_with_flags(
        staging.path(),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ).map_err(db_error)?;
    conn.execute_batch(RUN_SCHEMA_V3).map_err(db_error)?;
    if schema_version(&conn).map_err(schema_error)? != 3 {
        return Err(("CAPTURE_STORE_SCHEMA", "新运行数据库必须为版本 3".into()));
    }
    conn.close().map_err(|(_, error)| db_error(error))?;
    staging.as_file().sync_all().map_err(db_error)?;
    // Close the file handle before moving it on Windows, but retain the
    // TempPath to clean up staging on either a race or a failed publish.
    let staging = staging.into_temp_path();
    match publish_new_database(&staging, db_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists && database_file_exists(db_path)? => {
            upgrade_v2_if_present(db_path)
        }
        Err(error) => Err(db_error(error)),
    }
}

fn upgrade_v2_if_present(db_path: &Path) -> Result<()> {
    let store = CaptureStore::new(db_path);
    let reader = store.open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    match reader.pragma_query_value(None, "application_id", |row| row.get::<_, i64>(0)) {
        Ok(APPLICATION_ID) => {},
        Ok(_) => return Ok(()),
        // Bootstrap has always left unrelated regular files untouched.
        Err(rusqlite::Error::SqliteFailure(error, _)) if error.code == rusqlite::ErrorCode::NotADatabase => return Ok(()),
        Err(error) => return Err(db_error(error)),
    }
    if reader.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0)).map_err(db_error)? != 2 {
        return Ok(());
    }
    drop(reader);
    let mut conn = store.open_write()?;
    conn.pragma_update(None, "foreign_keys", false).map_err(db_error)?;
    let migrated = (|| {
        let tx = immediate(&mut conn)?;
        if schema_version(&tx).map_err(schema_error)? == 2 {
            // Use the same table definition and indexes as fresh v3 databases.
            let (_, audio) = RUN_SCHEMA_V3.split_once("CREATE TABLE audio (").expect("v3 audio schema");
            let (table, rest) = audio.split_once("\n);").expect("v3 audio table end");
            let (indexes, _) = rest.split_once("\nCREATE TABLE analysis_attempt").expect("v3 audio indexes");
            tx.execute_batch(&format!(
                "CREATE TABLE audio_v3 ({table}\n);
                 INSERT INTO audio_v3 SELECT * FROM audio;
                 DROP TABLE audio;
                 ALTER TABLE audio_v3 RENAME TO audio;
                 {indexes}"
            )).map_err(db_error)?;
            if tx.prepare("PRAGMA foreign_key_check").map_err(db_error)?.exists([]).map_err(db_error)? {
                return Err(db_error("运行库外键检查失败，已取消版本升级"));
            }
            tx.pragma_update(None, "user_version", 3).map_err(db_error)?;
        }
        commit(tx)
    })();
    let restored = conn.pragma_update(None, "foreign_keys", true).map_err(db_error);
    migrated.and(restored)
}

fn check_database_ancestors(parent: &Path) -> Result<()> {
    // Walk from the root toward the file so we never inspect a descendant of
    // an existing reparse point, even when intermediate directories are absent.
    let ancestors: Vec<_> = parent.ancestors().take_while(|path| path.parent().is_some()).collect();
    for ancestor in ancestors.into_iter().rev() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.is_dir() && !is_link_or_reparse_point(&meta) => {}
            Ok(_) => return Err(db_error("运行数据库路径包含重解析点或非普通目录")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(db_error(error)),
        }
    }
    Ok(())
}

fn database_file_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !is_link_or_reparse_point(&meta) => Ok(true),
        Ok(_) => Err(db_error("运行数据库路径并非普通文件")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(db_error(error)),
    }
}

fn is_link_or_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
fn publish_new_database(staging: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, SetFileAttributesW, FILE_ATTRIBUTE_NORMAL, MOVEFILE_WRITE_THROUGH,
    };

    let wide_path = |path: &Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let source = wide_path(staging);
    let destination = wide_path(target);
    // SAFETY: both paths are NUL-terminated and valid for the calls. Omitting
    // MOVEFILE_REPLACE_EXISTING makes a competing publisher safe.
    if unsafe {
        SetFileAttributesW(source.as_ptr(), FILE_ATTRIBUTE_NORMAL) == 0
            || MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_WRITE_THROUGH) == 0
    } {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn publish_new_database(staging: &Path, target: &Path) -> std::io::Result<()> {
    fs::hard_link(staging, target)
}

pub(crate) struct CaptureStore<'path> {
    db_path: &'path Path,
}

impl<'path> CaptureStore<'path> {
    pub(crate) fn new(db_path: &'path Path) -> Self {
        Self { db_path }
    }

    /// Optional preflight to call before allocating a writer or accepting a
    /// trigger. The mutation rechecks the schema in its own transaction.
    pub(crate) fn check_encoding(&self, encoding: WavEncoding) -> Result<()> {
        let conn = self.open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let version = schema_version(&conn).map_err(schema_error)?;
        if version == 2 && encoding == WavEncoding::IeeeFloat {
            drop(conn);
            ensure_initialized(self.db_path)?;
            let conn = self.open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            return require_encoding(schema_version(&conn).map_err(schema_error)?, encoding);
        }
        require_encoding(version, encoding)
    }

    pub(crate) fn accept(&self, run: &AcceptedCapture) -> Result<MutationReceipt> {
        let mut conn = self.open_write()?;
        let accepted = EncodedAcceptance::new(&conn, run)?;
        let tx = immediate(&mut conn)?;
        require_encoding(schema_version(&tx).map_err(schema_error)?, run.wav_encoding)?;
        if let Some(stored) = accepted.lookup(&tx)? {
            return Ok(stored.receipt(Disposition::AlreadyApplied));
        }
        let inserted = tx
            .execute(
                "INSERT INTO main.run
                  (run_id, ingress_kind, trigger_source, config_id, hardware_id, causal_revision,
                   config_snapshot_json, hardware_snapshot_json, calibration_snapshot_json, state,
                   judgment_source, accepted_at, updated_at)
                 VALUES (?1,'CAPTURED',?2,?3,?4,0,?5,?6,?7,'ACTIVE','NONE',?8,?8)",
                params![
                    run.run_id,
                    run.trigger.text(),
                    run.config_id,
                    run.hardware_id,
                    accepted.config,
                    accepted.hardware,
                    accepted.calibration,
                    accepted.accepted_at,
                ],
            )
            .map_err(db_error)?;
        if inserted != 1 {
            return Err(conflict("无法登记录音接受事实"));
        }
        let stored = accepted.require(&tx)?;
        stored.require_active(0)?;
        commit(tx)?;
        Ok(stored.receipt(Disposition::Applied))
    }

    #[cfg(test)]
    pub(crate) fn publish_audio(
        &self,
        run: &AcceptedCapture,
        expected_revision: i64,
        audio: &VerifiedCaptureAudio<'_>,
    ) -> Result<MutationReceipt> {
        self.publish_audio_with_current_trace(run, expected_revision, audio, None)
    }

    /// Replay an exact already indexed fact regardless of subsequent run
    /// progress. A new publication always requires the expected ACTIVE state.
    pub(crate) fn publish_audio_with_current_trace(
        &self,
        run: &AcceptedCapture,
        expected_revision: i64,
        audio: &VerifiedCaptureAudio<'_>,
        current_trace_json: Option<&str>,
    ) -> Result<MutationReceipt> {
        if expected_revision < 0
            || run.run_id != audio.seal.run_id
            || run.wav_encoding != audio.seal.encoding
            || run.hardware_snapshot["capture_artifacts"] != audio.seal.artifact_identity
            || run.config_snapshot["channel_mapping"]["channel_order"]
                .as_array()
                .is_none_or(|order| order.len() != usize::from(audio.seal.channel_count))
        {
            return Err(invalid("WAV 凭据与目标运行不一致"));
        }
        let mut conn = self.open_write()?;
        let accepted = EncodedAcceptance::new(&conn, run)?;
        let verified_at = utc(&conn, audio.seal.verified_at)?;
        let tx = immediate(&mut conn)?;
        require_encoding(
            schema_version(&tx).map_err(schema_error)?,
            audio.seal.encoding,
        )?;
        let stored = accepted.require(&tx)?;
        if index_is_present(&tx, audio, &verified_at)? {
            return Ok(stored.receipt(Disposition::AlreadyApplied));
        }
        stored.require_active(expected_revision)?;
        let inserted = tx
            .execute(
                "INSERT INTO main.audio
                  (audio_id, save_job_id, run_id, source_kind, source_identity, content_revision,
                   final_path, container_format, sample_rate_hz, channel_count, frame_count,
                   duration_ms, byte_size, closed_verified_at, created_at)
                 VALUES (?1,?2,?3,'CAPTURED_AUDIO',?4,1,?5,?6,?7,?8,?9,?10,?11,?12,?12)",
                params![
                    audio.seal.audio_id,
                    audio.seal.save_job_id,
                    audio.seal.run_id,
                    audio.seal.source_identity,
                    audio.final_path,
                    encoding_text(audio.seal.encoding),
                    audio.seal.sample_rate_hz,
                    audio.seal.channel_count,
                    audio.frame_count,
                    audio.duration_ms,
                    audio.byte_size,
                    verified_at,
                ],
            )
            .map_err(db_error)?;
        if inserted != 1 || !index_is_present(&tx, audio, &verified_at)? {
            return Err(conflict("录音登记后的数据库事实不一致"));
        }
        if let Some(trace) = current_trace_json {
            // The complete trace is bounded by the sampler's fixed capacity.
            debug_assert!(trace.len() <= MAX_SNAPSHOT_BYTES);
            if has_run_current_trace(&tx).map_err(db_error)? {
                let updated = tx.execute(
                    "UPDATE main.run SET current_trace_json=?1 WHERE run_id=?2 COLLATE BINARY",
                    params![trace, run.run_id],
                ).map_err(db_error)?;
                if updated != 1 {
                    return Err(conflict("无法保存本次录音的电流采样"));
                }
            }
        }
        commit(tx)?;
        Ok(stored.receipt(Disposition::Applied))
    }

    /// Capture failures, cancellations and interruptions have no judgment.
    /// A downstream analysis attempt already attached to the run takes
    /// ownership of its terminal transition.
    pub(crate) fn finish(
        &self,
        run: &AcceptedCapture,
        expected_revision: i64,
        terminal: &CaptureTerminal,
    ) -> Result<MutationReceipt> {
        if expected_revision < 0
            || !bounded_text(&terminal.code)
            || terminal
                .summary
                .as_deref()
                .is_some_and(|summary| !bounded_text(summary))
        {
            return Err(invalid("录音终态版本、原因或说明无效"));
        }
        let mut conn = self.open_write()?;
        let accepted = EncodedAcceptance::new(&conn, run)?;
        let terminal_at = utc(&conn, terminal.terminal_at)?;
        let tx = immediate(&mut conn)?;
        schema_version(&tx).map_err(schema_error)?;
        let stored = accepted.require(&tx)?;
        if stored.causal_revision == expected_revision
            && stored.state == terminal.state.text()
            && terminal_matches(&tx, &run.run_id, terminal, &terminal_at)?
        {
            return Ok(stored.receipt(Disposition::AlreadyApplied));
        }
        stored.require_active(expected_revision)?;
        let changed = tx
            .execute(
                "UPDATE main.run SET state=?3, terminal_code=?4, terminal_summary=?5,
                    terminal_at=?6, updated_at=?6
                 WHERE run_id=?1 AND causal_revision=?2 AND state='ACTIVE'
                   AND judgment_source='NONE' AND judgment IS NULL AND judged_at IS NULL
                   AND manual_judgment_revision IS NULL AND fault_type IS NULL
                   AND NOT EXISTS (SELECT 1 FROM main.analysis_attempt WHERE run_id=?1)",
                params![
                    run.run_id,
                    expected_revision,
                    terminal.state.text(),
                    terminal.code,
                    terminal.summary,
                    terminal_at,
                ],
            )
            .map_err(db_error)?;
        if changed != 1 || !terminal_matches(&tx, &run.run_id, terminal, &terminal_at)? {
            return Err(conflict("运行终态已变化或已交由分析处理"));
        }
        let stored = accepted.require(&tx)?;
        if stored.state != terminal.state.text() || stored.causal_revision != expected_revision {
            return Err(conflict("录音终态写入后不一致"));
        }
        commit(tx)?;
        Ok(stored.receipt(Disposition::Applied))
    }

    fn open(&self, access: OpenFlags) -> Result<Connection> {
        if !is_absolute_file_path(self.db_path) {
            return Err(invalid("运行数据库需要绝对路径"));
        }
        let metadata = fs::symlink_metadata(self.db_path).map_err(db_error)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err((
                "CAPTURE_STORE_DATABASE",
                "运行数据库路径并非普通文件".into(),
            ));
        }
        let conn = Connection::open_with_flags(
            self.db_path,
            access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(db_error)?;
        conn.busy_timeout(BUSY_WINDOW).map_err(db_error)?;
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 4 * MAX_SNAPSHOT_BYTES as i32);
        Ok(conn)
    }

    fn open_write(&self) -> Result<Connection> {
        let conn = self.open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(db_error)?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(db_error)?;
        Ok(conn)
    }
}

pub(super) fn has_run_current_trace(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('run','main') WHERE name='current_trace_json' COLLATE NOCASE)",
        [],
        |row| row.get(0),
    )
}

fn index_is_present(
    db: &Connection,
    audio: &VerifiedCaptureAudio<'_>,
    verified_at: &str,
) -> Result<bool> {
    // The disjunction uses the authority's independent unique indexes;
    // explicitly inspect every match to distinguish an exact replay from a
    // stolen ID or case-insensitive destination collision.
    let mut statement = db
        .prepare(
            "SELECT audio_id=?1 COLLATE BINARY AND save_job_id=?2 COLLATE BINARY
            AND run_id=?3 COLLATE BINARY AND source_kind='CAPTURED_AUDIO'
            AND source_identity=?4 COLLATE BINARY AND content_revision=1
            AND final_path=?5 COLLATE BINARY AND container_format=?6
            AND sample_rate_hz=?7 AND channel_count=?8 AND frame_count=?9
            AND duration_ms=?10 AND byte_size=?11
            AND closed_verified_at=?12 COLLATE BINARY AND created_at=?12 COLLATE BINARY
         FROM main.audio
         WHERE audio_id=?1 OR save_job_id=?2 OR run_id=?3 OR final_path=?5 COLLATE NOCASE
         LIMIT 2",
        )
        .map_err(db_error)?;
    let mut rows = statement
        .query(params![
            audio.seal.audio_id,
            audio.seal.save_job_id,
            audio.seal.run_id,
            audio.seal.source_identity,
            audio.final_path,
            encoding_text(audio.seal.encoding),
            audio.seal.sample_rate_hz,
            audio.seal.channel_count,
            audio.frame_count,
            audio.duration_ms,
            audio.byte_size,
            verified_at,
        ])
        .map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(false);
    };
    if !row.get::<_, bool>(0).map_err(db_error)? || rows.next().map_err(db_error)?.is_some() {
        return Err(conflict("音频标识或保存路径已绑定不同事实，保留原 WAV"));
    }
    Ok(true)
}

fn terminal_matches(
    db: &Connection,
    run_id: &str,
    terminal: &CaptureTerminal,
    terminal_at: &str,
) -> Result<bool> {
    db.query_row(
        "SELECT state=?2
          AND terminal_code IS ?3 AND terminal_summary IS ?4 AND terminal_at IS ?5
          AND judgment_source='NONE' AND judgment IS NULL AND judged_at IS NULL
          AND manual_judgment_revision IS NULL AND fault_type IS NULL
         FROM main.run WHERE run_id=?1",
        params![
            run_id,
            terminal.state.text(),
            terminal.code,
            terminal.summary,
            terminal_at
        ],
        |row| row.get(0),
    )
    .map_err(db_error)
}

fn validate_capture_envelope(value: &Value) -> Result<()> {
    let captured_mapping = &value["channel_mapping"];
    let order = captured_mapping["channel_order"].as_array();
    let mut channels = BTreeSet::new();
    let valid_order = order.is_some_and(|order| {
        !order.is_empty()
            && order
                .iter()
                .all(|channel| channel.as_u64().is_some_and(|index| channels.insert(index)))
    });
    let analysis = &value["analysis"];
    let start = analysis["window_start_seconds"].as_f64();
    let end = analysis["window_end_seconds"].as_f64();
    let valid_window = start
        .zip(end)
        .is_some_and(|(start, end)| start >= 0.0 && end > start);
    let valid_toolchain = analysis.get("toolchain").is_some_and(|toolchain| {
        toolchain.is_null()
            || (object_len(toolchain, 7)
                && [
                    "toolchain_id",
                    "execution_revision",
                    "execution_mode",
                    "entrypoint",
                    "package_dir",
                ]
                .iter()
                .all(|key| toolchain[*key].as_str().is_some_and(bounded_text))
                && toolchain["params"].is_object()
                && positive_float(&toolchain["timeout_seconds"]))
    });
    let valid_execution = match (analysis.get("ai_models"), analysis.get("ai_strategy")) {
        (None, None) => object_len(analysis, 6),
        (Some(Value::Null), Some(Value::Null)) => {
            object_len(analysis, 8)
                && analysis["toolchain"].is_null()
                && analysis["algorithm_revision"]
                    == crate::develop_capture_plan::AI_UNAVAILABLE_REVISION
        }
        (Some(_), Some(_)) => {
            object_len(analysis, 8)
                && crate::develop_capture_plan::frozen_multi_ai(analysis).is_ok()
        }
        _ => false,
    };
    if !object_len(value, 5)
        || value["schema"].as_str() != Some("analysis-input/v1")
        || !value["config"].is_object()
        || !value["workorder"].is_object()
        || !object_len(captured_mapping, 2)
        || captured_mapping["schema"].as_str() != Some("audio-channel-map/v1")
        || !valid_order
        || !valid_execution
        || !analysis["window_start_seconds"].is_f64()
        || !analysis["window_end_seconds"].is_f64()
        || !valid_window
        || !analysis["algorithm_revision"]
            .as_str()
            .is_some_and(bounded_text)
        || !positive_float(&analysis["execution_timeout_seconds"])
        || !analysis
            .get("queue_timeout_seconds")
            .is_some_and(|value| value.is_null() || positive_float(value))
        || !valid_toolchain
    {
        return Err(invalid("录音配置快照不是 develop 的分析输入和采集通道映射"));
    }
    Ok(())
}

fn validate_artifact_identity(run: &AcceptedCapture) -> Result<()> {
    let identity = &run.hardware_snapshot["capture_artifacts"];
    let channel_order = &run.config_snapshot["channel_mapping"]["channel_order"];
    let expected_count = channel_order.as_array().map_or(0, Vec::len);
    if identity["run_id"].as_str() != Some(&run.run_id)
        || !identity["audio_id"].as_str().is_some_and(develop_uuid)
        || !identity["save_job_id"].as_str().is_some_and(develop_uuid)
        || !identity["source_identity"]
            .as_str()
            .is_some_and(bounded_text)
        || identity["source_channels"] != *channel_order
        || identity["channels"].as_u64() != Some(expected_count as u64)
        || !identity["sample_rate"]
            .as_u64()
            .is_some_and(|rate| u32::try_from(rate).is_ok() && rate > 0)
        || !identity["expected_frames"]
            .as_u64()
            .is_some_and(|frames| i64::try_from(frames).is_ok() && frames > 0)
        || !identity["source_generation"]
            .as_u64()
            .is_some_and(|generation| generation > 0)
        || identity["container"].as_str() != Some("RIFF")
        || !matches!(
            (run.wav_encoding, identity["sample_format"].as_str()),
            (WavEncoding::Pcm, Some("PCM_S16LE"))
                | (WavEncoding::IeeeFloat, Some("IEEE_FLOAT32LE" | "FLOAT32"))
        )
        || !["logical_wav_path", "wav_guid_path", "journal_guid_path"]
            .iter()
            .all(|key| {
                identity[*key].as_str().is_some_and(|path| {
                    bounded_text(path) && is_absolute_file_path(Path::new(path))
                })
            })
        || ![
            "directory_identity",
            "wav_file_identity",
            "journal_file_identity",
        ]
        .iter()
        .all(|key| identity[*key].is_object())
    {
        return Err(invalid("录音接受需要与原 WAV 和日志一致的已准备文件身份"));
    }
    Ok(())
}

fn object_len(value: &Value, count: usize) -> bool {
    value
        .as_object()
        .is_some_and(|object| object.len() == count)
}

fn positive_float(value: &Value) -> bool {
    value.is_f64() && value.as_f64().is_some_and(|value| value > 0.0)
}

fn snapshot(value: &Value) -> Result<String> {
    if !value.is_object() {
        return Err(invalid("录音快照必须为 JSON 对象"));
    }
    let text = serde_json::to_string(value).map_err(|error| invalid(&error.to_string()))?;
    if text.len() > MAX_SNAPSHOT_BYTES {
        return Err(invalid("录音快照超出存储范围"));
    }
    Ok(text)
}

fn is_absolute_file_path(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

fn bounded_text(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_TEXT_BYTES && !value.contains('\0')
}

fn utc(conn: &Connection, original: SystemTime) -> Result<String> {
    let (date, micros) = timestamp_parts(conn, original, 0).map_err(|message| invalid(&message))?;
    if date.len() != 19 {
        return Err(invalid("录音 UTC 时间超出运行库范围"));
    }
    Ok(format!("{date}.{micros:06}Z"))
}

pub(super) fn encoding_text(encoding: WavEncoding) -> &'static str {
    match encoding {
        WavEncoding::Pcm => "WAV_PCM",
        WavEncoding::IeeeFloat => "WAV_IEEE_FLOAT",
    }
}

fn require_encoding(version: i64, encoding: WavEncoding) -> Result<()> {
    if version == 2 && encoding == WavEncoding::IeeeFloat {
        return Err((
            "CAPTURE_STORE_ENCODING",
            "运行库版本 2 仅支持 PCM WAV，IEEE float WAV 需要版本 3".into(),
        ));
    }
    Ok(())
}

fn immediate(conn: &mut Connection) -> Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)
}

fn commit(tx: Transaction<'_>) -> Result<()> {
    tx.commit().map_err(|error| {
        (
            "CAPTURE_STORE_COMMIT_UNCERTAIN",
            format!("SQLite 提交结果待核对，保留原录音并使用其原始事实重试：{error}"),
        )
    })
}

fn invalid(message: &str) -> StoreError {
    ("CAPTURE_STORE_ARGUMENT", message.into())
}

fn conflict(message: &str) -> StoreError {
    ("CAPTURE_STORE_CONFLICT", message.into())
}

fn evidence_error(message: impl Into<String>) -> StoreError {
    ("CAPTURE_STORE_WAV", message.into())
}

fn schema_error((_, message): StoreError) -> StoreError {
    ("CAPTURE_STORE_SCHEMA", message)
}

fn db_error(error: impl std::fmt::Display) -> StoreError {
    (
        "CAPTURE_STORE_DATABASE",
        format!("读写录音运行数据库失败：{error}"),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{io::Cursor, time::UNIX_EPOCH};

    const RUN_A: &str = "12345678-1234-4321-8234-123456781001";
    const RUN_B: &str = "12345678-1234-4321-8234-123456781002";
    const AUDIO_A: &str = "12345678-1234-4321-8234-123456782001";
    const AUDIO_B: &str = "12345678-1234-4321-8234-123456782002";
    const SAVE_A: &str = "12345678-1234-4321-8234-123456783001";
    const SAVE_B: &str = "12345678-1234-4321-8234-123456783002";

    #[test]
    fn bootstrap_creates_schema_v3_in_missing_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/data/run_v2.db");
        assert!(crate::develop_run_history::open_read_only(&path).unwrap().is_none());
        assert!(!path.parent().unwrap().exists());
        ensure_initialized(&path).unwrap();
        let conn = crate::develop_run_history::open_read_only(&path).unwrap().unwrap();
        assert_eq!(conn.pragma_query_value(None, "application_id", |r| r.get::<_, i64>(0)).unwrap(), 1245924688);
        assert_eq!(conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), 3);
        assert_eq!(schema_version(&conn).unwrap(), 3);
        let store = CaptureStore::new(&path);
        store.check_encoding(WavEncoding::Pcm).unwrap();
        store.check_encoding(WavEncoding::IeeeFloat).unwrap();
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn bootstrap_preserves_existing_regular_files_and_rejects_directory_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run_v2.db");
        ensure_initialized(&path).unwrap();
        CaptureStore::new(&path).accept(&accepted(dir.path(), RUN_A, WavEncoding::Pcm)).unwrap();
        let before = fs::read(&path).unwrap();
        ensure_initialized(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);

        let existing_dir = dir.path().join("directory");
        fs::create_dir(&existing_dir).unwrap();
        let error = ensure_initialized(&existing_dir).unwrap_err();
        assert_eq!(error.0, "CAPTURE_STORE_DATABASE");
        assert!(error.1.contains("运行数据库路径并非普通文件"));
        assert!(existing_dir.is_dir());
        let unknown_file = dir.path().join("unknown.db");
        fs::write(&unknown_file, b"existing unknown format").unwrap();
        ensure_initialized(&unknown_file).unwrap();
        assert_eq!(fs::read(unknown_file).unwrap(), b"existing unknown format");
    }

    #[test]
    fn bootstrap_rejects_relative_paths_and_non_directory_parents() {
        assert_eq!(ensure_initialized(Path::new("run_v2.db")).unwrap_err().0, "CAPTURE_STORE_ARGUMENT");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, b"untouched").unwrap();
        assert_eq!(ensure_initialized(&file.join("run_v2.db")).unwrap_err().0, "CAPTURE_STORE_DATABASE");
        assert_eq!(fs::read(file).unwrap(), b"untouched");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn bootstrap_never_follows_a_link_at_the_target_or_parent() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink as symlink_dir;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_dir;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        if let Err(error) = symlink_dir(&real, &link) {
            #[cfg(windows)]
            if error.raw_os_error() == Some(1314) {
                eprintln!("symlink test requires Windows developer mode or symlink privilege");
                return;
            }
            panic!("cannot create fixture symlink: {error}");
        }
        assert_eq!(ensure_initialized(&link).unwrap_err().0, "CAPTURE_STORE_DATABASE");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(ensure_initialized(&link.join("run_v2.db")).unwrap_err().0, "CAPTURE_STORE_DATABASE");
        assert!(!real.join("run_v2.db").exists());
    }

    #[cfg(windows)]
    #[test]
    fn bootstrap_rejects_junctions_at_or_above_the_data_directory() {
        use std::os::windows::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = dir.path().join("junction");
        let output = std::process::Command::new(std::env::var_os("ComSpec").unwrap())
            .args(["/d", "/c"])
            .raw_arg(format!("mklink /J \"{}\" \"{}\"", link.display(), real.display()))
            .output().unwrap();
        assert!(output.status.success(), "mklink failed: {output:?}");

        for path in [link.join("missing/data/run_v2.db"), link.join("run_v2.db")] {
            let error = ensure_initialized(&path).unwrap_err();
            assert_eq!(error.0, "CAPTURE_STORE_DATABASE");
            assert!(error.1.contains("运行数据库路径包含重解析点或非普通目录"), "{path:?}: {error:?}");
        }
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
        let real_db = real.join("run_v2.db");
        fs::write(&real_db, b"existing file").unwrap();
        assert_eq!(ensure_initialized(&link.join("run_v2.db")).unwrap_err().0, "CAPTURE_STORE_DATABASE");
        assert_eq!(fs::read(real_db).unwrap(), b"existing file");
    }

    pub(crate) fn fixture(version: i64) -> (tempfile::TempDir, PathBuf, Connection) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_v2.db");
        let conn = Connection::open(&path).unwrap();
        let formats = if version == 2 {
            "container_format = 'WAV_PCM'"
        } else {
            "container_format IN ('WAV_PCM','WAV_IEEE_FLOAT')"
        };
        conn.execute_batch(&format!(
            "PRAGMA application_id = 1245924688;
             PRAGMA user_version = {version};
             PRAGMA foreign_keys=ON;
             CREATE TABLE run (
                run_id TEXT NOT NULL PRIMARY KEY, ingress_kind TEXT NOT NULL, trigger_source TEXT NOT NULL,
                config_id INTEGER NOT NULL, hardware_id INTEGER, imported_source_identity TEXT,
                imported_source_path TEXT, imported_expected_frame_count INTEGER,
                causal_revision INTEGER NOT NULL CHECK(causal_revision >= 0),
                config_snapshot_json TEXT NOT NULL CHECK(json_type(config_snapshot_json)='object'),
                hardware_snapshot_json TEXT NOT NULL CHECK(json_type(hardware_snapshot_json)='object'),
                calibration_snapshot_json TEXT NOT NULL CHECK(json_type(calibration_snapshot_json)='object'),
                current_trace_json TEXT, state TEXT NOT NULL, judgment TEXT, judgment_source TEXT NOT NULL,
                fault_type TEXT, manual_judgment_revision INTEGER, judged_at TEXT, terminal_code TEXT,
                terminal_summary TEXT, accepted_at TEXT NOT NULL, terminal_at TEXT, updated_at TEXT NOT NULL,
                CHECK((state='ACTIVE' AND terminal_at IS NULL AND terminal_code IS NULL
                   AND terminal_summary IS NULL AND judgment_source='NONE')
                   OR (state<>'ACTIVE' AND terminal_at IS NOT NULL AND terminal_code IS NOT NULL))
             );
             CREATE TABLE audio (
                audio_id TEXT NOT NULL PRIMARY KEY, save_job_id TEXT NOT NULL UNIQUE,
                run_id TEXT NOT NULL UNIQUE REFERENCES run(run_id) ON DELETE RESTRICT,
                source_kind TEXT NOT NULL, source_identity TEXT NOT NULL, content_revision INTEGER NOT NULL,
                final_path TEXT NOT NULL COLLATE NOCASE UNIQUE,
                container_format TEXT NOT NULL CHECK({formats}),
                sample_rate_hz INTEGER NOT NULL, channel_count INTEGER NOT NULL, frame_count INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL, byte_size INTEGER NOT NULL,
                closed_verified_at TEXT NOT NULL, created_at TEXT NOT NULL, UNIQUE(audio_id, run_id)
             );
             CREATE TABLE analysis_attempt (
                attempt_id TEXT NOT NULL PRIMARY KEY, run_id TEXT NOT NULL REFERENCES run(run_id),
                audio_id TEXT NOT NULL, attempt_kind TEXT NOT NULL, state TEXT NOT NULL,
                judgment TEXT, result_payload_json TEXT, error_code TEXT, error_summary TEXT, queued_at TEXT NOT NULL,
                started_at TEXT, terminal_at TEXT, updated_at TEXT NOT NULL,
                FOREIGN KEY(audio_id,run_id) REFERENCES audio(audio_id,run_id)
             );
             CREATE UNIQUE INDEX uq_attempt_initial_per_run ON analysis_attempt(run_id)
                WHERE attempt_kind='INITIAL';"
        )).unwrap();
        (directory, path, conn)
    }

    fn accepted(directory: &Path, run_id: &str, wav_encoding: WavEncoding) -> AcceptedCapture {
        let (audio_id, save_job_id) = if run_id == RUN_A {
            (AUDIO_A, SAVE_A)
        } else {
            (AUDIO_B, SAVE_B)
        };
        AcceptedCapture {
            run_id: run_id.into(),
            trigger: CaptureTrigger::Plc,
            config_id: 32,
            hardware_id: 42,
            config_snapshot: json!({
                "schema":"analysis-input/v1",
                "config":{"config_id":32,"config_name":"定子"},
                "workorder":{},
                "channel_mapping":{"schema":"audio-channel-map/v1","channel_order":[4]},
                "analysis":{
                    "window_start_seconds":0.0,"window_end_seconds":0.01,"algorithm_revision":"fixture",
                    "execution_timeout_seconds":2.0,"queue_timeout_seconds":null,"toolchain":null,
                },
            }),
            hardware_snapshot: json!({
                "id":42,
                "hardware_revision":5,
                "capture_artifacts":{
                    "run_id":run_id,"audio_id":audio_id,"save_job_id":save_job_id,
                    "source_identity":format!("binding-{run_id}"),
                    "source_generation":1,"sample_rate":2000,"channels":1,"source_channels":[4],
                    "expected_frames":5,"header_bytes":44,"container":"RIFF",
                    "sample_format":if wav_encoding==WavEncoding::Pcm {"PCM_S16LE"} else {"FLOAT32"},
                    "logical_wav_path":directory.join("record.wav"),"wav_guid_path":directory.join("record.wav"),
                    "journal_guid_path":directory.join(format!("{run_id}.jcr")),
                    "directory_identity":{"volume_serial":1,"file_id":(vec![0; 16])},
                    "wav_file_identity":{"volume_serial":1,"file_id":(vec![1; 16])},
                    "journal_file_identity":{"volume_serial":1,"file_id":(vec![2; 16])},
                }
            }),
            calibration_snapshot: json!({"id":42,"calibration_revision":3}),
            accepted_at: UNIX_EPOCH + Duration::from_secs(1_726_000_000),
            wav_encoding,
        }
    }

    #[test]
    fn multi_ai_admission_accepts_only_complete_paired_snapshots() {
        use crate::develop_capture_plan::tests::{install_multi, multi_plan};
        let db = rusqlite::Connection::open_in_memory().unwrap();
        install_multi(&db);
        let plan = multi_plan(&db);
        let snapshot = plan.config_snapshot;
        validate_capture_envelope(&snapshot).unwrap();
        let facts = jingchen_backend::develop_analysis_inputs::RegisteredPcmFacts {
            audio_id: AUDIO_A,
            config_id: plan.config_id,
            hardware_id: plan.hardware.hardware_id,
            sample_rate: plan.spec.sample_rate,
            channel_count: plan.spec.channels,
            frame_count: plan.spec.expected_frames,
        };
        jingchen_backend::develop_analysis_inputs::FrozenDevelopAnalysis::decode(
            facts,
            &snapshot.to_string(),
            &plan.calibration_snapshot.to_string(),
        )
        .unwrap();
        #[cfg(feature = "production-audio")]
        assert!(crate::develop_analysis_store::check_initial_analysis_input(&snapshot).unwrap());
        assert_eq!(snapshot["analysis"].as_object().unwrap().len(), 8);
        for key in [
            "ai_models",
            "ai_strategy",
            "toolchain",
            "queue_timeout_seconds",
        ] {
            let mut bad = snapshot.clone();
            bad["analysis"].as_object_mut().unwrap().remove(key);
            assert!(validate_capture_envelope(&bad).is_err());
            bad["analysis"]["unknown"] = Value::Null;
            assert!(validate_capture_envelope(&bad).is_err());
        }
        let model = &snapshot["analysis"]["ai_models"][0];
        let recipe_tuple = model["recipe"]
            .as_object()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for (path, value) in [
            ("/ai_models/0/recipe", Value::Array(recipe_tuple)),
            ("/toolchain", Value::Null),
            ("/toolchain", model["recipe"].clone()),
            ("/ai_models", Value::Null),
            ("/ai_models", json!([])),
            ("/ai_models", json!(vec![model; 17])),
            ("/ai_strategy", Value::Null),
            ("/ai_strategy/min_pass_count", json!(2)),
            ("/ai_strategy/strategy", json!("unknown")),
            ("/ai_models/0/order", json!(1)),
            ("/ai_models/0/is_deciding", json!(1)),
            ("/ai_models/0/decision_threshold", json!(0.3)),
            ("/ai_models/0/timeout_ms", json!(-1)),
            ("/ai_models/0/recipe/execution_revision", json!("bad")),
            (
                "/ai_models/0/recipe/execution_mode",
                json!({"resident_process":null}),
            ),
            ("/ai_strategy/strategy", json!({"at_least_n":null})),
            ("/ai_models/0/recipe/params", Value::Null),
            ("/ai_models/0/recipe/timeout_seconds", json!(2.0)),
        ] {
            let mut bad = snapshot.clone();
            *bad["analysis"].pointer_mut(path).unwrap() = value;
            assert!(validate_capture_envelope(&bad).is_err(), "{path}");
        }
        db.execute("UPDATE ai_toolchain_table SET enabled=0", [])
            .unwrap();
        let mut unavailable = multi_plan(&db).config_snapshot;
        validate_capture_envelope(&unavailable).unwrap();
        unavailable["analysis"]["algorithm_revision"] = json!("legacy-judgment/v1");
        assert!(validate_capture_envelope(&unavailable).is_err());
    }

    fn sealed_wav(
        directory: &Path,
        run: &AcceptedCapture,
        audio_id: &str,
        save_job_id: &str,
    ) -> (Cursor<Vec<u8>>, CaptureWavSeal) {
        let (tag, payload): (u16, Vec<u8>) = match run.wav_encoding {
            WavEncoding::Pcm => (1, 222_i16.to_le_bytes().repeat(5)),
            WavEncoding::IeeeFloat => (3, 0.125_f32.to_le_bytes().repeat(5)),
        };
        let frame_width = if tag == 1 { 2_u16 } else { 4 };
        let sample_rate_hz = 2_000_u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&sample_rate_hz.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate_hz * u32::from(frame_width)).to_le_bytes());
        bytes.extend_from_slice(&frame_width.to_le_bytes());
        bytes.extend_from_slice(&(frame_width * 8).to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&payload);
        let seal = CaptureWavSeal {
            run_id: run.run_id.clone(),
            audio_id: audio_id.into(),
            save_job_id: save_job_id.into(),
            source_identity: format!("binding-{}", run.run_id),
            final_path: directory.join("record.wav"),
            sample_rate_hz,
            channel_count: 1,
            frame_count: 5,
            encoding: run.wav_encoding,
            payload_sha256: Sha256::digest(payload).into(),
            artifact_identity: run.hardware_snapshot["capture_artifacts"].clone(),
            verified_at: run.accepted_at + Duration::from_secs(2),
        };
        (Cursor::new(bytes), seal)
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn held_wav_requires_the_exact_frozen_trailer_without_hashing_it_as_pcm() {
        use jingchen_backend::wav_calibration_metadata::build_capture_metadata;
        let (directory, _, _) = fixture(3);
        let mut run = accepted(directory.path(), RUN_A, WavEncoding::Pcm);
        run.calibration_snapshot = json!({"hardware_id":42,"calibration_revision":3,
            "channels":[[4,true,1,94.0]],"channel_standard_spls":[[4,94.0]]});
        let metadata = build_capture_metadata(&[4], &run.calibration_snapshot).unwrap();
        let trailer = metadata.encode_info_list_chunk().unwrap();
        let mut substitute = metadata;
        substitute.recorded_channels[0].v2pa_factor = Some(2.0023744672545722);
        let substitute = substitute.encode_info_list_chunk().unwrap();
        assert_ne!(trailer, substitute);
        assert_eq!(trailer.len(), substitute.len());

        // Omitted trailer_bytes keeps plain legacy files valid.
        let (mut legacy, seal) = sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
        assert!(seal.artifact_identity.get("trailer_bytes").is_none());
        assert!(VerifiedCaptureAudio::verify_held(&mut legacy, seal, &[]).is_ok());

        run.hardware_snapshot["capture_artifacts"]["trailer_bytes"] = json!(trailer.len());
        for (tail, matches) in [(&trailer, true), (&substitute, false)] {
            let (reader, seal) = sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
            let mut bytes = reader.into_inner();
            let pcm_digest: [u8; 32] = Sha256::digest(&bytes[44..]).into();
            assert_eq!(seal.payload_sha256, pcm_digest);
            bytes.extend_from_slice(tail);
            let riff_size = (bytes.len() as u32 - 8).to_le_bytes();
            bytes[4..8].copy_from_slice(&riff_size);
            let mut reader = Cursor::new(bytes);
            assert_eq!(
                validate_wav_and_hash(&mut reader, 2000).unwrap().1,
                pcm_digest
            );
            let length = reader.get_ref().len() as i64;
            match VerifiedCaptureAudio::verify_held(&mut reader, seal, &trailer) {
                Ok(proof) if matches => {
                    assert_eq!(proof.seal.payload_sha256, pcm_digest);
                    assert_eq!(proof.byte_size, length);
                }
                Err(error) if !matches => assert_eq!(error.0, "CAPTURE_STORE_WAV"),
                _ => panic!("held verification disagreed with byte-exact trailer comparison"),
            }
        }
    }

    #[test]
    fn current_trace_is_optional_and_cannot_be_overwritten_by_publication_replay() {
        let trace = r#"{"schema":"run-current-trace/v1","unit":"A","samples":[[0,1]]}"#;
        for (version, current) in [(2, Some(trace)), (3, None), (3, Some(trace))] {
            let (directory, path, conn) = fixture(version);
            if version == 2 {
                conn.execute_batch("ALTER TABLE run DROP COLUMN current_trace_json").unwrap();
            }
            let store = CaptureStore::new(&path);
            let run = accepted(directory.path(), RUN_A, WavEncoding::Pcm);
            let (mut reader, seal) = sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
            let proof = VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]).unwrap();
            store.accept(&run).unwrap();
            assert_eq!(store.publish_audio_with_current_trace(&run, 0, &proof, current).unwrap().disposition,
                Disposition::Applied);
            assert_eq!(store.publish_audio_with_current_trace(&run, 0, &proof, Some("{}")).unwrap().disposition,
                Disposition::AlreadyApplied);
            if version == 3 {
                let saved: Option<String> = conn.query_row("SELECT current_trace_json FROM run", [], |row| row.get(0)).unwrap();
                assert_eq!(saved.as_deref(), current);
                if current.is_some() {
                    use crate::develop_run_data_export::{export_authorized, RunDataExportOptions};
                    use std::io::Read;

                    // A saved WAV does not itself make the run exportable.
                    // Export the retained trace after a terminal outcome.
                    store.finish(&run, 0, &CaptureTerminal {
                        state: NonAnalysisTerminalState::Failed,
                        code: "FIXTURE_NO_ANALYSIS".into(),
                        summary: None,
                        terminal_at: SystemTime::now().max(run.accepted_at),
                    }).unwrap();
                    let target = directory.path().join("current.zip");
                    export_authorized(&path, &[RUN_A.into()], RunDataExportOptions {
                        include_excel: false, include_audio: false,
                        include_database: false, include_current_csv: true,
                    }, &target, || false, || Ok(())).unwrap();
                    let mut zip = zip::ZipArchive::new(fs::File::open(target).unwrap()).unwrap();
                    let name = zip.file_names().find(|name| name.ends_with("/current.csv")).unwrap().to_owned();
                    let mut csv = String::new();
                    zip.by_name(&name).unwrap().read_to_string(&mut csv).unwrap();
                    assert_eq!(csv, "time_sec,current_a\n0,1\n");
                }
            }
            assert_eq!(count(&conn, "audio"), 1);
        }
    }

    #[test]
    fn acceptance_and_float_audio_are_idempotent_without_claiming_analysis() {
        let (directory, path, conn) = fixture(3);
        let store = CaptureStore::new(&path);
        let run = accepted(directory.path(), RUN_A, WavEncoding::IeeeFloat);
        let (mut reader, seal) = sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
        let proof = VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]).unwrap();
        assert_eq!(
            store.publish_audio(&run, 0, &proof).unwrap_err().0,
            "CAPTURE_STORE_CONFLICT"
        );
        assert_eq!(
            store.accept(&run).unwrap().disposition,
            Disposition::Applied
        );
        assert_eq!(
            store.accept(&run).unwrap().disposition,
            Disposition::AlreadyApplied
        );
        let mut altered = run.clone();
        altered.hardware_snapshot["hardware_revision"] = json!(6);
        assert_eq!(
            store.accept(&altered).unwrap_err().0,
            "CAPTURE_STORE_CONFLICT"
        );
        assert_eq!(
            store.publish_audio(&run, 1, &proof).unwrap_err().0,
            "CAPTURE_STORE_CONFLICT"
        );
        assert_eq!(
            store.publish_audio(&run, 0, &proof).unwrap().disposition,
            Disposition::Applied
        );
        assert_eq!(
            store.publish_audio(&run, 0, &proof).unwrap().disposition,
            Disposition::AlreadyApplied
        );
        assert_eq!(count(&conn, "run"), 1);
        assert_eq!(count(&conn, "audio"), 1);
        assert_eq!(count(&conn, "analysis_attempt"), 0);
        let facts: (
            String,
            i64,
            Option<String>,
            String,
            i64,
            i64,
            i64,
            i64,
            String,
        ) = conn
            .query_row(
                "SELECT run.state, causal_revision, judgment, container_format, frame_count,
                byte_size, duration_ms, content_revision, trigger_source
             FROM audio JOIN run USING(run_id)",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            facts,
            (
                "ACTIVE".into(),
                0,
                None,
                "WAV_IEEE_FLOAT".into(),
                5,
                64,
                3,
                1,
                "PLC".into()
            )
        );
    }

    #[test]
    fn v2_mutation_rechecks_encoding_even_without_preflight() {
        let (directory, path, conn) = fixture(2);
        let store = CaptureStore::new(&path);
        let mut run = accepted(directory.path(), RUN_A, WavEncoding::IeeeFloat);
        assert_eq!(store.accept(&run).unwrap_err().0, "CAPTURE_STORE_ENCODING");
        assert_eq!(count(&conn, "run"), 0);
        run = accepted(directory.path(), RUN_A, WavEncoding::Pcm);
        store.check_encoding(run.wav_encoding).unwrap();
        store.accept(&run).unwrap();
        let (mut reader, seal) = sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
        let proof = VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]).unwrap();
        store.publish_audio(&run, 0, &proof).unwrap();
        let format: String = conn
            .query_row("SELECT container_format FROM audio", [], |row| row.get(0))
            .unwrap();
        assert_eq!(format, "WAV_PCM");
    }

    #[test]
    fn float_preflight_upgrades_v2_preserving_legacy_audio_and_dependent_attempt() {
        let (dir, path, conn) = fixture(2);
        let store = CaptureStore::new(&path);
        let legacy = accepted(dir.path(), RUN_A, WavEncoding::Pcm);
        store.accept(&legacy).unwrap();
        let (mut reader, seal) = sealed_wav(dir.path(), &legacy, AUDIO_A, SAVE_A);
        store.publish_audio(&legacy, 0, &VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]).unwrap()).unwrap();
        conn.execute("INSERT INTO analysis_attempt (attempt_id,run_id,audio_id,attempt_kind,state,queued_at,updated_at)
                      VALUES ('legacy',?1,?2,'INITIAL','QUEUED','then','then')", params![RUN_A,AUDIO_A]).unwrap();
        let legacy_audio = || conn.query_row(
            "SELECT container_format,final_path,byte_size FROM audio WHERE audio_id=?1", [AUDIO_A],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?)),
        ).unwrap();
        let before = legacy_audio();

        store.check_encoding(WavEncoding::IeeeFloat).unwrap();
        ensure_initialized(&path).unwrap(); // idempotent after preflight
        assert_eq!(schema_version(&conn).unwrap(), 3);
        assert_eq!(legacy_audio(), before);
        assert_eq!(conn.query_row("SELECT audio_id FROM analysis_attempt WHERE attempt_id='legacy'", [], |r| r.get::<_, String>(0)).unwrap(), AUDIO_A);
        assert_eq!(conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, u32>(0)).unwrap(), 0);
        assert_eq!(conn.query_row("SELECT count(*) FROM pragma_index_list('audio') WHERE name LIKE 'audiotable_%' AND [unique]=1", [], |r| r.get::<_, u32>(0)).unwrap(), 4);

        let mut new = accepted(dir.path(), RUN_B, WavEncoding::IeeeFloat);
        let identity = &mut new.hardware_snapshot["capture_artifacts"];
        identity["sample_format"] = json!("IEEE_FLOAT32LE");
        let float_path = dir.path().join("voltage.wav");
        identity["logical_wav_path"] = json!(float_path);
        identity["wav_guid_path"] = json!(float_path);
        store.accept(&new).unwrap();
        let (mut reader, mut seal) = sealed_wav(dir.path(), &new, AUDIO_B, SAVE_B);
        seal.final_path = float_path;
        store.publish_audio(&new, 0, &VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]).unwrap()).unwrap();
        assert_eq!(conn.query_row("SELECT container_format FROM audio WHERE audio_id=?1", [AUDIO_B], |r| r.get::<_, String>(0)).unwrap(), "WAV_IEEE_FLOAT");
    }

    #[test]
    fn v2_upgrade_rolls_back_if_foreign_key_check_fails() {
        let (_dir, path, conn) = fixture(2);
        conn.execute_batch("PRAGMA foreign_keys=OFF;
            INSERT INTO audio VALUES('a','s','absent','CAPTURED_AUDIO','x',1,'x','WAV_PCM',48000,1,1,1,46,'then','then');
            PRAGMA foreign_keys=ON;").unwrap();
        assert!(ensure_initialized(&path).is_err());
        assert_eq!(schema_version(&conn).unwrap(), 2);
        assert_eq!(count(&conn, "audio"), 1);
        assert_eq!(conn.query_row("SELECT count(*) FROM sqlite_schema WHERE name='audio_v3'", [], |r| r.get::<_, u32>(0)).unwrap(), 0);
    }

    #[test]
    fn capture_acceptance_requires_format_to_match_encoding() {
        let (dir, path, conn) = fixture(3);
        let mut run = accepted(dir.path(), RUN_A, WavEncoding::IeeeFloat);
        run.hardware_snapshot["capture_artifacts"]["sample_format"] = json!("PCM_S16LE");
        assert_eq!(CaptureStore::new(&path).accept(&run).unwrap_err().0, "CAPTURE_STORE_ARGUMENT");
        assert_eq!(count(&conn, "run"), 0);
    }

    #[test]
    fn wrong_payload_and_conflicting_wav_identity_never_replace_existing_facts() {
        let (directory, path, conn) = fixture(3);
        let store = CaptureStore::new(&path);
        let run = accepted(directory.path(), RUN_A, WavEncoding::IeeeFloat);
        let (mut reader, seal) = sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
        reader.get_mut()[47] ^= 1;
        assert!(matches!(
            VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]),
            Err(("CAPTURE_STORE_WAV", _))
        ));
        store.accept(&run).unwrap();
        // Identical bytes and paths are insufficient when the current
        // pinned file identity differs from the frozen reservation.
        let (mut replacement, mut replacement_seal) =
            sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
        replacement_seal.artifact_identity["wav_file_identity"]["file_id"][0] = json!(3);
        let replacement_proof =
            VerifiedCaptureAudio::verify_held(&mut replacement, replacement_seal, &[]).unwrap();
        assert_eq!(
            store
                .publish_audio(&run, 0, &replacement_proof)
                .unwrap_err()
                .0,
            "CAPTURE_STORE_ARGUMENT"
        );
        assert_eq!(count(&conn, "audio"), 0);
        let (mut reader, seal) = sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
        let proof = VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]).unwrap();
        store.publish_audio(&run, 0, &proof).unwrap();

        let mut other = accepted(directory.path(), RUN_B, WavEncoding::IeeeFloat);
        other.hardware_snapshot["capture_artifacts"]["logical_wav_path"] =
            json!(directory.path().join("RECORD.wav"));
        store.accept(&other).unwrap();
        let (mut other_reader, mut other_seal) =
            sealed_wav(directory.path(), &other, AUDIO_B, SAVE_B);
        other_seal.final_path.set_file_name("RECORD.wav");
        let other_proof = VerifiedCaptureAudio::verify_held(&mut other_reader, other_seal, &[]).unwrap();
        assert_eq!(
            store.publish_audio(&other, 0, &other_proof).unwrap_err().0,
            "CAPTURE_STORE_CONFLICT"
        );
        assert_eq!(count(&conn, "audio"), 1);
        assert_eq!(
            store.publish_audio(&run, 0, &proof).unwrap().disposition,
            Disposition::AlreadyApplied
        );
    }

    #[test]
    fn terminal_cas_preserves_saved_audio_and_exact_acknowledgment() {
        let (directory, path, conn) = fixture(3);
        let store = CaptureStore::new(&path);
        let run = accepted(directory.path(), RUN_A, WavEncoding::Pcm);
        let terminal = CaptureTerminal {
            state: NonAnalysisTerminalState::Canceled,
            code: "MANUAL_STOPPED".into(),
            summary: Some("操作员取消".into()),
            terminal_at: run.accepted_at + Duration::from_secs(3),
        };
        store.accept(&run).unwrap();
        let (mut reader, seal) = sealed_wav(directory.path(), &run, AUDIO_A, SAVE_A);
        let proof = VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]).unwrap();
        store.publish_audio(&run, 0, &proof).unwrap();
        conn.execute("UPDATE run SET causal_revision=2 WHERE run_id=?1", [RUN_A])
            .unwrap();
        assert_eq!(
            store.finish(&run, 0, &terminal).unwrap_err().0,
            "CAPTURE_STORE_CONFLICT"
        );
        assert_eq!(
            store.finish(&run, 2, &terminal).unwrap().disposition,
            Disposition::Applied
        );
        assert_eq!(
            store.finish(&run, 2, &terminal).unwrap().disposition,
            Disposition::AlreadyApplied
        );
        assert_eq!(
            store.publish_audio(&run, 0, &proof).unwrap().state,
            "CANCELED"
        );
        assert_eq!(count(&conn, "audio"), 1);
        let mut other = accepted(directory.path(), RUN_B, WavEncoding::Pcm);
        other.hardware_snapshot["capture_artifacts"]["logical_wav_path"] =
            json!(directory.path().join("other.wav"));
        store.accept(&other).unwrap();
        assert_eq!(
            store.finish(&other, 0, &terminal).unwrap().state,
            "CANCELED"
        );
        let (mut reader, mut seal) = sealed_wav(directory.path(), &other, AUDIO_B, SAVE_B);
        seal.final_path.set_file_name("other.wav");
        let proof = VerifiedCaptureAudio::verify_held(&mut reader, seal, &[]).unwrap();
        assert_eq!(
            store.publish_audio(&other, 0, &proof).unwrap_err().0,
            "CAPTURE_STORE_CONFLICT"
        );
        assert_eq!(count(&conn, "audio"), 1);
    }

    #[test]
    fn ambiguous_sqlite_commit_can_be_retried_with_the_same_identity() {
        let (directory, path, conn) = fixture(3);
        let store = CaptureStore::new(&path);
        let run = accepted(directory.path(), RUN_A, WavEncoding::IeeeFloat);
        // A rollback-journal reader allows the insertion to execute but
        // holds a shared lock that prevents its COMMIT.
        conn.execute_batch("BEGIN").unwrap();
        assert_eq!(count(&conn, "run"), 0);
        assert_eq!(
            store.accept(&run).unwrap_err().0,
            "CAPTURE_STORE_COMMIT_UNCERTAIN"
        );
        conn.execute_batch("ROLLBACK").unwrap();
        assert_eq!(count(&conn, "run"), 0);
        assert_eq!(
            store.accept(&run).unwrap().disposition,
            Disposition::Applied
        );
        assert_eq!(
            store.accept(&run).unwrap().disposition,
            Disposition::AlreadyApplied
        );
        assert_eq!(count(&conn, "run"), 1);
    }
}
