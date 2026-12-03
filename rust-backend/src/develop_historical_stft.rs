//! Read-only HD STFT for a selected successful Develop attempt.

use std::{
    collections::VecDeque,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};

use jingchen_backend::{
    anchored_wav::{AnchoredJournalStamp, AnchoredWavStamp},
    develop_analysis_inputs::FrozenDevelopAnalysis,
    dsp::{QuantizedStftGrid, MAX_HD_STFT_COLS, MAX_HD_STFT_WIRE_BYTES},
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::{
    develop_analysis_store::AnalysisStore,
    develop_capture_recovery_rpc::{
        open_analysis_capture_typed, probe_analysis_capture, StftAudioOpenError,
    },
    develop_import_analysis,
    develop_run_history::{open_read_only, schema_version},
    develop_run_judgment::{develop_run_id, develop_uuid},
    device_write_guard, encode_response, error_response,
    runtime_resources::{BackgroundIo, RuntimeResources},
    DeviceWriteGate, ReadSessionEpoch, SharedOutput,
};

const MAX_ENTRIES: usize = 16;
const MAX_STAMPS: usize = 256;
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;
type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, PartialEq, Eq)]
struct Selection {
    run_id: String,
    attempt_id: Option<String>,
}

pub(crate) struct Request {
    selection: Selection,
    config_id: i64,
    causal_revision: i64,
    manual_judgment_revision: Option<i64>,
    source_channel: u16,
    col_offset: usize,
    check_only: bool,
    reply_budget: usize,
}

impl Request {
    pub(crate) fn parse(params: &Value, reply_budget: usize) -> Result<Self> {
        let uuid = |value: &Value| {
            value
                .as_str()
                .filter(|id| develop_uuid(id))
                .map(str::to_owned)
        };
        let run_id = params["run_id"]
            .as_str()
            .filter(|id| develop_run_id(id))
            .map(str::to_owned)
            .ok_or_else(|| invalid("历史运行编号无效"))?;
        let config_id =
            revision(&params["config_id"], 1).ok_or_else(|| invalid("历史运行配置编号无效"))?;
        let expected = params["expected"]
            .as_object()
            .filter(|map| map.len() == 3)
            .ok_or_else(|| invalid("需要当前选中运行的版本和分析尝试"))?;
        let causal_revision = expected
            .get("causal_revision")
            .and_then(|v| revision(v, 0))
            .ok_or_else(|| invalid("历史运行版本无效"))?;
        let manual_judgment_revision = match expected.get("manual_judgment_revision") {
            Some(Value::Null) => None,
            Some(value) => Some(revision(value, 1).ok_or_else(|| invalid("人工判定版本无效"))?),
            None => return Err(invalid("缺少人工判定版本")),
        };
        let attempt_id = match expected.get("latest_successful_attempt_id") {
            Some(Value::Null) => None,
            Some(value) => Some(uuid(value).ok_or_else(|| invalid("分析尝试编号无效"))?),
            None => return Err(invalid("缺少最近一次成功分析尝试")),
        };
        let source_channel = params["source_channel"]
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| invalid("原始通道编号无效"))?;
        let col_offset = match params.get("col_offset") {
            None => 0,
            Some(value) => value
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v < MAX_HD_STFT_COLS)
                .ok_or_else(|| invalid("时频图列偏移无效"))?,
        };
        let check_only = match params.get("check_only") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| invalid("时频图核验开关无效"))?,
        };
        Ok(Self {
            selection: Selection { run_id, attempt_id },
            config_id,
            causal_revision,
            manual_judgment_revision,
            source_channel,
            col_offset,
            check_only,
            reply_budget,
        })
    }

    fn select(
        &self,
        conn: &Connection,
        cancelled: &(impl Fn() -> bool + Clone + Send + 'static),
    ) -> Result<Authority> {
        // Same latest-successful ordering as historical_dashboard, without
        // reading its potentially large archived result or configuration.
        conn.progress_handler(500, Some(cancelled.clone()));
        let selected = conn
            .query_row(
                "SELECT r.config_id, r.causal_revision, r.manual_judgment_revision, r.ingress_kind,
                    t.attempt_id, t.audio_id,
                    t.audio_id = (SELECT CASE WHEN count(*) = 1 THEN min(audio_id) END
                                  FROM main.audio WHERE run_id=r.run_id COLLATE BINARY)
             FROM main.run r LEFT JOIN main.analysis_attempt t ON t.run_id=r.run_id COLLATE BINARY
              AND t.attempt_id=(SELECT attempt_id FROM main.analysis_attempt
                                WHERE run_id=r.run_id COLLATE BINARY AND state='SUCCEEDED'
                                ORDER BY terminal_at DESC, attempt_id DESC LIMIT 1)
             WHERE r.run_id=?1 COLLATE BINARY",
                [&self.selection.run_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<bool>>(6)?,
                    ))
                },
            )
            .optional();
        conn.progress_handler(0, None::<fn() -> bool>);
        check_cancelled(cancelled)?;
        let (config, causal, manual, ingress, attempt, audio, matches) = selected
            .map_err(|error| unavailable(error.to_string()))?
            .ok_or_else(stale)?;
        if config != self.config_id
            || causal != self.causal_revision
            || manual != self.manual_judgment_revision
            || attempt.as_deref() != self.selection.attempt_id.as_deref()
        {
            return Err(stale());
        }
        let (attempt_id, audio_id) = attempt
            .zip(audio)
            .filter(|(_, audio)| matches == Some(true) && develop_uuid(audio))
            .ok_or_else(|| unavailable("未找到与成功分析尝试匹配的录音凭据"))?;
        Ok(Authority {
            ingress,
            attempt_id,
            audio_id,
        })
    }

    fn reply(&self, status: &str) -> Value {
        json!({"status":status, "run_id":self.selection.run_id,
            "attempt_id":self.selection.attempt_id, "source_channel":self.source_channel})
    }
}

fn revision(value: &Value, min: i64) -> Option<i64> {
    let wire = value.as_str()?;
    let number = wire.parse::<i64>().ok()?;
    (number >= min && number.to_string() == wire).then_some(number)
}

#[derive(PartialEq, Eq)]
struct Authority {
    ingress: String,
    attempt_id: String,
    audio_id: String,
}

struct Entry {
    grid: Arc<QuantizedStftGrid>,
    stamp: Stamp,
    unit: String,
    color_scale_db: Option<[f64; 2]>,
}

type Key = (String, String, u16);

#[derive(Clone)]
struct Stamp {
    audio_path: PathBuf,
    file_identity: AnchoredWavStamp,
    journal: Option<AnchoredJournalStamp>,
}

#[derive(Default)]
pub(crate) struct HistoricalStftCache {
    db_path: PathBuf,
    // Oldest first. With up to 16 entries a linear scan is sufficient.
    entries: VecDeque<(Key, Entry)>,
    stamps: VecDeque<(Key, Stamp)>,
    bytes: usize,
}

impl HistoricalStftCache {
    fn select_database(&mut self, path: &Path) {
        if self.db_path != path {
            *self = Self {
                db_path: path.into(),
                ..Self::default()
            };
        }
    }

    fn take(&mut self, key: &Key) -> Option<Entry> {
        let index = self.entries.iter().position(|(k, _)| k == key)?;
        let (_, entry) = self.entries.remove(index).expect("located cache entry");
        self.bytes -= entry.grid.data.capacity();
        Some(entry)
    }

    fn remember_stamp(&mut self, key: Key, stamp: Stamp) {
        self.take_stamp(&key);
        self.stamps.push_back((key, stamp));
        while self.stamps.len() > MAX_STAMPS {
            self.stamps.pop_front();
        }
    }

