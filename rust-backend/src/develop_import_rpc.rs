//! Session-scoped custody and idempotent readback for develop offline imports.
//!
//! This adapter owns the selected file and its one import identity. Long file
//! operations execute on the caller's worker outside the session mutex.

use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard,
};

use jingchen_backend::config_id_history::ConfigIdHistory;
use jingchen_backend::playback_wav::{Container, Encoding, WavInfo};
use jingchen_backend::record_analysis::imported::{
    default_window, resolve_import_window, ChannelAssignment, ImportFrameRange, ImportRequest,
    ImportedSource,
};
use jingchen_backend::{config_read, wav_calibration_metadata};
use rusqlite::Transaction;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::database;
use crate::develop_capture_rpc::new_uuid;
use crate::develop_import_audio::{self, ImportIds, ImportReceipt};
use crate::develop_run_judgment::{develop_uuid, reserve_unique_run_id, RunIdReservation};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Default)]
pub(crate) struct ImportSession {
    inner: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    revision: u64,
    current: Option<Selected>,
}

struct Selected {
    identity: SelectionId,
    _reservation: Option<RunIdReservation>,
    config_db: PathBuf,
    config_id: i64,
    config_generation: Option<String>,
    config_sha256: [u8; 32],
    source: Option<ImportedSource>,
    phase: Phase,
    detail: Option<String>,
    invalidated: Arc<AtomicBool>,
}

#[derive(Clone)]
struct SelectionId {
    session: u64,
    token: String,
    ids: ImportIds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Selected,
    Saving,
    Registered,
    Uncertain,
    PublishedUnregistered,
    StagedOnly,
    Failed,
}

impl Phase {
    fn text(self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::Saving => "saving",
            Self::Registered => "registered",
            Self::Uncertain => "uncertain",
            Self::PublishedUnregistered => "published_unregistered",
            Self::StagedOnly => "staged_only",
            Self::Failed => "failed",
        }
    }

    fn replaceable(self) -> Result<()> {
        match self {
            Self::Selected | Self::Registered | Self::Failed => Ok(()),
            Self::Saving => Err(("IMPORT_BUSY", "离线导入正在保存".into())),
            Self::Uncertain | Self::PublishedUnregistered | Self::StagedOnly => Err((
                "IMPORT_RECOVERY_REQUIRED",
                "上一次离线导入仍需核对，已保留其录音证据。".into(),
            )),
        }
    }
}

impl ImportSession {
    pub(crate) fn open(
        &self,
        config_db: &Path,
        run_db: &Path,
        config_id: i64,
        expected_generation: Option<&str>,
        source_path: &Path,
        session: u64,
        canceled: &impl Fn() -> bool,
    ) -> Result<Value> {
        check_cancel(canceled)?;
        if session == 0 || config_id <= 0 {
            return Err(invalid("离线导入需要有效的登录会话及配置"));
        }
        let sequence = {
            let mut state = self.lock()?;
            if let Some(current) = &state.current {
                if current.identity.session != session {
                    return Err(stale());
                }
                current.phase.replaceable()?;
            }
            state.next_revision()
        };
        let file_name = source_path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| invalid("所选 WAV 文件名无效"))?;
        let source =
            ImportedSource::open(source_path).map_err(|error| ("WAV_ERROR", error.to_string()))?;
        let info = source.info();
        let container = supported_format(info)?;
        check_cancel(canceled)?;

