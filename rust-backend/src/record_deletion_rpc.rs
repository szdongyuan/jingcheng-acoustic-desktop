//! Session-owned recording deletion. The confirmation identifies a prepared
//! batch; each item revalidates its evidence before taking a destructive step.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use jingchen_backend::record_delete::{
    delete_verified, prepare_delete_identities, DeleteSummary, RecordSnapshot,
};
use jingchen_backend::record_identity::{self, RecordIdentity};
use serde::Serialize;
use serde_json::{json, Value};

use crate::runtime_resources::{RuntimeResources, Work};
use crate::{database, device_write_guard, DeviceWriteGate};

type RpcError = (&'static str, String);
const MAX_RECORDS: usize = 200;
const MAX_REQUESTS_PER_SESSION: usize = 65_536;

#[derive(Default)]
pub(crate) struct RecordDeletion {
    job: Option<Arc<Job>>,
    worker: Option<JoinHandle<()>>,
    epoch: Option<u64>,
    used_ids: HashSet<String>,
}

impl RecordDeletion {
    pub(crate) fn call(
        &mut self,
        method: &str,
        epoch: u64,
        params: &Value,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
        gate: &Arc<Mutex<DeviceWriteGate>>,
    ) -> Result<Value, RpcError> {
        self.reap();
        let id = request_id(params)?;
        if method == "records.delete_prepare" {
            return self.prepare(epoch, id, snapshots(params)?, db_path, resources, gate);
        }
        let job = self
            .job
            .as_ref()
            .filter(|job| {
                job.epoch == epoch && job.id == id && !job.revoked.load(Ordering::Acquire)
            })
            .ok_or_else(stale_request)?;
        match method {
            "records.delete_status" => Ok(job.status()),
            "records.delete_cancel" => job.cancel(),
            "records.delete" => job.confirm(params, resources),
            _ => Err(("METHOD_NOT_FOUND", "未知的录音删除操作".into())),
        }
    }

    fn prepare(
        &mut self,
        epoch: u64,
        id: &str,
        records: Vec<RecordSnapshot>,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
        gate: &Arc<Mutex<DeviceWriteGate>>,
    ) -> Result<Value, RpcError> {
        if let Some(job) = self.job.as_ref().filter(|job| {
            job.epoch == epoch && job.id == id && !job.revoked.load(Ordering::Acquire)
        }) {
            if job.records != records {
                return Err(("DELETE_REQUEST_CONFLICT", "此删除请求已用于其他记录".into()));
            }
            return Ok(job.ack());
        }
        let same_epoch = self.epoch == Some(epoch);
        if same_epoch && self.used_ids.contains(id) {
            return Err(stale_request());
        }
        if self.worker.is_some() {
            return Err(("DELETE_BUSY", "已有录音删除任务，请先结束当前任务".into()));
        }
        if resources.capture_active() {
            return Err(("CAPTURE_BUSY", "录音正在占用存储，请在保存后重试".into()));
        }
        // Retired IDs have no authority in this login, including when all
        // displayed fields were recreated later. Bound this replay ledger.
        if same_epoch && self.used_ids.len() >= MAX_REQUESTS_PER_SESSION {
            return Err((
                "DELETE_REQUEST_LIMIT",
                "本次登录的删除请求已达上限，请重新登录".into(),
            ));
        }
        let job = Arc::new(Job::new(epoch, id.to_owned(), records));
        let task = Arc::clone(&job);
        let context = Context {
            database: db_path.to_owned(),
            resources: Arc::clone(resources),
            gate: Arc::clone(gate),
        };
        let worker = thread::Builder::new()
            .name("records-delete".into())
            .spawn(move || run(task, context))
            .map_err(|error| ("DELETE_ERROR", format!("无法启动录音删除任务：{error}")))?;
        if !same_epoch {
            self.epoch = Some(epoch);
            self.used_ids.clear();
        }
        self.used_ids.insert(id.to_owned());
        self.worker = Some(worker);
        self.job = Some(job);
        Ok(json!({"request_id":id,"phase":"preparing"}))
    }

    /// Fence subsequent staging and wait only for an active protected step.
    /// A worker inspecting files without a storage lease can stop separately.
    pub(crate) fn yield_for_capture(&mut self, timeout: Duration) -> Result<(), RpcError> {
        self.reap();
        let Some(job) = self.job.as_ref() else {
            return Ok(());
        };
        job.request_stop();
        let (state, _) = job
            .changed
            .wait_timeout_while(job.lock(), timeout, |state| state.exclusive)
            .unwrap_or_else(|error| error.into_inner());
        if state.exclusive {
            Err((
                "DELETE_YIELD_PENDING",
                "正在结束当前删除步骤，请稍后开始录音".into(),
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn revoke_session(&mut self) {
        if let Some(job) = self.job.as_ref() {
            job.revoked.store(true, Ordering::Release);
            job.request_stop();
        }
        self.reap();
    }

    pub(crate) fn busy(&self) -> bool {
        self.job.as_ref().is_some_and(|job| {
            let state = job.lock();
            state.exclusive || matches!(state.phase, Phase::Preparing | Phase::Deleting)
        })
    }

    pub(crate) fn shutdown(&mut self) {
        self.revoke_session();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    fn reap(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
        {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

#[derive(Clone)]
enum Phase {
    Preparing,
    Prepared(Arc<Prepared>),
    Deleting,
    Complete(Arc<BatchResult>),
    Failed(RpcError),
    Cancelled,
}

impl Phase {
    fn label(&self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Prepared(_) => "prepared",
            Self::Deleting => "deleting",
            Self::Complete(_) => "complete",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

struct State {
    phase: Phase,
    exclusive: bool,
}

struct Job {
    epoch: u64,
    id: String,
    records: Vec<RecordSnapshot>,
    stop: AtomicBool,
    revoked: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
}

impl Job {
    fn new(epoch: u64, id: String, records: Vec<RecordSnapshot>) -> Self {
        Self {
            epoch,
            id,
            records,
            stop: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            state: Mutex::new(State {
                phase: Phase::Preparing,
                exclusive: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn stop_preparation(&self, state: &mut State) {
        self.stop.store(true, Ordering::Release);
        if matches!(state.phase, Phase::Preparing | Phase::Prepared(_)) {
            state.phase = Phase::Cancelled;
            self.changed.notify_all();
        }
    }

    fn request_stop(&self) {
        self.stop_preparation(&mut self.lock());
    }

    fn ack(&self) -> Value {
        json!({"request_id":self.id,"phase":self.lock().phase.label()})
    }

    fn status(&self) -> Value {
        let phase = self.lock().phase.clone();
        let mut status = json!({"request_id":self.id,"phase":phase.label()});
        match phase {
            Phase::Prepared(batch) => status["items"] = Value::Array(batch.items(&self.records)),
            Phase::Complete(batch) => {
                status["result"] = json!({
                    "results":batch.results,"stopped":batch.stopped,"not_processed":batch.not_processed,
                });
                if let Some((code, message)) = &batch.note {
                    status["code"] = json!(code);
                    status["message"] = json!(message);
                }
            }
            Phase::Failed((code, message)) => {
                status["code"] = json!(code);
                status["message"] = json!(message);
            }
            _ => {}
        }
        status
    }

    fn confirm(&self, params: &Value, resources: &RuntimeResources) -> Result<Value, RpcError> {
        if params.get("records").is_some() {
            return Err(invalid("删除只能确认已经核对的请求"));
        }
        if params.get("confirmed").and_then(Value::as_bool) != Some(true) {
            return Err(("CONFIRMATION_REQUIRED", "请先确认要删除的录音".into()));
        }
        let allow_missing = match params.get("allow_missing_wav") {
            None | Some(Value::Bool(false)) => false,
            Some(Value::Bool(true)) => true,
            Some(_) => return Err(invalid("仅删除缺失 WAV 的记录确认无效")),
        };
        let mut state = self.lock();
        match &state.phase {
            Phase::Prepared(batch) => {
                if batch.ready().next().is_none() {
                    return Err(("NO_READY_RECORDS", "没有通过核对的录音记录".into()));
                }
                if !allow_missing && batch.ready().any(|record| !record.has_audio_file()) {
                    return Err((
                        "MISSING_WAV_CONFIRMATION_REQUIRED",
                        "请明确确认仅删除缺失 WAV 的数据库记录".into(),
                    ));
                }
                if resources.capture_active() {
                    self.stop_preparation(&mut state);
                    return Err((
                        "CAPTURE_BUSY",
                        "录音正在占用存储，请在保存后重新核对".into(),
                    ));
                }
                state.phase = Phase::Deleting;
                self.changed.notify_all();
            }
            Phase::Preparing => return Err(("DELETE_NOT_READY", "请等待录音核对完成".into())),
            Phase::Deleting | Phase::Complete(_) | Phase::Failed(_) | Phase::Cancelled => {}
        }
        Ok(json!({"request_id":self.id,"phase":state.phase.label()}))
    }

    fn cancel(&self) -> Result<Value, RpcError> {
        let mut state = self.lock();
        if matches!(state.phase, Phase::Deleting) {
            return Err(("DELETE_IN_PROGRESS", "删除已开始，请查看任务状态".into()));
        }
        self.stop_preparation(&mut state);
        Ok(json!({"request_id":self.id,"phase":state.phase.label()}))
    }

    fn ready_for_confirmation(&self, prepared: Arc<Prepared>) -> bool {
        let mut state = self.lock();
        if self.stop_requested() || !matches!(state.phase, Phase::Preparing) {
            return false;
        }
        state.phase = Phase::Prepared(prepared);
        let state = self
            .changed
            .wait_while(state, |state| matches!(state.phase, Phase::Prepared(_)))
            .unwrap_or_else(|error| error.into_inner());
        matches!(state.phase, Phase::Deleting)
    }

    fn enter(&self) -> Option<Activity<'_>> {
        let mut state = self.lock();
        if self.stop_requested() {
            return None;
        }
        debug_assert!(!state.exclusive);
        state.exclusive = true;
        Some(Activity(self))
    }
}

/// This is declared before the actual leases so its wakeup follows their drop.
struct Activity<'a>(&'a Job);
impl Drop for Activity<'_> {
    fn drop(&mut self) {
        self.0.lock().exclusive = false;
        self.0.changed.notify_all();
    }
}

struct Prepared {
    items: Vec<Result<RecordIdentity, RpcError>>,
}

impl Prepared {
    fn ready(&self) -> impl Iterator<Item = &RecordIdentity> {
        self.items.iter().filter_map(|item| item.as_ref().ok())
    }

    fn items(&self, records: &[RecordSnapshot]) -> Vec<Value> {
        self.items
            .iter()
            .zip(records)
            .map(|(entry, record)| {
                let information = match entry {
                    Ok(identity) => {
                        json!({"ready":true,"has_audio_file":identity.has_audio_file()})
                    }
                    Err((code, message)) => {
                        json!({"ready":false,"has_audio_file":null,"code":code,"message":message})
                    }
                };
                let mut information = information;
                information["audio_data_id"] = json!(record.audio_data_id);
                information["file_path"] = json!(record.file_path);
                information
            })
            .collect()
    }
}

struct Context {
    database: PathBuf,
    resources: Arc<RuntimeResources>,
    gate: Arc<Mutex<DeviceWriteGate>>,
}

impl Context {
    fn cancelled(&self, job: &Job) -> bool {
        job.stop_requested() || self.resources.capture_active()
    }

    fn prepare(&self, job: &Job) -> Result<Prepared, RpcError> {
        if self.cancelled(job) {
            return Err(yielded());
        }
        let mut db = self.open()?;
        {
            let session = device_write_guard(&self.gate, job.epoch)?;
            let _activity = job.enter().ok_or_else(yielded)?;
            let _session = session;
            let _storage = self.resources.begin(Work::Storage)?;
            if self.cancelled(job) {
                return Err(yielded());
            }
            record_identity::install(&mut db)?;
        }
        let items = prepare_delete_identities(&mut db, &job.records, || self.cancelled(job))?;
        if items.len() != job.records.len() {
            return Err(("DELETE_PREPARE_ERROR", "核对结果与所选录音不一致".into()));
        }
        Ok(Prepared { items })
    }

    fn open(&self) -> Result<rusqlite::Connection, RpcError> {
        database::open_writable(&self.database).map_err(|message| ("DATABASE_ERROR", message))
    }

    fn remove(
        &self,
        db: &mut rusqlite::Connection,
        job: &Job,
        record: &RecordIdentity,
        prior: usize,
    ) -> ItemProgress {
        // Session admission can wait on other writes. Hold no storage or
        // activity permit while waiting, so capture can fence this item.
        let session = match device_write_guard(&self.gate, job.epoch) {
            Ok(guard) => guard,
            Err(error) => return ItemProgress::Stop(error),
        };
        let Some(_activity) = job.enter() else {
            return ItemProgress::Stop(yielded());
        };
        let _session = session;
        let _storage = match self.resources.begin(Work::Storage) {
            Ok(lease) => lease,
            Err(error) => return ItemProgress::Stop(error),
        };
        if self.cancelled(job) {
            return ItemProgress::Stop(yielded());
        }
        let removed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            delete_verified(db, record, prior, || self.cancelled(job))
        }));
        match removed {
            Ok(Err(("CANCELLED", _))) => ItemProgress::Stop(yielded()),
            Ok(result) => ItemProgress::Attempt(result),
            Err(_) => ItemProgress::Attempt(Err((
                "DELETE_PANIC",
                format!(
                    "删除异常终止，结果未确认；请检查原路径 {} 和同目录的恢复暂存文件",
                    record.snapshot().file_path,
                ),
            ))),
        }
    }
}

fn run(job: Arc<Job>, context: Context) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| context.prepare(&job)));
    let prepared = match result {
        Ok(Ok(prepared)) if !context.cancelled(&job) => Arc::new(prepared),
        result => {
            let mut state = job.lock();
            if matches!(state.phase, Phase::Preparing) {
                state.phase = if context.cancelled(&job) {
                    Phase::Cancelled
                } else {
                    Phase::Failed(match result {
                        Ok(Err(error)) => error,
                        Err(_) => ("DELETE_PREPARE_ERROR", "录音核对异常终止".into()),
                        Ok(Ok(_)) => yielded(),
                    })
                };
            }
            return;
        }
    };
    if !job.ready_for_confirmation(Arc::clone(&prepared)) {
        return;
    }
    let phase = match context.open() {
        Ok(mut db) => Phase::Complete(Arc::new(remove_batch(prepared.ready(), |record, prior| {
            context.remove(&mut db, &job, record, prior)
        }))),
        Err(error) => Phase::Failed(error),
    };
    job.lock().phase = phase;
}

enum ItemProgress {
    Attempt(Result<DeleteSummary, RpcError>),
    Stop(RpcError),
}

#[derive(Serialize)]
struct ItemResult {
    audio_data_id: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

#[derive(Default)]
struct BatchResult {
    results: Vec<ItemResult>,
    stopped: bool,
    not_processed: Vec<String>,
    note: Option<RpcError>,
}

fn remove_batch<'a>(
    records: impl Iterator<Item = &'a RecordIdentity>,
    mut remove: impl FnMut(&RecordIdentity, usize) -> ItemProgress,
) -> BatchResult {
    let mut result = BatchResult::default();
    let mut prior = 0;
    for record in records {
        let id = &record.snapshot().audio_data_id;
        if result.stopped {
            result.not_processed.push(id.clone());
            continue;
        }
        let mut item = ItemResult {
            audio_data_id: id.clone(),
            status: "deleted",
            code: None,
            message: None,
        };
        match remove(record, prior) {
            ItemProgress::Stop(error) => {
                result.stopped = true;
                result.note = Some(error);
                result.not_processed.push(id.clone());
                continue;
            }
            ItemProgress::Attempt(Ok(summary)) if summary.record_id == *id => prior += 1,
            ItemProgress::Attempt(Ok(_)) => {
                item.status = "uncertain";
                item.code = Some("DELETE_UNCERTAIN");
                item.message = Some("删除结果与所选记录不一致，请检查原路径和恢复暂存文件".into());
            }
            ItemProgress::Attempt(Err((code, message))) => {
                item.status = if definitely_failed(code) {
                    "failed"
                } else {
                    "uncertain"
                };
                item.code = Some(code);
                item.message = Some(message);
            }
        }
        result.stopped = item.status == "uncertain";
        result.results.push(item);
    }
    result
}

fn definitely_failed(code: &str) -> bool {
    matches!(
        code,
        "INVALID_ARGUMENT"
            | "EXISTING_TRANSACTION"
            | "UNSAFE_DATABASE_CONFIGURATION"
            | "DATABASE_ERROR"
            | "AMBIGUOUS_RECORD"
            | "STALE_RECORD"
            | "STALE_AUDIO"
            | "NOT_FOUND"
            | "INVALID_AUDIO_PATH"
            | "INVALID_AUDIO_FORMAT"
            | "AUDIO_FILE_ERROR"
            | "AUDIO_IN_USE"
            | "AUDIO_CHANGED"
            | "UNSUPPORTED_AUDIO_PATH"
            | "UNSUPPORTED_PLATFORM"
            | "RANDOM_ERROR"
            | "DELETE_FAILED"
            | "IDENTITY_GUARD_INVALID"
            | "IDENTITY_DATABASE_ERROR"
            | "IDENTITY_FILE_UNAVAILABLE"
            | "UNPROVEN_RECORD"
    )
}

fn request_id(params: &Value) -> Result<&str, RpcError> {
    params["request_id"]
        .as_str()
        .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("删除请求 ID 无效"))
}

fn snapshots(params: &Value) -> Result<Vec<RecordSnapshot>, RpcError> {
    let records = params["records"]
        .as_array()
        .filter(|records| (1..=MAX_RECORDS).contains(&records.len()))
        .ok_or_else(|| invalid("请选择 1 到 200 条录音记录"))?;
    let mut seen = HashSet::with_capacity(records.len());
    let mut parsed = Vec::with_capacity(records.len());
    for value in records {
        let object = value.as_object().ok_or_else(|| invalid("记录快照无效"))?;
        for key in [
            "audio_data_id",
            "file_path",
            "sample_rate",
            "record_date",
            "product_model",
            "barcode",
            "labels",
            "label_source",
            "analyse_config",
        ] {
            if !object.contains_key(key) {
                return Err(invalid("记录快照不完整，请刷新列表"));
            }
        }
        let snapshot: RecordSnapshot = serde_json::from_value(value.clone())
            .map_err(|_| invalid("记录快照无效，请刷新列表"))?;
        if snapshot.audio_data_id.is_empty()
            || snapshot.audio_data_id.trim() != snapshot.audio_data_id
            || snapshot.audio_data_id.len() > 4096
            || snapshot.audio_data_id.contains('\0')
            || snapshot.file_path.len() > 32_768
            || snapshot.file_path.contains('\0')
            || !(1..=i64::from(u32::MAX)).contains(&snapshot.sample_rate)
            || [
                &snapshot.record_date,
                &snapshot.product_model,
                &snapshot.barcode,
                &snapshot.labels,
                &snapshot.label_source,
                &snapshot.analyse_config,
            ]
            .into_iter()
            .flatten()
            .any(|text| text.len() > 4096)
            || !seen.insert(snapshot.audio_data_id.clone())
        {
            return Err(invalid("记录快照无效或重复，请刷新列表"));
        }
        parsed.push(snapshot);
    }
    Ok(parsed)
}

fn invalid(message: &str) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}

fn stale_request() -> RpcError {
    (
        "STALE_DELETE_REQUEST",
        "删除确认已失效，请刷新列表并重新核对".into(),
    )
}

fn yielded() -> RpcError {
    ("DELETE_YIELDED", "删除已让行，剩余录音未处理".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, directory: &Path) -> RecordSnapshot {
        RecordSnapshot {
            audio_data_id: id.into(),
            file_path: directory.join(format!("{id}.wav")).to_str().unwrap().into(),
            sample_rate: 48_000,
            record_date: None,
            product_model: None,
            barcode: None,
            labels: None,
            label_source: None,
            analyse_config: None,
        }
    }

    #[test]
    fn an_exact_empty_legacy_path_can_join_preflight_without_rewriting_other_rows() {
        let mut no_path = row("legacy", Path::new("C:\\records"));
        no_path.file_path.clear();
        let ordinary = row("present", Path::new("C:\\records"));
        let parsed = snapshots(&json!({"records":[no_path.clone(), ordinary.clone()]})).unwrap();
        assert_eq!(parsed, [no_path, ordinary]);
    }

    fn missing_fixture(
        directory: &Path,
        ids: &[&str],
    ) -> (rusqlite::Connection, Vec<RecordSnapshot>, Prepared) {
        let mut db = rusqlite::Connection::open(directory.join("fixture.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE audio_data_table(
            audio_data_id TEXT PRIMARY KEY, file_path TEXT, sample_rate INTEGER,
            record_date TEXT, product_model TEXT, barcode TEXT, labels TEXT,
            label_source TEXT, analyse_config TEXT, config_content TEXT
        );",
        )
        .unwrap();
        let rows: Vec<_> = ids.iter().map(|id| row(id, directory)).collect();
        for record in &rows {
            db.execute("INSERT INTO audio_data_table(audio_data_id,file_path,sample_rate) VALUES(?1,?2,?3)",
                rusqlite::params![record.audio_data_id, record.file_path, record.sample_rate]).unwrap();
        }
        record_identity::install(&mut db).unwrap();
        let prepared = Prepared {
            items: prepare_delete_identities(&mut db, &rows, || false).unwrap(),
        };
        assert!(
            prepared.items.iter().all(Result::is_ok),
            "{:?}",
            prepared.items
        );
        (db, rows, prepared)
    }

    #[test]
    fn confirmations_are_scoped_and_missing_audio_requires_explicit_ack() {
        let directory = tempfile::tempdir().unwrap();
        let (_, records, prepared) = missing_fixture(directory.path(), &["missing"]);
        let resources = Arc::new(RuntimeResources::default());
        let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
        let id = "a".repeat(32);
        let job = Arc::new(Job::new(4, id.clone(), records));
        job.lock().phase = Phase::Prepared(Arc::new(prepared));
        let mut deletion = RecordDeletion {
            job: Some(job),
            ..RecordDeletion::default()
        };
        let mut call = |method, epoch, params: Value| {
            deletion.call(method, epoch, &params, directory.path(), &resources, &gate)
        };
        let status = call("records.delete_status", 4, json!({"request_id":id})).unwrap();
        assert_eq!(status["phase"], "prepared");
        assert_eq!(status["items"][0]["has_audio_file"], false);
        assert_eq!(status["items"][0]["ready"], true);
        assert!(matches!(
            call(
                "records.delete",
                5,
                json!({"request_id":id,"confirmed":true,"allow_missing_wav":true})
            ),
            Err(("STALE_DELETE_REQUEST", _))
        ));
        assert!(matches!(
            call(
                "records.delete",
                4,
                json!({"request_id":id,"confirmed":true,"records":[]})
            ),
            Err(("INVALID_ARGUMENT", _))
        ));
        assert!(matches!(
            call(
                "records.delete",
                4,
                json!({"request_id":id,"confirmed":true})
            ),
            Err(("MISSING_WAV_CONFIRMATION_REQUIRED", _))
        ));
        let approved = json!({"request_id":id,"confirmed":true,"allow_missing_wav":true});
        let first = call("records.delete", 4, approved.clone()).unwrap();
        assert_eq!(first["phase"], "deleting");
        assert_eq!(call("records.delete", 4, approved).unwrap(), first);
        assert!(matches!(
            call("records.delete_cancel", 4, json!({"request_id":id})),
            Err(("DELETE_IN_PROGRESS", _))
        ));
    }

    #[test]
    fn batch_counts_only_its_committed_deletes_and_stops_on_uncertainty() {
        let directory = tempfile::tempdir().unwrap();
        let (mut db, _, prepared) = missing_fixture(directory.path(), &["a", "b", "c", "d", "e"]);
        let batch = remove_batch(prepared.ready(), |identity, prior| {
            let id = identity.snapshot().audio_data_id.as_str();
            match id {
                "a" | "c" => {
                    ItemProgress::Attempt(delete_verified(&mut db, identity, prior, || false))
                }
                "b" => ItemProgress::Attempt(Err(("STALE_RECORD", "no change".into()))),
                "d" => ItemProgress::Attempt(Err(("COMMIT_UNCERTAIN", "inspect".into()))),
                _ => panic!("must stop before the last item"),
            }
        });
        assert!(batch.stopped);
        assert_eq!(batch.not_processed, ["e"]);
        let statuses = batch
            .results
            .iter()
            .map(|row| row.status)
            .collect::<Vec<_>>();
        assert_eq!(statuses, ["deleted", "failed", "deleted", "uncertain"]);
        let mut select = db
            .prepare("SELECT audio_data_id FROM audio_data_table ORDER BY audio_data_id")
            .unwrap();
        let left = select
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(left, ["b", "d", "e"]);
    }

    #[test]
    fn capture_yield_tracks_held_storage_and_fences_the_next_item() {
        let mut deletion = RecordDeletion::default();
        let job = Arc::new(Job::new(0, "a".repeat(32), Vec::new()));
        job.lock().phase = Phase::Deleting;
        deletion.job = Some(Arc::clone(&job));
        let resources = Arc::new(RuntimeResources::default());
        let activity = job.enter().unwrap();
        let lease = resources.begin(Work::Storage).unwrap();
        assert!(matches!(
            deletion.yield_for_capture(Duration::ZERO),
            Err(("DELETE_YIELD_PENDING", _))
        ));
        assert!(resources.begin(Work::Capture).is_err());
        assert!(job.stop_requested());
        drop(lease);
        drop(activity);
        deletion.yield_for_capture(Duration::ZERO).unwrap();
        assert!(resources.begin(Work::Capture).is_ok());
        assert!(job.enter().is_none());
    }

    #[test]
    fn duplicate_preparation_and_retired_ids_do_not_run_again() {
        let directory = tempfile::tempdir().unwrap();
        let missing_db = directory.path().join("uncreated.db");
        let resources = Arc::new(RuntimeResources::default());
        let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
        let mut deletion = RecordDeletion::default();
        let id = "a".repeat(32);
        let original = json!({"request_id":id,"records":[row("first",directory.path())]});
        let prepare = |deletion: &mut RecordDeletion, payload: &Value| {
            deletion.call(
                "records.delete_prepare",
                0,
                payload,
                &missing_db,
                &resources,
                &gate,
            )
        };
        let first = prepare(&mut deletion, &original).unwrap();
        assert_eq!(first["phase"], "preparing");
        deletion.worker.take().unwrap().join().unwrap();
        assert_eq!(
            prepare(&mut deletion, &original).unwrap()["phase"],
            "failed"
        );
        assert!(deletion.worker.is_none());
        let conflict = json!({"request_id":id,"records":[row("different",directory.path())]});
        assert!(matches!(
            prepare(&mut deletion, &conflict),
            Err(("DELETE_REQUEST_CONFLICT", _))
        ));
        let another =
            json!({"request_id":"b".repeat(32),"records":[row("second",directory.path())]});
        prepare(&mut deletion, &another).unwrap();
        deletion.worker.take().unwrap().join().unwrap();
        assert!(matches!(
            prepare(&mut deletion, &original),
            Err(("STALE_DELETE_REQUEST", _))
        ));
        assert!(!missing_db.exists());
    }
}