    fn take_stamp(&mut self, key: &Key) -> Option<Stamp> {
        let index = self.stamps.iter().position(|(old, _)| old == key)?;
        self.stamps.remove(index).map(|(_, stamp)| stamp)
    }

    fn insert(&mut self, key: Key, entry: Entry) {
        self.remember_stamp(key.clone(), entry.stamp.clone());
        let bytes = entry.grid.data.capacity();
        while self.entries.len() >= MAX_ENTRIES || self.bytes + bytes > MAX_CACHED_BYTES {
            let (_, oldest) = self
                .entries
                .pop_front()
                .expect("a grid fits within the cache budget");
            self.bytes -= oldest.grid.data.capacity();
        }
        self.bytes += bytes;
        self.entries.push_back((key, entry));
    }
}

enum StampState {
    MissingAudio,
    Changed,
    Valid,
}

fn validate_stamp(stamp: &Stamp) -> Result<StampState> {
    // Journal failures take precedence, as on the cold captured path. Only
    // absence of the final WAV leaf may trigger the archived-audio fallback.
    if let Some(journal) = &stamp.journal {
        journal
            .revalidate()
            .map_err(|error| unavailable(error.to_string()))?;
    }
    match stamp.file_identity.revalidate(&stamp.audio_path) {
        Err(error) if error.is_not_found() => Ok(StampState::MissingAudio),
        Err(error) => Err(unavailable(error.to_string())),
        Ok(false) => Ok(StampState::Changed),
        Ok(true) => Ok(StampState::Valid),
    }
}

pub(crate) fn read_with_cancellation(
    db_path: &Path,
    request: &Request,
    cache: &mut HistoricalStftCache,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value> {
    cache.select_database(db_path);
    check_cancelled(&cancelled)?;
    let conn = open_read_only(db_path)
        .map_err(source_error)?
        .ok_or_else(|| unavailable("未找到独立运行数据库"))?;
    schema_version(&conn).map_err(source_error)?;
    let authority = request.select(&conn, &cancelled)?;
    let key = (
        request.selection.run_id.clone(),
        authority.attempt_id.clone(),
        request.source_channel,
    );
    let warm = cache.take(&key);
    let remembered = cache.take_stamp(&key);
    let warm = if let Some(stamp) = warm
        .as_ref()
        .map(|entry| &entry.stamp)
        .or(remembered.as_ref())
    {
        let state = validate_stamp(stamp);
        check_cancelled(&cancelled)?;
        match state? {
            StampState::MissingAudio => return Ok(request.reply("audio_missing")),
            StampState::Changed if request.check_only => return Ok(request.reply("stale")),
            StampState::Changed => None,
            StampState::Valid if request.check_only => {
                if let Some(entry) = warm {
                    cache.insert(key, entry);
                } else {
                    cache.remember_stamp(key, stamp.clone());
                }
                return Ok(request.reply("valid"));
            }
            StampState::Valid => warm,
        }
    } else if request.check_only {
        let result = probe_audio(db_path, request, &authority, &cancelled);
        if request.select(&conn, &cancelled)? != authority {
            return Err(stale());
        }
        return match result {
            Ok(()) => Ok(request.reply("stale")),
            Err(StftAudioOpenError::AudioMissing(_)) => Ok(request.reply("audio_missing")),
            Err(StftAudioOpenError::Other(error)) => Err(source_error(error)),
        };
    } else {
        None
    };
    let entry = match warm {
        Some(entry) => entry,
        None => {
            let result = reopen(db_path, request, &authority, &cancelled);
            check_cancelled(&cancelled)?;
            if result.is_err() && request.select(&conn, &cancelled)? != authority {
                return Err(stale());
            }
            match result {
                Ok(entry) => entry,
                Err(StftAudioOpenError::AudioMissing(_)) => {
                    return Ok(request.reply("audio_missing"))
                }
                Err(StftAudioOpenError::Other(error)) => return Err(source_error(error)),
            }
        }
    };
    let reply = entry.grid.encode_tile_cancellable(
        request.col_offset,
        request.reply_budget,
        |tile| {
            let mut payload = json!(tile);
            payload["encoding"] = json!("u8_zlib_b64");
            payload["unit"] = json!(entry.unit);
            payload["color_scale_db"] = json!(entry.color_scale_db);
            let mut reply = request.reply("ready");
            reply["stft"] = payload;
            reply
        },
        &cancelled,
    );
    check_cancelled(&cancelled)?;
    // The attempt can be superseded while WAV verification, FFT or encoding runs.
    if request.select(&conn, &cancelled)? != authority {
        return Err(stale());
    }
    cache.insert(key, entry);
    reply.map_err(|error| match error {
        jingchen_backend::dsp::DspError::InvalidTileOffset => invalid("时频图列偏移超出范围"),
        _ => unavailable(error.to_string()),
    })
}

fn probe_audio(
    db_path: &Path,
    request: &Request,
    authority: &Authority,
    cancelled: &(impl Fn() -> bool + Clone + Send + 'static),
) -> std::result::Result<(), StftAudioOpenError> {
    check_cancelled(cancelled)?;
    let run_id = &request.selection.run_id;
    let audio_id = &authority.audio_id;
    match authority.ingress.as_str() {
        "CAPTURED" => {
            let audio = AnalysisStore::new(db_path).registered_audio(run_id, audio_id)?;
            probe_analysis_capture(db_path, &audio, cancelled.clone())
        }
        "IMPORTED" => develop_import_analysis::probe_for_stft(db_path, run_id, audio_id, cancelled),
        _ => Err(unavailable("所选运行没有受支持的原始音频").into()),
    }
}

fn reopen(
    db_path: &Path,
    request: &Request,
    authority: &Authority,
    cancelled: &(impl Fn() -> bool + Clone + Send + 'static),
) -> std::result::Result<Entry, StftAudioOpenError> {
    let run_id = &request.selection.run_id;
    let audio_id = &authority.audio_id;
    let ((audio_path, file_identity), journal, (grid, color_scale_db)) =
        match authority.ingress.as_str() {
            "CAPTURED" => {
                let audio = AnalysisStore::new(db_path).registered_audio(run_id, audio_id)?;
                let mut source = open_analysis_capture_typed(db_path, &audio, cancelled.clone())?;
                let frozen = FrozenDevelopAnalysis::decode(
                    source.pcm_facts(),
                    source.config_json(),
                    source.calibration_json(),
                )
                .map_err(|error| unavailable(error.to_string()))?;
                let stamp = source.wav_stamp()?;
                let grid = source
                    .with_verified_pcm(cancelled, |pcm| {
                        frozen.compute_verified_pcm_hd_stft(pcm, request.source_channel, cancelled)
                    })?
                    .map_err(|error| unavailable(error.to_string()))?;
                (stamp, Some(source.journal_stamp()), grid)
            }
            "IMPORTED" => {
                let mut source =
                    develop_import_analysis::open_for_stft(db_path, run_id, audio_id, cancelled)?;
                (
                    source.wav_stamp()?,
                    None,
                    source.compute_hd_stft(request.source_channel, cancelled)?,
                )
            }
            _ => return Err(unavailable("所选运行没有受支持的原始音频").into()),
        };
    Ok(Entry {
        grid: Arc::new(grid),
        stamp: Stamp {
            audio_path,
            file_identity,
            journal,
        },
        unit: "dB".into(),
        color_scale_db,
    })
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        Err(("CANCELLED", "历史时频图读取已取消".into()))
    } else {
        Ok(())
    }
}

fn invalid(detail: &str) -> Error {
    ("INVALID_ARGUMENT", detail.into())
}
fn stale() -> Error {
    ("RUN_HISTORY_STALE", "运行版本已变化，请刷新后重试".into())
}
fn unavailable(detail: impl Into<String>) -> Error {
    ("RUN_STFT_UNAVAILABLE", detail.into())
}
fn source_error((_, detail): Error) -> Error {
    unavailable(detail)
}

type Job = Box<dyn FnOnce(&mut HistoricalStftCache) + Send>;

#[derive(Default)]
pub(crate) struct Worker {
    thread: Option<(SyncSender<Option<Job>>, JoinHandle<()>)>,
    selection: Option<(u64, Selection)>,
    stft_selection_gen: Arc<AtomicU64>,
}

impl Worker {
    fn select(&mut self, session: u64, selection: Selection) -> u64 {
        let selected = (session, selection);
        if self.selection.as_ref() == Some(&selected) {
            return self.stft_selection_gen.load(Ordering::Acquire);
        }
        self.selection = Some(selected);
        self.stft_selection_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn cancel(&mut self) {
        self.stft_selection_gen.fetch_add(1, Ordering::AcqRel);
        self.selection = None;
    }

    pub(crate) fn revoke_session(&mut self) {
        self.cancel();
        if let Some((sender, _)) = &self.thread {
            // A full queue consists of old-epoch jobs that clear the cache
            // when they see revocation instead of opening a WAV.
            let _ = sender.try_send(None);
        }
    }

    fn submit(&mut self, job: Job) -> Result<()> {
        if self.thread.is_none() {
            let (sender, receiver) = mpsc::sync_channel::<Option<Job>>(16);
            let worker = thread::Builder::new()
                .name("historical-hd-stft".into())
                .spawn(move || {
                    jingchen_backend::audio_output::lower_compute_thread_priority();
                    let _background = BackgroundIo::enter();
                    let mut cache = HistoricalStftCache::default();
                    while let Ok(job) = receiver.recv() {
                        match job {
                            Some(job) => job(&mut cache),
                            None => cache = Default::default(),
                        }
                    }
                })
                .map_err(|error| unavailable(format!("无法启动时频图线程：{error}")))?;
            self.thread = Some((sender, worker));
        }
        let (sender, _) = self.thread.as_ref().expect("worker started");
        sender.try_send(Some(job)).map_err(|error| match error {
            TrySendError::Full(_) => ("BACKEND_BUSY", "历史时频图队列已满，请稍后重试".into()),
            TrySendError::Disconnected(_) => unavailable("历史时频图线程不可用"),
        })
    }

    pub(crate) fn dispatch(
        &mut self,
        id: Value,
        params: &Value,
        db_path: &Path,
        output: &SharedOutput,
        session: u64,
        session_gate: &Arc<Mutex<DeviceWriteGate>>,
        read_epoch: &Arc<ReadSessionEpoch>,
        input_closed: &Arc<AtomicBool>,
        resources: &Arc<RuntimeResources>,
    ) -> Result<()> {
        match params.get("cancel") {
            Some(Value::Bool(true)) => {
                {
                    let _guard = device_write_guard(session_gate, session)?;
                    self.cancel();
                }
                // Abandon work at admission, not after stdout drains. Queue
                // the acknowledgment so it cannot block the RPC dispatcher.
                let output = Arc::clone(output);
                let read_epoch = Arc::clone(read_epoch);
                let input_closed = Arc::clone(input_closed);
                return self.submit(Box::new(move |_| {
                    let reply = json!({"id": id, "result": {"status": "cancelled"}});
                    let _ = publish_ordered(&output, id, &reply, || {
                        check_session(&read_epoch, &input_closed, session)
                    });
                }));
            }
            None | Some(Value::Bool(false)) => {}
            _ => return Err(invalid("时频图取消开关无效")),
        }
        let envelope_bytes = serde_json::to_vec(&json!({"id": id, "result": null}))
            .map_err(|error| unavailable(error.to_string()))?
            .len()
            - 4;
        let budget = MAX_HD_STFT_WIRE_BYTES
            .checked_sub(envelope_bytes + 1)
            .ok_or_else(|| invalid("时频图请求编号过大"))?;
        let request = Request::parse(params, budget)?;
        let selection = {
            let _guard = device_write_guard(session_gate, session)?;
            self.select(session, request.selection.clone())
        };
        let control = Arc::new(RequestControl {
            session_gate: Arc::clone(session_gate),
            read_epoch: Arc::clone(read_epoch),
            session,
            input_closed: Arc::clone(input_closed),
            selection_gen: Arc::clone(&self.stft_selection_gen),
            selection,
            resources: Arc::clone(resources),
            capture_gen: resources.capture_generation(),
        });
        control.check()?;
        let db_path = db_path.to_owned();
        let output = Arc::clone(output);
        self.submit(Box::new(move |cache| {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                control.check()?;
                let control = Arc::clone(&control);
                read_with_cancellation(&db_path, &request, cache, move || control.check().is_err())
            }))
            .unwrap_or_else(|_| Err(unavailable("历史时频图计算异常终止")));
            if control.revoked() {
                *cache = Default::default();
            }
            let _ = control.publish(&output, id, result);
        }))
    }

    pub(crate) fn shutdown(&mut self) {
        self.cancel();
        if let Some((sender, worker)) = self.thread.take() {
            drop(sender);
            let _ = worker.join();
        }
    }
}