        let conn = open_configuration(config_db)?;
        let tx = conn.unchecked_transaction().map_err(db_error)?;
        let raw = read_configuration(&tx, config_id, expected_generation)?;
        let config_sha256 = fingerprint(&raw)?;
        let (mut config, selected_channels) = develop_import_audio::normalize_import_config(&raw)?;
        config_read::materialize_steady_segments(&mut config).map_err(invalid)?;
        let config_name = config["config_name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| invalid("导入配置名称无效"))?;
        tx.commit().map_err(db_error)?;

        let range = preview_window(info, &config)?;
        let workorder_sn = config["workorder"]["sn"]
            .as_str()
            .or_else(|| config["workorder"]["barcode"].as_str())
            .map(str::trim)
            .filter(|sn| !sn.is_empty());
        let stem_fallback = source_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::trim)
            .filter(|stem| !stem.is_empty());
        let reservation = reserve_unique_run_id(run_db, workorder_sn.or(stem_fallback), true)?;
        let identity = SelectionId {
            session,
            token: new_uuid()?,
            ids: ImportIds {
                run_id: reservation.run_id().to_owned(),
                audio_id: new_uuid()?,
                save_job_id: new_uuid()?,
            },
        };
        let rate = f64::from(info.sample_rate);
        let response = json!({
            "source_token":identity.token,
            "run_id":identity.ids.run_id,"audio_id":identity.ids.audio_id,"save_job_id":identity.ids.save_job_id,
            "config_id":config_id.to_string(),"config_generation":expected_generation,"config_name":config_name,
            "file_name":file_name,"sample_rate":info.sample_rate,"wav_channels":info.channels,
            "frames":info.frames.to_string(),"duration_seconds":info.frames as f64 / rate,
            "container_format":container,"bits_per_sample":info.bits_per_sample,"valid_bits_per_sample":info.valid_bits_per_sample,
            "selected_channels":selected_channels,
            "default_start_seconds":range.start_frame as f64 / rate,
            "default_duration_seconds":(range.end_frame-range.start_frame) as f64 / rate,
            "default_start_frame":range.start_frame.to_string(),"default_end_frame":range.end_frame.to_string(),
        });
        let former = {
            let mut state = self.lock()?;
            check_cancel(canceled)?;
            if sequence != state.revision {
                return Err(stale());
            }
            if let Some(current) = &state.current {
                current.phase.replaceable()?;
                current.invalidated.store(true, Ordering::Release);
            }
            state.current.replace(Selected {
                identity,
                _reservation: Some(reservation),
                config_db: config_db.to_owned(),
                config_id,
                config_generation: expected_generation.map(str::to_owned),
                config_sha256,
                source: Some(source),
                phase: Phase::Selected,
                detail: None,
                invalidated: Arc::new(AtomicBool::new(false)),
            })
        };
        drop(former);
        Ok(response)
    }

    pub(crate) fn save<G>(
        &self,
        run_db: &Path,
        session: u64,
        params: &Value,
        canceled: &impl Fn() -> bool,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<(Value, G)> {
        let request: SaveRequest =
            serde_json::from_value(params.clone()).map_err(|_| invalid("离线导入保存请求无效"))?;
        validate_token(&request.source_token)?;
        check_cancel(canceled)?;
        let mut job = self.claim(session, &request.source_token)?;
        let invalidated = Arc::clone(&job.invalidated);
        let cancel = || canceled() || invalidated.load(Ordering::Acquire);
        let source = job.source.as_mut().ok_or_else(stale)?;
        check_cancel(&cancel)?;
        let wav_calibration = match source.with_original_wav(|_path, reader| {
            wav_calibration_metadata::read_from_reader(reader)
        }) {
            Ok(metadata) => metadata, // Missing or invalid metadata can fall back to DB.
            Err(error) => {
                // Do not put an unusable reader back into the selection.
                let detail = error.to_string();
                job.settle(Phase::Failed, Some(detail.clone()))?;
                return Err(("WAV_ERROR", detail));
            }
        };
        let config_frozen = {
            check_cancel(&cancel)?;
            let data_dir = run_db.parent().ok_or_else(|| invalid("缺少运行库目录"))?;
            let files = crate::develop_channel_workbench::lock(data_dir)?;
            files.ensure_v2_migrated(&job.config_db)?;
            let conn = open_configuration(&job.config_db)?;
            let tx = conn.unchecked_transaction().map_err(db_error)?;
            let raw = read_configuration(&tx, job.config_id, job.config_generation.as_deref())?;
            if fingerprint(&raw)? != job.config_sha256 {
                return Err(stale_config());
            }
            let frozen = develop_import_audio::freeze_with_sidecars(
                &tx,
                files,
                job.config_id,
                job.config_generation.as_deref(),
                source.info(),
                &request.request,
                &wav_calibration,
                &cancel,
            )?;
            tx.commit().map_err(db_error)?;
            frozen
        };

        check_cancel(&cancel)?;
        job.preparing = true;
        let prepared = match develop_import_audio::prepare(
            run_db,
            job.identity.ids.clone(),
            source,
            config_frozen,
            &cancel,
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                let phase = if error.0 == "IMPORT_FORMAT_UNSUPPORTED" {
                    Phase::Failed
                } else {
                    Phase::Uncertain
                };
                job.settle(phase, Some(error.1.clone()))?;
                return Err(error);
            }
        };
        drop(job.source.take());
        let (receipt, authorization) = match prepared.commit(&cancel, authorize) {
            Ok(result) => result,
            Err(error) => {
                job.settle(Phase::Uncertain, Some(error.1.clone()))?;
                return Err(error);
            }
        };
        let value = status_value(&job.identity, Phase::Registered, Some(&receipt), None);
        job.settle(Phase::Registered, None)?;
        Ok((value, authorization))
    }

    pub(crate) fn status(
        &self,
        run_db: &Path,
        session: u64,
        params: &Value,
        canceled: &impl Fn() -> bool,
    ) -> Result<Value> {
        let token = parse_token(params)?;
        check_cancel(canceled)?;
        let (identity, previous, detail, invalidated) = {
            let state = self.lock()?;
            let selected = find(&state, session, &token)?;
            (
                selected.identity.clone(),
                selected.phase,
                selected.detail.clone(),
                Arc::clone(&selected.invalidated),
            )
        };
        let cancel = || canceled() || invalidated.load(Ordering::Acquire);
        if matches!(previous, Phase::Selected | Phase::Saving | Phase::Failed) {
            check_cancel(&cancel)?;
            return Ok(status_value(&identity, previous, None, detail.as_deref()));
        }
        // Exact, held-file readback also applies to a cached successful
        // receipt: history may have changed after that transaction returned.
        let (phase, receipt, message) =
            match develop_import_audio::recover_published(run_db, &identity.ids, &cancel)
                .and_then(|proof| proof.inspect())
            {
                Ok(receipt) if receipt.registration == "existing" => {
                    (Phase::Registered, Some(receipt), None)
                }
                Ok(receipt) => (
                    Phase::PublishedUnregistered,
                    Some(receipt),
                    Some("已核对发布的 WAV，运行库尚未登记本次导入。".into()),
                ),
                Err(("IMPORT_STAGED_ONLY", message)) => (Phase::StagedOnly, None, Some(message)),
                Err(("IMPORT_CANCELED", _)) => return Err(cancelled()),
                Err((_, message)) => (Phase::Uncertain, None, Some(message)),
            };
        check_cancel(&cancel)?;
        let mut state = self.lock()?;
        let selected = find_mut(&mut state, session, &token)?;
        if selected.phase != previous {
            return Err(stale());
        }
        selected.phase = phase;
        selected.detail = message.clone();
        Ok(status_value(
            &identity,
            phase,
            receipt.as_ref(),
            message.as_deref(),
        ))
    }

    pub(crate) fn release(&self, session: u64, params: &Value) -> Result<Value> {
        let token = parse_token(params)?;
        let selected = {
            let mut state = self.lock()?;
            find(&state, session, &token)?.phase.replaceable()?;
            state.next_revision();
            state.current.take().ok_or_else(stale)?
        };
        selected.invalidated.store(true, Ordering::Release);
        Ok(
            json!({"released":true,"source_token":token,"run_id":selected.identity.ids.run_id,
            "audio_id":selected.identity.ids.audio_id,"save_job_id":selected.identity.ids.save_job_id}),
        )
    }

    pub(crate) fn revoke(&self) {
        let former = {
            let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            state.next_revision();
            if let Some(current) = &state.current {
                current.invalidated.store(true, Ordering::Release);
            }
            state.current.take()
        };
        drop(former);
    }

    fn claim(&self, session: u64, token: &str) -> Result<SaveJob> {
        let mut state = self.lock()?;
        let selected = find_mut(&mut state, session, token)?;
        match selected.phase {
            Phase::Selected => {}
            Phase::Registered | Phase::Failed => {
                return Err((
                    "IMPORT_ALREADY_USED",
                    "此导入选择已提交，请先核对状态".into(),
                ))
            }
            phase => return Err(phase.replaceable().unwrap_err()),
        }
        let source = selected.source.take().ok_or_else(stale)?;
        selected.phase = Phase::Saving;
        selected.detail = None;
        let job = SaveJob {
            session: self.clone(),
            identity: selected.identity.clone(),
            config_db: selected.config_db.clone(),
            config_id: selected.config_id,
            config_generation: selected.config_generation.clone(),
            config_sha256: selected.config_sha256,
            source: Some(source),
            invalidated: Arc::clone(&selected.invalidated),
            preparing: false,
            settled: false,
        };
        state.next_revision();
        Ok(job)
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.inner
            .lock()
            .map_err(|_| ("IMPORT_STATE_ERROR", "无法核对离线导入会话".into()))
    }
}