struct RequestControl {
    session_gate: Arc<Mutex<DeviceWriteGate>>,
    read_epoch: Arc<ReadSessionEpoch>,
    session: u64,
    input_closed: Arc<AtomicBool>,
    selection_gen: Arc<AtomicU64>,
    selection: u64,
    resources: Arc<RuntimeResources>,
    capture_gen: u64,
}

impl RequestControl {
    fn revoked(&self) -> bool {
        check_session(&self.read_epoch, &self.input_closed, self.session).is_err()
    }

    fn check(&self) -> Result<()> {
        check_session(&self.read_epoch, &self.input_closed, self.session)?;
        if self.selection_gen.load(Ordering::Acquire) != self.selection {
            return Err(("CANCELLED", "历史时频图读取已取消".into()));
        }
        self.check_capture()
    }

    fn check_capture(&self) -> Result<()> {
        if self.capture_gen & 1 == 1
            || self.resources.capture_active()
            || self.resources.capture_generation() != self.capture_gen
        {
            return Err(("BACKEND_BUSY", "录音正在使用音频资源，请稍后重试".into()));
        }
        Ok(())
    }

    fn publish(&self, output: &SharedOutput, id: Value, result: Result<Value>) -> io::Result<()> {
        // Admission is protected only briefly. The gate must be dropped before
        // touching the potentially backpressured stdout pipe.
        let authorized = device_write_guard(&self.session_gate, self.session).map(drop);
        let response = match authorized.and_then(|()| self.check()).and(result) {
            Ok(value) => json!({"id": id, "result": value}),
            Err((code, detail)) => error_response(id.clone(), code, detail),
        };
        publish_ordered(output, id, &response, || self.check())
    }
}

fn check_session(epoch: &ReadSessionEpoch, input_closed: &AtomicBool, session: u64) -> Result<()> {
    let observed = crate::read_session_epoch(epoch)?;
    if input_closed.load(Ordering::Acquire) {
        return Err(("SHUTTING_DOWN", "应用正在关闭".into()));
    }
    if observed != session {
        return Err(("AUTH_SESSION_CHANGED", "登录会话已变化，请重新操作".into()));
    }
    Ok(())
}