impl State {
    fn next_revision(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }
}

struct SaveJob {
    session: ImportSession,
    identity: SelectionId,
    config_db: PathBuf,
    config_id: i64,
    config_generation: Option<String>,
    config_sha256: [u8; 32],
    source: Option<ImportedSource>,
    invalidated: Arc<AtomicBool>,
    preparing: bool,
    settled: bool,
}

impl SaveJob {
    fn settle(&mut self, phase: Phase, detail: Option<String>) -> Result<()> {
        let mut state = self.session.lock()?;
        let selected = find_mut(&mut state, self.identity.session, &self.identity.token)?;
        selected.phase = phase;
        selected.detail = detail;
        if matches!(phase, Phase::Registered | Phase::Failed) {
            selected._reservation = None;
        }
        self.settled = true;
        Ok(())
    }
}

impl Drop for SaveJob {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if let Ok(mut state) = self.session.lock() {
            if let Ok(selected) = find_mut(&mut state, self.identity.session, &self.identity.token)
            {
                if self.preparing {
                    selected.phase = Phase::Uncertain;
                    selected.detail = Some("导入保存未收到确认，请核对本次录音证据。".into());
                } else {
                    selected.source = self.source.take();
                    selected.phase = Phase::Selected;
                }
            }
        }
    }
}

fn find<'a>(state: &'a State, session: u64, token: &str) -> Result<&'a Selected> {
    state
        .current
        .as_ref()
        .filter(|selected| selected.identity.session == session && selected.identity.token == token)
        .ok_or_else(stale)
}

fn find_mut<'a>(state: &'a mut State, session: u64, token: &str) -> Result<&'a mut Selected> {
    state
        .current
        .as_mut()
        .filter(|selected| selected.identity.session == session && selected.identity.token == token)
        .ok_or_else(stale)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveRequest {
    source_token: String,
    request: ImportRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenRequest {
    source_token: String,
}

fn parse_token(params: &Value) -> Result<String> {
    let request: TokenRequest = serde_json::from_value(params.clone())
        .map_err(|_| invalid("请指定本次离线导入的来源令牌"))?;
    validate_token(&request.source_token)?;
    Ok(request.source_token)
}

fn validate_token(token: &str) -> Result<()> {
    if develop_uuid(token) {
        Ok(())
    } else {
        Err(invalid("离线导入来源令牌无效"))
    }
}

fn open_configuration(path: &Path) -> Result<rusqlite::Connection> {
    let conn = database::open_configuration(path, true).map_err(db_error)?;
    if !database::uses_managed_audio_input(&conn).map_err(db_error)? {
        return Err(invalid("离线导入需要 develop 配置库"));
    }
    Ok(conn)
}

fn read_configuration(
    tx: &Transaction<'_>,
    config_id: i64,
    expected: Option<&str>,
) -> Result<Value> {
    let actual = ConfigIdHistory::read(tx)
        .map_err(db_error)?
        .generation(config_id)
        .map_err(db_error)?;
    if actual.as_deref() != expected {
        return Err(stale_config());
    }
    config_read::get_config_in_transaction(tx, config_id).map_err(db_error)
}

fn fingerprint(raw: &Value) -> Result<[u8; 32]> {
    let encoded = serde_json::to_vec(raw).map_err(db_error)?;
    Ok(Sha256::digest(encoded).into())
}

fn preview_window(info: WavInfo, config: &Value) -> Result<ImportFrameRange> {
    let (start_seconds, duration_seconds) = default_window(config);
    let request = ImportRequest {
        start_seconds,
        duration_seconds,
        frame_range: None,
        use_calibration: false,
        assignments: vec![ChannelAssignment::Chart { wav_channel: 0 }],
    };
    match resolve_import_window(info, &request) {
        Ok((range, _)) => Ok(range),
        Err(_) if info.frames > 0 => Ok(ImportFrameRange {
            start_frame: 0,
            end_frame: info.frames,
        }),
        Err(error) => Err(invalid(error.to_string())),
    }
}

fn supported_format(info: WavInfo) -> Result<&'static str> {
    if info.container != Container::Riff || info.bits_per_sample != info.bytes_per_sample * 8 {
        return Err(invalid("离线导入需要符合原格式的未压缩 RIFF/WAV"));
    }
    match (info.encoding, info.bits_per_sample) {
        (Encoding::Pcm, 8 | 16 | 24 | 32 | 64) => Ok("WAV_PCM"),
        (Encoding::Float, 32 | 64) => Ok("WAV_IEEE_FLOAT"),
        _ => Err(invalid("离线导入不支持所选 WAV 的采样格式")),
    }
}

fn status_value(
    id: &SelectionId,
    phase: Phase,
    receipt: Option<&ImportReceipt>,
    detail: Option<&str>,
) -> Value {
    json!({"source_token":id.token,"run_id":id.ids.run_id,"audio_id":id.ids.audio_id,
        "save_job_id":id.ids.save_job_id,"phase":phase.text(),"receipt":receipt,"detail":detail})
}

fn check_cancel(canceled: &impl Fn() -> bool) -> Result<()> {
    if canceled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

fn cancelled() -> Error {
    ("IMPORT_CANCELED", "离线导入已取消".into())
}
fn stale() -> Error {
    ("IMPORT_STALE", "已选择的导入来源已变化，请重新核对".into())
}
fn stale_config() -> Error {
    (
        "CONFIG_SELECTION_CHANGED",
        "已选配置发生变化，请重新选择导入来源".into(),
    )
}
fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}
fn db_error(error: impl std::fmt::Display) -> Error {
    ("IMPORT_DATABASE", error.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::import_audio_rpc::tests::append_calibration_comment;
    use rusqlite::Connection;
    use std::{fs, io::Write};

    pub(crate) struct Fixture {
        _temp: tempfile::TempDir,
        pub(crate) config: PathBuf,
        pub(crate) run: PathBuf,
        pub(crate) source: PathBuf,
        wav: Vec<u8>,
    }

    pub(crate) fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let config = root.join("settings.db");
        Connection::open(&config).unwrap().execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,config_name TEXT,selected_channels TEXT,
              input_hardware_device_id INTEGER,analysis_duration REAL,analysis_window_offset_ms INTEGER,
              record_duration REAL,fault_types_json TEXT,manual_judgment_buttons_visible INTEGER);
             INSERT INTO test_config_table VALUES(1,'fixture','[7]',NULL,1.0,0,1.0,'[]',0);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER);
             INSERT INTO channel_config_table VALUES(1,1,7);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER PRIMARY KEY,config_id INTEGER,enabled INTEGER);
             CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
             CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);"
        ).unwrap();
        let run = root.join("run_v2.db");
        Connection::open(&run).unwrap().execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=3;
             CREATE TABLE run(run_id TEXT PRIMARY KEY, ingress_kind TEXT, trigger_source TEXT, config_id INTEGER,
                hardware_id INTEGER, imported_source_identity TEXT, imported_source_path TEXT, imported_expected_frame_count INTEGER,
                causal_revision INTEGER, config_snapshot_json TEXT, hardware_snapshot_json TEXT,calibration_snapshot_json TEXT,
                state TEXT, judgment_source TEXT, accepted_at TEXT, updated_at TEXT);
             CREATE TABLE audio(audio_id TEXT PRIMARY KEY,save_job_id TEXT UNIQUE,run_id TEXT UNIQUE REFERENCES run(run_id),
                source_kind TEXT,source_identity TEXT,content_revision INTEGER,final_path TEXT COLLATE NOCASE UNIQUE,
                container_format TEXT,sample_rate_hz INTEGER,channel_count INTEGER,frame_count INTEGER,
                duration_ms INTEGER,byte_size INTEGER,closed_verified_at TEXT,created_at TEXT);
             CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY);"
        ).unwrap();
        let source = root.join("selected.wav");
        let mut wav = b"RIFF".to_vec();
        wav.extend(52_u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(2_u16.to_le_bytes());
        wav.extend(8000_u32.to_le_bytes());
        wav.extend(32000_u32.to_le_bytes());
        wav.extend(4_u16.to_le_bytes());
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(16_i32.to_le_bytes());
        wav.extend(0..16);
        fs::File::create(&source).unwrap().write_all(&wav).unwrap();
        Fixture {
            _temp: temp,
            config,
            run,
            source,
            wav,
        }
    }

    impl Fixture {
        fn write_calibration_comment(&self, body: &str) -> Vec<u8> {
            let mut wav = self.wav.clone();
            append_calibration_comment(&mut wav, body);
            fs::write(&self.source, &wav).unwrap();
            wav
        }

        fn open_selection(&self, editor: &ImportSession) -> Value {
            editor.open(&self.config, &self.run, 1, None, &self.source, 7, &|| false).unwrap()
        }
    }

    pub(crate) fn install_stereo_calibration(conn: &Connection) {
        conn.execute_batch(
            "DROP TABLE IF EXISTS managed_audio_input_table;
             CREATE TABLE managed_audio_input_table(
                hardware_id INTEGER PRIMARY KEY, alias TEXT, hardware_revision INTEGER,
                stable_backend_uid TEXT, descriptor_device_name TEXT, descriptor_hostapi_name TEXT,
                descriptor_sample_rate_hz REAL, descriptor_input_channels INTEGER,
                calibration_revision INTEGER, calibration_json TEXT);",
        )
        .unwrap();
        let calibration = json!({"version":1,"channels":[
            {"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0},
            {"channel_index":1,"trusted":true,"channel_calibration_revision":1,"correction_db":20.0},
        ]});
        conn.execute(
            "INSERT INTO managed_audio_input_table VALUES(1,'stereo',1,'uid-1','Stereo','Windows WASAPI',8000.0,2,1,?1)",
            [calibration.to_string()],
        )
        .unwrap();
    }

    pub(crate) fn save_request(source: &Value) -> Value {
        json!({"source_token":source["source_token"],"request":{
            "start_seconds":0.0,"duration_seconds":1.0,"use_calibration":false,
            "frame_range":{"start_frame":"0","end_frame":"4"},
            "assignments":[{"kind":"config","wav_channel":1,"config_channel":7},{"kind":"chart","wav_channel":0}],
        }})
    }

    const PYTHON_DEVELOP_COMMENT: &str = r#"{"recorded_channels":[
        {"wav_channel_index":0,"calibrated":true,"v2pa_factor":2.5,"standard_spl":94.0},
        {"wav_channel_index":1,"calibrated":false,"v2pa_factor":null,"standard_spl":null}
    ]}"#;

    fn configure_stereo(conn: &Connection, hardware: Option<i64>) {
        conn.execute(
            "UPDATE test_config_table SET selected_channels='[0,1]',input_hardware_device_id=?1",
            [hardware],
        )
        .unwrap();
        conn.execute_batch(
            "UPDATE channel_config_table SET channel_index=0;
             INSERT INTO channel_config_table VALUES(2,1,1);",
        )
        .unwrap();
    }

    fn stereo_save_request(view: &Value) -> Value {
        let mut params = save_request(view);
        params["request"]["use_calibration"] = json!(true);
        params["request"]["assignments"] = json!([
            {"kind":"config","wav_channel":0,"config_channel":1},
            {"kind":"config","wav_channel":1,"config_channel":0},
        ]);
        params
    }

    fn saved_calibration(run_db: &Path) -> Value {
        let text: String = Connection::open(run_db)
            .unwrap()
            .query_row("SELECT calibration_snapshot_json FROM run", [], |row| {
                row.get(0)
            })
            .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn steady_segment_import_projects_only_ng_with_unverified_golden() {
        use crate::develop_analysis_store::{AnalysisStore, InitialAttempt};
        use jingchen_backend::record_analysis::JudgmentStatus;
        for enabled in [false, true] {
            let fixture = fixture();
            let conn = Connection::open(&fixture.config).unwrap();
            conn.execute_batch(
                "ALTER TABLE channel_config_table ADD COLUMN steady_segment_config_json TEXT;
                ALTER TABLE channel_config_table ADD COLUMN fft_golden_mode TEXT;
                ALTER TABLE channel_config_table ADD COLUMN fft_band_limits TEXT;
                UPDATE channel_config_table SET fft_golden_mode='delta';",
            )
            .unwrap();
            conn.execute("UPDATE channel_config_table SET fft_band_limits=?1,steady_segment_config_json=?2", [
                json!([{"kind":"upper","points":[{"freq":100.0,"limit":60.0},{"freq":3000.0,"limit":60.0}]}]).to_string(),
                json!({"enabled":enabled}).to_string(),
            ]).unwrap();
            fixture.write_calibration_comment(PYTHON_DEVELOP_COMMENT);
            let editor = ImportSession::default();
            let view = fixture.open_selection(&editor);
            let mut request = save_request(&view);
            request["request"]["use_calibration"] = json!(true);
            request["request"]["assignments"] = json!([
                {"kind":"config","wav_channel":0,"config_channel":7},{"kind":"chart","wav_channel":1}
            ]);
            editor
                .save(&fixture.run, 7, &request, &|| false, || Ok(()))
                .unwrap();
            let (run_id, audio_id) = (
                view["run_id"].as_str().unwrap(),
                view["audio_id"].as_str().unwrap(),
            );
            let audio = AnalysisStore::new(&fixture.run)
                .registered_imported_audio(run_id, audio_id)
                .unwrap();
            let envelope = serde_json::from_str(audio.frozen_inputs().0).unwrap();
            let attempt = InitialAttempt {
                attempt_id: new_uuid().unwrap(),
                audio,
                queued_at: std::time::SystemTime::now(),
            };
            let mut source =
                crate::develop_import_analysis::open(&fixture.run, run_id, audio_id, &|| false)
                    .unwrap();
            let measured = source.analyze(&|| false).unwrap();
            assert_eq!(measured.unverified_golden_channels, [7]);
            assert_eq!(
                measured.analysis.judgment.status,
                if enabled {
                    JudgmentStatus::Ng
                } else {
                    JudgmentStatus::Unavailable
                }
            );
            let projected = crate::develop_analysis_result::project_imported_with_ai(
                measured, &attempt, &envelope, None,
            )
            .unwrap();
            if enabled {
                let projected = projected.unwrap();
                assert_eq!(projected.judgment, "FAIL");
                assert_eq!(
                    projected.result["summary_payload"]["steady_segment"]["status"],
                    "failed"
                );
            } else {
                assert!(projected.is_none());
            }
        }
    }

    #[test]
    fn python_wav_calibration_overrides_db_and_explicit_opt_out_omits_the_swapped_key() {
        let fixture = fixture();
        let conn = Connection::open(&fixture.config).unwrap();
        install_stereo_calibration(&conn);
        configure_stereo(&conn, Some(1));
        let wav = fixture.write_calibration_comment(PYTHON_DEVELOP_COMMENT);
        let editor = ImportSession::default();
        let mut params = stereo_save_request(&fixture.open_selection(&editor));
        params["request"]["frame_range"] = Value::Null;
        let (saved, ()) = editor
            .save(&fixture.run, 7, &params, &|| false, || Ok(()))
            .unwrap();

        assert_eq!(
            saved_calibration(&fixture.run),
            json!({"In2":{"deviation_value":2.5}}),
        );
        assert_eq!(
            saved["receipt"]["warnings"],
            json!([
                "分析窗口已裁剪到 WAV 文件末尾",
                "裁剪后的分析窗口过短，分析结果可能不稳定",
                "配置物理通道 1 没有可用的冻结麦克风校准。",
            ]),
        );
        assert_eq!(
            fs::read(saved["receipt"]["final_path"].as_str().unwrap()).unwrap(),
            wav,
        );
    }

    #[test]
    fn metadata_without_a_usable_match_falls_back_to_db_calibration() {
        let unmatched = PYTHON_DEVELOP_COMMENT
            .replace("\"wav_channel_index\":0", "\"wav_channel_index\":99")
            .replace("\"wav_channel_index\":1", "\"wav_channel_index\":98");
        let invalid_field = PYTHON_DEVELOP_COMMENT.replace("2.5", "0");
        let missing_key = PYTHON_DEVELOP_COMMENT.replace(",\"standard_spl\":94.0", "");
        let non_universal = format!(r#"{{"backend":"vkinging",{}"#, &PYTHON_DEVELOP_COMMENT[1..]);
        let partial = r#"{"recorded_channels":[{"wav_channel_index":0,"calibrated":true,"v2pa_factor":2.5,"standard_spl":null}]}"#;
        for (body, in2) in [
            (None, 0.0002),
            (Some("{"), 0.0002),
            (Some(invalid_field.as_str()), 0.0002),
            (Some(missing_key.as_str()), 0.0002),
            (Some(non_universal.as_str()), 0.0002),
            (Some(unmatched.as_str()), 0.0002),
            (Some(partial), 2.5),
        ] {
            let fixture = fixture();
            let conn = Connection::open(&fixture.config).unwrap();
            install_stereo_calibration(&conn);
            configure_stereo(&conn, Some(1));
            if let Some(body) = body {
                fixture.write_calibration_comment(body);
            }
            let editor = ImportSession::default();
            let params = stereo_save_request(&fixture.open_selection(&editor));
            let (saved, ()) = editor
                .save(&fixture.run, 7, &params, &|| false, || Ok(()))
                .unwrap();
            assert_eq!(
                saved_calibration(&fixture.run),
                json!({"In1":{"deviation_value":0.00002}, "In2":{"deviation_value":in2}}),
                "{body:?}",
            );
            assert_eq!(saved["receipt"]["warnings"], json!([]), "{body:?}");
        }
    }

    #[test]
    fn complete_override_or_disabled_calibration_requires_no_hardware_lookup() {
        for (hardware, missing_row, enabled) in [
            (None, false, true),
            (Some(1), true, true),
            (Some(1), false, true),
            (Some(1), false, false),
        ] {
            let fixture = fixture();
            let conn = Connection::open(&fixture.config).unwrap();
            configure_stereo(&conn, hardware);
            if missing_row {
                install_stereo_calibration(&conn);
                conn.execute("DELETE FROM managed_audio_input_table", [])
                    .unwrap();
            }
            // Otherwise the test table has no calibration columns: any
            // attempt to read a managed hardware row would error.
            fixture.write_calibration_comment(PYTHON_DEVELOP_COMMENT);
            let editor = ImportSession::default();
            let mut params = stereo_save_request(&fixture.open_selection(&editor));
            params["request"]["use_calibration"] = json!(enabled);
            editor.save(&fixture.run, 7, &params, &|| false, || Ok(())).unwrap();
            let expected = if enabled {
                json!({"In2":{"deviation_value":2.5}})
            } else {
                json!({})
            };
            assert_eq!(
                saved_calibration(&fixture.run),
                expected,
                "hardware={hardware:?}, missing_row={missing_row}, enabled={enabled}",
            );
        }
    }

    #[test]
    fn unusable_pinned_reader_aborts_before_config_snapshot_or_publication() {
        use jingchen_backend::playback_wav::WavStreamError;
        use jingchen_backend::record_analysis::AnalysisError;

        let fixture = fixture();
        let conn = Connection::open(&fixture.config).unwrap();
        install_stereo_calibration(&conn);
        configure_stereo(&conn, Some(1));
        let mut wav = fixture.wav.clone();
        wav[20..22].copy_from_slice(&3_u16.to_le_bytes()); // IEEE float
        wav[28..32].copy_from_slice(&64_000_u32.to_le_bytes());
        wav[32..34].copy_from_slice(&8_u16.to_le_bytes());
        wav[34..36].copy_from_slice(&32_u16.to_le_bytes());
        wav[44..48].copy_from_slice(&f32::NAN.to_le_bytes());
        fs::write(&fixture.source, &wav).unwrap();
        let editor = ImportSession::default();
        let view = fixture.open_selection(&editor);
        {
            // Poison the real decoder via a failed sample read; a reader
            // poisoned by a failed restore gives the same outer ReaderFailed.
            let mut state = editor.lock().unwrap();
            let source = state.current.as_mut().unwrap().source.as_mut().unwrap();
            let request = ImportRequest {
                start_seconds: 0.0,
                duration_seconds: 1.0,
                frame_range: None,
                use_calibration: false,
                assignments: vec![ChannelAssignment::Chart { wav_channel: 0 }],
            };
            assert!(matches!(
                source.analyze(&json!({}), &json!({}), &request, None, || false),
                Err(AnalysisError::Wav(WavStreamError::NonFiniteSample)),
            ));
            assert!(matches!(
                source.with_original_wav(|_, _| ()),
                Err(AnalysisError::Wav(WavStreamError::ReaderFailed)),
            ));
        }
        // If save proceeds into the config snapshot it will report this
        // change instead of telling the user to select a usable WAV.
        conn.execute("UPDATE test_config_table SET config_name='changed'", [])
            .unwrap();
        let params = stereo_save_request(&view);
        let error = editor
            .save(&fixture.run, 7, &params, &|| false, || -> Result<()> {
                panic!("unusable WAV must not reach commit authorization")
            })
            .unwrap_err();
        assert_eq!(error.0, "WAV_ERROR");
        let token = json!({"source_token":view["source_token"]});
        let status = editor.status(&fixture.run, 7, &token, &|| false).unwrap();
        assert_eq!(status["phase"], "failed");
        assert_eq!(status["detail"], error.1);
        assert!(!fixture.run.parent().unwrap().join("run_audio").exists());
    }

    #[test]
    fn review_round2_bound_empty_selection_is_rejected_in_import_preview() {
        let fixture = fixture();
        let config = Connection::open(&fixture.config).unwrap();
        install_stereo_calibration(&config);
        configure_stereo(&config, Some(1));
        config.execute("UPDATE test_config_table SET selected_channels='[]'", []).unwrap();
        let error = ImportSession::default()
            .open(&fixture.config, &fixture.run, 1, None, &fixture.source, 7, &|| false)
            .unwrap_err();
        assert_eq!(error, ("IMPORT_INVALID", "已绑定输入硬件的配置必须至少选择一个通道".into()));
        let run = Connection::open(&fixture.run).unwrap();
        let counts: (i64, i64) = run.query_row(
            "SELECT (SELECT count(*) FROM run), (SELECT count(*) FROM audio)", [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(counts, (0, 0));
    }

    #[test]
    fn review_round2_unbound_empty_blob_previews_and_saves_without_dormant_mappings() {
        let fixture = fixture();
        let config = Connection::open(&fixture.config).unwrap();
        config.execute("UPDATE test_config_table SET selected_channels=?1", [&b"[]"[..]]).unwrap();
        let editor = ImportSession::default();
        let view = fixture.open_selection(&editor);
        let mut save = save_request(&view);
        let error = editor.save(&fixture.run, 7, &save, &|| false, || -> Result<()> {
            panic!("a dormant physical channel must not be accepted as a mapping")
        }).unwrap_err();
        assert_eq!(error.0, "IMPORT_INVALID");
        assert!(!fixture.run.parent().unwrap().join("run_audio").exists());

        save["request"]["assignments"] = json!([
            {"kind":"chart","wav_channel":0}, {"kind":"chart","wav_channel":1},
        ]);
        let (saved, ()) = editor.save(&fixture.run, 7, &save, &|| false, || Ok(())).unwrap();
        assert_eq!(saved["phase"], "registered");
        let run = Connection::open(&fixture.run).unwrap();
        let snapshot: String = run.query_row("SELECT config_snapshot_json FROM run", [], |row| row.get(0)).unwrap();
        let snapshot: Value = serde_json::from_str(&snapshot).unwrap();
        assert_eq!(snapshot["config"]["selected_channels"], json!([]));
        assert_eq!(view["selected_channels"], snapshot["config"]["selected_channels"]);
        assert_eq!(snapshot["channel_mapping"]["assignments"], json!([
            {"mode":"chart","wav_channel_index":0,"channel_index":null},
            {"mode":"chart","wav_channel_index":1,"channel_index":null},
        ]));
    }

    #[test]
    fn selected_pair_is_pinned_and_saved_once_under_its_login() {
        let fixture = fixture();
        let editor = ImportSession::default();
        let view = editor
            .open(&fixture.config, &fixture.run, 1, None, &fixture.source, 7, &|| false)
            .unwrap();
        assert!(view["run_id"].as_str().unwrap().starts_with("selected_"));
        assert!(crate::develop_run_judgment::develop_run_id(view["run_id"].as_str().unwrap()));
        let token = json!({"source_token":view["source_token"]});
        assert_eq!(view["frames"], "4");
        assert_eq!(view["wav_channels"], 2);
        assert_eq!(view["file_name"], "selected.wav");
        assert!(view.get("source_path").is_none());
        assert_eq!(view["selected_channels"], json!([7]));
        assert_eq!(view["default_end_frame"], "4");
        assert!(fs::rename(
            &fixture.source,
            fixture.source.with_file_name("forbidden.wav")
        )
        .is_err());
        assert_eq!(
            editor
                .status(&fixture.run, 8, &token, &|| false)
                .unwrap_err()
                .0,
            "IMPORT_STALE"
        );
        assert_eq!(
            editor.status(&fixture.run, 7, &token, &|| false).unwrap()["phase"],
            "selected"
        );

        let (saved, ()) = editor
            .save(&fixture.run, 7, &save_request(&view), &|| false, || Ok(()))
            .unwrap();
        assert_eq!(saved["phase"], "registered");
        for field in ["run_id", "audio_id", "save_job_id"] {
            assert_eq!(saved[field], view[field]);
            assert_eq!(saved["receipt"][field], view[field]);
        }
        assert_eq!(saved["receipt"]["analysis_submitted"], false);
        assert_eq!(
            fs::read(saved["receipt"]["final_path"].as_str().unwrap()).unwrap(),
            fixture.wav
        );
        assert_eq!(
            editor
                .save(&fixture.run, 7, &save_request(&view), &|| false, || Ok(()))
                .unwrap_err()
                .0,
            "IMPORT_ALREADY_USED"
        );
        assert_eq!(
            editor.status(&fixture.run, 7, &token, &|| false).unwrap()["phase"],
            "registered"
        );
        assert_eq!(editor.release(7, &token).unwrap()["released"], true);
        assert_eq!(
            editor
                .status(&fixture.run, 7, &token, &|| false)
                .unwrap_err()
                .0,
            "IMPORT_STALE"
        );
        assert_eq!(fs::read(&fixture.source).unwrap(), fixture.wav);
    }

    #[test]
    fn declined_commit_is_readback_only_and_revocation_keeps_verified_wav() {
        let fixture = fixture();
        let editor = ImportSession::default();
        let view = editor
            .open(&fixture.config, &fixture.run, 1, None, &fixture.source, 3, &|| false)
            .unwrap();
        let token = json!({"source_token":view["source_token"]});
        let result = editor.save(&fixture.run, 3, &save_request(&view), &|| false, || {
            Err::<(), _>(("AUTH_SESSION_CHANGED", "fixture".into()))
        });
        assert_eq!(result.unwrap_err().0, "AUTH_SESSION_CHANGED");
        let status = editor.status(&fixture.run, 3, &token, &|| false).unwrap();
        assert_eq!(status["phase"], "published_unregistered");
        assert_eq!(status["receipt"]["registration"], "published_unregistered");
        assert_eq!(
            editor.release(3, &token).unwrap_err().0,
            "IMPORT_RECOVERY_REQUIRED"
        );
        assert_eq!(
            editor
                .save(&fixture.run, 3, &save_request(&view), &|| false, || Ok(()))
                .unwrap_err()
                .0,
            "IMPORT_RECOVERY_REQUIRED"
        );
        assert_eq!(
            editor
                .open(&fixture.config, &fixture.run, 1, None, &fixture.source, 3, &|| false)
                .unwrap_err()
                .0,
            "IMPORT_RECOVERY_REQUIRED"
        );
        editor.revoke();
        assert_eq!(
            editor
                .status(&fixture.run, 3, &token, &|| false)
                .unwrap_err()
                .0,
            "IMPORT_STALE"
        );
        assert_eq!(
            fs::read(status["receipt"]["final_path"].as_str().unwrap()).unwrap(),
            fixture.wav
        );
        assert_eq!(
            Connection::open(&fixture.run)
                .unwrap()
                .query_row("SELECT count(*) FROM run", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn stale_frozen_config_is_rejected_before_a_file_is_published() {
        let fixture = fixture();
        let editor = ImportSession::default();
        assert_eq!(
            editor
                .open(
                    &fixture.config,
                    &fixture.run,
                    1,
                    Some("stale"),
                    &fixture.source,
                    5,
                    &|| false
                )
                .unwrap_err()
                .0,
            "CONFIG_SELECTION_CHANGED"
        );
        let view = editor
            .open(&fixture.config, &fixture.run, 1, None, &fixture.source, 5, &|| false)
            .unwrap();
        let token = json!({"source_token":view["source_token"]});
        let conn = Connection::open(&fixture.config).unwrap();
        conn.execute("UPDATE test_config_table SET config_name='changed'", [])
            .unwrap();
        let result = editor.save(&fixture.run, 5, &save_request(&view), &|| false, || Ok(()));
        assert_eq!(result.unwrap_err().0, "CONFIG_SELECTION_CHANGED");
        assert_eq!(
            editor.status(&fixture.run, 5, &token, &|| false).unwrap()["phase"],
            "selected"
        );
        assert!(!fixture.run.parent().unwrap().join("run_audio").exists());
    }

    #[test]
    fn case_only_wav_stems_mint_distinct_readable_run_ids_and_avoid_uncertain_collisions() {
        let fixture = fixture();
        let dir_lower = fixture.run.parent().unwrap().join("lower");
        let dir_upper = fixture.run.parent().unwrap().join("upper");
        fs::create_dir_all(&dir_lower).unwrap();
        fs::create_dir_all(&dir_upper).unwrap();
        let src_lower = dir_lower.join("part-a.wav");
        let src_upper = dir_upper.join("PART-A.wav");
        fs::write(&src_lower, &fixture.wav).unwrap();
        fs::write(&src_upper, &fixture.wav).unwrap();

        let editor_a = ImportSession::default();
        let editor_b = ImportSession::default();
        let view_a = editor_a
            .open(&fixture.config, &fixture.run, 1, None, &src_lower, 1, &|| false)
            .unwrap();
        let view_b = editor_b
            .open(&fixture.config, &fixture.run, 1, None, &src_upper, 2, &|| false)
            .unwrap();
        let run_a = view_a["run_id"].as_str().unwrap();
        let run_b = view_b["run_id"].as_str().unwrap();
        assert!(run_a.starts_with("part-a_"));
        assert!(run_b.starts_with("PART-A_"));
        assert_ne!(run_a.to_ascii_uppercase(), run_b.to_ascii_uppercase());

        let (saved_a, ()) = editor_a
            .save(&fixture.run, 1, &save_request(&view_a), &|| false, || Ok(()))
            .unwrap();
        assert_eq!(saved_a["phase"], "registered");
        let (saved_b, ()) = editor_b
            .save(&fixture.run, 2, &save_request(&view_b), &|| false, || Ok(()))
            .unwrap();
        assert_eq!(saved_b["phase"], "registered");
    }
}