fn publish_ordered(
    output: &SharedOutput,
    id: Value,
    reply: &Value,
    check: impl FnOnce() -> Result<()>,
) -> io::Result<()> {
    let limit = MAX_HD_STFT_WIRE_BYTES - 1;
    let encoded = encode_response(reply, limit).map_err(io::Error::other)?;
    let mut writer = output
        .lock()
        .map_err(|_| io::Error::other("stdout lock poisoned"))?;
    // Recheck under the output lock immediately before writing. This is
    // deliberately lock-free with respect to DeviceWriteGate.
    let encoded = match check() {
        Ok(()) => encoded,
        Err((code, detail)) => {
            encode_response(&error_response(id, code, detail), limit).map_err(io::Error::other)?
        }
    };
    writer.write_all(&encoded)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use jingchen_backend::{
        develop_capture_audio::{DevelopAudioSpec, DevelopAudioWriter, ProjectedChunk},
        wav_calibration_metadata::build_capture_metadata,
        wav_store::WavSpec,
    };
    use rusqlite::{params, Connection};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{fs, io::Read, path::PathBuf, sync::Arc};

    pub(crate) const RUN: &str = "c00d1400-7c99-42d6-8cf3-7ee579d9377e";
    pub(crate) const AUDIO: &str = "c00d1400-7c99-42d6-8cf3-7ee579d9377f";
    const ATTEMPT: &str = "c00d1400-7c99-42d6-8cf3-7ee579d9378a";
    const SAVE: &str = "c00d1400-7c99-42d6-8cf3-7ee579d9378b";
    const TIME: &str = "2026-01-01T00:00:00.000000Z";

    pub(crate) struct Fixture {
        _dir: tempfile::TempDir,
        pub(crate) db: PathBuf,
        wav: PathBuf,
        journal: Option<PathBuf>,
    }

    pub(crate) fn fixture_for_initial_analysis(captured: bool) -> Fixture {
        let f = fixture(captured, !captured, 8000, 0.5, false);
        let conn = Connection::open(&f.db).unwrap();
        conn.execute_batch("DELETE FROM analysis_attempt;
            ALTER TABLE analysis_attempt ADD COLUMN error_summary TEXT;
            ALTER TABLE analysis_attempt ADD COLUMN updated_at TEXT;
            ALTER TABLE run ADD COLUMN judged_at TEXT;
            ALTER TABLE run ADD COLUMN updated_at TEXT;
            UPDATE run SET state='ACTIVE', causal_revision=0, judgment=NULL, judgment_source='NONE', terminal_at=NULL;").unwrap();
        if captured {
            conn.execute_batch("ALTER TABLE run ADD COLUMN current_trace_json TEXT;")
                .unwrap();
            conn.execute(
                "UPDATE run SET current_trace_json=?1",
                [json!({
                    "schema":"run-current-trace/v1","unit":"A","samples":[[1.516,4.0]],
                })
                .to_string()],
            )
            .unwrap();
        }
        f
    }

    fn fixture(captured: bool, float: bool, rate: u32, duration: f64, noise: bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let db = root.join("run_v2.db");
        let audio_dir = root.join("run_audio");
        fs::create_dir(&audio_dir).unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA application_id=1245924688; PRAGMA user_version=3;
            CREATE TABLE run(run_id TEXT PRIMARY KEY, config_id INTEGER, ingress_kind TEXT, trigger_source TEXT,
                state TEXT, judgment TEXT, judgment_source TEXT, fault_type TEXT, causal_revision INTEGER,
                manual_judgment_revision INTEGER, accepted_at TEXT, terminal_at TEXT, terminal_code TEXT,
                terminal_summary TEXT, config_snapshot_json TEXT, hardware_snapshot_json TEXT,
                calibration_snapshot_json TEXT, hardware_id INTEGER, imported_source_identity TEXT,
                imported_source_path TEXT, imported_expected_frame_count INTEGER);
            CREATE TABLE audio(audio_id TEXT PRIMARY KEY, save_job_id TEXT, run_id TEXT, source_kind TEXT,
                source_identity TEXT, content_revision INTEGER, final_path TEXT, container_format TEXT,
                sample_rate_hz INTEGER, channel_count INTEGER, frame_count INTEGER, duration_ms INTEGER,
                byte_size INTEGER, closed_verified_at TEXT, created_at TEXT);
            CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY, run_id TEXT, audio_id TEXT,
                attempt_kind TEXT, state TEXT, judgment TEXT, error_code TEXT, queued_at TEXT,
                started_at TEXT, terminal_at TEXT, result_payload_json TEXT);").unwrap();

        let (start, win, hop) = if noise {
            (0.0, 4096, 64)
        } else {
            (1.5, 256, 96)
        };
        let n = ((start + duration) * f64::from(rate)) as u32;
        let mut seed = 0x87f6a2e9u32;
        let sample = |seed: &mut u32| {
            if noise {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 17;
                *seed ^= *seed << 5;
                (*seed as f64 / u32::MAX as f64 - 0.5) as f32
            } else {
                0.125
            }
        };
        let mapping = if captured {
            json!({"schema":"audio-channel-map/v1","channel_order":[3,1]})
        } else {
            json!({"schema":"audio-import-map/v2","source_channel_count":2,"assignments":[
                {"wav_channel_index":0,"mode":"config","channel_index":3},
                {"wav_channel_index":1,"mode":"config","channel_index":1}]})
        };
        let workorder = if captured {
            json!({})
        } else {
            json!({"import_ingress":{"schema":crate::develop_analysis_store::IMPORTED_INGRESS_SCHEMA}})
        };
        let config = json!({"schema":"analysis-input/v1","workorder":workorder,"channel_mapping":mapping,
            "config":{"config_id":32,"input_hardware_device_id":42,"input_device_samplerate":rate,
              "selected_channels":[3,1],"vibration_view_channel_index":1,"channels":[
              {"channel_index":3,"stft_win_length":win,"stft_hop":hop,"stft_color_scale_enabled":true,
                "stft_color_scale_min_db":-60.0,"stft_color_scale_max_db":-20.0,
                "spl_weighting":"Z","spl_upper_enabled":true,"spl_upper_limit":140.0,
                "steady_segment_config":{"enabled":false},"stft_score_enabled":true},
              {"channel_index":1,"stft_win_length":win,"stft_hop":hop}]},
            "analysis":{"window_start_seconds":start,"window_end_seconds":start+duration,
              "algorithm_revision":"legacy-judgment/v1","execution_timeout_seconds":30.0,
              "queue_timeout_seconds":null,"toolchain":null}});
        let (wav, journal, source_identity, hardware, calibration) = if captured {
            let managed = json!({"hardware_id":"42","alias":"device"});
            let binding = json!({"hardware_id":"42","binding_revision":"7","sample_rate_hz":rate,"channel_count":4});
            let calibration = json!({"hardware_id":42,"calibration_revision":1,
                "channels":[[3,true,1,100.0],[1,true,1,87.95880017344075]],
                "channel_standard_spls":[[3,94.0],[1,94.0]]});
            let trailer = build_capture_metadata(&[3, 1], &calibration)
                .unwrap()
                .encode_info_list_chunk()
                .unwrap();
            let source_identity = format!("cpal:42:7:{RUN}");
            let spec = DevelopAudioSpec {
                run_id: RUN.into(),
                audio_id: AUDIO.into(),
                save_job_id: SAVE.into(),
                source_identity: source_identity.clone(),
                source_generation: 42,
                wav: WavSpec {
                    sample_rate: rate,
                    channels: 2,
                    expected_frames: n.into(),
                },
                source_channels: vec![3, 1],
                calibration_trailer: trailer,
                context: json!({"config":config,"hardware":managed,"binding":binding,
                    "calibration":calibration,"frame_origin":"fresh_stream"}),
            };
            let trigger = json!({"mode":"fresh_stream","trigger_clock_verified":false});
            let samples = (0..n * 2).map(|_| sample(&mut seed)).collect::<Vec<_>>();
            let identity = if float {
                let mut writer = DevelopAudioWriter::create(&audio_dir, "HISTSTFT.WAV", spec, n as usize * 8).unwrap();
                let identity = writer.identity().clone();
                writer.activate(&identity).unwrap();
                writer.bind_window(0, trigger).unwrap();
                writer.append_projected(ProjectedChunk {source_generation: 42, first_source_frame: 0,
                    samples: Arc::from(samples)}, &|| false).unwrap();
                writer.seal_complete().unwrap();
                identity
            } else {
                crate::develop_capture_recovery_rpc::tests::legacy_pcm_capture(&audio_dir, "HISTSTFT.WAV", spec, 0, trigger, &samples)
            };
            let hw = json!({"managed_input":managed,"native_binding":binding,"capture_artifacts":identity});
            (
                identity.logical_wav_path,
                Some(identity.journal_guid_path),
                source_identity,
                hw,
                calibration,
            )
        } else {
            let wav = audio_dir.join(format!("{RUN}.wav"));
            let (tag, bits): (u16, u16) = if float { (3, 32) } else { (1, 16) };
            let block = bits / 4;
            let data_len = u32::from(block) * n;
            let mut bytes = b"RIFF".to_vec();
            bytes.extend((36 + data_len).to_le_bytes());
            bytes.extend(b"WAVEfmt ");
            bytes.extend(16u32.to_le_bytes());
            bytes.extend(tag.to_le_bytes());
            bytes.extend(2u16.to_le_bytes());
            bytes.extend(rate.to_le_bytes());
            bytes.extend((rate * u32::from(block)).to_le_bytes());
            bytes.extend(block.to_le_bytes());
            bytes.extend(bits.to_le_bytes());
            bytes.extend(b"data");
            bytes.extend(data_len.to_le_bytes());
            for _ in 0..n * 2 {
                let s = sample(&mut seed);
                if float {
                    bytes.extend(s.to_le_bytes());
                } else {
                    bytes.extend(((s * 32768.0) as i16).to_le_bytes());
                }
            }
            fs::write(&wav, &bytes).unwrap();
            (
                wav,
                None,
                format!("sha256:{:x}", Sha256::digest(bytes)),
                json!({}),
                json!({"In4":{"deviation_value":2.0},"In2":{"deviation_value":0.5}}),
            )
        };
        conn.execute("INSERT INTO run (run_id,config_id,ingress_kind,trigger_source,state,judgment,judgment_source,
                          causal_revision,accepted_at,terminal_at,config_snapshot_json,hardware_snapshot_json,
                          calibration_snapshot_json,hardware_id,imported_source_identity,imported_source_path,imported_expected_frame_count)
                      VALUES(?1,32,?2,?3,'SUCCEEDED','PASS','ANALYSIS',4,?4,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![RUN,if captured {"CAPTURED"} else {"IMPORTED"},if captured {"MANUAL"} else {"IMPORT"},TIME,
                config.to_string(),hardware.to_string(),calibration.to_string(),captured.then_some(42),
                (!captured).then_some(&source_identity),root.join("source.wav").to_str().unwrap(),n]).unwrap();
        conn.execute(
            "INSERT INTO audio VALUES(?1,?2,?3,?4,?5,1,?6,?7,?8,2,?9,?10,?11,?12,?12)",
            params![
                AUDIO,
                SAVE,
                RUN,
                if captured {
                    "CAPTURED_AUDIO"
                } else {
                    "IMPORTED_SOURCE"
                },
                source_identity,
                wav.to_str().unwrap(),
                if float { "WAV_IEEE_FLOAT" } else { "WAV_PCM" },
                rate,
                n,
                (u64::from(n) * 1000).div_ceil(u64::from(rate)),
                fs::metadata(&wav).unwrap().len(),
                TIME
            ],
        )
        .unwrap();
        conn.execute("INSERT INTO analysis_attempt VALUES(?1,?2,?3,'INITIAL','SUCCEEDED','PASS',NULL,?4,?4,?4,NULL)",
            params![ATTEMPT,RUN,AUDIO,TIME]).unwrap();
        Fixture {
            _dir: dir,
            db,
            wav,
            journal,
        }
    }

    fn request(channel: u16) -> Value {
        json!({"run_id":RUN,"config_id":"32","source_channel":channel,
            "expected":{"causal_revision":"4","manual_judgment_revision":null,"latest_successful_attempt_id":ATTEMPT}})
    }

    fn fetch(fixture: &Fixture, request: &Value, cache: &mut HistoricalStftCache) -> Result<Value> {
        let request = Request::parse(request, jingchen_backend::dsp::MAX_HD_STFT_WIRE_BYTES - 32)?;
        read_with_cancellation(&fixture.db, &request, cache, || false)
    }

    #[test]
    fn captured_and_imported_pcm16_and_float_preserve_range_mapping_calibration_and_db_reference() {
        for (captured, float) in [(true, false), (true, true), (false, false), (false, true)] {
            let f = fixture(captured, float, 8000, 0.5, false);
            let mut cache = HistoricalStftCache::default();
            let (a, b) = if captured { (3, 1) } else { (0, 1) };
            let first_time = 1.5 + 128.0 / 8000.0;
            let current_marker = [first_time, 4.0];
            for (channel, gain) in [(a, 2.0_f64), (b, 0.5)] {
                let mut p = request(channel);
                let reply = fetch(&f, &p, &mut cache).unwrap();
                let tile = &reply["stft"];
                assert_eq!(reply["status"], "ready");
                assert_eq!(reply["source_channel"], channel);
                assert_eq!(tile["rows"], 129);
                assert_eq!(tile["cols"], 40);
                assert_eq!(tile["time_start_sec"], current_marker[0]);
                assert_eq!(tile["time_step_sec"], 96.0 / 8000.0);
                assert_eq!(tile["encoding"], "u8_zlib_b64");
                assert_eq!(tile["unit"], "dB");
                // DC bin of the raw Hann STFT, not a physical SPL reference.
                let expected = 20.0 * (0.125 * gain).log10();
                assert!(
                    (tile["data_max_db"].as_f64().unwrap() - expected).abs() < 0.001,
                    "{tile}"
                );
                if channel == a {
                    assert_eq!(tile["color_scale_db"], json!([-60.0, -20.0]));
                }
                let grid = Arc::clone(&cache.entries.back().unwrap().1.grid);
                assert_eq!(fetch(&f, &p, &mut cache).unwrap(), reply);
                assert!(Arc::ptr_eq(&grid, &cache.entries.back().unwrap().1.grid));
                p["check_only"] = json!(true);
                assert_eq!(fetch(&f, &p, &mut cache).unwrap()["status"], "valid");
            }
        }
    }

    #[test]
    fn deleted_wav_is_missing_warm_check_only_and_cold_for_both_sources() {
        for captured in [true, false] {
            for check in [true, false] {
                let f = fixture(captured, false, 8000, 0.5, false);
                let mut cache = HistoricalStftCache::default();
                let mut p = request(if captured { 3 } else { 0 });
                fetch(&f, &p, &mut cache).unwrap();
                fs::remove_file(&f.wav).unwrap();
                p["check_only"] = json!(check);
                assert_eq!(
                    fetch(&f, &p, &mut cache).unwrap()["status"],
                    "audio_missing"
                );
                assert_eq!(
                    fetch(&f, &p, &mut HistoricalStftCache::default()).unwrap()["status"],
                    "audio_missing"
                );
            }
        }
    }

    #[test]
    fn replacement_sharing_missing_journal_and_corruption_are_not_missing_audio() {
        let f = fixture(false, false, 8000, 0.5, false);
        let mut cache = HistoricalStftCache::default();
        let mut p = request(0);
        let original = fetch(&f, &p, &mut cache).unwrap();
        let old_grid = Arc::clone(&cache.entries.back().unwrap().1.grid);
        fs::rename(&f.wav, f.wav.with_extension("bak")).unwrap();
        fs::copy(f.wav.with_extension("bak"), &f.wav).unwrap();
        p["check_only"] = json!(true);
        assert_eq!(fetch(&f, &p, &mut cache).unwrap()["status"], "stale");
        p["check_only"] = json!(false);
        assert_eq!(fetch(&f, &p, &mut cache).unwrap(), original);
        assert!(!Arc::ptr_eq(
            &old_grid,
            &cache.entries.back().unwrap().1.grid
        ));
        use std::os::windows::fs::OpenOptionsExt;
        let lock = fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(&f.wav)
            .unwrap();
        p["check_only"] = json!(true);
        assert_eq!(
            fetch(&f, &p, &mut cache).unwrap_err().0,
            "RUN_STFT_UNAVAILABLE"
        );
        assert_eq!(
            fetch(&f, &p, &mut cache).unwrap_err().0,
            "RUN_STFT_UNAVAILABLE"
        );
        drop(lock);
        fs::write(&f.wav, b"corrupt").unwrap();
        assert_eq!(
            fetch(&f, &p, &mut cache).unwrap_err().0,
            "RUN_STFT_UNAVAILABLE"
        );
        let f = fixture(true, false, 8000, 0.5, false);
        fs::remove_file(f.journal.as_ref().unwrap()).unwrap();
        assert_eq!(
            fetch(&f, &request(3), &mut cache).unwrap_err().0,
            "RUN_STFT_UNAVAILABLE"
        );
        fs::remove_file(&f.db).unwrap();
        assert_eq!(
            fetch(&f, &request(3), &mut cache).unwrap_err().0,
            "RUN_STFT_UNAVAILABLE"
        );
    }

    #[test]
    fn captured_warm_cache_revalidates_the_journal_for_check_only_and_tiles() {
        for check_only in [true, false] {
            for replace in [true, false] {
                let f = fixture(true, false, 8000, 0.5, false);
                let mut cache = HistoricalStftCache::default();
                let mut params = request(3);
                fetch(&f, &params, &mut cache).unwrap();
                let journal = f.journal.as_ref().unwrap();
                if replace {
                    let previous = journal.with_extension("old");
                    fs::rename(journal, &previous).unwrap();
                    fs::copy(previous, journal).unwrap();
                } else {
                    fs::remove_file(journal).unwrap();
                }
                params["check_only"] = json!(check_only);
                assert_eq!(
                    fetch(&f, &params, &mut cache).unwrap_err().0,
                    "RUN_STFT_UNAVAILABLE"
                );
                assert!(cache.entries.is_empty() && cache.stamps.is_empty());
                fs::remove_file(&f.wav).unwrap();
                assert_eq!(
                    fetch(&f, &params, &mut cache).unwrap_err().0,
                    "RUN_STFT_UNAVAILABLE"
                );
            }
        }
    }

    #[test]
    fn captured_warm_cache_rejects_in_place_journal_changes() {
        use std::{fs::FileTimes, time::Duration};

        for check_only in [true, false] {
            for truncate in [true, false] {
                // Warm a separate cache for each case so both request types
                // exercise journal revalidation, not the cold opener.
                let f = fixture(true, false, 8000, 0.5, false);
                let mut cache = HistoricalStftCache::default();
                let mut params = request(3);
                assert_eq!(fetch(&f, &params, &mut cache).unwrap()["status"], "ready");
                let path = f.journal.as_ref().unwrap();
                let before = fs::metadata(path).unwrap();
                let mut journal = fs::OpenOptions::new()
                    .write(true)
                    .truncate(truncate)
                    .open(path)
                    .unwrap();
                if !truncate {
                    // Change a byte without resizing. Set an explicit write
                    // time so the assertion is independent of clock granularity.
                    journal.write_all(&[0xff]).unwrap();
                    journal
                        .set_times(
                            FileTimes::new()
                                .set_modified(before.modified().unwrap() - Duration::from_secs(60)),
                        )
                        .unwrap();
                }
                drop(journal);
                let after = fs::metadata(path).unwrap();
                if truncate {
                    assert_eq!(after.len(), 0);
                } else {
                    assert_eq!(after.len(), before.len());
                    assert_ne!(after.modified().unwrap(), before.modified().unwrap());
                }
                params["check_only"] = json!(check_only);
                assert_eq!(
                    fetch(&f, &params, &mut cache).unwrap_err().0,
                    "RUN_STFT_UNAVAILABLE"
                );
                assert!(cache.entries.is_empty() && cache.stamps.is_empty());
            }
        }
    }

    #[test]
    fn check_only_never_affirms_unknown_or_evicted_identity() {
        let f = fixture(false, false, 8000, 0.5, false);
        let mut request = request(0);
        request["check_only"] = json!(true);
        assert_eq!(
            fetch(&f, &request, &mut HistoricalStftCache::default()).unwrap()["status"],
            "stale"
        );

        request["check_only"] = json!(false);
        let mut cache = HistoricalStftCache::default();
        fetch(&f, &request, &mut cache).unwrap();
        let stamp = cache.entries.back().unwrap().1.stamp.clone();
        for index in 100..105u16 {
            cache.insert(
                (RUN.into(), ATTEMPT.into(), index),
                Entry {
                    grid: Arc::new(QuantizedStftGrid {
                        rows: 2049,
                        total_cols: 8000,
                        time_start_sec: 0.0,
                        time_step_sec: 0.001,
                        freq_start_hz: 0.0,
                        freq_step_hz: 1.0,
                        data_min_db: -80.0,
                        data_max_db: 0.0,
                        win_length: 4096,
                        hop: 64,
                        data: vec![127; 2049 * 8000],
                    }),
                    stamp: stamp.clone(),
                    unit: "dB".into(),
                    color_scale_db: None,
                },
            );
        }
        assert!(cache.entries.len() < MAX_ENTRIES);
        assert!(!cache.entries.iter().any(|(key, _)| key.2 == 0));
        request["check_only"] = json!(true);
        assert_eq!(fetch(&f, &request, &mut cache).unwrap()["status"], "valid");
        let (latest, _) = cache.stamps.back().unwrap();
        assert_eq!(latest.2, 0);
        fs::rename(&f.wav, f.wav.with_extension("old")).unwrap();
        fs::copy(f.wav.with_extension("old"), &f.wav).unwrap();
        assert_eq!(fetch(&f, &request, &mut cache).unwrap()["status"], "stale");
        assert!(!cache.stamps.iter().any(|(key, _)| key.2 == 0));
        fs::remove_file(&f.wav).unwrap();
        assert_eq!(
            fetch(&f, &request, &mut HistoricalStftCache::default()).unwrap()["status"],
            "audio_missing"
        );
    }

    #[test]
    fn rejects_bad_parameters_and_stale_revisions_before_using_cache() {
        let f = fixture(false, false, 8000, 0.5, false);
        let mut cache = HistoricalStftCache::default();
        let mut p = request(0);
        fetch(&f, &p, &mut cache).unwrap();
        for (k, v) in [
            ("run_id", json!("bad")),
            ("config_id", json!(32)),
            ("source_channel", json!(-1)),
            ("col_offset", json!(1.5)),
            ("check_only", json!(null)),
        ] {
            let mut bad = p.clone();
            bad[k] = v;
            assert_eq!(
                fetch(&f, &bad, &mut cache).unwrap_err().0,
                "INVALID_ARGUMENT"
            );
        }
        p["expected"]["manual_judgment_revision"] = json!("1");
        assert_eq!(
            fetch(&f, &p, &mut cache).unwrap_err().0,
            "RUN_HISTORY_STALE"
        );
    }

    #[test]
    fn cold_check_only_uses_custody_but_does_not_rehash_pcm() {
        use std::io::{Seek, SeekFrom};
        let f = fixture(false, false, 8000, 0.5, false);
        let mut file = fs::OpenOptions::new().write(true).open(&f.wav).unwrap();
        file.seek(SeekFrom::End(-2)).unwrap();
        file.write_all(&[0, 0]).unwrap();
        drop(file);
        let mut cache = HistoricalStftCache::default();
        assert_eq!(
            fetch(&f, &request(0), &mut cache).unwrap_err().0,
            "RUN_STFT_UNAVAILABLE"
        );
        let mut params = request(0);
        params["check_only"] = json!(true);
        assert_eq!(fetch(&f, &params, &mut cache).unwrap()["status"], "stale");
        assert!(cache.stamps.is_empty());
    }

    #[test]
    fn cache_bounds_entries_and_bytes_and_clears_on_database_switch() {
        let f = fixture(false, false, 8000, 0.5, false);
        let mut cache = HistoricalStftCache::default();
        cache.select_database(&f.db);
        let new_grid = |cols| {
            Arc::new(QuantizedStftGrid {
                rows: 2049,
                total_cols: cols,
                time_start_sec: 0.04,
                time_step_sec: 0.002,
                freq_start_hz: 0.0,
                freq_step_hz: 16.0,
                data_min_db: -80.0,
                data_max_db: 0.0,
                win_length: 4096,
                hop: 64,
                data: vec![128; 2049 * cols],
            })
        };
        let key = |index| (RUN.to_owned(), ATTEMPT.to_owned(), index);
        let source =
            jingchen_backend::record_analysis::imported::ImportedSource::open(&f.wav).unwrap();
        let insert = |cache: &mut HistoricalStftCache, index, grid: &Arc<_>| {
            let (audio_path, file_identity) = source.wav_stamp().unwrap();
            cache.insert(
                key(index),
                Entry {
                    grid: Arc::clone(grid),
                    stamp: Stamp {
                        audio_path,
                        file_identity,
                        journal: None,
                    },
                    unit: "dB".to_owned(),
                    color_scale_db: None,
                },
            );
        };
        let small = new_grid(1);
        for i in 0..MAX_ENTRIES as u16 {
            insert(&mut cache, i, &small);
        }
        let recently_used = cache.take(&key(0)).unwrap();
        cache.insert(key(0), recently_used);
        insert(&mut cache, MAX_ENTRIES as u16, &small);
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert!(cache.entries.iter().any(|(k, _)| k == &key(0)));
        assert!(!cache.entries.iter().any(|(k, _)| k == &key(1)));
        let large = new_grid(8000);
        for i in 20..25 {
            insert(&mut cache, i, &large);
        }
        assert_eq!(cache.entries.len(), 4);
        assert_eq!(cache.entries.front().unwrap().0, key(21));
        assert!(cache.bytes <= MAX_CACHED_BYTES);
        for i in 25..(MAX_STAMPS + 4) as u16 {
            insert(&mut cache, i, &small);
        }
        assert_eq!(cache.stamps.len(), MAX_STAMPS);
        assert!(cache.stamps.iter().all(|(k, _)| k.2 != 1));
        cache.select_database(&f.db.with_extension("new.db"));
        assert!(cache.entries.is_empty() && cache.stamps.is_empty());
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn blocked_tile_output_does_not_hold_the_device_write_gate_or_block_admission() {
        use std::time::Duration;
        struct Blocked(Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>);
        impl io::Write for Blocked {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if let Some((entered, release)) = self.0.take() {
                    entered.send(()).map_err(io::Error::other)?;
                    release
                        .recv_timeout(Duration::from_secs(8))
                        .map_err(io::Error::other)?;
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (entered, writing) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let output = crate::shared_output(Blocked(Some((entered, resume))));
        let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
        let read_epoch = gate.lock().unwrap().read_epoch.clone();
        let mut worker = Worker::default();
        let control = Arc::new(RequestControl {
            session_gate: Arc::clone(&gate),
            read_epoch: Arc::clone(&read_epoch),
            session: 0,
            input_closed: Arc::default(),
            selection_gen: Arc::clone(&worker.stft_selection_gen),
            selection: 0,
            resources: Arc::default(),
            capture_gen: 0,
        });
        let tile_control = Arc::clone(&control);
        let tile_output = Arc::clone(&output);
        worker
            .submit(Box::new(move |_| {
                tile_control
                    .publish(
                        &tile_output,
                        json!(1),
                        Ok(json!({"stft":"x".repeat(2 * 1024 * 1024)})),
                    )
                    .unwrap();
            }))
            .unwrap();
        writing.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            gate.try_lock().is_ok(),
            "stdout backpressure must not hold DeviceWriteGate"
        );
        let (admitted, wait) = mpsc::channel();
        let f = fixture(false, false, 8000, 0.5, false);
        let admissions = thread::spawn(move || {
            let mut switched = request(0);
            switched["expected"]["latest_successful_attempt_id"] = json!(SAVE);
            worker
                .dispatch(
                    json!(2),
                    &switched,
                    &f.db,
                    &output,
                    0,
                    &gate,
                    &read_epoch,
                    &control.input_closed,
                    &control.resources,
                )
                .unwrap();
            assert_eq!(control.selection_gen.load(Ordering::Acquire), 1);
            worker
                .dispatch(
                    json!(3),
                    &json!({"cancel":true}),
                    &f.db,
                    &output,
                    0,
                    &gate,
                    &read_epoch,
                    &control.input_closed,
                    &control.resources,
                )
                .unwrap();
            assert_eq!(control.selection_gen.load(Ordering::Acquire), 2);
            admitted.send(()).unwrap();
            worker.shutdown();
        });
        let admission_state = wait.recv_timeout(Duration::from_secs(3));
        release.send(()).unwrap();
        admissions.join().unwrap();
        admission_state.expect("selection switch and cancel must not wait for the pipe");
    }

    fn output() -> (SharedOutput, mpsc::Receiver<Value>) {
        struct Wire(mpsc::Sender<Value>, Vec<u8>);
        impl io::Write for Wire {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.1.extend(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.0
                    .send(serde_json::from_slice(&self.1).map_err(io::Error::other)?)
                    .map_err(io::Error::other)?;
                self.1.clear();
                Ok(())
            }
        }
        let (tx, rx) = mpsc::channel();
        (crate::shared_output(Wire(tx, Vec::new())), rx)
    }

    #[test]
    fn ordered_output_checks_revocation_under_the_writer_lock() {
        let (output, rx) = output();
        let gate = Mutex::new(DeviceWriteGate::new().unwrap());
        let epoch = gate.lock().unwrap().read_epoch.clone();
        let input_closed = AtomicBool::new(false);
        publish_ordered(
            &output,
            json!(1),
            &json!({"id":1,"result":{"stft":"prepared"}}),
            || {
                assert!(matches!(
                    output.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                gate.lock().unwrap().revoke_session().unwrap();
                check_session(&epoch, &input_closed, 0)
            },
        )
        .unwrap();
        let reply = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        assert_eq!(reply["error"]["code"], "AUTH_SESSION_CHANGED");
        assert!(reply.get("result").is_none());
    }

    #[test]
    fn worker_keeps_sibling_channels_and_tiles_and_cancels_only_abandoned_selections() {
        use std::time::Duration;
        let f = fixture(false, false, 8000, 0.5, false);
        let (output, rx) = output();
        let mut worker = Worker::default();
        let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
        let read_epoch = gate.lock().unwrap().read_epoch.clone();
        let input = Arc::default();
        let resources = Arc::new(RuntimeResources::default());
        let dispatch = |worker: &mut Worker, id, request: &Value| {
            worker
                .dispatch(
                    json!(id),
                    request,
                    &f.db,
                    &output,
                    0,
                    &gate,
                    &read_epoch,
                    &input,
                    &resources,
                )
                .unwrap()
        };
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let pause = |worker: &mut Worker| {
            let (release, wait) = mpsc::channel();
            worker
                .submit(Box::new(move |_| {
                    wait.recv_timeout(Duration::from_secs(5)).unwrap()
                }))
                .unwrap();
            release
        };
        let hold = pause(&mut worker);
        let mut tile = request(0);
        tile["col_offset"] = json!(1);
        dispatch(&mut worker, 1, &request(0));
        dispatch(&mut worker, 2, &request(1));
        dispatch(&mut worker, 3, &tile);
        hold.send(()).unwrap();
        for (id, channel, offset) in [(1, 0, 0), (2, 1, 0), (3, 0, 1)] {
            let reply = next();
            assert_eq!(reply["id"], id);
            assert_eq!(reply["result"]["source_channel"], channel);
            assert_eq!(reply["result"]["stft"]["col_offset"], offset);
        }

        let hold = pause(&mut worker);
        dispatch(&mut worker, 4, &request(0));
        let mut switched = request(0);
        switched["expected"]["latest_successful_attempt_id"] = json!(SAVE);
        dispatch(&mut worker, 5, &switched);
        hold.send(()).unwrap();
        assert_eq!(next()["error"]["code"], "CANCELLED");
        assert_eq!(next()["error"]["code"], "RUN_HISTORY_STALE");

        let hold = pause(&mut worker);
        dispatch(&mut worker, 6, &request(0));
        dispatch(&mut worker, 7, &json!({"cancel":true}));
        hold.send(()).unwrap();
        assert_eq!(next()["error"]["code"], "CANCELLED");
        assert_eq!(next()["result"]["status"], "cancelled");

        gate.lock().unwrap().revoke_session().unwrap();
        worker.revoke_session();
        let mut check = request(0);
        check["check_only"] = json!(true);
        worker
            .dispatch(
                json!(8),
                &check,
                &f.db,
                &output,
                1,
                &gate,
                &read_epoch,
                &input,
                &resources,
            )
            .unwrap();
        // The original WAV is unchanged. Returning stale proves that the
        // prior session's identity was cleared, not merely its grid.
        assert_eq!(next()["result"]["status"], "stale");
        worker.shutdown();
    }

    #[test]
    fn mid_read_capture_or_logout_preempts_and_cannot_publish_a_tile() {
        use crate::runtime_resources::Work;
        use std::{sync::atomic::AtomicUsize, time::Duration};
        for logout in [false, true] {
            let f = fixture(false, true, 51_200, 2.0, true);
            let session_gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
            let read_epoch = session_gate.lock().unwrap().read_epoch.clone();
            let control = Arc::new(RequestControl {
                session_gate,
                read_epoch,
                session: 0,
                input_closed: Arc::default(),
                selection_gen: Arc::default(),
                selection: 0,
                capture_gen: 0,
                resources: Arc::default(),
            });
            let (output, rx) = output();
            let polls = Arc::new(AtomicUsize::new(0));
            let result = read_with_cancellation(
                &f.db,
                &Request::parse(&request(0), MAX_HD_STFT_WIRE_BYTES).unwrap(),
                &mut HistoricalStftCache::default(),
                {
                    let control = Arc::clone(&control);
                    let polls = Arc::clone(&polls);
                    move || {
                        if polls.fetch_add(1, Ordering::Relaxed) == 5 {
                            if logout {
                                control
                                    .session_gate
                                    .lock()
                                    .unwrap()
                                    .revoke_session()
                                    .unwrap();
                            } else {
                                drop(control.resources.begin(Work::Capture).unwrap());
                            }
                        }
                        control.check().is_err()
                    }
                },
            );
            assert!(polls.load(Ordering::Relaxed) > 5);
            assert_eq!(result.unwrap_err().0, "CANCELLED");
            // Even an already-encoded tile cannot escape either late check.
            control
                .publish(&output, json!(1), Ok(json!({"stft":"late tile"})))
                .unwrap();
            let reply = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(
                reply["error"]["code"],
                if logout {
                    "AUTH_SESSION_CHANGED"
                } else {
                    "BACKEND_BUSY"
                }
            );
            assert!(reply.get("result").is_none());
        }
    }

    #[test]
    fn noisy_51200_hz_run_tiles_without_losing_grid_columns() {
        let f = fixture(false, true, 51_200, 9.0, true);
        let mut cache = HistoricalStftCache::default();
        let mut p = request(0);
        let first = fetch(&f, &p, &mut cache).unwrap();
        let envelope_bytes = serde_json::to_vec(&json!({"id":123,"result":null}))
            .unwrap()
            .len()
            - 4;
        let first_bytes = serde_json::to_vec(&first).unwrap().len();
        assert!(first_bytes + envelope_bytes < MAX_HD_STFT_WIRE_BYTES);
        // The raw grid is always exact, but compression ratios depend on
        // the signal. If all columns fit, make the effective envelope budget
        // one byte too small so the same real grid exercises the tiled path.
        let budget = if first["stft"]["next_col_offset"].is_null() {
            first_bytes - 1
        } else {
            MAX_HD_STFT_WIRE_BYTES - envelope_bytes - 1
        };
        let expected = Arc::clone(&cache.entries.back().unwrap().1.grid);
        let mut offset = 0;
        let mut count = 0;
        loop {
            p["col_offset"] = json!(offset);
            let reply = read_with_cancellation(
                &f.db,
                &Request::parse(&p, budget).unwrap(),
                &mut cache,
                || false,
            )
            .unwrap();
            let wire = json!({"id":123,"result":reply});
            let bytes_on_wire = serde_json::to_vec(&wire).unwrap().len();
            assert!(bytes_on_wire <= budget + envelope_bytes);
            assert!(bytes_on_wire < MAX_HD_STFT_WIRE_BYTES);
            let tile = &wire["result"]["stft"];
            assert_eq!(tile["rows"], 2049);
            assert_eq!(tile["total_cols"], 7137);
            assert_eq!(tile["col_offset"], offset);
            let cols = tile["cols"].as_u64().unwrap() as usize;
            let zipped = STANDARD
                .decode(tile["levels_u8_zlib_b64"].as_str().unwrap())
                .unwrap();
            let mut bytes = Vec::new();
            flate2::read::ZlibDecoder::new(&zipped[..])
                .read_to_end(&mut bytes)
                .unwrap();
            assert!(cols > 0);
            assert_eq!(bytes.len(), cols * 2049);
            for (actual, row) in bytes
                .chunks_exact(cols)
                .zip(expected.data.chunks_exact(7137))
            {
                assert_eq!(actual, &row[offset..offset + cols]);
            }
            offset += cols;
            count += 1;
            if tile["next_col_offset"].is_null() {
                break;
            }
            assert_eq!(tile["next_col_offset"], offset);
        }
        assert_eq!(offset, 7137);
        assert!(count > 1, "expected a tiled noisy grid");
    }
}
